use std::collections::VecDeque;
use std::sync::Mutex;

use crate::{AdapterError, AgentAdapter, Detected, RunOutcome, RunRequest};

/// A scripted agent for tests and demo mode. Outcomes are returned in order; requests are recorded.
pub struct FakeAdapter {
    outcomes: Mutex<VecDeque<Result<RunOutcome, AdapterError>>>,
    requests: Mutex<Vec<RunRequest>>,
}

impl FakeAdapter {
    pub fn new(outcomes: impl IntoIterator<Item = Result<RunOutcome, AdapterError>>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<RunRequest> {
        self.requests.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

impl AgentAdapter for FakeAdapter {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn detect(&self) -> Result<Detected, AdapterError> {
        Ok(Detected {
            version: "fake".into(),
        })
    }

    fn run(&self, request: &RunRequest) -> Result<RunOutcome, AdapterError> {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push(request.clone());
        }
        self.outcomes
            .lock()
            .ok()
            .and_then(|mut outcomes| outcomes.pop_front())
            .unwrap_or_else(|| {
                Err(AdapterError::Parse(
                    "the fake adapter has no more scripted outcomes".into(),
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use heartwood_core::Usage;

    use super::*;
    use crate::RunStatus;

    fn request() -> RunRequest {
        RunRequest {
            prompt: "p".into(),
            workdir: PathBuf::from("/w"),
            model: None,
            effort: None,
            max_turns: None,
            max_cost_usd: None,
        }
    }

    fn done() -> RunOutcome {
        RunOutcome {
            status: RunStatus::Completed,
            final_message: "ok".into(),
            usage: Usage::default(),
            session_id: None,
        }
    }

    #[test]
    fn returns_scripted_outcomes_in_order_and_records_requests() {
        let fake = FakeAdapter::new([Ok(done()), Err(AdapterError::Parse("x".into()))]);
        assert!(fake.run(&request()).is_ok());
        assert!(fake.run(&request()).is_err());
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn running_out_of_script_is_an_error_not_a_panic() {
        let fake = FakeAdapter::new([]);
        assert!(matches!(fake.run(&request()), Err(AdapterError::Parse(_))));
    }
}
