//! Filesystem tools: `list_files` and `read_file`, confined to a [`Workspace`].
//!
//! ## Security model
//!
//! Every path a caller supplies goes through [`Workspace::resolve`], which
//!
//! 1. accepts relative paths, or absolute paths that already start with the
//!    workspace root (anything else is rejected);
//! 2. resolves `.` and `..` **lexically** and rejects any path that would climb
//!    above the root;
//! 3. walks the remaining components from the root and rejects the path if any
//!    component is a **symbolic link** (symlinks are never followed);
//!
//! the actual read/list/write is then performed relative to a `cap-std`
//! directory handle opened once at the workspace root, so path resolution
//! during the syscall cannot escape that directory even if a component is
//! replaced between validation and use. See `docs/SECURITY.md` for the
//! remaining limits (for example symlinks to files *inside* the root and
//! hard links).
//!
//! ## Rust notes
//!
//! * **Concepts**: `std::path::{Path, PathBuf, Component}`, iterator
//!   pattern-matching on enum variants, `async` filesystem I/O via
//!   `tokio::fs`, `AsyncReadExt::take` for bounded reads.
//! * **Smart pointers**: [`Workspace`] holds `Arc<Path>`. Both tools share one
//!   immutable root, so `Arc` (not `Mutex`) is the right tool: cloning bumps a
//!   counter and nothing is ever mutated.
//! * **Borrowing**: `resolve` borrows the requested `&str` and only allocates
//!   the final `PathBuf`; component names are borrowed `&OsStr` slices of the
//!   input while walking.
//! * **Why async**: directory and file I/O may block on slow disks; `tokio::fs`
//!   keeps the scheduler free to run other operations meanwhile.
//! * **Performance**: `list_files` returns at most [`MAX_LIST_ENTRIES`] entries
//!   and `read_file` at most a bounded number of bytes, so one operation
//!   cannot consume unbounded memory.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use cap_std::time::SystemClock;
use forge_core::{Permission, ToolError, TypedTool};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Maximum number of directory entries `list_files` will return.
pub const MAX_LIST_ENTRIES: usize = 10_000;
/// Default byte limit for `read_file`.
pub const DEFAULT_MAX_READ_BYTES: u64 = 1024 * 1024;
/// Largest limit a caller may request for `read_file`.
pub const HARD_MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

/// The directory tree tools are allowed to touch.
///
/// `root` is kept for stable, display-friendly relative paths. `cap_dir` is a
/// capability handle to the same directory; all actual I/O is relative to it.
#[derive(Clone)]
pub struct Workspace {
    root: Arc<Path>,
    cap_dir: Arc<Dir>,
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// A path that passed the workspace checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath {
    /// Absolute path on disk (root + normalised relative path).
    pub absolute: PathBuf,
    /// Path relative to the workspace root, `/`-separated; `"."` for the root.
    pub relative: String,
}

