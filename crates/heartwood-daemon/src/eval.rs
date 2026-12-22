//! Runs the verifier over the changes in an [`EvalSet`].

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use heartwood_adapter::AgentAdapter;
use heartwood_core::AgentChoice;
use heartwood_git::{GitError, SharedClone};
use heartwood_verifier::eval::{Case, EvalSet, Results, Score};
use heartwood_verifier::{Change, verify};

use crate::pipeline::VERIFY_COST_USD;

/// Cases judged at the same time. A few, so that a subscription's rate limit is not hit.
const AT_ONCE: usize = 4;

/// Judges every case. `folder` holds the set and its patches.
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
                while let Some(case) = set.cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let score = run_case(case, folder, work_root, &clone, verifier, choice, judge);
                    scores
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(score);
                }
            });
        }
    });
    let scores = scores
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut scores = scores.into_iter().collect::<Result<Vec<_>, _>>()?;
    scores.sort_by_key(|score| set.cases.iter().position(|case| case.id == score.id));
    Ok(Results { scores })
}

fn run_case(
    case: &Case,
    folder: &Path,
    work_root: &Path,
    clone: &SharedClone,
    verifier: &dyn AgentAdapter,
    choice: &AgentChoice,
    judge: &dyn AgentAdapter,
) -> Result<Score, GitError> {
    // Not named after the case: the verifier sees this path.
    let mut hasher = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(&case.id, &mut hasher);
    let name = format!("{:016x}", std::hash::Hasher::finish(&hasher));
    let snapshot = clone.snapshot(
        &work_root.join("verify").join(name),
        &case.base,
        &case.head,
        case.patch.as_ref().map(|p| folder.join(p)).as_deref(),
    )?;
    let change = Change {
        goal: &case.goal,
        constraints: &[],
        checks: &[],
        diff: &snapshot.diff,
        files: &snapshot.path,
    };
    let opinion = verify(&change, verifier, choice, VERIFY_COST_USD);
    Ok(Score::new(case, opinion, judge, &snapshot.path))
}
