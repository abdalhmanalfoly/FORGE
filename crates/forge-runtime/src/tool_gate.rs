//! Tool-access policy gate (FORGE-046).
//!
//! Effective permission: `runtime_granted ∩ agent_allowed ∩ tool_constraints`.
//! Runtime ceiling is authoritative; agent/tool constraints can only narrow.

use std::collections::BTreeSet;

use forge_core::{AgentSpec, Permission, PermissionSet};
use serde::{Deserialize, Serialize};

use crate::capabilities::ToolMetadata;

/// Tool-side constraints supplied by coordinator/runtime for a specific dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolConstraints {
    /// When true, side-effecting tools are denied.
    pub read_only_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAccessDecisionKind {
    Allowed,
    PermissionDenied,
    CapabilityDenied,
    ToolConstraintDenied,
    UnknownTool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolAccessDecision {
    pub tool: String,
    pub allowed: bool,
    pub kind: ToolAccessDecisionKind,
    /// Human-safe reason code (no raw tool I/O/secrets).
    pub reason: String,
    /// Effective permissions after intersection (never exceeds runtime grant).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effective_permissions: Vec<Permission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_runtime_permissions: Vec<Permission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_agent_permissions: Vec<Permission>,
}

impl ToolAccessDecision {
    fn deny(
        tool: impl Into<String>,
        kind: ToolAccessDecisionKind,
        reason: impl Into<String>,
        effective_permissions: Vec<Permission>,
        missing_runtime_permissions: Vec<Permission>,
        missing_agent_permissions: Vec<Permission>,
    ) -> Self {
        Self {
            tool: tool.into(),
            allowed: false,
            kind,
            reason: reason.into(),
            effective_permissions,
            missing_runtime_permissions,
            missing_agent_permissions,
        }
    }
}

/// Evaluate access for a tool call. This does NOT execute the tool.
///
/// - `runtime_granted` is the ceiling.
/// - agent is allowed only when it explicitly declares required permission
///   capabilities (permission name) and tool capability (`tool:<name>` or exact tool name).
/// - tool constraints may further deny (e.g. side-effecting tool in read-only step).
/// - unknown tool metadata means deny as unknown/unsafe.
pub fn evaluate_tool_access(
    agent: &AgentSpec,
    runtime_granted: &PermissionSet,
    tool_name: &str,
    required_permissions: &[Permission],
    tool_metadata: Option<&ToolMetadata>,
    constraints: ToolConstraints,
) -> ToolAccessDecision {
    let Some(meta) = tool_metadata else {
        return ToolAccessDecision::deny(
            tool_name,
            ToolAccessDecisionKind::UnknownTool,
            "tool metadata/capability declaration missing",
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
    };

    let required: BTreeSet<Permission> = required_permissions.iter().copied().collect();
    let runtime_missing: Vec<Permission> = required
        .iter()
        .copied()
        .filter(|p| !runtime_granted.contains(*p))
        .collect();
    let agent_allowed_perms = agent_permission_allowlist(agent);
    let missing_agent_permissions: Vec<Permission> = required
        .iter()
        .copied()
        .filter(|p| !agent_allowed_perms.contains(p))
        .collect();

    // effective is intersection over required perms.
    let effective_permissions: Vec<Permission> = required
        .iter()
        .copied()
        .filter(|p| runtime_granted.contains(*p) && agent_allowed_perms.contains(p))
        .collect();

    // tool constraint checks
    if constraints.read_only_only && meta.side_effecting {
        return ToolAccessDecision::deny(
            tool_name,
            ToolAccessDecisionKind::ToolConstraintDenied,
            "side-effecting tool denied by read-only constraint",
            effective_permissions,
            runtime_missing,
            missing_agent_permissions,
        );
    }

    // runtime ceiling / permission denial
    if !runtime_missing.is_empty() {
        return ToolAccessDecision::deny(
            tool_name,
            ToolAccessDecisionKind::PermissionDenied,
            "runtime permission missing",
            effective_permissions,
            runtime_missing,
            missing_agent_permissions,
        );
    }

    // agent capability denial (permission layer)
    if !missing_agent_permissions.is_empty() {
        return ToolAccessDecision::deny(
            tool_name,
            ToolAccessDecisionKind::CapabilityDenied,
            "agent permission capability missing",
            effective_permissions,
            Vec::new(),
            missing_agent_permissions,
        );
    }

    // agent tool-name capability denial
    if !agent_allows_tool_name(agent, tool_name) {
        return ToolAccessDecision::deny(
            tool_name,
            ToolAccessDecisionKind::CapabilityDenied,
            "agent tool capability missing",
            effective_permissions,
            Vec::new(),
            Vec::new(),
        );
    }

    ToolAccessDecision {
        tool: tool_name.to_owned(),
        allowed: true,
        kind: ToolAccessDecisionKind::Allowed,
        reason: "allowed by runtime ∩ agent ∩ tool constraints".to_owned(),
        effective_permissions,
        missing_runtime_permissions: Vec::new(),
        missing_agent_permissions: Vec::new(),
    }
}

fn agent_permission_allowlist(agent: &AgentSpec) -> BTreeSet<Permission> {
    let mut out = BTreeSet::new();
    for cap in &agent.capabilities {
        let s = cap.as_str();
        match s {
            "filesystem_read" | "perm:filesystem_read" => {
                out.insert(Permission::FilesystemRead);
            }
            "filesystem_write" | "perm:filesystem_write" => {
                out.insert(Permission::FilesystemWrite);
            }
            "shell_execution" | "perm:shell_execution" => {
                out.insert(Permission::ShellExecution);
            }
            _ => {}
        }
    }
    out
}

fn agent_allows_tool_name(agent: &AgentSpec, tool_name: &str) -> bool {
    let tool_name = tool_name.trim();
    if tool_name.is_empty() {
        return false;
    }
    agent.capabilities.iter().any(|c| {
        let s = c.as_str();
        s == tool_name || s == format!("tool:{tool_name}") || s == format!("tool.{tool_name}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::{AgentCapability, AgentId, AgentRole};

    fn agent(perms: &[&str], tools: &[&str]) -> AgentSpec {
        let mut caps = BTreeSet::new();
        for p in perms {
            caps.insert(AgentCapability::new(*p).unwrap());
        }
        for t in tools {
            caps.insert(AgentCapability::new(*t).unwrap());
        }
        AgentSpec {
            id: AgentId::new("agent-1").unwrap(),
            name: "Agent".into(),
            role: AgentRole::new("planner").unwrap(),
            capabilities: caps,
            description: None,
        }
    }

    fn runtime(perms: &[Permission]) -> PermissionSet {
        perms.iter().copied().collect()
    }

    #[test]
    fn allows_when_runtime_and_agent_and_tool_constraints_allow() {
        let a = agent(&["filesystem_read"], &["tool:read_file"]);
        let decision = evaluate_tool_access(
            &a,
            &runtime(&[Permission::FilesystemRead]),
            "read_file",
            &[Permission::FilesystemRead],
            Some(&ToolMetadata::read_only()),
            ToolConstraints::default(),
        );
        assert!(decision.allowed);
        assert_eq!(decision.kind, ToolAccessDecisionKind::Allowed);
        assert_eq!(
            decision.effective_permissions,
            vec![Permission::FilesystemRead]
        );
    }

    #[test]
    fn denies_when_runtime_denies_even_if_agent_allows() {
        let a = agent(
            &["filesystem_write", "filesystem_read"],
            &["tool:write_file"],
        );
        let decision = evaluate_tool_access(
            &a,
            &runtime(&[Permission::FilesystemRead]),
            "write_file",
            &[Permission::FilesystemWrite],
            Some(&ToolMetadata::conservative()),
            ToolConstraints::default(),
        );
        assert!(!decision.allowed);
        assert_eq!(decision.kind, ToolAccessDecisionKind::PermissionDenied);
        assert_eq!(
            decision.missing_runtime_permissions,
            vec![Permission::FilesystemWrite]
        );
        // effective never widens runtime
        assert!(decision.effective_permissions.is_empty());
    }

    #[test]
    fn denies_when_agent_denies_even_if_runtime_allows() {
        let a = agent(&["filesystem_read"], &["tool:write_file"]); // missing filesystem_write cap
        let decision = evaluate_tool_access(
            &a,
            &runtime(&[Permission::FilesystemRead, Permission::FilesystemWrite]),
            "write_file",
            &[Permission::FilesystemWrite],
            Some(&ToolMetadata::conservative()),
            ToolConstraints::default(),
        );
        assert!(!decision.allowed);
        assert_eq!(decision.kind, ToolAccessDecisionKind::CapabilityDenied);
        assert_eq!(
            decision.missing_agent_permissions,
            vec![Permission::FilesystemWrite]
        );
        assert!(decision.effective_permissions.is_empty());
    }

    #[test]
    fn denies_side_effecting_tool_by_constraint() {
        let a = agent(&["filesystem_read"], &["tool:read_file"]);
        let decision = evaluate_tool_access(
            &a,
            &runtime(&[Permission::FilesystemRead]),
            "read_file",
            &[Permission::FilesystemRead],
            Some(&ToolMetadata {
                side_effecting: true,
                idempotency: crate::capabilities::IdempotencyClass::Unknown,
                notes: None,
            }),
            ToolConstraints {
                read_only_only: true,
            },
        );
        // metadata is side_effecting by conservative()
        assert!(!decision.allowed);
        assert_eq!(decision.kind, ToolAccessDecisionKind::ToolConstraintDenied);
    }

    #[test]
    fn denies_unknown_tool_metadata() {
        let a = agent(&["filesystem_read"], &["tool:missing"]);
        let decision = evaluate_tool_access(
            &a,
            &runtime(&[Permission::FilesystemRead]),
            "missing",
            &[Permission::FilesystemRead],
            None,
            ToolConstraints::default(),
        );
        assert!(!decision.allowed);
        assert_eq!(decision.kind, ToolAccessDecisionKind::UnknownTool);
    }

    #[test]
    fn denies_when_agent_missing_tool_capability_name() {
        let a = agent(&["filesystem_read"], &["tool:other"]);
        let decision = evaluate_tool_access(
            &a,
            &runtime(&[Permission::FilesystemRead]),
            "read_file",
            &[Permission::FilesystemRead],
            Some(&ToolMetadata::read_only()),
            ToolConstraints::default(),
        );
        assert!(!decision.allowed);
        assert_eq!(decision.kind, ToolAccessDecisionKind::CapabilityDenied);
    }
}
