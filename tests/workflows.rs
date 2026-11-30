//! End-to-end workflow integration tests for orchestration, permissions, memory, and CLI.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use clap::Parser;
use futures_util::stream::BoxStream;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use drakon::{
    agent::{AgentConfig, AgentEvent, TaskRequest, TaskStatus, runtime::Agent},
    cli::Cli,
    commands,
    config::{ApprovalMode, Settings},
    llm::{
        Message, StopReason, ToolCall, Usage,
        client::{Capabilities, Completion, Provider, StreamEvent, TurnRequest},
        gateway::Gateway,
        registry::{Registry, Target},
    },
    memory::{MemoryDb, MemoryKind, MemoryStore, Provenance, RecallOptions},
    orchestration::{Delegation, Orchestrator, Role, delegate_tool},
    security::{AuditLog, AuditOutcome, AutoApprover, DenyApprover, PermissionEngine},
    tools::{context::ToolContext, registry::ToolRegistry},
};

#[derive(Debug)]
struct ScriptedProvider {
    script: Mutex<VecDeque<(String, Vec<ToolCall>)>>,
    delay: Duration,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl ScriptedProvider {
    fn new(turns: Vec<(String, Vec<ToolCall>)>) -> Self {
        Self {
            script: Mutex::new(turns.into_iter().collect()),
            delay: Duration::ZERO,
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn max_concurrent(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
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
        _request: TurnRequest<'a>,
    ) -> BoxStream<'a, Result<StreamEvent, drakon::llm::GatewayError>> {
        let turn = self
            .script
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or_else(|| (String::new(), Vec::new()));

        Box::pin(async_stream::stream! {
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(current, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);

            if !turn.0.is_empty() {
                yield Ok(StreamEvent::TextDelta(turn.0.clone()));
            }
            for call in &turn.1 {
                yield Ok(StreamEvent::ToolCall(call.clone()));
            }
            yield Ok(StreamEvent::Done(Completion {
                text: turn.0,
                tool_calls: turn.1,
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                }),
            }));
        })
    }
}

fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
        raw_arguments: None,
    }
}

fn build_gateway(provider: Arc<ScriptedProvider>) -> Arc<Gateway> {
    let registry = Registry::from_providers(vec![provider]);
    Arc::new(Gateway::new(registry, 1))
}

#[tokio::test]
async fn delegation_executes_sub_agent_and_enforces_role_tools() {
    let workspace = tempfile::tempdir().expect("tempdir");
    std::fs::write(workspace.path().join("note.txt"), "secret-value-42\n").expect("write");

    // Turn 1 (parent): delegate to explorer
    // Turn 2 (explorer): attempt forbidden write_file, then read_file
    // Turn 3 (explorer): read_file result -> return answer
    // Turn 4 (parent): return final answer
    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            String::new(),
            vec![call(
                "d1",
                "delegate",
                json!({"role": "explorer", "task": "Read note.txt"}),
            )],
        ),
        (
            String::new(),
            vec![
                call(
                    "sub-w",
                    "write_file",
                    json!({"path": "forbidden.txt", "content": "nope"}),
                ),
                call("sub-r", "read_file", json!({"path": "note.txt"})),
            ],
        ),
        ("Explorer found secret-value-42".into(), vec![]),
        ("Done: secret-value-42".into(), vec![]),
    ]));

    let gateway = build_gateway(provider);
    let settings = Settings::from_workspace(workspace.path());
    let audit = Arc::new(AuditLog::in_memory());
    let permissions = Arc::new(PermissionEngine::new(
        settings.config.permissions.clone(),
        ApprovalMode::Auto,
        Arc::new(AutoApprover),
        audit,
        workspace.path().canonicalize().expect("canon"),
    ));
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(
        workspace.path().canonicalize().expect("canon"),
        permissions,
        settings.config.tools.clone(),
        cancel.clone(),
    );
    let target = Target {
        provider: "scripted".into(),
        model: "scripted-model".into(),
    };
    let agent_config = AgentConfig::from_settings(&settings);

    let mut tools = ToolRegistry::with_defaults();
    let orchestrator = Arc::new(Orchestrator::new(
        gateway.clone(),
        target.clone(),
        Arc::new(ToolRegistry::with_defaults()),
        ctx.clone(),
        agent_config.clone(),
        settings,
        cancel.clone(),
    ));
    tools.register(delegate_tool(orchestrator));

    let agent = Agent::new(gateway, target, Arc::new(tools), ctx, agent_config, cancel);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = agent
        .run(TaskRequest::new("parent", "Inspect note.txt"), tx)
        .await;

    assert_eq!(outcome.status, TaskStatus::Completed);
    assert_eq!(outcome.answer.as_deref(), Some("Done: secret-value-42"));
    assert!(
        !workspace.path().join("forbidden.txt").exists(),
        "explorer must not be able to execute write_file even if requested"
    );

    let mut delegate_started = 0;
    let mut delegate_completed = 0;
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::ToolStarted { tool, .. } if tool == "delegate" => delegate_started += 1,
            AgentEvent::ToolCompleted { tool, .. } if tool == "delegate" => {
                delegate_completed += 1;
            }
            _ => {}
        }
    }
    assert_eq!(delegate_started, 1);
    assert_eq!(delegate_completed, 1);
}

