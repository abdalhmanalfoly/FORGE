use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::AgentId;
use crate::coordination::SessionId;
use crate::validation::{ValidationError, ValidationErrors, validate_identifier};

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

/// Schema version for V1.5 message/context coordination models.
pub const COORDINATION_SCHEMA_VERSION: u32 = 1;

pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_CONTEXT_BYTES: usize = 256 * 1024;
pub const MAX_MESSAGES_PER_SESSION: u32 = 1_000;
pub const MAX_MESSAGE_METADATA_ENTRIES: usize = 32;
pub const MAX_METADATA_KEY_BYTES: usize = 64;
pub const MAX_METADATA_VALUE_BYTES: usize = 1024;
pub const MAX_MESSAGE_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_CONTENT_HASH_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct MessageId(String);
impl MessageId {
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        validate_identifier("message_id", &value, "message id")?;
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for MessageId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        de_validated_id(deserializer, Self::new)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageDeliveryState {
    Created,
    Accepted,
    Delivered,
    Processed,
    Rejected,
    Failed,
}

impl MessageDeliveryState {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Processed | Self::Rejected | Self::Failed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    AgentToAgent,
    SystemNotice,
    Handoff,
}

/// Redaction-safe message payload.
/// Raw tool inputs/outputs, secrets, credentials, and raw errors must not be placed here.
/// This type enforces bounded metadata-only content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RedactedPayload {
    /// Optional bounded human-readable summary/text (already redacted/safe by caller).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Optional safe content hash/reference identifier (not raw content).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// Indicates content was omitted/truncated for safety or size.
    #[serde(default)]
    pub content_omitted: bool,
    /// Small bounded metadata map; keys/values are validated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

impl RedactedPayload {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Some(text) = &self.text {
            if text.len() > MAX_MESSAGE_TEXT_BYTES {
                errors.push(ValidationError::out_of_range(
                    "message.payload.text",
                    format!("message text exceeds {MAX_MESSAGE_TEXT_BYTES} bytes"),
                ));
            }
            if contains_disallowed_secret_marker(text) {
                errors.push(ValidationError::invalid_value(
                    "message.payload.text",
                    "message text contains disallowed secret marker",
                ));
            }
        }
        if let Some(hash) = &self.content_hash {
            if hash.is_empty() || hash.len() > MAX_CONTENT_HASH_BYTES {
                errors.push(ValidationError::invalid_format(
                    "message.payload.content_hash",
                    "content_hash must be 1..=128 bytes",
                ));
            }
            if !hash
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'))
            {
                errors.push(ValidationError::invalid_format(
                    "message.payload.content_hash",
                    "content_hash has invalid characters",
                ));
            }
        }
        if self.metadata.len() > MAX_MESSAGE_METADATA_ENTRIES {
            errors.push(ValidationError::out_of_range(
                "message.payload.metadata",
                format!("metadata exceeds {MAX_MESSAGE_METADATA_ENTRIES} entries"),
            ));
        }
        for (k, v) in &self.metadata {
            if k.is_empty() || k.len() > MAX_METADATA_KEY_BYTES {
                errors.push(ValidationError::invalid_format(
                    "message.payload.metadata.key",
                    "metadata key must be 1..=64 bytes",
                ));
            }
            if !k
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
            {
                errors.push(ValidationError::invalid_format(
                    "message.payload.metadata.key",
                    format!("metadata key '{k}' has invalid characters"),
                ));
            }
            if is_disallowed_metadata_key(k) {
                errors.push(ValidationError::invalid_value(
                    "message.payload.metadata.key",
                    format!("metadata key '{k}' is not allowed (potential sensitive/raw field)"),
                ));
            }
            if v.len() > MAX_METADATA_VALUE_BYTES {
                errors.push(ValidationError::out_of_range(
                    "message.payload.metadata.value",
                    format!("metadata value for '{k}' exceeds {MAX_METADATA_VALUE_BYTES} bytes"),
                ));
            }
            if contains_disallowed_secret_marker(v) {
                errors.push(ValidationError::invalid_value(
                    "message.payload.metadata.value",
                    format!("metadata value for '{k}' contains disallowed secret marker"),
                ));
            }
        }
        if self.text.is_none()
            && self.content_hash.is_none()
            && self.metadata.is_empty()
            && !self.content_omitted
        {
            errors.push(ValidationError::invalid_value(
                "message.payload",
                "payload must contain text, content_hash, metadata, or content_omitted=true",
            ));
        }
        errors.into_result()
    }

