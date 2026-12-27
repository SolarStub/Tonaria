//! Off-screen peer indicator and liquid-membrane visual mechanics (pure; no WinAPI).
//!
//! Shared between production peer rendering (off-screen peers across differing
//! monitor layouts) and the dev-only `--sandbox` debug stand. Covers:
//! - viewport projection (single rect and multi-monitor nearest-edge selection),
//! - damped boundary glide (`smooth_anchor`) and `inner_rect` indicator clamping
//!   (`indicator_position`) so the arrow tip always stays inside the monitor edge,
//! - distance-driven compact triangular arrow (`arrow_shape`) and depth cue
//!   (`indicator_depth`),
//! - elastic pop-in (`appearance_scale`),
//! - membrane rupture ripple placement (`centered_segment`, `corner_ripple`,
//!   `edge_ripples`),
//! - analytic glowing droplet physics (`Droplet::fly` / `Droplet::retract`).

use crate::membrane::Rect;

/// Which edge of a rect a point sits on / projects to. `Corner` means the
/// point is outside past BOTH axes (diagonal exit); the projection pins to
/// the corner vertex so the marker never jumps between adjacent edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewEdge {
    Left,
    Right,
    Top,
    Bottom,
    Corner,
}

/// Boundary projection of a point onto a rect. Pure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewProjection {
    /// True when the point is inside the rect (inclusive bounds).
    pub inside: bool,
    /// Nearest boundary point (clamped coordinates).
    pub anchor_x: f32,
    pub anchor_y: f32,
    /// The edge the projection lands on; `None` when inside. A diagonal
    /// exit (both axes outside) reports [`ViewEdge::Corner`]; otherwise the
    /// deeper axis picks the edge.
    pub edge: Option<ViewEdge>,
}

/// Project `(x, y)` onto a single rect boundary. Pure.
pub fn project_to_view(rect: Rect, x: f32, y: f32) -> ViewProjection {
    let left = rect.left as f32;
    let top = rect.top as f32;
    let right = rect.right as f32;
    let bottom = rect.bottom as f32;
    let inside = x >= left && x <= right && y >= top && y <= bottom;
    let anchor_x = x.clamp(left, right);
    let anchor_y = y.clamp(top, bottom);
    let edge = if inside {
        None
    } else {
        let dx = (left - x).max(0.0).max(x - right);
        let dy = (top - y).max(0.0).max(y - bottom);
        if dx > 0.0 && dy > 0.0 {
            Some(ViewEdge::Corner)
        } else if dx > 0.0 {
            Some(if x < left {
                ViewEdge::Left
            } else {
                ViewEdge::Right
            })
        } else {
            Some(if y < top {
                ViewEdge::Top
            } else {
                ViewEdge::Bottom
            })
        }
    };
    ViewProjection {
        inside,
        anchor_x,
        anchor_y,
        edge,
    }
}

/// True when `(x, y)` lies inside (inclusive) at least one monitor rect. Pure.
pub fn is_inside_any(rects: &[Rect], x: f32, y: f32) -> bool {
    rects.iter().any(|r| {
        x >= r.left as f32 && x <= r.right as f32 && y >= r.top as f32 && y <= r.bottom as f32
    })
}

/// Exit hysteresis margin (px) for production peer off-screen detection
/// (issue 007): a peer currently inside a monitor must move strictly more
/// than this distance beyond every monitor edge before transitioning to the
/// off-screen indicator. Absorbs sub-pixel spatial rounding (`rel_y` scale
/// 2048) and tiny edge-hit micro-overshoots; once off-screen, re-entry still
/// triggers immediately at the exact monitor boundary (`0 px`).
pub const OFFSCREEN_EXIT_MARGIN_PX: f32 = 8.0;

/// Peer visibility classification with Schmitt-trigger exit hysteresis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PeerScreenState {
    /// Draw as a normal cursor at `(x, y)` (clamped to the nearest monitor
    /// edge when inside the exit hysteresis band).
    Inside { x: f32, y: f32 },
    /// Draw as an off-screen indicator on `nearest_rect`. `cursor_x`/`cursor_y`
    /// carry the (optionally peer-layout-clamped) cursor coordinates for
    /// aiming the directional arrow accurately.
    Outside {
        nearest_rect: Rect,
        proj: ViewProjection,
        out_dist: f32,
        cursor_x: f32,
        cursor_y: f32,
    },
}

/// Clamp `(x, y)` to the nearest point inside `rects` (returns `(x, y)`
/// unchanged when already inside any rect or when `rects` is empty). Pure.
pub fn clamp_to_monitors(rects: &[Rect], x: f32, y: f32) -> (f32, f32) {
    match project_to_monitors(rects, x, y) {
        None => (x, y),
        Some((_, proj, _)) => (proj.anchor_x, proj.anchor_y),
    }
}

