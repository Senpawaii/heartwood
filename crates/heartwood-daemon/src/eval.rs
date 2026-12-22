//! Runs the verifier over the changes in an [`EvalSet`].

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use heartwood_adapter::AgentAdapter;
use heartwood_core::AgentChoice;
use heartwood_git::{GitError, Snapshot};
use heartwood_verifier::eval::{Case, EvalSet, Results, Score};
use heartwood_verifier::{Change, Opinion, verify};

use crate::pipeline::VERIFY_COST_USD;

/// Cases judged at the same time. A few, so that a subscription's rate limit is not hit.
const AT_ONCE: usize = 4;

/// Judges every case. `folder` holds the set and its patches. A case that cannot be set up is shown
/// as inconclusive, so that it does not cost the answers to the others.
pub fn run_eval(
    set: &EvalSet,
    folder: &Path,
    work_root: &Path,
    verifier: &(dyn AgentAdapter + Sync),
    choice: &AgentChoice,
    judge: &(dyn AgentAdapter + Sync),
) -> Result<Results, GitError> {
    let clone = heartwood_git::ensure_clone(work_root, &set.repo)?;
    let next = AtomicUsize::new(0);
    let scores = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..AT_ONCE.min(set.cases.len()) {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = set.cases.get(at) else { break };
                    // Its own, whatever else runs in this work root. Not named after the case,
                    // because the verifier sees it.
                    let place = work_root
                        .join("verify")
                        .join("eval")
                        .join(format!("{}-{at}", std::process::id()));
                    let edits = case.patch.as_ref().map(|patch| folder.join(patch));
                    let snapshot = clone.snapshot(&place, &case.base, &case.head, edits.as_deref());
                    let score = match snapshot {
                        Ok(snapshot) => judge_case(case, &snapshot, verifier, choice, judge),
                        Err(error) => {
                            let nothing = Opinion::inconclusive(error.to_string(), None);
                            Score::new(case, nothing, judge, work_root)
                        }
                    };
                    scores
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((at, score));
                }
            });
        }
    });
    let mut scores = scores
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    scores.sort_by_key(|(at, _)| *at);
    Ok(Results {
        scores: scores.into_iter().map(|(_, score)| score).collect(),
    })
}

fn judge_case(
    case: &Case,
    snapshot: &Snapshot,
    verifier: &dyn AgentAdapter,
    choice: &AgentChoice,
    judge: &dyn AgentAdapter,
) -> Score {
    let change = Change {
        goal: &case.goal,
        constraints: &[],
        checks: &[],
        diff: &snapshot.diff,
        files: &snapshot.path,
    };
    let opinion = verify(&change, verifier, choice, VERIFY_COST_USD);
    Score::new(case, opinion, judge, &snapshot.path)
}