    /// Redacts/discards disallowed metadata keys and oversize values, returning a safe payload.
    /// Deterministic best-effort sanitizer for boundary crossings.
    pub fn redacted(mut self) -> Self {
        if let Some(text) = &self.text {
            if text.len() > MAX_MESSAGE_TEXT_BYTES || contains_disallowed_secret_marker(text) {
                self.text = None;
                self.content_omitted = true;
            }
        }
        if let Some(hash) = &self.content_hash {
            let valid = !hash.is_empty()
                && hash.len() <= MAX_CONTENT_HASH_BYTES
                && hash
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'));
            if !valid {
                self.content_hash = None;
                self.content_omitted = true;
            }
        }
        self.metadata.retain(|k, v| {
            !is_disallowed_metadata_key(k)
                && !k.is_empty()
                && k.len() <= MAX_METADATA_KEY_BYTES
                && k.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
                && v.len() <= MAX_METADATA_VALUE_BYTES
                && !contains_disallowed_secret_marker(v)
        });
        while self.metadata.len() > MAX_MESSAGE_METADATA_ENTRIES {
            if let Some(last) = self.metadata.keys().next_back().cloned() {
                self.metadata.remove(&last);
                self.content_omitted = true;
            } else {
                break;
            }
        }
        if self.text.is_none() && self.content_hash.is_none() && self.metadata.is_empty() {
            self.content_omitted = true;
        }
        self
    }
}

impl<'de> Deserialize<'de> for RedactedPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(default)]
            text: Option<String>,
            #[serde(default)]
            content_hash: Option<String>,
            #[serde(default)]
            content_omitted: bool,
            #[serde(default)]
            metadata: BTreeMap<String, String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let payload = Self {
            text: raw.text,
            content_hash: raw.content_hash,
            content_omitted: raw.content_omitted,
            metadata: raw.metadata,
        };
        payload.validate().map_err(serde::de::Error::custom)?;
        Ok(payload)
    }
}

fn is_disallowed_metadata_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "password"
            | "secret"
            | "token"
            | "api_key"
            | "apikey"
            | "authorization"
            | "cookie"
            | "credential"
            | "private_key"
    ) || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("token")
        || lower.contains("api_key")
        || lower.contains("credential")
        || lower.contains("private_key")
        || lower.contains("raw_input")
        || lower.contains("raw_output")
        || lower.contains("tool_output")
        || lower.contains("tool_input")
        || lower.contains("raw_error")
}

fn contains_disallowed_secret_marker(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("bearer ")
        || lower.contains("api_key=")
        || lower.contains("password=")
        || lower.contains("secret=")
        || lower.contains("token=")
}

/// Bounded redacted message envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MessageEnvelope {
    pub schema_version: u32,
    pub session_id: SessionId,
    pub message_id: MessageId,
    pub sequence_no: u64,
    pub sender: AgentId,
    pub recipient: AgentId,
    pub kind: MessageKind,
    pub payload: RedactedPayload,
}

