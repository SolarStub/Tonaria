//! Per-monitor click-through overlay window (raw Win32 + DirectComposition).
//!
//! Windows are topmost WS_POPUP Win32 windows with WS_EX_LAYERED |
//! WS_EX_TRANSPARENT; overlay content is composited by DWM through
//! DirectComposition (see `render::dcomp`), not by the layered window path
//! (ULW content does not composite on the development machine). The
//! TRANSPARENT bit provides click-through; plain WM_NCHITTEST pass-through
//! is ignored for these windows on this platform build.
//!
//! Per-window renderer state lives in `GWLP_USERDATA` as a leaked box;
//! overlays are process-lifetime, so the leak is bounded and intentional.

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW,
    PostQuitMessage, RegisterClassExW, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWLP_USERDATA,
    GWL_EXSTYLE, HWND_TOPMOST, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMECRITICAL, PBT_APMRESUMESTANDBY,
    PBT_APMRESUMESUSPEND, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_LBUTTONDOWN, WM_POWERBROADCAST, WM_SIZE,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::error::OverlayError;
use crate::render::dcomp::{DCompRenderer, GpuContext};
use crate::render::{OverlayRenderer, Scene};
use crate::win::monitors::MonitorRect;

/// Window class for overlay windows (registered once per process).
const CLASS: windows::core::PCWSTR = w!("TonariaOverlayWindow");

/// Suppresses the quit-on-destroy path during deliberate window churn
/// (topology rebuild). The app sets this around replacing the overlay set.
pub static REBUILDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by the overlay wproc when the on-screen exit-capture button is
/// clicked (active mode — stage 5.1 demo fix); consumed by [`crate::app`]
/// on the next tick (same thin-flag pattern as the topology/resume flags).
pub static EXIT_CAPTURE_DIRTY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Renderer state attached to each overlay window via `GWLP_USERDATA`.
/// Render pacing lives in the main wait-based loop, so the window state
/// carries no back-pointer to the app.
struct OverlayState {
    renderer: RefCell<DCompRenderer>,
}

/// A single per-monitor overlay window.
pub struct OverlayWindow {
    state: *const OverlayState,
    hwnd: HWND,
}

impl OverlayWindow {
    /// Create the overlay window for `monitor` and its renderer surfaces.
    ///
    /// `capture` selects the interaction mode (stage 5): hollow (`false`,
    /// default) adds `WS_EX_TRANSPARENT` (click-through); active (`true`)
    /// omits it so the overlay captures clicks. Compositing is unaffected
    /// (DirectComposition). Topology rebuild recreates windows with the
    /// current mode; [`Self::set_capture`] flips an existing window.
    pub fn create(
        gpu: Rc<GpuContext>,
        monitor: MonitorRect,
        capture: bool,
    ) -> Result<Self, OverlayError> {
        register_class()?;
        let width = monitor.width();
        let height = monitor.height();
        if width == 0 || height == 0 {
            return Err(OverlayError::Msg("overlay monitor has zero size".into()));
        }
        let instance = unsafe { GetModuleHandleW(None)? };
        let hinstance: windows::Win32::Foundation::HINSTANCE = instance.into();
        // Product configuration (verified on the dev machine, Windows 10
        // 22H2): WS_EX_LAYERED + WS_EX_TRANSPARENT gives click-through while
        // DirectComposition content still composites; plain WM_NCHITTEST
        // (HTTRANSPARENT) is ignored for these windows, and ULW content does
        // not composite at all.
        let mut style_bits =
            WS_EX_LAYERED.0 | WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0;
        if !capture {
            style_bits |= WS_EX_TRANSPARENT.0;
        }
        let ex_style = WINDOW_EX_STYLE(style_bits);
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                CLASS,
                w!("Tonaria"),
                WINDOW_STYLE(WS_POPUP.0),
                monitor.left,
                monitor.top,
                width as i32,
                height as i32,
                None,
                None,
                Some(hinstance),
                None,
            )?
        };
        let renderer =
            DCompRenderer::create(gpu, hwnd, width, height, (monitor.left, monitor.top))?;
        let state = Box::into_raw(Box::new(OverlayState {
            renderer: RefCell::new(renderer),
        }));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state.cast::<c_void>() as isize);
            // ShowWindow's BOOL return is unreliable on this platform build;
            // visibility is verified by the overlay probe instead.
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        Ok(Self { state, hwnd })
    }

    /// Push one frame of overlay content to the window.
    pub fn render_scene(&self, scene: &Scene) -> Result<(), OverlayError> {
        unsafe { (*self.state).renderer.borrow_mut().render(scene, None) }
    }

    /// Re-assert `HWND_TOPMOST` without activating or moving the window
    /// (keeps the overlay visible above borderless fullscreen windows when a
    /// game claims topmost Z-order, issue 012).
    pub fn assert_topmost(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER,
            );
        }
    }

    /// Toggle click capture (stage 5): set/clear `WS_EX_TRANSPARENT` and
    /// apply with `SWP_FRAMECHANGED`. `WS_EX_NOACTIVATE` stays set, so
    /// captured clicks never steal focus. Idempotent; the window position/
    /// size/Z-order are untouched (never animate window geometry).
    pub fn set_capture(&self, capture: bool) -> Result<(), OverlayError> {
        unsafe {
            let mut style = WINDOW_EX_STYLE(GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32);
            if capture {
                style.0 &= !WS_EX_TRANSPARENT.0;
            } else {
                style.0 |= WS_EX_TRANSPARENT.0;
            }
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style.0 as isize);
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            )?;
        }
        Ok(())
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        // Deliberate destruction (topology rebuild): the renderer state box
        // stays leaked per the process-lifetime design; rebuilds are rare
        // and bounded. REBUILDING suppresses the quit-on-destroy path.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// WndProc: resize the renderer on WM_SIZE, flag topology changes, quit on
