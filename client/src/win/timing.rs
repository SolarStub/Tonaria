//! Process-wide timer precision (WinAPI isolated in `win/` per project rules).
//!
//! The render loop waits in milliseconds (`MsgWaitForMultipleObjectsEx`).
//! Without `timeBeginPeriod`, the system timer granularity (~15.6 ms) rounds
//! short waits up, capping the loop far below the display refresh rate
//! (measured: ~37 Hz on a 165 Hz display with 6 ms deadlines). Games and
//! render loops request 1 ms resolution for the process lifetime; the
//! matching `timeEndPeriod` is unnecessary (the process exit resets it).

use windows::Win32::Media::timeBeginPeriod;

/// Request 1 ms system timer resolution for the process (render pacing).
/// Returns the raw winmm result: 0 (`TIMERR_NOERROR`) = success.
pub fn begin_1ms() -> u32 {
    unsafe { timeBeginPeriod(1) }
}
