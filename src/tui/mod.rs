//! Interactive terminal user interface (TUI) for DRAKON.
//!
//! Built on `ratatui` + `crossterm` with an event-driven architecture:
//! terminal input, agent events, approval prompts, and task outcomes flow
//! through async channels so streaming and rendering never block each other.

pub mod commands;
pub mod markdown;
pub mod state;
pub mod theme;
pub mod ui;

use std::{
    io::{self, Stdout},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    agent::{Agent, AgentConfig, AgentEvent, AgentOutcome, TaskRequest},
    config::Settings,
    llm::{Gateway, Registry, Target},
    memory::{MemoryDb, MemoryKind, MemoryStore, Provenance, RecallOptions},
    orchestration::{Orchestrator, delegate_tool},
    paths,
    security::{ApprovalPrompt, AuditLog, ChannelApprover, PermissionEngine},
    tools::{context::ToolContext, registry::ToolRegistry},
};

use commands::{CommandOutcome, build_model_entries, execute_command, parse_slash_command};
use state::{AppState, ConnectionStatus, NoticeLevel};

/// RAII guard that enters raw/alternate-screen mode and restores the terminal
/// cleanly on drop or panic.
struct TerminalGuard {
    mouse: bool,
}

impl TerminalGuard {
    fn enter(mouse: bool) -> Result<Self> {
        enable_raw_mode().context("failed to enable terminal raw mode")?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen).context("failed to enter alternate screen")?;
        if mouse {
            let _ = execute!(stdout, EnableMouseCapture);
        }

        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal(mouse);
            prev_hook(info);
        }));

        Ok(Self { mouse })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal(self.mouse);
    }
}

fn restore_terminal(mouse: bool) {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    if mouse {
        let _ = execute!(stdout, DisableMouseCapture);
    }
    let _ = execute!(stdout, LeaveAlternateScreen, crossterm::cursor::Show);
}

/// Event-driven controller coordinating UI state, slash commands, and agent execution.
pub struct TuiController {
    pub state: AppState,
    pub settings: Settings,
    pub gateway: Arc<Gateway>,
    pub agent_tx: mpsc::UnboundedSender<AgentEvent>,
    pub agent_rx: mpsc::UnboundedReceiver<AgentEvent>,
    pub approval_tx: mpsc::Sender<ApprovalPrompt>,
    pub approval_rx: mpsc::Receiver<ApprovalPrompt>,
    pub outcome_tx: mpsc::UnboundedSender<(String, AgentOutcome)>,
    pub outcome_rx: mpsc::UnboundedReceiver<(String, AgentOutcome)>,
    pub active_cancel: Option<CancellationToken>,
    pub max_scroll: u16,
}

