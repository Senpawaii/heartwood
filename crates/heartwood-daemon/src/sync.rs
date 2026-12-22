//! Finds out what became of the pull requests: merged, closed, or merged and later undone.

use std::collections::HashMap;
use std::path::Path;

use heartwood_git::SharedClone;
use heartwood_rings::{Event, Recorder, Report, RingError, RingStore, RunSummary};

use crate::pr::{PrState, PrWatcher, pull_request_parts};

/// Records news about every run whose work was committed. One that cannot be looked up is reported
/// in the returned lines and does not stop the others.
pub fn sync(
    store: &RingStore,
    prs: &dyn PrWatcher,
    work_root: &Path,
) -> Result<Vec<String>, RingError> {
    let mut problems = Vec::new();
    // One fetch per repository, however many runs it has.
    let mut clones: HashMap<String, Result<SharedClone, String>> = HashMap::new();
    for run in Report::new(&store.all()?).runs {
        let url = match find_pr(store, prs, &run)? {
            Ok(Some(url)) => url,
            Ok(None) => continue,
            Err(problem) => {
                problems.push(format!("{}: {problem}", run.run));
                continue;
            }
        };
        let merge = match merge_commit(store, prs, &run, &url)? {
            Ok(Some(commit)) => commit,
            Ok(None) => continue,
            Err(problem) => {
                problems.push(format!("{}: {problem}", run.run));
                continue;
            }
        };
        if run.reverted {
            continue;
        }
        let clone = clones.entry(run.repo.clone()).or_insert_with(|| {
            heartwood_git::ensure_clone(work_root, &run.repo).map_err(|e| e.to_string())
        });
        match find_revert(clone, &run, &url, &merge) {
            Ok(Some(event)) => store.record(&run.run, &event)?,
            Ok(None) => {}
            Err(problem) => problems.push(format!(
                "{}: could not look for a revert: {problem}",
                run.run
            )),
        }
    }
    Ok(problems)
}

/// The run's pull request. If the run could not open it, someone may have, from its branch.
fn find_pr(
    store: &RingStore,
    prs: &dyn PrWatcher,
    run: &RunSummary,
) -> Result<Result<Option<String>, String>, RingError> {
    let (None, Some(branch)) = (&run.pr, &run.branch) else {
        return Ok(Ok(run.pr.clone()));
    };
    Ok(match prs.find(&run.repo, branch, run.planted_ms) {
        Ok(Some(pr)) => {
            store.record(&run.run, &Event::Opened { pr: pr.clone() })?;
            Ok(Some(pr))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error.to_string()),
    })
}

/// The commit the run was merged as, if it was. Asks the forge unless that is already recorded.
fn merge_commit(
    store: &RingStore,
    prs: &dyn PrWatcher,
    run: &RunSummary,
    url: &str,
) -> Result<Result<Option<String>, String>, RingError> {
    if run.merge_commit.is_some() {
        return Ok(Ok(run.merge_commit.clone()));
    }
    Ok(match prs.state(url) {
        Ok(PrState::Merged { at_ms, commit }) => {
            let event = Event::Merged {
                at_ms,
                commit: commit.clone(),
            };
            store.record(&run.run, &event)?;
            Ok(Some(commit))
        }
        // A closed pull request can be opened again, so it is asked about every time.
        Ok(PrState::Closed { at_ms }) => {
            if !run.closed {
                store.record(&run.run, &Event::Closed { at_ms })?;
            }
            Ok(None)
        }
        Ok(PrState::Open) => {
            if run.closed {
                store.record(&run.run, &Event::Reopened)?;
            }
            Ok(None)
        }
        Err(error) => Err(error.to_string()),
    })
}

fn find_revert(
    clone: &Result<SharedClone, String>,
    run: &RunSummary,
    url: &str,
    merge: &str,
) -> Result<Option<Event>, String> {
    let clone = clone.as_ref().map_err(Clone::clone)?;
    let (owner, repo, number) =
        pull_request_parts(url).ok_or_else(|| format!("{url} is not a pull request"))?;
    let found = clone
        .find_revert(&run.base, merge, &format!("{owner}/{repo}#{number}"))
        .map_err(|e| e.to_string())?;
    Ok(found.map(|revert| Event::Reverted {
        at_ms: revert.at * 1000,
        commit: revert.commit,
    }))
}
