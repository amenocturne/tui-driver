//! Session mode: Unix-socket-based interactive TUI session for agent control.
//!
//! `session start` spawns a child in a PtyDriver, listens on a Unix socket,
//! and serves one-line JSON request/response commands. Subsequent CLI invocations
//! (`screen`, `key`, `wait`, `stop`, etc.) are short-lived socket clients.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use tui_driver::driver::{CommandSpec, Key, PtyDriver, WaitCondition};
use tui_driver::util;

const SESSION_HELP: &str = r#"Start or control an interactive TUI session

Usage:
  tui-driver session <command> [options]

Commands:
  start     Start a session and its child process
  screen    Print the current rendered screen
  key       Send a named key
  type      Type text
  paste     Send a bracketed paste
  resize    Resize the terminal
  wait      Wait for a semantic screen or process condition
  artifact  Capture the current session artifacts
  stop      Stop the session and child process

Run `tui-driver session <command> --help` for command-specific help."#;

const START_HELP: &str = r#"Usage: tui-driver session start [options] -- <command...>

Options:
      --cols <COLS>            Terminal columns [default: 80]
      --rows <ROWS>            Terminal rows [default: 24]
      --cwd <PATH>             Child working directory [default: current directory]
      --env <NAME=VALUE>       Child environment variable; may be repeated
      --socket <PATH>          Session socket path
      --artifacts-dir <DIR>    Write artifacts on stop
  -h, --help                   Print help"#;

const SCREEN_HELP: &str = r#"Usage: tui-driver session screen [options]

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
      --json           Print the structured screen snapshot
  -h, --help           Print help"#;
const KEY_HELP: &str = r#"Usage: tui-driver session key [options] <key-name>

Key names: Enter, Escape, Tab, Backspace, Up, Down, Left, Right, CtrlC, CtrlO,
or any single character.

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
  -h, --help           Print help"#;
const TYPE_HELP: &str = r#"Usage: tui-driver session type [options] <text>

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
  -h, --help           Print help"#;
const PASTE_HELP: &str = r#"Usage: tui-driver session paste [options] <text>

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
  -h, --help           Print help"#;
const RESIZE_HELP: &str = r#"Usage: tui-driver session resize [options] <cols> <rows>

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
  -h, --help           Print help"#;
const WAIT_HELP: &str = r#"Usage: tui-driver session wait [--socket <PATH>] <condition> [--timeout <MS>]

Conditions (choose one):
  --text <TEXT>       Wait until the screen contains text
  --regex <REGEX>     Wait until the screen matches a regex
  --not-text <TEXT>   Wait until the screen no longer contains text
  --idle <MS>         Wait until screen output is idle for this duration
  --exit              Wait until the child exits

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
      --timeout <MS>   Maximum wait duration [default: 5000]
  -h, --help           Print help"#;
const ARTIFACT_HELP: &str = r#"Usage: tui-driver session artifact [options]

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
      --out <DIR>      Artifact output root [default: value supplied at session start]
  -h, --help           Print help"#;
const STOP_HELP: &str = r#"Usage: tui-driver session stop [options]

Options:
      --socket <PATH>  Session socket [default: discover the only active session]
  -h, --help           Print help"#;

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 5_000;
const NON_WAIT_CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(60);
const WAIT_PROTOCOL_OVERHEAD: Duration = Duration::from_secs(2);

// --- Protocol types ---

#[derive(Debug, Deserialize)]
struct Request {
    cmd: String,
    #[serde(default)]
    json: bool,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    condition: Option<String>,
    #[serde(default)]
    regex: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    idle_ms: Option<u64>,
    #[serde(default)]
    out_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct ActionRecord {
    sequence: usize,
    t_ms: u64,
    duration_ms: u64,
    kind: String,
    status: String,
    request: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Clone)]
struct ArtifactState {
    status: &'static str,
    exit_code: Option<u32>,
    termination: Option<&'static str>,
    finished_at: Option<String>,
}

#[derive(Clone)]
struct TerminalState {
    exit_code: Option<u32>,
    termination: &'static str,
    finished_at: String,
}

// --- Server ---

struct SessionServer {
    driver: PtyDriver,
    spec: CommandSpec,
    artifacts_dir: Option<PathBuf>,
    socket_path: PathBuf,
    session_id: String,
    started_at: String,
    run_start: Instant,
    actions: Vec<ActionRecord>,
    terminal: Option<TerminalState>,
}

