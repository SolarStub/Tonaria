//! Membrane topology and knock detection (pure; no WinAPI).
//!
//! The membrane is the boundary surface of the overlay: the outer bounds of
//! the virtual screen plus the internal seams between adjacent monitors
//! (MASTER_PLAN §6). Segments are built from monitor rects (physical px,
//! virtual-screen coordinates): edges shared by two monitors within
//! [`SEAM_TOLERANCE_PX`] become seam segments; everything else stays outer
//! bounds (steps and corners keep per-monitor edges, §6.2). Knock detection
//! is pure geometry: a fast cursor path crossing a SEAM, or real contact
//! (within [`CONTACT_PX`]) with an outer wall (hysteresis-managed).

/// Plain monitor rect (mirrors `win::monitors::MonitorRect` without the
/// WinAPI dependency; virtual-screen physical px).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// One membrane edge segment (virtual-screen physical px).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub ax: i32,
    pub ay: i32,
    pub bx: i32,
    pub by: i32,
    /// True = internal seam between two adjacent monitors.
    pub seam: bool,
}

/// Shared-edge matching tolerance (px, MASTER_PLAN §6.2).
pub const SEAM_TOLERANCE_PX: i32 = 2;

/// Outer-wall contact threshold (px, user spec round 4): an outer border
/// knocks only on REAL touch (cursor within this distance of the segment),
/// not from a 14 px approach zone — the old zone made edge grinding and
/// phantom knocks. Seams keep the path-crossing trigger instead.
pub const CONTACT_PX: f32 = 2.0;

/// Hysteresis re-arm distance (px, user spec round 6): after a contact knock
/// on an outer edge line, that line is blocked until the cursor moves at
/// least this far INSIDE it — edge grinding disappears completely. Raised
/// 5 -> 10 so micro-jitter when pressed against the 0 boundary (top/left)
/// cannot re-arm (and over-brighten) faster than on the right/bottom walls.
pub const HYSTERESIS_INWARD_PX: f32 = 10.0;

/// Subdivision target (px, user spec round 5): membrane segments longer than
/// this are split into roughly equal sub-segments so a knock wave's gradient
/// along the edge is ABSOLUTELY smooth (a thin glassy sheen, no "bricks").
/// 4 px keeps sub-segment spacing below the halo width so adjacent lit
/// sub-segments overlap into a continuous glow.
pub const SUBDIVIDE_TARGET_PX: i32 = 4;

/// An outer edge line, keyed for hysteresis: `(vertical, fixed)`. A vertical
/// line is `x = fixed`; a horizontal line is `y = fixed`. Sub-segments of the
/// same wall share the same key, so hysteresis is per WALL, not per
/// sub-segment (sliding along a wall cannot re-trigger it).
pub type EdgeLine = (bool, i32);

/// Which trigger produced a knock (stage 5.1 round 4; the LMB press arm was
/// REMOVED in user spec round 8 — waves come only from physical motion into
/// the boundary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnockKind {
    /// The cursor path crossed a segment (seams; requires movement).
    Crossing,
    /// Real contact (<= [`CONTACT_PX`]) with an outer wall (no speed gate;
    /// hysteresis-managed).
    Contact,
}

/// A detected membrane knock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KnockHit {
    /// Index of the struck segment.
    pub segment: usize,
    /// Impact point (virtual-screen physical px).
    pub x: i32,
    pub y: i32,
    /// Mean PERPENDICULAR approach speed (px/s) over the cursor window
    /// (user spec round 7); the app maps it to the wire impulse and the
    /// hybrid wave radius.
    pub speed_px_s: f32,
    /// Which trigger fired (drives hysteresis: only [`KnockKind::Contact`]
    /// blocks the edge line).
    pub kind: KnockKind,
}

/// The outer edge line of a segment (for hysteresis), or `None` for seams /
/// degenerate segments. Vertical segments key on x, horizontal on y.
pub fn edge_line(seg: &Segment) -> Option<EdgeLine> {
    if seg.seam {
        return None;
    }
    if seg.ax == seg.bx {
        Some((true, seg.ax))
    } else if seg.ay == seg.by {
        Some((false, seg.ay))
    } else {
        None
    }
}

/// One monitor edge during construction.
#[derive(Debug, Clone, Copy)]
struct Edge {
    monitor: usize,
    vertical: bool,
    /// x for vertical edges, y for horizontal ones.
    fixed: i32,
    /// Interval along the edge (top/bottom or left/right).
    start: i32,
    end: i32,
}

