//! Read-only coordination replay and integrity verification (FORGE-049).
//!
//! Builds deterministic, redacted timelines from persisted coordination
//! checkpoints/state and reports coarse integrity findings. Strictly read-only:
//! - never saves state/checkpoints
//! - never executes tools or agents
//! - never dispatches side effects
//! - never exposes secrets, raw tool inputs/outputs, or raw error strings

use std::collections::BTreeMap;
use std::fs;

use forge_core::{
    AgentLifecycle, MessageDeliveryState, SessionId, SessionLifecycle, WorkflowLifecycle,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::coordination_state::{CoordinationState, CoordinationStateStoreError};
use crate::coordination_store::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, FsCoordinationStateStore,
};
use crate::hitl::{ApprovalRequestRecord, ApprovalRequestStatus};
use crate::store::{ExecutionStateStore, FsExecutionStateStore, StoreError};

#[derive(Debug, Error)]
pub enum CoordinationReplayError {
    #[error("coordination store error: {0}")]
    Store(#[from] CoordinationStateStoreError),
    #[error("invalid coordination replay data: {0}")]
    Invalid(String),
}

/// Redacted message-delivery view within a replay frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationReplayMessage {
    pub message_id: String,
    pub sequence: u64,
    pub state: MessageDeliveryState,
}

/// Single redacted coordination checkpoint frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationReplayFrame {
    pub checkpoint_id: Uuid,
    pub created_at_unix_ms: u64,
    pub revision: u64,
    pub kind: CoordinationCheckpointKind,
    pub session_lifecycle: SessionLifecycle,
    pub workflow_lifecycle: WorkflowLifecycle,
    pub agent_lifecycles: BTreeMap<String, AgentLifecycle>,
    pub messages: Vec<CoordinationReplayMessage>,
    pub context_entries: BTreeMap<String, String>,
}

/// Deterministic redacted coordination timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationReplayTimeline {
    pub coordination_id: Uuid,
    pub session_id: SessionId,
    pub frames: Vec<CoordinationReplayFrame>,
    pub malformed_checkpoints: usize,
    pub state_present: bool,
}

/// Compact summary of a coordination replay timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationReplaySummary {
    pub coordination_id: Uuid,
    pub frame_count: usize,
    pub malformed_checkpoints: usize,
    pub state_present: bool,
    pub final_session_lifecycle: Option<SessionLifecycle>,
    pub final_workflow_lifecycle: Option<WorkflowLifecycle>,
    pub manual_attention: Vec<String>,
}

/// Coarse integrity finding. Never contains raw error strings or tool I/O.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationIntegrityIssue {
    pub kind: String,
    pub detail: String,
}

/// Read-only integrity snapshot for one coordination state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationIntegrityReport {
    pub coordination_id: Uuid,
    pub session_id: Option<SessionId>,
    pub state_valid: bool,
    pub state_revision: Option<u64>,
    pub checkpoint_count: usize,
    pub valid_checkpoint_count: usize,
    pub invalid_checkpoint_count: usize,
    pub latest_checkpoint_linked: bool,
    pub issues: Vec<CoordinationIntegrityIssue>,
}

/// Builds a read-only replay timeline from valid, immutable checkpoints.
/// Corrupt/incompatible checkpoint files are skipped and counted.
pub fn build_coordination_timeline(
    store: &FsCoordinationStateStore,
    coordination_id: Uuid,
) -> Result<CoordinationReplayTimeline, CoordinationReplayError> {
    let (checkpoints, malformed_checkpoints) = scan_checkpoints(store, coordination_id)?;
    let state = load_state_readonly(store, coordination_id);
    let session_id = checkpoints
        .first()
        .map(|cp| cp.state.session_id.clone())
        .or_else(|| state.as_ref().map(|s| s.session_id.clone()))
        .ok_or_else(|| CoordinationReplayError::Invalid("unknown coordination id".into()))?;

    let frames: Vec<CoordinationReplayFrame> =
        checkpoints.iter().map(frame_from_checkpoint).collect();

    Ok(CoordinationReplayTimeline {
        coordination_id,
        session_id,
        frames,
        malformed_checkpoints,
        state_present: state.is_some(),
    })
}

