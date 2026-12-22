use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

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

/// Strongly-typed agent identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AgentId(String);

impl AgentId {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("agent_id", &value, "agent id")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for AgentId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}
impl TryFrom<String> for AgentId {
    type Error = ValidationError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}
impl TryFrom<&str> for AgentId {
    type Error = ValidationError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

/// Agent role used by workflow assignment/routing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AgentRole(String);

impl AgentRole {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("agent_role", &value, "agent role")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for AgentRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for AgentRole {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}

/// Explicit capability declaration. This narrows tool access; it never grants runtime permissions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct AgentCapability(String);

impl AgentCapability {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("capability", &value, "agent capability")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for AgentCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for AgentCapability {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}

/// Deterministic agent specification. No execution behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub id: AgentId,
    pub name: String,
    pub role: AgentRole,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub capabilities: BTreeSet<AgentCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl AgentSpec {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier("agent_id", self.id.as_str(), "agent id") {
            errors.push(e);
        }
        if let Err(e) = validate_non_empty("name", &self.name, "agent name") {
            errors.push(e);
        }
        if self.name.chars().count() > 128 {
            errors.push(ValidationError::invalid_value(
                "name",
                "agent name must be at most 128 characters",
            ));
        }
        if let Err(e) = validate_identifier("agent_role", self.role.as_str(), "agent role") {
            errors.push(e);
        }
        if self.capabilities.len() > 64 {
            errors.push(ValidationError::out_of_range(
                "capabilities",
                "agent capabilities must not exceed 64 entries",
            ));
        }
        for cap in &self.capabilities {
            if let Err(e) = validate_identifier("capability", cap.as_str(), "agent capability") {
                errors.push(e);
            }
        }
        if let Some(desc) = &self.description {
            if desc.chars().count() > 512 {
                errors.push(ValidationError::out_of_range(
                    "description",
                    "agent description must be at most 512 characters",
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

impl<'de> Deserialize<'de> for AgentSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: AgentId,
            name: String,
            role: AgentRole,
            #[serde(default)]
            capabilities: BTreeSet<AgentCapability>,
            #[serde(default)]
            description: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let spec = Self {
            id: raw.id,
            name: raw.name,
            role: raw.role,
            capabilities: raw.capabilities,
            description: raw.description,
        };
        spec.validate().map_err(serde::de::Error::custom)?;
        Ok(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role() -> AgentRole {
        AgentRole::new("planner").unwrap()
    }
    fn cap(name: &str) -> AgentCapability {
        AgentCapability::new(name).unwrap()
    }

    #[test]
    fn agent_id_validates_and_displays() {
        let id = AgentId::new("agent-1").unwrap();
        assert_eq!(id.as_str(), "agent-1");
        assert_eq!(id.to_string(), "agent-1");
    }

    #[test]
    fn agent_id_rejects_empty_and_invalid() {
        assert!(AgentId::new("").is_err());
        assert!(AgentId::new("bad space").is_err());
        assert!(AgentId::new("bad/slash").is_err());
    }

    #[test]
    fn capability_and_role_validate() {
        assert!(AgentRole::new("reviewer").is_ok());
        assert!(AgentRole::new("").is_err());
        assert!(AgentCapability::new("tool.read_file").is_ok());
        assert!(AgentCapability::new("tool read").is_err());
    }

    #[test]
    fn agent_spec_validates_and_roundtrips() {
        let spec = AgentSpec {
            id: AgentId::new("planner-1").unwrap(),
            name: "Planner".to_owned(),
            role: role(),
            capabilities: BTreeSet::from([cap("read_file"), cap("list_files")]),
            description: Some("deterministic planner".to_owned()),
        };
        spec.validate().unwrap();
        let json = serde_json::to_string(&spec).unwrap();
        let back: AgentSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, spec);
    }

    #[test]
    fn agent_spec_rejects_empty_name_and_too_many_caps() {
        let mut spec = AgentSpec {
            id: AgentId::new("a1").unwrap(),
            name: " ".to_owned(),
            role: role(),
            capabilities: BTreeSet::new(),
            description: None,
        };
        let err = spec.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "name"));

        spec.name = "ok".to_owned();
        for i in 0..65 {
            spec.capabilities
                .insert(AgentCapability::new(format!("c{i}")).unwrap());
        }
        let err = spec.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "capabilities"));
    }

    #[test]
    fn agent_spec_deserialize_rejects_unknown_field_and_invalid_id() {
        let bad = r#"{"id":"a1","name":"A","role":"planner","unknown":1}"#;
        assert!(serde_json::from_str::<AgentSpec>(bad).is_err());
        let bad_id = r#"{"id":"bad id","name":"A","role":"planner"}"#;
        assert!(serde_json::from_str::<AgentSpec>(bad_id).is_err());
    }
}
