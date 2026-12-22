use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use std::time::Duration;

use heartwood_adapter::{AgentAdapter, ClaudeCodeAdapter};
use heartwood_core::AgentChoice;
use heartwood_daemon::eval::run_eval;
use heartwood_daemon::load_seed;
use heartwood_daemon::pipeline::{Outcome, PipelineConfig, run_seed};
use heartwood_daemon::pr::GhApiPrOpener;
use heartwood_daemon::sync::sync;
use heartwood_gate::{CheckOutcome, run_gate};
use heartwood_rings::{Report, RingError, RingStore};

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
        [command, set, work_root, agent @ ..] if command == "eval" && agent.len() <= 2 => {
            eval(set, work_root, agent)
        }
        [command, work_root] if command == "report" => report(work_root, false),
        [command, work_root] if command == "sync" => report(work_root, true),
        _ => {
            eprintln!(
                "usage: heartwood check-seed <seed.json>\n       heartwood gate <seed.json> <workdir>\n       heartwood run <seed.json> <work-root>   (reads $HEARTWOOD_TRAILER)\n       heartwood sync <work-root>              (asks GitHub what became of the pull requests, then reports)\n       heartwood report <work-root>\n       heartwood eval <set.json> <work-root> [model] [effort]   (tests the verifier on known bugs; costs usage)"
            );
            ExitCode::from(2)
        }
    }
}

/// Runs the verifier on changes whose bugs are known. `agent` is the model and effort to try, if
/// not the usual ones. The full answers go to a file, to see what was missed and why.
fn eval(set: &str, work_root: &str, agent: &[String]) -> ExitCode {
    let path = Path::new(set);
    let effort = match agent
        .get(1)
        .map(|e| serde_json::from_value(e.as_str().into()))
    {
        None => None,
        Some(Ok(effort)) => Some(effort),
        Some(Err(error)) => {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
    };
    let choice = AgentChoice {
        model: agent.first().cloned(),
        effort,
    };
    let result = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {set}: {e}"))
        .and_then(|text| serde_json::from_str(&text).map_err(|e| format!("{set}: {e}")))
        .and_then(|cases| {
            // Absolute first: a bare file name has an empty parent.
            let set_path = std::path::absolute(path).map_err(|e| e.to_string())?;
            let folder = set_path.parent().unwrap_or(Path::new("/"));
            let work_root = std::path::absolute(work_root).map_err(|e| e.to_string())?;
            let verifier = ClaudeCodeAdapter::read_only();
            let used = verifier.resolve(&choice);
            println!(
                "verifier: model {}, effort {}",
                used.model.as_deref().unwrap_or("default"),
                used.effort
                    .map_or("default", heartwood_core::Effort::as_str)
            );
            // Compared on 32 real answers: Sonnet agreed with Opus on all but one, Haiku changed its
            // mind from one try to the next.
            let judge = ClaudeCodeAdapter::read_only().with_default_model("sonnet");
            let results = run_eval(&cases, folder, &work_root, &verifier, &choice, &judge)
                .map_err(|e| e.to_string())?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let file = work_root.join(format!("eval-{}.json", now.as_millis()));
            let saved = serde_json::to_string_pretty(&results)
                .map_err(|e| e.to_string())
                .and_then(|text| std::fs::write(&file, text).map_err(|e| e.to_string()));
            // Shown whether or not that worked, and not with `print!`, which panics when nobody
            // reads it any more: the answers are paid for.
            let _ = write!(std::io::stdout(), "{results}");
            saved.map_err(|e| format!("could not save the full answers: {e}"))?;
            let _ = writeln!(std::io::stdout(), "full answers  {}", file.display());
            Ok(())
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// The record of every run, next to the clones and worktrees.
fn open_rings(work_root: &Path) -> Result<RingStore, RingError> {
    RingStore::open(&work_root.join("rings.db"))
}

/// Prints speed, quality and cost over all runs.
fn report(work_root: &str, ask_forge: bool) -> ExitCode {
    // As the pipeline does: git runs in other directories.
    let work_root = &std::path::absolute(work_root).unwrap_or_else(|_| PathBuf::from(work_root));
    let result = open_rings(work_root).and_then(|store| {
        let problems = if ask_forge {
            sync(&store, &GhApiPrOpener, work_root)?
        } else {
            Vec::new()
        };
        Ok((Report::new(&store.all()?), problems))
    });
    match result {
        Ok((report, problems)) => {
            print!("{report}");
            for problem in &problems {
                eprintln!("{problem}");
            }
            if problems.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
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
    config.verifier = Some(Arc::new(ClaudeCodeAdapter::read_only()));
    // Not `println!`: it panics when nobody reads the output any more, and would end a run that is
    // already paid for.
    config.on_line = |line| {
        let _ = writeln!(std::io::stdout(), "{line}");
    };
    config.trailer = std::env::var("HEARTWOOD_TRAILER").unwrap_or_default();
    let rings = match std::fs::create_dir_all(work_root)
        .map_err(|e| e.to_string())
        .and_then(|()| open_rings(Path::new(work_root)).map_err(|e| e.to_string()))
    {
        Ok(rings) => rings,
        Err(error) => {
            eprintln!("cannot keep a record in {work_root}: {error}");
            return ExitCode::FAILURE;
        }
    };
    match run_seed(&seed, &agent, &GhApiPrOpener, &rings, &config) {
        Ok(run) => {
            println!("attempts {}, cost {}", run.attempts, run.cost());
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
