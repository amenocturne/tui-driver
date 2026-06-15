# tui-driver

Generic TUI testing CLI for agent-driven interaction. Spawns any command in a PTY, models its screen with vt100, and provides batch scripting and interactive session modes.

## Install

```sh
cargo install --path .
```

## Usage

### run-script: batch scenario execution

```sh
tui-driver run-script scenario.json \
  --artifacts-dir ./artifacts \
  --repo-root /path/to/project \
  --env DATA_DIR=/tmp/test-data
```

Exit code 0 on pass, 1 on fail, 2 on usage error.

### session: interactive agent control

Start a session (runs in foreground, agent backgrounds it):

```sh
tui-driver session start -- /usr/bin/vim test.txt &
# First stdout line is the socket path, e.g. /tmp/tui-driver-12345.sock
```

Send commands:

```sh
tui-driver session screen                    # plain text screen
tui-driver session screen --json             # full ScreenSnapshot JSON
tui-driver session key Enter
tui-driver session type "hello world"
tui-driver session paste "line1\nline2"
tui-driver session resize 120 40
tui-driver session wait --text "saved"
tui-driver session wait --regex "Counter: \d+"
tui-driver session wait --not-text "loading"
tui-driver session wait --idle 300
tui-driver session wait --exit --timeout 10000
tui-driver session artifact --out ./artifacts
tui-driver session stop
```

Default socket: if only one `tui-driver-*.sock` exists in `$TMPDIR`, it's used automatically. Specify `--socket <path>` when running multiple sessions.

## Scenario JSON format

```json
{
  "name": "example",
  "command": {
    "argv": ["/usr/bin/vim", "test.txt"],
    "cwd": ".",
    "env": [{"name": "TERM", "value": "xterm-256color"}],
    "cols": 80,
    "rows": 24
  },
  "steps": [
    {"kind": "wait_text", "text": "test.txt", "timeout_ms": 5000},
    {"kind": "key", "key": "i"},
    {"kind": "type", "text": "hello"},
    {"kind": "key", "key": "Escape"},
    {"kind": "capture"},
    {"kind": "type", "text": ":wq"},
    {"kind": "key", "key": "Enter"},
    {"kind": "wait_exit", "timeout_ms": 3000}
  ]
}
```

Step kinds: `wait_text`, `wait_regex`, `wait_not_text`, `wait_idle`, `wait_exit`, `key`, `type`, `paste`, `resize`, `capture`, `assert_file_contains`.

Key names: `Enter`, `Escape`, `Tab`, `Backspace`, `Up`, `Down`, `Left`, `Right`, `CtrlC`, `CtrlO`, or any single character.
