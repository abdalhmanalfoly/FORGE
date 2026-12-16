//! Command-line definitions and command implementations.
//!
//! ## Rust notes
//!
//! * **Concepts**: `clap` derive macros (`Parser`, `Args`, `Subcommand`,
//!   `ValueEnum`), an error enum with `thiserror` and `#[from]`, `async fn`
//!   with `?`, `ExitCode`.
//! * **Wiring**: this is the only place that knows both the runtime *and* the
//!   concrete tools. `build_engine` registers tools; the engine never names them.
//! * **Cancellation**: Ctrl-C triggers a [`CancellationToken`]; the engine then
//!   stops scheduling, drops running tool futures (which kills child
//!   processes) and reports the task as `cancelled`.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use forge_core::{ForgeError, Permission, PermissionSet, Task, TaskStatus, ToolError};
use forge_runtime::{CancellationToken, EngineConfig, ForgeEngine, ToolRegistry};
use forge_tools::{
    CalculatorTool, ListFilesTool, ReadFileTool, ShellPolicy, ShellTool, Workspace, WriteFileTool,
};
use thiserror::Error;

use crate::output;

/// Problems that stop the CLI itself (exit code 2).
#[derive(Debug, Error)]
pub enum CliError {
    #[error("cannot read task file '{path}': {source}")]
    ReadTask { path: PathBuf, source: io::Error },

    #[error("cannot load task file '{path}': {source}")]
    ParseTask { path: PathBuf, source: ForgeError },

    #[error("cannot use workspace: {0}")]
    Workspace(#[source] ToolError),

    #[error(transparent)]
    Forge(#[from] ForgeError),

    #[error("cannot serialize output: {0}")]
    Json(#[from] serde_json::Error),

    #[error("cannot write output: {0}")]
    Output(#[from] io::Error),
}

/// FORGE MINI: a small local runtime that executes tools for AI agents.
#[derive(Debug, Parser)]
#[command(name = "forge", version, propagate_version = true)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalOpts,

    #[command(subcommand)]
    pub command: Command,
}

/// Options shared by every command.
#[derive(Debug, Args)]
pub struct GlobalOpts {
    /// Directory the filesystem tools are confined to, and where shell commands run.
    #[arg(long, global = true, default_value = ".", value_name = "DIR")]
    pub workspace: PathBuf,

    /// Grant an extra permission (repeatable): filesystem_read, filesystem_write,
    /// shell_execution. `filesystem_read` is granted by default.
    #[arg(long = "grant", global = true, value_name = "PERMISSION")]
    pub grant: Vec<Permission>,

    /// Allow shell commands starting with this prefix, e.g. "cargo test"
    /// (repeatable). With no rules the shell tool refuses everything.
    #[arg(long = "allow-command", global = true, value_name = "COMMAND")]
    pub allow_command: Vec<String>,

    /// Maximum parallel operations for tasks in `concurrent` mode.
    #[arg(
        long,
        global = true,
        default_value_t = 4,
        value_name = "N",
        value_parser = clap::value_parser!(u16).range(1..=256)
    )]
    pub max_concurrency: u16,

    /// Output format.
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,

    /// Increase log verbosity on stderr (-v info, -vv debug, -vvv trace).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

/// How results are printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable text.
    Text,
    /// Machine-readable JSON.
    Json,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List registered tools, their descriptions and required permissions
    Tools,
    /// Load a task file and execute it
    Run {
        /// Path to the task JSON file
        file: PathBuf,
    },
    /// Validate a task file without executing it
    Inspect {
        /// Path to the task JSON file
        file: PathBuf,
    },
    /// Show version information
    Version,
}

/// Registers the built-in tools according to the command-line configuration.
pub fn build_engine(opts: &GlobalOpts) -> Result<ForgeEngine, CliError> {
    let workspace = Workspace::new(&opts.workspace).map_err(CliError::Workspace)?;

    let mut shell_policy = ShellPolicy::new(workspace.root());
    for prefix in &opts.allow_command {
        shell_policy = shell_policy.allow(prefix);
    }

    let mut permissions = PermissionSet::default();
    for permission in &opts.grant {
        permissions.grant(*permission);
    }

    let mut registry = ToolRegistry::new();
    registry.register(CalculatorTool)?;
    registry.register(ListFilesTool::new(workspace.clone()))?;
    registry.register(ReadFileTool::new(workspace.clone()))?;
    registry.register(WriteFileTool::new(workspace))?;
    registry.register(ShellTool::new(shell_policy))?;

    Ok(ForgeEngine::new(
        registry,
        EngineConfig {
            permissions,
            max_concurrency: usize::from(opts.max_concurrency),
        },
    ))
}

/// Runs the selected command and returns the process exit code.
pub async fn dispatch(cli: Cli) -> Result<ExitCode, CliError> {
    let opts = &cli.global;
    match &cli.command {
        Command::Tools => cmd_tools(opts),
        Command::Run { file } => cmd_run(opts, file).await,
        Command::Inspect { file } => cmd_inspect(opts, file),
        Command::Version => cmd_version(opts),
    }
}

fn load_task(path: &Path) -> Result<Task, CliError> {
    let text = std::fs::read_to_string(path).map_err(|source| CliError::ReadTask {
        path: path.to_owned(),
        source,
    })?;
    Task::from_json(&text).map_err(|source| CliError::ParseTask {
        path: path.to_owned(),
        source,
    })
}

/// Writes to stdout; a closed pipe (`forge ... | head`) is not an error.
fn print(text: &str) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
    {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other.map_err(CliError::from),
    }
}

