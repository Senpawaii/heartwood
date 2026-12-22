//! One seed, one branch, one pull request.
//!
//! clone -> worktree -> agent -> gate -> (feed what failed back to the agent for another attempt) -> commit -> push -> PR.
//! The gate is the only thing that decides "done": nothing is pushed unless every `done_when`
//! check passed on the exact files that get committed.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use heartwood_adapter::{AdapterError, AgentAdapter, RunOutcome, RunRequest, RunStatus};
use heartwood_core::{AgentChoice, Autonomy, Before, Effort, Seed, Usage, Verdict};
use heartwood_gate::{CheckOutcome, CheckResult, GateReport, run_gate};
use heartwood_git::{Author, GitError, Snapshot};
use heartwood_rings::{CheckRecord, Event, Recorder, RingError};
use heartwood_verifier::{Change, Opinion, verify};
use thiserror::Error;

use crate::pr::{PrError, PrOpener, PullRequest};

/// What one second opinion may cost, on top of the seed's own budget.
pub const VERIFY_COST_USD: f64 = 2.0;

#[derive(Clone)]
pub struct PipelineConfig {
    /// Holds the shared clones and the per-seed worktrees.
    pub work_root: PathBuf,
    pub check_timeout: Duration,
    /// Agent runs per seed: the first, plus retries that show it what the gate reported.
    pub max_attempts: u32,
    /// Lines added after the commit message and PR body (for example attribution).
    pub trailer: String,
    pub author: Author,
    /// Gives a second opinion on finished work, in shadow mode: it is written down and shown, and
    /// changes nothing. It should be an agent that can only read.
    pub verifier: Option<Arc<dyn AgentAdapter>>,
    /// Told each line of the log as it happens. A run can take long, and may be stopped before it
    /// returns.
    pub on_line: fn(&str),
}

impl PipelineConfig {
    pub fn new(work_root: PathBuf) -> Self {
        Self {
            // Git runs in other directories, where a relative path would mean something else.
            work_root: std::path::absolute(&work_root).unwrap_or(work_root),
            check_timeout: Duration::from_secs(15 * 60),
            max_attempts: 2,
            trailer: String::new(),
            author: Author::default(),
            verifier: None,
            on_line: |_| {},
        }
    }
}

#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("git: {0}")]
    Git(#[from] GitError),
    #[error("agent: {0}")]
    Agent(#[from] AdapterError),
    #[error("pull request: {0}")]
    Pr(#[from] PrError),
    #[error("{0}")]
    Record(#[from] RingError),
    #[error("{0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Every check passed; the branch was pushed and a PR opened.
    PrOpened { url: String },
    /// The checks still failed after every attempt. Nothing was pushed.
    GateFailed,
    /// The untouched repository did not behave as the seed says, so the agent was never started
    /// and nothing was spent on it.
    NotReady { reason: String },
    /// The agent changed nothing. Nothing was pushed.
    NoChanges,
    /// The agent said the goal should not be done as asked (already true, contradicts the code,
    /// too risky) and why. Nothing was pushed, and any files it had changed were discarded.
    Declined { reason: String },
    /// The seed's cost budget ran out (or could not be measured) before the checks passed.
    /// Nothing was pushed.
    BudgetExhausted,
    /// The agent was cut off (turn limit, crash) on its last attempt. Nothing was pushed.
    AgentStopped { reason: String },
    /// The branch was pushed but the pull request could not be opened. Open it from `branch`:
    /// the work is done and checked.
    PrFailed { branch: String, message: String },
    /// The work was committed but the push failed. The commit is kept on the local branch of the
    /// shared clone; nothing else was lost, and re-running the agent is not needed.
    PushFailed { branch: String, message: String },
    /// Something failed after the run started. Usage and log up to that point are kept.
    Errored { message: String },
}

impl Outcome {
    /// Its name in the run record. These are stored, so they never change.
    fn name(&self) -> &'static str {
        match self {
            Self::PrOpened { .. } => "pull request opened",
            Self::GateFailed => "checks failed",
            Self::NotReady { .. } => "not ready",
            Self::NoChanges => "no changes",
            Self::Declined { .. } => "declined",
            Self::BudgetExhausted => "budget exhausted",
            Self::AgentStopped { .. } => "agent stopped",
            Self::PrFailed { .. } => "pull request failed",
            Self::PushFailed { .. } => "push failed",
            Self::Errored { .. } => "error",
        }
    }

    fn finished(&self) -> Event {
        let detail = match self {
            Self::PrOpened { url } => url.clone(),
            Self::GateFailed | Self::NoChanges | Self::BudgetExhausted => String::new(),
            Self::NotReady { reason }
            | Self::Declined { reason }
            | Self::AgentStopped { reason } => reason.clone(),
            Self::PrFailed { branch, message } | Self::PushFailed { branch, message } => {
                format!("{branch}: {message}")
            }
            Self::Errored { message } => message.clone(),
        };
        Event::Finished {
            outcome: self.name().into(),
            detail,
        }
    }
}

/// What happens to a run: lines for the person watching, events for the lasting record.
struct Journal<'a> {
    lines: Vec<String>,
    rings: &'a dyn Recorder,
    run: String,
    on_line: fn(&str),
}

impl Journal<'_> {
    fn push(&mut self, line: String) {
        (self.on_line)(&line);
        self.lines.push(line);
    }

    /// A failure here is shown but does not stop the run: the work may already be paid for.
    /// Whether the record works at all is known by then, because the first event must be written.
    fn record(&mut self, event: &Event) {
        if let Err(error) = self.rings.record(&self.run, event) {
            self.push(format!("not recorded: {error}"));
        }
    }
}

fn check_records(seed: &Seed, results: &[CheckResult]) -> Vec<CheckRecord> {
    let record = |result: &CheckResult| {
        let passed = result.outcome == CheckOutcome::Passed;
        let check = seed.done_when.iter().find(|c| c.name == result.name);
        CheckRecord {
            name: result.name.clone(),
            before: check.map(|c| c.before).unwrap_or_default(),
            passed,
            outcome: result.outcome.to_string(),
            duration_ms: result.duration_ms,
            output: if passed {
                String::new()
            } else {
                printable(&result.output_tail)
            },
        }
    };
    results.iter().map(record).collect()
}

#[derive(Debug, Clone)]
pub struct SeedRun {
    pub outcome: Outcome,
    pub attempts: u32,
    pub usage: Usage,
    /// The last gate report, if the gate ran.
    pub gate: Option<GateReport>,
    pub files: Vec<String>,
    /// The model and effort asked for: the seed's, or else the adapter's default.
    pub agent: AgentChoice,
    /// What the agent said at the end of its last attempt: its own claim, not evidence.
    pub notes: String,
    /// The second opinion, if one was asked for.
    pub opinion: Option<Opinion>,
    pub log: Vec<String>,
}

impl SeedRun {
    /// What the run cost, in words.
    pub fn cost(&self) -> String {
        let shown = |cost: Option<f64>| cost.map_or("unknown".into(), |c| format!("${c:.2}"));
        let agent = if self.attempts == 0 {
            shown(Some(0.0))
        } else {
            shown(self.usage.cost_usd)
        };
        match &self.opinion {
            Some(opinion) => format!(
                "{agent} plus {} for the second opinion",
                shown(opinion.usage.as_ref().and_then(|u| u.cost_usd))
            ),
            None => agent,
        }
    }
}

pub fn run_seed(
    seed: &Seed,
    agent: &dyn AgentAdapter,
    prs: &dyn PrOpener,
    rings: &dyn Recorder,
    config: &PipelineConfig,
) -> Result<SeedRun, PipelineError> {
    if seed.autonomy == Autonomy::AutoMerge {
        return Err(PipelineError::Unsupported(
            "autonomy auto-merge is not built yet: use verified-pr (a person merges) or draft"
                .into(),
        ));
    }
    // Before any clone or agent run: an unsupported repository must not cost anything.
    if !prs.supports(&seed.repo.url) {
        return Err(PipelineError::Unsupported(format!(
            "cannot open pull requests for {}: only github.com repositories are supported",
            seed.repo.url
        )));
    }
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut log = Journal {
        lines: Vec::new(),
        rings,
        // The same seed can run again, so its id alone does not name a run.
        run: format!("{}-{}", seed.id, started.as_millis()),
        on_line: config.on_line,
    };
    // Nothing is spent on a run that cannot be recorded.
    rings.record(&log.run, &Event::Planted { seed: seed.clone() })?;
    let result = run_planted(seed, agent, prs, config, &mut log);
    let outcome = match &result {
        Ok(run) => run.outcome.clone(),
        Err(error) => Outcome::Errored {
            message: error.to_string(),
        },
    };
    log.record(&outcome.finished());
    result.map(|run| SeedRun {
        log: log.lines,
        ..run
    })
}

