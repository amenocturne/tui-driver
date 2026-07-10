//! Scenario runner: consumes scenario JSON, drives PtyDriver, writes the artifact bundle.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::driver::{CommandSpec, Key, PtyDriver, WaitCondition};
use crate::scenario::{Scenario, Step};
use crate::util;

pub struct RunConfig {
    pub scenario_path: PathBuf,
    pub artifacts_root: PathBuf,
    pub repo_root: PathBuf,
    pub env_overrides: Vec<(String, String)>,
}

pub struct RunOutcome {
    pub status: String,
    pub artifact_dir: PathBuf,
    pub failures: Vec<String>,
}

struct StepRecord {
    t_ms: u64,
    duration_ms: u64,
    kind: String,
    params: Value,
    status: String,
    error: Option<String>,
}

pub fn run(config: &RunConfig) -> Result<RunOutcome> {
    let scenario_bytes = fs::read(&config.scenario_path)
        .with_context(|| format!("cannot read scenario file {:?}", config.scenario_path))?;
    let scenario: Scenario = serde_json::from_slice(&scenario_bytes)
        .with_context(|| format!("invalid scenario JSON in {:?}", config.scenario_path))?;

    let run_id = format!("{}-{}-tui-driver", util::utc_stamp(), scenario.name);
    let dir = config.artifacts_root.join(&run_id);
    fs::create_dir_all(&dir).with_context(|| format!("cannot create artifact dir {dir:?}"))?;

    fs::write(dir.join("scenario.json"), &scenario_bytes).context("write scenario.json")?;
    write_replay_script(&dir, config)?;

    let spec = resolve_command(&scenario, config)?;
    write_json(&dir.join("command.json"), &serde_json::to_value(&spec)?)?;

    let started_at = util::utc_iso();
    let run_start = Instant::now();

    let mut records: Vec<StepRecord> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut captures: u32 = 0;
    let mut wait_time_ms: u64 = 0;

    let mut driver = match PtyDriver::spawn(&spec) {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("spawn failed: {e:#}");
            records.push(StepRecord {
                t_ms: 0,
                duration_ms: 0,
                kind: "start".into(),
                params: json!({"argv": spec.argv}),
                status: "fail".into(),
                error: Some(msg.clone()),
            });
            failures.push(msg);
            finalize(
                &dir,
                &run_id,
                &scenario.name,
                &started_at,
                "fail",
                &records,
                &failures,
                captures,
                wait_time_ms,
                run_start,
                None,
            )?;
            return Ok(RunOutcome {
                status: "fail".into(),
                artifact_dir: dir,
                failures,
            });
        }
    };
    records.push(StepRecord {
        t_ms: 0,
        duration_ms: 0,
        kind: "start".into(),
        params: json!({"argv": spec.argv, "cols": spec.cols, "rows": spec.rows}),
        status: "pass".into(),
        error: None,
    });

    let before = driver.snapshot()?;
    fs::write(dir.join("screen-before.txt"), &before.plain_text).context("write screen-before")?;

    for (idx, step) in scenario.steps.iter().enumerate() {
        let t_ms = run_start.elapsed().as_millis() as u64;
        let step_start = Instant::now();
        let (params, result) = exec_step(&mut driver, step, config, &dir, &mut captures);
        let duration_ms = step_start.elapsed().as_millis() as u64;
        if step.kind_name().starts_with("wait") {
            wait_time_ms += duration_ms;
        }
        match result {
            Ok(()) => records.push(StepRecord {
                t_ms,
                duration_ms,
                kind: step.kind_name().into(),
                params,
                status: "pass".into(),
                error: None,
            }),
            Err(e) => {
                let msg = format!("step {idx} ({}): {e:#}", step.kind_name());
                records.push(StepRecord {
                    t_ms,
                    duration_ms,
                    kind: step.kind_name().into(),
                    params,
                    status: "fail".into(),
                    error: Some(msg.clone()),
                });
                failures.push(msg);
                break;
            }
        }
    }

    let after = driver.snapshot()?;
    fs::write(dir.join("screen-after.txt"), &after.plain_text).context("write screen-after")?;

    let exit_code = driver.shutdown()?;
    let final_snap = driver.snapshot()?;
    fs::write(dir.join("screen-final.txt"), &final_snap.plain_text)
        .context("write screen-final.txt")?;
    write_json(
        &dir.join("screen-final.json"),
        &serde_json::to_value(&final_snap)?,
    )?;
    fs::write(dir.join("pty.raw"), driver.raw_log()?).context("write pty.raw")?;

    let status = if failures.is_empty() { "pass" } else { "fail" };
    finalize(
        &dir,
        &run_id,
        &scenario.name,
        &started_at,
        status,
        &records,
        &failures,
        captures,
        wait_time_ms,
        run_start,
        exit_code,
    )?;

    Ok(RunOutcome {
        status: status.into(),
        artifact_dir: dir,
        failures,
    })
}

