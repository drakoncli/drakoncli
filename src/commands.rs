//! User-facing command implementations.

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::CommandFactory;

use crate::{
    cli::{Cli, Command, ConfigCommand, MemoryCommand},
    config::{self, Settings},
    llm::Registry,
    paths,
};

/// Run a parsed CLI invocation, returning the process exit code.
///
/// `run` reports failures two ways: `Err` for problems with the invocation
/// itself (bad config, missing workspace) and a non-zero exit code for tasks
/// that ran but did not succeed, which keeps scripted use straightforward.
pub async fn run(cli: Cli) -> Result<i32> {
    let mut settings = load_settings(&cli)?;
    apply_cli_overrides(&mut settings, &cli)?;

    match cli.command {
        Some(Command::Init) => {
            init(&settings)?;
            Ok(0)
        }
        Some(Command::Configure) => {
            if cli.non_interactive || !std::io::stdin().is_terminal() {
                anyhow::bail!("`drakon configure` requires an interactive terminal");
            }
            configure_provider(&mut settings)?;
            Ok(0)
        }
        Some(Command::Doctor) => {
            doctor(&settings)?;
            Ok(0)
        }
        Some(Command::Providers) => {
            providers(&settings)?;
            Ok(0)
        }
        Some(Command::Config {
            command: ConfigCommand::Path,
        }) => {
            println!("{}", config_path(&settings).display());
            Ok(0)
        }
        Some(Command::Config {
            command: ConfigCommand::Show,
        }) => {
            println!("{}", settings.config.to_toml()?);
            Ok(0)
        }
        Some(Command::Memory { command }) => {
            memory(&settings, command)?;
            Ok(0)
        }
        Some(Command::Run { task }) => {
            if cli.non_interactive {
                run_session(settings, true, task).await
            } else {
                let objective = task.join(" ").trim().to_string();
                let initial = (!objective.is_empty()).then_some(objective);
                crate::tui::run_tui(settings, initial).await
            }
        }
        None => {
            if cli.non_interactive {
                Cli::command().print_help()?;
                println!();
                Ok(0)
            } else {
                crate::tui::run_tui(settings, None).await
            }
        }
    }
}

fn load_settings(cli: &Cli) -> Result<Settings> {
    if matches!(cli.command, Some(Command::Init | Command::Configure))
        && let Some(path) = &cli.config
        && !path.exists()
    {
        let workspace = match &cli.workspace {
            Some(ws) => ws.clone(),
            None => std::env::current_dir().context("could not determine cwd")?,
        };
        let mut settings = Settings::from_workspace(&workspace);
        settings.config_file = Some(path.clone());
        return Ok(settings);
    }

    match (&cli.config, &cli.workspace) {
        (Some(path), Some(workspace)) => {
            Settings::load_from(path, workspace).map_err(|error| anyhow::anyhow!("{error}"))
        }
        (Some(path), None) => {
            let workspace = std::env::current_dir().context("could not determine cwd")?;
            Settings::load_from(path, &workspace).map_err(|error| anyhow::anyhow!("{error}"))
        }
        _ => Settings::load().map_err(|error| anyhow::anyhow!("{error}")),
    }
}

fn apply_cli_overrides(settings: &mut Settings, cli: &Cli) -> Result<()> {
    if let Some(model) = &cli.model {
        settings.config.general.model = model.clone();
    }
    if let Some(workspace) = &cli.workspace {
        settings.workspace = workspace
            .canonicalize()
            .with_context(|| format!("workspace `{}` does not exist", workspace.display()))?;
    }
    Ok(())
}

fn config_path(settings: &Settings) -> std::path::PathBuf {
    settings
        .config_file
        .clone()
        .unwrap_or_else(|| paths::config_file().unwrap_or_default())
}

fn init(settings: &Settings) -> Result<()> {
    let path = config_path(settings);
    let path = config::write_default(&path)?;
    println!("Created configuration: {}", path.display());
    println!();
    println!("Next steps:");
    println!("  1. Set a provider API key, for example:");
    println!("       export OPENAI_API_KEY=...");
    println!("       export ANTHROPIC_API_KEY=...");
    println!("  2. Verify the setup:");
    println!("       drakon doctor");
    println!("  3. Start a session:");
    println!("       drakon run \"explain this codebase\"");
    Ok(())
}

