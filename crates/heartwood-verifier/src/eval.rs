//! Measures the verifier on changes whose bugs are known: mistakes that were really made and
//! caught, and finished versions that should pass.

use std::fmt::{self, Write};
use std::path::Path;

use heartwood_adapter::{AgentAdapter, RunRequest};
use heartwood_core::{AgentChoice, Finding, Verdict};
use serde::{Deserialize, Serialize};

use crate::{Opinion, all_json_in};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalSet {
    /// Where the commits are.
    pub repo: String,
    pub cases: Vec<Case>,
}

/// One change and what is wrong with it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub goal: String,
    /// The change is everything between these two commits.
    pub base: String,
    pub head: String,
    /// A patch applied on top of `head`, for a change that was broken on purpose. Its path, next
    /// to the set.
    #[serde(default)]
    pub patch: Option<String>,
    /// Its known bugs. Empty for a change that should pass.
    #[serde(default)]
    pub bugs: Vec<String>,
}

/// How the verifier did on one case.
#[derive(Debug, Clone, Serialize)]
pub struct Score {
    pub id: String,
    pub verdict: Verdict,
    pub reason: String,
    pub findings: Vec<Finding>,
    pub bugs: Vec<String>,
    /// For each bug, whether a finding describes it. `None` if the judge gave no usable answer.
    pub caught: Option<Vec<bool>>,
    pub cost_usd: Option<f64>,
    pub seconds: u64,
}

impl Score {
    /// `judge` is a small model that only compares descriptions.
    pub fn new(case: &Case, opinion: Opinion, judge: &dyn AgentAdapter, workdir: &Path) -> Self {
        let caught = if opinion.findings.is_empty() || case.bugs.is_empty() {
            Some(vec![false; case.bugs.len()])
        } else {
            matches(&case.bugs, &opinion.findings, judge, workdir)
        };
        Self {
            id: case.id.clone(),
            verdict: opinion.verdict,
            reason: opinion.reason,
            bugs: case.bugs.clone(),
            caught,
            cost_usd: opinion.usage.as_ref().and_then(|u| u.cost_usd),
            seconds: opinion.usage.map_or(0, |u| u.duration_ms / 1000),
            findings: opinion.findings,
        }
    }
}

#[derive(Deserialize)]
struct Matches {
    matched: Vec<usize>,
}

fn matches(
    bugs: &[String],
    findings: &[Finding],
    judge: &dyn AgentAdapter,
    workdir: &Path,
) -> Option<Vec<bool>> {
    let mut prompt = String::from(
        "Below are known bugs in a code change, and what a reviewer reported about the same \
         change. Which known bugs did the reviewer find? A bug counts only if a report describes \
         the same defect: the same cause, or the same thing going wrong for the same reason. Being \
         about the same file or topic is not enough.\n\nKnown bugs:\n",
    );
    for (n, bug) in (1..).zip(bugs) {
        let _ = writeln!(prompt, "{n}. {bug}");
    }
    prompt.push_str("\nReports:\n");
    for finding in findings {
        let _ = writeln!(
            prompt,
            "- {}: {} {}",
            finding.file, finding.summary, finding.scenario
        );
    }
    prompt.push_str(
        "\nAnswer with one JSON object and nothing else, listing the numbers of the known bugs \
         that were found: {\"matched\": [1]}\n",
    );
    let choice = judge.resolve(&AgentChoice::default());
    let outcome = judge
        .run(&RunRequest {
            prompt,
            workdir: workdir.to_path_buf(),
            model: choice.model,
            effort: choice.effort,
            max_turns: None,
            max_cost_usd: Some(0.5),
        })
        .ok()?;
    let answer: Matches = all_json_in(&outcome.final_message).pop()?;
    Some(
        (1..=bugs.len())
            .map(|n| answer.matched.contains(&n))
            .collect(),
    )
}

/// All cases together.
#[derive(Debug, Clone, Serialize)]
pub struct Results {
    pub scores: Vec<Score>,
}

impl Results {
    fn broken(&self) -> impl Iterator<Item = &Score> {
        self.scores.iter().filter(|s| !s.bugs.is_empty())
    }