impl Workspace {
    /// Creates a workspace rooted at `root`. The root is canonicalised once,
    /// so later comparisons never depend on how the caller spelled it.
    ///
    /// # Errors
    /// [`ToolError::Io`] if `root` does not exist; [`ToolError::WrongKind`]
    /// if it is not a directory.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, ToolError> {
        let root = root.as_ref();
        let canonical = root
            .canonicalize()
            .map_err(|e| ToolError::io(format!("opening workspace '{}'", root.display()), e))?;
        if !canonical.is_dir() {
            return Err(ToolError::WrongKind {
                path: root.display().to_string(),
                expected: "directory",
            });
        }
        let cap_dir = Dir::open_ambient_dir(&canonical, ambient_authority()).map_err(|e| {
            ToolError::io(
                format!("opening workspace capability '{}'", root.display()),
                e,
            )
        })?;
        Ok(Self {
            root: Arc::from(canonical),
            cap_dir: Arc::new(cap_dir),
        })
    }

    /// The canonical workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Validates `requested` and maps it to a path inside the workspace.
    /// See the [module docs](self) for the exact rules.
    ///
    /// # Errors
    /// * [`ToolError::PathOutsideWorkspace`]: escapes via `..`, absolute path elsewhere
    /// * [`ToolError::SymlinkNotAllowed`]: a component is a symlink
    /// * [`ToolError::NotFound`]: a component does not exist
    /// * [`ToolError::InvalidInput`]: NUL byte in the path
    pub async fn resolve(&self, requested: &str) -> Result<ResolvedPath, ToolError> {
        if requested.contains('\0') {
            return Err(ToolError::InvalidInput(
                "path must not contain NUL bytes".into(),
            ));
        }
        let outside = || ToolError::PathOutsideWorkspace(requested.to_owned());

        let requested_path = Path::new(requested);
        let relative: &Path = if requested_path.is_absolute() {
            requested_path
                .strip_prefix(&*self.root)
                .map_err(|_| outside())?
        } else {
            requested_path
        };

        // Step 2: lexical normalisation. `parts` is a stack of normal names.
        let mut parts: Vec<&OsStr> = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => parts.push(name),
                Component::CurDir => {}
                Component::ParentDir => {
                    if parts.pop().is_none() {
                        return Err(outside());
                    }
                }
                Component::RootDir | Component::Prefix(_) => return Err(outside()),
            }
        }

        // Step 3: walk from the root; refuse symlinks, report missing parts.
        let mut absolute = self.root.to_path_buf();
        for name in &parts {
            absolute.push(name);
            match tokio::fs::symlink_metadata(&absolute).await {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(ToolError::SymlinkNotAllowed(requested.to_owned()));
                }
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Err(ToolError::NotFound(requested.to_owned()));
                }
                Err(e) => return Err(ToolError::io(format!("inspecting '{requested}'"), e)),
            }
        }

        let relative = if parts.is_empty() {
            ".".to_owned()
        } else {
            parts
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>()
                .join("/")
        };
        Ok(ResolvedPath { absolute, relative })
    }

    /// Resolves a path intended for file creation/write.
    ///
    /// Like [`resolve`], this rejects traversal, outside-root paths, and any
    /// symlink component in existing ancestor directories. The final component
    /// may not exist yet (creation case). If the final component exists, this
    /// method only validates confinement/symlink safety and returns the path;
    /// the caller decides whether overwriting is allowed.
    pub async fn resolve_for_write(&self, requested: &str) -> Result<ResolvedPath, ToolError> {
        if requested.contains('\0') {
            return Err(ToolError::InvalidInput(
                "path must not contain NUL bytes".into(),
            ));
        }
        let outside = || ToolError::PathOutsideWorkspace(requested.to_owned());

        let requested_path = Path::new(requested);
        let relative: &Path = if requested_path.is_absolute() {
            requested_path
                .strip_prefix(&*self.root)
                .map_err(|_| outside())?
        } else {
            requested_path
        };

        let mut parts: Vec<&OsStr> = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => parts.push(name),
                Component::CurDir => {}
                Component::ParentDir => {
                    if parts.pop().is_none() {
                        return Err(outside());
                    }
                }
                Component::RootDir | Component::Prefix(_) => return Err(outside()),
            }
        }

        if parts.is_empty() {
            return Err(ToolError::InvalidInput(
                "path must refer to a file, not the workspace root".into(),
            ));
        }

        let mut absolute = self.root.to_path_buf();
        for (i, name) in parts.iter().enumerate() {
            absolute.push(name);
            let is_last = i + 1 == parts.len();
            match tokio::fs::symlink_metadata(&absolute).await {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(ToolError::SymlinkNotAllowed(requested.to_owned()));
                }
                Ok(meta) => {
                    if !is_last && !meta.is_dir() {
                        return Err(ToolError::WrongKind {
                            path: requested.to_owned(),
                            expected: "directory",
                        });
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    if is_last {
                        // Target may not exist yet; parent must already exist.
                        let parent = absolute.parent().ok_or_else(outside)?;
                        let parent_meta =
                            tokio::fs::symlink_metadata(parent).await.map_err(|pe| {
                                if matches!(
                                    pe.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                                ) {
                                    ToolError::NotFound(requested.to_owned())
                                } else {
                                    ToolError::io(format!("inspecting '{requested}'"), pe)
                                }
                            })?;
                        if parent_meta.file_type().is_symlink() {
                            return Err(ToolError::SymlinkNotAllowed(requested.to_owned()));
                        }
                        if !parent_meta.is_dir() {
                            return Err(ToolError::WrongKind {
                                path: requested.to_owned(),
                                expected: "directory",
                            });
                        }
                        break;
                    }
                    return Err(ToolError::NotFound(requested.to_owned()));
                }
                Err(e) => return Err(ToolError::io(format!("inspecting '{requested}'"), e)),
            }
        }

        let relative = parts
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        Ok(ResolvedPath { absolute, relative })
    }

    /// Reads at most `limit + 1` bytes through the capability handle. The
    /// target is re-checked here, but intermediate components remain subject
    /// to the documented same-root TOCTOU limits.
    pub async fn cap_read_bounded(&self, relative: &str, limit: u64) -> Result<Vec<u8>, ToolError> {
        let dir = Arc::clone(&self.cap_dir);
        let path = relative.to_owned();
        let worker = tokio::task::spawn_blocking(move || {
            let meta = dir.symlink_metadata(&path).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    ToolError::NotFound(path.clone())
                } else {
                    ToolError::io(format!("inspecting '{path}'"), e)
                }
            })?;
            if meta.is_symlink() {
                return Err(ToolError::SymlinkNotAllowed(path));
            }
            if !meta.is_file() {
                return Err(ToolError::WrongKind {
                    path,
                    expected: "file",
                });
            }
            let mut options = cap_std::fs::OpenOptions::new();
            options.read(true);
            let file = dir
                .open_with(&path, &options)
                .map_err(|e| ToolError::io(format!("opening '{path}'"), e))?;
            let mut bytes = Vec::new();
            file.take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|e| ToolError::io(format!("reading '{path}'"), e))?;
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
                return Err(ToolError::FileTooLarge { path, limit });
            }
            Ok(bytes)
        });
        worker.await.map_err(join_error)?
    }

    /// Lists a directory through the capability handle. Each entry's type is
    /// read with `symlink_metadata` from that same directory handle, so
    /// symlinks are reported but never followed.
    pub async fn cap_list(&self, relative: &str) -> Result<(Vec<EntryInfo>, bool), ToolError> {
        let dir = Arc::clone(&self.cap_dir);
        let path = relative.to_owned();
        let worker = tokio::task::spawn_blocking(move || {
            let meta = dir.symlink_metadata(&path).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    ToolError::NotFound(path.clone())
                } else {
                    ToolError::io(format!("inspecting '{path}'"), e)
                }
            })?;
            if !meta.is_dir() {
                return Err(ToolError::WrongKind {
                    path,
                    expected: "directory",
                });
            }
            let listed_dir = dir
                .open_dir(&path)
                .map_err(|e| ToolError::io(format!("opening '{path}'"), e))?;
            let entries = listed_dir
                .read_dir(".")
                .map_err(|e| ToolError::io(format!("listing '{path}'"), e))?;
            let mut listed = Vec::new();
            let mut truncated = false;
            for entry in entries {
                let entry = entry.map_err(|e| ToolError::io(format!("listing '{path}'"), e))?;
                if listed.len() >= MAX_LIST_ENTRIES {
                    truncated = true;
                    break;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let meta = listed_dir
                    .symlink_metadata(entry.file_name())
                    .map_err(|e| ToolError::io(format!("reading metadata in '{path}'"), e))?;
                let kind = if meta.is_symlink() {
                    EntryKind::Symlink
                } else if meta.is_dir() {
                    EntryKind::Directory
                } else if meta.is_file() {
                    EntryKind::File
                } else {
                    EntryKind::Other
                };
                listed.push(EntryInfo {
                    name,
                    kind,
                    size_bytes: meta.len(),
                    modified_unix_secs: meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(SystemClock::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs()),
                });
            }
            listed.sort_by(|a, b| a.name.cmp(&b.name));
            Ok((listed, truncated))
        });
        worker.await.map_err(join_error)?
    }

    /// Writes bytes through the capability handle. Returns `true` when an
    /// existing regular file was explicitly overwritten.
    pub async fn cap_write(
        &self,
        relative: &str,
        bytes: Vec<u8>,
        overwrite: bool,
    ) -> Result<bool, ToolError> {
        let dir = Arc::clone(&self.cap_dir);
        let path = relative.to_owned();
        let worker = tokio::task::spawn_blocking(move || {
            let existing = match dir.symlink_metadata(&path) {
                Ok(meta) => Some(meta),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(ToolError::io(format!("inspecting '{path}'"), e)),
            };
            let overwritten = if let Some(meta) = &existing {
                if meta.is_symlink() {
                    return Err(ToolError::SymlinkNotAllowed(path));
                }
                if !meta.is_file() {
                    return Err(ToolError::WrongKind {
                        path,
                        expected: "file",
                    });
                }
                if !overwrite {
                    return Err(ToolError::AlreadyExists(path));
                }
                true
            } else {
                false
            };

            let mut options = cap_std::fs::OpenOptions::new();
            options.write(true);
            if overwritten {
                options.truncate(true);
            } else {
                options.create_new(true);
            }
            let mut file = dir.open_with(&path, &options).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    ToolError::AlreadyExists(path.clone())
                } else if e.kind() == io::ErrorKind::NotFound {
                    ToolError::NotFound(path.clone())
                } else {
                    ToolError::io(format!("writing '{path}'"), e)
                }
            })?;
            file.write_all(&bytes)
                .and_then(|()| file.flush())
                .map_err(|e| ToolError::io(format!("writing '{path}'"), e))?;
            Ok(overwritten)
        });
        worker.await.map_err(join_error)?
    }
}

