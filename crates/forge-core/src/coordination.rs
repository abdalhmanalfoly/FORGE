use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::AgentSpec;
use crate::team::{TeamId, TeamSpec};
use crate::validation::{
    ValidationError, ValidationErrors, validate_identifier, validate_non_empty,
};
use crate::workflow::{WorkflowId, WorkflowSpec};

fn de_validated_id<'de, D, T>(
    deserializer: D,
    make: fn(String) -> Result<T, ValidationError>,
) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    make(s).map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SessionId(String);
impl SessionId {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("session_id", &value, "session id")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}

/// Approved V1.5 coordination modes (model/config only; no scheduler behavior).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationMode {
    SequentialHandoff,
    RoundRobin,
}

impl CoordinationMode {
    pub fn validate_config(&self, budget: &CoordinationBudget) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        match self {
            CoordinationMode::SequentialHandoff => {
                let _ = budget;
            }
            CoordinationMode::RoundRobin => {
                if budget.max_steps < 1 {
                    errors.push(ValidationError::out_of_range(
                        "budget.max_steps",
                        "round_robin requires max_steps >= 1",
                    ));
                }
                if budget.max_messages < 1 {
                    errors.push(ValidationError::out_of_range(
                        "budget.max_messages",
                        "round_robin requires max_messages >= 1",
                    ));
                }
            }
        }
        errors.into_result()
    }
}

/// Deterministic coordination budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationBudget {
    pub max_steps: u32,
    pub max_messages: u32,
    pub timeout_ms: u64,
}

impl<'de> Deserialize<'de> for CoordinationBudget {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            max_steps: u32,
            max_messages: u32,
            timeout_ms: u64,
        }
        let raw = Raw::deserialize(deserializer)?;
        let budget = Self {
            max_steps: raw.max_steps,
            max_messages: raw.max_messages,
            timeout_ms: raw.timeout_ms,
        };
        budget.validate().map_err(serde::de::Error::custom)?;
        Ok(budget)
    }
}

impl CoordinationBudget {
    pub const MAX_STEPS_LIMIT: u32 = 10_000;
    pub const MAX_MESSAGES_LIMIT: u32 = 100_000;
    pub const MAX_TIMEOUT_MS_LIMIT: u64 = 86_400_000; // 24h

    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.max_steps == 0 {
            errors.push(ValidationError::out_of_range(
                "budget.max_steps",
                "max_steps must be >= 1",
            ));
        }
        if self.max_steps > Self::MAX_STEPS_LIMIT {
            errors.push(ValidationError::out_of_range(
                "budget.max_steps",
                format!("max_steps must be <= {}", Self::MAX_STEPS_LIMIT),
            ));
        }
        if self.max_messages == 0 {
            errors.push(ValidationError::out_of_range(
                "budget.max_messages",
                "max_messages must be >= 1",
            ));
        }
        if self.max_messages > Self::MAX_MESSAGES_LIMIT {
            errors.push(ValidationError::out_of_range(
                "budget.max_messages",
                format!("max_messages must be <= {}", Self::MAX_MESSAGES_LIMIT),
            ));
        }
        if self.timeout_ms == 0 {
            errors.push(ValidationError::out_of_range(
                "budget.timeout_ms",
                "timeout_ms must be >= 1",
            ));
        }
        if self.timeout_ms > Self::MAX_TIMEOUT_MS_LIMIT {
            errors.push(ValidationError::out_of_range(
                "budget.timeout_ms",
                format!("timeout_ms must be <= {}", Self::MAX_TIMEOUT_MS_LIMIT),
            ));
        }
        errors.into_result()
    }
    pub fn validated(self) -> Result<Self, ValidationErrors> {
        self.validate()?;
        Ok(self)
    }
}

impl Default for CoordinationBudget {
    fn default() -> Self {
        Self {
            max_steps: 100,
            max_messages: 1_000,
            timeout_ms: 300_000,
        }
    }
}

