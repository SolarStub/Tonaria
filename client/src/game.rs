//! Pure game / cursor-capture state machine and bottom-right parking layout (issue 012).
//!
//! Zero WinAPI: consumes raw platform signals polled by `win::input` and produces
//! debounced `(in_game, captured)` flags for `POS.flags`, plus deterministic
//! bottom-right parking slot coordinates on the primary monitor.

use crate::membrane::Rect;

/// Continuous capture duration (ms) required before parking the cursor.
pub const CAPTURE_ENTER_MS: u64 = 400;
/// Continuous uncaptured duration (ms) required before un-parking the cursor.
pub const CAPTURE_EXIT_MS: u64 = 350;
/// Cursor movement distance (px) while visible that immediately un-parks
/// (snappy return when opening a pause menu or inventory).
pub const CAPTURE_EXIT_MOVE_PX: f32 = 30.0;
/// Maximum input idle time (ms) for fullscreen hidden-cursor heuristic (avoids
/// false-positive parking during fullscreen video playback where the cursor
/// auto-hides after several seconds of inactivity).
pub const FULLSCREEN_ACTIVE_INPUT_MAX_MS: u64 = 2500;

/// Parking bay layout constants (primary monitor bottom-right, above taskbar).
const PARK_RIGHT_MARGIN_PX: f32 = 42.0;
const PARK_BOTTOM_MARGIN_PX: f32 = 72.0;
const PARK_SLOT_STEP_PX: f32 = 64.0;

/// Raw foreground + cursor-capture signals polled from Win32 (zero hooks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawGameSignals {
    /// Foreground window handle (`0` if unavailable).
    pub foreground_hwnd: isize,
    /// Foreground window covers its entire monitor (fullscreen / borderless).
    pub foreground_fullscreen: bool,
    /// OS cursor is currently hidden (`CURSOR_SHOWING == 0`).
    pub cursor_hidden: bool,
    /// `GetClipCursor` rect is tightly constrained (<= 64x64 px, e.g. FPS center lock).
    pub cursor_clipped_tight: bool,
    /// `GetClipCursor` rect is strictly smaller than the virtual desktop.
    pub cursor_clipped_to_window: bool,
}

/// Debounced game state for the local user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GameStatus {
    /// Foreground window is an identified game (persists while in game menus/pause).
    pub in_game: bool,
    /// Cursor is currently captured by the game (triggers corner parking).
    pub captured: bool,
}

/// Stateful hysteresis filter turning [`RawGameSignals`] into [`GameStatus`].
#[derive(Debug, Default)]
pub struct GameStateMachine {
    status: GameStatus,
    /// Foreground HWND that triggered capture; keeps `in_game = true` while
    /// the player stays in that game's pause menu or inventory.
    active_game_hwnd: Option<isize>,
    /// Start timestamp (ms) of the current continuous `raw_captured` streak.
    capture_since_ms: Option<u64>,
    /// Start timestamp (ms) of the current continuous `!raw_captured` streak.
    release_since_ms: Option<u64>,
    /// Cursor position when the cursor became visible during capture release.
    release_anchor: Option<(i32, i32)>,
}

impl GameStateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn status(&self) -> GameStatus {
        self.status
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Advance the state machine with the latest polled signals.
    pub fn update(
        &mut self,
        now_ms: u64,
        signals: RawGameSignals,
        idle_ms: u64,
        cursor_pos: (i32, i32),
    ) -> GameStatus {
        // Clear remembered game window on Alt+Tab to a different window.
        if let Some(game_hwnd) = self.active_game_hwnd {
            if signals.foreground_hwnd == 0 || signals.foreground_hwnd != game_hwnd {
                self.active_game_hwnd = None;
            }
        }

        let raw_captured = signals.cursor_clipped_tight
            || (signals.cursor_hidden && signals.cursor_clipped_to_window)
            || (signals.cursor_hidden
                && signals.foreground_fullscreen
                && idle_ms < FULLSCREEN_ACTIVE_INPUT_MAX_MS);

        if raw_captured {
            self.release_since_ms = None;
            self.release_anchor = None;
            let since = *self.capture_since_ms.get_or_insert(now_ms);
            if !self.status.captured && now_ms.saturating_sub(since) >= CAPTURE_ENTER_MS {
                self.status.captured = true;
                if signals.foreground_hwnd != 0 {
                    self.active_game_hwnd = Some(signals.foreground_hwnd);
                }
            }
        } else {
            self.capture_since_ms = None;
            if self.status.captured {
                let since = *self.release_since_ms.get_or_insert(now_ms);
                let moved_far = if !signals.cursor_hidden {
                    let (ax, ay) = *self.release_anchor.get_or_insert(cursor_pos);
                    let dx = (cursor_pos.0 - ax) as f32;
                    let dy = (cursor_pos.1 - ay) as f32;
                    dx.hypot(dy) >= CAPTURE_EXIT_MOVE_PX
                } else {
                    false
                };
                if moved_far || now_ms.saturating_sub(since) >= CAPTURE_EXIT_MS {
                    self.status.captured = false;
                    self.release_since_ms = None;
                    self.release_anchor = None;
                }
            }
        }

        self.status.in_game = self.status.captured
            || (self.active_game_hwnd.is_some()
                && signals.foreground_hwnd != 0
                && Some(signals.foreground_hwnd) == self.active_game_hwnd);
        self.status
    }
}

