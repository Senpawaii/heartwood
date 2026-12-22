use std::process::Command;
use std::time::Duration;

use heartwood_core::{AgentChoice, Effort, Usage};
use serde::Deserialize;

use crate::{AdapterError, AgentAdapter, Detected, RunOutcome, RunRequest, RunStatus};

/// Claude Code in headless mode, using the logged-in subscription.
pub struct ClaudeCodeAdapter {
    program: String,
    default_model: String,
    permission_mode: String,
    allowed_tools: Vec<String>,
    /// The only built-in tools the agent has at all. `None` leaves the usual set.
    only_tools: Option<&'static str>,
    timeout: Duration,
    detect_timeout: Duration,
}

/// Variables that would move a run off the logged-in subscription.
const BILLING_ENV: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

impl Default for ClaudeCodeAdapter {
    fn default() -> Self {
        Self {
            program: "claude".into(),
            default_model: "opus".into(),
            permission_mode: "acceptEdits".into(),
            // No file tools here on purpose. `acceptEdits` already lets the agent read and edit
            // inside the worktree; a bare `Read` or `Write` rule lets it do so anywhere on the
            // machine, including through a link in the repository (seen on the real CLI).
            allowed_tools: Vec::new(),
            only_tools: None,
            timeout: Duration::from_secs(30 * 60),
            detect_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Deserialize)]
struct ResultMessage {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    is_error: bool,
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
    /// An agent that can look but not touch: it has no tool that runs a command or changes a
    /// file, and reading stops at the edge of its working directory.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            permission_mode: "manual".into(),
            only_tools: Some("Read,Grep,Glob"),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    /// The model for requests that do not name one.
    #[must_use]
    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    #[must_use]
    pub fn with_allowed_tools(mut self, tools: impl IntoIterator<Item = String>) -> Self {
        self.allowed_tools = tools.into_iter().collect();
        self
    }

    /// The commands `allowing_commands` cannot write as a safe rule. The caller should report
    /// these: the agent will be denied them, so it cannot run those checks itself.
    #[must_use]
    pub fn inexpressible<'a>(
        commands: impl IntoIterator<Item = &'a [String]>,
    ) -> Vec<&'a [String]> {
        commands
            .into_iter()
            .filter(|argv| command_rule(argv).is_none())
            .collect()
    }

    /// Lets the agent run exactly these commands (plus the read-only ones the CLI always
    /// allows) so it can run the seed's own checks and fix what they report. The rule form
    /// `Bash(<program> <args>)` was confirmed against the real CLI to match only that exact
    /// command: `pnpm lint --fix` and `pnpm lint && pnpm build` were denied under
    /// `Bash(pnpm lint)`. An exact rule matters because a prefix rule would let the agent append
    /// arguments such as `--config <file it wrote>` and run its own code as a "check".
    /// A command with anything beyond plain tokens (`[A-Za-z0-9_./=@+-]`) cannot be written
    /// safely as a rule and is left out, so the agent is denied rather than over-permitted.
    #[must_use]
    pub fn allowing_commands<'a>(
        mut self,
        commands: impl IntoIterator<Item = &'a [String]>,
    ) -> Self {
        for argv in commands {
            if let Some(rule) = command_rule(argv)
                && !self.allowed_tools.contains(&rule)
            {
                self.allowed_tools.push(rule);
            }
        }
        self
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn args(&self, request: &RunRequest) -> Vec<String> {
        let mut args: Vec<String> = ["-p", "--output-format", "json", "--no-session-persistence"]
            .map(String::from)
            .to_vec();
        // Without these two, a hook or MCP server committed in the repository being worked on runs
        // as the owner, with no trust prompt (seen on the real CLI).
        args.push("--strict-mcp-config".into());
        if self.only_tools.is_some() {
            // `--restricted` leaves out the owner's settings too. A `Read` rule in them opens the
            // whole machine to the agent, and the flag holds against one (both seen on the real
            // CLI). `--safe-mode` leaves out every CLAUDE.md: in what is being judged, it would be
            // the author giving instructions to the judge.
            args.extend(["--restricted", "--safe-mode"].map(String::from));
        } else {
            args.extend(["--setting-sources", "user"].map(String::from));
        }
        args.extend(["--permission-mode".into(), self.permission_mode.clone()]);
        if let Some(tools) = self.only_tools {
            args.extend(["--tools".into(), tools.into()]);
        }
        if !self.allowed_tools.is_empty() {
            args.extend(["--allowedTools".into(), self.allowed_tools.join(",")]);
        }
        if let Some(model) = &request.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = request.effort {
            let effort = effort.as_str();
            args.extend(["--effort".into(), effort.into()]);
            // The flag alone loses to `CLAUDE_CODE_EFFORT_LEVEL` in the `env` of a settings file
            // (seen on the real CLI), such as the user's own, which still applies.
            // Settings given on the command line win over those files.
            let settings =
                serde_json::json!({ "env": { "CLAUDE_CODE_EFFORT_LEVEL": effort } }).to_string();
            args.extend(["--settings".into(), settings]);
        }
        if let Some(turns) = request.max_turns {
            args.extend(["--max-turns".into(), turns.to_string()]);
        }
        if let Some(cost) = request.max_cost_usd {
            args.extend(["--max-budget-usd".into(), cost.to_string()]);
        }
        args
    }

    /// The prompt goes on stdin. Billing and provider variables are removed so a stray key can
    /// never switch a subscription run to pay-as-you-go billing or another provider.
    fn command(&self, request: &RunRequest) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(self.args(request))
            .current_dir(&request.workdir);
        for name in BILLING_ENV {
            command.env_remove(name);
        }
        // This variable outranks `--effort`, so it would silently override what the seed asked for.
        if request.effort.is_some() {
            command.env_remove("CLAUDE_CODE_EFFORT_LEVEL");
        }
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

fn command_rule(argv: &[String]) -> Option<String> {
    let plain = |a: &String| {
        !a.is_empty()
            && a.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '=' | '@' | '+' | '-')
            })
    };
    (!argv.is_empty() && argv.iter().all(plain)).then(|| format!("Bash({})", argv.join(" ")))
}

