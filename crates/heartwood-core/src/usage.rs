use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
}

impl Usage {
    /// Adds another call's usage. Cost stays unknown only while no call has reported one.
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(other.cache_creation_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.duration_ms = self.duration_ms.saturating_add(other.duration_ms);
        self.cost_usd = match (self.cost_usd, other.cost_usd) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(cost: Option<f64>) -> Usage {
        Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_creation_tokens: 3,
            cache_read_tokens: 4,
            cost_usd: cost,
            duration_ms: 5,
        }
    }

    #[test]
    fn add_sums_every_counter() {
        let mut total = usage(Some(0.5));
        total.add(&usage(Some(0.25)));
        assert_eq!(total.input_tokens, 2);
        assert_eq!(total.output_tokens, 4);
        assert_eq!(total.cache_creation_tokens, 6);
        assert_eq!(total.cache_read_tokens, 8);
        assert_eq!(total.duration_ms, 10);
        assert_eq!(total.cost_usd, Some(0.75));
    }

    #[test]
    fn counters_saturate_instead_of_overflowing_on_hostile_input() {
        let mut total = usage(None);
        total.duration_ms = u64::MAX;
        total.add(&usage(None));
        assert_eq!(total.duration_ms, u64::MAX);
    }

    #[test]
    fn cost_is_unknown_only_when_no_call_reported_one() {
        let mut total = usage(None);
        total.add(&usage(None));
        assert_eq!(total.cost_usd, None);
        total.add(&usage(Some(0.1)));
        assert_eq!(total.cost_usd, Some(0.1));
    }
}