/// Build the membrane segments from monitor rects.
///
/// Collinear overlapping edges of different monitors (within tolerance)
/// become seam segments over their overlap; every remaining edge piece is an
/// outer-bound segment. Interval subtraction (instead of whole-edge
/// consumption) handles T-junctions where one edge is shared with two
/// neighbors.
pub fn build(rects: &[Rect]) -> Vec<Segment> {
    let mut edges: Vec<Edge> = Vec::new();
    for (index, rect) in rects.iter().enumerate() {
        if rect.right <= rect.left || rect.bottom <= rect.top {
            continue; // degenerate rect: skip
        }
        edges.push(Edge {
            monitor: index,
            vertical: true,
            fixed: rect.left,
            start: rect.top,
            end: rect.bottom,
        });
        edges.push(Edge {
            monitor: index,
            vertical: true,
            fixed: rect.right,
            start: rect.top,
            end: rect.bottom,
        });
        edges.push(Edge {
            monitor: index,
            vertical: false,
            fixed: rect.top,
            start: rect.left,
            end: rect.right,
        });
        edges.push(Edge {
            monitor: index,
            vertical: false,
            fixed: rect.bottom,
            start: rect.left,
            end: rect.right,
        });
    }

    // Overlaps recorded per edge (for outer-piece subtraction) and the seam
    // segments themselves (deduplicated: a pair is discovered once per edge
    // direction).
    let mut overlaps: Vec<(usize, i32, i32)> = Vec::new();
    let mut seams: Vec<Segment> = Vec::new();
    for first in 0..edges.len() {
        for second in first + 1..edges.len() {
            let (a, b) = (edges[first], edges[second]);
            if a.monitor == b.monitor || a.vertical != b.vertical {
                continue;
            }
            if (a.fixed - b.fixed).abs() > SEAM_TOLERANCE_PX {
                continue;
            }
            let lo = a.start.max(b.start);
            let hi = a.end.min(b.end);
            if hi - lo <= 0 {
                continue; // corner-only touch: not a seam
            }
            overlaps.push((first, lo, hi));
            overlaps.push((second, lo, hi));
            let seam = segment_for(&a, lo, hi, true);
            if !seams.contains(&seam) {
                seams.push(seam);
            }
        }
    }

    // Outer pieces: each edge minus the intervals covered by seams.
    let mut outer: Vec<Segment> = Vec::new();
    for (index, edge) in edges.iter().enumerate() {
        let mut pieces: Vec<(i32, i32)> = overlaps
            .iter()
            .filter(|(owner, _, _)| *owner == index)
            .map(|(_, lo, hi)| (*lo, *hi))
            .collect();
        pieces.sort();
        let mut cursor = edge.start;
        for (lo, hi) in pieces {
            if lo > cursor {
                outer.push(segment_for(edge, cursor, lo, false));
            }
            cursor = cursor.max(hi);
        }
        if cursor < edge.end {
            outer.push(segment_for(edge, cursor, edge.end, false));
        }
    }
    seams.extend(outer);
    seams
}

fn segment_for(edge: &Edge, lo: i32, hi: i32, seam: bool) -> Segment {
    if edge.vertical {
        Segment {
            ax: edge.fixed,
            ay: lo,
            bx: edge.fixed,
            by: hi,
            seam,
        }
    } else {
        Segment {
            ax: lo,
            ay: edge.fixed,
            bx: hi,
            by: edge.fixed,
            seam,
        }
    }
}

/// Subdivision (user spec round 4, 2026-12-22): split segments longer than
/// `target_px` into chains of roughly equal sub-segments, preserving each
/// piece's `seam` flag and the endpoint connectivity of the Dijkstra wave
/// graph. Adjacent sub-segments share an endpoint EXACTLY (same rounded
/// split point), and the original endpoints are preserved, so corner/seam
/// endpoints still coincide with neighbouring segments within tolerance —
/// the wave propagates through corners unchanged, but lights a LOCAL arc
/// (within its radius) instead of a whole wall. Pure.
pub fn subdivide(segments: &[Segment], target_px: i32) -> Vec<Segment> {
    let target = target_px.max(1) as f32;
    let mut out: Vec<Segment> = Vec::with_capacity(segments.len() * 2);
    for seg in segments {
        let dx = (seg.bx - seg.ax) as f32;
        let dy = (seg.by - seg.ay) as f32;
        let len = dx.hypot(dy);
        let pieces = ((len / target).ceil() as usize).max(1);
        if pieces <= 1 {
            out.push(*seg);
            continue;
        }
        for i in 0..pieces {
            let t0 = i as f32 / pieces as f32;
            let t1 = (i + 1) as f32 / pieces as f32;
            out.push(Segment {
                ax: (seg.ax as f32 + dx * t0).round() as i32,
                ay: (seg.ay as f32 + dy * t0).round() as i32,
                bx: (seg.ax as f32 + dx * t1).round() as i32,
                by: (seg.ay as f32 + dy * t1).round() as i32,
                seam: seg.seam,
            });
        }
    }
    out
}

/// Index of the membrane segment (outer wall OR internal seam) nearest to a
/// point, and its distance (px). Used for peer `KNOCK` placement so a peer
/// knocking their own outer wall where the receiver has an internal monitor
/// seam still triggers the knock on that seam, while distant off-screen walls
/// or interior points remain filtered by distance (issues 007 + 009). Pure.
pub fn nearest_segment(segments: &[Segment], x: i32, y: i32) -> Option<(usize, f32)> {
    segments
        .iter()
        .enumerate()
        .map(|(index, seg)| {
            (
                index,
                point_segment_distance(seg, x as f32, y as f32),
                seg.seam,
            )
        })
        .min_by(|left, right| {
            left.1
                .partial_cmp(&right.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.2.cmp(&right.2))
        })
        .map(|(index, dist, _)| (index, dist))
}

