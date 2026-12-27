//! Application state: overlay windows, peer pipeline, render dispatch.
//!
//! The app is leaked for the process lifetime (overlays are process-lifetime
//! too) so window procedures can hold a stable `*mut App` pointer; the leak
//! is bounded and intentional, mirroring the overlay-state pattern in
//! [`crate::win::overlay`].
//!
//! Peer pipeline (core): the net thread delivers events; peer positions map
//! onto the receiver virtual screen and flow through interpolation buffers
//! into the scene. Fake-peer simulation is dev-only (`--features dev`) and
//! feeds the same pipeline with synthetic sessions (project-boundaries
//! rule 3 keeps it out of release).

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use crate::activity::{ActivityKind, ActivityManager, ActivityView};
use crate::afk::{AfkMachine, AfkTransition, AFK_THRESHOLD_MS};
use crate::color::session_color;
use crate::config::{self, AppConfig, UpdateChannel};
use crate::error::OverlayError;
use crate::game::{parking_slot_pos, GameStateMachine};
use crate::interp::{breathing_alpha, PeerMotion, PosSender, Sample, STALE_MS, STALE_REMOVE_MS};
use crate::membrane;
use crate::net::session::{
    encode_local_layout, local_normalized, locate_monitor, map_peer_layout, map_peer_spatial,
    primary_span, spatial_relative, DedupRing, MonitorSpan, Roster,
};
use crate::net::{NetEvent, NetThread};
use crate::netstats::NetStatsTracker;
use crate::offscreen;
use crate::render::dcomp::{GpuContext, CULL_MARGIN};
use crate::render::{
    Scene, SceneActivity, SceneBall, SceneCursor, SceneDroplet, SceneFlash, SceneIndicator,
    SceneNetStatsHud, SceneRipple, SceneSegment, SceneSpark, SceneToast,
};
use crate::sparks;
use crate::toy::Ball;
use crate::win::input;
use crate::win::monitors::{enumerate, MonitorRect};
use crate::win::overlay::OverlayWindow;
use tonaria_protocol::normalize::{fixed_to_rel, fixed_to_vel, rel_to_fixed, vel_to_fixed};
use tonaria_protocol::types::{
    ACT_CANCEL, ACT_JOIN, ACT_PROPOSE, AFK_ASLEEP, AFK_AWAKE, BUTTON_LEFT, FLAG_GAME_CAPTURED,
    FLAG_IN_GAME, TOY_BALL, TOY_IMPULSE_SCALE, TOY_KIND_PUSH, TOY_KIND_STATE,
};
use tonaria_protocol::SpatialRect;

#[cfg(feature = "dev")]
use crate::fakepeers::{Bounds, FakePeerSim};
#[cfg(feature = "dev")]
use crate::interp::{LegacyPeerMotion, LegacyPosSender};
#[cfg(feature = "dev")]
use crate::netdebug::{NetDebugState, NetcodeMode};
#[cfg(feature = "dev")]
use crate::render::{SceneSandboxBot, SceneSandboxFrame, SceneSandboxHit};
#[cfg(feature = "dev")]
use crate::sandbox::{self, BotSim};

/// Render tick interval used when the refresh rate cannot be queried.
pub const FRAME_INTERVAL_FALLBACK_MS: u64 = 16;
/// Bounds for the derived frame interval (ms): a 240 Hz display must not
/// spin below ~4 ms, a 40 Hz one must not stretch past 25 ms.
const FRAME_INTERVAL_MIN_MS: u64 = 4;
const FRAME_INTERVAL_MAX_MS: u64 = 25;
/// Set by overlay windows when the display topology changes
/// (WM_DISPLAYCHANGE / WM_DPICHANGED); consumed by [`App::tick`].
pub static TOPOLOGY_DIRTY: AtomicBool = AtomicBool::new(false);
/// Set by overlay windows on sleep/resume (WM_POWERBROADCAST resume family);
/// consumed by [`App::tick`] (same thin-flag pattern as TOPOLOGY_DIRTY).
pub static RESUME_PENDING: AtomicBool = AtomicBool::new(false);

/// Frame interval (ms) for a given monitor refresh rate; paces the wait-based
/// render loop to the fastest display (DWM paces presentation per monitor, so
/// mixed-Hz setups simply tick faster).
pub fn frame_interval_from_hz(hz: u32) -> u64 {
    if hz == 0 {
        FRAME_INTERVAL_FALLBACK_MS
    } else {
        (1000 / u64::from(hz)).clamp(FRAME_INTERVAL_MIN_MS, FRAME_INTERVAL_MAX_MS)
    }
}

/// Fake-peer mode size (dev feature only).
#[cfg(feature = "dev")]
pub const FAKE_PEER_COUNT: usize = 3;
/// Synthetic session base for fake peers (dev only; real sessions start
/// at 1 and a room caps at 16 members, so collision is not reachable).
#[cfg(feature = "dev")]
const FAKE_SESSION_BASE: u16 = u16::MAX - 1000;
/// Motion epsilon (px): below this a peer counts as still. Kept small so
/// slow (eased) motion does not stutter: exact stillness still skips frames.
const MOTION_EPSILON: f32 = 0.05;
/// Click ring pulse duration (ms).
const CLICK_PULSE_MS: u64 = 220;
/// zZz animation loop period (ms): a sleeping peer's z's drift and fade on
/// this cycle (stage-4 AFK).
const ZZZ_PERIOD_MS: u64 = 2_000;
/// Hover radius (px) for the AFK idle tooltip: the local cursor within this
/// distance of a sleeping peer's cursor reveals the peer's idle time (stage 4;
/// the overlay is click-through, so hover is proximity of the polled cursor,
/// not a mouse message).
const HOVER_RADIUS_PX: f32 = 40.0;

/// Stage 5.1 knock policy: minimum cursor speed for a movement knock (px/s,
/// user spec round 8: 1500 -> 1200, the low end of the LINEAR intensity
/// scale). The per-hit cooldown is REMOVED — every hit spawns its own
/// independent wave (the additive render handles overlap). Real contact
/// (<= 2 px) bypasses the speed gate; the LMB press arm is REMOVED (round 8)
/// — waves come only from physical motion into the boundary.
const KNOCK_MIN_SPEED_PX_S: f32 = 1200.0;
/// Maximum knock velocity (px/s, user spec round 8: 14000 -> 9500 — the top
/// of the LINEAR intensity scale `clamp((v-1200)/8300, 0, 1)`: only a truly
/// sharp flick across the screen saturates it).
const KNOCK_MAX_SPEED_PX_S: f32 = 9500.0;
/// Approach-speed window (ms, user spec round 7): the knock velocity is the
/// MEAN perpendicular approach speed over the last ~40 ms of cursor samples
/// (net displacement strictly normal to the wall, sliding ignored) — this
/// removes 165 Hz tick spikes and false triggers from tangential motion.
const PEAK_WINDOW_MS: u64 = 40;
/// Minimum window duration (ms) for a reliable mean speed: a shorter window
/// (fewer than ~3 ticks at 165 Hz) reports zero speed instead of dividing by
/// a tiny `total_dt` (user spec round 7).
const MEAN_WINDOW_MIN_DT_MS: u64 = 15;
/// Wave timing (user spec round 5 — playful, no slow crawling): a FAST
/// elastic deployment of the arc from the impact (~60 ms at the high front
/// speed below), then a SYNCHRONOUS smooth fade of the whole arc together
/// (~475 ms, cosine curve) so the wave reads as one cohesive arc (not in
/// pieces) and the viewer has time to register the screen boundary.
const FLASH_RISE_MS: u64 = 30;
const FLASH_FADE_MS: u64 = 475;
/// Hybrid wave radius (user spec round 8): a COMPACT base extent so a light
/// touch gives a neat short highlight (130 px), plus a tight quadratic speed
/// bonus (`intensity^2 * 330 px`): weak/medium hits stay compact (130-200 px)
/// and only a truly sharp flick opens the arc up to ~460 px. DPI-scaled.
const WAVE_BASE_RADIUS_PX: f32 = 130.0;
const WAVE_DYNAMIC_BONUS_PX: f32 = 330.0;
/// Outer band (fraction of the radius) with the quadratic alpha falloff so
/// the arc edges dissolve softly (user spec).
const WAVE_SOFT_BAND: f32 = 0.3;
/// Wavefront propagation speed (px/ms ≈ 8000 px/s, user spec round 5): the
/// elastic deployment front; arrival = distance / speed (~60 ms for the full
/// arc).
const WAVE_SPEED_PX_MS: f32 = 8.0;
/// Wave brightness floor (user spec round 8): the white blend is REMOVED —
/// the wave always stays in the pure profile color. Brightness/alpha carry
/// the strength instead: the compact weak-hit arc sits at a clearly visible
/// [`WAVE_ALPHA_WEAK`] (0.45 — readable against any background, not a ghost
/// sheen); a strong hit or a fast series ramps to fully dense (alpha -> 1.0)
/// by accumulating light.
const WAVE_ALPHA_WEAK: f32 = 0.45;

/// An independent impact wave (stage 5.1, RGB-strip model, user spec round
/// 3/5): each knock spawns its own wave with a FIXED perimeter center, hybrid
/// radius, and fade timer. Waves never move, never replace each other, and
/// are removed only when their light reaches zero (`end_ms`); overlapping
/// waves sum additively at render in the pure profile color (brightness
/// clamps, no white blend — user spec round 6).
struct ImpactWave {
    start_ms: u64,
    /// Absolute time the wave's light reaches zero (removal threshold).
    end_ms: u64,
    color: (f32, f32, f32),
    peak: f32,
    radius: f32,
    /// Lit segments: `(segment index, perimeter distance from the impact)`.
    /// Only segments within the radius (the wave is a finite arc); precomputed
    /// at spawn (the center is fixed), so the per-tick loop touches only the
    /// arc (~2*radius/subdivide sub-segments), not the whole membrane — this
    /// keeps ~4 px subdivision (thousands of segments) cheap.
    lit: Vec<(usize, f32)>,
}

/// Hybrid wave radius (user spec round 8): `baseRadius + intensity^2 *
/// dynamicBonus`, DPI-scaled. The QUADRATIC curve keeps weak/medium hits
/// compact (130-200 px) and reserves the wide arc (~460 px) for a sharp
/// flick. `intensity` is the linear knock intensity [0, 1]; `scale` the
/// monitor's DPI scale. Pure.
fn wave_radius(intensity: f32, scale: f32) -> f32 {
    let i = intensity.clamp(0.0, 1.0);
    (WAVE_BASE_RADIUS_PX + i * i * WAVE_DYNAMIC_BONUS_PX) * scale
}

/// Spatial falloff at perimeter distance `dist` from the wave center
/// (user spec): full inside the inner band, quadratic fade in the outer
/// `WAVE_SOFT_BAND` so the arc edges dissolve softly, zero beyond the
/// radius. Pure.
fn spatial_factor(dist: f32, radius: f32) -> f32 {
    if dist >= radius {
        return 0.0;
    }
    let inner = radius * (1.0 - WAVE_SOFT_BAND);
    if dist <= inner {
        return 1.0;
    }
    let t = (radius - dist) / (radius - inner);
    t * t
}

/// One wave's light on one segment at `now_ms` (user spec round 5 — playful,
/// no slow crawling): spatial gate x a staggered elastic rise as the fast
/// front passes (~8000 px/s), then a SYNCHRONOUS cosine fade of the WHOLE
/// arc once it is fully deployed — the wave reads as one cohesive arc fading
/// together (not in pieces), so the viewer registers the screen boundary.
/// Pure.
fn wave_light(now_ms: u64, wave: &ImpactWave, distance_px: f32) -> f32 {
    let spatial = spatial_factor(distance_px, wave.radius);
    if spatial <= 0.0 {
        return 0.0;
    }
    let t = now_ms.saturating_sub(wave.start_ms) as f32;
    let deploy = distance_px / WAVE_SPEED_PX_MS; // front arrival at this segment
    let t_fade = wave.radius / WAVE_SPEED_PX_MS + FLASH_RISE_MS as f32; // whole arc risen
    if t <= t_fade {
        // Deployment: each segment rises as the front passes it (clamped, so
        // segments before the front stay dark).
        let rise = ((t - deploy) / FLASH_RISE_MS as f32).clamp(0.0, 1.0);
        wave.peak * spatial * rise
    } else {
        // Synchronous cosine fade of the whole arc (smooth, derivative 0 at
        // both ends): 1 at the start of the fade, 0 at the end.
        let p = (t - t_fade) / FLASH_FADE_MS as f32;
        if p >= 1.0 {
            return 0.0;
        }
        let fade = 0.5 * (1.0 + (p * std::f32::consts::PI).cos());
        wave.peak * spatial * fade
    }
}

/// Knock intensity from the mean perpendicular approach speed (user spec
/// round 8): the LINEAR scale `clamp((v - 1200) / 8300, 0, 1)` — the curve's
/// nonlinearity moved into the RADIUS (quadratic), so brightness grows
/// evenly with the approach speed while the area stays tight until a sharp
/// flick (speeds at/above [`KNOCK_MAX_SPEED_PX_S`] saturate at 1.0). Pure.
fn knock_intensity(speed_px_s: f32) -> f32 {
    ((speed_px_s - KNOCK_MIN_SPEED_PX_S) / (KNOCK_MAX_SPEED_PX_S - KNOCK_MIN_SPEED_PX_S))
        .clamp(0.0, 1.0)
}

/// Wave brightness (peak light) from intensity (user spec round 6): the white
/// blend is gone, so brightness/alpha carry the strength in the PURE profile
/// color — a weak touch sits at [`WAVE_ALPHA_WEAK`] (dim, delicate), a strong
/// hit ramps to 1.0 (fully dense). Pure.
fn wave_peak(intensity: f32) -> f32 {
    WAVE_ALPHA_WEAK + intensity.clamp(0.0, 1.0) * (1.0 - WAVE_ALPHA_WEAK)
}
/// Stage 5.1 ball policy: push radius (px), push cooldown (ms), and the
/// minimum cursor speed that counts as a push (px/s).
const BALL_PUSH_RADIUS_PX: f32 = 34.0;
const BALL_PUSH_COOLDOWN_MS: u64 = 120;
const BALL_PUSH_MIN_SPEED: f32 = 120.0;
/// Authoritative ball state snapshot cadence while moving (~16.6 Hz, issue 008).
const BALL_SYNC_INTERVAL_MS: u64 = 60;
/// Generic foreground/cursor-capture poll cadence (issue 012).
const GAME_POLL_INTERVAL_MS: u64 = 100;
/// Periodic topmost re-assertion cadence while a fullscreen/borderless window
/// is active (issue 012).
const TOPMOST_REASSERT_INTERVAL_MS: u64 = 1500;
/// Keepalive POS interval while cursor is captured by a game (suppresses
/// dead-center jitter traffic, issue 012).
const PARK_KEEPALIVE_MS: u64 = 150;
/// Exponential glide time constant (s) for entering/exiting the corner parking bay.
const PARK_SMOOTH_TAU_S: f32 = 0.08;
/// Network-stats mini-HUD refresh interval (ms, 4 Hz while enabled, todo 004).
const NET_STATS_REFRESH_MS: u64 = 250;

/// Wrap-aware u16 sequence comparison (true when `seq` is strictly ahead of `last`).
fn seq_newer_u16(seq: u16, last: u16) -> bool {
    seq != last && seq.wrapping_sub(last) < 0x8000
}

/// Accept an incoming remote ball snapshot/push sequence `(session, seq)`.
/// Rejects stale/reordered packets from the same sender (both `PUSH` and
/// `STATE`), while allowing authority takeover from a different session.
fn accept_ball_remote_seq(last: &mut Option<(u16, u16)>, session: u16, seq: u16) -> bool {
    if let Some((prev_session, prev_seq)) = *last {
        if prev_session == session && !seq_newer_u16(seq, prev_seq) {
            return false;
        }
    }
    *last = Some((session, seq));
    true
}

/// Update `peer_game_flags` only when `PeerMotion::push` accepted the `POS`
/// packet (prevents UDP-reordered older `POS` packets from un-parking a peer).
/// Returns `true` if the stored game-flag bits changed.
fn update_peer_game_flags_if_accepted(
    peer_game_flags: &mut HashMap<u16, u8>,
    session: u16,
    flags: u8,
    accepted: bool,
) -> bool {
    if !accepted {
        return false;
    }
    let game_bits = flags & (FLAG_IN_GAME | FLAG_GAME_CAPTURED);
    let prev_bits = peer_game_flags.insert(session, game_bits).unwrap_or(0);
    prev_bits != game_bits
}
/// Maximum distance (px) outside local monitors for a peer's `KNOCK` to still
/// render on our nearest outer wall. Knocks beyond this came from a peer's
/// extra off-screen monitor and are suppressed (issue 009).
const PEER_KNOCK_MAX_OUT_PX: f32 = 24.0;
/// Select the receiver membrane segment for a peer `KNOCK` (issues 007 + 009):
/// - Suppresses knocks when the peer is currently off-screen (`Some(false)`).
/// - Snaps to the nearest membrane segment (outer wall OR internal monitor
///   seam) within [`PEER_KNOCK_MAX_OUT_PX`]: if a single-monitor peer knocks
///   their own outer wall where the dual-monitor receiver has an internal
///   transition, the knock visibly lands on that seam; distant off-screen
///   monitor walls and interior hits remain suppressed.
///
/// Pure + unit-tested.
fn select_peer_knock_segment(
    membrane: &[membrane::Segment],
    px: f32,
    py: f32,
    peer_inside: Option<bool>,
) -> Option<usize> {
    if peer_inside == Some(false) {
        return None;
    }
    let (segment, dist) =
        membrane::nearest_segment(membrane, px.round() as i32, py.round() as i32)?;
    (dist <= PEER_KNOCK_MAX_OUT_PX).then_some(segment)
}

/// Fallback knock-flash color before the own session id is known.
const KNOCK_FALLBACK_COLOR: (f32, f32, f32) = (0.67, 0.72, 0.95);

/// Virtual-screen union rect (stage 5.1 ball bounds).
fn virtual_rect(monitors: &[MonitorRect]) -> membrane::Rect {
    membrane::Rect {
        left: monitors.iter().map(|m| m.left).min().unwrap_or(0),
        top: monitors.iter().map(|m| m.top).min().unwrap_or(0),
        right: monitors.iter().map(|m| m.right).max().unwrap_or(0),
        bottom: monitors.iter().map(|m| m.bottom).max().unwrap_or(0),
    }
}

/// Virtual-screen center (scene px): the "inside" direction for spark fans
/// (stage 5.1 — sparks fly strictly inside the screen).
fn virtual_center(monitors: &[MonitorRect]) -> (f32, f32) {
    let r = virtual_rect(monitors);
    (
        (r.left + r.right) as f32 / 2.0,
        (r.top + r.bottom) as f32 / 2.0,
    )
}

/// Mean approach speeds (px/s, `(x-axis, y-axis)`) over the cursor history
/// window (user spec round 7): the TOTAL displacement along each axis across
/// the whole window divided by the total window duration — the per-tick
/// maximum is gone, so single-tick spikes no longer fake a fast knock, and
/// motion sliding ALONG a wall contributes ~0 on that wall's normal axis
/// (the caller picks the component perpendicular to the struck wall).
/// Guard: windows shorter than [`MEAN_WINDOW_MIN_DT_MS`] report (0, 0)
/// instead of dividing by a tiny `total_dt`. Pure.
fn window_mean_speeds(history: &std::collections::VecDeque<(u64, i32, i32)>) -> (f32, f32) {
    let (Some(&(t0, x0, y0)), Some(&(t1, x1, y1))) = (history.front(), history.back()) else {
        return (0.0, 0.0);
    };
    let total_dt = t1.saturating_sub(t0);
    if total_dt < MEAN_WINDOW_MIN_DT_MS {
        return (0.0, 0.0);
    }
    let secs = total_dt as f32 / 1000.0;
    ((x1 - x0).abs() as f32 / secs, (y1 - y0).abs() as f32 / secs)
}

/// Inward distance (px) of a cursor from an outer edge line: how far the
/// cursor has moved INSIDE the wall (toward the side it came from). `inward`
/// is the sign along the normal axis captured at block time (the cursor's
/// previous-position side), so the tie case where the edge line's fixed
/// coordinate equals the virtual-screen center still resolves correctly
/// (QA MINOR fix round). Used for hysteresis re-arming (user spec round 4).
/// Pure.
fn edge_inward_distance(vertical: bool, fixed: i32, inward: f32, cx: i32, cy: i32) -> f32 {
    if vertical {
        (cx as f32 - fixed as f32) * inward
    } else {
        (cy as f32 - fixed as f32) * inward
    }
}

/// Membrane segments for a monitor set (rebuilt with the topology). Long
/// walls are subdivided (~36 px sub-segments, user spec round 4) so a knock
/// wave lights a LOCAL arc instead of a whole 2048 px wall.
fn membrane_of(monitors: &[MonitorRect]) -> Vec<membrane::Segment> {
    let rects: Vec<membrane::Rect> = monitors
        .iter()
        .map(|m| membrane::Rect {
            left: m.left,
            top: m.top,
            right: m.right,
            bottom: m.bottom,
        })
        .collect();
    membrane::subdivide(&membrane::build(&rects), membrane::SUBDIVIDE_TARGET_PX)
}

/// Unsubdivided internal monitor seams (`seg.seam == true`), used for soft
/// liquid-membrane transitions (ripples + droplets) without hard knock sparks.
fn seams_of(monitors: &[MonitorRect]) -> Vec<membrane::Segment> {
    membrane::build(&monitor_rects(monitors))
        .into_iter()
        .filter(|s| s.seam)
        .collect()
}

/// Ball spawn point (stage 5.1): the primary monitor's center (fallback:
/// the virtual-screen center).
fn spawn_point(monitors: &[MonitorRect]) -> (f32, f32) {
    if let Some(primary) = monitors.iter().find(|m| m.primary) {
        return (
            (primary.left + primary.right) as f32 / 2.0,
            (primary.top + primary.bottom) as f32 / 2.0,
        );
    }
    let bounds = virtual_rect(monitors);
    (
        (bounds.left + bounds.right) as f32 / 2.0,
        (bounds.top + bounds.bottom) as f32 / 2.0,
    )
}

