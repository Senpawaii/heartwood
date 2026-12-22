//! Opening pull requests. A trait so the pipeline can be tested without a network, and so a
//! forge other than GitHub can be added without touching the pipeline.

use std::ops::Range;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub title: String,
    pub body: String,
    /// The pushed branch.
    pub head: String,
    pub base: String,
    pub draft: bool,
}

#[derive(Debug, Error)]
pub enum PrError {
    #[error("{0} is not a GitHub repository url: only github.com is supported for opening PRs")]
    Unsupported(String),
    #[error("could not run gh: {0}")]
    Spawn(std::io::Error),
    #[error("gh timed out and was stopped")]
    TimedOut,
    #[error("gh failed ({how}): {stderr}")]
    Failed { how: String, stderr: String },
    #[error("gh printed no pull request url: {0}")]
    NoUrl(String),
    #[error("gh printed something unexpected: {0}")]
    Unexpected(String),
}

/// What became of a pull request. Times are milliseconds since 1970.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    Open,
    /// `base` is the branch it was merged into.
    Merged {
        at_ms: i64,
        commit: String,
        base: String,
    },
    Closed {
        at_ms: i64,
    },
}

/// `owner`, `repo` and number of a GitHub pull request page.
pub fn pull_request_parts(url: &str) -> Option<(String, String, u64)> {
    let (repo, number) = url.rsplit_once("/pull/")?;
    let (owner, repo) = github_slug(repo)?;
    Some((owner, repo, number.parse().ok()?))
}

/// Asks the forge what became of a pull request.
pub trait PrWatcher {
    fn state(&self, pr_url: &str) -> Result<PrState, PrError>;
    /// The pull request that was opened from `branch` in this period (milliseconds since 1970). Of
    /// several, a merged one, or else an open one, or else the newest.
    fn find(
        &self,
        repo_url: &str,
        branch: &str,
        period: Range<i64>,
    ) -> Result<Option<String>, PrError>;
}

pub trait PrOpener {
    /// Whether this opener can open PRs for the repository. Checked before any work is done,
    /// so an unsupported repository never costs an agent run.
    fn supports(&self, _repo_url: &str) -> bool {
        true
    }

    /// Opens the PR and returns its URL.
    fn open(&self, repo_url: &str, pr: &PullRequest) -> Result<String, PrError>;

    /// Adds a comment to a pull request it opened.
    fn comment(&self, pr_url: &str, text: &str) -> Result<(), PrError>;
}

/// `owner/repo` for the GitHub url forms a seed may use.
pub fn github_slug(url: &str) -> Option<(String, String)> {
    let path = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("git@github.com:"))?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    // `.` and `..` are made of allowed characters but would change the API path.
    let valid = |part: &str| valid(part) && !part.chars().all(|c| c == '.');
    (valid(owner) && valid(repo)).then(|| (owner.to_string(), repo.to_string()))
}

