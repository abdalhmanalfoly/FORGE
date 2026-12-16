//! End-to-end tests: run the real `forge` binary.
//!
//! Filesystem-sensitive tests use a temporary workspace so they never depend on
//! the developer's machine; only the sample-task tests use the repository
//! itself (that is what the sample is for).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn forge(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .output()
        .expect("failed to start forge")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("terminated by signal")
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}):\n{}", stdout(output)))
}

fn sample_path() -> String {
    repo_root()
        .join("examples/sample_task.json")
        .display()
        .to_string()
}

fn root_arg() -> String {
    repo_root().display().to_string()
}

/// Writes a task file into `dir` and returns its path.
fn write_task(dir: &tempfile::TempDir, body: &str) -> String {
    let path = dir.path().join("task.json");
    std::fs::write(&path, body).unwrap();
    path.display().to_string()
}

#[test]
fn help_lists_the_commands() {
    let out = forge(&["--help"]);
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    for word in [
        "tools",
        "run",
        "inspect",
        "version",
        "--workspace",
        "--grant",
    ] {
        assert!(text.contains(word), "missing '{word}' in:\n{text}");
    }
}

#[test]
fn version_command_and_flag_agree() {
    let out = forge(&["version"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains(env!("CARGO_PKG_VERSION")));

    let out = forge(&["--version"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains(env!("CARGO_PKG_VERSION")));

    let out = forge(&["version", "--format", "json"]);
    assert_eq!(json(&out)["name"], "forge");
}

#[test]
fn tools_lists_every_tool_with_permissions() {
    let out = forge(&["tools"]);
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    for name in [
        "calculator",
        "list_files",
        "read_file",
        "write_file",
        "shell",
    ] {
        assert!(text.contains(name), "{text}");
    }
    assert!(text.contains("filesystem_read"), "{text}");
    assert!(text.contains("filesystem_write"), "{text}");
    assert!(text.contains("shell_execution"), "{text}");
    assert!(
        text.contains("Granted permissions: filesystem_read"),
        "{text}"
    );
}

#[test]
fn tools_json_reports_what_is_granted() {
    let value = json(&forge(&["tools", "--format", "json"]));
    let tools = value["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 5);
    let shell = tools.iter().find(|t| t["name"] == "shell").unwrap();
    assert_eq!(shell["granted"], false);
    let calc = tools.iter().find(|t| t["name"] == "calculator").unwrap();
    assert_eq!(calc["granted"], true);
    let write = tools.iter().find(|t| t["name"] == "write_file").unwrap();
    assert_eq!(write["granted"], false);
    assert_eq!(write["required_permissions"][0], "filesystem_write");

    let value = json(&forge(&[
        "tools",
        "--format",
        "json",
        "--grant",
        "shell_execution",
    ]));
    let shell = value["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "shell")
        .unwrap()
        .clone();
    assert_eq!(shell["granted"], true);
}

#[test]
fn inspect_accepts_the_sample_without_running_it() {
    let out = forge(&["--workspace", &root_arg(), "inspect", &sample_path()]);
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("valid"), "{}", stdout(&out));

    let value = json(&forge(&[
        "--workspace",
        &root_arg(),
        "--format",
        "json",
        "inspect",
        &sample_path(),
    ]));
    assert_eq!(value["valid"], true);
    assert_eq!(value["task"]["operations"].as_array().unwrap().len(), 3);
}

#[test]
fn inspect_reports_every_problem_and_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let task = write_task(
        &dir,
        r#"{"name":"bad","operations":[
            {"tool":"nope"},
            {"tool":"calculator","input":{"operation":"add","a":1}},
            {"tool":"shell","input":{"command":"ls"}}
        ]}"#,
    );
    let ws = dir.path().display().to_string();
    let out = forge(&["--workspace", &ws, "inspect", &task]);
    assert_eq!(code(&out), 1);
    let text = stdout(&out);
    assert!(text.contains("unknown tool 'nope'"), "{text}");
    assert!(text.contains("invalid input"), "{text}");
    assert!(text.contains("shell_execution"), "{text}");
}

#[test]
fn run_executes_the_sample_task_and_prints_a_report() {
    let out = forge(&["--workspace", &root_arg(), "run", &sample_path()]);
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    let text = stdout(&out);
    for needle in [
        "Status    completed",
        "list-workspace",
        "multiply",
        "read-readme",
        "Summary: 3 succeeded, 0 failed",
    ] {
        assert!(text.contains(needle), "missing '{needle}' in:\n{text}");
    }
}

