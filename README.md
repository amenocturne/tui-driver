# tui-driver

Generic TUI testing toolkit. Spawns any terminal app in a PTY, models its screen with [vt100](https://crates.io/crates/vt100), provides semantic waits over the rendered grid, and records forensic artifact bundles.

Two modes: **batch** (scenario JSON for CI/regression suites) and **session** (Unix-socket interactive control for AI agents and scripts).

Run `tui-driver --help` for the command overview, `tui-driver <command> --help` for command-specific usage, or `tui-driver --version` for the installed package version.

## Install

```sh
cargo install tui-driver
```

## As a library

```toml
[dev-dependencies]
tui-driver = "0.1"
```

```rust
use std::time::Duration;
use tui_driver::{PtyDriver, CommandSpec, Key, WaitCondition};

let mut driver = PtyDriver::spawn(&CommandSpec {
    argv: vec!["./my-tui".into()],
    cwd: ".".into(),
    env: vec![],
    cols: 80,
    rows: 24,
})?;

driver.wait(&WaitCondition::Text("Ready".into()), Duration::from_secs(5))?;
driver.send_key(Key::Enter)?;

let screen = driver.snapshot()?;
assert!(screen.plain_text.contains("expected output"));
```

## CLI: run-script (batch)

Run a predefined scenario against a TUI app. Every run produces an artifact bundle.

```sh
tui-driver run-script scenario.json \
  --artifacts-dir ./artifacts \
  --repo-root /path/to/project \
  --env DATA_DIR=/tmp/test-data
```

Exit code: 0 pass, 1 fail, 2 usage error. On failure, prints the failing step and a dump of the current screen.

## CLI: session (interactive)

Start a persistent session, then observe and act incrementally.

```sh
# Start (runs in foreground; background it)
tui-driver session start --cols 100 --rows 32 -- ./my-tui &

# Observe
tui-driver session screen              # plain text
tui-driver session screen --json       # full ScreenSnapshot

# Act
tui-driver session key Enter
tui-driver session type "hello world"
tui-driver session paste "line1\nline2"
tui-driver session resize 120 40

# Wait
tui-driver session wait --text "Ready" --timeout 10000
tui-driver session wait --not-text "[thinking" --timeout 30000
tui-driver session wait --regex "Counter: \d+" --timeout 5000
tui-driver session wait --idle 500 --timeout 5000
tui-driver session wait --exit --timeout 10000

# Artifacts + cleanup
tui-driver session artifact --out ./artifacts
tui-driver session stop
```

The first stdout line from `session start` is the Unix socket path. If only one session is running, `--socket` can be omitted.

When the child process exits, the session stays alive — the screen, exit code, and raw log remain readable until explicit `stop`.

`session artifact` and an artifact-enabled `session stop` update one stable bundle per session and artifact root. A live capture records `status: "running"`; a later capture or stop updates the same `run.json` with the terminal status, exit code, and termination reason. Session bundles contain `command.json`, `actions.jsonl`, `timing.json`, `run.json`, final screen text/JSON, `pty.raw`, `notes.md`, and a non-executable `reproduction.json` marked `safe_to_auto_execute: false`.

Artifact bundles can contain sensitive command arguments, environment values, typed or pasted input, rendered screen text, and raw PTY bytes. Review them before sharing or retaining them outside the test workspace.

## Scenario format

```json
{
  "name": "counter",
  "command": {
    "argv": ["./counter-tui"],
    "cwd": ".",
    "env": [{"name": "TERM", "value": "xterm-256color"}],
    "cols": 80,
    "rows": 24
  },
  "steps": [
    {"kind": "wait_text", "text": "Counter: 0", "timeout_ms": 5000},
    {"kind": "key", "key": "Up"},
    {"kind": "wait_text", "text": "Counter: 1", "timeout_ms": 5000},
    {"kind": "resize", "cols": 100, "rows": 30},
    {"kind": "wait_idle", "idle_ms": 300, "timeout_ms": 5000},
    {"kind": "key", "key": "q"},
    {"kind": "wait_exit", "timeout_ms": 5000},
    {"kind": "assert_exit_code", "expected": 0}
  ]
}
```

`wait_exit` only synchronizes with process termination and accepts any exit code. Follow it with `assert_exit_code` when the scenario needs to distinguish a clean exit from a crash.

**Step kinds:** `wait_text`, `wait_regex`, `wait_not_text`, `wait_idle`, `wait_exit`, `assert_exit_code`, `key`, `type`, `paste`, `resize`, `capture`, `assert_file_contains`.

**Key names:** `Enter`, `Escape`, `Tab`, `Backspace`, `Up`, `Down`, `Left`, `Right`, `CtrlC`, `CtrlO`, or any single character.

## Batch artifacts

Every batch run writes a bundle:

| File | Content |
|------|---------|
| `run.json` | run id, timestamps, pass/fail |
| `actions.jsonl` | per-step timeline |
| `pty.raw` | full raw PTY byte stream |
| `screen-*.txt` | screen snapshots (before/after/final) |
| `screen-final.json` | structured snapshot (lines, cursor, alt-screen) |
| `verdict.json` | status, failures, ANSI leak suspects |
| `replay.sh` | one-command exact replay |

## License

MIT
