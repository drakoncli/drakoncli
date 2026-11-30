//! Comprehensive tests for TUI slash commands, interactive `/model` selector,
//! runtime model switching, keyboard navigation, and active-run safety.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::stream::BoxStream;

use drakon::{
    agent::{AgentEvent, TaskStatus},
    config::{Config, Settings},
    llm::{
        GatewayError, StopReason, Usage,
        client::{Capabilities, Completion, Provider, StreamEvent, TurnRequest},
        gateway::Gateway,
        registry::Registry,
    },
    memory::{MemoryDb, MemoryKind, MemoryStore, Provenance},
    tui::{
        TuiController,
        commands::{SlashCmd, parse_slash_command},
        state::{ChatItem, NoticeLevel},
    },
};

#[derive(Debug)]
struct RecordingProvider {
    name: &'static str,
    models: Vec<String>,
    available: bool,
    seen_models: Mutex<Vec<String>>,
    delay: Duration,
}

impl RecordingProvider {
    fn new(name: &'static str, models: Vec<&str>, available: bool) -> Self {
        Self {
            name,
            models: models.into_iter().map(ToString::to_string).collect(),
            available,
            seen_models: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn calls(&self) -> Vec<String> {
        self.seen_models.lock().expect("lock").clone()
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    fn name(&self) -> &str {
        self.name
    }

    fn kind(&self) -> &str {
        self.name
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: true,
            tool_calls: true,
            usage: true,
        }
    }

    fn known_models(&self) -> Vec<String> {
        self.models.clone()
    }

    fn has_credentials(&self) -> bool {
        self.available
    }

    fn stream<'a>(
        &'a self,
        request: TurnRequest<'a>,
    ) -> BoxStream<'a, Result<StreamEvent, GatewayError>> {
        self.seen_models
            .lock()
            .expect("lock")
            .push(request.model.to_string());
        let model = request.model.to_string();
        let name = self.name;
        let delay = self.delay;

        Box::pin(async_stream::stream! {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let text = format!("reply from {name}/{model}");
            yield Ok(StreamEvent::TextDelta(text.clone()));
            yield Ok(StreamEvent::Done(Completion {
                text,
                tool_calls: Vec::new(),
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(Usage { input_tokens: 4, output_tokens: 3 }),
            }));
        })
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn shift_enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)
}

fn type_text(ctrlr: &mut TuiController, s: &str) {
    for ch in s.chars() {
        ctrlr.handle_key(key(KeyCode::Char(ch)));
    }
}

fn test_settings(workspace: &std::path::Path, config_file: Option<std::path::PathBuf>) -> Settings {
    let mut cfg = Config::default();
    cfg.memory.enabled = true;
    cfg.memory.path = Some(workspace.join("mem.db"));
    cfg.general.provider = "alpha".into();
    cfg.general.model = "alpha/alpha-1".into();
    Settings {
        config: cfg,
        workspace: workspace.to_path_buf(),
        config_file,
    }
}

#[test]
fn parses_and_validates_all_slash_commands() {
    assert_eq!(parse_slash_command("/help").unwrap(), SlashCmd::Help);
    assert_eq!(parse_slash_command("/new").unwrap(), SlashCmd::New);
    assert_eq!(
        parse_slash_command("/sessions").unwrap(),
        SlashCmd::Sessions(None)
    );
    assert_eq!(
        parse_slash_command("/sessions 2").unwrap(),
        SlashCmd::Sessions(Some(2))
    );
    assert_eq!(parse_slash_command("/clear").unwrap(), SlashCmd::Clear);
    assert_eq!(
        parse_slash_command("/activity").unwrap(),
        SlashCmd::Activity
    );
    assert_eq!(
        parse_slash_command("/providers").unwrap(),
        SlashCmd::Providers
    );
    assert_eq!(
        parse_slash_command("/model").unwrap(),
        SlashCmd::Model(None)
    );
    assert_eq!(
        parse_slash_command("/model ollama/qwen3:1.7b").unwrap(),
        SlashCmd::Model(Some("ollama/qwen3:1.7b".into()))
    );
    assert_eq!(
        parse_slash_command("/memory").unwrap(),
        SlashCmd::Memory(None)
    );
    assert_eq!(
        parse_slash_command("/memory sqlite").unwrap(),
        SlashCmd::Memory(Some("sqlite".into()))
    );
    assert_eq!(parse_slash_command("/cancel").unwrap(), SlashCmd::Cancel);
    assert_eq!(parse_slash_command("/quit").unwrap(), SlashCmd::Quit);
    assert_eq!(parse_slash_command("/exit").unwrap(), SlashCmd::Quit);

    // Invalid arguments and unknown commands.
    assert!(parse_slash_command("/sessions 0").is_err());
    assert!(parse_slash_command("/sessions abc").is_err());
    assert!(parse_slash_command("/help extra").is_err());
    assert!(parse_slash_command("/bogus").is_err());
    assert!(parse_slash_command("hello").is_err());
}