fn join_error(error: tokio::task::JoinError) -> ToolError {
    ToolError::io("filesystem worker", io::Error::other(error))
}

// ---------------------------------------------------------------------------
// list_files
// ---------------------------------------------------------------------------

/// Kind of a directory entry. Symlinks are reported, never followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// Regular file.
    File,
    /// Directory.
    Directory,
    /// Symbolic link (not followed).
    Symlink,
    /// Anything else (sockets, devices, ...).
    Other,
}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EntryInfo {
    /// File name (no directory part).
    pub name: String,
    /// File, directory, symlink or other.
    pub kind: EntryKind,
    /// Size in bytes (the link's own size for symlinks).
    pub size_bytes: u64,
    /// Last modification time, seconds since the Unix epoch, if available.
    pub modified_unix_secs: Option<u64>,
}

/// Input for `list_files`: `{"path": "./src"}`. `path` defaults to `"."`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListFilesInput {
    /// Directory to list, relative to the workspace root.
    #[serde(default = "current_dir")]
    pub path: String,
}

fn current_dir() -> String {
    ".".to_owned()
}

/// Output of `list_files`.
#[derive(Debug, Serialize)]
pub struct ListFilesOutput {
    /// The listed directory, relative to the workspace root.
    pub path: String,
    /// Entries sorted by name.
    pub entries: Vec<EntryInfo>,
    /// `true` if the directory had more than [`MAX_LIST_ENTRIES`] entries.
    pub truncated: bool,
}

