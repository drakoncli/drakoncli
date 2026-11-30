# DRAKON CLI

DRAKON is a Rust terminal coding agent. It streams model responses, invokes
workspace tools through a bounded agent loop, applies permission checks to
sensitive operations, and can retain searchable project memory between runs.

> **Development status:** DRAKON is early-stage software and is not recommended
> for production use. Review tool actions and permission settings before using
> it on important repositories.

## What is implemented

- Interactive terminal UI (TUI) and a non-interactive task runner.
- OpenAI-compatible, Anthropic, Gemini, and Ollama provider adapters, with
  streaming, timeouts, retries, and conservative pre-output fallback.
- File read/write/edit, directory, glob, grep, shell, Git, and HTTP fetch tools.
- Workspace path checks, protected-path and command rules, approval prompts,
  cancellation, execution limits, and an audit log.
- SQLite/FTS5 project memory with search and task recall.
- Optional bounded sub-agent delegation in the TUI.

Browser automation is not currently connected to the runtime. The `browser`
configuration section is reserved, and the MCP, hook, and skill modules are not
loaded by the CLI. TUI conversation sessions are in-memory and do not persist
across process restarts.

## Requirements

- Rust stable (Rust 1.85 or newer) and Cargo.
- Credentials for a hosted provider, or a running local Ollama service.
- `git` and `rg` are useful workspace tools. `drakon doctor` reports whether
  they and Chromium are installed; Chromium is not currently used for browser
  automation.

## Build and install

From a checkout:

```sh
cargo build --release
```

To install the `drakon` executable with Cargo:

```sh
cargo install --path .
```

For development:

```sh
cargo run -- --help
cargo test
cargo fmt --check
cargo check
```

## Quick start

Create the default user configuration and run the provider setup:

```sh
drakon init
drakon configure
```

The setup prompts for a configured provider, API base URL, default model, and
the name of the environment variable that will hold its credential. It saves
the provider selection and configuration, but never asks for or stores the
credential itself. Set the credential in your shell, for example:

```sh
export OPENAI_API_KEY=...
drakon doctor
drakon run "Explain the structure of this codebase"
```

For a local Ollama service, select `ollama`; no API key is required. `drakon
configure` can also create the default configuration file when one does not yet
exist. It requires an interactive terminal.

## Providers and models

The default configuration includes these provider profiles:

| Profile | Protocol | Default model | Credential environment variable |
|---|---|---|---|
| `openai` | OpenAI-compatible | `gpt-4o` | `OPENAI_API_KEY` |
| `anthropic` | Anthropic | `claude-sonnet-4-20250514` | `ANTHROPIC_API_KEY` |
| `deepseek` | OpenAI-compatible | `deepseek-chat` | `DEEPSEEK_API_KEY` |
| `gemini` | Gemini | `gemini-2.0-flash` | `GEMINI_API_KEY` |
| `ollama` | OpenAI-compatible local API | `qwen2.5-coder:7b` | Not required |

Use `drakon providers` to see each profile's endpoint, model, and credential
availability. The `*` marker indicates the selected provider.

To use another OpenAI-compatible service, configure the `openai` profile with
its API base URL and the environment-variable name containing its key. Provider
profiles can also be edited in the TOML file. The `kind` field accepts
`open-ai`, `anthropic`, `gemini`, or `ollama`; `open-ai` is the default.

Select a model for one invocation with the global `--model` option:

```sh
drakon --model openai/gpt-4o run "Summarize this project"
drakon --model claude-sonnet-4-20250514 run "Review this module"
```

A model may be written as `provider/model` or as a bare model name advertised
by a configured profile. In the TUI, `/model` opens a searchable selector; use
`/model provider/model` to switch directly. A successful TUI model switch is
saved to an existing user configuration; without a config file it applies to
the current process only.

Target resolution prefers `general.model` when it names `provider/model`, then
a concrete `general.provider`, then a configured profile advertising the bare
model name, and finally a credential-ready provider (or Ollama).

## Command reference

Run `drakon --help` or `drakon <command> --help` for the installed version's
complete argument help.