impl MessageEnvelope {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.schema_version != COORDINATION_SCHEMA_VERSION {
            errors.push(ValidationError::invalid_value(
                "message.schema_version",
                format!(
                    "unsupported message schema version {} (expected {})",
                    self.schema_version, COORDINATION_SCHEMA_VERSION
                ),
            ));
        }
        if let Err(e) =
            validate_identifier("message.session_id", self.session_id.as_str(), "session id")
        {
            errors.push(e);
        }
        if let Err(e) =
            validate_identifier("message.message_id", self.message_id.as_str(), "message id")
        {
            errors.push(e);
        }
        if self.sequence_no == 0 {
            errors.push(ValidationError::invalid_value(
                "message.sequence_no",
                "message sequence_no must be >= 1",
            ));
        }
        if let Err(e) =
            validate_identifier("message.sender", self.sender.as_str(), "sender agent id")
        {
            errors.push(e);
        }
        if let Err(e) = validate_identifier(
            "message.recipient",
            self.recipient.as_str(),
            "recipient agent id",
        ) {
            errors.push(e);
        }
        if self.sender == self.recipient {
            errors.push(ValidationError::invalid_value(
                "message.recipient",
                "sender and recipient must differ",
            ));
        }
        if let Err(e) = self.payload.validate() {
            errors.extend(e);
        }
        match serde_json::to_vec(self) {
            Ok(bytes) => {
                if bytes.len() > MAX_MESSAGE_BYTES {
                    errors.push(ValidationError::out_of_range(
                        "message",
                        format!("serialized message exceeds {MAX_MESSAGE_BYTES} bytes"),
                    ));
                }
            }
            Err(_) => errors.push(ValidationError::invalid_value(
                "message",
                "message could not be serialized for size validation",
            )),
        }
        errors.into_result()
    }

    pub fn validated(self) -> Result<Self, ValidationErrors> {
        self.validate()?;
        Ok(self)
    }
}

impl<'de> Deserialize<'de> for MessageEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            schema_version: u32,
            session_id: SessionId,
            message_id: MessageId,
            sequence_no: u64,
            sender: AgentId,
            recipient: AgentId,
            kind: MessageKind,
            payload: RedactedPayload,
        }
        let raw = Raw::deserialize(deserializer)?;
        let msg = Self {
            schema_version: raw.schema_version,
            session_id: raw.session_id,
            message_id: raw.message_id,
            sequence_no: raw.sequence_no,
            sender: raw.sender,
            recipient: raw.recipient,
            kind: raw.kind,
            payload: raw.payload,
        };
        msg.validate().map_err(serde::de::Error::custom)?;
        Ok(msg)
    }
}

/// Persisted message state record (metadata only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRecord {
    pub session_id: SessionId,
    pub message_id: MessageId,
    pub sequence_no: u64,
    pub state: MessageDeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl MessageRecord {
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if let Err(e) = validate_identifier(
            "message_record.session_id",
            self.session_id.as_str(),
            "session id",
        ) {
            errors.push(e);
        }
        if let Err(e) = validate_identifier(
            "message_record.message_id",
            self.message_id.as_str(),
            "message id",
        ) {
            errors.push(e);
        }
        if self.sequence_no == 0 {
            errors.push(ValidationError::invalid_value(
                "message_record.sequence_no",
                "sequence_no must be >= 1",
            ));
        }
        if let Some(reason) = &self.reason {
            if reason.len() > 256 {
                errors.push(ValidationError::out_of_range(
                    "message_record.reason",
                    "reason must be <= 256 bytes",
                ));
            }
            if contains_disallowed_secret_marker(reason) {
                errors.push(ValidationError::invalid_value(
                    "message_record.reason",
                    "reason contains disallowed secret marker",
                ));
            }
        }
        errors.into_result()
    }
}