impl TuiController {
    pub fn new(settings: Settings, gateway: Arc<Gateway>) -> Self {
        let (provider_name, model_name, initial_conn) =
            resolve_initial_target(&settings, gateway.registry());
        let mut state = AppState::new(
            provider_name,
            model_name,
            initial_conn,
            settings.workspace.clone(),
            settings.config.general.approval_mode,
        );
        state.show_timestamps = settings.config.ui.show_timestamps;
        state.tool_output_lines = settings.config.ui.tool_output_lines;

        let (agent_tx, agent_rx) = mpsc::unbounded_channel();
        let (approval_tx, approval_rx) = mpsc::channel(16);
        let (outcome_tx, outcome_rx) = mpsc::unbounded_channel();

        Self {
            state,
            settings,
            gateway,
            agent_tx,
            agent_rx,
            approval_tx,
            approval_rx,
            outcome_tx,
            outcome_rx,
            active_cancel: None,
            max_scroll: 0,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        // 1. Modal approval dialog captures all keys first.
        if self.state.pending_approval.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.state.resolve_approval(true);
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.state.resolve_approval(false);
                }
                _ => {}
            }
            return;
        }

        // 2. Global Ctrl+C: cancel running task or exit cleanly.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.state.activity.is_running && !self.state.activity.cancelling {
                self.state.activity.cancelling = true;
                self.state.activity.status_line = "cancelling...".to_string();
                if let Some(cancel) = &self.active_cancel {
                    cancel.cancel();
                }
            } else {
                if let Some(cancel) = self.active_cancel.take() {
                    cancel.cancel();
                }
                self.state.should_quit = true;
            }
            return;
        }

        // 3. Interactive model selector modal.
        if self.state.model_selector.open {
            match key.code {
                KeyCode::Esc => {
                    self.state.model_selector.close();
                }
                KeyCode::Up => self.state.model_selector.move_up(),
                KeyCode::Down => self.state.model_selector.move_down(),
                KeyCode::Backspace => {
                    self.state.model_selector.filter.pop();
                    self.state.model_selector.selected = 0;
                }
                KeyCode::Enter => {
                    if let Some(entry) = self.state.model_selector.selected_entry().cloned() {
                        self.state.model_selector.close();
                        let spec = format!("{}/{}", entry.provider, entry.model_id);
                        if let Err(err) = commands::apply_model_selection(
                            &spec,
                            &mut self.state,
                            &mut self.settings,
                            self.gateway.registry(),
                        ) {
                            self.state.push_notice(NoticeLevel::Error, err);
                        }
                    }
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.state.model_selector.filter.push(ch);
                    self.state.model_selector.selected = 0;
                }
                _ => {}
            }
            return;
        }

        // 4. Command palette mode.
        if self.state.palette.open {
            match key.code {
                KeyCode::Esc => {
                    self.state.palette.open = false;
                    self.state.palette.filter.clear();
                    self.state.palette.selected = 0;
                }
                KeyCode::Up => self.state.palette.move_up(),
                KeyCode::Down => self.state.palette.move_down(),
                KeyCode::Backspace => {
                    if self.state.palette.filter.is_empty() {
                        self.state.palette.open = false;
                        self.state.palette.selected = 0;
                    } else {
                        self.state.palette.filter.pop();
                        self.state.palette.selected = 0;
                    }
                }
                KeyCode::Tab => {
                    if let Some(cmd) = self.state.palette.selected_command() {
                        let name = cmd.name.to_string();
                        self.state.palette.open = false;
                        self.state.palette.filter.clear();
                        self.state.palette.selected = 0;
                        self.state.input.set_text(&format!("{name} "));
                    }
                }
                KeyCode::Enter => {
                    if let Some(cmd) = self.state.palette.selected_command() {
                        let name = cmd.name.to_string();
                        self.state.palette.open = false;
                        self.state.palette.filter.clear();
                        self.state.palette.selected = 0;
                        self.run_slash_command(&name);
                    }
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.state.palette.filter.push(ch);
                    self.state.palette.selected = 0;
                }
                _ => {}
            }
            return;
        }

        // 5. Global shortcuts outside modals/palette.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('b') => {
                    self.state.show_activity = !self.state.show_activity;
                    return;
                }
                KeyCode::Char('n') => {
                    let idx = self.state.new_session();
                    self.state
                        .push_notice(NoticeLevel::Info, format!("Started session {}.", idx + 1));
                    return;
                }
                KeyCode::Char('p') | KeyCode::Left => {
                    self.state.prev_session();
                    return;
                }
                KeyCode::Right => {
                    self.state.next_session();
                    return;
                }
                _ => {}
            }
        }

        // 6. Scroll & autocomplete navigation.
        match key.code {
            KeyCode::PageUp => {
                self.state.scroll_up(8);
                return;
            }
            KeyCode::PageDown => {
                self.state.scroll_down(8, self.max_scroll);
                return;
            }
            KeyCode::Tab => {
                handle_autocomplete(&mut self.state);
                return;
            }
            KeyCode::Esc => {
                self.state.autocomplete.close();
                return;
            }
            _ => {}
        }

        // 7. Multiline editor & prompt submission.
        match key.code {
            KeyCode::Enter
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.state.autocomplete.close();
                self.state.input.insert_newline();
            }
            KeyCode::Enter => {
                if self.state.autocomplete.open && !self.state.autocomplete.candidates.is_empty() {
                    let chosen = self.state.autocomplete.candidates
                        [self.state.autocomplete.selected]
                        .clone();
                    self.state.input.replace_token_before_cursor(&chosen);
                    self.state.autocomplete.close();
                    return;
                }
                let text = self.state.input.take_submitted();
                if text.is_empty() {
                    return;
                }
                if text.starts_with('/') {
                    self.run_slash_command(&text);
                } else if self.state.activity.is_running {
                    self.state.push_notice(
                        NoticeLevel::Warning,
                        "A task is currently running. Press Ctrl+C to cancel it first.",
                    );
                } else {
                    self.submit_prompt(&text);
                }
            }
            KeyCode::Char('/') if self.state.input.is_empty() => {
                self.state.palette.open = true;
                self.state.palette.filter.clear();
                self.state.palette.selected = 0;
            }
            KeyCode::Char(ch) => {
                self.state.autocomplete.close();
                self.state.input.insert_char(ch);
            }
            KeyCode::Backspace => {
                self.state.autocomplete.close();
                self.state.input.backspace();
            }
            KeyCode::Delete => {
                self.state.autocomplete.close();
                self.state.input.delete();
            }
            KeyCode::Left => self.state.input.move_left(),
            KeyCode::Right => self.state.input.move_right(),
            KeyCode::Up => {
                if self.state.autocomplete.open && !self.state.autocomplete.candidates.is_empty() {
                    let len = self.state.autocomplete.candidates.len();
                    self.state.autocomplete.selected = if self.state.autocomplete.selected == 0 {
                        len - 1
                    } else {
                        self.state.autocomplete.selected - 1
                    };
                } else {
                    self.state.input.move_up_or_history();
                }
            }
            KeyCode::Down => {
                if self.state.autocomplete.open && !self.state.autocomplete.candidates.is_empty() {
                    let len = self.state.autocomplete.candidates.len();
                    self.state.autocomplete.selected = (self.state.autocomplete.selected + 1) % len;
                } else {
                    self.state.input.move_down_or_history();
                }
            }
            KeyCode::Home => self.state.input.home(),
            KeyCode::End => self.state.input.end(),
            _ => {}
        }
    }

    pub fn run_slash_command(&mut self, raw: &str) {
        let cmd = match parse_slash_command(raw) {
            Ok(cmd) => cmd,
            Err(err) => {
                self.state.push_notice(NoticeLevel::Error, err);
                return;
            }
        };

        let outcome = execute_command(
            cmd,
            &mut self.state,
            &mut self.settings,
            self.gateway.registry(),
            self.active_cancel.as_ref(),
        );

        if outcome == CommandOutcome::OpenModelSelector {
            let entries = build_model_entries(
                &self.settings,
                self.gateway.registry(),
                &self.state.provider,
                &self.state.model,
            );
            let active_p = self.state.provider.clone();
            let active_m = self.state.model.clone();
            self.state
                .model_selector
                .open_with(entries, &active_p, &active_m);
        }
    }

    pub fn submit_prompt(&mut self, objective: &str) {
        self.state.push_user_message(objective);

        let (provider, model) = match self.resolve_active_target() {
            Ok(pair) => pair,
            Err(error) => {
                self.state.connection = ConnectionStatus::MissingKey;
                self.state.push_notice(NoticeLevel::Error, error);
                return;
            }
        };

        self.state.provider = provider.clone();
        self.state.model = model.clone();
        self.state.start_task();

        let cancel = CancellationToken::new();
        self.active_cancel = Some(cancel.clone());

        let history = self.state.session().history.clone();
        let settings = self.settings.clone();
        let gateway = self.gateway.clone();
        let objective = objective.to_string();
        let agent_tx = self.agent_tx.clone();
        let approval_tx = self.approval_tx.clone();
        let outcome_tx = self.outcome_tx.clone();

        tokio::spawn(async move {
            let audit_path = paths::audit_log().ok();
            let audit = Arc::new(match audit_path {
                Some(path) => AuditLog::open(path),
                None => AuditLog::in_memory(),
            });
            let approver = Arc::new(ChannelApprover::new(approval_tx));
            let permissions = Arc::new(PermissionEngine::new(
                settings.config.permissions.clone(),
                settings.config.general.approval_mode,
                approver,
                audit,
                settings.workspace.clone(),
            ));
            let ctx = ToolContext::new(
                settings.workspace.clone(),
                permissions,
                settings.config.tools.clone(),
                cancel.clone(),
            );

            let target = Target { provider, model };
            let config = AgentConfig::from_settings(&settings);
            let mut tools = ToolRegistry::with_defaults();
            if settings.config.agent.delegation {
                let orchestrator = Arc::new(
                    Orchestrator::new(
                        gateway.clone(),
                        target.clone(),
                        Arc::new(ToolRegistry::with_defaults()),
                        ctx.clone(),
                        config.clone(),
                        settings.clone(),
                        cancel.clone(),
                    )
                    .with_events(agent_tx.clone()),
                );
                tools.register(delegate_tool(orchestrator));
            }

            let agent = Agent::new(gateway, target, Arc::new(tools), ctx, config, cancel);

            let mut request = TaskRequest::new("tui-session", &objective);
            request.history = history;

            if let Ok(Some(store)) = open_memory(&settings)
                && let Ok(recalled) = store.recall(
                    &objective,
                    RecallOptions {
                        limit: settings.config.memory.max_recall,
                        kinds: None,
                    },
                )
                && !recalled.is_empty()
            {
                let mut block = String::from("## Recalled project memory\n");
                for entry in &recalled {
                    block.push_str(&format!("- {}\n", entry.recall_line()));
                }
                request.system_extras.push(block);
            }

            let outcome = agent.run(request, agent_tx).await;
            let _ = outcome_tx.send((objective, outcome));
        });
    }

    fn resolve_active_target(&self) -> std::result::Result<(String, String), String> {
        if let Some(p) = self.gateway.registry().get(&self.state.provider)
            && !self
                .settings
                .config
                .providers
                .contains_key(&self.state.provider)
            && p.has_credentials()
        {
            return Ok((self.state.provider.clone(), self.state.model.clone()));
        }
        let (provider, model) = self.settings.resolve_target().map_err(|e| e.to_string())?;
        if let Some(p) = self.gateway.registry().get(&provider)
            && !p.has_credentials()
        {
            return Err(format!(
                "provider `{provider}` has no credentials configured"
            ));
        }
        Ok((provider, model))
    }

    pub fn finish_outcome(&mut self, objective: &str, outcome: &AgentOutcome) {
        let idle_conn = commands::connection_status_for(
            &self.state.provider,
            &self.settings,
            self.gateway.registry(),
        );
        self.state.apply_outcome(objective, outcome, idle_conn);
        self.active_cancel = None;
        persist_task_memory(&self.settings, objective, outcome);
    }
}