/// Process-start monotonic clock (ms). Shared with the main render loop.
pub fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Dev telemetry (TONARIA_STALE_LOG=1): stale-peer lifecycle
/// (stale -> breathing glyph -> removal), compiled out of release; mirrors the
/// resync/reconnect telemetry pattern (issue 006 runtime gate).
#[cfg(feature = "dev")]
fn stale_telemetry(event: &str) {
    if std::env::var_os("TONARIA_STALE_LOG").is_some() {
        eprintln!("tonaria-stale: {event}");
    }
}

#[cfg(not(feature = "dev"))]
fn stale_telemetry(_event: &str) {}

/// Dev telemetry (TONARIA_AFK_LOG=1): AFK edge transitions, compiled out of
/// release; mirrors the stale/resync telemetry pattern (stage-4 runtime gate).
#[cfg(feature = "dev")]
fn afk_telemetry(event: &str) {
    if std::env::var_os("TONARIA_AFK_LOG").is_some() {
        eprintln!("tonaria-afk: {event}");
    }
}

#[cfg(not(feature = "dev"))]
fn afk_telemetry(_event: &str) {}

/// Dev telemetry (TONARIA_TOY_LOG=1): knock/push lifecycle, compiled out of
/// release; mirrors the stale/afk telemetry pattern (stage-5 runtime gate).
#[cfg(feature = "dev")]
fn toy_telemetry(event: &str) {
    if std::env::var_os("TONARIA_TOY_LOG").is_some() {
        eprintln!("tonaria-toy: {event}");
    }
}

#[cfg(not(feature = "dev"))]
fn toy_telemetry(_event: &str) {}

/// Dev sandbox: wall-hit highlight fade duration (ms).
#[cfg(feature = "dev")]
const SANDBOX_HIGHLIGHT_MS: u64 = 450;

/// Dev sandbox: throttled interval (ms) for the out-of-view distance sample
/// (`[BOT_VIEWPORT_DISTANCE]`) — bounded telemetry while the cursor stays
/// outside the bot view, never a per-frame stream.
#[cfg(feature = "dev")]
const SANDBOX_OUT_REPORT_MS: u64 = 500;

/// Dev net-debug: does any diagnostic visual (HUD, sync dot, trail, snap, or
/// error vector) touch this monitor? Checked independently in `render_scene`
/// (PITFALLS per-monitor render gate).
#[cfg(feature = "dev")]
fn net_debug_touches(scene: &Scene, monitor: MonitorRect) -> bool {
    let Some(debug) = &scene.net_debug else {
        return false;
    };
    if debug.hud_origin == Some((monitor.left, monitor.top)) && !debug.hud_lines.is_empty() {
        return true;
    }
    let in_monitor = |x: f32, y: f32| {
        x >= monitor.left as f32 - CULL_MARGIN
            && x <= monitor.right as f32 + CULL_MARGIN
            && y >= monitor.top as f32 - CULL_MARGIN
            && y <= monitor.bottom as f32 + CULL_MARGIN
    };
    let seg_hits = |ax: f32, ay: f32, bx: f32, by: f32| {
        let min_x = ax.min(bx);
        let max_x = ax.max(bx);
        let min_y = ay.min(by);
        let max_y = ay.max(by);
        max_x >= monitor.left as f32 - CULL_MARGIN
            && min_x <= monitor.right as f32 + CULL_MARGIN
            && max_y >= monitor.top as f32 - CULL_MARGIN
            && min_y <= monitor.bottom as f32 + CULL_MARGIN
    };
    debug.sync_dots.iter().any(|d| in_monitor(d.x, d.y))
        || debug
            .local_segments
            .iter()
            .any(|s| seg_hits(s.ax, s.ay, s.bx, s.by))
        || debug
            .trail_segments
            .iter()
            .any(|s| seg_hits(s.ax, s.ay, s.bx, s.by))
        || debug
            .whiskers
            .iter()
            .any(|w| seg_hits(w.ax, w.ay, w.bx, w.by))
        || debug.snaps.iter().any(|s| seg_hits(s.ax, s.ay, s.bx, s.by))
        || debug
            .error_vectors
            .iter()
            .any(|v| seg_hits(v.ax, v.ay, v.bx, v.by))
}

/// Dev sandbox: does any dev-only sandbox element (dashed 4:3 frame, wall-hit
/// highlight, bot) touch this monitor? Production elements (indicators,
/// ripples, droplets) are gated unconditionally in `render_scene`.
#[cfg(feature = "dev")]
fn sandbox_touches(scene: &Scene, monitor: MonitorRect) -> bool {
    let in_monitor = |x: f32, y: f32| {
        x >= monitor.left as f32 - CULL_MARGIN
            && x <= monitor.right as f32 + CULL_MARGIN
            && y >= monitor.top as f32 - CULL_MARGIN
            && y <= monitor.bottom as f32 + CULL_MARGIN
    };
    if let Some(frame) = &scene.sandbox_frame {
        let frame_hits_monitor = frame.left <= monitor.right as f32 + CULL_MARGIN
            && frame.right >= monitor.left as f32 - CULL_MARGIN
            && frame.top <= monitor.bottom as f32 + CULL_MARGIN
            && frame.bottom >= monitor.top as f32 - CULL_MARGIN;
        if frame_hits_monitor
            || frame
                .hits
                .iter()
                .any(|hit| in_monitor(hit.ax, hit.ay) || in_monitor(hit.bx, hit.by))
        {
            return true;
        }
    }
    if let Some(bot) = scene.sandbox_bot {
        if in_monitor(bot.x, bot.y) {
            return true;
        }
    }
    false
}

/// Dev sandbox telemetry: the stand is explicitly opted into via `--sandbox`,
/// so its transition log prints unconditionally. The events are DISCRETE
/// transitions (wall/seam crossings, bot wall hits, view enter/exit) — never
/// a continuous cursor stream (PITFALLS "Cursor coordinate streams ... never
/// log them"). Compiled out of release.
#[cfg(feature = "dev")]
fn sandbox_telemetry(event: &str) {
    eprintln!("tonaria-sandbox: {event}");
}

/// Dev sandbox: edge name for the telemetry log.
#[cfg(feature = "dev")]
fn edge_name(edge: sandbox::ViewEdge) -> &'static str {
    match edge {
        sandbox::ViewEdge::Left => "left",
        sandbox::ViewEdge::Right => "right",
        sandbox::ViewEdge::Top => "top",
        sandbox::ViewEdge::Bottom => "bottom",
        sandbox::ViewEdge::Corner => "corner",
    }
}

/// Plain rects from the monitor topology (physical virtual-screen px).
fn monitor_rects(monitors: &[MonitorRect]) -> Vec<membrane::Rect> {
    monitors
        .iter()
        .map(|m| membrane::Rect {
            left: m.left,
            top: m.top,
            right: m.right,
            bottom: m.bottom,
        })
        .collect()
}

/// Per-peer off-screen indicator tracking (production): remembers whether the
/// peer was inside my monitors, its damped `inner_rect` indicator position,
/// the edge/monitor rect it sits on (for inward ripples + retraction on
/// return), and the elastic pop-in spawn clock.
#[derive(Debug, Default)]
struct PeerOffscreenState {
    inside: Option<bool>,
    smooth_pos: Option<(f32, f32)>,
    edge: Option<offscreen::ViewEdge>,
    monitor_rect: Option<membrane::Rect>,
    spawn_ms: Option<u64>,
}

/// One live membrane rupture ripple segment (production): colored by the peer
/// that triggered it, fading over [`offscreen::RIPPLE_LIFE_MS`].
struct MembraneRipple {
    a: (f32, f32),
    b: (f32, f32),
    color: (f32, f32, f32),
    start_ms: u64,
}

/// One live glowing droplet (production): optional owning `session` lets
/// retraction droplets chase that peer's live interpolated cursor every tick.
struct PeerDroplet {
    session: Option<u16>,
    color: (f32, f32, f32),
    droplet: offscreen::Droplet,
}

/// Cyan debug palette shared by the dev `--sandbox` stand.
#[cfg(feature = "dev")]
const SANDBOX_CYAN: (f32, f32, f32) = (0.35, 0.85, 1.0);

/// Dev sandbox: the host monitor for the virtual 4:3 view — the primary,
/// falling back to the largest monitor when no primary is flagged.
fn primary_rect(monitors: &[MonitorRect]) -> Option<membrane::Rect> {
    let pick = monitors.iter().find(|m| m.primary).or_else(|| {
        monitors
            .iter()
            .max_by_key(|m| (m.right - m.left) as i64 * (m.bottom - m.top) as i64)
    })?;
    Some(membrane::Rect {
        left: pick.left,
        top: pick.top,
        right: pick.right,
        bottom: pick.bottom,
    })
}

/// Dev sandbox state: the virtual 4:3 neighbor stand (topology, bot,
/// classification memory, live hit highlights).
#[cfg(feature = "dev")]
struct SandboxState {
    /// The virtual 4:3 neighbor screen (virtual-screen physical px).
    view: membrane::Rect,
    bot: BotSim,
    /// Last local cursor sample (previous point for strict-crossing
    /// classification).
    last_cursor: Option<(i32, i32)>,
    /// Last inside/outside state of the bot view (`None` = prime silently on
    /// the next tick: startup, topology rebuild, resume).
    cursor_inside: Option<bool>,
    /// Hysteresis-blocked outer wall edge lines (wall contacts log once per
    /// episode; a wall re-arms once the cursor moves
    /// [`sandbox::WALL_REARM_PX`] away from its edge line).
    blocked_walls: Vec<membrane::EdgeLine>,
    /// Damped indicator position (virtual-screen physical px): the drawn
    /// off-screen indicator glides toward the inset target (the boundary anchor
    /// moved [`sandbox::INDICATOR_INSET_PX`] inside) instead of jittering with
    /// the mouse (`None` = re-prime on the next outside tick).
    proj_smooth: Option<(f32, f32)>,
    /// The edge the indicator currently sits on (for the ENTER inward ripple +
    /// retract droplet). Updated on every outside tick.
    beacon_edge: Option<sandbox::ViewEdge>,
    /// Spawn clock for the elastic indicator appearance (set on the EXIT
    /// transition, `None` while inside).
    indicator_spawn_ms: Option<u64>,
    /// Throttle clock for the out-of-view distance sample (0 = report the
    /// next outside tick immediately).
    last_out_report_ms: u64,
    highlights: Vec<SandboxHighlight>,
    /// Step 3: membrane rupture ripples (seam / viewport exit / enter).
    ripples: Vec<SandboxRipple>,
    /// Step 3: glowing droplets (seam ejection / beacon retraction).
    droplets: Vec<sandbox::Droplet>,
    last_tick_ms: u64,
}

/// One membrane rupture ripple segment (step 3): a soft band along a
/// boundary/seam line, fading via `start_ms` over [`sandbox::RIPPLE_LIFE_MS`].
#[cfg(feature = "dev")]
struct SandboxRipple {
    a: (f32, f32),
    b: (f32, f32),
    start_ms: u64,
}

/// One live wall-hit highlight on the sandbox frame (fade via `start_ms`).
#[cfg(feature = "dev")]
struct SandboxHighlight {
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    start_ms: u64,
}

/// Dev sandbox bootstrap: the crossing topology (unsubdivided membrane), the
/// 4:3 view centered on the primary, and the startup telemetry line. `None`
/// when no usable host monitor exists (the flag is then ignored with a log).
#[cfg(feature = "dev")]
fn init_sandbox(monitors: &[MonitorRect]) -> Option<(SandboxState, Vec<membrane::Segment>)> {
    let rects = monitor_rects(monitors);
    let crossings = sandbox::crossing_topology(&rects);
    let host = primary_rect(monitors)?;
    let view = sandbox::bot_view_rect(host)?;
    let seams = crossings.iter().filter(|seg| seg.seam).count();
    sandbox_telemetry(&format!(
        "active; bot view {}x{} at ({},{})-({},{}) on primary; topology {} segments ({} seams)",
        view.right - view.left,
        view.bottom - view.top,
        view.left,
        view.top,
        view.right,
        view.bottom,
        crossings.len(),
        seams
    ));
    Some((
        SandboxState {
            view,
            bot: BotSim::new(view),
            last_cursor: None,
            cursor_inside: None,
            blocked_walls: Vec::new(),
            proj_smooth: None,
            beacon_edge: None,
            indicator_spawn_ms: None,
            last_out_report_ms: 0,
            highlights: Vec::new(),
            ripples: Vec::new(),
            droplets: Vec::new(),
            last_tick_ms: 0,
        },
        crossings,
    ))
}

#[cfg(feature = "dev")]
/// Virtual-screen bounds from the monitor topology (physical pixels).
fn virtual_bounds(monitors: &[MonitorRect]) -> Bounds {
    let left = monitors.iter().map(|m| m.left).min().unwrap_or(0);
    let top = monitors.iter().map(|m| m.top).min().unwrap_or(0);
    let right = monitors.iter().map(|m| m.right).max().unwrap_or(0);
    let bottom = monitors.iter().map(|m| m.bottom).max().unwrap_or(0);
    Bounds::new(left as f32, top as f32, right as f32, bottom as f32)
}

#[cfg(feature = "dev")]
/// Interpolation slots seeded for fake-peer sessions.
struct FakePeerSlots {
    peer_slots: HashMap<u16, usize>,
    motions: Vec<PeerMotion>,
    legacy_motions: Vec<LegacyPeerMotion>,
    prev_positions: Vec<Option<(f32, f32)>>,
    /// Click pulse start (ms) per slot; `None` = no pulse in flight.
    click_ms: Vec<Option<u64>>,
    /// Last emitted button bit per slot (rising-edge detection).
    prev_buttons: Vec<u8>,
}

#[cfg(feature = "dev")]
/// Build the interpolation slots for the fake-peer sessions. Fake peers go
/// through the same buffered playback as network peers: the jitter buffer +
/// spline interpolation is what makes their motion smooth (zero-delay
/// playback extrapolates along chords and snaps on every sample — visibly
/// jerky; see issue 005 implementation notes).
fn init_fake_slots(fake: &Option<FakePeerSim>) -> FakePeerSlots {
    let mut slots = FakePeerSlots {
        peer_slots: HashMap::new(),
        motions: Vec::new(),
        legacy_motions: Vec::new(),
        prev_positions: Vec::new(),
        click_ms: Vec::new(),
        prev_buttons: Vec::new(),
    };
    if fake.is_some() {
        for index in 0..FAKE_PEER_COUNT {
            let slot = slots.motions.len();
            slots.motions.push(PeerMotion::new());
            slots.legacy_motions.push(LegacyPeerMotion::new());
            slots.prev_positions.push(None);
            slots.click_ms.push(None);
            slots.prev_buttons.push(0);
            slots
                .peer_slots
                .insert(FAKE_SESSION_BASE + index as u16, slot);
        }
    }
    slots
}

#[cfg(feature = "dev")]
/// Reset the fake peers' motion slots so a reseeded sim (whose seq restarts
/// at 1) is not dropped by warmed buffers (`PeerMotion` drops seq <= last).
fn reset_fake_slots(
    peer_slots: &HashMap<u16, usize>,
    motions: &mut [PeerMotion],
    prev_positions: &mut [Option<(f32, f32)>],
    click_ms: &mut [Option<u64>],
    prev_buttons: &mut [u8],
) {
    for index in 0..FAKE_PEER_COUNT {
        let session = FAKE_SESSION_BASE + index as u16;
        if let Some(&slot) = peer_slots.get(&session) {
            motions[slot] = PeerMotion::new();
            prev_positions[slot] = None;
            click_ms[slot] = None;
            prev_buttons[slot] = 0;
        }
    }
}

/// Drop motion slots for sessions absent from a JOINED snapshot. Peers that
/// left while the client slept never delivered PeerLeave, so the post-resync
/// snapshot is the only authoritative roster; orphaned motion entries stay in
/// the vec (bounded, mirrors the PeerLeave path).
fn prune_stale_slots(peer_slots: &mut HashMap<u16, usize>, live_sessions: &[u16]) {
    peer_slots.retain(|session, _| live_sessions.contains(session));
}

/// Sessions whose last sample is older than the stale-removal threshold
/// (5 s safety net; PEER_LEAVE is the authoritative removal — issue 006).
fn stale_removals(
    peer_slots: &HashMap<u16, usize>,
    motions: &[PeerMotion],
    now_ms: u64,
) -> Vec<(u16, u64)> {
    peer_slots
        .iter()
        .filter_map(|(session, slot)| {
            let age = motions[*slot].age_ms(now_ms)?;
            (age > STALE_REMOVE_MS).then_some((*session, age))
        })
        .collect()
}

/// Reset receiver state that goes stale across a discontinuity
/// (sleep/resume resync and JOINED rejoin — issue 006): the dedup ring and
/// every seq gate are stale across a rejoin (the server reuses session ids
/// and a rejoined peer restarts seq at 1 — stale entries would false-drop
/// its first samples), and rendered positions / click pulses belong to the
/// previous membership. Pure and unit-tested.
fn reset_receiver_state(
    dedup: &mut DedupRing,
    motions: &mut [PeerMotion],
    prev_positions: &mut [Option<(f32, f32)>],
    click_ms: &mut [Option<u64>],
    prev_buttons: &mut [u8],
) {
    dedup.clear();
    for motion in motions.iter_mut() {
        motion.reset();
    }
    prev_positions.fill(None);
    click_ms.fill(None);
    prev_buttons.fill(0);
}

pub struct App {
    gpu: Rc<GpuContext>,
    monitors: Vec<MonitorRect>,
    overlays: Vec<OverlayWindow>,
    /// Render-loop pacing (ms), derived from the fastest monitor's refresh
    /// rate; recomputed on topology rebuild.
    frame_interval_ms: u64,
    net: Option<NetThread>,
    /// Persisted user configuration (`%LOCALAPPDATA%\SolarStub\Tonaria\config.toml`).
    config: AppConfig,
    /// Active room code label for the tray status line (CLI or config).
    active_room: Option<String>,
    /// Active shareable invite string (CLI or config).
    active_invite: Option<String>,
    roster: Roster,
    dedup: DedupRing,
    /// session -> motion slot.
    peer_slots: HashMap<u16, usize>,
    motions: Vec<PeerMotion>,
    prev_positions: Vec<Option<(f32, f32)>>,
    /// Click pulse start (ms) per slot (dev fake peers emit button bits;
    /// network peers do not carry clicks yet).
    click_ms: Vec<Option<u64>>,
    /// Last emitted button bit per slot (rising-edge detection).
    prev_buttons: Vec<u8>,
    /// Adaptive local POS send scheduler (60/45/30 Hz + brake/stop flush).
    pos_sender: PosSender,
    /// Forces one render frame when a peer slot was removed (PEER_LEAVE or
    /// the 5 s stale removal): the scene no longer contains the cursor, so
    /// without this the last committed frame would keep its pixels (ghost).
    slots_dirty: bool,
    /// session -> stale phase (0 fresh / 1 stale), used only to log the
    /// stale lifecycle transitions once per episode (dev telemetry).
    stale_watch: HashMap<u16, u8>,
    /// Local AFK machine (stage 4): idle threshold -> awake/asleep edges.
    afk: AfkMachine,
    /// session -> monotonic ms when the peer's ASLEEP frame was received.
    /// Presence = the peer is asleep (drives the zZz + hover idle time).
    asleep: HashMap<u16, u64>,
    /// Click-capture mode (stage 5): false = hollow (click-through,
    /// proximity interactions only), true = active (overlay captures
    /// clicks). Tray toggle; default hollow.
    capture_mode: bool,
    /// Own session id from the JOINED header (local flash color).
    self_session: Option<u16>,
    /// Membrane topology (stage 5.1), rebuilt with the monitor set.
    membrane: Vec<membrane::Segment>,
    /// Unsubdivided internal seams between adjacent local monitors (issue 009):
    /// crossings emit soft liquid-membrane ripples/droplets, not hard knocks.
    unsubdivided_seams: Vec<membrane::Segment>,
    /// Received spatial monitor layouts per peer session (issues 007 + 009).
    /// Stored in wire `SpatialRect`s so local topology rebuilds re-map cleanly.
    peer_layouts: HashMap<u16, Vec<SpatialRect>>,
    /// Previous cursor sample (position + time) for knock detection and
    /// cursor speed (ball pushes).
    cursor_prev: Option<(i32, i32, u64)>,
    /// Recent cursor samples `(t_ms, x, y)` within [`PEAK_WINDOW_MS`]: the
    /// knock velocity is the MEAN perpendicular approach speed over this
    /// window (user spec round 7), not the single last tick.
    cursor_history: std::collections::VecDeque<(u64, i32, i32)>,
    /// Hysteresis-blocked outer edge lines (user spec round 4): after a
    /// contact knock, a wall is blocked until the cursor moves
    /// [`membrane::HYSTERESIS_INWARD_PX`] inside it — edge grinding dies.
    /// Each entry pairs the edge line with the inward SIGN along the normal
    /// axis (the side the cursor came from), determined at block time —
    /// robust to the edge-line-equals-virtual-center tie case (QA MINOR fix
    /// round), which the center-based direction resolved wrongly.
    blocked_edges: Vec<(membrane::EdgeLine, f32)>,
    /// Independent impact waves (stage 5.1, RGB-strip model): each hit adds
    /// a wave; they fade in place, sum additively, drop at zero light.
    waves: Vec<ImpactWave>,
    /// Impact sparks (stage 5.1): live particle streaks.
    sparks: Vec<sparks::Spark>,
    /// Room ball (stage 5.1 / issue 008): locally simulated with authoritative
    /// spatial state snapshots from the last pusher.
    ball: Ball,
    /// Ball rendered position at the previous tick (movement detection).
    ball_prev: (f32, f32),
    /// Last ball push sent (ms): push cooldown.
    last_ball_push_ms: u64,
    /// True while this client is the active ball authority (last pusher).
    ball_is_authority: bool,
    /// Last authoritative `TOY_KIND_STATE` snapshot sent (ms).
    ball_last_sync_ms: u64,
    /// True if the ball was moving on the previous tick (triggers final rest snapshot).
    ball_was_moving: bool,
    /// Wrap-aware `(session, seq)` guard for incoming ball snapshots.
    ball_remote_seq: Option<(u16, u16)>,
    /// Previous tick time (ms): ball integration step.
    last_tick_ms: u64,
    /// Per-overlay content flag (stage-1 ghost-clear pattern, extended for
    /// stage 5): an overlay renders while it contains cursors/ball/flashes,
    /// plus one final frame after they leave (so stale pixels get cleared).
    overlay_had_content: Vec<bool>,
    /// Per-overlay flag tracking whether the last committed frame on that
    /// monitor contained the ball (prevents ghost/doubled balls on fast seam
    /// crossings or teleports, issue 008).
    overlay_ball_drawn: Vec<bool>,
    /// Per-peer off-screen indicator state (production): tracks visibility
    /// transitions, damped edge-clamped indicator position, and pop-in clock.
    peer_offscreen: HashMap<u16, PeerOffscreenState>,
    /// Live membrane rupture ripples from peer viewport exits/enters.
    ripples: Vec<MembraneRipple>,
    /// Live glowing droplets (peer indicator retractions tracking live cursors).
    droplets: Vec<PeerDroplet>,
    /// Local game / cursor-capture detector (issue 012).
    game_state: GameStateMachine,
    /// Last timestamp (ms) `win::input::poll_game_signals` ran.
    last_game_poll_ms: u64,
    /// Last seen foreground window handle (triggers immediate topmost re-assert
    /// on borderless game focus changes).
    last_fg_hwnd: isize,
    /// Last timestamp (ms) overlays re-asserted `HWND_TOPMOST`.
    last_topmost_ms: u64,
    /// Last game-status flag bits sent in `POS.flags`.
    last_sent_game_flags: u8,
    /// Last keepalive POS sent while captured in a game.
    last_park_keepalive_ms: u64,
    /// Latest `FLAG_IN_GAME | FLAG_GAME_CAPTURED` bits per peer session.
    peer_game_flags: HashMap<u16, u8>,
    /// Smooth visual glide position for peers entering/exiting the parking bay.
    peer_park_pos: HashMap<u16, (f32, f32)>,
    /// Per-peer network statistics tracker (todo 004).
    net_stats: NetStatsTracker,
    /// Opt-in top-left network stats HUD visibility (toggled via tray).
    net_stats_visible: bool,
    /// Last timestamp (ms) HUD text lines were rebuilt.
    net_stats_last_refresh_ms: u64,
    /// Cached formatted HUD lines (zero work when HUD is hidden).
    net_stats_cached_lines: Vec<(String, (f32, f32, f32))>,
    /// Last rendered bottom-right updater toast (drives change + clear frames).
    last_toast: Option<SceneToast>,
    /// Room "Activities" ("Дела") state machine + Ping-Pong match (todos 007 + 008).
    activity: ActivityManager,
    /// Tracks activity visibility transitions for tray label sync & ghost-clear.
    activity_was_active: bool,
    #[cfg(feature = "dev")]
    fake: Option<FakePeerSim>,
    /// Dev sandbox (`--sandbox`): the virtual 4:3 neighbor debug stand.
    #[cfg(feature = "dev")]
    sandbox: Option<SandboxState>,
    /// Dev sandbox: unsubdivided membrane topology for wall/seam crossing
    /// classification (rebuilt with the topology).
    #[cfg(feature = "dev")]
    sandbox_crossings: Vec<membrane::Segment>,
    /// Dev netcode diagnostic overlay (`--net-debug`): dual trajectories,
    /// deviation whiskers, snap flashes, and live A/B comparison HUD.
    #[cfg(feature = "dev")]
    net_debug: Option<NetDebugState>,
    /// Dev-only legacy netcode buffers for live F9 A/B comparison (`--net-debug`).
    #[cfg(feature = "dev")]
    legacy_motions: Vec<LegacyPeerMotion>,
    #[cfg(feature = "dev")]
    legacy_pos_sender: LegacyPosSender,
}

