//! HITL approval/suspension/resume protocol (FORGE-057).
//!
//! Deterministic, redacted metadata only. Uses CoordinationStateStore checkpoints
//! (no distributed transactions). Dispatch-state guard prevents redispatch when a
//! side effect may already have happened.
//!
//! Safety invariants:
//! - Only a positively established NOT-DISPATCHED state may be dispatched after approval.
//! - Completed/Uncertain/Dispatched(side-effect-possible)/NeedsReconciliation/ambiguous/missing
//!   linkage => no dispatch; require reconciliation or explicit safe resolution.
//! - No automatic retry/redispatch of side-effecting actions.
//! - No secrets/raw tool I/O/raw errors persisted.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::coordination_linkage::{
    ChildDispatchState, ChildExecutionLinkRecord, ChildExecutionStatusRef,
};
use crate::coordination_state::{
    CoordinationState, CoordinationStateError, CoordinationStateStoreError,
};
use crate::coordination_store::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointStore,
};
use crate::state::{ExecutionState, OperationRunStatus};
use crate::store::{ExecutionStateStore, StoreError};
use forge_core::{SessionLifecycle, WorkflowLifecycle};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecisionKind {
    Approved,
    Rejected,
    Expired,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRequestStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
    Cancelled,
}

/// Redacted HITL approval request record. No secrets/raw tool I/O.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequestRecord {
    pub schema_version: u32,
    pub request_id: Uuid,
    pub coordination_id: Uuid,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub step_id: String,
    pub action_id: String,
    pub idempotency_key: String,
    pub reason: String,
    pub status: ApprovalRequestStatus,
    pub requested_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ApprovalDecisionKind>,
    /// Optional linkage reference (redacted IDs/status only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<ChildExecutionLinkRecord>,
}

pub const APPROVAL_SCHEMA_VERSION: u32 = 1;

