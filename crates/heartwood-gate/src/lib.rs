//! Runs a seed's `done_when` checks. This is the pass/fail that decides whether work is finished:
//! no check, no timer and no agent opinion can stand in for it.
//!
//! Checks run as argv with no shell, each in its own process group with a deadline.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use heartwood_core::Check;

/// Longest output kept per check. The end of the output is kept because that is where test
/// runners print the failure summary.
const OUTPUT_TAIL_CHARS: usize = 4000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    /// The check ran and exited non-zero (or was killed by a signal).
    Failed {
        reason: String,
    },
    TimedOut {
        millis: u64,
    },
    /// The check could not start, for example the program is not installed.
    NotRunnable {
        reason: String,
    },
}

impl std::fmt::Display for CheckOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Passed => write!(f, "PASSED"),
            Self::Failed { reason } => write!(f, "FAILED: {reason}"),
            Self::TimedOut { millis } => write!(f, "TIMED OUT after {millis} ms"),
            Self::NotRunnable { reason } => write!(f, "NOT RUNNABLE: {reason}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub name: String,
    pub outcome: CheckOutcome,
    pub duration_ms: u64,
    /// The end of stdout then stderr. Empty for a check that timed out or could not start.
    pub output_tail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateReport {
    pub results: Vec<CheckResult>,
}

impl GateReport {
    /// True only when there is at least one check and every check passed. An empty gate is not
    /// a pass: "nothing to check" must never read as "done".
    pub fn passed(&self) -> bool {
        !self.results.is_empty()
            && self
                .results
                .iter()
                .all(|r| r.outcome == CheckOutcome::Passed)
    }

    pub fn failures(&self) -> impl Iterator<Item = &CheckResult> {
        self.results
            .iter()
            .filter(|r| r.outcome != CheckOutcome::Passed)
    }
}

/// Runs every check in `workdir`, one after another, and reports all of them, so one pass over
/// the report shows everything that is still wrong.
pub fn run_gate(checks: &[Check], workdir: &Path, timeout_per_check: Duration) -> GateReport {
    GateReport {
        results: checks
            .iter()
            .map(|check| run_check(check, workdir, timeout_per_check))
            .collect(),
    }
}

fn run_check(check: &Check, workdir: &Path, timeout: Duration) -> CheckResult {
    let started = Instant::now();
    let finish = |outcome, output_tail| CheckResult {
        name: check.name.clone(),
        outcome,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        output_tail,
    };
    let Some((program, args)) = check.argv.split_first() else {
        return finish(
            CheckOutcome::NotRunnable {
                reason: "the check has an empty argv".into(),
            },
            String::new(),
        );
    };
    let mut command = Command::new(program);
    command.args(args).current_dir(workdir);
    match heartwood_proc::run_bounded(command, Vec::new(), timeout) {
        Err(error) => finish(
            CheckOutcome::NotRunnable {
                reason: format!("could not start {program}: {error}"),
            },
            String::new(),
        ),
        Ok(ran) => match ran.status {
            None => finish(
                CheckOutcome::TimedOut {
                    millis: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                },
                String::new(),
            ),
            Some(status) => {
                let mut text = String::from_utf8_lossy(&ran.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&ran.stderr));
                let outcome = if status.success() {
                    CheckOutcome::Passed
                } else {
                    CheckOutcome::Failed {
                        reason: heartwood_proc::describe_exit(status),
                    }
                };
                finish(outcome, tail(&text))
            }
        },
    }
}

fn tail(text: &str) -> String {
    let text = text.trim_end();
    let count = text.chars().count();
    if count <= OUTPUT_TAIL_CHARS {
        return text.to_string();
    }
    text.chars().skip(count - OUTPUT_TAIL_CHARS).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn check(name: &str, argv: &[&str]) -> Check {
        Check {
            name: name.into(),
            argv: argv.iter().map(|s| (*s).to_string()).collect(),
            before: heartwood_core::Before::Passes,
        }
    }

    fn run(checks: &[Check]) -> GateReport {
        run_gate(checks, Path::new("."), Duration::from_secs(10))
    }

    #[test]
    fn exit_zero_passes_and_non_zero_fails_with_its_output() {
        let report = run(&[
            check("ok", &["sh", "-c", "echo fine"]),
            check("bad", &["sh", "-c", "echo broke >&2; exit 3"]),
        ]);
        assert!(!report.passed());
        assert_eq!(report.results[0].outcome, CheckOutcome::Passed);
        assert_eq!(report.results[0].output_tail, "fine");
        assert_eq!(
            report.results[1].outcome,
            CheckOutcome::Failed {
                reason: "exited with code 3".into()
            }
        );
        assert_eq!(report.results[1].output_tail, "broke");
        assert_eq!(report.failures().count(), 1);
    }

    #[test]
    fn every_check_runs_even_after_a_failure() {
        let report = run(&[check("bad", &["false"]), check("ok", &["true"])]);
        assert_eq!(report.results.len(), 2);
        assert_eq!(report.results[1].outcome, CheckOutcome::Passed);
    }

    #[test]
    fn all_passing_is_a_pass() {
        assert!(run(&[check("a", &["true"]), check("b", &["true"])]).passed());
    }

    #[test]
    fn an_empty_gate_is_not_a_pass() {
        assert!(!run(&[]).passed());
    }

    #[test]
    fn a_missing_program_is_not_runnable_and_not_a_pass() {
        let report = run(&[check("x", &["definitely-not-installed-heartwood"])]);
        assert!(!report.passed());
        assert!(matches!(
            report.results[0].outcome,
            CheckOutcome::NotRunnable { .. }
        ));
    }

    #[test]
    fn an_empty_argv_is_not_runnable() {
        let report = run(&[check("x", &[])]);
        assert!(matches!(
            report.results[0].outcome,
            CheckOutcome::NotRunnable { .. }
        ));
    }

    #[test]
    fn a_check_that_runs_too_long_is_stopped_and_fails() {
        let started = Instant::now();
        let report = run_gate(
            &[check("slow", &["sleep", "30"])],
            Path::new("."),
            Duration::from_millis(300),
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            report.results[0].outcome,
            CheckOutcome::TimedOut { millis: 300 }
        );
        assert!(!report.passed());
    }

    #[test]
    fn arguments_are_not_interpreted_by_a_shell() {
        let report = run(&[check("lit", &["echo", "$HOME; echo injected"])]);
        assert_eq!(report.results[0].output_tail, "$HOME; echo injected");
    }

    #[test]
    fn checks_run_in_the_given_directory() {
        let dir = std::env::temp_dir();
        let report = run_gate(&[check("pwd", &["pwd"])], &dir, Duration::from_secs(10));
        let shown = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(report.results[0].output_tail, shown.display().to_string());
    }

    #[test]
    fn long_output_keeps_the_end() {
        let report = run(&[check(
            "long",
            &["sh", "-c", "yes x | head -n 5000; echo THE-END"],
        )]);
        let out = &report.results[0].output_tail;
        assert!(out.ends_with("THE-END"));
        assert!(out.chars().count() <= OUTPUT_TAIL_CHARS);
    }
}
