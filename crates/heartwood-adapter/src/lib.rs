mod claude;
mod fake;

use std::path::{Path, PathBuf};

use heartwood_core::{AgentChoice, Effort, Usage};
use thiserror::Error;

pub use claude::ClaudeCodeAdapter;
pub use fake::FakeAdapter;

#[derive(Debug, Clone, PartialEq)]
pub struct RunRequest {
    pub prompt: String,
    pub workdir: PathBuf,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub max_turns: Option<u32>,
    pub max_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    Completed,
    /// The agent stopped without finishing, for example it hit its turn or budget limit.
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunOutcome {
    pub status: RunStatus,
    pub final_message: String,
    pub usage: Usage,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    pub version: String,
}

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("{program} was not found: install it and log in, then try again")]
    NotInstalled { program: String },
    #[error("could not start {program}: {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("{program} exited with code {code:?} and no readable result: {stderr}")]
    Exit {
        program: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error(
        "{program} did not finish within {seconds} seconds and was stopped: set a smaller budget or a longer timeout"
    )]
    TimedOut { program: String, seconds: u64 },
    #[error("could not read the agent's result: {0}")]
    Parse(String),
}

/// One agent CLI. Implementations must pass arguments as argv, never through a shell.
pub trait AgentAdapter {
    fn id(&self) -> &'static str;
    /// Fills in the model and effort a seed leaves out. It lives here because model names belong
    /// to one provider. What stays empty is left to the CLI.
    fn resolve(&self, asked: &AgentChoice) -> AgentChoice {
        asked.clone()
    }

    fn detect(&self) -> Result<Detected, AdapterError>;

    /// Called once per workspace before `run`. Most adapters need nothing.
    fn prepare(&self, _workdir: &Path) -> Result<(), AdapterError> {
        Ok(())
    }

    fn run(&self, request: &RunRequest) -> Result<RunOutcome, AdapterError>;
}