impl App {
    pub fn new() -> Result<Self, OverlayError> {
        let gpu = Rc::new(GpuContext::create()?);
        let mut monitors = enumerate();
        // Primary monitor last so its overlay sits on top among topmost peers.
        monitors.sort_by_key(|monitor| monitor.primary);
        if monitors.is_empty() {
            return Err(OverlayError::Msg("no monitors found".into()));
        }
        let mut overlays = Vec::with_capacity(monitors.len());
        for monitor in &monitors {
            // Stage 5: hollow mode is the default (click-through).
            overlays.push(OverlayWindow::create(gpu.clone(), *monitor, false)?);
        }

        let args: Vec<String> = std::env::args().skip(1).collect();
        let cli_net = crate::net::parse_net_args(&args).map_err(OverlayError::Msg)?;
        let mut config = config::load();

        #[cfg(feature = "dev")]
        let has_dev_mode = args
            .iter()
            .any(|arg| arg == "--fake-peers" || arg == "--sandbox");
        #[cfg(not(feature = "dev"))]
        let has_dev_mode = false;

        // Priority: CLI flags > saved config.toml > first-run compact dialog.
        // Local dev modes (--fake-peers / --sandbox) stay offline unless
        // explicit CLI net flags are passed (otherwise a saved config.toml
        // connects to the real room and its JOINED snapshot prunes fake slots).
        let effective_net = if let Some(cli) = cli_net {
            Some(cli)
        } else if has_dev_mode {
            None
        } else if let Some(saved) = config.to_net_config() {
            Some(saved)
        } else if let Some(updated) = crate::win::dialog::show_room_dialog(&config) {
            config = updated;
            config.to_net_config()
        } else {
            None
        };

        let active_room = effective_net
            .as_ref()
            .and_then(|c| std::str::from_utf8(&c.room).ok())
            .map(|s| s.to_ascii_uppercase());
        let active_invite = effective_net.as_ref().map(|c| {
            config::format_invite(&config::Invite {
                server: c.server.clone(),
                room: c.room,
                secret: c.room_secret,
            })
        });
        let net = match effective_net {
            Some(ref net_cfg) => NetThread::spawn(net_cfg).ok(),
            None => None,
        };

        #[cfg(feature = "dev")]
        let fake = args
            .iter()
            .any(|arg| arg == "--fake-peers")
            .then(|| FakePeerSim::new(FAKE_PEER_COUNT, virtual_bounds(&monitors)));

        // Dev sandbox (`--sandbox`): the virtual 4:3 neighbor debug stand —
        // independent of the net flags (the local classifier runs offline).
        #[cfg(feature = "dev")]
        let (sandbox, sandbox_crossings) = if args.iter().any(|arg| arg == "--sandbox") {
            match init_sandbox(&monitors) {
                Some((sb, crossings)) => (Some(sb), crossings),
                None => {
                    eprintln!("tonaria-sandbox: --sandbox ignored (no usable primary monitor)");
                    (None, Vec::new())
                }
            }
        } else {
            (None, Vec::new())
        };

        #[cfg(feature = "dev")]
        let net_debug = args
            .iter()
            .any(|arg| arg == "--net-debug")
            .then(NetDebugState::new);

        #[cfg(feature = "dev")]
        let FakePeerSlots {
            peer_slots,
            motions,
            legacy_motions,
            prev_positions,
            click_ms,
            prev_buttons,
        } = init_fake_slots(&fake);
        #[cfg(not(feature = "dev"))]
        let (peer_slots, motions, prev_positions, click_ms, prev_buttons) = (
            HashMap::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let frame_interval_ms = frame_interval_from_hz(crate::win::monitors::max_refresh_hz());

        // Stage 5.1: membrane topology + ball spawn (primary monitor center;
        // fallback: virtual-screen center).
        let membrane = membrane_of(&monitors);
        let unsubdivided_seams = seams_of(&monitors);
        let spawn = spawn_point(&monitors);
        let ball = Ball::spawn(spawn.0, spawn.1);
        let overlay_count = overlays.len();

        Ok(Self {
            gpu,
            monitors,
            overlays,
            frame_interval_ms,
            net,
            config,
            active_room,
            active_invite,
            roster: Roster::new(),
            dedup: DedupRing::new(),
            peer_slots,
            motions,
            prev_positions,
            click_ms,
            prev_buttons,
            pos_sender: PosSender::new(),
            slots_dirty: false,
            stale_watch: HashMap::new(),
            afk: AfkMachine::new(),
            asleep: HashMap::new(),
            capture_mode: false,
            self_session: None,
            membrane,
            unsubdivided_seams,
            peer_layouts: HashMap::new(),
            cursor_prev: None,
            cursor_history: std::collections::VecDeque::new(),
            blocked_edges: Vec::new(),
            waves: Vec::new(),
            sparks: Vec::new(),
            ball,
            ball_prev: spawn,
            last_ball_push_ms: 0,
            ball_is_authority: false,
            ball_last_sync_ms: 0,
            ball_was_moving: false,
            ball_remote_seq: None,
            last_tick_ms: 0,
            overlay_had_content: vec![false; overlay_count],
            overlay_ball_drawn: vec![false; overlay_count],
            peer_offscreen: HashMap::new(),
            ripples: Vec::new(),
            droplets: Vec::new(),
            game_state: GameStateMachine::new(),
            last_game_poll_ms: 0,
            last_fg_hwnd: 0,
            last_topmost_ms: 0,
            last_sent_game_flags: 0,
            last_park_keepalive_ms: 0,
            peer_game_flags: HashMap::new(),
            peer_park_pos: HashMap::new(),
            net_stats: NetStatsTracker::new(),
            net_stats_visible: false,
            net_stats_last_refresh_ms: 0,
            net_stats_cached_lines: Vec::new(),
            last_toast: None,
            activity: ActivityManager::new(),
            activity_was_active: false,
            #[cfg(feature = "dev")]
            fake,
            #[cfg(feature = "dev")]
            sandbox,
            #[cfg(feature = "dev")]
            sandbox_crossings,
            #[cfg(feature = "dev")]
            net_debug,
            #[cfg(feature = "dev")]
            legacy_motions,
            #[cfg(feature = "dev")]
            legacy_pos_sender: LegacyPosSender::new(),
        })
    }

    /// Render-loop pacing (ms), derived from the fastest monitor's refresh
    /// rate (see [`frame_interval_from_hz`]).
    pub fn frame_interval_ms(&self) -> u64 {
        self.frame_interval_ms
    }

    /// Configured update channel (`stable` / `beta`).
    pub fn update_channel(&self) -> UpdateChannel {
        self.config.channel
    }

    /// True when the beta update channel is enabled.
    pub fn beta_channel(&self) -> bool {
        self.config.channel == UpdateChannel::Beta
    }

    /// True when relay-only transport is enabled (direct P2P disabled, todo 005).
    pub fn relay_only(&self) -> bool {
        self.config.relay_only
    }

    /// Human-readable Russian tray status line.
    pub fn status_label(&self) -> String {
        if self.net.is_none() {
            return "Нет связи".to_string();
        }
        match (self.self_session, &self.active_room) {
            (Some(_), Some(room)) => format!("Подключено: {room} ({})", self.roster.len() + 1),
            _ => "Подключение…".to_string(),
        }
    }

    fn sync_tray_status(&self) {
        crate::win::tray::set_status_text(&self.status_label());
    }

    /// Clear any active room activity and schedule a ghost-clear frame.
    fn clear_activity(&mut self) {
        self.activity.clear();
        if self.activity_was_active {
            self.activity_was_active = false;
            crate::win::tray::set_activity_active(false);
            self.overlay_had_content.fill(true);
            self.slots_dirty = true;
        }
    }

    /// Switch to a new `AppConfig` (from the compact room/nick dialog) and
    /// reconnect live without restarting the process.
    fn reconnect_with(&mut self, cfg: AppConfig) {
        self.clear_activity();
        self.config = cfg;
        self.net = None;
        self.self_session = None;
        self.roster = Roster::new();
        self.peer_slots.clear();
        self.stale_watch.clear();
        self.asleep.clear();
        self.peer_offscreen.clear();
        self.peer_layouts.clear();
        self.peer_game_flags.clear();
        self.peer_park_pos.clear();
        self.net_stats.clear();
        self.game_state.reset();
        self.last_sent_game_flags = 0;
        self.ball_is_authority = false;
        self.ball_was_moving = false;
        self.ball_remote_seq = None;
        self.ripples.clear();
        self.droplets.clear();
        #[cfg(feature = "dev")]
        if let Some(dbg) = self.net_debug.as_mut() {
            dbg.clear();
        }
        self.dedup.clear();
        self.pos_sender.reset();
        #[cfg(feature = "dev")]
        {
            self.legacy_pos_sender.reset();
            for m in &mut self.legacy_motions {
                m.reset();
            }
        }
        self.slots_dirty = true;

        if let Some(net_cfg) = self.config.to_net_config() {
            self.active_room = std::str::from_utf8(&net_cfg.room)
                .ok()
                .map(|s| s.to_ascii_uppercase());
            self.active_invite = Some(config::format_invite(&config::Invite {
                server: net_cfg.server.clone(),
                room: net_cfg.room,
                secret: net_cfg.room_secret,
            }));
            self.net = NetThread::spawn(&net_cfg).ok();
        } else {
            self.active_room = None;
            self.active_invite = None;
        }
        self.sync_tray_status();
    }

    /// Initial frame (surfaces commit once before the first tick): the
    /// resting ball. The membrane is invisible by default (user decision
    /// 2026-12-22 — it manifests only as the knock wave), so nothing else
    /// is drawn here.
    pub fn render_initial(&mut self) -> Result<(), OverlayError> {
        let (bx, by) = self.ball.render_pos();
        let scene = Scene {
            ball: Some(SceneBall { x: bx, y: by }),
            ..Default::default()
        };
        for (index, overlay) in self.overlays.iter().enumerate() {
            overlay.render_scene(&scene)?;
            let monitor = self.monitors[index];
            self.overlay_ball_drawn[index] = bx >= monitor.left as f32 - CULL_MARGIN
                && bx <= monitor.right as f32 + CULL_MARGIN
                && by >= monitor.top as f32 - CULL_MARGIN
                && by <= monitor.bottom as f32 + CULL_MARGIN;
        }
        Ok(())
    }

    /// Rebuild overlays for the current display topology (WM_DISPLAYCHANGE /
    /// WM_DPICHANGED). Peer sessions and motion buffers persist; only the
    /// window set and monitor spans change. New positions land on the next
    /// POS samples (interpolation buffers hold old-topology coordinates
    /// briefly).
    fn rebuild_topology(&mut self) {
        let mut monitors = enumerate();
        if monitors.is_empty() {
            return; // transient empty topology: keep current state
        }
        // Primary monitor last so its overlay sits on top among topmost peers.
        monitors.sort_by_key(|monitor| monitor.primary);

        // REBUILDING covers the whole create+swap region so that any overlay
        // window dropped here (the partial fresh set on a create failure, or
        // the old set on success) suppresses the quit-on-destroy path.
        crate::win::overlay::REBUILDING.store(true, Ordering::Relaxed);

        // Create the new window set first; only churn the old set once every
        // new window exists (a partial failure keeps the old overlays alive).
        // Stage 5: new windows carry the current interaction mode.
        let mut fresh: Vec<OverlayWindow> = Vec::with_capacity(monitors.len());
        for monitor in &monitors {
            match OverlayWindow::create(self.gpu.clone(), *monitor, self.capture_mode) {
                Ok(window) => fresh.push(window),
                Err(err) => {
                    eprintln!("Tonaria: topology rebuild failed: {err}");
                    // Drop the partial set under REBUILDING (no quit); the old
                    // overlays stay alive.
                    drop(fresh);
                    crate::win::overlay::REBUILDING.store(false, Ordering::Relaxed);
                    return;
                }
            }
        }

        // Swap: the old set is dropped under REBUILDING; fresh moves into self.
        self.overlays = fresh;
        crate::win::overlay::REBUILDING.store(false, Ordering::Relaxed);

        let old_primary = primary_rect(&self.monitors);
        self.monitors = monitors;
        // Stage 5.1 / issue 008: preserve the ball's primary-relative position
        // across display mode switches (e.g. fullscreen game launch) and clamp
        // inside the new virtual bounds so it never flies onto another monitor.
        let new_primary = primary_rect(&self.monitors);
        let new_bounds = virtual_rect(&self.monitors);
        let new_spawn = spawn_point(&self.monitors);
        self.ball
            .remap_to_topology(old_primary, new_primary, new_bounds, new_spawn);
        self.ball_prev = self.ball.render_pos();
        // Stage 5.1: the membrane follows the topology; the in-flight wave
        // belongs to the previous segment graph and is dropped.
        self.membrane = membrane_of(&self.monitors);
        self.unsubdivided_seams = seams_of(&self.monitors);
        self.waves.clear();
        self.sparks.clear();
        self.cursor_prev = None;
        self.cursor_history.clear();
        self.blocked_edges.clear();
        self.peer_offscreen.clear();
        self.peer_layouts.clear();
        self.peer_game_flags.clear();
        self.peer_park_pos.clear();
        self.net_stats.clear();
        self.game_state.reset();
        self.last_sent_game_flags = 0;
        self.ball_is_authority = false;
        self.ball_was_moving = false;
        self.ball_remote_seq = None;
        self.ripples.clear();
        self.droplets.clear();
        if self.self_session.is_some() {
            self.send_local_layout();
        }
        #[cfg(feature = "dev")]
        if let Some(dbg) = self.net_debug.as_mut() {
            dbg.clear();
        }
        self.overlay_had_content = vec![true; self.overlays.len()];
        self.overlay_ball_drawn = vec![false; self.overlays.len()];
        self.slots_dirty = true;

        // Dev sandbox: the crossing topology follows the display set; the
        // 4:3 view re-centers on the (possibly new) primary and the bot is
        // reseeded inside it (the view center may have moved). The inside
        // state re-primes silently on the next tick (no enter/exit log for
        // a topology change).
        #[cfg(feature = "dev")]
        if self.sandbox.is_some() {
            self.sandbox_crossings = sandbox::crossing_topology(&monitor_rects(&self.monitors));
            if let (Some(sb), Some(host)) = (self.sandbox.as_mut(), primary_rect(&self.monitors)) {
                if let Some(view) = sandbox::bot_view_rect(host) {
                    sb.view = view;
                    sb.bot = BotSim::new(view);
                    sb.highlights.clear();
                    sb.cursor_inside = None;
                    sb.proj_smooth = None;
                    sb.beacon_edge = None;
                    sb.indicator_spawn_ms = None;
                    sb.last_out_report_ms = 0;
                    // Ripples/droplets belong to the previous geometry.
                    sb.ripples.clear();
                    sb.droplets.clear();
                    // Wall edge lines belong to the previous topology.
                    sb.blocked_walls.clear();
                }
            }
        }

        // Refresh the render pacing for the new topology (refresh rates
        // may have changed with the display set).
        self.frame_interval_ms = frame_interval_from_hz(crate::win::monitors::max_refresh_hz());
        let _ = self.render_initial();

        #[cfg(feature = "dev")]
        if self.fake.is_some() {
            // Fake peers wander the old bounds: reseed on the new virtual
            // screen. A fresh sim restarts seq at 1, so the fake motion slots
            // must be reset too (a warmed buffer would drop seq <= last_seq).
            self.fake = Some(FakePeerSim::new(
                FAKE_PEER_COUNT,
                virtual_bounds(&self.monitors),
            ));
            reset_fake_slots(
                &self.peer_slots,
                &mut self.motions,
                &mut self.prev_positions,
                &mut self.click_ms,
                &mut self.prev_buttons,
            );
            for index in 0..FAKE_PEER_COUNT {
                let session = FAKE_SESSION_BASE + index as u16;
                if let Some(&slot) = self.peer_slots.get(&session) {
                    self.legacy_motions[slot].reset();
                }
            }
        }
    }

    /// One render tick: drain net events, emit fake samples (dev),
    /// interpolate all peers, render moved frames. Returns true when a frame
    /// was committed (the main loop then paces with `DwmFlush`).
    pub fn tick(&mut self) -> bool {
        if TOPOLOGY_DIRTY.swap(false, Ordering::Relaxed) {
            self.rebuild_topology();
        }
        if RESUME_PENDING.swap(false, Ordering::Relaxed) {
            self.handle_resume();
        }
        // Stage 5: capture-mode changes (thin flags). The tray click already
        // flipped the checkmark inside muda; the on-screen exit button
        // (active mode — the tray is unreachable while clicks are swallowed)
        // sets EXIT_CAPTURE_DIRTY. Both force one frame so the button
        // appears/disappears immediately (demand-driven).
        if crate::win::tray::COPY_INVITE_DIRTY.swap(false, Ordering::Relaxed) {
            if let Some(invite) = self
                .active_invite
                .clone()
                .or_else(|| self.config.invite_string())
            {
                let _ = crate::win::clipboard::copy_text(&invite);
            }
        }
        if crate::win::tray::DIALOG_DIRTY.swap(false, Ordering::Relaxed) {
            if let Some(updated) = crate::win::dialog::show_room_dialog(&self.config) {
                self.reconnect_with(updated);
            }
        }
        if crate::win::tray::BETA_DIRTY.swap(false, Ordering::Relaxed) {
            let next_channel = match self.config.channel {
                UpdateChannel::Stable => UpdateChannel::Beta,
                UpdateChannel::Beta => UpdateChannel::Stable,
            };
            let server_changed = self.config.set_channel(next_channel);
            crate::win::tray::set_beta_checked(self.beta_channel());
            let _ = config::save(&self.config);
            if server_changed && self.net.is_some() {
                let updated = self.config.clone();
                self.reconnect_with(updated);
            }
        }
        if crate::win::tray::CHECK_UPDATE_DIRTY.swap(false, Ordering::Relaxed) {
            crate::updater::spawn_check(self.config.channel, true);
        }
        if crate::win::tray::PING_PONG_DIRTY.swap(false, Ordering::Relaxed) {
            let now_btn = monotonic_ms();
            let outbound = if self.activity.is_active() {
                self.activity.cancel(now_btn)
            } else if let Some(self_session) = self.self_session {
                self.activity
                    .propose(ActivityKind::PingPong, self_session, now_btn)
            } else {
                None
            };
            if let (Some(net), Some(msg)) = (&self.net, outbound) {
                net.send_activity(msg.kind, msg.op, msg.match_id, msg.data, msg.reliable);
            }
            self.slots_dirty = true;
        }
        if crate::win::tray::BILLIARDS_DIRTY.swap(false, Ordering::Relaxed) {
            let now_btn = monotonic_ms();
            if !self.activity.is_active() {
                if let Some(self_session) = self.self_session {
                    if let Some(msg) =
                        self.activity
                            .propose(ActivityKind::Billiards, self_session, now_btn)
                    {
                        if let Some(net) = &self.net {
                            net.send_activity(
                                msg.kind,
                                msg.op,
                                msg.match_id,
                                msg.data,
                                msg.reliable,
                            );
                        }
                        self.slots_dirty = true;
                    }
                }
            }
        }
        if crate::win::tray::NET_STATS_DIRTY.swap(false, Ordering::Relaxed) {
            self.net_stats_visible = !self.net_stats_visible;
            crate::win::tray::set_net_stats_checked(self.net_stats_visible);
            self.net_stats_last_refresh_ms = 0;
            self.overlay_had_content.fill(true);
            self.slots_dirty = true;
        }
        if crate::win::tray::RELAY_ONLY_DIRTY.swap(false, Ordering::Relaxed) {
            self.config.relay_only = !self.config.relay_only;
            crate::win::tray::set_relay_only_checked(self.config.relay_only);
            let _ = config::save(&self.config);
            if self.config.relay_only {
                self.net_stats.reset_direct_routes();
            }
            if let Some(net) = &self.net {
                net.set_relay_only(self.config.relay_only);
            }
            self.net_stats_last_refresh_ms = 0;
            if self.net_stats_visible {
                self.slots_dirty = true;
            }
        }
        let mut mode_changed = false;
        if crate::win::tray::MODE_DIRTY.swap(false, Ordering::Relaxed) {
            self.capture_mode = !self.capture_mode;
            mode_changed = true;
        }
        if crate::win::overlay::EXIT_CAPTURE_DIRTY.swap(false, Ordering::Relaxed) {
            self.capture_mode = false;
            mode_changed = true;
        }
        if mode_changed {
            for overlay in &self.overlays {
                let _ = overlay.set_capture(self.capture_mode);
            }
            crate::win::tray::set_mode_checked(self.capture_mode);
            // The exit button appears/disappears on EVERY monitor: gated
            // overlays keep their last pixels, so force one full frame
            // (demo feedback 2026-12-22: the button "did not appear until
            // the ball moved" — the ball's monitor rendered, others skipped).
            self.overlay_had_content.fill(true);
        }
        let now = monotonic_ms();
        let elapsed = now.saturating_sub(self.last_tick_ms);
        self.last_tick_ms = now;
        self.drain_net(now);
        // One cursor poll per tick: POS send + knock detection + ball push.
        let sample = input::poll();
        #[cfg(feature = "dev")]
        if let Some(dbg) = self.net_debug.as_mut() {
            let (f9, f10) = input::poll_net_debug_keys();
            if dbg.poll_hotkeys(f9, f10) {
                // Live A/B mode switch (F9): reset sender and receiver buffers
                // cleanly so NEW and OLD streams never mix.
                self.pos_sender.reset();
                self.legacy_pos_sender.reset();
                for m in &mut self.motions {
                    m.reset();
                }
                for m in &mut self.legacy_motions {
                    m.reset();
                }
                self.prev_positions.fill(None);
                self.slots_dirty = true;
            }
            dbg.record_local_cursor(now, sample.x as f32, sample.y as f32);
        }
        let cursor_prev = self.cursor_prev.take();
        self.cursor_prev = Some((sample.x, sample.y, now));
        // Stage 5.1 (user spec round 7): maintain the ~40 ms cursor history
        // and compute the MEAN per-axis approach speeds over it (noise-robust
        // knock velocity; the wall-normal component is picked at the hit).
        self.cursor_history.push_back((now, sample.x, sample.y));
        while self
            .cursor_history
            .front()
            .is_some_and(|&(t, _, _)| now.saturating_sub(t) > PEAK_WINDOW_MS)
        {
            self.cursor_history.pop_front();
        }
        let mean_speeds = window_mean_speeds(&self.cursor_history);
        // Dev sandbox: local wall/seam classification + bot view projection +
        // wall-bumping bot. Runs independent of the net flags (pure offline
        // observation of the local cursor).
        #[cfg(feature = "dev")]
        self.tick_sandbox(now, sample);
        // Generic game / cursor-capture polling + borderless fullscreen topmost
        // re-assertion (~10 Hz, zero hooks, issue 012).
        if now.saturating_sub(self.last_game_poll_ms) >= GAME_POLL_INTERVAL_MS {
            self.last_game_poll_ms = now;
            let signals = input::poll_game_signals();
            let fg_changed = signals.foreground_hwnd != self.last_fg_hwnd;
            self.last_fg_hwnd = signals.foreground_hwnd;
            if signals.foreground_fullscreen
                && (fg_changed
                    || now.saturating_sub(self.last_topmost_ms) >= TOPMOST_REASSERT_INTERVAL_MS)
            {
                for overlay in &self.overlays {
                    overlay.assert_topmost();
                }
                self.last_topmost_ms = now;
            }
            let idle_ms = input::last_input_idle_ms();
            self.game_state
                .update(now, signals, idle_ms, (sample.x, sample.y));
        }
        let local_captured = self.game_state.status().captured;
        if self.net.is_some() {
            self.send_local_pos(now, sample);
            if !local_captured {
                self.detect_local_knock(now, sample, cursor_prev, mean_speeds);
            }
        }
        #[cfg(feature = "dev")]
        self.emit_fake(now);

        // AFK detection (stage 4): poll the idle time, feed the machine, and
        // broadcast awake/asleep edges as reliable AFK frames.
        if let Some(net) = &self.net {
            let idle_ms = input::last_input_idle_ms();
            if let Some(transition) = self.afk.update(idle_ms) {
                let state = match transition {
                    AfkTransition::Slept => AFK_ASLEEP,
                    AfkTransition::Woke => AFK_AWAKE,
                };
                net.send_afk(state);
                afk_telemetry(&format!("{transition:?} (idle {idle_ms} ms)"));
            }
        }

        // Stage 5.1 / issue 008 ball: fixed-step integration + local cursor
        // push + periodic authoritative snapshots while moving.
        let ball_bounds = virtual_rect(&self.monitors);
        self.ball.step(elapsed, ball_bounds, &self.membrane);
        if !local_captured {
            self.detect_ball_push(now, sample, cursor_prev);
        }
        self.sync_ball_state(now);

        // Stage 5.1 waves (RGB-strip model, user spec round 3): independent
        // impulses fade in place; drop the ones whose light reached zero.
        // Per-segment sums feed the additive render (brightness clamp; the
        // color stays the pure profile color — the white blend was removed,
        // user spec round 6).
        self.waves.retain(|wave| now < wave.end_ms);
        let n_seg = self.membrane.len();
        let mut summed = vec![0.0f32; n_seg];
        let mut rgb = vec![(0.0f32, 0.0f32, 0.0f32); n_seg];
        for wave in &self.waves {
            for &(index, dist) in &wave.lit {
                let light = wave_light(now, wave, dist);
                if light > 0.0 {
                    summed[index] += light;
                    rgb[index].0 += light * wave.color.0;
                    rgb[index].1 += light * wave.color.1;
                    rgb[index].2 += light * wave.color.2;
                }
            }
        }
        // Light-weighted dominant color per segment — ALWAYS the pure profile
        // color (user spec round 6: the white blend is removed). Brightness /
        // density is carried by the summed light: overlapping waves (a fast
        // series) accumulate toward alpha 1.0 while staying in color.
        let scene_flashes: Vec<SceneFlash> = if summed.iter().any(|&light| light > 0.003) {
            let colors = rgb
                .iter()
                .zip(summed.iter())
                .map(|(&(r, g, b), &light)| {
                    if light <= 0.0 {
                        return (0.0, 0.0, 0.0);
                    }
                    (r / light, g / light, b / light)
                })
                .collect();
            let lights = summed.iter().map(|&light| light.min(1.0)).collect();
            vec![SceneFlash { colors, lights }]
        } else {
            Vec::new()
        };

        // Stage 5.1 sparks: integrate, cap, and project to the scene.
        sparks::step_sparks(&mut self.sparks, elapsed);
        if self.sparks.len() > sparks::SPARK_MAX_LIVE {
            let excess = self.sparks.len() - sparks::SPARK_MAX_LIVE;
            self.sparks.drain(..excess);
        }
        let scene_sparks: Vec<SceneSpark> = self
            .sparks
            .iter()
            .map(|spark| SceneSpark {
                x: spark.x,
                y: spark.y,
                vx: spark.vx,
                vy: spark.vy,
                size: spark.size,
                color: spark.color,
                age: sparks::spark_age(spark),
                alpha: sparks::spark_alpha(spark),
            })
            .collect();

        let ball_render = self.ball.render_pos();
        let mut scene = Scene {
            membrane: self
                .membrane
                .iter()
                .map(|seg| SceneSegment {
                    ax: seg.ax as f32,
                    ay: seg.ay as f32,
                    bx: seg.bx as f32,
                    by: seg.by as f32,
                })
                .collect(),
            flashes: scene_flashes,
            sparks: scene_sparks,
            ball: Some(SceneBall {
                x: ball_render.0,
                y: ball_render.1,
            }),
            capture_active: self.capture_mode,
            ..Default::default()
        };

        // Dev sandbox debug stand: frame + bot + projection marker over the
        // normal scene (one hybrid view, no mode switches — user spec).
        #[cfg(feature = "dev")]
        if let Some(sb) = &self.sandbox {
            let hits: Vec<SceneSandboxHit> = sb
                .highlights
                .iter()
                .map(|h| {
                    let age = now.saturating_sub(h.start_ms) as f32 / SANDBOX_HIGHLIGHT_MS as f32;
                    SceneSandboxHit {
                        ax: h.ax,
                        ay: h.ay,
                        bx: h.bx,
                        by: h.by,
                        alpha: 1.0 - age.clamp(0.0, 1.0),
                    }
                })
                .collect();
            scene.sandbox_frame = Some(SceneSandboxFrame {
                left: sb.view.left as f32,
                top: sb.view.top as f32,
                right: sb.view.right as f32,
                bottom: sb.view.bottom as f32,
                hits,
            });
            let (bot_x, bot_y) = sb.bot.position();
            scene.sandbox_bot = Some(SceneSandboxBot { x: bot_x, y: bot_y });
            // Step 3: membrane ripples (alpha-faded by age).
            for r in &sb.ripples {
                let age = now.saturating_sub(r.start_ms) as f32 / offscreen::RIPPLE_LIFE_MS as f32;
                let alpha = 1.0 - age.clamp(0.0, 1.0);
                if alpha > 0.0 {
                    scene.ripples.push(SceneRipple {
                        ax: r.a.0,
                        ay: r.a.1,
                        bx: r.b.0,
                        by: r.b.1,
                        color: SANDBOX_CYAN,
                        alpha,
                    });
                }
            }
            // Step 3: glowing droplets (analytic state at `now`).
            for d in &sb.droplets {
                if let Some((pos, shrink)) = offscreen::droplet_state(d, now) {
                    let dir = offscreen::droplet_direction(d);
                    scene.droplets.push(SceneDroplet {
                        x: pos.0,
                        y: pos.1,
                        dir_x: dir.0,
                        dir_y: dir.1,
                        size: shrink,
                        color: SANDBOX_CYAN,
                        alpha: shrink,
                    });
                }
            }
            let proj = sandbox::project_to_view(sb.view, sample.x as f32, sample.y as f32);
            if !proj.inside {
                // Live out-of-view distance drives the arrow shape + depth cue.
                let out = sandbox::out_distance(sb.view, sample.x as f32, sample.y as f32);
                let arrow = sandbox::arrow_shape(out);
                let (depth_scale, brightness) = sandbox::indicator_depth(out);
                // The render uses the DAMPED indicator position (the tick
                // already ran this frame's smoothing); on the priming frame fall
                // back to the exact fixed-inner_rect-clamped target.
                let (anchor_x, anchor_y) = sb.proj_smooth.unwrap_or_else(|| {
                    sandbox::indicator_position(sb.view, (proj.anchor_x, proj.anchor_y))
                });
                // Elastic appearance scale from the spawn clock.
                let spawn = sb.indicator_spawn_ms.unwrap_or(now);
                let elapsed = now.saturating_sub(spawn) as f32 / sandbox::INDICATOR_SPAWN_MS as f32;
                let scale = sandbox::appearance_scale(elapsed);
                scene.indicators.push(SceneIndicator {
                    anchor_x,
                    anchor_y,
                    cursor_x: sample.x as f32,
                    cursor_y: sample.y as f32,
                    color: SANDBOX_CYAN,
                    scale,
                    arrow_len: arrow.length,
                    arrow_base: arrow.base,
                    depth_scale,
                    brightness,
                    show_guide_line: true,
                });
            }
        }

        let mut moved = mode_changed;
        let mut bad_link_animating = false;
        // Local cursor (virtual-screen physical px) for the AFK hover check.
        let local_cursor = sample;
        // Stage 5.1: ball movement, live waves, and live sparks keep frames
        // coming (demand-driven: idle scenes still commit nothing).
        let ball_moved = (ball_render.0 - self.ball_prev.0).abs() > 0.01
            || (ball_render.1 - self.ball_prev.1).abs() > 0.01;
        if ball_moved
            || self.ball.is_animating()
            || !self.waves.is_empty()
            || !self.sparks.is_empty()
        {
            moved = true;
        }
        // Dev sandbox: the bot, frame highlights, and projection marker
        // animate continuously — the stand always renders.
        #[cfg(feature = "dev")]
        if self.sandbox.is_some() {
            moved = true;
        }
        self.ball_prev = ball_render;
        // Stale-removal sweep first (5 s safety net; PEER_LEAVE is the
        // authoritative removal — issue 006); removed sessions are skipped
        // in the draw loop below.
        #[cfg(feature = "dev")]
        let legacy_active = self.is_legacy_netcode();
        #[cfg(not(feature = "dev"))]
        let legacy_active = false;
        let removals: Vec<(u16, u64)> = if legacy_active {
            #[cfg(feature = "dev")]
            {
                self.peer_slots
                    .iter()
                    .filter_map(|(session, slot)| {
                        let age = self.legacy_motions[*slot].age_ms(now)?;
                        (age > STALE_REMOVE_MS).then_some((*session, age))
                    })
                    .collect()
            }
            #[cfg(not(feature = "dev"))]
            Vec::new()
        } else {
            stale_removals(&self.peer_slots, &self.motions, now)
        };
        let my_rects = monitor_rects(&self.monitors);
        let my_spans = self.monitor_spans();
        let my_primary = primary_rect(&self.monitors);
        let smooth_dt = elapsed.min(100) as f32;
        let park_alpha = 1.0 - (-(smooth_dt / 1000.0) / PARK_SMOOTH_TAU_S).exp();
        let mut parked_sessions: Vec<u16> = self
            .peer_slots
            .keys()
            .copied()
            .filter(|s| {
                !removals.iter().any(|(rem, _)| rem == s)
                    && (self.peer_game_flags.get(s).copied().unwrap_or(0) & FLAG_GAME_CAPTURED) != 0
            })
            .collect();
        parked_sessions.sort_unstable();
        let mut live_peer_positions: HashMap<u16, (f32, f32)> = HashMap::new();
        for (&session, &slot) in &self.peer_slots {
            // Stale-peer indicator (issue 006 / PROTOCOL.md "Reliability"):
            // the age of the last sample drives the bad-link glyph
            // (STALE_MS) and the 5 s removal (STALE_REMOVE_MS). A peer
            // with no samples yet (just joined) is simply not drawn.
            if removals.iter().any(|(removed, _)| *removed == session) {
                continue;
            }
            let age_opt = if legacy_active {
                #[cfg(feature = "dev")]
                {
                    self.legacy_motions[slot].age_ms(now)
                }
                #[cfg(not(feature = "dev"))]
                None
            } else {
                self.motions[slot].age_ms(now)
            };
            let Some(age) = age_opt else {
                continue;
            };
            let stale = age > STALE_MS;
            // Stale lifecycle transitions, logged once per episode (the
            // telemetry helper is a no-op outside dev builds).
            let phase = self.stale_watch.get(&session).copied().unwrap_or(0);
            if stale && phase == 0 {
                self.stale_watch.insert(session, 1);
                stale_telemetry(&format!(
                    "peer {session} stale at {age} ms; breathing glyph"
                ));
            } else if !stale && phase == 1 {
                self.stale_watch.insert(session, 0);
                stale_telemetry(&format!("peer {session} fresh again"));
            }
            if stale {
                // The breathing glyph animates until removal (bounded by
                // the 5 s stale removal).
                bad_link_animating = true;
            }
            let rendered_opt = if legacy_active {
                #[cfg(feature = "dev")]
                {
                    self.legacy_motions[slot].render_sample(now)
                }
                #[cfg(not(feature = "dev"))]
                None
            } else {
                self.motions[slot].render_blended(now)
            };
            let Some(rendered) = rendered_opt else {
                continue;
            };
            let (x, y) = (rendered.x, rendered.y);
            #[cfg(feature = "dev")]
            if let Some(dbg) = self.net_debug.as_mut() {
                let (delay_ms, jitter_ms) = if legacy_active {
                    (
                        self.legacy_motions[slot].delay_ms(),
                        self.legacy_motions[slot].jitter_ewma_ms(),
                    )
                } else {
                    (
                        self.motions[slot].delay_ms(),
                        self.motions[slot].jitter_ewma_ms(),
                    )
                };
                dbg.record_render(
                    session,
                    now,
                    x,
                    y,
                    rendered.mode,
                    delay_ms,
                    jitter_ms,
                    (local_cursor.x as f32, local_cursor.y as f32),
                    self.roster.nick(session).map(String::from),
                );
            }
            live_peer_positions.insert(session, (x, y));
            if self.prev_positions[slot].is_none_or(|(px, py)| {
                (px - x).abs() > MOTION_EPSILON || (py - y).abs() > MOTION_EPSILON
            }) {
                moved = true;
            }
            // Click ring: animate while the pulse is in flight (a
            // stationary cursor still needs frames during the pulse).
            let click = match self.click_ms[slot] {
                Some(start) => {
                    let elapsed = now.saturating_sub(start);
                    if elapsed < CLICK_PULSE_MS {
                        Some(elapsed as f32 / CLICK_PULSE_MS as f32)
                    } else {
                        self.click_ms[slot] = None;
                        None
                    }
                }
                None => None,
            };
            if click.is_some() {
                moved = true;
            }
            // Stage-4: deterministic nick color, nick badge, and the AFK
            // zZz + hover idle time for sleeping peers.
            let color = session_color(session);
            let prev_pos = self.prev_positions[slot];
            let pflags = self.peer_game_flags.get(&session).copied().unwrap_or(0);
            let peer_parked = (pflags & FLAG_GAME_CAPTURED) != 0;
            let peer_in_game = peer_parked || (pflags & FLAG_IN_GAME) != 0;

            // Issue 012: when a peer's cursor is captured by a game, smoothly
            // glide it into the bottom-right parking bay on our primary monitor
            // (suppressing off-screen indicators and center-pinned clutter).
            if peer_parked {
                if let Some(primary) = my_primary {
                    let park_slot = parked_sessions
                        .iter()
                        .position(|&s| s == session)
                        .unwrap_or(0);
                    let target = parking_slot_pos(primary, park_slot);
                    let start = self
                        .peer_park_pos
                        .get(&session)
                        .copied()
                        .or(prev_pos)
                        .unwrap_or(target);
                    let cur = (
                        start.0 + (target.0 - start.0) * park_alpha,
                        start.1 + (target.1 - start.1) * park_alpha,
                    );
                    let cur = if (cur.0 - target.0).abs() < 0.4 && (cur.1 - target.1).abs() < 0.4 {
                        target
                    } else {
                        moved = true;
                        cur
                    };
                    self.peer_park_pos.insert(session, cur);
                    self.prev_positions[slot] = Some(cur);
                    self.peer_offscreen.remove(&session);

                    let nick = self.roster.nick(session).map(String::from);
                    let asleep_onset = self.asleep.get(&session).copied();
                    let zzz = asleep_onset.map(|onset| {
                        let phase = now.saturating_sub(onset) % ZZZ_PERIOD_MS;
                        phase as f32 / ZZZ_PERIOD_MS as f32
                    });
                    if zzz.is_some() {
                        moved = true;
                    }
                    scene.cursors.push(SceneCursor {
                        x: cur.0,
                        y: cur.1,
                        color,
                        click: None,
                        bad_link_alpha: stale.then(|| breathing_alpha(age - STALE_MS)),
                        nick,
                        zzz,
                        idle_ms: None,
                        in_game: true,
                        parked: true,
                    });
                    continue;
                }
            }

            // Smooth glide back out of the parking bay when a peer opens a
            // game menu or Alt+Tabs back to the desktop.
            let (x, y) = if let Some(start) = self.peer_park_pos.get(&session).copied() {
                let cur = (
                    start.0 + (x - start.0) * park_alpha,
                    start.1 + (y - start.1) * park_alpha,
                );
                if (cur.0 - x).abs() < 1.0 && (cur.1 - y).abs() < 1.0 {
                    self.peer_park_pos.remove(&session);
                    (x, y)
                } else {
                    self.peer_park_pos.insert(session, cur);
                    moved = true;
                    cur
                }
            } else {
                (x, y)
            };
            self.prev_positions[slot] = Some((x, y));

            // Production off-screen indicator + liquid membrane (clamped to
            // peer's known monitor layout so impossible hard walls never pop
            // an indicator; 8 px exit hysteresis absorbs rounding; issues 007 + 009).
            let peer_rects = self
                .peer_layouts
                .get(&session)
                .map(|rects| map_peer_layout(&my_spans, rects));
            let off = self.peer_offscreen.entry(session).or_default();
            let was_inside = off.inside;
            match offscreen::classify_peer_offscreen_with_layout(
                &my_rects,
                peer_rects.as_deref(),
                x,
                y,
                was_inside,
            ) {
                offscreen::PeerScreenState::Outside {
                    nearest_rect,
                    proj,
                    out_dist,
                    cursor_x: ind_cx,
                    cursor_y: ind_cy,
                } => {
                    if off.inside == Some(true) {
                        off.spawn_ms = Some(now);
                        if let Some(edge) = proj.edge {
                            for (a, b) in offscreen::edge_ripples(
                                nearest_rect,
                                (proj.anchor_x, proj.anchor_y),
                                edge,
                                offscreen::RIPPLE_HALF_PX,
                            ) {
                                self.ripples.push(MembraneRipple {
                                    a,
                                    b,
                                    color,
                                    start_ms: now,
                                });
                            }
                        }
                    }
                    if off.smooth_pos.is_none() {
                        off.spawn_ms = Some(now);
                    }
                    let target =
                        offscreen::indicator_position(nearest_rect, (proj.anchor_x, proj.anchor_y));
                    let smoothed = offscreen::smooth_anchor(off.smooth_pos, target, smooth_dt);
                    if (smoothed.0 - target.0).abs() > 0.1 || (smoothed.1 - target.1).abs() > 0.1 {
                        moved = true;
                    }
                    off.smooth_pos = Some(smoothed);
                    off.edge = proj.edge;
                    off.monitor_rect = Some(nearest_rect);
                    off.inside = Some(false);

                    let spawn = off.spawn_ms.unwrap_or(now);
                    let spawn_age = now.saturating_sub(spawn);
                    if spawn_age < offscreen::INDICATOR_SPAWN_MS {
                        moved = true;
                    }
                    let scale = offscreen::appearance_scale(
                        spawn_age as f32 / offscreen::INDICATOR_SPAWN_MS as f32,
                    );
                    let arrow = offscreen::arrow_shape(out_dist);
                    let (depth_scale, brightness) = offscreen::indicator_depth(out_dist);
                    scene.indicators.push(SceneIndicator {
                        anchor_x: smoothed.0,
                        anchor_y: smoothed.1,
                        cursor_x: ind_cx,
                        cursor_y: ind_cy,
                        color,
                        scale,
                        arrow_len: arrow.length,
                        arrow_base: arrow.base,
                        depth_scale,
                        brightness,
                        show_guide_line: false,
                    });
                }
                offscreen::PeerScreenState::Inside { x: cx, y: cy } => {
                    if off.inside == Some(false) {
                        if let (Some(beacon), Some(edge), Some(rect)) =
                            (off.smooth_pos, off.edge, off.monitor_rect)
                        {
                            for (a, b) in offscreen::edge_ripples(
                                rect,
                                beacon,
                                edge,
                                offscreen::RIPPLE_HALF_PX,
                            ) {
                                self.ripples.push(MembraneRipple {
                                    a,
                                    b,
                                    color,
                                    start_ms: now,
                                });
                            }
                            self.droplets.push(PeerDroplet {
                                session: Some(session),
                                color,
                                droplet: offscreen::Droplet::retract(beacon, (cx, cy), now),
                            });
                        }
                    }
                    off.inside = Some(true);
                    off.smooth_pos = None;
                    off.edge = None;
                    off.monitor_rect = None;
                    off.spawn_ms = None;

                    // Soft liquid-membrane transition when an on-screen peer
                    // crosses one of our internal monitor seams (issue 009).
                    if was_inside == Some(true) {
                        if let Some((px, py)) = prev_pos {
                            let p0 = (px.round() as i32, py.round() as i32);
                            let p1 = (cx.round() as i32, cy.round() as i32);
                            if let Some((seg, hit)) =
                                membrane::detect_seam_crossing(&self.unsubdivided_seams, p0, p1)
                            {
                                let hit_f = (hit.0 as f32, hit.1 as f32);
                                let (ra, rb) = offscreen::centered_segment(
                                    (seg.ax as f32, seg.ay as f32),
                                    (seg.bx as f32, seg.by as f32),
                                    hit_f,
                                    offscreen::RIPPLE_HALF_PX,
                                );
                                self.ripples.push(MembraneRipple {
                                    a: ra,
                                    b: rb,
                                    color,
                                    start_ms: now,
                                });
                                let dx = cx - px;
                                let dy = cy - py;
                                let len = dx.hypot(dy);
                                if len >= 1e-3 {
                                    self.droplets.push(PeerDroplet {
                                        session: None,
                                        color,
                                        droplet: offscreen::Droplet::fly(
                                            hit_f,
                                            (dx / len, dy / len),
                                            now,
                                        ),
                                    });
                                }
                                moved = true;
                            }
                        }
                    }

                    let nick = self.roster.nick(session).map(String::from);
                    let asleep_onset = self.asleep.get(&session).copied();
                    let zzz = asleep_onset.map(|onset| {
                        let phase = now.saturating_sub(onset) % ZZZ_PERIOD_MS;
                        phase as f32 / ZZZ_PERIOD_MS as f32
                    });
                    let idle_ms = asleep_onset.and_then(|onset| {
                        let hovering = (local_cursor.x as f32 - cx).abs() <= HOVER_RADIUS_PX
                            && (local_cursor.y as f32 - cy).abs() <= HOVER_RADIUS_PX;
                        hovering.then_some(AFK_THRESHOLD_MS + now.saturating_sub(onset))
                    });
                    if zzz.is_some() {
                        // The zZz animates while the peer sleeps: keep frames coming.
                        moved = true;
                    }
                    scene.cursors.push(SceneCursor {
                        x: cx,
                        y: cy,
                        color,
                        click,
                        // The cursor itself is never dimmed; the stale state is
                        // conveyed by the breathing bad-link glyph alone (user
                        // decision 2026-12-22). Phase starts at the stale onset.
                        bad_link_alpha: stale.then(|| breathing_alpha(age - STALE_MS)),
                        nick,
                        zzz,
                        idle_ms,
                        in_game: peer_in_game,
                        parked: false,
                    });
                }
            }
        }

        // Update live-tracking retraction droplets + prune expired peer ripples/droplets.
        for item in &mut self.droplets {
            if let (Some(session), offscreen::DropletKind::Retract { to, .. }) =
                (item.session, &mut item.droplet.kind)
            {
                if let Some(&pos) = live_peer_positions.get(&session) {
                    *to = pos;
                }
            }
        }
        self.ripples
            .retain(|r| now.saturating_sub(r.start_ms) < offscreen::RIPPLE_LIFE_MS);
        self.droplets
            .retain(|d| now.saturating_sub(d.droplet.start_ms) < d.droplet.life_ms);
        if !self.ripples.is_empty() || !self.droplets.is_empty() {
            moved = true;
        }
        for r in &self.ripples {
            let age = now.saturating_sub(r.start_ms) as f32 / offscreen::RIPPLE_LIFE_MS as f32;
            let alpha = 1.0 - age.clamp(0.0, 1.0);
            if alpha > 0.0 {
                scene.ripples.push(SceneRipple {
                    ax: r.a.0,
                    ay: r.a.1,
                    bx: r.b.0,
                    by: r.b.1,
                    color: r.color,
                    alpha,
                });
            }
        }
        for item in &self.droplets {
            if let Some((pos, shrink)) = offscreen::droplet_state(&item.droplet, now) {
                let dir = offscreen::droplet_direction(&item.droplet);
                scene.droplets.push(SceneDroplet {
                    x: pos.0,
                    y: pos.1,
                    dir_x: dir.0,
                    dir_y: dir.1,
                    size: shrink,
                    color: item.color,
                    alpha: shrink,
                });
            }
        }

        // 5 s stale removal (safety net; PEER_LEAVE is authoritative).
        if !removals.is_empty() {
            for (session, age) in removals {
                stale_telemetry(&format!("peer {session} removed after {age} ms stale"));
                self.peer_slots.remove(&session);
                self.stale_watch.remove(&session);
                // Session ids get reused by the server: drop the asleep
                // entry too, or a reused-id peer renders a phantom zZz.
                self.asleep.remove(&session);
                self.peer_offscreen.remove(&session);
                self.peer_layouts.remove(&session);
                self.peer_game_flags.remove(&session);
                self.peer_park_pos.remove(&session);
                self.net_stats.remove_peer(session);
                if self.ball_remote_seq.is_some_and(|(s, _)| s == session) {
                    self.ball_remote_seq = None;
                }
                self.dedup.forget(session);
                #[cfg(feature = "dev")]
                if let Some(dbg) = self.net_debug.as_mut() {
                    dbg.remove_peer(session);
                }
            }
            self.slots_dirty = true;
            self.sync_tray_status();
        }
        // Dev net-debug overlay: dual trajectories, deviation whiskers, snap
        // vectors, error line, and throttled A/B telemetry HUD on primary.
        #[cfg(feature = "dev")]
        if let Some(dbg) = self.net_debug.as_mut() {
            let hud_origin = primary_rect(&self.monitors).map(|r| (r.left, r.top));
            let (overlay, needs_render) = dbg.build_overlay(
                now,
                (local_cursor.x as f32, local_cursor.y as f32),
                hud_origin,
            );
            let local_moved =
                cursor_prev.is_some_and(|(px, py, _)| px != local_cursor.x || py != local_cursor.y);
            if needs_render || (local_moved && !overlay.error_vectors.is_empty()) {
                moved = true;
            }
            scene.net_debug = Some(overlay);
        }
        // Opt-in top-left per-peer network stats HUD (todo 004): zero cost when hidden.
        if self.net_stats_visible {
            if self.net_stats_last_refresh_ms == 0
                || now.saturating_sub(self.net_stats_last_refresh_ms) >= NET_STATS_REFRESH_MS
            {
                self.net_stats_last_refresh_ms = now;
                let peer_meta: Vec<(u16, String, f32)> = self
                    .peer_slots
                    .iter()
                    .map(|(&session, &slot)| {
                        let nick = self
                            .roster
                            .nick(session)
                            .map(String::from)
                            .unwrap_or_else(|| format!("#{session}"));
                        let jitter = self.motions[slot].jitter_ewma_ms() as f32;
                        (session, nick, jitter)
                    })
                    .collect();
                let meta_refs: Vec<(u16, &str, f32)> = peer_meta
                    .iter()
                    .map(|(s, n, j)| (*s, n.as_str(), *j))
                    .collect();
                let next_lines =
                    self.net_stats
                        .build_hud_lines(now, self.config.relay_only, &meta_refs);
                if next_lines != self.net_stats_cached_lines {
                    self.net_stats_cached_lines = next_lines;
                    moved = true;
                }
            }
            if let Some(primary) = primary_rect(&self.monitors) {
                scene.net_stats_hud = Some(SceneNetStatsHud {
                    origin: (primary.left, primary.top),
                    lines: self.net_stats_cached_lines.clone(),
                });
            }
        }
        // Bottom-right overlay toast for updater progress/status.
        let current_toast = crate::updater::active_toast().and_then(|view| {
            primary_rect(&self.monitors).map(|p| SceneToast {
                origin: (p.left, p.top),
                text: view.text,
                progress: view.progress,
                accent: view.accent,
            })
        });
        if current_toast != self.last_toast {
            if self.last_toast.is_some() && current_toast.is_none() {
                self.overlay_had_content.fill(true);
            }
            self.last_toast = current_toast.clone();
            moved = true;
        }
        scene.toast = current_toast;
        // Room "Activities" ("Дела") tick + rendering (todos 007 + 008).
        if let Some(primary) = primary_rect(&self.monitors) {
            let primary_scale = self
                .monitors
                .iter()
                .find(|m| m.primary)
                .or_else(|| self.monitors.first())
                .map(|m| m.scale)
                .unwrap_or(1.0);
            let self_sess = self.self_session.unwrap_or(0);
            let lmb_down = (sample.buttons & BUTTON_LEFT) != 0;
            let guest_rtt_ms = self
                .activity
                .guest_session()
                .and_then(|s| self.net_stats.peer_rtt_ms(s));
            let outbound = self.activity.tick(
                now,
                (sample.x, sample.y),
                lmb_down,
                primary,
                primary_scale,
                self_sess,
                guest_rtt_ms,
            );
            if let Some(net) = &self.net {
                for msg in outbound {
                    net.send_activity(msg.kind, msg.op, msg.match_id, msg.data, msg.reliable);
                }
            }
            let is_active = self.activity.is_active();
            if is_active != self.activity_was_active {
                self.activity_was_active = is_active;
                crate::win::tray::set_activity_active(is_active);
                self.overlay_had_content.fill(true);
                moved = true;
            }
            if is_active {
                moved = true;
                let self_nick = self.config.nick.clone();
                let nick_lookup = |s: u16| -> String {
                    if Some(s) == self.self_session {
                        if self_nick.is_empty() {
                            "Вы".to_string()
                        } else {
                            self_nick.clone()
                        }
                    } else {
                        self.roster
                            .nick(s)
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| format!("#{s}"))
                    }
                };
                if let Some(view) =
                    self.activity
                        .view(now, primary, primary_scale, self_sess, &nick_lookup)
                {
                    let (host_s, guest_s) = match &view {
                        ActivityView::PingPong {
                            host_session,
                            guest_session,
                            ..
                        } => (*host_session, *guest_session),
                        ActivityView::Billiards(bv) => (bv.host_session, bv.guest_session),
                        ActivityView::Lobby { .. } => (self_sess, 0),
                    };
                    scene.activity = Some(SceneActivity {
                        origin: (primary.left, primary.top),
                        view,
                        host_color: session_color(host_s),
                        guest_color: session_color(guest_s),
                        host_nick: nick_lookup(host_s),
                        guest_nick: nick_lookup(guest_s),
                    });
                }
            }
        }
        // Slot churn (PeerLeave or stale removal): one frame so the
        // removed cursor's last pixels get cleared.
        if self.slots_dirty {
            moved = true;
            self.slots_dirty = false;
        }
        if bad_link_animating {
            moved = true;
        }

        // Demand-driven: no frame when nothing moved (~0% idle CPU).
        if !moved {
            return false;
        }
        self.render_scene(&scene, ball_moved);
        true
    }

