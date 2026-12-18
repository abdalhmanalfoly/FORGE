//! Append-only execution history (`.forge/history.jsonl`).
//!
//! Records are deliberately **audit metadata only**: task/tool IDs, statuses,
//! durations, timestamps and grants. Tool inputs, outputs and raw error text
//! are never persisted, so history can be read by other tools without
//! becoming a secret store.
//!
//! Concurrency: every append/read takes an advisory whole-file lock via
//! `fs4` (`flock` on Unix, `LockFile` on Windows). Writes are a single append
//! of one JSON line plus a newline. Malformed lines are skipped on read rather
//! than failing the whole listing. Both file size and record count are capped.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use forge_core::{ExecutionMode, ExecutionReport, Permission, PermissionSet, Task, TaskStatus};
use fs4::fs_std::FileExt;
use thiserror::Error;
use uuid::Uuid;

use crate::events;

/// Current on-disk format version. Unknown versions are skipped on read.
pub const HISTORY_VERSION: u32 = 1;
/// Default maximum history file size (5 MiB).
pub const DEFAULT_MAX_HISTORY_BYTES: u64 = 5 * 1024 * 1024;
/// Default maximum number of retained records.
pub const DEFAULT_MAX_HISTORY_RECORDS: usize = 1_000;

/// Problems accessing history. Raw JSON parse errors are *not* fatal: they are
/// counted and skipped by [`HistoryStore::read_all`].
#[derive(Debug, Error)]
pub enum HistoryError {
    #[error("cannot access history at '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot encode history record: {0}")]
    Encode(#[from] serde_json::Error),
}

/// Result of reading a history file.
#[derive(Debug, Clone)]
pub struct HistoryRead {
    /// Records that parsed successfully and have a known version.
    pub records: Vec<HistoryRecord>,
    /// Number of lines skipped because they were malformed or from a future version.
    pub malformed_lines: usize,
}

/// Identity of the task recorded in a history entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HistoryTask {
    /// The task's stable ID.
    pub id: Uuid,
    /// The task's human-readable name.
    pub name: String,
    /// How many operations the task declared.
    pub operation_count: usize,
}

/// Safe per-operation audit data.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HistoryOperation {
    /// Operation ID from the task file.
    pub id: String,
    /// Tool name that was used.
    pub tool: String,
    /// Whether the operation succeeded.
    pub success: bool,
    /// Wall-clock duration in whole milliseconds.
    pub duration_ms: u64,
    /// Number of attempts made by the executor.
    pub attempts: u32,
    /// `true` when the operation was skipped after a dependency failure.
    #[serde(default)]
    pub skipped: bool,
    /// Coarse redacted reason, never raw error text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// One JSONL record. No field contains tool input or output.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HistoryRecord {
    /// Format version; records with an unknown version are skipped on read.
    pub version: u32,
    /// Unique ID of this record (used by `forge replay <id>`).
    pub id: Uuid,
    /// Unix timestamp in seconds when the task finished.
    pub timestamp_unix_secs: u64,
    /// Basic task identity.
    pub task: HistoryTask,
    /// Execution mode requested by the task.
    pub mode: ExecutionMode,
    /// Final task status.
    pub status: TaskStatus,
    /// Total wall-clock duration in whole milliseconds.
    pub total_duration_ms: u64,
    /// Permissions granted for the run (not the permissions each tool required).
    pub granted_permissions: Vec<Permission>,
    /// Safe audit entries for each operation, in task order.
    pub operations: Vec<HistoryOperation>,
    /// Coarse redacted reason for a failed/cancelled task, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

impl HistoryRecord {
    /// Builds a record from a completed execution.
    #[must_use]
    pub fn from_report(task: &Task, report: &ExecutionReport, granted: &PermissionSet) -> Self {
        Self {
            version: HISTORY_VERSION,
            id: Uuid::new_v4(),
            timestamp_unix_secs: now_secs(),
            task: HistoryTask {
                id: report.task_id,
                name: report.task_name.clone(),
                operation_count: task.operations.len(),
            },
            mode: report.mode,
            status: report.status,
            total_duration_ms: millis_u64(report.total_duration_ms),
            granted_permissions: granted.iter().collect(),
            operations: report
                .results
                .iter()
                .map(|r| HistoryOperation {
                    id: r.operation_id.clone(),
                    tool: r.tool.clone(),
                    success: r.success,
                    duration_ms: millis_u64(r.duration_ms),
                    attempts: r.attempts,
                    skipped: r.error.as_deref().is_some_and(|e| e.contains("skipped")),
                    error_kind: r
                        .error
                        .as_deref()
                        .map(events::redact_error)
                        .map(str::to_owned),
                })
                .collect(),
            error_kind: report
                .error
                .as_deref()
                .map(events::redact_error)
                .map(str::to_owned),
        }
    }