impl SessionServer {
    fn handle_request(&mut self, req: &Request) -> Value {
        if req.cmd == "artifact" {
            return self.cmd_artifact(req.out_dir.as_deref());
        }
        if req.cmd == "stop" {
            return self.cmd_stop();
        }

        let t_ms = self.run_start.elapsed().as_millis() as u64;
        let started = Instant::now();
        let response = match req.cmd.as_str() {
            "screen" => self.cmd_screen(req.json),
            "key" => self.cmd_key(req.key.as_deref()),
            "type" => self.cmd_type(req.text.as_deref()),
            "paste" => self.cmd_paste(req.text.as_deref()),
            "resize" => self.cmd_resize(req.cols, req.rows),
            "wait" => self.cmd_wait(req),
            other => json!({"ok": false, "error": format!("unknown command: {other:?}")}),
        };
        if matches!(
            req.cmd.as_str(),
            "screen" | "key" | "type" | "paste" | "resize" | "wait"
        ) {
            self.record_action(req, &response, t_ms, started.elapsed());
        }
        response
    }

    fn record_action(&mut self, req: &Request, response: &Value, t_ms: u64, duration: Duration) {
        let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
        self.actions.push(ActionRecord {
            sequence: self.actions.len(),
            t_ms,
            duration_ms: duration.as_millis() as u64,
            kind: req.cmd.clone(),
            status: if ok { "pass" } else { "fail" }.into(),
            request: action_request(req),
            error: response
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }

    fn cmd_screen(&self, as_json: bool) -> Value {
        match self.driver.snapshot() {
            Ok(snap) => {
                if as_json {
                    match serde_json::to_value(&snap) {
                        Ok(v) => json!({"ok": true, "screen": v}),
                        Err(e) => json!({"ok": false, "error": format!("serialize: {e}")}),
                    }
                } else {
                    json!({"ok": true, "screen": snap.plain_text})
                }
            }
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn cmd_key(&mut self, key: Option<&str>) -> Value {
        let Some(key_name) = key else {
            return json!({"ok": false, "error": "missing \"key\" field"});
        };
        match Key::parse(key_name) {
            Ok(k) => match self.driver.send_key(k) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
            },
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn cmd_type(&mut self, text: Option<&str>) -> Value {
        let Some(text) = text else {
            return json!({"ok": false, "error": "missing \"text\" field"});
        };
        match self.driver.send_text(text) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn cmd_paste(&mut self, text: Option<&str>) -> Value {
        let Some(text) = text else {
            return json!({"ok": false, "error": "missing \"text\" field"});
        };
        match self.driver.send_paste(text) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn cmd_resize(&mut self, cols: Option<u16>, rows: Option<u16>) -> Value {
        let (Some(cols), Some(rows)) = (cols, rows) else {
            return json!({"ok": false, "error": "resize requires \"cols\" and \"rows\""});
        };
        match self.driver.resize(cols, rows) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn cmd_wait(&mut self, req: &Request) -> Value {
        let Some(condition) = req.condition.as_deref() else {
            return json!({"ok": false, "error": "missing \"condition\" field"});
        };
        let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS));

        let cond = match condition {
            "text" => match req.text.as_deref() {
                Some(t) => WaitCondition::Text(t.to_string()),
                None => return json!({"ok": false, "error": "wait text requires \"text\" field"}),
            },
            "regex" => match req.regex.as_deref() {
                Some(r) => match regex::Regex::new(r) {
                    Ok(re) => WaitCondition::Regex(re),
                    Err(e) => return json!({"ok": false, "error": format!("invalid regex: {e}")}),
                },
                None => return json!({"ok": false, "error": "wait regex requires \"regex\" field"}),
            },
            "not_text" => match req.text.as_deref() {
                Some(t) => WaitCondition::NotText(t.to_string()),
                None => {
                    return json!({"ok": false, "error": "wait not_text requires \"text\" field"});
                }
            },
            "idle" => {
                let idle = req.idle_ms.unwrap_or(300);
                WaitCondition::IdleMs(idle)
            }
            "exit" => WaitCondition::Exit,
            other => {
                return json!({"ok": false, "error": format!("unknown wait condition: {other:?}")});
            }
        };

        match self.driver.wait(&cond, timeout) {
            Ok(elapsed) => {
                let mut resp = json!({"ok": true, "elapsed_ms": elapsed.as_millis() as u64});
                if matches!(cond, WaitCondition::Exit) {
                    match self.observe_natural_terminal() {
                        Ok(Some(terminal)) => {
                            let object = resp.as_object_mut().expect("json object");
                            if let Some(exit_code) = terminal.exit_code {
                                object.insert("exit_code".into(), exit_code.into());
                            }
                            object.insert("finished_at".into(), terminal.finished_at.into());
                        }
                        Ok(None) => {}
                        Err(error) => {
                            return json!({"ok": false, "error": format!("poll child after exit wait: {error:#}")});
                        }
                    }
                }
                resp
            }
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn cmd_artifact(&mut self, out_dir: Option<&str>) -> Value {
        let dir = match out_dir
            .map(PathBuf::from)
            .or_else(|| self.artifacts_dir.clone())
        {
            Some(d) => d,
            None => {
                return json!({"ok": false, "error": "no out_dir specified and no --artifacts-dir set at start"});
            }
        };

        let state = match self.artifact_state() {
            Ok(state) => state,
            Err(e) => return json!({"ok": false, "error": format!("poll child: {e:#}")}),
        };

        match self.write_artifacts(&dir, &state) {
            Ok(path) => {
                json!({"ok": true, "path": path.display().to_string(), "artifact_complete": true})
            }
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn artifact_path(&self, base_dir: &Path) -> PathBuf {
        base_dir.join(format!("{}-session", self.session_id))
    }

    fn artifact_state(&mut self) -> Result<ArtifactState> {
        self.observe_natural_terminal()?;

        Ok(match &self.terminal {
            Some(terminal) => ArtifactState {
                status: "exited",
                exit_code: terminal.exit_code,
                termination: Some(terminal.termination),
                finished_at: Some(terminal.finished_at.clone()),
            },
            None => ArtifactState {
                status: "running",
                exit_code: None,
                termination: None,
                finished_at: None,
            },
        })
    }

    fn observe_natural_terminal(&mut self) -> Result<Option<TerminalState>> {
        if self.terminal.is_none()
            && let Some(exit_code) = self.driver.try_exit_code()?
        {
            self.terminal = Some(TerminalState {
                exit_code: Some(exit_code),
                termination: "natural",
                finished_at: util::utc_iso(),
            });
        }
        Ok(self.terminal.clone())
    }

    fn write_artifacts(&self, base_dir: &Path, state: &ArtifactState) -> Result<PathBuf> {
        let dir = self.artifact_path(base_dir);
        fs::create_dir_all(&dir).with_context(|| format!("cannot create artifact dir {dir:?}"))?;

        // Invalidate any prior complete capture before refreshing stable files.
        // A crash or mid-write error must never leave stale evidence marked complete.
        write_json(
            &dir.join("run.json"),
            &self.run_metadata(state, false, Some("capture in progress".into())),
        )?;
        let result = self.write_artifact_files(&dir, state);
        if let Err(error) = &result {
            let _ = write_json(
                &dir.join("run.json"),
                &self.run_metadata(state, false, Some(format!("{error:#}"))),
            );
        }
        result?;

        Ok(dir)
    }

    fn write_artifact_files(&self, dir: &Path, state: &ArtifactState) -> Result<()> {
        write_json(
            &dir.join("command.json"),
            &serde_json::to_value(&self.spec)?,
        )?;

        let mut action_lines = String::new();
        for action in &self.actions {
            action_lines.push_str(&serde_json::to_string(action)?);
            action_lines.push('\n');
        }
        fs::write(dir.join("actions.jsonl"), action_lines).context("write actions.jsonl")?;

        let snap = self.driver.snapshot()?;
        fs::write(dir.join("screen-final.txt"), &snap.plain_text)
            .context("write screen-final.txt")?;
        write_json(
            &dir.join("screen-final.json"),
            &serde_json::to_value(&snap)?,
        )?;
        fs::write(dir.join("pty.raw"), self.driver.raw_log()?).context("write pty.raw")?;

        let duration_ms = self.run_start.elapsed().as_millis() as u64;
        let action_timings: Vec<Value> = self
            .actions
            .iter()
            .map(|action| {
                json!({
                    "sequence": action.sequence,
                    "kind": action.kind,
                    "t_ms": action.t_ms,
                    "duration_ms": action.duration_ms,
                    "status": action.status,
                })
            })
            .collect();
        write_json(
            &dir.join("timing.json"),
            &json!({
                "duration_ms": duration_ms,
                "actions_count": self.actions.len(),
                "actions": action_timings,
            }),
        )?;

        let reproduction_actions: Vec<Value> = self
            .actions
            .iter()
            .filter(|action| action.kind != "screen")
            .map(|action| action.request.clone())
            .collect();
        write_json(
            &dir.join("reproduction.json"),
            &json!({
                "safe_to_auto_execute": false,
                "description": "Non-executable record of the exact command and mutating/wait requests. Review all argv, environment, and input data before manual reproduction.",
                "command": self.spec,
                "requests": reproduction_actions,
            }),
        )?;

        let notes = format!(
            "# Session notes: {}\n\n- status: {}\n- exit_code: {:?}\n- termination: {:?}\n- actions: {}\n\nArtifacts can contain sensitive command arguments, environment values, typed or pasted input, rendered screen text, and raw PTY bytes. Review before sharing.\n",
            self.session_id,
            state.status,
            state.exit_code,
            state.termination,
            self.actions.len(),
        );
        fs::write(dir.join("notes.md"), notes).context("write notes.md")?;

        // Written last: a complete run record means every other required file succeeded.
        write_json(&dir.join("run.json"), &self.run_metadata(state, true, None))?;
        Ok(())
    }

    fn run_metadata(
        &self,
        state: &ArtifactState,
        artifact_complete: bool,
        artifact_error: Option<String>,
    ) -> Value {
        json!({
            "run_id": self.session_id,
            "session_id": self.session_id,
            "mode": "session",
            "started_at": self.started_at,
            "captured_at": util::utc_iso(),
            "finished_at": state.finished_at,
            "status": state.status,
            "exit_code": state.exit_code,
            "termination": state.termination,
            "artifact_complete": artifact_complete,
            "artifact_error": artifact_error,
        })
    }

    fn cmd_stop(&mut self) -> Value {
        let poll_error = match self.observe_natural_terminal() {
            Ok(_) => None,
            Err(error) => Some(format!("{error:#}")),
        };
        let shutdown = self.driver.shutdown();
        if self.terminal.is_none() {
            self.terminal = Some(TerminalState {
                exit_code: shutdown.as_ref().ok().copied().flatten(),
                termination: "requested",
                finished_at: util::utc_iso(),
            });
        }
        let terminal = self
            .terminal
            .clone()
            .expect("terminal state set after shutdown");
        let state = ArtifactState {
            status: "stopped",
            exit_code: terminal.exit_code,
            termination: Some(terminal.termination),
            finished_at: Some(terminal.finished_at),
        };

        let artifact = self.artifacts_dir.clone().map(|root| {
            let path = self.artifact_path(&root);
            match self.write_artifacts(&root, &state) {
                Ok(path) => json!({"path": path.display().to_string(), "complete": true}),
                Err(error) => json!({
                    "path": path.display().to_string(),
                    "complete": false,
                    "error": format!("{error:#}"),
                }),
            }
        });
        let socket_cleanup = match fs::remove_file(&self.socket_path) {
            Ok(()) => None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => Some(format!("remove socket {:?}: {error}", self.socket_path)),
        };

        let mut errors = Vec::new();
        if let Some(error) = poll_error {
            errors.push(json!({"kind": "poll", "error": error}));
        }
        if let Err(error) = &shutdown {
            errors.push(json!({"kind": "shutdown", "error": format!("{error:#}")}));
        }
        if let Some(value) = &artifact
            && value.get("complete").and_then(Value::as_bool) == Some(false)
        {
            errors.push(json!({
                "kind": "artifact",
                "error": value.get("error").cloned().unwrap_or(Value::Null),
            }));
        }
        if let Some(error) = socket_cleanup {
            errors.push(json!({"kind": "socket_cleanup", "error": error}));
        }

        json!({
            "ok": errors.is_empty(),
            "stopped": true,
            "exit_code": state.exit_code,
            "artifact": artifact,
            "errors": errors,
        })
    }

    fn serve(&mut self, listener: UnixListener) {
        // Non-blocking accept would add complexity; instead, set a read timeout
        // per connection so a crashed client doesn't wedge the server.
        for stream in listener.incoming() {
            match stream {
                Ok(conn) => {
                    let should_stop = self.handle_connection(conn);
                    if should_stop {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("tui-driver session: accept error: {e}");
                }
            }
        }
    }

    /// Handle one client connection. Returns true if the server should stop.
    fn handle_connection(&mut self, stream: UnixStream) -> bool {
        // 30s read timeout: if a client connects but never sends, we recover.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));

        let mut reader = BufReader::new(&stream);
        let mut line = String::new();

        match reader.read_line(&mut line) {
            Ok(0) => return false,
            Err(e) => {
                let resp = json!({"ok": false, "error": format!("read error: {e}")});
                let _ = write_response(&stream, &resp);
                return false;
            }
            Ok(_) => {}
        }

        let req: Request = match serde_json::from_str(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                let resp = json!({"ok": false, "error": format!("invalid JSON: {e}")});
                let _ = write_response(&stream, &resp);
                return false;
            }
        };

        let is_stop = req.cmd == "stop";
        let resp = self.handle_request(&req);
        let _ = write_response(&stream, &resp);
        is_stop
    }
}

fn write_response(mut stream: &UnixStream, value: &Value) -> Result<()> {
    let mut buf = serde_json::to_string(value)?;
    buf.push('\n');
    stream.write_all(buf.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn action_request(req: &Request) -> Value {
    match req.cmd.as_str() {
        "screen" => json!({"cmd": "screen", "json": req.json}),
        "key" => json!({"cmd": "key", "key": req.key}),
        "type" => json!({"cmd": "type", "text": req.text}),
        "paste" => json!({"cmd": "paste", "text": req.text}),
        "resize" => json!({"cmd": "resize", "cols": req.cols, "rows": req.rows}),
        "wait" => json!({
            "cmd": "wait",
            "condition": req.condition,
            "text": req.text,
            "regex": req.regex,
            "timeout_ms": req.timeout_ms,
            "idle_ms": req.idle_ms,
        }),
        _ => json!({"cmd": req.cmd}),
    }
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    let mut contents = serde_json::to_string_pretty(value)?;
    contents.push('\n');
    fs::write(path, contents).with_context(|| format!("write {path:?}"))
}

// --- CLI entry points ---

pub fn main(args: &[String]) -> Result<bool> {
    let Some((subcmd, rest)) = args.split_first() else {
        bail!(
            "usage: tui-driver session <start|screen|key|type|paste|resize|wait|artifact|stop> ..."
        );
    };

    if matches!(subcmd.as_str(), "-h" | "--help") {
        println!("{SESSION_HELP}");
        return Ok(true);
    }

    let option_region = if subcmd == "start" {
        &rest[..rest
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(rest.len())]
    } else {
        rest
    };
    if option_region
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        let help = match subcmd.as_str() {
            "start" => START_HELP,
            "screen" => SCREEN_HELP,
            "key" => KEY_HELP,
            "type" => TYPE_HELP,
            "paste" => PASTE_HELP,
            "resize" => RESIZE_HELP,
            "wait" => WAIT_HELP,
            "artifact" => ARTIFACT_HELP,
            "stop" => STOP_HELP,
            other => bail!("unknown session subcommand: {other:?}"),
        };
        println!("{help}");
        return Ok(true);
    }

    match subcmd.as_str() {
        "start" => cmd_start(rest),
        "screen" => cmd_client_screen(rest),
        "key" => cmd_client_key(rest),
        "type" => cmd_client_type(rest),
        "paste" => cmd_client_paste(rest),
        "resize" => cmd_client_resize(rest),
        "wait" => cmd_client_wait(rest),
        "artifact" => cmd_client_artifact(rest),
        "stop" => cmd_client(rest, "stop"),
        other => bail!("unknown session subcommand: {other:?}"),
    }
}

fn cmd_start(args: &[String]) -> Result<bool> {
    let mut cols: u16 = 80;
    let mut rows: u16 = 24;
    let mut cwd = std::env::current_dir()
        .context("cannot determine cwd")?
        .to_string_lossy()
        .into_owned();
    let mut env_pairs: Vec<(String, String)> = Vec::new();
    let mut socket_path: Option<PathBuf> = None;
    let mut artifacts_dir: Option<PathBuf> = None;
    let mut command_argv: Vec<String> = Vec::new();

    let mut it = args.iter();
    let mut saw_separator = false;
    while let Some(arg) = it.next() {
        if arg == "--" {
            saw_separator = true;
            command_argv = it.cloned().collect();
            break;
        }
        match arg.as_str() {
            "--cols" => {
                cols = it
                    .next()
                    .context("--cols requires a value")?
                    .parse()
                    .context("--cols must be a number")?;
            }
            "--rows" => {
                rows = it
                    .next()
                    .context("--rows requires a value")?
                    .parse()
                    .context("--rows must be a number")?;
            }
            "--cwd" => {
                cwd = it.next().context("--cwd requires a value")?.to_string();
            }
            "--env" => {
                let kv = it.next().context("--env requires NAME=VALUE")?;
                let (name, value) = kv
                    .split_once('=')
                    .with_context(|| format!("--env value {kv:?} is not NAME=VALUE"))?;
                env_pairs.push((name.to_string(), value.to_string()));
            }
            "--socket" => {
                socket_path = Some(PathBuf::from(
                    it.next().context("--socket requires a path")?,
                ));
            }
            "--artifacts-dir" => {
                artifacts_dir = Some(PathBuf::from(
                    it.next().context("--artifacts-dir requires a path")?,
                ));
            }
            other => bail!("unexpected argument before --: {other:?}"),
        }
    }

    if !saw_separator || command_argv.is_empty() {
        bail!("usage: tui-driver session start [options] -- <command...>");
    }

    let socket_path = socket_path.unwrap_or_else(|| {
        let tmp = std::env::temp_dir();
        tmp.join(format!("tui-driver-{}.sock", std::process::id()))
    });

    // Clean up stale socket file
    if socket_path.exists() {
        fs::remove_file(&socket_path)
            .with_context(|| format!("cannot remove stale socket {socket_path:?}"))?;
    }

    let spec = CommandSpec {
        argv: command_argv,
        cwd,
        env: env_pairs,
        cols,
        rows,
    };

    let session_id = format!("{}-{}", util::utc_stamp(), std::process::id());
    let started_at = util::utc_iso();
    let run_start = Instant::now();
    let spawn_started = Instant::now();
    let driver = PtyDriver::spawn(&spec)?;
    let spawn_duration = spawn_started.elapsed();
    let listener =
        UnixListener::bind(&socket_path).with_context(|| format!("bind {socket_path:?}"))?;

    // Print socket path as the first line so the caller can capture it.
    println!("{}", socket_path.display());
    // Flush to ensure the line is available before we block on accept.
    std::io::stdout().flush().context("flush stdout")?;

    let actions = vec![ActionRecord {
        sequence: 0,
        t_ms: 0,
        duration_ms: spawn_duration.as_millis() as u64,
        kind: "start".into(),
        status: "pass".into(),
        request: json!({
            "cmd": "start",
            "argv": spec.argv,
            "cols": spec.cols,
            "rows": spec.rows,
        }),
        error: None,
    }];
    let mut server = SessionServer {
        driver,
        spec,
        artifacts_dir,
        socket_path: socket_path.clone(),
        session_id,
        started_at,
        run_start,
        actions,
        terminal: None,
    };
    server.serve(listener);

    // Clean up socket on normal exit
    let _ = fs::remove_file(&socket_path);
    Ok(true)
}

// --- Client helpers ---

fn parse_socket_args(args: &[String]) -> Result<(Option<PathBuf>, Vec<String>)> {
    let mut socket: Option<PathBuf> = None;
    let mut remaining = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--socket" {
            socket = Some(PathBuf::from(
                it.next().context("--socket requires a path")?,
            ));
        } else {
            remaining.push(arg.clone());
        }
    }
    Ok((socket, remaining))
}

fn resolve_socket(socket: Option<PathBuf>) -> Result<PathBuf> {
    socket.map_or_else(find_default_socket, Ok)
}

fn find_default_socket() -> Result<PathBuf> {
    let tmp = std::env::temp_dir();
    let mut found: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(&tmp) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("tui-driver-")
                && name_str.ends_with(".sock")
                && socket_is_live_or_uncertain(&entry.path())
            {
                found.push(entry.path());
            }
        }
    }
    match found.len() {
        0 => bail!("no tui-driver session sockets found in {tmp:?}; start a session first"),
        1 => Ok(found.into_iter().next().expect("checked len=1")),
        _ => {
            let list: Vec<String> = found.iter().map(|p| p.display().to_string()).collect();
            bail!(
                "multiple tui-driver sessions found; specify --socket:\n  {}",
                list.join("\n  ")
            );
        }
    }
}

/// Probe a discovery candidate before treating it as an active session.
///
/// A refused connection is the normal residue of a server that exited without
/// unlinking its socket. It is ignored but left untouched: unlinking after a
/// probe would introduce a race with another process replacing the path.
/// Unknown failures remain in the candidate set so discovery never silently
/// bypasses a possibly live session that merely could not be reached.
fn socket_is_live_or_uncertain(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_socket() {
        return false;
    }

    match UnixStream::connect(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn send_request(socket_path: &Path, request: &Value) -> Result<Value> {
    let stream =
        UnixStream::connect(socket_path).with_context(|| format!("connect {socket_path:?}"))?;
    configure_client_stream(&stream, request)?;

    let mut buf = serde_json::to_string(request)?;
    buf.push('\n');
    (&stream)
        .write_all(buf.as_bytes())
        .context("write request")?;
    (&stream).flush().context("flush")?;

    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    reader.read_line(&mut line).context("read response")?;
    let resp: Value = serde_json::from_str(line.trim()).context("parse response JSON")?;
    Ok(resp)
}

fn configure_client_stream(stream: &UnixStream, request: &Value) -> Result<()> {
    stream
        .set_read_timeout(Some(client_read_timeout(request)))
        .context("set read timeout")
}

fn client_read_timeout(request: &Value) -> Duration {
    if request.get("cmd").and_then(Value::as_str) != Some("wait") {
        return NON_WAIT_CLIENT_READ_TIMEOUT;
    }

    let wait_timeout_ms = request
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
    Duration::from_millis(wait_timeout_ms).saturating_add(WAIT_PROTOCOL_OVERHEAD)
}

fn print_result(resp: &Value) -> bool {
    if let Some(screen) = resp.get("screen") {
        if let Some(text) = screen.as_str() {
            println!("{text}");
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(screen).unwrap_or_default()
            );
        }
    } else {
        println!("{}", serde_json::to_string_pretty(resp).unwrap_or_default());
    }
    resp.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)
}

fn cmd_client(args: &[String], cmd: &str) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    if !remaining.is_empty() {
        bail!("unexpected {cmd} argument: {:?}", remaining[0]);
    }
    let socket = resolve_socket(socket)?;
    let resp = send_request(&socket, &json!({"cmd": cmd}))?;
    Ok(print_result(&resp))
}

fn cmd_client_screen(args: &[String]) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    if let Some(arg) = remaining.iter().find(|arg| arg.as_str() != "--json") {
        bail!("unexpected screen argument: {arg:?}");
    }
    let as_json = remaining.iter().any(|arg| arg == "--json");
    let socket = resolve_socket(socket)?;
    let resp = send_request(&socket, &json!({"cmd": "screen", "json": as_json}))?;
    Ok(print_result(&resp))
}

fn cmd_client_key(args: &[String]) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    let [key] = remaining.as_slice() else {
        bail!("usage: tui-driver session key [--socket PATH] <key-name>");
    };
    let socket = resolve_socket(socket)?;
    let resp = send_request(&socket, &json!({"cmd": "key", "key": key}))?;
    Ok(print_result(&resp))
}

fn cmd_client_type(args: &[String]) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    let [text] = remaining.as_slice() else {
        bail!("usage: tui-driver session type [--socket PATH] <text>");
    };
    let socket = resolve_socket(socket)?;
    let resp = send_request(&socket, &json!({"cmd": "type", "text": text}))?;
    Ok(print_result(&resp))
}

fn cmd_client_paste(args: &[String]) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    let [text] = remaining.as_slice() else {
        bail!("usage: tui-driver session paste [--socket PATH] <text>");
    };
    let socket = resolve_socket(socket)?;
    let resp = send_request(&socket, &json!({"cmd": "paste", "text": text}))?;
    Ok(print_result(&resp))
}

fn cmd_client_resize(args: &[String]) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    if remaining.len() != 2 {
        bail!("usage: tui-driver session resize [--socket PATH] <cols> <rows>");
    }
    let cols: u16 = remaining[0].parse().context("cols must be a number")?;
    let rows: u16 = remaining[1].parse().context("rows must be a number")?;
    let socket = resolve_socket(socket)?;
    let resp = send_request(
        &socket,
        &json!({"cmd": "resize", "cols": cols, "rows": rows}),
    )?;
    Ok(print_result(&resp))
}

fn cmd_client_wait(args: &[String]) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    let mut request = json!({"cmd": "wait"});
    let obj = request.as_object_mut().expect("json object");