    /// Sleep/resume resync (PROTOCOL.md "Reliability", MASTER_PLAN §4):
    /// interpolation buffers, the dedup ring, and the POS send gate are all
    /// stale across a clock discontinuity; clear them, repaint an empty
    /// scene (frozen cursors must not linger), and re-HELLO the relay so
    /// the NAT path is re-established
    /// and the session reissued.
    fn handle_resume(&mut self) {
        self.clear_activity();
        reset_receiver_state(
            &mut self.dedup,
            &mut self.motions,
            &mut self.prev_positions,
            &mut self.click_ms,
            &mut self.prev_buttons,
        );
        self.pos_sender.reset();
        #[cfg(feature = "dev")]
        {
            self.legacy_pos_sender.reset();
            for m in &mut self.legacy_motions {
                m.reset();
            }
        }
        // Peer AFK states are stale across the clock discontinuity.
        self.asleep.clear();
        // Stage 5.1: the ball returns to spawn and the in-flight wave +
        // sparks drop — both belong to the pre-discontinuity timeline.
        let spawn = spawn_point(&self.monitors);
        self.ball = Ball::spawn(spawn.0, spawn.1);
        self.ball_prev = spawn;
        self.ball_is_authority = false;
        self.ball_was_moving = false;
        self.ball_remote_seq = None;
        self.waves.clear();
        self.sparks.clear();
        self.cursor_prev = None;
        self.cursor_history.clear();
        self.blocked_edges.clear();
        self.peer_offscreen.clear();
        self.peer_layouts.clear();
        self.peer_game_flags.clear();
        self.peer_park_pos.clear();
        self.net_stats.clear();
        self.game_state.reset();
        self.last_sent_game_flags = 0;
        self.ball_is_authority = false;
        self.ball_was_moving = false;
        self.ball_remote_seq = None;
        self.ripples.clear();
        self.droplets.clear();
        #[cfg(feature = "dev")]
        if let Some(dbg) = self.net_debug.as_mut() {
            dbg.clear();
        }
        // Dev sandbox: drop the in-flight highlights, reset the bot step
        // clock (the monotonic clock jumped), and re-prime the view inside
        // state silently. The bot itself persists (its step clamp absorbs
        // the clock jump — no teleport).
        #[cfg(feature = "dev")]
        if let Some(sb) = self.sandbox.as_mut() {
            sb.last_tick_ms = 0;
            sb.highlights.clear();
            sb.cursor_inside = None;
            sb.proj_smooth = None;
            sb.beacon_edge = None;
            sb.indicator_spawn_ms = None;
            sb.last_out_report_ms = 0;
            sb.ripples.clear();
            sb.droplets.clear();
            sb.blocked_walls.clear();
        }

        // One empty frame per overlay clears any frozen cursor trails.
        let _ = self.render_initial();
        self.overlay_had_content = vec![false; self.overlays.len()];

        // Dev telemetry (TONARIA_RESYNC_LOG=1): runtime-gate evidence for
        // the sleep/resume resync path; printed AFTER the buffer clear so
        // the log proves the work completed (compiled out of release).
        #[cfg(feature = "dev")]
        if std::env::var_os("TONARIA_RESYNC_LOG").is_some() {
            eprintln!("tonaria-resync: resume flag consumed; buffers cleared; re-HELLO queued");
        }

        if let Some(net) = &self.net {
            net.send_resync();
        }
    }

