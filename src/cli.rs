use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "drakon",
    version,
    about = "An autonomous coding agent for your terminal",
    long_about = "DRAKON is an adaptive, model-agnostic coding agent built for terminal-first workflows."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create the user configuration file
    Init,

    /// Run basic environment checks
    Doctor,

    /// Show configuration information
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the configuration file path
    Path,
}
