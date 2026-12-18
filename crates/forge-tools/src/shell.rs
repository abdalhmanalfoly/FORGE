//! The `shell` tool: a **restricted** command executor.
//!
//! > **An allowlist is not a sandbox.** It limits *which programs* can be
//! > started, not what an allowed program does once running. `cargo test`
//! > compiles and runs arbitrary code from the workspace. See `docs/SECURITY.md`.
//!
//! What this module does enforce:
//!
//! * **No shell.** The command string is split on whitespace into
//!   `program + args` and started with `Command::new(program).args(args)`.
//!   No `sh -c`, no quoting, no expansion: `;`, `|`, `&&`, `$()` and `*` are
//!   just literal argument text.
//! * **Deny by default.** [`ShellPolicy::new`] allows nothing. Each allowed
//!   command is a token *prefix*, for example `cargo test` allows
//!   `cargo test --workspace` but not `cargo install ...`, and `ls` allows any
//!   `ls ...`. Matching is exact on the program token, so `/bin/ls` does not
//!   match an `ls` rule.
//! * **Explicit working directory** (the workspace root) and a **cleared
//!   environment** with a short passthrough list.
//! * **stdin is closed**, stdout/stderr are captured and **capped**.
//! * **Timeout**: on expiry the child is killed and reaped.
//!
//! ## Rust notes
//!
//! * **Concepts**: builder-style configuration struct, `std::process::Command`
//!   converted to `tokio::process::Command` with `From`, `tokio::time::timeout`,
//!   `tokio::join!`, generic async reader (`R: AsyncRead + Unpin`), slices and
//!   `split_first` pattern matching.
//! * **Why `std::process::Command` first**: the security-sensitive part (program
//!   + explicit args, env, cwd) is plain `std`; Tokio only adds async waiting.
//! * **Structured concurrency instead of `tokio::spawn`**: waiting on the child
//!   and draining its pipes happen in *one* future via `join!`. If the engine
//!   drops that future (task timeout or cancellation), everything is dropped
//!   with it, and `kill_on_drop(true)` makes sure the child dies too.
//! * **Ownership**: the policy is owned by the tool and only borrowed in `run`;
//!   the child process handle is owned by the `run` future.
//! * **Errors**: spawn failures, timeouts and policy violations each have a
//!   [`ToolError`] variant. A command that *runs* but exits non-zero is **not**
//!   an error: its exit code and output are returned as data.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use forge_core::{Permission, ToolError, TypedTool};
#[cfg(unix)]
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::unistd::Pid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::{debug, warn};

/// Default time limit for one command.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Default cap on captured bytes per stream.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Environment variables passed through to child processes. Everything else
/// (API keys, tokens, ...) is removed.
const ENV_PASSTHROUGH: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
];

/// What the shell tool may run, where, and for how long.
#[derive(Debug, Clone)]
pub struct ShellPolicy {
    working_dir: PathBuf,
    allowed: Vec<Vec<String>>,
    timeout: Duration,
    max_output_bytes: usize,
}

impl ShellPolicy {
    /// A policy that allows **nothing**, running in `working_dir`.
    pub fn new(working_dir: impl Into<PathBuf>) -> Self {
        Self {
            working_dir: working_dir.into(),
            allowed: Vec::new(),
            timeout: DEFAULT_COMMAND_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }

    /// Allows commands that start with the tokens of `prefix`
    /// (e.g. `"cargo test"`). Empty strings are ignored.
    #[must_use]
    pub fn allow(mut self, prefix: &str) -> Self {
        let tokens = tokenize(prefix);
        if !tokens.is_empty() {
            self.allowed.push(tokens);
        }
        self
    }

    /// Sets the per-command timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the per-stream capture limit.
    #[must_use]
    pub fn with_max_output_bytes(mut self, max: usize) -> Self {
        self.max_output_bytes = max;
        self
    }

    /// The directory commands run in.
    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    /// The allowed command prefixes, for display.
    pub fn allowed_prefixes(&self) -> impl Iterator<Item = String> + '_ {
        self.allowed.iter().map(|tokens| tokens.join(" "))
    }

    /// Checks `tokens` against the allowlist.
    ///
    /// # Errors
    /// [`ToolError::CommandNotAllowed`] if the command is empty or matches no rule.
    pub fn check(&self, tokens: &[String]) -> Result<(), ToolError> {
        if tokens.is_empty() {
            return Err(ToolError::CommandNotAllowed("empty command".into()));
        }
        let allowed = self
            .allowed
            .iter()
            .any(|prefix| tokens.starts_with(prefix.as_slice()));
        if allowed {
            Ok(())
        } else {
            Err(ToolError::CommandNotAllowed(tokens.join(" ")))
        }
    }
}

