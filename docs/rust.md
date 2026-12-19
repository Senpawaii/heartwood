# Rust code rules

Checked by CI (`cargo fmt --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked --workspace`).

| Rule | Why |
|---|---|
| `unsafe_code = "forbid"` | Nothing here needs it, and a compile error is cheaper than a review comment |
| clippy `all` and `pedantic` at warn, CI denies warnings | Pedantic catches the sloppy-but-compiling code agents tend to write. Three noisy lints are allowed in `Cargo.toml` (`module_name_repetitions`, `missing_errors_doc`, `must_use_candidate`) because they flag names and docs, not bugs |
| `unwrap_used` and `expect_used` at warn | Production code returns errors. `clippy.toml` allows both in tests |
| Seed types use `deny_unknown_fields`; types that read another tool's output do not | A typo in a seed must fail loudly, not silently drop a check. A new field in the agent CLI's output must not break parsing |
| Error messages name the fix | The agent that broke the rule sees the message at that moment, so the message is the guidance |

Crate boundaries are the dependency graph: `heartwood-core` depends on nothing internal; `heartwood-proc` (bounded child processes: deadline, own process group, no orphans) on nothing internal; `heartwood-adapter` on core and proc; `heartwood-gate` (runs a seed's `done_when` checks) on core and proc; `heartwood-git` (shared clone, per-seed worktree and branch, commit, push; every git call is argv-only, no hooks, no `ext::`, no prompts, with a deadline) on proc; `heartwood-daemon` on core and gate (it will depend on the adapter once it runs agents). A crate that needs something from a later one fails to compile. Anything that runs a child process goes through `heartwood-proc`, so the timeout and cleanup rules exist once.

Live tests that spend subscription usage are `#[ignore]` and need `HEARTWOOD_LIVE=1`.
