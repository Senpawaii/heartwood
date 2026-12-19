use std::io::Write;
use std::process::{Command, Stdio};

use heartwood_core::Usage;
use serde::Deserialize;

use crate::{AdapterError, AgentAdapter, Detected, RunOutcome, RunRequest, RunStatus};

/// Claude Code in headless mode, using the logged-in subscription.
pub struct ClaudeCodeAdapter {
    program: String,
    permission_mode: String,
    allowed_tools: Vec<String>,
}

impl Default for ClaudeCodeAdapter {
    fn default() -> Self {
        Self {
            program: "claude".into(),
            permission_mode: "acceptEdits".into(),
            allowed_tools: ["Read", "Edit", "Write", "Glob", "Grep"]
                .map(String::from)
                .to_vec(),
        }
    }
}

#[derive(Deserialize)]
struct ResultMessage {
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    terminal_reason: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    total_cost_usd: Option<f64>,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    usage: UsageMessage,
}

#[derive(Deserialize, Default)]
struct UsageMessage {
    #[serde(default, rename = "input_tokens")]
    input: u64,
    #[serde(default, rename = "output_tokens")]
    output: u64,
    #[serde(default, rename = "cache_creation_input_tokens")]
    cache_creation: u64,
    #[serde(default, rename = "cache_read_input_tokens")]
    cache_read: u64,
}

impl ClaudeCodeAdapter {
    #[must_use]
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    #[must_use]
    pub fn with_allowed_tools(mut self, tools: impl IntoIterator<Item = String>) -> Self {
        self.allowed_tools = tools.into_iter().collect();
        self
    }

    fn args(&self, request: &RunRequest) -> Vec<String> {
        let mut args: Vec<String> = ["-p", "--output-format", "json", "--no-session-persistence"]
            .map(String::from)
            .to_vec();
        args.extend(["--permission-mode".into(), self.permission_mode.clone()]);
        if !self.allowed_tools.is_empty() {
            args.extend(["--allowedTools".into(), self.allowed_tools.join(",")]);
        }
        if let Some(model) = &request.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(turns) = request.max_turns {
            args.extend(["--max-turns".into(), turns.to_string()]);
        }
        if let Some(cost) = request.max_cost_usd {
            args.extend(["--max-budget-usd".into(), cost.to_string()]);
        }
        args
    }

    /// The prompt goes on stdin. `ANTHROPIC_API_KEY` is removed so a stray key can never switch
    /// a subscription run to pay-as-you-go billing.
    fn command(&self, request: &RunRequest) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(self.args(request))
            .current_dir(&request.workdir)
            .env_remove("ANTHROPIC_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn_error(&self, source: std::io::Error) -> AdapterError {
        if source.kind() == std::io::ErrorKind::NotFound {
            AdapterError::NotInstalled {
                program: self.program.clone(),
            }
        } else {
            AdapterError::Spawn {
                program: self.program.clone(),
                source,
            }
        }
    }
}

fn parse_result(json: &str) -> Result<RunOutcome, AdapterError> {
    let message: ResultMessage =
        serde_json::from_str(json).map_err(|e| AdapterError::Parse(e.to_string()))?;
    let status = if message.is_error || message.subtype != "success" {
        let reason = message
            .terminal_reason
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| message.subtype.clone());
        RunStatus::Failed { reason }
    } else {
        RunStatus::Completed
    };
    Ok(RunOutcome {
        status,
        final_message: message.result.unwrap_or_default(),
        usage: Usage {
            input_tokens: message.usage.input,
            output_tokens: message.usage.output,
            cache_creation_tokens: message.usage.cache_creation,
            cache_read_tokens: message.usage.cache_read,
            cost_usd: message.total_cost_usd,
            duration_ms: message.duration_ms,
        },
        session_id: message.session_id,
    })
}

