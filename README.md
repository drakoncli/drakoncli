# DRAKON CLI

**An autonomous coding agent for your terminal.**

DRAKON is being built as a model-agnostic, adaptive coding agent with dynamic multi-agent orchestration, persistent project memory, browser automation, and approval checkpoints.

> Early development — the project is not ready for production use.

## Goals

- **Adaptive workflow:** plan, explore, implement, and verify based on the task instead of following a rigid pipeline.
- **Dynamic multi-agent:** delegate focused work to specialized agents when it helps.
- **Model-agnostic:** support hosted providers, OpenAI-compatible APIs, and local runtimes.
- **Persistent memory:** retain useful project context across sessions.
- **Integrated browser:** inspect and test local or remote web applications.
- **Human control:** configurable permissions, approval checkpoints, and transparent tool activity.
- **Terminal-native UX:** a responsive TUI designed for long-running agent sessions.

## Requirements

- Rust stable toolchain
- A supported model provider/API key (provider integration is planned, not implemented yet)

## Build

```sh
cargo build
cargo run -- --help
cargo test
```

## Current commands

```sh
drakon --help
drakon doctor
drakon init
drakon config path
```

## Project structure

The initial codebase is intentionally a small modular Rust application. Boundaries will be extracted into workspace crates when their APIs become concrete, avoiding a collection of empty crates.

```text
src/
├── cli.rs       # Command-line interface
├── commands.rs  # User-facing commands
├── config.rs    # Configuration schema and loading
└── main.rs      # Application entry point
```

## Development

- Keep modules small and independently testable.
- Prefer typed interfaces and explicit errors.
- Keep provider credentials out of project files and version control.
- Enforce tool permissions in runtime code, never through prompt instructions alone.

## License

DRAKON is distributed under the GNU General Public License v3.0. See [LICENSE](LICENSE).