#[tokio::test]
async fn every_slash_command_executes_real_behavior() {
    let ws = tempfile::tempdir().expect("ws");
    let db = MemoryDb::open(&ws.path().join("mem.db")).expect("db");
    let store = MemoryStore::new(db, ws.path().to_path_buf(), 90);
    store
        .remember(
            MemoryKind::Decision,
            "Project uses Ratatui 0.29",
            None,
            Provenance::User,
        )
        .expect("remember");

    let alpha = Arc::new(RecordingProvider::new("alpha", vec!["alpha-1"], true));
    let registry = Registry::from_providers(vec![alpha]);
    let gateway = Arc::new(Gateway::new(registry, 0));
    let mut ctrlr = TuiController::new(test_settings(ws.path(), None), gateway);

    // /help
    ctrlr.run_slash_command("/help");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { level: NoticeLevel::Info, text }) if text.contains("/model")
    ));

    // /providers
    ctrlr.run_slash_command("/providers");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { text, .. }) if text.contains("Providers:") && text.contains("ollama")
    ));

    // /memory (inspect recent) & /memory <query>
    ctrlr.run_slash_command("/memory");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { text, .. }) if text.contains("Ratatui 0.29")
    ));
    ctrlr.run_slash_command("/memory Ratatui");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { text, .. }) if text.contains("Ratatui 0.29")
    ));

    // /activity
    let before = ctrlr.state.show_activity;
    ctrlr.run_slash_command("/activity");
    assert_eq!(ctrlr.state.show_activity, !before);

    // /new & /sessions
    ctrlr.run_slash_command("/new");
    assert_eq!(ctrlr.state.sessions.len(), 2);
    assert_eq!(ctrlr.state.active_session, 1);
    ctrlr.run_slash_command("/sessions");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { text, .. }) if text.contains("Sessions")
    ));
    ctrlr.run_slash_command("/sessions 1");
    assert_eq!(ctrlr.state.active_session, 0);

    // /clear
    ctrlr.run_slash_command("/clear");
    assert!(ctrlr.state.session().items.is_empty());

    // /cancel when idle
    ctrlr.run_slash_command("/cancel");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { text, .. }) if text.contains("No active task")
    ));

    // /quit
    ctrlr.run_slash_command("/quit");
    assert!(ctrlr.state.should_quit);
}