    /// Builds a record for a task rejected by pre-flight validation. Nothing
    /// was executed, so no tool results and no raw issues are stored.
    #[must_use]
    pub fn rejected(task: &Task, granted: &PermissionSet) -> Self {
        Self {
            version: HISTORY_VERSION,
            id: Uuid::new_v4(),
            timestamp_unix_secs: now_secs(),
            task: HistoryTask {
                id: task.id,
                name: task.name.clone(),
                operation_count: task.operations.len(),
            },
            mode: task.mode,
            status: TaskStatus::Failed,
            total_duration_ms: 0,
            granted_permissions: granted.iter().collect(),
            operations: Vec::new(),
            error_kind: Some("rejected".to_owned()),
        }
    }
}

/// Converts a millisecond `f64` from a report into a bounded whole number.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn millis_u64(ms: f64) -> u64 {
    if ms.is_finite() && ms > 0.0 {
        ms as u64
    } else {
        0
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Reads and appends records under `.forge/history.jsonl`.
#[derive(Debug, Clone)]
pub struct HistoryStore {
    path: PathBuf,
    max_bytes: u64,
    max_records: usize,
}

impl HistoryStore {
    /// Uses the standard path and retention limits inside `workspace_root`.
    #[must_use]
    pub fn new(workspace_root: &Path) -> Self {
        Self {
            path: workspace_root.join(".forge").join("history.jsonl"),
            max_bytes: DEFAULT_MAX_HISTORY_BYTES,
            max_records: DEFAULT_MAX_HISTORY_RECORDS,
        }
    }

    /// The JSONL file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Overrides retention limits (useful for tests).
    #[must_use]
    pub fn with_limits(mut self, max_bytes: u64, max_records: usize) -> Self {
        self.max_bytes = max_bytes;
        self.max_records = max_records.max(1);
        self
    }

    /// Appends one record. The write is serialized against other processes by
    /// an advisory exclusive lock, then old lines are trimmed if needed.
    ///
    /// # Errors
    /// [`HistoryError::Io`] for filesystem errors, [`HistoryError::Encode`] if
    /// a record cannot be serialized (should not happen for `HistoryRecord`).
    pub fn append(&self, record: &HistoryRecord) -> Result<(), HistoryError> {
        let io = |source| HistoryError::Io {
            path: self.path.clone(),
            source,
        };
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io)?;
            restricted_dir_permissions(parent);
        }
        let line = serde_json::to_string(record)?;
        // Open for read+write (not append): trimming needs `set_len`, which
        // Windows does not allow with append-only access. The advisory lock
        // makes the explicit seek-to-end safe between processes.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // We seek explicitly and trim in place; never truncate on open.
            .truncate(false)
            .open(&self.path)
            .map_err(io)?;
        restricted_file_permissions(&self.path);
        // Call the `fs4` trait explicitly: newer `std::fs::File` has inherent
        // lock methods with the same names, which would raise this crate's MSRV.
        FileExt::lock_exclusive(&file).map_err(io)?;
        let result = (|| {
            file.seek(SeekFrom::End(0)).map_err(io)?;
            writeln!(file, "{line}").map_err(io)?;
            file.flush().map_err(io)?;
            self.trim_locked(&mut file)
        })();
        let _ = FileExt::unlock(&file);
        result
    }

    /// Reads all records, skipping malformed lines and unknown versions.
    ///
    /// A missing file is not an error: it yields an empty history.
    ///
    /// # Errors
    /// [`HistoryError::Io`] for filesystem or lock errors.
    pub fn read_all(&self) -> Result<HistoryRead, HistoryError> {
        let io = |source| HistoryError::Io {
            path: self.path.clone(),
            source,
        };
        if !self.path.exists() {
            return Ok(HistoryRead {
                records: Vec::new(),
                malformed_lines: 0,
            });
        }
        let mut file = File::open(&self.path).map_err(io)?;
        FileExt::lock_shared(&file).map_err(io)?;
        let result = (|| {
            // A single invalid UTF-8 byte must not make the whole history
            // unreadable. Parse raw bytes line-by-line so only that line is
            // counted as malformed.
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(io)?;
            let mut records = Vec::new();
            let mut malformed_lines = 0;
            for raw_line in bytes.split(|b| *b == b'\n') {
                if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                let line = match std::str::from_utf8(raw_line) {
                    Ok(line) => line,
                    Err(_) => {
                        malformed_lines += 1;
                        continue;
                    }
                };
                match serde_json::from_str::<HistoryRecord>(line) {
                    Ok(record) if record.version == HISTORY_VERSION => records.push(record),
                    _ => malformed_lines += 1,
                }
            }
            Ok(HistoryRead {
                records,
                malformed_lines,
            })
        })();
        let _ = FileExt::unlock(&file);
        result
    }

    /// Finds a record by full ID or unique prefix. `None` means not found or
    /// ambiguous; callers should ask for a full UUID to be unambiguous.
    ///
    /// # Errors
    /// [`HistoryError::Io`] if the history file cannot be read.
    pub fn find(&self, id: &str) -> Result<Option<HistoryRecord>, HistoryError> {
        let read = self.read_all()?;
        let needle = id.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        let mut matches = read
            .records
            .into_iter()
            .filter(|r| r.id.to_string().to_ascii_lowercase().starts_with(&needle));
        let first = matches.next();
        if matches.next().is_some() {
            Ok(None)
        } else {
            Ok(first)
        }
    }

    /// Keeps the file within both limits. The caller holds the exclusive lock
    /// and the file is opened for both reading and appending.
    fn trim_locked(&self, file: &mut File) -> Result<(), HistoryError> {
        let io = |source| HistoryError::Io {
            path: self.path.clone(),
            source,
        };
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        // Retention counts raw lines, including malformed/invalid-UTF-8 ones,
        // so trimming never depends on the file being valid UTF-8.
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io)?;
        let lines: Vec<&[u8]> = bytes
            .split(|b| *b == b'\n')
            .filter(|line| !line.iter().all(|b| b.is_ascii_whitespace()))
            .collect();
        let mut start = 0usize;
        if lines.len() > self.max_records {
            start = lines.len() - self.max_records;
        }
        // Trim by bytes from the oldest end until the kept region fits.
        let mut kept = &lines[start..];
        loop {
            let kept_bytes: usize = kept.iter().map(|line| line.len() + 1).sum();
            if kept_bytes as u64 <= self.max_bytes || start >= lines.len() {
                break;
            }
            start += 1;
            kept = &lines[start..];
        }
        if start == 0 && kept.len() == lines.len() {
            return Ok(());
        }
        let mut rewritten = Vec::with_capacity(kept.iter().map(|line| line.len() + 1).sum());
        for line in kept {
            rewritten.extend_from_slice(line);
            rewritten.push(b'\n');
        }
        file.set_len(0).map_err(io)?;
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        file.write_all(&rewritten).map_err(io)?;
        file.flush().map_err(io)?;
        Ok(())
    }
}

