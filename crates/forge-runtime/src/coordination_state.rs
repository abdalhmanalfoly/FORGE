//! Persistent coordination state model (FORGE-047).
//!
//! Redacted metadata only. No tool inputs/outputs, secrets, credentials, or raw
//! error strings. Storage-agnostic; FS store is FORGE-055.

use std::collections::{BTreeMap, BTreeSet};

use forge_core::{
    AgentId, AgentLifecycle, MessageDeliveryState, MessageRecord, SessionContext, SessionId,
    SessionLifecycle, TeamId, WorkflowId, WorkflowLifecycle,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub const COORDINATION_STATE_VERSION: u32 = 1;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CoordinationStateError {
    #[error("unsupported coordination state version {found} (supported {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },
    #[error("invalid coordination state: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationAgentState {
    pub agent_id: AgentId,
    pub lifecycle: AgentLifecycle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationMessageState {
    pub record: MessageRecord,
    pub state: MessageDeliveryState,
}

impl CoordinationMessageState {
    pub fn validate(&self, session_id: &SessionId) -> Result<(), CoordinationStateError> {
        self.record.validate().map_err(|e| {
            CoordinationStateError::Invalid(format!(
                "message record invalid: {}",
                e.0.first().map(|x| x.message.as_str()).unwrap_or("unknown")
            ))
        })?;
        if &self.record.session_id != session_id {
            return Err(CoordinationStateError::Invalid(format!(
                "message '{}' session_id does not match coordination session",
                self.record.message_id
            )));
        }
        if self.record.state != self.state {
            return Err(CoordinationStateError::Invalid(format!(
                "message '{}' state mismatch (record={:?}, state={:?})",
                self.record.message_id, self.record.state, self.state
            )));
        }
        Ok(())
    }
}

/// Durable coordination snapshot. Redacted by construction/validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationState {
    pub version: u32,
    pub coordination_id: Uuid,
    pub session_id: SessionId,
    pub team_id: TeamId,
    pub workflow_id: WorkflowId,
    pub session_lifecycle: SessionLifecycle,
    pub workflow_lifecycle: WorkflowLifecycle,
    /// Agent lifecycles keyed by agent id.
    #[serde(default)]
    pub agents: BTreeMap<String, CoordinationAgentState>,
    /// Message delivery records keyed by message id (unique per session).
    #[serde(default)]
    pub messages: BTreeMap<String, CoordinationMessageState>,
    /// Redacted context snapshot.
    pub context: SessionContext,
    /// Expected context revision for optimistic updates.
    pub context_revision: u64,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_unix_ms: Option<u64>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_checkpoint_id: Option<Uuid>,
}

impl CoordinationState {
    pub fn new(
        coordination_id: Uuid,
        session_id: SessionId,
        team_id: TeamId,
        workflow_id: WorkflowId,
        context: SessionContext,
        now_unix_ms: u64,
    ) -> Result<Self, CoordinationStateError> {
        if context.session_id != session_id {
            return Err(CoordinationStateError::Invalid(
                "context.session_id does not match coordination session_id".into(),
            ));
        }
        let state = Self {
            version: COORDINATION_STATE_VERSION,
            coordination_id,
            session_id,
            team_id,
            workflow_id,
            session_lifecycle: SessionLifecycle::Pending,
            workflow_lifecycle: WorkflowLifecycle::Pending,
            agents: BTreeMap::new(),
            messages: BTreeMap::new(),
            context_revision: context.revision,
            context,
            created_at_unix_ms: now_unix_ms,
            updated_at_unix_ms: now_unix_ms,
            completed_at_unix_ms: None,
            revision: 0,
            latest_checkpoint_id: None,
        };
        state.validate()?;
        Ok(state)
    }

    pub fn validate(&self) -> Result<(), CoordinationStateError> {
        if self.version != COORDINATION_STATE_VERSION {
            return Err(CoordinationStateError::UnsupportedVersion {
                found: self.version,
                supported: COORDINATION_STATE_VERSION,
            });
        }
        if self.coordination_id.is_nil() {
            return Err(CoordinationStateError::Invalid(
                "coordination_id must not be nil".into(),
            ));
        }
        if self.session_id.as_str().trim().is_empty() {
            return Err(CoordinationStateError::Invalid(
                "session_id must not be empty".into(),
            ));
        }
        if self.team_id.as_str().trim().is_empty() {
            return Err(CoordinationStateError::Invalid(
                "team_id must not be empty".into(),
            ));
        }
        if self.workflow_id.as_str().trim().is_empty() {
            return Err(CoordinationStateError::Invalid(
                "workflow_id must not be empty".into(),
            ));
        }
        if self.context.session_id != self.session_id {
            return Err(CoordinationStateError::Invalid(
                "context.session_id does not match coordination session_id".into(),
            ));
        }
        if self.context.revision != self.context_revision {
            return Err(CoordinationStateError::Invalid(format!(
                "context revision mismatch: context.revision={} state.context_revision={}",
                self.context.revision, self.context_revision
            )));
        }
        if self.updated_at_unix_ms < self.created_at_unix_ms {
            return Err(CoordinationStateError::Invalid(
                "updated_at_unix_ms is before created_at_unix_ms".into(),
            ));
        }
        if let Some(done) = self.completed_at_unix_ms {
            if done < self.created_at_unix_ms {
                return Err(CoordinationStateError::Invalid(
                    "completed_at_unix_ms is before created_at_unix_ms".into(),
                ));
            }
        }
        let mut seen_agents: BTreeSet<String> = BTreeSet::new();
        for (key, agent) in &self.agents {
            if key != agent.agent_id.as_str() {
                return Err(CoordinationStateError::Invalid(format!(
                    "agent map key '{key}' does not match agent_id '{}'",
                    agent.agent_id
                )));
            }
            if !seen_agents.insert(key.clone()) {
                return Err(CoordinationStateError::Invalid(format!(
                    "duplicate agent id '{key}'"
                )));
            }
        }
        let mut seen_msgs: BTreeSet<String> = BTreeSet::new();
        for (key, msg) in &self.messages {
            if key != msg.record.message_id.as_str() {
                return Err(CoordinationStateError::Invalid(format!(
                    "message map key '{key}' does not match message_id '{}'",
                    msg.record.message_id
                )));
            }
            if !seen_msgs.insert(key.clone()) {
                return Err(CoordinationStateError::Invalid(format!(
                    "duplicate message id '{key}'"
                )));
            }
            msg.validate(&self.session_id)?;
        }
        Ok(())
    }
}

pub const LEASE_SCHEMA_VERSION: u32 = 1;

/// Coordinator lease status (FORGE-060). Redacted metadata only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseStatus {
    Active,
    Draining,
}

