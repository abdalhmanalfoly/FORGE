//! In-memory sequential coordinator loop (FORGE-045).
//! Deterministic, no persistence, no tool dispatch, no LLM.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use forge_core::{
    AgentId, AgentLifecycle, CoordinationMode, SessionId, SessionLifecycle, SessionSpec, TeamSpec,
    WorkflowLifecycle, WorkflowSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentError, AgentStepInput, AgentStepResult, AgentStepStatus};
use crate::agent_registry::{AgentRegistry, AgentRegistryError};
use crate::coordination_state::{
    CoordinationAgentState, CoordinationState, CoordinationStateStoreError,
};
use crate::coordination_store::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointStore,
    FsCoordinationStateStore,
};
use crate::message_delivery::MessageDeliveryTracker;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum CoordinatorError {
    #[error("registry error: {0}")]
    Registry(#[from] AgentRegistryError),
    #[error("invalid session/workflow configuration: {0}")]
    InvalidConfig(String),
    #[error("agent '{agent_id}' step '{step_id}' failed: {kind}")]
    AgentStep {
        agent_id: String,
        step_id: String,
        kind: String,
    },
    #[error("invalid agent result: {0}")]
    InvalidResult(String),
    #[error("coordination budget exceeded: {0}")]
    BudgetExceeded(String),
    #[error("coordination timed out after {0} ms")]
    Timeout(u64),
    #[error("coordination cancelled")]
    Cancelled,
    #[error("no step progress (deadlock): {0}")]
    Deadlock(String),
    #[error("checkpoint store error: {0}")]
    Checkpoint(#[from] CoordinationStateStoreError),
    #[error("coordination state error: {0}")]
    State(#[from] crate::coordination_state::CoordinationStateError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationTerminalState {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    BudgetExceeded,
    Deadlocked,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepExecutionRecord {
    pub step_id: String,
    pub agent_id: String,
    pub status: AgentStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    pub messages_emitted: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransitionRecord {
    pub entity: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationReport {
    pub session_id: SessionId,
    pub mode: CoordinationMode,
    pub session_lifecycle: SessionLifecycle,
    pub workflow_lifecycle: WorkflowLifecycle,
    pub terminal_state: CoordinationTerminalState,
    pub steps_executed: u32,
    pub messages_emitted: u32,
    pub total_duration_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub step_records: Vec<StepExecutionRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transitions: Vec<TransitionRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct SequentialCoordinator<'a> {
    registry: &'a AgentRegistry,
    checkpoint_store: Option<&'a dyn CoordinationCheckpointStore>,
}

impl<'a> SequentialCoordinator<'a> {
    pub fn new(registry: &'a AgentRegistry) -> Self {
        Self {
            registry,
            checkpoint_store: None,
        }
    }

    /// Opt-in checkpointing (FORGE-048). No behavior change when not set.
    pub fn with_checkpoint_store(mut self, store: &'a dyn CoordinationCheckpointStore) -> Self {
        self.checkpoint_store = Some(store);
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn checkpoint(
        &self,
        coordination_id: Uuid,
        kind: CoordinationCheckpointKind,
        session: &SessionSpec,
        team: &TeamSpec,
        workflow: &WorkflowSpec,
        session_state: SessionLifecycle,
        workflow_state: WorkflowLifecycle,
        agent_states: &BTreeMap<String, AgentLifecycle>,
        delivery: &MessageDeliveryTracker,
        last_revision: &mut u64,
        terminal_state: Option<CoordinationTerminalState>,
        error: Option<&str>,
    ) -> Result<(), CoordinatorError> {
        let Some(store) = self.checkpoint_store else {
            return Ok(());
        };
        let mut ctx = forge_core::SessionContext::new(session.id.clone());
        // Redacted metadata only (no raw tool I/O/secrets/errors).
        let _ = ctx
            .entries
            .insert("mode".into(), format!("{:?}", session.mode));
        let _ = ctx
            .entries
            .insert("session_lifecycle".into(), format!("{session_state:?}"));
        let _ = ctx
            .entries
            .insert("workflow_lifecycle".into(), format!("{workflow_state:?}"));
        if let Some(t) = terminal_state {
            let _ = ctx.entries.insert("terminal".into(), format!("{t:?}"));
        }
        if let Some(e) = error {
            let _ = ctx
                .entries
                .insert("error_kind".into(), e.chars().take(120).collect::<String>());
        }
        let now = FsCoordinationStateStore::now_unix_ms();
        let mut state = CoordinationState::new(
            coordination_id,
            session.id.clone(),
            team.id.clone(),
            workflow.id.clone(),
            ctx,
            now,
        )?;
        state.session_lifecycle = session_state;
        state.workflow_lifecycle = workflow_state;
        for (k, v) in agent_states {
            if let Ok(agent_id) = forge_core::AgentId::new(k.clone()) {
                state.agents.insert(
                    k.clone(),
                    CoordinationAgentState {
                        agent_id,
                        lifecycle: *v,
                    },
                );
            }
        }
        // message records omitted in FORGE-048 minimal checkpoint (tracker has no record map);
        // message-transition boundary is still checkpointed.
        let _ = delivery;
        state.revision = *last_revision;
        state.validate()?;
        let cp = CoordinationCheckpointRecord::new(kind, state, now);
        let expected = Some(*last_revision);
        store.save_checkpoint_and_state(&cp, expected)?;
        *last_revision = cp.state.revision;
        Ok(())
    }

    pub async fn run(
        &self,
        session: &SessionSpec,
        workflow: &WorkflowSpec,
        team: &TeamSpec,
        initial_goal: impl Into<String>,
        cancel: &CancellationToken,
    ) -> CoordinationReport {
        let started = Instant::now();
        let goal = initial_goal.into();
        let mut transitions = Vec::new();
        let mut step_records = Vec::new();
        let mut messages_emitted: u32 = 0;
        let mut steps_executed: u32 = 0;
        let mut session_state = SessionLifecycle::Pending;
        let mut workflow_state = WorkflowLifecycle::Pending;
        let coordination_id = Uuid::new_v4();
        let mut checkpoint_rev: u64 = 0;
        let mut agent_states: BTreeMap<String, AgentLifecycle> = BTreeMap::new();
        let mut delivery = MessageDeliveryTracker::new();

        let finish = |ss: SessionLifecycle,
                      ws: WorkflowLifecycle,
                      terminal: CoordinationTerminalState,
                      error: Option<String>,
                      transitions: Vec<TransitionRecord>,
                      step_records: Vec<StepExecutionRecord>,
                      steps_executed: u32,
                      messages_emitted: u32|
         -> CoordinationReport {
            CoordinationReport {
                session_id: session.id.clone(),
                mode: session.mode,
                session_lifecycle: ss,
                workflow_lifecycle: ws,
                terminal_state: terminal,
                steps_executed,
                messages_emitted,
                total_duration_ms: started.elapsed().as_millis() as u64,
                step_records,
                transitions,
                error,
            }
        };

        macro_rules! checkpoint_or_fail {
            ($kind:expr, $ss:expr, $ws:expr, $agent_states:expr, $delivery:expr, $terminal:expr, $err:expr) => {
                if let Err(e) = self.checkpoint(
                    coordination_id,
                    $kind,
                    session,
                    team,
                    workflow,
                    $ss,
                    $ws,
                    $agent_states,
                    $delivery,
                    &mut checkpoint_rev,
                    $terminal,
                    $err,
                ) {
                    // typed store error; apply defined transition (fail) and do not redispatch
                    let mut t2 = transitions.clone();
                    let ss2 = if $ss != SessionLifecycle::Failed
                        && $ss != SessionLifecycle::Cancelled
                        && $ss != SessionLifecycle::Completed
                    {
                        transition_session(&mut t2, $ss, SessionLifecycle::Failed)
                    } else {
                        $ss
                    };
                    let ws2 = if $ws != WorkflowLifecycle::Failed
                        && $ws != WorkflowLifecycle::Cancelled
                        && $ws != WorkflowLifecycle::Completed
                    {
                        transition_workflow(&mut t2, $ws, WorkflowLifecycle::Failed)
                    } else {
                        $ws
                    };
                    return finish(
                        ss2,
                        ws2,
                        CoordinationTerminalState::Failed,
                        Some(e.to_string()),
                        t2,
                        step_records.clone(),
                        steps_executed,
                        messages_emitted,
                    );
                }
            };
        }

        if let Err(e) = self.validate_config(session, workflow, team) {
            push_transition(
                &mut transitions,
                "session",
                session_state,
                SessionLifecycle::Failed,
            );
            push_transition(
                &mut transitions,
                "workflow",
                workflow_state,
                WorkflowLifecycle::Failed,
            );
            checkpoint_or_fail!(
                CoordinationCheckpointKind::Terminal,
                SessionLifecycle::Failed,
                WorkflowLifecycle::Failed,
                &agent_states,
                &delivery,
                Some(CoordinationTerminalState::Failed),
                Some("config_invalid")
            );
            return finish(
                SessionLifecycle::Failed,
                WorkflowLifecycle::Failed,
                CoordinationTerminalState::Failed,
                Some(e.to_string()),
                transitions,
                step_records,
                steps_executed,
                messages_emitted,
            );
        }

        // session start checkpoint (before running transitions persistable point)
        checkpoint_or_fail!(
            CoordinationCheckpointKind::SessionStart,
            session_state,
            workflow_state,
            &agent_states,
            &delivery,
            None,
            None
        );

        session_state =
            transition_session(&mut transitions, session_state, SessionLifecycle::Running);
        workflow_state =
            transition_workflow(&mut transitions, workflow_state, WorkflowLifecycle::Running);
        checkpoint_or_fail!(
            CoordinationCheckpointKind::SessionStart,
            session_state,
            workflow_state,
            &agent_states,
            &delivery,
            None,
            None
        );

        let budget = session.budget;
        let deadline = started + Duration::from_millis(budget.timeout_ms);
        let order = match plan_order(workflow) {
            Ok(o) => o,
            Err(e) => {
                session_state =
                    transition_session(&mut transitions, session_state, SessionLifecycle::Failed);
                workflow_state = transition_workflow(
                    &mut transitions,
                    workflow_state,
                    WorkflowLifecycle::Failed,
                );
                checkpoint_or_fail!(
                    CoordinationCheckpointKind::Terminal,
                    session_state,
                    workflow_state,
                    &agent_states,
                    &delivery,
                    Some(CoordinationTerminalState::Deadlocked),
                    Some("deadlock")
                );
                return finish(
                    session_state,
                    workflow_state,
                    CoordinationTerminalState::Deadlocked,
                    Some(e.to_string()),
                    transitions,
                    step_records,
                    steps_executed,
                    messages_emitted,
                );
            }
        };

        let mut completed: BTreeSet<String> = BTreeSet::new();
        for member in &team.members {
            agent_states.insert(member.agent_id.as_str().to_owned(), AgentLifecycle::Ready);
        }
        let mut inboxes: BTreeMap<String, Vec<forge_core::MessageEnvelope>> = BTreeMap::new();
        let mut progress_made = false;

        for step_id in &order {
            if cancel.is_cancelled() {
                session_state = transition_session(
                    &mut transitions,
                    session_state,
                    SessionLifecycle::Cancelled,
                );
                workflow_state = transition_workflow(
                    &mut transitions,
                    workflow_state,
                    WorkflowLifecycle::Cancelled,
                );
                checkpoint_or_fail!(
                    CoordinationCheckpointKind::Terminal,
                    session_state,
                    workflow_state,
                    &agent_states,
                    &delivery,
                    Some(CoordinationTerminalState::Cancelled),
                    Some("cancelled")
                );
                return finish(
                    session_state,
                    workflow_state,
                    CoordinationTerminalState::Cancelled,
                    Some("coordination cancelled".into()),
                    transitions,
                    step_records,
                    steps_executed,
                    messages_emitted,
                );
            }
            if Instant::now() >= deadline {
                session_state =
                    transition_session(&mut transitions, session_state, SessionLifecycle::Failed);
                workflow_state = transition_workflow(
                    &mut transitions,
                    workflow_state,
                    WorkflowLifecycle::Failed,
                );
                checkpoint_or_fail!(
                    CoordinationCheckpointKind::Terminal,
                    session_state,
                    workflow_state,
                    &agent_states,
                    &delivery,
                    Some(CoordinationTerminalState::TimedOut),
                    Some("timeout")
                );
                return finish(
                    session_state,
                    workflow_state,
                    CoordinationTerminalState::TimedOut,
                    Some(format!(
                        "coordination timed out after {} ms",
                        budget.timeout_ms
                    )),
                    transitions,
                    step_records,
                    steps_executed,
                    messages_emitted,
                );
            }
            if steps_executed >= budget.max_steps {
                session_state =
                    transition_session(&mut transitions, session_state, SessionLifecycle::Failed);
                workflow_state = transition_workflow(
                    &mut transitions,
                    workflow_state,
                    WorkflowLifecycle::Failed,
                );
                checkpoint_or_fail!(
                    CoordinationCheckpointKind::Terminal,
                    session_state,
                    workflow_state,
                    &agent_states,
                    &delivery,
                    Some(CoordinationTerminalState::BudgetExceeded),
                    Some("max_steps")
                );
                return finish(
                    session_state,
                    workflow_state,
                    CoordinationTerminalState::BudgetExceeded,
                    Some("max_steps budget exceeded".into()),
                    transitions,
                    step_records,
                    steps_executed,
                    messages_emitted,
                );
            }

            let step = match workflow.steps.iter().find(|s| s.id.as_str() == step_id) {
                Some(s) => s,
                None => {
                    session_state = transition_session(
                        &mut transitions,
                        session_state,
                        SessionLifecycle::Failed,
                    );
                    workflow_state = transition_workflow(
                        &mut transitions,
                        workflow_state,
                        WorkflowLifecycle::Failed,
                    );
                    return finish(
                        session_state,
                        workflow_state,
                        CoordinationTerminalState::Failed,
                        Some(format!("internal error: step '{step_id}' missing")),
                        transitions,
                        step_records,
                        steps_executed,
                        messages_emitted,
                    );
                }
            };
            if !step
                .depends_on
                .iter()
                .all(|d| completed.contains(d.as_str()))
            {
                session_state =
                    transition_session(&mut transitions, session_state, SessionLifecycle::Failed);
                workflow_state = transition_workflow(
                    &mut transitions,
                    workflow_state,
                    WorkflowLifecycle::Failed,
                );
                checkpoint_or_fail!(
                    CoordinationCheckpointKind::Terminal,
                    session_state,
                    workflow_state,
                    &agent_states,
                    &delivery,
                    Some(CoordinationTerminalState::Deadlocked),
                    Some("deadlock")
                );
                return finish(
                    session_state,
                    workflow_state,
                    CoordinationTerminalState::Deadlocked,
                    Some(format!(
                        "step '{}' dependencies not satisfied in sequential plan",
                        step.id
                    )),
                    transitions,
                    step_records,
                    steps_executed,
                    messages_emitted,
                );
            }
            let agent = match self.resolve_agent(team, step) {
                Ok(a) => a,
                Err(e) => {
                    session_state = transition_session(
                        &mut transitions,
                        session_state,
                        SessionLifecycle::Failed,
                    );
                    workflow_state = transition_workflow(
                        &mut transitions,
                        workflow_state,
                        WorkflowLifecycle::Failed,
                    );
                    checkpoint_or_fail!(
                        CoordinationCheckpointKind::Terminal,
                        session_state,
                        workflow_state,
                        &agent_states,
                        &delivery,
                        Some(CoordinationTerminalState::Failed),
                        Some("resolve_agent_failed")
                    );
                    return finish(
                        session_state,
                        workflow_state,
                        CoordinationTerminalState::Failed,
                        Some(e.to_string()),
                        transitions,
                        step_records,
                        steps_executed,
                        messages_emitted,
                    );
                }
            };
            let agent_id = agent.id().clone();
            let agent_key = agent_id.as_str().to_owned();
            let prev = agent_states
                .get(&agent_key)
                .copied()
                .unwrap_or(AgentLifecycle::Ready);
            if prev.can_transition_to(AgentLifecycle::Busy) {
                agent_states.insert(agent_key.clone(), AgentLifecycle::Busy);
                push_transition(
                    &mut transitions,
                    &format!("agent:{agent_key}"),
                    prev,
                    AgentLifecycle::Busy,
                );
            }

            // checkpoint: step assignment (before dispatch)
            checkpoint_or_fail!(
                CoordinationCheckpointKind::StepAssignment,
                session_state,
                workflow_state,
                &agent_states,
                &delivery,
                None,
                None
            );

            let input = AgentStepInput {
                session_id: session.id.clone(),
                step_id: step.id.as_str().to_owned(),
                goal: goal.clone(),
                input: None,
                context_entries: Vec::new(),
                inbox: inboxes.get(&agent_key).cloned().unwrap_or_default(),
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                mark_agent_ready(&mut transitions, &mut agent_states, &agent_key);
                session_state =
                    transition_session(&mut transitions, session_state, SessionLifecycle::Failed);
                workflow_state = transition_workflow(
                    &mut transitions,
                    workflow_state,
                    WorkflowLifecycle::Failed,
                );
                checkpoint_or_fail!(
                    CoordinationCheckpointKind::Terminal,
                    session_state,
                    workflow_state,
                    &agent_states,
                    &delivery,
                    Some(CoordinationTerminalState::TimedOut),
                    Some("timeout")
                );
                return finish(
                    session_state,
                    workflow_state,
                    CoordinationTerminalState::TimedOut,
                    Some(format!(
                        "coordination timed out after {} ms",
                        budget.timeout_ms
                    )),
                    transitions,
                    step_records,
                    steps_executed,
                    messages_emitted,
                );
            }

            let step_run = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(CoordinatorError::Cancelled),
                _ = tokio::time::sleep(remaining) => Err(CoordinatorError::Timeout(budget.timeout_ms)),
                res = agent.run_step(input) => res.map_err(|e: AgentError| CoordinatorError::AgentStep { agent_id: agent_id.as_str().to_owned(), step_id: step.id.as_str().to_owned(), kind: e.kind().to_owned() }),
            };

            match step_run {
                Ok(result) => {
                    if let Err(e) = validate_result(&result, &agent_id, step.id.as_str()) {
                        mark_agent_ready(&mut transitions, &mut agent_states, &agent_key);
                        session_state = transition_session(
                            &mut transitions,
                            session_state,
                            SessionLifecycle::Failed,
                        );
                        workflow_state = transition_workflow(
                            &mut transitions,
                            workflow_state,
                            WorkflowLifecycle::Failed,
                        );
                        return finish(
                            session_state,
                            workflow_state,
                            CoordinationTerminalState::Failed,
                            Some(e.to_string()),
                            transitions,
                            step_records,
                            steps_executed,
                            messages_emitted,
                        );
                    }
                    let msg_count = result.messages.len() as u32;
                    if messages_emitted.saturating_add(msg_count) > budget.max_messages {
                        mark_agent_ready(&mut transitions, &mut agent_states, &agent_key);
                        session_state = transition_session(
                            &mut transitions,
                            session_state,
                            SessionLifecycle::Failed,
                        );
                        workflow_state = transition_workflow(
                            &mut transitions,
                            workflow_state,
                            WorkflowLifecycle::Failed,
                        );
                        return finish(
                            session_state,
                            workflow_state,
                            CoordinationTerminalState::BudgetExceeded,
                            Some("max_messages budget exceeded".into()),
                            transitions,
                            step_records,
                            steps_executed,
                            messages_emitted,
                        );
                    }

                    // explicit message delivery state machine (no silent drops)
                    let delivery_outcome = delivery.deliver_result_messages(
                        &session.id,
                        &agent_id,
                        &result.messages,
                        team,
                        &agent_states,
                        &mut inboxes,
                    );
                    for t in &delivery_outcome.transitions {
                        let from = t
                            .from
                            .map(|s| format!("{s:?}"))
                            .unwrap_or_else(|| "None".into());
                        transitions.push(TransitionRecord {
                            entity: format!("message:{}", t.message_id),
                            from,
                            to: format!("{:?}", t.to),
                        });
                    }
                    if !delivery_outcome.transitions.is_empty() {
                        checkpoint_or_fail!(
                            CoordinationCheckpointKind::MessageTransition,
                            session_state,
                            workflow_state,
                            &agent_states,
                            &delivery,
                            None,
                            None
                        );
                    }
                    if delivery_outcome.failed {
                        mark_agent_ready(&mut transitions, &mut agent_states, &agent_key);
                        session_state = transition_session(
                            &mut transitions,
                            session_state,
                            SessionLifecycle::Failed,
                        );
                        workflow_state = transition_workflow(
                            &mut transitions,
                            workflow_state,
                            WorkflowLifecycle::Failed,
                        );
                        checkpoint_or_fail!(
                            CoordinationCheckpointKind::MessageTransition,
                            session_state,
                            workflow_state,
                            &agent_states,
                            &delivery,
                            Some(CoordinationTerminalState::Failed),
                            Some("message_delivery_failed")
                        );
                        return finish(
                            session_state,
                            workflow_state,
                            CoordinationTerminalState::Failed,
                            delivery_outcome
                                .error
                                .or(Some("message delivery failed".into())),
                            transitions,
                            step_records,
                            steps_executed,
                            messages_emitted,
                        );
                    }

                    messages_emitted += delivery_outcome.processed.len() as u32;
                    steps_executed += 1;
                    progress_made = true;
                    let status = result.status.clone();
                    step_records.push(StepExecutionRecord {
                        step_id: step.id.as_str().to_owned(),
                        agent_id: agent_id.as_str().to_owned(),
                        status: status.clone(),
                        output: result.output.clone(),
                        error_kind: result.error_kind.clone(),
                        messages_emitted: delivery_outcome.processed.len(),
                    });
                    mark_agent_ready(&mut transitions, &mut agent_states, &agent_key);
                    match status {
                        AgentStepStatus::Completed => {
                            completed.insert(step.id.as_str().to_owned());
                        }
                        AgentStepStatus::Failed => {
                            session_state = transition_session(
                                &mut transitions,
                                session_state,
                                SessionLifecycle::Failed,
                            );
                            workflow_state = transition_workflow(
                                &mut transitions,
                                workflow_state,
                                WorkflowLifecycle::Failed,
                            );
                            return finish(
                                session_state,
                                workflow_state,
                                CoordinationTerminalState::Failed,
                                result.error_kind.or(Some("agent_step_failed".into())),
                                transitions,
                                step_records,
                                steps_executed,
                                messages_emitted,
                            );
                        }
                        AgentStepStatus::Blocked => {
                            session_state = transition_session(
                                &mut transitions,
                                session_state,
                                SessionLifecycle::Blocked,
                            );
                            workflow_state = transition_workflow(
                                &mut transitions,
                                workflow_state,
                                WorkflowLifecycle::Blocked,
                            );
                            return finish(
                                session_state,
                                workflow_state,
                                CoordinationTerminalState::Failed,
                                result.error_kind.or(Some("agent_step_blocked".into())),
                                transitions,
                                step_records,
                                steps_executed,
                                messages_emitted,
                            );
                        }
                    }
                }
                Err(e) => {
                    mark_agent_ready(&mut transitions, &mut agent_states, &agent_key);
                    match e {
                        CoordinatorError::Cancelled => {
                            session_state = transition_session(
                                &mut transitions,
                                session_state,
                                SessionLifecycle::Cancelled,
                            );
                            workflow_state = transition_workflow(
                                &mut transitions,
                                workflow_state,
                                WorkflowLifecycle::Cancelled,
                            );
                            checkpoint_or_fail!(
                                CoordinationCheckpointKind::Terminal,
                                session_state,
                                workflow_state,
                                &agent_states,
                                &delivery,
                                Some(CoordinationTerminalState::Cancelled),
                                Some("cancelled")
                            );
                            return finish(
                                session_state,
                                workflow_state,
                                CoordinationTerminalState::Cancelled,
                                Some("coordination cancelled".into()),
                                transitions,
                                step_records,
                                steps_executed,
                                messages_emitted,
                            );
                        }
                        CoordinatorError::Timeout(ms) => {
                            session_state = transition_session(
                                &mut transitions,
                                session_state,
                                SessionLifecycle::Failed,
                            );
                            workflow_state = transition_workflow(
                                &mut transitions,
                                workflow_state,
                                WorkflowLifecycle::Failed,
                            );
                            checkpoint_or_fail!(
                                CoordinationCheckpointKind::Terminal,
                                session_state,
                                workflow_state,
                                &agent_states,
                                &delivery,
                                Some(CoordinationTerminalState::TimedOut),
                                Some("timeout")
                            );
                            return finish(
                                session_state,
                                workflow_state,
                                CoordinationTerminalState::TimedOut,
                                Some(format!("coordination timed out after {ms} ms")),
                                transitions,
                                step_records,
                                steps_executed,
                                messages_emitted,
                            );
                        }
                        other => {
                            session_state = transition_session(
                                &mut transitions,
                                session_state,
                                SessionLifecycle::Failed,
                            );
                            workflow_state = transition_workflow(
                                &mut transitions,
                                workflow_state,
                                WorkflowLifecycle::Failed,
                            );
                            checkpoint_or_fail!(
                                CoordinationCheckpointKind::Terminal,
                                session_state,
                                workflow_state,
                                &agent_states,
                                &delivery,
                                Some(CoordinationTerminalState::Failed),
                                Some("agent_error")
                            );
                            return finish(
                                session_state,
                                workflow_state,
                                CoordinationTerminalState::Failed,
                                Some(other.to_string()),
                                transitions,
                                step_records,
                                steps_executed,
                                messages_emitted,
                            );
                        }
                    }
                }
            }
        }

        if !progress_made && !workflow.steps.is_empty() {
            session_state =
                transition_session(&mut transitions, session_state, SessionLifecycle::Failed);
            workflow_state =
                transition_workflow(&mut transitions, workflow_state, WorkflowLifecycle::Failed);
            checkpoint_or_fail!(
                CoordinationCheckpointKind::Terminal,
                session_state,
                workflow_state,
                &agent_states,
                &delivery,
                Some(CoordinationTerminalState::Deadlocked),
                Some("no_progress")
            );
            return finish(
                session_state,
                workflow_state,
                CoordinationTerminalState::Deadlocked,
                Some("no step progress".into()),
                transitions,
                step_records,
                steps_executed,
                messages_emitted,
            );
        }

        session_state =
            transition_session(&mut transitions, session_state, SessionLifecycle::Completed);
        workflow_state = transition_workflow(
            &mut transitions,
            workflow_state,
            WorkflowLifecycle::Completed,
        );
        checkpoint_or_fail!(
            CoordinationCheckpointKind::Terminal,
            session_state,
            workflow_state,
            &agent_states,
            &delivery,
            Some(CoordinationTerminalState::Completed),
            None
        );
        finish(
            session_state,
            workflow_state,
            CoordinationTerminalState::Completed,
            None,
            transitions,
            step_records,
            steps_executed,
            messages_emitted,
        )
    }

    fn validate_config(
        &self,
        session: &SessionSpec,
        workflow: &WorkflowSpec,
        team: &TeamSpec,
    ) -> Result<(), CoordinatorError> {
        if session.mode != CoordinationMode::SequentialHandoff {
            return Err(CoordinatorError::InvalidConfig(
                "FORGE-045 supports only sequential_handoff mode".into(),
            ));
        }
        session
            .validate()
            .map_err(|e| CoordinatorError::InvalidConfig(e.to_string()))?;
        workflow
            .validate()
            .map_err(|e| CoordinatorError::InvalidConfig(e.to_string()))?;
        team.validate()
            .map_err(|e| CoordinatorError::InvalidConfig(e.to_string()))?;
        if session.team_id != team.id {
            return Err(CoordinatorError::InvalidConfig(
                "session.team_id does not match team".into(),
            ));
        }
        if session.workflow_id != workflow.id {
            return Err(CoordinatorError::InvalidConfig(
                "session.workflow_id does not match workflow".into(),
            ));
        }
        if session.budget.max_steps == 0
            || session.budget.max_messages == 0
            || session.budget.timeout_ms == 0
        {
            return Err(CoordinatorError::InvalidConfig(
                "budget values must be >= 1".into(),
            ));
        }
        for step in &workflow.steps {
            self.resolve_agent(team, step)?;
        }
        Ok(())
    }

    fn resolve_agent(
        &self,
        team: &TeamSpec,
        step: &forge_core::WorkflowStep,
    ) -> Result<std::sync::Arc<dyn crate::agent::Agent>, CoordinatorError> {
        if let Some(agent_id) = &step.assignment.agent_id {
            if !team.has_agent(agent_id) {
                return Err(CoordinatorError::InvalidConfig(format!(
                    "step '{}' assigns agent '{}' not in team",
                    step.id, agent_id
                )));
            }
            let agent = self.registry.get(agent_id)?;
            if agent.role() != &step.assignment.role {
                return Err(CoordinatorError::InvalidConfig(format!(
                    "step '{}' role '{}' does not match agent '{}' role '{}'",
                    step.id,
                    step.assignment.role,
                    agent_id,
                    agent.role()
                )));
            }
            return Ok(agent);
        }
        let member = team
            .members
            .iter()
            .find(|m| m.role == step.assignment.role)
            .ok_or_else(|| {
                CoordinatorError::InvalidConfig(format!(
                    "step '{}' role '{}' not found in team",
                    step.id, step.assignment.role
                ))
            })?;
        let agent = self.registry.get(&member.agent_id)?;
        if agent.role() != &step.assignment.role {
            return Err(CoordinatorError::InvalidConfig(format!(
                "team member '{}' role mismatch for step '{}'",
                member.agent_id, step.id
            )));
        }
        Ok(agent)
    }
}

fn plan_order(workflow: &WorkflowSpec) -> Result<Vec<String>, CoordinatorError> {
    let mut remaining: Vec<forge_core::WorkflowStep> = workflow.steps.clone();
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut order: Vec<String> = Vec::new();
    while !remaining.is_empty() {
        let mut progressed = false;
        let mut next_remaining = Vec::new();
        for step in remaining.into_iter() {
            if step.depends_on.iter().all(|d| done.contains(d.as_str())) {
                done.insert(step.id.as_str().to_owned());
                order.push(step.id.as_str().to_owned());
                progressed = true;
            } else {
                next_remaining.push(step);
            }
        }
        remaining = next_remaining;
        if !progressed {
            let stuck: Vec<String> = remaining.iter().map(|s| s.id.as_str().to_owned()).collect();
            return Err(CoordinatorError::Deadlock(format!(
                "workflow has no runnable step (cycle or unmet deps): {}",
                stuck.join(",")
            )));
        }
    }
    Ok(order)
}

fn validate_result(
    result: &AgentStepResult,
    expected_agent: &AgentId,
    expected_step: &str,
) -> Result<(), CoordinatorError> {
    if &result.agent_id != expected_agent {
        return Err(CoordinatorError::InvalidResult(format!(
            "agent result id '{}' does not match assigned '{}'",
            result.agent_id, expected_agent
        )));
    }
    if result.step_id != expected_step {
        return Err(CoordinatorError::InvalidResult(format!(
            "agent result step '{}' does not match expected '{}'",
            result.step_id, expected_step
        )));
    }
    if result.status == AgentStepStatus::Failed
        && result.error_kind.as_deref().unwrap_or("").is_empty()
    {
        return Err(CoordinatorError::InvalidResult(
            "failed agent result missing error_kind".into(),
        ));
    }
    Ok(())
}

fn push_transition(
    transitions: &mut Vec<TransitionRecord>,
    entity: &str,
    from: impl std::fmt::Debug,
    to: impl std::fmt::Debug,
) {
    transitions.push(TransitionRecord {
        entity: entity.to_owned(),
        from: format!("{from:?}"),
        to: format!("{to:?}"),
    });
}
fn transition_session(
    transitions: &mut Vec<TransitionRecord>,
    from: SessionLifecycle,
    to: SessionLifecycle,
) -> SessionLifecycle {
    push_transition(transitions, "session", from, to);
    to
}
fn transition_workflow(
    transitions: &mut Vec<TransitionRecord>,
    from: WorkflowLifecycle,
    to: WorkflowLifecycle,
) -> WorkflowLifecycle {
    push_transition(transitions, "workflow", from, to);
    to
}
fn mark_agent_ready(
    transitions: &mut Vec<TransitionRecord>,
    states: &mut BTreeMap<String, AgentLifecycle>,
    agent_key: &str,
) {
    let prev = states
        .get(agent_key)
        .copied()
        .unwrap_or(AgentLifecycle::Busy);
    let next = AgentLifecycle::Ready;
    if prev.can_transition_to(next) {
        states.insert(agent_key.to_owned(), next);
        push_transition(transitions, &format!("agent:{agent_key}"), prev, next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        Agent, AgentError, AgentFuture, AgentStepInput, AgentStepResult, AgentStepStatus,
    };
    use crate::agent_registry::AgentRegistry;
    use forge_core::{
        AgentCapability, AgentId, AgentRole, AgentSpec, CoordinationBudget, CoordinationMode,
        SessionId, SessionSpec, StepAssignment, TeamId, TeamMember, TeamSpec, WorkflowId,
        WorkflowSpec, WorkflowStep, WorkflowStepId,
    };
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct TestAgent {
        spec: AgentSpec,
        behavior: Behavior,
        calls: Arc<AtomicUsize>,
    }
    #[derive(Debug, Clone)]
    enum Behavior {
        Complete(&'static str),
        Fail(&'static str),
        InvalidStepId,
        SleepMs(u64),
    }

    impl TestAgent {
        fn new(id: &str, role: &str, behavior: Behavior) -> Self {
            Self {
                spec: AgentSpec {
                    id: AgentId::new(id).unwrap(),
                    name: id.into(),
                    role: AgentRole::new(role).unwrap(),
                    capabilities: BTreeSet::from([AgentCapability::new("test").unwrap()]),
                    description: None,
                },
                behavior,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl Agent for TestAgent {
        fn spec(&self) -> &AgentSpec {
            &self.spec
        }
        fn run_step(
            &self,
            input: AgentStepInput,
        ) -> AgentFuture<'_, Result<AgentStepResult, AgentError>> {
            let behavior = self.behavior.clone();
            let agent_id = self.spec.id.clone();
            let calls = self.calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                match behavior {
                    Behavior::Complete(label) => Ok(AgentStepResult {
                        agent_id,
                        step_id: input.step_id,
                        status: AgentStepStatus::Completed,
                        output: Some(serde_json::json!({"label": label})),
                        messages: vec![],
                        context_patch: None,
                        error_kind: None,
                    }),
                    Behavior::Fail(kind) => Err(AgentError::failed(kind)),
                    Behavior::InvalidStepId => Ok(AgentStepResult {
                        agent_id,
                        step_id: "wrong".into(),
                        status: AgentStepStatus::Completed,
                        output: None,
                        messages: vec![],
                        context_patch: None,
                        error_kind: None,
                    }),
                    Behavior::SleepMs(ms) => {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        Ok(AgentStepResult::completed(
                            agent_id,
                            input.step_id,
                            Some(serde_json::json!({"slept": ms})),
                        ))
                    }
                }
            })
        }
    }

    fn team() -> TeamSpec {
        TeamSpec {
            id: TeamId::new("team-1").unwrap(),
            name: "t".into(),
            members: vec![
                TeamMember {
                    agent_id: AgentId::new("planner-1").unwrap(),
                    role: AgentRole::new("planner").unwrap(),
                },
                TeamMember {
                    agent_id: AgentId::new("executor-1").unwrap(),
                    role: AgentRole::new("executor").unwrap(),
                },
            ],
            description: None,
        }
    }
    fn workflow() -> WorkflowSpec {
        WorkflowSpec {
            id: WorkflowId::new("wf-1").unwrap(),
            name: "wf".into(),
            steps: vec![
                WorkflowStep {
                    id: WorkflowStepId::new("plan").unwrap(),
                    name: "plan".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("planner").unwrap(),
                        agent_id: Some(AgentId::new("planner-1").unwrap()),
                    },
                    depends_on: vec![],
                },
                WorkflowStep {
                    id: WorkflowStepId::new("exec").unwrap(),
                    name: "exec".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("executor").unwrap(),
                        agent_id: Some(AgentId::new("executor-1").unwrap()),
                    },
                    depends_on: vec![WorkflowStepId::new("plan").unwrap()],
                },
            ],
            description: None,
        }
    }
    fn session() -> SessionSpec {
        SessionSpec {
            id: SessionId::new("sess-1").unwrap(),
            name: "s".into(),
            team_id: TeamId::new("team-1").unwrap(),
            workflow_id: WorkflowId::new("wf-1").unwrap(),
            mode: CoordinationMode::SequentialHandoff,
            budget: CoordinationBudget {
                max_steps: 10,
                max_messages: 10,
                timeout_ms: 5_000,
            },
            description: None,
        }
    }

    #[tokio::test]
    async fn sequential_handoff_runs_deterministically() {
        let mut reg = AgentRegistry::new();
        reg.register(TestAgent::new(
            "planner-1",
            "planner",
            Behavior::Complete("p"),
        ))
        .unwrap();
        reg.register(TestAgent::new(
            "executor-1",
            "executor",
            Behavior::Complete("e"),
        ))
        .unwrap();
        let coord = SequentialCoordinator::new(&reg);
        let report = coord
            .run(
                &session(),
                &workflow(),
                &team(),
                "goal",
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Completed);
        assert_eq!(report.steps_executed, 2);
        assert_eq!(report.step_records.len(), 2);
        assert_eq!(report.step_records[0].step_id, "plan");
        assert_eq!(report.step_records[1].step_id, "exec");
        assert!(
            report
                .transitions
                .iter()
                .any(|t| t.entity == "session" && t.to == "Completed")
        );
    }

    #[tokio::test]
    async fn max_messages_budget_fails() {
        let mut reg = AgentRegistry::new();
        // agent emits 2 messages on one step but budget allows 1
        #[derive(Debug)]
        struct MsgAgent {
            spec: AgentSpec,
        }
        impl Agent for MsgAgent {
            fn spec(&self) -> &AgentSpec {
                &self.spec
            }
            fn run_step(
                &self,
                input: AgentStepInput,
            ) -> AgentFuture<'_, Result<AgentStepResult, AgentError>> {
                let agent_id = self.spec.id.clone();
                Box::pin(async move {
                    let msg = forge_core::MessageEnvelope {
                        schema_version: forge_core::COORDINATION_SCHEMA_VERSION,
                        session_id: input.session_id.clone(),
                        message_id: forge_core::MessageId::new("m1").unwrap(),
                        sequence_no: 1,
                        sender: agent_id.clone(),
                        recipient: AgentId::new("executor-1").unwrap(),
                        kind: forge_core::MessageKind::AgentToAgent,
                        payload: forge_core::RedactedPayload {
                            text: Some("hi".into()),
                            content_hash: None,
                            content_omitted: false,
                            metadata: std::collections::BTreeMap::new(),
                        },
                    };
                    let msg2 = forge_core::MessageEnvelope {
                        message_id: forge_core::MessageId::new("m2").unwrap(),
                        sequence_no: 2,
                        ..msg.clone()
                    };
                    Ok(AgentStepResult {
                        agent_id,
                        step_id: input.step_id,
                        status: AgentStepStatus::Completed,
                        output: None,
                        messages: vec![msg, msg2],
                        context_patch: None,
                        error_kind: None,
                    })
                })
            }
        }
        reg.register(MsgAgent {
            spec: AgentSpec {
                id: AgentId::new("planner-1").unwrap(),
                name: "p".into(),
                role: AgentRole::new("planner").unwrap(),
                capabilities: BTreeSet::new(),
                description: None,
            },
        })
        .unwrap();
        reg.register(TestAgent::new(
            "executor-1",
            "executor",
            Behavior::Complete("e"),
        ))
        .unwrap();
        let mut s = session();
        s.budget.max_messages = 1;
        let report = SequentialCoordinator::new(&reg)
            .run(&s, &workflow(), &team(), "goal", &CancellationToken::new())
            .await;
        assert_eq!(
            report.terminal_state,
            CoordinationTerminalState::BudgetExceeded
        );
    }

    #[tokio::test]
    async fn budget_exhaustion_max_steps_fails() {
        let mut reg = AgentRegistry::new();
        reg.register(TestAgent::new(
            "planner-1",
            "planner",
            Behavior::Complete("p"),
        ))
        .unwrap();
        reg.register(TestAgent::new(
            "executor-1",
            "executor",
            Behavior::Complete("e"),
        ))
        .unwrap();
        let mut s = session();
        s.budget.max_steps = 1;
        let report = SequentialCoordinator::new(&reg)
            .run(&s, &workflow(), &team(), "goal", &CancellationToken::new())
            .await;
        assert_eq!(
            report.terminal_state,
            CoordinationTerminalState::BudgetExceeded
        );
        assert_eq!(report.steps_executed, 1);
    }

    #[tokio::test]
    async fn timeout_cancellation_and_agent_error_fail() {
        let mut reg = AgentRegistry::new();
        reg.register(TestAgent::new(
            "planner-1",
            "planner",
            Behavior::SleepMs(50),
        ))
        .unwrap();
        reg.register(TestAgent::new(
            "executor-1",
            "executor",
            Behavior::Complete("e"),
        ))
        .unwrap();
        let mut s = session();
        s.budget.timeout_ms = 1;
        let report = SequentialCoordinator::new(&reg)
            .run(&s, &workflow(), &team(), "goal", &CancellationToken::new())
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::TimedOut);

        let token = CancellationToken::new();
        token.cancel();
        let mut s2 = session();
        s2.budget.timeout_ms = 5_000;
        let report = SequentialCoordinator::new(&reg)
            .run(&s2, &workflow(), &team(), "goal", &token)
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Cancelled);

        let mut reg2 = AgentRegistry::new();
        reg2.register(TestAgent::new(
            "planner-1",
            "planner",
            Behavior::Fail("boom"),
        ))
        .unwrap();
        reg2.register(TestAgent::new(
            "executor-1",
            "executor",
            Behavior::Complete("e"),
        ))
        .unwrap();
        let report = SequentialCoordinator::new(&reg2)
            .run(
                &session(),
                &workflow(),
                &team(),
                "goal",
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Failed);
        assert!(report.error.as_deref().unwrap_or("").contains("boom"));
    }

    #[tokio::test]
    async fn invalid_step_result_and_deadlock_fail() {
        let mut reg = AgentRegistry::new();
        reg.register(TestAgent::new(
            "planner-1",
            "planner",
            Behavior::InvalidStepId,
        ))
        .unwrap();
        reg.register(TestAgent::new(
            "executor-1",
            "executor",
            Behavior::Complete("e"),
        ))
        .unwrap();
        let report = SequentialCoordinator::new(&reg)
            .run(
                &session(),
                &workflow(),
                &team(),
                "goal",
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Failed);
        assert!(
            report
                .error
                .as_deref()
                .unwrap_or("")
                .contains("does not match")
        );

        let wf = WorkflowSpec {
            id: WorkflowId::new("wf-1").unwrap(),
            name: "wf".into(),
            steps: vec![
                WorkflowStep {
                    id: WorkflowStepId::new("a").unwrap(),
                    name: "a".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("planner").unwrap(),
                        agent_id: Some(AgentId::new("planner-1").unwrap()),
                    },
                    depends_on: vec![WorkflowStepId::new("b").unwrap()],
                },
                WorkflowStep {
                    id: WorkflowStepId::new("b").unwrap(),
                    name: "b".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("executor").unwrap(),
                        agent_id: Some(AgentId::new("executor-1").unwrap()),
                    },
                    depends_on: vec![WorkflowStepId::new("a").unwrap()],
                },
            ],
            description: None,
        };
        let report = SequentialCoordinator::new(&reg)
            .run(&session(), &wf, &team(), "goal", &CancellationToken::new())
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Deadlocked);
    }

    #[derive(Debug)]
    struct FailingCheckpointStore {
        inner: crate::coordination_store::FsCoordinationStateStore,
        fail_on: crate::coordination_store::CoordinationCheckpointKind,
        fail_after: std::sync::Mutex<usize>,
        seen: std::sync::Mutex<usize>,
    }

    impl crate::coordination_state::CoordinationStateStore for FailingCheckpointStore {
        fn save_state(
            &self,
            expected_revision: Option<u64>,
            state: &crate::coordination_state::CoordinationState,
        ) -> Result<(), crate::coordination_state::CoordinationStateStoreError> {
            self.inner.save_state(expected_revision, state)
        }
        fn load_state(
            &self,
            coordination_id: uuid::Uuid,
        ) -> Result<
            crate::coordination_state::CoordinationState,
            crate::coordination_state::CoordinationStateStoreError,
        > {
            self.inner.load_state(coordination_id)
        }
        fn list_states(
            &self,
        ) -> Result<
            Vec<crate::coordination_state::CoordinationState>,
            crate::coordination_state::CoordinationStateStoreError,
        > {
            self.inner.list_states()
        }
    }

    impl crate::coordination_store::CoordinationCheckpointStore for FailingCheckpointStore {
        fn save_checkpoint(
            &self,
            checkpoint: &crate::coordination_store::CoordinationCheckpointRecord,
        ) -> Result<(), crate::coordination_state::CoordinationStateStoreError> {
            if checkpoint.kind == self.fail_on {
                return Err(
                    crate::coordination_state::CoordinationStateStoreError::InvalidLayout(
                        "injected checkpoint failure".into(),
                    ),
                );
            }
            self.inner.save_checkpoint(checkpoint)
        }
        fn load_checkpoint(
            &self,
            coordination_id: uuid::Uuid,
            checkpoint_id: uuid::Uuid,
        ) -> Result<
            crate::coordination_store::CoordinationCheckpointRecord,
            crate::coordination_state::CoordinationStateStoreError,
        > {
            self.inner.load_checkpoint(coordination_id, checkpoint_id)
        }
        fn list_checkpoints(
            &self,
            coordination_id: uuid::Uuid,
        ) -> Result<
            Vec<crate::coordination_store::CoordinationCheckpointRecord>,
            crate::coordination_state::CoordinationStateStoreError,
        > {
            self.inner.list_checkpoints(coordination_id)
        }
        fn save_checkpoint_and_state(
            &self,
            checkpoint: &crate::coordination_store::CoordinationCheckpointRecord,
            expected_state_revision: Option<u64>,
        ) -> Result<(), crate::coordination_state::CoordinationStateStoreError> {
            if checkpoint.kind == self.fail_on {
                let mut seen = self.seen.lock().unwrap();
                *seen += 1;
                let after = *self.fail_after.lock().unwrap();
                if *seen > after {
                    return Err(
                        crate::coordination_state::CoordinationStateStoreError::InvalidLayout(
                            "injected checkpoint failure".into(),
                        ),
                    );
                }
            }
            self.inner
                .save_checkpoint_and_state(checkpoint, expected_state_revision)
        }
    }

    #[tokio::test]
    async fn checkpointing_is_opt_in_and_persists_boundaries() {
        let workflow = WorkflowSpec {
            id: WorkflowId::new("wf-1").unwrap(),
            name: "w".into(),
            steps: vec![
                WorkflowStep {
                    id: WorkflowStepId::new("s1").unwrap(),
                    name: "s1".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("planner").unwrap(),
                        agent_id: Some(AgentId::new("agent-a").unwrap()),
                    },
                    depends_on: vec![],
                },
                WorkflowStep {
                    id: WorkflowStepId::new("s2").unwrap(),
                    name: "s2".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("executor").unwrap(),
                        agent_id: Some(AgentId::new("agent-b").unwrap()),
                    },
                    depends_on: vec![WorkflowStepId::new("s1").unwrap()],
                },
            ],
            description: None,
        };
        let team = TeamSpec {
            id: TeamId::new("team-1").unwrap(),
            name: "t".into(),
            members: vec![
                TeamMember {
                    agent_id: AgentId::new("agent-a").unwrap(),
                    role: AgentRole::new("planner").unwrap(),
                },
                TeamMember {
                    agent_id: AgentId::new("agent-b").unwrap(),
                    role: AgentRole::new("executor").unwrap(),
                },
            ],
            description: None,
        };
        let session = SessionSpec {
            id: SessionId::new("sess-cp").unwrap(),
            team_id: TeamId::new("team-1").unwrap(),
            workflow_id: WorkflowId::new("wf-1").unwrap(),
            mode: CoordinationMode::SequentialHandoff,
            budget: CoordinationBudget {
                max_steps: 10,
                max_messages: 10,
                timeout_ms: 5_000,
            },
            name: "s".into(),
            description: None,
        };
        let mut reg = AgentRegistry::new();
        reg.register_arc(Arc::new(TestAgent::new(
            "agent-a",
            "planner",
            Behavior::Complete("a"),
        )))
        .unwrap();
        reg.register_arc(Arc::new(TestAgent::new(
            "agent-b",
            "executor",
            Behavior::Complete("b"),
        )))
        .unwrap();
        let coord = SequentialCoordinator::new(&reg);
        let report = coord
            .run(
                &session,
                &workflow,
                &team,
                "goal",
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Completed);

        let dir = tempfile::tempdir().unwrap();
        let store = crate::coordination_store::FsCoordinationStateStore::new(dir.path());
        let coord = SequentialCoordinator::new(&reg).with_checkpoint_store(&store);
        let report = coord
            .run(
                &session,
                &workflow,
                &team,
                "goal",
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Completed);
        let states = (&store as &dyn crate::coordination_state::CoordinationStateStore)
            .list_states()
            .unwrap();
        assert_eq!(states.len(), 1);
        let cps = (&store as &dyn crate::coordination_store::CoordinationCheckpointStore)
            .list_checkpoints(states[0].coordination_id)
            .unwrap();
        assert!(
            cps.iter()
                .any(|c| c.kind
                    == crate::coordination_store::CoordinationCheckpointKind::SessionStart)
        );
        assert!(cps.iter().any(
            |c| c.kind == crate::coordination_store::CoordinationCheckpointKind::StepAssignment
        ));
        assert!(
            cps.iter()
                .any(|c| c.kind == crate::coordination_store::CoordinationCheckpointKind::Terminal)
        );
        let terminal = cps
            .iter()
            .find(|c| c.kind == crate::coordination_store::CoordinationCheckpointKind::Terminal)
            .unwrap();
        assert_eq!(
            terminal.state.session_lifecycle,
            forge_core::SessionLifecycle::Completed
        );
    }

    #[tokio::test]
    async fn checkpoint_write_failure_at_session_start_returns_typed_error() {
        let (workflow, team, session) = {
            let workflow = WorkflowSpec {
                id: WorkflowId::new("wf-1").unwrap(),
                name: "w".into(),
                steps: vec![WorkflowStep {
                    id: WorkflowStepId::new("s1").unwrap(),
                    name: "s1".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("planner").unwrap(),
                        agent_id: Some(AgentId::new("agent-a").unwrap()),
                    },
                    depends_on: vec![],
                }],
                description: None,
            };
            let team = TeamSpec {
                id: TeamId::new("team-1").unwrap(),
                name: "t".into(),
                members: vec![TeamMember {
                    agent_id: AgentId::new("agent-a").unwrap(),
                    role: AgentRole::new("planner").unwrap(),
                }],
                description: None,
            };
            let session = SessionSpec {
                id: SessionId::new("sess-cp-start").unwrap(),
                name: "s".into(),
                team_id: TeamId::new("team-1").unwrap(),
                workflow_id: WorkflowId::new("wf-1").unwrap(),
                mode: CoordinationMode::SequentialHandoff,
                budget: CoordinationBudget {
                    max_steps: 10,
                    max_messages: 10,
                    timeout_ms: 5_000,
                },
                description: None,
            };
            (workflow, team, session)
        };
        let mut reg = AgentRegistry::new();
        reg.register_arc(Arc::new(TestAgent::new(
            "agent-a",
            "planner",
            Behavior::Complete("a"),
        )))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = FailingCheckpointStore {
            inner: crate::coordination_store::FsCoordinationStateStore::new(dir.path()),
            fail_on: crate::coordination_store::CoordinationCheckpointKind::SessionStart,
            fail_after: std::sync::Mutex::new(0),
            seen: std::sync::Mutex::new(0),
        };
        let coord = SequentialCoordinator::new(&reg).with_checkpoint_store(&store);
        let report = coord
            .run(
                &session,
                &workflow,
                &team,
                "goal",
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Failed);
        assert!(
            report
                .error
                .as_deref()
                .unwrap_or("")
                .contains("checkpoint store error")
        );
        assert_eq!(report.steps_executed, 0); // no dispatch happened
    }

    #[tokio::test]
    async fn checkpoint_write_failure_returns_typed_error_and_no_side_effect_redispatch() {
        let workflow = WorkflowSpec {
            id: WorkflowId::new("wf-1").unwrap(),
            name: "w".into(),
            steps: vec![
                WorkflowStep {
                    id: WorkflowStepId::new("s1").unwrap(),
                    name: "s1".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("planner").unwrap(),
                        agent_id: Some(AgentId::new("agent-a").unwrap()),
                    },
                    depends_on: vec![],
                },
                WorkflowStep {
                    id: WorkflowStepId::new("s2").unwrap(),
                    name: "s2".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("executor").unwrap(),
                        agent_id: Some(AgentId::new("agent-b").unwrap()),
                    },
                    depends_on: vec![WorkflowStepId::new("s1").unwrap()],
                },
            ],
            description: None,
        };
        let team = TeamSpec {
            id: TeamId::new("team-1").unwrap(),
            name: "t".into(),
            members: vec![
                TeamMember {
                    agent_id: AgentId::new("agent-a").unwrap(),
                    role: AgentRole::new("planner").unwrap(),
                },
                TeamMember {
                    agent_id: AgentId::new("agent-b").unwrap(),
                    role: AgentRole::new("executor").unwrap(),
                },
            ],
            description: None,
        };
        let session = SessionSpec {
            id: SessionId::new("sess-cp").unwrap(),
            team_id: TeamId::new("team-1").unwrap(),
            workflow_id: WorkflowId::new("wf-1").unwrap(),
            mode: CoordinationMode::SequentialHandoff,
            budget: CoordinationBudget {
                max_steps: 10,
                max_messages: 10,
                timeout_ms: 5_000,
            },
            name: "s".into(),
            description: None,
        };
        let mut reg = AgentRegistry::new();
        reg.register_arc(Arc::new(TestAgent::new(
            "agent-a",
            "planner",
            Behavior::Complete("a"),
        )))
        .unwrap();
        reg.register_arc(Arc::new(TestAgent::new(
            "agent-b",
            "executor",
            Behavior::Complete("b"),
        )))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = FailingCheckpointStore {
            inner: crate::coordination_store::FsCoordinationStateStore::new(dir.path()),
            fail_on: crate::coordination_store::CoordinationCheckpointKind::StepAssignment,
            fail_after: std::sync::Mutex::new(1), // fail on 2nd assignment (before step 2 dispatch)
            seen: std::sync::Mutex::new(0),
        };
        let coord = SequentialCoordinator::new(&reg).with_checkpoint_store(&store);
        let report = coord
            .run(
                &session,
                &workflow,
                &team,
                "goal",
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(report.terminal_state, CoordinationTerminalState::Failed);
        assert!(
            report
                .error
                .as_deref()
                .unwrap_or("")
                .contains("checkpoint store error")
        );
        // first agent completed once before failing on next assignment checkpoint; no redispatch
        assert_eq!(report.steps_executed, 1);
    }
}
