//! Virtual 4:3 neighbor sandbox (dev only): pure topology, deterministic
//! wall-bumping bot, and transition classification for the hybrid debug view.
//!
//! The sandbox simulates a second user whose single monitor is a 4:3 screen
//! (1280x960 virtual px) placed strictly centered on the primary monitor, so
//! the seam-vs-wall classifier and the "cursor left the peer's view" projection
//! can be exercised on one physical desktop. Everything here is pure geometry
//! plus a deterministic sim (no WinAPI), unit-tested; the app layer (`app.rs`)
//! wires it into the tick and the debug render.
//!
//! Telemetry note: the sandbox logs DISCRETE transition events (wall/seam
//! crossings, bot wall hits, view enter/exit, throttled out-distance samples
//! of the smoothed projection marker) — never a continuous cursor stream
//! (PITFALLS "Cursor coordinate streams ... never log them").

use crate::fakepeers::Rng;
use crate::membrane::{self, Rect, Segment};
pub use crate::offscreen::{
    appearance_scale, arrow_shape, centered_segment, corner_ripple, edge_endpoints,
    indicator_depth, indicator_position, out_distance, project_to_view, smooth_anchor, Droplet,
    DropletKind, ViewEdge, INDICATOR_SPAWN_MS, RIPPLE_HALF_PX, RIPPLE_LIFE_MS,
};

/// Virtual 4:3 neighbor screen size (virtual-screen physical px, user spec).
pub const BOT_VIEW_WIDTH_PX: i32 = 1280;
pub const BOT_VIEW_HEIGHT_PX: i32 = 960;

/// Largest 4:3 rect centered inside `host`, or `None` for a degenerate host.
/// The size shrinks uniformly when the host cannot fit 1280x960 (aspect kept);
/// the center always equals the host center (user spec: strictly centered on
/// the primary monitor). Pure.
pub fn bot_view_rect(host: Rect) -> Option<Rect> {
    let host_w = host.right - host.left;
    let host_h = host.bottom - host.top;
    if host_w <= 0 || host_h <= 0 {
        return None;
    }
    // Uniform fit: scale so the 4:3 rect fits the host in both axes.
    let scale = (host_w as f32 / BOT_VIEW_WIDTH_PX as f32)
        .min(host_h as f32 / BOT_VIEW_HEIGHT_PX as f32)
        .min(1.0);
    let width = (BOT_VIEW_WIDTH_PX as f32 * scale).floor() as i32;
    let height = (BOT_VIEW_HEIGHT_PX as f32 * scale).floor() as i32;
    if width <= 0 || height <= 0 {
        return None;
    }
    let cx = (host.left + host.right) / 2;
    let cy = (host.top + host.bottom) / 2;
    Some(Rect {
        left: cx - width / 2,
        top: cy - height / 2,
        right: cx - width / 2 + width,
        bottom: cy - height / 2 + height,
    })
}

/// Wall vs seam: the two local topology classes the classifier must tell
/// apart (the seam/boundary increment's core question, stage-5 HANDOVER).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// Real contact (<= [`WALL_CONTACT_PX`]) with an outer wall. The OS
    /// clamps the cursor inside the virtual screen, so a wall can NEVER be
    /// strictly crossed — contact (the product's [`membrane::KnockKind::
    /// Contact`] semantics) is the only observable wall transition. The app
    /// adds the per-wall hysteresis (log on new contact, re-arm at
    /// [`WALL_REARM_PX`] inside).
    Wall,
    /// The cursor path crossed an internal monitor seam (strict crossing).
    Seam,
}

/// Wall contact threshold (px): ALIAS of [`membrane::CONTACT_PX`] — single
/// source of truth, no drift between the sandbox and the product knock.
pub const WALL_CONTACT_PX: f32 = membrane::CONTACT_PX;
/// Wall re-arm distance (px): ALIAS of [`membrane::HYSTERESIS_INWARD_PX`].
/// Boundary nuance: the sandbox keeps a wall blocked while
/// `dist <= WALL_REARM_PX` (re-arms strictly beyond it); the product re-arms
/// at >= `HYSTERESIS_INWARD_PX` inward distance — same value, <= 1 px at the
/// exact boundary, immaterial for the debug stand.
pub const WALL_REARM_PX: f32 = membrane::HYSTERESIS_INWARD_PX;

