//! Execution-state integrity checks and explicit migration (FORGE-038).
//!
//! All checks are read-only. Migration never discards an incompatible state:
//! it accepts only the supported schema version and returns a typed error for
//! anything else.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::state::{EXECUTION_STATE_VERSION, ExecutionState, StateError};
use crate::store::{ExecutionStateStore, FsExecutionStateStore, StoreError};

/// Coarse integrity finding. Never contains tool inputs/outputs/raw errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntegrityIssue {
    pub kind: String,
    pub detail: String,
}

/// Read-only integrity snapshot for one execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntegrityReport {
    pub execution_id: Uuid,
    pub state_valid: bool,
    pub state_revision: Option<u64>,
    pub checkpoint_count: usize,
    pub valid_checkpoint_count: usize,
    pub invalid_checkpoint_count: usize,
    /// True when `state.latest_checkpoint_id` resolves to a valid checkpoint.
    pub latest_checkpoint_linked: bool,
    pub issues: Vec<IntegrityIssue>,
}

/// Errors from explicit state migration.
#[derive(Debug, Error)]
pub enum MigrationError {
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
    #[error(transparent)]
    State(#[from] StateError),
    #[error("unsupported execution state version {found}; supported {supported}")]
    UnsupportedVersion { found: u32, supported: u32 },
}

/// Verifies persisted state/checkpoints without mutating the store.
///
/// Missing state is reported as a structured issue rather than an error so an
/// operator can inspect partially written executions.
///
/// # Errors
/// [`StoreError::Io`] if the store cannot be read at all.
pub fn verify_execution(
    store: &FsExecutionStateStore,
    execution_id: Uuid,
) -> Result<IntegrityReport, StoreError> {
    let mut issues = Vec::new();
    let state = match store.load_state(execution_id) {
        Ok(state) => Some(state),
        Err(StoreError::NotFound { .. }) => {
            issues.push(IntegrityIssue {
                kind: "missing_state".to_owned(),
                detail: "no persisted state for execution".to_owned(),
            });
            None
        }
        Err(error) => {
            issues.push(IntegrityIssue {
                kind: "unreadable_state".to_owned(),
                detail: coarse_store_kind(&error).to_owned(),
            });
            None
        }
    };

    if let Some(state) = &state {
        if state.execution_id != execution_id {
            issues.push(IntegrityIssue {
                kind: "execution_id_mismatch".to_owned(),
                detail: "state belongs to a different execution".to_owned(),
            });
        }
        if let Err(error) = state.validate() {
            issues.push(IntegrityIssue {
                kind: coarse_state_kind(&error).to_owned(),
                detail: "state validation failed".to_owned(),
            });
        }
    }

    let checkpoints = store.list_checkpoints(execution_id)?;
    let mut valid_checkpoint_count = 0usize;
    let mut latest_checkpoint_linked = false;
    let mut last_time = 0u64;
    let mut last_revision = 0u64;
    for checkpoint in &checkpoints {
        if checkpoint.execution_id != execution_id {
            issues.push(IntegrityIssue {
                kind: "foreign_checkpoint".to_owned(),
                detail: checkpoint.checkpoint_id.to_string(),
            });
            continue;
        }
        if let Err(_error) = checkpoint.validate() {
            issues.push(IntegrityIssue {
                kind: "invalid_checkpoint".to_owned(),
                detail: checkpoint.checkpoint_id.to_string(),
            });
            continue;
        }
        valid_checkpoint_count += 1;
        if checkpoint.created_at_unix_ms < last_time
            || (checkpoint.created_at_unix_ms == last_time
                && checkpoint.state.revision <= last_revision)
        {
            issues.push(IntegrityIssue {
                kind: "non_monotonic_checkpoint".to_owned(),
                detail: checkpoint.checkpoint_id.to_string(),
            });
        }
        last_time = checkpoint.created_at_unix_ms;
        last_revision = checkpoint.state.revision;

        if state
            .as_ref()
            .and_then(|s| s.latest_checkpoint_id)
            .is_some_and(|latest| latest == checkpoint.checkpoint_id)
        {
            latest_checkpoint_linked = true;
        }
    }

    let mut checkpoint_count = checkpoints.len();
    let listed_ids: std::collections::BTreeSet<Uuid> =
        checkpoints.iter().map(|cp| cp.checkpoint_id).collect();
    let dir = store
        .root()
        .join("executions")
        .join(execution_id.to_string())
        .join("checkpoints");
    if dir.exists() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                if path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| name.contains(".tmp."))
                {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Ok(id) = stem.parse::<Uuid>() {
                        if !listed_ids.contains(&id) {
                            checkpoint_count += 1;
                            issues.push(IntegrityIssue {
                                kind: "invalid_checkpoint".to_owned(),
                                detail: id.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }
    let invalid_checkpoint_count = checkpoint_count.saturating_sub(valid_checkpoint_count);

    Ok(IntegrityReport {
        execution_id,
        state_valid: state.as_ref().is_some_and(|s| s.validate().is_ok()),
        state_revision: state.map(|s| s.revision),
        checkpoint_count,
        valid_checkpoint_count,
        invalid_checkpoint_count,
        latest_checkpoint_linked,
        issues,
    })
}

/// Migrates JSON state to the supported version.
///
/// This is deliberately narrow: V1.4 introduces only version 1. Unknown
/// versions are rejected, never partially converted or silently dropped.
///
/// # Errors
/// [`MigrationError::Decode`], [`MigrationError::State`], or
/// [`MigrationError::UnsupportedVersion`].
pub fn migrate_state_json(
    input: &str,
    target_version: u32,
) -> Result<ExecutionState, MigrationError> {
    if target_version != EXECUTION_STATE_VERSION {
        return Err(MigrationError::UnsupportedVersion {
            found: target_version,
            supported: EXECUTION_STATE_VERSION,
        });
    }
    let state: ExecutionState = serde_json::from_str(input)?;
    if state.version != EXECUTION_STATE_VERSION {
        return Err(MigrationError::UnsupportedVersion {
            found: state.version,
            supported: EXECUTION_STATE_VERSION,
        });
    }
    state.validate()?;
    Ok(state)
}

fn coarse_state_kind(error: &StateError) -> &'static str {
    match error {
        StateError::UnsupportedVersion { .. } => "unsupported_version",
        StateError::Invalid(_) => "invalid_state",
        StateError::InvalidOperationTransition { .. } => "invalid_operation_transition",
        StateError::InvalidExecutionTransition { .. } => "invalid_execution_transition",
    }
}

fn coarse_store_kind(error: &StoreError) -> &'static str {
    match error {
        StoreError::Io { .. } => "io_error",
        StoreError::Encode { .. } => "encode_error",
        StoreError::Decode { .. } => "decode_error",
        StoreError::State(_) => "state_error",
        StoreError::NotFound { .. } => "not_found",
        StoreError::CheckpointNotFound { .. } => "checkpoint_not_found",
        StoreError::RevisionConflict { .. } => "revision_conflict",
        StoreError::InvalidLayout(_) => "invalid_layout",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ExecutionLifecycle;
    use crate::store::CheckpointRecord;
    use forge_core::{Operation, Task};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn temp_root() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("forge-integrity-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn sample_state() -> ExecutionState {
        let task = Task::new("t", vec![Operation::new("read", json!({})).with_id("a")]);
        let mut state = ExecutionState::new(&task, &BTreeMap::new(), 1000);
        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1001)
            .unwrap();
        state
    }

    #[test]
    fn valid_execution_is_reported_cleanly() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let state = sample_state();
        let cp = CheckpointRecord::new(
            crate::store::CheckpointKind::ExecutionStart,
            state.clone(),
            1002,
        );
        store.save_checkpoint_and_state(&cp, Some(0)).unwrap();

        let report = verify_execution(&store, state.execution_id).unwrap();
        assert!(report.state_valid);
        assert_eq!(report.checkpoint_count, 1);
        assert_eq!(report.valid_checkpoint_count, 1);
        assert_eq!(report.invalid_checkpoint_count, 0);
        assert!(report.latest_checkpoint_linked);
        assert!(report.issues.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_state_is_a_report_not_an_error() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let report = verify_execution(&store, Uuid::new_v4()).unwrap();
        assert!(!report.state_valid);
        assert_eq!(report.issues[0].kind, "missing_state");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_checkpoint_is_counted() {
        let root = temp_root();
        let store = FsExecutionStateStore::new(&root);
        let state = sample_state();
        let cp = CheckpointRecord::new(
            crate::store::CheckpointKind::ExecutionStart,
            state.clone(),
            1002,
        );
        store.save_checkpoint_and_state(&cp, Some(0)).unwrap();
        let dir = store
            .root()
            .join("executions")
            .join(state.execution_id.to_string())
            .join("checkpoints");
        std::fs::write(dir.join(format!("{}.json", Uuid::new_v4())), b"{}").unwrap();

        let report = verify_execution(&store, state.execution_id).unwrap();
        assert_eq!(report.valid_checkpoint_count, 1);
        assert_eq!(report.invalid_checkpoint_count, 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_accepts_only_supported_version() {
        let state = sample_state();
        let json = serde_json::to_string(&state).unwrap();
        let migrated = migrate_state_json(&json, EXECUTION_STATE_VERSION).unwrap();
        assert_eq!(migrated, state);

        let err = migrate_state_json(&json, EXECUTION_STATE_VERSION + 1).unwrap_err();
        assert!(matches!(
            err,
            MigrationError::UnsupportedVersion {
                found: 2,
                supported: 1
            }
        ));

        let mut future = json.clone();
        future = future.replace("\"version\":1", "\"version\":99");
        let err = migrate_state_json(&future, EXECUTION_STATE_VERSION).unwrap_err();
        assert!(matches!(
            err,
            MigrationError::UnsupportedVersion { found: 99, .. }
        ));
    }
}
