# tui-driver

Generic agent-operable TUI testing CLI. Spawns any command in a PTY (portable-pty), models its screen via vt100, and provides two interaction modes:

- **run-script**: batch execution of scenario JSON files with full artifact bundles
- **session**: Unix-socket-based incremental control for agent interaction

Zero app-specific logic -- all application knowledge lives in scenario JSON or agent commands.

## Commands

```
just run <args>       # cargo run -- <args>
just build [release]  # cargo build [--release]
just test             # cargo test
just lint             # cargo clippy -- -D warnings
just fmt              # cargo fmt
just hooks-install    # set up .githooks
```

## Architecture

```
src/
  main.rs      -- CLI entrypoint, dispatches to run-script or session
  driver.rs    -- PtyDriver: PTY spawn, vt100 screen model, input, waits
  runner.rs    -- Scenario runner: reads scenario JSON, drives PtyDriver, writes artifacts
  scenario.rs  -- Scenario JSON types (steps, command spec)
  session.rs   -- Session server (Unix socket) + CLI client commands
  util.rs      -- UTC timestamp helpers
tests/
  fixtures/    -- deterministic TUI binaries for integration tests
  support/     -- shared fixture build and launch helpers
```

## Key patterns

- **Kill-on-drop**: PtyDriver's Drop impl kills and reaps the child process. No orphans.
- **Fail-fast waits**: when PTY output hits EOF and the condition can never be met, the wait fails immediately with a screen dump instead of burning the timeout.
- **Exit synchronization vs. assertion**: batch `wait_exit` accepts any exit code; use a following `assert_exit_code` step to require a specific result.
- **No unwrap outside tests**: all errors flow through anyhow.
- **Session lifetime**: client-owned, not child-owned. When the child exits, the session server stays alive so the agent can inspect the final screen and artifacts. Only an explicit `stop` command ends the session.

## Session protocol

Request/response over Unix socket, one JSON line per message.

Commands: `screen`, `key`, `type`, `paste`, `resize`, `wait`, `artifact`, `stop`.

The session server runs in the foreground (blocks on accept loop). Agents run it as a background command and capture the socket path from the first stdout line.
