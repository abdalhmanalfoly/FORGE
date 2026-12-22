use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::{AgentId, AgentRole};
use crate::validation::{
    ValidationError, ValidationErrors, validate_identifier, validate_non_empty,
};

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
pub struct WorkflowId(String);
impl WorkflowId {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("workflow_id", &value, "workflow id")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for WorkflowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for WorkflowId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct WorkflowStepId(String);
impl WorkflowStepId {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("workflow_step_id", &value, "workflow step id")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for WorkflowStepId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for WorkflowStepId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}

/// Deterministic assignment target for a workflow step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepAssignment {
    /// Role required for the step. Must match the selected agent's role when agent_id is set.
    pub role: AgentRole,
    /// Optional explicit agent binding. When absent, assignment is role-based.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentId>,
}

impl StepAssignment {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier(
            "workflow.step.assignment.role",
            self.role.as_str(),
            "workflow step role",
        ) {
            errors.push(e);
        }
        if let Some(agent_id) = &self.agent_id {
            if let Err(e) = validate_identifier(
                "workflow.step.assignment.agent_id",
                agent_id.as_str(),
                "workflow step agent id",
            ) {
                errors.push(e);
            }
        }
        errors.into_result()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStep {
    pub id: WorkflowStepId,
    pub name: String,
    pub assignment: StepAssignment,
    /// Declared step dependencies (step ids). FORGE-041 validates shape/references only; execution is later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<WorkflowStepId>,
}

impl<'de> Deserialize<'de> for WorkflowStep {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: WorkflowStepId,
            name: String,
            assignment: StepAssignment,
            #[serde(default)]
            depends_on: Vec<WorkflowStepId>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let step = Self {
            id: raw.id,
            name: raw.name,
            assignment: raw.assignment,
            depends_on: raw.depends_on,
        };
        step.validate().map_err(serde::de::Error::custom)?;
        Ok(step)
    }
}

impl WorkflowStep {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) =
            validate_identifier("workflow.step.id", self.id.as_str(), "workflow step id")
        {
            errors.push(e);
        }
        if let Err(e) = validate_non_empty("workflow.step.name", &self.name, "workflow step name") {
            errors.push(e);
        }
        if self.name.chars().count() > 128 {
            errors.push(ValidationError::invalid_value(
                "workflow.step.name",
                "workflow step name must be at most 128 characters",
            ));
        }
        if let Err(e) = self.assignment.validate() {
            errors.extend(e);
        }
        let mut seen = BTreeSet::new();
        for dep in &self.depends_on {
            if dep == &self.id {
                errors.push(ValidationError::invalid_value(
                    "workflow.step.depends_on",
                    format!("workflow step '{}' cannot depend on itself", self.id),
                ));
            }
            if !seen.insert(dep.as_str().to_owned()) {
                errors.push(ValidationError::duplicate(
                    "workflow.step.depends_on",
                    format!("duplicate dependency '{}' in step '{}'", dep, self.id),
                ));
            }
        }
        errors.into_result()
    }
}

/// Deterministic workflow definition. No execution behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowSpec {
    pub id: WorkflowId,
    pub name: String,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl WorkflowSpec {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier("workflow.id", self.id.as_str(), "workflow id") {
            errors.push(e);
        }
        if let Err(e) = validate_non_empty("workflow.name", &self.name, "workflow name") {
            errors.push(e);
        }
        if self.name.chars().count() > 128 {
            errors.push(ValidationError::invalid_value(
                "workflow.name",
                "workflow name must be at most 128 characters",
            ));
        }
        if self.steps.is_empty() {
            errors.push(ValidationError::invalid_value(
                "workflow.steps",
                "workflow must contain at least one step",
            ));
        }
        if self.steps.len() > 128 {
            errors.push(ValidationError::out_of_range(
                "workflow.steps",
                "workflow must not exceed 128 steps",
            ));
        }
        let mut seen = BTreeSet::new();
        for step in &self.steps {
            if let Err(e) = step.validate() {
                errors.extend(e);
            }
            if !seen.insert(step.id.as_str().to_owned()) {
                errors.push(ValidationError::duplicate(
                    "workflow.steps.id",
                    format!("duplicate workflow step id '{}'", step.id),
                ));
            }
        }
        // reference validation (intra-workflow)
        for step in &self.steps {
            for dep in &step.depends_on {
                if !seen.contains(dep.as_str()) {
                    errors.push(ValidationError::not_found(
                        "workflow.step.depends_on",
                        format!(
                            "workflow step '{}' depends on unknown step '{}'",
                            step.id, dep
                        ),
                    ));
                }
            }
        }
        if let Some(desc) = &self.description {
            if desc.chars().count() > 512 {
                errors.push(ValidationError::out_of_range(
                    "workflow.description",
                    "workflow description must be at most 512 characters",
                ));
            }
        }
        errors.into_result()
    }

    pub fn validated(self) -> Result<Self, ValidationErrors> {
        self.validate()?;
        Ok(self)
    }
}

