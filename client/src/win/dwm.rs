//! DWM presentation pacing (WinAPI isolated in `win/` per project boundaries).
//!
//! `DwmFlush` blocks until the desktop compositor has processed pending
//! updates (effectively one display frame). The main loop calls it after a
//! frame was committed so render ticks align with DWM presentation instead of
//! free-running on a coarse timer.

use windows::Win32::Graphics::Dwm::DwmFlush;

/// Block until DWM has composited pending updates (vsync-ish pacing).
pub fn flush() {
    unsafe {
        let _ = DwmFlush();
    }
}
