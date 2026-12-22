//! Finds out what became of the pull requests: merged, closed, or merged and later undone.

use std::collections::HashMap;
use std::path::Path;

use heartwood_git::SharedClone;
use heartwood_rings::{Event, Recorder, Report, RingError, RingStore, RunSummary};

use crate::pr::{PrState, PrWatcher, github_slug, pull_request_parts};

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
    let runs = Report::new(&store.all()?).runs;
    for at in 0..runs.len() {
        // A seed commits again only once its old branch is gone, so whatever is opened from that
        // branch after this belongs to the later run.
        let until = runs[at + 1..]
            .iter()
            .find(|later| later.branch.is_some() && same_seed(later, &runs[at]))
            .map_or(i64::MAX, |later| later.planted_ms);
        let mut run = runs[at].clone();
        let news = match find_pr(store, prs, &mut run, until)? {
            Ok(()) => find_merge(store, prs, &mut run)?,
            Err(problem) => Err(problem),
        };
        if let Err(problem) = news {
            problems.push(format!("{}: {problem}", run.run));
            continue;
        }
        let (Some(url), Some(merge)) = (&run.pr, &run.merge_commit) else {
            continue;
        };
        if run.reverted {
            continue;
        }
        let clone = clones.entry(run.repo.clone()).or_insert_with(|| {
            heartwood_git::ensure_clone(work_root, &run.repo).map_err(|e| e.to_string())
        });
        match find_revert(clone, &run, url, merge) {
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

/// The same repository can be written in several ways.
fn same_seed(a: &RunSummary, b: &RunSummary) -> bool {
    let repo = |run: &RunSummary| {
        github_slug(&run.repo).map_or_else(
            || run.repo.clone(),
            |(owner, repo)| format!("{owner}/{repo}").to_lowercase(),
        )
    };
    a.seed == b.seed && repo(a) == repo(b)
}

/// Records an event and brings the summary up to date with it.
fn note(store: &RingStore, run: &mut RunSummary, event: &Event) -> Result<(), RingError> {
    store.record(&run.run, event)?;
    run.apply(event);
    Ok(())
}

/// Finds the run's pull request. If the run could not open it, or it was closed, someone may have
/// opened one from its branch.
fn find_pr(
    store: &RingStore,
    prs: &dyn PrWatcher,
    run: &mut RunSummary,
    until_ms: i64,
) -> Result<Result<(), String>, RingError> {
    let followed = run.pr.is_some() && (run.merged_ms.is_some() || !run.closed);
    let Some(branch) = run.branch.as_ref().filter(|_| !followed) else {
        return Ok(Ok(()));
    };
    match prs.find(&run.repo, branch, run.planted_ms..until_ms) {
        Ok(Some(pr)) if run.pr.as_ref() != Some(&pr) => note(store, run, &Event::Opened { pr })?,
        Ok(_) => {}
        Err(error) => return Ok(Err(error.to_string())),
    }
    Ok(Ok(()))
}

/// Asks the forge what became of the pull request, unless its merge is already on record.
fn find_merge(
    store: &RingStore,
    prs: &dyn PrWatcher,
    run: &mut RunSummary,
) -> Result<Result<(), String>, RingError> {
    let Some(url) = run.pr.as_ref().filter(|_| run.merged_ms.is_none()) else {
        return Ok(Ok(()));
    };
    let event = match prs.state(url) {
        Ok(PrState::Merged {
            at_ms,
            commit,
            base,
        }) => Event::Merged {
            at_ms,
            commit,
            base: Some(base),
        },
        // A closed pull request can be opened again, so it is asked about every time.
        Ok(PrState::Closed { at_ms }) if !run.closed => Event::Closed { at_ms },
        Ok(PrState::Open) if run.closed => Event::Reopened,
        Ok(PrState::Closed { .. } | PrState::Open) => return Ok(Ok(())),
        Err(error) => return Ok(Err(error.to_string())),
    };
    note(store, run, &event)?;
    Ok(Ok(()))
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
        .find_revert(
            &run.base,
            merge,
            run.commit.as_deref(),
            &format!("{owner}/{repo}#{number}"),
        )
        .map_err(|e| e.to_string())?;
    Ok(found.map(|revert| Event::Reverted {
        at_ms: revert.at * 1000,
        commit: revert.commit,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seed_is_the_same_however_its_repository_is_written() {
        let run = |seed: &str, repo: &str| RunSummary {
            seed: seed.into(),
            repo: repo.into(),
            ..RunSummary::default()
        };
        let a = run("a", "https://github.com/Acme/App");
        assert!(same_seed(&a, &run("a", "git@github.com:acme/app.git")));
        assert!(!same_seed(&a, &run("a", "https://github.com/acme/other")));
        assert!(!same_seed(&a, &run("b", "https://github.com/Acme/App")));
    }
}