#[test]
fn run_json_produces_the_final_execution_report() {
    let out = forge(&[
        "--workspace",
        &root_arg(),
        "--format",
        "json",
        "run",
        &sample_path(),
    ]);
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    let report = json(&out);
    assert_eq!(report["status"], "completed");
    assert_eq!(report["mode"], "concurrent");
    assert_eq!(report["summary"]["total"], 3);
    assert_eq!(report["summary"]["succeeded"], 3);
    assert!(report["total_duration_ms"].is_f64());

    let results = report["results"].as_array().unwrap();
    assert_eq!(results[0]["tool"], "list_files");
    assert_eq!(results[1]["output"]["result"], 50.0);
    let readme = results[2]["output"]["content"].as_str().unwrap();
    assert!(readme.contains("FORGE MINI"));
    let names: Vec<_> = results[0]["output"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"README.md") && names.contains(&"crates"),
        "{names:?}"
    );
}

#[test]
fn shell_is_refused_unless_granted() {
    let dir = tempfile::tempdir().unwrap();
    let task = write_task(
        &dir,
        r#"{"name":"sh","operations":[{"tool":"shell","input":{"command":"cargo --version"}}]}"#,
    );
    let ws = dir.path().display().to_string();

    // Not granted: rejected before anything runs.
    let out = forge(&[
        "--workspace",
        &ws,
        "--allow-command",
        "cargo --version",
        "run",
        &task,
    ]);
    assert_eq!(code(&out), 1);
    assert!(
        stdout(&out).contains("rejected before execution"),
        "{}",
        stdout(&out)
    );
    assert!(stdout(&out).contains("shell_execution"), "{}", stdout(&out));

    // Granted but not allowlisted: the policy rejects the command.
    let out = forge(&[
        "--workspace",
        &ws,
        "--grant",
        "shell_execution",
        "run",
        &task,
    ]);
    assert_eq!(code(&out), 1);
    assert!(
        stdout(&out).contains("command not allowed by policy"),
        "{}",
        stdout(&out)
    );
}

#[cfg(unix)]
#[test]
fn shell_runs_when_granted_and_allowlisted() {
    let dir = tempfile::tempdir().unwrap();
    let task = write_task(
        &dir,
        r#"{"name":"sh","operations":[{"tool":"shell","input":{"command":"cargo --version"}}]}"#,
    );
    let ws = dir.path().display().to_string();
    let out = forge(&[
        "--workspace",
        &ws,
        "--format",
        "json",
        "--grant",
        "shell_execution",
        "--allow-command",
        "cargo --version",
        "run",
        &task,
    ]);
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    let report = json(&out);
    let result = &report["results"][0];
    assert_eq!(result["success"], true);
    assert_eq!(result["output"]["exit_code"], 0);
    assert!(
        result["output"]["stdout"]
            .as_str()
            .unwrap()
            .starts_with("cargo ")
    );
}

#[test]
fn path_traversal_in_a_task_is_reported_as_a_failed_operation() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir(&ws).unwrap();
    std::fs::write(dir.path().join("secret.txt"), "secret").unwrap();
    let task = write_task(
        &dir,
        r#"{"name":"escape","operations":[
            {"id":"up","tool":"read_file","input":{"path":"../secret.txt"}}
        ]}"#,
    );
    let out = forge(&[
        "--workspace",
        &ws.display().to_string(),
        "--format",
        "json",
        "run",
        &task,
    ]);
    assert_eq!(code(&out), 1);
    let report = json(&out);
    assert_eq!(report["status"], "failed");
    let error = report["results"][0]["error"].as_str().unwrap();
    assert!(error.contains("outside the workspace"), "{error}");
    assert!(
        !stdout(&out).contains("secret\""),
        "file contents must not leak"
    );
}