/// Lists a directory inside the workspace.
#[derive(Debug, Clone)]
pub struct ListFilesTool {
    workspace: Workspace,
}

impl ListFilesTool {
    /// Creates the tool for `workspace`.
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

impl TypedTool for ListFilesTool {
    const NAME: &'static str = "list_files";
    const DESCRIPTION: &'static str =
        "Lists the entries of a directory inside the workspace (symlinks are not followed)";
    const PERMISSIONS: &'static [Permission] = &[Permission::FilesystemRead];

    type Input = ListFilesInput;
    type Output = ListFilesOutput;

    async fn run(&self, input: ListFilesInput) -> Result<ListFilesOutput, ToolError> {
        let resolved = self.workspace.resolve(&input.path).await?;
        let (entries, truncated) = self.workspace.cap_list(&resolved.relative).await?;
        Ok(ListFilesOutput {
            path: resolved.relative,
            entries,
            truncated,
        })
    }
}

// ---------------------------------------------------------------------------
// read_file
// ---------------------------------------------------------------------------

/// Input for `read_file`: `{"path": "README.md"}`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileInput {
    /// File to read, relative to the workspace root.
    pub path: String,
    /// Byte limit (default 1 MiB, at most 16 MiB).
    #[serde(default)]
    pub max_bytes: Option<u64>,
}

