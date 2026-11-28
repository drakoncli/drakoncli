# AGENTS.md — DRAKON CLI

## Project Identity

**Project:** DRAKON CLI  
**Repository:** https://github.com/drakoncli/drakoncli  
**Language:** Rust  
**Edition:** 2024  
**License:** GPL-3.0-only

DRAKON is an autonomous, extensible, terminal-native AI coding agent.

Its goal is to provide an intelligent engineering agent capable of understanding codebases, planning work, modifying code, executing tools, delegating tasks, testing changes, and learning project context across sessions.

This is a real software engineering project. Prioritize working functionality over architectural appearance.

---

## 1. Core Principles

Every agent working on DRAKON must follow these principles:

1. **Implementation over promises** — build functional features, not mock implementations.
2. **Adaptive autonomy** — dynamically determine the best workflow for each task.
3. **Modularity without overengineering** — separate responsibilities without creating unnecessary abstractions.
4. **Resource efficiency** — minimize memory consumption, CPU overhead, and unnecessary background processes.
5. **Security by design** — enforce permissions in application code.
6. **Model independence** — avoid coupling core functionality to a specific provider.
7. **Verifiable results** — test and verify changes before declaring completion.
8. **Maintainability** — write code that other developers and agents can understand.

## 2. Technology Stack

Preferred technologies:

| Area | Technology |
|---|---|
| Language | Rust stable |
| Async runtime | Tokio |
| CLI | Clap |
| TUI | Ratatui + Crossterm |
| Serialization | Serde |
| Configuration | TOML |
| Database | SQLite + FTS5 |
| HTTP | Reqwest |
| Logging | Tracing |
| Code parsing | Tree-sitter |
| Browser automation | Chromium CDP |

Do not introduce additional dependencies without a clear technical reason.

Avoid mandatory Node.js or Python runtime dependencies.

## 3. Architecture Guidelines

Build DRAKON as a modular Rust application.

Do not create workspace crates prematurely. Extract modules into independent crates only when there is a concrete architectural or compilation benefit.

Keep clear boundaries between:

- CLI and application entry point.
- Terminal UI.
- Agent runtime.
- Model providers.
- Tool execution.
- Permission management.
- Memory and persistence.
- Multi-agent orchestration.
- Browser automation.
- Configuration and shared types.

Dependencies should flow through explicit interfaces.

Avoid circular dependencies and global mutable state.

## 4. Agent Runtime

DRAKON must use an adaptive agent loop rather than a hardcoded plan-execute sequence.

The runtime should be able to:

- Understand user intent.
- Explore relevant project files.
- Build or revise a plan when necessary.
- Select tools dynamically.
- Execute actions.
- Inspect tool results.
- Detect errors and recover.
- Verify modifications.
- Delegate suitable tasks.
- Stop when the objective is satisfied.

Implement safeguards against infinite loops, excessive token usage, uncontrolled tool execution, and unnecessary delegation.

Simple tasks should not trigger unnecessary planning or multiple agents.

## 5. Model Provider Guidelines

Support a unified provider interface for:

- OpenAI.
- Anthropic.
- Google Gemini.
- DeepSeek.
- Ollama.
- OpenAI-compatible endpoints.

Provider implementations must support the capabilities they actually advertise.

Requirements:

- Streaming.
- Tool calling.
- Configurable endpoints.
- Timeouts and cancellation.
- Structured errors.
- Retry policies.
- Capability detection.

Never hardcode API keys or commit credentials.

Never assume all providers implement identical tool-calling or streaming behavior.

## 6. Tool Execution and Security

All tools must be registered through a controlled runtime.

Every tool must define:

- Unique identifier.
- Description.
- Typed input schema.
- Execution implementation.
- Structured result.
- Permission requirements.
- Timeout and cancellation behavior.

Security requirements:

- Restrict filesystem operations to authorized workspaces.
- Validate paths before accessing files.
- Enforce shell command policies in code.
- Require approval for destructive or sensitive operations.
- Control network access.
- Keep execution logs.
- Never silently bypass permission checks.

