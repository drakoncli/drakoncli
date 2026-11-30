use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "drakon",
    version,
    about = "An autonomous coding agent for your terminal",
    long_about = "DRAKON is an adaptive, model-agnostic coding agent built for terminal-first workflows."
)]
pub struct Cli {
    /// Path to a configuration file (defaults to the user config location).
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<std::path::PathBuf>,

    /// Workspace root (defaults to the current directory).
    #[arg(long, global = true, value_name = "DIR")]
    pub workspace: Option<std::path::PathBuf>,

    /// Model to use, as `provider/model` or a bare model name.
    #[arg(long, global = true, value_name = "MODEL")]
    pub model: Option<String>,

    /// Run without the interactive UI (non-interactive mode).
    #[arg(long, global = true)]
    pub non_interactive: bool,

    /// Increase log verbosity (repeatable).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start an interactive agent session (default when no subcommand is given)
    Run {
        /// The task to perform. If omitted, an interactive prompt opens.
        #[arg(value_name = "TASK")]
        task: Vec<String>,
    },

    /// Create the user configuration file
    Init,

    /// Interactively configure and select a model provider
    Configure,

    /// Run basic environment checks
    Doctor,

    /// List configured model providers and their status
    Providers,

    /// Show configuration information
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Inspect and manage persistent memory
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the configuration file path
    Path,

    /// Print the effective configuration
    Show,
}

#[derive(Debug, Subcommand)]
pub enum MemoryCommand {
    /// Search stored memory
    Search {
        #[arg(value_name = "QUERY")]
        query: String,
    },

    /// List recent memory entries
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Delete a memory entry by id
    Forget {
        #[arg(value_name = "ID")]
        id: i64,
    },
}
