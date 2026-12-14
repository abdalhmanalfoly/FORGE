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

/// A set of tools addressable by name.
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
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
