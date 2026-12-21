//! The tool registry: name → tool lookup.
//!
//! ## Rust notes
//!
//! * **Concepts**: trait objects (`dyn Tool`), generics with trait bounds,
//!   `BTreeMap`, `Entry` API, iterators returned as `impl Iterator`.
//! * **Why `Arc<dyn Tool>`**: the scheduler spawns Tokio tasks, which must own
//!   their data (`'static`). Each task needs access to its tool, so the
//!   registry hands out cheap `Arc` clones instead of references. No `Mutex`
//!   is needed because tools are immutable once registered (`&self` methods).
//! * **Why `BTreeMap`**: deterministic iteration order for `forge tools` and
//!   for tests; the tool count is tiny so O(log n) lookup is irrelevant.
//! * **Generic `register<T: Tool + 'static>`**: callers pass a concrete tool
//!   value; the registry erases its type. `'static` means "owns its data", not
//!   "lives forever".

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use forge_core::{ForgeError, Tool};

use crate::capabilities::{ToolCapabilities, ToolMetadata};

/// A set of tools addressable by name.
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    /// Explicit, non-sensitive capability declarations. Missing entries are
    /// treated conservatively (may have side effects, unknown idempotency).
    metadata: BTreeMap<String, ToolMetadata>,
}

impl ToolRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `tool` under its own name.
    ///
    /// # Errors
    /// [`ForgeError::DuplicateTool`] if the name is taken. The existing tool is
    /// left untouched.
    pub fn register<T: Tool + 'static>(&mut self, tool: T) -> Result<(), ForgeError> {
        self.register_arc(Arc::new(tool))
    }

    /// Registers an already shared tool.
    ///
    /// # Errors
    /// See [`register`](Self::register).
    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) -> Result<(), ForgeError> {
        match self.tools.entry(tool.name().to_owned()) {
            Entry::Occupied(entry) => Err(ForgeError::DuplicateTool(entry.key().clone())),
            Entry::Vacant(entry) => {
                entry.insert(tool);
                Ok(())
            }
        }
    }

    /// Registers a tool that explicitly declares its capabilities.
    ///
    /// # Errors
    /// [`ForgeError::DuplicateTool`] if the name is already registered.
    pub fn register_capable<T: Tool + ToolCapabilities + 'static>(
        &mut self,
        tool: T,
    ) -> Result<(), ForgeError> {
        let metadata = tool.capabilities();
        self.register_with_metadata(tool, metadata)
    }

    /// Registers a tool together with explicit capability metadata.
    ///
    /// The declaration is metadata only: it informs conservative recovery
    /// decisions but is never persisted as a secret-bearing tool input.
    ///
    /// # Errors
    /// [`ForgeError::DuplicateTool`] if the name is already registered.
    pub fn register_with_metadata<T: Tool + 'static>(
        &mut self,
        tool: T,
        metadata: ToolMetadata,
    ) -> Result<(), ForgeError> {
        let name = tool.name().to_owned();
        self.register(tool)?;
        self.metadata.insert(name, metadata);
        Ok(())
    }

    /// Registers a shared tool together with explicit capability metadata.
    ///
    /// # Errors
    /// [`ForgeError::DuplicateTool`] if the name is already registered.
    pub fn register_arc_with_metadata(
        &mut self,
        tool: Arc<dyn Tool>,
        metadata: ToolMetadata,
    ) -> Result<(), ForgeError> {
        let name = tool.name().to_owned();
        self.register_arc(tool)?;
        self.metadata.insert(name, metadata);
        Ok(())
    }

    /// Explicit metadata for a tool, if declared.
    pub fn metadata(&self, name: &str) -> Option<&ToolMetadata> {
        self.metadata.get(name)
    }

    /// Iterates over explicit capability declarations in name order.
    pub fn metadata_iter(&self) -> impl Iterator<Item = (&String, &ToolMetadata)> {
        self.metadata.iter()
    }

    /// Side-effect map for state/recovery decisions.
    ///
    /// Tools without explicit metadata default to `true` (may have side
    /// effects). Unknown tools are never considered safe to retry.
    #[must_use]
    pub fn side_effecting_map(&self) -> BTreeMap<String, bool> {
        crate::capabilities::side_effecting_map(&self.metadata, self)
    }

    /// Looks a tool up by name.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// Iterates over tools in name order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.values()
    }

    /// Number of registered tools.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// `true` if no tools are registered.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `dyn Tool` is not `Debug`, so print the names.
        f.debug_list().entries(self.tools.keys()).finish()
    }
}