/// Session configuration/specification. No runtime session manager/persistence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSpec {
    pub id: SessionId,
    pub name: String,
    pub team_id: TeamId,
    pub workflow_id: WorkflowId,
    pub mode: CoordinationMode,
    #[serde(default)]
    pub budget: CoordinationBudget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl SessionSpec {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier("session.id", self.id.as_str(), "session id") {
            errors.push(e);
        }
        if let Err(e) = validate_non_empty("session.name", &self.name, "session name") {
            errors.push(e);
        }
        if self.name.chars().count() > 128 {
            errors.push(ValidationError::invalid_value(
                "session.name",
                "session name must be at most 128 characters",
            ));
        }
        if let Err(e) = validate_identifier("session.team_id", self.team_id.as_str(), "team id") {
            errors.push(e);
        }
        if let Err(e) = validate_identifier(
            "session.workflow_id",
            self.workflow_id.as_str(),
            "workflow id",
        ) {
            errors.push(e);
        }
        if let Err(e) = self.budget.validate() {
            errors.extend(e);
        }
        if let Err(e) = self.mode.validate_config(&self.budget) {
            errors.extend(e);
        }
        if let Some(desc) = &self.description {
            if desc.chars().count() > 512 {
                errors.push(ValidationError::out_of_range(
                    "session.description",
                    "session description must be at most 512 characters",
                ));
            }
        }
        errors.into_result()
    }

    pub fn validated(self) -> Result<Self, ValidationErrors> {
        self.validate()?;
        Ok(self)
    }

    /// Cross-model reference validation (deterministic, no runtime I/O).
    pub fn validate_references(
        &self,
        team: &TeamSpec,
        workflow: &WorkflowSpec,
        agents: &[AgentSpec],
    ) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.team_id != team.id {
            errors.push(ValidationError::conflict(
                "session.team_id",
                format!(
                    "session references team '{}' but provided team is '{}'",
                    self.team_id, team.id
                ),
            ));
        }
        if self.workflow_id != workflow.id {
            errors.push(ValidationError::conflict(
                "session.workflow_id",
                format!(
                    "session references workflow '{}' but provided workflow is '{}'",
                    self.workflow_id, workflow.id
                ),
            ));
        }
        // duplicate agent specs
        let mut seen_agents = BTreeSet::new();
        for agent in agents {
            if let Err(e) = agent.validate() {
                errors.extend(e);
            }
            if !seen_agents.insert(agent.id.as_str().to_owned()) {
                errors.push(ValidationError::duplicate(
                    "agents.id",
                    format!("duplicate agent spec id '{}'", agent.id),
                ));
            }
        }
        if let Err(e) = team.validate() {
            errors.extend(e);
        }
        if let Err(e) = workflow.validate() {
            errors.extend(e);
        }

        // team members must exist in provided agent specs and role must match agent role
        for member in &team.members {
            match agents.iter().find(|a| a.id == member.agent_id) {
                Some(agent) => {
                    if agent.role != member.role {
                        errors.push(ValidationError::conflict(
                            "team.member.role",
                            format!(
                                "team member '{}' declares role '{}' but agent spec role is '{}'",
                                member.agent_id, member.role, agent.role
                            ),
                        ));
                    }
                }
                None => errors.push(ValidationError::not_found(
                    "team.member.agent_id",
                    format!(
                        "team member agent '{}' not found in provided agent specs",
                        member.agent_id
                    ),
                )),
            }
        }

        // workflow step assignments must reference known team roles/agents
        for step in &workflow.steps {
            if !team.has_role(&step.assignment.role) {
                errors.push(ValidationError::not_found(
                    "workflow.step.assignment.role",
                    format!(
                        "workflow step '{}' requires role '{}' which is not present in team '{}'",
                        step.id, step.assignment.role, team.id
                    ),
                ));
            }
            if let Some(agent_id) = &step.assignment.agent_id {
                if !team.has_agent(agent_id) {
                    errors.push(ValidationError::not_found("workflow.step.assignment.agent_id", format!("workflow step '{}' assigns agent '{}' which is not a member of team '{}'", step.id, agent_id, team.id)));
                }
                match agents.iter().find(|a| &a.id == agent_id) {
                    Some(agent) => {
                        if agent.role != step.assignment.role {
                            errors.push(ValidationError::conflict("workflow.step.assignment", format!("workflow step '{}' assigns agent '{}' with role '{}' but agent role is '{}'", step.id, agent_id, step.assignment.role, agent.role)));
                        }
                    }
                    None => errors.push(ValidationError::not_found(
                        "workflow.step.assignment.agent_id",
                        format!(
                            "workflow step '{}' assigns unknown agent '{}'",
                            step.id, agent_id
                        ),
                    )),
                }
            }
        }
        errors.into_result()
    }
}