/// Single-active-coordinator lease for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorLease {
    pub schema_version: u32,
    pub session_id: SessionId,
    pub owner_id: Uuid,
    pub lease_epoch: u64,
    pub acquired_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub last_heartbeat_unix_ms: u64,
    pub status: LeaseStatus,
}

impl CoordinatorLease {
    pub fn is_active_at(&self, now_unix_ms: u64) -> bool {
        self.status == LeaseStatus::Active && now_unix_ms < self.expires_at_unix_ms
    }

    pub fn validate(&self) -> Result<(), CoordinationStateError> {
        if self.schema_version != LEASE_SCHEMA_VERSION {
            return Err(CoordinationStateError::UnsupportedVersion {
                found: self.schema_version,
                supported: LEASE_SCHEMA_VERSION,
            });
        }
        if self.owner_id.is_nil() || self.lease_epoch == 0 {
            return Err(CoordinationStateError::Invalid(
                "lease owner_id must not be nil and lease_epoch must be >= 1".into(),
            ));
        }
        if self.expires_at_unix_ms <= self.acquired_at_unix_ms
            || self.last_heartbeat_unix_ms < self.acquired_at_unix_ms
            || self.last_heartbeat_unix_ms > self.expires_at_unix_ms
        {
            return Err(CoordinationStateError::Invalid(
                "invalid lease timestamp ordering".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum LeaseError {
    #[error("coordination store error: {0}")]
    Store(#[from] CoordinationStateStoreError),
    #[error("coordination state error: {0}")]
    State(#[from] CoordinationStateError),
    #[error("invalid lease configuration/record: {0}")]
    Invalid(String),
    #[error(
        "coordinator fenced: expected owner {expected_owner} epoch {expected_epoch}, found owner {found_owner:?} epoch {found_epoch:?}"
    )]
    Fenced {
        expected_owner: Uuid,
        expected_epoch: u64,
        found_owner: Option<Uuid>,
        found_epoch: Option<u64>,
    },
    #[error("coordinator lease expired")]
    LeaseExpired,
    #[error("coordinator lease is still active; takeover requires expiry")]
    LeaseStillActive,
}

/// Atomic lease CAS operations. Implementations must use store-level locking.
pub trait CoordinatorLeaseStore: Send + Sync {
    fn load_lease(&self, session_id: &SessionId) -> Result<Option<CoordinatorLease>, LeaseError>;
    fn acquire_lease(
        &self,
        session_id: &SessionId,
        owner_id: Uuid,
        lease_epoch: u64,
        ttl_ms: u64,
        now_unix_ms: u64,
    ) -> Result<CoordinatorLease, LeaseError>;
    fn renew_lease(
        &self,
        session_id: &SessionId,
        owner_id: Uuid,
        lease_epoch: u64,
        ttl_ms: u64,
        now_unix_ms: u64,
    ) -> Result<CoordinatorLease, LeaseError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::{AgentId, MessageId, MessageRecord, SessionContext};

    fn ctx(session: &SessionId) -> SessionContext {
        SessionContext::new(session.clone())
    }

    fn base_state() -> CoordinationState {
        let session = SessionId::new("sess-1").unwrap();
        CoordinationState::new(
            Uuid::new_v4(),
            session.clone(),
            TeamId::new("team-1").unwrap(),
            WorkflowId::new("wf-1").unwrap(),
            ctx(&session),
            10,
        )
        .unwrap()
    }

    #[test]
    fn valid_state_roundtrips() {
        let s = base_state();
        s.validate().unwrap();
        let json = serde_json::to_string(&s).unwrap();
        let back: CoordinationState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn rejects_unsupported_version() {
        let mut s = base_state();
        s.version = 99;
        let err = s.validate().unwrap_err();
        assert!(matches!(
            err,
            CoordinationStateError::UnsupportedVersion { found: 99, .. }
        ));
    }

    #[test]
    fn rejects_context_session_mismatch() {
        let mut s = base_state();
        s.context.session_id = SessionId::new("other").unwrap();
        let err = s.validate().unwrap_err();
        assert!(format!("{err}").contains("context.session_id"));
    }

    #[test]
    fn rejects_context_revision_mismatch() {
        let mut s = base_state();
        s.context_revision = 2;
        let err = s.validate().unwrap_err();
        assert!(format!("{err}").contains("revision mismatch"));
    }

    #[test]
    fn rejects_missing_or_invalid_agent_ref() {
        let mut s = base_state();
        s.agents.insert(
            "agent-1".to_owned(),
            CoordinationAgentState {
                agent_id: AgentId::new("agent-2").unwrap(),
                lifecycle: AgentLifecycle::Ready,
            },
        );
        let err = s.validate().unwrap_err();
        assert!(format!("{err}").contains("agent map key"));
    }

    #[test]
    fn rejects_invalid_message_state() {
        let mut s = base_state();
        let rec = MessageRecord {
            session_id: s.session_id.clone(),
            message_id: MessageId::new("m1").unwrap(),
            sequence_no: 1,
            state: MessageDeliveryState::Created,
            reason: None,
        };
        s.messages.insert(
            "m1".to_owned(),
            CoordinationMessageState {
                record: rec,
                state: MessageDeliveryState::Accepted,
            },
        );
        let err = s.validate().unwrap_err();
        assert!(format!("{err}").contains("state mismatch"));
    }

    #[test]
    fn rejects_message_session_ref_mismatch() {
        let mut s = base_state();
        let rec = MessageRecord {
            session_id: SessionId::new("other").unwrap(),
            message_id: MessageId::new("m1").unwrap(),
            sequence_no: 1,
            state: MessageDeliveryState::Created,
            reason: None,
        };
        s.messages.insert(
            "m1".to_owned(),
            CoordinationMessageState {
                state: rec.state,
                record: rec,
            },
        );
        let err = s.validate().unwrap_err();
        assert!(format!("{err}").contains("session_id does not match"));
    }
}

/// Storage interface for coordination state/checkpoints (FORGE-047).
/// FS implementation is FORGE-055.
pub trait CoordinationStateStore: Send + Sync {
    fn save_state(
        &self,
        expected_revision: Option<u64>,
        state: &CoordinationState,
    ) -> Result<(), CoordinationStateStoreError>;
    fn load_state(
        &self,
        coordination_id: Uuid,
    ) -> Result<CoordinationState, CoordinationStateStoreError>;
    fn list_states(&self) -> Result<Vec<CoordinationState>, CoordinationStateStoreError>;
}

#[derive(Debug, Error)]
pub enum CoordinationStateStoreError {
    #[error("state error: {0}")]
    State(#[from] CoordinationStateError),
    #[error("coordination state not found: {coordination_id}")]
    NotFound { coordination_id: Uuid },
    #[error("checkpoint not found: coordination={coordination_id} checkpoint={checkpoint_id}")]
    CheckpointNotFound {
        coordination_id: Uuid,
        checkpoint_id: Uuid,
    },
    #[error(
        "revision conflict for coordination {coordination_id}: expected {expected}, found {found}"
    )]
    RevisionConflict {
        coordination_id: Uuid,
        expected: u64,
        found: u64,
    },
    #[error("invalid coordination store layout: {0}")]
    InvalidLayout(String),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("failed to encode json for {path}: {source}")]
    Encode {
        path: std::path::PathBuf,
        source: serde_json::Error,
    },
    #[error("failed to decode json for {path}: {source}")]
    Decode {
        path: std::path::PathBuf,
        source: serde_json::Error,
    },
}