impl<'de> Deserialize<'de> for WorkflowSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: WorkflowId,
            name: String,
            #[serde(default)]
            steps: Vec<WorkflowStep>,
            #[serde(default)]
            description: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let spec = Self {
            id: raw.id,
            name: raw.name,
            steps: raw.steps,
            description: raw.description,
        };
        spec.validate().map_err(serde::de::Error::custom)?;
        Ok(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentId, AgentRole};

    fn assignment(role: &str, agent: Option<&str>) -> StepAssignment {
        StepAssignment {
            role: AgentRole::new(role).unwrap(),
            agent_id: agent.map(|a| AgentId::new(a).unwrap()),
        }
    }

    fn step(id: &str, role: &str, deps: &[&str]) -> WorkflowStep {
        WorkflowStep {
            id: WorkflowStepId::new(id).unwrap(),
            name: format!("step-{id}"),
            assignment: assignment(role, None),
            depends_on: deps
                .iter()
                .map(|d| WorkflowStepId::new(*d).unwrap())
                .collect(),
        }
    }

    #[test]
    fn workflow_spec_validates_and_roundtrips() {
        let wf = WorkflowSpec {
            id: WorkflowId::new("wf-1").unwrap(),
            name: "Main".to_owned(),
            steps: vec![
                step("plan", "planner", &[]),
                step("exec", "executor", &["plan"]),
            ],
            description: None,
        };
        wf.validate().unwrap();
        let json = serde_json::to_string(&wf).unwrap();
        let back: WorkflowSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, wf);
    }

    #[test]
    fn workflow_rejects_duplicate_step_self_dep_and_unknown_dep() {
        let dup = WorkflowSpec {
            id: WorkflowId::new("wf").unwrap(),
            name: "W".into(),
            description: None,
            steps: vec![step("s1", "planner", &[]), step("s1", "executor", &[])],
        };
        let err = dup.validate().unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.kind == crate::validation::ValidationErrorKind::Duplicate)
        );

        let self_dep = WorkflowSpec {
            id: WorkflowId::new("wf").unwrap(),
            name: "W".into(),
            description: None,
            steps: vec![WorkflowStep {
                id: WorkflowStepId::new("s1").unwrap(),
                name: "S".into(),
                assignment: assignment("planner", None),
                depends_on: vec![WorkflowStepId::new("s1").unwrap()],
            }],
        };
        let err = self_dep.validate().unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.message.contains("cannot depend on itself"))
        );

        let unknown = WorkflowSpec {
            id: WorkflowId::new("wf").unwrap(),
            name: "W".into(),
            description: None,
            steps: vec![step("s1", "planner", &["missing"])],
        };
        let err = unknown.validate().unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.kind == crate::validation::ValidationErrorKind::NotFound)
        );
    }

    #[test]
    fn workflow_deserialize_rejects_invalid_shape() {
        let bad = r#"{"id":"wf","name":"W","steps":[]}"#;
        assert!(serde_json::from_str::<WorkflowSpec>(bad).is_err());
        let bad_unknown = r#"{"id":"wf","name":"W","steps":[{"id":"s1","name":"S","assignment":{"role":"planner"},"x":1}]}"#;
        assert!(serde_json::from_str::<WorkflowSpec>(bad_unknown).is_err());
    }
}
