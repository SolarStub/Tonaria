//! COM initialization for Direct2D/Direct3D on the UI thread.

use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

/// Initialize COM (STA) for this thread.
pub fn init() -> Result<(), windows::core::Error> {
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if !hr.is_ok() {
        return Err(windows::core::Error::from_hresult(hr));
    }
    Ok(())
}
