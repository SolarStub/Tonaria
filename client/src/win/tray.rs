//! Tray icon with tooltip and quit menu (stage 0 / issue 010).
//!
//! Runs the tray icon and its Win32 message pump on a dedicated lightweight
//! thread (`tonaria-tray`) so opening the modal context menu (`TrackPopupMenu`)
//! never stalls the main overlay render/network loop. Live status and checkmark
//! updates travel over an `mpsc` channel and wake the tray thread via
//! `PostThreadMessageW`. User-facing menu text stays Russian (Human UI).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostQuitMessage, PostThreadMessageW,
    TranslateMessage, MSG, PM_NOREMOVE, WM_APP, WM_QUIT,
};

/// Menu item ids.
pub const MENU_STATUS: &str = "tonaria-status";
pub const MENU_COPY_INVITE: &str = "tonaria-copy-invite";
pub const MENU_ROOM_DIALOG: &str = "tonaria-room-dialog";
pub const MENU_PING_PONG: &str = "tonaria-ping-pong";
pub const MENU_BILLIARDS: &str = "tonaria-billiards";
pub const MENU_CAPTURE: &str = "tonaria-capture";
pub const MENU_NET_STATS: &str = "tonaria-net-stats";
pub const MENU_RELAY_ONLY: &str = "tonaria-relay-only";
pub const MENU_BETA: &str = "tonaria-beta";
pub const MENU_CHECK_UPDATE: &str = "tonaria-check-update";
pub const MENU_QUIT: &str = "tonaria-quit";

/// Wake-up message posted to the tray thread after pushing a [`TrayCommand`].
const WM_TRAY_CMD: u32 = WM_APP + 1;

/// Thin atomic flags set by tray clicks and consumed by the main loop / [`crate::app::App::tick`].
pub static MODE_DIRTY: AtomicBool = AtomicBool::new(false);
pub static NET_STATS_DIRTY: AtomicBool = AtomicBool::new(false);
pub static RELAY_ONLY_DIRTY: AtomicBool = AtomicBool::new(false);
pub static COPY_INVITE_DIRTY: AtomicBool = AtomicBool::new(false);
pub static DIALOG_DIRTY: AtomicBool = AtomicBool::new(false);
pub static PING_PONG_DIRTY: AtomicBool = AtomicBool::new(false);
pub static BILLIARDS_DIRTY: AtomicBool = AtomicBool::new(false);
pub static BETA_DIRTY: AtomicBool = AtomicBool::new(false);
pub static CHECK_UPDATE_DIRTY: AtomicBool = AtomicBool::new(false);
pub static QUIT_DIRTY: AtomicBool = AtomicBool::new(false);

#[derive(Debug, PartialEq, Eq)]
enum TrayCommand {
    SetStatus(String),
    SetModeChecked(bool),
    SetNetStatsChecked(bool),
    SetRelayOnlyChecked(bool),
    SetBetaChecked(bool),
    SetActivityActive(bool),
    Shutdown,
}

struct TrayDispatch {
    tx: mpsc::Sender<TrayCommand>,
    thread_id: u32,
}

impl TrayDispatch {
    fn send(&self, cmd: TrayCommand) {
        if self.tx.send(cmd).is_ok() && self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_TRAY_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }
}

static TRAY_DISPATCH: Mutex<Option<TrayDispatch>> = Mutex::new(None);

fn dispatch(cmd: TrayCommand) {
    if let Ok(guard) = TRAY_DISPATCH.lock() {
        if let Some(d) = guard.as_ref() {
            d.send(cmd);
        }
    }
}

/// Guard keeping the tray thread alive for the process lifetime.
pub struct TrayHandle {
    thread_id: u32,
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if let Ok(mut guard) = TRAY_DISPATCH.lock() {
            if let Some(d) = guard.take() {
                let _ = d.tx.send(TrayCommand::Shutdown);
            }
        }
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Update the disabled status line at the top of the tray menu.
pub fn set_status_text(text: &str) {
    dispatch(TrayCommand::SetStatus(text.to_owned()));
}

/// Push the capture state into the tray checkmark.
pub fn set_mode_checked(checked: bool) {
    dispatch(TrayCommand::SetModeChecked(checked));
}

/// Push the network-stats HUD visibility into the tray checkmark.
pub fn set_net_stats_checked(checked: bool) {
    dispatch(TrayCommand::SetNetStatsChecked(checked));
}

/// Push the relay-only transport setting into the tray checkmark.
pub fn set_relay_only_checked(checked: bool) {
    dispatch(TrayCommand::SetRelayOnlyChecked(checked));
}

/// Push the beta update channel toggle into the tray checkmark.
pub fn set_beta_checked(checked: bool) {
    dispatch(TrayCommand::SetBetaChecked(checked));
}

/// Update the room activity menu item label ("Дело: Пинг-понг" <-> "Отменить дело").
pub fn set_activity_active(active: bool) {
    dispatch(TrayCommand::SetActivityActive(active));
}

/// Apply all queued commands; returns `true` if `Shutdown` was received.
fn drain_commands(
    rx: &mpsc::Receiver<TrayCommand>,
    mut on_status: impl FnMut(&str),
    mut on_mode: impl FnMut(bool),
    mut on_net_stats: impl FnMut(bool),
    mut on_relay_only: impl FnMut(bool),
    mut on_beta: impl FnMut(bool),
    mut on_activity: impl FnMut(bool),
) -> bool {
    let mut shutdown = false;
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            TrayCommand::SetStatus(text) => on_status(&text),
            TrayCommand::SetModeChecked(checked) => on_mode(checked),
            TrayCommand::SetNetStatsChecked(checked) => on_net_stats(checked),
            TrayCommand::SetRelayOnlyChecked(checked) => on_relay_only(checked),
            TrayCommand::SetBetaChecked(checked) => on_beta(checked),
            TrayCommand::SetActivityActive(active) => on_activity(active),
            TrayCommand::Shutdown => shutdown = true,
        }
    }
    shutdown
}

