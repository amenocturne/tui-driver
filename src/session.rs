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
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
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

// --- Server ---

struct SessionServer {
    driver: PtyDriver,
    artifacts_dir: Option<PathBuf>,
    socket_path: PathBuf,
}

impl SessionServer {
    fn handle_request(&mut self, req: &Request) -> Value {
        match req.cmd.as_str() {
            "screen" => self.cmd_screen(req.json),
            "key" => self.cmd_key(req.key.as_deref()),
            "type" => self.cmd_type(req.text.as_deref()),
            "paste" => self.cmd_paste(req.text.as_deref()),
            "resize" => self.cmd_resize(req.cols, req.rows),
            "wait" => self.cmd_wait(req),
            "artifact" => self.cmd_artifact(req.out_dir.as_deref()),
            "stop" => self.cmd_stop(),
            other => json!({"ok": false, "error": format!("unknown command: {other:?}")}),
        }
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
                if matches!(cond, WaitCondition::Exit)
                    && let Ok(Some(code)) = self.driver.try_exit_code()
                {
                    resp.as_object_mut()
                        .expect("json object")
                        .insert("exit_code".into(), code.into());
                }
                resp
            }
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn cmd_artifact(&self, out_dir: Option<&str>) -> Value {
        let dir = match out_dir
            .map(PathBuf::from)
            .or_else(|| self.artifacts_dir.clone())
        {
            Some(d) => d,
            None => {
                return json!({"ok": false, "error": "no out_dir specified and no --artifacts-dir set at start"});
            }
        };

        match self.write_artifacts(&dir) {
            Ok(path) => json!({"ok": true, "path": path.display().to_string()}),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        }
    }

    fn write_artifacts(&self, base_dir: &Path) -> Result<PathBuf> {
        let stamp = util::utc_stamp();
        let dir = base_dir.join(format!("{stamp}-session"));
        fs::create_dir_all(&dir).with_context(|| format!("cannot create artifact dir {dir:?}"))?;

        let snap = self.driver.snapshot()?;
        fs::write(dir.join("screen-final.txt"), &snap.plain_text)
            .context("write screen-final.txt")?;

        let snap_json = serde_json::to_string_pretty(&snap)?;
        fs::write(dir.join("screen-final.json"), format!("{snap_json}\n"))
            .context("write screen-final.json")?;

        fs::write(dir.join("pty.raw"), self.driver.raw_log()?).context("write pty.raw")?;

        Ok(dir)
    }

    fn cmd_stop(&mut self) -> Value {
        // Save artifacts if configured
        if let Some(dir) = &self.artifacts_dir {
            let _ = self.write_artifacts(dir);
        }
        // Shutdown kills the child if alive
        let exit_code = self.driver.shutdown().ok().flatten();
        // Clean up socket
        let _ = fs::remove_file(&self.socket_path);
        let mut resp = json!({"ok": true, "stopped": true});
        if let Some(code) = exit_code {
            resp.as_object_mut()
                .expect("json object")
                .insert("exit_code".into(), code.into());
        }
        resp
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

    let driver = PtyDriver::spawn(&spec)?;
    let listener =
        UnixListener::bind(&socket_path).with_context(|| format!("bind {socket_path:?}"))?;

    // Print socket path as the first line so the caller can capture it.
    println!("{}", socket_path.display());
    // Flush to ensure the line is available before we block on accept.
    std::io::stdout().flush().context("flush stdout")?;

    let mut server = SessionServer {
        driver,
        artifacts_dir,
        socket_path: socket_path.clone(),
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