fn configure_provider(settings: &mut Settings) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    configure_provider_with_io(settings, stdin.lock(), stdout.lock())
}

fn configure_provider_with_io<R: BufRead, W: Write>(
    settings: &mut Settings,
    mut input: R,
    mut output: W,
) -> Result<()> {
    let names = settings
        .config
        .providers
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    if names.is_empty() {
        anyhow::bail!("no providers are configured");
    }

    writeln!(output, "Configured providers: {}", names.join(", "))?;
    let model_provider = settings
        .config
        .general
        .model
        .split_once('/')
        .map(|(provider, _)| provider);
    let preferred = model_provider
        .filter(|provider| settings.config.providers.contains_key(*provider))
        .or_else(|| {
            let provider = settings.config.general.provider.as_str();
            settings
                .config
                .providers
                .contains_key(provider)
                .then_some(provider)
        })
        .or_else(|| {
            settings
                .config
                .providers
                .contains_key("openai")
                .then_some("openai")
        })
        .unwrap_or(&names[0])
        .to_string();
    let provider_name = prompt_value(
        &mut input,
        &mut output,
        &format!("Provider [{}]: ", preferred),
        Some(&preferred),
    )?;
    let Some(provider_config) = settings.config.providers.get(&provider_name).cloned() else {
        anyhow::bail!(
            "unknown provider `{provider_name}`; choose one of: {}",
            names.join(", ")
        );
    };

    let base_url = prompt_value(
        &mut input,
        &mut output,
        &format!("API base URL [{}]: ", provider_config.base_url),
        Some(&provider_config.base_url),
    )?;
    let model = prompt_value(
        &mut input,
        &mut output,
        &format!("Default model [{}]: ", provider_config.default_model),
        Some(&provider_config.default_model),
    )?;
    let api_key_env = if provider_config.kind == config::ProviderKind::Ollama {
        None
    } else {
        let current = provider_config.api_key_env.as_deref().unwrap_or("none");
        let env_name = prompt_value(
            &mut input,
            &mut output,
            &format!("API key environment variable [{current}] (use `none` for no key): "),
            Some(current),
        )?;
        if env_name.eq_ignore_ascii_case("none") {
            None
        } else if env_name.chars().any(char::is_whitespace) {
            anyhow::bail!("environment variable names cannot contain whitespace");
        } else {
            Some(env_name)
        }
    };

    let provider = settings
        .config
        .providers
        .get_mut(&provider_name)
        .context("selected provider disappeared from configuration")?;
    provider.base_url = base_url;
    provider.default_model = model.clone();
    provider.api_key_env = api_key_env.clone();
    if !provider.models.contains(&model) {
        provider.models.push(model.clone());
    }
    settings.config.general.provider = provider_name.clone();
    settings.config.general.model = format!("{provider_name}/{model}");
    settings.config.validate()?;

    if settings.config_file.is_none() {
        settings.config_file = Some(paths::config_file()?);
    }
    let path = settings
        .config_file
        .as_deref()
        .context("configuration file path is unavailable")?;
    settings.save()?;
    writeln!(
        output,
        "Provider `{provider_name}` configured and selected."
    )?;
    writeln!(output, "Saved configuration to {}.", path.display())?;
    if let Some(env_name) = api_key_env {
        if std::env::var_os(&env_name).is_some() {
            writeln!(
                output,
                "Credential environment variable `{env_name}` is set."
            )?;
        } else {
            writeln!(
                output,
                "Set `{env_name}` in your shell to authenticate with this provider."
            )?;
        }
    }

    Ok(())
}

fn prompt_value<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    prompt: &str,
    default: Option<&str>,
) -> Result<String> {
    write!(output, "{prompt}")?;
    output.flush()?;
    let mut value = String::new();
    if input.read_line(&mut value)? == 0 {
        anyhow::bail!("input ended while configuring the provider");
    }
    let value = value.trim();
    if value.is_empty() {
        return default
            .map(ToString::to_string)
            .context("a value is required");
    }
    Ok(value.to_string())
}

