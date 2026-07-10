use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy)]
pub enum Fixture {
    PromptInput,
    NonzeroExit,
    ResizeReport,
    BracketedPaste,
    AnimatedRedraw,
    CleanShutdown,
}

impl Fixture {
    fn binary_name(self) -> &'static str {
        match self {
            Self::PromptInput => "prompt-input",
            Self::NonzeroExit => "nonzero-exit",
            Self::ResizeReport => "resize-report",
            Self::BracketedPaste => "bracketed-paste",
            Self::AnimatedRedraw => "animated-redraw",
            Self::CleanShutdown => "clean-shutdown",
        }
    }
}

pub fn command(fixture: Fixture) -> Command {
    Command::new(binary_path(fixture))
}

pub fn binary_path(fixture: Fixture) -> PathBuf {
    let path = fixture_binary_dir().join(format!(
        "{}{}",
        fixture.binary_name(),
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        path.is_file(),
        "fixture binary missing at {}",
        path.display()
    );
    path
}

fn fixture_binary_dir() -> &'static Path {
    static BINARY_DIR: OnceLock<PathBuf> = OnceLock::new();
    BINARY_DIR.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let target_dir = root.join("target").join("fixture-binaries");
        let host = host_target();
        let status = Command::new(env!("CARGO"))
            .current_dir(root)
            .args(["build", "-p", "tui-driver-fixtures", "--bins", "--target"])
            .arg(&host)
            .arg("--target-dir")
            .arg(&target_dir)
            .status()
            .expect("failed to invoke Cargo for fixture binaries");
        assert!(status.success(), "fixture binary build failed");
        target_dir.join(host).join("debug")
    })
}

fn host_target() -> String {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .arg("-vV")
        .output()
        .expect("failed to query rustc host target");
    assert!(output.status.success(), "rustc host target query failed");
    String::from_utf8(output.stdout)
        .expect("rustc -vV output was not UTF-8")
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("rustc -vV output did not include a host target")
        .to_owned()
}
