//! tui-driver: generic agent-operable TUI testing CLI.
//!
//! Two modes:
//!   tui-driver run-script <scenario.json> [--artifacts-dir DIR] [--repo-root PATH] [--env K=V]...
//!   tui-driver session <start|screen|key|type|paste|resize|wait|artifact|stop> ...
//!
//! Exit code 0 on success/pass, 1 on failure, 2 on usage error.

mod session;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use tui_driver::runner;

const TOP_LEVEL_HELP: &str = r#"tui-driver — drive terminal applications through a PTY

Usage:
  tui-driver run-script <scenario.json> [options]
  tui-driver session <command> [options]

Commands:
  run-script  Run a scenario and write an artifact bundle
  session     Start or control an interactive session

Options:
  -h, --help     Print help
  -V, --version  Print version

Run `tui-driver <command> --help` for command-specific help."#;

const RUN_SCRIPT_HELP: &str = r#"Run a scenario and write an artifact bundle

Usage:
  tui-driver run-script <scenario.json> [options]

Options:
      --artifacts-dir <DIR>  Artifact output root [default: artifacts]
      --repo-root <PATH>     Root used to resolve scenario paths [default: current directory]
      --env <NAME=VALUE>     Override a child environment variable; may be repeated
  -h, --help                 Print help"#;

fn main() -> ExitCode {
    match real_main() {
        Ok(pass) => {
            if pass {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn real_main() -> Result<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        bail!("usage: tui-driver <run-script|session> ...");
    };

    match cmd.as_str() {
        "-h" | "--help" => {
            println!("{TOP_LEVEL_HELP}");
            Ok(true)
        }
        "-V" | "--version" => {
            println!("tui-driver {}", env!("CARGO_PKG_VERSION"));
            Ok(true)
        }
        "run-script" => cmd_run_script(rest),
        "session" => session::main(rest),
        other => bail!("unknown command {other:?}; expected `run-script` or `session`"),
    }
}

fn cmd_run_script(args: &[String]) -> Result<bool> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("{RUN_SCRIPT_HELP}");
        return Ok(true);
    }

    let mut scenario_path: Option<PathBuf> = None;
    let mut artifacts_root = PathBuf::from("artifacts");
    let mut repo_root = std::env::current_dir().context("cannot determine current dir")?;
    let mut env_overrides: Vec<(String, String)> = Vec::new();

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--artifacts-dir" => {
                artifacts_root =
                    PathBuf::from(it.next().context("--artifacts-dir requires a value")?);
            }
            "--repo-root" => {
                repo_root = PathBuf::from(it.next().context("--repo-root requires a value")?);
            }
            "--env" => {
                let kv = it.next().context("--env requires NAME=VALUE")?;
                let (name, value) = kv
                    .split_once('=')
                    .with_context(|| format!("--env value {kv:?} is not NAME=VALUE"))?;
                env_overrides.push((name.to_string(), value.to_string()));
            }
            other if !other.starts_with("--") && scenario_path.is_none() => {
                scenario_path = Some(PathBuf::from(other));
            }
            other => bail!("unexpected argument {other:?}"),
        }
    }
    let scenario_path = scenario_path.context("missing <scenario.json> argument")?;
    let repo_root = repo_root
        .canonicalize()
        .with_context(|| format!("--repo-root {repo_root:?} does not exist"))?;

    let outcome = runner::run(&runner::RunConfig {
        scenario_path,
        artifacts_root,
        repo_root,
        env_overrides,
    })?;

    println!(
        "{}: {} (artifacts: {})",
        outcome.status.to_uppercase(),
        if outcome.failures.is_empty() {
            "all steps passed".to_string()
        } else {
            outcome.failures.join("; ")
        },
        outcome.artifact_dir.display()
    );
    Ok(outcome.status == "pass")
}
