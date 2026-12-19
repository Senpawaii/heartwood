# Heartwood: handoff brief

This brief carries a planning conversation into Claude Code. It records what was decided, why, and what to build first.

**Before writing any code:** read this file and the existing Heartwood repo (README, `docs/`, `apps/`, `packages/`). Then restate in your own words what the goal is and what problem Heartwood solves. Confirm that with the owner before starting Phase 0.

---

## 1. What Heartwood is

Heartwood is a personal software factory. A coordinator daemon takes tasks, runs coding agents on them in isolation, makes each agent prove its work, and lands the result. A web UI shows all of it.

It must:

- **Stay provider-agnostic.** It drives whatever agent CLI is logged in (Claude Code first, others through a generic command adapter). No single vendor is baked in.
- **Run on a subscription, not API keys.** The owner has subscription plans only. Heartwood runs on the owner's machine and drives logged-in CLIs. There is no pay-as-you-go CI.
- **Scale to dozens, and later hundreds, of parallel runs.** The real limit is verifying and merging, not launching agents. Subscription rate limits are a hard ceiling, so concurrency must be configurable and respect them.
- **Be observable and accountable.** Every run is traceable, and every model call counts toward a ledger.
- **Work for small and large projects alike.** The same task contract applies everywhere, with an autonomy level set per repo.

## 2. Decisions already made