/// Launch the interactive TUI session.
pub async fn run_tui(settings: Settings, initial_prompt: Option<String>) -> Result<i32> {
    let registry = Registry::from_config(&settings.config);
    let gateway = Arc::new(Gateway::new(registry, 1));
    let mut controller = TuiController::new(settings, gateway);

    let _guard = TerminalGuard::enter(controller.settings.config.ui.mouse)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("failed to initialize terminal backend")?;
    terminal.clear()?;

    let (term_tx, mut term_rx) = mpsc::unbounded_channel();
    let stop_reader = Arc::new(AtomicBool::new(false));
    let reader_stop = stop_reader.clone();
    let reader_handle = std::thread::spawn(move || {
        while !reader_stop.load(Ordering::Relaxed) {
            if crossterm::event::poll(Duration::from_millis(40)).unwrap_or(false)
                && let Ok(ev) = crossterm::event::read()
                && term_tx.send(ev).is_err()
            {
                break;
            }
        }
    });

    if let Some(prompt) = initial_prompt
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        if prompt.starts_with('/') {
            controller.run_slash_command(&prompt);
        } else {
            controller.submit_prompt(&prompt);
        }
    }

    let mut dirty = true;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !controller.state.should_quit {
        if dirty {
            let metrics = render_frame(&mut terminal, &controller.state)?;
            controller.max_scroll = metrics.max_scroll;
            dirty = false;
        }

        tokio::select! {
            Some(ev) = term_rx.recv() => {
                match ev {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        controller.handle_key(key);
                        dirty = true;
                    }
                    Event::Mouse(mouse) => {
                        match mouse.kind {
                            MouseEventKind::ScrollUp => {
                                controller.state.scroll_up(3);
                                dirty = true;
                            }
                            MouseEventKind::ScrollDown => {
                                controller.state.scroll_down(3, controller.max_scroll);
                                dirty = true;
                            }
                            _ => {}
                        }
                    }
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                    _ => {}
                }
            }
            Some(agent_ev) = controller.agent_rx.recv() => {
                controller.state.apply_agent_event(agent_ev);
                dirty = true;
            }
            Some(prompt) = controller.approval_rx.recv() => {
                controller.state.pending_approval = Some(prompt);
                dirty = true;
            }
            Some((objective, outcome)) = controller.outcome_rx.recv() => {
                controller.finish_outcome(&objective, &outcome);
                dirty = true;
            }
            _ = tick.tick(), if controller.state.activity.is_running => {
                dirty = true;
            }
        }
    }

    if let Some(cancel) = controller.active_cancel.take() {
        cancel.cancel();
    }
    stop_reader.store(true, Ordering::Relaxed);
    let _ = reader_handle.join();

    Ok(0)
}