/// Summarizes a replay timeline with coarse manual-attention reasons.
pub fn summarize_coordination_timeline(
    timeline: &CoordinationReplayTimeline,
) -> CoordinationReplaySummary {
    let last = timeline.frames.last();
    let mut manual_attention = Vec::new();
    if !timeline.state_present {
        manual_attention.push("missing_state".to_owned());
    }
    if timeline.malformed_checkpoints > 0 {
        manual_attention.push("corrupt_checkpoints".to_owned());
    }
    if let Some(frame) = last {
        match frame.session_lifecycle {
            SessionLifecycle::Blocked => manual_attention.push("blocked_session".to_owned()),
            SessionLifecycle::WaitingForHuman => {
                manual_attention.push("waiting_for_human".to_owned())
            }
            SessionLifecycle::Failed => manual_attention.push("failed_session".to_owned()),
            _ => {}
        }
        if frame.context_entries.contains_key("link.reconciliation") {
            manual_attention.push("reconciliation_required".to_owned());
        }
    }
    CoordinationReplaySummary {
        coordination_id: timeline.coordination_id,
        frame_count: timeline.frames.len(),
        malformed_checkpoints: timeline.malformed_checkpoints,
        state_present: timeline.state_present,
        final_session_lifecycle: last.map(|f| f.session_lifecycle),
        final_workflow_lifecycle: last.map(|f| f.workflow_lifecycle),
        manual_attention,
    }
}

/// Deterministic, redacted human-readable replay rendering.
pub fn render_coordination_timeline_text(timeline: &CoordinationReplayTimeline) -> String {
    let mut out = format!(
        "coordination {} session {} frames {} malformed {} state_present {}\n",
        timeline.coordination_id,
        timeline.session_id,
        timeline.frames.len(),
        timeline.malformed_checkpoints,
        timeline.state_present
    );
    for frame in &timeline.frames {
        out.push_str(&format!(
            "  {} {} rev={} session={:?} workflow={:?} agents={} messages={}\n",
            frame.created_at_unix_ms,
            format_args!("{:?}", frame.kind),
            frame.revision,
            frame.session_lifecycle,
            frame.workflow_lifecycle,
            frame.agent_lifecycles.len(),
            frame.messages.len()
        ));
    }
    out
}

/// Serializes a redacted timeline to JSON.
pub fn coordination_timeline_json(
    timeline: &CoordinationReplayTimeline,
) -> Result<String, CoordinationReplayError> {
    serde_json::to_string(timeline)
        .map_err(|e| CoordinationReplayError::Invalid(format!("timeline encode failed: {e}")))
}

/// Serializes a redacted integrity report to JSON.
pub fn coordination_integrity_json(
    report: &CoordinationIntegrityReport,
) -> Result<String, CoordinationReplayError> {
    serde_json::to_string(report)
        .map_err(|e| CoordinationReplayError::Invalid(format!("integrity encode failed: {e}")))
}

/// Read-only integrity verification for coordination state/checkpoints and
/// redacted cross-references (HITL request pointers, linkage UUIDs).
pub fn verify_coordination(
    store: &FsCoordinationStateStore,
    coordination_id: Uuid,
) -> Result<CoordinationIntegrityReport, CoordinationReplayError> {
    verify_coordination_impl::<FsExecutionStateStore>(store, None, coordination_id)
}

/// Same as [`verify_coordination`], additionally checks whether a linked
/// `link.execution_id` resolves in the V1.4 execution store (read-only).
pub fn verify_coordination_with_execution_store<E: ExecutionStateStore + ?Sized>(
    store: &FsCoordinationStateStore,
    execution_store: &E,
    coordination_id: Uuid,
) -> Result<CoordinationIntegrityReport, CoordinationReplayError> {
    verify_coordination_impl(store, Some(execution_store), coordination_id)
}

