//! Read-only execution replay / inspection (FORGE-033/034).
//!
//! This module builds deterministic, inspectable timelines from persisted
//! checkpoint/state metadata. It is strictly read-only:
//! - never saves state/checkpoints
//! - never executes tools
//! - never mutates execution state
//! - never exposes tool inputs/outputs or raw error strings
//!
//! Intended for crash investigation and operator inspection.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::state::{ExecutionLifecycle, OperationRunStatus, StateError};
use crate::store::{
    CheckpointKind, CheckpointRecord, ExecutionStateStore, FsExecutionStateStore, StoreError,
};

/// Errors returned by replay/inspection operations.
#[derive(Debug, Error)]
pub enum ReplayError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    State(#[from] StateError),
    #[error("invalid replay data: {0}")]
    Invalid(String),
}

/// Redacted operation view for replay. Contains only coarse metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayOperation {
    pub operation_id: String,
    pub tool: String,
    pub status: OperationRunStatus,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_kind: Option<String>,
}

/// A single replay frame derived from a validated checkpoint snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayFrame {
    pub checkpoint_id: Uuid,
    pub created_at_unix_ms: u64,
    pub revision: u64,
    pub kind: CheckpointKind,
    pub lifecycle: ExecutionLifecycle,
    pub operations: Vec<ReplayOperation>,
}

/// Deterministic checkpoint timeline for one execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayTimeline {
    pub execution_id: Uuid,
    pub frames: Vec<ReplayFrame>,
    pub malformed_checkpoints: usize,
}

/// Compact summary of a replay timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaySummary {
    pub execution_id: Uuid,
    pub frame_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_lifecycle: Option<ExecutionLifecycle>,
    pub final_operation_statuses: Vec<(String, OperationRunStatus)>,
    pub manual_attention: Vec<String>,
}

/// Builds a read-only replay timeline from persisted checkpoints.
///
/// Malformed/incompatible checkpoints are skipped and counted. Checkpoints that
/// belong to a different execution are never included. If no valid checkpoints
/// are available, falls back to loading current state (read-only) and returns an
/// empty timeline only when that state validates for the requested execution;
/// otherwise returns `StoreError::NotFound`.
pub fn build_timeline(
    store: &FsExecutionStateStore,
    execution_id: Uuid,
) -> Result<ReplayTimeline, ReplayError> {
    let listed = store.list_checkpoints(execution_id)?;
    let mut frames: Vec<ReplayFrame> = Vec::new();
    let mut malformed_checkpoints = 0usize;

    // Count checkpoint files that were skipped by listing (decode/validation errors)
    // or that are invalid for replay (wrong execution). This is a read-only scan.
    malformed_checkpoints += count_unlisted_checkpoint_files(store, execution_id, &listed)?;

    for cp in listed {
        match checkpoint_to_frame(&cp, execution_id) {
            Ok(frame) => frames.push(frame),
            Err(_) => {
                malformed_checkpoints += 1;
            }
        }
    }

    frames.sort_by(|a, b| {
        (
            a.created_at_unix_ms,
            a.revision,
            a.checkpoint_id.to_string(),
        )
            .cmp(&(
                b.created_at_unix_ms,
                b.revision,
                b.checkpoint_id.to_string(),
            ))
    });

    if frames.is_empty() {
        // Read-only fallback: only confirm existence/validity of state.
        let state = store.load_state(execution_id)?;
        if state.execution_id != execution_id {
            return Err(ReplayError::Invalid(
                "loaded state execution_id does not match requested execution".to_owned(),
            ));
        }
        state.validate()?;
        return Ok(ReplayTimeline {
            execution_id,
            frames: Vec::new(),
            malformed_checkpoints,
        });
    }

    Ok(ReplayTimeline {
        execution_id,
        frames,
        malformed_checkpoints,
    })
}

fn checkpoint_to_frame(
    cp: &CheckpointRecord,
    expected_execution_id: Uuid,
) -> Result<ReplayFrame, ReplayError> {
    cp.validate()?;
    if cp.execution_id != expected_execution_id || cp.state.execution_id != expected_execution_id {
        return Err(ReplayError::Invalid(
            "checkpoint execution_id mismatch".to_owned(),
        ));
    }
    Ok(frame_from_checkpoint(cp))
}

fn frame_from_checkpoint(cp: &CheckpointRecord) -> ReplayFrame {
    let operations = cp
        .state
        .operations
        .iter()
        .map(|op| ReplayOperation {
            operation_id: op.operation_id.clone(),
            tool: op.tool.clone(),
            status: op.status,
            attempts: op.attempts,
            error_kind: op.error_kind.clone(),
            message_kind: op.message_kind.clone(),
        })
        .collect();
    ReplayFrame {
        checkpoint_id: cp.checkpoint_id,
        created_at_unix_ms: cp.created_at_unix_ms,
        revision: cp.state.revision,
        kind: cp.kind,
        lifecycle: cp.state.lifecycle,
        operations,
    }
}