/// Compute the bottom-right parking slot position on the primary monitor for
/// `slot_index` (0 = rightmost, growing leftward; clamped inside `primary`).
pub fn parking_slot_pos(primary: Rect, slot_index: usize) -> (f32, f32) {
    let min_x = primary.left as f32 + 24.0;
    let max_x = (primary.right as f32 - PARK_RIGHT_MARGIN_PX).max(min_x);
    let x = (max_x - slot_index as f32 * PARK_SLOT_STEP_PX).max(min_x);
    let min_y = primary.top as f32 + 24.0;
    let y = (primary.bottom as f32 - PARK_BOTTOM_MARGIN_PX).max(min_y);
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fps_capture(hwnd: isize) -> RawGameSignals {
        RawGameSignals {
            foreground_hwnd: hwnd,
            foreground_fullscreen: true,
            cursor_hidden: true,
            cursor_clipped_tight: true,
            cursor_clipped_to_window: true,
        }
    }

    fn game_menu(hwnd: isize) -> RawGameSignals {
        RawGameSignals {
            foreground_hwnd: hwnd,
            foreground_fullscreen: true,
            cursor_hidden: false,
            cursor_clipped_tight: false,
            cursor_clipped_to_window: false,
        }
    }

    fn desktop(hwnd: isize) -> RawGameSignals {
        RawGameSignals {
            foreground_hwnd: hwnd,
            foreground_fullscreen: false,
            cursor_hidden: false,
            cursor_clipped_tight: false,
            cursor_clipped_to_window: false,
        }
    }

    #[test]
    fn capture_requires_enter_hysteresis() {
        let mut sm = GameStateMachine::new();
        let s = sm.update(1000, fps_capture(42), 10, (960, 540));
        assert!(!s.captured && !s.in_game);
        let s = sm.update(1350, fps_capture(42), 10, (960, 540));
        assert!(!s.captured);
        let s = sm.update(1400, fps_capture(42), 10, (960, 540));
        assert!(s.captured && s.in_game);
    }

    #[test]
    fn menu_unparks_but_keeps_in_game_badge_until_alt_tab() {
        let mut sm = GameStateMachine::new();
        sm.update(1000, fps_capture(42), 10, (960, 540));
        sm.update(1500, fps_capture(42), 10, (960, 540));
        assert!(sm.status().captured);

        // Player opens pause menu and moves mouse > 30 px: snappy un-park,
        // while `in_game` stays true for the same game window.
        let s = sm.update(1600, game_menu(42), 0, (960, 540));
        assert!(s.captured); // anchor recorded, not moved yet
        let s = sm.update(1620, game_menu(42), 0, (1010, 540));
        assert!(!s.captured && s.in_game);

        // Alt+Tab to desktop/browser clears `in_game` immediately.
        let s = sm.update(1700, desktop(99), 0, (500, 300));
        assert!(!s.captured && !s.in_game);
    }

    #[test]
    fn fullscreen_video_idle_cursor_hide_does_not_park() {
        let mut sm = GameStateMachine::new();
        let youtube = RawGameSignals {
            foreground_hwnd: 77,
            foreground_fullscreen: true,
            cursor_hidden: true,
            cursor_clipped_tight: false,
            cursor_clipped_to_window: false,
        };
        // Cursor auto-hid after 4 s of watching video (idle_ms = 4000).
        sm.update(1000, youtube, 4000, (960, 540));
        let s = sm.update(2000, youtube, 5000, (960, 540));
        assert!(!s.captured && !s.in_game);
    }

    #[test]
    fn parking_slots_line_up_right_to_left_above_taskbar() {
        let primary = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let s0 = parking_slot_pos(primary, 0);
        let s1 = parking_slot_pos(primary, 1);
        assert!(s0.0 > s1.0);
        assert_eq!(s0.1, s1.1);
        assert!(s0.1 < 1080.0 - 50.0);
        assert!(s0.0 < 1920.0);
    }
}
