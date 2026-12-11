//! Exponential backoff, in one place.
//!
//! Jobs, push delivery and the doctype-event outbox all wait
//! `base * multiplier^attempt`, capped at `max`, and jobs adds ±25% jitter.
//! This module owns that arithmetic; the callers own the deadlines and the
//! attempt budgets they persist.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One exponential-backoff schedule.
///
/// The jitter is applied *after* the cap, as jobs always did, so a jittered
/// delay may sit a quarter above `max`.
#[derive(Debug, Clone, PartialEq)]
pub struct Backoff {
    /// Delay before the first retry (`attempt == 0`).
    pub base: Duration,
    /// Cap on the delay before jitter.
    pub max: Duration,
    /// Growth factor per attempt. `2.0` doubles.
    pub multiplier: f64,
    /// Add ±25% of the delay.
    pub jitter: bool,
}

impl Backoff {
    /// How long to wait after `attempt` failures (`0` is the first wait).
    ///
    /// Random when [`Self::jitter`] is on; use [`Self::delay_with`] in a test
    /// that must pin the roll.
    #[must_use]
    pub fn delay(&self, attempt: u32) -> Duration {
        if self.jitter {
            self.delay_with(attempt, jitter_roll())
        } else {
            self.delay_with(attempt, 0.5)
        }
    }

    /// [`Self::delay`] with the jitter roll supplied instead of drawn.
    ///
    /// `jitter_roll` is clamped to `[0, 1]`: `0.5` is no jitter, `0` is −25%
    /// and `1` is +25%. The result is never negative.
    #[must_use]
    pub fn delay_with(&self, attempt: u32, jitter_roll: f64) -> Duration {
        let exponent = i32::try_from(attempt).unwrap_or(i32::MAX);
        let grown = self.base.as_secs_f64() * self.multiplier.powi(exponent);
        // A zero base times an infinite factor is NaN; a broken multiplier
        // must not panic the caller.
        let capped = if grown.is_nan() {
            0.0
        } else {
            grown.min(self.max.as_secs_f64())
        };
        if !self.jitter {
            return Duration::from_secs_f64(capped.max(0.0));
        }
        let roll = if jitter_roll.is_nan() {
            0.5
        } else {
            jitter_roll.clamp(0.0, 1.0)
        };
        let jittered = capped * (1.0 + (roll - 0.5) * 0.5);
        Duration::from_secs_f64(jittered.max(0.0))
    }
}

/// A pseudo-random roll in `[0, 1)` for the jitter.
///
/// No dependency: the clock and a process counter seed a `xorshift64*` step.
/// Backoff never needs cryptographic quality, only spread.
fn jitter_roll() -> f64 {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let mut state = nanos ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    let bits = state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
    #[allow(clippy::cast_precision_loss)]
    let roll = bits as f64 / (1_u64 << 53) as f64;
    roll
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backoff(jitter: bool) -> Backoff {
        Backoff {
            base: Duration::from_secs(60),
            max: Duration::from_secs(3600),
            multiplier: 2.0,
            jitter,
        }
    }

    #[test]
    fn attempt_zero_is_the_base() {
        assert_eq!(backoff(false).delay(0), Duration::from_secs(60));
        assert_eq!(backoff(true).delay_with(0, 0.5), Duration::from_secs(60));
    }

    #[test]
    fn each_attempt_multiplies_the_base() {
        let b = backoff(false);
        assert_eq!(b.delay(1), Duration::from_secs(120));
        assert_eq!(b.delay(2), Duration::from_secs(240));
        assert_eq!(b.delay(5), Duration::from_secs(1920));
    }

    #[test]
    fn the_delay_is_capped_at_max() {
        let b = backoff(false);
        assert_eq!(b.delay(10), Duration::from_secs(3600));
        assert_eq!(b.delay(u32::MAX), Duration::from_secs(3600));
    }

    #[test]
    fn jitter_stays_within_a_quarter_of_the_delay() {
        let jittered = backoff(true);
        let plain = backoff(false).delay(3);
        let low = plain.as_secs_f64() * 0.75;
        let high = plain.as_secs_f64() * 1.25;
        for roll in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let delay = jittered.delay_with(3, roll).as_secs_f64();
            assert!(delay >= low && delay <= high, "roll {roll}: {delay}");
        }
        assert_eq!(jittered.delay_with(3, 0.5), plain);
        assert_eq!(jittered.delay_with(3, 0.0), Duration::from_secs_f64(low));
        assert_eq!(jittered.delay_with(3, 1.0), Duration::from_secs_f64(high));
    }

    #[test]
    fn a_clamped_roll_is_honoured() {
        let b = backoff(true);
        assert_eq!(b.delay_with(0, -5.0), b.delay_with(0, 0.0));
        assert_eq!(b.delay_with(0, 5.0), b.delay_with(0, 1.0));
        assert_eq!(b.delay_with(0, f64::NAN), b.delay_with(0, 0.5));
    }

    #[test]
    fn jitter_never_produces_a_negative_delay() {
        let b = Backoff {
            base: Duration::ZERO,
            max: Duration::from_secs(1),
            multiplier: 2.0,
            jitter: true,
        };
        assert_eq!(b.delay(0), Duration::ZERO);
        assert_eq!(b.delay_with(3, 0.0), Duration::ZERO);
    }
}