fn checkpoints_dir(store: &FsExecutionStateStore, execution_id: Uuid) -> PathBuf {
    store
        .root()
        .join("executions")
        .join(execution_id.to_string())
        .join("checkpoints")
}

fn count_unlisted_checkpoint_files(
    store: &FsExecutionStateStore,
    execution_id: Uuid,
    listed: &[CheckpointRecord],
) -> Result<usize, ReplayError> {
    let dir = checkpoints_dir(store, execution_id);
    if !dir.exists() {
        return Ok(0);
    }
    let listed_ids: std::collections::BTreeSet<Uuid> =
        listed.iter().map(|cp| cp.checkpoint_id).collect();
    let mut malformed = 0usize;
    let entries = fs::read_dir(&dir).map_err(|source| StoreError::Io {
        path: dir.clone(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| StoreError::Io {
            path: dir.clone(),
            source,
        })?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.contains(".tmp."))
        {
            continue;
        }
        // Read-only inspection: classify file without mutating store.
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(_) => {
                malformed += 1;
                continue;
            }
        };
        let parsed: Result<CheckpointRecord, _> = serde_json::from_slice(&bytes);
        match parsed {
            Ok(cp) => {
                let valid = cp.validate().is_ok()
                    && cp.execution_id == execution_id
                    && cp.state.execution_id == execution_id;
                if !valid {
                    malformed += 1;
                } else if !listed_ids.contains(&cp.checkpoint_id) {
                    // Valid but not listed for some reason; treat as malformed/skipped.
                    malformed += 1;
                }
            }
            Err(_) => {
                malformed += 1;
            }
        }
    }
    Ok(malformed)
}

