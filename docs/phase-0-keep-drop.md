# Phase 0: what to keep, drop and port

Status: **draft for the owner's confirmation.** Nothing here is built yet.

Read: `docs/heartwood-handoff.md`, `README.md`, `docs/responses/`, and the five packages (`protocol`, `core`, `integrations`, `daemon`, `apps/web`; about 9,000 lines of TypeScript plus 25 test files).

## The finding

The current Heartwood is a different product from the one in the handoff. It is a *town of persistent characters*: souls with species, XP, ranks and memory, organised in warbands, running `omp` workers inside Orca, and measuring and evolving *skills* through grimoire-lab. It has no seed contract, no finish condition, no separate verifier, no landing queue, no autonomy levels and no per-repo locks.

What it does have that the new design needs is the **plumbing**: an append-only event log, a pull-based coordinator that survives restarts, a backend port with a fake, a streaming API, and a UI shell. Those ideas carry over. The domain on top of them does not.

## Owner decisions this list depends on

These are open. The handoff proposes answers; the owner said the stack, vocabulary and look are theirs to pick.

| Decision | Handoff's proposal | Effect on this list |
|---|---|---|
| Core language | Rust, full rewrite | Everything in `packages/*` is *ported by idea*, not by code |
| UI stack | React + shadcn/ui + Tailwind + Motion | The current UI already uses React, Tailwind 4, TanStack Query and Vite. It has no shadcn and no Motion |
| Rust to UI types | generated (ts-rs or specta) | Replaces the shared Zod package, `@heartwood/protocol` |
| Vocabulary | seed, branch, fruit, wilted branch, growth rings, roots, canopy | Replaces soul, warband, dispatch, ministry. Names below use the proposal as a placeholder |
| Look | Studio Ghibli, tiny enforced token set | The existing `bark` and `leaf` palette is a possible starting point, not a commitment |
| Old product | rewritten, not retired | See "Preserve before deleting" |

## Keep (the concept survives; the code is rewritten)

| Item | Where today | Why it stays | Becomes |
|---|---|---|---|
| Event log as source of truth, projections written in the same transaction, rebuildable | `core/eventLog.ts`, `projections.ts` | It is the right shape for an audit trail | **Growth rings** |
| Idempotent append via a unique `(type, message_id)` index | `core/db.ts` | Makes replays safe after a crash | same, per run and stage |
| Subscribers fire only after the outermost transaction commits | `eventLog.ts` | Prevents the UI from seeing events that roll back | same |
| Pull-based coordinator: translate, commit, then ack | `core/backend/coordinator.ts` | Correct crash behaviour, and the README already documents the traps | Scheduler and worker supervision |
| `reconcile` on boot: resume or mark dead, never lose a run | `coordinator.ts` | Matches the handoff's "resume or wilt, never lost" | same |
| A missing `done` never proves death; only liveness `exited` does | README, `coordinator.ts` | A hard-won rule | same |
| Concurrency cap error (`GroupLimitError`) | `coordinator.ts` | Seed of the global, per-repo and per-provider caps | Scheduler limits |
| Port and fake pattern (`WorkerBackend`, `fakeBackend`) | `core/backend/` | Tests and demo mode without real agents | **Agent adapter** trait plus a fake |
| Adapter rules: argv only, no shell, strict model-id pattern, per-OS spawn | `integrations/orca/` | Security and Windows lessons | Claude Code and command adapters |
| SSE stream with `Last-Event-ID` resume | `daemon/routes/events.ts`, `web/api/live.ts` | The UI needs live updates that survive reconnects | Canopy live feed |
| Bearer token (constant-time compare), degraded mode, `/health` | `daemon/daemon.ts` | Cheap and correct | same |
| Demo mode: fake backend, in-memory DB, scripted data | `daemon/demo.ts`, `demoData.ts` | Lets the UI be built and screenshotted with no agents | Keep as a first-class mode |
| Contract tests: every API response validated against the shared schema | `daemon/contract.test.ts` | The same guarantee the handoff wants | Replaced by generated types plus a compile-time check |
| CI shape: lint, typecheck, test on Linux and Windows | `.github/workflows/ci.yml` | Matches the handoff's "checks are the product" | Cargo clippy with warnings as errors, plus UI checks |
| Overview, Inbox ("waiting on you"), Events pages | `web/pages/` | Still needed; they become the queue, human-merge and decision-log views | Canopy pages |
| Sparkline, `ui.tsx`, API client, live provider | `web/components/`, `web/api/` | Small, reusable patterns | Port into the new UI |