/// Output of `read_file`.
#[derive(Debug, Serialize)]
pub struct ReadFileOutput {
    /// The file, relative to the workspace root.
    pub path: String,
    /// Size of the content in bytes.
    pub size_bytes: usize,
    /// The UTF-8 text.
    pub content: String,
}

/// Reads a UTF-8 text file inside the workspace.
#[derive(Debug, Clone)]
pub struct ReadFileTool {
    workspace: Workspace,
}

impl ReadFileTool {
    /// Creates the tool for `workspace`.
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

impl TypedTool for ReadFileTool {
    const NAME: &'static str = "read_file";
    const DESCRIPTION: &'static str =
        "Reads a UTF-8 text file inside the workspace (size-limited, symlinks are not followed)";
    const PERMISSIONS: &'static [Permission] = &[Permission::FilesystemRead];

    type Input = ReadFileInput;
    type Output = ReadFileOutput;

    async fn run(&self, input: ReadFileInput) -> Result<ReadFileOutput, ToolError> {
        let requested = input.path.clone();
        let resolved = self.workspace.resolve(&requested).await?;
        let limit = input
            .max_bytes
            .unwrap_or(DEFAULT_MAX_READ_BYTES)
            .min(HARD_MAX_READ_BYTES);
        let bytes = self
            .workspace
            .cap_read_bounded(&resolved.relative, limit)
            .await?;
        let size_bytes = bytes.len();
        let content = String::from_utf8(bytes).map_err(|_| ToolError::InvalidUtf8(requested))?;

        Ok(ReadFileOutput {
            path: resolved.relative,
            size_bytes,
            content,
        })
    }
}

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

/// Input for `write_file`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteFileInput {
    /// File path to create/write, relative to the workspace root.
    pub path: String,
    /// UTF-8 text content to write.
    pub content: String,
    /// When true, replace an existing regular file. Defaults to false.
    #[serde(default)]
    pub overwrite: bool,
}

/// Output of `write_file`.
#[derive(Debug, Serialize)]
pub struct WriteFileOutput {
    /// The file path, relative to the workspace root.
    pub path: String,
    /// Number of bytes written.
    pub bytes_written: usize,
    /// Whether an existing file was overwritten.
    pub overwritten: bool,
}

/// Creates or overwrites a UTF-8 text file inside the workspace.
#[derive(Debug, Clone)]
pub struct WriteFileTool {
    workspace: Workspace,
}

impl WriteFileTool {
    /// Creates the tool for `workspace`.
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

impl TypedTool for WriteFileTool {
    const NAME: &'static str = "write_file";
    const DESCRIPTION: &'static str = "Writes a UTF-8 text file inside the workspace (create_new by default; explicit overwrite only)";
    const PERMISSIONS: &'static [Permission] = &[Permission::FilesystemWrite];

    type Input = WriteFileInput;
    type Output = WriteFileOutput;

