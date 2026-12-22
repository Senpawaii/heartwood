use serde::{Deserialize, Serialize};
use thiserror::Error;

/// What a check must do on the untouched repository, before the agent starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Before {
    /// Something the work must not break, such as the test suite. If it already fails, the setup
    /// is broken and the agent could never pass it.
    #[default]
    Passes,
    /// Proof of the goal. If it already passes, it cannot show that the work was done.
    Fails,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub name: String,
    /// Program and arguments, run without a shell. The check passes when it exits 0.
    pub argv: Vec<String>,
    #[serde(default)]
    pub before: Before,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoRef {
    pub url: String,
    pub base_ref: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Autonomy {
    Draft,
    #[default]
    VerifiedPr,
    AutoMerge,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Across all attempts of the seed.
    pub max_cost_usd: Option<f64>,
    /// For each agent run: a seed with several attempts can use this many turns on each.
    pub max_turns: Option<u32>,
}

/// How hard the model works. Levels do not carry over between models: retest after a switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Which model does the work and how hard. Anything left out uses the
/// adapter's default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentChoice {
    pub model: Option<String>,
    pub effort: Option<Effort>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seed {
    pub id: String,
    pub goal: String,
    pub done_when: Vec<Check>,
    #[serde(default)]
    pub constraints: Vec<String>,
    pub repo: RepoRef,
    #[serde(default)]
    pub autonomy: Autonomy,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub agent: AgentChoice,
    /// Title of the pull request and commit. Repos that enforce Conventional Commits (such as
    /// grimoire-lab) need it written to their rule, so the seed author gives it.
    #[serde(default)]
    pub pr_title: Option<String>,
}

/// Every message names the fix, because an agent sees it at the moment it breaks the rule.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SeedError {
    #[error(
        "id {0:?} is not usable: use 1 to 64 letters, digits, '-' or '_', starting with a letter or digit (it becomes a branch and folder name)"
    )]
    BadId(String),
    #[error("goal is empty: state what should be true when the seed is done")]
    EmptyGoal,
    #[error(
        "done_when is empty: add at least one check that exits 0 when the goal is met (a duration is not a finish condition)"
    )]
    NoChecks,
    #[error("check {index} has no name: give each check a short name so a failure can be reported")]
    UnnamedCheck { index: usize },
    #[error(
        "check {name:?} has an empty argv: give the program and its arguments, for example [\"pnpm\", \"test\"]"
    )]
    EmptyArgv { name: String },
    #[error("repo.url is empty: give the repository to work on")]
    EmptyRepoUrl,
    #[error(
        "repo.url {0:?} is not usable: give a repository URL or path that does not start with '-'"
    )]
    BadRepoUrl(String),
    #[error(
        "repo.base_ref {0:?} is not usable: use a branch or tag name made of letters, digits, '/', '.', '_' or '-', not starting with '-' or '.', with no '..'"
    )]
    BadBaseRef(String),
    #[error(
        "pr_title {0:?} is not usable: give one line of at most 200 characters, for example \"docs: fix the README\""
    )]
    BadPrTitle(String),
    #[error(
        "agent.model {0:?} is not usable: give a model name or alias such as \"opus\", made of letters, digits and '.', '_', '-', ':', '/', '[', ']', starting with a letter or digit"
    )]
    BadModel(String),
    #[error("budget.max_cost_usd must be a positive number")]
    BadMaxCost,
    #[error("budget.max_turns must be at least 1")]
    BadMaxTurns,
}

/// An allowlist, because git treats forms such as `ext::` and `fd::` as commands to run, and
/// ssh reads a host starting with '-' as an option.
fn is_safe_repo_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_control() || c == ' ') || url.contains("::") {
        return false;
    }
    let host_ok = |rest: &str| rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[');
    // The authority ends at the first '/'; only it may hold user info, so an '@' in the path
    // cannot hide a host that starts with '-'.
    let authority_ok = |rest: &str| {
        let authority = rest.split('/').next().unwrap_or_default();
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        host_ok(authority) && host_ok(host)
    };
    if let Some(rest) = url.strip_prefix("https://") {
        authority_ok(rest)
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        authority_ok(rest)
    } else if let Some(rest) = url.strip_prefix("git@") {
        host_ok(rest) && rest.contains(':')
    } else {
        url.starts_with('/')
    }
}

