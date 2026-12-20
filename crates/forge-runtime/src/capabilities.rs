//! Runtime capability and idempotency metadata (FORGE-031/035/036).
//!
//! This module is **metadata only**. It never executes a tool, never inspects
//! operation inputs or outputs, and never stores credentials or raw error text.
//! Everything is conservative by default: a tool without an explicit
//! declaration is assumed to have side effects and an unknown idempotency
//! class, so recovery code must not blindly retry it.
//!
//! ## Rust notes
//!
//! * `IdempotencyLedger` uses `Mutex<BTreeMap<..>>` for interior mutability:
//!   `reserve`, `forget` and `attempts` all take `&self`, so one ledger can be
//!   shared behind an `Arc` without wrapping the whole ledger in a `Mutex`.
//! * `ToolCapabilities::capabilities` has no generics, so the trait is object
//!   safe (`dyn ToolCapabilities` works). There is deliberately **no** blanket
//!   `impl<T: Tool> ToolCapabilities for T`: blanket impls cannot be
//!   overridden and would force one policy on every tool. Capabilities must be
//!   registered explicitly, per tool.
//! * `IdempotencyKey::as_string` is a length-prefixed encoding. A separator is
//!   always preceded by a byte count, so identifiers containing `:` or `|`
//!   cannot make two different keys collide.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::registry::ToolRegistry;
use crate::state::ExecutionState;

/// How safely a tool call may be repeated after an uncertain outcome.
///
/// This is a declaration by the tool author, not a guarantee enforced by the
/// runtime. Unknown always means "do not assume a retry is safe".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdempotencyClass {
    /// No declaration supplied; treat as unsafe to retry.
    #[default]
    Unknown,
    /// The tool has no externally visible side effects.
    None,
    /// Repeating the call with the same stable key is safe.
    StableKey,
    /// The tool itself is safe to retry (e.g. setting a value to the same state).
    SafeRetry,
}

/// Explicit, non-sensitive capability declaration for one tool.
///
/// `notes` is operator documentation only; callers must not put secrets in it.
/// The runtime does not persist this struct on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolMetadata {
    /// Whether invoking the tool can change external state.
    pub side_effecting: bool,
    /// Retry safety classification.
    pub idempotency: IdempotencyClass,
    /// Optional human-readable explanation; never tool inputs or credentials.
    pub notes: Option<String>,
}

impl ToolMetadata {
    /// Fallback used whenever a tool has no explicit declaration.
    #[must_use]
    pub fn conservative() -> Self {
        Self {
            side_effecting: true,
            idempotency: IdempotencyClass::Unknown,
            notes: None,
        }
    }

    /// Declaration for a tool that only reads state.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            side_effecting: false,
            ..Self::conservative()
        }
    }

    #[must_use]
    pub fn with_idempotency(mut self, class: IdempotencyClass) -> Self {
        self.idempotency = class;
        self
    }

    #[must_use]
    pub fn with_notes(mut self, notes: impl Into<String>) -> Self {
        self.notes = Some(notes.into());
        self
    }
}

/// Stable logical identity of one tool attempt within an execution.
///
/// Built only from identifiers: execution id, operation id, tool name and a
/// caller-supplied scope. Operation inputs, outputs and credentials are never
/// part of the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IdempotencyKey {
    pub execution_id: Uuid,
    pub operation_id: String,
    pub tool: String,
    pub scope: String,
}

impl IdempotencyKey {
    #[must_use]
    pub fn new(
        execution_id: Uuid,
        operation_id: impl Into<String>,
        tool: impl Into<String>,
        scope: impl Into<String>,
    ) -> Self {
        Self {
            execution_id,
            operation_id: operation_id.into(),
            tool: tool.into(),
            scope: scope.into(),
        }
    }

    /// Derives a key from persisted state.
    ///
    /// Returns `None` when `operation_id` is not part of this execution, in
    /// which case no attempt should be tracked.
    #[must_use]
    pub fn from_operation(state: &ExecutionState, operation_id: &str, scope: &str) -> Option<Self> {
        let op = state.operation(operation_id)?;
        Some(Self::new(
            state.execution_id,
            operation_id,
            op.tool.as_str(),
            scope,
        ))
    }

