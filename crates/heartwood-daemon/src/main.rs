use std::path::PathBuf;
use std::process::ExitCode;

use std::time::Duration;

use heartwood_adapter::ClaudeCodeAdapter;
use heartwood_daemon::load_seed;
use heartwood_daemon::pipeline::{Outcome, PipelineConfig, run_seed};
use heartwood_daemon::pr::GhApiPrOpener;
use heartwood_gate::{CheckOutcome, run_gate};

/// Each check may run this long before it is stopped and counted as failed.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15 * 60);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [command, path] if command == "check-seed" => match load_seed(&PathBuf::from(path)) {
            Ok(seed) => {
                println!(
                    "seed {} is valid ({} check(s))",
                    seed.id,
                    seed.done_when.len()
                );
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        },
        [command, path, workdir] if command == "gate" => gate(path, workdir),
        [command, path, work_root] if command == "run" => run(path, work_root),
        _ => {
            eprintln!(
                "usage: heartwood check-seed <seed.json>\n       heartwood gate <seed.json> <workdir>\n       heartwood run <seed.json> <work-root>   (reads $HEARTWOOD_TRAILER)"
            );
            ExitCode::from(2)
        }
    }
}

/// Runs the seed's `done_when` checks in `workdir`. Exit 0 only when every check passed.
fn gate(path: &str, workdir: &str) -> ExitCode {
    let seed = match load_seed(&PathBuf::from(path)) {
        Ok(seed) => seed,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let report = run_gate(&seed.done_when, &PathBuf::from(workdir), CHECK_TIMEOUT);
    for result in &report.results {
        println!(
            "{} {} ({} ms)",
            result.name, result.outcome, result.duration_ms
        );
        if result.outcome != CheckOutcome::Passed && !result.output_tail.is_empty() {
            println!("{}", result.output_tail);
        }
    }
    if report.passed() {
        println!("gate passed");
        ExitCode::SUCCESS
    } else {
        println!("gate failed");
        ExitCode::FAILURE
    }
}

/// Runs one seed end to end: worktree, Claude Code, the gate, and a pull request. Commit and PR
/// text end with `$HEARTWOOD_TRAILER` when it is set (for example attribution lines).
fn run(path: &str, work_root: &str) -> ExitCode {
    let seed = match load_seed(&PathBuf::from(path)) {
        Ok(seed) => seed,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if seed.pr_title.is_none() {
        eprintln!(
            "note: the seed has no pr_title, so the commit and PR title will be a guess (chore: ...). Repositories that check titles need one."
        );
    }
    let commands: Vec<&[String]> = seed.done_when.iter().map(|c| c.argv.as_slice()).collect();
    for argv in ClaudeCodeAdapter::inexpressible(commands.iter().copied()) {
        eprintln!(
            "note: the agent cannot run `{}` itself (it has characters that cannot be allowed safely); the gate still runs it",
            argv.join(" ")
        );
    }
    let agent = ClaudeCodeAdapter::default().allowing_commands(commands);
    let mut config = PipelineConfig::new(PathBuf::from(work_root));
    config.trailer = std::env::var("HEARTWOOD_TRAILER").unwrap_or_default();
    match run_seed(&seed, &agent, &GhApiPrOpener, &config) {
        Ok(run) => {
            for line in &run.log {
                println!("{line}");
            }
            println!(
                "attempts {}, cost {}",
                run.attempts,
                match run.usage.cost_usd {
                    Some(cost) => format!("${cost:.2}"),
                    None if run.attempts == 0 => "$0.00".to_string(),
                    None => "unknown".to_string(),
                }
            );
            match run.outcome {
                Outcome::PrOpened { url } => {
                    println!("pull request: {url}");
                    ExitCode::SUCCESS
                }
                Outcome::PrFailed { branch, message } => {
                    println!(
                        "the work is done and checked, and branch {branch} is pushed, but the pull request could not be opened ({message}). Open it from that branch; do not re-run this seed."
                    );
                    ExitCode::FAILURE
                }
                Outcome::PushFailed { branch, message } => {
                    println!(
                        "the work is committed on local branch {branch} in the shared clone but the push failed ({message}). Push that branch by hand; do not re-run this seed."
                    );
                    ExitCode::FAILURE
                }
                other => {
                    println!("no pull request: {other:?}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
