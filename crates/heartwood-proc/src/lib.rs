//! Runs a child process with a deadline, in its own process group, and always cleans up after it.
//!
//! Both the agent adapter and the gate runner need this, and the details are easy to get wrong
//! (pipe deadlocks, orphaned subprocesses, pid reuse), so it lives in one place.

use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// What a bounded run produced.
#[derive(Debug)]
pub struct Bounded {
    /// `None` when the process was killed at the deadline.
    pub status: Option<ExitStatus>,
    /// Empty when killed at the deadline.
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs `command` with `stdin` as its input. It gets its own process group, which is killed
/// when the process exits and at the deadline, so nothing it started can outlive the run.
/// Only the spawn error is an `Err`; a timeout is `status: None`.
pub fn run_bounded(
    mut command: Command,
    stdin: Vec<u8>,
    timeout: Duration,
) -> std::io::Result<Bounded> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn()?;

    // The input is written on its own thread so a large input or large output cannot deadlock.
    // A write error means the child exited early; its status and stderr say why.
    let pipe = child.stdin.take();
    thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let _ = pipe.write_all(&stdin);
        }
    });
    let stdout = spawn_reader(child.stdout.take());
    let stderr = spawn_reader(child.stderr.take());

    let Some(status) = wait_or_kill(&mut child, timeout)? else {
        return Ok(Bounded {
            status: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
        });
    };
    Ok(Bounded {
        status: Some(status),
        stdout: collect(&stdout),
        stderr: collect(&stderr),
    })
}

/// A short description of how a process ended, for messages.
pub fn describe_exit(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("killed by signal {signal}");
        }
    }
    match status.code() {
        Some(code) => format!("exited with code {code}"),
        None => "exited without a status".to_string(),
    }
}

/// How long to wait for output after the process has exited. A process that escaped the process's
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

/// Kills the process's process group: the agent and everything it started. The agent runs in its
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