#[tokio::test]
async fn model_selector_filters_navigates_cancels_persists_and_switches_runtime_requests() {
    let ws = tempfile::tempdir().expect("ws");
    let cfg_path = ws.path().join("config.toml");

    let alpha = Arc::new(RecordingProvider::new(
        "alpha",
        vec!["alpha-1", "alpha-2"],
        true,
    ));
    let beta = Arc::new(RecordingProvider::new("beta", vec!["beta-pro"], true));
    let unavail = Arc::new(RecordingProvider::new("locked", vec!["locked-1"], false));

    let registry = Registry::from_providers(vec![alpha.clone(), beta.clone(), unavail]);
    let gateway = Arc::new(Gateway::new(registry, 0));

    let mut settings = test_settings(ws.path(), Some(cfg_path.clone()));
    settings.config.general.provider = "alpha".into();
    settings.config.general.model = "alpha/alpha-1".into();

    let mut ctrlr = TuiController::new(settings, gateway);
    assert_eq!(ctrlr.state.provider, "alpha");
    assert_eq!(ctrlr.state.model, "alpha-1");

    // 1. Open /model selector and cancel with Esc without changing anything.
    ctrlr.run_slash_command("/model");
    assert!(ctrlr.state.model_selector.open);
    ctrlr.handle_key(key(KeyCode::Down));
    ctrlr.handle_key(key(KeyCode::Esc));
    assert!(!ctrlr.state.model_selector.open);
    assert_eq!(ctrlr.state.provider, "alpha");
    assert_eq!(ctrlr.state.model, "alpha-1");

    // 2. Open /model, filter for "beta-pro", press Enter -> switches & persists.
    ctrlr.run_slash_command("/model");
    assert!(ctrlr.state.model_selector.open);
    type_text(&mut ctrlr, "beta-pro");
    assert_eq!(ctrlr.state.model_selector.filtered().len(), 1);
    ctrlr.handle_key(key(KeyCode::Enter));
    assert!(!ctrlr.state.model_selector.open);
    assert_eq!(ctrlr.state.provider, "beta");
    assert_eq!(ctrlr.state.model, "beta-pro");
    assert_eq!(ctrlr.settings.config.general.provider, "beta");
    assert_eq!(ctrlr.settings.config.general.model, "beta/beta-pro");

    // Verify persisted to config.toml on disk.
    let saved = Settings::load_from(&cfg_path, ws.path()).expect("reload saved config");
    assert_eq!(saved.config.general.provider, "beta");
    assert_eq!(saved.config.general.model, "beta/beta-pro");

    // 3. Submit an actual prompt and verify `beta` receives `beta-pro` (NOT `alpha`).
    type_text(&mut ctrlr, "hello beta");
    ctrlr.handle_key(key(KeyCode::Enter));
    let (obj, outcome) = tokio::time::timeout(Duration::from_secs(2), ctrlr.outcome_rx.recv())
        .await
        .expect("outcome timeout")
        .expect("outcome");
    ctrlr.finish_outcome(&obj, &outcome);
    assert_eq!(outcome.status, TaskStatus::Completed);
    assert_eq!(beta.calls(), vec!["beta-pro".to_string()]);
    assert!(alpha.calls().is_empty());

    // 4. Reject unavailable provider / invalid model / mismatch gracefully without changing active model.
    ctrlr.run_slash_command("/model locked/locked-1");
    assert_eq!(ctrlr.state.provider, "beta");
    assert_eq!(ctrlr.state.model, "beta-pro");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { level: NoticeLevel::Error, text }) if text.contains("unavailable")
    ));

    ctrlr.run_slash_command("/model bogus/nope");
    assert_eq!(ctrlr.state.provider, "beta");
    assert_eq!(ctrlr.state.model, "beta-pro");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice { level: NoticeLevel::Error, text }) if text.contains("unknown provider")
    ));

    ctrlr.run_slash_command("/model nonexistent-bare-model");
    assert_eq!(ctrlr.state.provider, "beta");
    assert_eq!(ctrlr.state.model, "beta-pro");
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice {
            level: NoticeLevel::Error,
            ..
        })
    ));
}