| Command | Description |
|---|---|
| `drakon` | Start the TUI. |
| `drakon run [TASK...]` | Start the TUI, optionally submitting an initial task. |
| `drakon --non-interactive run TASK...` | Run a task in the terminal without the TUI. |
| `drakon init` | Write the default config; refuses to overwrite an existing file. |
| `drakon configure` | Interactively select and configure a provider profile. |
| `drakon doctor` | Report config, workspace, provider, and common tool status. |
| `drakon providers` | List configured provider profiles and credential status. |
| `drakon config path` | Print the config file path. |
| `drakon config show` | Print the effective config as TOML. |
| `drakon memory search QUERY` | Search this workspace's stored memory. |
| `drakon memory list [--limit N]` | List recent entries (default limit: 20). |
| `drakon memory forget ID` | Delete one memory entry for this workspace. |

Examples:

```sh
drakon run "Find and explain the authentication flow"
drakon --non-interactive run "List the top-level modules"
drakon --config ./drakon.toml --workspace ./project run "Review the tests"
drakon memory search "database schema"
```

Global options:

| Option | Description |
|---|---|
| `--config FILE` | Use an explicit TOML configuration file. |
| `--workspace DIR` | Set the workspace root (must exist). |
| `--model MODEL` | Override the configured model for this invocation. |
| `--non-interactive` | Disable the TUI; approval-required actions are denied. |
| `-v`, `-vv`, ... | Increase log verbosity. Logs are written to stderr. |

Without a task, `drakon run` opens an empty TUI session. In non-interactive
mode, a task is required. Non-interactive task runs return exit code `0` on
completion, `130` on cancellation, and `1` for other unsuccessful outcomes.

## TUI controls

| Key | Action |
|---|---|
| `Enter` | Submit the prompt or run the selected command. |
| `Shift+Enter` / `Alt+Enter` | Insert a newline. |
| `Tab` | Complete a command or accept an autocomplete candidate. |
| `/` at the start of an empty prompt | Open the command palette. |
| `Up` / `Down` | Move through completion choices or prompt history. |
| `PageUp` / `PageDown` | Scroll the conversation. |
| `Ctrl+B` | Toggle the Activity panel. |
| `Ctrl+N` | Start a new in-memory session. |
| `Ctrl+P` / `Ctrl+Left` | Switch to the previous session. |
| `Ctrl+Right` | Switch to the next session. |
| `Ctrl+C` | Cancel a running task; press again to exit. |
| `Esc` | Close the current selector or autocomplete. |

Slash commands:

| Command | Action |
|---|---|
| `/help` | Show commands and shortcuts. |
| `/new` | Start a new session. |
| `/sessions [N]` | List sessions or switch to session number `N`. |
| `/clear` | Clear the current conversation view when idle. |
| `/activity` | Toggle the Activity panel. |
| `/providers` | Show configured providers and credential status. |
| `/model [provider/model]` | Open the model selector or switch directly. |
| `/memory [QUERY]` | Show recent memory or search for `QUERY`. |
| `/cancel` | Cancel the running task. |
| `/quit`, `/exit` | Exit the TUI. |

Approval dialogs accept `y` or `Enter` to approve and `n` or `Esc` to deny.

## Built-in tools

The agent can select tools based on the task:

- **Workspace files:** `read_file`, `write_file`, `edit_file`, `list_dir`,
  `create_dir`, and `move_path`.
- **Search:** `glob` for paths and `grep` for file contents.
- **Shell and Git:** `shell`, `apply_patch`, `git_status`, `git_diff`,
  `git_log`, and `git_commit`.
- **HTTP:** `fetch_url` fetches HTTP(S) text and converts HTML to readable text;
  it does not operate a browser.

File and search results are size-limited. Search respects `.gitignore` by
default. Shell commands run through `sh -c` in the workspace and are subject to
the permission policy. Tool execution has timeouts and cancellation.

## Configuration

The default configuration is stored outside the project tree. Use
`drakon config path` to locate it, or pass `--config FILE` to use another file.
`drakon init` writes a complete default configuration; `drakon config show`
prints the effective configuration.

