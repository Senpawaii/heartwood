//! Isolated git workspaces for seeds: one shared clone per repository, one worktree and branch
//! per seed, so an agent can never touch the user's own checkout or another seed's files.
//!
//! Every git call goes through [`git`]: argv with no shell, never prompting for credentials,
//! never running `ext::` transports, never running hooks, and always with a deadline.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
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
            // Git runs the programs named by these settings, so they are pinned off here.
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            // Would print signature checks in between what we read.
            "-c",
            "log.showSignature=false",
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
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        command.env_remove(name);
    }
    let shown = redact(&args.join(" "));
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
            stderr: redact(String::from_utf8_lossy(&ran.stderr).trim()),
        });
    }
    Ok(String::from_utf8_lossy(&ran.stdout).trim_end().to_string())
}

/// Hides credentials in `scheme://user:secret@host` so error text can be logged and shown to the
/// agent without leaking a token that was part of a repository URL.
fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(tail.len());
        match tail[..end].rfind('@') {
            Some(i) => {
                out.push_str("***@");
                rest = &tail[i + 1..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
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

/// Keeps two seeds for the same repository, in this process or another, from cloning, fetching
/// and adding worktrees on top of each other. `dir` holds the clones. Released when dropped, and
/// by the system if the process dies.
fn lock(dir: &Path) -> Result<Lock, GitError> {
    // A file lock is per open file, so threads of one process wait for each other too.
    let path = dir.join(".lock");
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::File::create(&path))
        .and_then(|file| file.lock().map(|()| Lock { _file: file }))
        .map_err(|error| GitError::Invalid(format!("could not lock {}: {error}", path.display())))
}

struct Lock {
    _file: std::fs::File,
}

/// Clones `url` under `root/repos/` the first time, otherwise fetches. `url` must already have
/// passed the seed's URL allowlist; `--` keeps it from ever being read as an option anyway.
/// The clone is made in a temporary directory and renamed, so an interrupted clone never leaves
/// a half-populated repository that later runs would take for a good one.
pub fn ensure_clone(root: &Path, url: &str) -> Result<SharedClone, GitError> {
    let repos = root.join("repos");
    let _guard = lock(&repos)?;
    let path = repos.join(fingerprint(url));
    if path.join(".git").exists() {
        let origin =
            std::fs::read_to_string(path.join(".git").join("heartwood-url")).unwrap_or_default();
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
        std::fs::write(partial.join(".git").join("heartwood-url"), url).map_err(GitError::Spawn)?;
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
    /// The worktree's git directory, found once at creation. Every later git call names it
    /// explicitly, so a rewritten `.git` pointer file inside the agent's directory is never read.
    git_dir: PathBuf,
}

/// A merged change, by every name a revert may use for it.
struct Merged<'a> {
    commits: Vec<&'a str>,
    pull_request: &'a str,
    title: &'a str,
}

impl Merged<'_> {
    /// Whether the commit with this message says that it undoes the change.
    fn undone_by(&self, message: &str) -> bool {
        // An exact name decides: two changes can have the same title.
        let mut named = false;
        for line in message.lines() {
            if let Some(rest) = line.strip_prefix("This reverts commit ") {
                named = true;
                let end = rest
                    .find(|c: char| !c.is_ascii_hexdigit())
                    .unwrap_or(rest.len());
                // It may be shortened, as `git revert --reference` does.
                if end >= 7 && self.commits.iter().any(|c| c.starts_with(&rest[..end])) {
                    return true;
                }
            } else if let Some((repo, rest)) = line
                .strip_prefix("Reverts ")
                .and_then(|rest| rest.split_once('#'))
                // `owner/repo#7`, or `#7` for this repository.
                && !repo.contains(' ')
            {
                let end = rest
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(rest.len());
                let (ours, number) = self.pull_request.split_once('#').unwrap_or_default();
                if &rest[..end] != number {
                    named |= end > 0;
                } else if repo.is_empty() || repo.eq_ignore_ascii_case(ours) {
                    return true;
                }
                // Our number under another name: the repository may have been renamed, so the
                // title decides.
            }
        }
        !named && self.title_undone_by(message.lines().next().unwrap_or_default())
    }

    fn title_undone_by(&self, subject: &str) -> bool {
        // A squash merge adds the pull request's number to its title; the revert may be named
        // after the title without it.
        let number = self.pull_request.rsplit_once('#').map_or("", |(_, n)| n);
        let bare = self
            .title
            .strip_suffix(&format!(" (#{number})"))
            .unwrap_or(self.title);
        [self.title, bare].iter().any(|title| {
            subject
                .strip_prefix(&format!("Revert \"{title}\""))
                // GitHub adds the number of the pull request that did the revert.
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(" (#"))
        })
    }
}

/// A folder name for a branch, different for every branch: `_` becomes `__` and `/` becomes `_-`.
/// Only plain characters, because tools run inside this folder and some read its path as a URL:
/// Node refuses to load any module from a path that contains `%2F`.
fn folder_name(branch: &str) -> String {
    branch.replace('_', "__").replace('/', "_-")
}

/// A commit that undid an earlier one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revert {
    pub commit: String,
    /// Seconds since 1970.
    pub at: i64,
}

/// Numbers the snapshots of this process.
static SNAPSHOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Longer than any verifier may take, so what is older belongs to nobody.
const SNAPSHOT_LIFE: Duration = Duration::from_secs(24 * 60 * 60);

fn delete_old(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let age = entry
            .metadata()
            .and_then(|data| data.modified())
            .ok()
            .and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age > SNAPSHOT_LIFE) {
            let _ = delete_tree(&entry.path());
        }
    }
}