/// Detect a true monitor-side crossing (`prev` -> `curr`) across an internal
/// seam (`seg.seam == true`), returning the crossed segment and intersection
/// point. Uses Windows half-open monitor ownership (`coord < seam` vs
/// `coord >= seam`) so slow 1-px crossings fire exactly once and touching a
/// seam without switching sides never fires (issue 009). Pure.
pub fn detect_seam_crossing(
    segments: &[Segment],
    prev: (i32, i32),
    curr: (i32, i32),
) -> Option<(Segment, (i32, i32))> {
    if prev == curr {
        return None;
    }
    let mut crossing: Option<(f32, Segment, (i32, i32))> = None;
    for &seg in segments {
        if !seg.seam {
            continue;
        }
        let hit = if seg.ax == seg.bx {
            // Vertical seam at x = sx, spanning y in [min_y, max_y].
            let sx = seg.ax;
            let side0 = prev.0 < sx;
            let side1 = curr.0 < sx;
            if side0 == side1 {
                None
            } else {
                let dx = (curr.0 - prev.0) as f32;
                let t = (sx - prev.0) as f32 / dx;
                let y = prev.1 as f32 + (curr.1 - prev.1) as f32 * t;
                let min_y = seg.ay.min(seg.by) as f32;
                let max_y = seg.ay.max(seg.by) as f32;
                (y >= min_y && y <= max_y).then_some((t, (sx, y.round() as i32)))
            }
        } else if seg.ay == seg.by {
            // Horizontal seam at y = sy, spanning x in [min_x, max_x].
            let sy = seg.ay;
            let side0 = prev.1 < sy;
            let side1 = curr.1 < sy;
            if side0 == side1 {
                None
            } else {
                let dy = (curr.1 - prev.1) as f32;
                let t = (sy - prev.1) as f32 / dy;
                let x = prev.0 as f32 + (curr.0 - prev.0) as f32 * t;
                let min_x = seg.ax.min(seg.bx) as f32;
                let max_x = seg.ax.max(seg.bx) as f32;
                (x >= min_x && x <= max_x).then_some((t, (x.round() as i32, sy)))
            }
        } else {
            None
        };
        if let Some((t, pt)) = hit {
            if crossing.is_none_or(|(best_t, _, _)| t < best_t) {
                crossing = Some((t, seg, pt));
            }
        }
    }
    crossing.map(|(_, seg, pt)| (seg, pt))
}

/// Distance from a scene point to a segment (px).
pub fn point_segment_distance(seg: &Segment, x: f32, y: f32) -> f32 {
    let (cx, cy) = closest_point(seg, x, y);
    ((x - cx).powi(2) + (y - cy).powi(2)).sqrt()
}

/// Closest point on a segment to a scene point.
pub fn closest_point(seg: &Segment, x: f32, y: f32) -> (f32, f32) {
    let ax = seg.ax as f32;
    let ay = seg.ay as f32;
    let bx = seg.bx as f32;
    let by = seg.by as f32;
    let dx = bx - ax;
    let dy = by - ay;
    let length_sq = dx * dx + dy * dy;
    if length_sq < 1e-6 {
        return (ax, ay);
    }
    let t = (((x - ax) * dx + (y - ay) * dy) / length_sq).clamp(0.0, 1.0);
    (ax + t * dx, ay + t * dy)
}

/// The PERPENDICULAR (normal) component of the mean window speeds for a
/// segment: a vertical segment (x = const) approaches along x, a horizontal
/// one along y; seams/degenerate segments fall back to the stronger axis.
/// The struck wall's sliding component is ignored (user spec round 7). Pure.
fn perp_speed(seg: &Segment, mean_speeds: (f32, f32)) -> f32 {
    if seg.ax == seg.bx {
        mean_speeds.0
    } else if seg.ay == seg.by {
        mean_speeds.1
    } else {
        mean_speeds.0.max(mean_speeds.1)
    }
}

/// Detect a membrane knock from a cursor path (`prev` -> `curr`), the MEAN
/// approach speeds over the cursor window (`(x-axis, y-axis)`, user spec
/// round 7), and the set of hysteresis-blocked outer edge lines.
///
/// Triggers (user spec round 4, 2026-12-22; press arm REMOVED in round 8):
/// - (a) crossing: the path crosses a SEAM while moving (>= min speed). The
///   arm considers seam segments ONLY — an outer wall cannot be crossed
///   geometrically (the cursor stays inside the virtual screen), and letting
///   the inclusive endpoint test run over outer walls made a fast path merely
///   grazing a wall endpoint fire a Crossing knock, re-opening edge grinding
///   and bypassing hysteresis (QA MAJOR fix round). Outer walls are handled
///   exclusively by the contact arm below.
/// - (b) contact: an outer wall (not a seam) knocks only on REAL touch — the
///   cursor within [`CONTACT_PX`] of the segment — skipping edge lines in
///   `blocked` (hysteresis). No speed gate (a touch is the gesture); the app
///   manages the hysteresis so edge grinding disappears.
///
/// `speed_px_s` on the hit is the MEAN perpendicular approach speed for the
/// struck segment (the app computes the per-axis window means).
pub fn detect_knock(
    segments: &[Segment],
    prev: (i32, i32),
    curr: (i32, i32),
    min_speed_px_s: f32,
    mean_speeds: (f32, f32),
    blocked: &[EdgeLine],
) -> Option<KnockHit> {
    // Movement gate: the stronger axis means the cursor is genuinely moving
    // (the gate only arms the crossing arm; contact is a gesture).
    let moving = mean_speeds.0.max(mean_speeds.1) >= min_speed_px_s;

    // (a) Path crossing: the strongest signal; nearest along the path wins.
    // SEAMS ONLY — outer walls are contact-managed (see the arm doc above).
    if moving {
        let mut crossing: Option<(f32, usize, (i32, i32))> = None;
        for (index, seg) in segments.iter().enumerate() {
            if !seg.seam {
                continue; // outer walls never cross; contact arm owns them
            }
            if let Some((t, x, y)) = path_crossing(prev, curr, seg) {
                if crossing.is_none_or(|(best_t, _, _)| t < best_t) {
                    crossing = Some((t, index, (x, y)));
                }
            }
        }
        if let Some((_, index, (x, y))) = crossing {
            return Some(KnockHit {
                segment: index,
                x,
                y,
                speed_px_s: perp_speed(&segments[index], mean_speeds),
                kind: KnockKind::Crossing,
            });
        }
    }

    // (b) Outer-wall contact: real touch (<= CONTACT_PX), skipping
    // hysteresis-blocked edge lines. Nearest contact wins.
    let mut contact: Option<(f32, usize, (i32, i32))> = None;
    for (index, seg) in segments.iter().enumerate() {
        if seg.seam {
            continue; // seams use crossing, not contact
        }
        if let Some(line) = edge_line(seg) {
            if blocked.contains(&line) {
                continue; // hysteresis: this wall is re-arming
            }
        }
        let (cx, cy) = closest_point(seg, curr.0 as f32, curr.1 as f32);
        let dist = ((curr.0 as f32 - cx).powi(2) + (curr.1 as f32 - cy).powi(2)).sqrt();
        if dist <= CONTACT_PX && contact.is_none_or(|(best_dist, _, _)| dist < best_dist) {
            contact = Some((dist, index, (cx.round() as i32, cy.round() as i32)));
        }
    }
    if let Some((_, index, (x, y))) = contact {
        return Some(KnockHit {
            segment: index,
            x,
            y,
            speed_px_s: perp_speed(&segments[index], mean_speeds),
            kind: KnockKind::Contact,
        });
    }

    None
}