impl ApprovalRequestRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new_pending(
        coordination_id: Uuid,
        session_id: impl Into<String>,
        agent_id: Option<String>,
        step_id: impl Into<String>,
        action_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        reason: impl Into<String>,
        now_unix_ms: u64,
        link: Option<ChildExecutionLinkRecord>,
    ) -> Result<Self, HitlError> {
        let rec = Self {
            schema_version: APPROVAL_SCHEMA_VERSION,
            request_id: Uuid::new_v4(),
            coordination_id,
            session_id: session_id.into(),
            agent_id,
            step_id: step_id.into(),
            action_id: action_id.into(),
            idempotency_key: idempotency_key.into(),
            reason: reason.into(),
            status: ApprovalRequestStatus::Pending,
            requested_at_unix_ms: now_unix_ms,
            decided_at_unix_ms: None,
            decision: None,
            link,
        };
        rec.validate()?;
        Ok(rec)
    }

    pub fn validate(&self) -> Result<(), HitlError> {
        if self.schema_version != APPROVAL_SCHEMA_VERSION {
            return Err(HitlError::Invalid(
                "unsupported approval schema version".into(),
            ));
        }
        if self.request_id.is_nil() || self.coordination_id.is_nil() {
            return Err(HitlError::Invalid(
                "request/coordination id must not be nil".into(),
            ));
        }
        // Coarse redacted identifiers/reason kinds only: no free-form text, secrets, or raw I/O.
        for (name, val) in [
            ("session_id", self.session_id.as_str()),
            ("step_id", self.step_id.as_str()),
            ("action_id", self.action_id.as_str()),
            ("idempotency_key", self.idempotency_key.as_str()),
            ("reason", self.reason.as_str()),
        ] {
            forge_core::validation::validate_identifier(name, val, name)
                .map_err(|e| HitlError::Invalid(e.to_string()))?;
        }
        if let Some(agent_id) = &self.agent_id {
            forge_core::validation::validate_identifier("agent_id", agent_id, "agent_id")
                .map_err(|e| HitlError::Invalid(e.to_string()))?;
        }
        if let Some(link) = &self.link {
            link.validate()
                .map_err(|e| HitlError::Invalid(e.to_string()))?;
            if link.coordination_id != self.coordination_id {
                return Err(HitlError::Invalid("link coordination_id mismatch".into()));
            }
            if link.session_id != self.session_id {
                return Err(HitlError::Invalid("link session_id mismatch".into()));
            }
            if link.action_id != self.action_id || link.idempotency_key != self.idempotency_key {
                return Err(HitlError::Invalid(
                    "link action/idempotency mismatch".into(),
                ));
            }
        }
        match (self.status, self.decision) {
            (ApprovalRequestStatus::Pending, None) => {}
            (ApprovalRequestStatus::Approved, Some(ApprovalDecisionKind::Approved)) => {}
            (ApprovalRequestStatus::Rejected, Some(ApprovalDecisionKind::Rejected)) => {}
            (ApprovalRequestStatus::Expired, Some(ApprovalDecisionKind::Expired)) => {}
            (ApprovalRequestStatus::Cancelled, Some(ApprovalDecisionKind::Cancelled)) => {}
            _ => {
                return Err(HitlError::Invalid(
                    "approval status/decision mismatch".into(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum HitlError {
    #[error("coordination store error: {0}")]
    Store(#[from] CoordinationStateStoreError),
    #[error("coordination state error: {0}")]
    State(#[from] CoordinationStateError),
    #[error("invalid hitl record/request: {0}")]
    Invalid(String),
    #[error("approval request not found: {0}")]
    NotFound(Uuid),
    #[error("approval request already decided: {0}")]
    AlreadyDecided(Uuid),
    #[error("stale or conflicting approval decision (revision/state mismatch)")]
    Conflict,
    #[error("resume denied: approval not granted")]
    ResumeNotApproved,
    #[error("resume denied: action is not positively confirmed as not-dispatched")]
    UnsafeToDispatch,
    #[error("execution store error: {0}")]
    ExecutionStore(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitlSuspendOutcome {
    pub request: ApprovalRequestRecord,
    pub state: CoordinationState,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitlDecisionOutcome {
    pub request: ApprovalRequestRecord,
    pub state: CoordinationState,
    pub applied: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitlResumeOutcome {
    pub request: ApprovalRequestRecord,
    pub state: CoordinationState,
    /// True only when caller is allowed to dispatch now (positively not dispatched).
    pub may_dispatch: bool,
}

fn request_key(request_id: Uuid) -> String {
    format!("hitl.request.{request_id}")
}
fn pending_key() -> &'static str {
    "hitl.pending_request_id"
}

fn parse_request(
    state: &CoordinationState,
    request_id: Uuid,
) -> Result<ApprovalRequestRecord, HitlError> {
    let raw = state
        .context
        .entries
        .get(&request_key(request_id))
        .ok_or(HitlError::NotFound(request_id))?;
    let req: ApprovalRequestRecord =
        serde_json::from_str(raw).map_err(|e| HitlError::Invalid(e.to_string()))?;
    req.validate()?;
    if req.coordination_id != state.coordination_id || req.session_id != state.session_id.as_str() {
        return Err(HitlError::Invalid(
            "request does not belong to coordination state".into(),
        ));
    }
    Ok(req)
}

fn store_request(
    state: &mut CoordinationState,
    req: &ApprovalRequestRecord,
) -> Result<(), HitlError> {
    let value = serde_json::to_string(req).map_err(|e| HitlError::Invalid(e.to_string()))?;
    state
        .context
        .entries
        .insert(request_key(req.request_id), value);
    Ok(())
}

fn checkpoint<S: CoordinationCheckpointStore>(
    store: &S,
    state: &CoordinationState,
    now_unix_ms: u64,
) -> Result<CoordinationState, HitlError> {
    let mut s = state.clone();
    s.updated_at_unix_ms = now_unix_ms;
    s.validate()?;
    let expected = Some(s.revision);
    let cp = CoordinationCheckpointRecord::new(CoordinationCheckpointKind::Hitl, s, now_unix_ms);
    store.save_checkpoint_and_state(&cp, expected)?;
    Ok(cp.state)
}

/// Conservative dispatch guard.
/// Returns Ok(()) only when positively not dispatched.
/// Any ambiguity/missing/side-effect-possible/completed/uncertain => Err(UnsafeToDispatch).
pub fn guard_dispatch_eligibility(
    link: Option<&ChildExecutionLinkRecord>,
    execution_found: Option<ChildExecutionStatusRef>,
) -> Result<(), HitlError> {
    let Some(link) = link else {
        // No linkage evidence at all is not positive proof of not-dispatched.
        return Err(HitlError::UnsafeToDispatch);
    };
    if !link.can_dispatch() {
        return Err(HitlError::UnsafeToDispatch);
    }
    // must be explicitly requested/not-started with no execution id
    if link.dispatch_state != ChildDispatchState::Requested {
        return Err(HitlError::UnsafeToDispatch);
    }
    if link.execution_id.is_some() {
        return Err(HitlError::UnsafeToDispatch);
    }
    if link.execution_status != ChildExecutionStatusRef::NotStarted {
        return Err(HitlError::UnsafeToDispatch);
    }
    // if execution store lookup says anything other than definitive absence/NotStarted, be conservative.
    match execution_found {
        None => Ok(()), // caller asserts no execution record found
        Some(ChildExecutionStatusRef::NotStarted) => Ok(()),
        Some(_) => Err(HitlError::UnsafeToDispatch),
    }
}

/// Inspect the V1.4 ExecutionStateStore for a linked execution.
/// Missing record => None; uncertain/running/interrupted operation status => Unknown status ref.
/// Store errors other than NotFound are conservative (Err), never permission to dispatch.
pub fn inspect_execution_store<S: ExecutionStateStore + ?Sized>(
    store: &S,
    link: &ChildExecutionLinkRecord,
) -> Result<Option<ChildExecutionStatusRef>, HitlError> {
    let Some(execution_id) = link.execution_id else {
        return Ok(None);
    };
    match store.load_state(execution_id) {
        Ok(state) => Ok(Some(execution_status_ref(&state))),
        Err(StoreError::NotFound { .. }) => Ok(None),
        Err(e) => Err(HitlError::ExecutionStore(e.to_string())),
    }
}

fn execution_status_ref(state: &ExecutionState) -> ChildExecutionStatusRef {
    if state
        .operations
        .iter()
        .any(|op| op.status == OperationRunStatus::Uncertain)
    {
        return ChildExecutionStatusRef::Unknown;
    }
    if state.operations.iter().any(|op| {
        matches!(
            op.status,
            OperationRunStatus::Running | OperationRunStatus::Interrupted
        )
    }) {
        return ChildExecutionStatusRef::Running;
    }
    ChildExecutionStatusRef::from(state.lifecycle)
}

/// Cross-store guarded resume: reads V1.4 ExecutionStateStore before allowing dispatch.
/// Missing execution records are NOT proof of not-dispatched unless the coordination
/// link is positively `Requested`/`NotStarted` with no execution_id.
pub fn resume_with_execution_store<
    C: CoordinationCheckpointStore,
    E: ExecutionStateStore + ?Sized,
>(
    checkpoint_store: &C,
    execution_store: &E,
    state: CoordinationState,
    request_id: Uuid,
    expected_revision: u64,
    now_unix_ms: u64,
) -> Result<HitlResumeOutcome, HitlError> {
    let link = parse_request(&state, request_id)?.link;
    let execution_found = match &link {
        Some(l) => inspect_execution_store(execution_store, l)?,
        None => None,
    };
    HitlProtocol::resume_after_approval(
        checkpoint_store,
        state,
        request_id,
        expected_revision,
        now_unix_ms,
        execution_found,
    )
}

pub struct HitlProtocol;
impl HitlProtocol {
    pub fn suspend_for_approval<S: CoordinationCheckpointStore>(
        store: &S,
        mut state: CoordinationState,
        mut request: ApprovalRequestRecord,
        now_unix_ms: u64,
    ) -> Result<HitlSuspendOutcome, HitlError> {
        request.validate()?;
        if request.coordination_id != state.coordination_id
            || request.session_id != state.session_id.as_str()
        {
            return Err(HitlError::Invalid(
                "request does not match coordination state".into(),
            ));
        }
        // Lifecycle table: Running -> WaitingForHuman only.
        if state.session_lifecycle != SessionLifecycle::Running
            || state.workflow_lifecycle != WorkflowLifecycle::Running
        {
            return Err(HitlError::Invalid(
                "suspend requires Running session/workflow lifecycle".into(),
            ));
        }
        if state
            .context
            .entries
            .contains_key(&request_key(request.request_id))
        {
            return Err(HitlError::Conflict);
        }
        // only one pending request in this minimal protocol
        if let Some(existing) = state.context.entries.get(pending_key()) {
            if !existing.is_empty() {
                return Err(HitlError::Conflict);
            }
        }
        request.status = ApprovalRequestStatus::Pending;
        request.decision = None;
        request.decided_at_unix_ms = None;
        store_request(&mut state, &request)?;
        state
            .context
            .entries
            .insert(pending_key().into(), request.request_id.to_string());
        state
            .context
            .entries
            .insert("hitl.pending_action_id".into(), request.action_id.clone());
        state.context.revision = state.context.revision.saturating_add(1);
        state.context_revision = state.context.revision;
        state.session_lifecycle = SessionLifecycle::WaitingForHuman;
        state.workflow_lifecycle = WorkflowLifecycle::WaitingForHuman;
        let state = checkpoint(store, &state, now_unix_ms)?;
        Ok(HitlSuspendOutcome { request, state })
    }

    pub fn decide<S: CoordinationCheckpointStore>(
        store: &S,
        mut state: CoordinationState,
        request_id: Uuid,
        decision: ApprovalDecisionKind,
        expected_revision: u64,
        now_unix_ms: u64,
    ) -> Result<HitlDecisionOutcome, HitlError> {
        if state.revision != expected_revision {
            return Err(HitlError::Conflict);
        }
        let mut req = parse_request(&state, request_id)?;
        if req.status != ApprovalRequestStatus::Pending {
            return Err(HitlError::AlreadyDecided(request_id));
        }
        if state.context.entries.get(pending_key()).map(|s| s.as_str())
            != Some(&request_id.to_string())
        {
            return Err(HitlError::Conflict);
        }
        match decision {
            ApprovalDecisionKind::Approved => {
                req.status = ApprovalRequestStatus::Approved;
                req.decision = Some(ApprovalDecisionKind::Approved);
                // lifecycle remains WaitingForHuman until explicit resume applies guard.
            }
            ApprovalDecisionKind::Rejected => {
                req.status = ApprovalRequestStatus::Rejected;
                req.decision = Some(ApprovalDecisionKind::Rejected);
                state.session_lifecycle = SessionLifecycle::Failed;
                state.workflow_lifecycle = WorkflowLifecycle::Failed;
                state
                    .context
                    .entries
                    .insert(pending_key().into(), String::new());
            }
            ApprovalDecisionKind::Expired => {
                req.status = ApprovalRequestStatus::Expired;
                req.decision = Some(ApprovalDecisionKind::Expired);
                state.session_lifecycle = SessionLifecycle::Failed;
                state.workflow_lifecycle = WorkflowLifecycle::Failed;
                state
                    .context
                    .entries
                    .insert(pending_key().into(), String::new());
            }
            ApprovalDecisionKind::Cancelled => {
                req.status = ApprovalRequestStatus::Cancelled;
                req.decision = Some(ApprovalDecisionKind::Cancelled);
                state.session_lifecycle = SessionLifecycle::Cancelled;
                state.workflow_lifecycle = WorkflowLifecycle::Cancelled;
                state
                    .context
                    .entries
                    .insert(pending_key().into(), String::new());
            }
        }
        req.decided_at_unix_ms = Some(now_unix_ms);
        req.validate()?;
        store_request(&mut state, &req)?;
        state
            .context
            .entries
            .insert("hitl.last_decision".into(), format!("{decision:?}"));
        state.context.revision = state.context.revision.saturating_add(1);
        state.context_revision = state.context.revision;
        let state = checkpoint(store, &state, now_unix_ms)?;
        Ok(HitlDecisionOutcome {
            request: req,
            state,
            applied: true,
        })
    }

    /// Resume after explicit approval. NEVER dispatches; only returns may_dispatch=true when
    /// guard confirms positively-not-dispatched. Caller must dispatch via linkage protocol.
    pub fn resume_after_approval<S: CoordinationCheckpointStore>(
        store: &S,
        mut state: CoordinationState,
        request_id: Uuid,
        expected_revision: u64,
        now_unix_ms: u64,
        execution_found: Option<ChildExecutionStatusRef>,
    ) -> Result<HitlResumeOutcome, HitlError> {
        if state.revision != expected_revision {
            return Err(HitlError::Conflict);
        }
        let req = parse_request(&state, request_id)?;
        if req.status != ApprovalRequestStatus::Approved
            || req.decision != Some(ApprovalDecisionKind::Approved)
        {
            return Err(HitlError::ResumeNotApproved);
        }
        if state.session_lifecycle != SessionLifecycle::WaitingForHuman
            || state.workflow_lifecycle != WorkflowLifecycle::WaitingForHuman
        {
            return Err(HitlError::Invalid(
                "resume requires WaitingForHuman state".into(),
            ));
        }
        // dispatch-state guard: only positively not-dispatched.
        guard_dispatch_eligibility(req.link.as_ref(), execution_found)?;

        state.session_lifecycle = SessionLifecycle::Running;
        state.workflow_lifecycle = WorkflowLifecycle::Running;
        state
            .context
            .entries
            .insert(pending_key().into(), String::new());
        state
            .context
            .entries
            .insert("hitl.resumed_request_id".into(), request_id.to_string());
        state.context.revision = state.context.revision.saturating_add(1);
        state.context_revision = state.context.revision;
        let state = checkpoint(store, &state, now_unix_ms)?;
        Ok(HitlResumeOutcome {
            request: req,
            state,
            may_dispatch: true,
        })
    }
}
