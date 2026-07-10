#[allow(dead_code)]
mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use support::fixtures::{Fixture, binary_path};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("batch-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("temporary test directory should be created");
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).expect("temporary test directory should be removed");
    }
}

struct ScenarioRun {
    output: Output,
    artifact_dir: PathBuf,
    scenario: Value,
    repo_root: PathBuf,
}

fn driver_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tui-driver"))
}

fn run_scenario(temp: &TestDir, name: &str, fixture: Fixture, steps: Value) -> ScenarioRun {
    run_scenario_with_argv(temp, name, json!([binary_path(fixture)]), steps)
}

fn run_scenario_with_argv(temp: &TestDir, name: &str, argv: Value, steps: Value) -> ScenarioRun {
    let scenario_path = temp.path.join(format!("{name}.json"));
    let artifacts_root = temp.path.join(format!("{name}-artifacts"));
    let scenario = json!({
        "name": name,
        "command": {
            "argv": argv,
            "cwd": ".",
            "env": [],
            "cols": 80,
            "rows": 24
        },
        "steps": steps
    });
    fs::write(
        &scenario_path,
        serde_json::to_vec_pretty(&scenario).expect("scenario should serialize"),
    )
    .expect("scenario should be written");

    let output = driver_command()
        .arg("run-script")
        .arg(&scenario_path)
        .arg("--repo-root")
        .arg(&temp.path)
        .arg("--artifacts-dir")
        .arg(&artifacts_root)
        .output()
        .expect("tui-driver should launch");
    let artifact_dir = only_child_dir(&artifacts_root);
    ScenarioRun {
        output,
        artifact_dir,
        scenario,
        repo_root: temp
            .path
            .canonicalize()
            .expect("temporary test directory should canonicalize"),
    }
}

fn only_child_dir(root: &Path) -> PathBuf {
    let entries: Vec<PathBuf> = fs::read_dir(root)
        .unwrap_or_else(|error| panic!("artifact root {} should exist: {error}", root.display()))
        .map(|entry| entry.expect("artifact entry should be readable").path())
        .collect();
    assert_eq!(entries.len(), 1, "expected one artifact bundle in {root:?}");
    assert!(entries[0].is_dir());
    entries[0].clone()
}

