//! Physical monitor enumeration for overlay layout (stage 0).
//!
//! The process is PerMonitorV2 DPI-aware (manifest), so monitor rects from
//! `GetMonitorInfoW` are physical pixels in virtual-screen coordinates
//! (secondary monitors to the left of the primary have negative coords).

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsExW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MONITOR_DPI_TYPE};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

/// One monitor rect in physical pixels (virtual-screen coordinates).
#[derive(Clone, Copy, Debug)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub primary: bool,
    /// Effective DPI scale (dpi / 96; 1.0 = 96 DPI, 1.25 = 125%). Stage
    /// 5.1: the knock wave radius scales with the monitor's DPI so the
    /// effect looks perceptually consistent across displays.
    pub scale: f32,
}

impl MonitorRect {
    pub fn width(&self) -> u32 {
        (self.right - self.left) as u32
    }

    pub fn height(&self) -> u32 {
        (self.bottom - self.top) as u32
    }
}

/// Enumerate all attached monitors. Order follows the system enumeration.
pub fn enumerate() -> Vec<MonitorRect> {
    let mut out: Vec<MonitorRect> = Vec::new();
    unsafe {
        let data = LPARAM((&mut out as *mut Vec<MonitorRect>).cast::<()>() as isize);
        let _ = EnumDisplayMonitors(None, None, Some(collect_monitor), data);
    }
    out
}

/// Highest current refresh rate (Hz) among attached monitors; 0 when unknown.
/// The render loop paces ticks to the fastest display; DWM paces the actual
/// presentation per monitor, so mixed-Hz setups simply tick faster and the
/// slower display receives duplicate-free frames from the compositor.
pub fn max_refresh_hz() -> u32 {
    let mut devices: Vec<Vec<u16>> = Vec::new();
    unsafe {
        let data = LPARAM((&mut devices as *mut Vec<Vec<u16>>).cast::<()>() as isize);
        let _ = EnumDisplayMonitors(None, None, Some(collect_device), data);
        let mut best = 0u32;
        for device in &devices {
            // EnumDisplaySettingsExW requires dmSize = struct size; without
            // it every call fails and the refresh rate stays unknown.
            let mut devmode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let name = PCWSTR(device.as_ptr());
            if EnumDisplaySettingsExW(
                name,
                ENUM_CURRENT_SETTINGS,
                &mut devmode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
            {
                best = best.max(devmode.dmDisplayFrequency);
            }
        }
        best
    }
}

/// Callback for [`max_refresh_hz`]: collect each monitor's device name.
unsafe extern "system" fn collect_device(
    hmon: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let list = &mut *(data.0 as *mut Vec<Vec<u16>>);
    let mut info = MONITORINFOEXW::default();
    // GetMonitorInfoW needs the extended size to fill szDevice; the field
    // lives in the leading MONITORINFO half of the struct.
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmon, &mut info.monitorInfo).as_bool() {
        // PCWSTR needs the NUL terminator: keep it in the collected buffer
        // (a slice without the zero makes the API read past the allocation
        // and every settings query then fails).
        let end = info
            .szDevice
            .iter()
            .position(|&ch| ch == 0)
            .map_or(info.szDevice.len(), |index| index + 1);
        list.push(info.szDevice[..end].to_vec());
    }
    BOOL::from(true)
}

unsafe extern "system" fn collect_monitor(
    hmon: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let list = &mut *(data.0 as *mut Vec<MonitorRect>);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(hmon, &mut info).as_bool() {
        // Effective DPI for the stage-5.1 wave radius (1.0 fallback on
        // failure: the effect degrades gracefully, never blocks).
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        let scale = unsafe {
            GetDpiForMonitor(
                hmon,
                MONITOR_DPI_TYPE(0), // MDT_EFFECTIVE_DPI
                &mut dpi_x,
                &mut dpi_y,
            )
            .map(|()| dpi_x as f32 / 96.0)
            .unwrap_or(1.0)
        };
        list.push(MonitorRect {
            left: info.rcMonitor.left,
            top: info.rcMonitor.top,
            right: info.rcMonitor.right,
            bottom: info.rcMonitor.bottom,
            primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
            scale,
        });
    }
    BOOL::from(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32, primary: bool) -> MonitorRect {
        MonitorRect {
            left,
            top,
            right,
            bottom,
            primary,
            scale: 1.0,
        }
    }

    #[test]
    fn width_height_from_rect() {
        let left_monitor = rect(-2560, 0, 0, 1440, false);
        assert_eq!(left_monitor.width(), 2560);
        assert_eq!(left_monitor.height(), 1440);
        let primary = rect(0, 0, 2560, 1440, true);
        assert_eq!(primary.width(), 2560);
        assert_eq!(primary.height(), 1440);
    }

    #[test]
    fn sort_key_puts_primary_last() {
        let mut rects = [rect(0, 0, 2560, 1440, true), rect(-2560, 0, 0, 1440, false)];
        // Same key as main.rs: primary sorts last (on top among topmost peers).
        rects.sort_by_key(|monitor| monitor.primary);
        assert!(!rects[0].primary);
        assert!(rects[1].primary);
    }
}
