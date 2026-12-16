//! Shared bounded retry policy for every provider call path.
//!
//! The provider layer owns one HTTP attempt. Runtime callers decide whether to
//! replay the same frozen request, and every retry is a fresh admitted request
//! with the same cancellation semantics.

use super::*;
use crate::providers::chat::{ProviderError, RetryPolicy};

pub(super) const RETRY_BASE_DELAY_MS: u64 = 500;
pub(super) const RETRY_MAX_DELAY_MS: u64 = 30_000;

/// Delay before the next attempt after `attempt` (0-based) failed.
/// 500ms, 1s, 2s, 4s, 8s, 16s, then capped at 30s.
pub(super) fn retry_backoff(attempt: u32) -> Duration {
    let exponent = attempt.min(10);
    let millis = RETRY_BASE_DELAY_MS
        .saturating_mul(1u64 << exponent)
        .min(RETRY_MAX_DELAY_MS);
    Duration::from_millis(millis)
}

/// Apply `RetryPolicy` to the configured attempt budget. `Once` consumes its
/// one safe protocol recovery only when another attempt is actually available.
pub(super) fn should_retry_provider(
    error: &ProviderError,
    attempt: u32,
    attempts: u32,
    protocol_retry_used: &mut bool,
) -> bool {
    match error.retry_policy() {
        RetryPolicy::Never => false,
        RetryPolicy::Bounded => attempt.saturating_add(1) < attempts,
        RetryPolicy::Once => {
            if *protocol_retry_used || attempt.saturating_add(1) >= attempts {
                false
            } else {
                *protocol_retry_used = true;
                true
            }
        }
    }
}

pub(super) async fn wait_retry_backoff(
    cancel: &CancellationToken,
    attempt: u32,
) -> Result<(), RpcError> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(problem("retry cancelled")),
        _ = tokio::time::sleep(retry_backoff(attempt)) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_retry_limit_is_five() {
        assert_eq!(RuntimeSettings::default().model_retry_limit, 5);
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        assert_eq!(retry_backoff(0), Duration::from_millis(500));
        assert_eq!(retry_backoff(1), Duration::from_millis(1_000));
        assert_eq!(retry_backoff(4), Duration::from_millis(8_000));
        assert_eq!(retry_backoff(5), Duration::from_millis(16_000));
        assert_eq!(retry_backoff(10), Duration::from_millis(30_000));
        assert_eq!(retry_backoff(64), Duration::from_millis(30_000));
    }
}