/// Inward unit normal of a segment: the perpendicular pointing toward
/// `toward` (the virtual-screen interior side for outer edges). Stage 5.1
/// sparks fan around it, strictly inside the screen (user spec).
pub fn inward_normal(seg: &Segment, toward: (f32, f32)) -> (f32, f32) {
    let dx = (seg.bx - seg.ax) as f32;
    let dy = (seg.by - seg.ay) as f32;
    let len = dx.hypot(dy);
    if len < 1e-6 {
        return (0.0, -1.0);
    }
    // Two candidate perpendiculars; pick the one facing `toward`.
    let n1 = (-dy / len, dx / len);
    let mid_x = ((seg.ax + seg.bx) / 2) as f32;
    let mid_y = ((seg.ay + seg.by) / 2) as f32;
    let dot = (toward.0 - mid_x) * n1.0 + (toward.1 - mid_y) * n1.1;
    if dot >= 0.0 {
        n1
    } else {
        (-n1.0, -n1.1)
    }
}

/// Total-order wrapper for `f32` (binary-heap keys): `f32` is not `Ord`, so
/// the Dijkstra min-heap wraps distances in this. Module-private.
#[derive(Debug, Clone, Copy)]
struct F32Ord(f32);
impl PartialEq for F32Ord {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for F32Ord {}
impl Ord for F32Ord {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0
            .partial_cmp(&other.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    }
}
impl PartialOrd for F32Ord {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Perimeter distance (px) from a knock point to each segment, measured
/// along the membrane graph (stage 5.1 hybrid wave radius: the wave is a
/// finite arc around the impact, user spec 2026-12-22). Pure Dijkstra over
/// the endpoint graph: endpoints deduplicated within [`SEAM_TOLERANCE_PX`],
/// every segment an edge of its length, and the source segment additionally
/// split at the hit point. Result: distance to each segment's nearest
/// endpoint; `f32::INFINITY` for disconnected segments; the struck segment
/// gets 0 (the wave starts at the impact point).
pub fn perimeter_distances(segments: &[Segment], source: usize, hit: (i32, i32)) -> Vec<f32> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let n = segments.len();
    let mut dist = vec![f32::INFINITY; n];
    if n == 0 || source >= n {
        return dist;
    }

    // Keep outer-wall waves strictly on outer walls and seam waves strictly
    // on internal seams: knocking an outer wall near a monitor junction must
    // wrap around the outer screen perimeter without bleeding into internal
    // transitions, while a peer knocking their own wall that maps onto our
    // internal seam stays along that seam (issue 009).
    let source_is_seam = segments[source].seam;

    // Unique endpoint nodes (exact coordinate keys, O(1) dedup — adjacent
    // sub-segments and corners share endpoints exactly, so the wave graph
    // stays connected; this keeps thousands of ~4 px segments fast).
    let mut nodes: Vec<(i32, i32)> = Vec::new();
    let mut node_index: std::collections::HashMap<(i32, i32), usize> =
        std::collections::HashMap::new();
    let mut ends: Vec<Option<(usize, usize)>> = Vec::with_capacity(n);
    let mut edges: Vec<(usize, usize, f32)> = Vec::with_capacity(n * 2 + 2);
    let hit_node = {
        let mut node_of = |x: i32, y: i32| -> usize {
            if let Some(&index) = node_index.get(&(x, y)) {
                return index;
            }
            let index = nodes.len();
            nodes.push((x, y));
            node_index.insert((x, y), index);
            index
        };
        let hn = node_of(hit.0, hit.1);
        for (index, seg) in segments.iter().enumerate() {
            if seg.seam != source_is_seam {
                ends.push(None);
                continue;
            }
            let a = node_of(seg.ax, seg.ay);
            let b = node_of(seg.bx, seg.by);
            let len = ((seg.bx - seg.ax) as f32).hypot((seg.by - seg.ay) as f32);
            ends.push(Some((a, b)));
            edges.push((a, b, len));
            if index == source {
                // Split the source segment at the hit point.
                let d_hit_a = ((hit.0 - seg.ax) as f32).hypot((hit.1 - seg.ay) as f32);
                let d_hit_b = ((hit.0 - seg.bx) as f32).hypot((hit.1 - seg.by) as f32);
                edges.push((hn, a, d_hit_a));
                edges.push((hn, b, d_hit_b));
            }
        }
        hn
    };
    let node_count = nodes.len();

    // Adjacency list.
    let mut adj: Vec<Vec<(usize, f32)>> = vec![Vec::new(); node_count];
    for (a, b, len) in edges {
        adj[a].push((b, len));
        adj[b].push((a, len));
    }

