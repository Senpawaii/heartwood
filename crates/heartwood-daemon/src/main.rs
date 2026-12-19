use std::path::PathBuf;
use std::process::ExitCode;

use heartwood_daemon::load_seed;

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
        _ => {
            eprintln!("usage: heartwood check-seed <seed.json>");
            ExitCode::from(2)
        }
    }
}