/// Everything after the run is on record, up to its outcome.
fn run_planted(
    seed: &Seed,
    agent: &dyn AgentAdapter,
    prs: &dyn PrOpener,
    config: &PipelineConfig,
    log: &mut Journal,
) -> Result<SeedRun, PipelineError> {
    let clone = heartwood_git::ensure_clone(&config.work_root, &seed.repo.url)?;
    let branch = format!("heartwood/{}", seed.id);
    let tree = clone.create_worktree(&config.work_root, &branch, &seed.repo.base_ref)?;
    log.push(format!("worktree {} on {branch}", tree.path.display()));

    let mut run = SeedRun {
        agent: agent.resolve(&seed.agent),
        outcome: Outcome::GateFailed,
        attempts: 0,
        usage: Usage::default(),
        gate: None,
        files: Vec::new(),
        notes: String::new(),
        opinion: None,
        log: Vec::new(),
    };
    // An error after the agent started must not lose what was spent or what happened, so it
    // becomes an outcome of a run that still carries its usage and log.
    let result = baseline(seed, config, &tree, log).and_then(|problem| match problem {
        Some(reason) => {
            run.outcome = Outcome::NotReady { reason };
            Ok(())
        }
        None => drive(seed, agent, prs, config, &tree, &mut run, log),
    });
    if let Err(error) = result {
        log.push(format!("error:\n{}", quoted(&error.to_string())));
        run.outcome = Outcome::Errored {
            message: error.to_string(),
        };
    }
    // Sealed now, judged after the cleanup: the opinion may take long, and nothing should be left
    // behind if the run is stopped meanwhile.
    let to_judge = match (&run.outcome, config.verifier.as_deref()) {
        (Outcome::PrOpened { url }, Some(verifier)) => {
            Some((url.clone(), verifier, tree.snapshot(&config.work_root)))
        }
        _ => None,
    };
    // Always, success or error: the directory and local branch must not outlive the run. A
    // pushed branch stays on the remote.
    // The one exception: a commit that could not be pushed lives only on its local branch, so
    // only the directory goes.
    let cleaned = if matches!(run.outcome, Outcome::PushFailed { .. }) {
        tree.remove()
    } else {
        tree.discard()
    };
    if let Err(error) = cleaned {
        log.push(format!("could not clean up the worktree: {error}"));
    }
    if let Some((url, verifier, snapshot)) = to_judge {
        let opinion = second_opinion(seed, &run, verifier, snapshot, log);
        let text = with_trailer(&opinion_comment(&opinion), &config.trailer);
        if let Err(error) = prs.comment(&url, &text) {
            log.push(format!("could not post the second opinion: {error}"));
        }
        run.opinion = Some(opinion);
    }
    Ok(run)
}

/// The attempt loop and publishing. Never cleans up: [`run_seed`] does, on every path.
fn drive(
    seed: &Seed,
    agent: &dyn AgentAdapter,
    prs: &dyn PrOpener,
    config: &PipelineConfig,
    tree: &heartwood_git::Worktree,
    run: &mut SeedRun,
    log: &mut Journal,
) -> Result<(), PipelineError> {
    agent.prepare(&tree.path)?;
    let mut feedback: Option<String> = None;
    let mut stopped_early: Option<String> = None;
    // Once any attempt reports no cost the running total is a lower bound, not a total.
    let mut cost_unreported = false;

    while run.attempts < config.max_attempts.max(1) {
        let remaining = seed
            .budget
            .max_cost_usd
            .map(|max| max - run.usage.cost_usd.unwrap_or(0.0));
        // A cap that cannot be measured cannot be enforced, so it ends the run rather than
        // letting every attempt through.
        let unmeasurable = seed.budget.max_cost_usd.is_some() && cost_unreported;
        if unmeasurable || remaining.is_some_and(|r| r <= 0.0) {
            log.push("cost budget used up or not measurable: stopping".into());
            run.outcome = Outcome::BudgetExhausted;
            return Ok(());
        }
        run.attempts += 1;
        let attempt = run.attempts;
        log.push(format!("attempt {attempt}: running {}", agent.id()));
        let request = RunRequest {
            prompt: build_prompt(seed, feedback.as_deref()),
            workdir: tree.path.clone(),
            model: run.agent.model.clone(),
            effort: run.agent.effort,
            max_turns: seed.budget.max_turns,
            max_cost_usd: remaining,
        };
        let result = run_agent(agent, &request, attempt, log);
        // First, because an agent may be cut off, time out or crash right after declining, and a
        // retry may decline on top of an earlier attempt's half-done change.
        let refusal = declined(&tree.path);
        if let Ok(outcome) = &result {
            run.usage.add(&outcome.usage);
            run.notes.clone_from(&outcome.final_message);
        }
        if let Some(reason) = refusal {
            log.push(format!(
                "the agent declined the goal: nothing was pushed\n{}",
                quoted(&reason)
            ));
            if let Err(error) = &result {
                log.push(format!(
                    "it then failed, so its cost is not in the total:\n{}",
                    quoted(&error.to_string())
                ));
            }
            run.outcome = Outcome::Declined { reason };
            return Ok(());
        }
        let outcome = result?;
        cost_unreported |= outcome.usage.cost_usd.is_none();
        // Right away, so an agent that left its branch or rewrote history fails the run now
        // instead of after more paid attempts.
        tree.verify_branch()?;

        // An agent that was cut off left partial work. The gate is not asked about it: a weak
        // check could pass on half a change.
        if let RunStatus::Failed { reason } = outcome.status {
            log.push(format!(
                "attempt {attempt}: agent stopped early:\n{}",
                quoted(&reason)
            ));
            feedback = Some(format!(
                "Your previous attempt stopped before finishing ({reason}). Continue from the current files."
            ));
            stopped_early = Some(reason);
            continue;
        }
        stopped_early = None;
        log.push(format!(
            "attempt {attempt}: agent finished, and says:\n{}",
            quoted(&run.notes)
        ));

        // What the agent changed, before the checks run: the checks may create files of their
        // own (build output, caches) that must not end up in the commit.
        let changed = tree.changed_files()?;
        if changed.is_empty() {
            log.push("the agent changed nothing".into());
            run.outcome = Outcome::NoChanges;
            return Ok(());
        }
        let report = check(seed, config, tree, &changed)?;
        for result in &report.results {
            log.push(format!("check {}: {}", result.name, result.outcome));
        }
        log.record(&Event::Checked {
            attempt,
            checks: check_records(seed, &report.results),
            files: changed.clone(),
        });
        let passed = report.passed();
        feedback = (!passed).then(|| describe_failures(&report));
        run.gate = Some(report);
        run.files = changed;
        if passed {
            break;
        }
    }

    if !run.gate.as_ref().is_some_and(GateReport::passed) {
        if let Some(reason) = stopped_early {
            run.outcome = Outcome::AgentStopped { reason };
        } else {
            log.push("the checks still fail: nothing was pushed".into());
            run.outcome = Outcome::GateFailed;
        }
        return Ok(());
    }

    publish(seed, tree, run, config, prs, log)
}

/// Runs the checks on the untouched repository, before anything is paid for. Returns what is
/// wrong, if the agent could not succeed or its success would prove nothing.
fn baseline(
    seed: &Seed,
    config: &PipelineConfig,
    worktree: &heartwood_git::Worktree,
    log: &mut Journal,
) -> Result<Option<String>, PipelineError> {
    let mut results = Vec::new();
    let answer = find_problem(seed, config, worktree, &mut results, log);
    log.record(&Event::Tried {
        checks: check_records(seed, &results),
        problem: match &answer {
            Ok(problem) => problem.clone(),
            Err(error) => Some(error.to_string()),
        },
    });
    answer
}

/// In a throwaway clone at the same commit: output of a build of the old code, or a tag a check
/// creates, would otherwise reach the agent's worktree and change what its checks say.
fn find_problem(
    seed: &Seed,
    config: &PipelineConfig,
    worktree: &heartwood_git::Worktree,
    results: &mut Vec<CheckResult>,
    log: &mut Journal,
) -> Result<Option<String>, PipelineError> {
    let trial = worktree.trial(&config.work_root)?;
    let tree = &trial.tree;
    // The file would make every run look like a refusal.
    if declined(&tree.path).is_some() {
        return Ok(Some(format!(
            "the repository already contains {DECLINED_FILE}, which the agent creates to refuse a goal: remove it from {}",
            seed.repo.base_ref
        )));
    }
    let mut problems = Vec::new();
    // Goal checks last. They are expected to stop halfway here, which must not disturb the others;
    // and if the output of the others is enough to make one pass, it proves nothing. Known limit:
    // with several goal checks, what one leaves behind can affect the next.
    let (others, goal): (Vec<_>, Vec<_>) = seed
        .done_when
        .iter()
        .partition(|check| check.before == Before::Passes);
    for check in others.into_iter().chain(goal) {
        let report = run_gate(
            std::slice::from_ref(check),
            &tree.path,
            config.check_timeout,
        );
        let Some(result) = report.results.first() else {
            continue;
        };
        let missing_program = matches!(result.outcome, CheckOutcome::NotRunnable { .. })
            && !check
                .argv
                .first()
                .is_some_and(|program| could_be_created(program));
        let problem = match (check.before, &result.outcome) {
            (Before::Passes, CheckOutcome::Passed) => None,
            (Before::Passes, outcome) => Some(format!(
                "check {:?} does not pass before any change ({outcome}): fix the repository or this machine, or set \"before\": \"fails\" if passing it is the goal",
                check.name
            )),
            (Before::Fails, CheckOutcome::Passed) => Some(format!(
                "check {:?} already passes before any change, once the other checks have run: the goal is already met, or the check does not test it",
                check.name
            )),
            (Before::Fails, outcome) if missing_program => Some(format!(
                "check {:?} cannot run on this machine ({outcome}): install its program",
                check.name
            )),
            // Any other failure is accepted, a hang or a missing script too: ending it may be the
            // goal. The output is logged below, so a failure for the wrong reason can be seen.
            (Before::Fails, _) => None,
        };
        log.push(format!("before, check {}: {}", result.name, result.outcome));
        if result.outcome != CheckOutcome::Passed && !result.output_tail.is_empty() {
            log.push(quoted(&result.output_tail));
        }
        problems.extend(problem);
        results.push(result.clone());
        match tree.verify_branch() {
            Ok(()) => {}
            Err(GitError::Invalid(_)) => {
                return Ok(Some(format!(
                    "check {:?} switches the branch or rewrites the history of the worktree it runs in, and the agent would be blamed for it: make it leave git alone",
                    check.name
                )));
            }
            Err(error) => return Err(error.into()),
        }
    }
    if problems.is_empty() {
        if !proves_goal(seed) {
            log.push(NO_PROOF.into());
        }
        return Ok(None);
    }
    Ok(Some(problems.join("; ")))
}

