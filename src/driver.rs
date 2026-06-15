//! PTY-backed TUI driver: spawn a process, model its screen via vt100, wait on conditions.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::Serialize;

/// Poll cadence for wait conditions.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Serialize)]
pub struct CommandSpec {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Enter,
    Escape,
    Tab,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    CtrlC,
    CtrlO,
    Char(char),
}

impl Key {
    pub fn parse(name: &str) -> Result<Key> {
        let key = match name {
            "Enter" => Key::Enter,
            "Escape" => Key::Escape,
            "Tab" => Key::Tab,
            "Backspace" => Key::Backspace,
            "Up" => Key::Up,
            "Down" => Key::Down,
            "Left" => Key::Left,
            "Right" => Key::Right,
            "CtrlC" => Key::CtrlC,
            "CtrlO" => Key::CtrlO,
            other => {
                let mut chars = other.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Key::Char(c),
                    _ => bail!(
                        "unknown key name {other:?} (expected a named key or a single character)"
                    ),
                }
            }
        };
        Ok(key)
    }

    pub fn encode(&self) -> Vec<u8> {
        match self {
            Key::Enter => b"\r".to_vec(),
            Key::Escape => b"\x1b".to_vec(),
            Key::Tab => b"\t".to_vec(),
            Key::Backspace => b"\x7f".to_vec(),
            Key::Up => b"\x1b[A".to_vec(),
            Key::Down => b"\x1b[B".to_vec(),
            Key::Right => b"\x1b[C".to_vec(),
            Key::Left => b"\x1b[D".to_vec(),
            Key::CtrlC => vec![0x03],
            Key::CtrlO => vec![0x0f],
            Key::Char(c) => {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum WaitCondition {
    Text(String),
    Regex(regex::Regex),
    NotText(String),
    IdleMs(u64),
    Exit,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub plain_text: String,
    pub lines: Vec<String>,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub cursor_visible: bool,
    pub alternate_screen: bool,
}

struct TermState {
    parser: vt100::Parser,
    raw: Vec<u8>,
    last_change: Instant,
    generation: u64,
    eof: bool,
}

impl TermState {
    fn fingerprint(&self) -> (String, (u16, u16), bool) {
        let screen = self.parser.screen();
        (
            screen.contents(),
            screen.cursor_position(),
            screen.hide_cursor(),
        )
    }
}

pub struct PtyDriver {
    state: Arc<Mutex<TermState>>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    reader_handle: Option<JoinHandle<()>>,
    exit_code: Option<u32>,
}

impl PtyDriver {
    pub fn spawn(spec: &CommandSpec) -> Result<PtyDriver> {
        if spec.argv.is_empty() {
            bail!("CommandSpec.argv must not be empty");
        }
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: spec.rows,
                cols: spec.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open PTY")?;

        let mut cmd = CommandBuilder::new(&spec.argv[0]);
        cmd.args(&spec.argv[1..]);
        cmd.cwd(&spec.cwd);
        cmd.env("TERM", "xterm-256color");
        for (name, value) in &spec.env {
            cmd.env(name, value);
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to spawn {:?}", spec.argv))?;
        // Close slave so reader EOF tracks child exit.
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to take PTY writer")?;

        let state = Arc::new(Mutex::new(TermState {
            parser: vt100::Parser::new(spec.rows, spec.cols, 0),
            raw: Vec::new(),
            last_change: Instant::now(),
            generation: 0,
            eof: false,
        }));

        let reader_state = Arc::clone(&state);
        let reader_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        if let Ok(mut st) = reader_state.lock() {
                            st.eof = true;
                        }
                        break;
                    }
                    Ok(n) => {
                        if let Ok(mut st) = reader_state.lock() {
                            st.raw.extend_from_slice(&buf[..n]);
                            let before = st.fingerprint();
                            st.parser.process(&buf[..n]);
                            if st.fingerprint() != before {
                                st.last_change = Instant::now();
                                st.generation += 1;
                            }
                        }
                    }
                }
            }
        });

        Ok(PtyDriver {
            state,
            master: pair.master,
            writer,
            child,
            reader_handle: Some(reader_handle),
            exit_code: None,
        })
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, TermState>> {
        self.state
            .lock()
            .map_err(|_| anyhow!("terminal state lock poisoned (reader thread panicked)"))
    }

    pub fn snapshot(&self) -> Result<ScreenSnapshot> {
        let st = self.lock_state()?;
        let screen = st.parser.screen();
        let (rows, cols) = screen.size();
        let (cursor_row, cursor_col) = screen.cursor_position();
        Ok(ScreenSnapshot {
            cols,
            rows,
            plain_text: screen.contents(),
            lines: screen.rows(0, cols).collect(),
            cursor_row,
            cursor_col,
            cursor_visible: !screen.hide_cursor(),
            alternate_screen: screen.alternate_screen(),
        })
    }

    pub fn raw_log(&self) -> Result<Vec<u8>> {
        Ok(self.lock_state()?.raw.clone())
    }

    pub fn send_key(&mut self, key: Key) -> Result<()> {
        self.send_bytes(&key.encode())
    }

    pub fn send_text(&mut self, text: &str) -> Result<()> {
        self.send_bytes(text.as_bytes())
    }

    /// Bracketed paste: ESC[200~ <text> ESC[201~.
    pub fn send_paste(&mut self, text: &str) -> Result<()> {
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        self.send_bytes(&bytes)
    }

    fn send_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer
            .write_all(bytes)
            .context("failed to write to PTY")?;
        self.writer.flush().context("failed to flush PTY writer")?;
        Ok(())
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to resize PTY")?;
        self.lock_state()?.parser.screen_mut().set_size(rows, cols);
        Ok(())
    }

    pub fn try_exit_code(&mut self) -> Result<Option<u32>> {
        if let Some(code) = self.exit_code {
            return Ok(Some(code));
        }
        match self.child.try_wait().context("failed to poll child")? {
            Some(status) => {
                self.exit_code = Some(status.exit_code());
                Ok(self.exit_code)
            }
            None => Ok(None),
        }
    }

    pub fn wait(&mut self, cond: &WaitCondition, timeout: Duration) -> Result<Duration> {
        let start = Instant::now();
        let deadline = start + timeout;
        loop {
            let (met, frozen) = self.check(cond)?;
            if met {
                return Ok(start.elapsed());
            }
            if frozen {
                let exit = self.try_exit_code()?;
                bail!(
                    "condition {} can no longer be met: PTY output ended (child exit code: {}); current screen:\n{}",
                    describe(cond),
                    exit.map_or_else(|| "still running".to_string(), |c| c.to_string()),
                    self.snapshot()?.plain_text
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out after {}ms waiting for {}; current screen:\n{}",
                    timeout.as_millis(),
                    describe(cond),
                    self.snapshot()?.plain_text
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn check(&mut self, cond: &WaitCondition) -> Result<(bool, bool)> {
        match cond {
            WaitCondition::Text(text) => {
                let st = self.lock_state()?;
                let contents = st.parser.screen().contents();
                let met = contents.contains(text.as_str());
                let eof = st.eof;
                Ok((met, !met && eof))
            }
            WaitCondition::Regex(re) => {
                let st = self.lock_state()?;
                let contents = st.parser.screen().contents();
                let met = re.is_match(&contents);
                let eof = st.eof;
                Ok((met, !met && eof))
            }
            WaitCondition::NotText(text) => {
                let st = self.lock_state()?;
                let contents = st.parser.screen().contents();
                let met = !contents.contains(text.as_str());
                let eof = st.eof;
                Ok((met, !met && eof))
            }
            WaitCondition::IdleMs(idle_ms) => {
                let st = self.lock_state()?;
                let met = st.last_change.elapsed() >= Duration::from_millis(*idle_ms);
                Ok((met, false))
            }
            WaitCondition::Exit => Ok((self.try_exit_code()?.is_some(), false)),
        }
    }

    pub fn shutdown(&mut self) -> Result<Option<u32>> {
        if self.try_exit_code()?.is_none() {
            self.child.kill().context("failed to kill child")?;
            let status = self.child.wait().context("failed to reap child")?;
            self.exit_code = Some(status.exit_code());
        }
        Ok(self.exit_code)
    }
}

impl Drop for PtyDriver {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
    }
}

fn describe(cond: &WaitCondition) -> String {
    match cond {
        WaitCondition::Text(t) => format!("text {t:?}"),
        WaitCondition::Regex(r) => format!("regex {:?}", r.as_str()),
        WaitCondition::NotText(t) => format!("absence of text {t:?}"),
        WaitCondition::IdleMs(ms) => format!("screen idle for {ms}ms"),
        WaitCondition::Exit => "process exit".to_string(),
    }
}