A minimal single-provider example:

```toml
[general]
provider = "openai"
model = "openai/gpt-4o"
approval_mode = "on-request"
instructions = ["AGENTS.md", "DRAKON.md"]

[providers.openai]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
default_model = "gpt-4o"
models = ["gpt-4o", "gpt-4o-mini"]
```

Most configuration values not supplied in a file use their defaults, and
unknown keys are rejected. A hand-written config must still define at least
one `[providers.NAME]` profile. Important sections and defaults:

| Section | Setting | Default | Purpose |
|---|---|---:|---|
| `general` | `provider` | `"auto"` | Explicit provider profile or automatic selection. |
| `general` | `model` | `""` | `provider/model` or a bare model name. |
| `general` | `approval_mode` | `"on-request"` | Global approval behavior: `auto`, `on-request`, or `strict`. |
| `general` | `workspace` | current directory | Default workspace root. |
| `general` | `instructions` | `["AGENTS.md", "DRAKON.md"]` | Default workspace instruction files added to the prompt when present; custom paths are not currently applied by the runtime. |
| `agent` | `max_steps` | `80` | Maximum model/tool turns per task. |
| `agent` | `max_parallel_agents` | `3` | Maximum concurrent delegated agents. |
| `agent` | `max_tool_calls` | `200` | Maximum tool calls per task. |
| `agent` | `max_output_tokens` | `8192` | Requested output-token limit per model response. |
| `agent` | `context_budget_tokens` | `96000` | Soft conversation budget before context compaction. |
| `agent` | `temperature` | `0.2` | Sampling temperature (validated from `0.0` to `2.0`). |
| `agent` | `delegation` | `true` | Enable TUI sub-agent delegation. |
| `ui` | `theme` | `"dark"` | TUI theme name. |
| `ui` | `show_timestamps` | `true` | Display timestamps in the TUI. |
| `ui` | `mouse` | `true` | Enable mouse capture. |
| `ui` | `tool_output_lines` | `12` | Lines of tool output shown before collapsing. |
| `memory` | `enabled` | `true` | Enable persistent project memory. |
| `memory` | `path` | application data directory | Optional SQLite database path. |
| `memory` | `retention_days` | `90` | Retention for task records; `0` disables pruning. |
| `memory` | `max_recall` | `8` | Maximum recalled entries added to a task prompt. |
| `tools` | `timeout_secs` | `120` | Default tool timeout. |
| `tools` | `max_output_bytes` | `262144` | Maximum output retained from a tool call. |
| `tools` | `max_file_bytes` | `4194304` | Maximum file size the read tool opens. |
| `tools` | `respect_gitignore` | `true` | Respect ignore rules during file search. |

Each `[providers.NAME]` profile has a protocol `kind`, `base_url`,
`api_key_env`, `default_model`, known `models`, `timeout_secs` (default `120`),
`max_retries` (default `3`), optional extra `headers`, and capability flags
`tool_calls` and `usage`. The credential value is read from the named
environment variable at runtime; it is not stored in TOML.

