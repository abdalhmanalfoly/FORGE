//! Agent registry for V1.5 coordination (in-memory, deterministic).

use std::collections::BTreeMap;
use std::sync::Arc;

use forge_core::{AgentId, AgentRole, AgentSpec};
use thiserror::Error;

use crate::agent::Agent;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AgentRegistryError {
    #[error("duplicate agent id '{0}'")]
    DuplicateAgent(String),
    #[error("unknown agent id '{0}'")]
    UnknownAgent(String),
    #[error("unknown agent role '{0}'")]
    UnknownRole(String),
    #[error("invalid agent spec: {0}")]
    InvalidSpec(String),
}

#[derive(Default)]
pub struct AgentRegistry {
    agents: BTreeMap<String, Arc<dyn Agent>>,
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_arc(&mut self, agent: Arc<dyn Agent>) -> Result<(), AgentRegistryError> {
        let spec = agent.spec().clone();
        spec.validate()
            .map_err(|e| AgentRegistryError::InvalidSpec(e.to_string()))?;
        let id = spec.id.as_str().to_owned();
        if self.agents.contains_key(&id) {
            return Err(AgentRegistryError::DuplicateAgent(id));
        }
        // keep internal consistency
        if agent.id() != &spec.id {
            return Err(AgentRegistryError::InvalidSpec(
                "agent id() does not match spec().id".into(),
            ));
        }
        self.agents.insert(id, agent);
        Ok(())
    }

    pub fn register<A: Agent + 'static>(&mut self, agent: A) -> Result<(), AgentRegistryError> {
        self.register_arc(Arc::new(agent))
    }

    pub fn get(&self, id: &AgentId) -> Result<Arc<dyn Agent>, AgentRegistryError> {
        self.agents
            .get(id.as_str())
            .cloned()
            .ok_or_else(|| AgentRegistryError::UnknownAgent(id.as_str().to_owned()))
    }

    pub fn get_by_role(&self, role: &AgentRole) -> Result<Arc<dyn Agent>, AgentRegistryError> {
        self.agents
            .values()
            .find(|a| a.role() == role)
            .cloned()
            .ok_or_else(|| AgentRegistryError::UnknownRole(role.as_str().to_owned()))
    }

    pub fn list(&self) -> Vec<AgentSpec> {
        self.agents.values().map(|a| a.spec().clone()).collect()
    }

    pub fn len(&self) -> usize {
        self.agents.len()
    }
    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }
}

impl std::fmt::Debug for AgentRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.agents.keys()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentError, AgentFuture, AgentStepInput, AgentStepResult, AgentStepStatus};
    use forge_core::{AgentCapability, AgentId, AgentRole, AgentSpec};
    use std::collections::BTreeSet;

    #[derive(Debug, Clone)]
    struct FixtureAgent {
        spec: AgentSpec,
        fail: bool,
    }

    impl FixtureAgent {
        fn new(id: &str, role: &str, fail: bool) -> Self {
            Self {
                spec: AgentSpec {
                    id: AgentId::new(id).unwrap(),
                    name: id.to_owned(),
                    role: AgentRole::new(role).unwrap(),
                    capabilities: BTreeSet::from([AgentCapability::new("deterministic").unwrap()]),
                    description: None,
                },
                fail,
            }
        }
    }

    impl Agent for FixtureAgent {
        fn spec(&self) -> &AgentSpec {
            &self.spec
        }
        fn run_step(
            &self,
            input: AgentStepInput,
        ) -> AgentFuture<'_, Result<AgentStepResult, AgentError>> {
            let fail = self.fail;
            let agent_id = self.spec.id.clone();
            Box::pin(async move {
                if fail {
                    return Err(AgentError::failed("fixture_failure"));
                }
                Ok(AgentStepResult {
                    agent_id,
                    step_id: input.step_id,
                    status: AgentStepStatus::Completed,
                    output: Some(serde_json::json!({"ok": true, "goal": input.goal})),
                    messages: Vec::new(),
                    context_patch: None,
                    error_kind: None,
                })
            })
        }
    }

    fn input() -> AgentStepInput {
        AgentStepInput {
            session_id: forge_core::SessionId::new("s1").unwrap(),
            step_id: "step-1".into(),
            goal: "g".into(),
            input: None,
            context_entries: vec![],
            inbox: vec![],
        }
    }

    #[tokio::test]
    async fn fixture_agent_is_deterministic() {
        let a = FixtureAgent::new("planner-1", "planner", false);
        let r1 = a.run_step(input()).await.unwrap();
        let r2 = a.run_step(input()).await.unwrap();
        assert_eq!(r1, r2);
        assert_eq!(r1.status, AgentStepStatus::Completed);
    }

    #[tokio::test]
    async fn fixture_agent_maps_failure() {
        let a = FixtureAgent::new("planner-1", "planner", true);
        let err = a.run_step(input()).await.unwrap_err();
        assert_eq!(err.kind(), "fixture_failure");
    }

    #[test]
    fn registry_rejects_duplicate_and_unknown() {
        let mut reg = AgentRegistry::new();
        reg.register(FixtureAgent::new("a1", "planner", false))
            .unwrap();
        let dup = reg
            .register(FixtureAgent::new("a1", "planner", false))
            .unwrap_err();
        assert!(matches!(dup, AgentRegistryError::DuplicateAgent(_)));
        let missing = reg.get(&AgentId::new("missing").unwrap()).unwrap_err();
        assert!(matches!(missing, AgentRegistryError::UnknownAgent(_)));
        let missing_role = reg
            .get_by_role(&AgentRole::new("executor").unwrap())
            .unwrap_err();
        assert!(matches!(missing_role, AgentRegistryError::UnknownRole(_)));
    }

    #[test]
    fn registry_lookup_by_id_and_role() {
        let mut reg = AgentRegistry::new();
        reg.register(FixtureAgent::new("planner-1", "planner", false))
            .unwrap();
        reg.register(FixtureAgent::new("executor-1", "executor", false))
            .unwrap();
        let by_id = reg.get(&AgentId::new("planner-1").unwrap()).unwrap();
        assert_eq!(by_id.role().as_str(), "planner");
        let by_role = reg
            .get_by_role(&AgentRole::new("executor").unwrap())
            .unwrap();
        assert_eq!(by_role.id().as_str(), "executor-1");
        assert_eq!(reg.len(), 2);
    }
}
