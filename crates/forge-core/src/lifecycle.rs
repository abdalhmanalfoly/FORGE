use std::fmt;

use serde::{Deserialize, Serialize};

use crate::message::MessageDeliveryState;
use crate::validation::{ValidationError, ValidationErrors};

/// Generic lifecycle transition error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleTransitionError {
    pub entity: &'static str,
    pub from: String,
    pub to: String,
    pub reason: String,
}

impl LifecycleTransitionError {
    pub fn new(
        entity: &'static str,
        from: impl Into<String>,
        to: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            entity,
            from: from.into(),
            to: to.into(),
            reason: reason.into(),
        }
    }
    pub fn into_validation_error(self, field: &'static str) -> ValidationError {
        ValidationError::invalid_value(field, self.to_string())
    }
}

impl fmt::Display for LifecycleTransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid {} transition: {} -> {} ({})",
            self.entity, self.from, self.to, self.reason
        )
    }
}
impl std::error::Error for LifecycleTransitionError {}

pub type LifecycleResult<T = ()> = Result<T, LifecycleTransitionError>;

fn ensure(
    entity: &'static str,
    from: impl fmt::Debug,
    to: impl fmt::Debug,
    allowed: bool,
    reason: &str,
) -> LifecycleResult<()> {
    if allowed {
        Ok(())
    } else {
        Err(LifecycleTransitionError::new(
            entity,
            format!("{from:?}"),
            format!("{to:?}"),
            reason,
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLifecycle {
    Registered,
    Ready,
    Busy,
    Suspended,
    Draining,
    Retired,
}
impl AgentLifecycle {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Retired)
    }
    pub const fn can_transition_to(self, next: Self) -> bool {
        use AgentLifecycle as S;
        matches!(
            (self, next),
            (S::Registered, S::Ready | S::Retired)
                | (S::Ready, S::Busy | S::Suspended | S::Draining | S::Retired)
                | (S::Busy, S::Ready | S::Suspended | S::Draining | S::Retired)
                | (S::Suspended, S::Ready | S::Draining | S::Retired)
                | (S::Draining, S::Retired | S::Ready)
        )
    }
    pub fn transition_to(self, next: Self) -> LifecycleResult<Self> {
        ensure(
            "agent",
            self,
            next,
            self.can_transition_to(next),
            "transition not allowed by agent lifecycle table",
        )?;
        Ok(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamLifecycle {
    Draft,
    Active,
    Paused,
    Dissolved,
}
impl TeamLifecycle {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Dissolved)
    }
    pub const fn can_transition_to(self, next: Self) -> bool {
        use TeamLifecycle as S;
        matches!(
            (self, next),
            (S::Draft, S::Active | S::Dissolved)
                | (S::Active, S::Paused | S::Dissolved)
                | (S::Paused, S::Active | S::Dissolved)
        )
    }
    pub fn transition_to(self, next: Self) -> LifecycleResult<Self> {
        ensure(
            "team",
            self,
            next,
            self.can_transition_to(next),
            "transition not allowed by team lifecycle table",
        )?;
        Ok(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycle {
    Pending,
    Running,
    WaitingForHuman,
    Blocked,
    Completed,
    Failed,
    Cancelled,
}
impl SessionLifecycle {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
    pub const fn can_transition_to(self, next: Self) -> bool {
        use SessionLifecycle as S;
        matches!(
            (self, next),
            (S::Pending, S::Running | S::Failed | S::Cancelled)
                | (
                    S::Running,
                    S::Completed | S::Failed | S::Cancelled | S::WaitingForHuman | S::Blocked
                )
                | (S::WaitingForHuman, S::Running | S::Failed | S::Cancelled)
                | (S::Blocked, S::Running | S::Failed | S::Cancelled)
        )
    }
    pub fn transition_to(self, next: Self) -> LifecycleResult<Self> {
        ensure(
            "session",
            self,
            next,
            self.can_transition_to(next),
            "transition not allowed by session lifecycle table",
        )?;
        Ok(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowLifecycle {
    Pending,
    Running,
    WaitingForHuman,
    Blocked,
    Completed,
    Failed,
    Cancelled,
}
impl WorkflowLifecycle {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
    pub const fn can_transition_to(self, next: Self) -> bool {
        use WorkflowLifecycle as S;
        matches!(
            (self, next),
            (S::Pending, S::Running | S::Failed | S::Cancelled)
                | (
                    S::Running,
                    S::Completed | S::Failed | S::Cancelled | S::WaitingForHuman | S::Blocked
                )
                | (S::WaitingForHuman, S::Running | S::Failed | S::Cancelled)
                | (S::Blocked, S::Running | S::Failed | S::Cancelled)
        )
    }
    pub fn transition_to(self, next: Self) -> LifecycleResult<Self> {
        ensure(
            "workflow",
            self,
            next,
            self.can_transition_to(next),
            "transition not allowed by workflow lifecycle table",
        )?;
        Ok(next)
    }
}

pub trait LifecycleState: Copy + fmt::Debug + Eq {
    fn entity_name() -> &'static str;
    fn is_terminal(self) -> bool;
    fn can_transition_to(self, next: Self) -> bool;
    fn transition_to(self, next: Self) -> LifecycleResult<Self> {
        ensure(
            Self::entity_name(),
            self,
            next,
            self.can_transition_to(next),
            "transition not allowed by lifecycle table",
        )?;
        Ok(next)
    }
}
impl LifecycleState for AgentLifecycle {
    fn entity_name() -> &'static str {
        "agent"
    }
    fn is_terminal(self) -> bool {
        self.is_terminal()
    }
    fn can_transition_to(self, next: Self) -> bool {
        self.can_transition_to(next)
    }
}
impl LifecycleState for TeamLifecycle {
    fn entity_name() -> &'static str {
        "team"
    }
    fn is_terminal(self) -> bool {
        self.is_terminal()
    }
    fn can_transition_to(self, next: Self) -> bool {
        self.can_transition_to(next)
    }
}
impl LifecycleState for SessionLifecycle {
    fn entity_name() -> &'static str {
        "session"
    }
    fn is_terminal(self) -> bool {
        self.is_terminal()
    }
    fn can_transition_to(self, next: Self) -> bool {
        self.can_transition_to(next)
    }
}
impl LifecycleState for WorkflowLifecycle {
    fn entity_name() -> &'static str {
        "workflow"
    }
    fn is_terminal(self) -> bool {
        self.is_terminal()
    }
    fn can_transition_to(self, next: Self) -> bool {
        self.can_transition_to(next)
    }
}

/// Message delivery transition table (FORGE-043 / ADR-V1.5-003).
pub fn can_transition_message(from: MessageDeliveryState, to: MessageDeliveryState) -> bool {
    use MessageDeliveryState as S;
    matches!(
        (from, to),
        (S::Created, S::Accepted | S::Rejected)
            | (S::Accepted, S::Delivered | S::Failed)
            | (S::Delivered, S::Processed | S::Failed)
    )
}

pub fn transition_message(
    from: MessageDeliveryState,
    to: MessageDeliveryState,
) -> LifecycleResult<MessageDeliveryState> {
    ensure(
        "message",
        from,
        to,
        can_transition_message(from, to),
        "transition not allowed by message lifecycle table",
    )?;
    Ok(to)
}

pub fn validate_message_transition(
    from: MessageDeliveryState,
    to: MessageDeliveryState,
) -> Result<(), ValidationErrors> {
    transition_message(from, to)
        .map(|_| ())
        .map_err(|e| ValidationErrors::from(e.into_validation_error("message.state")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::MessageDeliveryState;

    #[test]
    fn agent_lifecycle_allows_expected_edges() {
        assert!(AgentLifecycle::Registered.can_transition_to(AgentLifecycle::Ready));
        assert!(AgentLifecycle::Ready.can_transition_to(AgentLifecycle::Busy));
        assert!(AgentLifecycle::Busy.can_transition_to(AgentLifecycle::Ready));
        assert!(AgentLifecycle::Busy.can_transition_to(AgentLifecycle::Suspended));
        assert!(AgentLifecycle::Suspended.can_transition_to(AgentLifecycle::Ready));
        assert!(AgentLifecycle::Draining.can_transition_to(AgentLifecycle::Retired));
        assert!(AgentLifecycle::Retired.is_terminal());
    }

    #[test]
    fn agent_lifecycle_rejects_illegal_and_terminal_mutation() {
        let err = AgentLifecycle::Registered
            .transition_to(AgentLifecycle::Busy)
            .unwrap_err();
        assert_eq!(err.entity, "agent");
        assert!(
            AgentLifecycle::Retired
                .transition_to(AgentLifecycle::Ready)
                .is_err()
        );
    }

    #[test]
    fn team_lifecycle_happy_and_illegal() {
        assert_eq!(
            TeamLifecycle::Draft
                .transition_to(TeamLifecycle::Active)
                .unwrap(),
            TeamLifecycle::Active
        );
        assert_eq!(
            TeamLifecycle::Active
                .transition_to(TeamLifecycle::Paused)
                .unwrap(),
            TeamLifecycle::Paused
        );
        assert_eq!(
            TeamLifecycle::Paused
                .transition_to(TeamLifecycle::Active)
                .unwrap(),
            TeamLifecycle::Active
        );
        assert!(
            TeamLifecycle::Draft
                .transition_to(TeamLifecycle::Paused)
                .is_err()
        );
        assert!(
            TeamLifecycle::Dissolved
                .transition_to(TeamLifecycle::Active)
                .is_err()
        );
    }

    #[test]
    fn session_lifecycle_happy_hitl_and_blocked_paths() {
        assert_eq!(
            SessionLifecycle::Pending
                .transition_to(SessionLifecycle::Running)
                .unwrap(),
            SessionLifecycle::Running
        );
        assert_eq!(
            SessionLifecycle::Running
                .transition_to(SessionLifecycle::WaitingForHuman)
                .unwrap(),
            SessionLifecycle::WaitingForHuman
        );
        assert_eq!(
            SessionLifecycle::WaitingForHuman
                .transition_to(SessionLifecycle::Running)
                .unwrap(),
            SessionLifecycle::Running
        );
        assert_eq!(
            SessionLifecycle::Running
                .transition_to(SessionLifecycle::Blocked)
                .unwrap(),
            SessionLifecycle::Blocked
        );
        assert_eq!(
            SessionLifecycle::Blocked
                .transition_to(SessionLifecycle::Running)
                .unwrap(),
            SessionLifecycle::Running
        );
        assert_eq!(
            SessionLifecycle::Running
                .transition_to(SessionLifecycle::Completed)
                .unwrap(),
            SessionLifecycle::Completed
        );
    }

    #[test]
    fn session_lifecycle_rejects_illegal_and_terminal() {
        assert!(
            SessionLifecycle::Pending
                .transition_to(SessionLifecycle::Completed)
                .is_err()
        );
        assert!(
            SessionLifecycle::WaitingForHuman
                .transition_to(SessionLifecycle::Completed)
                .is_err()
        );
        assert!(
            SessionLifecycle::Blocked
                .transition_to(SessionLifecycle::WaitingForHuman)
                .is_err()
        );
        assert!(
            SessionLifecycle::Completed
                .transition_to(SessionLifecycle::Running)
                .is_err()
        );
        assert!(
            SessionLifecycle::Failed
                .transition_to(SessionLifecycle::Running)
                .is_err()
        );
    }

    #[test]
    fn workflow_lifecycle_matches_expected_table() {
        for (from, to, ok) in [
            (WorkflowLifecycle::Pending, WorkflowLifecycle::Running, true),
            (
                WorkflowLifecycle::Running,
                WorkflowLifecycle::WaitingForHuman,
                true,
            ),
            (WorkflowLifecycle::Running, WorkflowLifecycle::Blocked, true),
            (
                WorkflowLifecycle::WaitingForHuman,
                WorkflowLifecycle::Running,
                true,
            ),
            (WorkflowLifecycle::Blocked, WorkflowLifecycle::Failed, true),
            (
                WorkflowLifecycle::Pending,
                WorkflowLifecycle::Completed,
                false,
            ),
            (
                WorkflowLifecycle::Cancelled,
                WorkflowLifecycle::Running,
                false,
            ),
            (
                WorkflowLifecycle::Blocked,
                WorkflowLifecycle::WaitingForHuman,
                false,
            ),
        ] {
            assert_eq!(from.can_transition_to(to), ok, "{from:?}->{to:?}");
        }
    }

    #[test]
    fn message_lifecycle_allows_only_defined_edges() {
        use MessageDeliveryState as S;
        assert!(can_transition_message(S::Created, S::Accepted));
        assert!(can_transition_message(S::Created, S::Rejected));
        assert!(can_transition_message(S::Accepted, S::Delivered));
        assert!(can_transition_message(S::Accepted, S::Failed));
        assert!(can_transition_message(S::Delivered, S::Processed));
        assert!(can_transition_message(S::Delivered, S::Failed));
        assert!(!can_transition_message(S::Created, S::Delivered));
        assert!(!can_transition_message(S::Rejected, S::Accepted));
        assert!(!can_transition_message(S::Processed, S::Failed));
        let err = transition_message(S::Delivered, S::Accepted).unwrap_err();
        assert_eq!(err.entity, "message");
    }

    #[test]
    fn validate_message_transition_maps_to_validation_error() {
        let err = validate_message_transition(
            MessageDeliveryState::Created,
            MessageDeliveryState::Processed,
        )
        .unwrap_err();
        assert!(err.0[0].message.contains("invalid message transition"));
    }
}