#[test]
fn failed_operation_gives_exit_code_1_and_keeps_other_results() {
    let dir = tempfile::tempdir().unwrap();
    let task = write_task(
        &dir,
        r#"{"name":"mixed","mode":"concurrent","operations":[
            {"id":"ok","tool":"calculator","input":{"operation":"add","a":1,"b":2}},
            {"id":"div","tool":"calculator","input":{"operation":"divide","a":1,"b":0}}
        ]}"#,
    );
    let ws = dir.path().display().to_string();
    let out = forge(&["--workspace", &ws, "run", &task]);
    assert_eq!(code(&out), 1);
    let text = stdout(&out);
    assert!(text.contains("Status    failed"), "{text}");
    assert!(text.contains("division by zero"), "{text}");
    assert!(text.contains("Summary: 1 succeeded, 1 failed"), "{text}");
}

#[test]
fn unreadable_or_malformed_task_files_exit_with_2() {
    let out = forge(&["run", "/definitely/not/here.json"]);
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("cannot read task file"),
        "{}",
        stderr(&out)
    );

    let dir = tempfile::tempdir().unwrap();
    let task = write_task(&dir, "{ not json");
    let out = forge(&["run", &task]);
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("invalid task JSON"),
        "{}",
        stderr(&out)
    );

    let task = write_task(&dir, r#"{"name":"x","operations":[],"surprise":1}"#);
    let out = forge(&["inspect", &task]);
    assert_eq!(code(&out), 2);
    assert!(stderr(&out).contains("surprise"), "{}", stderr(&out));
}

#[test]
fn write_file_is_denied_without_permission() {
    let dir = tempfile::tempdir().unwrap();
    let task = dir.path().join("task.json");
    std::fs::write(&task, r#"{"name":"w","operations":[{"tool":"write_file","input":{"path":"out.txt","content":"hi"}}]}"#).unwrap();
    let out = forge(&[
        "run",
        task.to_str().unwrap(),
        "--workspace",
        dir.path().to_str().unwrap(),
    ]);
    // Rejected before execution because filesystem_write is not granted.
    let text = stdout(&out);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    let c = code(&out);
    assert!(
        text.to_lowercase().contains("rejected"),
        "code={c} stdout={text} stderr={err}"
    );
    assert!(
        text.contains("filesystem_write"),
        "code={c} stdout={text} stderr={err}"
    );
    assert!(!dir.path().join("out.txt").exists());
    // CLI currently uses exit code 1 for rejected/failed tasks.
    assert_eq!(c, 1);
}

#[test]
fn write_file_writes_when_granted_and_respects_no_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let task = dir.path().join("task.json");
    std::fs::write(&task, r#"{"name":"w","operations":[{"tool":"write_file","input":{"path":"out.txt","content":"hi"}}]}"#).unwrap();
    let out = forge(&[
        "run",
        task.to_str().unwrap(),
        "--workspace",
        dir.path().to_str().unwrap(),
        "--grant",
        "filesystem_write",
    ]);
    assert_eq!(
        code(&out),
        0,
        "stdout={} stderr={}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
        "hi"
    );

    let out2 = forge(&[
        "run",
        task.to_str().unwrap(),
        "--workspace",
        dir.path().to_str().unwrap(),
        "--grant",
        "filesystem_write",
    ]);
    assert_eq!(
        code(&out2),
        1,
        "stdout={} stderr={}",
        stdout(&out2),
        String::from_utf8_lossy(&out2.stderr)
    );
    let text = stdout(&out2);
    assert!(
        text.contains("already exists") || text.contains("FAILED"),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
        "hi"
    );
}

#[test]
fn write_file_overwrite_requires_explicit_flag() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("out.txt"), "old").unwrap();
    let task = dir.path().join("task.json");
    std::fs::write(&task, r#"{"name":"w","operations":[{"tool":"write_file","input":{"path":"out.txt","content":"new","overwrite":true}}]}"#).unwrap();
    let out = forge(&[
        "run",
        task.to_str().unwrap(),
        "--workspace",
        dir.path().to_str().unwrap(),
        "--grant",
        "filesystem_write",
    ]);
    assert_eq!(
        code(&out),
        0,
        "stdout={} stderr={}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
        "new"
    );
}

#[test]
fn invalid_workspace_and_options_are_usage_errors() {
    let out = forge(&["--workspace", "/definitely/not/here", "tools"]);
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("cannot use workspace"),
        "{}",
        stderr(&out)
    );

    let out = forge(&["--grant", "root", "tools"]);
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("unknown permission"),
        "{}",
        stderr(&out)
    );

    let out = forge(&["--max-concurrency", "0", "tools"]);
    assert_eq!(code(&out), 2);
}