The `[permissions]` section controls `write`, `write_outside_workspace`,
`shell`, `allow_commands`, `deny_commands`, `network`, `git_write`, `deny_paths`,
and `audit_log`. Defaults are `write = "allow"`,
`write_outside_workspace = false`, `shell = "ask"`, `network = "ask"`, and
`git_write = "ask"`. The default allow-list includes common Rust build tools,
read-only Git commands, and basic file/search commands. The deny-list blocks
selected destructive commands; it is checked before the allow-list. Default
protected paths include `.git/objects/**`, `.env`, `.env.local`, `id_rsa`, and
`id_ed25519`. The audit log path defaults to the application state directory.
See [Permissions and safety](#permissions-and-safety) for behavior.

The initial shell allow-list and deny-list are:

```toml
[permissions]
allow_commands = [
  "cargo *", "rustc *", "rustfmt *",
  "git status*", "git diff*", "git log*", "git show*",
  "ls *", "pwd", "cat *", "head *", "tail *", "wc *",
  "rg *", "grep *", "find *", "echo *"
]
deny_commands = [
  "rm -rf /*", "rm -rf ~*", ":(){*", "shutdown*",
  "reboot*", "mkfs*", "dd if=*of=/dev/*"
]
deny_paths = [
  ".git/objects/**", ".env", ".env.local", "id_rsa", "id_ed25519"
]
```

The `[browser]` section currently has settings for `enabled`, `executable`,
`args`, `startup_timeout_secs`, and `timeout_secs` (defaults: `true`, unset,
`["--headless=new"]`, `15`, and `30` respectively), but browser automation is
not yet connected to the CLI. The `tools.delegation` setting is also present
in the schema but is not currently used; TUI delegation is controlled by
`agent.delegation`.

### Environment overrides

| Variable | Effect |
|---|---|
| `DRAKON_MODEL` | Override `general.model`. |
| `DRAKON_PROVIDER` | Override `general.provider`. |
| `DRAKON_APPROVAL` | Override `general.approval_mode` (`auto`, `on-request`, or `strict`). |
| `OPENAI_BASE_URL` | Override the `openai` profile's base URL. |
| Provider credential variable | Supplies the secret named by that profile's `api_key_env`. |

CLI `--model` overrides the model for that invocation. Do not put API keys in
project files, command-line arguments, TOML configuration, or custom provider
headers.

## Permissions and safety

Every tool call goes through the permission engine. The configured capability
level (`allow`, `ask`, or `deny`) and global approval mode determine whether the
operation proceeds:

- The default global mode is `on-request`.
- Workspace writes default to `allow`; writes outside the workspace are
  disabled by default.
- Shell, network, and Git-mutating operations default to `ask`.
- `auto` turns `ask` into `allow`; `strict` turns `ask` into `deny`. Neither
  mode overrides an explicit `deny`.
- Shell deny-list patterns take precedence over allow-list patterns.
- Protected paths are refused even if the global mode is `auto`.
- Approval decisions are written to the audit log.
- In non-interactive mode, any action requiring approval is denied.

The default protected paths include `.git/objects/**`, `.env`, `.env.local`,
`id_rsa`, and `id_ed25519`. Configure `permissions.deny_paths` and the command
allow/deny lists for the needs of your workspace. Review `drakon config show`
before changing policies; permissive settings can allow consequential actions.

## Memory and local data

Memory is stored in SQLite with FTS5, outside the project tree by default, and
scoped to the canonical workspace path. During a task, relevant entries may be
added to the model context. Task outcomes are recorded for later recall;
`drakon memory search`, `list`, and `forget` manage stored entries. Memory can
be disabled with `memory.enabled = false` or relocated with `memory.path`.
Entries are categorized as project facts, decisions, tasks, preferences, or
constraints; recall prioritizes preferences and constraints over older task
records.

The tool audit log is also stored outside the project by default. Configuration,
memory, and audit-log locations can vary by operating system; use
`drakon config path` for the active config location. The `--workspace` option
sets the workspace for a command without changing the saved default.

## Project layout

```text
src/
├── agent/          # Adaptive runtime, context, budgets, and loop guard
├── config.rs       # TOML schema, defaults, loading, and validation
├── commands.rs     # CLI command implementations
├── extensions/     # Experimental hooks, MCP, and skill components
├── llm/            # Provider interface, adapters, streaming, and gateway
├── memory/         # SQLite storage, search, recall, and memory types
├── orchestration/  # Bounded sub-agent delegation
├── security/       # Permission engine, path checks, and audit log
├── tools/          # File, search, shell, Git, and HTTP tools
├── tui/            # Terminal interface, state, rendering, and commands
├── cli.rs          # Clap command-line definition
└── main.rs         # Binary entry point
```

## Development

```sh
cargo fmt --check
cargo check
cargo test
```

Keep provider credentials out of the repository. When changing tool behavior,
preserve workspace boundaries, permission checks, timeouts, cancellation, and
audit logging; prompt instructions are not a security boundary.

## License

DRAKON is distributed under the GNU General Public License v3.0. See
[LICENSE](LICENSE).