/// Summarizes a replay timeline for operators.
#[must_use]
pub fn summarize_timeline(timeline: &ReplayTimeline) -> ReplaySummary {
    let final_frame = timeline.frames.last();
    ReplaySummary {
        execution_id: timeline.execution_id,
        frame_count: timeline.frames.len(),
        final_lifecycle: final_frame.map(|frame| frame.lifecycle),
        final_operation_statuses: final_frame
            .map(|frame| {
                frame
                    .operations
                    .iter()
                    .map(|op| (op.operation_id.clone(), op.status))
                    .collect()
            })
            .unwrap_or_default(),
        manual_attention: final_frame
            .map(|frame| {
                frame
                    .operations
                    .iter()
                    .filter(|op| {
                        matches!(
                            op.status,
                            OperationRunStatus::Uncertain | OperationRunStatus::Interrupted
                        )
                    })
                    .map(|op| op.operation_id.clone())
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Finds one frame by checkpoint id.
#[must_use]
pub fn find_frame(timeline: &ReplayTimeline, checkpoint_id: Uuid) -> Option<&ReplayFrame> {
    timeline
        .frames
        .iter()
        .find(|frame| frame.checkpoint_id == checkpoint_id)
}

/// Machine-safe JSON view of a timeline. No tool inputs/outputs/raw errors.
#[must_use]
pub fn timeline_json(timeline: &ReplayTimeline) -> serde_json::Value {
    serde_json::to_value(timeline).unwrap_or(serde_json::Value::Null)
}

/// Deterministic, redacted text rendering of a timeline.
#[must_use]
pub fn render_timeline_text(timeline: &ReplayTimeline) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "Execution replay: {}", timeline.execution_id);
    if timeline.frames.is_empty() {
        let _ = writeln!(out, "  (no valid checkpoints; current state only)");
    }
    for (index, frame) in timeline.frames.iter().enumerate() {
        let _ = writeln!(
            out,
            "  [{}] {} @ {} ms | kind={} | lifecycle={} | checkpoint={}",
            index + 1,
            frame.checkpoint_id,
            frame.created_at_unix_ms,
            serde_json::to_string(&frame.kind)
                .unwrap_or_default()
                .trim_matches('"'),
            serde_json::to_string(&frame.lifecycle)
                .unwrap_or_default()
                .trim_matches('"'),
            frame.revision,
        );
        for op in &frame.operations {
            let coarse = op.error_kind.as_deref().unwrap_or("-");
            let reason = op.message_kind.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "      {}: {} (tool={}, attempts={}, error_kind={coarse}, reason={reason})",
                op.operation_id,
                serde_json::to_string(&op.status)
                    .unwrap_or_default()
                    .trim_matches('"'),
                op.tool,
                op.attempts,
            );
        }
    }
    if timeline.malformed_checkpoints > 0 {
        let _ = writeln!(
            out,
            "  Skipped {} malformed/incompatible checkpoint(s).",
            timeline.malformed_checkpoints
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ExecutionState;
    use forge_core::{ExecutionMode, Operation, Task, TaskStatus};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn temp_root() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("forge-replay-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn sample_task() -> Task {
        let mut task = Task::new(
            "replay-task",
            vec![Operation::new("calc", json!({"op": "add"})).with_id("a")],
        );
        task.mode = ExecutionMode::Sequential;
        task.timeout_ms = 30_000;
        task.status = TaskStatus::Pending;
        task
    }

    fn save_start_checkpoint(store: &FsExecutionStateStore, task: &Task) -> CheckpointRecord {
        let mut state = ExecutionState::new(task, &BTreeMap::new(), 1000);
        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1001)
            .unwrap();
        let cp = CheckpointRecord::new(CheckpointKind::ExecutionStart, state, 1002);
        store.save_checkpoint_and_state(&cp, Some(0)).unwrap();
        cp
    }

    #[test]
    fn missing_execution_is_not_found() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let err = build_timeline(&store, Uuid::new_v4()).unwrap_err();
        assert!(matches!(
            err,
            ReplayError::Store(StoreError::NotFound { .. })
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timeline_is_sorted_and_contains_no_tool_inputs_or_outputs() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let task = sample_task();
        let cp1 = save_start_checkpoint(&store, &task);

        let mut state = cp1.state.clone();
        state
            .transition_operation("a", OperationRunStatus::Running, 1003)
            .unwrap();
        if let Some(op) = state.operation_mut("a") {
            op.message_kind = Some("terminal_result".to_owned());
        }
        let cp2 = CheckpointRecord::new(CheckpointKind::OperationStarted, state, 1004);
        store
            .save_checkpoint_and_state(&cp2, Some(cp1.state.revision))
            .unwrap();

        let timeline = build_timeline(&store, cp1.execution_id).unwrap();
        assert_eq!(timeline.frames.len(), 2);
        assert_eq!(timeline.frames[0].checkpoint_id, cp1.checkpoint_id);
        assert_eq!(timeline.frames[1].checkpoint_id, cp2.checkpoint_id);
        assert!(find_frame(&timeline, cp2.checkpoint_id).is_some());

        let json = timeline_json(&timeline).to_string();
        assert!(!json.contains("\"input\""), "{json}");
        assert!(!json.contains("\"output\""), "{json}");
        assert!(!json.contains("\"raw_error\""), "{json}");
        assert!(!json.contains("SUPER_SECRET"), "{json}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn malformed_checkpoint_is_skipped_and_counted() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let task = sample_task();
        let cp = save_start_checkpoint(&store, &task);
        let dir = checkpoints_dir(&store, cp.execution_id);
        std::fs::write(dir.join(format!("{}.json", Uuid::new_v4())), b"{not json").unwrap();

        let timeline = build_timeline(&store, cp.execution_id).unwrap();
        assert_eq!(timeline.frames.len(), 1);
        assert_eq!(timeline.malformed_checkpoints, 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn foreign_checkpoint_is_never_included() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let task = sample_task();
        let cp = save_start_checkpoint(&store, &task);

        let mut other_state = cp.state.clone();
        other_state.execution_id = Uuid::new_v4();
        let other_cp = CheckpointRecord::new(CheckpointKind::Manual, other_state, 2000);
        store.save_checkpoint_and_state(&other_cp, None).unwrap();

        let timeline = build_timeline(&store, cp.execution_id).unwrap();
        assert_eq!(timeline.frames.len(), 1);
        assert_eq!(timeline.frames[0].checkpoint_id, cp.checkpoint_id);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn summary_marks_uncertain_operations_for_manual_attention() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let task = sample_task();
        let cp = save_start_checkpoint(&store, &task);

        let mut state = cp.state.clone();
        state
            .transition_operation("a", OperationRunStatus::Running, 1003)
            .unwrap();
        state
            .transition_operation("a", OperationRunStatus::Uncertain, 1004)
            .unwrap();
        let cp2 = CheckpointRecord::new(CheckpointKind::OperationFinished, state, 1005);
        store
            .save_checkpoint_and_state(&cp2, Some(cp.state.revision))
            .unwrap();

        let timeline = build_timeline(&store, cp.execution_id).unwrap();
        let summary = summarize_timeline(&timeline);
        assert_eq!(summary.frame_count, 2);
        assert_eq!(summary.final_lifecycle, Some(ExecutionLifecycle::Running));
        assert_eq!(summary.manual_attention, vec!["a".to_owned()]);

        let text = render_timeline_text(&timeline);
        assert!(text.contains("Execution replay"));
        assert!(text.contains("uncertain"), "{text}");
        assert!(!text.contains("SUPER_SECRET"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
