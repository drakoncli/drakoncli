//! User-facing command implementations.

use anyhow::{Context, Result};
use clap::CommandFactory;

use crate::{
    cli::{Cli, Command, ConfigCommand, MemoryCommand},
    config::{self, Settings},
    llm::Registry,
    paths,
};

pub async fn run(cli: Cli) -> Result<()> {
    let mut settings = load_settings(&cli)?;
    apply_cli_overrides(&mut settings, &cli)?;

    match cli.command {
        Some(Command::Init) => init(&settings)?,
        Some(Command::Doctor) => doctor(&settings)?,
        Some(Command::Providers) => providers(&settings)?,
        Some(Command::Config {
            command: ConfigCommand::Path,
        }) => println!("{}", config_path(&settings).display()),
        Some(Command::Config {
            command: ConfigCommand::Show,
        }) => println!("{}", settings.config.to_toml()?),
        Some(Command::Memory { command }) => memory(&settings, command)?,
        Some(Command::Run { task }) => {
            run_session(settings, cli.non_interactive, task).await?;
        }
        None => {
            Cli::command().print_help()?;
            println!();
        }
    }

    Ok(())
}

fn load_settings(cli: &Cli) -> Result<Settings> {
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
    let _ = settings;
    match command {
        MemoryCommand::Search { query } => {
            println!("Memory search for `{query}` is not available yet.");
        }
        MemoryCommand::List { limit } => {
            println!("Listing up to {limit} memory entries is not available yet.");
        }
        MemoryCommand::Forget { id } => {
            println!("Forgetting memory entry {id} is not available yet.");
        }
    }
    Ok(())
}

async fn run_session(settings: Settings, non_interactive: bool, task: Vec<String>) -> Result<()> {
    let _ = (non_interactive, task);
    let _ = settings;
    anyhow::bail!(
        "the agent runtime is not wired up yet; `drakon run` becomes available once the agent loop lands"
    )
}