impl<'de> Deserialize<'de> for MessageRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            session_id: SessionId,
            message_id: MessageId,
            sequence_no: u64,
            state: MessageDeliveryState,
            #[serde(default)]
            reason: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let rec = Self {
            session_id: raw.session_id,
            message_id: raw.message_id,
            sequence_no: raw.sequence_no,
            state: raw.state,
            reason: raw.reason,
        };
        rec.validate().map_err(serde::de::Error::custom)?;
        Ok(rec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentId;
    use crate::coordination::SessionId;

    fn payload() -> RedactedPayload {
        RedactedPayload {
            text: Some("hello".to_owned()),
            content_hash: Some("sha256:abc123".to_owned()),
            content_omitted: false,
            metadata: BTreeMap::from([("kind".to_owned(), "note".to_owned())]),
        }
    }

    fn envelope() -> MessageEnvelope {
        MessageEnvelope {
            schema_version: COORDINATION_SCHEMA_VERSION,
            session_id: SessionId::new("sess-1").unwrap(),
            message_id: MessageId::new("msg-1").unwrap(),
            sequence_no: 1,
            sender: AgentId::new("planner-1").unwrap(),
            recipient: AgentId::new("executor-1").unwrap(),
            kind: MessageKind::Handoff,
            payload: payload(),
        }
    }

    #[test]
    fn message_envelope_validates_and_roundtrips() {
        let msg = envelope();
        msg.validate().unwrap();
        let json = serde_json::to_string(&msg).unwrap();
        let back: MessageEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn message_rejects_bad_schema_sequence_and_same_participant() {
        let mut msg = envelope();
        msg.schema_version = 999;
        let err = msg.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "message.schema_version"));

        let mut msg = envelope();
        msg.sequence_no = 0;
        let err = msg.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "message.sequence_no"));

        let mut msg = envelope();
        msg.recipient = msg.sender.clone();
        let err = msg.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "message.recipient"));
    }

    #[test]
    fn payload_rejects_secret_markers_and_disallowed_metadata_keys() {
        let mut p = payload();
        p.text = Some("contains token=abc".to_owned());
        let err = p.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.field == "message.payload.text"));

        let mut p = payload();
        p.metadata.insert("api_key".to_owned(), "x".to_owned());
        let err = p.validate().unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.field == "message.payload.metadata.key")
        );

        let mut p = payload();
        p.metadata.insert("raw_output".to_owned(), "x".to_owned());
        let err = p.validate().unwrap_err();
        assert!(err.0.iter().any(|e| e.message.contains("not allowed")));
    }

    #[test]
    fn payload_redaction_sanitizes_disallowed_fields() {
        let p = RedactedPayload {
            text: Some("password=hunter2".to_owned()),
            content_hash: Some("bad hash".to_owned()),
            content_omitted: false,
            metadata: BTreeMap::from([
                ("ok".to_owned(), "v".to_owned()),
                ("token".to_owned(), "secret".to_owned()),
            ]),
        };
        let redacted = p.redacted();
        assert!(redacted.text.is_none());
        assert!(redacted.content_hash.is_none());
        assert!(!redacted.metadata.contains_key("token"));
        assert_eq!(redacted.metadata.get("ok").map(String::as_str), Some("v"));
        assert!(redacted.content_omitted);
    }

    #[test]
    fn message_rejects_oversize_payload() {
        let mut msg = envelope();
        msg.payload.text = Some("a".repeat(MAX_MESSAGE_BYTES + 10));
        let err = msg.validate().unwrap_err();
        assert!(
            err.0
                .iter()
                .any(|e| e.field == "message.payload.text" || e.field == "message")
        );
    }

    #[test]
    fn message_deserialize_rejects_unknown_fields_and_invalid_id() {
        let bad = r#"{"schema_version":1,"session_id":"s1","message_id":"m1","sequence_no":1,"sender":"a1","recipient":"a2","kind":"handoff","payload":{"text":"hi","content_omitted":false,"metadata":{}},"extra":true}"#;
        assert!(serde_json::from_str::<MessageEnvelope>(bad).is_err());
        let bad_id = r#"{"schema_version":1,"session_id":"s1","message_id":"bad id","sequence_no":1,"sender":"a1","recipient":"a2","kind":"handoff","payload":{"text":"hi","content_omitted":false,"metadata":{}}}"#;
        assert!(serde_json::from_str::<MessageEnvelope>(bad_id).is_err());
    }

    #[test]
    fn message_record_validates_and_rejects_bad_reason() {
        let rec = MessageRecord {
            session_id: SessionId::new("s1").unwrap(),
            message_id: MessageId::new("m1").unwrap(),
            sequence_no: 1,
            state: MessageDeliveryState::Created,
            reason: None,
        };
        rec.validate().unwrap();
        let bad = MessageRecord {
            reason: Some("token=abc".into()),
            ..rec
        };
        assert!(bad.validate().is_err());
    }
}
