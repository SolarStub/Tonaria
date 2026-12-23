//! AFK detection: idle time -> awake/asleep transitions (stage 4).
//!
//! Pure state machine; the WinAPI idle source (`GetLastInputInfo` +
//! `GetTickCount64`) lives in `win::input`. Zero hooks: `GetLastInputInfo` is
//! explicitly allowed (win-module rule 1; MASTER_PLAN conflict 1) and covers
//! mouse movement AND key presses in one call. The idle threshold is the
//! user-approved 1-minute pivot (2026-12-22, MASTER_PLAN stage-4 banner); it
//! stays a constant until stage-6 `config.toml` exists.

/// AFK threshold (ms): no mouse movement and no key presses for this long
/// counts as asleep. User decision 2026-12-22 (MASTER_PLAN stage-4 banner):
/// 1 minute.
pub const AFK_THRESHOLD_MS: u64 = 60_000;

/// Awake/asleep state of the local user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AfkState {
    /// Active within the threshold (the default at startup).
    #[default]
    Awake,
    /// Idle for at least [`AFK_THRESHOLD_MS`].
    Asleep,
}

/// A state change to broadcast as an AFK frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfkTransition {
    /// Crossed the threshold: now asleep.
    Slept,
    /// Movement resumed: awake again.
    Woke,
}

/// The local AFK machine: tracks the current state and emits a transition
/// only when the idle threshold is crossed in either direction (holding a
/// state emits nothing, so no repeated AFK frames while idle stays idle).
#[derive(Debug, Clone, Copy, Default)]
pub struct AfkMachine {
    state: AfkState,
}

impl AfkMachine {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when the local user counts as asleep.
    pub fn is_asleep(&self) -> bool {
        self.state == AfkState::Asleep
    }

    /// Feed the current idle time (ms since the last mouse/keyboard event).
    /// Returns a transition only on the edge (awake -> asleep or asleep ->
    /// awake).
    pub fn update(&mut self, idle_ms: u64) -> Option<AfkTransition> {
        let next = if idle_ms >= AFK_THRESHOLD_MS {
            AfkState::Asleep
        } else {
            AfkState::Awake
        };
        if next == self.state {
            return None;
        }
        self.state = next;
        Some(match next {
            AfkState::Asleep => AfkTransition::Slept,
            AfkState::Awake => AfkTransition::Woke,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Threshold boundary: strictly below stays awake, at/above sleeps.
    #[test]
    fn threshold_boundary() {
        let mut machine = AfkMachine::new();
        assert_eq!(machine.update(AFK_THRESHOLD_MS - 1), None);
        assert!(!machine.is_asleep());
        assert_eq!(machine.update(AFK_THRESHOLD_MS), Some(AfkTransition::Slept));
        assert!(machine.is_asleep());
    }

    /// Edges emit exactly once; holding a state is silent.
    #[test]
    fn edges_emit_once_and_hold_is_silent() {
        let mut machine = AfkMachine::new();
        assert_eq!(machine.update(120_000), Some(AfkTransition::Slept));
        assert_eq!(machine.update(180_000), None); // still idle: silent
        assert_eq!(machine.update(0), Some(AfkTransition::Woke));
        assert_eq!(machine.update(0), None); // still awake: silent
    }

    /// False-positive guard: brief idle spikes below the threshold never sleep.
    #[test]
    fn jitter_below_threshold_stays_awake() {
        let mut machine = AfkMachine::new();
        for idle in [0, 30_000, 59_999, 10_000, 45_000, 0] {
            assert_eq!(machine.update(idle), None);
        }
        assert!(!machine.is_asleep());
    }

    /// Startup while already idle: the first update falls asleep.
    #[test]
    fn already_idle_at_startup_sleeps() {
        let mut machine = AfkMachine::new();
        assert_eq!(machine.update(90_000), Some(AfkTransition::Slept));
        assert!(machine.is_asleep());
    }
}