#[tokio::test]
async fn unknown_slash_commands_never_submit_as_prompts_and_multiline_works() {
    let ws = tempfile::tempdir().expect("ws");
    let alpha = Arc::new(RecordingProvider::new("alpha", vec!["alpha-1"], true));
    let registry = Registry::from_providers(vec![alpha.clone()]);
    let gateway = Arc::new(Gateway::new(registry, 0));
    let mut ctrlr = TuiController::new(test_settings(ws.path(), None), gateway);

    // Unknown slash command -> Notice::Error, zero provider calls.
    type_text(&mut ctrlr, "/doesnotexist");
    // '/' opened palette; Esc closes palette, or typing directly:
    // Let's test direct submission via input buffer as well.
    ctrlr.handle_key(key(KeyCode::Esc));
    ctrlr.state.input.set_text("/doesnotexist");
    ctrlr.handle_key(key(KeyCode::Enter));
    assert!(alpha.calls().is_empty());
    assert!(matches!(
        ctrlr.state.session().items.last(),
        Some(ChatItem::Notice {
            level: NoticeLevel::Error,
            ..
        })
    ));

    // Multiline Shift+Enter preserves newline.
    type_text(&mut ctrlr, "line1");
    ctrlr.handle_key(shift_enter());
    type_text(&mut ctrlr, "line2");
    assert_eq!(ctrlr.state.input.text(), "line1\nline2");

    // Tab autocomplete on slash prefix.
    ctrlr.state.input.set_text("/act");
    ctrlr.handle_key(key(KeyCode::Tab));
    assert_eq!(ctrlr.state.input.text(), "/activity");
}

#[tokio::test]
async fn active_run_protects_clear_routes_events_to_origin_session_and_cancels() {
    let ws = tempfile::tempdir().expect("ws");
    let slow = Arc::new(
        RecordingProvider::new("alpha", vec!["alpha-1"], true)
            .with_delay(Duration::from_millis(400)),
    );
    let registry = Registry::from_providers(vec![slow]);
    let gateway = Arc::new(Gateway::new(registry, 0));
    let mut ctrlr = TuiController::new(test_settings(ws.path(), None), gateway);

    // Start a slow task in session 1.
    ctrlr.submit_prompt("slow task");
    assert!(ctrlr.state.activity.is_running);
    assert_eq!(ctrlr.state.running_session, Some(0));

    // /clear while running on session 1 must refuse without wiping user message.
    ctrlr.run_slash_command("/clear");
    assert!(!ctrlr.state.session().items.is_empty());

    // Switch to a new session (session 2) while session 1 is still running.
    ctrlr.handle_key(ctrl('n'));
    assert_eq!(ctrlr.state.active_session, 1);
    ctrlr.state.scroll_offset = 5;
    ctrlr.state.auto_scroll = false;

    // Preserves scroll position across session switches.
    ctrlr.handle_key(ctrl('p'));
    assert_eq!(ctrlr.state.active_session, 0);
    ctrlr.handle_key(key(KeyCode::Right).tap(|_| {})); // plain Right moves cursor, Ctrl+Right switches session
    ctrlr.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
    assert_eq!(ctrlr.state.active_session, 1);
    assert_eq!(ctrlr.state.scroll_offset, 5);
    assert!(!ctrlr.state.auto_scroll);

    // Streamed event during active run routes to session 1 (index 0), NOT session 2!
    ctrlr.state.apply_agent_event(AgentEvent::AssistantText {
        delta: "partial".into(),
    });
    assert!(ctrlr.state.sessions[0].items.iter().any(|i| matches!(
        i,
        ChatItem::Assistant { text, .. } if text == "partial"
    )));
    assert!(
        !ctrlr.state.sessions[1]
            .items
            .iter()
            .any(|i| matches!(i, ChatItem::Assistant { .. }))
    );

    // Ctrl+C cancels active run without quitting.
    ctrlr.handle_key(ctrl('c'));
    assert!(!ctrlr.state.should_quit);
    assert!(ctrlr.state.activity.cancelling);

    let (obj, outcome) = tokio::time::timeout(Duration::from_secs(2), ctrlr.outcome_rx.recv())
        .await
        .expect("cancel outcome")
        .expect("outcome");
    ctrlr.finish_outcome(&obj, &outcome);
    assert_eq!(outcome.status, TaskStatus::Cancelled);
    assert!(!ctrlr.state.activity.is_running);
    assert_eq!(ctrlr.state.running_session, None);
}

trait TapExt: Sized {
    fn tap(self, f: impl FnOnce(&Self)) -> Self {
        f(&self);
        self
    }
}
impl<T> TapExt for T {}
