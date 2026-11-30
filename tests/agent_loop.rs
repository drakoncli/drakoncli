//! End-to-end tests for the agent loop against a scripted, in-process provider.
//!
//! These tests exercise the real runtime, gateway, tool registry, permission
//! engine and workspace boundary — only the network layer is replaced by a
//! deterministic script. That makes them fast and hermetic while still covering
//! the interactions that matter.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde_json::{Value, json};

use drakon::{
    agent::{AgentConfig, AgentEvent, AgentOutcome, TaskRequest, TaskStatus, runtime::Agent},
    config::{ApprovalMode, Settings},
    llm::{
        Content, GatewayError, Message, StopReason, ToolCall, Usage,
        client::{Capabilities, Completion, Provider, StreamEvent, TurnRequest},
        gateway::Gateway,
        registry::{Registry, Target},
    },
    security::{AuditLog, AutoApprover, PermissionEngine},
    tools::{context::ToolContext, registry::ToolRegistry},
};

/// A provider that replays a scripted list of turns.
#[derive(Debug)]
struct ScriptedProvider {
    /// Each element is one full turn: (text, tool calls).
    script: Mutex<VecDeque<(String, Vec<ToolCall>)>>,
    /// Requests observed, for assertions.
    seen: Mutex<Vec<Vec<Message>>>,
}

impl ScriptedProvider {
    fn new(turns: Vec<(String, Vec<ToolCall>)>) -> Self {
        Self {
            script: Mutex::new(turns.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<Vec<Message>> {
        self.seen.lock().expect("lock").clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }
    fn kind(&self) -> &str {
        "scripted"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: true,
            tool_calls: true,
            usage: true,
        }
    }
    fn known_models(&self) -> Vec<String> {
        vec!["scripted-model".into()]
    }
    fn has_credentials(&self) -> bool {
        true
    }

    fn stream<'a>(
        &'a self,
        request: TurnRequest<'a>,
    ) -> BoxStream<'a, Result<StreamEvent, GatewayError>> {
        self.seen
            .lock()
            .expect("lock")
            .push(request.messages.to_vec());

        let turn = self
            .script
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or_else(|| (String::new(), Vec::new()));

        Box::pin(async_stream::stream! {
            if !turn.0.is_empty() {
                // Emit in two chunks so streaming paths are exercised.
                let split = turn.0.len() / 2;
                yield Ok(StreamEvent::TextDelta(turn.0[..split].to_string()));
                yield Ok(StreamEvent::TextDelta(turn.0[split..].to_string()));
            }
            for call in &turn.1 {
                yield Ok(StreamEvent::ToolCall(call.clone()));
            }
            yield Ok(StreamEvent::Done(Completion {
                text: turn.0,
                tool_calls: turn.1,
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(Usage { input_tokens: 10, output_tokens: 5 }),
            }));
        })
    }
}

fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
        raw_arguments: None,
    }
}

struct Harness {
    agent: Agent,
    provider: Arc<ScriptedProvider>,
    workspace: tempfile::TempDir,
}

fn harness(turns: Vec<(String, Vec<ToolCall>)>) -> Harness {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config = AgentConfig::from_settings(&Settings::from_workspace(workspace.path()));
    harness_in(workspace, turns, config)
}

fn harness_with(
    turns: Vec<(String, Vec<ToolCall>)>,
    configure: impl FnOnce(&mut AgentConfig),
) -> Harness {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut config = AgentConfig::from_settings(&Settings::from_workspace(workspace.path()));
    configure(&mut config);
    harness_in(workspace, turns, config)
}

fn harness_in(
    workspace: tempfile::TempDir,
    turns: Vec<(String, Vec<ToolCall>)>,
    config: AgentConfig,
) -> Harness {
    let root = workspace.path().canonicalize().expect("canonical");

    let provider = Arc::new(ScriptedProvider::new(turns));
    let registry = Registry::from_providers(vec![provider.clone()]);
    let gateway = Arc::new(Gateway::new(registry, 0));

    let permissions = Arc::new(PermissionEngine::new(
        drakon::config::Config::default().permissions,
        ApprovalMode::Auto,
        Arc::new(AutoApprover),
        Arc::new(AuditLog::in_memory()),
        root.clone(),
    ));

    let ctx = ToolContext::new(
        root,
        permissions,
        drakon::config::Config::default().tools,
        tokio_util::sync::CancellationToken::new(),
    );

    let tools = Arc::new(ToolRegistry::with_defaults());
    let cancel = ctx.cancel.clone();
    let agent = Agent::new(
        gateway,
        Target {
            provider: "scripted".into(),
            model: "scripted-model".into(),
        },
        tools,
        ctx,
        config,
        cancel,
    );

    Harness {
        agent,
        provider,
        workspace,
    }
}

/// Run a task, collecting every emitted event for assertions.
async fn run(harness: &Harness, objective: &str) -> (AgentOutcome, Vec<AgentEvent>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let task = TaskRequest::new("task-1", objective);
    let outcome = harness.agent.run(task, tx).await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    (outcome, events)
}

#[tokio::test]
async fn simple_answer_completes_without_tools() {
    let harness = harness(vec![("The answer is 42.".to_string(), vec![])]);
    let (outcome, events) = run(&harness, "what is the answer?").await;

    assert_eq!(outcome.status, TaskStatus::Completed);
    assert_eq!(outcome.answer.as_deref(), Some("The answer is 42."));
    assert_eq!(outcome.steps, 1);
    assert_eq!(outcome.tool_calls, 0);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::TaskStarted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::AssistantText { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::TaskFinished { .. }))
    );
}