/// Spawn the dedicated tray thread and create the tray icon on it.
pub fn create(initial_status: &str, beta_enabled: bool, relay_only: bool) -> TrayHandle {
    let main_thread_id = unsafe { GetCurrentThreadId() };
    let initial_status = initial_status.to_owned();
    let (tx, rx) = mpsc::channel::<TrayCommand>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<u32>(1);

    let _ = thread::Builder::new()
        .name("tonaria-tray".to_owned())
        .spawn(move || {
            let _ = crate::win::com::init();
            // Ensure this thread has a Win32 message queue before exposing its id.
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }
            let tray_thread_id = unsafe { GetCurrentThreadId() };

            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                match event.id().0.as_str() {
                    MENU_QUIT => {
                        QUIT_DIRTY.store(true, Ordering::Release);
                        unsafe {
                            let _ =
                                PostThreadMessageW(main_thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                            PostQuitMessage(0);
                        }
                    }
                    MENU_CAPTURE => MODE_DIRTY.store(true, Ordering::Relaxed),
                    MENU_NET_STATS => NET_STATS_DIRTY.store(true, Ordering::Relaxed),
                    MENU_RELAY_ONLY => RELAY_ONLY_DIRTY.store(true, Ordering::Relaxed),
                    MENU_COPY_INVITE => COPY_INVITE_DIRTY.store(true, Ordering::Relaxed),
                    MENU_ROOM_DIALOG => DIALOG_DIRTY.store(true, Ordering::Relaxed),
                    MENU_PING_PONG => PING_PONG_DIRTY.store(true, Ordering::Relaxed),
                    MENU_BILLIARDS => BILLIARDS_DIRTY.store(true, Ordering::Relaxed),
                    MENU_BETA => BETA_DIRTY.store(true, Ordering::Relaxed),
                    MENU_CHECK_UPDATE => CHECK_UPDATE_DIRTY.store(true, Ordering::Relaxed),
                    _ => {}
                }
            })));

            let menu = Menu::new();

            let status_item = MenuItem::with_id(MENU_STATUS, &initial_status, false, None);
            let _ = menu.append(&status_item);

            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&MenuItem::with_id(
                MENU_COPY_INVITE,
                "Копировать инвайт",
                true,
                None,
            ));
            let _ = menu.append(&MenuItem::with_id(
                MENU_ROOM_DIALOG,
                "Комната / ник…",
                true,
                None,
            ));

            let _ = menu.append(&PredefinedMenuItem::separator());
            let activity_item = MenuItem::with_id(MENU_PING_PONG, "Дело: Пинг-понг", true, None);
            let _ = menu.append(&activity_item);
            let billiards_item = MenuItem::with_id(MENU_BILLIARDS, "Дело: Бильярд", true, None);
            let _ = menu.append(&billiards_item);

            let _ = menu.append(&PredefinedMenuItem::separator());
            let capture_item =
                CheckMenuItem::with_id(MENU_CAPTURE, "Перехват кликов", true, false, None);
            let _ = menu.append(&capture_item);

            let net_stats_item =
                CheckMenuItem::with_id(MENU_NET_STATS, "Статистика сети", true, false, None);
            let _ = menu.append(&net_stats_item);

            let relay_only_item = CheckMenuItem::with_id(
                MENU_RELAY_ONLY,
                "Только через сервер",
                true,
                relay_only,
                None,
            );
            let _ = menu.append(&relay_only_item);

            let beta_item =
                CheckMenuItem::with_id(MENU_BETA, "Бета-обновления", true, beta_enabled, None);
            let _ = menu.append(&beta_item);

            let _ = menu.append(&MenuItem::with_id(
                MENU_CHECK_UPDATE,
                "Проверить обновления",
                true,
                None,
            ));

            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&MenuItem::with_id(MENU_QUIT, "Выход", true, None));

            let _tray_icon = TrayIconBuilder::new()
                .with_tooltip("Tonaria")
                .with_menu(Box::new(menu))
                .with_icon(
                    Icon::from_rgba(tray_icon_rgba(), TRAY_ICON_SIZE, TRAY_ICON_SIZE)
                        .expect("valid tray icon"),
                )
                .build()
                .expect("tray icon");

            let _ = ready_tx.send(tray_thread_id);

            loop {
                let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if res.0 <= 0 {
                    break;
                }
                if msg.message != WM_TRAY_CMD {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                // Drain queued updates on every wake (even if a WM_TRAY_CMD was
                // dropped while TrackPopupMenu ran its modal menu loop).
                if drain_commands(
                    &rx,
                    |t| status_item.set_text(t),
                    |c| capture_item.set_checked(c),
                    |c| net_stats_item.set_checked(c),
                    |c| relay_only_item.set_checked(c),
                    |c| beta_item.set_checked(c),
                    |active| {
                        activity_item.set_text(if active {
                            "Отменить дело"
                        } else {
                            "Дело: Пинг-понг"
                        });
                        billiards_item.set_enabled(!active);
                    },
                ) {
                    break;
                }
            }
        });

    let thread_id = ready_rx.recv().unwrap_or(0);
    if let Ok(mut guard) = TRAY_DISPATCH.lock() {
        *guard = Some(TrayDispatch { tx, thread_id });
    }
    TrayHandle { thread_id }
}