fn exec_step(
    driver: &mut PtyDriver,
    step: &Step,
    config: &RunConfig,
    dir: &Path,
    captures: &mut u32,
) -> (Value, Result<()>) {
    let mut params = step_params(step);
    let result = (|| -> Result<()> {
        match step {
            Step::WaitText { text, timeout_ms } => {
                let waited = driver.wait(
                    &WaitCondition::Text(text.clone()),
                    Duration::from_millis(*timeout_ms),
                )?;
                add(&mut params, "wait_ms", waited.as_millis() as u64);
            }
            Step::WaitRegex { regex, timeout_ms } => {
                let re = regex::Regex::new(regex)
                    .with_context(|| format!("invalid regex {regex:?} in scenario"))?;
                let waited = driver.wait(
                    &WaitCondition::Regex(re),
                    Duration::from_millis(*timeout_ms),
                )?;
                add(&mut params, "wait_ms", waited.as_millis() as u64);
            }
            Step::WaitNotText { text, timeout_ms } => {
                let waited = driver.wait(
                    &WaitCondition::NotText(text.clone()),
                    Duration::from_millis(*timeout_ms),
                )?;
                add(&mut params, "wait_ms", waited.as_millis() as u64);
            }
            Step::WaitIdle {
                idle_ms,
                timeout_ms,
            } => {
                let waited = driver.wait(
                    &WaitCondition::IdleMs(*idle_ms),
                    Duration::from_millis(*timeout_ms),
                )?;
                add(&mut params, "wait_ms", waited.as_millis() as u64);
            }
            Step::WaitExit { timeout_ms } => {
                let waited =
                    driver.wait(&WaitCondition::Exit, Duration::from_millis(*timeout_ms))?;
                let code = driver.try_exit_code()?;
                add(&mut params, "wait_ms", waited.as_millis() as u64);
                if let Some(code) = code {
                    add(&mut params, "exit_code", code);
                }
            }
            Step::AssertExitCode { expected } => {
                let actual = driver.try_exit_code()?;
                add(
                    &mut params,
                    "actual",
                    actual.map_or(Value::Null, Value::from),
                );
                match actual {
                    Some(actual) if actual == *expected => {}
                    Some(actual) => bail!(
                        "assert_exit_code: expected exit code {expected}, actual exit code {actual}"
                    ),
                    None => bail!(
                        "assert_exit_code: expected exit code {expected}, but the child is still running"
                    ),
                }
            }
            Step::Key { key } => driver.send_key(Key::parse(key)?)?,
            Step::Type { text } => driver.send_text(text)?,
            Step::Paste { text } => driver.send_paste(text)?,
            Step::Resize { cols, rows } => driver.resize(*cols, *rows)?,
            Step::Capture => {
                *captures += 1;
                let snap = driver.snapshot()?;
                let path = dir.join(format!("capture-{:02}.txt", *captures));
                fs::write(&path, &snap.plain_text)
                    .with_context(|| format!("write capture {path:?}"))?;
                add(&mut params, "file", format!("capture-{:02}.txt", *captures));
            }
            Step::AssertFileContains { path, text } => {
                let resolved = resolve_path(path, &config.repo_root);
                let content = fs::read_to_string(&resolved)
                    .with_context(|| format!("assert_file_contains: cannot read {resolved:?}"))?;
                if !content.contains(text.as_str()) {
                    bail!(
                        "assert_file_contains: {resolved:?} does not contain {text:?}; content:\n{content}"
                    );
                }
            }
        }
        Ok(())
    })();
    (params, result)
}