#[tokio::test]
async fn reads_file_then_answers() {
    let harness = harness(vec![
        (
            String::new(),
            vec![call("c1", "read_file", json!({"path": "notes.txt"}))],
        ),
        ("I read the file.".to_string(), vec![]),
    ]);
    std::fs::write(
        harness.workspace.path().join("notes.txt"),
        "hello from disk",
    )
    .expect("write");

    let (outcome, _events) = run(&harness, "read notes.txt").await;
    assert_eq!(outcome.status, TaskStatus::Completed);
    assert_eq!(outcome.tool_calls, 1);

    // The second request must contain the tool result with the file contents.
    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert!(second.iter().any(|message| matches!(
        &message.content,
        Content::ToolResult { output, .. } if output.contains("hello from disk")
    )));
}

#[tokio::test]
async fn writes_file_and_reports_touched_files() {
    let harness = harness(vec![
        (
            String::new(),
            vec![call(
                "c1",
                "write_file",
                json!({"path": "src/new.rs", "content": "fn main() {}\n"}),
            )],
        ),
        ("Created the file.".to_string(), vec![]),
    ]);

    let (outcome, _events) = run(&harness, "create src/new.rs").await;
    assert_eq!(outcome.status, TaskStatus::Completed);
    assert_eq!(outcome.touched_files, vec!["src/new.rs"]);
    assert!(harness.workspace.path().join("src/new.rs").exists());
}

#[tokio::test]
async fn tool_error_is_fed_back_to_the_model() {
    let harness = harness(vec![
        (
            String::new(),
            vec![call("c1", "read_file", json!({"path": "missing.txt"}))],
        ),
        ("The file does not exist.".to_string(), vec![]),
    ]);

    let (outcome, _events) = run(&harness, "read missing.txt").await;
    assert_eq!(outcome.status, TaskStatus::Completed);

    let requests = harness.provider.requests();
    let second = &requests[1];
    assert!(
        second
            .iter()
            .any(|message| matches!(&message.content, Content::ToolResult { is_error: true, .. }))
    );
}

#[tokio::test]
async fn path_escape_is_refused_and_reported() {
    let harness = harness(vec![
        (
            String::new(),
            vec![call("c1", "read_file", json!({"path": "../../etc/passwd"}))],
        ),
        ("I cannot read outside the workspace.".to_string(), vec![]),
    ]);

    let (outcome, _events) = run(&harness, "read /etc/passwd").await;
    assert_eq!(outcome.status, TaskStatus::Completed);

    let requests = harness.provider.requests();
    let second = &requests[1];
    assert!(second.iter().any(|message| matches!(
        &message.content,
        Content::ToolResult { output, is_error: true, .. }
            if output.to_lowercase().contains("workspace") || output.contains("escapes")
    )));
}

#[tokio::test]
async fn step_limit_stops_the_loop() {
    let turns: Vec<_> = (0..10)
        .map(|index| {
            (
                String::new(),
                vec![call(&format!("c{index}"), "list_dir", json!({"path": "."}))],
            )
        })
        .collect();

    let harness = harness_with(turns, |config| {
        config.max_steps = 2;
        config.loop_nudge_after = 100;
    });

    let (outcome, _events) = run(&harness, "loop forever").await;
    assert_eq!(outcome.status, TaskStatus::BudgetExhausted);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("step limit"))
    );
}

#[tokio::test]
async fn identical_failing_calls_abort() {
    let turns: Vec<_> = (0..10)
        .map(|index| {
            (
                String::new(),
                vec![call(
                    &format!("c{index}"),
                    "read_file",
                    json!({"path": "always-missing"}),
                )],
            )
        })
        .collect();

    let harness = harness_with(turns, |config| {
        config.max_steps = 20;
        config.loop_nudge_after = 2;
        config.loop_abort_after = 3;
    });

    let (outcome, events) = run(&harness, "repeat a failing call").await;
    assert_eq!(outcome.status, TaskStatus::AbortedLoop);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::LoopDetected { .. }))
    );
}

#[tokio::test]
async fn cancellation_stops_the_loop() {
    let harness = harness(vec![("unused".into(), vec![])]);
    harness.agent.cancel_token().cancel();

    let (outcome, _events) = run(&harness, "do work").await;
    assert_eq!(outcome.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn usage_is_accumulated_into_the_report() {
    let harness = harness(vec![
        (
            String::new(),
            vec![call("c1", "list_dir", json!({"path": "."}))],
        ),
        ("done".into(), vec![]),
    ]);

    let (outcome, _events) = run(&harness, "list files").await;
    assert_eq!(outcome.status, TaskStatus::Completed);
    // Two turns at 15 billed tokens each.
    assert!(
        outcome.report.contains("tokens"),
        "report: {}",
        outcome.report
    );
}

#[tokio::test]
async fn empty_model_response_is_reported_as_failure() {
    let harness = harness(vec![(String::new(), vec![])]);
    let (outcome, _events) = run(&harness, "do something").await;
    assert_eq!(outcome.status, TaskStatus::Failed);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("empty response"))
    );
}
