//! Dev-only netcode diagnostic & A/B benchmark overlay state (`--net-debug`, pure).
//!
//! Compiled out of release builds (`#[cfg(feature = "dev")]`). Tracks:
//! - the **local real hardware cursor trajectory** (white polyline),
//! - each **peer/mirror reconstructed trajectory** colored by [`PlaybackMode`]
//!   (green-cyan = `Interp`, orange = `Predict`, violet = `Freeze`),
//! - **true spatial path deviation** (shortest distance from each rendered peer
//!   point to the recent local cursor polyline — separates genuine overshoot /
//!   curve distortion from pure time lag) with red deviation whiskers,
//! - **snap/teleport jump vectors** (vivid red), raw received sync dots,
//! - **live A/B comparison stats** for `NEW` vs `OLD` (legacy) netcode toggled
//!   on the fly via `F9` (`F10` resets A/B counters): active frames, avg / p95 /
//!   max path error (px), avg lag (px), prediction share (%), and snap count.
//!
//! Zero WinAPI, zero coordinate logging (`PITFALLS-LLM.md`).

use std::collections::{HashMap, VecDeque};

use crate::interp::PlaybackMode;

/// Lifetime of raw received sync dots (ms).
pub const SYNC_DOT_LIFE_MS: u64 = 1_200;
/// Lifetime of local and peer trajectory points (ms).
pub const TRAIL_LIFE_MS: u64 = 1_400;
/// Lifetime of red snap/teleport flash lines and deviation whiskers (ms).
pub const SNAP_LIFE_MS: u64 = 1_400;
/// Recent local trajectory window (ms) searched when computing true spatial
/// path deviation (covers network RTT + playback buffer + overshoot).
pub const PATH_MATCH_WINDOW_MS: u64 = 650;
/// Minimum spatial deviation (px) from the local trajectory to draw a red
/// deviation whisker connecting the peer point to the nearest point on the
/// real cursor path.
pub const DEVIATION_WHISKER_PX: f32 = 8.0;
/// Sliding stats window (ms) for Hz and live peak snap.
pub const STATS_WINDOW_MS: u64 = 1_000;
/// Sliding peak-snap hold window (ms) so sharp teleports stay readable on video.
pub const PEAK_SNAP_WINDOW_MS: u64 = 3_000;
/// Local-motion recency window (ms) that qualifies frames as "active motion"
/// for A/B accuracy statistics (prevents idle stillness from diluting averages).
pub const ACTIVE_MOTION_WINDOW_MS: u64 = 250;
/// HUD text refresh throttle (ms, ~8 Hz) to avoid GDI text-cache churn at 165 Hz.
pub const HUD_REFRESH_MS: u64 = 120;

/// Single-frame jump threshold (px) that counts as a visible snap/teleport.
pub const SNAP_JUMP_PX: f32 = 32.0;
/// Lower jump threshold (px) when leaving `Predict`/`Freeze` back into `Interp`.
pub const SNAP_RECOVERY_PX: f32 = 12.0;
/// Minimum rendered motion (px) to append a new trail vertex.
const TRAIL_MIN_STEP_PX: f32 = 1.5;

/// Bounded per-peer / local buffer capacities.
const MAX_SYNC_DOTS: usize = 128;
const MAX_TRAIL_POINTS: usize = 300;
const MAX_LOCAL_TRAIL: usize = 360;
const MAX_SNAPS: usize = 32;
const MAX_WHISKERS: usize = 64;
const MAX_SEQ_DELTAS: usize = 64;
const MAX_AB_SAMPLES: usize = 1_024;

/// Active netcode mode in `--net-debug` A/B testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetcodeMode {
    #[default]
    New,
    Old,
}

impl NetcodeMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::New => Self::Old,
            Self::Old => Self::New,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::Old => "OLD (legacy)",
        }
    }
}

/// One raw received `POS` coordinate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncDot {
    pub t_ms: u64,
    pub x: f32,
    pub y: f32,
}

/// One local hardware cursor trajectory sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalPoint {
    pub t_ms: u64,
    pub x: f32,
    pub y: f32,
}

/// One rendered peer trajectory sample tagged with its playback mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailPoint {
    pub t_ms: u64,
    pub x: f32,
    pub y: f32,
    pub mode: PlaybackMode,
}

/// One detected snap/teleport vector.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapEvent {
    pub t_ms: u64,
    pub from_x: f32,
    pub from_y: f32,
    pub to_x: f32,
    pub to_y: f32,
    pub dist_px: f32,
}

/// One red spatial-deviation whisker connecting a rendered peer point to the
/// nearest point on the real local cursor path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WhiskerEvent {
    pub t_ms: u64,
    pub peer_x: f32,
    pub peer_y: f32,
    pub path_x: f32,
    pub path_y: f32,
}

/// One frame's visual snapshot for the net-debug overlay renderer.
#[derive(Debug, Clone, Default)]
pub struct NetDebugOverlay {
    pub mode: NetcodeMode,
    pub local_segments: Vec<DebugLocalSegment>,
    pub sync_dots: Vec<DebugDot>,
    pub trail_segments: Vec<DebugTrailSegment>,
    pub whiskers: Vec<DebugSnap>,
    pub snaps: Vec<DebugSnap>,
    pub error_vectors: Vec<DebugErrorVector>,
    pub hud_lines: Vec<String>,
    /// Monitor origin `(left, top)` where the HUD pill renders (primary monitor).
    pub hud_origin: Option<(i32, i32)>,
}

