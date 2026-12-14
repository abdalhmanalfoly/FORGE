//! Rendering: turns runtime data into terminal text or JSON values.
//!
//! Every function here is pure (no printing, no I/O): it takes borrowed data
//! and returns a `String` or `serde_json::Value`, so the formatting is easy to
//! read and to test.
//!
//! ## Rust notes
//!
//! * **Borrowing**: all functions take `&` references; nothing is cloned except
//!   the strings that end up in the output.
//! * **Iterators**: `map`/`collect`/`join` build output without manual index
//!   loops; `max` over an iterator computes column widths.
//! * **`fmt::Write`**: `writeln!` into a `String` is infallible, which is why
//!   the results are ignored with `let _ =` (documented below).

use std::fmt::Write as _;

use forge_core::{ExecutionReport, ForgeError, Permission, Task, TaskStatus};
use forge_runtime::ForgeEngine;
use serde_json::{Value, json};

const PREVIEW_CHARS: usize = 100;

fn permissions_label(permissions: &[Permission]) -> String {
    if permissions.is_empty() {
        "none".to_owned()
    } else {
        permissions
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Shortens `value`'s compact JSON to at most [`PREVIEW_CHARS`] characters.
fn preview(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() <= PREVIEW_CHARS {
        text
    } else {
        let head: String = text.chars().take(PREVIEW_CHARS).collect();
        format!("{head}...")
    }
}

fn format_ms(ms: f64) -> String {
    if ms < 1.0 {
        format!("{ms:.3} ms")
    } else {
        format!("{ms:.2} ms")
    }
}

fn status_icon(success: bool) -> &'static str {
    if success { "[ok]  " } else { "[FAIL]" }
}

// ---------------------------------------------------------------------------
// forge tools
// ---------------------------------------------------------------------------

pub fn render_tools(engine: &ForgeEngine) -> String {
    let rows: Vec<(String, String, &str)> = engine
        .registry()
        .iter()
        .map(|tool| {
            (
                tool.name().to_owned(),
                permissions_label(tool.required_permissions()),
                tool.description(),
            )
        })
        .collect();
    let name_width = rows.iter().map(|r| r.0.len()).chain([4]).max().unwrap_or(4);
    let perm_width = rows
        .iter()
        .map(|r| r.1.len())
        .chain([11])
        .max()
        .unwrap_or(11);

    let mut out = String::new();
    // Writing to a `String` cannot fail.
    let _ = writeln!(
        out,
        "{:<name_width$}  {:<perm_width$}  DESCRIPTION",
        "NAME", "PERMISSIONS"
    );
    for (name, perms, description) in &rows {
        let _ = writeln!(
            out,
            "{name:<name_width$}  {perms:<perm_width$}  {description}"
        );
    }
    let granted: Vec<Permission> = engine.permissions().iter().collect();
    let _ = write!(
        out,
        "\nGranted permissions: {}",
        permissions_label(&granted)
    );
    out
}

pub fn tools_json(engine: &ForgeEngine) -> Value {
    let tools: Vec<Value> = engine
        .registry()
        .iter()
        .map(|tool| {
            let required = tool.required_permissions();
            json!({
                "name": tool.name(),
                "description": tool.description(),
                "required_permissions": required,
                "granted": engine.permissions().missing(required).is_empty(),
            })
        })
        .collect();
    json!({
        "granted_permissions": engine.permissions(),
        "tools": tools,
    })
}

// ---------------------------------------------------------------------------
// forge run
// ---------------------------------------------------------------------------

pub fn render_report(report: &ExecutionReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Task      {}", report.task_id);
    let _ = writeln!(out, "Name      {}", report.task_name);
    let _ = writeln!(out, "Status    {}", report.status);
    let _ = writeln!(
        out,
        "Mode      {} (up to {} at a time)",
        report.mode, report.max_concurrency
    );
    let _ = writeln!(out, "Duration  {}", format_ms(report.total_duration_ms));
    if let Some(error) = &report.error {
        let _ = writeln!(out, "Error     {error}");
    }

    let id_width = report
        .results
        .iter()
        .map(|r| r.operation_id.len())
        .max()
        .unwrap_or(0);
    let tool_width = report
        .results
        .iter()
        .map(|r| r.tool.len())
        .max()
        .unwrap_or(0);
    let _ = writeln!(out, "\nOperations");
    for result in &report.results {
        let _ = writeln!(
            out,
            "  {} {:<id_width$}  {:<tool_width$}  {}",
            status_icon(result.success),
            result.operation_id,
            result.tool,
            format_ms(result.duration_ms)
        );
        match &result.error {
            Some(error) => {
                let _ = writeln!(out, "         error: {error}");
            }
            None => {
                let _ = writeln!(out, "         output: {}", preview(&result.output));
            }
        }
    }

    let summary = report.summary;
    let _ = write!(
        out,
        "\nSummary: {} succeeded, {} failed ({} total) in {}",
        summary.succeeded,
        summary.failed,
        summary.total,
        format_ms(report.total_duration_ms)
    );
    out
}

pub fn render_rejection(task: &Task, issues: &[ForgeError]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Task      {}", task.id);
    let _ = writeln!(out, "Name      {}", task.name);
    let _ = writeln!(out, "Status    {}", TaskStatus::Failed);
    let _ = writeln!(
        out,
        "\nThe task was rejected before execution; nothing was run."
    );
    for issue in issues {
        let _ = writeln!(out, "  - {issue}");
    }
    out.trim_end().to_owned()
}

pub fn rejection_json(task: &Task, issues: &[ForgeError]) -> Value {
    json!({
        "task_id": task.id,
        "task_name": task.name,
        "status": TaskStatus::Failed,
        "rejected": true,
        "issues": issues.iter().map(ToString::to_string).collect::<Vec<_>>(),
    })
}

// ---------------------------------------------------------------------------
// forge inspect
// ---------------------------------------------------------------------------

pub fn render_inspection(engine: &ForgeEngine, task: &Task, issues: &[ForgeError]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Task      {}", task.id);
    let _ = writeln!(out, "Name      {}", task.name);
    if !task.description.is_empty() {
        let _ = writeln!(out, "About     {}", task.description);
    }
    let _ = writeln!(out, "Mode      {}", task.mode);
    let _ = writeln!(out, "Timeout   {} ms", task.timeout_ms);

    let id_width = task
        .operations
        .iter()
        .map(|o| o.id.len())
        .max()
        .unwrap_or(0);
    let tool_width = task
        .operations
        .iter()
        .map(|o| o.tool.len())
        .max()
        .unwrap_or(0);
    let _ = writeln!(out, "\nOperations ({})", task.operations.len());
    for operation in &task.operations {
        let needs = match engine.registry().get(&operation.tool) {
            Some(tool) => permissions_label(tool.required_permissions()),
            None => "unknown tool".to_owned(),
        };
        let _ = writeln!(
            out,
            "  {:<id_width$}  {:<tool_width$}  (needs: {needs})",
            operation.id, operation.tool
        );
    }

    if issues.is_empty() {
        let _ = write!(out, "\nResult: valid. Nothing was executed.");
    } else {
        let _ = writeln!(
            out,
            "\nResult: INVALID ({} issue(s)). Nothing was executed.",
            issues.len()
        );
        for issue in issues {
            let _ = writeln!(out, "  - {issue}");
        }
    }
    out.trim_end().to_owned()
}

pub fn inspection_json(engine: &ForgeEngine, task: &Task, issues: &[ForgeError]) -> Value {
    let operations: Vec<Value> = task
        .operations
        .iter()
        .map(|operation| {
            let required: Vec<Permission> = engine
                .registry()
                .get(&operation.tool)
                .map(|tool| tool.required_permissions().to_vec())
                .unwrap_or_default();
            json!({
                "id": operation.id,
                "tool": operation.tool,
                "known_tool": engine.registry().get(&operation.tool).is_some(),
                "required_permissions": required,
            })
        })
        .collect();
    json!({
        "valid": issues.is_empty(),
        "task": {
            "id": task.id,
            "name": task.name,
            "description": task.description,
            "mode": task.mode,
            "timeout_ms": task.timeout_ms,
            "operations": operations,
        },
        "issues": issues.iter().map(ToString::to_string).collect::<Vec<_>>(),
    })
}

// ---------------------------------------------------------------------------
// forge version
// ---------------------------------------------------------------------------

pub fn render_version() -> String {
    format!(
        "forge {} (FORGE MINI agent execution runtime)\nplatform: {}/{}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

pub fn version_json() -> Value {
    json!({
        "name": "forge",
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    })
}
