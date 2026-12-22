use std::collections::HashMap;
use std::fmt;

use heartwood_core::Verdict;

use crate::{Event, Ring};

/// One run, worked out from its rings.
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts, not states"
)]
pub struct RunSummary {
    pub run: String,
    pub seed: String,
    pub repo: String,
    pub base: String,
    pub planted_ms: i64,
    /// `None` while the run is going, or for good if it was killed.
    pub outcome: Option<String>,
    /// The branch its work was committed on, if it got that far.
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub pr: Option<String>,
    pub attempts: u32,
    /// What the agent reported. See `cost_incomplete()`.
    pub cost_usd: f64,
    /// An attempt never said what it cost, so `cost_usd` is a lower bound.
    pub cost_unreported: bool,
    /// An agent was started and its end is not on record.
    pub agent_running: bool,
    /// The part of `cost_usd` that went to the second opinion.
    pub verify_cost_usd: f64,
    pub verdict: Option<Verdict>,
    /// Whether the first attempt passed the checks. `None` if no attempt got that far, or the agent
    /// declined.
    pub first_try: Option<bool>,
    pub merged_ms: Option<i64>,
    pub merge_commit: Option<String>,
    pub reverted: bool,
    pub closed: bool,
}

/// The two numbers to watch, and what they rest on.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub runs: Vec<RunSummary>,
}

impl Report {
    pub fn new(rings: &[Ring]) -> Self {
        let mut order: Vec<RunSummary> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::new();
        for ring in rings {
            let at = *index.entry(&ring.run).or_insert_with(|| {
                order.push(RunSummary {
                    run: ring.run.clone(),
                    planted_ms: ring.at_ms,
                    ..RunSummary::default()
                });
                order.len() - 1
            });
            order[at].apply(&ring.event);
        }
        Self { runs: order }
    }

    pub fn merged(&self) -> impl Iterator<Item = &RunSummary> {
        self.runs.iter().filter(|r| r.merged_ms.is_some())
    }

    /// Speed: the middle time from planting a seed to its merge.
    pub fn median_seed_to_merge_ms(&self) -> Option<i64> {
        let mut times: Vec<i64> = self
            .merged()
            .filter_map(|r| Some(r.merged_ms? - r.planted_ms))
            .collect();
        times.sort_unstable();
        let middle = times.len() / 2;
        match times.len() {
            0 => None,
            n if n % 2 == 1 => Some(times[middle]),
            _ => Some(i64::midpoint(times[middle - 1], times[middle])),
        }
    }

    /// Quality: reverted merges and all merges. Shown as counts, because a share of a handful of
    /// merges says little.
    pub fn reverted(&self) -> (usize, usize) {
        (
            self.merged().filter(|r| r.reverted).count(),
            self.merged().count(),
        )
    }

    /// What all runs cost, the failed ones too, and whether that is only a lower bound.
    pub fn cost_usd(&self) -> (f64, bool) {
        (
            self.runs.iter().map(|r| r.cost_usd).sum(),
            self.runs.iter().any(RunSummary::cost_incomplete),
        )
    }

    /// Runs whose first attempt passed the checks, and all runs with an answer to that.
    pub fn first_try(&self) -> (usize, usize) {
        let ran = || self.runs.iter().filter_map(|r| r.first_try);
        (ran().filter(|passed| *passed).count(), ran().count())
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (reverted, merged) = self.reverted();
        let (first, tried) = self.first_try();
        let (cost, incomplete) = self.cost_usd();
        let bound = if incomplete { "at least " } else { "" };
        writeln!(f, "runs       {} ({merged} merged)", self.runs.len())?;
        match self.median_seed_to_merge_ms() {
            Some(ms) => writeln!(f, "speed      {} from seed to merge (median)", duration(ms))?,
            None => writeln!(f, "speed      nothing merged yet")?,
        }
        writeln!(f, "quality    {reverted} of {merged} merges reverted")?;
        writeln!(f, "first try  {first} of {tried} passed the checks at once")?;
        write!(f, "cost       {bound}${cost:.2}")?;
        if merged > 0 {
            #[allow(clippy::cast_precision_loss, reason = "a count of runs")]
            let each = cost / merged as f64;
            write!(f, ", ${each:.2} per merge")?;
        }
        writeln!(f)?;
        let verdicts = |wanted| {
            self.runs
                .iter()
                .filter(|r| r.verdict == Some(wanted))
                .count()
        };
        let (pass, fail) = (verdicts(Verdict::Pass), verdicts(Verdict::Fail));
        let silent = verdicts(Verdict::Inconclusive);
        if pass + fail + silent > 0 {
            let verify: f64 = self.runs.iter().map(|r| r.verify_cost_usd).sum();
            writeln!(
                f,
                "verifier   {pass} passed, {fail} failed, {silent} without an answer, ${verify:.2} of the cost"
            )?;
        }
        for run in &self.runs {
            let bound = if run.cost_incomplete() { ">=" } else { "" };
            writeln!(
                f,
                "- {}: {}, {} attempt(s), {bound}${:.2}{}{}",
                run.run,
                run.state(),
                run.attempts,
                run.cost_usd,
                run.verdict
                    .map_or(String::new(), |v| format!(", verifier: {}", v.as_str())),
                run.pr
                    .as_deref()
                    .map_or(String::new(), |url| format!(", {url}"))
            )?;
        }
        Ok(())
    }
}