/// What is staged in the worktree at `path`, against `base`, without hiding anything: git would
/// show a file as binary, without its content, because of one NUL byte or a line in
/// `.gitattributes`. Files that really are binary are listed at the end instead.
fn full_diff(path: &Path, base: &str) -> Result<String, GitError> {
    let options = ["diff", "--cached", "--no-renames", "--no-ext-diff"];
    let counts = git(path, &[&options[..], &["--numstat", "-z", base]].concat())?;
    let mut binary = Vec::new();
    for name in counts
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("-\t-\t"))
    {
        // As it is now, or as it was if it was deleted.
        let content = git(path, &["show", &format!(":{name}")])
            .or_else(|_| git(path, &["show", &format!("{base}:{name}")]))?;
        // Bytes that are not text come back as U+FFFD.
        let odd = content
            .chars()
            .filter(|c| *c == '\u{fffd}' || (c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
            .count();
        // A few in a short file prove nothing.
        if odd > 8 && odd * 20 > content.chars().count() {
            binary.push(name);
        }
    }
    let excluded: Vec<String> = binary
        .iter()
        .map(|name| format!(":(top,exclude,literal){name}"))
        .collect();
    let mut args = options.to_vec();
    args.extend(["--no-color", "--no-textconv", "--text", base, "--", ":/"]);
    args.extend(excluded.iter().map(String::as_str));
    let mut diff = git(path, &args)?;
    for name in binary {
        let _ = write!(
            diff,
            "\nBinary file changed, content not shown (read it if it should be text): {name:?}"
        );
    }
    Ok(diff)
}

/// The files of one commit in a folder of their own, without the repository they came from: nothing
/// in it tells what happened to them later. Deleted when dropped.
#[derive(Debug)]
pub struct Snapshot {
    pub path: PathBuf,
    /// What changed since the base commit.
    pub diff: String,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = delete_tree(&self.path);
    }
}

impl SharedClone {
    /// Fetches a commit that is on no branch we have, such as one of a pull request.
    fn ensure_commit(&self, commit: &str) -> Result<(), GitError> {
        let valid = commit.len() >= 40 && commit.chars().all(|c| c.is_ascii_hexdigit());
        if !valid {
            return Err(GitError::Invalid(format!(
                "{commit:?} is not a full commit hash"
            )));
        }
        let object = format!("{commit}^{{commit}}");
        if git(&self.path, &["cat-file", "-e", &object]).is_err() {
            git(&self.path, &["fetch", "--no-tags", "origin", commit])?;
        }
        Ok(())
    }

    /// Writes the files of `head` to `path`, with `edits` (a patch file) applied if there is one.
    pub fn snapshot(
        &self,
        path: &Path,
        base: &str,
        head: &str,
        edits: Option<&Path>,
    ) -> Result<Snapshot, GitError> {
        let _guard = lock(self.path.parent().unwrap_or(&self.path))?;
        self.ensure_commit(base)?;
        self.ensure_commit(head)?;
        // Left by runs that were killed.
        if let Some(parent) = path.parent() {
            delete_old(parent);
        }
        delete_tree(path)
            .and_then(|()| std::fs::create_dir_all(path.parent().unwrap_or(path)))
            .map_err(|error| {
                GitError::Invalid(format!("could not prepare {}: {error}", path.display()))
            })?;
        let mut snapshot = Snapshot {
            path: path.to_path_buf(),
            diff: String::new(),
        };
        let target = path.to_string_lossy().into_owned();
        git(
            &self.path,
            &[
                "worktree",
                "add", // Twice: also when a folder of this name was deleted without telling git, and
                // git still holds it locked because it was stopped halfway.
                "--force", "--force", "--detach", &target, head,
            ],
        )?;
        if let Some(edits) = edits {
            git(path, &["apply", "--index", &edits.to_string_lossy()])?;
        }
        snapshot.diff = full_diff(path, base)?;
        // The pointer to the repository, and what it points to. Not `git worktree prune`: that
        // would also take the data of a seed at work whose agent damaged its pointer.
        let git_dir = git(path, &["rev-parse", "--absolute-git-dir"])?;
        std::fs::remove_file(path.join(".git"))
            .and_then(|()| std::fs::remove_dir_all(git_dir))
            .map_err(|error| {
                GitError::Invalid(format!("could not seal {}: {error}", path.display()))
            })?;
        Ok(snapshot)
    }