## Port (same job, different shape)

| Today | Becomes | What changes |
|---|---|---|
| `WorkerBackend` (mailbox, groups, tasks, batch-token acks) | `AgentAdapter`: `detect`, `prepare workspace`, `run`, `collect transcript and usage` | The new adapter runs one CLI per branch in a worktree. No Orca mailbox. Keep the poll and ack idea only if a backend needs it |
| `Magicules` (display-only budget, "no enforcement anywhere") | **Ledger** with real budgets, a kill switch, and cost per merged PR | Today it is cosmetic |
| `question.*` and `escalation.*` events | A stage "stop the line" outcome (triage, repro, fixer can each decline) | Same human-in-the-loop idea, defined per stage |
| `dispatch` (created, started, settled) | **Seed** and **branch** lifecycle | Gains `done_when`, autonomy level and a base ref |
| `omp` as the default worker | Claude Code headless first, plus a generic command adapter | The README says "never `claude` directly". The handoff reverses that, so the owner should confirm |
| Soul memory and XP projections | Per-run decision log and metrics (revert rate, first-try pass rate) | Different facts, same projection mechanism |
| `kv` table (adapter state) | Keep as an internal table | Unchanged in purpose |

## Drop (not part of the new product)

- **Souls, species, ministries, ranks, offices, XP, levels, mentors, evolution forms** (`rules.ts`, `progression.ts`, `souls` and `xp_ledger` tables, ~25 event types).
- **Warbands and foremen** (`warbands`, `warband_members`, foreman bonus).
- **The memory system**: four layers, FTS5 search, top-k injection, Markdown view and reflection (`core/memory/`).
- **Skill measurement and evolution** (Analyze, Evolve, promotion gate, `SkillStore`, `skill_*` and `proficiency` tables, `benchAgent`, `ompRewriter`, the `GrimoireLab` integration). grimoire-lab is now the *pilot workload*, not a dependency, so the `@grimoire/core` tarballs and the "never `pnpm add @grimoire/core`" warning go away.
- **The Orca adapter** (`integrations/orca/`) and its terminal and run quirks. Only the lessons survive, in the "Keep" table.
- **Pages**: Souls, Soul, Skills, Warbands.
- **The TypeScript daemon and core as running code**, once the Rust daemon reaches parity on Phase 1.

## Preserve before deleting

The owner has said the old product is being rewritten, not retired. Before any deletion:

1. Tag the last TypeScript commit (suggested `legacy-ts-v0`) so skill evolution and the soul mechanics stay recoverable.
2. Keep `docs/responses/grimoire-lab-council-response.md` for now. It records decisions about grimoire-lab that still matter for the pilot.
3. Do the removal as a separate, reviewable change after Phase 1 works, not during Phase 0.

## Risks and open items

- **Subscription limits** decide the real concurrency ceiling. The handoff's open question stands; nothing in the current code measures it.
- **`claude` versus `omp`**: the existing README forbids driving `claude` directly. Confirm the new rule before the adapter is designed.
- **Generator choice** (ts-rs or specta) is unmade. Check which is maintained when Phase 1 starts.
- **Windows**: current CI covers it. Decide whether the Rust daemon keeps that promise.
- **The existing visual language** (bark, leaf, heart colours, Inter) is functional and warm but is not the Ghibli direction. Treat it as a reference, not a base.

## Architecture diagram

The target architecture is in [`architecture.html`](architecture.html), a self-contained page that opens in any browser. Its source is [`architecture.archify.json`](architecture.archify.json); see [`archify.md`](archify.md) for how to rebuild it. It draws the handoff's section 4 with the placeholder names above, including the scheduler's caps and locks, the SQLite state, and every stop-the-line path.

Phase 0 is done only when the owner has confirmed both this list and the diagram.