const TRAY_ICON_SIZE: u32 = 32;

/// Pre-rendered 32x32 RGBA canonical Tonaria icon (`assets/brand/tonaria-icon.svg`).
const TRAY_ICON_RGBA: &[u8] = include_bytes!("../../assets/tray-32.rgba");

fn tray_icon_rgba() -> Vec<u8> {
    TRAY_ICON_RGBA.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(rgba: &[u8], x: u32, y: u32) -> u8 {
        rgba[((y * TRAY_ICON_SIZE + x) * 4 + 3) as usize]
    }

    #[test]
    fn icon_buffer_matches_declared_size() {
        let rgba = tray_icon_rgba();
        assert_eq!(
            rgba.len(),
            (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize,
            "RGBA buffer must match Icon::from_rgba dimensions"
        );
    }

    #[test]
    fn icon_center_opaque_and_corners_transparent() {
        let rgba = tray_icon_rgba();
        assert_eq!(alpha_at(&rgba, TRAY_ICON_SIZE / 2, TRAY_ICON_SIZE / 2), 255);
        assert_eq!(alpha_at(&rgba, 0, 0), 0);
        assert_eq!(alpha_at(&rgba, TRAY_ICON_SIZE - 1, 0), 0);
        assert_eq!(alpha_at(&rgba, 0, TRAY_ICON_SIZE - 1), 0);
        assert_eq!(alpha_at(&rgba, TRAY_ICON_SIZE - 1, TRAY_ICON_SIZE - 1), 0);
    }

    #[test]
    fn icon_contains_canonical_brand_palette() {
        let rgba = tray_icon_rgba();
        // Top-middle band contains iris-purple pixels; lower band contains white/coral/turquoise.
        let (pixels, _) = rgba.as_chunks::<4>();
        let has_iris = pixels.iter().any(|px| {
            px[3] > 200 && px[0] >= 70 && px[0] <= 120 && px[1] >= 55 && px[1] <= 95 && px[2] >= 130
        });
        let has_white = pixels
            .iter()
            .any(|px| px[3] == 255 && px[0] > 240 && px[1] > 240 && px[2] > 240);
        assert!(has_iris, "tray icon must include iris-purple wave layer");
        assert!(has_white, "tray icon must include pure white canvas layer");
    }

    #[test]
    fn drain_commands_applies_updates_and_reports_shutdown() {
        let (tx, rx) = mpsc::channel();
        tx.send(TrayCommand::SetStatus("Комната ABC123".into()))
            .unwrap();
        tx.send(TrayCommand::SetModeChecked(true)).unwrap();
        tx.send(TrayCommand::SetNetStatsChecked(true)).unwrap();
        tx.send(TrayCommand::SetRelayOnlyChecked(true)).unwrap();
        tx.send(TrayCommand::SetBetaChecked(true)).unwrap();

        let mut status = String::new();
        let mut mode = false;
        let mut net_stats = false;
        let mut relay_only = false;
        let mut beta = false;
        let mut activity = false;
        let shutdown = drain_commands(
            &rx,
            |s| status = s.into(),
            |m| mode = m,
            |n| net_stats = n,
            |r| relay_only = r,
            |b| beta = b,
            |a| activity = a,
        );
        assert!(!shutdown);
        assert_eq!(status, "Комната ABC123");
        assert!(mode);
        assert!(net_stats);
        assert!(relay_only);
        assert!(beta);
        assert!(!activity);

        tx.send(TrayCommand::SetActivityActive(true)).unwrap();
        tx.send(TrayCommand::SetStatus("Отключено".into())).unwrap();
        tx.send(TrayCommand::Shutdown).unwrap();
        let shutdown = drain_commands(
            &rx,
            |s| status = s.into(),
            |m| mode = m,
            |n| net_stats = n,
            |r| relay_only = r,
            |b| beta = b,
            |a| activity = a,
        );
        assert!(shutdown);
        assert!(activity);
        assert_eq!(status, "Отключено");
    }
}
