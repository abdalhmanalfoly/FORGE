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
fn inspect_schema_is_valid_json_for_all_and_one_tool() {
    let out = forge(&["--format", "json", "inspect", "--schema"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let value = json(&out);
    assert_eq!(value["$schema"], "http://json-schema.org/draft-07/schema#");
    let tools = value["tools"].as_object().unwrap();
    for name in [
        "calculator",
        "list_files",
        "read_file",
        "shell",
        "write_file",
    ] {
        assert_eq!(tools[name]["type"], "object", "missing schema for {name}");
    }
    assert_eq!(tools["calculator"]["additionalProperties"], false);
    assert!(tools["calculator"]["definitions"]["Operator"].is_object());

    let out = forge(&[
        "--format",
        "json",
        "inspect",
        "--schema",
        "--tool",
        "calculator",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let one = json(&out);
    assert_eq!(one["tool"], "calculator");
    assert_eq!(one["schema"], tools["calculator"]);

    let out = forge(&["--format", "json", "inspect", "--schema", "--tool", "nope"]);
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"], "unknown tool 'nope'");
}

#[test]
fn schema_required_fields_match_runtime_validation() {
    let schema = json(&forge(&[
        "--format",
        "json",
        "inspect",
        "--schema",
        "--tool",
        "calculator",
    ]))["schema"]
        .clone();
    let required = schema["required"].as_array().unwrap();
    for field in ["operation", "a", "b"] {
        assert!(required.iter().any(|name| name == field), "missing {field}");
    }

    let dir = tempfile::tempdir().unwrap();
    let missing = write_task(
        &dir,
        r#"{"name":"bad","operations":[{"tool":"calculator","input":{"operation":"add","a":1}}]}"#,
    );
    let out = forge(&["inspect", &missing]);
    assert_eq!(code(&out), 1);
    assert!(
        stdout(&out).contains("missing field `b`"),
        "{}",
        stdout(&out)
    );

    let valid = write_task(
        &dir,
        r#"{"name":"good","operations":[{"tool":"calculator","input":{"operation":"add","a":1,"b":2}}]}"#,
    );
    let out = forge(&["inspect", &valid]);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    assert!(stdout(&out).contains("valid"), "{}", stdout(&out));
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
fn text_run_shows_live_progress_on_stderr() {
    let out = forge(&["--workspace", &root_arg(), "run", &sample_path()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("started 3 operation(s)"), "{err}");
    assert!(err.contains("list-workspace"), "{err}");
    assert!(
        err.contains("task completed: 3 succeeded, 0 failed"),
        "{err}"
    );
    // Progress never leaks file contents onto stderr.
    assert!(!err.contains("FORGE MINI"), "{err}");
}

#[test]
fn json_run_with_progress_keeps_stdout_machine_safe() {
    let out = forge(&[
        "--workspace",
        &root_arg(),
        "--format",
        "json",
        "--progress",
        "run",
        &sample_path(),
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let report = json(&out);
    assert_eq!(report["status"], "completed");
    let err = stderr(&out);
    assert!(err.contains("started 3 operation(s)"), "{err}");
    assert!(!err.contains("FORGE MINI"), "{err}");
}

#[test]
fn progress_can_be_disabled() {
    let out = forge(&[
        "--workspace",
        &root_arg(),
        "--progress=false",
        "run",
        &sample_path(),
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        !stderr(&out).contains("started 3 operation(s)"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn history_records_runs_and_stays_metadata_only() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().display().to_string();
    let task = write_task(
        &dir,
        r#"{"name":"hist","operations":[{"id":"sum","tool":"calculator","input":{"operation":"add","a":1,"b":2}}]}"#,
    );
    let out = forge(&["--workspace", &ws, "run", &task]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    let out = forge(&["--workspace", &ws, "--format", "json", "history"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let value = json(&out);
    let records = value["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["status"], "completed");
    assert_eq!(records[0]["task"]["name"], "hist");
    assert_eq!(records[0]["operations"][0]["tool"], "calculator");
    assert!(records[0]["operations"][0]["output"].is_null());
    assert!(records[0]["operations"][0]["input"].is_null());
    let text = stdout(&out);
    assert!(!text.contains("SUPER_SECRET"), "{text}");

    let out = forge(&["--workspace", &ws, "history"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains("forge replay"), "{}", stdout(&out));

    let out = forge(&[
        "--workspace",
        &ws,
        "--format",
        "json",
        "history",
        "--limit",
        "0",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["records"].as_array().unwrap().len(), 0);
}

#[test]
fn replay_is_display_only_and_never_executes_tools() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().display().to_string();
    let task = write_task(
        &dir,
        r#"{"name":"replay-test","operations":[{"id":"w","tool":"write_file","input":{"path":"created.txt","content":"hi"}}]}"#,
    );
    let out = forge(&[
        "--workspace",
        &ws,
        "--grant",
        "filesystem_write",
        "run",
        &task,
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(dir.path().join("created.txt").exists());

    let history = json(&forge(&["--workspace", &ws, "--format", "json", "history"]));
    let id = history["records"][0]["id"].as_str().unwrap().to_owned();

    // Remove the side effect so a re-run would be observable.
    std::fs::remove_file(dir.path().join("created.txt")).unwrap();
    let out = forge(&["--workspace", &ws, "replay", &id]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("replay-test"), "{text}");
    assert!(text.contains("Display only"), "{text}");
    assert!(
        !dir.path().join("created.txt").exists(),
        "replay must not execute the original task"
    );

    let out = forge(&["--workspace", &ws, "--format", "json", "replay", &id]);
    let value = json(&out);
    assert_eq!(value["found"], true);
    assert_eq!(value["reexecution_supported"], false);
}

#[test]
fn replay_missing_id_exits_1_without_executing_anything() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().display().to_string();
    let out = forge(&[
        "--workspace",
        &ws,
        "replay",
        "00000000-0000-0000-0000-000000000000",
    ]);
    assert_eq!(code(&out), 1);
    assert!(
        stdout(&out).contains("No history record"),
        "{}",
        stdout(&out)
    );
    let out = forge(&[
        "--workspace",
        &ws,
        "--format",
        "json",
        "replay",
        "00000000-0000-0000-0000-000000000000",
    ]);
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["found"], false);
}

#[test]
fn history_tolerates_malformed_lines() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().display().to_string();
    let forge_dir = dir.path().join(".forge");
    std::fs::create_dir(&forge_dir).unwrap();
    let mut content = b"garbage\n{\"version\":999}\n".to_vec();
    content.extend_from_slice(&[0xff, b'\n']);
    std::fs::write(forge_dir.join("history.jsonl"), content).unwrap();
    let out = forge(&["--workspace", &ws, "--format", "json", "history"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let value = json(&out);
    assert_eq!(value["records"].as_array().unwrap().len(), 0);
    assert_eq!(value["malformed_lines"], 3);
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

#[test]
fn v14_state_store_is_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().display().to_string();
    let task = write_task(
        &dir,
        r#"{
          "name":"default-no-store",
          "operations":[{"id":"calc","tool":"calculator","input":{"operation":"add","a":1,"b":2}}]
        }"#,
    );

    let out = forge(&["run", &task, "--workspace", &ws, "--format", "json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!dir.path().join(".forge").join("executions").exists());

    let out = forge(&[
        "run",
        &task,
        "--workspace",
        &ws,
        "--state-store=true",
        "--format",
        "json",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(dir.path().join(".forge").join("executions").exists());
}

#[test]
fn v14_inspection_and_recovery_commands_are_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().display().to_string();
    let task = write_task(
        &dir,
        r#"{
          "name":"stored-run",
          "operations":[{"id":"calc","tool":"calculator","input":{"operation":"add","a":2,"b":3}}]
        }"#,
    );
    let run = forge(&[
        "run",
        &task,
        "--workspace",
        &ws,
        "--state-store=true",
        "--format",
        "json",
    ]);
    assert_eq!(code(&run), 0, "{}", stderr(&run));

    let list = forge(&["executions", "--workspace", &ws, "--format", "json"]);
    assert_eq!(code(&list), 0, "{}", stderr(&list));
    let ids = json(&list)["executions"].as_array().unwrap().clone();
    assert_eq!(ids.len(), 1);
    let id = ids[0].as_str().unwrap();

    let executions_root = dir.path().join(".forge").join("executions");
    let before: Vec<String> = std::fs::read_dir(&executions_root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();

    let replay = forge(&["execution", id, "--workspace", &ws, "--format", "json"]);
    assert_eq!(code(&replay), 0, "{}", stderr(&replay));
    let replay_json = json(&replay);
    let frames = replay_json["frames"].as_array().unwrap();
    assert!(!frames.is_empty());
    assert!(replay_json.get("input").is_none());
    assert!(replay_json.get("output").is_none());

    let plan = forge(&[
        "recovery-plan",
        id,
        "--workspace",
        &ws,
        "--format",
        "json",
        "--allow-read-only-retry",
    ]);
    assert_eq!(code(&plan), 0, "{}", stderr(&plan));
    assert_eq!(json(&plan)["decisions"].as_array().unwrap().len(), 1);

    let verify = forge(&[
        "recovery-verify",
        id,
        "--workspace",
        &ws,
        "--format",
        "json",
    ]);
    assert_eq!(code(&verify), 0, "{}", stderr(&verify));
    let report = json(&verify);
    assert_eq!(report["state_valid"], true);
    assert!(report["valid_checkpoint_count"].as_u64().unwrap() > 0);

    let after: Vec<String> = std::fs::read_dir(&executions_root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(before, after);
}

#[test]
fn v14_recovery_plan_rejects_invalid_ids_without_executing() {
    let out = forge(&["recovery-plan", "not-a-uuid", "--format", "json"]);
    assert_eq!(code(&out), 2);
    assert!(stderr(&out).contains("invalid execution identifier"));
}
