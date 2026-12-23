//! Pure reconnect policy: exponential backoff schedule + refused-rejoin
//! retry rules (issue 006; MASTER_PLAN §4 "Sleep/hibernate").
//!
//! No I/O, no WinAPI: the net thread consumes this; the UI thread never
//! sees the schedule. Contract: PROTOCOL.md "Reliability" (re-HELLO on
//! resync/rejoin) and the server's sweep semantics (HB timeout 15 s +
//! 5 s sweep: a stale binding from an OLD source address survives up to
//! ~20 s, so a re-HELLO from a new address can be REFUSED until it is
//! swept).

use std::time::Duration;

use tonaria_protocol::types::{REFUSED_NICK_TAKEN, REFUSED_ROOM_FULL};

/// Backoff bounds (ms): 1 s doubling up to the 30 s cap (issue 006).
const BACKOFF_START_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 30_000;

/// Max re-HELLO retries per refusal episode, then the refusal is terminal.
/// Six attempts on the 1/2/4/8/16/30 s schedule span ~61 s total, covering
/// the <= 20 s sweep window with margin for a full room that takes longer
/// to free a seat.
pub const REFUSAL_MAX_RETRIES: u32 = 6;

/// True when a REFUSED reason is worth retrying: nick taken / room full
/// are transient room state (the sweep frees our own old binding; a
/// leaving member frees a seat). Bad room (1) and version mismatch (2)
/// are permanent — retrying them only hammers the relay.
pub fn refusal_retryable(reason: u8) -> bool {
    matches!(reason, REFUSED_NICK_TAKEN | REFUSED_ROOM_FULL)
}

/// Exponential backoff schedule: `BACKOFF_START_MS * 2^attempt`, capped at
/// `BACKOFF_MAX_MS`; resets on JOINED. Deterministic (no jitter): rooms
/// cap at 16 members, so there is no reconnect thundering herd, and a
/// pure schedule keeps the unit tests exact.
#[derive(Debug, Clone, Copy, Default)]
pub struct Backoff {
    attempt: u32,
}

impl Backoff {
    pub fn new() -> Self {
        Self::default()
    }

    /// Delay for the current attempt; advances the schedule.
    pub fn next_delay(&mut self) -> Duration {
        // attempt.min(20): the shift saturates well before u32 overflow;
        // the cap dominates from attempt 5 on.
        let scaled = BACKOFF_START_MS.saturating_mul(1u64 << self.attempt.min(20));
        self.attempt = self.attempt.saturating_add(1);
        Duration::from_millis(scaled.min(BACKOFF_MAX_MS))
    }

    /// Reset after a successful JOINED (session re-established).
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_cap_then_holds() {
        let mut backoff = Backoff::new();
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(4));
        assert_eq!(backoff.next_delay(), Duration::from_secs(8));
        assert_eq!(backoff.next_delay(), Duration::from_secs(16));
        // 32 s would exceed the cap: 30 s holds from attempt 5 on.
        assert_eq!(backoff.next_delay(), Duration::from_secs(30));
        assert_eq!(backoff.next_delay(), Duration::from_secs(30));
        // Far attempts stay capped (no overflow).
        for _ in 0..100 {
            assert_eq!(backoff.next_delay(), Duration::from_secs(30));
        }
    }

    #[test]
    fn backoff_reset_restarts_at_one_second() {
        let mut backoff = Backoff::new();
        for _ in 0..4 {
            backoff.next_delay();
        }
        backoff.reset(); // JOINED
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    }

    #[test]
    fn transient_refusals_are_retryable_permanent_are_not() {
        assert!(refusal_retryable(REFUSED_NICK_TAKEN));
        assert!(refusal_retryable(REFUSED_ROOM_FULL));
        // Unknown/invalid reasons: not retryable (never hammer on garbage).
        assert!(!refusal_retryable(
            tonaria_protocol::types::REFUSED_BAD_ROOM
        ));
        assert!(!refusal_retryable(tonaria_protocol::types::REFUSED_VERSION));
        assert!(!refusal_retryable(0));
        assert!(!refusal_retryable(255));
    }

    #[test]
    fn retry_cap_covers_the_sweep_window() {
        // The refusal schedule spans 1+2+4+8+16+30 = 61 s over six
        // attempts — far beyond the <= 20 s sweep window that frees our
        // own old binding (guards a silent constant change).
        let mut backoff = Backoff::new();
        let total: u64 = (0..REFUSAL_MAX_RETRIES)
            .map(|_| backoff.next_delay().as_secs())
            .sum();
        assert!(
            total >= 20,
            "retry budget {total}s must cover the sweep window"
        );
    }
}