fn step_params(step: &Step) -> Value {
    match step {
        Step::WaitText { text, timeout_ms } | Step::WaitNotText { text, timeout_ms } => {
            json!({"text": text, "timeout_ms": timeout_ms})
        }
        Step::WaitRegex { regex, timeout_ms } => json!({"regex": regex, "timeout_ms": timeout_ms}),
        Step::WaitIdle {
            idle_ms,
            timeout_ms,
        } => json!({"idle_ms": idle_ms, "timeout_ms": timeout_ms}),
        Step::WaitExit { timeout_ms } => json!({"timeout_ms": timeout_ms}),
        Step::AssertExitCode { expected } => json!({"expected": expected}),
        Step::Key { key } => json!({"key": key}),
        Step::Type { text } => json!({"text": text}),
        Step::Paste { text } => json!({"text_len": text.len()}),
        Step::Resize { cols, rows } => json!({"cols": cols, "rows": rows}),
        Step::Capture => json!({}),
        Step::AssertFileContains { path, text } => json!({"path": path, "text": text}),
    }
}

fn add(params: &mut Value, key: &str, value: impl Into<Value>) {
    if let Some(obj) = params.as_object_mut() {
        obj.insert(key.to_string(), value.into());
    }
}

fn resolve_command(scenario: &Scenario, config: &RunConfig) -> Result<CommandSpec> {
    let cmd = &scenario.command;
    if cmd.argv.is_empty() {
        bail!("scenario command.argv is empty");
    }
    let mut argv = cmd.argv.clone();
    if argv[0].contains('/') && !Path::new(&argv[0]).is_absolute() {
        argv[0] = config
            .repo_root
            .join(&argv[0])
            .to_string_lossy()
            .into_owned();
    }
    let cwd = resolve_path(&cmd.cwd, &config.repo_root)
        .to_string_lossy()
        .into_owned();

    let mut env: Vec<(String, String)> = cmd
        .env
        .iter()
        .map(|e| (e.name.clone(), e.value.clone()))
        .collect();
    for (name, value) in &config.env_overrides {
        if let Some(slot) = env.iter_mut().find(|(n, _)| n == name) {
            slot.1 = value.clone();
        } else {
            env.push((name.clone(), value.clone()));
        }
    }

    Ok(CommandSpec {
        argv,
        cwd,
        env,
        cols: cmd.cols,
        rows: cmd.rows,
    })
}

fn resolve_path(path: &str, root: &Path) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

/// Heuristic raw-escape-leak detection on visible screen text.
fn ansi_leak_suspects(text: &str) -> Vec<String> {
    let mut suspects = Vec::new();
    if text.contains('\u{1b}') {
        suspects.push("literal ESC byte visible in screen text".to_string());
    }
    if let Ok(re) = regex::Regex::new(r"\[\?\d+[hl]") {
        for m in re.find_iter(text).take(5) {
            suspects.push(format!("visible fragment {:?}", m.as_str()));
        }
    }
    suspects
}

