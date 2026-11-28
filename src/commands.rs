use anyhow::Result;
use clap::CommandFactory;

use crate::{
    cli::{Cli, Command, ConfigCommand},
    config,
};

pub async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Some(Command::Init) => {
            let path = config::write_default()?;
            println!("Created configuration: {}", path.display());
        }
        Some(Command::Doctor) => doctor()?,
        Some(Command::Config { command: ConfigCommand::Path }) => {
            println!("{}", config::config_path()?.display());
        }
        None => {
            Cli::command().print_help()?;
            println!();
        }
    }

    Ok(())
}

fn doctor() -> Result<()> {
    let config = config::load()?;

    println!("DRAKON environment check");
    println!("  Config:       OK");
    println!("  Provider:     {}", config.general.provider);
    println!("  Approval:     {}", config.general.approval_mode);
    println!("  Agent steps:  {}", config.agent.max_steps);
    println!("  Parallelism:  {}", config.agent.max_parallel_agents);
    println!();
    println!("Provider and agent runtime checks will be added in upcoming milestones.");

    Ok(())
}
