use heartwood_adapter::{AgentAdapter, ClaudeCodeAdapter, RunRequest, RunStatus};
use heartwood_core::Effort;

/// Runs the real `claude` CLI once. Costs a few cents of subscription usage.
/// `HEARTWOOD_LIVE=1 cargo test -p heartwood-adapter --test live -- --ignored`
#[test]
#[ignore = "runs the real claude CLI"]
fn a_real_headless_run_completes_and_reports_usage() {
    assert!(
        std::env::var("HEARTWOOD_LIVE").is_ok(),
        "set HEARTWOOD_LIVE=1 to run this test"
    );
    let adapter = ClaudeCodeAdapter::default();
    let detected = adapter.detect().unwrap();
    assert!(!detected.version.is_empty());

    let outcome = adapter
        .run(&RunRequest {
            prompt: "Reply with exactly: ok".into(),
            workdir: std::env::temp_dir(),
            model: None,
            effort: Some(Effort::Low),
            max_turns: Some(1),
            max_cost_usd: Some(1.0),
        })
        .unwrap();

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(outcome.final_message.contains("ok"), "{outcome:?}");
    assert!(outcome.usage.output_tokens > 0);
    assert!(outcome.usage.cost_usd.is_some_and(|cost| cost > 0.0));
    assert!(outcome.session_id.is_some());
}