fn read_json(path: impl AsRef<Path>) -> Value {
    let path = path.as_ref();
    serde_json::from_slice(
        &fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
    )
    .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn action_records(artifact_dir: &Path) -> Vec<Value> {
    fs::read_to_string(artifact_dir.join("actions.jsonl"))
        .expect("actions.jsonl should be readable")
        .lines()
        .map(|line| serde_json::from_str(line).expect("action record should be valid JSON"))
        .collect()
}

fn assert_exit(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "unexpected exit code\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn passing_scenarios_exercise_every_batch_step_and_write_artifacts() {
    let temp = TestDir::new("all-steps");
    fs::write(temp.path.join("expected.txt"), "durable marker\n")
        .expect("assertion fixture should be written");

    let prompt = run_scenario(
        &temp,
        "prompt-all-steps",
        Fixture::PromptInput,
        json!([
            {"kind": "wait_text", "text": "prompt>", "timeout_ms": 2000},
            {"kind": "wait_regex", "regex": "prompt>\\s*", "timeout_ms": 2000},
            {"kind": "wait_not_text", "text": "never-visible", "timeout_ms": 2000},
            {"kind": "type", "text": "hello"},
            {"kind": "key", "key": "Enter"},
            {"kind": "wait_text", "text": "input:hello", "timeout_ms": 2000},
            {"kind": "capture"},
            {"kind": "wait_exit", "timeout_ms": 2000},
            {"kind": "assert_exit_code", "expected": 0},
            {"kind": "assert_file_contains", "path": "expected.txt", "text": "durable marker"}
        ]),
    );
    assert_exit(&prompt.output, 0);
    assert!(String::from_utf8_lossy(&prompt.output.stdout).contains("PASS: all steps passed"));
    assert_artifact_contract(&prompt, "pass");
    assert!(
        !fs::read_to_string(prompt.artifact_dir.join("screen-before.txt"))
            .expect("prompt screen-before should be readable")
            .contains("input:hello")
    );
    assert!(
        fs::read_to_string(prompt.artifact_dir.join("capture-01.txt"))
            .expect("capture should be readable")
            .contains("input:hello")
    );
    let clean_exit = action_records(&prompt.artifact_dir)
        .into_iter()
        .find(|action| action["kind"] == "assert_exit_code")
        .expect("clean exit assertion should be recorded");
    assert_eq!(clean_exit["expected"], 0);
    assert_eq!(clean_exit["actual"], 0);

    let resize = run_scenario(
        &temp,
        "resize",
        Fixture::ResizeReport,
        json!([
            {"kind": "wait_text", "text": "size:80x24", "timeout_ms": 2000},
            {"kind": "resize", "cols": 100, "rows": 30},
            {"kind": "wait_text", "text": "size:100x30", "timeout_ms": 2000},
            {"kind": "key", "key": "q"},
            {"kind": "wait_exit", "timeout_ms": 2000}
        ]),
    );
    assert_exit(&resize.output, 0);
    assert_artifact_contract(&resize, "pass");
    assert!(
        !fs::read_to_string(resize.artifact_dir.join("screen-before.txt"))
            .expect("resize screen-before should be readable")
            .contains("size:100x30")
    );
    let final_screen = read_json(resize.artifact_dir.join("screen-final.json"));
    assert_eq!(final_screen["cols"], 100);
    assert_eq!(final_screen["rows"], 30);

    let paste = run_scenario(
        &temp,
        "bracketed-paste",
        Fixture::BracketedPaste,
        json!([
            {"kind": "wait_text", "text": "paste:ready", "timeout_ms": 2000},
            {"kind": "paste", "text": "line1\nline2"},
            {"kind": "wait_text", "text": "paste:line1\\nline2", "timeout_ms": 2000},
            {"kind": "wait_exit", "timeout_ms": 2000}
        ]),
    );
    assert_exit(&paste.output, 0);
    assert_artifact_contract(&paste, "pass");
    assert!(
        !fs::read_to_string(paste.artifact_dir.join("screen-before.txt"))
            .expect("paste screen-before should be readable")
            .contains("paste:line1\\nline2")
    );
    let raw = fs::read(paste.artifact_dir.join("pty.raw")).expect("pty.raw should be readable");
    assert!(
        raw.windows(b"paste:line1\\nline2".len())
            .any(|window| window == b"paste:line1\\nline2")
    );

    let animated = run_scenario(
        &temp,
        "animated-idle",
        Fixture::AnimatedRedraw,
        json!([
            {"kind": "wait_regex", "regex": "frame:[0-3]", "timeout_ms": 2000},
            {"kind": "wait_idle", "idle_ms": 80, "timeout_ms": 2000},
            {"kind": "capture"},
            {"kind": "wait_exit", "timeout_ms": 2000}
        ]),
    );
    assert_exit(&animated.output, 0);
    assert_artifact_contract(&animated, "pass");
    assert!(
        !fs::read_to_string(animated.artifact_dir.join("screen-before.txt"))
            .expect("animated screen-before should be readable")
            .contains("animation:complete")
    );
    assert!(
        fs::read_to_string(animated.artifact_dir.join("capture-01.txt"))
            .expect("idle capture should be readable")
            .contains("animation:complete"),
        "wait_idle must not complete while redraws are still changing the screen"
    );

    let kinds: BTreeSet<String> = [&prompt, &resize, &paste, &animated]
        .into_iter()
        .flat_map(|run| action_records(&run.artifact_dir))
        .filter_map(|record| record["kind"].as_str().map(str::to_owned))
        .collect();
    let expected: BTreeSet<String> = [
        "assert_file_contains",
        "assert_exit_code",
        "capture",
        "key",
        "paste",
        "resize",
        "type",
        "wait_exit",
        "wait_idle",
        "wait_not_text",
        "wait_regex",
        "wait_text",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let missing: Vec<&String> = expected.difference(&kinds).collect();
    assert!(missing.is_empty(), "missing step kinds: {missing:?}");
}

#[test]
fn assertion_failure_returns_one_and_records_a_failure_verdict() {
    let temp = TestDir::new("assertion-failure");
    fs::write(temp.path.join("actual.txt"), "present text\n")
        .expect("assertion fixture should be written");
    let run = run_scenario(
        &temp,
        "assertion-failure",
        Fixture::CleanShutdown,
        json!([
            {"kind": "wait_text", "text": "shutdown:ready", "timeout_ms": 2000},
            {"kind": "assert_file_contains", "path": "actual.txt", "text": "missing text"}
        ]),
    );

    assert_exit(&run.output, 1);
    assert!(
        String::from_utf8_lossy(&run.output.stdout).contains("FAIL: step 1 (assert_file_contains)")
    );
    assert_artifact_contract(&run, "fail");
    let verdict = read_json(run.artifact_dir.join("verdict.json"));
    assert!(
        verdict["failures"][0]
            .as_str()
            .expect("failure should be a string")
            .contains("does not contain \"missing text\"")
    );
    let actions = action_records(&run.artifact_dir);
    assert_eq!(
        actions.last().expect("failure action exists")["status"],
        "fail"
    );
}

#[test]
fn eof_fails_fast_without_treating_a_nonzero_child_exit_as_success() {
    let temp = TestDir::new("eof");
    let run = run_scenario(
        &temp,
        "eof",
        Fixture::NonzeroExit,
        json!([
            {"kind": "wait_text", "text": "output-that-never-arrives", "timeout_ms": 5000}
        ]),
    );

    assert_exit(&run.output, 1);
    assert_artifact_contract(&run, "fail");
    let verdict = read_json(run.artifact_dir.join("verdict.json"));
    let failure = verdict["failures"][0]
        .as_str()
        .expect("failure should be a string");
    assert!(failure.contains("can no longer be met: PTY output ended"));
    assert!(failure.contains("child exit code: 7"));
    assert_eq!(verdict["exit_code"], 7);
}

#[test]
fn exit_code_assertion_accepts_expected_nonzero_and_wait_exit_remains_synchronization_only() {
    let temp = TestDir::new("exit-code-pass");
    let asserted = run_scenario(
        &temp,
        "expected-seven",
        Fixture::NonzeroExit,
        json!([
            {"kind": "wait_exit", "timeout_ms": 2000},
            {"kind": "assert_exit_code", "expected": 7}
        ]),
    );
    assert_exit(&asserted.output, 0);
    assert_artifact_contract(&asserted, "pass");
    let actions = action_records(&asserted.artifact_dir);
    assert_eq!(actions[1]["kind"], "wait_exit");
    assert_eq!(actions[1]["exit_code"], 7);
    assert_eq!(actions[2]["kind"], "assert_exit_code");
    assert_eq!(actions[2]["expected"], 7);
    assert_eq!(actions[2]["actual"], 7);

    let wait_only = run_scenario(
        &temp,
        "wait-only-seven",
        Fixture::NonzeroExit,
        json!([
            {"kind": "wait_exit", "timeout_ms": 2000}
        ]),
    );
    assert_exit(&wait_only.output, 0);
    assert_artifact_contract(&wait_only, "pass");
    let actions = action_records(&wait_only.artifact_dir);
    assert_eq!(actions[1]["kind"], "wait_exit");
    assert_eq!(actions[1]["status"], "pass");
    assert_eq!(actions[1]["exit_code"], 7);
    assert_eq!(
        read_json(wait_only.artifact_dir.join("verdict.json"))["exit_code"],
        7
    );
}

#[test]
fn exit_code_assertion_reports_expected_and_actual_on_mismatch() {
    let temp = TestDir::new("exit-code-mismatch");
    let run = run_scenario(
        &temp,
        "unexpected-crash",
        Fixture::NonzeroExit,
        json!([
            {"kind": "wait_exit", "timeout_ms": 2000},
            {"kind": "assert_exit_code", "expected": 0}
        ]),
    );

    assert_exit(&run.output, 1);
    assert_artifact_contract(&run, "fail");
    let action = action_records(&run.artifact_dir)
        .pop()
        .expect("exit assertion action should exist");
    assert_eq!(action["kind"], "assert_exit_code");
    assert_eq!(action["status"], "fail");
    assert_eq!(action["expected"], 0);
    assert_eq!(action["actual"], 7);
    assert!(
        action["error"]
            .as_str()
            .expect("assertion error string")
            .contains("expected exit code 0, actual exit code 7")
    );
    assert_eq!(read_json(run.artifact_dir.join("run.json"))["exit_code"], 7);
    assert_eq!(
        read_json(run.artifact_dir.join("verdict.json"))["exit_code"],
        7
    );
    let verdict = read_json(run.artifact_dir.join("verdict.json"));
    let failure = verdict["failures"][0]
        .as_str()
        .expect("verdict failure should be a string");
    assert!(failure.contains("expected exit code 0"));
    assert!(failure.contains("actual exit code 7"));
}

#[test]
fn exit_code_assertion_fails_clearly_while_child_is_running() {
    let temp = TestDir::new("exit-code-running");
    let run = run_scenario(
        &temp,
        "assert-before-exit",
        Fixture::CleanShutdown,
        json!([
            {"kind": "wait_text", "text": "shutdown:ready", "timeout_ms": 2000},
            {"kind": "assert_exit_code", "expected": 0}
        ]),
    );

    assert_exit(&run.output, 1);
    assert_artifact_contract(&run, "fail");
    let action = action_records(&run.artifact_dir)
        .pop()
        .expect("exit assertion action should exist");
    assert_eq!(action["expected"], 0);
    assert!(action["actual"].is_null());
    assert!(
        action["error"]
            .as_str()
            .expect("assertion error string")
            .contains("child is still running")
    );
    let run_metadata = read_json(run.artifact_dir.join("run.json"));
    let verdict = read_json(run.artifact_dir.join("verdict.json"));
    assert_eq!(action["expected"], 0);
    assert!(!run_metadata["exit_code"].is_null());
    assert_eq!(run_metadata["exit_code"], verdict["exit_code"]);
}

#[test]
fn timeout_returns_one_and_preserves_the_screen_in_failure_artifacts() {
    let temp = TestDir::new("timeout");
    let run = run_scenario(
        &temp,
        "timeout",
        Fixture::CleanShutdown,
        json!([
            {"kind": "wait_text", "text": "shutdown:ready", "timeout_ms": 2000},
            {"kind": "wait_text", "text": "never-arrives", "timeout_ms": 75}
        ]),
    );

    assert_exit(&run.output, 1);
    assert_artifact_contract(&run, "fail");
    let verdict = read_json(run.artifact_dir.join("verdict.json"));
    assert!(
        verdict["failures"][0]
            .as_str()
            .expect("failure should be a string")
            .contains("timed out after 75ms")
    );
    assert!(
        fs::read_to_string(run.artifact_dir.join("screen-final.txt"))
            .expect("final screen should be readable")
            .contains("shutdown:ready")
    );
}

#[test]
fn invalid_regex_is_a_scenario_failure_with_artifacts() {
    let temp = TestDir::new("invalid-regex");
    let run = run_scenario(
        &temp,
        "invalid-regex",
        Fixture::CleanShutdown,
        json!([
            {"kind": "wait_text", "text": "shutdown:ready", "timeout_ms": 2000},
            {"kind": "wait_regex", "regex": "(", "timeout_ms": 2000}
        ]),
    );

    assert_exit(&run.output, 1);
    assert_artifact_contract(&run, "fail");
    let actions = action_records(&run.artifact_dir);
    let failure = actions.last().expect("regex failure action should exist");
    assert_eq!(failure["kind"], "wait_regex");
    assert_eq!(failure["status"], "fail");
    assert!(
        failure["error"]
            .as_str()
            .expect("regex error should be a string")
            .contains("invalid regex")
    );
}

#[test]
fn child_spawn_failure_returns_one_and_records_start_failure() {
    let temp = TestDir::new("spawn-failure");
    let missing_binary = temp.path.join("does-not-exist");
    let run = run_scenario_with_argv(&temp, "spawn-failure", json!([missing_binary]), json!([]));

    assert_exit(&run.output, 1);
    let actions = action_records(&run.artifact_dir);
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["kind"], "start");
    assert_eq!(actions[0]["status"], "fail");
    assert!(
        actions[0]["error"]
            .as_str()
            .expect("spawn error should be a string")
            .contains("spawn failed")
    );
    let verdict = read_json(run.artifact_dir.join("verdict.json"));
    assert_eq!(verdict["status"], "fail");
    assert_eq!(verdict["metrics"]["actions_count"], 1);
    assert!(run.artifact_dir.join("scenario.json").is_file());
    assert!(run.artifact_dir.join("command.json").is_file());
    assert!(run.artifact_dir.join("replay.sh").is_file());
    assert!(!run.artifact_dir.join("pty.raw").exists());
}

#[test]
fn malformed_scenario_and_bad_cli_usage_return_two() {
    let temp = TestDir::new("usage");
    let malformed = temp.path.join("malformed.json");
    fs::write(&malformed, b"{\"name\":").expect("malformed scenario should be written");
    let artifacts_root = temp.path.join("malformed-artifacts");
    let output = driver_command()
        .arg("run-script")
        .arg(&malformed)
        .arg("--repo-root")
        .arg(&temp.path)
        .arg("--artifacts-dir")
        .arg(&artifacts_root)
        .output()
        .expect("tui-driver should launch");
    assert_exit(&output, 2);
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid scenario JSON"));
    assert!(!artifacts_root.exists());

    for (label, step, expected_error) in [
        (
            "missing-expected",
            json!({"kind": "assert_exit_code"}),
            "missing field `expected`",
        ),
        (
            "malformed-expected",
            json!({"kind": "assert_exit_code", "expected": "zero"}),
            "invalid type: string",
        ),
        (
            "negative-expected",
            json!({"kind": "assert_exit_code", "expected": -1}),
            "invalid value: integer `-1`",
        ),
        (
            "fractional-expected",
            json!({"kind": "assert_exit_code", "expected": 1.5}),
            "invalid type: floating point `1.5`",
        ),
        (
            "oversized-expected",
            json!({"kind": "assert_exit_code", "expected": 4294967296_u64}),
            "invalid value: integer `4294967296`",
        ),
    ] {
        let scenario_path = temp.path.join(format!("{label}.json"));
        let artifacts_root = temp.path.join(format!("{label}-artifacts"));
        let scenario = json!({
            "name": label,
            "command": {
                "argv": [binary_path(Fixture::NonzeroExit)],
                "cwd": ".",
                "env": [],
                "cols": 80,
                "rows": 24
            },
            "steps": [step]
        });
        fs::write(
            &scenario_path,
            serde_json::to_vec_pretty(&scenario).expect("invalid scenario should serialize"),
        )
        .expect("invalid scenario should be written");
        let output = driver_command()
            .arg("run-script")
            .arg(&scenario_path)
            .arg("--repo-root")
            .arg(&temp.path)
            .arg("--artifacts-dir")
            .arg(&artifacts_root)
            .output()
            .expect("tui-driver should launch");
        assert_exit(&output, 2);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid scenario JSON"));
        assert!(
            stderr.contains(expected_error),
            "unexpected stderr: {stderr}"
        );
        assert!(!artifacts_root.exists());
    }

    let output = driver_command()
        .output()
        .expect("tui-driver should launch without arguments");
    assert_exit(&output, 2);
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: tui-driver"));
}

fn assert_artifact_contract(run: &ScenarioRun, expected_status: &str) {
    let artifact_dir = &run.artifact_dir;
    for file in [
        "actions.jsonl",
        "command.json",
        "notes.md",
        "pty.raw",
        "replay.sh",
        "run.json",
        "scenario.json",
        "screen-after.txt",
        "screen-before.txt",
        "screen-final.json",
        "screen-final.txt",
        "timing.json",
        "verdict.json",
    ] {
        assert!(artifact_dir.join(file).is_file(), "missing artifact {file}");
    }

    let run_metadata = read_json(artifact_dir.join("run.json"));
    let verdict = read_json(artifact_dir.join("verdict.json"));
    let timing = read_json(artifact_dir.join("timing.json"));
    let command = read_json(artifact_dir.join("command.json"));
    let copied_scenario = read_json(artifact_dir.join("scenario.json"));
    assert_eq!(copied_scenario, run.scenario);
    assert_eq!(run_metadata["scenario"], run.scenario["name"]);
    assert_eq!(run_metadata["status"], expected_status);
    assert_eq!(verdict["status"], expected_status);
    assert_eq!(run_metadata["exit_code"], verdict["exit_code"]);
    assert_eq!(command["argv"], run.scenario["command"]["argv"]);
    let command_cwd = Path::new(command["cwd"].as_str().expect("command cwd string"))
        .canonicalize()
        .expect("command cwd should resolve");
    assert_eq!(command_cwd, run.repo_root);

    let replay = fs::read_to_string(artifact_dir.join("replay.sh"))
        .expect("replay script should be readable");
    assert!(replay.contains("run-script"));
    assert!(replay.contains("scenario.json"));
    assert!(replay.contains(run.repo_root.to_string_lossy().as_ref()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = fs::metadata(artifact_dir.join("replay.sh"))
            .expect("replay metadata should be readable")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "replay script should be executable");
    }

    let actions = action_records(artifact_dir);
    let scenario_kinds: Vec<&str> = run.scenario["steps"]
        .as_array()
        .expect("scenario steps array")
        .iter()
        .map(|step| step["kind"].as_str().expect("scenario step kind"))
        .collect();
    assert_eq!(actions[0]["kind"], "start");
    assert_eq!(actions[0]["status"], "pass");
    for (action, expected_kind) in actions.iter().skip(1).zip(&scenario_kinds) {
        assert_eq!(action["kind"], *expected_kind);
    }
    if expected_status == "pass" {
        assert_eq!(actions.len(), scenario_kinds.len() + 1);
        assert!(actions.iter().all(|action| action["status"] == "pass"));
    } else {
        assert_eq!(actions.last().expect("failure action")["status"], "fail");
    }
    assert_eq!(verdict["metrics"]["actions_count"], actions.len());
    assert_eq!(
        timing["steps"].as_array().expect("steps array").len(),
        actions.len()
    );
    assert!(
        verdict["flakes"]
            .as_array()
            .expect("flakes array")
            .is_empty()
    );
    assert!(
        verdict["ansi_leak_suspects"]
            .as_array()
            .expect("ANSI suspect array")
            .is_empty()
    );
    assert!(
        !fs::read(artifact_dir.join("pty.raw"))
            .expect("pty.raw should be readable")
            .is_empty()
    );

    let screen_after = fs::read_to_string(artifact_dir.join("screen-after.txt"))
        .expect("screen-after should be readable");
    let screen_final = fs::read_to_string(artifact_dir.join("screen-final.txt"))
        .expect("screen-final should be readable");
    let screen_final_json = read_json(artifact_dir.join("screen-final.json"));
    assert!(!screen_after.is_empty());
    assert!(!screen_final.is_empty());
    assert_eq!(screen_final_json["plain_text"], screen_final);
}