/// Splits on whitespace. There is deliberately no quote handling.
fn tokenize(command: &str) -> Vec<String> {
    command.split_whitespace().map(str::to_owned).collect()
}

/// Input for `shell`: `{"command": "cargo test"}`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellInput {
    /// Program and arguments separated by whitespace (no shell syntax).
    pub command: String,
}

/// Output of `shell`.
#[derive(Debug, Serialize)]
pub struct ShellOutput {
    /// The command that was run.
    pub command: String,
    /// Exit code, or `null` if the process was terminated by a signal.
    pub exit_code: Option<i32>,
    /// `true` if the process exited with status 0.
    pub success: bool,
    /// Captured standard output (lossy UTF-8, possibly truncated).
    pub stdout: String,
    /// Captured standard error (lossy UTF-8, possibly truncated).
    pub stderr: String,
    /// `true` if stdout hit the capture limit.
    pub stdout_truncated: bool,
    /// `true` if stderr hit the capture limit.
    pub stderr_truncated: bool,
}

/// Runs allowlisted commands without a shell.
#[derive(Debug, Clone)]
pub struct ShellTool {
    policy: ShellPolicy,
}

impl ShellTool {
    /// Creates the tool with `policy`.
    pub fn new(policy: ShellPolicy) -> Self {
        Self { policy }
    }

    /// The active policy.
    pub fn policy(&self) -> &ShellPolicy {
        &self.policy
    }
}

struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Best-effort cleanup for a Unix process group. The child is made the leader
/// of a new group with `process_group(0)`, so one `killpg` covers the direct
/// child and any descendants that did not deliberately leave the group.
///
/// The guard is armed only while the child may still be alive. It is disarmed
/// after a normal exit so a recycled PGID can never be signalled later.
#[cfg(unix)]
#[derive(Debug)]
struct ProcessGroupGuard {
    pgid: Option<Pid>,
    armed: bool,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    /// `tokio::process::Child::id()` returns `Option<u32>` on Unix. It is
    /// normally `Some` immediately after spawn; `None` simply leaves the guard
    /// unarmed rather than panicking in a tool.
    fn new(child_pid: Option<u32>) -> Self {
        let pgid = child_pid
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .map(Pid::from_raw);
        Self {
            pgid,
            armed: pgid.is_some(),
        }
    }

    fn kill(&self) -> nix::Result<()> {
        if self.armed {
            if let Some(pgid) = self.pgid {
                return killpg(pgid, Signal::SIGKILL);
            }
        }
        Ok(())
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        // This is the cancellation path: the engine drops the tool future and
        // `kill_on_drop` handles the leader while this handles descendants.
        if self.armed {
            if let Err(error) = self.kill() {
                warn!(error = %error, "failed to kill process group on drop");
            }
        }
    }
}

/// Reads `reader` to the end but keeps at most `cap` bytes. The rest is read
/// and discarded so the child never blocks on a full pipe.
async fn read_capped<R>(reader: Option<R>, cap: usize) -> std::io::Result<Captured>
where
    R: AsyncRead + Unpin,
{
    let mut captured = Captured {
        bytes: Vec::new(),
        truncated: false,
    };
    let Some(mut reader) = reader else {
        return Ok(captured);
    };
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(captured);
        }
        let room = cap.saturating_sub(captured.bytes.len());
        if n <= room {
            captured.bytes.extend_from_slice(&chunk[..n]);
        } else {
            captured.bytes.extend_from_slice(&chunk[..room]);
            captured.truncated = true;
        }
    }
}

impl TypedTool for ShellTool {
    const NAME: &'static str = "shell";
    const DESCRIPTION: &'static str =
        "Runs an allowlisted command without a shell (explicit args, timeout, captured output)";
    const PERMISSIONS: &'static [Permission] = &[Permission::ShellExecution];

    type Input = ShellInput;
    type Output = ShellOutput;

    fn check(&self, input: &ShellInput) -> Result<(), ToolError> {
        if input.command.contains('\0') {
            return Err(ToolError::InvalidInput(
                "command must not contain NUL bytes".into(),
            ));
        }
        self.policy.check(&tokenize(&input.command))
    }

