//! Cursor/button polling (zero hooks: `GetCursorPos` + `GetAsyncKeyState`).
//!
//! WinAPI isolated here per project boundaries; the app polls this per tick
//! and feeds event-driven POS sends (MASTER_PLAN section 2, conflict 1).

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
#[cfg(feature = "dev")]
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_F10, VK_F9};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClipCursor, GetCursorInfo, GetCursorPos, GetDesktopWindow, GetForegroundWindow,
    GetShellWindow, GetSystemMetrics, GetWindowRect, CURSORINFO, CURSOR_SHOWING,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
};

use crate::game::RawGameSignals;

/// Sampled cursor state (physical pixels + POS button bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorSample {
    pub x: i32,
    pub y: i32,
    /// POS `buttons` bitmask (bit0 L / bit1 R / bit2 M).
    pub buttons: u8,
}

fn key_down(vkey: u16) -> bool {
    // GetAsyncKeyState takes the raw virtual-key code; the high bit set in
    // the i16 result means "down".
    let state = unsafe { GetAsyncKeyState(vkey as i32) };
    state < 0
}

/// Poll the cursor position + button states.
pub fn poll() -> CursorSample {
    let mut point = POINT::default();
    let _ = unsafe { GetCursorPos(&mut point) };
    let mut buttons = 0u8;
    if key_down(VK_LBUTTON.0) {
        buttons |= 1;
    }
    if key_down(VK_RBUTTON.0) {
        buttons |= 2;
    }
    if key_down(VK_MBUTTON.0) {
        buttons |= 4;
    }
    CursorSample {
        x: point.x,
        y: point.y,
        buttons,
    }
}

/// Poll dev-only `--net-debug` hotkeys (`F9` = toggle NEW/OLD netcode,
/// `F10` = reset A/B benchmark stats). Zero hooks; compiled out of release.
#[cfg(feature = "dev")]
pub fn poll_net_debug_keys() -> (bool, bool) {
    (key_down(VK_F9.0), key_down(VK_F10.0))
}

/// Pure idle math: `(now - last)` modulo the 32-bit tick wrap. Exact for any
/// idle below the wrap period (~49.7 days); unit-tested below.
pub(crate) fn idle_ms_from_ticks(now: u64, last: u32) -> u64 {
    (now.wrapping_sub(u64::from(last))) & 0xFFFF_FFFF
}

/// Milliseconds since the last mouse/keyboard input (AFK detection, stage 4).
///
/// `GetLastInputInfo` reports the 32-bit system tick at the last input event
/// (mouse move/click AND keyboard — one call covers both, MASTER_PLAN
/// conflict 1); `GetTickCount64` is the 64-bit tick. The idle reconciles
/// modulo the 32-bit tick wrap (~49.7 days), exact for any idle below that.
/// Zero hooks: both calls are explicitly allowed (win-module rule 1).
pub fn last_input_idle_ms() -> u64 {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return 0; // treat as active on failure
    }
    let now = unsafe { GetTickCount64() };
    idle_ms_from_ticks(now, info.dwTime)
}

/// Poll generic foreground fullscreen + cursor-capture signals (zero hooks,
/// issue 012). Intended to be called at a low cadence (~10 Hz).
pub fn poll_game_signals() -> RawGameSignals {
    unsafe {
        let fg = GetForegroundWindow();
        let desktop = GetDesktopWindow();
        let shell = GetShellWindow();
        let foreground_hwnd = fg.0 as isize;
        let mut foreground_fullscreen = false;
        if !fg.is_invalid() && fg != desktop && fg != shell {
            let mut wr = RECT::default();
            if GetWindowRect(fg, &mut wr).is_ok() {
                let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    let mr = mi.rcMonitor;
                    foreground_fullscreen = wr.left <= mr.left
                        && wr.top <= mr.top
                        && wr.right >= mr.right
                        && wr.bottom >= mr.bottom;
                }
            }
        }

        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let cursor_hidden = if GetCursorInfo(&mut ci).is_ok() {
            (ci.flags.0 & CURSOR_SHOWING.0) == 0
        } else {
            false
        };

        let mut clip = RECT::default();
        let (cursor_clipped_tight, cursor_clipped_to_window) = if GetClipCursor(&mut clip).is_ok() {
            let cw = (clip.right - clip.left).max(0);
            let ch = (clip.bottom - clip.top).max(0);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            let tight = cw <= 64 && ch <= 64;
            let smaller = vw > 0 && vh > 0 && (cw < vw - 4 || ch < vh - 4);
            (tight, smaller)
        } else {
            (false, false)
        };

        RawGameSignals {
            foreground_hwnd,
            foreground_fullscreen,
            cursor_hidden,
            cursor_clipped_tight,
            cursor_clipped_to_window,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_returns_a_sane_sample() {
        let sample = poll();
        assert!(sample.buttons <= 7);
        // Coordinates are machine-dependent; sanity-range only.
        assert!(sample.x.abs() < 100_000 && sample.y.abs() < 100_000);
    }

    #[test]
    fn idle_math_plain_case() {
        assert_eq!(idle_ms_from_ticks(1000, 400), 600);
        assert_eq!(idle_ms_from_ticks(1000, 1000), 0);
    }

    #[test]
    fn idle_math_across_the_32_bit_wrap() {
        // last recorded near the 32-bit ceiling, now past the wrap.
        let last = 0xFFFF_FF9C;
        let now = 0x1_0000_0000 + 100;
        assert_eq!(idle_ms_from_ticks(now, last), 200);
    }

    #[test]
    fn idle_math_near_max_idle() {
        // Idle just under the wrap period stays exact.
        let now = 0x1_0000_0000;
        assert_eq!(idle_ms_from_ticks(now, 1), 0xFFFF_FFFF);
    }
}
