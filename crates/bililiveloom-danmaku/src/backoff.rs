// BiliLiveLoom danmaku engine — independent implementation.
//
// Reconnect backoff concepts follow biliup's danmaku client
// (https://github.com/biliup/biliup), dual-licensed MIT OR Apache-2.0.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Bounded exponential reconnect backoff with an optional retry budget.

use crate::config::RetryPolicy;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Stateful reconnect scheduler. One instance lives for a whole recording
/// session; it is reset after a successful authentication so only consecutive
/// failures grow the delay.
#[derive(Debug)]
pub(crate) struct ReconnectBackoff {
    policy: RetryPolicy,
    failures: u32,
    /// xorshift64* state for non-cryptographic jitter. Zero is replaced by a
    /// fixed non-zero seed before use.
    rng_state: u64,
}

impl ReconnectBackoff {
    pub(crate) fn new(policy: RetryPolicy) -> Self {
        debug_assert!(policy.validate().is_ok());
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self {
            policy,
            failures: 0,
            rng_state: seed ^ 0xA5A5_5A5A_F0F0_0F0F | 1,
        }
    }

    #[cfg(test)]
    fn with_seed(policy: RetryPolicy, seed: u64) -> Self {
        Self {
            policy,
            failures: 0,
            rng_state: seed | 1,
        }
    }

    /// Forget consecutive failures after a connection was authenticated.
    pub(crate) fn reset(&mut self) {
        self.failures = 0;
    }

    /// Number of consecutive failed attempts since the last reset.
    #[cfg(test)]
    pub(crate) fn consecutive_failures(&self) -> u32 {
        self.failures
    }

    /// Record one failed attempt. Returns the delay before the next attempt,
    /// or `None` when `max_retries` has been consumed. A zero-retry policy
    /// therefore returns `None` on its first failure; `Some(1)` allows one
    /// retry, and so on.
    pub(crate) fn next_delay(&mut self) -> Option<Duration> {
        self.failures = self.failures.saturating_add(1);
        if let Some(max_retries) = self.policy.max_retries
            && self.failures > max_retries
        {
            return None;
        }
        Some(self.delay_for(self.failures))
    }

    fn delay_for(&mut self, failures: u32) -> Duration {
        let initial = self.policy.initial_backoff.as_secs_f64();
        let max = self.policy.max_backoff.as_secs_f64();
        // Cap the exponent: the multiplier is >= 1.0, so by then the result is
        // already far above any sane max_backoff and will be clamped anyway.
        // Capping also avoids pathological `powi` work for huge failure counts.
        let exponent = failures.saturating_sub(1).min(1024) as i32;
        let mut base = initial * self.policy.multiplier.powi(exponent);
        if !base.is_finite() || base > max {
            base = max;
        }
        if base < 0.0 {
            base = 0.0;
        }
        let mut delay = base;
        if self.policy.jitter > 0.0 {
            // Additive jitter in [0, jitter * base): the delay never drops
            // below the deterministic backoff and is capped by max_backoff.
            delay *= 1.0 + self.policy.jitter * self.next_unit_f64();
        }
        // `max`, `jitter` and the multiplier are validated, so this is finite
        // and non-negative; the clamp only protects against floating rounding.
        let delay = delay.clamp(0.0, max);
        Duration::from_secs_f64(delay)
    }

