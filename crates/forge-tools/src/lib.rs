//! # forge-tools
//!
//! The built-in tools. Each tool is an independent module that implements
//! [`forge_core::TypedTool`]; none of them knows about the runtime engine.
//!
//! | Tool           | Module                    | Permissions        |
//! |----------------|---------------------------|--------------------|
//! | `calculator`   | [`calculator`]            | none               |
//! | `list_files`   | [`filesystem`]            | `filesystem_read`  |
//! | `read_file`    | [`filesystem`]            | `filesystem_read`  |
//! | `shell`        | [`shell`]                 | `shell_execution`  |

pub mod calculator;
pub mod filesystem;
pub mod shell;

pub use calculator::CalculatorTool;
pub use filesystem::{ListFilesTool, ReadFileTool, Workspace, WriteFileTool};
pub use shell::{ShellPolicy, ShellTool};
