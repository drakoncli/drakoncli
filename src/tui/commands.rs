//! Typed slash command parsing and execution for the DRAKON TUI.
//!
//! Keeps command parsing, validation, and execution separate from terminal I/O
//! and rendering.

use tokio_util::sync::CancellationToken;

use crate::{
    config::{ProviderKind, Settings},
    llm::Registry,
    memory::{MemoryDb, MemoryStore},
    paths,
};

use super::state::{AppState, ConnectionStatus, ModelEntry, NoticeLevel, SLASH_COMMANDS};

/// Typed representation of every TUI slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCmd {
    Help,
    New,
    Sessions(Option<usize>),
    Clear,
    Activity,
    Providers,
    Model(Option<String>),
    Memory(Option<String>),
    Cancel,
    Quit,
}

/// Explicit result of executing a slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    Handled,
    OpenModelSelector,
    Quit,
}

/// Parse and validate a raw slash command line (e.g. `"/sessions 2"`).
pub fn parse_slash_command(raw: &str) -> Result<SlashCmd, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return Err("slash commands must start with `/`".to_string());
    }
    if trimmed.contains('\n') {
        return Err("slash commands must be a single line".to_string());
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());

    match name {
        "/help" => reject_extra_arg(name, arg, SlashCmd::Help),
        "/new" => reject_extra_arg(name, arg, SlashCmd::New),
        "/sessions" => match arg {
            None => Ok(SlashCmd::Sessions(None)),
            Some(s) => match s.parse::<usize>() {
                Ok(n) if n >= 1 => Ok(SlashCmd::Sessions(Some(n))),
                _ => Err("usage: /sessions [session-number >= 1]".to_string()),
            },
        },
        "/clear" => reject_extra_arg(name, arg, SlashCmd::Clear),
        "/activity" => reject_extra_arg(name, arg, SlashCmd::Activity),
        "/providers" => reject_extra_arg(name, arg, SlashCmd::Providers),
        "/model" => Ok(SlashCmd::Model(arg.map(ToString::to_string))),
        "/memory" => Ok(SlashCmd::Memory(arg.map(ToString::to_string))),
        "/cancel" => reject_extra_arg(name, arg, SlashCmd::Cancel),
        "/quit" | "/exit" => reject_extra_arg(name, arg, SlashCmd::Quit),
        other => Err(format!("unknown command `{other}`; try /help")),
    }
}

fn reject_extra_arg(name: &str, arg: Option<&str>, cmd: SlashCmd) -> Result<SlashCmd, String> {
    if let Some(extra) = arg {
        Err(format!("`{name}` does not take arguments (got `{extra}`)"))
    } else {
        Ok(cmd)
    }
}

/// Build the list of selectable models from configured providers and any
/// runtime-registered providers (such as custom test providers).
pub fn build_model_entries(
    settings: &Settings,
    registry: &Registry,
    active_provider: &str,
    active_model: &str,
) -> Vec<ModelEntry> {
    let mut entries = Vec::new();

    for (provider_name, cfg) in &settings.config.providers {
        let (available, status_label) = provider_availability(provider_name, cfg, registry);
        let mut seen = Vec::new();
        if !cfg.default_model.is_empty() {
            seen.push(cfg.default_model.clone());
        }
        for m in &cfg.models {
            if !seen.contains(m) {
                seen.push(m.clone());
            }
        }
        if provider_name == active_provider
            && !active_model.is_empty()
            && !seen.iter().any(|m| m == active_model)
        {
            seen.push(active_model.to_string());
        }

        for model_id in seen {
            let is_default = model_id == cfg.default_model;
            let display_name = if is_default {
                format!("{model_id} (default)")
            } else {
                model_id.clone()
            };
            entries.push(ModelEntry {
                provider: provider_name.clone(),
                model_id,
                display_name,
                available,
                status_label: status_label.clone(),
            });
        }
    }

    // Include any runtime-only providers (e.g. scripted test providers) not in config.
    for name in registry.names() {
        if settings.config.providers.contains_key(name) {
            continue;
        }
        if let Some(provider) = registry.get(name) {
            let available = provider.has_credentials();
            let status_label = if available {
                "ready".to_string()
            } else {
                "unavailable".to_string()
            };
            for model_id in provider.known_models() {
                entries.push(ModelEntry {
                    provider: name.to_string(),
                    display_name: model_id.clone(),
                    model_id,
                    available,
                    status_label: status_label.clone(),
                });
            }
        }
    }

    entries
}