    /// Process pending net events: roster updates + peer positions.
    fn drain_net(&mut self, now_ms: u64) {
        // Drain into an owned Vec so the `self.net` borrow ends before the
        // mutable state updates below; the reliable AFK re-send re-borrows
        // `self.net` briefly per event.
        let events = match &self.net {
            Some(net) => net.drain(),
            None => return,
        };
        for event in events {
            match event {
                NetEvent::Joined {
                    self_session,
                    peers,
                } => {
                    // Stage 5: own session id (local flash color).
                    self.self_session = Some(self_session);
                    for peer in &peers {
                        self.ensure_peer(peer.session);
                    }
                    // The snapshot is authoritative: drop slots for peers
                    // that churned while the client slept (their PeerLeave
                    // events were missed before the re-HELLO).
                    let live: Vec<u16> = peers.iter().map(|peer| peer.session).collect();
                    prune_stale_slots(&mut self.peer_slots, &live);
                    self.stale_watch.retain(|session, _| live.contains(session));
                    self.roster.snapshot(peers);
                    // Rejoin hardening (issue 006): the server reuses
                    // session ids and a rejoined peer restarts seq at 1 —
                    // stale dedup entries and warmed seq gates would
                    // false-drop its first samples. JOINED arrives only at
                    // discontinuity points (first join, resync, reconnect),
                    // so clearing is always correct here.
                    reset_receiver_state(
                        &mut self.dedup,
                        &mut self.motions,
                        &mut self.prev_positions,
                        &mut self.click_ms,
                        &mut self.prev_buttons,
                    );
                    self.pos_sender.reset();
                    #[cfg(feature = "dev")]
                    {
                        self.legacy_pos_sender.reset();
                        for m in &mut self.legacy_motions {
                            m.reset();
                        }
                    }
                    // Peer AFK states are unknown across a rejoin: drop them
                    // (peers re-announce via their next transition, and our
                    // re-send below).
                    self.asleep.clear();
                    self.clear_activity();
                    // Stage 5.1: ball returns to spawn (peers' balls
                    // re-simulate from relayed events); wave + sparks drop.
                    // The ball teleports: force one full frame so its old
                    // pixels (and any pre-rejoin pixels) get cleared.
                    let spawn = spawn_point(&self.monitors);
                    self.ball = Ball::spawn(spawn.0, spawn.1);
                    self.ball_prev = spawn;
                    self.waves.clear();
                    self.sparks.clear();
                    self.cursor_history.clear();
                    self.blocked_edges.clear();
                    self.peer_offscreen.clear();
                    self.peer_layouts.clear();
                    self.peer_game_flags.clear();
                    self.peer_park_pos.clear();
                    self.net_stats.clear();
                    self.last_sent_game_flags = 0;
                    self.ball_is_authority = false;
                    self.ball_was_moving = false;
                    self.ball_remote_seq = None;
                    self.ripples.clear();
                    self.droplets.clear();
                    #[cfg(feature = "dev")]
                    if let Some(dbg) = self.net_debug.as_mut() {
                        dbg.clear();
                    }
                    self.overlay_had_content.fill(true);
                    // Discontinuity: force one frame so pre-rejoin pixels
                    // (stale cursors with bad-link glyphs, pruned slots)
                    // are cleared even when no peer moves afterwards.
                    self.slots_dirty = true;
                    // Broadcast our spatial monitor layout so peers know where
                    // our hard outer walls vs real transitions are (issues 007 + 009).
                    self.send_local_layout();
                    // Broadcast our own AFK state so existing peers render
                    // our zZz even if we joined while already asleep.
                    if self.afk.is_asleep() {
                        if let Some(net) = &self.net {
                            net.send_afk(AFK_ASLEEP);
                        }
                    }
                    self.sync_tray_status();
                }
                NetEvent::PeerJoin { session, nick } => {
                    self.ensure_peer(session);
                    self.roster.add(session, nick);
                    // A joiner may reuse a previous session id; any asleep,
                    // offscreen, layout, or dedup entry belongs to the departed holder.
                    self.asleep.remove(&session);
                    self.peer_offscreen.remove(&session);
                    self.peer_layouts.remove(&session);
                    self.peer_game_flags.remove(&session);
                    self.peer_park_pos.remove(&session);
                    self.net_stats.remove_peer(session);
                    self.activity.on_peer_leave(session);
                    if self.ball_remote_seq.is_some_and(|(s, _)| s == session) {
                        self.ball_remote_seq = None;
                    }
                    self.dedup.forget(session);
                    #[cfg(feature = "dev")]
                    if let Some(dbg) = self.net_debug.as_mut() {
                        dbg.remove_peer(session);
                    }
                    // Share our spatial monitor layout with the newly joined peer.
                    self.send_local_layout();
                    // If we own the ball's latest state, share a snapshot so
                    // the newcomer's ball immediately matches the room.
                    if self.ball_is_authority {
                        self.send_ball_snapshot(TOY_KIND_STATE, 0, 0);
                    }
                    // Let the new peer see our current AFK state: if we are
                    // already asleep, they render our zZz for us.
                    if self.afk.is_asleep() {
                        if let Some(net) = &self.net {
                            net.send_afk(AFK_ASLEEP);
                        }
                    }
                    self.sync_tray_status();
                }
                NetEvent::PeerLeave { session } => {
                    self.roster.remove(session);
                    self.peer_slots.remove(&session);
                    self.stale_watch.remove(&session);
                    // Session ids get reused by the server: drop the asleep,
                    // offscreen, layout, and dedup entries too.
                    self.asleep.remove(&session);
                    self.peer_offscreen.remove(&session);
                    self.peer_layouts.remove(&session);
                    self.peer_game_flags.remove(&session);
                    self.peer_park_pos.remove(&session);
                    self.net_stats.remove_peer(session);
                    self.activity.on_peer_leave(session);
                    if self.ball_remote_seq.is_some_and(|(s, _)| s == session) {
                        self.ball_remote_seq = None;
                    }
                    self.dedup.forget(session);
                    #[cfg(feature = "dev")]
                    if let Some(dbg) = self.net_debug.as_mut() {
                        dbg.remove_peer(session);
                    }
                    // Ghost-clear: force one render frame so the departed
                    // cursor's pixels are erased even when no other peer
                    // moved this tick.
                    self.slots_dirty = true;
                    self.sync_tray_status();
                }
                NetEvent::PeerPos {
                    session,
                    monitor_idx,
                    x,
                    y,
                    flags,
                    rel_x,
                    rel_y,
                    seq,
                    ts_ms,
                } => {
                    if !self.dedup.check_and_insert(session, seq) {
                        continue;
                    }
                    let Some(&slot) = self.peer_slots.get(&session) else {
                        continue;
                    };
                    let spans = self.monitor_spans();
                    let (px, py) = map_peer_spatial(&spans, monitor_idx, x, y, rel_x, rel_y);
                    let s = Sample {
                        recv_ms: now_ms,
                        sender_ts_ms: ts_ms,
                        x: px,
                        y: py,
                        seq,
                    };
                    #[cfg(feature = "dev")]
                    let accepted = if self.is_legacy_netcode() {
                        self.legacy_motions[slot].push(s)
                    } else {
                        self.motions[slot].push(s)
                    };
                    #[cfg(not(feature = "dev"))]
                    let accepted = self.motions[slot].push(s);
                    if update_peer_game_flags_if_accepted(
                        &mut self.peer_game_flags,
                        session,
                        flags,
                        accepted,
                    ) {
                        self.slots_dirty = true;
                    }
                    if accepted {
                        self.net_stats.on_pos(session, now_ms);
                    }
                    #[cfg(feature = "dev")]
                    if accepted {
                        if let Some(dbg) = self.net_debug.as_mut() {
                            dbg.record_pos(session, now_ms, px, py, seq);
                        }
                    }
                }
                NetEvent::PeerAfk {
                    session,
                    asleep,
                    seq,
                } => {
                    // Reliable/duplicate frame: dedup by (session, seq) like
                    // POS, then track the peer's sleep onset (drives the zZz
                    // + hover idle time). One forced frame so the zZz appears
                    // or vanishes even when no cursor moves.
                    if !self.dedup.check_and_insert(session, seq) {
                        continue;
                    }
                    if asleep {
                        self.asleep.insert(session, now_ms);
                    } else {
                        self.asleep.remove(&session);
                    }
                    self.slots_dirty = true;
                }
                NetEvent::PeerKnock {
                    session,
                    monitor_idx,
                    x,
                    y,
                    impulse,
                    rel_x,
                    rel_y,
                    seq,
                } => {
                    // Reliable/duplicate frame: dedup by (session, seq) like
                    // AFK. Map spatially and place on the nearest membrane
                    // segment (outer wall or internal seam), suppressing
                    // knocks from off-screen peers / distant walls (007+009).
                    if !self.dedup.check_and_insert(session, seq) {
                        continue;
                    }
                    let spans = self.monitor_spans();
                    let (px, py) = map_peer_spatial(&spans, monitor_idx, x, y, rel_x, rel_y);
                    let peer_inside = self.peer_offscreen.get(&session).and_then(|o| o.inside);
                    let Some(segment) =
                        select_peer_knock_segment(&self.membrane, px, py, peer_inside)
                    else {
                        continue;
                    };
                    let color = session_color(session);
                    // The wire impulse ENCODES the knock intensity
                    // (impulse = round(intensity * 255), intensity = the
                    // linear clamp((v-1200)/8300, 0, 1)); the receiver INVERTS
                    // that same curve (intensity = impulse / 255) so peers
                    // render the identical radius/spark gate/brightness. It is
                    // NOT the ball scale (impulse * TOY_IMPULSE_SCALE would
                    // cap intensity at 0.347 < the 0.45 spark gate — QA MAJOR
                    // fix round). DPI scale from the receiver monitor holding
                    // the mapped point.
                    let intensity = f32::from(impulse) / 255.0;
                    let scale = locate_monitor(&spans, px as i32, py as i32)
                        .and_then(|idx| self.monitors.get(idx))
                        .map(|m| m.scale)
                        .unwrap_or(1.0);
                    self.spawn_impact(
                        now_ms,
                        segment,
                        (px as i32, py as i32),
                        color,
                        intensity,
                        scale,
                        impulse,
                    );
                    toy_telemetry(&format!(
                        "peer {session} knock seg={segment} impulse={impulse}"
                    ));
                }
                NetEvent::PeerLayout {
                    session,
                    rects,
                    seq,
                } => {
                    if !self.dedup.check_and_insert(session, seq) {
                        continue;
                    }
                    self.peer_layouts.insert(session, rects);
                    self.slots_dirty = true;
                }
                NetEvent::PeerToy {
                    session,
                    kind,
                    toy,
                    rel_x,
                    rel_y,
                    vx,
                    vy,
                    seq,
                    ..
                } => {
                    // Stage 5.1 / issue 008: authoritative spatial ball sync
                    // (both PUSH and periodic STATE snapshots carry post-event
                    // spatial position + velocity).
                    if toy == TOY_BALL && (kind == TOY_KIND_PUSH || kind == TOY_KIND_STATE) {
                        if !accept_ball_remote_seq(&mut self.ball_remote_seq, session, seq) {
                            continue;
                        }
                        self.ball_is_authority = false;
                        self.ball_was_moving = false;
                        if let Some((tx, ty, tvx, tvy)) =
                            self.ball_from_spatial(rel_x, rel_y, vx, vy)
                        {
                            self.ball.reconcile(tx, ty, tvx, tvy);
                        }
                    }
                }
                NetEvent::PeerLink {
                    session,
                    direct,
                    rtt_ms,
                    loss_pct,
                } => {
                    self.net_stats.on_link(session, direct, rtt_ms, loss_pct);
                }
                NetEvent::PeerActivity {
                    session,
                    kind,
                    op,
                    match_id,
                    data,
                    seq,
                } => {
                    let is_reliable = matches!(op, ACT_PROPOSE | ACT_JOIN | ACT_CANCEL);
                    if is_reliable && !self.dedup.check_and_insert(session, seq) {
                        continue;
                    }
                    let self_sess = self.self_session.unwrap_or(0);
                    if let Some(reply) = self
                        .activity
                        .on_remote(session, kind, op, match_id, &data, seq, self_sess, now_ms)
                    {
                        if let Some(net) = &self.net {
                            net.send_activity(
                                reply.kind,
                                reply.op,
                                reply.match_id,
                                reply.data,
                                reply.reliable,
                            );
                        }
                    }
                    self.slots_dirty = true;
                }
                NetEvent::Refused { reason } => {
                    eprintln!("Tonaria: room join refused (reason {reason})");
                    self.self_session = None;
                    self.clear_activity();
                    self.sync_tray_status();
                }
            }
        }
    }