    // Binary-heap Dijkstra from the hit node: O(E log V) — fast even for
    // thousands of subdivided segments (the old O(V^2) scan was the
    // bottleneck at ~4 px subdivision).
    let mut node_dist = vec![f32::INFINITY; node_count];
    node_dist[hit_node] = 0.0;
    let mut heap = BinaryHeap::new();
    heap.push(Reverse((F32Ord(0.0), hit_node)));
    while let Some(Reverse((F32Ord(d), current))) = heap.pop() {
        if d > node_dist[current] {
            continue; // stale heap entry
        }
        for &(next, len) in &adj[current] {
            let candidate = d + len;
            if candidate < node_dist[next] {
                node_dist[next] = candidate;
                heap.push(Reverse((F32Ord(candidate), next)));
            }
        }
    }

    for (index, pair) in ends.iter().enumerate() {
        if let Some((a, b)) = *pair {
            dist[index] = node_dist[a].min(node_dist[b]);
        }
    }
    // The hit point lies ON the source segment: the wave starts there, so
    // the struck segment's distance is zero (not the distance to its
    // nearest endpoint — that distortion made the wave skip its own impact
    // point, live-demo feedback 2026-12-22).
    dist[source] = 0.0;
    dist
}

/// Crossing of the cursor path (`p0` -> `p1`) with a membrane segment;
/// returns (t along the path in 0..1, impact point). Proper crossings only
/// (parallel/collinear paths: `None`).
fn path_crossing(p0: (i32, i32), p1: (i32, i32), seg: &Segment) -> Option<(f32, i32, i32)> {
    let x1 = p0.0 as f32;
    let y1 = p0.1 as f32;
    let rx = (p1.0 - p0.0) as f32;
    let ry = (p1.1 - p0.1) as f32;
    let sx = (seg.bx - seg.ax) as f32;
    let sy = (seg.by - seg.ay) as f32;
    let denom = rx * sy - ry * sx;
    if denom.abs() < 1e-6 {
        return None;
    }
    let qx = (seg.ax - p0.0) as f32;
    let qy = (seg.ay - p0.1) as f32;
    let t = (qx * sy - qy * sx) / denom;
    let u = (qx * ry - qy * rx) / denom;
    if !(0.0..=1.0).contains(&t) || !(0.0..=1.0).contains(&u) {
        return None;
    }
    Some((
        t,
        (x1 + t * rx).round() as i32,
        (y1 + t * ry).round() as i32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn single_monitor_is_four_outer_segments() {
        let segments = build(&[rect(0, 0, 1000, 500)]);
        assert_eq!(segments.len(), 4);
        assert!(segments.iter().all(|seg| !seg.seam));
    }

    #[test]
    fn side_by_side_monitors_share_one_seam() {
        let segments = build(&[rect(0, 0, 1000, 1000), rect(1000, 0, 2000, 1000)]);
        let seams: Vec<&Segment> = segments.iter().filter(|seg| seg.seam).collect();
        assert_eq!(seams.len(), 1);
        let seam = seams[0];
        assert_eq!((seam.ax, seam.ay, seam.bx, seam.by), (1000, 0, 1000, 1000));
        // The other six monitor edges stay outer.
        assert_eq!(segments.len(), 7);
    }

    #[test]
    fn stacked_monitors_of_different_widths_keep_the_step() {
        // A on top (narrow), B below (wide): the seam covers only A's width;
        // B's remaining top edge stays outer (the step corner, §6.2).
        let segments = build(&[rect(0, 0, 1000, 500), rect(0, 500, 2000, 1000)]);
        let seams: Vec<&Segment> = segments.iter().filter(|seg| seg.seam).collect();
        assert_eq!(seams.len(), 1);
        assert_eq!(
            (seams[0].ax, seams[0].ay, seams[0].bx, seams[0].by),
            (0, 500, 1000, 500)
        );
        assert!(segments
            .iter()
            .any(|seg| !seg.seam && seg.ay == 500 && seg.ax == 1000));
    }

    #[test]
    fn t_junction_edge_shared_with_two_neighbors() {
        // A on top spanning both B and C below: A's bottom edge is shared
        // with two seams (interval subtraction, no whole-edge consumption),
        // and B/C share their vertical edge too — three seams total.
        let segments = build(&[
            rect(0, 0, 2000, 1000),
            rect(0, 1000, 1000, 2000),
            rect(1000, 1000, 2000, 2000),
        ]);
        let seams: Vec<&Segment> = segments.iter().filter(|seg| seg.seam).collect();
        assert_eq!(seams.len(), 3);
        // No outer piece may linger along y=1000 between the seams.
        assert!(!segments.iter().any(|seg| !seg.seam
            && seg.ay == 1000
            && seg.by == 1000
            && seg.ax < 2000
            && seg.bx > 0));
    }

    #[test]
    fn corner_only_touch_is_not_a_seam() {
        // Diagonal monitors touch at a single corner: no shared edge.
        let segments = build(&[rect(0, 0, 1000, 1000), rect(1000, 1000, 2000, 2000)]);
        assert!(segments.iter().all(|seg| !seg.seam));
        assert_eq!(segments.len(), 8);
    }

    #[test]
    fn seam_tolerance_absorbs_small_offsets() {
        // 1 px offset is within SEAM_TOLERANCE_PX: still one seam.
        let segments = build(&[rect(0, 0, 1000, 1000), rect(1001, 0, 2000, 1000)]);
        assert_eq!(segments.iter().filter(|seg| seg.seam).count(), 1);
        // 5 px offset is beyond tolerance: no seam.
        let segments = build(&[rect(0, 0, 1000, 1000), rect(1005, 0, 2000, 1000)]);
        assert!(segments.iter().all(|seg| !seg.seam));
    }

    #[test]
    fn empty_and_degenerate_topology_is_safe() {
        assert!(build(&[]).is_empty());
        assert!(build(&[rect(100, 100, 50, 50)]).is_empty()); // inverted rect
    }

    #[test]
    fn nearest_segment_picks_the_closest() {
        let segments = vec![
            Segment {
                ax: 0,
                ay: 0,
                bx: 0,
                by: 100,
                seam: false,
            },
            Segment {
                ax: 200,
                ay: 0,
                bx: 200,
                by: 100,
                seam: false,
            },
        ];
        let (index, distance) = nearest_segment(&segments, 5, 50).expect("hit");
        assert_eq!(index, 0);
        assert!(distance < 6.0);
        assert_eq!(nearest_segment(&[], 0, 0), None);
    }

    #[test]
    fn crossing_path_knocks_the_struck_segment() {
        let seam = Segment {
            ax: 100,
            ay: 0,
            bx: 100,
            by: 100,
            seam: true,
        };
        // Mean perpendicular (x-axis) speed 1000 px/s >= 350: the path
        // crossing wins; the hit reports the segment-normal component.
        let hit =
            detect_knock(&[seam], (50, 50), (150, 50), 350.0, (1000.0, 0.0), &[]).expect("knock");
        assert_eq!(hit.segment, 0);
        assert_eq!((hit.x, hit.y), (100, 50));
        assert_eq!(hit.speed_px_s, 1000.0);
        assert_eq!(hit.kind, KnockKind::Crossing);
    }

    #[test]
    fn slow_motion_never_knocks() {
        let seam = Segment {
            ax: 100,
            ay: 0,
            bx: 100,
            by: 100,
            seam: true,
        };
        // Mean speed 100 px/s < 350 threshold: no crossing; the cursor ends
        // 10 px from the seam (outside contact) -> no knock.
        assert!(detect_knock(&[seam], (90, 50), (110, 50), 350.0, (100.0, 0.0), &[]).is_none());
        // A crossing path with zero window speed: the movement arm is off and
        // the cursor ends 50 px from the seam (no contact) -> no knock.
        assert!(detect_knock(&[seam], (50, 50), (150, 50), 350.0, (0.0, 0.0), &[]).is_none());
        // Stationary cursor far from the seam: no knock.
        assert!(detect_knock(&[seam], (50, 50), (50, 50), 350.0, (0.0, 0.0), &[]).is_none());
    }

    #[test]
    fn contact_knocks_outer_wall_within_2px_only() {
        let wall = Segment {
            ax: 100,
            ay: 0,
            bx: 100,
            by: 100,
            seam: false,
        };
        // Real touch (1 px from the wall): contact knock, no speed needed.
        let hit =
            detect_knock(&[wall], (99, 50), (99, 50), 350.0, (0.0, 0.0), &[]).expect("contact");
        assert_eq!(hit.segment, 0);
        assert_eq!(hit.x, 100);
        assert_eq!(hit.kind, KnockKind::Contact);
        // 3 px away: outside the contact threshold -> no knock.
        assert!(detect_knock(&[wall], (97, 50), (97, 50), 350.0, (0.0, 0.0), &[]).is_none());
        // Seams never use contact (crossing only): a seam 1 px away is quiet.
        let seam = Segment {
            ax: 100,
            ay: 0,
            bx: 100,
            by: 100,
            seam: true,
        };
        assert!(detect_knock(&[seam], (99, 50), (99, 50), 350.0, (0.0, 0.0), &[]).is_none());
    }

    #[test]
    fn contact_skips_hysteresis_blocked_lines() {
        let wall = Segment {
            ax: 100,
            ay: 0,
            bx: 100,
            by: 100,
            seam: false,
        };
        // Contact at 1 px knocks when the edge line is free...
        let hit =
            detect_knock(&[wall], (99, 50), (99, 50), 350.0, (0.0, 0.0), &[]).expect("contact");
        assert_eq!(hit.kind, KnockKind::Contact);
        // ...but is skipped while that wall's edge line (vertical x=100) is
        // hysteresis-blocked (the cursor has not moved 10 px inward yet).
        let blocked = [(true, 100)];
        assert!(detect_knock(&[wall], (99, 50), (99, 50), 350.0, (0.0, 0.0), &blocked).is_none());
    }

    #[test]
    fn hit_speed_is_the_wall_normal_component_only() {
        // User spec round 7: sliding along a wall does not count — the hit
        // reports the mean speed strictly perpendicular to the struck segment.
        let vwall = Segment {
            ax: 100,
            ay: 0,
            bx: 100,
            by: 100,
            seam: false,
        };
        let hwall = Segment {
            ax: 0,
            ay: 100,
            bx: 100,
            by: 100,
            seam: false,
        };
        // Vertical wall: contact at 1 px; only the x-axis mean counts even
        // though the y-axis mean (sliding) is stronger.
        let hit = detect_knock(&[vwall], (99, 50), (99, 50), 350.0, (400.0, 900.0), &[])
            .expect("contact");
        assert_eq!(hit.speed_px_s, 400.0);
        // Horizontal wall: the y-axis mean counts, x-axis sliding ignored.
        let hit = detect_knock(&[hwall], (50, 99), (50, 99), 350.0, (900.0, 400.0), &[])
            .expect("contact");
        assert_eq!(hit.speed_px_s, 400.0);
    }

    #[test]
    fn perimeter_distances_follow_the_graph_from_the_hit() {
        // Three collinear segments: A(0..10), B(10..20), C(20..30) on y=0.
        let segs = [
            Segment {
                ax: 0,
                ay: 0,
                bx: 10,
                by: 0,
                seam: false,
            },
            Segment {
                ax: 10,
                ay: 0,
                bx: 20,
                by: 0,
                seam: false,
            },
            Segment {
                ax: 20,
                ay: 0,
                bx: 30,
                by: 0,
                seam: false,
            },
        ];
        // Hit near the A-end of segment 0: the struck segment is zero (the
        // wave starts at the hit); distances grow along the chain.
        let d = perimeter_distances(&segs, 0, (2, 0));
        assert_eq!(d[0], 0.0, "struck segment starts at the hit");
        assert!((d[1] - 8.0).abs() < 1.0, "B near end: {}", d[1]);
        assert!((d[2] - 18.0).abs() < 1.0, "C near end: {}", d[2]);
        // Hit near the B-end of segment 0: the chain runs the other way.
        // The hit (9,0) lies within SEAM_TOLERANCE_PX of the (10,0) end and
        // dedups into it, so B's distance collapses to ~0 (tolerance
        // semantics) — assert the bounded range, not an exact value.
        let d = perimeter_distances(&segs, 0, (9, 0));
        assert_eq!(d[0], 0.0, "struck segment: {}", d[0]);
        assert!(d[1] <= 2.5, "B via near end: {}", d[1]);
        assert!(d[2] <= 12.5, "C: {}", d[2]);
        // Disconnected segment stays unreachable.
        let isolated = [
            segs[0],
            Segment {
                ax: 100,
                ay: 100,
                bx: 110,
                by: 100,
                seam: false,
            },
        ];
        let d = perimeter_distances(&isolated, 0, (5, 0));
        assert!(d[1].is_infinite());
        // Out-of-range source: all unreachable, no panic.
        let d = perimeter_distances(&segs, 99, (5, 0));
        assert!(d.iter().all(|v| v.is_infinite()));
    }

    #[test]
    fn crossing_wins_over_contact_and_nearest_segment_wins_among_candidates() {
        // Two seams; a fast path crosses the nearer one first.
        let segments = vec![
            Segment {
                ax: 100,
                ay: 0,
                bx: 100,
                by: 100,
                seam: true,
            },
            Segment {
                ax: 150,
                ay: 0,
                bx: 150,
                by: 100,
                seam: true,
            },
        ];
        let hit =
            detect_knock(&segments, (50, 50), (200, 50), 350.0, (1000.0, 0.0), &[]).expect("knock");
        assert_eq!(hit.segment, 0); // the first seam along the path
        assert_eq!(hit.x, 100);
        assert_eq!(hit.kind, KnockKind::Crossing);
    }

    #[test]
    fn subdivide_splits_long_segments_and_preserves_connectivity() {
        // A 100 px segment at target 36 -> 3 roughly equal sub-segments.
        let seg = Segment {
            ax: 0,
            ay: 0,
            bx: 100,
            by: 0,
            seam: false,
        };
        let parts = subdivide(&[seg], 36);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|s| !s.seam));
        // Original ends preserved; adjacent sub-segments share an endpoint
        // EXACTLY (graph connectivity intact).
        assert_eq!((parts[0].ax, parts[0].ay), (0, 0));
        assert_eq!((parts[0].bx, parts[0].by), (parts[1].ax, parts[1].ay));
        assert_eq!((parts[1].bx, parts[1].by), (parts[2].ax, parts[2].ay));
        assert_eq!((parts[2].bx, parts[2].by), (100, 0));
        // Short segments (<= target) pass through unchanged.
        let short = Segment {
            ax: 0,
            ay: 0,
            bx: 10,
            by: 0,
            seam: false,
        };
        assert_eq!(subdivide(&[short], 36), vec![short]);
        // Connectivity preserved through the chain: a hit on the first
        // sub-segment reaches every other sub-segment (all finite).
        let chain = subdivide(
            &[
                Segment {
                    ax: 0,
                    ay: 0,
                    bx: 100,
                    by: 0,
                    seam: false,
                },
                Segment {
                    ax: 100,
                    ay: 0,
                    bx: 200,
                    by: 0,
                    seam: false,
                },
            ],
            36,
        );
        let d = perimeter_distances(&chain, 0, (0, 0));
        assert_eq!(d[0], 0.0);
        assert!(d.iter().all(|v| v.is_finite()), "chain stays connected");
    }

    #[test]
    fn closest_point_clamps_to_segment_ends() {
        let seg = Segment {
            ax: 0,
            ay: 0,
            bx: 100,
            by: 0,
            seam: false,
        };
        assert_eq!(closest_point(&seg, -50.0, 30.0), (0.0, 0.0));
        assert_eq!(closest_point(&seg, 150.0, 30.0), (100.0, 0.0));
        assert_eq!(closest_point(&seg, 50.0, 30.0), (50.0, 0.0));
        // Degenerate (zero-length) segment returns its anchor.
        let point = Segment {
            ax: 7,
            ay: 9,
            bx: 7,
            by: 9,
            seam: false,
        };
        assert_eq!(closest_point(&point, 0.0, 0.0), (7.0, 9.0));
    }

    /// QA MAJOR regression (fix round): the crossing arm considers SEAMS
    /// only. A fast path merely grazing an OUTER-wall endpoint (edge grinding
    /// along the boundary) must never fire a Crossing knock — outer walls are
    /// contact-managed, so whatever fires here is Contact (or nothing), never
    /// Crossing.
    #[test]
    fn fast_path_grazing_an_outer_wall_never_crosses() {
        // Single monitor: 4 outer segments, no seams.
        let segments = build(&[rect(0, 0, 1000, 500)]);
        assert!(segments.iter().all(|seg| !seg.seam));
        // Fast drag along the top wall (y=0): mean x speed far above the
        // gate, path endpoint lands ON the wall (a t=1 endpoint intersection
        // the old inclusive test counted as a crossing).
        let hit = detect_knock(&segments, (480, 1), (520, 0), 1200.0, (5000.0, 0.0), &[]);
        // The crossing arm must NOT fire on an outer wall. (Contact may fire
        // — the cursor truly touches the wall — but that is hysteresis-managed
        // at the app level, the correct outer-wall path.)
        assert!(
            hit.is_none_or(|h| h.kind != KnockKind::Crossing),
            "outer wall fired a Crossing: {:?}",
            hit.map(|h| h.kind)
        );
        // A genuine seam crossing still fires (the arm keeps its job).
        let seam = Segment {
            ax: 100,
            ay: 0,
            bx: 100,
            by: 100,
            seam: true,
        };
        let hit = detect_knock(&[seam], (50, 50), (150, 50), 350.0, (1000.0, 0.0), &[])
            .expect("seam crossing");
        assert_eq!(hit.kind, KnockKind::Crossing);
    }

    #[test]
    fn nearest_segment_includes_seams_and_detect_seam_crossing_finds_seams() {
        let dual = build(&[
            Rect {
                left: 0,
                top: 0,
                right: 1000,
                bottom: 800,
            },
            Rect {
                left: 1000,
                top: 0,
                right: 2000,
                bottom: 800,
            },
        ]);
        // Point right on the internal seam (1000, 400): nearest_segment picks
        // the internal seam at distance 0 (so peer wall knocks mapping onto
        // our seam render there).
        let (idx, dist) = nearest_segment(&dual, 1000, 400).expect("seam");
        assert!(dual[idx].seam);
        assert!(dist < 0.5, "dist={dist}");

        // Crossing the seam even slowly (no speed gate) is detected.
        let (seg, pt) = detect_seam_crossing(&dual, (995, 400), (1005, 400)).expect("seam");
        assert!(seg.seam);
        assert_eq!(pt, (1000, 400));

        // Slow 1-px crossing fires exactly once (never double-fires across the
        // seam pixel), in both directions.
        let mut forward_hits = 0;
        if detect_seam_crossing(&dual, (999, 400), (1000, 400)).is_some() {
            forward_hits += 1;
        }
        if detect_seam_crossing(&dual, (1000, 400), (1001, 400)).is_some() {
            forward_hits += 1;
        }
        assert_eq!(forward_hits, 1);

        let mut backward_hits = 0;
        if detect_seam_crossing(&dual, (1001, 400), (1000, 400)).is_some() {
            backward_hits += 1;
        }
        if detect_seam_crossing(&dual, (1000, 400), (999, 400)).is_some() {
            backward_hits += 1;
        }
        assert_eq!(backward_hits, 1);

        // Touch-and-retreat on the right monitor's seam pixel (1001 -> 1000 -> 1001)
        // stays on the same monitor side and never fires.
        assert!(detect_seam_crossing(&dual, (1001, 400), (1000, 400)).is_none());
        assert!(detect_seam_crossing(&dual, (1000, 400), (1001, 400)).is_none());

        // Moving inside one monitor or standing still produces None.
        assert!(detect_seam_crossing(&dual, (100, 400), (200, 400)).is_none());
        assert!(detect_seam_crossing(&dual, (1000, 400), (1000, 400)).is_none());
    }

    #[test]
    fn perimeter_distances_do_not_bleed_between_outer_walls_and_seams() {
        let dual = subdivide(
            &build(&[rect(0, 0, 1000, 800), rect(1000, 0, 2000, 800)]),
            50,
        );
        // Hit on the top outer wall just left of the monitor junction (980, 0).
        let (outer_idx, _) = nearest_segment(&dual, 980, 0).expect("top wall");
        assert!(!dual[outer_idx].seam);
        let d_outer = perimeter_distances(&dual, outer_idx, (980, 0));
        // Outer perimeter wraps cleanly across the junction onto the right monitor...
        let right_top_idx = dual
            .iter()
            .position(|s| !s.seam && s.ay == 0 && s.by == 0 && s.ax >= 1000 && s.bx <= 1100)
            .expect("right top wall");
        assert!(
            d_outer[right_top_idx] < 100.0,
            "outer wave must cross junction onto neighbor top wall: {}",
            d_outer[right_top_idx]
        );
        // ...and NEVER bleeds onto any internal seam segment.
        for (i, seg) in dual.iter().enumerate() {
            if seg.seam {
                assert!(
                    d_outer[i].is_infinite(),
                    "outer wall wave bled into seam seg {i} ({:?}): dist={}",
                    seg,
                    d_outer[i]
                );
            }
        }

        // Conversely, a peer knock placed on the internal seam (1000, 400)
        // stays strictly on seam segments and never bleeds onto outer walls.
        let (seam_idx, _) = nearest_segment(&dual, 1000, 400).expect("seam");
        assert!(dual[seam_idx].seam);
        let d_seam = perimeter_distances(&dual, seam_idx, (1000, 400));
        assert_eq!(d_seam[seam_idx], 0.0);
        for (i, seg) in dual.iter().enumerate() {
            if !seg.seam {
                assert!(
                    d_seam[i].is_infinite(),
                    "seam wave bled into outer wall seg {i} ({:?}): dist={}",
                    seg,
                    d_seam[i]
                );
            } else {
                assert!(
                    d_seam[i].is_finite(),
                    "seam segment {i} should stay connected"
                );
            }
        }
    }
}
