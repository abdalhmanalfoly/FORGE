use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::coordination::SessionId;
use crate::message::MessageRecord;
use crate::validation::{ValidationError, ValidationErrors, validate_identifier};

pub const MAX_CONTEXT_ENTRIES: usize = 128;
pub const MAX_CONTEXT_KEY_BYTES: usize = 64;
pub const MAX_CONTEXT_VALUE_BYTES: usize = 4096;
pub const MAX_PATCH_OPS: usize = 64;
pub const MAX_CONTEXT_BYTES: usize = 256 * 1024;

/// Schema version for session context.
pub const CONTEXT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionContext {
    pub schema_version: u32,
    pub session_id: SessionId,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub entries: BTreeMap<String, String>,
}

impl SessionContext {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            schema_version: CONTEXT_SCHEMA_VERSION,
            session_id,
            revision: 0,
            entries: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.schema_version != CONTEXT_SCHEMA_VERSION {
            errors.push(ValidationError::invalid_value(
                "context.schema_version",
                format!(
                    "unsupported context schema version {} (expected {})",
                    self.schema_version, CONTEXT_SCHEMA_VERSION
                ),
            ));
        }
        if let Err(e) =
            validate_identifier("context.session_id", self.session_id.as_str(), "session id")
        {
            errors.push(e);
        }
        if self.entries.len() > MAX_CONTEXT_ENTRIES {
            errors.push(ValidationError::out_of_range(
                "context.entries",
                format!("context exceeds {MAX_CONTEXT_ENTRIES} entries"),
            ));
        }
        for (k, v) in &self.entries {
            validate_context_key(k, &mut errors);
            validate_context_value(k, v, &mut errors);
        }
        match serde_json::to_vec(self) {
            Ok(bytes) => {
                if bytes.len() > MAX_CONTEXT_BYTES {
                    errors.push(ValidationError::out_of_range(
                        "context",
                        format!("serialized context exceeds {MAX_CONTEXT_BYTES} bytes"),
                    ));
                }
            }
            Err(_) => errors.push(ValidationError::invalid_value(
                "context",
                "context could not be serialized for size validation",
            )),
        }
        errors.into_result()
    }

    pub fn apply_patch(&mut self, patch: &ContextPatch) -> Result<(), ValidationErrors> {
        patch.validate()?;
        let mut errors = ValidationErrors::new();
        if patch.session_id != self.session_id {
            errors.push(ValidationError::conflict(
                "context_patch.session_id",
                "patch session_id does not match context session_id",
            ));
        }
        if patch.expected_revision != self.revision {
            errors.push(ValidationError::conflict(
                "context_patch.expected_revision",
                format!(
                    "context revision conflict: expected {}, actual {}",
                    patch.expected_revision, self.revision
                ),
            ));
            return errors.into_result();
        }
        let mut next = self.clone();
        for op in &patch.ops {
            match op {
                ContextPatchOp::Set { key, value } => {
                    next.entries.insert(key.clone(), value.clone());
                }
                ContextPatchOp::Remove { key } => {
                    next.entries.remove(key);
                }
            }
        }
        next.revision = next.revision.saturating_add(1);
        next.validate()?;
        *self = next;
        Ok(())
    }
}

impl<'de> Deserialize<'de> for SessionContext {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            schema_version: u32,
            session_id: SessionId,
            revision: u64,
            #[serde(default)]
            entries: BTreeMap<String, String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let ctx = Self {
            schema_version: raw.schema_version,
            session_id: raw.session_id,
            revision: raw.revision,
            entries: raw.entries,
        };
        ctx.validate().map_err(serde::de::Error::custom)?;
        Ok(ctx)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextPatch {
    pub session_id: SessionId,
    pub expected_revision: u64,
    #[serde(default)]
    pub ops: Vec<ContextPatchOp>,
}

impl ContextPatch {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier(
            "context_patch.session_id",
            self.session_id.as_str(),
            "session id",
        ) {
            errors.push(e);
        }
        if self.ops.is_empty() {
            errors.push(ValidationError::invalid_value(
                "context_patch.ops",
                "context patch must contain at least one op",
            ));
        }
        if self.ops.len() > MAX_PATCH_OPS {
            errors.push(ValidationError::out_of_range(
                "context_patch.ops",
                format!("context patch exceeds {MAX_PATCH_OPS} ops"),
            ));
        }
        for op in &self.ops {
            if let Err(e) = op.validate() {
                errors.extend(e);
            }
        }
        errors.into_result()
    }
}