#[cfg(unix)]
fn restricted_dir_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restricted_dir_permissions(_path: &Path) {}

#[cfg(unix)]
fn restricted_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restricted_file_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::Operation;
    use serde_json::json;
    use std::thread;
    use std::time::Duration;

    fn task() -> Task {
        Task::new(
            "t",
            vec![
                Operation::new("calculator", json!({"operation":"add","a":1,"b":2})).with_id("op"),
            ],
        )
    }

    fn report(task: &Task) -> ExecutionReport {
        let result = forge_core::ToolResult::success(
            "op",
            "calculator",
            Duration::from_millis(3),
            json!({"result": 3.0}),
        );
        ExecutionReport::new(
            task,
            TaskStatus::Completed,
            1,
            Duration::from_millis(5),
            vec![result],
            None,
        )
    }

    fn store(dir: &Path) -> HistoryStore {
        HistoryStore::new(dir)
    }

    #[test]
    fn append_creates_file_and_read_returns_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let task = task();
        let rec = HistoryRecord::from_report(&task, &report(&task), &PermissionSet::default());
        s.append(&rec).unwrap();
        let read = s.read_all().unwrap();
        assert_eq!(read.malformed_lines, 0);
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.records[0], rec);
        assert!(s.path().exists());
    }

    #[test]
    fn missing_file_is_an_empty_history() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let read = s.read_all().unwrap();
        assert!(read.records.is_empty());
        assert_eq!(read.malformed_lines, 0);
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        fs::create_dir_all(s.path().parent().unwrap()).unwrap();
        fs::write(
            s.path(),
            "not json\n{\"version\":99}\n{\"version\":1,\"bogus\":true}\n",
        )
        .unwrap();
        let read = s.read_all().unwrap();
        assert!(read.records.is_empty());
        assert_eq!(read.malformed_lines, 3);
        // Appending still works after malformed content.
        let task = task();
        s.append(&HistoryRecord::from_report(
            &task,
            &report(&task),
            &PermissionSet::default(),
        ))
        .unwrap();
        assert_eq!(s.read_all().unwrap().records.len(), 1);
    }

    #[test]
    fn invalid_utf8_lines_are_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        fs::create_dir_all(s.path().parent().unwrap()).unwrap();
        let mut content = b"not json\n".to_vec();
        content.extend_from_slice(&[0xff, 0xfe, b'\n']);
        fs::write(s.path(), content).unwrap();

        let read = s.read_all().unwrap();
        assert!(read.records.is_empty());
        assert_eq!(read.malformed_lines, 2);

        // A later append must not fail while trimming a file containing bytes
        // that are not valid UTF-8.
        let task = task();
        s.append(&HistoryRecord::from_report(
            &task,
            &report(&task),
            &PermissionSet::default(),
        ))
        .unwrap();
        let read = s.read_all().unwrap();
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.malformed_lines, 2);
    }

    #[test]
    fn retention_trim_works_with_invalid_utf8_lines() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path()).with_limits(u64::MAX, 1);
        let task = task();
        let rec = HistoryRecord::from_report(&task, &report(&task), &PermissionSet::default());
        fs::create_dir_all(s.path().parent().unwrap()).unwrap();
        let mut content = vec![0xff, b'\n'];
        content.extend_from_slice(serde_json::to_string(&rec).unwrap().as_bytes());
        content.push(b'\n');
        fs::write(s.path(), content).unwrap();

        // This append trims the invalid line while rewriting the retained file.
        s.append(&rec).unwrap();
        let read = s.read_all().unwrap();
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.malformed_lines, 0);
    }

    #[test]
    fn concurrent_appends_keep_every_valid_line() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let task = task();
        let rec = HistoryRecord::from_report(&task, &report(&task), &PermissionSet::default());
        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = s.clone();
            let rec = rec.clone();
            handles.push(thread::spawn(move || s.append(&rec).unwrap()));
        }
        for h in handles {
            h.join().unwrap();
        }
        let read = s.read_all().unwrap();
        assert_eq!(read.records.len(), 8, "malformed={}", read.malformed_lines);
        assert_eq!(read.malformed_lines, 0);
    }

    #[test]
    fn retention_limits_trim_oldest_records() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path()).with_limits(u64::MAX, 3);
        let task = task();
        for _ in 0..5 {
            s.append(&HistoryRecord::from_report(
                &task,
                &report(&task),
                &PermissionSet::default(),
            ))
            .unwrap();
        }
        let read = s.read_all().unwrap();
        assert_eq!(read.records.len(), 3);
    }

    #[test]
    fn history_never_stores_raw_inputs_outputs_or_errors() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let mut task = task();
        task.operations[0].input = json!({"token": "SUPER_SECRET", "a": 1, "b": 2});
        let mut rep = report(&task);
        rep.results[0].output = json!({"secret": "LEAK"});
        rep.results[0].error = Some("token=SUPER_SECRET".into());
        rep.error = Some("API_KEY=hidden".into());
        s.append(&HistoryRecord::from_report(
            &task,
            &rep,
            &PermissionSet::default(),
        ))
        .unwrap();
        let text = fs::read_to_string(s.path()).unwrap();
        assert!(!text.contains("SUPER_SECRET"), "{text}");
        assert!(!text.contains("LEAK"), "{text}");
        assert!(!text.contains("hidden"), "{text}");
    }

    #[test]
    fn find_matches_full_id_and_unique_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let task = task();
        let rec = HistoryRecord::from_report(&task, &report(&task), &PermissionSet::default());
        let full = rec.id.to_string();
        s.append(&rec).unwrap();
        assert_eq!(s.find(&full).unwrap(), Some(rec.clone()));
        assert_eq!(s.find(&full[..8]).unwrap(), Some(rec));
        assert_eq!(s.find("00000000").unwrap(), None);
    }
}