fn cmd_tools(opts: &GlobalOpts) -> Result<ExitCode, CliError> {
    let engine = build_engine(opts)?;
    let text = match opts.format {
        OutputFormat::Text => output::render_tools(&engine),
        OutputFormat::Json => serde_json::to_string_pretty(&output::tools_json(&engine))?,
    };
    print(&text)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_inspect(opts: &GlobalOpts, file: &Path) -> Result<ExitCode, CliError> {
    let task = load_task(file)?;
    let engine = build_engine(opts)?;
    let issues = engine.validate(&task);

    let text = match opts.format {
        OutputFormat::Text => output::render_inspection(&engine, &task, &issues),
        OutputFormat::Json => {
            serde_json::to_string_pretty(&output::inspection_json(&engine, &task, &issues))?
        }
    };
    print(&text)?;
    Ok(if issues.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

async fn cmd_run(opts: &GlobalOpts, file: &Path) -> Result<ExitCode, CliError> {
    let mut task = load_task(file)?;
    let engine = build_engine(opts)?;

    // Ctrl-C cancels the running task instead of killing the process abruptly.
    let cancel = CancellationToken::new();
    {
        let token = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                token.cancel();
            }
        });
    }

    match engine.run_with_cancel(&mut task, &cancel).await {
        Ok(report) => {
            let text = match opts.format {
                OutputFormat::Text => output::render_report(&report),
                OutputFormat::Json => serde_json::to_string_pretty(&report)?,
            };
            print(&text)?;
            Ok(if report.status == TaskStatus::Completed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        Err(ForgeError::Rejected(issues)) => {
            let text = match opts.format {
                OutputFormat::Text => output::render_rejection(&task, &issues),
                OutputFormat::Json => {
                    serde_json::to_string_pretty(&output::rejection_json(&task, &issues))?
                }
            };
            print(&text)?;
            Ok(ExitCode::from(1))
        }
        Err(other) => Err(other.into()),
    }
}

fn cmd_version(opts: &GlobalOpts) -> Result<ExitCode, CliError> {
    let text = match opts.format {
        OutputFormat::Text => output::render_version(),
        OutputFormat::Json => serde_json::to_string_pretty(&output::version_json())?,
    };
    print(&text)?;
    Ok(ExitCode::SUCCESS)
}