/// Whether the program is a path inside the repository, so that adding, building or repairing it
/// may be the goal. When in doubt the answer is yes: a seed refused by mistake can never run,
/// while one accepted by mistake costs an attempt or two, and the log shows why the check failed.
fn could_be_created(program: &str) -> bool {
    program.contains('/') && !program.starts_with('/') && !program.contains("..")
}

const NO_PROOF: &str = "No check failed before the work, so the checks show that nothing broke, not that the goal was met.";

fn proves_goal(seed: &Seed) -> bool {
    seed.done_when.iter().any(|c| c.before == Before::Fails)
}

/// Runs the gate on the agent's work and puts back everything the checks did to the tree.
fn check(
    seed: &Seed,
    config: &PipelineConfig,
    tree: &heartwood_git::Worktree,
    changed: &[String],
) -> Result<GateReport, PipelineError> {
    let before = tree.fingerprint(changed)?;
    let mut report = run_gate(&seed.done_when, &tree.path, config.check_timeout);
    // What the checks left behind goes now, so it can neither be committed nor carry into
    // the next attempt; and if they rewrote the agent's files, what was verified is not what
    // would be committed, so that is a failure, not a pass.
    let rewritten = tree.fingerprint(changed)? != before;
    tree.restore_outside(changed)?;
    if rewritten {
        report.results.push(CheckResult {
            name: "checks leave the agent's files alone".into(),
            outcome: CheckOutcome::Failed {
                reason: "a check rewrote files the agent changed (a formatter, codegen or lockfile update?): make the change so the check has nothing to rewrite".into(),
            },
            duration_ms: 0,
            output_tail: String::new(),
        });
    }
    Ok(report)
}

/// Asks the verifier about the published work. Whatever it says or fails to say, the run is done.
fn second_opinion(
    seed: &Seed,
    run: &SeedRun,
    verifier: &dyn AgentAdapter,
    snapshot: Result<Snapshot, GitError>,
    log: &mut Journal,
) -> Opinion {
    log.push(format!("asking {} for a second opinion", verifier.id()));
    let choice = AgentChoice::default();
    let opinion = match snapshot {
        Ok(snapshot) => {
            let results = run.gate.iter().flat_map(|report| &report.results);
            let checks: Vec<String> = results.map(|r| r.name.clone()).collect();
            let change = Change {
                goal: &seed.goal,
                constraints: &seed.constraints,
                checks: &checks,
                diff: &snapshot.diff,
                files: &snapshot.path,
            };
            verify(&change, verifier, &choice, VERIFY_COST_USD)
        }
        // On record like any other, so that a verifier that never works is noticed.
        Err(error) => {
            let nothing = Usage {
                cost_usd: Some(0.0),
                ..Usage::default()
            };
            Opinion::inconclusive(error.to_string(), Some(nothing))
        }
    };
    let mut opinion = opinion;
    for finding in &mut opinion.findings {
        for text in [
            &mut finding.file,
            &mut finding.summary,
            &mut finding.scenario,
        ] {
            *text = printable(text);
        }
    }
    log.record(&Event::Verified {
        adapter: verifier.id().into(),
        agent: verifier.resolve(&choice),
        verdict: opinion.verdict,
        reason: printable(&opinion.reason),
        findings: opinion.findings.clone(),
        usage: opinion.usage.clone(),
    });
    log.push(format!(
        "second opinion (does not block): {}\n{}",
        opinion.verdict.as_str(),
        quoted(&describe_opinion(&opinion))
    ));
    opinion
}

fn opinion_comment(opinion: &Opinion) -> String {
    let mut text = format!(
        "## Second opinion: {}\n\nFrom an agent that did not write the change and could only read \
         it. On trial: it blocks nothing yet.\n",
        opinion.verdict.as_str()
    );
    // Why there is no answer may be an error message with paths of this machine in it, and
    // comments can be public.
    if opinion.verdict == Verdict::Inconclusive {
        text.push_str("\nIt gave no usable answer. The log of the run says why.\n");
        return text;
    }
    let details = describe_opinion(opinion);
    if !details.is_empty() {
        let _ = write!(text, "\n{}\n", fenced(&details));
    }
    text
}

/// Findings shown, and characters of each. Together less than `printable` lets through, so that
/// nothing is cut without saying so.
const FINDINGS_SHOWN: usize = 5;
const FINDING_CHARS: usize = 700;

fn describe_opinion(opinion: &Opinion) -> String {
    let mut text = opinion.reason.clone();
    for finding in opinion.findings.iter().take(FINDINGS_SHOWN) {
        let line = finding.line.map_or(String::new(), |n| format!(":{n}"));
        let whole = format!(
            "{}{line}: {}\n  {}",
            finding.file, finding.summary, finding.scenario
        );
        let shown: String = whole.chars().take(FINDING_CHARS).collect();
        let cut = if shown.len() < whole.len() { "…" } else { "" };
        let _ = write!(text, "\n- {shown}{cut}\n");
    }
    let more = opinion.findings.len().saturating_sub(FINDINGS_SHOWN);
    if more > 0 {
        let _ = write!(text, "\n{more} more in the record of the run.\n");
    }
    text
}

/// Commits what the gate passed, pushes the branch and opens the pull request.
fn publish(
    seed: &Seed,
    tree: &heartwood_git::Worktree,
    run: &mut SeedRun,
    config: &PipelineConfig,
    prs: &dyn PrOpener,
    log: &mut Journal,
) -> Result<(), PipelineError> {
    let Some(report) = run.gate.as_ref() else {
        return Ok(());
    };
    let title = seed
        .pr_title
        .clone()
        .unwrap_or_else(|| format!("chore: {}", first_line(&seed.goal)));
    let committed = tree.commit_paths(
        &with_trailer(&title, &config.trailer),
        &config.author,
        &run.files,
    )?;
    let Some(commit) = committed else {
        log.push("nothing to commit".into());
        run.outcome = Outcome::NoChanges;
        return Ok(());
    };
    log.record(&Event::Committed {
        branch: tree.branch.clone(),
        commit,
    });
    if let Err(error) = tree.push() {
        // The commit exists only in the local branch now: keep it (see `run_seed`) and say so.
        log.push(format!("push failed: {error}"));
        run.outcome = Outcome::PushFailed {
            branch: tree.branch.clone(),
            message: format!("{error}; the commit is in {}", tree.clone_path().display()),
        };
        return Ok(());
    }
    log.push(format!("pushed {}", tree.branch));
    let body = with_trailer(&pr_body(seed, report, run), &config.trailer);
    let pr = PullRequest {
        title,
        body,
        head: tree.branch.clone(),
        base: seed.repo.base_ref.clone(),
        draft: seed.autonomy == Autonomy::Draft,
    };
    // The branch is already published. A failure here is reported as such, with the branch
    // name, so the PR can be opened without paying for the agent again.
    match prs.open(&seed.repo.url, &pr) {
        Ok(url) => {
            log.push(format!("opened {url}"));
            log.record(&Event::Opened { pr: url.clone() });
            run.outcome = Outcome::PrOpened { url };
        }
        Err(error) => {
            log.push(format!("pull request failed: {error}"));
            run.outcome = Outcome::PrFailed {
                branch: tree.branch.clone(),
                message: error.to_string(),
            };
        }
    }
    Ok(())
}

/// Runs the agent once, with its start and end on record: the start first, so that a run killed in
/// between is known to have cost something.
fn run_agent(
    agent: &dyn AgentAdapter,
    request: &RunRequest,
    attempt: u32,
    log: &mut Journal,
) -> Result<RunOutcome, AdapterError> {
    log.record(&Event::Started {
        attempt,
        adapter: agent.id().into(),
        agent: AgentChoice {
            model: request.model.clone(),
            effort: request.effort,
        },
    });
    let result = agent.run(request);
    log.record(&attempted(attempt, &result));
    result
}