impl<'de> Deserialize<'de> for ContextPatch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            session_id: SessionId,
            expected_revision: u64,
            #[serde(default)]
            ops: Vec<ContextPatchOp>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let patch = Self {
            session_id: raw.session_id,
            expected_revision: raw.expected_revision,
            ops: raw.ops,
        };
        patch.validate().map_err(serde::de::Error::custom)?;
        Ok(patch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextPatchOp {
    Set { key: String, value: String },
    Remove { key: String },
}

impl ContextPatchOp {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        match self {
            ContextPatchOp::Set { key, value } => {
                validate_context_key(key, &mut errors);
                validate_context_value(key, value, &mut errors);
            }
            ContextPatchOp::Remove { key } => {
                validate_context_key(key, &mut errors);
            }
        }
        errors.into_result()
    }
}

fn validate_context_key(key: &str, errors: &mut ValidationErrors) {
    if key.is_empty() || key.len() > MAX_CONTEXT_KEY_BYTES {
        errors.push(ValidationError::invalid_format(
            "context.key",
            "context key must be 1..=64 bytes",
        ));
        return;
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
    {
        errors.push(ValidationError::invalid_format(
            "context.key",
            format!("context key '{key}' has invalid characters"),
        ));
    }
    let lower = key.to_ascii_lowercase();
    if [
        "password",
        "secret",
        "token",
        "api_key",
        "authorization",
        "cookie",
        "credential",
        "private_key",
        "raw_input",
        "raw_output",
        "tool_output",
        "tool_input",
        "raw_error",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        errors.push(ValidationError::invalid_value(
            "context.key",
            format!("context key '{key}' is not allowed"),
        ));
    }
}

fn validate_context_value(key: &str, value: &str, errors: &mut ValidationErrors) {
    if value.len() > MAX_CONTEXT_VALUE_BYTES {
        errors.push(ValidationError::out_of_range(
            "context.value",
            format!("context value for '{key}' exceeds {MAX_CONTEXT_VALUE_BYTES} bytes"),
        ));
    }
    let lower = value.to_ascii_lowercase();
    if lower.contains("bearer ")
        || lower.contains("api_key=")
        || lower.contains("password=")
        || lower.contains("secret=")
        || lower.contains("token=")
    {
        errors.push(ValidationError::invalid_value(
            "context.value",
            format!("context value for '{key}' contains disallowed secret marker"),
        ));
    }
}

/// Summary shape for session message uniqueness validation (used by stores/coordinator planning).
pub fn validate_message_sequence(records: &[MessageRecord]) -> Result<(), ValidationErrors> {
    let mut errors = ValidationErrors::new();
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut seen_seq = std::collections::BTreeSet::new();
    for rec in records {
        if let Err(e) = rec.validate() {
            errors.extend(e);
        }
        let id_key = format!("{}::{}", rec.session_id, rec.message_id);
        if !seen_ids.insert(id_key) {
            errors.push(ValidationError::duplicate(
                "message_record.message_id",
                format!(
                    "duplicate message_id '{}' in session '{}'",
                    rec.message_id, rec.session_id
                ),
            ));
        }
        let seq_key = format!("{}::{}", rec.session_id, rec.sequence_no);
        if !seen_seq.insert(seq_key) {
            errors.push(ValidationError::duplicate(
                "message_record.sequence_no",
                format!(
                    "duplicate sequence_no {} in session '{}'",
                    rec.sequence_no, rec.session_id
                ),
            ));
        }
    }
    errors.into_result()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::SessionId;
    use crate::message::{MessageDeliveryState, MessageId, MessageRecord};

    fn ctx() -> SessionContext {
        SessionContext::new(SessionId::new("sess-1").unwrap())
    }

    #[test]
    fn context_roundtrip_and_patch_apply() {
        let mut c = ctx();
        let patch = ContextPatch {
            session_id: SessionId::new("sess-1").unwrap(),
            expected_revision: 0,
            ops: vec![ContextPatchOp::Set {
                key: "plan".into(),
                value: "ok".into(),
            }],
        };
        c.apply_patch(&patch).unwrap();
        assert_eq!(c.revision, 1);
        assert_eq!(c.entries.get("plan").map(String::as_str), Some("ok"));
        let json = serde_json::to_string(&c).unwrap();
        let back: SessionContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn context_patch_rejects_revision_conflict_and_bad_key() {
        let mut c = ctx();
        let patch = ContextPatch {
            session_id: SessionId::new("sess-1").unwrap(),
            expected_revision: 2,
            ops: vec![ContextPatchOp::Remove { key: "plan".into() }],
        };
        let err = c.apply_patch(&patch).unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.field == "context_patch.expected_revision")
        );

        let bad = ContextPatch {
            session_id: SessionId::new("sess-1").unwrap(),
            expected_revision: 0,
            ops: vec![ContextPatchOp::Set {
                key: "api_key".into(),
                value: "x".into(),
            }],
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn context_rejects_oversize_value_and_too_many_entries() {
        let mut c = ctx();
        for i in 0..(MAX_CONTEXT_ENTRIES + 1) {
            c.entries.insert(format!("k{i}"), "v".into());
        }
        assert!(c.validate().is_err());

        let mut c = ctx();
        c.entries
            .insert("k".into(), "a".repeat(MAX_CONTEXT_VALUE_BYTES + 1));
        assert!(c.validate().is_err());
    }

    #[test]
    fn context_rejects_secret_marker_and_unknown_field_deserialize() {
        let mut c = ctx();
        c.entries.insert("note".into(), "token=abc".into());
        assert!(c.validate().is_err());

        let bad = r#"{"schema_version":1,"session_id":"s1","revision":0,"entries":{},"x":1}"#;
        assert!(serde_json::from_str::<SessionContext>(bad).is_err());
    }

    #[test]
    fn message_sequence_validation_rejects_duplicates() {
        let rec = MessageRecord {
            session_id: SessionId::new("s1").unwrap(),
            message_id: MessageId::new("m1").unwrap(),
            sequence_no: 1,
            state: MessageDeliveryState::Created,
            reason: None,
        };
        let dup_id = MessageRecord {
            message_id: MessageId::new("m1").unwrap(),
            sequence_no: 2,
            ..rec.clone()
        };
        let err = validate_message_sequence(&[rec.clone(), dup_id]).unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "message_record.message_id"));

        let dup_seq = MessageRecord {
            message_id: MessageId::new("m2").unwrap(),
            sequence_no: 1,
            ..rec.clone()
        };
        let err = validate_message_sequence(&[rec, dup_seq]).unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.field == "message_record.sequence_no")
        );
    }

    #[test]
    fn patch_rejects_empty_and_too_many_ops() {
        let empty = ContextPatch {
            session_id: SessionId::new("s1").unwrap(),
            expected_revision: 0,
            ops: vec![],
        };
        assert!(empty.validate().is_err());
        let many = ContextPatch {
            session_id: SessionId::new("s1").unwrap(),
            expected_revision: 0,
            ops: (0..(MAX_PATCH_OPS + 1))
                .map(|i| ContextPatchOp::Remove {
                    key: format!("k{i}"),
                })
                .collect(),
        };
        assert!(many.validate().is_err());
    }
}