impl AgentAdapter for ClaudeCodeAdapter {
    fn id(&self) -> &'static str {
        "claude-code"
    }

    fn detect(&self) -> Result<Detected, AdapterError> {
        let output = Command::new(&self.program)
            .arg("--version")
            .output()
            .map_err(|e| self.spawn_error(e))?;
        let text = String::from_utf8_lossy(&output.stdout);
        let version = text
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string();
        if !output.status.success() || version.is_empty() {
            return Err(AdapterError::NotInstalled {
                program: self.program.clone(),
            });
        }
        Ok(Detected { version })
    }

    fn run(&self, request: &RunRequest) -> Result<RunOutcome, AdapterError> {
        let mut child = self
            .command(request)
            .spawn()
            .map_err(|e| self.spawn_error(e))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(request.prompt.as_bytes())
                .map_err(|e| AdapterError::Spawn {
                    program: self.program.clone(),
                    source: e,
                })?;
        }
        let output = child.wait_with_output().map_err(|e| AdapterError::Spawn {
            program: self.program.clone(),
            source: e,
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        // A failed run (turn or budget limit) exits non-zero but still reports usage and cost on stdout.
        match parse_result(stdout.trim()) {
            Ok(outcome) => Ok(outcome),
            Err(_) if !output.status.success() => Err(AdapterError::Exit {
                program: self.program.clone(),
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            }),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn request() -> RunRequest {
        RunRequest {
            prompt: "do it".into(),
            workdir: PathBuf::from("."),
            model: None,
            max_turns: None,
            max_cost_usd: None,
        }
    }

    #[test]
    fn parses_a_real_successful_result() {
        let outcome = parse_result(include_str!("../tests/fixtures/claude-success.json"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(outcome.status, RunStatus::Completed);
        assert_eq!(outcome.final_message, "ok");
        assert_eq!(outcome.usage.cache_creation_tokens, 11322);
        assert_eq!(outcome.usage.cache_read_tokens, 13939);
        assert_eq!(outcome.usage.output_tokens, 4);
        assert!(outcome.usage.cost_usd.is_some_and(|c| c > 0.0));
    }

    #[test]
    fn a_real_max_turns_failure_still_reports_usage_and_cost() {
        let outcome = parse_result(include_str!("../tests/fixtures/claude-max-turns.json"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            outcome.status,
            RunStatus::Failed {
                reason: "max_turns".into()
            }
        );
        assert_eq!(outcome.final_message, "");
        assert_eq!(outcome.usage.output_tokens, 74);
        assert_eq!(outcome.usage.cost_usd, Some(0.043_183_7));
    }

    #[test]
    fn unreadable_output_is_a_parse_error() {
        assert!(matches!(
            parse_result("not json"),
            Err(AdapterError::Parse(_))
        ));
    }

    #[test]
    fn args_never_include_the_prompt_and_apply_limits() {
        let mut r = request();
        r.model = Some("sonnet".into());
        r.max_turns = Some(20);
        r.max_cost_usd = Some(2.5);
        let args = ClaudeCodeAdapter::default().args(&r);
        assert!(!args.iter().any(|a| a.contains("do it")));
        for pair in [
            ["--model", "sonnet"],
            ["--max-turns", "20"],
            ["--max-budget-usd", "2.5"],
        ] {
            assert!(
                args.windows(2).any(|w| w == pair),
                "missing {pair:?} in {args:?}"
            );
        }
        assert!(args.contains(&"--no-session-persistence".to_string()));
    }

    #[test]
    fn a_stray_api_key_is_removed_so_runs_stay_on_the_subscription() {
        let command = ClaudeCodeAdapter::default().command(&request());
        let removed = command
            .get_envs()
            .any(|(key, value)| key == "ANTHROPIC_API_KEY" && value.is_none());
        assert!(removed);
    }

    #[test]
    fn a_missing_program_is_reported_as_not_installed() {
        let adapter = ClaudeCodeAdapter::default().with_program("heartwood-no-such-program");
        assert!(matches!(
            adapter.detect(),
            Err(AdapterError::NotInstalled { .. })
        ));
        assert!(matches!(
            adapter.run(&request()),
            Err(AdapterError::NotInstalled { .. })
        ));
    }
}