#[allow(clippy::too_many_arguments)]
fn finalize(
    dir: &Path,
    run_id: &str,
    scenario_name: &str,
    started_at: &str,
    status: &str,
    records: &[StepRecord],
    failures: &[String],
    captures: u32,
    wait_time_ms: u64,
    run_start: Instant,
    exit_code: Option<u32>,
) -> Result<()> {
    let finished_at = util::utc_iso();
    let duration_ms = run_start.elapsed().as_millis() as u64;

    let mut jsonl = String::new();
    for r in records {
        let mut obj = json!({
            "t_ms": r.t_ms,
            "kind": r.kind,
            "duration_ms": r.duration_ms,
            "status": r.status,
        });
        if let (Some(o), Some(p)) = (obj.as_object_mut(), r.params.as_object()) {
            for (k, v) in p {
                o.insert(k.clone(), v.clone());
            }
            if let Some(err) = &r.error {
                o.insert("error".into(), Value::String(err.clone()));
            }
        }
        jsonl.push_str(&serde_json::to_string(&obj)?);
        jsonl.push('\n');
    }
    fs::write(dir.join("actions.jsonl"), jsonl).context("write actions.jsonl")?;

    write_json(
        &dir.join("run.json"),
        &json!({
            "run_id": run_id,
            "backend": "tui-driver",
            "scenario": scenario_name,
            "started_at": started_at,
            "finished_at": finished_at,
            "status": status,
            "exit_code": exit_code,
        }),
    )?;

    let step_timings: Vec<Value> = records
        .iter()
        .map(|r| {
            json!({"kind": r.kind, "t_ms": r.t_ms, "duration_ms": r.duration_ms, "status": r.status})
        })
        .collect();
    write_json(
        &dir.join("timing.json"),
        &json!({
            "duration_ms": duration_ms,
            "wait_time_ms": wait_time_ms,
            "steps": step_timings,
        }),
    )?;

    let leak_suspects = fs::read_to_string(dir.join("screen-final.txt"))
        .map(|t| ansi_leak_suspects(&t))
        .unwrap_or_default();
    write_json(
        &dir.join("verdict.json"),
        &json!({
            "status": status,
            "failures": failures,
            "flakes": [],
            "ansi_leak_suspects": leak_suspects,
            "exit_code": exit_code,
            "metrics": {
                "duration_ms": duration_ms,
                "wait_time_ms": wait_time_ms,
                "actions_count": records.len(),
                "screenshots_count": captures,
            },
        }),
    )?;

    let notes = format!(
        "# Run notes: {run_id}\n\n\
         - status: {status}\n\
         - duration_ms: {duration_ms}\n\
         - exit_code: {exit_code:?}\n\
         - failures: {}\n\
         - ansi_leak_suspects: {}\n\n\
         (Backend: tui-driver. PTY merges stdout/stderr; see pty.raw for the\n\
         raw byte stream and actions.jsonl for the step timeline.)\n",
        if failures.is_empty() {
            "none".to_string()
        } else {
            format!("\n  - {}", failures.join("\n  - "))
        },
        if leak_suspects.is_empty() {
            "none".to_string()
        } else {
            leak_suspects.join("; ")
        },
    );
    fs::write(dir.join("notes.md"), notes).context("write notes.md")?;

    Ok(())
}

fn write_replay_script(dir: &Path, config: &RunConfig) -> Result<()> {
    let bin = std::env::current_exe().context("cannot determine current executable path")?;
    let mut envs = String::new();
    for (n, v) in &config.env_overrides {
        envs.push_str(&format!(" --env '{n}={v}'"));
    }
    let script = format!(
        "#!/bin/sh\n\
         # Replays this run's scenario via tui-driver.\n\
         exec '{}' run-script \"$(dirname \"$0\")/scenario.json\" \\\n  --repo-root '{}' --artifacts-dir '{}'{}\n",
        bin.display(),
        config.repo_root.display(),
        config.artifacts_root.display(),
        envs,
    );
    let path = dir.join("replay.sh");
    fs::write(&path, script).context("write replay.sh")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).context("chmod replay.sh")?;
    }
    Ok(())
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    let mut s = serde_json::to_string_pretty(value)?;
    s.push('\n');
    fs::write(path, s).with_context(|| format!("write {path:?}"))
}