fn provider_availability(
    name: &str,
    cfg: &crate::config::ProviderConfig,
    registry: &Registry,
) -> (bool, String) {
    let has_creds = registry
        .get(name)
        .map(|p| p.has_credentials())
        .unwrap_or_else(|| cfg.credential().is_some());

    if has_creds {
        let label = if cfg.kind == ProviderKind::Ollama && cfg.api_key_env.is_none() {
            "local".to_string()
        } else {
            "ready".to_string()
        };
        (true, label)
    } else if cfg.kind == ProviderKind::Ollama && cfg.api_key_env.is_none() {
        (true, "local".to_string())
    } else if let Some(env_var) = &cfg.api_key_env {
        (false, format!("missing {env_var}"))
    } else {
        (false, "unavailable".to_string())
    }
}

/// Validate and apply a `(provider, model)` switch to both `settings` and `state`.
pub fn apply_model_selection(
    spec: &str,
    state: &mut AppState,
    settings: &mut Settings,
    registry: &Registry,
) -> Result<(String, String), String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("model name must not be empty".to_string());
    }

    let (provider, model) = if let Some((prov, rest)) = trimmed.split_once('/') {
        let prov = prov.trim();
        let rest = rest.trim();
        if prov.is_empty() || rest.is_empty() {
            return Err(format!(
                "invalid model `{trimmed}`; expected `provider/model`"
            ));
        }
        (prov.to_string(), rest.to_string())
    } else {
        // Bare model name: look up across configured/registered providers.
        let mut found: Option<String> = None;
        for (name, cfg) in &settings.config.providers {
            if cfg.default_model == trimmed || cfg.models.iter().any(|m| m == trimmed) {
                found = Some(name.clone());
                break;
            }
        }
        if found.is_none() {
            for name in registry.names() {
                if let Some(p) = registry.get(name)
                    && p.known_models().iter().any(|m| m == trimmed)
                {
                    found = Some(name.to_string());
                    break;
                }
            }
        }
        let Some(prov) = found else {
            return Err(format!(
                "unknown model `{trimmed}`; use `/model` to browse or specify `provider/model`"
            ));
        };
        (prov, trimmed.to_string())
    };

    // Validate provider existence and credentials.
    if let Some(cfg) = settings.config.providers.get(&provider) {
        let (available, status_label) = provider_availability(&provider, cfg, registry);
        if !available {
            return Err(format!(
                "provider `{provider}` is unavailable ({status_label})"
            ));
        }
    } else if let Some(p) = registry.get(&provider) {
        if !p.has_credentials() {
            return Err(format!(
                "provider `{provider}` is unavailable (no credentials)"
            ));
        }
    } else {
        return Err(format!(
            "unknown provider `{provider}`; run `/providers` to list configured providers"
        ));
    }

    settings.config.general.provider = provider.clone();
    settings.config.general.model = format!("{provider}/{model}");
    state.provider = provider.clone();
    state.model = model.clone();
    state.connection = connection_status_for(&provider, settings, registry);

    let persisted = match settings.save() {
        Ok(saved) => saved,
        Err(err) => {
            state.push_notice(
                NoticeLevel::Warning,
                format!("Switched to {provider}/{model} for this session, but failed to save config: {err}"),
            );
            return Ok((provider, model));
        }
    };

    let mut msg = format!("Active model switched to {provider}/{model}");
    if persisted {
        msg.push_str(" (saved to config)");
    }
    if state.activity.is_running {
        msg.push_str(" — applies to next request");
    }
    state.push_notice(NoticeLevel::Info, msg);

    Ok((provider, model))
}

pub fn connection_status_for(
    provider: &str,
    settings: &Settings,
    registry: &Registry,
) -> ConnectionStatus {
    if let Some(cfg) = settings.config.providers.get(provider) {
        let (available, _) = provider_availability(provider, cfg, registry);
        if !available {
            ConnectionStatus::MissingKey
        } else if cfg.kind == ProviderKind::Ollama && cfg.api_key_env.is_none() {
            ConnectionStatus::Local
        } else {
            ConnectionStatus::Ready
        }
    } else if registry.get(provider).is_some_and(|p| p.has_credentials()) {
        ConnectionStatus::Ready
    } else {
        ConnectionStatus::MissingKey
    }
}