    async fn run(&self, input: WriteFileInput) -> Result<WriteFileOutput, ToolError> {
        let requested = input.path.clone();
        let resolved = self.workspace.resolve_for_write(&requested).await?;
        let bytes = input.content.into_bytes();
        let bytes_written = bytes.len();
        let overwritten = self
            .workspace
            .cap_write(&resolved.relative, bytes, input.overwrite)
            .await?;

        Ok(WriteFileOutput {
            path: resolved.relative,
            bytes_written,
            overwritten,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::Tool;
    use serde_json::{Value, json};
    use std::fs;
    use tempfile::TempDir;

    /// Builds a workspace:
    /// ```text
    /// root/
    ///   README.md        "hello\n"
    ///   binary.bin       invalid UTF-8
    ///   src/main.rs      "fn main() {}\n"
    ///   src/nested/      (empty dir)
    /// ```
    /// plus a sibling `outside/secret.txt` that must never be reachable.
    struct Fixture {
        _guard: TempDir,
        workspace: Workspace,
        outside_dir: PathBuf,
    }

    fn fixture() -> Fixture {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        let outside = guard.path().join("outside");
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("README.md"), "hello\n").unwrap();
        fs::write(root.join("binary.bin"), [0xff, 0xfe, 0xfd]).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(outside.join("secret.txt"), "top secret").unwrap();
        let workspace = Workspace::new(&root).unwrap();
        Fixture {
            _guard: guard,
            workspace,
            outside_dir: outside,
        }
    }

    async fn list(f: &Fixture, path: &str) -> Result<Value, ToolError> {
        ListFilesTool::new(f.workspace.clone())
            .execute(json!({ "path": path }))
            .await
    }

    async fn read(f: &Fixture, input: Value) -> Result<Value, ToolError> {
        ReadFileTool::new(f.workspace.clone()).execute(input).await
    }

    // ----- list_files -----

    #[tokio::test]
    async fn lists_directory_entries_sorted_with_metadata() {
        let f = fixture();
        let out = list(&f, ".").await.unwrap();
        assert_eq!(out["path"], json!("."));
        assert_eq!(out["truncated"], json!(false));
        let entries = out["entries"].as_array().unwrap();
        let names: Vec<_> = entries
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["README.md", "binary.bin", "src"]);
        assert_eq!(entries[0]["kind"], json!("file"));
        assert_eq!(entries[0]["size_bytes"], json!(6));
        assert_eq!(entries[2]["kind"], json!("directory"));
        assert!(entries[0]["modified_unix_secs"].is_u64());
    }

    #[tokio::test]
    async fn lists_nested_directories_and_accepts_dot_slash() {
        let f = fixture();
        let out = list(&f, "./src").await.unwrap();
        assert_eq!(out["path"], json!("src"));
        let names: Vec<_> = out["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["main.rs", "nested"]);
    }

    #[tokio::test]
    async fn path_defaults_to_workspace_root() {
        let f = fixture();
        let out = ListFilesTool::new(f.workspace.clone())
            .execute(Value::Null)
            .await
            .unwrap();
        assert_eq!(out["path"], json!("."));
    }

    #[tokio::test]
    async fn listing_a_file_or_missing_path_fails() {
        let f = fixture();
        assert!(matches!(
            list(&f, "README.md").await.unwrap_err(),
            ToolError::WrongKind {
                expected: "directory",
                ..
            }
        ));
        assert!(matches!(
            list(&f, "nope").await.unwrap_err(),
            ToolError::NotFound(_)
        ));
    }

    // ----- read_file -----

    #[tokio::test]
    async fn reads_a_utf8_file() {
        let f = fixture();
        let out = read(&f, json!({"path": "README.md"})).await.unwrap();
        assert_eq!(out["content"], json!("hello\n"));
        assert_eq!(out["size_bytes"], json!(6));
        assert_eq!(out["path"], json!("README.md"));
        let out = read(&f, json!({"path": "src/main.rs"})).await.unwrap();
        assert_eq!(out["content"], json!("fn main() {}\n"));
    }

    #[tokio::test]
    async fn missing_file_is_not_found() {
        let f = fixture();
        let err = read(&f, json!({"path": "missing.txt"})).await.unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)), "{err}");
    }