fn doctor(settings: &Settings) -> Result<()> {
    println!("DRAKON environment check");
    println!();

    let config_path = config_path(settings);
    if config_path.exists() {
        println!("  config          {}", config_path.display());
    } else {
        println!("  config          not found (using built-in defaults)");
        println!("                  create one with `drakon init`");
    }
    println!("  workspace       {}", settings.workspace.display());
    println!(
        "  approval mode   {}",
        match settings.config.general.approval_mode {
            config::ApprovalMode::Auto => "auto",
            config::ApprovalMode::OnRequest => "on-request",
            config::ApprovalMode::Strict => "strict",
        }
    );
    println!();

    let registry = Registry::from_config(&settings.config);
    println!("  providers");
    for (name, provider) in registry.iter() {
        let credential = settings
            .config
            .providers
            .get(name)
            .and_then(|entry| entry.api_key_env.as_deref())
            .unwrap_or("<none>");
        let status = if provider.has_credentials() {
            "ready"
        } else if provider.kind() == "openai" && credential == "<none>" {
            "local"
        } else {
            "missing key"
        };
        println!(
            "    {name:<12} {kind:<10} {status:<12} {credential}",
            kind = provider.kind()
        );
    }
    println!();

    match settings.resolve_target() {
        Ok((provider, model)) => {
            println!("  active model    {provider}/{model}");
        }
        Err(error) => {
            println!("  active model    unavailable");
            println!("                  {error}");
        }
    }

    println!();
    println!("  tooling");
    for (label, binary) in [("git", "git"), ("rg", "rg"), ("chromium", "chromium")] {
        let found = which::which(binary)
            .ok()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "not found".to_string());
        println!("    {label:<12} {found}");
    }

    Ok(())
}

fn providers(settings: &Settings) -> Result<()> {
    let registry = Registry::from_config(&settings.config);
    if registry.is_empty() {
        println!("No providers configured. Run `drakon init` to create a configuration.");
        return Ok(());
    }

    let active = settings.resolve_target().ok();

    for name in registry.names() {
        let Some(entry) = settings.config.providers.get(name) else {
            continue;
        };
        let Some(provider) = registry.get(name) else {
            continue;
        };
        let is_active = active
            .as_ref()
            .is_some_and(|(provider_name, _)| provider_name == name);

        println!(
            "{marker}{name} ({kind})",
            marker = if is_active { "* " } else { "  " },
            kind = provider.kind()
        );
        println!("    endpoint      {}", entry.base_url);
        println!(
            "    credential    {}",
            entry
                .api_key_env
                .as_deref()
                .map(|var| {
                    if std::env::var(var).is_ok() {
                        format!("{var} (set)")
                    } else {
                        format!("{var} (unset)")
                    }
                })
                .unwrap_or_else(|| "not required".to_string())
        );
        println!("    default model {}", entry.default_model);
        let models = provider.known_models();
        if !models.is_empty() {
            println!("    models        {}", models.join(", "));
        }
        println!();
    }

    match active {
        Some((provider, model)) => println!("Active: {provider}/{model}"),
        None => println!("Active: none (no credentials available)"),
    }

    Ok(())
}

fn memory(settings: &Settings, command: MemoryCommand) -> Result<()> {
    let store = open_memory(settings)?;
    let Some(store) = store else {
        println!("Memory is disabled in the configuration (memory.enabled = false).");
        return Ok(());
    };

    match command {
        MemoryCommand::Search { query } => {
            let entries = store.search(&query, 20)?;
            if entries.is_empty() {
                println!("No memory entries matched `{query}`.");
                return Ok(());
            }
            for entry in entries {
                print_entry(&entry);
            }
        }
        MemoryCommand::List { limit } => {
            let entries = store.recent(limit)?;
            if entries.is_empty() {
                println!("No memory entries stored for this workspace.");
                return Ok(());
            }
            for entry in entries {
                print_entry(&entry);
            }
        }
        MemoryCommand::Forget { id } => {
            if store.forget(id)? {
                println!("Forgot memory entry {id}.");
            } else {
                println!("No memory entry with id {id} in this workspace.");
            }
        }
    }
    Ok(())
}

