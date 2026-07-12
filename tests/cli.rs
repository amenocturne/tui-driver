use std::process::{Command, Output};

const DRIVER: &str = env!("CARGO_BIN_EXE_tui-driver");

fn run(args: &[&str]) -> Output {
    Command::new(DRIVER)
        .args(args)
        .output()
        .expect("tui-driver should launch")
}

fn assert_successful_help(args: &[&str], expected: &[&str]) {
    let output = run(args);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "help stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for text in expected {
        assert!(
            stdout.contains(text),
            "help for {args:?} missing {text:?}:\n{stdout}"
        );
    }
}

#[test]
fn top_level_help_and_version_succeed() {
    assert_successful_help(&["--help"], &["Usage:", "run-script", "session"]);
    assert_successful_help(&["-h"], &["Usage:", "--version"]);
    // Help/version are conventional early-exit requests: trailing arguments are
    // intentionally ignored rather than validated.
    assert_successful_help(
        &["--help", "not-a-command"],
        &["Usage:", "run-script", "session"],
    );

    for flag in ["--version", "-V"] {
        let output = run(&[flag]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("tui-driver {}", env!("CARGO_PKG_VERSION"))
        );
        assert!(output.stderr.is_empty());
    }

    let version = run(&["--version", "not-a-command"]);
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("tui-driver {}", env!("CARGO_PKG_VERSION"))
    );
    assert!(version.stderr.is_empty());
}

#[test]
fn command_help_succeeds_without_runtime_dependencies() {
    assert_successful_help(
        &["run-script", "--help"],
        &["<scenario.json>", "--artifacts-dir", "--repo-root", "--env"],
    );
    assert_successful_help(
        &["run-script", "missing.json", "--bad-option", "--help"],
        &["<scenario.json>", "--artifacts-dir"],
    );
    assert_successful_help(
        &["session", "--help"],
        &["session <command>", "start", "screen", "wait", "stop"],
    );

    let cases: &[(&[&str], &[&str])] = &[
        (
            &["session", "start", "--help"],
            &["-- <command...>", "--cols"],
        ),
        (&["session", "screen", "--help"], &["--json", "--socket"]),
        (&["session", "key", "--help"], &["<key-name>"]),
        (&["session", "type", "--help"], &["<text>"]),
        (&["session", "paste", "--help"], &["<text>"]),
        (&["session", "resize", "--help"], &["<cols> <rows>"]),
        (
            &["session", "wait", "--help"],
            &["--text", "--regex", "--exit"],
        ),
        (&["session", "artifact", "--help"], &["--out <DIR>"]),
        (&["session", "stop", "--help"], &["--socket <PATH>"]),
    ];
    for (args, expected) in cases {
        assert_successful_help(args, expected);
    }

    // Subcommand help is resolved before socket discovery, value parsing, or
    // other runtime-dependent work.
    assert_successful_help(
        &["session", "screen", "--socket", "/missing/socket", "--help"],
        &["--json", "--socket"],
    );
    assert_successful_help(
        &["session", "resize", "not-a-number", "--help"],
        &["<cols> <rows>", "--socket"],
    );
    assert_successful_help(
        &["session", "wait", "--timeout", "not-a-number", "-h"],
        &["--timeout <MS>", "default: 5000"],
    );
}

#[test]
fn session_start_does_not_consume_child_help_flags() {
    let output = run(&[
        "session",
        "start",
        "--",
        "/definitely/missing/tui-driver-child",
        "--help",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.is_empty() && !stderr.contains("Usage: tui-driver session start"),
        "child --help was incorrectly consumed as driver help:\n{stderr}"
    );
}

#[test]
fn invalid_usage_remains_a_usage_error() {
    for args in [
        &[][..],
        &["unknown"][..],
        &["run-script"][..],
        &["session"][..],
        &["session", "unknown"][..],
        &["session", "resize", "80"][..],
    ] {
        let output = run(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "invalid usage {args:?} unexpectedly returned {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn extra_session_client_operands_are_usage_errors() {
    let cases: &[&[&str]] = &[
        &["session", "screen", "bogus"],
        &["session", "key", "A", "extra"],
        &["session", "type", "hello", "extra"],
        &["session", "paste", "hello", "extra"],
        &["session", "resize", "90", "30", "extra"],
        &["session", "stop", "extra"],
    ];
    for args in cases {
        let output = run(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "extra operands for {args:?} unexpectedly returned {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.stderr.is_empty());
    }
}
