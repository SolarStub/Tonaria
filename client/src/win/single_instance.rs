//! Single-instance guard: `Local\` mutex (per-session namespace, never
//! `Global\` — that breaks multi-user/RDP sessions).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;

/// Mutex name (per-session namespace).
const MUTEX_NAME: &str = "Local\\Tonaria.SingleInstance";

/// Acquire the instance mutex. Exits the process silently if another instance
/// is already running. When `--wait-restart` is passed (self-update restart),
/// retries briefly so the outgoing process can finish releasing the mutex.
pub fn acquire() -> HANDLE {
    let wait_restart = std::env::args().any(|a| a == "--wait-restart");
    let deadline = Instant::now() + Duration::from_secs(if wait_restart { 3 } else { 0 });
    let name: Vec<u16> = MUTEX_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    loop {
        let handle = unsafe {
            CreateMutexW(None, false, windows::core::PCWSTR(name.as_ptr()))
                .expect("CreateMutexW failed")
        };
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            return handle;
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
        if Instant::now() >= deadline {
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Release the instance mutex handle before spawning a replacement process.
pub fn release(handle: HANDLE) {
    unsafe {
        let _ = CloseHandle(handle);
    }
}