/// Open the memory store, or `None` when memory is disabled.
fn open_memory(settings: &Settings) -> Result<Option<crate::memory::MemoryStore>> {
    if !settings.config.memory.enabled {
        return Ok(None);
    }
    let path = match &settings.config.memory.path {
        Some(path) => path.clone(),
        None => paths::memory_db()?,
    };
    let db = crate::memory::MemoryDb::open(&path)
        .map_err(|error| anyhow::anyhow!("could not open memory database: {error}"))?;
    Ok(Some(crate::memory::MemoryStore::new(
        db,
        settings.workspace.clone(),
        settings.config.memory.retention_days,
    )))
}

fn print_entry(entry: &crate::memory::MemoryEntry) {
    let stamp = format_timestamp(entry.updated_at);
    println!(
        "#{id:<4} {kind:<10} {stamp}  [{provenance}]\n      {content}",
        id = entry.id,
        kind = entry.kind.as_str(),
        provenance = entry.provenance.as_str(),
        content = entry.content,
    );
    if let Some(detail) = &entry.detail {
        println!("      ({detail})");
    }
}

/// Render a Unix timestamp as `YYYY-MM-DD HH:MM` in UTC without pulling a
/// date-formatting dependency into the runtime path.
fn format_timestamp(seconds: i64) -> String {
    if seconds <= 0 {
        return "unknown".to_string();
    }
    let days = seconds / 86_400;
    let secs_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60
    )
}

/// Convert days since the Unix epoch to a civil date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

async fn run_session(settings: Settings, non_interactive: bool, task: Vec<String>) -> Result<i32> {
    let objective = task.join(" ").trim().to_string();
    if objective.is_empty() {
        anyhow::bail!(
            "no task given; pass a task after `drakon run`, e.g. `drakon run \"explain this codebase\"`"
        );
    }

    // Resolve the provider/model pair up front so a misconfiguration fails fast.
    let (provider, model) = settings
        .resolve_target()
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    let registry = Registry::from_config(&settings.config);
    // Fall back to at most one backup provider per turn; the gateway only
    // switches before any output has been emitted, so this stays conservative.
    let gateway = Arc::new(crate::llm::Gateway::new(registry, 1));

    // Permission engine: static policy + approval mode + a human approver.
    let approver: Arc<dyn crate::security::Approver> = if non_interactive {
        Arc::new(crate::security::DenyApprover)
    } else {
        Arc::new(crate::security::StdinApprover)
    };
    let audit = Arc::new(crate::security::AuditLog::open(paths::audit_log()?));
    let permissions = Arc::new(crate::security::PermissionEngine::new(
        settings.config.permissions.clone(),
        settings.config.general.approval_mode,
        approver,
        audit,
        settings.workspace.clone(),
    ));

    let cancel = tokio_util::sync::CancellationToken::new();
    let ctx = crate::tools::context::ToolContext::new(
        settings.workspace.clone(),
        permissions,
        settings.config.tools.clone(),
        cancel.clone(),
    );

    let tools = Arc::new(crate::tools::registry::ToolRegistry::with_defaults());

    let config = crate::agent::AgentConfig::from_settings(&settings);
    let agent = crate::agent::Agent::new(
        gateway,
        crate::llm::Target { provider, model },
        tools,
        ctx,
        config,
        cancel,
    );

    // Recall relevant memory and fold it into the system prompt.
    let mut request = crate::agent::TaskRequest::new("session", &objective);
    if let Some(store) = open_memory(&settings)? {
        let recalled = store.recall(
            &objective,
            crate::memory::RecallOptions {
                limit: settings.config.memory.max_recall,
                kinds: None,
            },
        )?;
        if !recalled.is_empty() {
            let mut block = String::from("## Recalled project memory\n");
            for entry in &recalled {
                block.push_str(&format!("- {}\n", entry.recall_line()));
            }
            request.system_extras.push(block);
        }
    }

    // Stream events to the terminal.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            print_event(&event);
        }
    });

    let outcome = agent.run(request, tx).await;
    let _ = printer.await;

    // The final answer was already streamed by `AssistantText` events; just
    // separate it from the report. Failure answers that were never streamed
    // (for example a provider error) are printed here instead.
    println!();
    if outcome.status != crate::agent::TaskStatus::Completed {
        if let Some(answer) = &outcome.answer {
            println!("{answer}");
            println!();
        }
    }
    println!("{}", outcome.report);

    // Persist a task record so future sessions can recall what happened.
    if let Some(store) = open_memory(&settings)? {
        let mut detail = format!("status={}", outcome.status.as_str());
        if !outcome.touched_files.is_empty() {
            detail.push_str(&format!("; files={}", outcome.touched_files.join(",")));
        }
        let _ = store.remember(
            crate::memory::MemoryKind::Task,
            &objective,
            Some(&detail),
            crate::memory::Provenance::Agent,
        );
    }

    // Non-zero exit for tasks that did not complete, so scripts can react.
    Ok(match outcome.status {
        crate::agent::TaskStatus::Completed => 0,
        crate::agent::TaskStatus::Cancelled => 130,
        _ => 1,
    })
}

