//! In-process message delivery state machine (FORGE-054).
//! No silent drops. No exactly-once claims.

use std::collections::{BTreeMap, BTreeSet};

use forge_core::{
    AgentId, AgentLifecycle, MessageDeliveryState, MessageEnvelope, SessionId, TeamSpec,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageStateTransition {
    pub message_id: String,
    pub from: Option<MessageDeliveryState>,
    pub to: MessageDeliveryState,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDeliveryOutcome {
    pub transitions: Vec<MessageStateTransition>,
    /// Messages successfully processed (safe to count as emitted).
    pub processed: Vec<MessageEnvelope>,
    /// True when a failure-path was hit (caller should fail the step/session).
    pub failed: bool,
    /// Coarse error.
    pub error: Option<String>,
}

pub struct MessageDeliveryTracker {
    seen_ids: BTreeSet<String>,
    last_sequence: u64,
}

impl MessageDeliveryTracker {
    pub fn new() -> Self {
        Self {
            seen_ids: BTreeSet::new(),
            last_sequence: 0,
        }
    }

    pub fn deliver_result_messages(
        &mut self,
        session_id: &SessionId,
        sender: &AgentId,
        messages: &[MessageEnvelope],
        team: &TeamSpec,
        agent_states: &BTreeMap<String, AgentLifecycle>,
        inboxes: &mut BTreeMap<String, Vec<MessageEnvelope>>,
    ) -> MessageDeliveryOutcome {
        let mut out = MessageDeliveryOutcome {
            transitions: Vec::new(),
            processed: Vec::new(),
            failed: false,
            error: None,
        };

        for msg in messages {
            let mid = msg.message_id.as_str().to_owned();
            out.transitions.push(MessageStateTransition {
                message_id: mid.clone(),
                from: None,
                to: MessageDeliveryState::Created,
                reason: None,
            });

            // rejection before accept: validation / duplicate / identity / sequence
            if let Some(reason) = self.reject_reason(session_id, sender, msg) {
                out.transitions.push(MessageStateTransition {
                    message_id: mid,
                    from: Some(MessageDeliveryState::Created),
                    to: MessageDeliveryState::Rejected,
                    reason: Some(reason.clone()),
                });
                out.failed = true;
                out.error = Some(format!("message rejected before accept: {reason}"));
                return out;
            }

            // accept (reserve dedup/sequence so duplicates later are rejected)
            self.seen_ids.insert(mid.clone());
            self.last_sequence = msg.sequence_no;
            out.transitions.push(MessageStateTransition {
                message_id: mid.clone(),
                from: Some(MessageDeliveryState::Created),
                to: MessageDeliveryState::Accepted,
                reason: None,
            });

            // delivery failure after accept: recipient must be in team
            if !team.has_agent(&msg.recipient) {
                out.transitions.push(MessageStateTransition {
                    message_id: mid,
                    from: Some(MessageDeliveryState::Accepted),
                    to: MessageDeliveryState::Failed,
                    reason: Some("unknown_recipient".into()),
                });
                out.failed = true;
                out.error = Some("message delivery failed after accept: unknown_recipient".into());
                return out;
            }

            // delivered
            inboxes
                .entry(msg.recipient.as_str().to_owned())
                .or_default()
                .push(msg.clone());
            out.transitions.push(MessageStateTransition {
                message_id: mid.clone(),
                from: Some(MessageDeliveryState::Accepted),
                to: MessageDeliveryState::Delivered,
                reason: None,
            });

            // processing failure after delivery: recipient cannot process now
            let recipient_state = agent_states
                .get(msg.recipient.as_str())
                .copied()
                .unwrap_or(AgentLifecycle::Registered);
            if !can_process_now(recipient_state) {
                out.transitions.push(MessageStateTransition {
                    message_id: mid,
                    from: Some(MessageDeliveryState::Delivered),
                    to: MessageDeliveryState::Failed,
                    reason: Some(format!("recipient_not_processable:{recipient_state:?}")),
                });
                out.failed = true;
                out.error = Some(
                    "message processing failed after delivery: recipient_not_processable".into(),
                );
                return out;
            }

            out.transitions.push(MessageStateTransition {
                message_id: mid,
                from: Some(MessageDeliveryState::Delivered),
                to: MessageDeliveryState::Processed,
                reason: None,
            });
            out.processed.push(msg.clone());
        }

        out
    }

    fn reject_reason(
        &self,
        session_id: &SessionId,
        sender: &AgentId,
        msg: &MessageEnvelope,
    ) -> Option<String> {
        if let Err(e) = msg.validate() {
            return Some(format!(
                "invalid_envelope:{}",
                e.0.first()
                    .map(|x| x.field.to_string())
                    .unwrap_or_else(|| "unknown".to_owned())
            ));
        }
        if &msg.session_id != session_id {
            return Some("session_mismatch".into());
        }
        if &msg.sender != sender {
            return Some("sender_mismatch".into());
        }
        if self.seen_ids.contains(msg.message_id.as_str()) {
            return Some("duplicate_message_id".into());
        }
        if msg.sequence_no <= self.last_sequence {
            return Some("non_monotonic_sequence".into());
        }
        None
    }
}

fn can_process_now(state: AgentLifecycle) -> bool {
    matches!(state, AgentLifecycle::Ready | AgentLifecycle::Busy)
}

impl Default for MessageDeliveryTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::{
        AgentRole, COORDINATION_SCHEMA_VERSION, MessageEnvelope, MessageId, MessageKind,
        RedactedPayload, TeamId, TeamMember, TeamSpec,
    };

    fn session() -> SessionId {
        SessionId::new("sess-1").unwrap()
    }
    fn sender() -> AgentId {
        AgentId::new("planner-1").unwrap()
    }
    fn recipient() -> AgentId {
        AgentId::new("executor-1").unwrap()
    }
    fn team() -> TeamSpec {
        TeamSpec {
            id: TeamId::new("team-1").unwrap(),
            name: "t".into(),
            members: vec![
                TeamMember {
                    agent_id: sender(),
                    role: AgentRole::new("planner").unwrap(),
                },
                TeamMember {
                    agent_id: recipient(),
                    role: AgentRole::new("executor").unwrap(),
                },
            ],
            description: None,
        }
    }
    fn msg(id: &str, seq: u64, to: AgentId) -> MessageEnvelope {
        MessageEnvelope {
            schema_version: COORDINATION_SCHEMA_VERSION,
            session_id: session(),
            message_id: MessageId::new(id).unwrap(),
            sequence_no: seq,
            sender: sender(),
            recipient: to,
            kind: MessageKind::AgentToAgent,
            payload: RedactedPayload {
                text: Some("hi".into()),
                content_hash: None,
                content_omitted: false,
                metadata: BTreeMap::new(),
            },
        }
    }
    fn states() -> BTreeMap<String, AgentLifecycle> {
        BTreeMap::from([
            (sender().as_str().to_owned(), AgentLifecycle::Busy),
            (recipient().as_str().to_owned(), AgentLifecycle::Ready),
        ])
    }

    #[test]
    fn duplicate_message_id_is_rejected_before_accept() {
        let mut tracker = MessageDeliveryTracker::new();
        let mut inboxes = BTreeMap::new();
        let m1 = msg("m1", 1, recipient());
        let out1 = tracker.deliver_result_messages(
            &session(),
            &sender(),
            std::slice::from_ref(&m1),
            &team(),
            &states(),
            &mut inboxes,
        );
        assert!(!out1.failed);
        assert!(
            out1.transitions
                .iter()
                .any(|t| t.to == MessageDeliveryState::Processed)
        );

        let mut inboxes2 = BTreeMap::new();
        let out2 = tracker.deliver_result_messages(
            &session(),
            &sender(),
            std::slice::from_ref(&m1),
            &team(),
            &states(),
            &mut inboxes2,
        );
        assert!(out2.failed);
        assert!(
            out2.transitions
                .iter()
                .any(|t| t.to == MessageDeliveryState::Rejected
                    && t.reason.as_deref() == Some("duplicate_message_id"))
        );
        assert!(!out2.transitions.iter().any(|t| {
            t.to == MessageDeliveryState::Accepted
                && t.message_id == "m1"
                && out2
                    .transitions
                    .iter()
                    .filter(|x| x.message_id == "m1")
                    .count()
                    > 2
        }));
    }

    #[test]
    fn unknown_recipient_fails_after_accept() {
        let mut tracker = MessageDeliveryTracker::new();
        let mut inboxes = BTreeMap::new();
        let m = msg("m2", 1, AgentId::new("ghost-1").unwrap());
        let out = tracker.deliver_result_messages(
            &session(),
            &sender(),
            std::slice::from_ref(&m),
            &team(),
            &states(),
            &mut inboxes,
        );
        assert!(out.failed);
        let tos: Vec<_> = out.transitions.iter().map(|t| (t.from, t.to)).collect();
        assert!(tos.contains(&(None, MessageDeliveryState::Created)));
        assert!(tos.contains(&(
            Some(MessageDeliveryState::Created),
            MessageDeliveryState::Accepted
        )));
        assert!(tos.contains(&(
            Some(MessageDeliveryState::Accepted),
            MessageDeliveryState::Failed
        )));
        assert!(
            out.error
                .as_deref()
                .unwrap_or("")
                .contains("unknown_recipient")
        );
    }

    #[test]
    fn processing_failure_after_delivery_when_recipient_not_processable() {
        let mut tracker = MessageDeliveryTracker::new();
        let mut inboxes = BTreeMap::new();
        let mut st = states();
        st.insert(recipient().as_str().to_owned(), AgentLifecycle::Retired);
        let out = tracker.deliver_result_messages(
            &session(),
            &sender(),
            std::slice::from_ref(&msg("m3", 1, recipient())),
            &team(),
            &st,
            &mut inboxes,
        );
        assert!(out.failed);
        assert!(
            out.transitions
                .iter()
                .any(|t| t.from == Some(MessageDeliveryState::Delivered)
                    && t.to == MessageDeliveryState::Failed)
        );
        // message was delivered to inbox before processing failure (explicit state recorded)
        assert_eq!(inboxes.get(recipient().as_str()).map(|v| v.len()), Some(1));
    }

    #[test]
    fn invalid_or_mismatched_message_rejected_before_accept() {
        let mut tracker = MessageDeliveryTracker::new();
        let mut inboxes = BTreeMap::new();
        let mut bad = msg("m4", 1, recipient());
        bad.session_id = SessionId::new("other").unwrap();
        let out = tracker.deliver_result_messages(
            &session(),
            &sender(),
            std::slice::from_ref(&bad),
            &team(),
            &states(),
            &mut inboxes,
        );
        assert!(out.failed);
        assert!(
            out.transitions
                .iter()
                .any(|t| t.to == MessageDeliveryState::Rejected)
        );
        assert!(
            !out.transitions
                .iter()
                .any(|t| t.to == MessageDeliveryState::Accepted)
        );
    }
}
