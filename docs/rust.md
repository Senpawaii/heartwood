# Rust code rules

Checked by CI (`cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`).

| Rule | Why |
|---|---|
| `unsafe_code = "forbid"` | Nothing here needs it, and a compile error is cheaper than a review comment |
| clippy `all` and `pedantic` at warn, CI denies warnings | Pedantic catches the sloppy-but-compiling code agents tend to write. Three noisy lints are allowed in `Cargo.toml` (`module_name_repetitions`, `missing_errors_doc`, `must_use_candidate`) because they flag names and docs, not bugs |
| `unwrap_used` and `expect_used` at warn | Production code returns errors. `clippy.toml` allows both in tests |
| Seed and result types use `deny_unknown_fields` | A typo in a seed must fail loudly, not silently drop a check |
| Error messages name the fix | The agent that broke the rule sees the message at that moment, so the message is the guidance |

Crate boundaries are the dependency graph: `heartwood-core` depends on nothing internal, `heartwood-adapter` on core, `heartwood-daemon` on both. A crate that needs something from a later one fails to compile.

Live tests that spend subscription usage are `#[ignore]` and need `HEARTWOOD_LIVE=1`.