    /// Deterministic, length-prefixed string form for map keys and logs.
    ///
    /// Each text field is preceded by its byte length, so a field containing
    /// `|` or `:` cannot be confused with a delimiter. No tool inputs are
    /// included in the result.
    #[must_use]
    pub fn as_string(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.execution_id,
            self.operation_id.len(),
            self.operation_id,
            self.tool.len(),
            self.tool,
            self.scope.len(),
            self.scope
        )
    }
}

/// Outcome of asking an [`IdempotencyLedger`] for permission to attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdempotencyDecision {
    /// No prior attempt for this key; one attempt is granted.
    FirstAttempt,
    /// A prior attempt exists and another is within budget. Callers must still
    /// consult the tool's [`IdempotencyClass`] before actually retrying.
    Duplicate { attempts: u32 },
    /// The budget is exhausted. No attempt is granted and the count is not
    /// incremented.
    LimitReached { attempts: u32, max_attempts: u32 },
}

/// In-process attempt ledger keyed by [`IdempotencyKey::as_string`].
///
/// This is a process-local guard against accidental duplicate dispatch, not a
/// durable record. Durable state belongs in `ExecutionState` and the checkpoint
/// store.
#[derive(Debug)]
pub struct IdempotencyLedger {
    entries: Mutex<BTreeMap<String, u32>>,
}

impl IdempotencyLedger {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, u32>> {
        // A panic while holding the lock must not make the ledger unusable.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserves one attempt for `key` and reports what the caller should do.
    ///
    /// * First call with `max_attempts >= 1`: records attempt 1 and returns
    ///   [`IdempotencyDecision::FirstAttempt`].
    /// * Later calls with room left: increments the count and returns
    ///   [`IdempotencyDecision::Duplicate`].
    /// * When the stored count is already `>= max_attempts`: returns
    ///   [`IdempotencyDecision::LimitReached`] without incrementing, so
    ///   [`attempts`](Self::attempts) keeps reporting granted attempts only.
    ///   `max_attempts == 0` therefore grants nothing.
    pub fn reserve(&self, key: &IdempotencyKey, max_attempts: u32) -> IdempotencyDecision {
        let raw = key.as_string();
        let mut entries = self.lock();
        let current = entries.get(&raw).copied().unwrap_or(0);
        if current >= max_attempts {
            return IdempotencyDecision::LimitReached {
                attempts: current,
                max_attempts,
            };
        }
        let next = current.saturating_add(1);
        entries.insert(raw, next);
        if next == 1 {
            IdempotencyDecision::FirstAttempt
        } else {
            IdempotencyDecision::Duplicate { attempts: next }
        }
    }

    /// Drops all tracked attempts for `key` (e.g. after a terminal outcome).
    pub fn forget(&self, key: &IdempotencyKey) {
        self.lock().remove(&key.as_string());
    }

    /// Number of attempts currently granted for `key`, or `0` if unknown.
    #[must_use]
    pub fn attempts(&self, key: &IdempotencyKey) -> u32 {
        self.lock().get(&key.as_string()).copied().unwrap_or(0)
    }
}

impl Default for IdempotencyLedger {
    fn default() -> Self {
        Self::new()
    }
}

/// Optional, explicit capability declaration implemented by tool authors.
///
/// Explicit registration is required: a tool must opt in by implementing this
/// trait and by placing the resulting [`ToolMetadata`] in the map passed to
/// [`side_effecting_map`] (or an equivalent registration path). There is no
/// blanket implementation for `Tool`, both to keep the conservative default
/// and to allow individual tools to override it.
pub trait ToolCapabilities {
    /// Conservative by default: side-effectful, unknown idempotency.
    fn capabilities(&self) -> ToolMetadata {
        ToolMetadata::conservative()
    }
}

/// Builds the `tool -> side_effecting` map used by state/engine validation.
///
/// `metadata` is the explicit registration channel; it is normally populated
/// from [`ToolCapabilities::capabilities`] when tools are registered. Only
/// names present in `tools` are returned. A registered tool without an
/// explicit entry defaults to `true` (may have side effects).
#[must_use]
pub fn side_effecting_map(
    metadata: &BTreeMap<String, ToolMetadata>,
    tools: &ToolRegistry,
) -> BTreeMap<String, bool> {
    tools
        .iter()
        .map(|tool| {
            let name = tool.name().to_owned();
            let side_effecting = metadata.get(&name).is_none_or(|m| m.side_effecting);
            (name, side_effecting)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::{ExecutionMode, Operation, Permission, Task, TaskStatus, Tool, ToolFuture};
    use serde_json::{Value, json};

    struct DummyTool {
        name: &'static str,
    }

    impl Tool for DummyTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "test-only tool; never executed by these tests"
        }

        fn required_permissions(&self) -> &[Permission] {
            &[]
        }

        fn execute(&self, _input: Value) -> ToolFuture<'_> {
            Box::pin(async { Ok(Value::Null) })
        }
    }