/// WM_CLOSE/WM_DESTROY. Render pacing lives in the main wait-based loop
/// (no WM_TIMER), so this wproc never drives ticks.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            let width = (lparam.0 & 0xFFFF) as u32;
            let height = ((lparam.0 >> 16) & 0xFFFF) as u32;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayState;
            if width > 0 && height > 0 && !ptr.is_null() {
                let state = &*ptr;
                let mut renderer = state.renderer.borrow_mut();
                if renderer.resize(width, height).is_ok() {
                    // Cursors return on the next tick; clear the stale frame.
                    let _ = renderer.render(&Scene::default(), None);
                }
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // Display topology changed: the app rebuilds overlays on its next
            // tick (flag consumed there — this wproc may belong to a window
            // that is about to be replaced).
            crate::app::TOPOLOGY_DIRTY.store(true, std::sync::atomic::Ordering::Relaxed);
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            // Sleep/resume: flag the app; the resync (buffer reset +
            // re-HELLO) runs on the next tick — same thin-flag pattern as
            // the topology change above. Query/suspend-side notifications
            // keep the default handling.
            if is_resume_power_message(wparam.0 as u32) {
                crate::app::RESUME_PENDING.store(true, std::sync::atomic::Ordering::Relaxed);
                LRESULT(1)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_LBUTTONDOWN => {
            // Stage 5.1: active mode captures clicks; the on-screen exit
            // button (top-right) is the escape hatch when the tray is
            // unreachable. Clicks in hollow mode never reach this wproc
            // (WS_EX_TRANSPARENT passes them through).
            let x = (lparam.0 as i16) as i32;
            let y = ((lparam.0 >> 16) as i16) as i32;
            if hit_exit_button(hwnd, x, y) {
                EXIT_CAPTURE_DIRTY.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            if !REBUILDING.load(std::sync::atomic::Ordering::Relaxed) {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // Hit-test pass-through is carried by WS_EX_TRANSPARENT (set at
        // window creation); WM_NCHITTEST results are ignored for these
        // windows on this platform build, so no HTTRANSPARENT arm here.
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// True when a client-space click lands on the on-screen exit-capture
/// button (top-right corner; geometry shared with the renderer via the
/// `EXIT_BUTTON_*` constants, plus a finger-friendly pad).
fn hit_exit_button(hwnd: HWND, x: i32, y: i32) -> bool {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    let width = rect.right as f32;
    let margin = crate::render::EXIT_BUTTON_MARGIN;
    let size = crate::render::EXIT_BUTTON_SIZE;
    const PAD: f32 = 10.0;
    let x0 = width - margin - size - PAD;
    let y0 = margin - PAD;
    x as f32 >= x0
        && x as f32 <= width - margin + PAD
        && y as f32 >= y0
        && y as f32 <= margin + size + PAD
}

/// True for the WM_POWERBROADCAST resume family (PBT_APMRESUME*): the system
/// woke from sleep/hibernate; the app clears interpolation buffers and
/// re-HELLOs the relay (PROTOCOL.md "Reliability", MASTER_PLAN §4).
pub fn is_resume_power_message(code: u32) -> bool {
    matches!(
        code,
        PBT_APMRESUMECRITICAL
            | PBT_APMRESUMESUSPEND
            | PBT_APMRESUMESTANDBY
            | PBT_APMRESUMEAUTOMATIC
    )
}

/// Register the overlay window class once per process.
fn register_class() -> Result<(), OverlayError> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    static OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    ONCE.call_once(|| unsafe {
        if let Ok(instance) = GetModuleHandleW(None) {
            let hinstance: windows::Win32::Foundation::HINSTANCE = instance.into();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassExW(&wc) != 0 {
                OK.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    });
    if OK.load(std::sync::atomic::Ordering::Relaxed) {
        Ok(())
    } else {
        Err(OverlayError::Msg(
            "overlay window class registration failed".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_resume_power_message, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMECRITICAL,
        PBT_APMRESUMESTANDBY, PBT_APMRESUMESUSPEND,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        PBT_APMBATTERYLOW, PBT_APMPOWERSTATUSCHANGE, PBT_APMQUERYSUSPEND,
        PBT_APMQUERYSUSPENDFAILED, PBT_APMSUSPEND,
    };

    /// The resume family (PBT_APMRESUME*) must trigger the resync path.
    #[test]
    fn resume_family_is_recognized() {
        assert!(is_resume_power_message(PBT_APMRESUMECRITICAL));
        assert!(is_resume_power_message(PBT_APMRESUMESUSPEND));
        assert!(is_resume_power_message(PBT_APMRESUMESTANDBY));
        assert!(is_resume_power_message(PBT_APMRESUMEAUTOMATIC));
    }

    /// Query/suspend/battery notifications must NOT trigger a resync
    /// (false-positive guard: a suspend-side message would clear live
    /// buffers while the system is still awake).
    #[test]
    fn non_resume_power_messages_are_ignored() {
        assert!(!is_resume_power_message(PBT_APMQUERYSUSPEND));
        assert!(!is_resume_power_message(PBT_APMQUERYSUSPENDFAILED));
        assert!(!is_resume_power_message(PBT_APMSUSPEND));
        assert!(!is_resume_power_message(PBT_APMPOWERSTATUSCHANGE));
        assert!(!is_resume_power_message(PBT_APMBATTERYLOW));
        assert!(!is_resume_power_message(0xFFFF));
    }
}