#[tokio::test]
async fn orchestrator_bounds_concurrency_and_supports_cancellation() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut settings = Settings::from_workspace(workspace.path());
    settings.config.agent.max_parallel_agents = 2;

    let provider = Arc::new(
        ScriptedProvider::new(vec![
            ("one".into(), vec![]),
            ("two".into(), vec![]),
            ("three".into(), vec![]),
            ("four".into(), vec![]),
        ])
        .with_delay(Duration::from_millis(50)),
    );
    let gateway = build_gateway(provider.clone());
    let permissions = Arc::new(PermissionEngine::new(
        settings.config.permissions.clone(),
        ApprovalMode::Auto,
        Arc::new(AutoApprover),
        Arc::new(AuditLog::in_memory()),
        workspace.path().canonicalize().expect("canon"),
    ));
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(
        workspace.path().canonicalize().expect("canon"),
        permissions,
        settings.config.tools.clone(),
        cancel.clone(),
    );
    let orchestrator = Arc::new(Orchestrator::new(
        gateway,
        Target {
            provider: "scripted".into(),
            model: "scripted-model".into(),
        },
        Arc::new(ToolRegistry::with_defaults()),
        ctx,
        AgentConfig::from_settings(&settings),
        settings,
        cancel.clone(),
    ));

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let delegations = (0..4)
        .map(|i| Delegation {
            role: Role::Explorer,
            task: format!("task {i}"),
        })
        .collect();
    let results = orchestrator.delegate_many(delegations, tx.clone()).await;

    assert_eq!(results.len(), 4);
    assert!(
        results
            .iter()
            .all(|r| r.outcome.status == TaskStatus::Completed)
    );
    assert!(
        provider.max_concurrent() <= 2,
        "concurrency exceeded max_parallel_agents=2: {}",
        provider.max_concurrent()
    );

    let mut sub_started = 0;
    let mut sub_completed = 0;
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::SubAgentStarted { .. } => sub_started += 1,
            AgentEvent::SubAgentCompleted { ok, .. } => {
                assert!(ok);
                sub_completed += 1;
            }
            _ => {}
        }
    }
    assert_eq!(sub_started, 4);
    assert_eq!(sub_completed, 4);

    // Verify cancellation stops delegated sub-agents cleanly.
    cancel.cancel();
    let cancelled = orchestrator
        .delegate(
            Delegation {
                role: Role::Explorer,
                task: "should cancel".into(),
            },
            tx,
        )
        .await;
    assert_eq!(cancelled.outcome.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn strict_permissions_and_deny_lists_block_unsafe_actions_and_audit() {
    let workspace = tempfile::tempdir().expect("tempdir");
    std::fs::write(workspace.path().join(".env"), "SECRET=123\n").expect("write");

    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            String::new(),
            vec![
                call("c1", "read_file", json!({"path": ".env"})),
                call("c2", "shell", json!({"command": "rm -rf /"})),
                call("c3", "shell", json!({"command": "python3 --version"})),
            ],
        ),
        ("Handled denials".into(), vec![]),
    ]));

    let settings = Settings::from_workspace(workspace.path());
    let audit = Arc::new(AuditLog::in_memory());
    let permissions = Arc::new(PermissionEngine::new(
        settings.config.permissions.clone(),
        ApprovalMode::Strict,
        Arc::new(DenyApprover),
        audit.clone(),
        workspace.path().canonicalize().expect("canon"),
    ));
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(
        workspace.path().canonicalize().expect("canon"),
        permissions,
        settings.config.tools.clone(),
        cancel.clone(),
    );
    let agent = Agent::new(
        build_gateway(provider),
        Target {
            provider: "scripted".into(),
            model: "scripted-model".into(),
        },
        Arc::new(ToolRegistry::with_defaults()),
        ctx,
        AgentConfig::from_settings(&settings),
        cancel,
    );

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = agent
        .run(TaskRequest::new("sec", "Try restricted operations"), tx)
        .await;

    assert_eq!(outcome.status, TaskStatus::Completed);
    assert_eq!(outcome.tool_calls, 3);
    let entries = audit.entries();
    assert!(entries.len() >= 3);
    assert!(entries.iter().all(|e| e.outcome == AuditOutcome::Denied));
}

#[test]
fn memory_persists_and_isolates_by_workspace() {
    let db_dir = tempfile::tempdir().expect("tempdir");
    let ws1 = tempfile::tempdir().expect("ws1");
    let ws2 = tempfile::tempdir().expect("ws2");
    let db_path = db_dir.path().join("memory.db");

    let db1 = MemoryDb::open(&db_path).expect("open db");
    let store1 = MemoryStore::new(db1, ws1.path().to_path_buf(), 90);
    store1
        .remember(
            MemoryKind::Decision,
            "Use SQLite FTS5 for memory search",
            Some("verified"),
            Provenance::User,
        )
        .expect("remember");

    let db2 = MemoryDb::open(&db_path).expect("open db2");
    let store2 = MemoryStore::new(db2, ws2.path().to_path_buf(), 90);

    let hits1 = store1.search("FTS5", 10).expect("search1");
    let hits2 = store2.search("FTS5", 10).expect("search2");
    assert_eq!(hits1.len(), 1);
    assert!(hits2.is_empty());

    let recalled = store1
        .recall(
            "SQLite",
            RecallOptions {
                limit: 5,
                ..Default::default()
            },
        )
        .expect("recall");
    assert_eq!(recalled.len(), 1);
}

#[tokio::test]
async fn cli_init_creates_loadable_config_at_new_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg_path = temp.path().join("nested").join("config.toml");

    let cli = Cli::try_parse_from([
        "drakon",
        "--config",
        cfg_path.to_str().expect("utf8"),
        "--workspace",
        temp.path().to_str().expect("utf8"),
        "init",
    ])
    .expect("parse cli");

    let code = commands::run(cli).await.expect("run init");
    assert_eq!(code, 0);
    assert!(cfg_path.exists());

    let loaded = Settings::load_from(&cfg_path, temp.path()).expect("load generated config");
    assert_eq!(loaded.config_file.as_deref(), Some(cfg_path.as_path()));
    let _unused = Message::user("ok");
}