fn verify_coordination_impl<E: ExecutionStateStore + ?Sized>(
    store: &FsCoordinationStateStore,
    execution_store: Option<&E>,
    coordination_id: Uuid,
) -> Result<CoordinationIntegrityReport, CoordinationReplayError> {
    let mut issues = Vec::new();
    let state = match load_state_raw(store, coordination_id) {
        Ok(None) => {
            issues.push(issue("missing_state", "no persisted coordination state"));
            None
        }
        Ok(Some(s)) => Some(s),
        Err(kind) => {
            issues.push(issue("unreadable_state", kind));
            None
        }
    };

    if let Some(s) = &state {
        if s.coordination_id != coordination_id {
            issues.push(issue(
                "coordination_id_mismatch",
                "state belongs to another id",
            ));
        }
        if let Err(error) = s.validate() {
            issues.push(issue("invalid_state", coarse_state_kind(&error)));
        }
        inspect_redacted_links(s, execution_store, &mut issues);
    }

    let (checkpoints, malformed) = scan_checkpoints(store, coordination_id)?;
    for _ in 0..malformed {
        issues.push(issue("corrupt_checkpoint", "unreadable checkpoint file"));
    }
    let mut last_time = 0u64;
    let mut last_revision = 0u64;
    let mut latest_checkpoint_linked = false;
    for cp in &checkpoints {
        if cp.coordination_id != coordination_id {
            issues.push(issue("foreign_checkpoint", &cp.checkpoint_id.to_string()));
            continue;
        }
        if cp.created_at_unix_ms < last_time
            || (cp.created_at_unix_ms == last_time && cp.state.revision <= last_revision)
        {
            issues.push(issue(
                "non_monotonic_checkpoint",
                &cp.checkpoint_id.to_string(),
            ));
        }
        last_time = cp.created_at_unix_ms;
        last_revision = cp.state.revision;
        if state
            .as_ref()
            .and_then(|s| s.latest_checkpoint_id)
            .is_some_and(|latest| latest == cp.checkpoint_id)
        {
            latest_checkpoint_linked = true;
        }
    }
    if let Some(s) = &state {
        if let Some(latest) = s.latest_checkpoint_id {
            if !latest_checkpoint_linked {
                issues.push(issue("missing_latest_checkpoint", &latest.to_string()));
            }
        }
    }

    Ok(CoordinationIntegrityReport {
        coordination_id,
        session_id: state.as_ref().map(|s| s.session_id.clone()),
        state_valid: state.as_ref().is_some_and(|s| s.validate().is_ok()),
        state_revision: state.as_ref().map(|s| s.revision),
        checkpoint_count: checkpoints.len() + malformed,
        valid_checkpoint_count: checkpoints.len(),
        invalid_checkpoint_count: malformed,
        latest_checkpoint_linked,
        issues,
    })
}

fn frame_from_checkpoint(cp: &CoordinationCheckpointRecord) -> CoordinationReplayFrame {
    let state = &cp.state;
    CoordinationReplayFrame {
        checkpoint_id: cp.checkpoint_id,
        created_at_unix_ms: cp.created_at_unix_ms,
        revision: state.revision,
        kind: cp.kind,
        session_lifecycle: state.session_lifecycle,
        workflow_lifecycle: state.workflow_lifecycle,
        agent_lifecycles: state
            .agents
            .iter()
            .map(|(k, v)| (k.clone(), v.lifecycle))
            .collect(),
        messages: state
            .messages
            .values()
            .map(|m| CoordinationReplayMessage {
                message_id: m.record.message_id.to_string(),
                sequence: m.record.sequence_no,
                state: m.state,
            })
            .collect(),
        context_entries: state.context.entries.clone(),
    }
}

fn scan_checkpoints(
    store: &FsCoordinationStateStore,
    coordination_id: Uuid,
) -> Result<(Vec<CoordinationCheckpointRecord>, usize), CoordinationReplayError> {
    let dir = checkpoints_dir(store, coordination_id);
    if !dir.exists() {
        return Ok((Vec::new(), 0));
    }
    let mut valid = Vec::new();
    let mut malformed = 0usize;
    for entry in fs::read_dir(&dir).map_err(|source| CoordinationStateStoreError::Io {
        path: dir.clone(),
        source,
    })? {
        let entry = entry.map_err(|source| CoordinationStateStoreError::Io {
            path: dir.clone(),
            source,
        })?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json")
            || path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.contains(".tmp."))
        {
            continue;
        }
        match fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                serde_json::from_slice::<CoordinationCheckpointRecord>(&bytes)
                    .map_err(|e| e.to_string())
            }) {
            Ok(cp) if cp.validate().is_ok() && cp.coordination_id == coordination_id => {
                valid.push(cp)
            }
            _ => malformed += 1,
        }
    }
    valid.sort_by(|a, b| {
        (
            a.created_at_unix_ms,
            a.state.revision,
            a.checkpoint_id.to_string(),
        )
            .cmp(&(
                b.created_at_unix_ms,
                b.state.revision,
                b.checkpoint_id.to_string(),
            ))
    });
    Ok((valid, malformed))
}