/// Classify a peer's virtual-screen position `(x, y)` against `my_rects`,
/// honoring the peer's physical monitor topology `peer_rects` when known
/// (issues 007 + 009):
/// - First clamps `(x, y)` to `peer_rects` (when `Some` and non-empty), since
///   the peer's OS cursor physically cannot exist outside their own monitors.
///   Any overshoot/noise past a hard outer wall where the peer has no screen
///   therefore clamps cleanly onto their boundary and can never trigger a
///   spurious off-screen indicator.
/// - Then runs [`classify_peer_offscreen`] with Schmitt-trigger exit
///   hysteresis (`OFFSCREEN_EXIT_MARGIN_PX`), absorbing fixed-point rounding
///   overhangs and serving as fallback when `peer_rects` is not yet known.
///
/// Pure + unit-tested.
pub fn classify_peer_offscreen_with_layout(
    my_rects: &[Rect],
    peer_rects: Option<&[Rect]>,
    x: f32,
    y: f32,
    was_inside: Option<bool>,
) -> PeerScreenState {
    let (cx, cy) = match peer_rects {
        Some(prects) if !prects.is_empty() => clamp_to_monitors(prects, x, y),
        _ => (x, y),
    };
    classify_peer_offscreen(my_rects, cx, cy, was_inside)
}

/// Classify a peer's virtual-screen position `(x, y)` against `rects` using
/// Schmitt-trigger hysteresis:
/// - Inside any monitor -> `Inside { x, y }`.
/// - Outside every monitor, when previously inside (`was_inside != Some(false)`)
///   and within `<= OFFSCREEN_EXIT_MARGIN_PX` of the nearest edge -> stays
///   `Inside` clamped onto that edge (no spurious pop-in + retract on
///   top/bottom edge strikes; issue 007).
/// - Otherwise -> `Outside { nearest_rect, proj, out_dist }`.
///
/// Pure + unit-tested.
pub fn classify_peer_offscreen(
    rects: &[Rect],
    x: f32,
    y: f32,
    was_inside: Option<bool>,
) -> PeerScreenState {
    let Some((nearest_rect, proj, out_dist)) = project_to_monitors(rects, x, y) else {
        return PeerScreenState::Inside { x, y };
    };
    if was_inside != Some(false) && out_dist <= OFFSCREEN_EXIT_MARGIN_PX {
        return PeerScreenState::Inside {
            x: proj.anchor_x,
            y: proj.anchor_y,
        };
    }
    PeerScreenState::Outside {
        nearest_rect,
        proj,
        out_dist,
        cursor_x: x,
        cursor_y: y,
    }
}

/// Project an off-screen point `(x, y)` onto the nearest monitor in `rects`.
///
/// Returns `None` when `(x, y)` is inside any monitor rect (or `rects` is
/// empty). When outside every monitor, selects the monitor with the smallest
/// Euclidean [`out_distance`] and returns `(nearest_rect, projection, dist)`.
/// Pure.
pub fn project_to_monitors(rects: &[Rect], x: f32, y: f32) -> Option<(Rect, ViewProjection, f32)> {
    if rects.is_empty() || is_inside_any(rects, x, y) {
        return None;
    }
    let mut best: Option<(Rect, f32)> = None;
    for &rect in rects {
        let d = out_distance(rect, x, y);
        if best.is_none_or(|(_, best_d)| d < best_d) {
            best = Some((rect, d));
        }
    }
    let (rect, dist) = best?;
    Some((rect, project_to_view(rect, x, y), dist))
}

/// Damping time constant (ms) for the indicator's glide along the boundary:
/// closes ~63% of the remaining gap per tau, so small jitter never shakes it
/// while it still tracks fast sweeps.
pub const PROJ_SMOOTH_TAU_MS: f32 = 100.0;

/// Critically-damped exponential approach of the indicator toward its target.
/// Pure. `current == None` initializes straight to `target`.
pub fn smooth_anchor(current: Option<(f32, f32)>, target: (f32, f32), dt_ms: f32) -> (f32, f32) {
    let Some((cx, cy)) = current else {
        return target;
    };
    let k = 1.0 - (-dt_ms.max(0.0) / PROJ_SMOOTH_TAU_MS).exp();
    (cx + (target.0 - cx) * k, cy + (target.1 - cy) * k)
}

/// Pixel distance from `(x, y)` to the rect boundary (0 inside). Pure.
pub fn out_distance(rect: Rect, x: f32, y: f32) -> f32 {
    let dx = (rect.left as f32 - x).max(0.0).max(x - rect.right as f32);
    let dy = (rect.top as f32 - y).max(0.0).max(y - rect.bottom as f32);
    (dx * dx + dy * dy).sqrt()
}