    async fn run(&self, input: ShellInput) -> Result<ShellOutput, ToolError> {
        let tokens = tokenize(&input.command);
        self.policy.check(&tokens)?;
        let Some((program, args)) = tokens.split_first() else {
            return Err(ToolError::CommandNotAllowed("empty command".into()));
        };

        // Build the command with `std`: program and arguments are separate
        // values, never concatenated into a string a shell could re-parse.
        let mut std_command = std::process::Command::new(program);
        std_command
            .args(args)
            .current_dir(&self.policy.working_dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in ENV_PASSTHROUGH {
            if let Some(value) = std::env::var_os(key) {
                std_command.env(key, value);
            }
        }

        // Put the child in its own process group so timeout/cancellation can
        // signal descendants as well as the direct child. This is Unix-only;
        // Windows keeps the previous direct-child behaviour (documented).
        #[cfg(unix)]
        std_command.process_group(0);

        let mut command = tokio::process::Command::from(std_command);
        // If this future is dropped (task timeout, cancellation), kill the child.
        command.kill_on_drop(true);

        debug!(%program, ?args, cwd = %self.policy.working_dir.display(), "spawning command");
        let mut child = command
            .spawn()
            .map_err(|e| ToolError::io(format!("starting '{program}'"), e))?;
        #[cfg(unix)]
        let mut group_guard = ProcessGroupGuard::new(child.id());

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let cap = self.policy.max_output_bytes;
        let limit = self.policy.timeout;

        // Wait for exit and drain both pipes concurrently in one future.
        let outcome = tokio::time::timeout(limit, async {
            tokio::join!(
                child.wait(),
                read_capped(stdout, cap),
                read_capped(stderr, cap)
            )
        })
        .await;

        let (status, out, err) = match outcome {
            Ok((status, out, err)) => {
                let status =
                    status.map_err(|e| ToolError::io(format!("waiting for '{program}'"), e))?;
                let out =
                    out.map_err(|e| ToolError::io(format!("reading stdout of '{program}'"), e))?;
                let err =
                    err.map_err(|e| ToolError::io(format!("reading stderr of '{program}'"), e))?;
                // All pipes reached EOF, so no descendant is holding them open.
                // Only now is it safe to forget the (possibly recycled) PGID.
                #[cfg(unix)]
                group_guard.disarm();
                (status, out, err)
            }
            Err(_elapsed) => {
                warn!(%program, ?limit, "command timed out; killing its process group");
                #[cfg(unix)]
                {
                    if let Err(error) = group_guard.kill() {
                        warn!(%program, error = %error, "failed to kill timed-out process group");
                    }
                }
                // `kill` sends SIGKILL and then waits, so the leader is reaped.
                if let Err(e) = child.kill().await {
                    warn!(%program, error = %e, "failed to kill timed-out command");
                }
                #[cfg(unix)]
                group_guard.disarm();
                return Err(ToolError::CommandTimedOut(limit));
            }
        };

        Ok(ShellOutput {
            command: tokens.join(" "),
            exit_code: status.code(),
            success: status.success(),
            stdout: String::from_utf8_lossy(&out.bytes).into_owned(),
            stderr: String::from_utf8_lossy(&err.bytes).into_owned(),
            stdout_truncated: out.truncated,
            stderr_truncated: err.truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::Tool;
    use serde_json::{Value, json};

    fn tool(policy: ShellPolicy) -> ShellTool {
        ShellTool::new(policy)
    }

    async fn run(tool: &ShellTool, command: &str) -> Result<Value, ToolError> {
        tool.execute(json!({ "command": command })).await
    }

    fn tmp_policy(dir: &tempfile::TempDir) -> ShellPolicy {
        ShellPolicy::new(dir.path())
    }

    // ----- allowlist (pure logic, platform independent) -----

    #[tokio::test]
    async fn default_policy_denies_everything() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir));
        let err = run(&t, "echo hi").await.unwrap_err();
        assert!(matches!(err, ToolError::CommandNotAllowed(_)), "{err}");
    }

    #[test]
    fn allowlist_matches_token_prefixes_only() {
        let policy = ShellPolicy::new(".").allow("cargo test").allow("ls");
        let check = |s: &str| policy.check(&tokenize(s));
        assert!(check("cargo test").is_ok());
        assert!(check("cargo test --workspace").is_ok());
        assert!(check("ls").is_ok());
        assert!(check("ls -la src").is_ok());

        assert!(check("cargo").is_err());
        assert!(check("cargo install ripgrep").is_err());
        assert!(check("cargotest").is_err());
        assert!(check("/bin/ls").is_err(), "program must match exactly");
        assert!(
            check("lsof").is_err(),
            "prefix is per token, not per character"
        );
        assert!(check("rm -rf /").is_err());
        assert!(check("").is_err());
        assert!(check("   ").is_err());
    }

    #[test]
    fn shell_metacharacters_are_not_interpreted() {
        // Only the *program* (and any allowed subcommand tokens) matter. The
        // text after `echo` is just arguments, so `;` has no special meaning
        // (see `arguments_are_literal` for the proof with a real process).
        let policy = ShellPolicy::new(".").allow("echo");
        assert!(policy.check(&tokenize("echo hi ; rm -rf /")).is_ok());
        // Trying to smuggle in a different program does not match the rule.
        assert!(policy.check(&tokenize("sh -c echo")).is_err());
        assert!(policy.check(&tokenize("rm -rf / ; echo")).is_err());
    }

    #[test]
    fn empty_allow_rules_are_ignored() {
        let policy = ShellPolicy::new(".").allow("").allow("   ");
        assert_eq!(policy.allowed_prefixes().count(), 0);
        assert!(policy.check(&tokenize("anything")).is_err());
    }

    #[test]
    fn validate_input_applies_policy_without_running() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("echo"));
        assert!(t.validate_input(&json!({"command": "echo ok"})).is_ok());
        assert!(matches!(
            t.validate_input(&json!({"command": "rm -rf /"})),
            Err(ToolError::CommandNotAllowed(_))
        ));
        assert!(matches!(
            t.validate_input(&json!({"command": "echo \u{0}"})),
            Err(ToolError::InvalidInput(_))
        ));
    }

    #[test]
    fn declares_shell_permission() {
        let t = tool(ShellPolicy::new("."));
        assert_eq!(t.required_permissions(), &[Permission::ShellExecution]);
    }

    // ----- real process execution (Unix) -----

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_an_allowed_command_and_captures_output() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("echo"));
        let out = run(&t, "echo hello world").await.unwrap();
        assert_eq!(out["exit_code"], json!(0));
        assert_eq!(out["success"], json!(true));
        assert_eq!(out["stdout"], json!("hello world\n"));
        assert_eq!(out["stderr"], json!(""));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn arguments_are_literal() {
        // Without a shell, `;` and `$HOME` reach `echo` as plain text.
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("echo"));
        let out = run(&t, "echo a ; echo b $HOME `id`").await.unwrap();
        assert_eq!(out["stdout"], json!("a ; echo b $HOME `id`\n"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_zero_exit_is_returned_as_data() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("false").allow("ls"));
        let out = run(&t, "false").await.unwrap();
        assert_eq!(out["exit_code"], json!(1));
        assert_eq!(out["success"], json!(false));

        let out = run(&t, "ls definitely-not-here").await.unwrap();
        assert_eq!(out["success"], json!(false));
        assert!(!out["stderr"].as_str().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_in_the_configured_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("pwd"));
        let out = run(&t, "pwd").await.unwrap();
        let printed = std::fs::canonicalize(out["stdout"].as_str().unwrap().trim()).unwrap();
        assert_eq!(printed, dir.path().canonicalize().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn environment_is_cleared() {
        // `env` with no arguments prints the child's environment. Variables
        // that are not on the passthrough list (such as Cargo's build
        // variables, set while tests run) must not appear.
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("env"));
        let out = run(&t, "env").await.unwrap();
        let text = out["stdout"].as_str().unwrap();
        assert!(!text.contains("CARGO_PKG_NAME"), "{text}");
        assert!(!text.contains("CARGO_MANIFEST_DIR"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_failure_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("forge-no-such-program-xyz"));
        let err = run(&t, "forge-no-such-program-xyz --flag")
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Io { .. }), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let policy = tmp_policy(&dir)
            .allow("sleep")
            .with_timeout(Duration::from_millis(150));
        let t = tool(policy);
        let started = std::time::Instant::now();
        let err = run(&t, "sleep 30").await.unwrap_err();
        assert!(matches!(err, ToolError::CommandTimedOut(_)), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timeout should return long before the sleep ends"
        );
    }

    /// Is a live process running with exactly this argument list? (Linux: scans `/proc`.)
    #[cfg(target_os = "linux")]
    fn process_exists(args: &[&str]) -> bool {
        let wanted = args.join("\0") + "\0";
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            })
            .any(|entry| {
                std::fs::read(entry.path().join("cmdline")).is_ok_and(|c| c == wanted.as_bytes())
            })
    }

    /// Creates a helper script that starts a uniquely identifiable descendant
    /// and publishes its PID. The shell tool may only run this exact script.
    #[cfg(target_os = "linux")]
    fn descendant_script(dir: &tempfile::TempDir, marker: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join("spawn-descendant.sh");
        let pidfile = dir.path().join("descendant.pid");
        let body = format!(
            "#!/bin/sh\nsleep {marker} &\necho $! > \"{}\"\nwait\n",
            pidfile.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        (script, pidfile)
    }

    #[cfg(target_os = "linux")]
    async fn wait_for_pid(pidfile: &Path) -> u32 {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(pidfile) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    return pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("descendant script did not publish its PID");
    }

    /// `/proc/<pid>` can linger briefly as a zombie; treat that as gone.
    #[cfg(target_os = "linux")]
    fn pid_is_alive(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
            Err(_) => false,
        }
    }

    #[cfg(target_os = "linux")]
    async fn wait_until_gone(pid: u32) -> bool {
        for _ in 0..100 {
            if !pid_is_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = "4245.3";
        let (script, pidfile) = descendant_script(&dir, marker);
        let policy = ShellPolicy::new(dir.path())
            .allow(script.to_string_lossy().as_ref())
            .with_timeout(Duration::from_millis(150));
        let t = tool(policy);
        let command = format!("{} {}", script.display(), pidfile.display());
        let err = run(&t, &command).await.unwrap_err();
        assert!(matches!(err, ToolError::CommandTimedOut(_)), "{err}");
        let pid = wait_for_pid(&pidfile).await;
        assert!(
            wait_until_gone(pid).await,
            "descendant {pid} survived the timeout"
        );
        assert!(
            !process_exists(&["sleep", marker]),
            "descendant command line survived the timeout"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancellation_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = "4246.7";
        let (script, pidfile) = descendant_script(&dir, marker);
        let policy = ShellPolicy::new(dir.path()).allow(script.to_string_lossy().as_ref());
        let t = tool(policy);
        let command = format!("{} {}", script.display(), pidfile.display());
        let spawned = tokio::spawn(async move { run(&t, &command).await });
        let pid = wait_for_pid(&pidfile).await;
        spawned.abort();
        let _ = spawned.await;
        assert!(
            wait_until_gone(pid).await,
            "descendant {pid} survived cancellation"
        );
        assert!(
            !process_exists(&["sleep", marker]),
            "descendant command line survived cancellation"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timed_out_child_process_is_really_killed() {
        // A duration no other process on the machine will use.
        let dir = tempfile::tempdir().unwrap();
        let policy = tmp_policy(&dir)
            .allow("sleep")
            .with_timeout(Duration::from_millis(100));
        let t = tool(policy);
        let err = run(&t, "sleep 4242.1").await.unwrap_err();
        assert!(matches!(err, ToolError::CommandTimedOut(_)), "{err}");
        assert!(
            !process_exists(&["sleep", "4242.1"]),
            "the timed-out child must not survive"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropping_the_operation_kills_the_child_process() {
        // This is what the engine does on a task timeout or Ctrl-C: it drops
        // the tool future. `kill_on_drop` must take the child with it.
        let dir = tempfile::tempdir().unwrap();
        let t = tool(tmp_policy(&dir).allow("sleep"));
        let outcome =
            tokio::time::timeout(Duration::from_millis(150), run(&t, "sleep 4343.2")).await;
        assert!(
            outcome.is_err(),
            "the operation should have been interrupted"
        );

        // Tokio reaps dropped children in the background; allow a moment.
        let mut gone = false;
        for _ in 0..40 {
            if !process_exists(&["sleep", "4343.2"]) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(gone, "the child must be killed when its future is dropped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        // The file holds 21 bytes; the capture limit is 10.
        let policy = tmp_policy(&dir).allow("head").with_max_output_bytes(10);
        std::fs::write(dir.path().join("big.txt"), "0123456789abcdefghij\n").unwrap();
        let t = tool(policy);
        let out = run(&t, "head -c 21 big.txt").await.unwrap();
        assert_eq!(out["stdout"].as_str().unwrap().len(), 10);
        assert_eq!(out["stdout_truncated"], json!(true));
        assert_eq!(out["stderr_truncated"], json!(false));
    }
}
