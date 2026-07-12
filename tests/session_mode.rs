#[allow(dead_code)]
mod support;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::fixtures::{Fixture, binary_path};

const DRIVER: &str = env!("CARGO_BIN_EXE_tui-driver");
const PROCESS_TIMEOUT: Duration = Duration::from_secs(5);
const START_TIMEOUT: Duration = Duration::from_secs(3);
const WRAPPED_FIXTURE_READY_TIMEOUT_MS: &str = "10000";

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = Path::new("/tmp").join(format!("tds-{}-{id}-{label}", std::process::id()));
        fs::create_dir(&path).expect("test directory should be uniquely created");
        Self { path }
    }

    fn join(&self, path: impl AsRef<Path>) -> PathBuf {
        self.path.join(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Session {
    socket: PathBuf,
    server: Option<Child>,
    _stdout: BufReader<ChildStdout>,
}

impl Session {
    fn start(
        fixture: Fixture,
        socket: PathBuf,
        artifacts_dir: Option<&Path>,
        size: Option<(u16, u16)>,
    ) -> Self {
        Self::start_command(
            [binary_path(fixture).into_os_string()],
            socket,
            artifacts_dir,
            size,
        )
    }

    fn start_command<I, S>(
        command_argv: I,
        socket: PathBuf,
        artifacts_dir: Option<&Path>,
        size: Option<(u16, u16)>,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let tmpdir = socket
            .parent()
            .expect("test socket should have a parent")
            .to_owned();
        let mut command = Command::new(DRIVER);
        command
            .env("TMPDIR", &tmpdir)
            .args(["session", "start", "--socket"])
            .arg(&socket);
        if let Some(artifacts_dir) = artifacts_dir {
            command.arg("--artifacts-dir").arg(artifacts_dir);
        }
        if let Some((cols, rows)) = size {
            command.args(["--cols", &cols.to_string(), "--rows", &rows.to_string()]);
        }
        command
            .arg("--")
            .args(command_argv)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut server = command.spawn().expect("session server should start");
        let stdout = server.stdout.take().expect("server stdout should be piped");
        let (announcement_tx, announcement_rx) = mpsc::sync_channel(1);
        let announcement_reader = thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            let mut line = String::new();
            let result = stdout.read_line(&mut line);
            let _ = announcement_tx.send((result, line, stdout));
        });
        let (read_result, announced_socket, stdout) =
            match announcement_rx.recv_timeout(START_TIMEOUT) {
                Ok(announcement) => announcement,
                Err(error) => {
                    stop_or_kill(&mut server, &socket);
                    let _ = announcement_reader.join();
                    panic!(
                        "session start did not announce its socket within {}ms: {error}",
                        START_TIMEOUT.as_millis()
                    );
                }
            };
        announcement_reader
            .join()
            .expect("announcement reader should not panic");
        let session = Self {
            socket,
            server: Some(server),
            _stdout: stdout,
        };
        let bytes_read = read_result.expect("session start should announce its socket");
        assert!(
            bytes_read > 0,
            "session start exited before announcing a socket"
        );
        assert_eq!(announced_socket.trim(), session.socket.to_string_lossy());
        assert!(session.socket.exists(), "announced socket should exist");
        session
    }

    fn command<I, S>(&self, subcommand: &str, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new(DRIVER);
        command
            .env(
                "TMPDIR",
                self.socket
                    .parent()
                    .expect("test socket should have a parent"),
            )
            .args(["session", subcommand, "--socket"])
            .arg(&self.socket)
            .args(args);
        command.output().expect("session client should run")
    }

    fn success<I, S>(&self, subcommand: &str, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.command(subcommand, args);
        assert_success(&output, subcommand);
        output
    }

    fn stop(&mut self) -> Output {
        let output = self.command("stop", std::iter::empty::<&str>());
        assert_success(&output, "stop");
        self.reap_server();
        assert!(
            !self.socket.exists(),
            "stop should remove {}",
            self.socket.display()
        );
        output
    }

    fn reap_server(&mut self) {
        let Some(mut server) = self.server.take() else {
            return;
        };
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            if server
                .try_wait()
                .expect("server status should be readable")
                .is_some()
            {
                return;
            }
            if Instant::now() >= deadline {
                let _ = server.kill();
                let _ = server.wait();
                panic!("session server did not exit after stop");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.server.is_none() {
            return;
        }
        request_stop(&self.socket);
        if let Some(mut server) = self.server.take() {
            let deadline = Instant::now() + PROCESS_TIMEOUT;
            while Instant::now() < deadline {
                if matches!(server.try_wait(), Ok(Some(_))) {
                    let _ = fs::remove_file(&self.socket);
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = server.kill();
            let _ = server.wait();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

fn stop_or_kill(server: &mut Child, socket: &Path) {
    if socket.exists() {
        request_stop(socket);
    }
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    while Instant::now() < deadline {
        if matches!(server.try_wait(), Ok(Some(_))) {
            let _ = fs::remove_file(socket);
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = server.kill();
    let _ = server.wait();
    let _ = fs::remove_file(socket);
}

fn request_stop(socket: &Path) {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return;
    };
    let timeout = Some(Duration::from_millis(200));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let _ = stream.write_all(b"{\"cmd\":\"stop\"}\n");
    let _ = stream.flush();
}

fn socket_path(temp: &TestDir, label: &str) -> PathBuf {
    temp.join(format!("tui-driver-{label}.sock"))
}

fn assert_success(output: &Output, operation: &str) {
    assert!(
        output.status.success(),
        "{operation} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout should be UTF-8")
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout should be JSON")
}

fn wait_args(condition: &[&str]) -> Vec<OsString> {
    wait_args_with_timeout(condition, "2000")
}

fn wait_args_with_timeout(condition: &[&str], timeout_ms: &str) -> Vec<OsString> {
    condition
        .iter()
        .chain(["--timeout", timeout_ms].iter())
        .map(OsString::from)
        .collect()
}

fn artifact_directories(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .expect("artifact root should exist")
        .map(|entry| entry.expect("artifact entry should be readable").path())
        .filter(|path| path.is_dir())
        .collect()
}

fn socketless_command<I, S>(temp: &TestDir, subcommand: &str, args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(DRIVER)
        .env("TMPDIR", &temp.path)
        .args(["session", subcommand])
        .args(args)
        .output()
        .expect("socketless session client should run")
}

fn leave_stale_socket(path: &Path) {
    let listener = UnixListener::bind(path).expect("stale socket should bind");
    drop(listener);
    assert!(path.exists(), "dropping a listener should leave its socket");
}

fn process_exists(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("/bin/kill should be available")
        .success()
}

#[test]
fn drives_input_paste_resize_waits_and_artifacts_through_the_real_cli() {
    let temp = TestDir::new("interactive");
    let artifacts = temp.join("artifacts");
    let mut prompt = Session::start(
        Fixture::PromptInput,
        socket_path(&temp, "prompt"),
        Some(&artifacts),
        Some((90, 28)),
    );

    prompt.success("wait", wait_args(&["--text", "prompt> "]));
    prompt.success("wait", wait_args(&["--regex", "prompt[>]\\s"]));
    prompt.success("wait", wait_args(&["--not-text", "input:"]));
    prompt.success("wait", wait_args(&["--idle", "10"]));
    assert!(stdout(&prompt.success("screen", std::iter::empty::<&str>())).contains("prompt> "));

    let screen = json_stdout(&prompt.success("screen", ["--json"]));
    assert_eq!(screen["cols"], 90);
    assert_eq!(screen["rows"], 28);
    assert!(screen["lines"].as_array().is_some());

    prompt.success("type", ["typed-value"]);
    prompt.success("key", ["Enter"]);
    let exited = json_stdout(&prompt.success("wait", wait_args(&["--exit"])));
    assert_eq!(exited["exit_code"], 0);
    assert!(
        stdout(&prompt.success("screen", std::iter::empty::<&str>())).contains("input:typed-value")
    );

    let artifact = json_stdout(&prompt.success("artifact", ["--out", artifacts.to_str().unwrap()]));
    let artifact_path = PathBuf::from(artifact["path"].as_str().expect("artifact path"));
    assert!(artifact_path.join("screen-final.txt").is_file());
    assert!(artifact_path.join("screen-final.json").is_file());
    assert!(artifact_path.join("pty.raw").is_file());
    prompt.stop();

    let mut paste = Session::start(
        Fixture::BracketedPaste,
        socket_path(&temp, "paste"),
        None,
        None,
    );
    paste.success("wait", wait_args(&["--text", "paste:ready"]));
    paste.success("paste", ["line one\nline two"]);
    paste.success("wait", wait_args(&["--exit"]));
    assert!(
        stdout(&paste.success("screen", std::iter::empty::<&str>()))
            .contains("paste:line one\\nline two")
    );
    paste.stop();

    let mut resize = Session::start(
        Fixture::ResizeReport,
        socket_path(&temp, "resize"),
        None,
        Some((80, 24)),
    );
    resize.success("wait", wait_args(&["--text", "size:80x24"]));
    resize.success("resize", ["101", "33"]);
    resize.success("wait", wait_args(&["--text", "size:101x33"]));
    resize.success("key", ["q"]);
    resize.success("wait", wait_args(&["--exit"]));
    resize.stop();
}

#[test]
fn preserves_screen_exit_code_and_artifacts_after_child_exit() {
    let temp = TestDir::new("post-exit");
    let artifacts = temp.join("artifacts");
    let mut session = Session::start(
        Fixture::NonzeroExit,
        socket_path(&temp, "nonzero"),
        Some(&artifacts),
        None,
    );

    let exited = json_stdout(&session.success("wait", wait_args(&["--exit"])));
    assert_eq!(exited["ok"], true);
    assert_eq!(exited["exit_code"], 7);
    assert!(stdout(&session.success("screen", std::iter::empty::<&str>())).contains("exit:7"));

    let screen = json_stdout(&session.success("screen", ["--json"]));
    assert!(screen["plain_text"].as_str().unwrap().contains("exit:7"));

    let artifact = json_stdout(&session.success("artifact", std::iter::empty::<&str>()));
    let artifact_path = PathBuf::from(artifact["path"].as_str().expect("artifact path"));
    assert!(
        fs::read_to_string(artifact_path.join("screen-final.txt"))
            .expect("screen artifact")
            .contains("exit:7")
    );
    assert!(!fs::read(artifact_path.join("pty.raw")).unwrap().is_empty());

    let failed_wait = session.command("wait", wait_args(&["--text", "never-rendered"]));
    assert_eq!(failed_wait.status.code(), Some(1));
    assert!(stdout(&failed_wait).contains("can no longer be met"));
    session.stop();
}

#[test]
fn isolates_concurrent_sessions_and_requires_an_explicit_socket_for_discovery() {
    let temp = TestDir::new("discovery");
    let no_session = socketless_command(&temp, "screen", std::iter::empty::<&str>());
    assert_eq!(no_session.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&no_session.stderr).contains("no tui-driver session sockets found")
    );

    let mut first = Session::start(
        Fixture::PromptInput,
        socket_path(&temp, "concurrent-a"),
        None,
        None,
    );
    first.success("wait", wait_args(&["--text", "prompt> "]));
    let discovered = socketless_command(&temp, "screen", std::iter::empty::<&str>());
    assert_success(&discovered, "socketless screen with one session");
    assert!(stdout(&discovered).contains("prompt> "));

    let mut second = Session::start(
        Fixture::PromptInput,
        socket_path(&temp, "concurrent-b"),
        None,
        None,
    );

    second.success("wait", wait_args(&["--text", "prompt> "]));

    let discovery = socketless_command(&temp, "screen", std::iter::empty::<&str>());
    assert_eq!(discovery.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&discovery.stderr)
            .contains("multiple tui-driver sessions found; specify --socket")
    );

    first.success("type", ["first-only"]);
    first.success("key", ["Enter"]);
    first.success("wait", wait_args(&["--exit"]));
    assert!(
        stdout(&first.success("screen", std::iter::empty::<&str>())).contains("input:first-only")
    );
    assert!(!stdout(&second.success("screen", std::iter::empty::<&str>())).contains("first-only"));

    second.success("type", ["second-only"]);
    second.success("key", ["Enter"]);
    second.success("wait", wait_args(&["--exit"]));
    assert!(
        stdout(&second.success("screen", std::iter::empty::<&str>())).contains("input:second-only")
    );
    first.stop();
    second.stop();
}

#[test]
fn socketless_discovery_ignores_and_preserves_a_stale_socket() {
    let temp = TestDir::new("stale-discovery");
    let stale = socket_path(&temp, "stale");
    leave_stale_socket(&stale);

    let discovery = socketless_command(&temp, "screen", std::iter::empty::<&str>());

    assert_eq!(discovery.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&discovery.stderr).contains("no tui-driver session sockets found")
    );
    assert!(
        stale.exists(),
        "discovery should leave stale sockets untouched"
    );
}

#[test]
fn socketless_discovery_uses_one_live_session_beside_a_stale_socket() {
    let temp = TestDir::new("mixed-discovery");
    let stale = socket_path(&temp, "stale");
    leave_stale_socket(&stale);
    let mut live = Session::start(Fixture::PromptInput, socket_path(&temp, "live"), None, None);
    live.success("wait", wait_args(&["--text", "prompt> "]));

    let discovery = socketless_command(&temp, "screen", std::iter::empty::<&str>());

    assert_success(&discovery, "socketless screen with stale and live sessions");
    assert!(stdout(&discovery).contains("prompt> "));
    assert!(
        stale.exists(),
        "discovery should leave stale sockets untouched"
    );
    live.stop();
}

#[test]
fn socketless_discovery_preserves_matching_regular_files_and_symlinks() {
    let temp = TestDir::new("non-socket-discovery");
    let regular = socket_path(&temp, "regular");
    let link = socket_path(&temp, "symlink");
    fs::write(&regular, "not a socket").expect("matching regular file should be created");
    symlink(&regular, &link).expect("matching symlink should be created");

    let discovery = socketless_command(&temp, "screen", std::iter::empty::<&str>());

    assert_eq!(discovery.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&discovery.stderr).contains("no tui-driver session sockets found")
    );
    assert_eq!(
        fs::read_to_string(&regular).expect("regular file should remain readable"),
        "not a socket"
    );
    assert_eq!(
        fs::read_link(&link).expect("symlink should remain intact"),
        regular
    );
}

#[test]
fn reports_a_startup_spawn_failure_without_leaving_a_socket() {
    let temp = TestDir::new("spawn-failure");
    let socket = socket_path(&temp, "missing-command");
    let output = Command::new(DRIVER)
        .env("TMPDIR", &temp.path)
        .args(["session", "start", "--socket"])
        .arg(&socket)
        .args(["--", "/definitely/missing/tui-driver-test-command"])
        .output()
        .expect("failing session start should return an output");

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to spawn"));
    assert!(!socket.exists());
}

#[test]
fn reports_client_errors_and_stop_reaps_a_live_session() {
    let temp = TestDir::new("stop");
    let artifacts = temp.join("artifacts");
    let pid_file = temp.join("child.pid");
    let wrapper = vec![
        OsString::from("/bin/sh"),
        OsString::from("-c"),
        OsString::from("echo \"$$\" > \"$1\"; exec \"$2\""),
        OsString::from("tui-driver-pid-wrapper"),
        pid_file.as_os_str().to_owned(),
        binary_path(Fixture::CleanShutdown).into_os_string(),
    ];
    let mut session = Session::start_command(
        wrapper,
        socket_path(&temp, "stop-live"),
        Some(&artifacts),
        None,
    );
    // This probe adds a shell exec before fixture initialization. Under full-suite
    // scheduler contention it can exceed the generic 2s command deadline.
    session.success(
        "wait",
        wait_args_with_timeout(
            &["--text", "shutdown:ready"],
            WRAPPED_FIXTURE_READY_TIMEOUT_MS,
        ),
    );
    let child_pid: u32 = fs::read_to_string(&pid_file)
        .expect("wrapper should record its PID")
        .trim()
        .parse()
        .expect("recorded PID should be numeric");
    assert!(process_exists(child_pid));

    let invalid_key = session.command("key", ["DefinitelyNotAKey"]);
    assert_eq!(invalid_key.status.code(), Some(1));
    assert!(stdout(&invalid_key).contains("unknown key name"));

    let invalid_regex = session.command("wait", ["--regex", "["]);
    assert_eq!(invalid_regex.status.code(), Some(1));
    assert!(stdout(&invalid_regex).contains("invalid regex"));

    let usage = session.command("resize", ["80"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&usage.stderr).contains("usage: tui-driver session resize"));

    let stopped = json_stdout(&session.stop());
    assert_eq!(stopped["ok"], true);
    assert_eq!(stopped["stopped"], true);
    assert!(
        !process_exists(child_pid),
        "stop should reap PTY child {child_pid}"
    );
    let artifact_dirs = artifact_directories(&artifacts);
    assert_eq!(artifact_dirs.len(), 1);
    assert!(artifact_dirs[0].join("screen-final.txt").is_file());
    assert!(artifact_dirs[0].join("screen-final.json").is_file());
    assert!(artifact_dirs[0].join("pty.raw").is_file());
}
