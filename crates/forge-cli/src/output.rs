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
use forge_runtime::{ForgeEngine, HistoryRecord, ProgressEvent};
use serde_json::{Map, Value, json};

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

/// JSON Schema output for all registered tools, or one named tool.
///
/// The schema comes from the same typed `Input` that `serde` uses during
/// validation, so required/optional fields and `deny_unknown_fields` stay in
/// sync with runtime behaviour. The boolean is `false` only for an unknown
/// `--tool` name.
pub fn schema_json(engine: &ForgeEngine, tool: Option<&str>) -> (Value, bool) {
    if let Some(name) = tool {
        return match engine.registry().get(name) {
            Some(tool) => (
                json!({
                    "$schema": "http://json-schema.org/draft-07/schema#",
                    "tool": name,
                    "schema": tool.input_schema(),
                }),
                true,
            ),
            None => {
                let available: Vec<&str> =
                    engine.registry().iter().map(|tool| tool.name()).collect();
                (
                    json!({
                        "error": format!("unknown tool '{name}'"),
                        "available_tools": available,
                    }),
                    false,
                )
            }
        };
    }

    let mut tools = Map::new();
    for tool in engine.registry().iter() {
        tools.insert(tool.name().to_owned(), tool.input_schema());
    }
    (
        json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "tools": tools,
        }),
        true,
    )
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
// live progress (stderr only)
// ---------------------------------------------------------------------------

/// Renders one progress event as a single, concise stderr line.
///
/// Only IDs, tool names, statuses, durations and redacted error categories are
/// included: tool inputs and outputs are never printed here.
pub fn render_progress(event: &ProgressEvent) -> String {
    match event {
        ProgressEvent::TaskStarted {
            task_id,
            mode,
            operation_count,
            ..
        } => format!("[{task_id}] started {operation_count} operation(s) in {mode} mode"),
        ProgressEvent::OperationStarted {
            operation_id, tool, ..
        } => format!("  [{operation_id}] {tool}: started"),
        ProgressEvent::OperationFinished {
            operation_id,
            tool,
            success,
            duration_ms,
            error_kind,
            skipped,
            ..
        } => {
            let state = if *skipped {
                format!(
                    "skipped ({})",
                    error_kind.as_deref().unwrap_or("dependency")
                )
            } else if *success {
                "ok".to_owned()
            } else {
                format!("failed ({})", error_kind.as_deref().unwrap_or("tool_error"))
            };
            format!("  [{operation_id}] {tool}: {state} in {duration_ms} ms")
        }
        ProgressEvent::TaskFinished {
            status,
            total_duration_ms,
            succeeded,
            failed,
            ..
        } => format!(
            "task {status}: {succeeded} succeeded, {failed} failed in {total_duration_ms} ms"
        ),
    }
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
// forge history / forge replay
// ---------------------------------------------------------------------------

/// Renders a history listing. Only metadata is shown; inputs/outputs are not
/// stored in history and therefore cannot be printed here.
pub fn render_history(records: &[HistoryRecord], malformed_lines: usize) -> String {
    let mut out = String::new();
    if records.is_empty() {
        let _ = writeln!(out, "No execution history yet.");
    } else {
        let _ = writeln!(
            out,
            "{:<36}  {:<12}  {:<10}  NAME",
            "ID", "STATUS", "DATE (unix)"
        );
        for record in records {
            let id = record.id.to_string();
            let _ = writeln!(
                out,
                "{id:<36}  {:<12}  {:<10}  {}",
                record.status.as_str(),
                record.timestamp_unix_secs,
                record.task.name
            );
        }
    }
    if malformed_lines > 0 {
        let _ = writeln!(out, "Skipped {malformed_lines} malformed history line(s).");
    }
    let _ = write!(
        out,
        "\nHistory is metadata only; use 'forge replay <id>' to inspect one record."
    );
    out.trim_end().to_owned()
}

pub fn history_json(records: &[HistoryRecord], malformed_lines: usize) -> Value {
    json!({
        "records": records,
        "malformed_lines": malformed_lines,
    })
}

/// Replay is display-only by design: task inputs are intentionally not
/// persisted, so there is nothing sensitive to re-run or reveal here.
pub fn render_replay(record: &HistoryRecord) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Record      {}", record.id);
    let _ = writeln!(out, "Task        {} ({})", record.task.name, record.task.id);
    let _ = writeln!(out, "Status      {}", record.status);
    let _ = writeln!(out, "Mode        {}", record.mode);
    let _ = writeln!(out, "Duration    {} ms", record.total_duration_ms);
    let _ = writeln!(
        out,
        "Granted     {}",
        permissions_label(&record.granted_permissions)
    );
    let _ = writeln!(out, "\nOperations ({})", record.operations.len());
    for op in &record.operations {
        let state = if op.skipped {
            "skipped".to_owned()
        } else if op.success {
            "ok".to_owned()
        } else {
            format!(
                "failed ({})",
                op.error_kind.as_deref().unwrap_or("tool_error")
            )
        };
        let _ = writeln!(
            out,
            "  {:<20} {:<14} {state} in {} ms ({} attempt(s))",
            op.id, op.tool, op.duration_ms, op.attempts
        );
    }
    let _ = write!(
        out,
        "\nDisplay only: re-execution is not supported because task inputs are intentionally not persisted."
    );
    out.trim_end().to_owned()
}

pub fn replay_json(record: &HistoryRecord) -> Value {
    json!({
        "found": true,
        "record": record,
        "reexecution_supported": false,
        "reason": "task inputs are intentionally not persisted in history",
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
