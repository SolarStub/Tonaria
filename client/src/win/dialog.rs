//! Compact Win32 modal dialog for room creation / invite join and nick entry.
//!
//! Shown only on first run (when no CLI flags and config lacks nick/room) or
//! when the user clicks «Комната / ник…» in the tray menu. All user-facing
//! labels are Russian (Human UI).

use tonaria_protocol::types::NICK_MAX_LEN;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetStockObject, GetSysColorBrush, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, COLOR_BTNFACE, DEFAULT_CHARSET, DEFAULT_GUI_FONT, DEFAULT_PITCH,
    FF_DONTCARE, HGDIOBJ, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, IsDialogMessageW,
    LoadCursorW, LoadImageW, PostMessageW, RegisterClassW, SendMessageW, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, TranslateMessage, CW_USEDEFAULT, ES_AUTOHSCROLL, GWLP_USERDATA,
    ICON_BIG, ICON_SMALL, IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MSG, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_SETFONT,
    WM_SETICON, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_DLGMODALFRAME, WS_POPUP,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

use crate::config::{
    encode_hex, format_invite, generate_room_and_secret, parse_invite, save, AppConfig, Invite,
};
use crate::net::validate_server_addr;
use crate::win::clipboard;

const CLASS_NAME: &str = "TonariaRoomDialog";
const ID_EDIT_NICK: isize = 101;
const ID_EDIT_SERVER: isize = 102;
const ID_BTN_CREATE: isize = 103;
const ID_EDIT_INVITE: isize = 104;
const ID_BTN_JOIN: isize = 105;
const ID_LABEL_ERR: isize = 106;

const BS_DEFPUSHBUTTON: u32 = 0x0001;
const BS_PUSHBUTTON: u32 = 0x0000;
const WM_APP_DONE: u32 = 0x8001;

struct DialogState {
    initial: AppConfig,
    nick_edit: HWND,
    server_edit: HWND,
    invite_edit: HWND,
    err_label: HWND,
    result: Option<AppConfig>,
    done: bool,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_edit(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

fn set_text(hwnd: HWND, text: &str) {
    let w = wide(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

/// Open the compact Tonaria room/nick dialog and block until the user creates
/// a room, joins via invite, or cancels. Returns `Some(updated_config)` on
/// confirmation (already persisted to `%LOCALAPPDATA%\SolarStub\Tonaria\config.toml`).
pub fn show_room_dialog(initial: &AppConfig) -> Option<AppConfig> {
    unsafe {
        let hmodule = GetModuleHandleW(None).ok()?;
        let hinst = HINSTANCE(hmodule.0);
        let class_w = wide(CLASS_NAME);

        // Load embedded Tonaria icon (Win32 MAKEINTRESOURCEW(1) from winres).
        let icon_res = PCWSTR(std::ptr::without_provenance::<u16>(1));
        let icon_big = LoadImageW(
            Some(hinst),
            icon_res,
            IMAGE_ICON,
            32,
            32,
            LR_SHARED | LR_DEFAULTSIZE,
        )
        .ok();
        let icon_small = LoadImageW(Some(hinst), icon_res, IMAGE_ICON, 16, 16, LR_SHARED).ok();

        let wc = WNDCLASSW {
            lpfnWndProc: Some(dlg_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let w = 420;
        let h = 290;
        let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;

        let title_w = wide("Tonaria — Комната и ник");
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x.max(0),
            y.max(0),
            w,
            h,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            return None;
        };

        if let Some(ico) = icon_big {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(ico.0 as isize)),
            );
        }
        if let Some(ico) = icon_small {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(ico.0 as isize)),
            );
        }

        let font_name = wide("Segoe UI");
        let custom_font = CreateFontW(
            -14,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(font_name.as_ptr()),
        );
        let font = if !custom_font.is_invalid() {
            HGDIOBJ(custom_font.0)
        } else {
            GetStockObject(DEFAULT_GUI_FONT)
        };

        let make_ctrl = |cls: &str,
                         text: &str,
                         style: u32,
                         cx: i32,
                         cy: i32,
                         cw: i32,
                         ch: i32,
                         id: isize|
         -> HWND {
            let cls_w = wide(cls);
            let txt_w = wide(text);
            let ctrl = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(cls_w.as_ptr()),
                PCWSTR(txt_w.as_ptr()),
                windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(style),
                cx,
                cy,
                cw,
                ch,
                Some(hwnd),
                Some(windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut _)),
                Some(hinst),
                None,
            )
            .unwrap_or_default();
            if !ctrl.is_invalid() {
                SendMessageW(
                    ctrl,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
            ctrl
        };

        let base_static = (WS_CHILD | WS_VISIBLE).0;
        let base_edit = (WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP).0 | ES_AUTOHSCROLL as u32;
        let base_btn = (WS_CHILD | WS_VISIBLE | WS_TABSTOP).0;

        let _ = make_ctrl(
            "STATIC",
            "Ник (до 24 байт):",
            base_static,
            16,
            14,
            150,
            20,
            0,
        );
        let nick_edit = make_ctrl(
            "EDIT",
            &initial.nick,
            base_edit,
            16,
            36,
            372,
            24,
            ID_EDIT_NICK,
        );

        let _ = make_ctrl(
            "STATIC",
            "Сервер (host:port):",
            base_static,
            16,
            68,
            160,
            20,
            0,
        );
        let server_edit = make_ctrl(
            "EDIT",
            &initial.server,
            base_edit,
            16,
            90,
            224,
            24,
            ID_EDIT_SERVER,
        );
        let _ = make_ctrl(
            "BUTTON",
            "Создать комнату",
            base_btn | BS_DEFPUSHBUTTON,
            248,
            88,
            140,
            28,
            ID_BTN_CREATE,
        );

        let _ = make_ctrl(
            "STATIC",
            "Или вставьте инвайт (tonaria://...):",
            base_static,
            16,
            128,
            300,
            20,
            0,
        );
        let invite_edit = make_ctrl("EDIT", "", base_edit, 16, 150, 224, 24, ID_EDIT_INVITE);
        let _ = make_ctrl(
            "BUTTON",
            "Войти по инвайту",
            base_btn | BS_PUSHBUTTON,
            248,
            148,
            140,
            28,
            ID_BTN_JOIN,
        );

        let err_label = make_ctrl("STATIC", "", base_static, 16, 190, 372, 48, ID_LABEL_ERR);

        let mut state = Box::new(DialogState {
            initial: initial.clone(),
            nick_edit,
            server_edit,
            invite_edit,
            err_label,
            result: None,
            done: false,
        });
        let state_ptr: *mut DialogState = &mut *state;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetFocus(Some(nick_edit));

        let mut msg = MSG::default();
        while !state.done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_APP_DONE {
                break;
            }
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let _ = DestroyWindow(hwnd);
        if !custom_font.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(custom_font.0));
        }
        let _ = CW_USEDEFAULT;
        state.result.take()
    }
}

