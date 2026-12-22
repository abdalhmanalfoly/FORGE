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

/// Strongly-typed team identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct TeamId(String);

impl TeamId {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("team_id", &value, "team id")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for TeamId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for TeamId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}

/// Team member: references an agent spec by ID and declares role binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamMember {
    pub agent_id: AgentId,
    pub role: AgentRole,
}

impl TeamMember {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier(
            "team.member.agent_id",
            self.agent_id.as_str(),
            "team member agent id",
        ) {
            errors.push(e);
        }
        if let Err(e) =
            validate_identifier("team.member.role", self.role.as_str(), "team member role")
        {
            errors.push(e);
        }
        errors.into_result()
    }
}

/// Deterministic team configuration/specification. No runtime registry behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TeamSpec {
    pub id: TeamId,
    pub name: String,
    #[serde(default)]
    pub members: Vec<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl TeamSpec {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier("team_id", self.id.as_str(), "team id") {
            errors.push(e);
        }
        if let Err(e) = validate_non_empty("team.name", &self.name, "team name") {
            errors.push(e);
        }
        if self.name.chars().count() > 128 {
            errors.push(ValidationError::invalid_value(
                "team.name",
                "team name must be at most 128 characters",
            ));
        }
        if self.members.is_empty() {
            errors.push(ValidationError::invalid_value(
                "team.members",
                "team must contain at least one member",
            ));
        }
        if self.members.len() > 32 {
            errors.push(ValidationError::out_of_range(
                "team.members",
                "team must not exceed 32 members",
            ));
        }
        let mut seen_agents = BTreeSet::new();
        for member in &self.members {
            if let Err(e) = member.validate() {
                errors.extend(e);
            }
            if !seen_agents.insert(member.agent_id.as_str().to_owned()) {
                errors.push(ValidationError::duplicate(
                    "team.members.agent_id",
                    format!("duplicate team member agent id '{}'", member.agent_id),
                ));
            }
        }
        if let Some(desc) = &self.description {
            if desc.chars().count() > 512 {
                errors.push(ValidationError::out_of_range(
                    "team.description",
                    "team description must be at most 512 characters",
                ));
            }
        }
        errors.into_result()
    }

    pub fn validated(self) -> Result<Self, ValidationErrors> {
        self.validate()?;
        Ok(self)
    }

    pub fn has_agent(&self, agent_id: &AgentId) -> bool {
        self.members.iter().any(|m| &m.agent_id == agent_id)
    }

    pub fn has_role(&self, role: &AgentRole) -> bool {
        self.members.iter().any(|m| &m.role == role)
    }
}

impl<'de> Deserialize<'de> for TeamSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: TeamId,
            name: String,
            #[serde(default)]
            members: Vec<TeamMember>,
            #[serde(default)]
            description: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let spec = Self {
            id: raw.id,
            name: raw.name,
            members: raw.members,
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

    fn member(agent: &str, role: &str) -> TeamMember {
        TeamMember {
            agent_id: AgentId::new(agent).unwrap(),
            role: AgentRole::new(role).unwrap(),
        }
    }

    #[test]
    fn team_spec_validates_and_roundtrips() {
        let team = TeamSpec {
            id: TeamId::new("team-1").unwrap(),
            name: "Core".to_owned(),
            members: vec![
                member("planner-1", "planner"),
                member("executor-1", "executor"),
            ],
            description: Some("main".to_owned()),
        };
        team.validate().unwrap();
        let json = serde_json::to_string(&team).unwrap();
        let back: TeamSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, team);
    }

    #[test]
    fn team_spec_rejects_empty_duplicate_and_missing_members() {
        let empty = TeamSpec {
            id: TeamId::new("t").unwrap(),
            name: "T".into(),
            members: vec![],
            description: None,
        };
        let err = empty.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "team.members"));

        let dup = TeamSpec {
            id: TeamId::new("t").unwrap(),
            name: "T".into(),
            members: vec![member("a1", "planner"), member("a1", "executor")],
            description: None,
        };
        let err = dup.validate().unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.kind == crate::validation::ValidationErrorKind::Duplicate)
        );
    }

    #[test]
    fn team_spec_deserialize_rejects_unknown_field() {
        let bad =
            r#"{"id":"t1","name":"T","members":[{"agent_id":"a1","role":"planner"}],"extra":true}"#;
        assert!(serde_json::from_str::<TeamSpec>(bad).is_err());
    }
}