/// Half-length (px) of a membrane rupture ripple along its boundary line.
pub const RIPPLE_HALF_PX: f32 = 90.0;
/// Ripple fade duration (ms) — softer/longer than a wall strike (450 ms).
pub const RIPPLE_LIFE_MS: u64 = 550;
/// Flying droplet lifetime (ms): flies, decelerates, shrinks, dissolves.
pub const DROP_LIFE_MS: u64 = 400;
/// Retraction droplet lifetime (ms): indicator pulled into the returning cursor.
pub const RETRACT_LIFE_MS: u64 = 200;
/// Viscous drag (1/s) for a flying droplet — strong deceleration.
pub const DROP_DRAG_PER_S: f32 = 6.0;
/// Launch speed (px/s) tuned so a flying droplet travels ~80 px within its life.
pub const DROP_LAUNCH_PX_S: f32 = 528.0;

/// Off-screen indicator geometry (shared with the renderer): circle radius,
/// arrow-nose gap from the circle edge, and safety margin that keeps the
/// arrow tip inside the monitor boundary at every distance.
pub const INDICATOR_RADIUS_PX: f32 = 13.0;
pub const INDICATOR_GAP_PX: f32 = 4.0;
pub const INDICATOR_MARGIN_PX: f32 = 6.0;
/// Elastic appearance duration (ms): pops in with a slight overshoot on exit.
pub const INDICATOR_SPAWN_MS: u64 = 250;

/// Arrow-nose distance tuning: compact triangular pointer, not a long needle.
/// Near (< ~200 px) = short + wide (blunt neat corner); far (~1500+ px) =
/// modestly longer + narrower (tidy wedge).
pub const ARROW_NEAR_PX: f32 = 200.0;
pub const ARROW_FAR_PX: f32 = 1500.0;
pub const ARROW_LEN_NEAR: f32 = 8.0;
pub const ARROW_LEN_FAR: f32 = 15.0;
pub const ARROW_BASE_NEAR: f32 = 13.0;
pub const ARROW_BASE_FAR: f32 = 8.0;

/// Distance-driven depth cue: badge shrinks and dims as the peer moves farther
/// away while the circle stays on its fixed inset line.
pub const INDICATOR_DEPTH_SCALE_MIN: f32 = 0.82;
pub const INDICATOR_DEPTH_BRIGHTNESS_MIN: f32 = 0.7;

/// A segment along the line `a`->`b`, centered on `center`, half-length
/// `half_px`, clamped to `[a, b]`. Degenerate input -> `(a, a)`. Pure.
pub fn centered_segment(
    a: (f32, f32),
    b: (f32, f32),
    center: (f32, f32),
    half_px: f32,
) -> ((f32, f32), (f32, f32)) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-6 {
        return (a, a);
    }
    let t = ((center.0 - a.0) * dx + (center.1 - a.1) * dy) / (len * len);
    let tc = t.clamp(0.0, 1.0);
    let half_t = (half_px / len).min(0.5);
    let t0 = (tc - half_t).clamp(0.0, 1.0);
    let t1 = (tc + half_t).clamp(0.0, 1.0);
    (
        (a.0 + dx * t0, a.1 + dy * t0),
        (a.0 + dx * t1, a.1 + dy * t1),
    )
}

/// The two endpoints of a rect edge. `None` for [`ViewEdge::Corner`]. Pure.
pub fn edge_endpoints(rect: Rect, edge: ViewEdge) -> Option<((f32, f32), (f32, f32))> {
    let l = rect.left as f32;
    let t = rect.top as f32;
    let r = rect.right as f32;
    let b = rect.bottom as f32;
    match edge {
        ViewEdge::Left => Some(((l, t), (l, b))),
        ViewEdge::Right => Some(((r, t), (r, b))),
        ViewEdge::Top => Some(((l, t), (r, t))),
        ViewEdge::Bottom => Some(((l, b), (r, b))),
        ViewEdge::Corner => None,
    }
}

/// Two membrane ripple segments for an indicator sitting on a corner: one along
/// each of the two edges meeting at the nearest rect vertex to `beacon`, each
/// extending `half_px` inward from that vertex. Pure.
pub fn corner_ripple(
    rect: Rect,
    beacon: (f32, f32),
    half_px: f32,
) -> [((f32, f32), (f32, f32)); 2] {
    let l = rect.left as f32;
    let t = rect.top as f32;
    let r = rect.right as f32;
    let b = rect.bottom as f32;
    let cx = if (beacon.0 - l).abs() <= (beacon.0 - r).abs() {
        l
    } else {
        r
    };
    let cy = if (beacon.1 - t).abs() <= (beacon.1 - b).abs() {
        t
    } else {
        b
    };
    let on_left = (cx - l).abs() < 0.5;
    let on_top = (cy - t).abs() < 0.5;
    let h_seg = if on_left {
        ((cx, cy), (cx + half_px, cy))
    } else {
        ((cx, cy), (cx - half_px, cy))
    };
    let v_seg = if on_top {
        ((cx, cy), (cx, cy + half_px))
    } else {
        ((cx, cy), (cx, cy - half_px))
    };
    [h_seg, v_seg]
}

