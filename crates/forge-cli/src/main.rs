//! The `forge` binary: a thin shell around `forge-runtime`.
//!
//! `main` only parses arguments, configures logging and maps the result to a
//! process exit code:
//!
//! | Code | Meaning                                                        |
//! |------|----------------------------------------------------------------|
//! | 0    | success (task completed / task valid / listing printed)        |
//! | 1    | the task failed, was cancelled, was rejected or is invalid     |
//! | 2    | usage error or I/O problem (unreadable file, bad JSON, ...)    |

mod commands;
mod output;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::commands::Cli;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(cli.global.verbose);

    match commands::dispatch(cli).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(2)
        }
    }
}

/// Logs go to **stderr** so they never mix with JSON on stdout.
/// `RUST_LOG` overrides `-v`.
fn init_tracing(verbosity: u8) {
    let default_level = match verbosity {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}