/// Execute a parsed [`SlashCmd`] against `state` and `settings`.
pub fn execute_command(
    cmd: SlashCmd,
    state: &mut AppState,
    settings: &mut Settings,
    registry: &Registry,
    active_cancel: Option<&CancellationToken>,
) -> CommandOutcome {
    match cmd {
        SlashCmd::Help => {
            let mut text = String::from("Commands:\n");
            for item in SLASH_COMMANDS {
                text.push_str(&format!("  {:<12} {}\n", item.name, item.description));
            }
            text.push_str(
                "\nShortcuts: Enter send · Shift+Enter newline · Tab complete · PgUp/PgDn scroll · Ctrl+B activity · Ctrl+N new session · Ctrl+P/Ctrl+←/→ switch session · Ctrl+C cancel/quit",
            );
            state.push_notice(NoticeLevel::Info, text);
            CommandOutcome::Handled
        }
        SlashCmd::New => {
            let idx = state.new_session();
            state.push_notice(NoticeLevel::Info, format!("Started session {}.", idx + 1));
            CommandOutcome::Handled
        }
        SlashCmd::Sessions(Some(idx)) => {
            if state.switch_session(idx) {
                state.push_notice(NoticeLevel::Info, format!("Switched to session {idx}."));
            } else {
                state.push_notice(
                    NoticeLevel::Warning,
                    format!("No session #{idx} (1..={}).", state.sessions.len()),
                );
            }
            CommandOutcome::Handled
        }
        SlashCmd::Sessions(None) => {
            let list: String = state
                .sessions
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let marker = if i == state.active_session { "*" } else { " " };
                    let running = if state.running_session == Some(i) && state.activity.is_running {
                        " [running]"
                    } else {
                        ""
                    };
                    format!(
                        "{marker} {}: {} ({} msgs){running}",
                        i + 1,
                        s.title,
                        s.items.len()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            state.push_notice(
                NoticeLevel::Info,
                format!("Sessions (switch with /sessions <n>):\n{list}"),
            );
            CommandOutcome::Handled
        }
        SlashCmd::Clear => {
            if state.activity.is_running && state.running_session == Some(state.active_session) {
                state.push_notice(
                    NoticeLevel::Warning,
                    "Cannot clear the active session while a task is running. Press Ctrl+C to cancel first.",
                );
            } else {
                state.session_mut().items.clear();
                state.session_mut().history.clear();
                state.session_mut().steps = 0;
                state.session_mut().tool_calls = 0;
                state.scroll_offset = 0;
                state.auto_scroll = true;
            }
            CommandOutcome::Handled
        }
        SlashCmd::Activity => {
            state.show_activity = !state.show_activity;
            state.push_notice(
                NoticeLevel::Info,
                if state.show_activity {
                    "Activity panel shown."
                } else {
                    "Activity panel hidden."
                },
            );
            CommandOutcome::Handled
        }
        SlashCmd::Providers => {
            let mut lines = Vec::new();
            for (name, cfg) in &settings.config.providers {
                let (_available, status_label) = provider_availability(name, cfg, registry);
                let marker = if name == &state.provider { "*" } else { " " };
                let kind = registry.get(name).map(|p| p.kind()).unwrap_or("configured");
                let note = &status_label;
                lines.push(format!(
                    "{marker} {name:<12} ({kind}) [{note}] default={}",
                    cfg.default_model
                ));
            }
            state.push_notice(
                NoticeLevel::Info,
                format!("Providers:\n{}", lines.join("\n")),
            );
            CommandOutcome::Handled
        }
        SlashCmd::Model(None) => CommandOutcome::OpenModelSelector,
        SlashCmd::Model(Some(spec)) => {
            if let Err(err) = apply_model_selection(&spec, state, settings, registry) {
                state.push_notice(NoticeLevel::Error, err);
            }
            CommandOutcome::Handled
        }
        SlashCmd::Memory(query) => {
            match open_memory(settings) {
                Ok(Some(store)) => {
                    let result = match query.as_deref() {
                        Some(q) => store.search(q, 8),
                        None => store.recent(10),
                    };
                    match result {
                        Ok(entries) if entries.is_empty() => {
                            let msg = match query {
                                Some(q) => format!("No memory entries matched `{q}`."),
                                None => "No memory entries stored for this workspace.".to_string(),
                            };
                            state.push_notice(NoticeLevel::Info, msg);
                        }
                        Ok(entries) => {
                            let summary: String = entries
                                .iter()
                                .map(|e| format!("#{} [{}] {}", e.id, e.kind.as_str(), e.content))
                                .collect::<Vec<_>>()
                                .join("\n");
                            state.push_notice(NoticeLevel::Info, summary);
                        }
                        Err(e) => state.push_notice(NoticeLevel::Error, e.to_string()),
                    }
                }
                Ok(None) => {
                    state.push_notice(NoticeLevel::Warning, "Memory is disabled in config.");
                }
                Err(e) => {
                    state.push_notice(NoticeLevel::Error, format!("Memory error: {e}"));
                }
            }
            CommandOutcome::Handled
        }
        SlashCmd::Cancel => {
            if state.activity.is_running {
                if !state.activity.cancelling {
                    state.activity.cancelling = true;
                    state.activity.status_line = "cancelling...".to_string();
                    if let Some(cancel) = active_cancel {
                        cancel.cancel();
                    }
                }
            } else {
                state.push_notice(NoticeLevel::Info, "No active task to cancel.");
            }
            CommandOutcome::Handled
        }
        SlashCmd::Quit => {
            if let Some(cancel) = active_cancel {
                cancel.cancel();
            }
            state.should_quit = true;
            CommandOutcome::Quit
        }
    }
}

fn open_memory(settings: &Settings) -> anyhow::Result<Option<MemoryStore>> {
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