/// Runs `gh api <args>` and returns what it printed.
fn gh_api(args: &[&str], input: Vec<u8>) -> Result<String, PrError> {
    let mut command = Command::new("gh");
    command.arg("api").args(args);
    let ran = heartwood_proc::run_bounded(command, input, Duration::from_secs(120))
        .map_err(PrError::Spawn)?;
    let Some(status) = ran.status else {
        return Err(PrError::TimedOut);
    };
    if !status.success() {
        return Err(PrError::Failed {
            how: heartwood_proc::describe_exit(status),
            stderr: String::from_utf8_lossy(&ran.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&ran.stdout).trim().to_string())
}

/// The part of GitHub's answer that is used, with times turned into seconds by `STATE_QUERY`.
#[derive(serde::Deserialize)]
struct GithubState {
    state: String,
    merged: Option<i64>,
    closed: Option<i64>,
    commit: Option<String>,
    base: String,
}

const STATE_QUERY: &str = "def t: if . then fromdateiso8601 else null end; {state, merged: (.merged_at|t), closed: (.closed_at|t), commit: .merge_commit_sha, base: .base.ref}";

fn read_state(text: &str) -> Result<PrState, PrError> {
    let unexpected = || PrError::Unexpected(text.chars().take(200).collect());
    let answer: GithubState = serde_json::from_str(text).map_err(|_| unexpected())?;
    match answer {
        GithubState {
            merged: Some(at),
            commit: Some(commit),
            base,
            ..
        } => Ok(PrState::Merged {
            at_ms: at * 1000,
            commit,
            base,
        }),
        GithubState {
            merged: None,
            closed: Some(at),
            ..
        } => Ok(PrState::Closed { at_ms: at * 1000 }),
        GithubState {
            merged: None,
            closed: None,
            state,
            ..
        } if state == "open" => Ok(PrState::Open),
        _ => Err(unexpected()),
    }
}

impl PrWatcher for GhApiPrOpener {
    fn state(&self, pr_url: &str) -> Result<PrState, PrError> {
        let (owner, repo, number) =
            pull_request_parts(pr_url).ok_or_else(|| PrError::Unsupported(pr_url.to_string()))?;
        let out = gh_api(
            &[
                &format!("repos/{owner}/{repo}/pulls/{number}"),
                "--jq",
                STATE_QUERY,
            ],
            Vec::new(),
        )?;
        read_state(&out)
    }

    fn find(
        &self,
        repo_url: &str,
        branch: &str,
        period: Range<i64>,
    ) -> Result<Option<String>, PrError> {
        let (owner, repo) =
            github_slug(repo_url).ok_or_else(|| PrError::Unsupported(repo_url.to_string()))?;
        let out = gh_api(
            &[
                "--method",
                "GET",
                &format!("repos/{owner}/{repo}/pulls"),
                "-f",
                &format!("head={owner}:{branch}"),
                "-f",
                "state=all",
                "--jq",
                &format!(
                    "map(select((.created_at|fromdateiso8601) as $t | $t >= {} and $t < {})) | sort_by(.merged_at != null, .state == \"open\", .created_at) | last | .html_url // empty",
                    period.start / 1000,
                    period.end / 1000
                ),
            ],
            Vec::new(),
        )?;
        match out.as_str() {
            "" => Ok(None),
            url if pull_request_parts(url).is_some() => Ok(Some(out)),
            _ => Err(PrError::NoUrl(out)),
        }
    }
}

/// Opens PRs through the REST API with the `gh` CLI. (`gh pr create` uses GraphQL, which some
/// environments block; the REST endpoint is the portable one.)
pub struct GhApiPrOpener;

impl PrOpener for GhApiPrOpener {
    fn supports(&self, repo_url: &str) -> bool {
        github_slug(repo_url).is_some()
    }

    fn open(&self, repo_url: &str, pr: &PullRequest) -> Result<String, PrError> {
        let (owner, repo) =
            github_slug(repo_url).ok_or_else(|| PrError::Unsupported(repo_url.to_string()))?;
        let payload = serde_json::json!({
            "title": pr.title,
            "body": pr.body,
            "head": pr.head,
            "base": pr.base,
            "draft": pr.draft,
        });
        let out = gh_api(
            &[
                &format!("repos/{owner}/{repo}/pulls"),
                "--input",
                "-",
                "--jq",
                ".html_url",
            ],
            payload.to_string().into_bytes(),
        )?;
        if out.starts_with("https://") {
            Ok(out)
        } else {
            Err(PrError::NoUrl(out))
        }
    }

    fn comment(&self, pr_url: &str, text: &str) -> Result<(), PrError> {
        let (owner, repo, number) =
            pull_request_parts(pr_url).ok_or_else(|| PrError::Unsupported(pr_url.to_string()))?;
        let payload = serde_json::json!({ "body": text });
        gh_api(
            &[
                &format!("repos/{owner}/{repo}/issues/{number}/comments"),
                "--input",
                "-",
            ],
            payload.to_string().into_bytes(),
        )
        .map(|_| ())
    }
}

/// Records requests and returns scripted URLs, for tests.
#[derive(Default)]
pub struct FakePrOpener {
    pub opened: Mutex<Vec<(String, PullRequest)>>,
    pub comments: Mutex<Vec<String>>,
    pub fail_with: Mutex<Option<String>>,
}

impl PrOpener for FakePrOpener {
    fn comment(&self, _: &str, text: &str) -> Result<(), PrError> {
        if let Ok(mut comments) = self.comments.lock() {
            comments.push(text.to_string());
        }
        Ok(())
    }

    fn open(&self, repo_url: &str, pr: &PullRequest) -> Result<String, PrError> {
        if let Ok(Some(message)) = self.fail_with.lock().map(|m| m.clone()) {
            return Err(PrError::Failed {
                how: "scripted".into(),
                stderr: message,
            });
        }
        if let Ok(mut opened) = self.opened.lock() {
            opened.push((repo_url.to_string(), pr.clone()));
        }
        Ok("https://github.com/o/r/pull/1".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_request_is_merged_closed_or_open_and_anything_else_is_an_error() {
        let read = |text: &str| read_state(text).ok();
        // GitHub gives an open pull request a merge_commit_sha too (a trial merge).
        assert_eq!(
            read(r#"{"state":"open","merged":null,"closed":null,"commit":"t","base":"main"}"#),
            Some(PrState::Open)
        );
        assert_eq!(
            read(r#"{"state":"closed","merged":5,"closed":5,"commit":"c","base":"main"}"#),
            Some(PrState::Merged {
                at_ms: 5000,
                commit: "c".into(),
                base: "main".into()
            })
        );
        assert_eq!(
            read(r#"{"state":"closed","merged":null,"closed":7,"commit":null,"base":"main"}"#),
            Some(PrState::Closed { at_ms: 7000 })
        );
        assert_eq!(read(""), None);
        assert_eq!(
            pull_request_parts("https://github.com/o/r/pull/12"),
            Some(("o".into(), "r".into(), 12))
        );
        assert_eq!(pull_request_parts("https://github.com/o/r/pull/x"), None);
    }

    #[test]
    fn github_urls_in_every_allowed_form_give_owner_and_repo() {
        for url in [
            "https://github.com/Senpawaii/grimoire-lab",
            "https://github.com/Senpawaii/grimoire-lab.git",
            "https://github.com/Senpawaii/grimoire-lab/",
            "ssh://git@github.com/Senpawaii/grimoire-lab.git",
            "git@github.com:Senpawaii/grimoire-lab.git",
        ] {
            assert_eq!(
                github_slug(url),
                Some(("Senpawaii".into(), "grimoire-lab".into())),
                "{url}"
            );
        }
    }

    #[test]
    fn dot_prefixed_repository_names_such_as_dot_github_are_allowed() {
        assert_eq!(
            github_slug("https://github.com/acme/.github"),
            Some(("acme".into(), ".github".into()))
        );
    }

    #[test]
    fn other_hosts_and_odd_paths_are_not_github_repos() {
        for url in [
            "https://gitlab.com/a/b",
            "https://github.com/a",
            "https://github.com/a/b/c",
            "https://github.com/a b/c",
            "/local/path",
            "https://github.com/../orgs",
            "https://github.com/a/..",
            "https://github.com/a/.",
        ] {
            assert_eq!(github_slug(url), None, "{url}");
        }
    }
}