    fn task_with_input(input: Value) -> Task {
        Task {
            id: Uuid::new_v4(),
            name: "t".into(),
            description: String::new(),
            operations: vec![Operation::new("echo", input).with_id("op-1")],
            mode: ExecutionMode::Sequential,
            timeout_ms: 30_000,
            status: TaskStatus::Pending,
        }
    }

    #[test]
    fn conservative_defaults() {
        let meta = ToolMetadata::conservative();
        assert!(meta.side_effecting);
        assert_eq!(meta.idempotency, IdempotencyClass::Unknown);
        assert_eq!(meta.notes, None);
        assert_eq!(IdempotencyClass::default(), IdempotencyClass::Unknown);

        let read_only = ToolMetadata::read_only();
        assert!(!read_only.side_effecting);
        assert_eq!(read_only.idempotency, IdempotencyClass::Unknown);
        assert_eq!(read_only.notes, None);

        let custom = ToolMetadata::read_only()
            .with_idempotency(IdempotencyClass::StableKey)
            .with_notes("safe when keyed by request id");
        assert!(!custom.side_effecting);
        assert_eq!(custom.idempotency, IdempotencyClass::StableKey);
        assert_eq!(
            custom.notes.as_deref(),
            Some("safe when keyed by request id")
        );
    }

    #[test]
    fn idempotency_class_serde_uses_snake_case() {
        for (class, text) in [
            (IdempotencyClass::Unknown, "unknown"),
            (IdempotencyClass::None, "none"),
            (IdempotencyClass::StableKey, "stable_key"),
            (IdempotencyClass::SafeRetry, "safe_retry"),
        ] {
            let json = format!("\"{text}\"");
            assert_eq!(serde_json::to_string(&class).unwrap(), json);
            let back: IdempotencyClass = serde_json::from_str(&json).unwrap();
            assert_eq!(back, class);
        }
    }

    #[test]
    fn capabilities_are_explicit_and_object_safe() {
        struct Implicit;
        impl ToolCapabilities for Implicit {}

        struct Explicit;
        impl ToolCapabilities for Explicit {
            fn capabilities(&self) -> ToolMetadata {
                ToolMetadata::read_only().with_idempotency(IdempotencyClass::SafeRetry)
            }
        }

        let expected = ToolMetadata::read_only().with_idempotency(IdempotencyClass::SafeRetry);
        assert_eq!(Implicit.capabilities(), ToolMetadata::conservative());
        assert_eq!(Explicit.capabilities(), expected);

        let object: &dyn ToolCapabilities = &Explicit;
        assert_eq!(object.capabilities(), expected);
    }

    #[test]
    fn key_is_deterministic_and_has_no_secret_payload() {
        let id = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let key = IdempotencyKey::new(id, "op-1", "echo", "execute");
        assert_eq!(key.as_string(), format!("{id}|4|op-1|4|echo|7|execute"));

        let same = IdempotencyKey::new(
            id,
            String::from("op-1"),
            String::from("echo"),
            String::from("execute"),
        );
        assert_eq!(key.as_string(), same.as_string());
        assert_ne!(
            key.as_string(),
            IdempotencyKey::new(id, "op-1", "echo", "recover").as_string()
        );

        // Delimiter-like characters in identifiers cannot create collisions.
        assert_ne!(
            IdempotencyKey::new(id, "a:b", "tool", "s").as_string(),
            IdempotencyKey::new(id, "a", "b:tool", "s").as_string()
        );
        assert_ne!(
            IdempotencyKey::new(id, "a|b", "tool", "s").as_string(),
            IdempotencyKey::new(id, "a", "b|tool", "s").as_string()
        );

        // State-derived keys carry identifiers only, never operation inputs.
        let secret = "SECRET_TOKEN_DO_NOT_LOG";
        let state = ExecutionState::new(
            &task_with_input(json!({ "token": secret })),
            &BTreeMap::new(),
            0,
        );
        let derived = IdempotencyKey::from_operation(&state, "op-1", "execute").unwrap();
        assert_eq!(derived.execution_id, state.execution_id);
        assert_eq!(derived.tool, "echo");
        assert!(!derived.as_string().contains(secret));
        assert!(IdempotencyKey::from_operation(&state, "missing", "execute").is_none());
    }