#[derive(Debug, Clone, Copy)]
pub struct DebugLocalSegment {
    pub ax: f32,
    pub ay: f32,
    pub bx: f32,
    pub by: f32,
    pub alpha: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct DebugDot {
    pub x: f32,
    pub y: f32,
    pub alpha: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct DebugTrailSegment {
    pub ax: f32,
    pub ay: f32,
    pub bx: f32,
    pub by: f32,
    pub mode: PlaybackMode,
    pub alpha: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct DebugSnap {
    pub ax: f32,
    pub ay: f32,
    pub bx: f32,
    pub by: f32,
    pub alpha: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct DebugErrorVector {
    pub ax: f32,
    pub ay: f32,
    pub bx: f32,
    pub by: f32,
}

/// Persistent A/B accuracy accumulator for one netcode mode (`NEW` or `OLD`).
#[derive(Debug, Default, Clone)]
pub struct AbStats {
    pub active_frames: u64,
    path_sum_px: f64,
    pub path_max_px: f32,
    path_samples: VecDeque<f32>,
    lag_sum_px: f64,
    pub predict_frames: u64,
    pub snap_count: u32,
    pub snap_max_px: f32,
}

impl AbStats {
    fn record_frame(&mut self, path_err_px: f32, lag_px: f32, predicted: bool) {
        self.active_frames = self.active_frames.saturating_add(1);
        self.path_sum_px += f64::from(path_err_px);
        if path_err_px > self.path_max_px {
            self.path_max_px = path_err_px;
        }
        self.path_samples.push_back(path_err_px);
        while self.path_samples.len() > MAX_AB_SAMPLES {
            self.path_samples.pop_front();
        }
        self.lag_sum_px += f64::from(lag_px);
        if predicted {
            self.predict_frames = self.predict_frames.saturating_add(1);
        }
    }

    fn record_snap(&mut self, dist_px: f32) {
        self.snap_count = self.snap_count.saturating_add(1);
        if dist_px > self.snap_max_px {
            self.snap_max_px = dist_px;
        }
    }

    pub fn avg_path_px(&self) -> f32 {
        if self.active_frames == 0 {
            0.0
        } else {
            (self.path_sum_px / self.active_frames as f64) as f32
        }
    }

    pub fn p95_path_px(&self) -> f32 {
        if self.path_samples.is_empty() {
            return 0.0;
        }
        let mut sorted: Vec<f32> = self.path_samples.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let idx = ((sorted.len() - 1) * 95) / 100;
        sorted[idx]
    }

    pub fn avg_lag_px(&self) -> f32 {
        if self.active_frames == 0 {
            0.0
        } else {
            (self.lag_sum_px / self.active_frames as f64) as f32
        }
    }

    pub fn predict_pct(&self) -> f32 {
        if self.active_frames == 0 {
            0.0
        } else {
            (self.predict_frames as f32 * 100.0) / self.active_frames as f32
        }
    }

    fn format_line(&self, tag: &str, active: bool) -> String {
        let marker = if active { ">" } else { " " };
        if self.active_frames == 0 {
            return format!("{marker} {tag}: (move mouse to collect samples)");
        }
        format!(
            "{marker} {tag} ({:>4}f): path avg {:>4.1}px | p95 {:>4.1}px | max {:>4.0}px | lag {:>3.0}px | pred {:>2.0}% | snaps {:>2}",
            self.active_frames,
            self.avg_path_px(),
            self.p95_path_px(),
            self.path_max_px,
            self.avg_lag_px(),
            self.predict_pct(),
            self.snap_count,
        )
    }
}

/// Closest point on segment `a -> b` to `(px, py)` and squared distance. Pure.
fn closest_point_on_segment(a: (f32, f32), b: (f32, f32), px: f32, py: f32) -> ((f32, f32), f32) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len_sq = dx * dx + dy * dy;
    let t = if len_sq > 1e-6 {
        (((px - a.0) * dx + (py - a.1) * dy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let qx = a.0 + dx * t;
    let qy = a.1 + dy * t;
    let ex = px - qx;
    let ey = py - qy;
    ((qx, qy), ex * ex + ey * ey)
}

/// Nearest point on the recent local cursor polyline (within
/// [`PATH_MATCH_WINDOW_MS`], plus the bridging segment from the last vertex
/// just before the window so post-pause flicks keep their start anchor) to
/// `(px, py)`. Returns `(nearest_xy, dist_px)`. Pure + unit-tested.
pub fn nearest_on_local_path(
    local_trail: &VecDeque<LocalPoint>,
    now_ms: u64,
    fallback: (f32, f32),
    px: f32,
    py: f32,
) -> ((f32, f32), f32) {
    let mut best_pt = fallback;
    let mut best_sq = (px - fallback.0).powi(2) + (py - fallback.1).powi(2);
    let mut prev_pt: Option<LocalPoint> = None;

    for &pt in local_trail {
        let in_window = now_ms.saturating_sub(pt.t_ms) <= PATH_MATCH_WINDOW_MS;
        if in_window {
            if let Some(prev) = prev_pt {
                // Includes the bridging segment from the last pre-window vertex
                // into the first in-window vertex (prevents false error on
                // post-pause flicks).
                let (q, d_sq) = closest_point_on_segment((prev.x, prev.y), (pt.x, pt.y), px, py);
                if d_sq < best_sq {
                    best_sq = d_sq;
                    best_pt = q;
                }
            } else {
                let d_sq = (px - pt.x).powi(2) + (py - pt.y).powi(2);
                if d_sq < best_sq {
                    best_sq = d_sq;
                    best_pt = (pt.x, pt.y);
                }
            }
        }
        prev_pt = Some(pt);
    }
    (best_pt, best_sq.sqrt())
}

/// Per-peer diagnostic history and rolling telemetry.
#[derive(Debug, Default)]
struct PeerDebug {
    sync_dots: VecDeque<SyncDot>,
    trail: VecDeque<TrailPoint>,
    whiskers: VecDeque<WhiskerEvent>,
    snaps: VecDeque<SnapEvent>,
    /// Timestamps of received `POS` packets within [`STATS_WINDOW_MS`].
    rx_times: VecDeque<u64>,
    /// Recent `(expected_packets, lost_packets)` increments from wire `seq`.
    seq_deltas: VecDeque<(u32, u32)>,
    last_seq: Option<u16>,
    /// Recent `(t_ms, snap_px)` records within [`PEAK_SNAP_WINDOW_MS`].
    peak_snaps: VecDeque<(u64, f32)>,
    last_rendered: Option<(f32, f32, PlaybackMode)>,
    /// Latest live stats snapshot for HUD formatting.
    last_delay_ms: f64,
    last_jitter_ms: f64,
    last_lag_px: f32,
    last_path_err_px: f32,
    last_mode: Option<PlaybackMode>,
    last_pos: Option<(f32, f32)>,
    last_nick: Option<String>,
}

/// Forward wrap-aware distance `(seq - prev)` for `u16` wire sequence numbers.
/// Returns `None` for duplicates (`0`) or backwards/out-of-order packets
/// (distance >= 32768).
fn forward_seq_delta(prev: u16, curr: u16) -> Option<u16> {
    let diff = curr.wrapping_sub(prev);
    if diff == 0 || diff >= 0x8000 {
        None
    } else {
        Some(diff)
    }
}

impl PeerDebug {
    fn on_pos(&mut self, now_ms: u64, x: f32, y: f32, seq: u16) -> bool {
        if let Some(prev) = self.last_seq {
            let Some(delta) = forward_seq_delta(prev, seq) else {
                return false;
            };
            let expected = u32::from(delta);
            let lost = expected.saturating_sub(1);
            self.seq_deltas.push_back((expected, lost));
            while self.seq_deltas.len() > MAX_SEQ_DELTAS {
                self.seq_deltas.pop_front();
            }
            self.last_seq = Some(seq);
        } else {
            self.last_seq = Some(seq);
            self.seq_deltas.push_back((1, 0));
        }
        self.sync_dots.push_back(SyncDot { t_ms: now_ms, x, y });
        while self.sync_dots.len() > MAX_SYNC_DOTS {
            self.sync_dots.pop_front();
        }
        self.rx_times.push_back(now_ms);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn on_render(
        &mut self,
        now_ms: u64,
        x: f32,
        y: f32,
        mode: PlaybackMode,
        delay_ms: f64,
        jitter_ms: f64,
        local_cursor: (f32, f32),
        nearest_path_pt: (f32, f32),
        path_err_px: f32,
        local_recently_moved: bool,
        nick: Option<String>,
        ab: &mut AbStats,
    ) {
        let predicted = matches!(mode, PlaybackMode::Predict | PlaybackMode::Freeze);
        let lag_px = ((local_cursor.0 - x).powi(2) + (local_cursor.1 - y).powi(2)).sqrt();
        let mut peer_moved = false;

        if let Some((px, py, prev_mode)) = self.last_rendered {
            let dx = x - px;
            let dy = y - py;
            let dist = (dx * dx + dy * dy).sqrt();
            peer_moved = dist >= 0.5;
            let leaving_predict = matches!(prev_mode, PlaybackMode::Predict | PlaybackMode::Freeze)
                && mode == PlaybackMode::Interp;
            let is_snap = dist >= SNAP_JUMP_PX || (leaving_predict && dist >= SNAP_RECOVERY_PX);
            if is_snap {
                self.snaps.push_back(SnapEvent {
                    t_ms: now_ms,
                    from_x: px,
                    from_y: py,
                    to_x: x,
                    to_y: y,
                    dist_px: dist,
                });
                while self.snaps.len() > MAX_SNAPS {
                    self.snaps.pop_front();
                }
                self.peak_snaps.push_back((now_ms, dist));
                ab.record_snap(dist);
            }
            if dist >= TRAIL_MIN_STEP_PX || mode != prev_mode {
                self.trail.push_back(TrailPoint {
                    t_ms: now_ms,
                    x,
                    y,
                    mode,
                });
                while self.trail.len() > MAX_TRAIL_POINTS {
                    self.trail.pop_front();
                }
                if path_err_px >= DEVIATION_WHISKER_PX {
                    self.whiskers.push_back(WhiskerEvent {
                        t_ms: now_ms,
                        peer_x: x,
                        peer_y: y,
                        path_x: nearest_path_pt.0,
                        path_y: nearest_path_pt.1,
                    });
                    while self.whiskers.len() > MAX_WHISKERS {
                        self.whiskers.pop_front();
                    }
                }
            }
        } else {
            self.trail.push_back(TrailPoint {
                t_ms: now_ms,
                x,
                y,
                mode,
            });
        }

        if local_recently_moved || peer_moved {
            ab.record_frame(path_err_px, lag_px, predicted);
        }

        self.last_rendered = Some((x, y, mode));
        self.last_delay_ms = delay_ms;
        self.last_jitter_ms = jitter_ms;
        self.last_lag_px = lag_px;
        self.last_path_err_px = path_err_px;
        self.last_mode = Some(mode);
        self.last_pos = Some((x, y));
        self.last_nick = nick;
    }

    fn prune(&mut self, now_ms: u64) {
        while self
            .sync_dots
            .front()
            .is_some_and(|d| now_ms.saturating_sub(d.t_ms) >= SYNC_DOT_LIFE_MS)
        {
            self.sync_dots.pop_front();
        }
        while self
            .trail
            .front()
            .is_some_and(|p| now_ms.saturating_sub(p.t_ms) >= TRAIL_LIFE_MS)
        {
            self.trail.pop_front();
        }
        while self
            .whiskers
            .front()
            .is_some_and(|w| now_ms.saturating_sub(w.t_ms) >= SNAP_LIFE_MS)
        {
            self.whiskers.pop_front();
        }
        while self
            .snaps
            .front()
            .is_some_and(|s| now_ms.saturating_sub(s.t_ms) >= SNAP_LIFE_MS)
        {
            self.snaps.pop_front();
        }
        while self
            .rx_times
            .front()
            .is_some_and(|&t| now_ms.saturating_sub(t) > STATS_WINDOW_MS)
        {
            self.rx_times.pop_front();
        }
        while self
            .peak_snaps
            .front()
            .is_some_and(|&(t, _)| now_ms.saturating_sub(t) > PEAK_SNAP_WINDOW_MS)
        {
            self.peak_snaps.pop_front();
        }
    }

    fn rx_hz(&self) -> usize {
        self.rx_times.len()
    }

    fn loss_pct(&self) -> f32 {
        let mut expected = 0u32;
        let mut lost = 0u32;
        for &(e, l) in &self.seq_deltas {
            expected = expected.saturating_add(e);
            lost = lost.saturating_add(l);
        }
        if expected == 0 {
            0.0
        } else {
            (lost as f32 * 100.0) / expected as f32
        }
    }

    fn peak_snap_px(&self) -> f32 {
        self.peak_snaps
            .iter()
            .map(|&(_, d)| d)
            .fold(0.0f32, f32::max)
    }

    fn has_live_visuals(&self) -> bool {
        !self.sync_dots.is_empty()
            || self.trail.len() >= 2
            || !self.whiskers.is_empty()
            || !self.snaps.is_empty()
    }
}

fn mode_label(mode: Option<PlaybackMode>) -> &'static str {
    match mode {
        Some(PlaybackMode::Warmup) => "WARMUP",
        Some(PlaybackMode::Interp) => "INTERP",
        Some(PlaybackMode::Predict) => "PREDICT",
        Some(PlaybackMode::Freeze) => "FREEZE",
        None => "-",
    }
}

/// Top-level dev-only `--net-debug` state owned by `App`.
#[derive(Debug, Default)]
pub struct NetDebugState {
    mode: NetcodeMode,
    peers: HashMap<u16, PeerDebug>,
    local_trail: VecDeque<LocalPoint>,
    /// Last known local hardware cursor position (persists across idle trail
    /// expiry so a post-idle flick anchors from the true resting spot).
    last_local_pos: Option<(f32, f32)>,
    last_local_move_ms: u64,
    ab_new: AbStats,
    ab_old: AbStats,
    prev_f9: bool,
    prev_f10: bool,
    last_hud_ms: u64,
    hud_dirty: bool,
    cached_hud_lines: Vec<String>,
}

impl NetDebugState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mode(&self) -> NetcodeMode {
        self.mode
    }

    /// Handle `F9` (toggle NEW/OLD netcode) and `F10` (reset A/B counters)
    /// rising edges. Returns `true` when the active netcode mode flipped so
    /// the caller can reset sender/receiver buffers cleanly.
    pub fn poll_hotkeys(&mut self, f9_down: bool, f10_down: bool) -> bool {
        let f9_edge = f9_down && !self.prev_f9;
        let f10_edge = f10_down && !self.prev_f10;
        self.prev_f9 = f9_down;
        self.prev_f10 = f10_down;

        if f10_edge {
            self.reset_ab_stats();
        }
        if f9_edge {
            self.toggle_mode();
            return true;
        }
        false
    }

    /// Flip between `NEW` and `OLD` netcode, clearing transient trails while
    /// preserving both `ab_new` and `ab_old` summary accumulators.
    pub fn toggle_mode(&mut self) {
        self.mode = self.mode.toggle();
        self.clear_trails();
    }

    /// Reset A/B benchmark accumulators (`F10`).
    pub fn reset_ab_stats(&mut self) {
        self.ab_new = AbStats::default();
        self.ab_old = AbStats::default();
        self.hud_dirty = true;
    }

    /// Clear transient trails and peer diagnostic state (preserving A/B totals).
    pub fn clear_trails(&mut self) {
        self.peers.clear();
        self.local_trail.clear();
        self.last_local_pos = None;
        self.last_hud_ms = 0;
        self.hud_dirty = true;
    }

    /// Clear all per-peer diagnostic state (JOINED rejoin, resume, topology rebuild).
    pub fn clear(&mut self) {
        self.peers.clear();
        self.local_trail.clear();
        self.last_local_pos = None;
        self.last_hud_ms = 0;
        self.hud_dirty = true;
        self.cached_hud_lines.clear();
    }

    /// Remove one peer's state on `PeerLeave` or stale removal (session ids reuse).
    pub fn remove_peer(&mut self, session: u16) {
        self.peers.remove(&session);
        self.hud_dirty = true;
    }

    /// Record the local hardware cursor position for the white reference trail
    /// and true spatial path-accuracy calculation.
    pub fn record_local_cursor(&mut self, now_ms: u64, x: f32, y: f32) {
        let moved = self
            .last_local_pos
            .is_none_or(|(px, py)| (px - x).hypot(py - y) >= TRAIL_MIN_STEP_PX);
        if moved {
            // If the trail expired during idle, seed the resting anchor first
            // so the initial post-idle flick segment is preserved intact.
            if self.local_trail.is_empty() {
                if let Some((px, py)) = self.last_local_pos {
                    self.local_trail.push_back(LocalPoint {
                        t_ms: now_ms,
                        x: px,
                        y: py,
                    });
                }
            }
            self.last_local_move_ms = now_ms;
            self.last_local_pos = Some((x, y));
            self.local_trail
                .push_back(LocalPoint { t_ms: now_ms, x, y });
            while self.local_trail.len() > MAX_LOCAL_TRAIL {
                self.local_trail.pop_front();
            }
        }
    }

    /// Record an accepted incoming `POS` packet at mapped virtual-screen coordinates.
    /// Returns `false` if rejected as duplicate or out-of-order in wrap-aware `u16` `seq`.
    pub fn record_pos(&mut self, session: u16, now_ms: u64, x: f32, y: f32, seq: u16) -> bool {
        self.peers
            .entry(session)
            .or_default()
            .on_pos(now_ms, x, y, seq)
    }

    /// Record one rendered peer frame with its playback mode and live metrics.
    #[allow(clippy::too_many_arguments)]
    pub fn record_render(
        &mut self,
        session: u16,
        now_ms: u64,
        x: f32,
        y: f32,
        mode: PlaybackMode,
        delay_ms: f64,
        jitter_ms: f64,
        local_cursor: (f32, f32),
        nick: Option<String>,
    ) {
        let (nearest_pt, path_err_px) =
            nearest_on_local_path(&self.local_trail, now_ms, local_cursor, x, y);
        let local_recent =
            now_ms.saturating_sub(self.last_local_move_ms) <= ACTIVE_MOTION_WINDOW_MS;
        let ab = match self.mode {
            NetcodeMode::New => &mut self.ab_new,
            NetcodeMode::Old => &mut self.ab_old,
        };
        self.peers.entry(session).or_default().on_render(
            now_ms,
            x,
            y,
            mode,
            delay_ms,
            jitter_ms,
            local_cursor,
            nearest_pt,
            path_err_px,
            local_recent,
            nick,
            ab,
        );
    }

    /// True while any fading local trail, sync dot, peer trail, whisker, or snap
    /// flash is live (keeps demand-driven rendering ticking until faded cleanly).
    pub fn has_animating_trails(&self) -> bool {
        self.local_trail.len() >= 2 || self.peers.values().any(PeerDebug::has_live_visuals)
    }

    /// Prune expired visual entries and build the current frame's debug overlay.
    /// Returns `(overlay, needs_render)`: `needs_render` is `true` when HUD text
    /// changed, when decaying visuals remain live, OR when live visuals just
    /// transitioned to empty during this prune (forces one final clear frame so
    /// expiring trails/whiskers/snaps never leave permanent ghosts).
    pub fn build_overlay(
        &mut self,
        now_ms: u64,
        local_cursor: (f32, f32),
        hud_origin: Option<(i32, i32)>,
    ) -> (NetDebugOverlay, bool) {
        // Sample pre-prune live state BEFORE expiring entries (ghost-clear contract).
        let had_visuals = self.has_animating_trails();
        while self
            .local_trail
            .front()
            .is_some_and(|p| now_ms.saturating_sub(p.t_ms) >= TRAIL_LIFE_MS)
        {
            self.local_trail.pop_front();
        }
        for peer in self.peers.values_mut() {
            peer.prune(now_ms);
        }

        let mut overlay = NetDebugOverlay {
            mode: self.mode,
            hud_origin,
            ..Default::default()
        };

        for (a, b) in self.local_trail.iter().zip(self.local_trail.iter().skip(1)) {
            let age = now_ms.saturating_sub(b.t_ms) as f32 / TRAIL_LIFE_MS as f32;
            let alpha = (1.0 - age).clamp(0.0, 1.0);
            if alpha > 0.01 {
                overlay.local_segments.push(DebugLocalSegment {
                    ax: a.x,
                    ay: a.y,
                    bx: b.x,
                    by: b.y,
                    alpha,
                });
            }
        }

        let mut sessions: Vec<u16> = self.peers.keys().copied().collect();
        sessions.sort_unstable();

        for &session in &sessions {
            let peer = &self.peers[&session];
            for dot in &peer.sync_dots {
                let age = now_ms.saturating_sub(dot.t_ms) as f32 / SYNC_DOT_LIFE_MS as f32;
                let alpha = (1.0 - age).clamp(0.0, 1.0);
                if alpha > 0.01 {
                    overlay.sync_dots.push(DebugDot {
                        x: dot.x,
                        y: dot.y,
                        alpha,
                    });
                }
            }
            for (a, b) in peer.trail.iter().zip(peer.trail.iter().skip(1)) {
                let age = now_ms.saturating_sub(b.t_ms) as f32 / TRAIL_LIFE_MS as f32;
                let alpha = (1.0 - age).clamp(0.0, 1.0);
                if alpha > 0.01 {
                    overlay.trail_segments.push(DebugTrailSegment {
                        ax: a.x,
                        ay: a.y,
                        bx: b.x,
                        by: b.y,
                        mode: b.mode,
                        alpha,
                    });
                }
            }
            for w in &peer.whiskers {
                let age = now_ms.saturating_sub(w.t_ms) as f32 / SNAP_LIFE_MS as f32;
                let alpha = (1.0 - age).clamp(0.0, 1.0);
                if alpha > 0.01 {
                    overlay.whiskers.push(DebugSnap {
                        ax: w.peer_x,
                        ay: w.peer_y,
                        bx: w.path_x,
                        by: w.path_y,
                        alpha,
                    });
                }
            }
            for snap in &peer.snaps {
                let age = now_ms.saturating_sub(snap.t_ms) as f32 / SNAP_LIFE_MS as f32;
                let alpha = (1.0 - age).clamp(0.0, 1.0);
                if alpha > 0.01 {
                    overlay.snaps.push(DebugSnap {
                        ax: snap.from_x,
                        ay: snap.from_y,
                        bx: snap.to_x,
                        by: snap.to_y,
                        alpha,
                    });
                }
            }
            if let Some((px, py)) = peer.last_pos {
                overlay.error_vectors.push(DebugErrorVector {
                    ax: local_cursor.0,
                    ay: local_cursor.1,
                    bx: px,
                    by: py,
                });
            }
        }

        let mut hud_changed = false;
        if self.hud_dirty
            || self.cached_hud_lines.is_empty()
            || now_ms.saturating_sub(self.last_hud_ms) >= HUD_REFRESH_MS
        {
            self.last_hud_ms = now_ms;
            self.hud_dirty = false;
            let mut lines = Vec::with_capacity(sessions.len() + 4);
            lines.push(format!(
                "NET DEBUG [MODE: {}] | F9: switch NEW/OLD | F10: reset A/B",
                self.mode.label()
            ));
            lines.push(
                "White:RealPath  Green:Mirror(Interp)  Orange:Predict  Red:Deviation/Snap"
                    .to_string(),
            );
            if sessions.is_empty() {
                lines.push("waiting for peers...".to_string());
            } else {
                for &session in &sessions {
                    let peer = &self.peers[&session];
                    let name = peer
                        .last_nick
                        .as_deref()
                        .map(String::from)
                        .unwrap_or_else(|| format!("peer#{session}"));
                    lines.push(format!(
                        "{name}: {:>2}Hz | buf {:>3.0}ms | jit {:>3.0}ms | loss {:>4.1}% | lag {:>3.0}px | path {:>4.1}px | snap {:>3.0}px | {}",
                        peer.rx_hz(),
                        peer.last_delay_ms,
                        peer.last_jitter_ms,
                        peer.loss_pct(),
                        peer.last_lag_px,
                        peer.last_path_err_px,
                        peer.peak_snap_px(),
                        mode_label(peer.last_mode),
                    ));
                }
            }
            lines.push(
                self.ab_new
                    .format_line("NEW", self.mode == NetcodeMode::New),
            );
            lines.push(
                self.ab_old
                    .format_line("OLD", self.mode == NetcodeMode::Old),
            );

            if lines != self.cached_hud_lines {
                self.cached_hud_lines = lines;
                hud_changed = true;
            }
        }
        overlay.hud_lines = self.cached_hud_lines.clone();
        let needs_render = hud_changed || had_visuals || self.has_animating_trails();
        (overlay, needs_render)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_seq_delta_is_u16_wrap_aware() {
        assert_eq!(forward_seq_delta(10, 11), Some(1));
        assert_eq!(forward_seq_delta(10, 13), Some(3));
        assert_eq!(forward_seq_delta(u16::MAX, 0), Some(1));
        assert_eq!(forward_seq_delta(u16::MAX - 1, 1), Some(3));
        assert_eq!(forward_seq_delta(10, 10), None);
        assert_eq!(forward_seq_delta(10, 9), None);
        assert_eq!(forward_seq_delta(0, u16::MAX), None);
    }

    #[test]
    fn nearest_on_local_path_separates_time_lag_from_true_overshoot() {
        let mut local = VecDeque::new();
        local.push_back(LocalPoint {
            t_ms: 100,
            x: 0.0,
            y: 100.0,
        });
        local.push_back(LocalPoint {
            t_ms: 150,
            x: 200.0,
            y: 100.0,
        });
        // Peer is 100 px behind in time along the exact horizontal path -> 0 px path error!
        let (pt, dist) = nearest_on_local_path(&local, 160, (200.0, 100.0), 100.0, 100.0);
        assert!((pt.0 - 100.0).abs() < 0.01 && (pt.1 - 100.0).abs() < 0.01);
        assert!(dist < 0.01, "dist={dist}");

        // Peer overshot past the stop point x=200 to x=280 -> 80 px true path error!
        let (pt_over, dist_over) = nearest_on_local_path(&local, 160, (200.0, 100.0), 280.0, 100.0);
        assert!((pt_over.0 - 200.0).abs() < 0.01);
        assert!((dist_over - 80.0).abs() < 0.01, "dist_over={dist_over}");
    }

    #[test]
    fn post_pause_and_post_idle_flicks_keep_zero_spatial_path_error() {
        // Case 1: pause > PATH_MATCH_WINDOW_MS (700 ms) then straight flick.
        let mut state = NetDebugState::new();
        state.record_local_cursor(100, 0.0, 100.0);
        state.record_local_cursor(800, 200.0, 100.0);
        let (_, dist_700) =
            nearest_on_local_path(&state.local_trail, 840, (200.0, 100.0), 100.0, 100.0);
        assert!(
            dist_700 < 0.01,
            "bridging segment must keep 0 px error after 700 ms pause, got {dist_700}"
        );

        // Case 2: idle > TRAIL_LIFE_MS (1500 ms) prunes local_trail empty, then flick.
        let _ = state.build_overlay(2_500, (200.0, 100.0), Some((0, 0)));
        assert!(state.local_trail.is_empty());
        state.record_local_cursor(2_600, 320.0, 100.0);
        // Resting anchor (200, 100) was restored before (320, 100), so a lagged
        // peer at (230, 100) has 0 px spatial path error.
        let (_, dist_idle) =
            nearest_on_local_path(&state.local_trail, 2_640, (320.0, 100.0), 230.0, 100.0);
        assert!(
            dist_idle < 0.01,
            "post-idle resting anchor must keep 0 px error, got {dist_idle}"
        );
    }

    #[test]
    fn expiring_trails_force_one_final_clear_frame() {
        let mut state = NetDebugState::new();
        state.record_local_cursor(0, 0.0, 0.0);
        state.record_local_cursor(1_350, 100.0, 0.0);
        let (alive, needs_alive) = state.build_overlay(1_399, (100.0, 0.0), Some((0, 0)));
        assert_eq!(alive.local_segments.len(), 1);
        assert!(needs_alive);

        // At t=1400, point A expires in one tick -> local_segments becomes empty,
        // but needs_render MUST still be true for one final clear frame (no ghost!).
        let (cleared, needs_clear) = state.build_overlay(1_400, (100.0, 0.0), Some((0, 0)));
        assert!(cleared.local_segments.is_empty());
        assert!(!state.has_animating_trails());
        assert!(needs_clear, "must force one final clear frame on expiry");

        // Subsequent quiet tick (inside HUD_REFRESH_MS) does not force a frame.
        let (_, needs_idle) = state.build_overlay(1_420, (100.0, 0.0), Some((0, 0)));
        assert!(!needs_idle);
    }

    #[test]
    fn loss_pct_tracks_seq_gaps_across_u16_wrap() {
        let mut state = NetDebugState::new();
        assert!(state.record_pos(1, 100, 0.0, 0.0, u16::MAX));
        assert!(state.record_pos(1, 133, 10.0, 0.0, 0));
        assert!(state.record_pos(1, 200, 20.0, 0.0, 2));
        let loss = state.peers[&1].loss_pct();
        assert!((loss - 25.0).abs() < 0.01, "loss={loss}");
        assert_eq!(state.peers[&1].sync_dots.len(), 3);
        assert_eq!(state.peers[&1].rx_hz(), 3);

        // Out-of-order late seq 1 and duplicate seq 2 must be rejected cleanly.
        assert!(!state.record_pos(1, 210, 15.0, 0.0, 1));
        assert!(!state.record_pos(1, 215, 20.0, 0.0, 2));
        assert!((state.peers[&1].loss_pct() - 25.0).abs() < 0.01);
        assert_eq!(state.peers[&1].sync_dots.len(), 3);
        assert_eq!(state.peers[&1].rx_hz(), 3);
    }

    #[test]
    fn hotkeys_toggle_ab_mode_preserving_both_stats_and_f10_resets() {
        let mut state = NetDebugState::new();
        assert_eq!(state.mode(), NetcodeMode::New);
        state.record_local_cursor(100, 100.0, 100.0);
        state.record_render(
            1,
            100,
            102.0,
            100.0,
            PlaybackMode::Interp,
            38.0,
            1.0,
            (100.0, 100.0),
            Some("mirror".into()),
        );
        assert_eq!(state.ab_new.active_frames, 1);
        assert_eq!(state.ab_old.active_frames, 0);

        // Rising edge of F9 switches NEW -> OLD, clears trails, keeps ab_new!
        assert!(state.poll_hotkeys(true, false));
        assert_eq!(state.mode(), NetcodeMode::Old);
        assert!(state.peers.is_empty());
        assert_eq!(state.ab_new.active_frames, 1);
        // Holding F9 does not re-trigger.
        assert!(!state.poll_hotkeys(true, false));
        assert!(!state.poll_hotkeys(false, false));

        state.record_local_cursor(200, 100.0, 100.0);
        state.record_render(
            1,
            200,
            160.0,
            100.0,
            PlaybackMode::Predict,
            60.0,
            5.0,
            (100.0, 100.0),
            Some("mirror".into()),
        );
        assert_eq!(state.ab_old.active_frames, 1);
        assert!((state.ab_old.avg_path_px() - 60.0).abs() < 0.1);
        assert!((state.ab_new.avg_path_px() - 2.0).abs() < 0.1);

        // Rising edge of F10 resets both A/B accumulators without toggling mode.
        assert!(!state.poll_hotkeys(false, true));
        assert_eq!(state.mode(), NetcodeMode::Old);
        assert_eq!(state.ab_new.active_frames, 0);
        assert_eq!(state.ab_old.active_frames, 0);
    }

    #[test]
    fn snap_detector_and_deviation_whiskers_fire_and_prune() {
        let mut state = NetDebugState::new();
        state.record_local_cursor(100, 100.0, 100.0);
        state.record_render(
            1,
            100,
            100.0,
            100.0,
            PlaybackMode::Interp,
            38.0,
            1.0,
            (100.0, 100.0),
            Some("mirror".into()),
        );
        // Smoothly overshoot 25 px + 25 px in Predict (below SNAP_JUMP_PX per
        // frame, emits deviation whiskers >= 8 px).
        state.record_render(
            1,
            116,
            125.0,
            100.0,
            PlaybackMode::Predict,
            38.0,
            1.0,
            (100.0, 100.0),
            Some("mirror".into()),
        );
        state.record_render(
            1,
            132,
            150.0,
            100.0,
            PlaybackMode::Predict,
            38.0,
            1.0,
            (100.0, 100.0),
            Some("mirror".into()),
        );
        assert_eq!(state.peers[&1].whiskers.len(), 2);
        assert!(state.peers[&1].snaps.is_empty());
        // Snap back 50 px to Interp -> emits 1 red snap event.
        state.record_render(
            1,
            146,
            100.0,
            100.0,
            PlaybackMode::Interp,
            38.0,
            1.0,
            (100.0, 100.0),
            Some("mirror".into()),
        );
        assert_eq!(state.peers[&1].snaps.len(), 1);
        assert_eq!(state.ab_new.snap_count, 1);

        let (expired, _) = state.build_overlay(5_000, (100.0, 100.0), Some((0, 0)));
        assert!(expired.whiskers.is_empty());
        assert!(expired.snaps.is_empty());
        assert!(expired.local_segments.is_empty());
        assert!(!state.has_animating_trails());
    }

    #[test]
    fn remove_peer_invalidates_hud_even_during_early_uptime() {
        let mut state = NetDebugState::new();
        state.record_pos(1, 50, 10.0, 20.0, 1);
        state.record_render(
            1,
            50,
            10.0,
            20.0,
            PlaybackMode::Interp,
            38.0,
            0.0,
            (10.0, 20.0),
            Some("mirror".into()),
        );
        let (before, changed_before) = state.build_overlay(50, (10.0, 20.0), Some((0, 0)));
        assert!(changed_before);
        assert!(before.hud_lines.iter().any(|l| l.contains("mirror:")));

        state.remove_peer(1);
        let (after, changed_after) = state.build_overlay(60, (10.0, 20.0), Some((0, 0)));
        assert!(changed_after);
        assert!(!after.hud_lines.iter().any(|l| l.contains("mirror:")));
    }

    #[test]
    fn peer_debug_buffers_respect_capacity_bounds() {
        let mut state = NetDebugState::new();
        for i in 0..450u16 {
            let t = u64::from(i) * 2;
            state.record_local_cursor(t, f32::from(i) * 2.0, 0.0);
            state.record_pos(1, t, f32::from(i) * 40.0, 0.0, i + 1);
            state.record_render(
                1,
                t,
                f32::from(i) * 40.0,
                0.0,
                if i % 2 == 0 {
                    PlaybackMode::Predict
                } else {
                    PlaybackMode::Interp
                },
                38.0,
                1.0,
                (f32::from(i) * 2.0, 0.0),
                None,
            );
        }
        let peer = &state.peers[&1];
        assert!(state.local_trail.len() <= MAX_LOCAL_TRAIL);
        assert!(peer.sync_dots.len() <= MAX_SYNC_DOTS);
        assert!(peer.trail.len() <= MAX_TRAIL_POINTS);
        assert!(peer.whiskers.len() <= MAX_WHISKERS);
        assert!(peer.snaps.len() <= MAX_SNAPS);
        assert!(peer.seq_deltas.len() <= MAX_SEQ_DELTAS);
        assert!(state.ab_new.path_samples.len() <= MAX_AB_SAMPLES);
    }
}