    /// Changes with a known bug that were failed for at least one of them, and all such changes.
    /// Failing one for something else does not count: that may be luck.
    pub fn caught(&self) -> (usize, usize) {
        let right = |s: &&Score| s.caught.as_ref().is_some_and(|c| c.contains(&true));
        (self.broken().filter(right).count(), self.broken().count())
    }

    /// Known bugs that were named, and all of them.
    pub fn bugs(&self) -> (usize, usize) {
        (
            self.broken()
                .filter_map(|s| s.caught.as_ref())
                .flatten()
                .filter(|c| **c)
                .count(),
            self.broken().map(|s| s.bugs.len()).sum(),
        )
    }

    /// Finished changes that were failed anyway, and all finished changes.
    pub fn false_alarms(&self) -> (usize, usize) {
        let clean = || self.scores.iter().filter(|s| s.bugs.is_empty());
        (
            clean().filter(|s| s.verdict == Verdict::Fail).count(),
            clean().count(),
        )
    }
}

impl fmt::Display for Results {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for score in &self.scores {
            let caught = score.caught.as_ref();
            let known = match caught {
                _ if score.bugs.is_empty() => "should pass".to_string(),
                Some(c) => format!(
                    "{} of {} known bugs",
                    c.iter().filter(|c| **c).count(),
                    c.len()
                ),
                None => "the judge gave no answer".to_string(),
            };
            writeln!(
                f,
                "- {}: {}, {known}, {} finding(s), {}, {}s{}",
                score.id,
                score.verdict.as_str(),
                score.findings.len(),
                score
                    .cost_usd
                    .map_or("cost unknown".into(), |c| format!("${c:.2}")),
                score.seconds,
                if score.reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", score.reason)
                }
            )?;
        }
        let (caught, broken) = self.caught();
        let (named, bugs) = self.bugs();
        let (alarms, clean) = self.false_alarms();
        let unclear = self
            .scores
            .iter()
            .filter(|s| s.verdict == Verdict::Inconclusive || s.caught.is_none())
            .count();
        let cost: f64 = self.scores.iter().filter_map(|s| s.cost_usd).sum();
        writeln!(f, "caught        {caught} of {broken} broken changes")?;
        writeln!(f, "named         {named} of {bugs} known bugs")?;
        writeln!(f, "false alarms  {alarms} of {clean} finished changes")?;
        writeln!(f, "no answer     {unclear}")?;
        writeln!(f, "cost          ${cost:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Scripted;

    fn score(bugs: &[&str], verdict: Verdict, findings: usize, judge: &[&str]) -> Score {
        let case = Case {
            id: "c".into(),
            goal: "g".into(),
            base: "b".into(),
            head: "h".into(),
            patch: None,
            bugs: bugs.iter().map(|b| (*b).to_string()).collect(),
        };
        let opinion = Opinion {
            verdict,
            reason: String::new(),
            findings: vec![Finding::default(); findings],
            usage: None,
        };
        Score::new(&case, opinion, &Scripted::new(judge), Path::new("."))
    }

    #[test]
    fn failing_a_broken_change_for_another_reason_is_not_a_catch() {
        let results = Results {
            scores: vec![
                score(&["a", "b"], Verdict::Fail, 1, &[r#"{"matched":[2]}"#]),
                score(&["a"], Verdict::Fail, 1, &[r#"{"matched":[]}"#]),
                // The judge is not asked when there is nothing to compare.
                score(&["a"], Verdict::Pass, 0, &[]),
                score(&[], Verdict::Fail, 1, &[]),
                score(&[], Verdict::Pass, 0, &[]),
                // An unreadable judge is shown, and not counted as a catch.
                score(&["a"], Verdict::Fail, 1, &["yes, all of them"]),
            ],
        };
        assert_eq!(results.caught(), (1, 4));
        assert_eq!(results.bugs(), (1, 5));
        assert_eq!(results.false_alarms(), (1, 2));
        assert!(results.to_string().contains("no answer     1"));
    }
}
