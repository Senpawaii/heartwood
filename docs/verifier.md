# The verifier

After a run opens its pull request, a second agent judges the change. It did not write it, is not shown what the author said about it, and can only read a sealed copy of the files: no shell, no editing, nothing outside the folder, no git history, no `CLAUDE.md` from the change.

**It is on trial.** Its opinion is recorded and posted as a comment. It blocks nothing.

## How good it is

`heartwood eval evals/verifier/set.json <work-root> [model] [effort]` measures it on changes from this repository whose bugs are known: seven first versions with the mistakes that were really made in them, one change broken on purpose (part of the goal left out, the test weakened to match), and four finished changes.

Opus at medium, four runs on 2026-12-22:

| | |
|---|---|
| Broken changes failed | 8 of 8 in every run |
| ... for a real, known bug | 8, 8, 8 and 7 of 8 |
| Finished changes failed anyway | 0 of 4 in every run |
| Known bugs named | 14, 14, 15 and 12 of 33 |
| Per change | about $0.44, 10 to 75 seconds |

What this says:

- One look finds *a* reason to stop a bad change. It does not list everything wrong with it.
- The runs named mostly the same bugs, so asking the same question again adds little. What it misses are mostly bugs that need knowledge from outside the code: an environment variable that outranks a flag, two processes at once, unescaped text.
- Whether a finding describes a known bug is decided by another model. Haiku was not steady enough for that, so it is Sonnet. The numbers above are Sonnet's.
- The set is small, comes from one repository, and its bugs were found by reviewers of the same model family. Expect worse on other code.

## When it may block

Proposed: after 20 real runs in which nobody overruled a "fail" as wrong more than once, and no change it passed was reverted. The owner decides.

## Rules for the set

- A bug that got past the verifier and was found later becomes a case. Point at the commits; do not copy code.
- Goals describe what was wanted and never hint at the bug.
- Run it after changing the prompt, the model or the effort. It costs about $5, so it is not part of CI.