    let mut it = remaining.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--text" => {
                let val = it.next().context("--text requires a value")?;
                obj.insert("condition".into(), "text".into());
                obj.insert("text".into(), val.clone().into());
            }
            "--regex" => {
                let val = it.next().context("--regex requires a value")?;
                obj.insert("condition".into(), "regex".into());
                obj.insert("regex".into(), val.clone().into());
            }
            "--not-text" => {
                let val = it.next().context("--not-text requires a value")?;
                obj.insert("condition".into(), "not_text".into());
                obj.insert("text".into(), val.clone().into());
            }
            "--idle" => {
                let val = it.next().context("--idle requires a value")?;
                let ms: u64 = val.parse().context("--idle value must be a number")?;
                obj.insert("condition".into(), "idle".into());
                obj.insert("idle_ms".into(), ms.into());
            }
            "--exit" => {
                obj.insert("condition".into(), "exit".into());
            }
            "--timeout" => {
                let val = it.next().context("--timeout requires a value")?;
                let ms: u64 = val.parse().context("--timeout value must be a number")?;
                obj.insert("timeout_ms".into(), ms.into());
            }
            other => bail!("unexpected wait argument: {other:?}"),
        }
    }

    if !obj.contains_key("condition") {
        bail!(
            "usage: tui-driver session wait [--socket PATH] --text|--regex|--not-text|--idle|--exit [--timeout MS]"
        );
    }

    let socket = resolve_socket(socket)?;
    let resp = send_request(&socket, &request)?;
    Ok(print_result(&resp))
}

