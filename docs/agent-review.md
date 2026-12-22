# Agent review: replacing human PR review

Status: **nothing mechanical enforces the review gate yet.** Heartwood's own runs get an automatic second opinion that blocks nothing so far (see [`verifier.md`](verifier.md)). For everything else no reviewer is automated, no `agent-review` status is posted, and branch protection requires nothing. Today the gate is the agent responsible for each PR: it runs an independent review (a fresh `/code-review` session, not the author's context), fixes every Important finding, and re-reviews the pushed branch before merging. The owner does not review PRs and has delegated that responsibility. The CI job `ci-ok` is the single check to require once branch protection is turned on. This replicates what Anthropic publishes about its own pipeline, within two constraints: subscription only, and GitHub Actions minutes used sparingly.

## What Anthropic does (docs-stated)

Sources: `code.claude.com/docs/en/code-review.md`, `code-review-pull-requests.md`, `code-review-costs.md`, `github-actions.md`, `approvals.md`; `claude.com/blog/code-review`; `claude.com/blog/how-anthropic-secures-its-ai-native-software-development-lifecycle`.

- Four stages: **find** (several agents in parallel over the diff and surrounding code), **verify** (filter false positives), **rank** (dedupe, severity: Important, Nit, Pre-existing), **post** (inline comments, a summary, a check run).
- The managed review does not gate by itself. Gating is a required check you set up. Their documented trick: read a severity line from the check text and fail when `Important > 0`.
- Anthropic says the review "won't approve PRs"; human approval is kept for regulated or critical code, with a risk-weighted sample of approvals audited.
- Not published: the agent prompts and the verifier internals. Everything below about those is our design, not a copy.
- Managed Code Review is a Team/Enterprise product. It is not available on an individual subscription.

## Our replica (proposed)

| Stage | What we do |
|---|---|
| Find | Narrow-focus reviewers in parallel: correctness, security, missing or weak checks, repo rules. Each sees the diff plus the files it touches |
| Verify | A separate pass per finding tries to disprove it, using the code. Unproven findings are dropped |
| Rank | Dedupe; label each finding Important, Nit or Pre-existing |
| Post | A review summary comment on the PR, and a pass/fail signal the repo can require (see below) |

**The gate signal.** The intended design is a commit status named `agent-review` (`success` when no Important finding survives verification, `failure` otherwise). Posting a status costs no Actions minutes and branch protection can require it. **Measured limit:** a cloud Claude Code session cannot post one. The session's GitHub proxy answers `403 Write access to this GitHub API path is not permitted` for `POST /repos/{owner}/{repo}/statuses/{sha}`. PR comments work. So the status can only be posted by something with its own token, such as the Heartwood daemon on the owner's server from Phase 2. Until then the signal is the review-record comment on the PR, written by the reviewing agent. The reviewer runs wherever an agent session runs, today a Claude Code session, and from Phase 2 the Heartwood verifier stage. The contract stays the same.

**The reviewer never reviews its own work.** The verifier and the finders run as fresh sessions that do not share context with the author.

## Autonomy and criticality (proposed)

The handoff starts every repo at `verified-pr` (human merges) and allows `auto-merge` only after the revert rate holds. The owner has chosen agent review instead of a human for these repos. That is a per-repo setting, `criticality`:

| Criticality | Merge rule |
|---|---|
| low (grimoire-lab, Heartwood docs) | review record on the PR with no open Important finding, `ci-ok` green, then merge. No human review. **This is a policy only** until a status is posted and made a required check |
| high (anything touching credentials, money, deletion) | agent review plus a human approval |

Revert rate and escaped bugs are tracked from the first merge. If the revert rate rises, the repo goes back to human merge.

How many review rounds a change gets (the owner's decision, 2026-12-22): docs and small fixes get one light round; code that runs agents, git, credentials or merging repeats until a round finds nothing Important. On the first change under this rule, rounds two and three found bugs mostly in the fixes of the round before.

## Not chosen, and why

- **`claude-code-action` in GitHub Actions on a subscription token.** It needs a token from `claude setup-token`, which only the owner can create in a logged-in terminal. The docs warn it is tied to the person who made it. It also spends Actions minutes on every push.
- **The managed Code Review product.** Not available on the owner's plan; about $15–25 per review.

## Still to decide

- Require only `ci-ok` (never the `check (...)` matrix names, which are absent on docs-only PRs), plus the `agent-review` status once it exists.
- Where the `agent-review` status comes from, given the proxy limit above: the daemon on the owner's server, or a small workflow that checks for the review-record comment.
- Whether to require `ci-ok` (and later the status) through branch protection. That is a repo setting only the owner can change.
- The exact thresholds for moving a repo between criticality levels.
