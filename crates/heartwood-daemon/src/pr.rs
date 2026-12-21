//! Opening pull requests. A trait so the pipeline can be tested without a network, and so a
//! forge other than GitHub can be added without touching the pipeline.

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
}

pub trait PrOpener {
    /// Whether this opener can open PRs for the repository. Checked before any work is done,
    /// so an unsupported repository never costs an agent run.
    fn supports(&self, _repo_url: &str) -> bool {
        true
    }

    /// Opens the PR and returns its URL.
    fn open(&self, repo_url: &str, pr: &PullRequest) -> Result<String, PrError>;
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
        let mut command = Command::new("gh");
        command.args([
            "api",
            &format!("repos/{owner}/{repo}/pulls"),
            "--input",
            "-",
            "--jq",
            ".html_url",
        ]);
        let ran = heartwood_proc::run_bounded(
            command,
            payload.to_string().into_bytes(),
            Duration::from_secs(120),
        )
        .map_err(PrError::Spawn)?;
        let Some(status) = ran.status else {
            return Err(PrError::TimedOut);
        };
        let out = String::from_utf8_lossy(&ran.stdout).trim().to_string();
        if !status.success() {
            return Err(PrError::Failed {
                how: heartwood_proc::describe_exit(status),
                stderr: String::from_utf8_lossy(&ran.stderr).trim().to_string(),
            });
        }
        if out.starts_with("https://") {
            Ok(out)
        } else {
            Err(PrError::NoUrl(out))
        }
    }
}

/// Records requests and returns scripted URLs, for tests.
#[derive(Default)]
pub struct FakePrOpener {
    pub opened: Mutex<Vec<(String, PullRequest)>>,
    pub fail_with: Mutex<Option<String>>,
}

impl PrOpener for FakePrOpener {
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
