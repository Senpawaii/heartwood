use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use heartwood_core::Usage;
use serde::Deserialize;

use crate::{AdapterError, AgentAdapter, Detected, RunOutcome, RunRequest, RunStatus};

/// Claude Code in headless mode, using the logged-in subscription.
pub struct ClaudeCodeAdapter {
    program: String,
    permission_mode: String,
    allowed_tools: Vec<String>,
    timeout: Duration,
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
            permission_mode: "acceptEdits".into(),
            allowed_tools: ["Read", "Edit", "Write", "Glob", "Grep"]
                .map(String::from)
                .to_vec(),
            timeout: Duration::from_secs(30 * 60),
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

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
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

    /// The prompt goes on stdin. Billing and provider variables are removed so a stray key can
    /// never switch a subscription run to pay-as-you-go billing or another provider.
    fn command(&self, request: &RunRequest) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(self.args(request))
            .current_dir(&request.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in BILLING_ENV {
            command.env_remove(name);
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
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

        // The prompt is written on its own thread so a large prompt or large output cannot
        // deadlock. A write error means the child exited early; its exit status and stderr,
        // collected below, say why.
        let prompt = request.prompt.clone().into_bytes();
        let stdin = child.stdin.take();
        thread::spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&prompt);
            }
        });
        let stdout = spawn_reader(child.stdout.take());
        let stderr = spawn_reader(child.stderr.take());

        let status = wait_or_kill(&mut child, self.timeout).map_err(|e| AdapterError::Spawn {
            program: self.program.clone(),
            source: e,
        })?;
        let Some(status) = status else {
            return Err(AdapterError::TimedOut {
                program: self.program.clone(),
                seconds: self.timeout.as_secs(),
            });
        };
        let stdout = collect(&stdout);
        let stderr = collect(&stderr);

        // A failed run (turn or budget limit) exits non-zero but still reports usage and cost on stdout.
        match parse_result(String::from_utf8_lossy(&stdout).trim()) {
            Ok(mut outcome) => {
                if !status.success() && outcome.status == RunStatus::Completed {
                    outcome.status = RunStatus::Failed {
                        reason: describe_exit(status),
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

fn describe_exit(status: std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("the agent was killed by signal {signal}");
        }
    }
    match status.code() {
        Some(code) => format!("the agent exited with code {code}"),
        None => "the agent exited without a status".to_string(),
    }
}

/// How long to wait for output after the agent has exited. A process that escaped the agent's
/// group (for example via `setsid`) can keep a pipe open, so the wait is bounded.
const OUTPUT_GRACE: Duration = Duration::from_secs(5);

fn spawn_reader(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buffer);
        }
        let _ = sender.send(buffer);
    });
    receiver
}

fn collect(receiver: &mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    receiver.recv_timeout(OUTPUT_GRACE).unwrap_or_default()
}

/// Kills the agent's process group: the agent and everything it started. The agent runs in its
/// own group, so tool subprocesses cannot outlive it. A group that is already empty is not an error.
fn kill_group(leader: u32) -> bool {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        if let Ok(pid) = i32::try_from(leader) {
            return killpg(Pid::from_raw(pid), Signal::SIGKILL).is_ok();
        }
    }
    let _ = leader;
    false
}

/// Whether the child has exited. Where `waitid` is available it does not reap the child, so its
/// pid stays reserved while the group is swept. Elsewhere the child is reaped here, so the sweep
/// is skipped (a recycled pid could be hit) and a leftover process can only delay output until
/// the grace period ends.
fn has_exited(child: &mut Child) -> std::io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
        if let Ok(pid) = i32::try_from(child.id()) {
            let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
            return match waitid(Id::Pid(nix::unistd::Pid::from_raw(pid)), flags) {
                Ok(WaitStatus::StillAlive) => Ok(false),
                Ok(_) => Ok(true),
                Err(e) => Err(std::io::Error::from(e)),
            };
        }
    }
    Ok(child.try_wait()?.is_some())
}

/// Waits for the child, killing it at the deadline. Returns `None` when it was killed.
fn wait_or_kill(child: &mut Child, timeout: Duration) -> std::io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        if has_exited(child)? {
            // The leader is not reaped yet, so its pid cannot have been reused: stop whatever
            // the agent left running before reaping it, so it cannot hold the output pipes
            // open or keep spending usage after the run is over.
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
            kill_group(child.id());
            return Ok(Some(child.wait()?));
        }
        if started.elapsed() >= timeout {
            if !kill_group(child.id()) {
                let _ = child.kill();
            }
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(25));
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
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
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