fn parse_result(json: &str) -> Result<RunOutcome, AdapterError> {
    let message: ResultMessage =
        serde_json::from_str(json).map_err(|e| AdapterError::Parse(e.to_string()))?;
    if message.kind != "result" {
        return Err(AdapterError::Parse(format!(
            "expected a result message, got type {:?}",
            message.kind
        )));
    }
    let status = if message.is_error || message.subtype != "success" {
        let reason = [
            message.terminal_reason.as_deref(),
            Some(message.subtype.as_str()).filter(|s| *s != "success"),
            message.result.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|r| !r.trim().is_empty())
        .unwrap_or("agent reported an error")
        .to_string();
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
    /// The owner's choice: Opus at medium. The alias follows the latest model of the family.
    /// Effort levels do not carry over between models, so another family gets no default effort.
    fn resolve(&self, asked: &AgentChoice) -> AgentChoice {
        let model = asked
            .model
            .clone()
            .unwrap_or_else(|| self.default_model.clone());
        let effort = asked
            .effort
            .or_else(|| model.contains("opus").then_some(Effort::Medium));
        AgentChoice {
            model: Some(model),
            effort,
        }
    }

    fn id(&self) -> &'static str {
        "claude-code"
    }

    fn detect(&self) -> Result<Detected, AdapterError> {
        let mut command = Command::new(&self.program);
        command.arg("--version");
        let ran = heartwood_proc::run_bounded(command, Vec::new(), self.detect_timeout)
            .map_err(|e| self.spawn_error(e))?;
        let Some(status) = ran.status else {
            return Err(AdapterError::TimedOut {
                program: self.program.clone(),
                seconds: self.detect_timeout.as_secs(),
            });
        };
        let text = String::from_utf8_lossy(&ran.stdout);
        let version = text
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string();
        if !status.success() || version.is_empty() {
            return Err(AdapterError::NotInstalled {
                program: self.program.clone(),
            });
        }
        Ok(Detected { version })
    }

    fn run(&self, request: &RunRequest) -> Result<RunOutcome, AdapterError> {
        let ran = heartwood_proc::run_bounded(
            self.command(request),
            request.prompt.clone().into_bytes(),
            self.timeout,
        )
        .map_err(|e| self.spawn_error(e))?;
        let Some(status) = ran.status else {
            return Err(AdapterError::TimedOut {
                program: self.program.clone(),
                seconds: self.timeout.as_secs(),
            });
        };
        let (stdout, stderr) = (ran.stdout, ran.stderr);

        // A failed run (turn or budget limit) exits non-zero but still reports usage and cost on stdout.
        match parse_result(String::from_utf8_lossy(&stdout).trim()) {
            Ok(mut outcome) => {
                if !status.success() && outcome.status == RunStatus::Completed {
                    outcome.status = RunStatus::Failed {
                        reason: format!("the agent {}", heartwood_proc::describe_exit(status)),
                    };
                }
                Ok(outcome)
            }
            Err(_) if !status.success() => Err(AdapterError::Exit {
                program: self.program.clone(),
                code: status.code(),
                stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
            }),
            Err(AdapterError::Parse(reason)) => Err(AdapterError::Parse(format!(
                "{reason}; stdout began {:?}, stderr was {:?}",
                String::from_utf8_lossy(&stdout)
                    .chars()
                    .take(200)
                    .collect::<String>(),
                String::from_utf8_lossy(&stderr).trim()
            ))),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use std::thread;
    use std::time::Instant;

    use super::*;

    fn request() -> RunRequest {
        RunRequest {
            prompt: "do it".into(),
            workdir: PathBuf::from("."),
            model: None,
            effort: None,
            max_turns: None,
            max_cost_usd: None,
        }
    }

    #[test]
    fn a_read_only_agent_has_only_tools_that_read() {
        let args = ClaudeCodeAdapter::read_only().args(&request()).join(" ");
        assert!(args.contains("--tools Read,Grep,Glob"), "{args}");
        assert!(args.contains("--restricted --safe-mode") && !args.contains("--setting-sources"));
        assert!(!args.contains("acceptEdits") && !args.contains("--allowedTools"));
        let usual = ClaudeCodeAdapter::default().args(&request()).join(" ");
        assert!(!usual.contains("--tools"));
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
        r.effort = Some(heartwood_core::Effort::Low);
        r.max_turns = Some(20);
        r.max_cost_usd = Some(2.5);
        let args = ClaudeCodeAdapter::default().args(&r);
        assert!(!args.iter().any(|a| a.contains("do it")));
        for pair in [
            ["--model", "sonnet"],
            ["--effort", "low"],
            [
                "--settings",
                r#"{"env":{"CLAUDE_CODE_EFFORT_LEVEL":"low"}}"#,
            ],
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
    fn file_tools_are_never_allowed_by_a_rule_because_that_reaches_the_whole_machine() {
        let args = ClaudeCodeAdapter::default().args(&request());
        assert!(!args.contains(&"--allowedTools".to_string()), "{args:?}");
    }

    #[test]
    fn opus_at_medium_unless_the_seed_says_otherwise() {
        let resolve = |model: Option<&str>, effort| {
            let r = ClaudeCodeAdapter::default().resolve(&AgentChoice {
                model: model.map(String::from),
                effort,
            });
            (r.model.unwrap(), r.effort)
        };
        assert_eq!(resolve(None, None), ("opus".into(), Some(Effort::Medium)));
        assert_eq!(
            resolve(Some("opus[1m]"), None),
            ("opus[1m]".into(), Some(Effort::Medium))
        );
        assert_eq!(resolve(Some("sonnet"), None), ("sonnet".into(), None));
        assert_eq!(
            resolve(None, Some(Effort::Low)),
            ("opus".into(), Some(Effort::Low))
        );
    }

    #[test]
    fn the_target_repositorys_settings_hooks_and_mcp_servers_are_never_loaded() {
        let args = ClaudeCodeAdapter::default().args(&request());
        assert!(args.windows(2).any(|w| w == ["--setting-sources", "user"]));
        assert!(args.contains(&"--strict-mcp-config".to_string()));
    }

    #[test]
    fn a_requested_effort_cannot_be_overridden_by_the_environment() {
        let removes = |request: &RunRequest| {
            ClaudeCodeAdapter::default()
                .command(request)
                .get_envs()
                .any(|(k, v)| k == "CLAUDE_CODE_EFFORT_LEVEL" && v.is_none())
        };
        let mut r = request();
        assert!(
            !removes(&r),
            "without a requested effort the user's default stands"
        );
        r.effort = Some(heartwood_core::Effort::Low);
        assert!(removes(&r));
    }

    #[test]
    fn billing_and_provider_variables_are_removed_so_runs_stay_on_the_subscription() {
        let command = ClaudeCodeAdapter::default().command(&request());
        for name in BILLING_ENV {
            let removed = command
                .get_envs()
                .any(|(key, value)| key == name && value.is_none());
            assert!(removed, "{name} is not removed");
        }
    }

    #[test]
    fn the_proxy_url_is_left_alone_because_some_hosts_need_it() {
        let command = ClaudeCodeAdapter::default().command(&request());
        assert!(
            !command
                .get_envs()
                .any(|(key, _)| key == "ANTHROPIC_BASE_URL")
        );
    }

    #[test]
    fn an_error_flagged_as_success_reports_the_error_text_not_the_word_success() {
        let json =
            r#"{"type":"result","subtype":"success","is_error":true,"result":"Invalid API key"}"#;
        assert_eq!(
            parse_result(json).unwrap().status,
            RunStatus::Failed {
                reason: "Invalid API key".into()
            }
        );
        let bare = r#"{"type":"result","is_error":true,"total_cost_usd":0.2}"#;
        let outcome = parse_result(bare).unwrap();
        assert_eq!(
            outcome.status,
            RunStatus::Failed {
                reason: "agent reported an error".into()
            }
        );
        assert_eq!(outcome.usage.cost_usd, Some(0.2));
    }

    #[test]
    fn a_result_without_a_subtype_is_a_failed_run_that_keeps_its_cost() {
        let outcome = parse_result(r#"{"type":"result"}"#).unwrap();
        assert_eq!(
            outcome.status,
            RunStatus::Failed {
                reason: "agent reported an error".into()
            }
        );
    }

    #[test]
    fn json_that_is_not_a_result_message_is_a_parse_error() {
        for json in ["{}", r#"{"type":"error","subtype":"x"}"#] {
            assert!(
                matches!(parse_result(json), Err(AdapterError::Parse(_))),
                "{json}"
            );
        }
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

    #[cfg(unix)]
    mod with_a_stand_in_program {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        fn script(name: &str, body: &str) -> String {
            let dir = std::env::temp_dir()
                .join(format!("heartwood-claude-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("claude");
            // Written by a child process: a write handle open in this one can be inherited by a
            // program another test is starting, and then running the script fails with "Text file
            // busy".
            let written = Command::new("sh")
                .args(["-c", r#"printf '#!/bin/sh\n%s\n' "$1" > "$2""#, "sh", body])
                .arg(&path)
                .status()
                .unwrap();
            assert!(written.success());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        }

        #[test]
        fn commands_become_bash_rules_and_inexpressible_ones_are_left_out() {
            let pnpm_lint: Vec<String> = vec!["pnpm".into(), "lint".into()];
            let spaced: Vec<String> = vec!["sh".into(), "-c".into(), "a; b".into()];
            let adapter = ClaudeCodeAdapter::default().allowing_commands([
                pnpm_lint.as_slice(),
                pnpm_lint.as_slice(),
                spaced.as_slice(),
            ]);
            let tools = adapter.args(&request());
            let index = tools.iter().position(|a| a == "--allowedTools").unwrap();
            assert_eq!(tools[index + 1], "Bash(pnpm lint)");
        }

        #[test]
        fn an_early_exit_reports_stderr_and_the_exit_code_not_a_broken_pipe() {
            let program = script("early", "echo 'not logged in' >&2; exit 3");
            let mut r = request();
            r.prompt = "x".repeat(1_000_000);
            let error = ClaudeCodeAdapter::default()
                .with_program(program)
                .run(&r)
                .unwrap_err();
            match error {
                AdapterError::Exit { code, stderr, .. } => {
                    assert_eq!(code, Some(3));
                    assert_eq!(stderr, "not logged in");
                }
                other => panic!("{other}"),
            }
        }

        #[test]
        fn a_non_zero_exit_with_a_result_on_stdout_is_an_outcome_not_an_error() {
            let fixture =
                include_str!("../tests/fixtures/claude-max-turns.json").replace('\n', " ");
            let program = script(
                "failed",
                &format!("cat >/dev/null; echo '{fixture}'; exit 1"),
            );
            let outcome = ClaudeCodeAdapter::default()
                .with_program(program)
                .run(&request())
                .unwrap();
            assert_eq!(
                outcome.status,
                RunStatus::Failed {
                    reason: "max_turns".into()
                }
            );
        }

        #[test]
        fn a_timeout_also_kills_what_the_agent_started() {
            let pid_file =
                std::env::temp_dir().join(format!("heartwood-grandchild-{}", std::process::id()));
            let program = script(
                "tree",
                &format!("sleep 60 &\necho $! > {}\nwait", pid_file.display()),
            );
            let adapter = ClaudeCodeAdapter::default()
                .with_program(program)
                .with_timeout(Duration::from_millis(500));
            assert!(matches!(
                adapter.run(&request()),
                Err(AdapterError::TimedOut { .. })
            ));
            let pid_deadline = Instant::now() + Duration::from_secs(5);
            while !pid_file.exists() && Instant::now() < pid_deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let pid = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .to_string();
            let alive = || {
                Command::new("kill")
                    .args(["-0", &pid])
                    .output()
                    .unwrap()
                    .status
                    .success()
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while alive() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            assert!(!alive(), "grandchild {pid} is still running");
        }

        #[test]
        fn a_background_process_holding_the_pipes_cannot_hang_a_finished_run() {
            let fixture = include_str!("../tests/fixtures/claude-success.json").replace('\n', " ");
            let pid_file =
                std::env::temp_dir().join(format!("heartwood-bg-{}", std::process::id()));
            let program = script(
                "background",
                &format!(
                    "sleep 60 &\necho $! > {}\ncat >/dev/null\necho '{fixture}'",
                    pid_file.display()
                ),
            );
            let started = Instant::now();
            let outcome = ClaudeCodeAdapter::default()
                .with_program(program)
                .run(&request())
                .unwrap();
            assert_eq!(outcome.status, RunStatus::Completed);
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "run waited for the background process"
            );
            let pid = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .to_string();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Command::new("kill")
                .args(["-0", &pid])
                .output()
                .unwrap()
                .status
                .success()
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(50));
            }
            assert!(
                !Command::new("kill")
                    .args(["-0", &pid])
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }

        #[test]
        fn a_process_that_escaped_the_group_cannot_hang_the_run() {
            if Command::new("setsid").arg("--version").output().is_err() {
                return;
            }
            let program = script("escaped", "cat >/dev/null; setsid sleep 30 &\nexit 0");
            let started = Instant::now();
            let _ = ClaudeCodeAdapter::default()
                .with_program(program)
                .run(&request());
            assert!(started.elapsed() < Duration::from_secs(20));
        }

        #[test]
        fn a_success_result_with_a_non_zero_exit_is_not_reported_as_completed() {
            let fixture = include_str!("../tests/fixtures/claude-success.json").replace('\n', " ");
            let program = script(
                "crashed",
                &format!("cat >/dev/null; echo '{fixture}'; exit 9"),
            );
            let outcome = ClaudeCodeAdapter::default()
                .with_program(program)
                .run(&request())
                .unwrap();
            assert_eq!(
                outcome.status,
                RunStatus::Failed {
                    reason: "the agent exited with code 9".into()
                }
            );
        }

        #[test]
        fn detect_gives_up_on_a_cli_that_hangs() {
            let adapter = ClaudeCodeAdapter {
                detect_timeout: Duration::from_millis(200),
                ..ClaudeCodeAdapter::default()
            }
            .with_program(script("detect-hang", "sleep 30"));
            let started = Instant::now();
            assert!(matches!(
                adapter.detect(),
                Err(AdapterError::TimedOut { .. })
            ));
            assert!(started.elapsed() < Duration::from_secs(10));
        }

        #[test]
        fn a_hung_program_is_killed_at_the_timeout() {
            let program = script("hang", "sleep 30");
            let adapter = ClaudeCodeAdapter::default()
                .with_program(program)
                .with_timeout(Duration::from_millis(200));
            let started = Instant::now();
            assert!(matches!(
                adapter.run(&request()),
                Err(AdapterError::TimedOut { .. })
            ));
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }
}