    /// Uniform random value in `[0, 1)` from xorshift64*.
    fn next_unit_f64(&mut self) -> f64 {
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        let bits = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((bits >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(max_retries: Option<u32>) -> RetryPolicy {
        RetryPolicy {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(500),
            multiplier: 2.0,
            jitter: 0.0,
            max_retries,
        }
    }

    #[test]
    fn deterministic_backoff_grows_to_the_cap_and_stays_there() {
        let mut backoff = ReconnectBackoff::with_seed(policy(None), 7);
        let delays: Vec<Duration> = (0..7).map(|_| backoff.next_delay().unwrap()).collect();
        assert_eq!(
            delays,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(500),
                Duration::from_millis(500),
                Duration::from_millis(500),
                Duration::from_millis(500),
            ]
        );
        assert_eq!(backoff.consecutive_failures(), 7);
    }

    #[test]
    fn reset_after_a_successful_connection_restarts_the_sequence() {
        let mut backoff = ReconnectBackoff::with_seed(policy(None), 11);
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(100)));
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(200)));
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(400)));
        backoff.reset();
        assert_eq!(backoff.consecutive_failures(), 0);
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(100)));
    }

    #[test]
    fn retry_budget_counts_consecutive_failures() {
        // max_retries = 0: the first failure is already final.
        let mut none_allowed = ReconnectBackoff::with_seed(policy(Some(0)), 1);
        assert_eq!(none_allowed.next_delay(), None);
        assert_eq!(none_allowed.consecutive_failures(), 1);
        assert_eq!(none_allowed.next_delay(), None);

        // max_retries = 2: two retries, then give up on the third failure.
        let mut two_retries = ReconnectBackoff::with_seed(policy(Some(2)), 1);
        assert_eq!(two_retries.next_delay(), Some(Duration::from_millis(100)));
        assert_eq!(two_retries.next_delay(), Some(Duration::from_millis(200)));
        assert_eq!(two_retries.next_delay(), None);
        assert_eq!(two_retries.consecutive_failures(), 3);

        // A success in between restores the full budget.
        two_retries.reset();
        assert_eq!(two_retries.next_delay(), Some(Duration::from_millis(100)));
    }

    #[test]
    fn jitter_lifts_delays_within_the_documented_bounds() {
        let policy = RetryPolicy {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(500),
            multiplier: 2.0,
            jitter: 0.5,
            max_retries: None,
        };
        let mut backoff = ReconnectBackoff::with_seed(policy, 0xDEAD_BEEF);
        let bases: [f64; 5] = [100.0, 200.0, 400.0, 500.0, 500.0];
        for base in bases {
            let delay = backoff.next_delay().unwrap().as_secs_f64() * 1000.0;
            let upper = (base * 1.5).min(500.0);
            assert!(
                delay >= base - 1e-6 && delay <= upper + 1e-6,
                "delay {delay} ms outside [{base}, {upper}] ms"
            );
        }
    }

    #[test]
    fn jitter_is_actually_applied() {
        let policy = RetryPolicy {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(10),
            multiplier: 1.0,
            jitter: 1.0,
            max_retries: None,
        };
        let mut backoff = ReconnectBackoff::with_seed(policy, 0x1234_5678_9ABC_DEF0);
        let delays: Vec<Duration> = (0..8).map(|_| backoff.next_delay().unwrap()).collect();
        assert!(delays.iter().any(|delay| *delay > Duration::from_millis(100)));
        assert!(delays.iter().any(|delay| *delay < Duration::from_millis(200)));
        assert!(delays.iter().all(|delay| *delay <= Duration::from_secs(10)));
    }

    #[test]
    fn huge_growth_and_large_failure_counts_do_not_overflow() {
        let policy = RetryPolicy {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            multiplier: 1000.0,
            jitter: 0.0,
            max_retries: None,
        };
        let mut backoff = ReconnectBackoff::with_seed(policy, 1);
        assert_eq!(backoff.next_delay(), Some(Duration::from_secs(1)));
        assert_eq!(backoff.next_delay(), Some(Duration::from_secs(30)));
        for _ in 0..2_000 {
            assert_eq!(backoff.next_delay(), Some(Duration::from_secs(30)));
        }
        assert_eq!(backoff.consecutive_failures(), 2_002);
    }

    #[test]
    fn saturating_policy_never_returns_more_than_the_cap() {
        let policy = RetryPolicy {
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_millis(250),
            multiplier: 1.5,
            jitter: 1.0,
            max_retries: None,
        };
        let mut backoff = ReconnectBackoff::with_seed(policy, 99);
        for _ in 0..100 {
            let delay = backoff.next_delay().unwrap();
            assert!(delay >= Duration::from_millis(250));
            assert!(delay <= Duration::from_millis(250));
        }
    }
}