Prompt instructions are not a security boundary.

## 7. Multi-Agent System

Use specialized agents only when task complexity justifies delegation.

Potential roles:

- Explorer
- Architect
- Developer
- Debugger
- Tester
- Reviewer
- Researcher

Requirements:

- Bounded concurrency.
- Explicit task contracts.
- Shared relevant context.
- Isolated work where appropriate.
- Result validation.
- Conflict handling.
- Cancellation support.

Avoid spawning agents merely to increase activity.

## 8. Memory System

Use SQLite with FTS5 for persistent searchable memory.

Separate memory into:

- Session context.
- Project knowledge.
- Technical decisions.
- Task history.
- User preferences.

Memory must have provenance and timestamps.

Avoid indiscriminate conversation storage.

Support retrieval, updates, deduplication, and explicit deletion.

Do not treat unverified model-generated assumptions as established project facts.

## 9. Terminal User Interface

The TUI should feel like a professional coding workspace.

Prioritize:

- Streaming output.
- Markdown rendering.
- Syntax highlighting.
- Diff previews.
- Tool execution indicators.
- Agent activity.
- Approval dialogs.
- Session navigation.
- Keyboard shortcuts.
- Responsive terminal layouts.

Keep rendering efficient and avoid unnecessary redraws.

The application must remain usable without a graphical environment.

## 10. Code Quality

Rust conventions:

- Prefer explicit types and clear ownership.
- Use `Result` and structured error handling.
- Avoid unnecessary `.unwrap()` and `.expect()` in production paths.
- Avoid excessive cloning.
- Prefer borrowing when practical.
- Keep async tasks bounded.
- Avoid blocking the Tokio runtime.
- Document non-obvious behavior.
- Keep functions focused and modules cohesive.

Do not introduce abstractions without a concrete use case.

Do not leave unfinished production code disguised as completed functionality.

## 11. Testing and Verification

Before considering work complete:

1. Run `cargo fmt --check`.
2. Run `cargo check`.
3. Run relevant unit tests.
4. Run integration tests when applicable.
5. Verify important runtime behavior.
6. Review security implications.

Add tests for bug fixes and important behavior.

Never claim a test passed unless it was actually executed successfully.

If a check cannot run, explain why.

## 12. Development Workflow

For every task:

1. Inspect relevant existing files.
2. Understand current architecture.
3. Identify the smallest complete implementation.
4. Implement the feature.
5. Test it.
6. Fix regressions.
7. Update documentation if necessary.
8. Summarize changes and limitations.

Preserve working code.

Do not rewrite unrelated modules.

Do not generate large amounts of boilerplate before implementation.

Do not stop after writing a roadmap when implementation is requested.

## 13. Resource Constraints

DRAKON should remain practical on machines with approximately 8 GB RAM.

Prioritize:

- Lazy initialization.
- Bounded concurrency.
- Streaming instead of unnecessary buffering.
- Efficient context management.
- Limited background tasks.
- Reusable HTTP clients.
- Controlled database connections.
- Avoiding unnecessary model requests.

Do not load large models locally unless explicitly configured.

## 14. Documentation

Keep documentation accurate and synchronized with implementation.

Document:

- Architecture decisions.
- Configuration options.
- Provider requirements.
- Tool permissions.
- CLI commands.
- Development instructions.
- Known limitations.

Do not document planned features as implemented features.

## 15. Agent Conduct

When working on DRAKON:

- Be autonomous within the authorized project workspace.
- Do not ask unnecessary questions.
- Make reasonable engineering decisions.
- Explain significant architectural decisions briefly.
- Report blockers honestly.
- Never fabricate test results.
- Never silently remove existing functionality.
- Request approval for destructive or external operations.

## Final Rule

**Build DRAKON as a reliable engineering tool, not a collection of impressive-looking features.**

Working code, security, resource efficiency, and verified behavior always take priority over feature count.