/// Ripple segment(s) for a boundary exit/enter at `point` on `edge` of `rect`:
/// returns 2 segments for `Corner`, or 1 centered segment along the edge. Pure.
pub fn edge_ripples(
    rect: Rect,
    point: (f32, f32),
    edge: ViewEdge,
    half_px: f32,
) -> Vec<((f32, f32), (f32, f32))> {
    match edge {
        ViewEdge::Corner => {
            let [h, v] = corner_ripple(rect, point, half_px);
            vec![h, v]
        }
        e => {
            let (ea, eb) = edge_endpoints(rect, e).unwrap_or((point, point));
            vec![centered_segment(ea, eb, point, half_px)]
        }
    }
}

/// Off-screen indicator center: the boundary anchor clamped inside `rect`
/// shrunk on all four sides by a fixed offset reserved for the longest arrow
/// (`radius + gap + ARROW_LEN_FAR + margin`, an `inner_rect`). Keeps the arrow
/// tip >= [`INDICATOR_MARGIN_PX`] inside every edge (including corners and
/// near-corner side exits) and stays continuous so damped glide never jumps.
/// A degenerate (tiny) rect collapses to its center. Pure.
pub fn indicator_position(rect: Rect, anchor: (f32, f32)) -> (f32, f32) {
    let offset = INDICATOR_RADIUS_PX + INDICATOR_GAP_PX + ARROW_LEN_FAR + INDICATOR_MARGIN_PX;
    let inner_left = rect.left as f32 + offset;
    let inner_right = rect.right as f32 - offset;
    let inner_top = rect.top as f32 + offset;
    let inner_bottom = rect.bottom as f32 - offset;
    if inner_left > inner_right || inner_top > inner_bottom {
        let cx = (rect.left as f32 + rect.right as f32) / 2.0;
        let cy = (rect.top as f32 + rect.bottom as f32) / 2.0;
        return (cx, cy);
    }
    (
        anchor.0.clamp(inner_left, inner_right),
        anchor.1.clamp(inner_top, inner_bottom),
    )
}

/// Distance-driven depth cue: returns `(scale, brightness)`, each lerped
/// `1.0 -> min` over the clamped [`ARROW_NEAR_PX`]..[`ARROW_FAR_PX`] span. Pure.
pub fn indicator_depth(out_distance: f32) -> (f32, f32) {
    let t = ((out_distance - ARROW_NEAR_PX) / (ARROW_FAR_PX - ARROW_NEAR_PX)).clamp(0.0, 1.0);
    let scale = 1.0 + (INDICATOR_DEPTH_SCALE_MIN - 1.0) * t;
    let brightness = 1.0 + (INDICATOR_DEPTH_BRIGHTNESS_MIN - 1.0) * t;
    (scale, brightness)
}

/// Arrow-nose shape (length + base width, px) from the out-of-view distance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArrowShape {
    pub length: f32,
    pub base: f32,
}

/// Compute the compact triangular arrow nose from `out_distance_px`. Pure.
pub fn arrow_shape(out_distance_px: f32) -> ArrowShape {
    let span = ARROW_FAR_PX - ARROW_NEAR_PX;
    let t = ((out_distance_px - ARROW_NEAR_PX) / span).clamp(0.0, 1.0);
    ArrowShape {
        length: ARROW_LEN_NEAR + (ARROW_LEN_FAR - ARROW_LEN_NEAR) * t,
        base: ARROW_BASE_NEAR + (ARROW_BASE_FAR - ARROW_BASE_NEAR) * t,
    }
}

/// Elastic appearance scale for indicator spawn (easeOutBack): `0 -> ~1.1 -> 1`.
/// Pure.
pub fn appearance_scale(t: f32) -> f32 {
    const C1: f32 = 1.70158;
    const C3: f32 = C1 + 1.0;
    let x = t.clamp(0.0, 1.0) - 1.0;
    1.0 + C3 * x * x * x + C1 * x * x
}

/// How a droplet moves: seam ejection flies on inertia with viscous drag;
/// retraction eases from the indicator into the returning live cursor.
#[derive(Debug, Clone, Copy)]
pub enum DropletKind {
    /// Inertia + drag; `vx`/`vy` is the launch velocity (px/s).
    Fly { vx: f32, vy: f32 },
    /// Eased lerp `from` -> `to` over the life.
    Retract { from: (f32, f32), to: (f32, f32) },
}