fn render_frame(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    state: &AppState,
) -> Result<ui::RenderMetrics> {
    let mut metrics = ui::RenderMetrics::default();
    terminal.draw(|frame| {
        metrics = ui::draw(frame, state);
    })?;
    Ok(metrics)
}

fn resolve_initial_target(
    settings: &Settings,
    registry: &Registry,
) -> (String, String, ConnectionStatus) {
    // When the user has explicitly configured a provider/model, honour it
    // even if resolve_target() would pick a different fallback (e.g. ollama).
    // This ensures the TUI header and initial state reflect the user's intent,
    // and runtime requests use the correct target via submit_prompt().
    let explicit_provider = settings.config.general.provider.trim();
    let explicit_model = settings.config.general.model.trim();

    if !explicit_provider.is_empty()
        && explicit_provider != "auto"
        && !explicit_model.is_empty()
    {
        // Parse provider/model from general.model if it contains a slash.
        let (provider, model) = if let Some((p, rest)) = explicit_model.split_once('/') {
            (p.to_string(), rest.to_string())
        } else {
            (explicit_provider.to_string(), explicit_model.to_string())
        };

        // Only use the explicit target if the provider exists in config or registry.
        let known = settings.config.providers.contains_key(&provider)
            || registry.get(&provider).is_some();
        if known {
            let conn = commands::connection_status_for(&provider, settings, registry);
            return (provider, model, conn);
        }
    }

    // Fall back to resolve_target() for auto-detection and credential-based selection.
    match settings.resolve_target() {
        Ok((provider, model)) => {
            let conn = commands::connection_status_for(&provider, settings, registry);
            (provider, model, conn)
        }
        Err(_) => {
            let fallback_provider = if explicit_provider.is_empty() || explicit_provider == "auto"
            {
                settings
                    .config
                    .providers
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| explicit_provider.to_string())
            } else {
                explicit_provider.to_string()
            };
            let fallback_model = if explicit_model.is_empty() {
                settings
                    .config
                    .providers
                    .get(&fallback_provider)
                    .map(|p| p.default_model.clone())
                    .unwrap_or_else(|| "unconfigured".to_string())
            } else if let Some((p, rest)) = explicit_model.split_once('/') {
                if p == fallback_provider {
                    rest.to_string()
                } else {
                    explicit_model.to_string()
                }
            } else {
                explicit_model.to_string()
            };
            (fallback_provider, fallback_model, ConnectionStatus::MissingKey)
        }
    }
}