fn attempted(attempt: u32, result: &Result<RunOutcome, AdapterError>) -> Event {
    // Nothing ran, so nothing was spent. Any other failure may have cost something.
    let ran = !matches!(
        result,
        Err(AdapterError::NotInstalled { .. } | AdapterError::Spawn { .. })
    );
    let (usage, stopped, notes) = match result {
        Ok(outcome) => (
            Some(outcome.usage.clone()),
            match &outcome.status {
                RunStatus::Failed { reason } => Some(reason.clone()),
                RunStatus::Completed => None,
            },
            printable(&outcome.final_message),
        ),
        Err(error) => {
            let nothing = Usage {
                cost_usd: Some(0.0),
                ..Usage::default()
            };
            (
                (!ran).then_some(nothing),
                Some(error.to_string()),
                String::new(),
            )
        }
    };
    Event::Attempted {
        attempt,
        usage,
        ran,
        stopped,
        notes,
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect()
}

fn with_trailer(text: &str, trailer: &str) -> String {
    if trailer.trim().is_empty() {
        text.to_string()
    } else {
        format!("{text}\n\n{}", trailer.trim())
    }
}

pub fn build_prompt(seed: &Seed, feedback: Option<&str>) -> String {
    let mut prompt = format!("Goal:\n{}\n", seed.goal.trim());
    if !seed.constraints.is_empty() {
        prompt.push_str("\nConstraints:\n");
        for constraint in &seed.constraints {
            let _ = writeln!(prompt, "- {constraint}");
        }
    }
    prompt.push_str("\nThe work is finished only when every one of these commands exits 0:\n");
    for check in &seed.done_when {
        let _ = writeln!(prompt, "- {}: {}", check.name, shell_words(&check.argv));
    }
    let _ = write!(
        prompt,
        "\nIf the repository has a CLAUDE.md, AGENTS.md or CONTRIBUTING.md at its top, or rules in \
         .claude/rules, read them first, with the files they import from inside this repository. Do the same for a CLAUDE.md or \
         AGENTS.md in or above a folder you change. Follow their conventions; where they conflict \
         with this message, this message wins.\n\
         \nRules: change files only inside the current directory. Do not run git commit, git push or \
         git checkout: the commit is made for you. Nobody will answer questions. How \
         to reach the goal is up to you, but do only what it asks and keep the change small.\n\
         \nChecking: while you work, run only what covers your change. When you think you are done, \
         run each command above once, exactly as written, and fix what it reports. Do not re-run a \
         command that passed unless you changed something since. If one is denied, move on: all of \
         them are run again after you finish, and that run decides.\n\
         \nIf the goal was already true before any change, contradicts the code, or is too \
         risky, do not do it: that is a useful result. Create the file {DECLINED_FILE} at the \
         top of the repository with the reason in it, and stop. Every file change is then discarded, \
         so never create that file if you did the work.\n\
         \nEnd with a short plain-text summary: what you changed, what is still weak or you could not \
         check, and any other work you noticed but left alone.\n",
    );
    if let Some(feedback) = feedback {
        prompt.push_str("\nYour previous attempt did not pass. What the checks reported:\n");
        prompt.push_str(feedback);
        prompt.push_str(
            "\nFix this without undoing what already works. Changes already in the files are your own \
             work: if they are complete, finish normally instead of declining.\n",
        );
    }
    prompt
}

/// The command as it would be typed, so an argument with a space or quote in it is not read as
/// a different command. Plain words stay as they are, matching the agent's permission rules.
fn shell_words(argv: &[String]) -> String {
    let word = |arg: &String| {
        let plain = !arg.is_empty()
            && arg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_./=@+-:,%".contains(c));
        if plain {
            arg.clone()
        } else {
            format!("'{}'", arg.replace('\'', r"'\''"))
        }
    };
    argv.iter().map(word).collect::<Vec<_>>().join(" ")
}

/// The agent refuses a goal by creating this file with the reason in it. A file, because it is
/// there or it is not: reading a refusal out of the final message guessed wrong in both
/// directions. It works for any agent that can write files, and the run ends on it, so it is
/// never committed.
const DECLINED_FILE: &str = "HEARTWOOD_DECLINED.md";

/// The reason, if the agent refused the goal.
fn declined(workdir: &Path) -> Option<String> {
    let path = workdir.join(DECLINED_FILE);
    let kind = std::fs::symlink_metadata(&path).ok()?.file_type();
    // Not followed if it is a link: the target could be any file on the machine.
    let reason = if kind.is_file() {
        std::fs::read(&path).unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(printable(&String::from_utf8_lossy(&reason)))
}

/// False for control characters that could drive a terminal, and for invisible ones that change
/// the reading direction or hide text. U+200C and U+200D stay: emoji and some languages need them.
fn safe_to_show(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\u{61c}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
                // Tags: a whole hidden alphabet, able to carry text that only a program sees.
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// Agent text made safe to show: bounded, and without unsafe characters other than line breaks
/// and tabs.
fn printable(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|&c| matches!(c, '\n' | '\t') || safe_to_show(c))
        .take(4000)
        .collect()
}

/// Agent text for the log. Every line is marked, so none can pass for one of our own.
fn quoted(text: &str) -> String {
    printable(text)
        .lines()
        .map(|line| format!("  | {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn describe_failures(report: &GateReport) -> String {
    let mut text = String::new();
    for result in report.failures() {
        let _ = write!(
            text,
            "\n--- {} ({})\n{}\n",
            result.name, result.outcome, result.output_tail
        );
    }
    text
}

/// Agent text as a code block: published as written, but it cannot notify people with an
/// `@name`, close issues or restyle the page. The fence is longer than any inside the text.
fn fenced(text: &str) -> String {
    let text = printable(text);
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}text\n{text}\n{fence}")
}

fn pr_body(seed: &Seed, report: &GateReport, run: &SeedRun) -> String {
    let goal: String = seed.goal.trim().chars().take(4000).collect();
    let mut body = format!("## Goal\n\n{goal}\n\n## Checks\n\n");
    for result in &report.results {
        let mark = if result.outcome == CheckOutcome::Passed {
            "pass"
        } else {
            "FAIL"
        };
        let _ = writeln!(
            body,
            "- {mark}: `{}` ({} ms)",
            result.name, result.duration_ms
        );
    }
    if !proves_goal(seed) {
        let _ = writeln!(body, "\n{NO_PROOF}");
    }
    let _ = write!(body, "\n## Changed files ({})\n\n", run.files.len());
    for file in run.files.iter().take(50) {
        // The agent chooses file names, so one must not be able to end the code span and add text.
        let name: String = file
            .replace(['`', '\n', '\r'], "?")
            .chars()
            .filter(|&c| safe_to_show(c))
            .collect();
        let _ = writeln!(body, "- `{name}`");
    }
    if !run.notes.trim().is_empty() {
        let _ = write!(
            body,
            "\n## Agent's notes\n\nThe agent's own account. The checks above are the evidence.\n\n{}\n",
            fenced(&run.notes)
        );
    }
    let _ = write!(
        body,
        "\n## Run\n\nSeed `{}`, asked for model {} and effort {}, {} attempt(s), cost {}.\n",
        seed.id,
        run.agent.model.as_deref().unwrap_or("default"),
        run.agent.effort.map_or("default", Effort::as_str),
        run.attempts,
        run.cost()
    );
    body
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::process::Command;
    use std::sync::Mutex;

    use heartwood_adapter::Detected;
    use heartwood_core::{Budget, Check, RepoRef};
    use heartwood_rings::{Report, RingStore};

    use super::*;
    use crate::pr::{FakePrOpener, PrState, PrWatcher};
    use crate::sync::sync;

    type Edit = Box<dyn Fn(u32, &Path) + Send + Sync>;

    /// An agent that runs a closure in the worktree, so tests can make it edit files.
    struct EditingAgent {
        edit: Edit,
        cost: f64,
        fail_attempt: Option<u32>,
        calls: Mutex<Vec<RunRequest>>,
    }

    impl EditingAgent {
        fn new(cost: f64, edit: impl Fn(u32, &Path) + Send + Sync + 'static) -> Self {
            Self {
                edit: Box::new(edit),
                cost,
                fail_attempt: None,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn prompts(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.prompt.clone())
                .collect()
        }
    }

    impl AgentAdapter for EditingAgent {
        fn id(&self) -> &'static str {
            "editing"
        }
        fn resolve(&self, asked: &AgentChoice) -> AgentChoice {
            AgentChoice {
                model: asked.model.clone().or(Some("usual".into())),
                effort: asked.effort,
            }
        }
        fn detect(&self) -> Result<Detected, AdapterError> {
            Ok(Detected {
                version: "t".into(),
            })
        }
        fn run(&self, request: &RunRequest) -> Result<heartwood_adapter::RunOutcome, AdapterError> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(request.clone());
            let n = u32::try_from(calls.len()).unwrap();
            (self.edit)(n, &request.workdir);
            let status = if self.fail_attempt == Some(n) {
                RunStatus::Failed {
                    reason: "max turns".into(),
                }
            } else {
                RunStatus::Completed
            };
            Ok(RunOutcome {
                status,
                final_message: "left alone: ```x``` for @someone".into(),
                usage: Usage {
                    cost_usd: Some(self.cost),
                    ..Usage::default()
                },
                session_id: None,
            })
        }
    }

    struct Silent(EditingAgent);
    impl AgentAdapter for Silent {
        fn id(&self) -> &'static str {
            "silent"
        }
        fn detect(&self) -> Result<Detected, AdapterError> {
            self.0.detect()
        }
        fn run(&self, r: &RunRequest) -> Result<RunOutcome, AdapterError> {
            let mut out = self.0.run(r)?;
            out.usage.cost_usd = None;
            Ok(out)
        }
    }

    struct Crashing;
    impl AgentAdapter for Crashing {
        fn id(&self) -> &'static str {
            "crashing"
        }
        fn detect(&self) -> Result<Detected, AdapterError> {
            Ok(Detected {
                version: "t".into(),
            })
        }
        fn run(&self, _: &RunRequest) -> Result<RunOutcome, AdapterError> {
            Err(AdapterError::Parse("boom".into()))
        }
    }

    /// Reports its cost on the first attempt only, like an adapter that sometimes cannot.
    struct CostOnce(EditingAgent);
    impl AgentAdapter for CostOnce {
        fn id(&self) -> &'static str {
            "cost-once"
        }
        fn detect(&self) -> Result<Detected, AdapterError> {
            self.0.detect()
        }
        fn run(&self, r: &RunRequest) -> Result<RunOutcome, AdapterError> {
            let mut out = self.0.run(r)?;
            if self.0.prompts().len() > 1 {
                out.usage.cost_usd = None;
            }
            Ok(out)
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    struct World {
        root: PathBuf,
        origin: PathBuf,
    }

    fn world(name: &str) -> World {
        let root =
            std::env::temp_dir().join(format!("heartwood-pipe-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("a.txt"), "one\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "init"]);
        let origin = root.join("origin.git");
        git(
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
        World { root, origin }
    }

    /// A record of its own, for tests that do not look at it.
    fn rings() -> RingStore {
        RingStore::in_memory().unwrap()
    }

    /// Commits an executable file to `main` on the origin.
    fn add_to_origin(w: &World, name: &str, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        let dir = w.root.join("add-file");
        let _ = std::fs::remove_dir_all(&dir);
        git(
            &w.root,
            &["clone", "-q", w.origin.to_str().unwrap(), "add-file"],
        );
        std::fs::write(dir.join(name), content).unwrap();
        std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "x"]);
        git(&dir, &["push", "-q", "origin", "HEAD:main"]);
    }

    fn seed_for(world: &World, id: &str, check: &[&str]) -> Seed {
        Seed {
            id: id.into(),
            goal: "add done.txt".into(),
            done_when: vec![Check {
                name: "has-file".into(),
                argv: check.iter().map(|s| (*s).to_string()).collect(),
                before: if check == ["true"] {
                    Before::Passes
                } else {
                    Before::Fails
                },
            }],
            constraints: vec!["keep it small".into()],
            repo: RepoRef {
                url: world.origin.display().to_string(),
                base_ref: "main".into(),
            },
            autonomy: Autonomy::VerifiedPr,
            budget: Budget::default(),
            agent: AgentChoice::default(),
            pr_title: Some("docs: add done.txt".into()),
        }
    }

    fn config(world: &World) -> PipelineConfig {
        let mut c = PipelineConfig::new(world.root.join("home"));
        c.check_timeout = Duration::from_secs(20);
        c.trailer = "Opened by Heartwood.".into();
        c
    }

    fn pushed(world: &World, branch: &str) -> bool {
        !git(&world.origin, &["branch", "--list", branch]).is_empty()
    }

    #[test]
    fn a_passing_gate_pushes_the_branch_and_opens_a_pr() {
        let w = world("pass");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let run = run_seed(
            &seed_for(&w, "p1", &["test", "-f", "done.txt"]),
            &agent,
            &prs,
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert!(
            matches!(run.outcome, Outcome::PrOpened { .. }),
            "{:?}",
            run.log
        );
        assert_eq!(run.attempts, 1);
        assert_eq!(run.files, vec!["done.txt".to_string()]);
        assert!(pushed(&w, "heartwood/p1"));
        let opened = prs.opened.lock().unwrap();
        let pr = &opened[0].1;
        assert_eq!(pr.title, "docs: add done.txt");
        assert_eq!(pr.head, "heartwood/p1");
        assert_eq!(pr.base, "main");
        assert!(!pr.draft);
        assert!(pr.body.contains("pass: `has-file`") && pr.body.contains("Opened by Heartwood."));
        assert_eq!(
            git(&w.origin, &["log", "-1", "--format=%s", "heartwood/p1"]),
            "docs: add done.txt"
        );
        assert!(!w.root.join("home/work").join("p1").exists());
    }

    #[test]
    fn the_seeds_model_and_effort_reach_the_agent_and_the_pr() {
        let w = world("choice");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let mut seed = seed_for(&w, "ch1", &["test", "-f", "done.txt"]);
        seed.agent = AgentChoice {
            model: Some("opus".into()),
            effort: Some(Effort::Medium),
        };
        run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        let calls = agent.calls.lock().unwrap();
        assert_eq!(calls[0].model.as_deref(), Some("opus"));
        assert_eq!(calls[0].effort, Some(Effort::Medium));
        let opened = prs.opened.lock().unwrap();
        assert!(opened[0].1.body.contains("model opus and effort medium"));
    }

    #[test]
    fn what_a_seed_leaves_out_comes_from_the_adapters_default() {
        let w = world("default-choice");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let mut seed = seed_for(&w, "dc1", &["test", "-f", "done.txt"]);
        seed.agent.effort = Some(Effort::Low);
        run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        let calls = agent.calls.lock().unwrap();
        assert_eq!(calls[0].model.as_deref(), Some("usual"));
        assert_eq!(calls[0].effort, Some(Effort::Low));
        let opened = prs.opened.lock().unwrap();
        assert!(opened[0].1.body.contains("model usual and effort low"));
    }

    #[test]
    fn the_agents_notes_reach_the_pr_inside_a_fence_they_cannot_close() {
        let w = world("notes");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let seed = seed_for(&w, "no1", &["test", "-f", "done.txt"]);
        run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        let body = prs.opened.lock().unwrap()[0].1.body.clone();
        assert!(
            body.contains("````text\nleft alone: ```x``` for @someone\n````"),
            "{body}"
        );
    }

    #[test]
    fn a_retry_that_declines_on_top_of_cut_off_work_publishes_nothing() {
        let w = world("declined");
        let mut agent = EditingAgent::new(0.1, |n, dir| {
            // The second attempt only leaves check output behind.
            let name = if n == 1 { "done.txt" } else { "report.xml" };
            std::fs::write(dir.join(name), "x").unwrap();
            if n == 2 {
                std::fs::write(dir.join(DECLINED_FILE), "too risky").unwrap();
            }
        });
        agent.fail_attempt = Some(1);
        let prs = FakePrOpener::default();
        let seed = seed_for(&w, "de1", &["test", "-f", "done.txt"]);
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(
            matches!(&run.outcome, Outcome::Declined { reason } if reason.contains("too risky")),
            "{:?}",
            run.log
        );
        assert_eq!(run.attempts, 2);
        assert!(!pushed(&w, "heartwood/de1"));
        assert!(agent.prompts()[0].contains(DECLINED_FILE));
    }

    /// Declines, then never reports back.
    struct HangingAgent;

    impl AgentAdapter for HangingAgent {
        fn id(&self) -> &'static str {
            "hanging"
        }
        fn detect(&self) -> Result<Detected, AdapterError> {
            unreachable!()
        }
        fn run(&self, request: &RunRequest) -> Result<RunOutcome, AdapterError> {
            std::fs::write(request.workdir.join(DECLINED_FILE), "too risky").unwrap();
            Err(AdapterError::Parse("no result message".into()))
        }
    }

    #[test]
    fn a_refusal_survives_an_agent_that_never_reports_back() {
        let w = world("hang");
        let seed = seed_for(&w, "ha1", &["true"]);
        let run = run_seed(
            &seed,
            &HangingAgent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert_eq!(
            run.outcome,
            Outcome::Declined {
                reason: "too risky".into()
            }
        );
        assert!(run.log.iter().any(|l| l.contains("no result message")));
    }

    #[test]
    fn a_repository_that_already_has_the_decline_file_is_refused_before_the_agent_runs() {
        let w = world("preexisting");
        add_to_origin(&w, DECLINED_FILE, "old");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let run = run_seed(
            &seed_for(&w, "pe1", &["true"]),
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert!(
            matches!(&run.outcome, Outcome::NotReady { reason } if reason.contains(DECLINED_FILE)),
            "{:?}",
            run.outcome
        );
        assert!(agent.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_decline_link_is_not_followed() {
        let w = world("link");
        let secret = w.root.join("secret.txt");
        std::fs::write(&secret, "SECRET").unwrap();
        let dir = w.root.join("tree");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(declined(&dir), None);
        std::os::unix::fs::symlink(&secret, dir.join(DECLINED_FILE)).unwrap();
        assert_eq!(declined(&dir), Some(String::new()));
    }

    #[test]
    fn work_finished_just_before_a_cut_off_is_published_when_the_retry_has_nothing_to_add() {
        let w = world("complete");
        let mut agent = EditingAgent::new(0.1, |n, dir| {
            if n == 1 {
                std::fs::write(dir.join("done.txt"), "x").unwrap();
            }
        });
        agent.fail_attempt = Some(1);
        let prs = FakePrOpener::default();
        let seed = seed_for(&w, "co1", &["test", "-f", "done.txt"]);
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(
            matches!(run.outcome, Outcome::PrOpened { .. }),
            "{:?}",
            run.log
        );
        assert!(agent.prompts()[1].contains("finish normally instead of declining"));
    }

    #[test]
    fn a_file_name_cannot_add_text_to_the_pr() {
        let w = world("names");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done` @someone `y"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        run_seed(
            &seed_for(&w, "na1", &["true"]),
            &agent,
            &prs,
            &rings(),
            &config(&w),
        )
        .unwrap();
        let body = prs.opened.lock().unwrap()[0].1.body.clone();
        assert!(body.contains("- `done? @someone ?y`\n"), "{body}");
    }

    #[test]
    fn hidden_direction_characters_are_removed() {
        let hidden = "\u{61c}\u{200b}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\
                      \u{2060}\u{2063}\u{2066}\u{2067}\u{2068}\u{2069}\u{feff}\u{e0041}";
        let kept = "a\u{200c}b\u{200d}c";
        let text = printable(&format!("x{hidden}{kept}\n\ty"));
        assert_eq!(text, format!("x{kept}\n\ty"));

        let w = world("hidden");
        let name = format!("x{hidden}{kept}.txt");
        let agent = EditingAgent::new(0.1, move |_, dir| {
            std::fs::write(dir.join(&name), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        run_seed(
            &seed_for(&w, "hi1", &["true"]),
            &agent,
            &prs,
            &rings(),
            &config(&w),
        )
        .unwrap();
        let body = prs.opened.lock().unwrap()[0].1.body.clone();
        assert!(body.contains(&format!("- `x{kept}.txt`\n")), "{body:?}");
    }

    #[test]
    fn checks_are_shown_to_the_agent_with_their_argument_boundaries() {
        let argv = |words: &[&str]| words.iter().map(|w| (*w).to_string()).collect::<Vec<_>>();
        assert_eq!(shell_words(&argv(&["pnpm", "test"])), "pnpm test");
        assert_eq!(
            shell_words(&argv(&["grep", "-q", "foo bar", "it's", ""])),
            r"grep -q 'foo bar' 'it'\''s' ''"
        );
    }

    #[test]
    fn agent_text_in_the_log_cannot_forge_a_line_or_drive_the_terminal() {
        let text = quoted("ok\tgo\npull request: https://evil\u{1b}[2J");
        assert_eq!(text, "  | ok\tgo\n  | pull request: https://evil[2J");
        assert!(quoted(&"x".repeat(9000)).len() < 4100);
    }

    #[test]
    fn a_repository_that_already_fails_a_check_stops_before_the_agent_is_paid() {
        let w = world("broken");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let mut seed = seed_for(&w, "br1", &["sh", "-c", "echo SETUP-IS-BROKEN; exit 1"]);
        seed.done_when[0].before = Before::Passes;
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert!(
            matches!(&run.outcome, Outcome::NotReady { reason } if reason.contains("before any change")),
            "{:?}",
            run.outcome
        );
        assert!(agent.calls.lock().unwrap().is_empty());
        assert_eq!(run.attempts, 0);
        assert!(run.log.iter().any(|l| l.contains("SETUP-IS-BROKEN")));
    }

    #[test]
    fn a_goal_check_that_already_passes_or_cannot_run_stops_before_the_agent_is_paid() {
        let w = world("vacuous");
        let agent = EditingAgent::new(0.1, |_, _| {});
        for (id, argv, expected) in [
            ("va1", vec!["test", "-d", "."], "already passes"),
            ("va2", vec!["no-such-program-here"], "install its program"),
            ("va3", vec!["/no/such/tool"], "install its program"),
        ] {
            let seed = seed_for(&w, id, &argv);
            let run = run_seed(
                &seed,
                &agent,
                &FakePrOpener::default(),
                &rings(),
                &config(&w),
            )
            .unwrap();
            assert!(
                matches!(&run.outcome, Outcome::NotReady { reason } if reason.contains(expected)),
                "{:?}",
                run.outcome
            );
        }
        assert!(agent.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_goal_may_be_to_create_the_script_that_checks_it() {
        let w = world("new-script");
        let agent = EditingAgent::new(0.1, |_, dir| {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.join("check.sh");
            std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        });
        let seed = seed_for(&w, "ns1", &["./check.sh"]);
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert!(
            matches!(run.outcome, Outcome::PrOpened { .. }),
            "{:?}",
            run.log
        );
    }

    #[test]
    fn a_goal_check_that_other_checks_make_pass_proves_nothing() {
        let w = world("byproduct");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let mut seed = seed_for(&w, "by1", &["test", "-f", "ignored/report"]);
        seed.done_when.push(Check {
            name: "build".into(),
            argv: [
                "sh",
                "-c",
                "mkdir -p ignored && echo '*' > ignored/.gitignore && echo x > ignored/report",
            ]
            .map(String::from)
            .to_vec(),
            before: Before::Passes,
        });
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert!(
            matches!(&run.outcome, Outcome::NotReady { reason } if reason.contains("once the other checks have run")),
            "{:?}",
            run.outcome
        );
        assert!(agent.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_goal_check_that_stops_halfway_does_not_disturb_the_other_checks() {
        let w = world("halfway");
        add_to_origin(&w, ".gitignore", "cache/\n");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let step = |name: &str, script: &str| Check {
            name: name.into(),
            argv: ["sh", "-c", script].map(String::from).to_vec(),
            before: Before::Passes,
        };
        let mut seed = seed_for(&w, "hw1", &["true"]);
        seed.done_when = vec![
            step("build", "echo x > built.txt"),
            step(
                "goal",
                "mkdir -p cache; echo x > cache/half; echo x > half.txt; exit 1",
            ),
            step(
                "uses the build",
                "test -e built.txt && ! test -e half.txt && ! test -e cache/half",
            ),
        ];
        seed.done_when[1].before = Before::Fails;
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert_eq!(run.outcome, Outcome::NoChanges, "{:?}", run.log);
    }

    #[test]
    fn a_pull_request_opened_by_hand_is_counted_once() {
        let w = world("by-hand");
        let store = rings();
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        *prs.fail_with.lock().unwrap() = Some("no network".into());
        let seed = seed_for(&w, "bh1", &["test", "-f", "done.txt"]);
        // The first run's branch is deleted and the seed runs again: the pull request is the
        // second one's.
        run_seed(&seed, &agent, &prs, &store, &config(&w)).unwrap();
        git(&w.origin, &["branch", "-D", "heartwood/bh1"]);
        run_seed(&seed, &agent, &prs, &store, &config(&w)).unwrap();
        // Refused, because the branch is there. It must not claim the pull request or end the
        // search for it.
        run_seed(&seed, &agent, &prs, &store, &config(&w)).unwrap_err();
        // A run that never committed anything has no pull request to look for.
        let nothing = EditingAgent::new(0.1, |_, _| {});
        let seed = seed_for(&w, "bh2", &["test", "-f", "x"]);
        run_seed(&seed, &nothing, &prs, &store, &config(&w)).unwrap();
        let forge = Forge(Mutex::new(PrState::Open));
        sync(&store, &forge, &config(&w).work_root).unwrap();
        let runs = Report::new(&store.all().unwrap()).runs;
        let found: Vec<_> = runs.iter().map(|r| r.pr.as_deref()).collect();
        assert_eq!(
            found,
            [None, Some("https://github.com/o/r/pull/8"), None, None]
        );
    }

    #[test]
    fn a_relative_work_root_is_made_absolute() {
        assert!(PipelineConfig::new("work".into()).work_root.is_absolute());
    }

    fn kinds(store: &RingStore) -> Vec<String> {
        let rings = store.all().unwrap();
        assert!(rings.windows(2).all(|w| w[0].run == w[1].run));
        rings
            .iter()
            .map(|r| serde_json::to_value(&r.event).unwrap()["kind"].to_string())
            .map(|kind| kind.trim_matches('"').to_string())
            .collect()
    }

    /// A verifier with a fixed answer that notes what it was shown.
    struct Judge {
        answer: Result<String, ()>,
        saw: Mutex<Vec<(String, Vec<String>)>>,
    }
    impl AgentAdapter for Judge {
        fn id(&self) -> &'static str {
            "judge"
        }
        fn detect(&self) -> Result<Detected, AdapterError> {
            Ok(Detected {
                version: "t".into(),
            })
        }
        fn run(&self, request: &RunRequest) -> Result<RunOutcome, AdapterError> {
            let mut files: Vec<_> = std::fs::read_dir(&request.workdir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            files.sort();
            self.saw
                .lock()
                .unwrap()
                .push((request.prompt.clone(), files));
            let code = request.prompt.split("\"code\": \"").nth(1).unwrap()[..16].to_string();
            Ok(RunOutcome {
                status: RunStatus::Completed,
                final_message: self
                    .answer
                    .clone()
                    .map(|answer| answer.replace("CODE", &code))
                    .map_err(|()| AdapterError::Parse("boom".into()))?,
                usage: Usage {
                    cost_usd: Some(0.2),
                    ..Usage::default()
                },
                session_id: None,
            })
        }
    }

    #[test]
    fn the_second_opinion_is_recorded_and_shown_and_blocks_nothing() {
        let answers = [
            Ok(r#"{"code":"CODE","goal_met":"yes","findings":[{"file":"done.txt","line":1,"summary":"IS-EMPTY","scenario":"always"}]}"#.to_string()),
            Err(()),
        ];
        for (n, answer) in answers.into_iter().enumerate() {
            let w = world(&format!("opinion{n}"));
            let store = rings();
            let agent = EditingAgent::new(0.1, |_, dir| {
                std::fs::write(dir.join("done.txt"), "x").unwrap();
            });
            let judge = Arc::new(Judge {
                answer: answer.clone(),
                saw: Mutex::new(Vec::new()),
            });
            let mut cfg = config(&w);
            cfg.verifier = Some(judge.clone());
            let prs = FakePrOpener::default();
            let seed = seed_for(&w, "so1", &["test", "-f", "done.txt"]);
            let run = run_seed(&seed, &agent, &prs, &store, &cfg).unwrap();
            assert!(
                matches!(run.outcome, Outcome::PrOpened { .. }),
                "{:?}",
                run.log
            );
            assert_eq!(prs.opened.lock().unwrap().len(), 1);
            let body = prs.comments.lock().unwrap()[0].clone();
            let summary = &Report::new(&store.all().unwrap()).runs[0];
            if answer.is_ok() {
                assert!(body.contains("Second opinion: fail") && body.contains("IS-EMPTY"));
                assert_eq!(summary.verdict, Some(heartwood_core::Verdict::Fail));
                assert!((summary.verify_cost_usd - 0.2).abs() < 1e-9);
                assert!(run.cost().contains("$0.10 plus $0.20"));
            } else {
                assert!(body.contains("Second opinion: inconclusive"), "{body}");
                // The raw error is for the log, not for a comment that may be public.
                assert!(!body.contains("boom"), "{body}");
                assert!(run.log.iter().any(|line| line.contains("boom")));
                assert!(summary.cost_incomplete());
            }
            let (prompt, files) = judge.saw.lock().unwrap()[0].clone();
            assert!(files.contains(&"done.txt".to_string()) && !files.contains(&".git".into()));
            assert!(prompt.contains("+++ b/done.txt"));
            // The author's own account would steer it.
            assert!(!prompt.contains("left alone"), "{prompt}");
        }
    }

    #[test]
    fn a_long_opinion_says_what_it_leaves_out() {
        let finding = heartwood_core::Finding {
            summary: "x".repeat(2000),
            ..Default::default()
        };
        let mut opinion = Opinion::inconclusive("", None);
        opinion.verdict = Verdict::Fail;
        opinion.findings = vec![finding; 7];
        let text = opinion_comment(&opinion);
        assert_eq!(text.matches('…').count(), 5);
        assert!(text.contains("2 more in the record"), "{text}");
    }

    #[test]
    fn every_stage_of_a_run_is_on_record() {
        let w = world("record");
        let store = rings();
        let agent = EditingAgent::new(0.25, |n, dir| {
            std::fs::write(dir.join(if n == 1 { "wrong.txt" } else { "done.txt" }), "x").unwrap();
        });
        let seed = seed_for(&w, "rec1", &["sh", "-c", "echo looking; test -f done.txt"]);
        run_seed(&seed, &agent, &FakePrOpener::default(), &store, &config(&w)).unwrap();
        let expected = [
            "planted",
            "tried",
            "started",
            "attempted",
            "checked",
            "started",
            "attempted",
            "checked",
            "committed",
            "opened",
            "finished",
        ];
        assert_eq!(kinds(&store), expected);
        let rings = store.all().unwrap();
        let Event::Checked { checks, .. } = &rings[4].event else {
            panic!("{:?}", rings[4]);
        };
        assert!(!checks[0].passed && checks[0].output.contains("looking"));
        assert_eq!(checks[0].before, Before::Fails);
        let report = Report::new(&rings);
        assert_eq!(report.cost_usd(), (0.5, false));
        assert_eq!(report.first_try(), (0, 1));
        assert!(report.runs[0].pr.is_some());
    }

    #[test]
    fn a_run_that_fails_early_still_has_an_ending_on_record() {
        let w = world("record-early");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let prs = FakePrOpener::default();

        let store = rings();
        let ready = seed_for(&w, "re1", &["sh", "-c", "exit 0"]);
        run_seed(&ready, &agent, &prs, &store, &config(&w)).unwrap();
        assert_eq!(kinds(&store), ["planted", "tried", "finished"]);

        let store = rings();
        let mut nowhere = seed_for(&w, "re2", &["test", "-f", "x"]);
        nowhere.repo.base_ref = "no-such-branch".into();
        run_seed(&nowhere, &agent, &prs, &store, &config(&w)).unwrap_err();
        assert_eq!(kinds(&store), ["planted", "finished"]);

        let store = rings();
        let crash = seed_for(&w, "re3", &["test", "-f", "x"]);
        run_seed(&crash, &Crashing, &prs, &store, &config(&w)).unwrap();
        assert_eq!(
            kinds(&store),
            ["planted", "tried", "started", "attempted", "finished"]
        );
        // It may have cost something, so the total is not claimed to be complete.
        assert_eq!(Report::new(&store.all().unwrap()).cost_usd(), (0.0, true));
    }

    struct BrokenRecord;
    impl Recorder for BrokenRecord {
        fn record(&self, _: &str, _: &Event) -> Result<(), RingError> {
            Err(RingError::Encode(
                serde_json::from_str::<u8>("disk full").unwrap_err(),
            ))
        }
    }

    #[test]
    fn nothing_is_spent_on_a_run_that_cannot_be_recorded() {
        let w = world("record-broken");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let seed = seed_for(&w, "rb1", &["test", "-f", "x"]);
        let prs = FakePrOpener::default();
        run_seed(&seed, &agent, &prs, &BrokenRecord, &config(&w)).unwrap_err();
        assert!(agent.prompts().is_empty());
    }

    /// Answers with a fixed state, and finds one pull request by its branch.
    struct Forge(Mutex<PrState>);
    impl PrWatcher for Forge {
        fn find(
            &self,
            _: &str,
            branch: &str,
            period: std::ops::Range<i64>,
        ) -> Result<Option<String>, PrError> {
            assert!(branch.starts_with("heartwood/"));
            let now = i64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            );
            let opened_in_period = period.contains(&now.unwrap());
            Ok(opened_in_period.then(|| "https://github.com/o/r/pull/8".into()))
        }
        fn state(&self, _: &str) -> Result<PrState, PrError> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    #[test]
    fn sync_records_a_merge_and_a_later_revert_once_each() {
        let w = world("sync");
        let store = rings();
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let seed = seed_for(&w, "sy1", &["test", "-f", "done.txt"]);
        let prs = FakePrOpener::default();
        run_seed(&seed, &agent, &prs, &store, &config(&w)).unwrap();
        let forge = Forge(Mutex::new(PrState::Open));
        let work_root = config(&w).work_root;
        let state = || {
            for _ in 0..2 {
                assert_eq!(
                    sync(&store, &forge, &work_root).unwrap(),
                    Vec::<String>::new()
                );
            }
            Report::new(&store.all().unwrap()).runs[0]
                .state()
                .to_string()
        };
        let before = kinds(&store).len();
        assert_eq!(state(), "pull request opened");
        *forge.0.lock().unwrap() = PrState::Closed { at_ms: 1 };
        assert_eq!(state(), "closed without merging");
        // Another one was opened from the same branch: from then on that is the one to follow.
        let replaced = Report::new(&store.all().unwrap()).runs[0].pr.clone();
        assert_eq!(replaced.unwrap(), "https://github.com/o/r/pull/8");
        *forge.0.lock().unwrap() = PrState::Open;
        assert_eq!(state(), "pull request opened");
        let dir = w.root.join("merge");
        git(
            &w.root,
            &["clone", "-q", w.origin.to_str().unwrap(), "merge"],
        );
        git(&dir, &["merge", "-q", "--ff-only", "origin/heartwood/sy1"]);
        git(&dir, &["push", "-q", "origin", "HEAD:develop"]);
        *forge.0.lock().unwrap() = PrState::Merged {
            at_ms: 2,
            commit: git(&dir, &["rev-parse", "HEAD"]),
            // Not the branch the seed named: it was retargeted.
            base: "develop".into(),
        };
        assert_eq!(state(), "merged");
        git(&dir, &["revert", "--no-edit", "HEAD"]);
        git(&dir, &["push", "-q", "origin", "HEAD:develop"]);
        assert_eq!(state(), "reverted");
        assert_eq!(
            &kinds(&store)[before..],
            [
                "closed", "opened", "closed", "reopened", "merged", "reverted"
            ]
        );
    }

    #[test]
    fn a_check_that_leaves_the_branch_is_found_before_the_agent_is_paid() {
        let w = world("switcher");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let mut seed = seed_for(&w, "sw1", &["git", "checkout", "-q", "--detach"]);
        seed.done_when[0].before = Before::Passes;
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert!(
            matches!(&run.outcome, Outcome::NotReady { reason } if reason.contains("leave git alone")),
            "{:?}",
            run.outcome
        );
        assert!(agent.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn nothing_the_trial_run_leaves_behind_reaches_the_agent() {
        let w = world("trial");
        let agent = EditingAgent::new(0.1, |_, dir| {
            let seen: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("trial"))
                .collect();
            assert!(seen.is_empty(), "{seen:?}");
        });
        // One plain file, and one hidden by an ignore rule.
        let script = "mkdir trial-out && echo '*' > trial-out/.gitignore && echo x > trial.txt";
        let mut seed = seed_for(&w, "tr1", &["sh", "-c", script]);
        seed.done_when[0].before = Before::Passes;
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert_eq!(run.outcome, Outcome::NoChanges, "{:?}", run.log);
        // And it can be run again: the trial's own folder and branch are gone too.
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert_eq!(run.outcome, Outcome::NoChanges, "{:?}", run.log);
    }

    #[test]
    fn the_pr_says_when_no_check_proves_the_goal() {
        let w = world("no-proof");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        run_seed(
            &seed_for(&w, "np1", &["true"]),
            &agent,
            &prs,
            &rings(),
            &config(&w),
        )
        .unwrap();
        run_seed(
            &seed_for(&w, "np2", &["test", "-f", "done.txt"]),
            &agent,
            &prs,
            &rings(),
            &config(&w),
        )
        .unwrap();
        let opened = prs.opened.lock().unwrap();
        assert!(opened[0].1.body.contains(NO_PROOF));
        assert!(!opened[1].1.body.contains(NO_PROOF));
    }

    #[test]
    fn a_failing_gate_after_every_attempt_pushes_nothing() {
        let w = world("fail");
        let agent = EditingAgent::new(0.1, |n, dir| {
            std::fs::write(dir.join(format!("wrong{n}.txt")), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let run = run_seed(
            &seed_for(&w, "f1", &["test", "-f", "done.txt"]),
            &agent,
            &prs,
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert_eq!(run.outcome, Outcome::GateFailed);
        assert_eq!(run.attempts, 2);
        assert!(!pushed(&w, "heartwood/f1"));
        assert!(prs.opened.lock().unwrap().is_empty());
        assert!(!run.gate.unwrap().passed());
        // A retry has no memory: it must not take finished work for "already true" and decline.
        assert!(agent.prompts()[1].contains("finish normally instead of declining"));
    }

    #[test]
    fn the_retry_shows_the_agent_what_failed_and_can_succeed() {
        let w = world("retry");
        let agent = EditingAgent::new(0.1, |n, dir| {
            if n == 2 {
                std::fs::write(dir.join("done.txt"), "x").unwrap();
            } else {
                std::fs::write(dir.join("other.txt"), "x").unwrap();
            }
        });
        let prs = FakePrOpener::default();
        let seed = seed_for(
            &w,
            "r1",
            &["sh", "-c", "echo MISSING-FILE-MARKER; test -f done.txt"],
        );
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(
            matches!(run.outcome, Outcome::PrOpened { .. }),
            "{:?}",
            run.log
        );
        assert_eq!(run.attempts, 2);
        let prompts = agent.prompts();
        assert!(!prompts[0].contains("did not pass"));
        assert!(prompts[1].contains("did not pass") && prompts[1].contains("MISSING-FILE-MARKER"));
    }

    #[test]
    fn an_agent_that_changes_nothing_is_reported_and_nothing_is_pushed() {
        let w = world("nochange");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let prs = FakePrOpener::default();
        let run = run_seed(
            &seed_for(&w, "n1", &["true"]),
            &agent,
            &prs,
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert_eq!(run.outcome, Outcome::NoChanges);
        assert!(
            run.log.iter().any(|l| l.contains("left alone")),
            "{:?}",
            run.log
        );
        assert!(!pushed(&w, "heartwood/n1"));
    }

    #[test]
    fn the_cost_budget_stops_further_attempts() {
        let w = world("budget");
        let agent = EditingAgent::new(2.0, |n, dir| {
            std::fs::write(dir.join(format!("w{n}.txt")), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let mut seed = seed_for(&w, "b1", &["test", "-f", "done.txt"]);
        seed.budget.max_cost_usd = Some(1.0);
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert_eq!(run.outcome, Outcome::BudgetExhausted);
        assert_eq!(run.attempts, 1);
        assert_eq!(agent.calls.lock().unwrap()[0].max_cost_usd, Some(1.0));
    }

    #[test]
    fn draft_autonomy_opens_a_draft_pr_and_auto_merge_is_refused() {
        let w = world("modes");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let mut seed = seed_for(&w, "d1", &["test", "-f", "done.txt"]);
        seed.autonomy = Autonomy::Draft;
        run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(prs.opened.lock().unwrap()[0].1.draft);

        seed.id = "d2".into();
        seed.autonomy = Autonomy::AutoMerge;
        let error = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap_err();
        assert!(matches!(error, PipelineError::Unsupported(_)));
    }

    #[test]
    fn an_agent_cut_off_mid_run_is_never_pushed_even_if_a_weak_check_passes() {
        let w = world("cutoff");
        let mut agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "half").unwrap();
        });
        agent.fail_attempt = Some(1);
        let prs = FakePrOpener::default();
        let mut cfg = config(&w);
        cfg.max_attempts = 1;
        let run = run_seed(
            &seed_for(&w, "c1", &["test", "-f", "done.txt"]),
            &agent,
            &prs,
            &rings(),
            &cfg,
        )
        .unwrap();
        assert_eq!(
            run.outcome,
            Outcome::AgentStopped {
                reason: "max turns".into()
            }
        );
        assert!(run.gate.is_none());
        assert!(!pushed(&w, "heartwood/c1"));
    }

    #[test]
    fn an_unsupported_repository_costs_nothing() {
        struct Never;
        impl PrOpener for Never {
            fn comment(&self, _: &str, _: &str) -> Result<(), PrError> {
                panic!("must not be called");
            }
            fn supports(&self, _: &str) -> bool {
                false
            }
            fn open(&self, _: &str, _: &PullRequest) -> Result<String, crate::pr::PrError> {
                unreachable!()
            }
        }
        let w = world("unsupported");
        let agent = EditingAgent::new(0.1, |_, _| {});
        let error = run_seed(
            &seed_for(&w, "u1", &["true"]),
            &agent,
            &Never,
            &rings(),
            &config(&w),
        )
        .unwrap_err();
        assert!(matches!(error, PipelineError::Unsupported(_)));
        assert!(agent.prompts().is_empty());
        assert!(!w.root.join("home").exists());
    }

    #[test]
    fn a_failed_pr_open_keeps_the_pushed_branch_and_the_cost_and_blocks_a_blind_rerun() {
        let w = world("pr-fail");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        *prs.fail_with.lock().unwrap() = Some("boom".into());
        let seed = seed_for(&w, "again", &["test", "-f", "done.txt"]);
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert_eq!(
            run.outcome,
            Outcome::PrFailed {
                branch: "heartwood/again".into(),
                message: "gh failed (scripted): boom".into()
            }
        );
        assert_eq!(run.usage.cost_usd, Some(0.1));
        assert!(pushed(&w, "heartwood/again"));
        // Re-running the same id would redo the paid work and fail at the push: it is refused
        // before the agent runs.
        let calls = agent.prompts().len();
        let error = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap_err();
        assert!(
            error.to_string().contains("already exists on origin"),
            "{error}"
        );
        assert_eq!(agent.prompts().len(), calls);
    }

    #[test]
    fn an_error_mid_run_keeps_the_usage_and_log_and_cleans_up() {
        let w = world("midrun");
        let prs = FakePrOpener::default();
        let seed = seed_for(&w, "crash1", &["true"]);
        let run = run_seed(&seed, &Crashing, &prs, &rings(), &config(&w)).unwrap();
        assert!(matches!(run.outcome, Outcome::Errored { .. }));
        assert!(run.log.iter().any(|l| l.contains("boom")));
        // The same id can run again: nothing was left behind.
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let seed2 = seed_for(&w, "crash1", &["test", "-f", "done.txt"]);
        let run2 = run_seed(&seed2, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(
            matches!(run2.outcome, Outcome::PrOpened { .. }),
            "{:?}",
            run2.log
        );
    }

    #[test]
    fn files_the_checks_create_are_not_committed() {
        let w = world("artifacts");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
        });
        let prs = FakePrOpener::default();
        let seed = seed_for(
            &w,
            "art1",
            &[
                "sh",
                "-c",
                "test -f done.txt && echo junk > build-output.bin",
            ],
        );
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(
            matches!(run.outcome, Outcome::PrOpened { .. }),
            "{:?}",
            run.log
        );
        let files = git(
            &w.origin,
            &["show", "--name-only", "--format=", "heartwood/art1"],
        );
        assert_eq!(files, "done.txt");
        assert_eq!(run.files, vec!["done.txt".to_string()]);
    }

    #[test]
    fn leftovers_from_a_failed_attempts_checks_do_not_reach_the_commit_after_a_retry() {
        let w = world("retry-junk");
        let agent = EditingAgent::new(0.1, |n, dir| {
            let name = if n == 1 { "wrong.txt" } else { "done.txt" };
            std::fs::write(dir.join(name), "x").unwrap();
        });
        // Every run of the check writes junk; it passes only once done.txt exists.
        let seed = seed_for(
            &w,
            "rj1",
            &["sh", "-c", "echo junk > leftover.bin; test -f done.txt"],
        );
        let prs = FakePrOpener::default();
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(
            matches!(run.outcome, Outcome::PrOpened { .. }),
            "{:?}",
            run.log
        );
        assert_eq!(run.attempts, 2);
        let files = git(
            &w.origin,
            &["show", "--name-only", "--format=", "heartwood/rj1"],
        );
        assert!(!files.contains("leftover.bin"), "{files}");
    }

    #[test]
    fn a_check_that_rewrites_the_agents_files_fails_instead_of_passing_unseen_content() {
        let w = world("rewrite");
        let agent = EditingAgent::new(0.1, |_, dir| {
            std::fs::write(dir.join("done.txt"), "unformatted").unwrap();
        });
        let mut seed = seed_for(&w, "rw1", &["sh", "-c", "echo formatted > done.txt"]);
        seed.done_when[0].before = Before::Passes;
        let prs = FakePrOpener::default();
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert_eq!(run.outcome, Outcome::GateFailed, "{:?}", run.log);
        assert!(!pushed(&w, "heartwood/rw1"));
        assert!(agent.prompts()[1].contains("rewrote files"));
    }

    #[test]
    fn a_failed_push_keeps_the_commit_on_its_local_branch() {
        let w = world("pushfail");
        let origin = w.origin.clone();
        let agent = EditingAgent::new(0.1, move |_, dir| {
            std::fs::write(dir.join("done.txt"), "x").unwrap();
            // The remote disappears while the agent works, so the push cannot succeed.
            std::fs::remove_dir_all(&origin).unwrap();
        });
        let prs = FakePrOpener::default();
        let seed = seed_for(&w, "pf1", &["test", "-f", "done.txt"]);
        let run = run_seed(&seed, &agent, &prs, &rings(), &config(&w)).unwrap();
        assert!(
            matches!(run.outcome, Outcome::PushFailed { .. }),
            "{:?}",
            run.log
        );
        assert!(prs.opened.lock().unwrap().is_empty());
        let repos = w.root.join("home/repos");
        let clone = std::fs::read_dir(&repos)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();
        assert!(git(&clone, &["branch", "--list", "heartwood/pf1"]).contains("heartwood/pf1"));
        assert_eq!(
            git(
                &clone,
                &["show", "--name-only", "--format=", "heartwood/pf1"]
            ),
            "done.txt"
        );
    }

    #[test]
    fn one_unreported_cost_makes_the_running_total_untrustworthy_for_the_rest_of_the_run() {
        let w = world("cost-once");
        let agent = CostOnce(EditingAgent::new(0.6, |n, dir| {
            std::fs::write(dir.join(format!("w{n}.txt")), "x").unwrap();
        }));
        let mut seed = seed_for(&w, "co1", &["test", "-f", "done.txt"]);
        seed.budget.max_cost_usd = Some(1.0);
        let mut cfg = config(&w);
        cfg.max_attempts = 5;
        let run = run_seed(&seed, &agent, &FakePrOpener::default(), &rings(), &cfg).unwrap();
        assert_eq!(run.outcome, Outcome::BudgetExhausted, "{:?}", run.log);
        assert_eq!(run.attempts, 2);
    }

    #[test]
    fn a_cost_cap_with_unreported_cost_stops_after_one_attempt() {
        let w = world("nocost");
        let agent = Silent(EditingAgent::new(0.1, |n, dir| {
            std::fs::write(dir.join(format!("w{n}.txt")), "x").unwrap();
        }));
        let mut seed = seed_for(&w, "nc1", &["test", "-f", "done.txt"]);
        seed.budget.max_cost_usd = Some(1.0);
        let run = run_seed(
            &seed,
            &agent,
            &FakePrOpener::default(),
            &rings(),
            &config(&w),
        )
        .unwrap();
        assert_eq!(run.outcome, Outcome::BudgetExhausted);
        assert_eq!(run.attempts, 1);
    }
}
