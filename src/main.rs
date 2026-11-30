//! DRAKON command-line entry point.

use clap::Parser;
use drakon::{cli, commands};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Logs go to stderr so the TUI can own stdout without tearing renders.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("drakon=info,warn")),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let cli = cli::Cli::parse();
    let code = commands::run(cli).await?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}