fn handle_autocomplete(state: &mut AppState) {
    let (start_col, token) = state.input.token_before_cursor();
    let is_slash = start_col == 0 && state.input.cursor_row == 0 && token.starts_with('/');

    let candidates: Vec<String> = if is_slash {
        state::SLASH_COMMANDS
            .iter()
            .map(|c| c.name.to_string())
            .filter(|name| name.starts_with(&token))
            .collect()
    } else {
        workspace_file_candidates(&state.workspace, &token)
    };

    if candidates.is_empty() {
        state.autocomplete.close();
    } else if candidates.len() == 1 {
        state.input.replace_token_before_cursor(&candidates[0]);
        state.autocomplete.close();
    } else if state.autocomplete.open && state.autocomplete.candidates == candidates {
        state.autocomplete.selected = (state.autocomplete.selected + 1) % candidates.len();
    } else {
        state.autocomplete.open = true;
        state.autocomplete.candidates = candidates;
        state.autocomplete.selected = 0;
    }
}

fn workspace_file_candidates(workspace: &Path, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let walker = ignore::WalkBuilder::new(workspace)
        .hidden(true)
        .max_depth(Some(4))
        .build();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(workspace) {
            let text = rel.to_string_lossy().replace('\\', "/");
            if prefix.is_empty() || text.starts_with(prefix) {
                out.push(text);
                if out.len() >= 12 {
                    break;
                }
            }
        }
    }
    out.sort();
    out
}

fn open_memory(settings: &Settings) -> Result<Option<MemoryStore>> {
    if !settings.config.memory.enabled {
        return Ok(None);
    }
    let path = match &settings.config.memory.path {
        Some(path) => path.clone(),
        None => paths::memory_db()?,
    };
    let db = MemoryDb::open(&path)?;
    Ok(Some(MemoryStore::new(
        db,
        settings.workspace.clone(),
        settings.config.memory.retention_days,
    )))
}

fn persist_task_memory(settings: &Settings, objective: &str, outcome: &AgentOutcome) {
    if let Ok(Some(store)) = open_memory(settings) {
        let mut detail = format!("status={}", outcome.status.as_str());
        if !outcome.touched_files.is_empty() {
            detail.push_str(&format!("; files={}", outcome.touched_files.join(",")));
        }
        let _ = store.remember(
            MemoryKind::Task,
            objective,
            Some(&detail),
            Provenance::Agent,
        );
    }
}
