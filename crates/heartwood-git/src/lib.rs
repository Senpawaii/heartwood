//! Isolated git workspaces for seeds: one shared clone per repository, one worktree and branch
//! per seed, so an agent can never touch the user's own checkout or another seed's files.
//!
//! Every git call goes through [`git`]: argv with no shell, never prompting for credentials,
//! never running `ext::` transports, never running hooks, and always with a deadline.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use thiserror::Error;

/// Network operations and big checkouts can be slow; nothing here should take longer.
const GIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Error)]
pub enum GitError {
    #[error("could not start git (is it installed?): {0}")]
    Spawn(std::io::Error),
    #[error("git {args} failed ({how}): {stderr}")]
    Failed {
        args: String,
        how: String,
        stderr: String,
    },
    #[error("git {args} did not finish within {seconds} seconds and was stopped")]
    TimedOut { args: String, seconds: u64 },
    #[error("{0}")]
    Invalid(String),
}

/// Who commits made by Heartwood are attributed to.
#[derive(Debug, Clone)]
pub struct Author {
    pub name: String,
    pub email: String,
}

impl Default for Author {
    fn default() -> Self {
        Self {
            name: "Heartwood".into(),
            email: "heartwood@users.noreply.github.com".into(),
        }
    }
}

/// Runs `git <args>` in `dir` and returns trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        // Another tool's transports must never run, hooks never run, and a missing credential
        // fails instead of waiting for a prompt nobody will answer.
        .args([
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        // Only these transports may run (no `fd::` or other remote helpers), and ssh fails
        // instead of asking for a passphrase or host-key answer nobody will give.
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    // Variables that would point git at another repository or override the author we pass.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    ] {
        command.env_remove(name);
    }
    let shown = args.join(" ");
    let ran =
        heartwood_proc::run_bounded(command, Vec::new(), GIT_TIMEOUT).map_err(GitError::Spawn)?;
    let Some(status) = ran.status else {
        return Err(GitError::TimedOut {
            args: shown,
            seconds: GIT_TIMEOUT.as_secs(),
        });
    };
    if !status.success() {
        return Err(GitError::Failed {
            args: shown,
            how: heartwood_proc::describe_exit(status),
            stderr: String::from_utf8_lossy(&ran.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&ran.stdout).trim_end().to_string())
}

/// FNV-1a: a stable name for a URL, unlike the standard hasher, which may change between releases.
fn fingerprint(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The shared clone of a repository: cloned on first use, fetched on every later use.
#[derive(Debug, Clone)]
pub struct SharedClone {
    pub path: PathBuf,
}

/// One daemon process owns a work root, so a process-wide lock is enough to keep two seeds for
/// the same repository from cloning, fetching and adding worktrees on top of each other.
static CLONE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    CLONE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clones `url` under `root/repos/` the first time, otherwise fetches. `url` must already have
/// passed the seed's URL allowlist; `--` keeps it from ever being read as an option anyway.
/// The clone is made in a temporary directory and renamed, so an interrupted clone never leaves
/// a half-populated repository that later runs would take for a good one.
pub fn ensure_clone(root: &Path, url: &str) -> Result<SharedClone, GitError> {
    let _guard = lock();
    let repos = root.join("repos");
    std::fs::create_dir_all(&repos).map_err(GitError::Spawn)?;
    let path = repos.join(fingerprint(url));
    if path.join(".git").exists() {
        let origin = git(&path, &["config", "--get", "remote.origin.url"])?;
        if origin != url {
            return Err(GitError::Invalid(format!(
                "{} belongs to {origin:?}, not {url:?}: two urls share one clone name, remove that directory",
                path.display()
            )));
        }
        git(&path, &["fetch", "--prune", "--no-tags", "origin"])?;
    } else {
        let partial = repos.join(format!("{}.partial", fingerprint(url)));
        let _ = std::fs::remove_dir_all(&partial);
        let target = partial.to_string_lossy().into_owned();
        git(&repos, &["clone", "--no-tags", "--", url, &target])?;
        std::fs::rename(&partial, &path).map_err(GitError::Spawn)?;
    }
    Ok(SharedClone { path })
}

/// A seed's isolated working copy on its own branch.
#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    /// The commit the branch started from; what "changed" is measured against.
    start: String,
    clone: PathBuf,
}

impl SharedClone {
    /// Creates `root/work/<branch>` on a new `branch` starting at `origin/<base_ref>`.
    /// Refuses to reuse an existing branch or directory: a leftover from an earlier run is
    /// something a person should look at, not something to overwrite silently.
    pub fn create_worktree(
        &self,
        root: &Path,
        branch: &str,
        base_ref: &str,
    ) -> Result<Worktree, GitError> {
        if branch.is_empty() || branch.starts_with('-') || branch.contains("..") {
            return Err(GitError::Invalid(format!(
                "unusable branch name {branch:?}"
            )));
        }
        let _guard = lock();
        let exists = git(
            &self.path,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .is_ok();
        if exists {
            return Err(GitError::Invalid(format!(
                "branch {branch} already exists in {}: delete it (git branch -D) or pick a new seed id",
                self.path.display()
            )));
        }
        let path = root.join("work").join(branch.replace('/', "_"));
        if path.exists() {
            return Err(GitError::Invalid(format!(
                "{} already exists: remove that worktree (git worktree remove) and delete its branch (git branch -D), or pick a new seed id",
                path.display()
            )));
        }
        std::fs::create_dir_all(root.join("work")).map_err(GitError::Spawn)?;
        let target = path.to_string_lossy().into_owned();
        let start = format!("origin/{base_ref}");
        git(
            &self.path,
            &["worktree", "add", "-b", branch, &target, &start],
        )?;
        let start = git(&path, &["rev-parse", "HEAD"])?;
        Ok(Worktree {
            path,
            start,
            branch: branch.to_string(),
            clone: self.path.clone(),
        })
    }
}

impl Worktree {
    pub fn has_changes(&self) -> Result<bool, GitError> {
        Ok(!git(&self.path, &["status", "--porcelain"])?.is_empty())
    }

    /// Files changed since the worktree was created: committed, staged, unstaged and new.
    /// Measured against the commit the branch started from, not the moving `origin/<base>`,
    /// so upstream commits fetched later never show up as the agent's edits. Renames count as
    /// a deletion and an addition, so both paths are listed. Paths are read NUL-separated, so
    /// names with non-ASCII bytes, quotes or newlines come back as they are on disk.
    pub fn changed_files(&self) -> Result<Vec<String>, GitError> {
        let mut files = Vec::new();
        for args in [
            vec![
                "diff",
                "-z",
                "--name-only",
                "--no-renames",
                self.start.as_str(),
                "--",
            ],
            vec!["ls-files", "-z", "--others", "--exclude-standard"],
        ] {
            files.extend(
                git(&self.path, &args)?
                    .split('\0')
                    .filter(|f| !f.is_empty())
                    .map(str::to_string),
            );
        }
        files.sort();
        files.dedup();
        Ok(files)
    }

    /// Stages everything and commits it. Returns the branch's head, or `None` when the branch is
    /// still where it started, so "the agent did nothing" is visible rather than an empty commit.
    pub fn commit_all(&self, message: &str, author: &Author) -> Result<Option<String>, GitError> {
        if !self.has_changes()? {
            // The agent may have committed on its own: that work is still the seed's result.
            let head = self.head()?;
            return Ok((head != self.start).then_some(head));
        }
        git(&self.path, &["add", "--all"])?;
        let name = format!("user.name={}", author.name);
        let email = format!("user.email={}", author.email);
        git(
            &self.path,
            &[
                "-c",
                &name,
                "-c",
                &email,
                "commit",
                "--no-verify",
                "--no-gpg-sign",
                "-m",
                message,
            ],
        )?;
        git(&self.path, &["rev-parse", "HEAD"]).map(Some)
    }

    pub fn head(&self) -> Result<String, GitError> {
        git(&self.path, &["rev-parse", "HEAD"])
    }

    /// Pushes the seed's branch to `origin` (never a force push).
    pub fn push(&self) -> Result<(), GitError> {
        git(
            &self.path,
            &["push", "--set-upstream", "origin", "--", &self.branch],
        )
        .map(|_| ())
    }

    /// Removes the working directory. The branch stays in the shared clone.
    pub fn remove(&self) -> Result<(), GitError> {
        let target = self.path.to_string_lossy().into_owned();
        git(&self.clone, &["worktree", "remove", "--force", &target]).map(|_| ())
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        origin: PathBuf,
    }

    fn setup(name: &str) -> Fixture {
        let root =
            std::env::temp_dir().join(format!("heartwood-git-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let origin = root.join("origin.git");
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            git(dir, args).unwrap();
        };
        run(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("a.txt"), "one\n").unwrap();
        run(&seed, &["add", "."]);
        run(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        run(
            &root,
            &[
                "clone",
                "-q",
                "--bare",
                "--",
                seed.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );
        Fixture { root, origin }
    }

    fn url(f: &Fixture) -> String {
        f.origin.display().to_string()
    }

    #[test]
    fn a_worktree_starts_at_the_base_ref_on_its_own_branch() {
        let f = setup("base");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/s1", "main")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(tree.path.join("a.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            git(&tree.path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "heartwood/s1"
        );
        assert!(!tree.has_changes().unwrap());
    }

    #[test]
    fn commit_all_commits_edits_and_new_files_and_reports_nothing_to_commit() {
        let f = setup("commit");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/s2", "main")
            .unwrap();
        assert_eq!(tree.commit_all("noop", &Author::default()).unwrap(), None);
        std::fs::write(tree.path.join("a.txt"), "two\n").unwrap();
        std::fs::write(tree.path.join("b.txt"), "new\n").unwrap();
        assert_eq!(
            tree.changed_files().unwrap(),
            vec!["a.txt".to_string(), "b.txt".to_string()]
        );
        let sha = tree.commit_all("feat: change", &Author::default()).unwrap();
        assert_eq!(sha, Some(tree.head().unwrap()));
        assert!(!tree.has_changes().unwrap());
        assert_eq!(
            git(&tree.path, &["log", "-1", "--format=%an <%ae>|%s"]).unwrap(),
            "Heartwood <heartwood@users.noreply.github.com>|feat: change"
        );
        assert_eq!(
            tree.changed_files().unwrap(),
            vec!["a.txt".to_string(), "b.txt".to_string()]
        );
    }

    #[test]
    fn push_publishes_the_branch_to_origin() {
        let f = setup("push");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/s3", "main")
            .unwrap();
        std::fs::write(tree.path.join("c.txt"), "x\n").unwrap();
        tree.commit_all("feat: c", &Author::default()).unwrap();
        tree.push().unwrap();
        let heads = git(&f.origin, &["branch", "--list", "heartwood/s3"]).unwrap();
        assert!(heads.contains("heartwood/s3"));
    }

    #[test]
    fn a_second_use_fetches_new_commits_instead_of_recloning() {
        let f = setup("fetch");
        let first = ensure_clone(&f.root, &url(&f)).unwrap();
        let seed = f.root.join("seed");
        std::fs::write(seed.join("late.txt"), "l\n").unwrap();
        git(&seed, &["add", "."]).unwrap();
        git(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "late",
            ],
        )
        .unwrap();
        git(
            &seed,
            &["push", "-q", "--", f.origin.to_str().unwrap(), "main"],
        )
        .unwrap();
        let again = ensure_clone(&f.root, &url(&f)).unwrap();
        assert_eq!(first.path, again.path);
        let tree = again
            .create_worktree(&f.root, "heartwood/s4", "main")
            .unwrap();
        assert!(tree.path.join("late.txt").exists());
    }

    #[test]
    fn an_existing_worktree_is_refused_not_overwritten() {
        let f = setup("exists");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        clone
            .create_worktree(&f.root, "heartwood/s5", "main")
            .unwrap();
        let error = clone
            .create_worktree(&f.root, "heartwood/s5", "main")
            .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
    }

    #[test]
    fn an_unknown_base_ref_fails_with_git_stderr() {
        let f = setup("noref");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let error = clone
            .create_worktree(&f.root, "heartwood/s6", "nope")
            .unwrap_err();
        assert!(matches!(error, GitError::Failed { .. }), "{error}");
    }

    #[test]
    fn the_ext_transport_never_runs() {
        let f = setup("ext");
        let marker = f.root.join("pwned");
        let url = format!("ext::sh -c touch% {}", marker.display());
        assert!(ensure_clone(&f.root, &url).is_err());
        assert!(!marker.exists());
    }

    #[test]
    fn upstream_commits_fetched_later_are_not_the_agents_changes() {
        let f = setup("moving");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/m1", "main")
            .unwrap();
        let seed = f.root.join("seed");
        std::fs::write(seed.join("upstream.txt"), "u\n").unwrap();
        git(&seed, &["add", "."]).unwrap();
        git(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "up",
            ],
        )
        .unwrap();
        git(
            &seed,
            &["push", "-q", "--", f.origin.to_str().unwrap(), "main"],
        )
        .unwrap();
        ensure_clone(&f.root, &url(&f)).unwrap();
        assert_eq!(tree.changed_files().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn odd_file_names_come_back_exactly() {
        let f = setup("names");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/n1", "main")
            .unwrap();
        std::fs::write(tree.path.join("é \"q\".md"), "x").unwrap();
        assert_eq!(
            tree.changed_files().unwrap(),
            vec!["é \"q\".md".to_string()]
        );
    }

    #[test]
    fn work_the_agent_committed_itself_is_not_reported_as_nothing() {
        let f = setup("selfcommit");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/c1", "main")
            .unwrap();
        std::fs::write(tree.path.join("x.txt"), "x").unwrap();
        git(&tree.path, &["add", "."]).unwrap();
        git(
            &tree.path,
            &[
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@a",
                "commit",
                "-q",
                "-m",
                "mine",
            ],
        )
        .unwrap();
        let head = tree.head().unwrap();
        assert_eq!(
            tree.commit_all("unused", &Author::default()).unwrap(),
            Some(head)
        );
    }

    #[test]
    fn two_seeds_for_one_repository_can_start_at_once() {
        let f = setup("race");
        let (root, origin) = (f.root.clone(), url(&f));
        let handles: Vec<_> = (0..4)
            .map(|n| {
                let (root, origin) = (root.clone(), origin.clone());
                std::thread::spawn(move || {
                    let clone = ensure_clone(&root, &origin).unwrap();
                    clone
                        .create_worktree(&root, &format!("heartwood/r{n}"), "main")
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn a_leftover_branch_is_refused_with_the_right_advice() {
        let f = setup("leftover");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/l1", "main")
            .unwrap();
        tree.remove().unwrap();
        let error = clone
            .create_worktree(&f.root, "heartwood/l1", "main")
            .unwrap_err();
        assert!(error.to_string().contains("git branch -D"), "{error}");
    }

    #[test]
    fn remove_deletes_the_working_directory() {
        let f = setup("remove");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/s7", "main")
            .unwrap();
        tree.remove().unwrap();
        assert!(!tree.path.exists());
    }
}
