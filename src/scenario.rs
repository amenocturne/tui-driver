//! Neutral scenario JSON format for batch test scripts.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct Scenario {
    pub name: String,
    pub command: CommandJson,
    pub steps: Vec<Step>,
    #[serde(default)]
    #[allow(dead_code)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommandJson {
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Step {
    WaitText { text: String, timeout_ms: u64 },
    WaitRegex { regex: String, timeout_ms: u64 },
    WaitNotText { text: String, timeout_ms: u64 },
    WaitIdle { idle_ms: u64, timeout_ms: u64 },
    WaitExit { timeout_ms: u64 },
    AssertExitCode { expected: u32 },
    Key { key: String },
    Type { text: String },
    Paste { text: String },
    Resize { cols: u16, rows: u16 },
    Capture,
    AssertFileContains { path: String, text: String },
}

impl Step {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Step::WaitText { .. } => "wait_text",
            Step::WaitRegex { .. } => "wait_regex",
            Step::WaitNotText { .. } => "wait_not_text",
            Step::WaitIdle { .. } => "wait_idle",
            Step::WaitExit { .. } => "wait_exit",
            Step::AssertExitCode { .. } => "assert_exit_code",
            Step::Key { .. } => "key",
            Step::Type { .. } => "type",
            Step::Paste { .. } => "paste",
            Step::Resize { .. } => "resize",
            Step::Capture => "capture",
            Step::AssertFileContains { .. } => "assert_file_contains",
        }
    }
}
