//! Tray icon with tooltip and quit menu (stage 0).
//!
//! tray-icon 0.28 delivers events through global handlers invoked on the
//! thread that pumps messages; "Exit" posts WM_QUIT to end the pump.
//! User-facing menu text stays Russian (Human UI).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use windows::Win32::UI::WindowsAndMessaging::PostQuitMessage;

/// Menu item ids.
pub const MENU_STATUS: &str = "tonaria-status";
pub const MENU_COPY_INVITE: &str = "tonaria-copy-invite";
pub const MENU_ROOM_DIALOG: &str = "tonaria-room-dialog";
pub const MENU_CAPTURE: &str = "tonaria-capture";
pub const MENU_BETA: &str = "tonaria-beta";
pub const MENU_CHECK_UPDATE: &str = "tonaria-check-update";
pub const MENU_QUIT: &str = "tonaria-quit";

/// Thin atomic flags set by tray clicks and consumed by [`crate::app::App::tick`].
pub static MODE_DIRTY: AtomicBool = AtomicBool::new(false);
pub static COPY_INVITE_DIRTY: AtomicBool = AtomicBool::new(false);
pub static DIALOG_DIRTY: AtomicBool = AtomicBool::new(false);
pub static BETA_DIRTY: AtomicBool = AtomicBool::new(false);
pub static CHECK_UPDATE_DIRTY: AtomicBool = AtomicBool::new(false);

// Thread-local menu item handles for live UI sync (muda items hold `Rc`).
thread_local! {
    static STATUS_ITEM: RefCell<Option<MenuItem>> = const { RefCell::new(None) };
    static CAPTURE_ITEM: RefCell<Option<CheckMenuItem>> = const { RefCell::new(None) };
    static BETA_ITEM: RefCell<Option<CheckMenuItem>> = const { RefCell::new(None) };
}

/// Update the disabled status line at the top of the tray menu.
pub fn set_status_text(text: &str) {
    STATUS_ITEM.with(|cell| {
        if let Some(item) = cell.borrow().as_ref() {
            item.set_text(text);
        }
    });
}

/// Push the capture state into the tray checkmark.
pub fn set_mode_checked(checked: bool) {
    CAPTURE_ITEM.with(|cell| {
        if let Some(item) = cell.borrow().as_ref() {
            item.set_checked(checked);
        }
    });
}

/// Push the beta update channel toggle into the tray checkmark.
pub fn set_beta_checked(checked: bool) {
    BETA_ITEM.with(|cell| {
        if let Some(item) = cell.borrow().as_ref() {
            item.set_checked(checked);
        }
    });
}

/// Create the tray icon on the calling thread (before the message pump).
pub fn create(initial_status: &str, beta_enabled: bool) -> TrayIcon {
    MenuEvent::set_event_handler(Some(Arc::new(|event: MenuEvent| {
        match event.id().0.as_str() {
            MENU_QUIT => unsafe {
                PostQuitMessage(0);
            },
            MENU_CAPTURE => MODE_DIRTY.store(true, Ordering::Relaxed),
            MENU_COPY_INVITE => COPY_INVITE_DIRTY.store(true, Ordering::Relaxed),
            MENU_ROOM_DIALOG => DIALOG_DIRTY.store(true, Ordering::Relaxed),
            MENU_BETA => BETA_DIRTY.store(true, Ordering::Relaxed),
            MENU_CHECK_UPDATE => CHECK_UPDATE_DIRTY.store(true, Ordering::Relaxed),
            _ => {}
        }
    })));

    let menu = Menu::new();

    let status_item = MenuItem::with_id(MENU_STATUS, initial_status, false, None);
    let _ = menu.append(&status_item);
    STATUS_ITEM.with(|cell| *cell.borrow_mut() = Some(status_item));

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
    let capture_item = CheckMenuItem::with_id(MENU_CAPTURE, "Перехват кликов", true, false, None);
    let _ = menu.append(&capture_item);
    CAPTURE_ITEM.with(|cell| *cell.borrow_mut() = Some(capture_item));

    let beta_item = CheckMenuItem::with_id(MENU_BETA, "Бета-обновления", true, beta_enabled, None);
    let _ = menu.append(&beta_item);
    BETA_ITEM.with(|cell| *cell.borrow_mut() = Some(beta_item));

    let _ = menu.append(&MenuItem::with_id(
        MENU_CHECK_UPDATE,
        "Проверить обновления",
        true,
        None,
    ));

    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id(MENU_QUIT, "Выход", true, None));

    TrayIconBuilder::new()
        .with_tooltip("Tonaria")
        .with_menu(Box::new(menu))
        .with_icon(
            Icon::from_rgba(tray_icon_rgba(), TRAY_ICON_SIZE, TRAY_ICON_SIZE)
                .expect("valid tray icon"),
        )
        .build()
        .expect("tray icon")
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
}
