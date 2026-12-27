//! Tonaria overlay client entry point (stage 1).
//!
//! Pure Win32 application: single-instance mutex, COM init, GPU context,
//! one click-through overlay window per monitor, tray icon, message pump.
//! `--server/--room/--nick` connect to the relay and render room peers;
//! dev builds (`--features dev`) additionally accept `--fake-peers` for
//! the simulated-cursor mode (compiled out of release).

// No console window in release builds; debug builds keep it for diagnostics.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod activity;
mod afk;
mod app;
mod billiards;
mod color;
mod config;
mod error;
#[cfg(feature = "dev")]
mod fakepeers;
mod game;
mod interp;
mod membrane;
mod net;
#[cfg(feature = "dev")]
mod netdebug;
mod netstats;
mod offscreen;
mod render;
#[cfg(feature = "dev")]
mod sandbox;
mod sparks;
mod toy;
mod updater;
mod win;

use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
    MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
};

fn main() {
    if let Err(err) = run() {
        eprintln!("Tonaria: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Clean up any leftover `Tonaria.old.exe` from a previous self-update.
    updater::cleanup_old_exe();
    // Single instance: `Local\` namespace (per session). A second instance
    // exits silently inside `acquire`. The handle must stay alive for the
    // whole process lifetime (released only before an update restart).
    let instance_mutex = win::single_instance::acquire();
    // COM (STA) for Direct2D/Direct3D on the UI thread.
    win::com::init()?;
    // 1 ms system timer resolution: the render loop's short waits must not
    // round up to the default ~15.6 ms granularity (see win::timing).
    #[cfg(feature = "dev")]
    let timer_res = win::timing::begin_1ms();
    #[cfg(feature = "dev")]
    if std::env::var_os("TONARIA_FPS_LOG").is_some() {
        eprintln!("tonaria-timer: timeBeginPeriod -> {timer_res}");
    }
    #[cfg(not(feature = "dev"))]
    win::timing::begin_1ms();

    // Leaked for the process lifetime (overlays are process-lifetime too) so
    // window procedures can hold a stable pointer; bounded and intentional.
    let app: &mut app::App = Box::leak(Box::new(app::App::new()?));
    app.render_initial()?;
    #[cfg(feature = "dev")]
    if std::env::var_os("TONARIA_FPS_LOG").is_some() {
        eprintln!(
            "tonaria-timing: frame interval {} ms (hz-derived)",
            app.frame_interval_ms()
        );
    }

    let _tray = win::tray::create(&app.status_label(), app.beta_channel(), app.relay_only());
    // Non-blocking background update check on startup (quiet when offline or up-to-date).
    if std::env::var_os("TONARIA_NO_UPDATE").is_none() {
        updater::spawn_check(app.update_channel(), false);
    }

    // Wait-based render loop: drain messages, tick when the frame deadline
    // (derived from the fastest monitor's refresh rate) is due, then sleep
    // until the next deadline or the next message. Replaces the coarse
    // WM_TIMER pump: ticks land on a precise cadence, and committed frames
    // are paced with DwmFlush so presentation aligns with DWM.
    // Dev-only frame-rate telemetry (TONARIA_FPS_LOG=1): ticks/s, committed
    // frames/s and average DwmFlush cost on stderr every 2 s (profiling aid
    // for issue 005).
    #[cfg(feature = "dev")]
    let fps_log = std::env::var_os("TONARIA_FPS_LOG").is_some();
    #[cfg(feature = "dev")]
    let mut tick_count = 0u32;
    #[cfg(feature = "dev")]
    let mut fps_count = 0u32;
    #[cfg(feature = "dev")]
    let mut tick_ms_total = 0u64;
    #[cfg(feature = "dev")]
    let mut flush_ms_total = 0u64;
    #[cfg(feature = "dev")]
    let mut fps_window_start = app::monotonic_ms();
    let mut msg = MSG::default();
    let mut next_tick = app::monotonic_ms() + app.frame_interval_ms();
    loop {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if win::tray::QUIT_DIRTY.swap(false, std::sync::atomic::Ordering::AcqRel) {
                return Ok(());
            }
            let now = app::monotonic_ms();
            if updater::RESTART_FOR_UPDATE.swap(false, std::sync::atomic::Ordering::AcqRel) {
                win::single_instance::release(instance_mutex);
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe)
                        .arg("--wait-restart")
                        .spawn();
                }
                return Ok(());
            }
            if now >= next_tick {
                #[cfg(feature = "dev")]
                if fps_log {
                    tick_count += 1;
                }
                #[cfg(feature = "dev")]
                let tick_start = if fps_log { app::monotonic_ms() } else { 0 };
                let rendered = app.tick();
                #[cfg(feature = "dev")]
                if fps_log {
                    tick_ms_total += app::monotonic_ms().saturating_sub(tick_start);
                }
                if rendered {
                    #[cfg(feature = "dev")]
                    let flush_start = if fps_log { app::monotonic_ms() } else { 0 };
                    crate::win::dwm::flush();
                    #[cfg(feature = "dev")]
                    if fps_log {
                        flush_ms_total += app::monotonic_ms().saturating_sub(flush_start);
                        fps_count += 1;
                        let window_ms = now.saturating_sub(fps_window_start);
                        if window_ms >= 2000 {
                            eprintln!(
                                "tonaria-fps: {:.1} commits/s, {:.1} ticks/s, avg tick {:.1} ms, avg flush {:.1} ms",
                                fps_count as f64 * 1000.0 / window_ms as f64,
                                tick_count as f64 * 1000.0 / window_ms as f64,
                                tick_ms_total as f64 / tick_count.max(1) as f64,
                                flush_ms_total as f64 / fps_count.max(1) as f64
                            );
                            fps_count = 0;
                            tick_count = 0;
                            tick_ms_total = 0;
                            flush_ms_total = 0;
                            fps_window_start = now;
                        }
                    }
                }
                // Resync (no catch-up): a slow frame drops, it does not
                // compound into a burst of back-to-back ticks.
                next_tick = now + app.frame_interval_ms();
            }
            let wait_ms = next_tick.saturating_sub(app::monotonic_ms());
            if wait_ms > 0 {
                let _ = MsgWaitForMultipleObjectsEx(
                    None,
                    wait_ms as u32,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                );
            }
        }
        // The loop only exits through the WM_QUIT return above.
    }
}