/// Render a single agent event to stdout, keeping the non-interactive output
/// readable and greppable.
fn print_event(event: &crate::agent::AgentEvent) {
    use crate::agent::AgentEvent;
    match event {
        AgentEvent::AssistantText { delta } => {
            print!("{delta}");
            use std::io::Write;
            let _ = std::io::stdout().flush();
        }
        AgentEvent::ToolStarted {
            tool, arguments, ..
        } => {
            let args = serde_json::to_string(arguments).unwrap_or_default();
            eprintln!("  → {tool} {args}");
        }
        AgentEvent::ToolCompleted {
            tool,
            status,
            duration_ms,
            ..
        } => {
            eprintln!("  ← {tool} {} ({duration_ms}ms)", status.as_str());
        }
        AgentEvent::LoopDetected { description } => {
            eprintln!("  ⚠ {description}");
        }
        AgentEvent::ContextCompacted {
            before_tokens,
            after_tokens,
            ..
        } => {
            eprintln!("  ⚠ context compacted ({before_tokens} → {after_tokens} tokens)");
        }
        AgentEvent::Error { message } => {
            eprintln!("  ✗ {message}");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn configure_provider_updates_active_model_and_persists_config() {
        let workspace = tempfile::tempdir().expect("create workspace");
        let config_path = workspace.path().join("config.toml");
        let mut settings = Settings::from_workspace(workspace.path());
        settings.config_file = Some(config_path.clone());

        let mut output = Vec::new();
        configure_provider_with_io(
            &mut settings,
            Cursor::new("anthropic\n\ncustom-model\n\n"),
            &mut output,
        )
        .expect("configure provider");

        assert_eq!(settings.config.general.provider, "anthropic");
        assert_eq!(settings.config.general.model, "anthropic/custom-model");
        let provider = &settings.config.providers["anthropic"];
        assert_eq!(provider.default_model, "custom-model");
        assert!(provider.models.contains(&"custom-model".to_string()));
        assert!(config_path.exists());
        assert!(
            String::from_utf8(output)
                .expect("utf-8 output")
                .contains("Provider `anthropic` configured and selected.")
        );
    }

    #[test]
    fn configure_provider_rejects_unknown_provider_without_saving() {
        let workspace = tempfile::tempdir().expect("create workspace");
        let config_path = workspace.path().join("config.toml");
        let mut settings = Settings::from_workspace(workspace.path());
        settings.config_file = Some(config_path.clone());

        let result =
            configure_provider_with_io(&mut settings, Cursor::new("unknown\n"), &mut Vec::new());

        assert!(result.is_err());
        assert!(!config_path.exists());
    }
}