    /// Dev-only: true when `--net-debug` A/B mode is currently switched to OLD (legacy).
    #[cfg(feature = "dev")]
    fn is_legacy_netcode(&self) -> bool {
        self.net_debug
            .as_ref()
            .is_some_and(|dbg| dbg.mode() == NetcodeMode::Old)
    }

    /// Motion slot for `session`, allocated on first sight.
    fn ensure_peer(&mut self, session: u16) -> usize {
        if let Some(&slot) = self.peer_slots.get(&session) {
            return slot;
        }
        let slot = self.motions.len();
        self.motions.push(PeerMotion::new());
        #[cfg(feature = "dev")]
        self.legacy_motions.push(LegacyPeerMotion::new());
        self.prev_positions.push(None);
        self.click_ms.push(None);
        self.prev_buttons.push(0);
        self.peer_slots.insert(session, slot);
        slot
    }

    /// Receiver monitor spans (plain data for the pure mapping helpers).
    fn monitor_spans(&self) -> Vec<MonitorSpan> {
        self.monitors
            .iter()
            .map(|monitor| MonitorSpan {
                left: monitor.left,
                top: monitor.top,
                width: monitor.width(),
                height: monitor.height(),
                primary: monitor.primary,
            })
            .collect()
    }

    /// Adaptive event-driven local POS send (issue 011): 60/45/30 Hz scaled by
    /// room peer count, slow-drift throttle, sharp turn/brake bypass, 20 ms
    /// stop-confirmation flush, and 150 ms idle keepalive. Zero hooks:
    /// poll-based capture (MASTER_PLAN conflict 1).
    fn send_local_pos(&mut self, now_ms: u64, sample: input::CursorSample) {
        let gs = self.game_state.status();
        let game_flags = (if gs.in_game { FLAG_IN_GAME } else { 0 })
            | (if gs.captured { FLAG_GAME_CAPTURED } else { 0 });
        let flags_changed = game_flags != self.last_sent_game_flags;

        #[cfg(feature = "dev")]
        let legacy = self.is_legacy_netcode();
        #[cfg(not(feature = "dev"))]
        let legacy = false;

        let due = if flags_changed {
            true
        } else if gs.captured {
            // Suppress dead-center jitter bursts while captured; send only
            // low-rate keepalives so peers keep us alive in the parking bay.
            now_ms.saturating_sub(self.last_park_keepalive_ms) >= PARK_KEEPALIVE_MS
        } else if legacy {
            #[cfg(feature = "dev")]
            {
                self.legacy_pos_sender
                    .should_send(now_ms, sample.x, sample.y)
            }
            #[cfg(not(feature = "dev"))]
            false
        } else {
            let peer_count = self.roster.len();
            self.pos_sender
                .should_send(now_ms, sample.x, sample.y, peer_count)
        };
        if !due {
            return;
        }
        let spans = self.monitor_spans();
        let Some(idx) = locate_monitor(&spans, sample.x, sample.y) else {
            return; // inter-monitor transition: skip this tick
        };
        let (nx, ny) = local_normalized(&spans[idx], sample.x, sample.y);
        let (rel_x, rel_y) = primary_span(&spans)
            .map(|p| spatial_relative(&p, sample.x, sample.y))
            .unwrap_or((0, 0));
        if let Some(net) = self.net.as_ref() {
            net.send_pos(
                idx as u8,
                nx,
                ny,
                if gs.captured { 0 } else { sample.buttons },
                game_flags,
                rel_x,
                rel_y,
            );
            self.last_sent_game_flags = game_flags;
            if gs.captured {
                self.last_park_keepalive_ms = now_ms;
            } else if legacy {
                #[cfg(feature = "dev")]
                self.legacy_pos_sender.mark_sent(now_ms, sample.x, sample.y);
            } else {
                self.pos_sender.mark_sent(now_ms, sample.x, sample.y);
            }
        }
    }

    /// Stage 5.1: local membrane knock (user spec round 4; press arm removed
    /// in round 8). Triggers: a cursor path crossing a seam, or REAL contact
    /// (<= 2 px) with an outer wall (hysteresis-managed). The velocity is the
    /// mean perpendicular approach speed over the ~40 ms window. Every hit
    /// sends a reliable KNOCK frame and spawns an independent wave + spark
    /// packet (no cooldown).
    fn detect_local_knock(
        &mut self,
        now_ms: u64,
        sample: input::CursorSample,
        cursor_prev: Option<(i32, i32, u64)>,
        mean_speeds: (f32, f32),
    ) {
        let Some((px, py, prev_ms)) = cursor_prev else {
            return; // first sample: nothing to compare
        };
        let dt = now_ms.saturating_sub(prev_ms);
        if dt == 0 || self.membrane.is_empty() {
            return;
        }
        // Hysteresis (user spec round 4): unblock outer edge lines the cursor
        // has moved far enough INSIDE (>= 10 px, toward the side it came
        // from), so a fresh tap re-arms. The inward sign is stored per wall
        // (captured at block time), not re-derived from the virtual center —
        // robust to the edge-line-equals-center tie (QA MINOR fix round).
        self.blocked_edges.retain(|&((vertical, fixed), inward)| {
            edge_inward_distance(vertical, fixed, inward, sample.x, sample.y)
                < membrane::HYSTERESIS_INWARD_PX
        });
        // Internal monitor seam crossings use the soft liquid-membrane
        // visual language (ripple + flying droplet), never a hard knock wave
        // or sparks (issue 009).
        if let Some((seg, hit)) =
            membrane::detect_seam_crossing(&self.unsubdivided_seams, (px, py), (sample.x, sample.y))
        {
            let color = self
                .self_session
                .map(session_color)
                .unwrap_or(KNOCK_FALLBACK_COLOR);
            self.spawn_seam_transition(now_ms, seg, hit, (px, py), (sample.x, sample.y), color);
            return;
        }
        let blocked: Vec<membrane::EdgeLine> =
            self.blocked_edges.iter().map(|&(line, _)| line).collect();
        let Some(hit) = membrane::detect_knock(
            &self.membrane,
            (px, py),
            (sample.x, sample.y),
            KNOCK_MIN_SPEED_PX_S,
            mean_speeds,
            &blocked,
        ) else {
            return;
        };
        if hit.kind != membrane::KnockKind::Contact {
            return;
        }
        if self.net.is_none() {
            return;
        }
        // Monitor of the knock: the point lies ON a boundary; the cursor
        // came from `prev` (inside a monitor), so use that one, falling
        // back to the impact point itself.
        let spans = self.monitor_spans();
        let Some(idx) =
            locate_monitor(&spans, px, py).or_else(|| locate_monitor(&spans, hit.x, hit.y))
        else {
            return;
        };
        let (nx, ny) = local_normalized(&spans[idx], hit.x, hit.y);
        let (rel_x, rel_y) = primary_span(&spans)
            .map(|p| spatial_relative(&p, hit.x, hit.y))
            .unwrap_or((0, 0));
        // Knock intensity from the mean perpendicular window speed (user
        // spec round 8): the LINEAR scale — brightness grows evenly with the
        // approach speed; the tight area comes from the quadratic radius.
        let intensity = knock_intensity(hit.speed_px_s);
        let impulse = (intensity * 255.0).round().clamp(1.0, 255.0) as u8;
        if let Some(net) = self.net.as_ref() {
            net.send_knock(idx as u8, nx, ny, impulse, rel_x, rel_y);
        }
        // Block the struck wall's edge line on a contact knock (hysteresis):
        // it re-arms only once the cursor moves 10 px inside. The inward sign
        // is the side the cursor came from (its previous position) — robust
        // to the edge-line-equals-center tie (QA MINOR fix round); a degenerate
        // prev-on-the-wall falls back to the virtual-screen-center side.
        if hit.kind == membrane::KnockKind::Contact {
            if let Some(line @ (vertical, fixed)) = membrane::edge_line(&self.membrane[hit.segment])
            {
                if !self.blocked_edges.iter().any(|&(l, _)| l == line) {
                    let delta = if vertical {
                        px as f32 - fixed as f32
                    } else {
                        py as f32 - fixed as f32
                    };
                    let center = virtual_center(&self.monitors);
                    let inward = if delta != 0.0 {
                        delta.signum()
                    } else if vertical {
                        if center.0 > fixed as f32 {
                            1.0
                        } else {
                            -1.0
                        }
                    } else if center.1 > fixed as f32 {
                        1.0
                    } else {
                        -1.0
                    };
                    self.blocked_edges.push((line, inward));
                }
            }
        }
        let color = self
            .self_session
            .map(session_color)
            .unwrap_or(KNOCK_FALLBACK_COLOR);
        let scale = self.monitors.get(idx).map(|m| m.scale).unwrap_or(1.0);
        // No cooldown (user spec round 3): every hit spawns its own
        // independent wave + spark packet. The SAME intensity rides the wire
        // (impulse = round(intensity * 255)) and drives the local render.
        self.spawn_impact(
            now_ms,
            hit.segment,
            (hit.x, hit.y),
            color,
            intensity,
            scale,
            impulse,
        );
        toy_telemetry(&format!(
            "local knock seg={} ({},{}) impulse={impulse}",
            hit.segment, hit.x, hit.y
        ));
    }

    /// Broadcast our spatial monitor layout so peers know our real screen
    /// bounds vs hard outer walls (issues 007 + 009).
    fn send_local_layout(&self) {
        if let Some(net) = &self.net {
            let rects = encode_local_layout(&self.monitor_spans());
            if !rects.is_empty() {
                net.send_layout(rects);
            }
        }
    }

    /// Spawn a soft liquid-membrane seam transition (ripple + flying droplet,
    /// issue 009) without hard knock sparks or wire `KNOCK`.
    fn spawn_seam_transition(
        &mut self,
        now_ms: u64,
        seg: membrane::Segment,
        hit: (i32, i32),
        prev: (i32, i32),
        curr: (i32, i32),
        color: (f32, f32, f32),
    ) {
        let hit_f = (hit.0 as f32, hit.1 as f32);
        let (ra, rb) = offscreen::centered_segment(
            (seg.ax as f32, seg.ay as f32),
            (seg.bx as f32, seg.by as f32),
            hit_f,
            offscreen::RIPPLE_HALF_PX,
        );
        self.ripples.push(MembraneRipple {
            a: ra,
            b: rb,
            color,
            start_ms: now_ms,
        });
        let dx = (curr.0 - prev.0) as f32;
        let dy = (curr.1 - prev.1) as f32;
        let len = dx.hypot(dy);
        if len >= 1e-3 {
            self.droplets.push(PeerDroplet {
                session: None,
                color,
                droplet: offscreen::Droplet::fly(hit_f, (dx / len, dy / len), now_ms),
            });
        }
        self.slots_dirty = true;
    }

    /// Stage 5.1: the local cursor pushes the ball (proximity + speed).
    /// The impulse is relayed (TOY_EVENT push, unreliable) so every client
    /// applies the same impulse to its local ball; the sender applies it
    /// immediately (the relay excludes the sender — no echo).
    fn detect_ball_push(
        &mut self,
        now_ms: u64,
        sample: input::CursorSample,
        cursor_prev: Option<(i32, i32, u64)>,
    ) {
        if self.net.is_none() {
            return;
        }
        let Some((px, py, prev_ms)) = cursor_prev else {
            return;
        };
        let dt = now_ms.saturating_sub(prev_ms);
        if dt == 0 {
            return;
        }
        let dx = (sample.x - px) as f32;
        let dy = (sample.y - py) as f32;
        let path = (dx * dx + dy * dy).sqrt();
        let speed = path / (dt as f32 / 1000.0);
        if speed < BALL_PUSH_MIN_SPEED {
            return;
        }
        if now_ms.saturating_sub(self.last_ball_push_ms) < BALL_PUSH_COOLDOWN_MS {
            return;
        }
        let bx = self.ball.x;
        let by = self.ball.y;
        let ox = sample.x as f32 - bx;
        let oy = sample.y as f32 - by;
        if (ox * ox + oy * oy).sqrt() > BALL_PUSH_RADIUS_PX {
            return;
        }
        // Impulse along the cursor movement direction, capped to wire i8.
        let units = speed / TOY_IMPULSE_SCALE as f32;
        let ix = (dx / path * units).clamp(-127.0, 127.0) as i8;
        let iy = (dy / path * units).clamp(-127.0, 127.0) as i8;
        if ix == 0 && iy == 0 {
            return;
        }
        // Immediate local feedback (no echo: the relay excludes the sender).
        self.ball.apply_impulse(ix, iy);
        self.ball_is_authority = true;
        self.ball_last_sync_ms = now_ms;
        self.ball_was_moving = true;
        self.ball_remote_seq = None;
        self.send_ball_snapshot(TOY_KIND_PUSH, ix, iy);
        self.last_ball_push_ms = now_ms;
        toy_telemetry(&format!(
            "ball push ix={ix} iy={iy} (speed {speed:.0} px/s)"
        ));
    }

    /// Encode the current ball `(pos, vel)` in primary-relative spatial fixed-point.
    fn ball_to_spatial(&self) -> Option<(u8, u16, u16, i16, i16, i16, i16)> {
        let primary = primary_rect(&self.monitors)?;
        let h = (primary.bottom - primary.top) as f32;
        if h <= 0.0 {
            return None;
        }
        let rel_x = rel_to_fixed((self.ball.x - primary.left as f32) / h);
        let rel_y = rel_to_fixed((self.ball.y - primary.top as f32) / h);
        let vx = vel_to_fixed(self.ball.vx / h);
        let vy = vel_to_fixed(self.ball.vy / h);
        let spans = self.monitor_spans();
        let (bx, by) = (self.ball.x as i32, self.ball.y as i32);
        let idx = locate_monitor(&spans, bx, by).unwrap_or(0);
        let (nx, ny) = spans
            .get(idx)
            .map(|span| local_normalized(span, bx, by))
            .unwrap_or((0, 0));
        Some((idx as u8, nx, ny, rel_x, rel_y, vx, vy))
    }

    /// Decode authoritative spatial `(rel_x, rel_y, vx, vy)` into local scene
    /// pixels clamped inside the local virtual bounds.
    fn ball_from_spatial(
        &self,
        rel_x: i16,
        rel_y: i16,
        vx: i16,
        vy: i16,
    ) -> Option<(f32, f32, f32, f32)> {
        let primary = primary_rect(&self.monitors)?;
        let h = (primary.bottom - primary.top) as f32;
        if h <= 0.0 {
            return None;
        }
        let mut x = primary.left as f32 + fixed_to_rel(rel_x) * h;
        let mut y = primary.top as f32 + fixed_to_rel(rel_y) * h;
        let bounds = virtual_rect(&self.monitors);
        let left = bounds.left as f32 + crate::toy::BALL_RADIUS_PX;
        let right = bounds.right as f32 - crate::toy::BALL_RADIUS_PX;
        let top = bounds.top as f32 + crate::toy::BALL_RADIUS_PX;
        let bottom = bounds.bottom as f32 - crate::toy::BALL_RADIUS_PX;
        if right > left {
            x = x.clamp(left, right);
        }
        if bottom > top {
            y = y.clamp(top, bottom);
        }
        let tvx = fixed_to_vel(vx) * h;
        let tvy = fixed_to_vel(vy) * h;
        Some((x, y, tvx, tvy))
    }