fn duration(ms: i64) -> String {
    let minutes = ms / 60_000;
    match (minutes / (60 * 24), minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

impl RunSummary {
    /// Whether `cost_usd` is only a lower bound.
    pub fn cost_incomplete(&self) -> bool {
        // Without an ending it is still working, or was killed with an agent running.
        self.cost_unreported || self.agent_running || (self.attempts > 0 && self.outcome.is_none())
    }

    /// Where the run stands now, in a word or two.
    pub fn state(&self) -> &str {
        if self.reverted {
            "reverted"
        } else if self.merged_ms.is_some() {
            "merged"
        } else if self.closed {
            "closed without merging"
        } else {
            let unfinished = if self.pr.is_some() {
                "pull request opened"
            } else {
                "no ending recorded"
            };
            self.outcome.as_deref().unwrap_or(unfinished)
        }
    }

    /// Brings the summary up to date with one more event.
    pub fn apply(&mut self, event: &Event) {
        match event {
            Event::Planted { seed } => {
                self.seed.clone_from(&seed.id);
                self.repo.clone_from(&seed.repo.url);
                self.base.clone_from(&seed.repo.base_ref);
            }
            Event::Tried { .. } => {}
            Event::Started { attempt, .. } => {
                self.attempts = *attempt;
                self.agent_running = true;
            }
            Event::Attempted {
                attempt,
                usage,
                ran,
                stopped,
                ..
            } => {
                self.agent_running = false;
                match usage.as_ref().and_then(|u| u.cost_usd) {
                    Some(cost) => self.cost_usd += cost,
                    None => self.cost_unreported = true,
                }
                if !ran {
                    self.attempts = attempt.saturating_sub(1);
                } else if stopped.is_some() {
                    self.first_try = Some(false);
                }
            }
            Event::Checked {
                attempt, checks, ..
            } => {
                let passed = !checks.is_empty() && checks.iter().all(|c| c.passed);
                self.first_try = Some(passed && *attempt == 1);
            }
            Event::Committed { branch, commit } => {
                self.branch = Some(branch.clone());
                self.commit = Some(commit.clone());
            }
            Event::Verified { verdict, usage, .. } => {
                self.verdict = Some(*verdict);
                match usage.as_ref().and_then(|u| u.cost_usd) {
                    Some(cost) => {
                        self.cost_usd += cost;
                        self.verify_cost_usd += cost;
                    }
                    None => self.cost_unreported = true,
                }
            }
            Event::Opened { pr } => {
                self.pr = Some(pr.clone());
                self.closed = false;
            }
            Event::Finished { outcome, .. } => {
                self.outcome = Some(outcome.clone());
                // An agent cut off right after declining did not fail its first try.
                if outcome == "declined" && self.attempts == 1 {
                    self.first_try = None;
                }
            }
            Event::Merged {
                at_ms,
                commit,
                base,
            } => {
                if let Some(base) = base {
                    self.base.clone_from(base);
                }
                self.merged_ms = Some(*at_ms);
                self.merge_commit = Some(commit.clone());
            }
            Event::Closed { .. } => self.closed = true,
            Event::Reopened => self.closed = false,
            Event::Reverted { .. } => self.reverted = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use heartwood_core::{AgentChoice, Before, Usage};

    use super::*;
    use crate::CheckRecord;

    fn attempted(attempt: u32, cost: Option<f64>) -> Event {
        Event::Attempted {
            attempt,
            usage: Some(Usage {
                cost_usd: cost,
                ..Usage::default()
            }),
            ran: true,
            stopped: None,
            notes: String::new(),
        }
    }

    fn started(attempt: u32) -> Event {
        Event::Started {
            attempt,
            adapter: "fake".into(),
            agent: AgentChoice::default(),
        }
    }

    fn checked(attempt: u32, passed: bool) -> Event {
        Event::Checked {
            attempt,
            checks: vec![CheckRecord {
                name: "tests".into(),
                before: Before::Passes,
                passed,
                outcome: String::new(),
                duration_ms: 1,
                output: String::new(),
            }],
            files: vec![],
        }
    }

    fn merged(at_ms: i64) -> Event {
        Event::Merged {
            at_ms,
            commit: "c".into(),
            base: None,
        }
    }

    fn rings(events: Vec<(&str, i64, Event)>) -> Vec<Ring> {
        (1..)
            .zip(events)
            .map(|(seq, (run, at_ms, event))| Ring {
                seq,
                run: run.into(),
                at_ms,
                event,
            })
            .collect()
    }

    #[test]
    fn the_two_numbers_come_from_merged_runs_only() {
        let report = Report::new(&rings(vec![
            ("a", 1000, attempted(1, Some(0.5))),
            ("b", 2000, attempted(1, Some(0.25))),
            ("c", 3000, attempted(1, Some(1.0))),
            ("a", 9000, merged(5000)),
            ("b", 9000, merged(4000)),
            (
                "b",
                9500,
                Event::Reverted {
                    at_ms: 9000,
                    commit: "r".into(),
                },
            ),
        ]));
        // 4000 and 2000; the time it happened counts, not when it was noticed.
        assert_eq!(report.median_seed_to_merge_ms(), Some(3000));
        assert_eq!(report.reverted(), (1, 2));
        // The run that was never merged still cost money.
        assert_eq!(report.cost_usd(), (1.75, false));
    }

    #[test]
    fn nothing_merged_gives_no_speed_rather_than_a_made_up_one() {
        let report = Report::new(&rings(vec![("a", 1, attempted(1, None))]));
        assert_eq!(report.median_seed_to_merge_ms(), None);
        assert_eq!(report.reverted(), (0, 0));
        assert_eq!(report.cost_usd(), (0.0, true));
    }

    #[test]
    fn only_a_pass_on_the_first_attempt_is_a_first_try() {
        let mut cut_off = attempted(1, None);
        if let Event::Attempted { stopped, .. } = &mut cut_off {
            *stopped = Some("max turns".into());
        }
        let report = Report::new(&rings(vec![
            ("first", 1, attempted(1, None)),
            ("first", 2, checked(1, true)),
            ("second", 3, attempted(1, None)),
            ("second", 4, checked(1, false)),
            ("second", 5, attempted(2, None)),
            ("second", 6, checked(2, true)),
            // Cut off before the checks, then passed: not a first try either.
            ("cut", 7, cut_off.clone()),
            ("cut", 8, attempted(2, None)),
            ("cut", 9, checked(2, true)),
            ("declined", 10, started(1)),
            ("declined", 11, cut_off),
            (
                "declined",
                12,
                Event::Finished {
                    outcome: "declined".into(),
                    detail: String::new(),
                },
            ),
        ]));
        assert_eq!(report.first_try(), (1, 3));
    }

    #[test]
    fn a_run_killed_while_the_agent_worked_has_an_unknown_cost() {
        let mut events = vec![
            ("a", 1, started(1)),
            ("a", 2, attempted(1, Some(0.5))),
            ("a", 3, started(2)),
        ];
        assert_eq!(Report::new(&rings(events.clone())).cost_usd(), (0.5, true));
        events.push(("a", 4, attempted(2, Some(0.5))));
        // Not over yet: the verifier may be at work.
        assert_eq!(Report::new(&rings(events.clone())).cost_usd(), (1.0, true));
        events.push((
            "a",
            5,
            Event::Finished {
                outcome: "checks failed".into(),
                detail: String::new(),
            },
        ));
        assert_eq!(Report::new(&rings(events)).cost_usd(), (1.0, false));
    }

    #[test]
    fn an_agent_that_could_not_be_started_is_not_an_attempt() {
        let mut never = attempted(1, Some(0.0));
        if let Event::Attempted { ran, stopped, .. } = &mut never {
            *ran = false;
            *stopped = Some("not installed".into());
        }
        let report = Report::new(&rings(vec![("a", 1, started(1)), ("a", 2, never)]));
        assert_eq!(report.first_try(), (0, 0));
        assert_eq!(report.cost_usd(), (0.0, false));
        assert_eq!(report.runs[0].attempts, 0);
    }

    #[test]
    fn the_second_opinion_is_part_of_the_cost_and_shown_apart() {
        let opinion = Event::Verified {
            adapter: "fake".into(),
            agent: AgentChoice::default(),
            verdict: Verdict::Fail,
            reason: String::new(),
            findings: vec![],
            usage: Some(Usage {
                cost_usd: Some(0.25),
                ..Usage::default()
            }),
        };
        let report = Report::new(&rings(vec![
            ("a", 1, attempted(1, Some(0.5))),
            ("a", 2, opinion),
        ]));
        assert_eq!(report.cost_usd(), (0.75, false));
        let text = report.to_string();
        assert!(
            text.contains("0 passed, 1 failed, 0 without an answer, $0.25"),
            "{text}"
        );
        assert!(text.contains("verifier: fail"), "{text}");
    }

    #[test]
    fn the_printed_report_leads_with_the_two_numbers() {
        let report = Report::new(&rings(vec![
            ("a", 0, attempted(1, Some(0.5))),
            ("a", 1, merged(90 * 60_000)),
            ("b", 2, attempted(1, None)),
        ]));
        let text = report.to_string();
        assert!(text.contains("1h 30m from seed to merge"), "{text}");
        assert!(text.contains("0 of 1 merges reverted"), "{text}");
        assert!(text.contains("at least $0.50, $0.50 per merge"), "{text}");
        assert!(text.contains("- b: no ending recorded"), "{text}");
        assert_eq!(duration(26 * 60 * 60_000), "1d 2h");
    }
}