unsafe extern "system" fn dlg_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogState;
    match msg {
        WM_COMMAND => {
            if ptr.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let state = &mut *ptr;
            let ctrl_id = (wparam.0 & 0xFFFF) as isize;
            if ctrl_id == ID_BTN_CREATE {
                handle_create(hwnd, state);
                return LRESULT(0);
            } else if ctrl_id == ID_BTN_JOIN {
                handle_join(hwnd, state);
                return LRESULT(0);
            } else if ctrl_id == 2 {
                // IDCANCEL (Esc)
                state.done = true;
                let _ = PostMessageW(Some(hwnd), WM_APP_DONE, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE | WM_DESTROY => {
            if !ptr.is_null() {
                let state = &mut *ptr;
                state.done = true;
                let _ = PostMessageW(Some(hwnd), WM_APP_DONE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn validate_nick(raw: &str) -> Result<String, &'static str> {
    let nick = raw.trim();
    if nick.is_empty() {
        return Err("Введите ник.");
    }
    if nick.len() > NICK_MAX_LEN {
        return Err("Ник слишком длинный (максимум 24 байта UTF-8).");
    }
    Ok(nick.to_string())
}

fn handle_create(hwnd: HWND, state: &mut DialogState) {
    let nick = match validate_nick(&read_edit(state.nick_edit)) {
        Ok(n) => n,
        Err(msg) => {
            set_text(state.err_label, msg);
            return;
        }
    };
    let server_raw = read_edit(state.server_edit);
    let server = match validate_server_addr(&server_raw) {
        Ok(addr) => addr,
        Err(_) => {
            set_text(
                state.err_label,
                "Неверный адрес сервера (пример: tonaria.fluffyboy.online:9000).",
            );
            return;
        }
    };
    let (room_bytes, secret_bytes) = match generate_room_and_secret() {
        Ok(pair) => pair,
        Err(_) => {
            set_text(state.err_label, "Не удалось сгенерировать секрет комнаты.");
            return;
        }
    };
    let room_str = std::str::from_utf8(&room_bytes)
        .unwrap_or("TONA01")
        .to_string();
    let invite = format_invite(&Invite {
        server: server.clone(),
        room: room_bytes,
        secret: secret_bytes,
    });
    let _ = clipboard::copy_text(&invite);

    let cfg = AppConfig {
        nick,
        server,
        room: room_str,
        secret: encode_hex(&secret_bytes),
        channel: state.initial.channel,
        relay_only: state.initial.relay_only,
    };
    if save(&cfg).is_err() {
        set_text(state.err_label, "Не удалось сохранить config.toml.");
        return;
    }
    state.result = Some(cfg);
    state.done = true;
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_DONE, WPARAM(0), LPARAM(0));
    }
}

fn handle_join(hwnd: HWND, state: &mut DialogState) {
    let nick = match validate_nick(&read_edit(state.nick_edit)) {
        Ok(n) => n,
        Err(msg) => {
            set_text(state.err_label, msg);
            return;
        }
    };
    let invite_raw = read_edit(state.invite_edit);
    let invite = match parse_invite(&invite_raw) {
        Ok(inv) => inv,
        Err(_) => {
            set_text(
                state.err_label,
                "Неверный инвайт. Формат: tonaria://host:port/КОД/секрет",
            );
            return;
        }
    };
    let room_str = std::str::from_utf8(&invite.room)
        .unwrap_or("000000")
        .to_string();
    let cfg = AppConfig {
        nick,
        server: invite.server,
        room: room_str,
        secret: encode_hex(&invite.secret),
        channel: state.initial.channel,
        relay_only: state.initial.relay_only,
    };
    if save(&cfg).is_err() {
        set_text(state.err_label, "Не удалось сохранить config.toml.");
        return;
    }
    state.result = Some(cfg);
    state.done = true;
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_DONE, WPARAM(0), LPARAM(0));
    }
}