    /// Send an authoritative ball push or state snapshot (issue 008).
    fn send_ball_snapshot(&self, kind: u8, ix: i8, iy: i8) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let Some((idx, nx, ny, rel_x, rel_y, vx, vy)) = self.ball_to_spatial() else {
            return;
        };
        net.send_toy_event(kind, TOY_BALL, idx, nx, ny, ix, iy, rel_x, rel_y, vx, vy);
    }

    /// While this client is the ball authority (last pusher), stream periodic
    /// `TOY_KIND_STATE` snapshots while moving and one final rest snapshot
    /// when the ball settles (issue 008).
    fn sync_ball_state(&mut self, now_ms: u64) {
        if !self.ball_is_authority || self.net.is_none() {
            return;
        }
        let moving = self.ball.speed() >= crate::toy::BALL_REST_SPEED;
        if moving {
            if now_ms.saturating_sub(self.ball_last_sync_ms) >= BALL_SYNC_INTERVAL_MS {
                self.send_ball_snapshot(TOY_KIND_STATE, 0, 0);
                self.ball_last_sync_ms = now_ms;
            }
            self.ball_was_moving = true;
        } else if self.ball_was_moving {
            self.send_ball_snapshot(TOY_KIND_STATE, 0, 0);
            self.ball_last_sync_ms = now_ms;
            self.ball_was_moving = false;
        }
    }

    /// Spawn an independent impact (stage 5.1, RGB-strip model, user spec
    /// round 3): a new wave with its own fixed perimeter center, hybrid
    /// radius, and fade timer — existing waves are untouched (they keep
    /// fading in place and sum additively) — plus its own spark packet
    /// (gated by intensity: 0 below [`sparks::SPARK_INTENSITY_THRESHOLD`],
    /// 3..14 above; user spec round 9) fanning strictly inside the screen
    /// around the inward normal of the struck segment. No cooldown: every
    /// hit registers.
    // The knock payload (segment/hit/intensity/scale/impulse) travels
    // together; splitting it would not simplify either call site.
    #[allow(clippy::too_many_arguments)]
    fn spawn_impact(
        &mut self,
        now_ms: u64,
        segment: usize,
        hit: (i32, i32),
        color: (f32, f32, f32),
        intensity: f32,
        scale: f32,
        impulse: u8,
    ) {
        if self.membrane.is_empty() || segment >= self.membrane.len() {
            return;
        }
        // ONE intensity drives everything below (user spec round 8/9) — and
        // it is the SAME value the wire carries (impulse = round(intensity *
        // 255)), so sender and receiver render identically: the LINEAR knock
        // intensity -> QUADRATIC radius (weak/medium hits stay compact, a
        // sharp flick opens the wide arc), the wave peak, and the spark gate
        // (below SPARK_INTENSITY_THRESHOLD light touches spawn no sparks).
        // Brightness: a weak touch sits at WAVE_ALPHA_WEAK (visible), a
        // strong hit ramps to 1.0 — pure profile color, no white.
        let radius = wave_radius(intensity, scale);
        let peak = wave_peak(f32::from(impulse) / 255.0);
        let hit_f = (hit.0 as f32, hit.1 as f32);
        let distances = membrane::perimeter_distances(&self.membrane, segment, hit);
        // Lit segments: only those within the radius (the wave is a finite
        // arc). Precomputed at spawn (the center is fixed), so the per-tick
        // loop touches only the arc — keeps ~4 px subdivision cheap.
        let lit: Vec<(usize, f32)> = distances
            .iter()
            .enumerate()
            .filter(|&(_, &d)| d < radius)
            .map(|(index, &d)| (index, d))
            .collect();
        // The wave lives until the whole arc has deployed and finished its
        // synchronous fade (removal threshold: drop at zero light).
        let deploy = radius / WAVE_SPEED_PX_MS;
        let end_ms = now_ms + deploy as u64 + FLASH_RISE_MS + FLASH_FADE_MS + 1;
        self.waves.push(ImpactWave {
            start_ms: now_ms,
            end_ms,
            color,
            peak,
            radius,
            lit,
        });

        // Sparks: gated + scaled by the SAME intensity (user spec round 9 —
        // light touches spawn none); fan strictly inside the screen around
        // the inward normal; seeded per impact (deterministic replay).
        // For internal-seam knocks (a peer knocking their own wall that maps
        // onto our monitor junction), bias the normal toward the primary
        // monitor center so sparks fan into the shared screen.
        let toward = if self.membrane[segment].seam {
            primary_rect(&self.monitors)
                .map(|r| {
                    (
                        (r.left + r.right) as f32 / 2.0,
                        (r.top + r.bottom) as f32 / 2.0,
                    )
                })
                .unwrap_or_else(|| virtual_center(&self.monitors))
        } else {
            virtual_center(&self.monitors)
        };
        let normal = membrane::inward_normal(&self.membrane[segment], toward);
        let mut rng = sparks::Rng::new(
            now_ms.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ ((segment as u64) << 32)
                ^ ((hit.0 as u64) << 16)
                ^ hit.1 as u64,
        );
        self.sparks.extend(sparks::spawn_sparks(
            &mut rng, hit_f, normal, intensity, color,
        ));
    }

    /// Dev sandbox tick (one per render tick, after the single cursor poll):
    /// 1. classify the local cursor against the unsubdivided membrane
    ///    (`[LOCAL_SEAM]` strict crossings — each emits a membrane rupture
    ///    ripple + an ejected droplet — and `[LOCAL_WALL]` contact with
    ///    per-wall hysteresis);
    /// 2. project the cursor onto the bot's 4:3 view and log the
    ///    visibility transitions (`[BOT_VIEWPORT_ENTER]` / `[BOT_VIEWPORT_EXIT]`)
    ///    plus the throttled out-distance sample (`[BOT_VIEWPORT_DISTANCE]`);
    ///    the drawn beacon glides with [`sandbox::smooth_anchor`] damping;
    ///    EXIT ripples the exit edge, ENTER ripples inward + retracts the
    ///    beacon into the cursor;
    /// 3. advance the wall-bumping bot and log its strikes
    ///    (`[BOT_4_3_WALL]`), spawning a fading highlight on the frame.
    #[cfg(feature = "dev")]
    fn tick_sandbox(&mut self, now_ms: u64, sample: input::CursorSample) {
        let Some(sb) = self.sandbox.as_mut() else {
            return;
        };
        // 1a) Seam transitions: strict path crossings between monitors. Each
        // crossing emits a membrane rupture ripple along the seam (no sparks)
        // and ejects a glowing droplet into the entered monitor, flying on the
        // cursor's inertia (step 3 liquid membrane).
        if let Some(prev) = sb.last_cursor {
            for seam in sandbox::seam_crossings(&self.sandbox_crossings, prev, (sample.x, sample.y))
            {
                sandbox_telemetry(&format!(
                    "[LOCAL_SEAM] segment={} at ({},{})",
                    seam.segment, seam.x, seam.y
                ));
                let seg = &self.sandbox_crossings[seam.segment];
                let ripple = sandbox::centered_segment(
                    (seg.ax as f32, seg.ay as f32),
                    (seg.bx as f32, seg.by as f32),
                    (seam.x as f32, seam.y as f32),
                    sandbox::RIPPLE_HALF_PX,
                );
                sb.ripples.push(SandboxRipple {
                    a: ripple.0,
                    b: ripple.1,
                    start_ms: now_ms,
                });
                // Droplet direction = the cursor's motion (prev -> sample).
                let dx = sample.x - prev.0;
                let dy = sample.y - prev.1;
                let len = ((dx * dx + dy * dy) as f32).sqrt();
                let dir = if len < 1e-3 {
                    (1.0, 0.0)
                } else {
                    (dx as f32 / len, dy as f32 / len)
                };
                sb.droplets.push(sandbox::Droplet::fly(
                    (seam.x as f32, seam.y as f32),
                    dir,
                    now_ms,
                ));
            }
        }
        sb.last_cursor = Some((sample.x, sample.y));

        // 1b) Wall transitions: contact with per-wall hysteresis. The OS
        // clamps the cursor inside the virtual screen, so walls are TOUCHED,
        // never crossed — contact (<= [`sandbox::WALL_CONTACT_PX`]) is the
        // observable wall transition. A wall logs once per episode and
        // re-arms once the cursor moves [`sandbox::WALL_REARM_PX`] away from
        // its edge line (edge grinding dies, mirrors the product knock).
        sb.blocked_walls.retain(|&(vertical, fixed)| {
            let dist = if vertical {
                (sample.x - fixed).abs()
            } else {
                (sample.y - fixed).abs()
            };
            dist as f32 <= sandbox::WALL_REARM_PX
        });
        for wall in sandbox::wall_contacts(&self.sandbox_crossings, (sample.x, sample.y)) {
            // Walls are never seams: `edge_line` always resolves for them
            // (the defensive `continue` keeps the loop total).
            let Some(line) = membrane::edge_line(&self.sandbox_crossings[wall.segment]) else {
                continue;
            };
            if !sb.blocked_walls.contains(&line) {
                sb.blocked_walls.push(line);
                sandbox_telemetry(&format!(
                    "[LOCAL_WALL] segment={} at ({},{})",
                    wall.segment, wall.x, wall.y
                ));
            }
        }

        // Shared step clock for the marker damping and the bot (clamped so a
        // stall never teleports anything).
        let dt = if sb.last_tick_ms == 0 {
            16 // first tick after bootstrap: conservative default step
        } else {
            now_ms.saturating_sub(sb.last_tick_ms).min(100)
        };
        sb.last_tick_ms = now_ms;

        // 2) Bot view projection: boundary anchor + enter/exit edges. Enter/
        // exit are VISIBILITY transitions only — never wall strikes, no
        // sparks (the bot's `[BOT_4_3_WALL]` below is the only strike class).
        // Step 3: EXIT emits a membrane rupture ripple along the exit edge;
        // ENTER ruptures the membrane inward (ripple on the beacon edge) and
        // pulls the beacon back into the cursor as a retraction droplet.
        let proj = sandbox::project_to_view(sb.view, sample.x as f32, sample.y as f32);
        if let Some(inside) = sb.cursor_inside {
            if inside != proj.inside {
                if proj.inside {
                    sandbox_telemetry("[BOT_VIEWPORT_ENTER]");
                    // The beacon (still at its damped position) ruptures the
                    // membrane inward + retracts into the returning cursor.
                    if let (Some(beacon), Some(edge)) = (sb.proj_smooth, sb.beacon_edge) {
                        match edge {
                            sandbox::ViewEdge::Corner => {
                                let [h, v] = sandbox::corner_ripple(
                                    sb.view,
                                    beacon,
                                    sandbox::RIPPLE_HALF_PX,
                                );
                                sb.ripples.push(SandboxRipple {
                                    a: h.0,
                                    b: h.1,
                                    start_ms: now_ms,
                                });
                                sb.ripples.push(SandboxRipple {
                                    a: v.0,
                                    b: v.1,
                                    start_ms: now_ms,
                                });
                            }
                            e => {
                                let (ea, eb) =
                                    sandbox::edge_endpoints(sb.view, e).unwrap_or((beacon, beacon));
                                let (a, b) = sandbox::centered_segment(
                                    ea,
                                    eb,
                                    beacon,
                                    sandbox::RIPPLE_HALF_PX,
                                );
                                sb.ripples.push(SandboxRipple {
                                    a,
                                    b,
                                    start_ms: now_ms,
                                });
                            }
                        }
                        sb.droplets.push(sandbox::Droplet::retract(
                            beacon,
                            (sample.x as f32, sample.y as f32),
                            now_ms,
                        ));
                    }
                } else {
                    sandbox_telemetry(&format!(
                        "[BOT_VIEWPORT_EXIT] edge={} anchor=({:.0},{:.0})",
                        proj.edge.map(edge_name).unwrap_or("-"),
                        proj.anchor_x,
                        proj.anchor_y
                    ));
                    // The indicator pops in (elastic appearance) from here.
                    sb.indicator_spawn_ms = Some(now_ms);
                    // Membrane rupture ripple along the exit edge (delicate,
                    // no sparks). Corner exits ripple both adjacent edges.
                    if let Some(edge) = proj.edge {
                        let anchor = (proj.anchor_x, proj.anchor_y);
                        match edge {
                            sandbox::ViewEdge::Corner => {
                                let [h, v] = sandbox::corner_ripple(
                                    sb.view,
                                    anchor,
                                    sandbox::RIPPLE_HALF_PX,
                                );
                                sb.ripples.push(SandboxRipple {
                                    a: h.0,
                                    b: h.1,
                                    start_ms: now_ms,
                                });
                                sb.ripples.push(SandboxRipple {
                                    a: v.0,
                                    b: v.1,
                                    start_ms: now_ms,
                                });
                            }
                            e => {
                                let (ea, eb) =
                                    sandbox::edge_endpoints(sb.view, e).unwrap_or((anchor, anchor));
                                let (a, b) = sandbox::centered_segment(
                                    ea,
                                    eb,
                                    anchor,
                                    sandbox::RIPPLE_HALF_PX,
                                );
                                sb.ripples.push(SandboxRipple {
                                    a,
                                    b,
                                    start_ms: now_ms,
                                });
                            }
                        }
                    }
                }
            }
        }
        sb.cursor_inside = Some(proj.inside);
        if proj.inside {
            // Indicator hidden (it retracted into the cursor): re-prime the
            // damping on the next outside tick.
            sb.proj_smooth = None;
            sb.beacon_edge = None;
            sb.indicator_spawn_ms = None;
            sb.last_out_report_ms = 0;
        } else {
            // Damped indicator: the drawn position glides toward the inset
            // target (the boundary anchor moved inside by radius + gap +
            // arrow length + margin, so the arrow tip never crosses the
            // frame) instead of jittering with the mouse. Events above log
            // the EXACT boundary anchor; only the render uses the smoothed
            // inset position. First outside tick = de facto exit: start the
            // elastic pop-in even when no ENTER->EXIT transition fired (app
            // start / topology rebuild / resume while outside re-prime
            // silently with `cursor_inside = None`). Subsequent ticks keep
            // the spawn clock.
            if sb.proj_smooth.is_none() {
                sb.indicator_spawn_ms = Some(now_ms);
            }
            let out = sandbox::out_distance(sb.view, sample.x as f32, sample.y as f32);
            let target = sandbox::indicator_position(sb.view, (proj.anchor_x, proj.anchor_y));
            sb.proj_smooth = Some(sandbox::smooth_anchor(sb.proj_smooth, target, dt as f32));
            // Track the indicator's current edge (for the ENTER inward ripple).
            sb.beacon_edge = proj.edge;
            // Throttled out-of-view distance sample (the arrow-sharpening input
            // for the render + the beacon-scaling input for the next
            // increment): immediate on the exit tick, then one line per
            // [`SANDBOX_OUT_REPORT_MS`].
            if sb.last_out_report_ms == 0
                || now_ms.saturating_sub(sb.last_out_report_ms) >= SANDBOX_OUT_REPORT_MS
            {
                sb.last_out_report_ms = now_ms;
                sandbox_telemetry(&format!(
                    "[BOT_VIEWPORT_DISTANCE] edge={} out={:.0}px",
                    proj.edge.map(edge_name).unwrap_or("-"),
                    out
                ));
            }
        }

        // 3) Wall-bumping bot + hit highlights (BotWall class: solid strike
        // on the 4:3 contour with the fading highlight — the only sparks).
        if let Some(hit) = sb.bot.tick(now_ms, dt) {
            sandbox_telemetry(&format!(
                "[BOT_4_3_WALL] edge={} at ({:.0},{:.0}) speed={:.0} px/s",
                edge_name(hit.edge),
                hit.x,
                hit.y,
                hit.speed_px_s
            ));
            let (a, b) = sandbox::hit_highlight(sb.view, &hit);
            sb.highlights.push(SandboxHighlight {
                ax: a.0,
                ay: a.1,
                bx: b.0,
                by: b.1,
                start_ms: now_ms,
            });
        }
        sb.highlights
            .retain(|h| now_ms.saturating_sub(h.start_ms) < SANDBOX_HIGHLIGHT_MS);
        // Retraction droplets chase the LIVE cursor: the target is refreshed
        // every tick so the droplet collapses into the cursor's CURRENT
        // position, not the stale boundary-crossing point captured at ENTER.
        let live_cursor = (sample.x as f32, sample.y as f32);
        for d in sb.droplets.iter_mut() {
            if let sandbox::DropletKind::Retract { to, .. } = &mut d.kind {
                *to = live_cursor;
            }
        }
        // Step 3: prune expired ripples and droplets (both are start_ms-based,
        // so this is a bounded-age cull, never a continuous stream).
        sb.ripples
            .retain(|r| now_ms.saturating_sub(r.start_ms) < sandbox::RIPPLE_LIFE_MS);
        sb.droplets
            .retain(|d| now_ms.saturating_sub(d.start_ms) < d.life_ms);
    }

    /// Emit dev fake-peer samples into their interpolation slots.
    #[cfg(feature = "dev")]
    fn emit_fake(&mut self, now_ms: u64) {
        let Some(fake) = self.fake.as_mut() else {
            return;
        };
        for emitted in fake.tick(now_ms) {
            let session = FAKE_SESSION_BASE + emitted.index as u16;
            let Some(&slot) = self.peer_slots.get(&session) else {
                continue;
            };
            // Rising edge of the button bit starts a click-ring pulse.
            if emitted.buttons != 0 && self.prev_buttons[slot] == 0 {
                self.click_ms[slot] = Some(now_ms);
            }
            self.prev_buttons[slot] = emitted.buttons;
            let s = Sample {
                recv_ms: now_ms,
                sender_ts_ms: now_ms as u16,
                x: emitted.x,
                y: emitted.y,
                seq: emitted.seq as u16,
            };
            let accepted = if self.is_legacy_netcode() {
                self.legacy_motions[slot].push(s)
            } else {
                self.motions[slot].push(s)
            };
            if accepted {
                if let Some(dbg) = self.net_debug.as_mut() {
                    dbg.record_pos(session, now_ms, emitted.x, emitted.y, emitted.seq as u16);
                }
            }
        }
    }

    /// Render the scene with per-overlay gating (stage-1 ghost-clear
    /// pattern): an overlay renders while it contains cursors or a glowing
    /// flash, while the ball MOVES inside it, plus one final frame after
    /// they leave so stale pixels get cleared. A resting ball and the
    /// static membrane do not force frames — skipped overlays keep their
    /// last committed pixels (membrane + ball stay visible).
    fn render_scene(&mut self, scene: &Scene, ball_moved: bool) {
        let flash_glowing = scene
            .flashes
            .iter()
            .any(|flash| flash.lights.iter().any(|&light| light > 0.003));
        for (index, overlay) in self.overlays.iter().enumerate() {
            let monitor = self.monitors[index];
            let in_monitor = |x: f32, y: f32| {
                x >= monitor.left as f32 - CULL_MARGIN
                    && x <= monitor.right as f32 + CULL_MARGIN
                    && y >= monitor.top as f32 - CULL_MARGIN
                    && y <= monitor.bottom as f32 + CULL_MARGIN
            };
            let ball_in_monitor = scene.ball.is_some_and(|ball| in_monitor(ball.x, ball.y));
            // mut only in dev builds (the sandbox gate below reassigns).
            #[cfg_attr(not(feature = "dev"), allow(unused_mut))]
            let mut has = scene
                .cursors
                .iter()
                .any(|cursor| in_monitor(cursor.x, cursor.y))
                || (ball_moved && (ball_in_monitor || self.overlay_ball_drawn[index]))
                || flash_glowing
                // Live sparks on this monitor keep it rendering (demo
                // feedback 2026-12-22: sparks "froze" when no other content
                // forced a frame — their pixels were skipped mid-flight).
                || scene
                    .sparks
                    .iter()
                    .any(|spark| in_monitor(spark.x, spark.y))
                // Production + dev: off-screen indicators, membrane rupture
                // ripples, and glowing droplets touching this monitor.
                || scene.indicators.iter().any(|ind| {
                    in_monitor(ind.anchor_x, ind.anchor_y)
                        || (ind.show_guide_line && in_monitor(ind.cursor_x, ind.cursor_y))
                })
                || scene
                    .ripples
                    .iter()
                    .any(|r| in_monitor(r.ax, r.ay) || in_monitor(r.bx, r.by))
                || scene.droplets.iter().any(|d| in_monitor(d.x, d.y))
                || scene
                    .net_stats_hud
                    .as_ref()
                    .is_some_and(|h| h.origin == (monitor.left, monitor.top))
                || scene
                    .toast
                    .as_ref()
                    .is_some_and(|t| t.origin == (monitor.left, monitor.top))
                || scene
                    .activity
                    .as_ref()
                    .is_some_and(|a| a.origin == (monitor.left, monitor.top));
            // Dev sandbox: the frame, bot, or projection marker touching this
            // monitor keeps it rendering (the projection line can span both
            // monitors: each overlay draws its clipped portion).
            #[cfg(feature = "dev")]
            if sandbox_touches(scene, monitor) || net_debug_touches(scene, monitor) {
                has = true;
            }
            if has || self.overlay_had_content[index] {
                // Render errors are non-fatal for overlay frames; visual
                // regressions are caught by the probe and user checks.
                let _ = overlay.render_scene(scene);
                self.overlay_had_content[index] = has;
                self.overlay_ball_drawn[index] = ball_in_monitor;
            }
        }
    }
}

#[cfg(test)]
mod resume_tests {
    use super::prune_stale_slots;
    use std::collections::HashMap;

    /// Sleep/resume resync: the JOINED snapshot is authoritative — slots for
    /// sessions absent from it (peers that churned while we slept) are
    /// dropped, live sessions keep their slots.
    #[test]
    fn prune_drops_absent_sessions_and_keeps_live() {
        let mut slots: HashMap<u16, usize> = HashMap::from([(1, 0), (2, 1), (3, 2)]);
        prune_stale_slots(&mut slots, &[1, 3]);
        assert_eq!(slots.len(), 2);
        assert!(slots.contains_key(&1));
        assert!(slots.contains_key(&3));
        // An empty snapshot (room emptied during sleep) clears everything.
        prune_stale_slots(&mut slots, &[]);
        assert!(slots.is_empty());
    }

    #[test]
    fn ball_remote_seq_rejects_reordered_push_and_accepts_rejoined_session() {
        use super::accept_ball_remote_seq;
        let mut last = None;
        assert!(accept_ball_remote_seq(&mut last, 1, 11)); // STATE seq=11 arrives first
        assert!(!accept_ball_remote_seq(&mut last, 1, 10)); // late PUSH seq=10 rejected
        assert_eq!(last, Some((1, 11)));
        assert!(accept_ball_remote_seq(&mut last, 2, 1)); // different peer takes over
        assert_eq!(last, Some((2, 1)));
        // Pruning on PeerLeave/PeerJoin clears state so reused session seq=1 is accepted.
        last = Some((1, 500));
        if last.is_some_and(|(s, _)| s == 1) {
            last = None;
        }
        assert!(accept_ball_remote_seq(&mut last, 1, 1));
    }

