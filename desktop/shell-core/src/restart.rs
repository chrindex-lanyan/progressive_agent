//! Bounded Core crash-restart policy: 1s, 2s, 4s, then give up.

use std::time::Duration;

const DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

#[derive(Debug)]
pub struct RestartBudget {
    failures: usize,
    max_failures: usize,
}

impl RestartBudget {
    pub fn new(max_failures: usize) -> Self {
        Self {
            failures: 0,
            max_failures,
        }
    }

    /// Return the delay before the next attempt, or `None` when the budget is
    /// exhausted. Each call consumes one restart.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.failures >= self.max_failures {
            return None;
        }
        let delay = DELAYS
            .get(self.failures)
            .copied()
            .unwrap_or(*DELAYS.last().expect("delays are not empty"));
        self.failures += 1;
        Some(delay)
    }

    pub fn reset(&mut self) {
        self.failures = 0;
    }

    pub fn failures(&self) -> usize {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_are_exponential_and_bounded() {
        let mut budget = RestartBudget::new(3);
        assert_eq!(budget.next_delay(), Some(Duration::from_secs(1)));
        assert_eq!(budget.next_delay(), Some(Duration::from_secs(2)));
        assert_eq!(budget.next_delay(), Some(Duration::from_secs(4)));
        assert_eq!(budget.next_delay(), None);
        assert_eq!(budget.failures(), 3);
    }

    #[test]
    fn zero_restarts_never_retry() {
        let mut budget = RestartBudget::new(0);
        assert_eq!(budget.next_delay(), None);
    }

    #[test]
    fn reset_restores_the_budget() {
        let mut budget = RestartBudget::new(1);
        assert!(budget.next_delay().is_some());
        assert!(budget.next_delay().is_none());
        budget.reset();
        assert!(budget.next_delay().is_some());
    }
}
