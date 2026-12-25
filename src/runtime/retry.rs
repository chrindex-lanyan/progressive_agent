//! Shared bounded retry policy for every provider call path.
//!
//! The provider layer owns one HTTP attempt. Runtime callers decide whether to
//! replay the same frozen request, and every retry is a fresh admitted request
//! with the same cancellation semantics.

use super::*;
use crate::providers::chat::{ProviderError, RetryPolicy};

pub(super) const RETRY_BASE_DELAY_MS: u64 = 500;
pub(super) const RETRY_MAX_DELAY_MS: u64 = 30_000;
pub(super) const RETRY_MAX_WAIT_MS: u64 = 60_000;

/// Delay before the next attempt after `attempt` (0-based) failed.
/// 500ms, 1s, 2s, 4s, 8s, 16s, then capped at 30s.
pub(super) fn retry_backoff(attempt: u32) -> Duration {
    let exponent = attempt.min(10);
    let millis = RETRY_BASE_DELAY_MS
        .saturating_mul(1u64 << exponent)
        .min(RETRY_MAX_DELAY_MS);
    Duration::from_millis(millis)
}

fn jitter_millis(span_ms: u64) -> u64 {
    if span_ms == 0 {
        return 0;
    }
    let sample = Uuid::new_v4().as_u128();
    (sample % u128::from(span_ms.saturating_add(1))) as u64
}

/// Compute the concrete wait duration for a retry attempt, honoring any
/// upstream `Retry-After` hint and adding bounded jitter so concurrent
/// subagents do not retry in lockstep against rate-limited gateways.
pub(super) fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    let base_ms = retry_backoff(attempt).as_millis() as u64;
    let hint_ms = retry_after.map(|d| d.as_millis() as u64).unwrap_or(0);
    let wait_ms = if hint_ms > base_ms {
        hint_ms.saturating_add(jitter_millis(500))
    } else {
        base_ms.saturating_add(jitter_millis(base_ms / 2))
    };
    Duration::from_millis(wait_ms.min(RETRY_MAX_WAIT_MS))
}

/// Apply `RetryPolicy` to the configured attempt budget. `Once` consumes its
/// one safe protocol recovery only when another attempt is actually available.
pub(super) fn should_retry_provider(
    error: &ProviderError,
    attempt: u32,
    attempts: u32,
    protocol_retry_used: &mut bool,
    empty_replies: &mut u32,
    empty_reply_limit: u32,
) -> bool {
    match error.retry_policy() {
        RetryPolicy::Never => false,
        RetryPolicy::Bounded => attempt.saturating_add(1) < attempts,
        RetryPolicy::Empty => {
            *empty_replies += 1;
            *empty_replies < empty_reply_limit && attempt.saturating_add(1) < attempts
        }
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
    retry_after: Option<Duration>,
) -> Result<(), RpcError> {
    let delay = retry_delay(attempt, retry_after);
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(problem("retry cancelled")),
        _ = tokio::time::sleep(delay) => Ok(()),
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

    #[test]
    fn retry_delay_adds_bounded_jitter_and_honors_retry_after() {
        for _ in 0..16 {
            let d = retry_delay(1, None);
            assert!(d >= Duration::from_millis(1_000));
            assert!(d <= Duration::from_millis(1_500));
            let hinted = retry_delay(0, Some(Duration::from_secs(12)));
            assert!(hinted >= Duration::from_secs(12));
            assert!(hinted <= Duration::from_millis(12_500));
            let clamped = retry_delay(0, Some(Duration::from_secs(300)));
            assert_eq!(clamped, Duration::from_millis(RETRY_MAX_WAIT_MS));
        }
    }
}
