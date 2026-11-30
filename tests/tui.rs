//! Integration tests for TUI rendering, overlays, responsiveness, and CLI dispatch.

use std::path::PathBuf;

use clap::Parser;
use ratatui::{Terminal, backend::TestBackend};

use drakon::{
    agent::{AgentEvent, ToolStatus},
    cli::{Cli, Command},
    commands,
    config::ApprovalMode,
    security::{ApprovalPrompt, ApprovalRequest, Capability, Decision, RiskLevel},
    tools::output::ToolOutput,
    tui::{
        state::{AppState, ConnectionStatus},
        ui,
    },
};

fn render_to_string(state: &AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| {
            ui::draw(frame, state);
        })
        .expect("draw");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn wide_layout_renders_header_markdown_tools_activity_and_footer() {
    let mut state = AppState::new(
        "ollama",
        "qwen2.5-coder:7b",
        ConnectionStatus::Local,
        PathBuf::from("/tmp/drakon-ws"),
        ApprovalMode::OnRequest,
    );
    state.push_user_message("Inspect main.rs");
    state.start_task();
    state.apply_agent_event(AgentEvent::SubAgentStarted {
        id: "sub-1".into(),
        role: "explorer".into(),
        task: "Map entry point".into(),
    });
    state.apply_agent_event(AgentEvent::ToolStarted {
        call_id: "c1".into(),
        tool: "read_file".into(),
        arguments: serde_json::json!({"path": "src/main.rs"}),
        status: ToolStatus::Running,
    });
    state.apply_agent_event(AgentEvent::ToolCompleted {
        call_id: "c1".into(),
        tool: "read_file".into(),
        status: ToolStatus::Completed,
        output: ToolOutput::text("fn main() {}"),
        duration_ms: 8,
    });
    state.apply_agent_event(AgentEvent::AssistantText {
        delta: "Here is the code:\n\n```rust\nfn main() {}\n```".into(),
    });

    let screen = render_to_string(&state, 120, 36);
    assert!(screen.contains("DRAKON"));
    assert!(screen.contains("ollama/qwen2.5-coder:7b"));
    assert!(screen.contains("Activity"));
    assert!(screen.contains("Delegated Tasks"));
    assert!(screen.contains("explorer"));
    assert!(screen.contains("read_file"));
    assert!(screen.contains("┌─ rust"));
    assert!(screen.contains("Ctrl+C cancel"));
}

#[test]
fn narrow_layout_hides_activity_panel_without_panic() {
    let state = AppState::new(
        "openai",
        "gpt-4o",
        ConnectionStatus::Ready,
        PathBuf::from("/tmp/ws"),
        ApprovalMode::Strict,
    );
    let screen = render_to_string(&state, 70, 22);
    assert!(screen.contains("DRAKON"));
    assert!(screen.contains("openai/gpt-4o"));
    assert!(!screen.contains("Delegated Tasks"));
}

#[tokio::test]
async fn approval_modal_and_command_palette_render_and_resolve() {
    let mut state = AppState::new(
        "openai",
        "gpt-4o",
        ConnectionStatus::Ready,
        PathBuf::from("/tmp/ws"),
        ApprovalMode::OnRequest,
    );
    state.palette.open = true;
    state.palette.filter = "new".to_string();
    let palette_screen = render_to_string(&state, 100, 30);
    assert!(palette_screen.contains("Command Palette"));
    assert!(palette_screen.contains("/new"));

    state.palette.open = false;
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(ApprovalPrompt {
        request: ApprovalRequest::new(
            Capability::Shell,
            RiskLevel::High,
            "run shell command",
            "cargo test --all",
        ),
        reply: tx,
    });
    let modal_screen = render_to_string(&state, 100, 30);
    assert!(modal_screen.contains("Approval Required"));
    assert!(modal_screen.contains("cargo test --all"));

    assert!(state.resolve_approval(false));
    let decision = rx.await.expect("decision");
    assert!(matches!(decision, Decision::Deny { .. }));
}

#[tokio::test]
async fn cli_parses_tui_and_non_interactive_modes() {
    let bare = Cli::try_parse_from(["drakon", "--non-interactive"]).expect("parse bare");
    assert!(bare.command.is_none());
    let code = commands::run(bare).await.expect("run bare non-interactive");
    assert_eq!(code, 0);

    let run_empty = Cli::try_parse_from(["drakon", "run"]).expect("parse run");
    assert!(matches!(run_empty.command, Some(Command::Run { task }) if task.is_empty()));

    let run_prompt =
        Cli::try_parse_from(["drakon", "run", "explain", "main.rs"]).expect("parse prompt");
    assert!(matches!(
        run_prompt.command,
        Some(Command::Run { task }) if task == vec!["explain", "main.rs"]
    ));
}