/// A strict subset of git's ref-name rules.
#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "git ref names are case sensitive"
)]
fn is_safe_ref(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
        && !name.starts_with(['-', '.', '/'])
        && !name.ends_with(['/', '.'])
        && !name.contains("..")
        && !name.contains("//")
        && !name.ends_with(".lock")
}

/// The name becomes an argument of the agent CLI, so it must not be readable as an option.
fn is_safe_model(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/' | '[' | ']')
        })
}

impl Seed {
    /// Returns every problem at once so the author fixes them in one pass.
    pub fn validate(&self) -> Result<(), Vec<SeedError>> {
        let mut errors = Vec::new();

        let id_ok = (1..=64).contains(&self.id.len())
            && self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && self.id.starts_with(|c: char| c.is_ascii_alphanumeric());
        if !id_ok {
            errors.push(SeedError::BadId(self.id.clone()));
        }
        if let Some(title) = &self.pr_title
            && (title.trim().is_empty()
                || title.trim() != title
                || title.chars().any(char::is_control)
                || title.chars().count() > 200)
        {
            errors.push(SeedError::BadPrTitle(title.clone()));
        }
        if self.goal.trim().is_empty() {
            errors.push(SeedError::EmptyGoal);
        }
        if self.done_when.is_empty() {
            errors.push(SeedError::NoChecks);
        }
        for (index, check) in self.done_when.iter().enumerate() {
            if check.name.trim().is_empty() {
                errors.push(SeedError::UnnamedCheck { index });
            }
            if check
                .argv
                .first()
                .is_none_or(|program| program.trim().is_empty())
            {
                errors.push(SeedError::EmptyArgv {
                    name: check.name.clone(),
                });
            }
        }
        let url = self.repo.url.as_str();
        if url.trim().is_empty() {
            errors.push(SeedError::EmptyRepoUrl);
        } else if !is_safe_repo_url(url) {
            errors.push(SeedError::BadRepoUrl(self.repo.url.clone()));
        }
        if !is_safe_ref(&self.repo.base_ref) {
            errors.push(SeedError::BadBaseRef(self.repo.base_ref.clone()));
        }
        if self
            .budget
            .max_cost_usd
            .is_some_and(|c| !c.is_finite() || c <= 0.0)
        {
            errors.push(SeedError::BadMaxCost);
        }
        if let Some(model) = &self.agent.model
            && !is_safe_model(model)
        {
            errors.push(SeedError::BadModel(model.clone()));
        }
        if self.budget.max_turns == Some(0) {
            errors.push(SeedError::BadMaxTurns);
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> Seed {
        Seed {
            id: "fix-readme-judge".into(),
            goal: "README no longer lists the LLM judge as planned".into(),
            done_when: vec![Check {
                name: "lint".into(),
                argv: vec!["pnpm".into(), "lint".into()],
                before: Before::Passes,
            }],
            constraints: vec![],
            repo: RepoRef {
                url: "https://github.com/Senpawaii/grimoire-lab".into(),
                base_ref: "main".into(),
            },
            autonomy: Autonomy::default(),
            budget: Budget::default(),
            agent: AgentChoice::default(),
            pr_title: None,
        }
    }

    #[test]
    fn a_complete_seed_is_valid_and_starts_at_verified_pr() {
        let s = seed();
        assert_eq!(s.validate(), Ok(()));
        assert_eq!(s.autonomy, Autonomy::VerifiedPr);
    }

    #[test]
    fn no_checks_is_rejected_because_a_finish_condition_is_required() {
        let mut s = seed();
        s.done_when.clear();
        assert_eq!(s.validate(), Err(vec![SeedError::NoChecks]));
    }

    #[test]
    fn ids_that_could_escape_a_branch_or_folder_name_are_rejected() {
        for bad in ["", "-x", "a/b", "a b", "../x", &"a".repeat(65)] {
            let mut s = seed();
            s.id = bad.into();
            assert_eq!(
                s.validate(),
                Err(vec![SeedError::BadId(bad.into())]),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_model_name_that_could_be_an_option_or_is_malformed_is_rejected() {
        for model in ["", "--dangerously-skip-permissions", "opus latest", "a\nb"] {
            let mut s = seed();
            s.agent.model = Some(model.into());
            assert!(
                matches!(s.validate().unwrap_err()[..], [SeedError::BadModel(_)]),
                "{model:?}"
            );
        }
        for model in ["opus", "opus[1m]", "anthropic/some-model:high"] {
            let mut s = seed();
            s.agent.model = Some(model.into());
            assert!(s.validate().is_ok(), "{model:?}");
        }
    }

    #[test]
    fn effort_on_the_wire_is_the_same_word_the_cli_takes() {
        for effort in [
            Effort::Low,
            Effort::Medium,
            Effort::High,
            Effort::Xhigh,
            Effort::Max,
        ] {
            let json = format!("\"{}\"", effort.as_str());
            assert_eq!(serde_json::to_string(&effort).unwrap(), json);
        }
        assert!(serde_json::from_str::<Effort>("\"extreme\"").is_err());
    }

    #[test]
    fn a_multi_line_or_empty_pr_title_is_rejected() {
        for title in ["", "  ", "a\nb", "a\u{0}b", "a\tb", " lead", "trail "] {
            let mut s = seed();
            s.pr_title = Some(title.into());
            assert!(matches!(
                s.validate().unwrap_err()[..],
                [SeedError::BadPrTitle(_)]
            ));
        }
        let mut s = seed();
        s.pr_title = Some("docs: fix the README".into());
        assert!(s.validate().is_ok());
    }

    #[test]
    fn a_base_ref_starting_with_a_dash_is_rejected_to_stop_option_injection() {
        let mut s = seed();
        s.repo.base_ref = "--upload-pack=x".into();
        assert!(matches!(
            s.validate().unwrap_err()[..],
            [SeedError::BadBaseRef(_)]
        ));
    }

    #[test]
    fn an_at_sign_in_the_path_cannot_hide_a_host_starting_with_a_dash() {
        for url in [
            "ssh://-oProxyCommand=touch${IFS}/tmp/x/a@b",
            "https://-bad/path@host",
            "ssh://-oProxyCommand=x@github.com/o/r",
        ] {
            let mut s = seed();
            s.repo.url = url.into();
            assert!(
                matches!(s.validate().unwrap_err()[..], [SeedError::BadRepoUrl(_)]),
                "{url}"
            );
        }
        let mut s = seed();
        s.repo.url = "ssh://git@github.com/owner/repo@2.git".into();
        assert!(s.validate().is_ok());
    }

    #[test]
    fn a_repo_url_starting_with_a_dash_is_rejected_to_stop_option_injection() {
        let mut s = seed();
        s.repo.url = "--upload-pack=touch /tmp/x".into();
        assert!(matches!(
            s.validate().unwrap_err()[..],
            [SeedError::BadRepoUrl(_)]
        ));
    }

    #[test]
    fn all_problems_are_reported_together() {
        let mut s = seed();
        s.goal = "  ".into();
        s.done_when = vec![Check {
            name: String::new(),
            argv: vec![],
            before: Before::Passes,
        }];
        s.budget = Budget {
            max_cost_usd: Some(0.0),
            max_turns: Some(0),
        };
        let errors = s.validate().unwrap_err();
        assert_eq!(errors.len(), 5, "{errors:?}");
    }

    #[test]
    fn unknown_fields_are_refused_so_a_typo_cannot_silently_drop_a_check() {
        let json = r#"{"id":"a","goal":"g","done_when":[],"repo":{"url":"u","base_ref":"main"},"done_whn":[]}"#;
        assert!(serde_json::from_str::<Seed>(json).is_err());
    }

    #[test]
    fn autonomy_uses_kebab_case_on_the_wire() {
        assert_eq!(
            serde_json::to_string(&Autonomy::AutoMerge).unwrap_or_default(),
            "\"auto-merge\""
        );
    }
}
