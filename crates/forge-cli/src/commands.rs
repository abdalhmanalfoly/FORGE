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
use forge_runtime::{
    CancellationToken, EngineConfig, ForgeEngine, HistoryError, HistoryRecord, HistoryStore,
    ProgressEvent, ToolRegistry,
};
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

    #[error("cannot access execution history: {0}")]
    History(#[from] HistoryError),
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

    /// Live progress on stderr. Enabled by default in text mode; use
    /// `--progress` in JSON mode or `--progress=false` to turn it off.
    #[arg(
        long,
        global = true,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
        value_name = "BOOL"
    )]
    pub progress: Option<bool>,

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
    /// Validate a task file without executing it, or print input schemas
    Inspect {
        /// Print JSON Schema for tool inputs instead of validating a task
        #[arg(long)]
        schema: bool,
        /// Restrict `--schema` output to one registered tool
        #[arg(long, requires = "schema")]
        tool: Option<String>,
        /// Path to the task JSON file (required unless `--schema` is used)
        file: Option<PathBuf>,
    },
    /// List execution history from `.forge/history.jsonl` (never executes tools)
    History {
        /// Maximum number of records to show (newest first)
        #[arg(short, long, default_value_t = 20)]
        limit: usize,
    },
    /// Show one history record by ID or unique prefix (display only, no execution)
    Replay {
        /// Full history record ID or unique prefix
        id: String,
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
        Command::Inspect { schema, tool, file } => {
            cmd_inspect(opts, *schema, tool.as_deref(), file.as_deref())
        }
        Command::History { limit } => cmd_history(opts, *limit),
        Command::Replay { id } => cmd_replay(opts, id),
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

/// Progress defaults to on for text output and off for JSON output. JSON
/// always stays machine-safe because progress never touches stdout.
fn progress_enabled(opts: &GlobalOpts) -> bool {
    opts.progress.unwrap_or(opts.format == OutputFormat::Text)
}

/// Drains the event channel on a blocking thread and prints each event to
/// stderr (never stdout). A closed downstream pipe is ignored.
fn spawn_progress_sink(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<ProgressEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        while let Some(event) = rx.blocking_recv() {
            let line = output::render_progress(&event);
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "{line}");
        }
    })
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

fn cmd_inspect(
    opts: &GlobalOpts,
    schema: bool,
    tool: Option<&str>,
    file: Option<&Path>,
) -> Result<ExitCode, CliError> {
    let engine = build_engine(opts)?;

    if schema {
        let (value, found) = output::schema_json(&engine, tool);
        // Schemas are machine-readable in both output modes; text mode only
        // changes the surrounding heading, never the JSON value itself.
        let text = match opts.format {
            OutputFormat::Text => format!("Tool input schemas (JSON Schema draft-07)\n{value}"),
            OutputFormat::Json => serde_json::to_string_pretty(&value)?,
        };
        print(&text)?;
        return Ok(if found {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }

    let Some(file) = file else {
        return Err(CliError::ReadTask {
            path: PathBuf::new(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "a task file is required unless --schema is used",
            ),
        });
    };
    let task = load_task(file)?;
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

/// History lives inside the canonical workspace root.
fn history_store(opts: &GlobalOpts) -> Result<HistoryStore, CliError> {
    let workspace = Workspace::new(&opts.workspace).map_err(CliError::Workspace)?;
    Ok(HistoryStore::new(workspace.root()))
}

fn cmd_history(opts: &GlobalOpts, limit: usize) -> Result<ExitCode, CliError> {
    let store = history_store(opts)?;
    let read = store.read_all()?;
    let newest: Vec<HistoryRecord> = read.records.into_iter().rev().take(limit.max(1)).collect();
    let text = match opts.format {
        OutputFormat::Text => output::render_history(&newest, read.malformed_lines),
        OutputFormat::Json => {
            serde_json::to_string_pretty(&output::history_json(&newest, read.malformed_lines))?
        }
    };
    print(&text)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_replay(opts: &GlobalOpts, id: &str) -> Result<ExitCode, CliError> {
    let store = history_store(opts)?;
    let record = store.find(id)?;
    if let Some(record) = record.as_ref() {
        let text = match opts.format {
            OutputFormat::Text => output::render_replay(record),
            OutputFormat::Json => serde_json::to_string_pretty(&output::replay_json(record))?,
        };
        print(&text)?;
        Ok(ExitCode::SUCCESS)
    } else {
        let text = match opts.format {
            OutputFormat::Text => format!("No history record matching '{id}'."),
            OutputFormat::Json => serde_json::to_string_pretty(&serde_json::json!({
                "found": false,
                "id": id,
            }))?,
        };
        print(&text)?;
        Ok(ExitCode::from(1))
    }
}

/// Records an audit entry without ever failing the user's task because of an
/// observability problem.
async fn record_history(store: &HistoryStore, record: HistoryRecord) {
    let store = store.clone();
    let handle = tokio::task::spawn_blocking(move || store.append(&record));
    match handle.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("warning: could not write execution history: {error}"),
        Err(error) => eprintln!("warning: history writer stopped: {error}"),
    }
}

async fn cmd_run(opts: &GlobalOpts, file: &Path) -> Result<ExitCode, CliError> {
    let mut task = load_task(file)?;
    let engine = build_engine(opts)?;
    let history = history_store(opts)?;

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

    let outcome = if progress_enabled(opts) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = spawn_progress_sink(rx);
        let result = engine
            .run_with_cancel_and_events(&mut task, &cancel, tx)
            .await;
        // The sender is dropped when `run_*` returns, so the sink drains and exits.
        let _ = sink.await;
        result
    } else {
        engine.run_with_cancel(&mut task, &cancel).await
    };

    match outcome {
        Ok(report) => {
            record_history(
                &history,
                HistoryRecord::from_report(&task, &report, engine.permissions()),
            )
            .await;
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
            record_history(
                &history,
                HistoryRecord::rejected(&task, engine.permissions()),
            )
            .await;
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