    /// The commit on `origin/<base_ref>` that says it undoes a merged change: `merge` is the commit
    /// it was merged as, `work` the one it was made as, and `pull_request` is `owner/repo#7`. A
    /// change undone by hand without saying so is not found, nor is one commit of a pull request that
    /// was merged by rebasing several.
    pub fn find_revert(
        &self,
        base_ref: &str,
        merge: &str,
        work: Option<&str>,
        pull_request: &str,
    ) -> Result<Option<Revert>, GitError> {
        let show = ["show", "-s", "--format=%s", merge];
        self.ensure_commit(merge)?;
        let title = git(&self.path, &show)?;
        let merged = Merged {
            commits: [Some(merge), work].into_iter().flatten().collect(),
            pull_request,
            title: &title,
        };
        // The default branch too: a change is often undone there after its base was merged into it.
        // Looked up again, because it may have been renamed since the clone was made.
        let _ = git(&self.path, &["remote", "set-head", "origin", "--auto"]);
        let mut tips = vec![format!("origin/{base_ref}"), "origin/HEAD".to_string()];
        tips.retain(|tip| git(&self.path, &["rev-parse", "--verify", "--quiet", tip]).is_ok());
        if tips.is_empty() {
            return Err(GitError::Invalid(format!(
                "neither {base_ref} nor a default branch exists on origin"
            )));
        }
        // Only candidates are read in full, so a long history stays cheap.
        let not_before = format!("^{merge}");
        let mut args = vec![
            "log",
            "--reverse",
            "--extended-regexp",
            "--grep=^(Revert|This reverts commit|Reverts) ",
            "--format=%H%x1f%ct%x1f%B%x1e",
            &not_before,
        ];
        args.extend(tips.iter().map(String::as_str));
        let log = git(&self.path, &args)?;
        for entry in log.split('\u{1e}') {
            let mut parts = entry.trim_start().splitn(3, '\u{1f}');
            let (Some(hash), Some(at), Some(message)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if merged.undone_by(message) {
                return Ok(Some(Revert {
                    commit: hash.to_string(),
                    at: at.parse().unwrap_or_default(),
                }));
            }
        }
        Ok(None)
    }

    /// Creates `root/work/<branch>` on a new `branch` starting at `origin/<base_ref>`.
    /// Refuses to reuse an existing branch or directory: a leftover from an earlier run is
    /// something a person should look at, not something to overwrite silently.
    #[allow(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "git ref names are case sensitive"
    )]
    pub fn create_worktree(
        &self,
        root: &Path,
        branch: &str,
        base_ref: &str,
    ) -> Result<Worktree, GitError> {
        // A strict charset, so the folder name made from it is plain too (see `folder_name`).
        let plain = branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'));
        if branch.is_empty()
            || !plain
            || branch.starts_with(['-', '.', '/'])
            || branch.ends_with(['/', '.'])
            || branch.contains("..")
            || branch.contains("//")
            || branch.ends_with(".lock")
        {
            return Err(GitError::Invalid(format!(
                "unusable branch name {branch:?}"
            )));
        }
        let _guard = lock(self.path.parent().unwrap_or(&self.path))?;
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
        let on_origin = git(
            &self.path,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .is_ok();
        if on_origin {
            return Err(GitError::Invalid(format!(
                "branch {branch} already exists on origin: an earlier run published it. Open its pull request, or delete it (git push origin --delete) or pick a new seed id"
            )));
        }
        if exists {
            return Err(GitError::Invalid(format!(
                "branch {branch} already exists in {}: delete it (git branch -D) or pick a new seed id",
                self.path.display()
            )));
        }
        // Namespaced by repository, so no two repositories or branches can share a directory.
        let repo_name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = root.join("work").join(repo_name).join(folder_name(branch));
        if path.exists() {
            return Err(GitError::Invalid(format!(
                "{} already exists: remove that worktree (git worktree remove) and delete its branch (git branch -D), or pick a new seed id",
                path.display()
            )));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(GitError::Spawn)?;
        }
        let target = path.to_string_lossy().into_owned();
        let start = format!("origin/{base_ref}");
        git(
            &self.path,
            &["worktree", "add", "-b", branch, &target, &start],
        )?;
        let start = git(&path, &["rev-parse", "HEAD"])?;
        let git_dir = PathBuf::from(git(&path, &["rev-parse", "--absolute-git-dir"])?);
        Ok(Worktree {
            path,
            start,
            git_dir,
            branch: branch.to_string(),
            clone: self.path.clone(),
        })
    }
}

/// A throwaway copy of a worktree's starting point: the same commit, on a branch of the same
/// name, in a clone of its own. Whatever happens in it (files, ignored output, tags, stashes)
/// cannot reach the worktree or the shared clone. Deleted when dropped.
#[derive(Debug)]
pub struct Trial {
    pub tree: Worktree,
}

impl Drop for Trial {
    fn drop(&mut self) {
        let _ = delete_tree(&self.tree.path);
    }
}

/// Deletes a directory even if a tool made folders in it read-only, as Go's module cache does.
fn delete_tree(path: &Path) -> std::io::Result<()> {
    if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut folders = vec![path.to_path_buf()];
        while let Some(folder) = folders.pop() {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
            for entry in std::fs::read_dir(&folder)? {
                let entry = entry?;
                // Not following links, so nothing outside the directory is touched.
                if entry.file_type()?.is_dir() {
                    folders.push(entry.path());
                }
            }
        }
    }
    std::fs::remove_dir_all(path)
}

impl Worktree {
    /// See [`Trial`]. `root` is the work root the worktree was created under.
    pub fn trial(&self, root: &Path) -> Result<Trial, GitError> {
        let _guard = lock(self.clone.parent().unwrap_or(&self.clone))?;
        let name = self
            .clone
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = root
            .join("trial")
            .join(name)
            .join(folder_name(&self.branch));
        // Left by a run that was killed. Nothing in a trial is worth keeping.
        if path.exists() {
            delete_tree(&path).map_err(|error| {
                GitError::Invalid(format!(
                    "could not delete {}, left by an earlier run ({error}): delete it by hand",
                    path.display()
                ))
            })?;
        }
        std::fs::create_dir_all(&path).map_err(GitError::Spawn)?;
        let trial = Trial {
            tree: Worktree {
                git_dir: path.join(".git"),
                clone: path.clone(),
                path,
                branch: self.branch.clone(),
                start: self.start.clone(),
            },
        };
        let path = &trial.tree.path;
        let source = self.clone.to_string_lossy().into_owned();
        let url = git(&self.clone, &["remote", "get-url", "origin"])?;
        git(
            path,
            &[
                "clone",
                "--no-hardlinks",
                "--no-checkout",
                "--no-tags",
                "--",
                &source,
                ".",
            ],
        )?;
        // `origin` must mean what it means in the worktree: a check may compare with origin/main.
        git(
            path,
            &[
                "fetch",
                "--prune",
                "--no-tags",
                &source,
                "+refs/remotes/origin/*:refs/remotes/origin/*",
            ],
        )?;
        git(path, &["remote", "set-url", "--", "origin", &url])?;
        git(path, &["checkout", "-B", &self.branch, &self.start])?;
        // A check may compare with `@{upstream}`, which the worktree has.
        let upstream = format!("{}@{{upstream}}", self.branch);
        if let Ok(upstream) = self.git(&["rev-parse", "--abbrev-ref", &upstream]) {
            git(path, &["branch", "--set-upstream-to", &upstream])?;
        }
        Ok(trial)
    }

    /// Runs git against this worktree with its git directory and work tree named explicitly.
    fn git(&self, args: &[&str]) -> Result<String, GitError> {
        let git_dir = format!("--git-dir={}", self.git_dir.display());
        let work_tree = format!("--work-tree={}", self.path.display());
        let mut all = vec![git_dir.as_str(), work_tree.as_str()];
        all.extend_from_slice(args);
        git(&self.path, &all)
    }