| Topic | Decision |
| --- | --- |
| Core (daemon, scheduler, workers, ledger) | **Rust**. This is a full rewrite of the TypeScript core. The strict compiler is part of the point: it pushes checks into the type system, which is the top of the pyramid below. |
| UI | **React + shadcn/ui + Tailwind + Motion**, in TypeScript. |
| Rust ↔ UI seam | TypeScript types are **generated from the Rust structs**, so a changed struct breaks the UI build until the UI is fixed. Pick a generator (e.g. ts-rs or specta) after checking which one is maintained. |
| Look and feel | **Studio Ghibli, not a theme park.** Quiet, clean and handmade, with the magic in small moments and motion. |
| Design system | Tiny and fixed: a few colour tokens, one font, a fixed spacing scale. **Enforced by lint**, so agents can't invent their own shade of grey. |
| Metaphor rule | The tree story never hides the facts. Cost, status and logs always stay plainly readable under the leaves. |
| Pilot workload | **grimoire-lab** (`Senpawaii/grimoire-lab`). It is the work being done, not the thing being tested. Heartwood is what's under test. |
| Second workload (later) | Heartwood working on Heartwood. This comes only after the factory is trustworthy on grimoire-lab, because when a half-working factory fixes itself, it's hard to tell which side broke. |
| Architecture diagram | Drawn in Claude Code (with the Archify skill if it's installed there) and saved in `docs/`, next to the code. |

### Tree vocabulary (suggested, can be changed)

| Term | Meaning |
| --- | --- |
| Seed | A task: goal, finish condition, constraints, target repo, autonomy level |
| Branch | One agent run on a seed, in its own isolated worktree |
| Fruit | A merged PR |
| Wilted branch | A run that failed verification or was stopped |
| Growth rings | The append-only decision log and event history (heartwood is literally made of these) |
| Roots | Outer-loop triggers: GitHub issues, schedules, later Slack or Sentry |
| Canopy | The web UI |

## 3. Rules Heartwood is built on

These come from Lauren Tan (@poteto, Grok Bot at SpaceXSI; author of pstack). They come from her AI Engineer Code Summit talk "All Code Is Slop (Except Mine)" (Nov 2026), her X articles and the pstack guide. Her numbers (≈3,000 PRs/month personally, ≈11,000/month team, ≈0.5% reverted) are self-reported, and they came after about six months of building the environment.

1. **The inverted pyramid.** Fix a mistake as high up as it will go:
   1. code design (APIs or structure that make the mistake impossible),
   2. static checks (types, lint, compiler, tests, CI),
   3. runtime and formal verification,
   4. prose (rules, skills, AGENTS.md),
   5. human review (most expensive, kept smallest).
2. **Every correction becomes a check.** Don't add another line to a rules file. Make it a lint rule, type or test whose error message names the real fix.
3. **Code is memory.** Agents copy what's in the repo. Delete workarounds and dead patterns, and keep one paved way to do each thing.
4. **Keep comments to a minimum.** Comments go stale and get used to justify band-aids. Put guidance into lint messages, which agents see at the moment they break the rule.
5. **Verification is the main skill.** Each target app needs a reusable driver CLI (launch, act, screenshot, trace) and a feature map (what features exist and how a user reaches them). Review looks at evidence (screenshots, videos, test output), not just diffs. Expect most tokens to go to verification, not generation.
6. **Never automate a bad loop.** Turn on autonomy only after one agent can write, verify and fix reliably while you watch.
7. **No agent merges on its own verdict.** A fresh verifier, ideally on a different model family, checks the exact patch that will merge.
8. **Every stage can stop the line.** Triage can say "expected behaviour", repro can say "can't reproduce", and the fixer can say "too risky". Each of these is a useful result.
9. **A finish condition is a pass/fail check, never a duration.** "Work for 4 hours" isn't one.
10. **Restate before building.** The agent says the goal back in its own words before it edits anything.
11. **Prose must earn its place.** Sort rule text into: restates the code (delete), mechanically enforceable (encode it, then delete the text), or real judgment (keep it short and prove it helps). pstack's `/no-prose` does this with blinded runs.

## 4. Architecture sketch

```
Roots (triggers) ──► Seed queue ──► Scheduler ──► Branch workers (isolated worktrees)
                                     │  concurrency caps     │  agent adapter (claude -p, command adapter)
                                     │  per-repo locks       ▼
                                     │                 Evidence bundle + decision log
                                     │                       ▼
                                     │                 Verifier(s), fresh, different model if available
                                     │                       ▼
                                     └──────────────► Landing queue: rebase → re-run checks → merge per autonomy level
Ledger + traces record every stage.  Canopy (UI) reads everything over an API with generated TS types.
```

### Components

- **Coordinator daemon (Rust).** Owns the seed queue, the scheduler, concurrency limits (global, per repo, per provider) and per-repo locks. It survives restarts: state lives in SQLite, and an interrupted run resumes or is marked wilted, never lost.
- **Agent adapters.** One trait with `detect`, `prepare workspace`, `run`, `collect transcript and usage`. Start with Claude Code headless. Add a generic command adapter so any CLI works. grimoire-lab's adapter design (`detect` / `install` / `run`, argv substitution with no shell) is a good reference.
- **Workspaces.** One git worktree (or container later) per branch. Never share a working tree between runs.
- **Task contract (the seed).** Goal, `done_when` (runnable checks), constraints, target repo and base ref, autonomy level, budget.
- **Verifier.** A separate run that receives the diff, the evidence and the finish condition, and returns pass / fail / inconclusive with reasons. The owner run never verifies itself.
- **Landing queue.** Pins the verified commit, rebases onto the target branch, and re-runs the checks in a clean worktree. It refuses to land if the rebased diff differs from what was verified.
- **Autonomy levels (per repo):** `draft` (PR only) → `verified-pr` (verified, human merges) → `auto-merge` (low-risk, reversible changes only). Start every repo at `verified-pr`.
- **Growth rings.** An append-only decision log per run: time, stage, decision, reason, evidence pointer, result. It's the morning-audit trail.
- **Ledger.** Every agent call is tagged with repo / seed / branch / stage. Record tokens, cost when the CLI reports it, wall time and subscription-limit usage. Report cost per merged PR and the share spent on verification. Hold a budget per seed and per repo, with a kill switch.
- **Observability.** Use `tracing` spans per stage, exportable to OpenTelemetry. Use structured events, not log lines.
- **Canopy (UI).** Shows the queue, live branches, evidence, decision logs, ledger and revert rate. The metaphor is carried by motion: a seed sprouts while it runs, a branch wilts when a check fails.

### Metrics to watch from day one

- Revert rate (the "slop meter")
- Escaped bugs: fixed in a later PR, not reverted
- Verification pass rate on the first try
- Time from seed to fruit
- Cost / limit usage per merged PR
- Share of usage spent on verification

## 5. Rules for Heartwood's own codebase

- `cargo clippy` with warnings as errors. Choose stricter lint groups deliberately and record why.
- Clear module and crate boundaries, enforced by the build (crate dependencies), not by convention.
- UI: one place for design tokens, plus a lint that bans raw colours, fonts and spacing outside it.
- When an agent repeats a mistake twice, add a check. Don't add a paragraph.
- Keep AGENTS.md / CLAUDE.md short and treat them as a last resort.

## 6. Plan

Each phase ends on a check, not on a feeling.

**Phase 0: Orient.** Read the current Heartwood repo and list what to keep (concepts, UI ideas, docs), what to drop and what to port. Draw the architecture diagram into `docs/`. Restate the plan and confirm.
*Done when:* the diagram and keep/drop list are in `docs/` and confirmed by the owner.

**Phase 1: One seed, one branch, one PR.** The Rust daemon takes a seed by hand, makes a worktree of grimoire-lab, runs Claude Code headless, and opens a PR. grimoire-lab's own gates are the verification: `pnpm lint`, `pnpm build`, `pnpm test`, `pnpm coverage:changed`, plus its Conventional Commit PR-title check. A human merges.
*Done when:* three real seeds produce PRs that pass grimoire-lab's checks.

**Phase 2: Trust.** Add the separate verifier, the evidence bundle, the decision log, the ledger and tracing.
*Done when:* every run has an auditable log and ledger entry, and a deliberately broken change is caught by the verifier.

**Phase 3: Canopy.** React UI over the daemon API, with generated types, the design-token lint and the Ghibli feel.
*Done when:* every metric above is visible, and a changed Rust struct fails the UI build.

**Phase 4: Scale.** Queue with concurrency caps, landing queue, GitHub-issue triggers, overnight runs at `verified-pr`. Allow `auto-merge` only for low-risk classes once the revert rate holds.

**Phase 5: Self-hosting.** Point Heartwood at Heartwood.

## 7. Pilot backlog for grimoire-lab

grimoire-lab currently has no open issues, so seed a small backlog first. Candidates from its README (confirm each against the code):

- The README status line still lists "an LLM judge" as planned, but the judge is already documented and implemented. This is a good first, trivial seed.
- Credential isolation doesn't support macOS keychain logins yet.
- Publishing for `npx` isn't set up.
- Agent-vs-agent comparison is listed as planned.
- The Codex command-adapter example is marked untested.
- The CLI report doesn't show the confidence interval that `comparison.ci` computes.
- Subscription-token auth for CI. Check the current Claude Code docs before designing this.

Start with the smallest items. The point is to test Heartwood's loop, not to ship big features.

## 8. Open questions

- How hard is the subscription rate limit in practice? This sets the realistic concurrency ceiling, which may be well below "hundreds" on one plan.
- Is the Archify skill installed in Claude Code? If not, use Mermaid in `docs/`.
- Keep the tree names above, or rename?
- Which parts of the current TypeScript Heartwood (if any) survive into the UI?

## Sources

- AI Engineer talk page and edited transcript: https://ai.engineer/talks/O_zcc6Xl12g-all-code-is-slop-except-mine
- Talk video: https://www.youtube.com/watch?v=O_zcc6Xl12g
- pstack (MIT): https://github.com/cursor/plugins/tree/main/pstack. See the guide pages "Run work while you sleep" and "Steer with principle names". Installable in Claude Code via `/plugin marketplace add cursor/plugins`.
- Her X articles, compiled: https://poteto.fyi/en/articles/
- Context on her numbers: https://paulkuo.tw/en/articles/agent-mistakes-into-checks/
