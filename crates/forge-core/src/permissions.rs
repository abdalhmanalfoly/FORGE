//! Permissions: what a tool needs and what the runtime has granted.
//!
//! ## Rust notes
//!
//! * **Concepts**: enums, `Copy` types, trait implementations (`Display`,
//!   `FromStr`, `FromIterator`), `const` items, newtype pattern, `serde`
//!   attributes.
//! * **Data structures**: [`PermissionSet`] wraps a `BTreeSet`. A set gives
//!   O(log n) membership tests and no duplicates, and the *ordered* variant
//!   keeps serialized output and error messages deterministic.
//! * **Ownership**: [`Permission`] is `Copy` (a one-byte enum), so it is passed
//!   by value everywhere with no borrowing ceremony.
//! * **Borrowing**: [`PermissionSet::missing`] borrows both the set and the
//!   required slice; nothing is cloned except the (tiny) result list.
//! * **Errors**: parsing a permission from text returns a typed
//!   [`ParsePermissionError`] instead of panicking.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A capability a tool may need.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Read files and list directories inside the workspace.
    FilesystemRead,
    /// Create or modify files inside the workspace.
    FilesystemWrite,
    /// Spawn child processes (subject to the shell allowlist).
    ShellExecution,
}

impl Permission {
    /// Every permission, in a stable order.
    pub const ALL: [Permission; 3] = [
        Permission::FilesystemRead,
        Permission::FilesystemWrite,
        Permission::ShellExecution,
    ];

    /// The stable `snake_case` name used in JSON and on the command line.
    pub const fn as_str(self) -> &'static str {
        match self {
            Permission::FilesystemRead => "filesystem_read",
            Permission::FilesystemWrite => "filesystem_write",
            Permission::ShellExecution => "shell_execution",
        }
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Returned when text is not a known permission name.
#[derive(Debug, Error)]
#[error(
    "unknown permission '{0}' (expected one of: filesystem_read, filesystem_write, shell_execution)"
)]
pub struct ParsePermissionError(String);

impl FromStr for Permission {
    type Err = ParsePermissionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Accept `kebab-case` as a convenience on the command line.
        match s.trim().replace('-', "_").as_str() {
            "filesystem_read" => Ok(Permission::FilesystemRead),
            "filesystem_write" => Ok(Permission::FilesystemWrite),
            "shell_execution" => Ok(Permission::ShellExecution),
            _ => Err(ParsePermissionError(s.to_owned())),
        }
    }
}

/// The set of permissions the runtime has granted.
///
/// The default is deliberately minimal: **read-only filesystem access**.
/// Writing and process execution must be granted explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PermissionSet(BTreeSet<Permission>);

impl Default for PermissionSet {
    fn default() -> Self {
        Self::from_iter([Permission::FilesystemRead])
    }
}

impl FromIterator<Permission> for PermissionSet {
    fn from_iter<I: IntoIterator<Item = Permission>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl PermissionSet {
    /// A set with nothing granted.
    pub fn none() -> Self {
        Self(BTreeSet::new())
    }

    /// Grants one more permission.
    pub fn grant(&mut self, permission: Permission) {
        self.0.insert(permission);
    }

    /// Whether `permission` has been granted.
    pub fn contains(&self, permission: Permission) -> bool {
        self.0.contains(&permission)
    }

    /// Iterates over granted permissions in a stable order.
    pub fn iter(&self) -> impl Iterator<Item = Permission> + '_ {
        self.0.iter().copied()
    }

    /// Returns the subset of `required` that has **not** been granted.
    /// An empty result means the operation is authorised.
    pub fn missing(&self, required: &[Permission]) -> Vec<Permission> {
        required
            .iter()
            .copied()
            .filter(|p| !self.contains(*p))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_read_only() {
        let set = PermissionSet::default();
        assert!(set.contains(Permission::FilesystemRead));
        assert!(!set.contains(Permission::FilesystemWrite));
        assert!(!set.contains(Permission::ShellExecution));
    }

    #[test]
    fn missing_reports_only_ungranted_permissions() {
        let set = PermissionSet::default();
        let missing = set.missing(&[Permission::FilesystemRead, Permission::ShellExecution]);
        assert_eq!(missing, vec![Permission::ShellExecution]);
        assert!(set.missing(&[]).is_empty());
    }

    #[test]
    fn grant_adds_a_permission() {
        let mut set = PermissionSet::none();
        assert!(set.missing(&[Permission::FilesystemWrite]).len() == 1);
        set.grant(Permission::FilesystemWrite);
        assert!(set.contains(Permission::FilesystemWrite));
    }

    #[test]
    fn parses_snake_and_kebab_case() {
        assert_eq!(
            "shell_execution".parse::<Permission>().unwrap(),
            Permission::ShellExecution
        );
        assert_eq!(
            "filesystem-read".parse::<Permission>().unwrap(),
            Permission::FilesystemRead
        );
        assert!("root".parse::<Permission>().is_err());
    }

    #[test]
    fn serializes_as_a_sorted_list_of_snake_case_names() {
        let set: PermissionSet = [Permission::ShellExecution, Permission::FilesystemRead]
            .into_iter()
            .collect();
        let json = serde_json::to_string(&set).unwrap();
        assert_eq!(json, r#"["filesystem_read","shell_execution"]"#);
        let back: PermissionSet = serde_json::from_str(&json).unwrap();
        assert_eq!(back, set);
    }
}