impl<'de> Deserialize<'de> for SessionSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: SessionId,
            name: String,
            team_id: TeamId,
            workflow_id: WorkflowId,
            mode: CoordinationMode,
            #[serde(default)]
            budget: CoordinationBudget,
            #[serde(default)]
            description: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let spec = Self {
            id: raw.id,
            name: raw.name,
            team_id: raw.team_id,
            workflow_id: raw.workflow_id,
            mode: raw.mode,
            budget: raw.budget,
            description: raw.description,
        };
        spec.validate().map_err(serde::de::Error::custom)?;
        Ok(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentCapability, AgentId, AgentRole, AgentSpec};
    use crate::team::{TeamMember, TeamSpec};
    use crate::workflow::{StepAssignment, WorkflowSpec, WorkflowStep, WorkflowStepId};

    fn agent(id: &str, role: &str) -> AgentSpec {
        AgentSpec {
            id: AgentId::new(id).unwrap(),
            name: id.to_owned(),
            role: AgentRole::new(role).unwrap(),
            capabilities: std::collections::BTreeSet::from([
                AgentCapability::new("read_file").unwrap()
            ]),
            description: None,
        }
    }

    fn team() -> TeamSpec {
        TeamSpec {
            id: TeamId::new("team-1").unwrap(),
            name: "Team".into(),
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
            name: "WF".into(),
            steps: vec![
                WorkflowStep {
                    id: WorkflowStepId::new("plan").unwrap(),
                    name: "Plan".into(),
                    assignment: StepAssignment {
                        role: AgentRole::new("planner").unwrap(),
                        agent_id: Some(AgentId::new("planner-1").unwrap()),
                    },
                    depends_on: vec![],
                },
                WorkflowStep {
                    id: WorkflowStepId::new("exec").unwrap(),
                    name: "Exec".into(),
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
            name: "Session".into(),
            team_id: TeamId::new("team-1").unwrap(),
            workflow_id: WorkflowId::new("wf-1").unwrap(),
            mode: CoordinationMode::SequentialHandoff,
            budget: CoordinationBudget::default(),
            description: None,
        }
    }

    #[test]
    fn budget_defaults_validate_and_reject_zero() {
        let b = CoordinationBudget::default();
        b.validate().unwrap();
        let bad = CoordinationBudget {
            max_steps: 0,
            max_messages: 1,
            timeout_ms: 1,
        };
        let err = bad.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "budget.max_steps"));
    }

    #[test]
    fn budget_rejects_overflow_limits() {
        let bad = CoordinationBudget {
            max_steps: CoordinationBudget::MAX_STEPS_LIMIT + 1,
            max_messages: 1,
            timeout_ms: 1,
        };
        assert!(bad.validate().is_err());
        let bad = CoordinationBudget {
            max_steps: 1,
            max_messages: CoordinationBudget::MAX_MESSAGES_LIMIT + 1,
            timeout_ms: 1,
        };
        assert!(bad.validate().is_err());
        let bad = CoordinationBudget {
            max_steps: 1,
            max_messages: 1,
            timeout_ms: CoordinationBudget::MAX_TIMEOUT_MS_LIMIT + 1,
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn budget_boundary_values_are_accepted() {
        let ok = CoordinationBudget {
            max_steps: 1,
            max_messages: 1,
            timeout_ms: 1,
        };
        ok.validate().unwrap();
        let ok = CoordinationBudget {
            max_steps: CoordinationBudget::MAX_STEPS_LIMIT,
            max_messages: CoordinationBudget::MAX_MESSAGES_LIMIT,
            timeout_ms: CoordinationBudget::MAX_TIMEOUT_MS_LIMIT,
        };
        ok.validate().unwrap();
    }

    #[test]
    fn mode_serde_and_config_validation() {
        let seq: CoordinationMode = serde_json::from_str("\"sequential_handoff\"").unwrap();
        let rr: CoordinationMode = serde_json::from_str("\"round_robin\"").unwrap();
        assert_eq!(seq, CoordinationMode::SequentialHandoff);
        assert_eq!(rr, CoordinationMode::RoundRobin);
        rr.validate_config(&CoordinationBudget::default()).unwrap();
        assert!(serde_json::from_str::<CoordinationMode>("\"invalid\"").is_err());
    }

    #[test]
    fn session_spec_roundtrip_and_reference_validation() {
        let s = session();
        s.validate().unwrap();
        let agents = vec![
            agent("planner-1", "planner"),
            agent("executor-1", "executor"),
        ];
        s.validate_references(&team(), &workflow(), &agents)
            .unwrap();
        let json = serde_json::to_string(&s).unwrap();
        let back: SessionSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn session_rejects_unknown_agent_role_and_bad_refs() {
        let s = session();
        let bad_team = TeamSpec {
            id: TeamId::new("other").unwrap(),
            name: "T".into(),
            members: team().members,
            description: None,
        };
        let err = s
            .validate_references(
                &bad_team,
                &workflow(),
                &[
                    agent("planner-1", "planner"),
                    agent("executor-1", "executor"),
                ],
            )
            .unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "session.team_id"));

        let mut bad_agents = vec![
            agent("planner-1", "planner"),
            agent("executor-1", "executor"),
        ];
        bad_agents[1].role = AgentRole::new("reviewer").unwrap();
        let err = session()
            .validate_references(&team(), &workflow(), &bad_agents)
            .unwrap_err();
        assert!(err.0.iter().any(|e| e.message.contains("declares role")));

        let mut bad_wf = workflow();
        bad_wf.steps[0].assignment.role = AgentRole::new("unknown").unwrap();
        let err = session()
            .validate_references(
                &team(),
                &bad_wf,
                &[
                    agent("planner-1", "planner"),
                    agent("executor-1", "executor"),
                ],
            )
            .unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.field == "workflow.step.assignment.role")
        );
    }

    #[test]
    fn session_deserialize_rejects_invalid_budget_and_unknown_field() {
        let bad = r#"{"id":"s1","name":"S","team_id":"t1","workflow_id":"wf1","mode":"sequential_handoff","budget":{"max_steps":0,"max_messages":1,"timeout_ms":1}}"#;
        assert!(serde_json::from_str::<SessionSpec>(bad).is_err());
        let bad2 = r#"{"id":"s1","name":"S","team_id":"t1","workflow_id":"wf1","mode":"sequential_handoff","budget":{"max_steps":1,"max_messages":1,"timeout_ms":1},"extra":true}"#;
        assert!(serde_json::from_str::<SessionSpec>(bad2).is_err());
    }
}