/// One classified local cursor transition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalEvent {
    pub kind: EventKind,
    /// Index of the segment in the classification topology.
    pub segment: usize,
    /// Contact/crossing point (virtual-screen physical px).
    pub x: i32,
    pub y: i32,
}

/// Seam transitions: every SEAM segment the cursor path `prev -> cur`
/// strictly crosses (unsubdivided [`membrane::build`] topology). STRICT
/// crossing only: collinear slides and exact corner touches report nothing
/// (they would double-count corners and spam wall-grinding). Seams are the
/// only segments that can be crossed — outer walls are clamped by the OS.
/// Pure.
pub fn seam_crossings(segments: &[Segment], prev: (i32, i32), cur: (i32, i32)) -> Vec<LocalEvent> {
    if prev == cur {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (index, seg) in segments.iter().enumerate() {
        if !seg.seam {
            continue;
        }
        let Some((x, y)) = proper_intersection(prev, cur, (seg.ax, seg.ay), (seg.bx, seg.by))
        else {
            continue;
        };
        out.push(LocalEvent {
            kind: EventKind::Seam,
            segment: index,
            x,
            y,
        });
    }
    out
}

/// Wall contacts: every OUTER segment the cursor currently touches (within
/// [`WALL_CONTACT_PX`]); the point is the nearest point on the segment. Pure;
/// the per-wall hysteresis (log once per contact episode) lives in the app.
pub fn wall_contacts(segments: &[Segment], cur: (i32, i32)) -> Vec<LocalEvent> {
    let mut out = Vec::new();
    for (index, seg) in segments.iter().enumerate() {
        if seg.seam {
            continue;
        }
        let (nx, ny) = nearest_point_on_segment(seg, cur);
        let dx = (cur.0 - nx) as f32;
        let dy = (cur.1 - ny) as f32;
        if dx.hypot(dy) <= WALL_CONTACT_PX {
            out.push(LocalEvent {
                kind: EventKind::Wall,
                segment: index,
                x: nx,
                y: ny,
            });
        }
    }
    out
}

/// Nearest point on an axis-aligned segment (the membrane topology is always
/// axis-aligned; the degenerate fallback picks the closer endpoint). Pure.
fn nearest_point_on_segment(seg: &Segment, p: (i32, i32)) -> (i32, i32) {
    if seg.ax == seg.bx {
        (seg.ax, p.1.clamp(seg.ay, seg.by))
    } else if seg.ay == seg.by {
        (p.0.clamp(seg.ax, seg.bx), seg.ay)
    } else {
        let da = (p.0 - seg.ax).abs() + (p.1 - seg.ay).abs();
        let db = (p.0 - seg.bx).abs() + (p.1 - seg.by).abs();
        if da <= db {
            (seg.ax, seg.ay)
        } else {
            (seg.bx, seg.by)
        }
    }
}

/// Strict segment intersection (i64 orientation arithmetic; no collinear or
/// touching cases), with the crossing point. Pure.
fn proper_intersection(
    p1: (i32, i32),
    p2: (i32, i32),
    q1: (i32, i32),
    q2: (i32, i32),
) -> Option<(i32, i32)> {
    let cross = |ax: i64, ay: i64, bx: i64, by: i64| ax * by - ay * bx;
    let px = p1.0 as i64;
    let py = p1.1 as i64;
    let dx = (p2.0 - p1.0) as i64;
    let dy = (p2.1 - p1.1) as i64;
    let qx = q1.0 as i64;
    let qy = q1.1 as i64;
    let ex = (q2.0 - q1.0) as i64;
    let ey = (q2.1 - q1.1) as i64;
    let denom = cross(dx, dy, ex, ey);
    if denom == 0 {
        return None; // parallel/collinear
    }
    // Parametric numerators: t = (r x e) / denom, u = (r x d) / denom with
    // r = q1 - p1, d = p2 - p1, e = q2 - q1.
    let t = cross(qx - px, qy - py, ex, ey);
    let u = cross(qx - px, qy - py, dx, dy);
    // Strict interior crossing: t/denom and u/denom in (0, 1), endpoints
    // excluded. Sign-aware (denom may be negative): same sign as denom with
    // |num| < |denom| covers both orientations; num == 0 is an endpoint touch.
    let interior = |num: i64| num != 0 && (num > 0) == (denom > 0) && num.abs() < denom.abs();
    if !interior(t) || !interior(u) {
        return None;
    }
    let ix = px + (dx * t) / denom;
    let iy = py + (dy * t) / denom;
    Some((ix as i32, iy as i32))
}

// ---------------------------------------------------------------------------
// Deterministic wall-bumping bot
// ---------------------------------------------------------------------------

/// Bot cruise speed (px/s): constant so a wall hit reads as a real thump.
const BOT_CRUISE_PX_S: f32 = 550.0;
/// Arrival epsilon (px).
const BOT_ARRIVE_EPSILON_PX: f32 = 2.0;
/// Interior-target margin from the rect edges (px).
const BOT_INTERIOR_MARGIN_PX: f32 = 60.0;
/// Minimum distance a new interior target keeps from the bot (px).
const BOT_MIN_TARGET_DIST_PX: f32 = 140.0;
/// Micro-pause after reaching an interior target (ms).
const BOT_PAUSE_MIN_MS: u64 = 90;
const BOT_PAUSE_MAX_MS: u64 = 260;
/// Pause pressed against the wall after a hit (ms).
const BOT_HIT_PAUSE_MIN_MS: u64 = 150;
const BOT_HIT_PAUSE_MAX_MS: u64 = 260;
/// Wall-hit cadence: the next bump target is scheduled 2.2-4.2 s after a hit
/// (the bot may be mid-flight toward an interior target when the timer fires;
/// it retargets to the bump point immediately).
const BOT_BUMP_MIN_MS: u64 = 2200;
const BOT_BUMP_MAX_MS: u64 = 4200;
/// Bump points sit 15%..85% along the struck edge (never corners).
const BOT_BUMP_LO_FRAC: f32 = 0.15;
const BOT_BUMP_HI_FRAC: f32 = 0.85;
/// Bounce-back target depth after a hit (px inside the wall).
const BOT_RECOIL_PX: f32 = 14.0;
/// Integration clamp: a sleep/resume clock jump must not teleport the bot.
const BOT_MAX_STEP_MS: u64 = 100;

/// A bot wall hit: the bot struck its own 4:3 boundary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WallHit {
    /// Impact point (virtual-screen physical px, ON the boundary).
    pub x: f32,
    pub y: f32,
    /// The struck edge.
    pub edge: ViewEdge,
    /// Approach speed (px/s; constant cruise for this sim).
    pub speed_px_s: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum BotPhase {
    Moving,
    Pausing,
}

/// One deterministic wall-bumping bot strictly inside a 4:3 rect.
#[derive(Debug, Clone)]
pub struct BotSim {
    rect: Rect,
    x: f32,
    y: f32,
    target_x: f32,
    target_y: f32,
    /// `Some` when the current target is a wall bump (the bot must hit it).
    target_edge: Option<ViewEdge>,
    phase: BotPhase,
    pause_until_ms: u64,
    /// True while the pause after a wall hit is pending: the target stays the
    /// recoil point and the bump timer re-arms when the pause ends (an
    /// interior micro-pause must NOT re-arm the timer — that would push the
    /// bump cadence arbitrarily far).
    after_hit_pause: bool,
    next_bump_ms: u64,
    rng: Rng,
}

impl BotSim {
    /// New bot at the rect center, first interior target picked immediately,
    /// first wall bump scheduled [`BOT_BUMP_MIN_MS`..`BOT_BUMP_MAX_MS`] ahead.
    pub fn new(rect: Rect) -> Self {
        let mut rng = Rng(0xC0FF_EE00_B07D_9E37);
        let (cx, cy) = center(rect);
        let (target_x, target_y) = interior_target(rect, cx, cy, &mut rng);
        Self {
            rect,
            x: cx,
            y: cy,
            target_x,
            target_y,
            target_edge: None,
            phase: BotPhase::Moving,
            pause_until_ms: 0,
            after_hit_pause: false,
            next_bump_ms: BOT_BUMP_MIN_MS
                + rng.range(0.0, span(BOT_BUMP_MIN_MS, BOT_BUMP_MAX_MS)) as u64,
            rng,
        }
    }

    pub fn position(&self) -> (f32, f32) {
        (self.x, self.y)
    }

    /// Advance the motion model by `dt_ms`; returns a [`WallHit`] when this
    /// step struck the boundary. Position stays strictly inside the rect.
    pub fn tick(&mut self, now_ms: u64, dt_ms: u64) -> Option<WallHit> {
        if self.phase == BotPhase::Pausing {
            if now_ms < self.pause_until_ms {
                return None; // pressed still against the wall / resting
            }
            self.phase = BotPhase::Moving;
            if self.after_hit_pause {
                // Leaving the wall press: the target stays the recoil point
                // (set at hit time); the bump timer re-arms from here.
                self.after_hit_pause = false;
                self.next_bump_ms = now_ms
                    + BOT_BUMP_MIN_MS
                    + self.rng.range(0.0, span(BOT_BUMP_MIN_MS, BOT_BUMP_MAX_MS)) as u64;
            } else {
                // Interior micro-pause over: pick a fresh interior target.
                let (tx, ty) = interior_target(self.rect, self.x, self.y, &mut self.rng);
                self.target_x = tx;
                self.target_y = ty;
                self.target_edge = None;
            }
        }

        // Bump timer: mid-flight interior targets retarget to the wall.
        if self.target_edge.is_none() && now_ms >= self.next_bump_ms {
            let edge = pick_edge(&mut self.rng);
            let (bx, by) = bump_point(self.rect, edge, &mut self.rng);
            self.target_x = bx;
            self.target_y = by;
            self.target_edge = Some(edge);
        }

        let dt = dt_ms.min(BOT_MAX_STEP_MS);
        let remaining = (self.target_x - self.x).hypot(self.target_y - self.y);
        if remaining <= BOT_ARRIVE_EPSILON_PX {
            match self.target_edge {
                Some(edge) => {
                    // Wall hit: snap exactly onto the boundary (the bump target
                    // sits ON the edge; the arrival epsilon must not leak a
                    // few px of error into the hit point / highlight), press
                    // against it for a short pause, then bounce back inside.
                    self.x = clamp_axis(self.target_x, self.rect.left, self.rect.right);
                    self.y = clamp_axis(self.target_y, self.rect.top, self.rect.bottom);
                    let hit = WallHit {
                        x: self.x,
                        y: self.y,
                        edge,
                        speed_px_s: BOT_CRUISE_PX_S,
                    };
                    self.phase = BotPhase::Pausing;
                    self.pause_until_ms = now_ms
                        + BOT_HIT_PAUSE_MIN_MS
                        + self
                            .rng
                            .range(0.0, span(BOT_HIT_PAUSE_MIN_MS, BOT_HIT_PAUSE_MAX_MS))
                            as u64;
                    self.after_hit_pause = true;
                    self.target_edge = None;
                    // Recoil target: BOT_RECOIL_PX inside the struck wall.
                    // Corner is unreachable (the bot never picks a corner
                    // target); the empty arm keeps the match total.
                    match edge {
                        ViewEdge::Left => self.target_x = self.x + BOT_RECOIL_PX,
                        ViewEdge::Right => self.target_x = self.x - BOT_RECOIL_PX,
                        ViewEdge::Top => self.target_y = self.y + BOT_RECOIL_PX,
                        ViewEdge::Bottom => self.target_y = self.y - BOT_RECOIL_PX,
                        ViewEdge::Corner => {}
                    }
                    return Some(hit);
                }
                None => {
                    // Interior arrival: micro-pause, then a new target.
                    self.phase = BotPhase::Pausing;
                    self.pause_until_ms = now_ms
                        + BOT_PAUSE_MIN_MS
                        + self
                            .rng
                            .range(0.0, span(BOT_PAUSE_MIN_MS, BOT_PAUSE_MAX_MS))
                            as u64;
                    self.after_hit_pause = false;
                    return None;
                }
            }
        }

        let step = BOT_CRUISE_PX_S * (dt as f32 / 1000.0);
        if step >= remaining {
            self.x = self.target_x;
            self.y = self.target_y;
        } else {
            self.x += (self.target_x - self.x) / remaining * step;
            self.y += (self.target_y - self.y) / remaining * step;
        }
        // Defensive clamp (targets are inside/on the boundary already).
        self.x = clamp_axis(self.x, self.rect.left, self.rect.right);
        self.y = clamp_axis(self.y, self.rect.top, self.rect.bottom);
        None
    }
}

fn span(lo_ms: u64, hi_ms: u64) -> f32 {
    (hi_ms - lo_ms) as f32
}

fn center(rect: Rect) -> (f32, f32) {
    (
        (rect.left + rect.right) as f32 / 2.0,
        (rect.top + rect.bottom) as f32 / 2.0,
    )
}

fn clamp_axis(value: f32, lo: i32, hi: i32) -> f32 {
    value.clamp(lo as f32, hi as f32)
}

fn pick_edge(rng: &mut Rng) -> ViewEdge {
    match rng.range(0.0, 4.0) as usize {
        0 => ViewEdge::Left,
        1 => ViewEdge::Right,
        2 => ViewEdge::Top,
        _ => ViewEdge::Bottom,
    }
}

/// A point ON the given edge, 15%..85% along its span (never a corner).
fn bump_point(rect: Rect, edge: ViewEdge, rng: &mut Rng) -> (f32, f32) {
    let lo = BOT_BUMP_LO_FRAC;
    let hi = BOT_BUMP_HI_FRAC;
    match edge {
        ViewEdge::Left => (
            rect.left as f32,
            lerp(rect.top, rect.bottom, rng.range(lo, hi)),
        ),
        ViewEdge::Right => (
            rect.right as f32,
            lerp(rect.top, rect.bottom, rng.range(lo, hi)),
        ),
        ViewEdge::Top => (
            lerp(rect.left, rect.right, rng.range(lo, hi)),
            rect.top as f32,
        ),
        ViewEdge::Bottom => (
            lerp(rect.left, rect.right, rng.range(lo, hi)),
            rect.bottom as f32,
        ),
        // Unreachable (pick_edge never yields Corner): defensive interior
        // fallback keeps the function total.
        ViewEdge::Corner => (
            lerp(rect.left, rect.right, 0.5),
            lerp(rect.top, rect.bottom, 0.5),
        ),
    }
}

fn lerp(a: i32, b: i32, t: f32) -> f32 {
    a as f32 + (b - a) as f32 * t
}

/// Random interior target at least [`BOT_MIN_TARGET_DIST_PX`] from `(x, y)`
/// (up to 8 attempts, deterministic; falls back to the last candidate).
fn interior_target(rect: Rect, x: f32, y: f32, rng: &mut Rng) -> (f32, f32) {
    let left = rect.left as f32 + BOT_INTERIOR_MARGIN_PX;
    let right = rect.right as f32 - BOT_INTERIOR_MARGIN_PX;
    let top = rect.top as f32 + BOT_INTERIOR_MARGIN_PX;
    let bottom = rect.bottom as f32 - BOT_INTERIOR_MARGIN_PX;
    if right <= left || bottom <= top {
        return center(rect); // degenerate: stay put
    }
    let min_sq = BOT_MIN_TARGET_DIST_PX * BOT_MIN_TARGET_DIST_PX;
    let mut best = (x, y);
    for _ in 0..8 {
        let candidate = (rng.range(left, right), rng.range(top, bottom));
        let dx = candidate.0 - x;
        let dy = candidate.1 - y;
        if dx * dx + dy * dy >= min_sq {
            return candidate;
        }
        best = candidate;
    }
    best
}

/// Debug highlight segment along the struck edge, centered on the hit point
/// (clipped to the rect). Pure; the renderer draws it with a fading alpha.
pub fn hit_highlight(rect: Rect, hit: &WallHit) -> ((f32, f32), (f32, f32)) {
    const HALF_PX: f32 = 130.0;
    let top = rect.top as f32;
    let bottom = rect.bottom as f32;
    let left = rect.left as f32;
    let right = rect.right as f32;
    match hit.edge {
        ViewEdge::Left | ViewEdge::Right => {
            let x = hit.x.clamp(left, right);
            (
                (x, (hit.y - HALF_PX).clamp(top, bottom)),
                (x, (hit.y + HALF_PX).clamp(top, bottom)),
            )
        }
        ViewEdge::Top | ViewEdge::Bottom => {
            let y = hit.y.clamp(top, bottom);
            (
                ((hit.x - HALF_PX).clamp(left, right), y),
                ((hit.x + HALF_PX).clamp(left, right), y),
            )
        }
        // Unreachable (the bot never strikes corners): degenerate zero-length
        // segment at the hit point keeps the function total.
        ViewEdge::Corner => ((hit.x, hit.y), (hit.x, hit.y)),
    }
}

/// Classification topology from monitor rects WITHOUT subdivision (the wave
/// pipeline subdivides to ~4 px; crossing classification only needs the raw
/// seam/wall edges). Mirrors `app::membrane_of` minus the subdivide step.
pub fn crossing_topology(monitors: &[membrane::Rect]) -> Vec<Segment> {
    membrane::build(monitors)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// User-like topology: primary (0,0,2560,1440) + secondary left (-2560,0,0,1440).
    fn dual() -> Vec<Rect> {
        vec![
            Rect {
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1440,
            },
            Rect {
                left: -2560,
                top: 0,
                right: 0,
                bottom: 1440,
            },
        ]
    }

    // -- bot_view_rect ------------------------------------------------------

    #[test]
    fn view_rect_is_4_to_3_centered_on_host() {
        let host = Rect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let view = bot_view_rect(host).expect("fits");
        assert_eq!(view.right - view.left, BOT_VIEW_WIDTH_PX);
        assert_eq!(view.bottom - view.top, BOT_VIEW_HEIGHT_PX);
        // Strictly centered: the view center equals the host center.
        assert_eq!((view.left + view.right) / 2, 1280);
        assert_eq!((view.top + view.bottom) / 2, 720);
    }

    #[test]
    fn view_rect_shrinks_uniformly_on_small_host() {
        let host = Rect {
            left: 0,
            top: 0,
            right: 1366,
            bottom: 768,
        };
        let view = bot_view_rect(host).expect("fits");
        let w = view.right - view.left;
        let h = view.bottom - view.top;
        // 4:3 kept, height-limited: 1024x768.
        assert!((w as f32 / h as f32 - 4.0 / 3.0).abs() < 0.01);
        assert_eq!((w, h), (1024, 768));
        assert_eq!((view.left + view.right) / 2, 683);
        assert_eq!((view.top + view.bottom) / 2, 384);
    }

    #[test]
    fn view_rect_rejects_degenerate_host() {
        let degenerate = Rect {
            left: 100,
            top: 100,
            right: 100,
            bottom: 100,
        };
        assert!(bot_view_rect(degenerate).is_none());
    }

    // -- seam_crossings / wall_contacts -------------------------------------

    #[test]
    fn seam_crossing_is_classified_as_seam() {
        let segments = crossing_topology(&dual());
        // Path from the secondary monitor across the x=0 seam into primary.
        let events = seam_crossings(&segments, (-100, 700), (100, 700));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Seam);
        assert_eq!((events[0].x, events[0].y), (0, 700));
    }

    #[test]
    fn wall_contact_at_the_edge_is_reported() {
        let segments = crossing_topology(&dual());
        // Cursor touching the primary's right outer wall (x=2560).
        let events = wall_contacts(&segments, (2559, 700));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Wall);
        assert_eq!(events[0].x, 2560);
        assert_eq!(events[0].y, 700);
    }

    #[test]
    fn wall_contact_respects_threshold_and_segment_span() {
        let segments = crossing_topology(&dual());
        // 10 px inside the right wall: no contact.
        assert!(wall_contacts(&segments, (2550, 700)).is_empty());
        // Beyond the wall's span: the nearest point is the endpoint, far away.
        assert!(wall_contacts(&segments, (2559, 1500)).is_empty());
        // The seam is not a wall contact target (1 px from it).
        assert!(wall_contacts(&segments, (1, 700)).is_empty());
    }

    #[test]
    fn interior_path_reports_nothing() {
        let segments = crossing_topology(&dual());
        assert!(seam_crossings(&segments, (100, 100), (2400, 1300)).is_empty());
        assert!(wall_contacts(&segments, (1200, 700)).is_empty());
    }

    #[test]
    fn collinear_slide_and_corner_touch_report_nothing() {
        let segments = crossing_topology(&dual());
        // Sliding ALONG the seam line (collinear): no strict crossing.
        assert!(seam_crossings(&segments, (0, 100), (0, 900)).is_empty());
        // Exact corner touch at (0,0): endpoint touch is excluded.
        assert!(seam_crossings(&segments, (-100, -100), (0, 0)).is_empty());
    }

    /// Negative-denominator branch of the sign-aware interior test: the same
    /// seam crossed right -> left must classify identically to left -> right
    /// (QA iteration 1 MINOR: both path directions must be covered).
    #[test]
    fn seam_crossing_right_to_left_matches_left_to_right() {
        let segments = crossing_topology(&dual());
        let forward = seam_crossings(&segments, (-100, 700), (100, 700));
        let backward = seam_crossings(&segments, (100, 700), (-100, 700));
        assert_eq!(forward.len(), 1);
        assert_eq!(backward.len(), 1);
        assert_eq!(backward[0].kind, EventKind::Seam);
        assert_eq!((backward[0].x, backward[0].y), (0, 700));
    }

    #[test]
    fn seam_crossing_point_lies_on_both_segments() {
        let segments = crossing_topology(&dual());
        // Diagonal path across the seam: the reported point must sit on x=0.
        let events = seam_crossings(&segments, (-200, 500), (200, 900));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].x, 0);
        // t = 0.5 along the path -> y = 700.
        assert_eq!(events[0].y, 700);
    }

    // -- BotSim -------------------------------------------------------------

    fn sandbox_rect() -> Rect {
        Rect {
            left: 640,
            top: 240,
            right: 1920,
            bottom: 1200,
        }
    }

    #[test]
    fn bot_starts_centered_and_moves() {
        let mut bot = BotSim::new(sandbox_rect());
        assert_eq!(bot.position(), (1280.0, 720.0));
        // Advance 2 s at 16 ms ticks: the bot must have moved.
        let mut now = 0u64;
        let start = bot.position();
        for _ in 0..125 {
            bot.tick(now, 16);
            now += 16;
        }
        let moved = bot.position();
        assert!(
            (moved.0 - start.0).abs() > 1.0 || (moved.1 - start.1).abs() > 1.0,
            "bot never moved"
        );
    }

    #[test]
    fn bot_never_leaves_its_rect() {
        let mut bot = BotSim::new(sandbox_rect());
        let rect = sandbox_rect();
        let mut now = 0u64;
        for _ in 0..2000 {
            bot.tick(now, 16);
            now += 16;
            let (x, y) = bot.position();
            assert!(
                x >= rect.left as f32 && x <= rect.right as f32,
                "bot escaped horizontally: {x}"
            );
            assert!(
                y >= rect.top as f32 && y <= rect.bottom as f32,
                "bot escaped vertically: {y}"
            );
        }
    }

    /// Collect wall hits over `duration_ms` (16 ms tick grid).
    fn run_hits(duration_ms: u64) -> Vec<(u64, WallHit)> {
        let mut bot = BotSim::new(sandbox_rect());
        let mut now = 0u64;
        let mut hits = Vec::new();
        while now < duration_ms {
            if let Some(hit) = bot.tick(now, 16) {
                hits.push((now, hit));
            }
            now += 16;
        }
        hits
    }

    #[test]
    fn bot_hits_walls_periodically() {
        let hits = run_hits(20_000);
        // At least 3 hits in 20 s (cadence 2.2-4.2 s + travel).
        assert!(
            hits.len() >= 3,
            "expected >= 3 wall hits, got {}",
            hits.len()
        );
        // Gaps between consecutive hits stay bounded (timer + travel + pause).
        for w in hits.windows(2) {
            let gap = w[1].0 - w[0].0;
            assert!(
                gap <= 9_000,
                "hit gap too long: {gap} ms (timer 4200 + travel + pause)"
            );
        }
        // The first hit arrives within the first ~8 s.
        assert!(hits[0].0 <= 8_000);
    }

    #[test]
    fn wall_hit_points_lie_on_the_struck_edge() {
        let rect = sandbox_rect();
        for (_, hit) in run_hits(20_000) {
            match hit.edge {
                ViewEdge::Left => assert!((hit.x - rect.left as f32).abs() < 0.01),
                ViewEdge::Right => assert!((hit.x - rect.right as f32).abs() < 0.01),
                ViewEdge::Top => assert!((hit.y - rect.top as f32).abs() < 0.01),
                ViewEdge::Bottom => assert!((hit.y - rect.bottom as f32).abs() < 0.01),
                ViewEdge::Corner => unreachable!("the bot never strikes corners"),
            }
            // Bump points never sit on corners (15%..85% along the edge).
            match hit.edge {
                ViewEdge::Left | ViewEdge::Right => {
                    assert!(hit.y > rect.top as f32 && hit.y < rect.bottom as f32);
                }
                ViewEdge::Top | ViewEdge::Bottom => {
                    assert!(hit.x > rect.left as f32 && hit.x < rect.right as f32);
                }
                ViewEdge::Corner => unreachable!("the bot never strikes corners"),
            }
        }
    }

    #[test]
    fn bot_presses_against_the_wall_during_hit_pause() {
        let mut bot = BotSim::new(sandbox_rect());
        let mut now = 0u64;
        let mut hit_at: Option<(u64, WallHit)> = None;
        for _ in 0..2000 {
            if let Some(hit) = bot.tick(now, 16) {
                hit_at = Some((now, hit));
                break;
            }
            now += 16;
        }
        let (hit_at, hit) = hit_at.expect("a hit occurs");
        // Within the hit pause the bot stays exactly on the impact point.
        for _ in 0..8 {
            now += 16;
            bot.tick(now, 16);
            let (x, y) = bot.position();
            assert!((x - hit.x).abs() < 0.01 && (y - hit.y).abs() < 0.01);
        }
        let _ = hit_at;
    }

    #[test]
    fn simulation_is_deterministic() {
        let mut a = BotSim::new(sandbox_rect());
        let mut b = BotSim::new(sandbox_rect());
        let mut now = 0u64;
        for _ in 0..600 {
            let ha = a.tick(now, 16);
            let hb = b.tick(now, 16);
            assert_eq!(ha, hb);
            assert_eq!(a.position(), b.position());
            now += 16;
        }
    }

    #[test]
    fn clock_jump_does_not_teleport_the_bot() {
        let mut bot = BotSim::new(sandbox_rect());
        let before = bot.position();
        // A resume-style 10-minute clock jump: the step clamp caps travel at
        // cruise * 100 ms (~55 px), never a teleport across the rect.
        bot.tick(600_000, 600_000);
        let after = bot.position();
        let travel = (after.0 - before.0).hypot(after.1 - before.1);
        assert!(
            travel <= BOT_CRUISE_PX_S * 0.1 + 1.0,
            "teleported {travel} px"
        );
    }

    // -- hit_highlight ------------------------------------------------------

    #[test]
    fn highlight_runs_along_the_struck_edge_inside_the_rect() {
        let rect = sandbox_rect();
        let hit = WallHit {
            x: rect.left as f32,
            y: 700.0,
            edge: ViewEdge::Left,
            speed_px_s: BOT_CRUISE_PX_S,
        };
        let (a, b) = hit_highlight(rect, &hit);
        // Both endpoints on the left edge line, clipped to the rect span.
        assert_eq!(a.0, rect.left as f32);
        assert_eq!(b.0, rect.left as f32);
        assert!(a.1 >= rect.top as f32 && b.1 <= rect.bottom as f32);
        assert!(a.1 < 700.0 && b.1 > 700.0);
    }

    #[test]
    fn highlight_clips_near_corners() {
        let rect = sandbox_rect();
        let hit = WallHit {
            x: rect.left as f32,
            y: (rect.top as f32) + 30.0, // near the top-left corner
            edge: ViewEdge::Left,
            speed_px_s: BOT_CRUISE_PX_S,
        };
        let (a, _) = hit_highlight(rect, &hit);
        assert_eq!(a.1, rect.top as f32); // clipped at the top edge
    }
}
