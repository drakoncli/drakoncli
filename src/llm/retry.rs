//! Retry policy for provider calls.
//!
//! Retries apply only to transient failures (429, 5xx, transport errors and
//! timeouts). Because a provider call has no side effects beyond the HTTP
//! request itself, retrying the whole turn is safe.

use std::time::Duration;

use super::error::GatewayError;

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl RetryPolicy {
    pub fn new(max_attempts: u32) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            base_delay: Duration::from_millis(400),
            max_delay: Duration::from_secs(8),
        }
    }

    /// Exponential backoff with jitter, capped at `max_delay`.
    ///
    /// Returns `None` once attempts are exhausted.
    pub fn delay_for(&self, attempt: u32) -> Option<Duration> {
        if attempt + 1 > self.max_attempts {
            return None;
        }
        let exp = attempt.min(5);
        let backoff = self.base_delay.saturating_mul(1u32 << exp);
        let capped = backoff.min(self.max_delay);
        // Deterministic jitter derived from the attempt number so retries are
        // reproducible in tests without pulling in a random source.
        let jitter = Duration::from_millis(((attempt as u64) * 137) % 150);
        Some(capped + jitter)
    }
}

/// Run an async operation, retrying transient gateway errors.
///
/// `factory` produces a fresh stream/request on each attempt; the previous
/// attempt's partial output is discarded.
pub async fn with_retries<T, F, Fut>(policy: RetryPolicy, mut factory: F) -> Result<T, GatewayError>
where
    F: FnMut() -> Fut + Send,
    Fut: std::future::Future<Output = Result<T, GatewayError>> + Send,
{
    let mut attempt = 0u32;
    loop {
        match factory().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !error.is_retryable() {
                    return Err(error);
                }
                let Some(delay) = policy.delay_for(attempt) else {
                    return Err(error);
                };
                tracing::warn!(
                    attempt = attempt + 1,
                    retry_in_ms = delay.as_millis() as u64,
                    error = %error,
                    "provider request failed, retrying"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[test]
    fn delays_grow_then_cap() {
        let policy = RetryPolicy::new(6);
        let first = policy.delay_for(0).expect("first delay");
        let second = policy.delay_for(1).expect("second delay");
        assert!(second > first);
        assert!(policy.delay_for(5).is_some());
        assert!(policy.delay_for(6).is_none());
    }

    #[tokio::test]
    async fn retries_until_success() {
        let attempts = AtomicU32::new(0);
        let result = with_retries(RetryPolicy::new(3), || {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Err(GatewayError::Timeout {
                        provider: "test".into(),
                        seconds: 1,
                    })
                } else {
                    Ok(42u32)
                }
            }
        })
        .await;

        assert_eq!(result.expect("retry succeeded"), 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn non_retryable_errors_fail_immediately() {
        let attempts = AtomicU32::new(0);
        let result = with_retries::<u32, _, _>(RetryPolicy::new(3), || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async {
                Err(GatewayError::Protocol {
                    provider: "test".into(),
                    message: "bad json".into(),
                })
            }
        })
        .await;

        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