    #[tokio::test]
    async fn reading_a_directory_fails() {
        let f = fixture();
        let err = read(&f, json!({"path": "src"})).await.unwrap_err();
        assert!(
            matches!(
                err,
                ToolError::WrongKind {
                    expected: "file",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn invalid_utf8_is_reported() {
        let f = fixture();
        let err = read(&f, json!({"path": "binary.bin"})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidUtf8(_)), "{err}");
    }

    #[tokio::test]
    async fn size_limit_is_enforced() {
        let f = fixture();
        let err = read(&f, json!({"path": "README.md", "max_bytes": 5}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::FileTooLarge { limit: 5, .. }),
            "{err}"
        );
        // Exactly at the limit is fine.
        read(&f, json!({"path": "README.md", "max_bytes": 6}))
            .await
            .unwrap();
    }

    // ----- invalid paths and traversal -----

    #[tokio::test]
    async fn invalid_paths_are_rejected() {
        let f = fixture();
        let err = read(&f, json!({"path": "a\0b"})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
        // Missing field / wrong type.
        assert!(matches!(
            read(&f, json!({})).await.unwrap_err(),
            ToolError::InvalidInput(_)
        ));
        assert!(matches!(
            read(&f, json!({"path": 42})).await.unwrap_err(),
            ToolError::InvalidInput(_)
        ));
    }

    #[tokio::test]
    async fn parent_directory_traversal_is_rejected() {
        let f = fixture();
        for path in [
            "../outside/secret.txt",
            "src/../../outside/secret.txt",
            "..",
            "./../outside",
            "src/nested/../../../outside/secret.txt",
        ] {
            let err = read(&f, json!({ "path": path })).await.unwrap_err();
            assert!(
                matches!(err, ToolError::PathOutsideWorkspace(_)),
                "{path}: {err}"
            );
            let err = list(&f, path).await.unwrap_err();
            assert!(
                matches!(err, ToolError::PathOutsideWorkspace(_)),
                "{path}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn dotdot_that_stays_inside_the_workspace_is_allowed() {
        let f = fixture();
        let out = read(&f, json!({"path": "src/../README.md"})).await.unwrap();
        assert_eq!(out["content"], json!("hello\n"));
    }

    #[tokio::test]
    async fn absolute_paths_outside_the_workspace_are_rejected() {
        let f = fixture();
        let secret = f.outside_dir.join("secret.txt");
        let err = read(&f, json!({"path": secret.to_str().unwrap()}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PathOutsideWorkspace(_)), "{err}");
        let err = read(&f, json!({"path": "/etc/passwd"})).await.unwrap_err();
        assert!(matches!(err, ToolError::PathOutsideWorkspace(_)), "{err}");
    }

    #[tokio::test]
    async fn absolute_paths_inside_the_workspace_are_allowed() {
        let f = fixture();
        let inside = f.workspace.root().join("README.md");
        let out = read(&f, json!({"path": inside.to_str().unwrap()}))
            .await
            .unwrap();
        assert_eq!(out["path"], json!("README.md"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_are_not_followed() {
        use std::os::unix::fs::symlink;
        let f = fixture();
        let root = f.workspace.root();
        symlink(f.outside_dir.join("secret.txt"), root.join("escape.txt")).unwrap();
        symlink(&f.outside_dir, root.join("escape_dir")).unwrap();
        symlink(root.join("README.md"), root.join("inside_link.md")).unwrap();

        // A link to a file outside, a link to a directory outside, and a link
        // that stays inside: none are followed.
        for path in [
            "escape.txt",
            "escape_dir/secret.txt",
            "escape_dir",
            "inside_link.md",
        ] {
            let err = read(&f, json!({ "path": path })).await.unwrap_err();
            assert!(
                matches!(err, ToolError::SymlinkNotAllowed(_)),
                "{path}: {err}"
            );
        }
        let err = list(&f, "escape_dir").await.unwrap_err();
        assert!(matches!(err, ToolError::SymlinkNotAllowed(_)), "{err}");

        // Listing reports symlinks as symlinks without following them.
        let out = list(&f, ".").await.unwrap();
        let kinds: Vec<_> = out["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["name"].as_str().unwrap().contains("escape"))
            .map(|e| e["kind"].clone())
            .collect();
        assert_eq!(kinds, [json!("symlink"), json!("symlink")]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capability_helpers_reject_symlinks_at_the_open_step() {
        // The helper re-checks the target through the directory handle even
        // when a caller already produced a `ResolvedPath`. This covers a final
        // component replaced between validation and the actual open; an
        // intermediate component swap remains a documented residual race.
        use std::os::unix::fs::symlink;
        let f = fixture();
        symlink(
            f.outside_dir.join("secret.txt"),
            f.workspace.root().join("escape.txt"),
        )
        .unwrap();

        let err = f
            .workspace
            .cap_read_bounded("escape.txt", 1024)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::SymlinkNotAllowed(_)), "{err}");

        let err = f
            .workspace
            .cap_write("escape.txt", b"x".to_vec(), true)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::SymlinkNotAllowed(_)), "{err}");
        assert_eq!(
            std::fs::read_to_string(f.outside_dir.join("secret.txt")).unwrap(),
            "top secret"
        );
    }

    #[test]
    fn workspace_requires_an_existing_directory() {
        let f = fixture();
        assert!(matches!(
            Workspace::new(f.workspace.root().join("does-not-exist")).unwrap_err(),
            ToolError::Io { .. }
        ));
        assert!(matches!(
            Workspace::new(f.workspace.root().join("README.md")).unwrap_err(),
            ToolError::WrongKind { .. }
        ));
    }

    #[test]
    fn tools_declare_filesystem_read() {
        let f = fixture();
        let tool = ReadFileTool::new(f.workspace.clone());
        assert_eq!(tool.required_permissions(), &[Permission::FilesystemRead]);
        let tool = ListFilesTool::new(f.workspace);
        assert_eq!(tool.required_permissions(), &[Permission::FilesystemRead]);
    }

    // ----- write_file -----

    async fn write(f: &Fixture, input: Value) -> Result<Value, ToolError> {
        WriteFileTool::new(f.workspace.clone()).execute(input).await
    }

    #[tokio::test]
    async fn write_file_creates_new_file() {
        let f = fixture();
        let err = write(&f, json!({"path":"notes/hello.txt","content":"hi"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)));
        std::fs::create_dir_all(f.workspace.root().join("notes")).unwrap();
        let out = write(&f, json!({"path":"notes/hello.txt","content":"hi"}))
            .await
            .unwrap();
        assert_eq!(out["path"], json!("notes/hello.txt"));
        assert_eq!(out["bytes_written"], json!(2));
        assert_eq!(out["overwritten"], json!(false));
        assert_eq!(
            std::fs::read_to_string(f.workspace.root().join("notes/hello.txt")).unwrap(),
            "hi"
        );
    }

    #[tokio::test]
    async fn write_file_rejects_existing_file_without_overwrite() {
        let f = fixture();
        let err = write(&f, json!({"path":"README.md","content":"new"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::AlreadyExists(_)), "{err}");
        assert_eq!(
            std::fs::read_to_string(f.workspace.root().join("README.md")).unwrap(),
            "hello\n"
        );
    }

    #[tokio::test]
    async fn write_file_overwrites_only_when_explicit() {
        let f = fixture();
        let out = write(
            &f,
            json!({"path":"README.md","content":"new","overwrite":true}),
        )
        .await
        .unwrap();
        assert_eq!(out["overwritten"], json!(true));
        assert_eq!(
            std::fs::read_to_string(f.workspace.root().join("README.md")).unwrap(),
            "new"
        );
    }

    #[tokio::test]
    async fn write_file_rejects_missing_parent_and_traversal() {
        let f = fixture();
        let err = write(&f, json!({"path":"missing/file.txt","content":"x"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)), "{err}");
        let err = write(&f, json!({"path":"../escape.txt","content":"x"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PathOutsideWorkspace(_)), "{err}");
    }

    #[tokio::test]
    async fn write_file_rejects_absolute_paths_outside_workspace() {
        let f = fixture();
        let outside = f.outside_dir.join("pwn.txt");
        let err = write(
            &f,
            json!({"path": outside.to_string_lossy(), "content":"x"}),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ToolError::PathOutsideWorkspace(_)), "{err}");
        assert!(!outside.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_file_rejects_symlink_parent_and_symlink_target() {
        use std::os::unix::fs::symlink;
        let f = fixture();
        symlink(&f.outside_dir, f.workspace.root().join("outlink")).unwrap();
        let err = write(&f, json!({"path":"outlink/new.txt","content":"x"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::SymlinkNotAllowed(_)), "{err}");
        assert!(!f.outside_dir.join("new.txt").exists());

        let target = f.workspace.root().join("README.md");
        symlink(&target, f.workspace.root().join("link.txt")).unwrap();
        let err = write(
            &f,
            json!({"path":"link.txt","content":"x","overwrite":true}),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ToolError::SymlinkNotAllowed(_)), "{err}");
    }

    #[tokio::test]
    async fn write_file_allows_empty_content() {
        let f = fixture();
        let out = write(&f, json!({"path":"empty.txt","content":""}))
            .await
            .unwrap();
        assert_eq!(out["bytes_written"], json!(0));
        assert_eq!(
            std::fs::read_to_string(f.workspace.root().join("empty.txt")).unwrap(),
            ""
        );
    }

    #[tokio::test]
    async fn write_file_declares_permission_and_rejects_bad_input() {
        let f = fixture();
        let tool = WriteFileTool::new(f.workspace.clone());
        assert_eq!(tool.name(), "write_file");
        assert_eq!(tool.required_permissions(), &[Permission::FilesystemWrite]);
        let err = tool.execute(json!({"path":"x.txt"})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
    }
}
