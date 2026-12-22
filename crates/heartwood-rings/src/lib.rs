//! Growth rings: the append-only record of every run. What happened, when, and what it cost.
//! Everything else (the report, later the UI) is worked out from it.

mod report;
mod store;

use heartwood_core::{AgentChoice, Before, Finding, Seed, Usage, Verdict};
use serde::{Deserialize, Serialize};

pub use report::{Report, RunSummary};
pub use store::{Recorder, Ring, RingError, RingStore};

/// One check's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    pub name: String,
    pub before: Before,
    pub passed: bool,
    /// How it ended, in words.
    pub outcome: String,
    pub duration_ms: u64,
    /// The end of its output, kept when it did not pass.
    #[serde(default)]
    pub output: String,
}

/// What can happen to a run. Old rings must still read, in here and in the types used here: a new
/// field needs `#[serde(default)]`, and a field or variant is never removed or renamed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// The run started with this seed.
    Planted { seed: Seed },
    /// The checks ran on the untouched repository. A problem means the agent was never started.
    Tried {
        checks: Vec<CheckRecord>,
        problem: Option<String>,
    },
    /// An agent run is about to begin. From here on it may cost something.
    Started {
        attempt: u32,
        adapter: String,
        agent: AgentChoice,
    },
    /// That agent run ended. `usage` is missing when the agent never reported back.
    Attempted {
        attempt: u32,
        usage: Option<Usage>,
        /// Whether the agent program started at all.
        #[serde(default = "yes")]
        ran: bool,
        /// Why it stopped early or failed, if it did.
        stopped: Option<String>,
        /// The agent's own account: a claim, not evidence.
        notes: String,
    },
    /// The checks ran on the agent's work.
    Checked {
        attempt: u32,
        checks: Vec<CheckRecord>,
        files: Vec<String>,
    },
    /// The work passed and is committed on this branch. It is about to be pushed.
    Committed { branch: String, commit: String },
    /// Another agent gave its opinion on the committed work.
    Verified {
        adapter: String,
        agent: AgentChoice,
        verdict: Verdict,
        /// Why there is no verdict, if there is none.
        reason: String,
        findings: Vec<Finding>,
        usage: Option<Usage>,
    },
    /// The pull request exists, opened by the run or by hand from its branch.
    Opened { pr: String },
    /// The run ended.
    Finished { outcome: String, detail: String },
    /// Seen on the forge later. `at_ms` is when it happened there, not when it was noticed. `base`
    /// is the branch it went into, which may not be the one the seed named.
    Merged {
        at_ms: i64,
        commit: String,
        #[serde(default)]
        base: Option<String>,
    },
    /// The pull request was closed without merging.
    Closed { at_ms: i64 },
    /// It was closed, and is open again.
    Reopened,
    /// The merged change was undone.
    Reverted { at_ms: i64, commit: String },
}

/// What a ring from before `ran` existed means.
fn yes() -> bool {
    true
}