    #[test]
    fn ledger_tracks_first_duplicate_limit_and_forget() {
        let ledger = IdempotencyLedger::default();
        let key = IdempotencyKey::new(Uuid::new_v4(), "op", "tool", "scope");

        assert_eq!(ledger.attempts(&key), 0);
        assert_eq!(ledger.reserve(&key, 3), IdempotencyDecision::FirstAttempt);
        assert_eq!(ledger.attempts(&key), 1);
        assert_eq!(
            ledger.reserve(&key, 3),
            IdempotencyDecision::Duplicate { attempts: 2 }
        );
        assert_eq!(
            ledger.reserve(&key, 3),
            IdempotencyDecision::Duplicate { attempts: 3 }
        );
        assert_eq!(
            ledger.reserve(&key, 3),
            IdempotencyDecision::LimitReached {
                attempts: 3,
                max_attempts: 3,
            }
        );
        assert_eq!(ledger.attempts(&key), 3, "a refused attempt is not granted");

        ledger.forget(&key);
        assert_eq!(ledger.attempts(&key), 0);
        assert_eq!(ledger.reserve(&key, 3), IdempotencyDecision::FirstAttempt);

        // Other keys are tracked independently.
        let other = IdempotencyKey::new(Uuid::new_v4(), "op", "tool", "scope");
        assert_eq!(ledger.attempts(&other), 0);
        assert_eq!(ledger.reserve(&other, 1), IdempotencyDecision::FirstAttempt);
        assert_eq!(
            ledger.reserve(&other, 1),
            IdempotencyDecision::LimitReached {
                attempts: 1,
                max_attempts: 1,
            }
        );

        // A zero budget never grants an attempt.
        let zero = IdempotencyKey::new(Uuid::new_v4(), "op", "tool", "zero");
        assert_eq!(
            ledger.reserve(&zero, 0),
            IdempotencyDecision::LimitReached {
                attempts: 0,
                max_attempts: 0,
            }
        );
        assert_eq!(ledger.attempts(&zero), 0);
    }

    #[test]
    fn side_effecting_map_defaults_and_explicit_overrides() {
        let mut registry = ToolRegistry::new();
        registry.register(DummyTool { name: "read-tool" }).unwrap();
        registry.register(DummyTool { name: "write-tool" }).unwrap();
        registry
            .register(DummyTool {
                name: "unlisted-tool",
            })
            .unwrap();

        // No declarations at all: everything is conservatively side-effectful.
        let defaults = side_effecting_map(&BTreeMap::new(), &registry);
        assert_eq!(defaults.len(), 3);
        assert!(defaults.values().all(|flag| *flag));

        let mut metadata = BTreeMap::new();
        metadata.insert("read-tool".to_owned(), ToolMetadata::read_only());
        metadata.insert(
            "write-tool".to_owned(),
            ToolMetadata::conservative().with_notes("explicitly side-effectful"),
        );

        let resolved = side_effecting_map(&metadata, &registry);
        assert_eq!(resolved.get("read-tool"), Some(&false));
        assert_eq!(resolved.get("write-tool"), Some(&true));
        assert_eq!(resolved.get("unlisted-tool"), Some(&true));

        // Metadata for an unregistered tool is ignored.
        metadata.insert("ghost-tool".to_owned(), ToolMetadata::read_only());
        let resolved = side_effecting_map(&metadata, &registry);
        assert_eq!(resolved.len(), 3);
        assert!(!resolved.contains_key("ghost-tool"));
    }
}
