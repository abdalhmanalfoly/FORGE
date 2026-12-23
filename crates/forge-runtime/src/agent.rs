//! Agent abstraction for V1.5 coordination (deterministic, no LLM).
//!
//! Agents are step executors. They return structured results; they do not mutate
//! shared coordination/session state directly.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use forge_core::{AgentId, AgentRole, AgentSpec, ContextPatch, MessageEnvelope, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub type AgentFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Deterministic input given to an agent for one coordinator step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStepInput {
    pub session_id: SessionId,
    pub step_id: String,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    /// Redacted context snapshot view (metadata only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_entries: Vec<(String, String)>,
    /// Redacted inbox messages visible to this step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inbox: Vec<MessageEnvelope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStepStatus {
    Completed,
    Failed,
    Blocked,
}

/// Structured result returned by an agent. Coordinator validates/applies it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStepResult {
    pub agent_id: AgentId,
    pub step_id: String,
    pub status: AgentStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<MessageEnvelope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_patch: Option<ContextPatch>,
    /// Redacted/coarse failure category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

impl AgentStepResult {
    pub fn completed(agent_id: AgentId, step_id: impl Into<String>, output: Option<Value>) -> Self {
        Self {
            agent_id,
            step_id: step_id.into(),
            status: AgentStepStatus::Completed,
            output,
            messages: Vec::new(),
            context_patch: None,
            error_kind: None,
        }
    }

    pub fn failed(
        agent_id: AgentId,
        step_id: impl Into<String>,
        error_kind: impl Into<String>,
    ) -> Self {
        Self {
            agent_id,
            step_id: step_id.into(),
            status: AgentStepStatus::Failed,
            output: None,
            messages: Vec::new(),
            context_patch: None,
            error_kind: Some(error_kind.into()),
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AgentError {
    #[error("agent execution failed: {kind}")]
    Failed { kind: String },
    #[error("agent input invalid: {kind}")]
    InvalidInput { kind: String },
}

impl AgentError {
    pub fn failed(kind: impl Into<String>) -> Self {
        Self::Failed { kind: kind.into() }
    }
    pub fn invalid_input(kind: impl Into<String>) -> Self {
        Self::InvalidInput { kind: kind.into() }
    }
    pub fn kind(&self) -> &str {
        match self {
            Self::Failed { kind } | Self::InvalidInput { kind } => kind,
        }
    }
}

pub trait Agent: Send + Sync + fmt::Debug {
    fn spec(&self) -> &AgentSpec;
    fn id(&self) -> &AgentId {
        &self.spec().id
    }
    fn role(&self) -> &AgentRole {
        &self.spec().role
    }
    fn run_step(
        &self,
        input: AgentStepInput,
    ) -> AgentFuture<'_, Result<AgentStepResult, AgentError>>;
}