fn cmd_client_artifact(args: &[String]) -> Result<bool> {
    let (socket, remaining) = parse_socket_args(args)?;
    let mut out_dir: Option<String> = None;
    let mut it = remaining.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--out" => {
                out_dir = Some(it.next().context("--out requires a path")?.clone());
            }
            other => bail!("unexpected artifact argument: {other:?}"),
        }
    }
    let mut request = json!({"cmd": "artifact"});
    if let Some(dir) = out_dir {
        request
            .as_object_mut()
            .expect("json object")
            .insert("out_dir".into(), dir.into());
    }
    let socket = resolve_socket(socket)?;
    let resp = send_request(&socket, &request)?;
    Ok(print_result(&resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_wait_commands_preserve_the_bounded_client_timeout() {
        for command in [
            "screen", "key", "type", "paste", "resize", "artifact", "stop",
        ] {
            assert_eq!(
                client_read_timeout(&json!({"cmd": command, "timeout_ms": 120_000})),
                NON_WAIT_CLIENT_READ_TIMEOUT
            );
        }
    }

    #[test]
    fn request_timeout_is_applied_to_the_client_socket() {
        let (client, _server) = UnixStream::pair().expect("UnixStream pair should be available");
        let request = json!({"cmd": "wait", "timeout_ms": 120_000});

        configure_client_stream(&client, &request).expect("client stream should be configured");

        assert_eq!(
            client
                .read_timeout()
                .expect("read timeout should be readable"),
            Some(Duration::from_secs(122))
        );
    }

    #[test]
    fn wait_client_timeout_defaults_to_the_server_timeout_plus_overhead() {
        assert_eq!(
            client_read_timeout(&json!({"cmd": "wait"})),
            Duration::from_millis(DEFAULT_WAIT_TIMEOUT_MS) + WAIT_PROTOCOL_OVERHEAD
        );
    }

    #[test]
    fn wait_client_timeout_propagates_requests_beyond_sixty_seconds() {
        let requested = 120_000;

        assert_eq!(
            client_read_timeout(&json!({"cmd": "wait", "timeout_ms": requested})),
            Duration::from_millis(requested) + WAIT_PROTOCOL_OVERHEAD
        );
    }

    #[test]
    fn wait_client_timeout_handles_the_largest_cli_timeout() {
        let maximum_cli_timeout = Duration::from_millis(u64::MAX);

        assert_eq!(
            client_read_timeout(&json!({"cmd": "wait", "timeout_ms": u64::MAX})),
            maximum_cli_timeout.saturating_add(WAIT_PROTOCOL_OVERHEAD)
        );
    }
}
