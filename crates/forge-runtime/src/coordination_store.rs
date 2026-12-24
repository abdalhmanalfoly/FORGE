//! Filesystem-backed CoordinationStateStore (FORGE-055).
//!
//! Mirrors V1.4 execution store safety primitives: atomic temp+fsync+rename,
//! advisory file lock, revision conflict detection, immutable checkpoint IDs.
//! Stores redacted coordination state only.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use forge_core::SessionId;

use crate::coordination_state::{
    COORDINATION_STATE_VERSION, CoordinationState, CoordinationStateError, CoordinationStateStore,
    CoordinationStateStoreError, CoordinatorLease, CoordinatorLeaseStore, LEASE_SCHEMA_VERSION,
    LeaseError, LeaseStatus,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationCheckpointRecord {
    pub version: u32,
    pub checkpoint_id: Uuid,
    pub coordination_id: Uuid,
    pub created_at_unix_ms: u64,
    pub kind: CoordinationCheckpointKind,
    /// Snapshot of coordination state at checkpoint time.
    pub state: CoordinationState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationCheckpointKind {
    SessionStart,
    StepAssignment,
    MessageTransition,
    ChildLinkage,
    Hitl,
    Blocked,
    Terminal,
    Recovery,
    Manual,
}

impl CoordinationCheckpointRecord {
    pub fn validate(&self) -> Result<(), CoordinationStateStoreError> {
        if self.version != COORDINATION_STATE_VERSION {
            return Err(CoordinationStateError::UnsupportedVersion {
                found: self.version,
                supported: COORDINATION_STATE_VERSION,
            }
            .into());
        }
        if self.checkpoint_id.is_nil() || self.coordination_id.is_nil() {
            return Err(CoordinationStateStoreError::InvalidLayout(
                "checkpoint/coordination id must not be nil".into(),
            ));
        }
        if self.coordination_id != self.state.coordination_id {
            return Err(CoordinationStateStoreError::InvalidLayout(
                "checkpoint coordination_id does not match embedded state".into(),
            ));
        }
        match self.state.latest_checkpoint_id {
            Some(latest) if latest == self.checkpoint_id => {}
            Some(_) => {
                return Err(CoordinationStateStoreError::InvalidLayout(
                    "checkpoint snapshot latest_checkpoint_id does not match checkpoint_id".into(),
                ));
            }
            None => {
                return Err(CoordinationStateStoreError::InvalidLayout(
                    "checkpoint snapshot missing latest_checkpoint_id".into(),
                ));
            }
        }
        self.state.validate()?;
        Ok(())
    }

    /// Creates a checkpoint snapshot. Bumps revision and assigns immutable checkpoint ID.
    pub fn new(
        kind: CoordinationCheckpointKind,
        mut state: CoordinationState,
        created_at_unix_ms: u64,
    ) -> Self {
        let checkpoint_id = Uuid::new_v4();
        state.latest_checkpoint_id = Some(checkpoint_id);
        state.updated_at_unix_ms = created_at_unix_ms;
        state.revision = state.revision.saturating_add(1);
        Self {
            version: COORDINATION_STATE_VERSION,
            checkpoint_id,
            coordination_id: state.coordination_id,
            created_at_unix_ms,
            kind,
            state,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CoordinationCheckpointRestoreOptions {
    /// If true, allow selecting an older valid checkpoint when newer ones are
    /// corrupt/incompatible/invalid. Conservative: may roll back progress but
    /// never fabricates state.
    pub allow_fallback_to_older: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredCoordinationCheckpoint {
    pub checkpoint: CoordinationCheckpointRecord,
    pub fell_back_from_newest: bool,
    pub skipped_newer: usize,
}

pub trait CoordinationCheckpointStore: CoordinationStateStore {
    fn save_checkpoint(
        &self,
        checkpoint: &CoordinationCheckpointRecord,
    ) -> Result<(), CoordinationStateStoreError>;
    fn load_checkpoint(
        &self,
        coordination_id: Uuid,
        checkpoint_id: Uuid,
    ) -> Result<CoordinationCheckpointRecord, CoordinationStateStoreError>;
    fn list_checkpoints(
        &self,
        coordination_id: Uuid,
    ) -> Result<Vec<CoordinationCheckpointRecord>, CoordinationStateStoreError>;
    fn save_checkpoint_and_state(
        &self,
        checkpoint: &CoordinationCheckpointRecord,
        expected_state_revision: Option<u64>,
    ) -> Result<(), CoordinationStateStoreError>;
}

#[derive(Debug, Clone)]
pub struct FsCoordinationStateStore {
    root: PathBuf,
}

impl FsCoordinationStateStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn now_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    fn coordinations_dir(&self) -> PathBuf {
        self.root.join("coordinations")
    }
    fn coordination_dir(&self, id: Uuid) -> PathBuf {
        self.coordinations_dir().join(id.to_string())
    }
    fn state_path(&self, id: Uuid) -> PathBuf {
        self.coordination_dir(id).join("state.json")
    }
    fn checkpoints_dir(&self, id: Uuid) -> PathBuf {
        self.coordination_dir(id).join("checkpoints")
    }
    fn checkpoint_path(&self, id: Uuid, cp: Uuid) -> PathBuf {
        self.checkpoints_dir(id).join(format!("{cp}.json"))
    }
    fn lock_path(&self, id: Uuid) -> PathBuf {
        self.coordination_dir(id).join(".lock")
    }
    /// Single leases file avoids deriving filesystem paths from untrusted
    /// session identifiers (path separators, `..`, Windows-invalid characters).
    fn lease_path(&self) -> PathBuf {
        self.root.join("leases").join("leases.json")
    }

    fn ensure_dirs(&self, id: Uuid) -> Result<(), CoordinationStateStoreError> {
        let checkpoints = self.checkpoints_dir(id);
        fs::create_dir_all(&checkpoints).map_err(|source| CoordinationStateStoreError::Io {
            path: checkpoints,
            source,
        })
    }

    fn with_lock<T>(
        &self,
        id: Uuid,
        f: impl FnOnce() -> Result<T, CoordinationStateStoreError>,
    ) -> Result<T, CoordinationStateStoreError> {
        self.ensure_dirs(id)?;
        let lock_path = self.lock_path(id);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| CoordinationStateStoreError::Io {
                path: lock_path.clone(),
                source,
            })?;
        FileExt::lock_exclusive(&file).map_err(|source| CoordinationStateStoreError::Io {
            path: lock_path.clone(),
            source,
        })?;
        let result = f();
        let _ = FileExt::unlock(&file);
        result
    }

    fn with_lease_lock<T>(
        &self,
        f: impl FnOnce() -> Result<T, LeaseError>,
    ) -> Result<T, LeaseError> {
        let dir = self.root.join("leases");
        fs::create_dir_all(&dir).map_err(|source| CoordinationStateStoreError::Io {
            path: dir.clone(),
            source,
        })?;
        let lock_path = dir.join(".lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| CoordinationStateStoreError::Io {
                path: lock_path.clone(),
                source,
            })?;
        FileExt::lock_exclusive(&file).map_err(|source| CoordinationStateStoreError::Io {
            path: lock_path.clone(),
            source,
        })?;
        let result = f();
        let _ = FileExt::unlock(&file);
        result
    }

    fn read_leases(&self) -> Result<BTreeMap<String, CoordinatorLease>, LeaseError> {
        let path = self.lease_path();
        let leases: BTreeMap<String, CoordinatorLease> = match self.read_json(&path) {
            Ok(map) => map,
            Err(CoordinationStateStoreError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(BTreeMap::new());
            }
            Err(e) => return Err(e.into()),
        };
        for (key, lease) in &leases {
            lease.validate()?;
            if key != lease.session_id.as_str() {
                return Err(LeaseError::Invalid(
                    "lease map key does not match lease session_id".into(),
                ));
            }
        }
        Ok(leases)
    }

    fn read_lease(&self, session_id: &SessionId) -> Result<Option<CoordinatorLease>, LeaseError> {
        Ok(self.read_leases()?.get(session_id.as_str()).cloned())
    }

    fn atomic_write_json<T: Serialize>(
        &self,
        path: &Path,
        value: &T,
    ) -> Result<(), CoordinationStateStoreError> {
        let parent = path.parent().ok_or_else(|| {
            CoordinationStateStoreError::InvalidLayout(format!(
                "path has no parent: {}",
                path.display()
            ))
        })?;
        fs::create_dir_all(parent).map_err(|source| CoordinationStateStoreError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let tmp = path.with_extension(format!("json.tmp.{}", Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(value).map_err(|source| {
            CoordinationStateStoreError::Encode {
                path: path.to_path_buf(),
                source,
            }
        })?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(|source| CoordinationStateStoreError::Io {
                path: tmp.clone(),
                source,
            })?;
        file.write_all(&bytes)
            .map_err(|source| CoordinationStateStoreError::Io {
                path: tmp.clone(),
                source,
            })?;
        file.write_all(b"\n")
            .map_err(|source| CoordinationStateStoreError::Io {
                path: tmp.clone(),
                source,
            })?;
        file.sync_all()
            .map_err(|source| CoordinationStateStoreError::Io {
                path: tmp.clone(),
                source,
            })?;
        drop(file);
        fs::rename(&tmp, path).map_err(|source| CoordinationStateStoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    fn read_json<T: for<'de> Deserialize<'de>>(
        &self,
        path: &Path,
    ) -> Result<T, CoordinationStateStoreError> {
        let mut file = File::open(path).map_err(|source| CoordinationStateStoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|source| CoordinationStateStoreError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        serde_json::from_slice(&buf).map_err(|source| CoordinationStateStoreError::Decode {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn restore_latest_checkpoint(
        &self,
        coordination_id: Uuid,
        options: &CoordinationCheckpointRestoreOptions,
    ) -> Result<RestoredCoordinationCheckpoint, CoordinationStateStoreError> {
        self.with_lock(coordination_id, || {
            let dir = self.checkpoints_dir(coordination_id);
            if !dir.exists() {
                return Err(CoordinationStateStoreError::NotFound { coordination_id });
            }
            let mut entries: Vec<PathBuf> = Vec::new();
            for entry in fs::read_dir(&dir).map_err(|source| CoordinationStateStoreError::Io {
                path: dir.clone(),
                source,
            })? {
                let entry = entry.map_err(|source| CoordinationStateStoreError::Io {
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
            let mut candidates: Vec<(PathBuf, (u64, u64), bool)> = Vec::new();
            let mut unparseable: Vec<(PathBuf, (u64, u64))> = Vec::new();
            for path in entries {
                match self.read_json::<CoordinationCheckpointRecord>(&path) {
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
                            .unwrap_or(u64::MAX);
                        unparseable.push((path, (mtime_ms, u64::MAX)));
                    }
                }
            }
            for (path, key) in unparseable {
                candidates.push((path, key, false));
            }
            candidates.sort_by_key(|a| std::cmp::Reverse(a.1));

            let mut skipped_newer = 0usize;
            let mut first_error: Option<CoordinationStateStoreError> = None;
            for (idx, (path, _, _)) in candidates.iter().enumerate() {
                match self
                    .read_json::<CoordinationCheckpointRecord>(path)
                    .and_then(|cp| {
                        cp.validate()?;
                        if cp.coordination_id != coordination_id {
                            return Err(CoordinationStateStoreError::InvalidLayout(
                                "checkpoint coordination_id mismatch".into(),
                            ));
                        }
                        Ok(cp)
                    }) {
                    Ok(cp) => {
                        return Ok(RestoredCoordinationCheckpoint {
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
            Err(first_error.unwrap_or(CoordinationStateStoreError::NotFound { coordination_id }))
        })
    }

    pub fn list_coordination_ids(&self) -> Result<Vec<Uuid>, CoordinationStateStoreError> {
        let dir = self.coordinations_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|source| CoordinationStateStoreError::Io {
            path: dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| CoordinationStateStoreError::Io {
                path: dir.clone(),
                source,
            })?;
            if let Some(name) = entry.file_name().to_str() {
                if let Ok(id) = name.parse::<Uuid>() {
                    ids.push(id);
                }
            }
        }
        ids.sort_by_key(Uuid::to_string);
        Ok(ids)
    }
}

impl CoordinationStateStore for FsCoordinationStateStore {
    fn save_state(
        &self,
        expected_revision: Option<u64>,
        state: &CoordinationState,
    ) -> Result<(), CoordinationStateStoreError> {
        state.validate()?;
        let id = state.coordination_id;
        self.with_lock(id, || {
            let path = self.state_path(id);
            if let Some(expected) = expected_revision {
                if path.exists() {
                    let existing: CoordinationState = self.read_json(&path)?;
                    if existing.revision != expected {
                        return Err(CoordinationStateStoreError::RevisionConflict {
                            coordination_id: id,
                            expected,
                            found: existing.revision,
                        });
                    }
                } else if expected != 0 {
                    return Err(CoordinationStateStoreError::RevisionConflict {
                        coordination_id: id,
                        expected,
                        found: 0,
                    });
                }
            } else if path.exists() {
                let existing: CoordinationState = self.read_json(&path)?;
                if existing.revision > state.revision {
                    return Err(CoordinationStateStoreError::RevisionConflict {
                        coordination_id: id,
                        expected: existing.revision,
                        found: state.revision,
                    });
                }
            }
            self.atomic_write_json(&path, state)
        })
    }

    fn load_state(
        &self,
        coordination_id: Uuid,
    ) -> Result<CoordinationState, CoordinationStateStoreError> {
        self.with_lock(coordination_id, || {
            let path = self.state_path(coordination_id);
            if !path.exists() {
                return Err(CoordinationStateStoreError::NotFound { coordination_id });
            }
            let state: CoordinationState = self.read_json(&path)?;
            state.validate()?;
            if state.coordination_id != coordination_id {
                return Err(CoordinationStateStoreError::InvalidLayout(
                    "state coordination_id mismatch".into(),
                ));
            }
            Ok(state)
        })
    }

    fn list_states(&self) -> Result<Vec<CoordinationState>, CoordinationStateStoreError> {
        let mut out = Vec::new();
        for id in self.list_coordination_ids()? {
            match self.load_state(id) {
                Ok(s) => out.push(s),
                Err(CoordinationStateStoreError::NotFound { .. }) => {}
                Err(e) => return Err(e),
            }
        }
        out.sort_by(|a, b| {
            a.coordination_id
                .to_string()
                .cmp(&b.coordination_id.to_string())
        });
        Ok(out)
    }
}

impl CoordinatorLeaseStore for FsCoordinationStateStore {
    fn load_lease(&self, session_id: &SessionId) -> Result<Option<CoordinatorLease>, LeaseError> {
        self.with_lease_lock(|| self.read_lease(session_id))
    }

    fn acquire_lease(
        &self,
        session_id: &SessionId,
        owner_id: Uuid,
        lease_epoch: u64,
        ttl_ms: u64,
        now_unix_ms: u64,
    ) -> Result<CoordinatorLease, LeaseError> {
        if owner_id.is_nil() || lease_epoch == 0 || ttl_ms == 0 {
            return Err(LeaseError::Invalid("invalid lease parameters".into()));
        }
        self.with_lease_lock(|| {
            let mut leases = self.read_leases()?;
            if let Some(cur) = leases.get(session_id.as_str()) {
                if cur.is_active_at(now_unix_ms) {
                    return Err(LeaseError::LeaseStillActive);
                }
                if lease_epoch != cur.lease_epoch.saturating_add(1) {
                    return Err(LeaseError::Invalid(
                        "lease epoch must increment by one".into(),
                    ));
                }
            } else if lease_epoch != 1 {
                return Err(LeaseError::Invalid("initial lease epoch must be 1".into()));
            }
            let lease = CoordinatorLease {
                schema_version: LEASE_SCHEMA_VERSION,
                session_id: session_id.clone(),
                owner_id,
                lease_epoch,
                acquired_at_unix_ms: now_unix_ms,
                expires_at_unix_ms: now_unix_ms.saturating_add(ttl_ms),
                last_heartbeat_unix_ms: now_unix_ms,
                status: LeaseStatus::Active,
            };
            lease.validate()?;
            leases.insert(session_id.as_str().to_owned(), lease.clone());
            self.atomic_write_json(&self.lease_path(), &leases)?;
            Ok(lease)
        })
    }

    fn renew_lease(
        &self,
        session_id: &SessionId,
        owner_id: Uuid,
        lease_epoch: u64,
        ttl_ms: u64,
        now_unix_ms: u64,
    ) -> Result<CoordinatorLease, LeaseError> {
        if owner_id.is_nil() || lease_epoch == 0 || ttl_ms == 0 {
            return Err(LeaseError::Invalid("invalid lease parameters".into()));
        }
        self.with_lease_lock(|| {
            let mut leases = self.read_leases()?;
            let Some(cur) = leases.get(session_id.as_str()).cloned() else {
                return Err(LeaseError::Fenced {
                    expected_owner: owner_id,
                    expected_epoch: lease_epoch,
                    found_owner: None,
                    found_epoch: None,
                });
            };
            if cur.owner_id != owner_id || cur.lease_epoch != lease_epoch {
                return Err(LeaseError::Fenced {
                    expected_owner: owner_id,
                    expected_epoch: lease_epoch,
                    found_owner: Some(cur.owner_id),
                    found_epoch: Some(cur.lease_epoch),
                });
            }
            if !cur.is_active_at(now_unix_ms) {
                return Err(LeaseError::LeaseExpired);
            }
            let mut renewed = cur;
            renewed.last_heartbeat_unix_ms = now_unix_ms;
            renewed.expires_at_unix_ms = now_unix_ms.saturating_add(ttl_ms);
            renewed.status = LeaseStatus::Active;
            renewed.validate()?;
            leases.insert(session_id.as_str().to_owned(), renewed.clone());
            self.atomic_write_json(&self.lease_path(), &leases)?;
            Ok(renewed)
        })
    }
}

impl CoordinationCheckpointStore for FsCoordinationStateStore {
    fn save_checkpoint(
        &self,
        checkpoint: &CoordinationCheckpointRecord,
    ) -> Result<(), CoordinationStateStoreError> {
        checkpoint.validate()?;
        let id = checkpoint.coordination_id;
        self.with_lock(id, || {
            let path = self.checkpoint_path(id, checkpoint.checkpoint_id);
            if path.exists() {
                let existing: CoordinationCheckpointRecord = self.read_json(&path)?;
                if existing != *checkpoint {
                    return Err(CoordinationStateStoreError::InvalidLayout(format!(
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
        coordination_id: Uuid,
        checkpoint_id: Uuid,
    ) -> Result<CoordinationCheckpointRecord, CoordinationStateStoreError> {
        self.with_lock(coordination_id, || {
            let path = self.checkpoint_path(coordination_id, checkpoint_id);
            if !path.exists() {
                return Err(CoordinationStateStoreError::CheckpointNotFound {
                    coordination_id,
                    checkpoint_id,
                });
            }
            let cp: CoordinationCheckpointRecord = self.read_json(&path)?;
            cp.validate()?;
            if cp.coordination_id != coordination_id || cp.checkpoint_id != checkpoint_id {
                return Err(CoordinationStateStoreError::InvalidLayout(
                    "checkpoint id mismatch".into(),
                ));
            }
            Ok(cp)
        })
    }

    fn list_checkpoints(
        &self,
        coordination_id: Uuid,
    ) -> Result<Vec<CoordinationCheckpointRecord>, CoordinationStateStoreError> {
        self.with_lock(coordination_id, || {
            let dir = self.checkpoints_dir(coordination_id);
            if !dir.exists() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for entry in fs::read_dir(&dir).map_err(|source| CoordinationStateStoreError::Io {
                path: dir.clone(),
                source,
            })? {
                let entry = entry.map_err(|source| CoordinationStateStoreError::Io {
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
                let cp: CoordinationCheckpointRecord = self.read_json(&path)?;
                cp.validate()?;
                out.push(cp);
            }
            out.sort_by_key(|c| {
                (
                    c.created_at_unix_ms,
                    c.state.revision,
                    c.checkpoint_id.to_string(),
                )
            });
            Ok(out)
        })
    }

    fn save_checkpoint_and_state(
        &self,
        checkpoint: &CoordinationCheckpointRecord,
        expected_state_revision: Option<u64>,
    ) -> Result<(), CoordinationStateStoreError> {
        checkpoint.validate()?;
        let id = checkpoint.coordination_id;
        if checkpoint.state.coordination_id != id {
            return Err(CoordinationStateStoreError::InvalidLayout(
                "checkpoint/state coordination_id mismatch".into(),
            ));
        }
        self.with_lock(id, || {
            let cp_path = self.checkpoint_path(id, checkpoint.checkpoint_id);
            let state_path = self.state_path(id);
            if let Some(expected) = expected_state_revision {
                if state_path.exists() {
                    let existing: CoordinationState = self.read_json(&state_path)?;
                    if existing.revision != expected {
                        return Err(CoordinationStateStoreError::RevisionConflict {
                            coordination_id: id,
                            expected,
                            found: existing.revision,
                        });
                    }
                } else if expected != 0 {
                    return Err(CoordinationStateStoreError::RevisionConflict {
                        coordination_id: id,
                        expected,
                        found: 0,
                    });
                }
            }
            if state_path.exists() {
                let existing: CoordinationState = self.read_json(&state_path)?;
                if existing.revision > checkpoint.state.revision {
                    return Err(CoordinationStateStoreError::RevisionConflict {
                        coordination_id: id,
                        expected: existing.revision,
                        found: checkpoint.state.revision,
                    });
                }
            }
            if cp_path.exists() {
                let existing: CoordinationCheckpointRecord = self.read_json(&cp_path)?;
                if existing != *checkpoint {
                    return Err(CoordinationStateStoreError::InvalidLayout(format!(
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination_state::{CoordinationAgentState, CoordinationState};
    use forge_core::{AgentId, AgentLifecycle, SessionContext, SessionId, TeamId, WorkflowId};
    use std::fs;

    fn session() -> SessionId {
        SessionId::new("sess-1").unwrap()
    }
    fn base_state() -> CoordinationState {
        let s = session();
        CoordinationState::new(
            Uuid::new_v4(),
            s.clone(),
            TeamId::new("team-1").unwrap(),
            WorkflowId::new("wf-1").unwrap(),
            SessionContext::new(s),
            10,
        )
        .unwrap()
    }

    #[test]
    fn save_load_and_list_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let mut s = base_state();
        s.revision = 1;
        store.save_state(None, &s).unwrap();
        let loaded = store.load_state(s.coordination_id).unwrap();
        assert_eq!(loaded, s);
        let listed = store.list_states().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].coordination_id, s.coordination_id);
    }

    #[test]
    fn revision_conflict_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let mut s = base_state();
        s.revision = 1;
        store.save_state(None, &s).unwrap();
        let mut stale = s.clone();
        stale.updated_at_unix_ms = 20;
        stale.revision = 2;
        // expected revision wrong
        let err = store.save_state(Some(99), &stale).unwrap_err();
        assert!(matches!(
            err,
            CoordinationStateStoreError::RevisionConflict { .. }
        ));
        // stale revision lower than existing also conflicts
        stale.revision = 0;
        let err = store.save_state(None, &stale).unwrap_err();
        assert!(matches!(
            err,
            CoordinationStateStoreError::RevisionConflict { .. }
        ));
    }

    #[test]
    fn checkpoint_is_immutable_and_atomic_with_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let s = base_state();
        let cp = CoordinationCheckpointRecord::new(
            CoordinationCheckpointKind::SessionStart,
            s.clone(),
            10,
        );
        store.save_checkpoint_and_state(&cp, Some(0)).unwrap();
        // same content ok
        store.save_checkpoint(&cp).unwrap();
        // different content same id rejected
        let mut tampered = cp.clone();
        tampered.state.updated_at_unix_ms = 999;
        let err = store.save_checkpoint(&tampered).unwrap_err();
        assert!(format!("{err}").contains("already exists with different contents"));

        let loaded = store
            .load_checkpoint(cp.coordination_id, cp.checkpoint_id)
            .unwrap();
        assert_eq!(loaded, cp);
        let state = store.load_state(cp.coordination_id).unwrap();
        assert_eq!(state.latest_checkpoint_id, Some(cp.checkpoint_id));
        assert_eq!(state.revision, 1);
    }

    #[test]
    fn restore_latest_checkpoint_falls_back_when_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let s = base_state();
        let cp1 = CoordinationCheckpointRecord::new(
            CoordinationCheckpointKind::SessionStart,
            s.clone(),
            10,
        );
        store.save_checkpoint_and_state(&cp1, Some(0)).unwrap();
        let mut s2 = cp1.state.clone();
        s2.agents.insert(
            "a1".into(),
            CoordinationAgentState {
                agent_id: AgentId::new("a1").unwrap(),
                lifecycle: AgentLifecycle::Ready,
            },
        );
        let cp2 =
            CoordinationCheckpointRecord::new(CoordinationCheckpointKind::StepAssignment, s2, 20);
        store
            .save_checkpoint_and_state(&cp2, Some(cp1.state.revision))
            .unwrap();

        // corrupt newest
        let cp2_path = store.checkpoint_path(cp2.coordination_id, cp2.checkpoint_id);
        fs::write(&cp2_path, "{not json").unwrap();

        let restored = store
            .restore_latest_checkpoint(
                cp2.coordination_id,
                &CoordinationCheckpointRestoreOptions {
                    allow_fallback_to_older: true,
                },
            )
            .unwrap();
        assert_eq!(restored.checkpoint.checkpoint_id, cp1.checkpoint_id);
        assert!(restored.fell_back_from_newest);
        assert_eq!(restored.skipped_newer, 1);

        // no fallback => error
        let err = store
            .restore_latest_checkpoint(
                cp2.coordination_id,
                &CoordinationCheckpointRestoreOptions {
                    allow_fallback_to_older: false,
                },
            )
            .unwrap_err();
        assert!(matches!(err, CoordinationStateStoreError::Decode { .. }));
    }

    #[test]
    fn partial_write_recovery_checkpoint_without_state_is_restorable() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let s = base_state();
        let cp = CoordinationCheckpointRecord::new(
            CoordinationCheckpointKind::SessionStart,
            s.clone(),
            10,
        );
        // simulate crash after checkpoint write but before state write
        store.save_checkpoint(&cp).unwrap();
        let state_err = store.load_state(cp.coordination_id).unwrap_err();
        assert!(matches!(
            state_err,
            CoordinationStateStoreError::NotFound { .. }
        ));
        let restored = store
            .restore_latest_checkpoint(
                cp.coordination_id,
                &CoordinationCheckpointRestoreOptions {
                    allow_fallback_to_older: false,
                },
            )
            .unwrap();
        assert_eq!(restored.checkpoint.checkpoint_id, cp.checkpoint_id);
        assert!(!restored.fell_back_from_newest);
    }

    #[test]
    fn load_checkpoint_missing_returns_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let err = store
            .load_checkpoint(Uuid::new_v4(), Uuid::new_v4())
            .unwrap_err();
        assert!(matches!(
            err,
            CoordinationStateStoreError::CheckpointNotFound { .. }
                | CoordinationStateStoreError::InvalidLayout(_)
        ));
    }

    #[test]
    fn temp_files_are_ignored_and_layout_is_atomicish() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let s = base_state();
        let cp = CoordinationCheckpointRecord::new(CoordinationCheckpointKind::SessionStart, s, 10);
        store.save_checkpoint_and_state(&cp, Some(0)).unwrap();

        // stray temp file should be ignored by list/restore
        let tmp = store
            .checkpoints_dir(cp.coordination_id)
            .join("junk.json.tmp.123");
        fs::write(&tmp, "{}").unwrap();
        let listed = store.list_checkpoints(cp.coordination_id).unwrap();
        assert_eq!(listed.len(), 1);

        // ensure no temp files remain from atomic writes
        let mut tmp_found = false;
        for e in fs::read_dir(store.coordination_dir(cp.coordination_id)).unwrap() {
            let p = e.unwrap().path();
            if p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.contains(".tmp."))
            {
                tmp_found = true;
            }
        }
        assert!(!tmp_found);
    }

    #[test]
    fn save_checkpoint_and_state_rejects_mismatched_or_stale_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let s = base_state();
        let cp = CoordinationCheckpointRecord::new(
            CoordinationCheckpointKind::SessionStart,
            s.clone(),
            10,
        );
        store.save_checkpoint_and_state(&cp, Some(0)).unwrap();

        // stale expected revision
        let mut s2 = cp.state.clone();
        s2.updated_at_unix_ms = 20;
        let cp2 = CoordinationCheckpointRecord {
            state: CoordinationState {
                revision: cp.state.revision + 1,
                latest_checkpoint_id: Some(Uuid::new_v4()),
                ..s2.clone()
            },
            checkpoint_id: Uuid::new_v4(),
            coordination_id: s2.coordination_id,
            created_at_unix_ms: 20,
            version: COORDINATION_STATE_VERSION,
            kind: CoordinationCheckpointKind::Manual,
        };
        // invalid checkpoint (latest_checkpoint_id mismatch) rejected by validation
        let err = store
            .save_checkpoint_and_state(&cp2, Some(cp.state.revision))
            .unwrap_err();
        assert!(format!("{err}").contains("latest_checkpoint_id"));
    }
}