    /// The agent has write access to this directory, so before work is committed or published
    /// check it is still on its own branch and that branch still grew from where it started.
    pub fn verify_branch(&self) -> Result<(), GitError> {
        // `symbolic-ref` names the full ref, unlike `--abbrev-ref`, which can be ambiguous when a
        // tag or remote shares the short name. Fails on a detached HEAD.
        let on = self
            .git(&["symbolic-ref", "-q", "HEAD"])
            .unwrap_or_else(|_| "a detached HEAD".to_string());
        if on != format!("refs/heads/{}", self.branch) {
            return Err(GitError::Invalid(format!(
                "the worktree is on {on:?}, not {:?}: the agent changed branches, so its work was not published",
                self.branch
            )));
        }
        match self.git(&["merge-base", "--is-ancestor", &self.start, "HEAD"]) {
            Ok(_) => Ok(()),
            // Exit code 1 is git's answer "not an ancestor"; anything else is a real failure.
            Err(GitError::Failed { how, .. }) if how == "exited with code 1" => {
                Err(GitError::Invalid(format!(
                    "branch {} no longer contains its starting commit {}: the agent rewrote its history, so its work was not published",
                    self.branch, self.start
                )))
            }
            Err(other) => Err(other),
        }
    }

    pub fn has_changes(&self) -> Result<bool, GitError> {
        Ok(!self.git(&["status", "--porcelain"])?.is_empty())
    }

