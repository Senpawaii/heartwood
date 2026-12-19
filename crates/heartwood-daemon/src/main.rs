use std::path::PathBuf;
use std::process::ExitCode;

use std::time::Duration;

use heartwood_daemon::load_seed;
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
        _ => {
            eprintln!(
                "usage: heartwood check-seed <seed.json>\n       heartwood gate <seed.json> <workdir>"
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
            "{:?} {} ({} ms)",
            result.outcome, result.name, result.duration_ms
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