/// A glowing droplet particle (seam ejection / indicator retraction). Pure data.
#[derive(Debug, Clone, Copy)]
pub struct Droplet {
    /// Spawn position (virtual-screen physical px).
    pub x: f32,
    pub y: f32,
    pub start_ms: u64,
    pub life_ms: u64,
    pub kind: DropletKind,
}

impl Droplet {
    /// A seam-ejection droplet: spawns at `pos`, launches along unit `dir` at
    /// [`DROP_LAUNCH_PX_S`], lives [`DROP_LIFE_MS`].
    pub fn fly(pos: (f32, f32), dir: (f32, f32), start_ms: u64) -> Self {
        Self {
            x: pos.0,
            y: pos.1,
            start_ms,
            life_ms: DROP_LIFE_MS,
            kind: DropletKind::Fly {
                vx: dir.0 * DROP_LAUNCH_PX_S,
                vy: dir.1 * DROP_LAUNCH_PX_S,
            },
        }
    }

    /// A retraction droplet: eased `from` (indicator) -> `to` (live cursor)
    /// over [`RETRACT_LIFE_MS`].
    pub fn retract(from: (f32, f32), to: (f32, f32), start_ms: u64) -> Self {
        Self {
            x: from.0,
            y: from.1,
            start_ms,
            life_ms: RETRACT_LIFE_MS,
            kind: DropletKind::Retract { from, to },
        }
    }
}

/// Current droplet state at `now_ms`: center position + size factor (`1..0`).
/// `None` once the droplet has dissolved. Pure.
pub fn droplet_state(d: &Droplet, now_ms: u64) -> Option<((f32, f32), f32)> {
    let age = now_ms.saturating_sub(d.start_ms) as f32;
    let life = d.life_ms as f32;
    if life <= 0.0 {
        return None;
    }
    let t = age / life;
    if t >= 1.0 {
        return None;
    }
    let shrink = 1.0 - t;
    match d.kind {
        DropletKind::Fly { vx, vy } => {
            let ts = age / 1000.0;
            let k = (1.0 - (-DROP_DRAG_PER_S * ts).exp()) / DROP_DRAG_PER_S;
            Some(((d.x + vx * k, d.y + vy * k), shrink))
        }
        DropletKind::Retract { from, to } => {
            let e = t * t * (3.0 - 2.0 * t);
            Some((
                (from.0 + (to.0 - from.0) * e, from.1 + (to.1 - from.1) * e),
                shrink,
            ))
        }
    }
}