    /// Files changed since the worktree was created: committed, staged, unstaged and new.
    /// Measured against the commit the branch started from, not the moving `origin/<base>`,
    /// so upstream commits fetched later never show up as the agent's edits. Renames count as
    /// a deletion and an addition, so both paths are listed. Paths are read NUL-separated, so
    /// names with non-ASCII bytes, quotes or newlines come back as they are on disk. A name
    /// that is not valid UTF-8 is an error rather than a silently altered string.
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
                self.git(&args)?
                    .split('\0')
                    .filter(|f| !f.is_empty())
                    .map(str::to_string),
            );
        }
        if let Some(bad) = files.iter().find(|f| f.contains('\u{fffd}')) {
            return Err(GitError::Invalid(format!(
                "a changed file has a name that is not valid UTF-8 ({bad:?}): rename it"
            )));
        }
        files.sort();
        files.dedup();
        Ok(files)
    }

    /// Stages everything and commits it. Returns the branch's head, or `None` when the branch is
    /// still where it started, so "the agent did nothing" is visible rather than an empty commit.
    pub fn commit_all(&self, message: &str, author: &Author) -> Result<Option<String>, GitError> {
        self.verify_branch()?;
        if !self.has_changes()? {
            // The agent may have committed on its own: that work is still the seed's result.
            let head = self.head()?;
            return Ok((head != self.start).then_some(head));
        }
        self.git(&["add", "--all"])?;
        let name = format!("user.name={}", author.name);
        let email = format!("user.email={}", author.email);
        self.git(&[
            "-c",
            &name,
            "-c",
            &email,
            "commit",
            "--no-verify",
            "--no-gpg-sign",
            "-m",
            message,
        ])?;
        self.head().map(Some)
    }

    /// A fingerprint of the content of `paths`, to tell whether something rewrote them between
    /// two moments (for example a check that runs a formatter over the agent's files).
    pub fn fingerprint(&self, paths: &[String]) -> Result<String, GitError> {
        let (present, missing): (Vec<&String>, Vec<&String>) =
            paths.iter().partition(|p| self.path.join(p).is_file());
        let mut args = vec!["hash-object", "--"];
        args.extend(present.iter().map(|p| p.as_str()));
        let hashes = if present.is_empty() {
            String::new()
        } else {
            self.git(&args)?
        };
        Ok(format!("{present:?}\n{hashes}\n{missing:?}"))
    }

    /// Undoes everything outside `keep`: untracked files that are not git-ignored are deleted and
    /// tracked files that were modified go back to their starting content. Git-ignored output
    /// (`target/`, `node_modules/`) is left alone, since it may have been there before. Run after the checks, so
    /// what they leave behind can neither be committed nor leak into the next attempt.
    pub fn restore_outside(&self, keep: &[String]) -> Result<(), GitError> {
        let keep: std::collections::HashSet<&str> = keep.iter().map(String::as_str).collect();
        let untracked = self.git(&["ls-files", "-z", "--others", "--exclude-standard"])?;
        for name in untracked
            .split('\0')
            .filter(|n| !n.is_empty() && !keep.contains(n))
        {
            let path = self.path.join(name);
            // Not following links: a symlink is removed itself, never what it points at.
            let removed = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
                Ok(_) => std::fs::remove_file(&path),
                Err(_) => Ok(()),
            };
            removed.map_err(GitError::Spawn)?;
        }
        let modified = self.git(&[
            "diff",
            "-z",
            "--name-only",
            "--no-renames",
            &self.start,
            "--",
        ])?;
        let mut revert = Vec::new();
        for name in modified
            .split('\0')
            .filter(|n| !n.is_empty() && !keep.contains(n))
        {
            let in_start = !self
                .git(&[
                    "--literal-pathspecs",
                    "ls-tree",
                    "--name-only",
                    &self.start,
                    "--",
                    name,
                ])?
                .is_empty();
            if in_start {
                revert.push(name);
            } else {
                // Added (and staged) by someone after the start: unstage it and delete it.
                self.git(&[
                    "--literal-pathspecs",
                    "rm",
                    "--cached",
                    "-q",
                    "-f",
                    "--ignore-unmatch",
                    "--",
                    name,
                ])?;
                let _ = std::fs::remove_file(self.path.join(name));
            }
        }
        if !revert.is_empty() {
            let mut args = vec!["--literal-pathspecs", "checkout", self.start.as_str(), "--"];
            args.extend(revert);
            self.git(&args)?;
        }
        Ok(())
    }

    /// Commits exactly `paths` (what the checks saw and passed), and nothing else: files the
    /// checks themselves created (build output, caches) or anything the agent staged outside
    /// that set stay out of the commit. Paths are literal, never patterns.
    pub fn commit_paths(
        &self,
        message: &str,
        author: &Author,
        paths: &[String],
    ) -> Result<Option<String>, GitError> {
        self.verify_branch()?;
        // The published commit is always this one, with this message and author. Anything the
        // agent committed itself (despite being told not to) is folded into the working tree
        // first: the branch goes back to its start and the files stay as they are, so what is
        // committed is exactly the gated file list and no commit or file outside it survives.
        if self.head()? != self.start {
            self.git(&["reset", "-q", "--mixed", &self.start])?;
        }
        // A listed file that is gone and was never in the starting commit cannot be recorded
        // (a check may have consumed it); a listed file that is gone but was tracked is a
        // deletion and is recorded.
        let mut keep = Vec::new();
        for path in paths {
            let known = !self
                .git(&[
                    "--literal-pathspecs",
                    "ls-tree",
                    "--name-only",
                    "HEAD",
                    "--",
                    path,
                ])?
                .is_empty();
            if self.path.join(path).symlink_metadata().is_ok() || known {
                keep.push(path.clone());
            }
        }
        let paths = &keep[..];
        if paths.is_empty() {
            return Ok(None);
        }
        let mut add = vec!["--literal-pathspecs", "add", "--all", "--"];
        add.extend(paths.iter().map(String::as_str));
        self.git(&add)?;
        let mut staged = vec![
            "--literal-pathspecs",
            "diff",
            "--cached",
            "--name-only",
            "--",
        ];
        staged.extend(paths.iter().map(String::as_str));
        if self.git(&staged)?.is_empty() {
            return Ok(None);
        }
        let name = format!("user.name={}", author.name);
        let email = format!("user.email={}", author.email);
        let mut commit = vec![
            "--literal-pathspecs",
            "-c",
            &name,
            "-c",
            &email,
            "commit",
            "--no-verify",
            "--no-gpg-sign",
            "-m",
            message,
            "--",
        ];
        commit.extend(paths.iter().map(String::as_str));
        self.git(&commit)?;
        self.head().map(Some)
    }

    /// Removes the working directory and the local branch. What was pushed stays on `origin`.
    /// Leaving either behind would make the next run of the same seed id refuse to start.
    pub fn discard(&self) -> Result<(), GitError> {
        let _guard = lock(self.clone.parent().unwrap_or(&self.clone))?;
        let removed = self.remove_locked();
        let deleted = git(&self.clone, &["branch", "-D", "--", &self.branch]).map(|_| ());
        removed.and(deleted)
    }

    /// The committed work, sealed: see [`Snapshot`].
    pub fn snapshot(&self, root: &Path) -> Result<Snapshot, GitError> {
        let clone = SharedClone {
            path: self.clone.clone(),
        };
        let name = self.clone.file_name().unwrap_or_default();
        let path = root
            .join("verify")
            .join(name)
            // Its own, because a later run of the same seed may start while this one is read.
            .join(format!(
                "{}-{}-{}",
                folder_name(&self.branch),
                std::process::id(),
                SNAPSHOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
        clone.snapshot(&path, &self.start, &self.head()?, None)
    }

    pub fn head(&self) -> Result<String, GitError> {
        self.git(&["rev-parse", "HEAD"])
    }

    /// Pushes the seed's branch to `origin` (never a force push).
    pub fn push(&self) -> Result<(), GitError> {
        self.verify_branch()?;
        let refspec = format!("refs/heads/{0}:refs/heads/{0}", self.branch);
        self.git(&["push", "--set-upstream", "origin", "--", &refspec])
            .map(|_| ())
    }

    /// Removes the working directory. The branch stays in the shared clone.
    pub fn remove(&self) -> Result<(), GitError> {
        let _guard = lock(self.clone.parent().unwrap_or(&self.clone))?;
        self.remove_locked()
    }

    fn remove_locked(&self) -> Result<(), GitError> {
        let target = self.path.to_string_lossy().into_owned();
        // Twice `--force` also removes a locked worktree.
        let removed = git(
            &self.clone,
            &["worktree", "remove", "--force", "--force", &target],
        );
        if removed.is_ok() {
            return Ok(());
        }
        // Git could not do it (a file the OS will not delete, damaged metadata): delete the
        // directory ourselves and let git forget the worktree, so the branch can go too.
        let _ = std::fs::remove_dir_all(&self.path);
        git(&self.clone, &["worktree", "prune"])?;
        if self.path.exists() {
            removed.map(|_| ())
        } else {
            Ok(())
        }
    }

    /// The shared clone this worktree belongs to (where its branch lives).
    pub fn clone_path(&self) -> &Path {
        &self.clone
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
    fn a_rewritten_git_pointer_cannot_make_the_daemon_run_a_command() {
        let f = setup("pointer");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/p1", "main")
            .unwrap();
        let marker = f.root.join("ran");
        let evil = tree.path.join("evil");
        std::fs::create_dir_all(&evil).unwrap();
        std::fs::write(
            evil.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n\tfsmonitor = touch {}\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::write(evil.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(tree.path.join(".git"), "gitdir: ./evil\n").unwrap();
        let _ = tree.has_changes();
        let _ = tree.changed_files();
        let _ = tree.commit_all("x", &Author::default());
        assert!(!marker.exists());
    }

    #[test]
    fn work_is_not_published_from_another_branch_or_rewritten_history() {
        let f = setup("branchswitch");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/b1", "main")
            .unwrap();
        git(&tree.path, &["checkout", "-q", "--detach"]).unwrap();
        std::fs::write(tree.path.join("x.txt"), "x").unwrap();
        let error = tree.commit_all("x", &Author::default()).unwrap_err();
        assert!(error.to_string().contains("changed branches"), "{error}");
        assert!(tree.push().is_err());

        let tree2 = clone
            .create_worktree(&f.root, "heartwood/b2", "main")
            .unwrap();
        git(
            &tree2.path,
            &["checkout", "-q", "--orphan", "heartwood/b2x"],
        )
        .unwrap();
        assert!(tree2.push().is_err());
    }

    #[test]
    fn the_same_branch_name_in_two_repositories_does_not_collide() {
        let one = setup("repoa");
        let two = setup("repob");
        let root = one.root.clone();
        let a = ensure_clone(&root, &url(&one)).unwrap();
        let b = ensure_clone(&root, &url(&two)).unwrap();
        a.create_worktree(&root, "heartwood/s1", "main").unwrap();
        b.create_worktree(&root, "heartwood/s1", "main").unwrap();
    }

    #[test]
    fn credentials_in_a_url_are_not_copied_into_errors() {
        let f = setup("redact");
        let secret = "https://user:ghp_SECRET@127.0.0.1:1/o/r.git";
        let error = ensure_clone(&f.root, secret).unwrap_err().to_string();
        assert!(!error.contains("ghp_SECRET"), "{error}");
        assert!(error.contains("***@"), "{error}");
    }

    #[test]
    fn a_relative_or_rewritten_url_is_still_recognised_on_reuse() {
        let f = setup("reuse");
        let with_slash = format!("{}/", url(&f));
        let first = ensure_clone(&f.root, &with_slash).unwrap();
        let again = ensure_clone(&f.root, &with_slash).unwrap();
        assert_eq!(first.path, again.path);
    }

    #[test]
    fn a_revert_is_found_by_hash_number_or_title_and_nothing_else_is() {
        let merged = Merged {
            commits: vec!["abc12345", "def67890"],
            pull_request: "o/r#7",
            title: "fix: a (#7)",
        };
        for message in [
            "Undo\n\nThis reverts commit abc12345.",
            // The work itself, under a merge commit; and a shortened hash.
            "Undo\n\nThis reverts commit def67890.",
            "Undo\n\nThis reverts commit abc1234 (fix: a, 2026-12-20).",
            "Revert it\n\nReverts o/r#7",
            "Revert it\n\nReverts #7.",
            "Revert it\n\nReverts O/R#7",
            "Revert \"fix: a\" (#9)\n\nReverts o/renamed#7",
            "Revert \"fix: a\"\n\nReverts the change, see #9",
            "Revert \"fix: a (#7)\" (#9)",
            "Revert \"fix: a\" (#9)",
        ] {
            assert!(merged.undone_by(message), "{message}");
        }
        for message in [
            "Revert it\n\nReverts o/r#71",
            "Revert it\n\nReverts x/y#7",
            "Revert \"fix: b (#8)\"",
            "Revert \"Revert \"fix: a (#7)\"\"",
            "docs: This reverts commit abc12345 is what git writes",
            "Undo\n\nThis reverts commit abc1.",
            // Another change with the same title.
            "Revert \"fix: a\" (#9)\n\nReverts o/r#8",
            "Revert \"fix: a\"\n\nThis reverts commit 99999999.",
        ] {
            assert!(!merged.undone_by(message), "{message}");
        }

        let f = setup("revert");
        let work = f.root.join("seed");
        let commit = |args: &[&str]| {
            let author = ["-c", "user.name=t", "-c", "user.email=t@t"];
            git(&work, &[&author[..], args].concat()).unwrap();
            git(&work, &["push", "-q", f.origin.to_str().unwrap(), "main"]).unwrap();
            git(&work, &["rev-parse", "HEAD"]).unwrap()
        };
        std::fs::write(work.join("a.txt"), "two\n").unwrap();
        let merged = commit(&["commit", "-qam", "fix: a"]);
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        assert_eq!(
            clone.find_revert("main", &merged, None, "o/r#7").unwrap(),
            None
        );
        let undone = commit(&["revert", "--no-edit", &merged]);
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let found = clone
            .find_revert("main", &merged, None, "o/r#7")
            .unwrap()
            .unwrap();
        assert_eq!(found.commit, undone);
        assert!(found.at > 1_700_000_000);
        assert!(
            clone
                .find_revert("main", "--output=x", None, "o/r#7")
                .is_err()
        );
        // The base branch was deleted after the merge, and the default branch renamed.
        git(&f.origin, &["branch", "-m", "main", "trunk"]).unwrap();
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let gone = clone
            .find_revert("feature", &merged, None, "o/r#7")
            .unwrap();
        assert_eq!(gone.unwrap().commit, undone);
    }

    #[test]
    fn a_second_holder_of_the_lock_waits() {
        let f = setup("lock");
        let first = lock(&f.root).unwrap();
        // What another process sees: its own open file cannot be locked.
        let other = std::fs::File::open(f.root.join(".lock")).unwrap();
        assert!(other.try_lock().is_err());
        drop(first);
        other.try_lock().unwrap();
    }

    #[test]
    fn a_snapshot_holds_the_change_and_nothing_of_the_repository() {
        let f = setup("snapshot");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/sn", "main")
            .unwrap();
        std::fs::write(tree.path.join("a.txt"), "two\n").unwrap();
        std::fs::write(tree.path.join("new.txt"), "new\n").unwrap();
        // Must not hide the content of the change.
        std::fs::write(tree.path.join(".gitattributes"), "*.txt -diff\n").unwrap();
        std::fs::write(tree.path.join("nul.js"), "/*\0*/ hidden()\n").unwrap();
        let picture: Vec<u8> = (0..=255).cycle().take(4000).collect();
        std::fs::write(tree.path.join("odd [name].png"), picture).unwrap();
        let paths = tree.changed_files().unwrap();
        tree.commit_paths("x", &Author::default(), &paths).unwrap();
        // Another seed's agent deleted its pointer file. That must stay harmless.
        let other = clone
            .create_worktree(&f.root, "heartwood/other", "main")
            .unwrap();
        std::fs::remove_file(other.path.join(".git")).unwrap();
        // Not committed, so not part of the change.
        std::fs::write(tree.path.join("later.txt"), "x").unwrap();

        let snapshot = tree.snapshot(&f.root).unwrap();
        assert!(snapshot.diff.contains("+two") && snapshot.diff.contains("new.txt"));
        assert!(snapshot.diff.contains("hidden()"));
        assert!(
            snapshot
                .diff
                .contains(r#"should be text): "odd [name].png""#)
        );
        assert!(!snapshot.diff.contains('\u{fffd}'), "{}", snapshot.diff);
        other.head().unwrap();
        assert!(!snapshot.path.join(".git").exists());
        assert!(!snapshot.path.join("later.txt").exists());
        let path = snapshot.path.clone();
        assert_eq!(
            std::fs::read_to_string(path.join("a.txt")).unwrap(),
            "two\n"
        );
        // Two at once do not share a folder.
        let second = tree.snapshot(&f.root).unwrap();
        assert_ne!(second.path, path);
        drop(second);
        assert!(path.exists());
        // One left by a run that was killed, even while git was making it, does not block the next.
        let head = tree.head().unwrap();
        std::mem::forget(snapshot);
        std::fs::remove_dir_all(&path).unwrap();
        let target = path.to_str().unwrap();
        git(
            &clone.path,
            &["worktree", "add", "--detach", "--lock", target],
        )
        .unwrap();
        let old = path.with_file_name("old");
        std::fs::create_dir(&old).unwrap();
        let long_ago = std::time::SystemTime::now() - 2 * SNAPSHOT_LIFE;
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        drop(clone.snapshot(&path, &tree.start, &head, None).unwrap());
        assert!(!path.exists() && !old.exists());
        assert_eq!(
            git(&clone.path, &["worktree", "list"])
                .unwrap()
                .lines()
                .count(),
            3
        );

        // A change broken on purpose: a patch on top of a commit.
        let edits = f.root.join("break.patch");
        std::fs::write(
            &edits,
            "--- a/new.txt\n+++ b/new.txt\n@@ -1 +1 @@\n-new\n+broken\n",
        )
        .unwrap();
        let broken = clone
            .snapshot(&path, &tree.start, &head, Some(&edits))
            .unwrap();
        assert!(broken.diff.contains("+broken") && !broken.diff.contains("+new\n"));
    }

    #[test]
    fn a_trial_is_the_same_commit_and_nothing_done_in_it_escapes() {
        let f = setup("trial");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/tr", "main")
            .unwrap();
        // Another seed's fetch moves origin/main after this worktree was made.
        let other = f.root.join("seed");
        std::fs::write(other.join("a.txt"), "two\n").unwrap();
        let author = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git(&other, &[&author[..], &["commit", "-qam", "next"]].concat()).unwrap();
        git(&other, &["push", "-q", f.origin.to_str().unwrap(), "main"]).unwrap();
        ensure_clone(&f.root, &url(&f)).unwrap();
        let refs = || git(&clone.path, &["for-each-ref"]).unwrap();
        let before = refs();

        let trial = tree.trial(&f.root).unwrap();
        assert_eq!(trial.tree.head().unwrap(), tree.head().unwrap());
        trial.tree.verify_branch().unwrap();
        assert_eq!(
            git(&trial.tree.path, &["remote", "get-url", "origin"]).unwrap(),
            url(&f)
        );
        assert_eq!(
            git(&trial.tree.path, &["rev-parse", "origin/main"]).unwrap(),
            git(&clone.path, &["rev-parse", "origin/main"]).unwrap()
        );
        let upstream = ["rev-parse", "--abbrev-ref", "@{upstream}"];
        assert_eq!(git(&trial.tree.path, &upstream).unwrap(), "origin/main");
        assert_eq!(git(&tree.path, &upstream).unwrap(), "origin/main");
        let read_only = trial.tree.path.join("cache");
        std::fs::create_dir_all(read_only.join("inner")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        git(&trial.tree.path, &["tag", "v-trial"]).unwrap();
        git(&trial.tree.path, &["branch", "extra"]).unwrap();
        std::fs::write(trial.tree.path.join("junk.txt"), "x").unwrap();
        let path = trial.tree.path.clone();
        // Dropping it deletes it, and one left by a killed run does not block the next.
        std::mem::forget(trial);
        drop(tree.trial(&f.root).unwrap());
        assert!(!path.exists());
        assert_eq!(refs(), before);
        assert!(!tree.has_changes().unwrap());
    }

    #[test]
    fn folder_names_are_plain_and_never_shared_between_branches() {
        let branches = [
            "heartwood/a",
            "heartwood-a",
            "heartwood_a",
            "heartwood_-a",
            "heartwood__a",
            "heartwood/_a",
            "heartwood_/a",
            "heartwood/-a",
        ];
        let names: std::collections::HashSet<_> = branches.iter().map(|b| folder_name(b)).collect();
        assert_eq!(names.len(), branches.len(), "{names:?}");
        for name in &names {
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
                "{name}"
            );
        }
    }

    #[test]
    fn branch_names_that_could_share_a_directory_are_refused() {
        let f = setup("names2");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        for bad in ["a%2Fb", "-x", "a..b", "a//b", "x.lock", "has space", "a/"] {
            assert!(
                clone.create_worktree(&f.root, bad, "main").is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn commit_paths_commits_only_the_named_files_and_treats_them_literally() {
        let f = setup("paths");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/cp1", "main")
            .unwrap();
        std::fs::write(tree.path.join("wanted.txt"), "w").unwrap();
        std::fs::write(tree.path.join("artifact.log"), "junk").unwrap();
        std::fs::write(tree.path.join("*.txt"), "star").unwrap();
        git(&tree.path, &["add", "artifact.log"]).unwrap();
        let paths = vec!["wanted.txt".to_string(), "*.txt".to_string()];
        tree.commit_paths("feat: x", &Author::default(), &paths)
            .unwrap()
            .unwrap();
        let committed = git(&tree.path, &["show", "--name-only", "--format=", "HEAD"]).unwrap();
        let mut names: Vec<_> = committed.lines().collect();
        names.sort_unstable();
        assert_eq!(names, vec!["*.txt", "wanted.txt"]);
    }

    #[test]
    fn discard_frees_the_seed_id_for_another_run() {
        let f = setup("discard");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/di1", "main")
            .unwrap();
        tree.discard().unwrap();
        clone
            .create_worktree(&f.root, "heartwood/di1", "main")
            .unwrap();
    }

    #[test]
    fn a_branch_already_published_to_origin_is_refused_before_any_work() {
        let f = setup("onorigin");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/o1", "main")
            .unwrap();
        std::fs::write(tree.path.join("x.txt"), "x").unwrap();
        tree.commit_all("feat: x", &Author::default()).unwrap();
        tree.push().unwrap();
        tree.discard().unwrap();
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let error = clone
            .create_worktree(&f.root, "heartwood/o1", "main")
            .unwrap_err();
        assert!(
            error.to_string().contains("already exists on origin"),
            "{error}"
        );
    }

    #[test]
    fn work_the_agent_committed_itself_is_republished_as_our_own_commit() {
        let f = setup("selfcommit2");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/sc2", "main")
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
                "wip",
            ],
        )
        .unwrap();
        // The agent then deleted a file it had committed: it must not survive in history.
        std::fs::write(tree.path.join("secret.txt"), "s").unwrap();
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
                "wip2",
            ],
        )
        .unwrap();
        std::fs::remove_file(tree.path.join("secret.txt")).unwrap();
        let files = tree.changed_files().unwrap();
        assert_eq!(files, vec!["x.txt".to_string()]);
        tree.commit_paths("feat: ours", &Author::default(), &files)
            .unwrap()
            .unwrap();
        assert_eq!(
            git(&tree.path, &["log", "--format=%an|%s", "origin/main..HEAD"]).unwrap(),
            "Heartwood|feat: ours"
        );
        assert_eq!(
            git(&tree.path, &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap(),
            "a.txt\nx.txt"
        );
    }

    #[test]
    fn restore_outside_removes_what_checks_left_and_reverts_what_they_rewrote() {
        let f = setup("restore");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/rs1", "main")
            .unwrap();
        std::fs::write(tree.path.join("mine.txt"), "m").unwrap();
        let keep = vec!["mine.txt".to_string()];
        std::fs::write(tree.path.join("junk.bin"), "j").unwrap();
        std::fs::create_dir_all(tree.path.join("target/x")).unwrap();
        std::fs::write(tree.path.join("target/x/o"), "o").unwrap();
        std::fs::write(tree.path.join("a.txt"), "reformatted\n").unwrap();
        tree.restore_outside(&keep).unwrap();
        assert_eq!(tree.changed_files().unwrap(), keep);
        assert_eq!(
            std::fs::read_to_string(tree.path.join("a.txt")).unwrap(),
            "one\n"
        );
    }

    #[test]
    fn fingerprint_changes_when_a_listed_file_is_rewritten() {
        let f = setup("fp");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/fp1", "main")
            .unwrap();
        std::fs::write(tree.path.join("m.txt"), "1").unwrap();
        let paths = vec!["m.txt".to_string(), "gone.txt".to_string()];
        let before = tree.fingerprint(&paths).unwrap();
        assert_eq!(before, tree.fingerprint(&paths).unwrap());
        std::fs::write(tree.path.join("m.txt"), "2").unwrap();
        assert_ne!(before, tree.fingerprint(&paths).unwrap());
    }

    #[test]
    fn commit_paths_skips_a_listed_file_that_a_check_consumed() {
        let f = setup("consumed");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/cs1", "main")
            .unwrap();
        std::fs::write(tree.path.join("keep.txt"), "k").unwrap();
        let paths = vec!["keep.txt".to_string(), "consumed.txt".to_string()];
        assert!(
            tree.commit_paths("m", &Author::default(), &paths)
                .unwrap()
                .is_some()
        );
        let tree2 = clone
            .create_worktree(&f.root, "heartwood/cs2", "main")
            .unwrap();
        std::fs::remove_file(tree2.path.join("a.txt")).unwrap();
        tree2
            .commit_paths("m", &Author::default(), &["a.txt".to_string()])
            .unwrap();
        assert_eq!(
            git(&tree2.path, &["show", "--name-status", "--format=", "HEAD"]).unwrap(),
            "D\ta.txt"
        );
    }

    #[test]
    fn commit_paths_survives_a_file_the_agent_deleted_and_committed_itself() {
        let f = setup("selfrm");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/sr1", "main")
            .unwrap();
        git(&tree.path, &["rm", "-q", "a.txt"]).unwrap();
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
                "rm",
            ],
        )
        .unwrap();
        std::fs::write(tree.path.join("new.txt"), "n").unwrap();
        let paths = tree.changed_files().unwrap();
        assert_eq!(paths, vec!["a.txt".to_string(), "new.txt".to_string()]);
        assert!(
            tree.commit_paths("m", &Author::default(), &paths)
                .unwrap()
                .is_some()
        );
        let shown = git(&tree.path, &["show", "--name-status", "--format=", "HEAD"]).unwrap();
        assert_eq!(shown, "D\ta.txt\nA\tnew.txt");
    }

    #[test]
    fn restore_outside_handles_a_file_someone_staged_after_the_start() {
        let f = setup("staged");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/st1", "main")
            .unwrap();
        std::fs::write(tree.path.join("gen.lock"), "g").unwrap();
        git(&tree.path, &["add", "gen.lock"]).unwrap();
        tree.restore_outside(&[]).unwrap();
        assert!(!tree.path.join("gen.lock").exists());
        assert!(tree.changed_files().unwrap().is_empty());
    }

    #[test]
    fn discard_works_on_a_locked_worktree_and_frees_the_seed_id() {
        let f = setup("locked");
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        let tree = clone
            .create_worktree(&f.root, "heartwood/lk1", "main")
            .unwrap();
        git(
            &clone.path,
            &["worktree", "lock", tree.path.to_str().unwrap()],
        )
        .unwrap();
        tree.discard().unwrap();
        assert!(!tree.path.exists());
        clone
            .create_worktree(&f.root, "heartwood/lk1", "main")
            .unwrap();
    }

    #[test]
    fn a_tag_is_not_accepted_as_the_base() {
        let f = setup("tagbase");
        let seed = f.root.join("seed");
        git(&seed, &["tag", "v1.0"]).unwrap();
        git(
            &seed,
            &["push", "-q", "--tags", "--", f.origin.to_str().unwrap()],
        )
        .unwrap();
        let clone = ensure_clone(&f.root, &url(&f)).unwrap();
        assert!(
            clone
                .create_worktree(&f.root, "heartwood/tg1", "v1.0")
                .is_err()
        );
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