    #[test]
    fn out_of_order_rejected_pos_does_not_overwrite_peer_game_flags() {
        use super::update_peer_game_flags_if_accepted;
        use crate::interp::{PeerMotion, Sample};
        use tonaria_protocol::types::{FLAG_GAME_CAPTURED, FLAG_IN_GAME};
        let mut motion = PeerMotion::new();
        let mut flags_map = HashMap::new();

        // Forward seq=101 enters game + captured.
        let acc1 = motion.push(Sample {
            recv_ms: 1000,
            sender_ts_ms: 1000,
            x: 500.0,
            y: 500.0,
            seq: 101,
        });
        assert!(acc1);
        let changed1 = update_peer_game_flags_if_accepted(
            &mut flags_map,
            7,
            FLAG_IN_GAME | FLAG_GAME_CAPTURED,
            acc1,
        );
        assert!(changed1);
        assert_eq!(flags_map[&7], FLAG_IN_GAME | FLAG_GAME_CAPTURED);

        // UDP-reordered older seq=100 with flags=0 is rejected by PeerMotion::push
        // and must NOT clear peer_game_flags.
        let acc2 = motion.push(Sample {
            recv_ms: 1010,
            sender_ts_ms: 990,
            x: 490.0,
            y: 500.0,
            seq: 100,
        });
        assert!(!acc2);
        let changed2 = update_peer_game_flags_if_accepted(&mut flags_map, 7, 0, acc2);
        assert!(!changed2);
        assert_eq!(flags_map[&7], FLAG_IN_GAME | FLAG_GAME_CAPTURED);
    }

    #[test]
    fn peer_knock_accepts_shared_seam_and_suppresses_interior_or_offscreen() {
        use super::select_peer_knock_segment;
        use crate::membrane;
        let dual = membrane::build(&[
            membrane::Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            membrane::Rect {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            },
        ]);
        // Single-monitor peer knocks its right wall (1920, 540), which is an
        // internal seam on the dual-monitor receiver -> accepted on that seam.
        let seam_seg =
            select_peer_knock_segment(&dual, 1920.0, 540.0, Some(true)).expect("seam knock");
        assert!(dual[seam_seg].seam);
        // Narrower 4:3 peer knocks (1440, 540) inside receiver interior -> suppressed.
        assert!(select_peer_knock_segment(&dual, 1440.0, 540.0, Some(true)).is_none());
        // Distant off-screen monitor knock -> suppressed.
        assert!(select_peer_knock_segment(&dual, 4200.0, 540.0, Some(true)).is_none());
        // Off-screen peer -> suppressed even near an outer wall.
        assert!(select_peer_knock_segment(&dual, 500.0, 0.0, Some(false)).is_none());
        // Shared outer wall (top wall at y=0, within 24 px) -> accepted on outer segment.
        let seg = select_peer_knock_segment(&dual, 500.0, 2.0, Some(true)).expect("outer wall");
        assert!(!dual[seg].seam);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::{reset_receiver_state, stale_removals};
    use crate::interp::{PeerMotion, Sample, STALE_REMOVE_MS};
    use crate::net::session::DedupRing;
    use std::collections::HashMap;

    /// Issue 006 rejoin hardening: across a discontinuity (resume resync,
    /// reconnect) the dedup ring and the warmed seq gates must forget the
    /// pre-rejoin state — the server reuses session ids and a rejoined
    /// peer restarts seq at 1, so stale entries would false-drop its first
    /// samples. Rendered positions and click pulses belong to the previous
    /// membership and clear too.
    #[test]
    fn reset_clears_dedup_and_seq_gates() {
        let mut dedup = DedupRing::new();
        assert!(dedup.check_and_insert(3, 40)); // pre-rejoin pair
        let mut motions = vec![PeerMotion::new()];
        assert!(motions[0].push(Sample {
            recv_ms: 0,
            sender_ts_ms: 0,
            x: 1.0,
            y: 1.0,
            seq: 40
        }));
        // A replayed low seq is dropped by the warmed gate...
        assert!(!motions[0].push(Sample {
            recv_ms: 1,
            sender_ts_ms: 1,
            x: 2.0,
            y: 2.0,
            seq: 5
        }));

        let mut prev_positions = vec![Some((1.0, 1.0))];
        let mut click_ms = vec![Some(5u64)];
        let mut prev_buttons = vec![1u8];
        reset_receiver_state(
            &mut dedup,
            &mut motions,
            &mut prev_positions,
            &mut click_ms,
            &mut prev_buttons,
        );

        // ...after the reset the same pair is "new" again, and a peer
        // restarting seq at 1 is accepted instead of false-dropped.
        assert!(dedup.check_and_insert(3, 40));
        assert!(motions[0].push(Sample {
            recv_ms: 2,
            sender_ts_ms: 2,
            x: 3.0,
            y: 3.0,
            seq: 1
        }));
        assert_eq!(prev_positions, vec![None]);
        assert_eq!(click_ms, vec![None]);
        assert_eq!(prev_buttons, vec![0]);
    }

    /// The 5 s stale-removal sweep (safety net; PEER_LEAVE is the
    /// authoritative removal): only peers whose last sample exceeds the
    /// threshold are listed; fresh peers and peers without samples stay.
    #[test]
    fn stale_removals_lists_only_overaged_peers() {
        let mut old = PeerMotion::new();
        assert!(old.push(Sample {
            recv_ms: 0,
            sender_ts_ms: 0,
            x: 0.0,
            y: 0.0,
            seq: 1
        }));
        let mut fresh = PeerMotion::new();
        assert!(fresh.push(Sample {
            recv_ms: 9_000,
            sender_ts_ms: 9_000,
            x: 0.0,
            y: 0.0,
            seq: 1
        }));
        let motions = vec![old, fresh, PeerMotion::new()];
        let slots: HashMap<u16, usize> = HashMap::from([(1, 0), (2, 1), (3, 2)]);

        let removals = stale_removals(&slots, &motions, 10_000);
        assert_eq!(removals, vec![(1, 10_000)]);
        // Boundary: exactly STALE_REMOVE_MS is kept (removal is strict >).
        assert!(stale_removals(&slots, &motions, STALE_REMOVE_MS).is_empty());
        assert_eq!(
            stale_removals(&slots, &motions, STALE_REMOVE_MS + 1),
            vec![(1, STALE_REMOVE_MS + 1)]
        );
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::frame_interval_from_hz;

    /// Pure pacing map: unknown Hz falls back to 16 ms; the interval tracks
    /// the refresh rate inside the 4-25 ms clamp (30 Hz -> 33 ms clamps to
    /// the 25 ms ceiling; 240 Hz floors at 4 ms).
    #[test]
    fn interval_maps_refresh_rate_to_frame_pace() {
        assert_eq!(frame_interval_from_hz(0), 16);
        assert_eq!(frame_interval_from_hz(60), 16);
        assert_eq!(frame_interval_from_hz(144), 6);
        assert_eq!(frame_interval_from_hz(240), 4);
        assert_eq!(frame_interval_from_hz(30), 25);
        assert_eq!(frame_interval_from_hz(50), 20);
    }
}

#[cfg(test)]
mod toys_tests {
    use super::{
        knock_intensity, spatial_factor, virtual_center, virtual_rect, wave_light, wave_peak,
        wave_radius, window_mean_speeds, ImpactWave, FLASH_FADE_MS, FLASH_RISE_MS,
        KNOCK_MAX_SPEED_PX_S, KNOCK_MIN_SPEED_PX_S, WAVE_ALPHA_WEAK, WAVE_BASE_RADIUS_PX,
        WAVE_DYNAMIC_BONUS_PX, WAVE_SOFT_BAND, WAVE_SPEED_PX_MS,
    };
    use crate::win::monitors::MonitorRect;

    fn wave(start_ms: u64, radius: f32) -> ImpactWave {
        ImpactWave {
            start_ms,
            end_ms: start_ms + 100_000,
            color: (1.0, 1.0, 1.0),
            peak: 0.8,
            radius,
            lit: Vec::new(),
        }
    }

    /// Hybrid radius (user spec round 8): base + intensity^2 * bonus,
    /// DPI-scaled. The quadratic curve keeps weak/medium hits compact.
    #[test]
    fn wave_radius_grows_quadratically_with_intensity() {
        // Zero intensity: compact base radius, DPI-scaled.
        assert_eq!(wave_radius(0.0, 1.0), WAVE_BASE_RADIUS_PX);
        assert_eq!(wave_radius(0.0, 1.25), WAVE_BASE_RADIUS_PX * 1.25);
        // Full intensity: base + full bonus (the wide ~460 px arc).
        let max = WAVE_BASE_RADIUS_PX + WAVE_DYNAMIC_BONUS_PX;
        assert_eq!(wave_radius(1.0, 1.0), max);
        assert_eq!(wave_radius(2.0, 1.0), max); // clamped above 1
                                                // Quadratic mid-point: intensity 0.5 -> 0.25 * bonus (NOT halfway).
        assert!(
            (wave_radius(0.5, 1.0) - (WAVE_BASE_RADIUS_PX + WAVE_DYNAMIC_BONUS_PX * 0.25)).abs()
                < 1e-3
        );
        // Weak/medium hits stay compact: intensity 0.4 -> +52.8 px only.
        assert!(wave_radius(0.4, 1.0) < 200.0);
    }

    /// Spatial falloff: full inside the inner band, quadratic in the outer
    /// band, zero beyond the radius (user spec: soft arc edges).
    #[test]
    fn spatial_factor_fades_quadratically_at_the_arc_edge() {
        let radius = 100.0;
        let inner = radius * (1.0 - WAVE_SOFT_BAND); // 70
        assert_eq!(spatial_factor(0.0, radius), 1.0);
        assert_eq!(spatial_factor(inner, radius), 1.0);
        // Quadratic mid-band: t = (100-85)/30 = 0.5 -> 0.25.
        assert!((spatial_factor(85.0, radius) - 0.25).abs() < 1e-3);
        assert_eq!(spatial_factor(radius, radius), 0.0);
        assert_eq!(spatial_factor(radius + 1.0, radius), 0.0);
    }

    /// Wave light (user spec round 5 — playful): dark before the fast front
    /// arrives, elastic rise as it passes, the whole arc at peak once fully
    /// deployed, then a SYNCHRONOUS cosine fade of the whole arc (the fade
    /// factor is distance-independent); spatial gate beyond the radius.
    #[test]
    fn wave_light_deploys_rises_and_fades_synchronously() {
        let w = wave(5000, 100.0);
        let speed = WAVE_SPEED_PX_MS; // 8 px/ms
        let t_fade = 100.0 / speed + FLASH_RISE_MS as f32; // front + rise

        // Before the front reaches the segment: dark.
        assert_eq!(wave_light(5000 + 5, &w, 70.0), 0.0);
        // Rising as the front passes.
        let rising = wave_light(5000 + 20, &w, 70.0);
        assert!(rising > 0.0 && rising < 0.8, "rising: {rising}");
        // Whole arc at peak once fully deployed.
        let at_peak = wave_light(5000 + t_fade as u64, &w, 70.0);
        assert!((at_peak - 0.8).abs() < 1e-3, "peak: {at_peak}");
        // Synchronous fade: at the fade midpoint the fade factor is the SAME
        // for every segment (distance-independent) — the arc fades together.
        let t_mid = t_fade as u64 + FLASH_FADE_MS / 2;
        let f_near = wave_light(5000 + t_mid, &w, 20.0) / (0.8 * spatial_factor(20.0, 100.0));
        let f_far = wave_light(5000 + t_mid, &w, 70.0) / (0.8 * spatial_factor(70.0, 100.0));
        assert!(f_near > 0.0 && f_near < 1.0, "fade factor: {f_near}");
        assert!((f_near - f_far).abs() < 1e-3, "sync: {f_near} vs {f_far}");
        // Zero after the fade window.
        assert_eq!(
            wave_light(5000 + t_fade as u64 + FLASH_FADE_MS + 1, &w, 70.0),
            0.0
        );
        // Beyond the radius: always dark (spatial gate).
        assert_eq!(wave_light(5000 + 500, &w, 5000.0), 0.0);
    }

    /// Knock intensity (user spec round 8): the LINEAR scale
    /// `clamp((v-1200)/8300, 0, 1)` — zero below the threshold, saturated at
    /// the max speed, and exactly linear in between (the curve's nonlinearity
    /// lives in the quadratic radius, not here).
    #[test]
    fn knock_intensity_scale_is_linear_and_capped() {
        // Below the min threshold: zero (no false flash from careful approach).
        assert_eq!(knock_intensity(0.0), 0.0);
        assert_eq!(knock_intensity(KNOCK_MIN_SPEED_PX_S), 0.0);
        assert_eq!(knock_intensity(900.0), 0.0);
        // At the max speed (9500) and above: saturated at 1.0.
        assert!((knock_intensity(KNOCK_MAX_SPEED_PX_S) - 1.0).abs() < 1e-3);
        assert!((knock_intensity(20_000.0) - 1.0).abs() < 1e-3);
        // Linear midpoint: v = (1200+9500)/2 = 5350 -> exactly 0.5.
        let mid = knock_intensity((KNOCK_MIN_SPEED_PX_S + KNOCK_MAX_SPEED_PX_S) / 2.0);
        assert!((mid - 0.5).abs() < 1e-3, "mid intensity: {mid}");
        // An ordinary knock (3000 px/s) stays modest: (3000-1200)/8300 ~ 0.217.
        let ordinary = knock_intensity(3000.0);
        assert!((ordinary - 0.217).abs() < 0.01, "ordinary: {ordinary}");
    }

    /// QA MAJOR regression (fix round): the KNOCK wire impulse ENCODES the
    /// knock intensity (impulse = round(intensity * 255)) and the receiver
    /// MUST invert that SAME curve (intensity = impulse / 255) — not the ball
    /// scale (impulse * TOY_IMPULSE_SCALE), which capped the decoded intensity
    /// at 0.347 < the 0.45 spark gate, so peers got zero sparks and a ~2.7x
    /// smaller arc than the sender for the identical hit.
    #[test]
    fn wire_impulse_decodes_as_intensity_not_ball_speed() {
        let round_trip = |v: f32| {
            let intensity = knock_intensity(v);
            let impulse = (intensity * 255.0).round().clamp(1.0, 255.0) as u8;
            let decoded = f32::from(impulse) / 255.0;
            // The decode is the inverse within one impulse step (rounding).
            assert!(
                (decoded - intensity).abs() <= 1.0 / 255.0 + 1e-6,
                "v={v}: decoded {decoded} vs {intensity}"
            );
            decoded
        };
        // A max-intensity flick decodes to ~1.0 and clears the spark gate.
        let full = round_trip(9500.0);
        assert!(
            full >= crate::sparks::SPARK_INTENSITY_THRESHOLD,
            "full: {full}"
        );
        // The rendered radius matches on both ends (same intensity in/out).
        let v = 6000.0;
        let decoded = round_trip(v);
        assert!(
            (wave_radius(decoded, 1.0) - wave_radius(knock_intensity(v), 1.0)).abs() < 1.0,
            "radius parity v={v}"
        );
        // The OLD wrong decode (ball scale) would cap below the spark gate —
        // documenting the bug this test guards against.
        let impulse = (knock_intensity(9500.0) * 255.0).round() as u8;
        let wrong_speed = f32::from(impulse) * 16.0; // old TOY_IMPULSE_SCALE
        assert!(knock_intensity(wrong_speed) < crate::sparks::SPARK_INTENSITY_THRESHOLD);
    }

    /// Mean window speeds (user spec round 7): total per-axis displacement
    /// over the total window duration, with the short-window guard.
    #[test]
    fn window_mean_speeds_are_total_displacement_over_total_dt() {
        let h = std::collections::VecDeque::new();
        assert_eq!(window_mean_speeds(&h), (0.0, 0.0));
        // Single sample: window too short -> guard reports zero.
        let mut h = std::collections::VecDeque::new();
        h.push_back((100, 10, 20));
        assert_eq!(window_mean_speeds(&h), (0.0, 0.0));
        // Window < 15 ms: still guarded (no divide-by-tiny-dt blowup).
        let mut h = std::collections::VecDeque::new();
        h.push_back((100, 0, 0));
        h.push_back((110, 5000, 5000));
        assert_eq!(window_mean_speeds(&h), (0.0, 0.0));
        // 40 ms window, net 60 px x / 20 px y -> 1500 / 500 px/s. The
        // intermediate spike tick must NOT inflate the mean (no per-tick max).
        let mut h = std::collections::VecDeque::new();
        h.push_back((0, 0, 0));
        h.push_back((10, 40, 15)); // one wild tick
        h.push_back((20, 10, 5)); // bounce back (net displacement shrinks)
        h.push_back((40, 60, 20));
        let (mx, my) = window_mean_speeds(&h);
        assert!((mx - 1500.0).abs() < 1.0, "x: {mx}");
        assert!((my - 500.0).abs() < 1.0, "y: {my}");
    }

    /// Wave peak brightness (user spec round 6): weak -> [`WAVE_ALPHA_WEAK`]
    /// (dim, delicate), strong -> 1.0 (dense); pure profile color (no white).
    #[test]
    fn wave_peak_spans_weak_to_dense() {
        assert!((wave_peak(0.0) - WAVE_ALPHA_WEAK).abs() < 1e-3);
        assert!((wave_peak(1.0) - 1.0).abs() < 1e-3);
        // Monotonic in between.
        let half = wave_peak(0.5);
        assert!(half > WAVE_ALPHA_WEAK && half < 1.0, "half: {half}");
        // Clamped outside [0, 1].
        assert!((wave_peak(-1.0) - WAVE_ALPHA_WEAK).abs() < 1e-3);
        assert!((wave_peak(2.0) - 1.0).abs() < 1e-3);
    }

    /// Virtual-screen center for the spark fan (inside direction).
    #[test]
    fn virtual_center_is_the_union_middle() {
        let monitors = [
            MonitorRect {
                left: -100,
                top: 0,
                right: 0,
                bottom: 800,
                primary: false,
                scale: 1.0,
            },
            MonitorRect {
                left: 0,
                top: 0,
                right: 1600,
                bottom: 900,
                primary: true,
                scale: 1.0,
            },
        ];
        let (cx, cy) = virtual_center(&monitors);
        assert!((cx - 750.0).abs() < 1e-3); // (-100 + 1600) / 2
        assert!((cy - 450.0).abs() < 1e-3);
    }

    /// Virtual-screen union rect from the monitor set (ball bounds).
    #[test]
    fn virtual_rect_is_the_monitor_union() {
        let monitors = [
            MonitorRect {
                left: -100,
                top: 0,
                right: 0,
                bottom: 800,
                primary: false,
                scale: 1.0,
            },
            MonitorRect {
                left: 0,
                top: 0,
                right: 1600,
                bottom: 900,
                primary: true,
                scale: 1.0,
            },
        ];
        let rect = virtual_rect(&monitors);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (-100, 0, 1600, 900)
        );
        // Empty topology: a safe zero rect.
        let empty = virtual_rect(&[]);
        assert_eq!(
            (empty.left, empty.top, empty.right, empty.bottom),
            (0, 0, 0, 0)
        );
    }
}

#[cfg(all(test, feature = "dev"))]
mod tests {
    use super::*;

    #[test]
    fn reseed_resets_fake_slots_so_new_sim_samples_are_accepted() {
        let mut peer_slots: HashMap<u16, usize> = HashMap::new();
        let mut motions = vec![PeerMotion::new()];
        let mut prev_positions = vec![Some((0.0, 0.0))];
        let mut click_ms = vec![Some(5u64)];
        let mut prev_buttons = vec![1u8];
        // Warm the buffer with a high seq (as if the client had been running).
        assert!(motions[0].push(Sample {
            recv_ms: 0,
            sender_ts_ms: 0,
            x: 0.0,
            y: 0.0,
            seq: 1000
        }));
        peer_slots.insert(FAKE_SESSION_BASE, 0);

        // Reseed resets the slot: a fresh sim (seq restarting at 1) is accepted
        // instead of being dropped as stale by the warmed buffer; click state
        // resets too (no stale pulse or button edge after a reseed).
        reset_fake_slots(
            &peer_slots,
            &mut motions,
            &mut prev_positions,
            &mut click_ms,
            &mut prev_buttons,
        );
        assert!(motions[0].push(Sample {
            recv_ms: 1,
            sender_ts_ms: 1,
            x: 1.0,
            y: 1.0,
            seq: 1
        }));
        assert_eq!(prev_positions[0], None);
        assert_eq!(click_ms[0], None);
        assert_eq!(prev_buttons[0], 0);
    }

    #[test]
    fn net_debug_touches_gates_primary_hud_negative_monitors_and_crossing_segments() {
        use crate::interp::PlaybackMode;
        use crate::netdebug::{
            DebugDot, DebugErrorVector, DebugSnap, DebugTrailSegment, NetDebugOverlay,
        };

        let left_mon = MonitorRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
            primary: false,
            scale: 1.0,
        };
        let primary_mon = MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
            primary: true,
            scale: 1.0,
        };

        // Absent net_debug -> false on all monitors.
        let empty = Scene::default();
        assert!(!net_debug_touches(&empty, left_mon));
        assert!(!net_debug_touches(&empty, primary_mon));

        // Primary-only HUD touches primary monitor only, not negative secondary.
        let hud_scene = Scene {
            net_debug: Some(NetDebugOverlay {
                hud_origin: Some((0, 0)),
                hud_lines: vec!["NET DEBUG".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(net_debug_touches(&hud_scene, primary_mon));
        assert!(!net_debug_touches(&hud_scene, left_mon));

        // Sync dot on negative secondary monitor touches secondary only.
        let dot_scene = Scene {
            net_debug: Some(NetDebugOverlay {
                sync_dots: vec![DebugDot {
                    x: -500.0,
                    y: 400.0,
                    alpha: 1.0,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(net_debug_touches(&dot_scene, left_mon));
        assert!(!net_debug_touches(&dot_scene, primary_mon));

        // Segment spanning across both monitors with endpoints outside the other
        // still triggers both overlays.
        let span_scene = Scene {
            net_debug: Some(NetDebugOverlay {
                trail_segments: vec![DebugTrailSegment {
                    ax: -1000.0,
                    ay: 500.0,
                    bx: 1000.0,
                    by: 500.0,
                    mode: PlaybackMode::Predict,
                    alpha: 1.0,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(net_debug_touches(&span_scene, left_mon));
        assert!(net_debug_touches(&span_scene, primary_mon));

        // Independent class gating: snap and error_vector each trigger on their own.
        let snap_scene = Scene {
            net_debug: Some(NetDebugOverlay {
                snaps: vec![DebugSnap {
                    ax: -200.0,
                    ay: 100.0,
                    bx: -150.0,
                    by: 100.0,
                    alpha: 1.0,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(net_debug_touches(&snap_scene, left_mon));
        assert!(!net_debug_touches(&snap_scene, primary_mon));

        let err_scene = Scene {
            net_debug: Some(NetDebugOverlay {
                error_vectors: vec![DebugErrorVector {
                    ax: 50.0,
                    ay: 50.0,
                    bx: 200.0,
                    by: 50.0,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!net_debug_touches(&err_scene, left_mon));
        assert!(net_debug_touches(&err_scene, primary_mon));
    }
}
