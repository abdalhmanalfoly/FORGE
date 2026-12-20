//! Persistent execution state store (FORGE-026).
//!
//! Stores execution state and checkpoints as versioned JSON files using atomic
//! temp-file + rename writes and advisory file locks. Data is metadata only;
//! callers must not persist tool inputs/outputs/secrets.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::state::{EXECUTION_STATE_VERSION, ExecutionState, StateError};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to encode json for {path}: {source}")]
    Encode {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("failed to decode json for {path}: {source}")]
    Decode {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("state error: {0}")]
    State(#[from] StateError),
    #[error("execution state not found: {execution_id}")]
    NotFound { execution_id: Uuid },
    #[error("checkpoint not found: execution={execution_id} checkpoint={checkpoint_id}")]
    CheckpointNotFound {
        execution_id: Uuid,
        checkpoint_id: Uuid,
    },
    #[error("revision conflict for execution {execution_id}: expected {expected}, found {found}")]
    RevisionConflict {
        execution_id: Uuid,
        expected: u64,
        found: u64,
    },
    #[error("invalid store layout: {0}")]
    InvalidLayout(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRecord {
    pub version: u32,
    pub checkpoint_id: Uuid,
    pub execution_id: Uuid,
    pub created_at_unix_ms: u64,
    pub kind: CheckpointKind,
    /// Snapshot of execution state at checkpoint time.
    pub state: ExecutionState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredCheckpoint {
    pub checkpoint: CheckpointRecord,
    /// If true, newest checkpoint was unusable and an older valid checkpoint was selected.
    pub fell_back_from_newest: bool,
    /// Number of newer checkpoints skipped as corrupt/incompatible/invalid.
    pub skipped_newer: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointKind {
    ExecutionStart,
    OperationStarted,
    OperationFinished,
    ExecutionTerminal,
    Recovery,
    Manual,
}

impl CheckpointRecord {
    pub fn validate(&self) -> Result<(), StoreError> {
        if self.version != EXECUTION_STATE_VERSION {
            return Err(StateError::UnsupportedVersion {
                found: self.version,
                supported: EXECUTION_STATE_VERSION,
            }
            .into());
        }
        if self.checkpoint_id.is_nil() || self.execution_id.is_nil() {
            return Err(StoreError::InvalidLayout(
                "checkpoint/execution id must not be nil".into(),
            ));
        }
        if self.execution_id != self.state.execution_id {
            return Err(StoreError::InvalidLayout(
                "checkpoint execution_id does not match embedded state".into(),
            ));
        }
        match self.state.latest_checkpoint_id {
            Some(latest) if latest == self.checkpoint_id => {}
            Some(_) => {
                return Err(StoreError::InvalidLayout(
                    "checkpoint snapshot latest_checkpoint_id does not match checkpoint_id".into(),
                ));
            }
            None => {
                return Err(StoreError::InvalidLayout(
                    "checkpoint snapshot missing latest_checkpoint_id".into(),
                ));
            }
        }
        self.state.validate()?;
        Ok(())
    }

    /// Creates a checkpoint snapshot. The caller is responsible for persisting
    /// the checkpoint and the state atomically (see `save_checkpoint_and_state`).
    /// The snapshot bumps revision so every persisted checkpoint boundary has a
    /// unique monotonic revision.
    pub fn new(kind: CheckpointKind, mut state: ExecutionState, created_at_unix_ms: u64) -> Self {
        let checkpoint_id = Uuid::new_v4();
        state.latest_checkpoint_id = Some(checkpoint_id);
        state.updated_at_unix_ms = created_at_unix_ms;
        state.revision = state.revision.saturating_add(1);
        Self {
            version: EXECUTION_STATE_VERSION,
            checkpoint_id,
            execution_id: state.execution_id,
            created_at_unix_ms,
            kind,
            state,
        }
    }
}

pub trait ExecutionStateStore: Send + Sync {
    fn save_state(
        &self,
        expected_revision: Option<u64>,
        state: &ExecutionState,
    ) -> Result<(), StoreError>;
    fn load_state(&self, execution_id: Uuid) -> Result<ExecutionState, StoreError>;
    fn list_states(&self) -> Result<Vec<ExecutionState>, StoreError>;
    fn save_checkpoint(&self, checkpoint: &CheckpointRecord) -> Result<(), StoreError>;
    fn load_checkpoint(
        &self,
        execution_id: Uuid,
        checkpoint_id: Uuid,
    ) -> Result<CheckpointRecord, StoreError>;
    fn list_checkpoints(&self, execution_id: Uuid) -> Result<Vec<CheckpointRecord>, StoreError>;

    /// Atomically persists a checkpoint and the matching state snapshot under
    /// one execution lock. Implementations should write the checkpoint first.
    fn save_checkpoint_and_state(
        &self,
        checkpoint: &CheckpointRecord,
        expected_state_revision: Option<u64>,
    ) -> Result<(), StoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckpointRestoreOptions {
    /// If true, allow selecting an older valid checkpoint when newer ones are
    /// corrupt/incompatible/invalid. This is conservative: it may lose progress
    /// after the selected checkpoint, but never fabricates state.
    pub allow_fallback_to_older: bool,
}

#[derive(Debug, Clone)]
pub struct FsExecutionStateStore {
    root: PathBuf,
}

impl FsExecutionStateStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Restores the latest valid checkpoint for an execution.
    ///
    /// Validation is strict: schema/version, execution identity, operation IDs,
    /// dependency references, lifecycle/state consistency, and checkpoint id.
    ///
    /// Fallback behavior: when `allow_fallback_to_older` is enabled, corrupt or
    /// incompatible newer checkpoints are skipped and an older valid checkpoint
    /// may be selected. This is safe only in the conservative sense that it
    /// returns a previously persisted consistent snapshot (it may roll back to
    /// earlier progress; it never guesses missing effects).
    pub fn restore_latest_checkpoint(
        &self,
        execution_id: Uuid,
        options: &CheckpointRestoreOptions,
    ) -> Result<RestoredCheckpoint, StoreError> {
        self.with_execution_lock(execution_id, || {
            let dir = self.checkpoints_dir(execution_id);
            if !dir.exists() {
                return Err(StoreError::NotFound { execution_id });
            }
            let mut entries: Vec<PathBuf> = Vec::new();
            for entry in fs::read_dir(&dir).map_err(|source| StoreError::Io {
                path: dir.clone(),
                source,
            })? {
                let entry = entry.map_err(|source| StoreError::Io {
                    path: dir.clone(),
                    source,
                })?;
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json")
                    && !path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.contains(".tmp."))
                {
                    entries.push(path);
                }
            }
            // Determine newest-first order. For parseable checkpoints use
            // (created_at_unix_ms, revision). For unparseable files use file mtime
            // as a conservative hint; unparseable files are treated as candidates
            // before older valid checkpoints when mtime is newer/unknown.
            let mut candidates: Vec<(PathBuf, (u64, u64), bool)> = Vec::new(); // (path, key, parseable)
            let mut unparseable: Vec<(PathBuf, (u64, u64))> = Vec::new();
            for path in entries {
                match self.read_json::<CheckpointRecord>(&path) {
                    Ok(cp) => candidates.push((
                        path.clone(),
                        (cp.created_at_unix_ms, cp.state.revision),
                        true,
                    )),
                    Err(_) => {
                        let mtime_ms = fs::metadata(&path)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(u64::MAX); // unknown mtime => treat as newest (conservative)
                        unparseable.push((path, (mtime_ms, u64::MAX)));
                    }
                }
            }
            // Add unparseable as candidates with synthetic keys.
            for (path, key) in unparseable {
                candidates.push((path, key, false));
            }
            candidates.sort_by_key(|a| std::cmp::Reverse(a.1));

            let mut skipped_newer = 0usize;
            let mut first_error: Option<StoreError> = None;
            for (idx, (path, _, _parseable)) in candidates.iter().enumerate() {
                match self.read_json::<CheckpointRecord>(path).and_then(|cp| {
                    cp.validate()?;
                    if cp.execution_id != execution_id {
                        return Err(StoreError::InvalidLayout(
                            "checkpoint execution_id mismatch".into(),
                        ));
                    }
                    Ok(cp)
                }) {
                    Ok(cp) => {
                        return Ok(RestoredCheckpoint {
                            checkpoint: cp,
                            fell_back_from_newest: idx > 0 && skipped_newer > 0,
                            skipped_newer,
                        });
                    }
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(e);
                        }
                        skipped_newer += 1;
                        if !options.allow_fallback_to_older {
                            break;
                        }
                    }
                }
            }

            Err(first_error.unwrap_or(StoreError::NotFound { execution_id }))
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Lists execution ids that have a state directory on disk.
    ///
    /// Invalid directory names are ignored (read-only); results are sorted by
    /// UUID string for deterministic CLI output.
    pub fn list_execution_ids(&self) -> Result<Vec<Uuid>, StoreError> {
        let dir = self.executions_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|source| StoreError::Io {
            path: dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| StoreError::Io {
                path: dir.clone(),
                source,
            })?;
            let name = entry.file_name();
            if let Some(name) = name.to_str() {
                if let Ok(id) = name.parse::<Uuid>() {
                    ids.push(id);
                }
            }
        }
        ids.sort_by_key(Uuid::to_string);
        Ok(ids)
    }

    fn executions_dir(&self) -> PathBuf {
        self.root.join("executions")
    }

    fn execution_dir(&self, execution_id: Uuid) -> PathBuf {
        self.executions_dir().join(execution_id.to_string())
    }

    fn state_path(&self, execution_id: Uuid) -> PathBuf {
        self.execution_dir(execution_id).join("state.json")
    }

    fn checkpoints_dir(&self, execution_id: Uuid) -> PathBuf {
        self.execution_dir(execution_id).join("checkpoints")
    }

    fn checkpoint_path(&self, execution_id: Uuid, checkpoint_id: Uuid) -> PathBuf {
        self.checkpoints_dir(execution_id)
            .join(format!("{checkpoint_id}.json"))
    }

    fn lock_path(&self, execution_id: Uuid) -> PathBuf {
        self.execution_dir(execution_id).join(".lock")
    }

    fn ensure_dirs(&self, execution_id: Uuid) -> Result<(), StoreError> {
        let checkpoints = self.checkpoints_dir(execution_id);
        fs::create_dir_all(&checkpoints).map_err(|source| StoreError::Io {
            path: checkpoints,
            source,
        })
    }

    fn with_execution_lock<T>(
        &self,
        execution_id: Uuid,
        f: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.ensure_dirs(execution_id)?;
        let lock_path = self.lock_path(execution_id);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| StoreError::Io {
                path: lock_path.clone(),
                source,
            })?;
        FileExt::lock_exclusive(&file).map_err(|source| StoreError::Io {
            path: lock_path.clone(),
            source,
        })?;
        let result = f();
        let _ = FileExt::unlock(&file);
        result
    }

    fn atomic_write_json<T: Serialize>(&self, path: &Path, value: &T) -> Result<(), StoreError> {
        let parent = path.parent().ok_or_else(|| {
            StoreError::InvalidLayout(format!("path has no parent: {}", path.display()))
        })?;
        fs::create_dir_all(parent).map_err(|source| StoreError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let tmp = path.with_extension(format!("json.tmp.{}", Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(value).map_err(|source| StoreError::Encode {
            path: path.to_path_buf(),
            source,
        })?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(|source| StoreError::Io {
                path: tmp.clone(),
                source,
            })?;
        file.write_all(&bytes).map_err(|source| StoreError::Io {
            path: tmp.clone(),
            source,
        })?;
        file.write_all(b"\n").map_err(|source| StoreError::Io {
            path: tmp.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| StoreError::Io {
            path: tmp.clone(),
            source,
        })?;
        drop(file);
        fs::rename(&tmp, path).map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        // Best-effort directory sync for durability on platforms that support it.
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    fn read_json<T: for<'de> Deserialize<'de>>(&self, path: &Path) -> Result<T, StoreError> {
        let mut file = File::open(path).map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|source| StoreError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        serde_json::from_slice(&buf).map_err(|source| StoreError::Decode {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn now_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

impl ExecutionStateStore for FsExecutionStateStore {
    fn save_checkpoint_and_state(
        &self,
        checkpoint: &CheckpointRecord,
        expected_state_revision: Option<u64>,
    ) -> Result<(), StoreError> {
        checkpoint.validate()?;
        let execution_id = checkpoint.execution_id;
        if checkpoint.state.execution_id != execution_id {
            return Err(StoreError::InvalidLayout(
                "checkpoint/state execution_id mismatch".into(),
            ));
        }
        self.with_execution_lock(execution_id, || {
            let cp_path = self.checkpoint_path(execution_id, checkpoint.checkpoint_id);
            let state_path = self.state_path(execution_id);

            if let Some(expected) = expected_state_revision {
                if state_path.exists() {
                    let existing: ExecutionState = self.read_json(&state_path)?;
                    if existing.revision != expected {
                        return Err(StoreError::RevisionConflict {
                            execution_id,
                            expected,
                            found: existing.revision,
                        });
                    }
                } else if expected != 0 {
                    return Err(StoreError::RevisionConflict {
                        execution_id,
                        expected,
                        found: 0,
                    });
                }
            }
            if state_path.exists() {
                let existing: ExecutionState = self.read_json(&state_path)?;
                if existing.revision > checkpoint.state.revision {
                    return Err(StoreError::RevisionConflict {
                        execution_id,
                        expected: existing.revision,
                        found: checkpoint.state.revision,
                    });
                }
            }

            // Persist checkpoint first. If crash happens before state write,
            // restore can still select this checkpoint (state may lag behind).
            if cp_path.exists() {
                let existing: CheckpointRecord = self.read_json(&cp_path)?;
                if existing != *checkpoint {
                    return Err(StoreError::InvalidLayout(format!(
                        "checkpoint {} already exists with different contents",
                        checkpoint.checkpoint_id
                    )));
                }
            } else {
                self.atomic_write_json(&cp_path, checkpoint)?;
            }

            self.atomic_write_json(&state_path, &checkpoint.state)
        })
    }

    fn save_state(
        &self,
        expected_revision: Option<u64>,
        state: &ExecutionState,
    ) -> Result<(), StoreError> {
        state.validate()?;
        let execution_id = state.execution_id;
        self.with_execution_lock(execution_id, || {
            let path = self.state_path(execution_id);
            if let Some(expected) = expected_revision {
                if path.exists() {
                    let existing: ExecutionState = self.read_json(&path)?;
                    if existing.revision != expected {
                        return Err(StoreError::RevisionConflict {
                            execution_id,
                            expected,
                            found: existing.revision,
                        });
                    }
                } else if expected != 0 {
                    return Err(StoreError::RevisionConflict {
                        execution_id,
                        expected,
                        found: 0,
                    });
                }
            }
            // Never overwrite a newer revision with an older one.
            if path.exists() {
                let existing: ExecutionState = self.read_json(&path)?;
                if existing.revision > state.revision {
                    return Err(StoreError::RevisionConflict {
                        execution_id,
                        expected: existing.revision,
                        found: state.revision,
                    });
                }
            }
            self.atomic_write_json(&path, state)
        })
    }

    fn load_state(&self, execution_id: Uuid) -> Result<ExecutionState, StoreError> {
        self.with_execution_lock(execution_id, || {
            let path = self.state_path(execution_id);
            if !path.exists() {
                return Err(StoreError::NotFound { execution_id });
            }
            let state: ExecutionState = self.read_json(&path)?;
            state.validate()?;
            Ok(state)
        })
    }

    fn list_states(&self) -> Result<Vec<ExecutionState>, StoreError> {
        let dir = self.executions_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|source| StoreError::Io {
            path: dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| StoreError::Io {
                path: dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(execution_id) = Uuid::parse_str(name) else {
                continue;
            };
            // Best-effort: skip unreadable/corrupt entries during listing.
            match self.load_state(execution_id) {
                Ok(state) => out.push(state),
                Err(StoreError::NotFound { .. }) => {}
                Err(StoreError::Decode { .. }) => {}
                Err(StoreError::State(_)) => {}
                Err(e) => return Err(e),
            }
        }
        out.sort_by_key(|s| s.updated_at_unix_ms);
        Ok(out)
    }

    fn save_checkpoint(&self, checkpoint: &CheckpointRecord) -> Result<(), StoreError> {
        checkpoint.validate()?;
        let execution_id = checkpoint.execution_id;
        self.with_execution_lock(execution_id, || {
            let path = self.checkpoint_path(execution_id, checkpoint.checkpoint_id);
            // Checkpoints are immutable; never overwrite an existing checkpoint id.
            if path.exists() {
                let existing: CheckpointRecord = self.read_json(&path)?;
                if existing != *checkpoint {
                    return Err(StoreError::InvalidLayout(format!(
                        "checkpoint {} already exists with different contents",
                        checkpoint.checkpoint_id
                    )));
                }
                return Ok(());
            }
            self.atomic_write_json(&path, checkpoint)
        })
    }

    fn load_checkpoint(
        &self,
        execution_id: Uuid,
        checkpoint_id: Uuid,
    ) -> Result<CheckpointRecord, StoreError> {
        self.with_execution_lock(execution_id, || {
            let path = self.checkpoint_path(execution_id, checkpoint_id);
            if !path.exists() {
                return Err(StoreError::CheckpointNotFound {
                    execution_id,
                    checkpoint_id,
                });
            }
            let cp: CheckpointRecord = self.read_json(&path)?;
            cp.validate()?;
            Ok(cp)
        })
    }

    fn list_checkpoints(&self, execution_id: Uuid) -> Result<Vec<CheckpointRecord>, StoreError> {
        self.with_execution_lock(execution_id, || {
            let dir = self.checkpoints_dir(execution_id);
            if !dir.exists() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for entry in fs::read_dir(&dir).map_err(|source| StoreError::Io {
                path: dir.clone(),
                source,
            })? {
                let entry = entry.map_err(|source| StoreError::Io {
                    path: dir.clone(),
                    source,
                })?;
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                // Skip temp files.
                if path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.contains(".tmp."))
                {
                    continue;
                }
                match self.read_json::<CheckpointRecord>(&path) {
                    Ok(cp) => {
                        if cp.execution_id == execution_id && cp.validate().is_ok() {
                            out.push(cp);
                        }
                    }
                    Err(StoreError::Decode { .. }) => {}
                    Err(StoreError::State(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            out.sort_by_key(|c| (c.created_at_unix_ms, c.state.revision));
            Ok(out)
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ExecutionLifecycle, OperationRunStatus};
    use forge_core::{ExecutionMode, Operation, Task, TaskStatus};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn sample_task() -> Task {
        Task {
            id: Uuid::new_v4(),
            name: "t".into(),
            description: String::new(),
            operations: vec![
                Operation::new("calculator", json!({"operation":"add","a":1,"b":2})).with_id("a"),
                Operation::new("calculator", json!({"operation":"add","a":3,"b":4}))
                    .with_id("b")
                    .with_depends_on(["a"]),
            ],
            mode: ExecutionMode::Sequential,
            timeout_ms: 30_000,
            status: TaskStatus::Pending,
        }
    }

    fn sample_state() -> ExecutionState {
        let mut side = BTreeMap::new();
        side.insert("calculator".to_string(), false);
        ExecutionState::new(&sample_task(), &side, 1000)
    }

    #[test]
    fn save_load_and_list_state_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let mut state = sample_state();
        store.save_state(None, &state).unwrap();
        let loaded = store.load_state(state.execution_id).unwrap();
        assert_eq!(loaded, state);

        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1001)
            .unwrap();
        store.save_state(Some(0), &state).unwrap();
        let listed = store.list_states().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].lifecycle, ExecutionLifecycle::Running);
        assert_eq!(listed[0].revision, 1);
    }

    #[test]
    fn revision_conflict_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let mut state = sample_state();
        store.save_state(None, &state).unwrap();
        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1001)
            .unwrap();
        store.save_state(Some(0), &state).unwrap();
        let stale = ExecutionState {
            revision: 0,
            ..state.clone()
        };
        let err = store.save_state(Some(0), &stale).unwrap_err();
        assert!(matches!(err, StoreError::RevisionConflict { .. }));
    }

    #[test]
    fn corrupt_state_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let state = sample_state();
        store.save_state(None, &state).unwrap();
        let path = store.state_path(state.execution_id);
        fs::write(&path, "{not json").unwrap();
        let err = store.load_state(state.execution_id).unwrap_err();
        assert!(matches!(err, StoreError::Decode { .. }));
    }

    #[test]
    fn checkpoint_save_load_list_and_immutability() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let mut state = sample_state();
        store.save_state(None, &state).unwrap();
        let cp = CheckpointRecord::new(CheckpointKind::ExecutionStart, state.clone(), 1001);
        store.save_checkpoint(&cp).unwrap();
        let loaded = store
            .load_checkpoint(state.execution_id, cp.checkpoint_id)
            .unwrap();
        assert_eq!(loaded, cp);
        store.save_checkpoint(&cp).unwrap();

        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1002)
            .unwrap();
        let mut bad = cp.clone();
        bad.state = state.clone();
        let err = store.save_checkpoint(&bad).unwrap_err();
        assert!(matches!(err, StoreError::InvalidLayout(_)));

        state
            .transition_operation("a", OperationRunStatus::Running, 1003)
            .unwrap();
        let cp2 = CheckpointRecord::new(CheckpointKind::OperationStarted, state.clone(), 1003);
        store.save_checkpoint(&cp2).unwrap();
        let list = store.list_checkpoints(state.execution_id).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].checkpoint_id, cp.checkpoint_id);
        assert_eq!(list[1].checkpoint_id, cp2.checkpoint_id);
    }

    #[test]
    fn unsupported_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let mut state = sample_state();
        state.version = 999;
        let err = store.save_state(None, &state).unwrap_err();
        assert!(matches!(
            err,
            StoreError::State(StateError::UnsupportedVersion { .. })
        ));
    }

    #[test]
    fn missing_state_returns_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let err = store.load_state(Uuid::new_v4()).unwrap_err();
        assert!(matches!(err, StoreError::NotFound { .. }));
    }

    #[test]
    fn restore_latest_checkpoint_falls_back_to_older_valid_when_newest_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let mut state = sample_state();
        store.save_state(None, &state).unwrap();
        let cp1 = CheckpointRecord::new(CheckpointKind::ExecutionStart, state.clone(), 1001);
        store.save_checkpoint(&cp1).unwrap();

        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1002)
            .unwrap();
        let cp2 = CheckpointRecord::new(CheckpointKind::OperationStarted, state.clone(), 1002);
        store.save_checkpoint(&cp2).unwrap();

        // Corrupt the newest checkpoint file.
        let newest_path = store.checkpoint_path(state.execution_id, cp2.checkpoint_id);
        fs::write(&newest_path, "{not json").unwrap();

        // Default is conservative: do not silently fall back.
        let err = store
            .restore_latest_checkpoint(state.execution_id, &CheckpointRestoreOptions::default())
            .unwrap_err();
        assert!(matches!(err, StoreError::Decode { .. }));

        let restored = store
            .restore_latest_checkpoint(
                state.execution_id,
                &CheckpointRestoreOptions {
                    allow_fallback_to_older: true,
                },
            )
            .unwrap();
        assert_eq!(restored.checkpoint.checkpoint_id, cp1.checkpoint_id);
        assert!(restored.fell_back_from_newest);
        assert_eq!(restored.skipped_newer, 1);
    }

    #[test]
    fn restore_latest_checkpoint_rejects_when_fallback_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let state = sample_state();
        store.save_state(None, &state).unwrap();
        let cp1 = CheckpointRecord::new(CheckpointKind::ExecutionStart, state.clone(), 1001);
        store.save_checkpoint(&cp1).unwrap();
        let newest_path = store.checkpoint_path(state.execution_id, cp1.checkpoint_id);
        fs::write(&newest_path, "{not json").unwrap();
        let err = store
            .restore_latest_checkpoint(
                state.execution_id,
                &CheckpointRestoreOptions {
                    allow_fallback_to_older: false,
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Decode { .. }));
    }

    #[test]
    fn restore_rejects_incompatible_version_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let state = sample_state();
        let mut cp = CheckpointRecord::new(CheckpointKind::ExecutionStart, state.clone(), 1001);
        cp.version = 999;
        // Write manually to simulate future/foreign file.
        let path = store.checkpoint_path(state.execution_id, cp.checkpoint_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&cp).unwrap()).unwrap();
        let err = store
            .restore_latest_checkpoint(state.execution_id, &CheckpointRestoreOptions::default())
            .unwrap_err();
        assert!(matches!(
            err,
            StoreError::State(StateError::UnsupportedVersion { .. })
        ));
    }

    #[test]
    fn restore_rejects_invalid_dependency_reference() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let mut state = sample_state();
        state.operations[1].depends_on = vec!["missing".to_string()];
        state.touch(1001);
        let cp = CheckpointRecord::new(CheckpointKind::Manual, state, 1001);
        // bypass save_checkpoint validation by writing directly
        let path = store.checkpoint_path(cp.execution_id, cp.checkpoint_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&cp).unwrap()).unwrap();
        let err = store
            .restore_latest_checkpoint(cp.execution_id, &CheckpointRestoreOptions::default())
            .unwrap_err();
        assert!(matches!(err, StoreError::State(StateError::Invalid(_))));
    }

    #[test]
    fn checkpoint_new_captures_consistent_snapshot() {
        let state = sample_state();
        let cp = CheckpointRecord::new(CheckpointKind::ExecutionStart, state.clone(), 1234);
        assert_eq!(cp.execution_id, state.execution_id);
        assert_eq!(cp.state.latest_checkpoint_id, Some(cp.checkpoint_id));
        assert_eq!(cp.state.revision, state.revision + 1);
        cp.validate().unwrap();
    }

    #[test]
    fn restore_rejects_execution_id_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsExecutionStateStore::new(dir.path());
        let state = sample_state();
        let mut cp = CheckpointRecord::new(CheckpointKind::ExecutionStart, state.clone(), 1001);
        cp.execution_id = Uuid::new_v4(); // mismatch with embedded state
        let path = store.checkpoint_path(state.execution_id, cp.checkpoint_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&cp).unwrap()).unwrap();
        let err = store
            .restore_latest_checkpoint(state.execution_id, &CheckpointRestoreOptions::default())
            .unwrap_err();
        assert!(matches!(
            err,
            StoreError::InvalidLayout(_) | StoreError::State(_)
        ));
    }

    #[test]
    fn concurrent_state_saves_conflict_or_serialize_safely() {
        use std::sync::Arc;
        use std::thread;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FsExecutionStateStore::new(dir.path()));
        let mut state = sample_state();
        store.save_state(None, &state).unwrap();
        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1001)
            .unwrap();
        store.save_state(Some(0), &state).unwrap();
        let s1 = store.clone();
        let s2 = store.clone();
        let mut a = state.clone();
        let mut b = state.clone();
        a.transition_operation("a", OperationRunStatus::Running, 1002)
            .unwrap();
        b.transition_operation("a", OperationRunStatus::Running, 1003)
            .unwrap();
        let t1 = thread::spawn(move || s1.save_state(Some(1), &a));
        let t2 = thread::spawn(move || s2.save_state(Some(1), &b));
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        // Exactly one should win; the other must see conflict.
        assert!(r1.is_ok() ^ r2.is_ok());
        let err = if let Err(err) = r1 {
            err
        } else {
            r2.unwrap_err()
        };
        assert!(matches!(err, StoreError::RevisionConflict { .. }));
        let loaded = store.load_state(state.execution_id).unwrap();
        assert_eq!(loaded.revision, 2);
        assert_eq!(
            loaded.operation("a").unwrap().status,
            OperationRunStatus::Running
        );
    }
}