fn checkpoints_dir(store: &FsCoordinationStateStore, coordination_id: Uuid) -> std::path::PathBuf {
    store
        .root()
        .join("coordinations")
        .join(coordination_id.to_string())
        .join("checkpoints")
}

/// Reads `state.json` without validation so integrity checks can report coarse
/// validation findings while still inspecting redacted references.
fn load_state_raw(
    store: &FsCoordinationStateStore,
    coordination_id: Uuid,
) -> Result<Option<CoordinationState>, &'static str> {
    let path = state_path(store, coordination_id);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("io_error"),
    };
    let state: CoordinationState = serde_json::from_slice(&bytes).map_err(|_| "decode_error")?;
    Ok(Some(state))
}

fn load_state_readonly(
    store: &FsCoordinationStateStore,
    coordination_id: Uuid,
) -> Option<CoordinationState> {
    load_state_raw(store, coordination_id)
        .ok()
        .flatten()
        .filter(|s| s.validate().is_ok() && s.coordination_id == coordination_id)
}

fn state_path(store: &FsCoordinationStateStore, coordination_id: Uuid) -> std::path::PathBuf {
    store
        .root()
        .join("coordinations")
        .join(coordination_id.to_string())
        .join("state.json")
}

fn inspect_redacted_links<E: ExecutionStateStore + ?Sized>(
    state: &CoordinationState,
    execution_store: Option<&E>,
    issues: &mut Vec<CoordinationIntegrityIssue>,
) {
    if let Some(owner) = state.context.entries.get("lease.owner_id") {
        if Uuid::parse_str(owner).is_err() {
            issues.push(issue("invalid_lease_owner", "lease owner id is not a UUID"));
        }
    }
    if let Some(epoch) = state.context.entries.get("lease.epoch") {
        if epoch.parse::<u64>().is_err() || epoch == "0" {
            issues.push(issue("invalid_lease_epoch", "lease epoch is invalid"));
        }
    }
    if let Some(execution_id) = state.context.entries.get("link.execution_id") {
        match Uuid::parse_str(execution_id) {
            Ok(id) => {
                if let Some(store) = execution_store {
                    match store.load_state(id) {
                        Ok(_) => {}
                        Err(StoreError::NotFound { .. }) => {
                            issues.push(issue("missing_execution_ref", &id.to_string()));
                        }
                        Err(_) => {
                            issues.push(issue("unreadable_execution_ref", &id.to_string()));
                        }
                    }
                }
            }
            Err(_) => issues.push(issue("invalid_execution_ref", "not a UUID")),
        }
    }
    if let Some(request_id) = state.context.entries.get("hitl.pending_request_id") {
        match Uuid::parse_str(request_id) {
            Ok(id) => {
                let key = format!("hitl.request.{id}");
                match state.context.entries.get(&key) {
                    Some(raw) => match serde_json::from_str::<ApprovalRequestRecord>(raw) {
                        Ok(req)
                            if req.request_id == id
                                && req.coordination_id == state.coordination_id
                                && req.status == ApprovalRequestStatus::Pending =>
                        {
                            if let Some(link) = &req.link {
                                if let Some(exec_id) = link.execution_id {
                                    if let Some(store) = execution_store {
                                        if matches!(
                                            store.load_state(exec_id),
                                            Err(StoreError::NotFound { .. })
                                        ) {
                                            issues.push(issue(
                                                "missing_execution_ref",
                                                &exec_id.to_string(),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        _ => issues.push(issue("invalid_hitl_record", &id.to_string())),
                    },
                    None => issues.push(issue("missing_hitl_request", &id.to_string())),
                }
            }
            Err(_) => issues.push(issue("invalid_hitl_ref", "not a UUID")),
        }
    }
}

fn issue(kind: &str, detail: &str) -> CoordinationIntegrityIssue {
    CoordinationIntegrityIssue {
        kind: kind.to_owned(),
        detail: detail.to_owned(),
    }
}

fn coarse_state_kind(error: &crate::coordination_state::CoordinationStateError) -> &'static str {
    match error {
        crate::coordination_state::CoordinationStateError::UnsupportedVersion { .. } => {
            "unsupported_version"
        }
        crate::coordination_state::CoordinationStateError::Invalid(_) => "invalid_fields",
    }
}