/// Unit stretch direction for a droplet (its flight/retraction axis). Pure.
pub fn droplet_direction(d: &Droplet) -> (f32, f32) {
    let (vx, vy) = match d.kind {
        DropletKind::Fly { vx, vy } => (vx, vy),
        DropletKind::Retract { from, to } => (to.0 - from.0, to.1 - from.1),
    };
    let len = (vx * vx + vy * vy).sqrt();
    if len < 1e-6 {
        (1.0, 0.0)
    } else {
        (vx / len, vy / len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_rect() -> Rect {
        Rect {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 960,
        }
    }

    #[test]
    fn projection_inside_has_no_edge() {
        let rect = unit_rect();
        let p = project_to_view(rect, 640.0, 480.0);
        assert!(p.inside);
        assert_eq!(p.edge, None);
        assert_eq!((p.anchor_x, p.anchor_y), (640.0, 480.0));
    }

    #[test]
    fn projection_single_axis_exit_picks_that_edge() {
        let rect = unit_rect();
        let left = project_to_view(rect, -50.0, 480.0);
        assert_eq!(left.edge, Some(ViewEdge::Left));
        assert_eq!((left.anchor_x, left.anchor_y), (0.0, 480.0));
        let right = project_to_view(rect, 1330.0, 480.0);
        assert_eq!(right.edge, Some(ViewEdge::Right));
        let top = project_to_view(rect, 640.0, -50.0);
        assert_eq!(top.edge, Some(ViewEdge::Top));
        let bottom = project_to_view(rect, 640.0, 1010.0);
        assert_eq!(bottom.edge, Some(ViewEdge::Bottom));
    }

    #[test]
    fn projection_diagonal_exit_pins_to_corner() {
        let rect = unit_rect();
        let tl = project_to_view(rect, -50.0, -50.0);
        assert_eq!(tl.edge, Some(ViewEdge::Corner));
        assert_eq!((tl.anchor_x, tl.anchor_y), (0.0, 0.0));
        let br = project_to_view(rect, 1330.0, 1010.0);
        assert_eq!(br.edge, Some(ViewEdge::Corner));
        assert_eq!((br.anchor_x, br.anchor_y), (1280.0, 960.0));
        let tr = project_to_view(rect, 1330.0, -50.0);
        assert_eq!(tr.edge, Some(ViewEdge::Corner));
        assert_eq!((tr.anchor_x, tr.anchor_y), (1280.0, 0.0));
        let bl = project_to_view(rect, -50.0, 1010.0);
        assert_eq!(bl.edge, Some(ViewEdge::Corner));
        assert_eq!((bl.anchor_x, bl.anchor_y), (0.0, 960.0));
    }

    #[test]
    fn projection_anchor_is_continuous_across_dominant_flip() {
        let rect = unit_rect();
        let a = project_to_view(rect, 1330.0, 1010.0);
        let b = project_to_view(rect, 1400.0, 990.0);
        let c = project_to_view(rect, 1300.0, 1200.0);
        assert_eq!((a.anchor_x, a.anchor_y), (1280.0, 960.0));
        assert_eq!((b.anchor_x, b.anchor_y), (1280.0, 960.0));
        assert_eq!((c.anchor_x, c.anchor_y), (1280.0, 960.0));
        let d = project_to_view(rect, 1300.0, 900.0);
        assert_eq!(d.edge, Some(ViewEdge::Right));
        assert_eq!((d.anchor_x, d.anchor_y), (1280.0, 900.0));
    }

    #[test]
    fn project_to_monitors_handles_multi_monitor_and_notches() {
        let left = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let right = Rect {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 720,
        };
        let monitors = [left, right];

        // Inside either monitor -> None.
        assert!(project_to_monitors(&monitors, 500.0, 500.0).is_none());
        assert!(project_to_monitors(&monitors, 2500.0, 300.0).is_none());

        // Off-screen left -> projects onto left monitor's Left edge.
        let (m, proj, dist) = project_to_monitors(&monitors, -200.0, 500.0).expect("outside");
        assert_eq!(m, left);
        assert_eq!(proj.edge, Some(ViewEdge::Left));
        assert!((dist - 200.0).abs() < 0.01);

        // In the step notch under the shorter right monitor (x=2100, y=800):
        // 80 px below `right` vs 180 px right of `left` -> projects onto `right` Bottom.
        let (m, proj, dist) = project_to_monitors(&monitors, 2100.0, 800.0).expect("notch");
        assert_eq!(m, right);
        assert_eq!(proj.edge, Some(ViewEdge::Bottom));
        assert!((dist - 80.0).abs() < 0.01);

        // Empty monitor list is safe.
        assert!(project_to_monitors(&[], 10.0, 10.0).is_none());
    }

    #[test]
    fn smooth_anchor_approaches_monotonic_without_overshoot() {
        assert_eq!(smooth_anchor(None, (1920.0, 700.0), 16.0), (1920.0, 700.0));
        assert_eq!(
            smooth_anchor(Some((10.0, 20.0)), (99.0, 99.0), 0.0),
            (10.0, 20.0)
        );
        let target = (100.0, 0.0);
        let mut cur = Some((0.0, 0.0));
        let mut prev = 0.0_f32;
        for _ in 0..200 {
            let next = smooth_anchor(cur, target, 16.0);
            assert!(next.0 >= prev && next.0 <= target.0);
            prev = next.0;
            cur = Some(next);
        }
        assert!((prev - target.0).abs() < 1.0);
    }

    #[test]
    fn out_distance_is_zero_inside_and_grows_outside() {
        let rect = unit_rect();
        assert_eq!(out_distance(rect, 640.0, 480.0), 0.0);
        assert_eq!(out_distance(rect, 1580.0, 480.0), 300.0);
        assert!((out_distance(rect, 1580.0, 1360.0) - 500.0).abs() < 0.001);
    }

    #[test]
    fn centered_segment_and_edge_ripples() {
        let ((x0, y0), (x1, y1)) = centered_segment((0.0, 0.0), (100.0, 0.0), (50.0, 0.0), 20.0);
        assert!((x0 - 30.0).abs() < 0.001 && (x1 - 70.0).abs() < 0.001);
        assert!(y0.abs() < 0.001 && y1.abs() < 0.001);

        let (a, b) = centered_segment((7.0, 7.0), (7.0, 7.0), (7.0, 7.0), 20.0);
        assert_eq!(a, b);

        let rect = Rect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        assert_eq!(
            edge_ripples(rect, (0.0, 50.0), ViewEdge::Left, 20.0).len(),
            1
        );
        let corner = edge_ripples(rect, (0.0, 0.0), ViewEdge::Corner, 40.0);
        assert_eq!(corner.len(), 2);
        assert_eq!(corner[0], ((0.0, 0.0), (40.0, 0.0)));
        assert_eq!(corner[1], ((0.0, 0.0), (0.0, 40.0)));
    }

    #[test]
    fn indicator_position_clamps_to_fixed_inner_rect_and_protects_corners() {
        let rect = unit_rect();
        let offset = INDICATOR_RADIUS_PX + INDICATOR_GAP_PX + ARROW_LEN_FAR + INDICATOR_MARGIN_PX;
        let tip_extent = INDICATOR_RADIUS_PX + INDICATOR_GAP_PX + ARROW_LEN_FAR;
        assert!((offset - 38.0).abs() < 0.001);

        let p = indicator_position(rect, (0.0, 480.0));
        assert!((p.0 - offset).abs() < 0.001 && (p.1 - 480.0).abs() < 0.001);

        // Near-corner side exit stays clear of both adjacent edges.
        let near_corner = indicator_position(rect, (0.0, 955.0));
        assert!(near_corner.0 - tip_extent >= INDICATOR_MARGIN_PX - 0.01);
        assert!(near_corner.1 + tip_extent <= 960.0 - INDICATOR_MARGIN_PX + 0.01);

        // Corner anchor stays clear of both edges.
        let br = indicator_position(rect, (1280.0, 960.0));
        assert!(br.0 + tip_extent <= 1280.0 - INDICATOR_MARGIN_PX + 0.01);
        assert!(br.1 + tip_extent <= 960.0 - INDICATOR_MARGIN_PX + 0.01);
    }

    #[test]
    fn indicator_depth_and_arrow_shape_are_monotonic() {
        let (s0, b0) = indicator_depth(0.0);
        assert!((s0 - 1.0).abs() < 0.001 && (b0 - 1.0).abs() < 0.001);
        let (sf, bf) = indicator_depth(ARROW_FAR_PX + 1000.0);
        assert!((sf - INDICATOR_DEPTH_SCALE_MIN).abs() < 0.001);
        assert!((bf - INDICATOR_DEPTH_BRIGHTNESS_MIN).abs() < 0.001);

        let near = arrow_shape(0.0);
        let far = arrow_shape(ARROW_FAR_PX + 1000.0);
        assert!((near.length - ARROW_LEN_NEAR).abs() < 0.001);
        assert!((near.base - ARROW_BASE_NEAR).abs() < 0.001);
        assert!((far.length - ARROW_LEN_FAR).abs() < 0.001);
        assert!((far.base - ARROW_BASE_FAR).abs() < 0.001);
        assert!(far.length > near.length && far.base < near.base);
    }

    #[test]
    fn appearance_scale_pops_with_overshoot_and_settles() {
        assert!(appearance_scale(0.0).abs() < 0.001);
        assert!((appearance_scale(1.0) - 1.0).abs() < 0.001);
        let mut max = 0.0_f32;
        for step in 0..=20 {
            max = max.max(appearance_scale(step as f32 / 20.0));
        }
        assert!(max > 1.0 && max < 1.3);
    }

    #[test]
    fn droplets_fly_and_retract_analytically() {
        let fly = Droplet::fly((0.0, 0.0), (1.0, 0.0), 0);
        let (pos, _) = droplet_state(&fly, DROP_LIFE_MS - 1).expect("alive");
        assert!((60.0..=100.0).contains(&pos.0), "travel={}", pos.0);
        assert!(droplet_state(&fly, DROP_LIFE_MS).is_none());

        let retract = Droplet::retract((0.0, 0.0), (100.0, 0.0), 500);
        let (mid, _) = droplet_state(&retract, 500 + RETRACT_LIFE_MS / 2).expect("mid");
        assert!((mid.0 - 50.0).abs() < 0.5);
        assert!(droplet_state(&retract, 500 + RETRACT_LIFE_MS).is_none());

        let degenerate = Droplet::retract((5.0, 5.0), (5.0, 5.0), 0);
        assert_eq!(droplet_direction(&degenerate), (1.0, 0.0));
    }

    #[test]
    fn classify_peer_offscreen_suppresses_tiny_edge_overshoots_via_hysteresis() {
        let monitors = [Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }];

        // Coming from inside: <= 8 px past top/bottom edge stays Inside clamped to edge (issue 007).
        assert_eq!(
            classify_peer_offscreen(&monitors, 500.0, -5.0, Some(true)),
            PeerScreenState::Inside { x: 500.0, y: 0.0 }
        );
        assert_eq!(
            classify_peer_offscreen(&monitors, 500.0, 1088.0, Some(true)),
            PeerScreenState::Inside {
                x: 500.0,
                y: 1080.0
            }
        );

        // Truly past OFFSCREEN_EXIT_MARGIN_PX (> 8 px) transitions to Outside.
        assert!(matches!(
            classify_peer_offscreen(&monitors, 500.0, -9.0, Some(true)),
            PeerScreenState::Outside {
                proj: ViewProjection {
                    edge: Some(ViewEdge::Top),
                    ..
                },
                ..
            }
        ));

        // Once already Outside, staying at -3 px remains Outside (no flicker),
        // and re-entering to y = 0 immediately returns Inside.
        assert!(matches!(
            classify_peer_offscreen(&monitors, 500.0, -3.0, Some(false)),
            PeerScreenState::Outside { .. }
        ));
        assert_eq!(
            classify_peer_offscreen(&monitors, 500.0, 0.0, Some(false)),
            PeerScreenState::Inside { x: 500.0, y: 0.0 }
        );

        // First-frame spawn (`was_inside == None`): within 8 px stays Inside clamped;
        // beyond 8 px starts Outside.
        assert_eq!(
            classify_peer_offscreen(&monitors, 500.0, -8.0, None),
            PeerScreenState::Inside { x: 500.0, y: 0.0 }
        );
        assert!(matches!(
            classify_peer_offscreen(&monitors, 500.0, -8.1, None),
            PeerScreenState::Outside { .. }
        ));

        // Diagonal corner Euclidean distance: (-5, -5) has dist ~7.07 <= 8 (Inside clamped to corner),
        // whereas (-6, -6) has dist ~8.49 > 8 (Outside Corner).
        assert_eq!(
            classify_peer_offscreen(&monitors, -5.0, -5.0, Some(true)),
            PeerScreenState::Inside { x: 0.0, y: 0.0 }
        );
        assert!(matches!(
            classify_peer_offscreen(&monitors, -6.0, -6.0, Some(true)),
            PeerScreenState::Outside {
                proj: ViewProjection {
                    edge: Some(ViewEdge::Corner),
                    ..
                },
                ..
            }
        ));

        // Multi-monitor notch: a point 5 px above the shorter secondary monitor
        // stays clamped to that monitor's top edge rather than popping an indicator.
        let notch_monitors = [
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Rect {
                left: -1280,
                top: 200,
                right: 0,
                bottom: 1080,
            },
        ];
        assert_eq!(
            classify_peer_offscreen(&notch_monitors, -500.0, 195.0, Some(true)),
            PeerScreenState::Inside {
                x: -500.0,
                y: 200.0
            }
        );
    }

    #[test]
    fn classify_peer_offscreen_with_layout_blocks_impossible_walls_and_allows_real_transitions() {
        let my_single = [Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }];
        let peer_single = [Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }];
        // Even a large 40 px overshoot past a hard wall where the peer has no
        // monitor clamps to the wall and stays Inside (issue 007 fundamental fix).
        assert_eq!(
            classify_peer_offscreen_with_layout(
                &my_single,
                Some(&peer_single),
                500.0,
                -40.0,
                Some(true),
            ),
            PeerScreenState::Inside { x: 500.0, y: 0.0 }
        );
        assert_eq!(
            classify_peer_offscreen_with_layout(
                &my_single,
                Some(&peer_single),
                500.0,
                1140.0,
                Some(true),
            ),
            PeerScreenState::Inside {
                x: 500.0,
                y: 1080.0
            }
        );

        // Peer has a real 2nd monitor on the right (1920..3840):
        // - Top/bottom/left remain hard walls -> clamped Inside.
        // - Moving onto the right monitor -> real Outside transition on Right edge.
        let peer_dual = [
            peer_single[0],
            Rect {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            },
        ];
        assert_eq!(
            classify_peer_offscreen_with_layout(
                &my_single,
                Some(&peer_dual),
                500.0,
                -50.0,
                Some(true),
            ),
            PeerScreenState::Inside { x: 500.0, y: 0.0 }
        );
        assert!(matches!(
            classify_peer_offscreen_with_layout(
                &my_single,
                Some(&peer_dual),
                2100.0,
                500.0,
                Some(true),
            ),
            PeerScreenState::Outside {
                proj: ViewProjection {
                    edge: Some(ViewEdge::Right),
                    ..
                },
                ..
            }
        ));
        // Overshoot above the peer's 2nd monitor clamps to y=0 (Right edge, not Corner).
        assert!(matches!(
            classify_peer_offscreen_with_layout(
                &my_single,
                Some(&peer_dual),
                2100.0,
                -40.0,
                Some(false),
            ),
            PeerScreenState::Outside {
                proj: ViewProjection {
                    edge: Some(ViewEdge::Right),
                    anchor_x: 1920.0,
                    anchor_y: 0.0,
                    ..
                },
                ..
            }
        ));

        // Unknown peer layout (None) falls back to 8 px hysteresis.
        assert!(matches!(
            classify_peer_offscreen_with_layout(&my_single, None, 500.0, -40.0, Some(true)),
            PeerScreenState::Outside {
                proj: ViewProjection {
                    edge: Some(ViewEdge::Top),
                    ..
                },
                ..
            }
        ));
    }
}
