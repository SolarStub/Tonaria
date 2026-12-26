//! Pure session logic: roster, coordinate mapping, receiver dedup ring.
//!
//! No WinAPI, no I/O; unit-tested against `PROTOCOL.md` semantics.

use std::collections::{HashMap, VecDeque};

use tonaria_protocol::normalize::{fixed_to_rel, norm_to_px, px_to_norm, rel_to_fixed};
use tonaria_protocol::types::MAX_LAYOUT_MONITORS;
use tonaria_protocol::{PeerInfo, SpatialRect};

use crate::membrane::Rect;

/// Dedup ring capacity (MASTER_PLAN: 64 entries).
pub const DEDUP_CAPACITY: usize = 64;

/// Room roster (session -> nick).
#[derive(Debug, Default)]
pub struct Roster {
    peers: HashMap<u16, String>,
}

impl Roster {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the roster from a JOINED snapshot.
    pub fn snapshot(&mut self, peers: Vec<PeerInfo>) {
        self.peers = peers
            .into_iter()
            .map(|peer| (peer.session, peer.nick))
            .collect();
    }

    pub fn add(&mut self, session: u16, nick: String) {
        self.peers.insert(session, nick);
    }

    pub fn remove(&mut self, session: u16) {
        self.peers.remove(&session);
    }

    /// Nick lookup; consumed by badge/tooltip work (stage-1 badges).
    #[allow(dead_code)]
    pub fn nick(&self, session: u16) -> Option<&str> {
        self.peers.get(&session).map(String::as_str)
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.peers.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}

/// Receiver monitor rect (plain data; mirrors `win::monitors::MonitorRect`).
#[derive(Debug, Clone, Copy)]
pub struct MonitorSpan {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Primary monitor span, falling back to the largest monitor when none is
/// flagged primary. `None` only for an empty topology.
pub fn primary_span(spans: &[MonitorSpan]) -> Option<MonitorSpan> {
    spans
        .iter()
        .find(|s| s.primary)
        .or_else(|| {
            spans
                .iter()
                .max_by_key(|s| u64::from(s.width) * u64::from(s.height))
        })
        .copied()
}

/// Sender-side spatial coordinates relative to the primary monitor's top-left
/// corner, scaled by the primary monitor's height and encoded as fixed-point
/// `i16` (`2048 = 1.0`). Returns `(0, 0)` when `primary.height == 0`.
pub fn spatial_relative(primary: &MonitorSpan, x: i32, y: i32) -> (i16, i16) {
    if primary.height == 0 {
        return (0, 0);
    }
    let h = primary.height as f32;
    let rx = (x - primary.left) as f32 / h;
    let ry = (y - primary.top) as f32 / h;
    (rel_to_fixed(rx), rel_to_fixed(ry))
}

/// Reconstruct a peer's virtual-screen position spatially from fixed-point
/// `(rel_x, rel_y)` relative to the receiver's primary monitor origin/height.
/// Preserves true aspect ratios and cardinal directions across differing
/// monitor layouts; falls back to [`map_peer_position`] when no valid primary
/// span exists.
pub fn map_peer_spatial(
    spans: &[MonitorSpan],
    monitor_idx: u8,
    x: u16,
    y: u16,
    rel_x: i16,
    rel_y: i16,
) -> (f32, f32) {
    let Some(primary) = primary_span(spans).filter(|s| s.height > 0) else {
        return map_peer_position(spans, monitor_idx, x, y);
    };
    let h = primary.height as f32;
    let px = primary.left as f32 + fixed_to_rel(rel_x) * h;
    let py = primary.top as f32 + fixed_to_rel(rel_y) * h;
    (px, py)
}

/// Encode local monitor spans into wire [`SpatialRect`]s relative to the local
/// primary monitor (capped at [`MAX_LAYOUT_MONITORS`], always preserving the
/// primary monitor even when >8 monitors exist; skips degenerate spans). Pure.
pub fn encode_local_layout(spans: &[MonitorSpan]) -> Vec<SpatialRect> {
    let Some(primary) = primary_span(spans).filter(|s| s.height > 0 && s.width > 0) else {
        return Vec::new();
    };
    let to_rect = |span: &MonitorSpan| -> Option<SpatialRect> {
        if span.width == 0 || span.height == 0 {
            return None;
        }
        let right_px = span.left.saturating_add(span.width as i32);
        let bottom_px = span.top.saturating_add(span.height as i32);
        let (left, top) = spatial_relative(&primary, span.left, span.top);
        let (right, bottom) = spatial_relative(&primary, right_px, bottom_px);
        (right > left && bottom > top).then_some(SpatialRect {
            left,
            top,
            right,
            bottom,
        })
    };
    let mut out = Vec::new();
    // Emit primary first so capping at MAX_LAYOUT_MONITORS never drops it
    // (even when `win::monitors::enumerate` places primary last).
    if let Some(p_rect) = to_rect(&primary) {
        out.push(p_rect);
    }
    let mut skipped_primary = false;
    for span in spans {
        if out.len() >= MAX_LAYOUT_MONITORS {
            break;
        }
        if !skipped_primary
            && span.left == primary.left
            && span.top == primary.top
            && span.width == primary.width
            && span.height == primary.height
            && span.primary == primary.primary
        {
            skipped_primary = true;
            continue;
        }
        if let Some(rect) = to_rect(span) {
            out.push(rect);
        }
    }
    out
}

/// Reconstruct a peer's spatial [`SpatialRect`] layout onto the receiver's
/// virtual-screen physical pixel coordinates (anchored to the receiver's
/// primary monitor origin and height). Pure.
pub fn map_peer_layout(spans: &[MonitorSpan], rects: &[SpatialRect]) -> Vec<Rect> {
    let Some(primary) = primary_span(spans).filter(|s| s.height > 0) else {
        return Vec::new();
    };
    let h = primary.height as f32;
    let ox = primary.left as f32;
    let oy = primary.top as f32;
    rects
        .iter()
        .filter_map(|r| {
            let left = (ox + fixed_to_rel(r.left) * h).round() as i32;
            let top = (oy + fixed_to_rel(r.top) * h).round() as i32;
            let right = (ox + fixed_to_rel(r.right) * h).round() as i32;
            let bottom = (oy + fixed_to_rel(r.bottom) * h).round() as i32;
            (right > left && bottom > top).then_some(Rect {
                left,
                top,
                right,
                bottom,
            })
        })
        .collect()
}

/// Map a peer's monitor-local normalized position onto the receiver's
/// virtual screen.
///
/// `monitor_idx` indexes the receiver's monitor list; an index beyond the
/// receiver topology clamps to the last monitor (proportional fallback,
/// MASTER_PLAN section 6.3). Physical fidelity across mixed arrangements is
/// not guaranteed (accepted Figma-share-view compromise).
pub fn map_peer_position(spans: &[MonitorSpan], monitor_idx: u8, x: u16, y: u16) -> (f32, f32) {
    let Some(span) = spans
        .get(monitor_idx as usize)
        .or_else(|| spans.last())
        .copied()
    else {
        return (0.0, 0.0);
    };
    let px = span.left as f32 + norm_to_px(x, span.width) as f32;
    let py = span.top as f32 + norm_to_px(y, span.height) as f32;
    (px, py)
}

/// Index of the monitor containing a virtual-screen point (physical px).
///
/// Sender side: `monitor_idx` travels in the POS frame so the receiver can
/// map the position onto its own topology. `None` when the point lies in no
/// monitor (inter-monitor transition): skip the send.
pub fn locate_monitor(spans: &[MonitorSpan], x: i32, y: i32) -> Option<usize> {
    spans.iter().position(|span| {
        x >= span.left
            && x < span.left + span.width as i32
            && y >= span.top
            && y < span.top + span.height as i32
    })
}

/// Local normalized coordinates of a virtual-screen point inside its
/// monitor (sender side; inverse of [`map_peer_position`]).
pub fn local_normalized(span: &MonitorSpan, x: i32, y: i32) -> (u16, u16) {
    let lx = (x - span.left).max(0) as u32;
    let ly = (y - span.top).max(0) as u32;
    (px_to_norm(lx, span.width), px_to_norm(ly, span.height))
}

/// Receiver dedup ring over `(session, seq)`; exact-match equality
/// (wrap-safe by construction).
#[derive(Debug, Default)]
pub struct DedupRing {
    seen: VecDeque<(u16, u16)>,
}

impl DedupRing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns true when `(session, seq)` is new; false when already seen
    /// (duplicate/stale). Evicts the oldest entry beyond the capacity.
    pub fn check_and_insert(&mut self, session: u16, seq: u16) -> bool {
        if self.seen.iter().any(|&(s, q)| s == session && q == seq) {
            return false;
        }
        self.seen.push_back((session, seq));
        while self.seen.len() > DEDUP_CAPACITY {
            self.seen.pop_front();
        }
        true
    }

    /// Forget all seen pairs for a single `session` (peer join/leave/stale
    /// removal: the server reuses session ids and a rejoined peer restarts
    /// seq at 1, so stale entries would permanently drop its one-shot LAYOUT).
    pub fn forget(&mut self, session: u16) {
        self.seen.retain(|&(s, _)| s != session);
    }

    /// Forget all seen pairs (sleep/resume resync: post-resume frames must
    /// never be suppressed by pre-sleep entries).
    pub fn clear(&mut self) {
        self.seen.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roster_snapshot_add_remove_nick() {
        let mut roster = Roster::new();
        assert!(roster.is_empty());
        roster.snapshot(vec![
            PeerInfo {
                session: 1,
                nick: "alice".to_string(),
            },
            PeerInfo {
                session: 2,
                nick: "bob".to_string(),
            },
        ]);
        assert_eq!(roster.len(), 2);
        assert_eq!(roster.nick(1), Some("alice"));

        roster.add(3, "carol".to_string());
        assert_eq!(roster.nick(3), Some("carol"));

        roster.remove(2);
        assert_eq!(roster.nick(2), None);
        assert_eq!(roster.len(), 2);

        // A fresh snapshot replaces everything (JOINED semantics).
        roster.snapshot(vec![PeerInfo {
            session: 9,
            nick: "dave".to_string(),
        }]);
        assert_eq!(roster.len(), 1);
        assert_eq!(roster.nick(9), Some("dave"));
    }

    fn span(left: i32, top: i32, width: u32, height: u32) -> MonitorSpan {
        MonitorSpan {
            left,
            top,
            width,
            height,
            primary: false,
        }
    }

    fn primary(left: i32, top: i32, width: u32, height: u32) -> MonitorSpan {
        MonitorSpan {
            left,
            top,
            width,
            height,
            primary: true,
        }
    }

    #[test]
    fn maps_single_monitor_endpoints() {
        let spans = [span(0, 0, 2560, 1440)];
        assert_eq!(map_peer_position(&spans, 0, 0, 0), (0.0, 0.0));
        assert_eq!(map_peer_position(&spans, 0, 65535, 65535), (2560.0, 1440.0));
        // Midpoint: norm 32767 ~ half of each dimension.
        let (x, y) = map_peer_position(&spans, 0, 32767, 32767);
        assert!((x - 1280.0).abs() <= 1.0, "x={x}");
        assert!((y - 720.0).abs() <= 1.0, "y={y}");
    }

    #[test]
    fn maps_negative_origin_monitor() {
        // Left-side monitor at negative coordinates.
        let spans = [span(-2560, 0, 2560, 1440)];
        let (x, y) = map_peer_position(&spans, 0, 65535, 0);
        assert!((x - 0.0).abs() <= 1.0, "x={x}");
        assert!((y - 0.0).abs() <= 1.0, "y={y}");
    }

    #[test]
    fn overflow_monitor_idx_clamps_to_last() {
        let spans = [span(0, 0, 1000, 1000), span(1000, 0, 1000, 1000)];
        // idx 5 is beyond the topology: clamp to the last monitor.
        let (x, y) = map_peer_position(&spans, 5, 0, 0);
        assert!((x - 1000.0).abs() <= 1.0, "x={x}");
        assert!((y - 0.0).abs() <= 1.0, "y={y}");
    }

    #[test]
    fn empty_topology_is_safe() {
        assert_eq!(map_peer_position(&[], 0, 100, 200), (0.0, 0.0));
    }

    #[test]
    fn locate_monitor_containment() {
        let spans = [span(0, 0, 1000, 1000), span(1000, 0, 1000, 1000)];
        assert_eq!(locate_monitor(&spans, 0, 0), Some(0));
        assert_eq!(locate_monitor(&spans, 999, 999), Some(0));
        assert_eq!(locate_monitor(&spans, 1000, 0), Some(1));
        assert_eq!(locate_monitor(&spans, 1999, 500), Some(1));
        // Right/bottom edges are exclusive; far points miss.
        assert_eq!(locate_monitor(&spans, 2000, 0), None);
        assert_eq!(locate_monitor(&spans, 500, 1000), None);
        assert_eq!(locate_monitor(&[], 10, 10), None);
    }

    #[test]
    fn sender_receiver_roundtrip() {
        // Normalize a point on the second monitor, map it back: within 1 px.
        let spans = [span(0, 0, 2560, 1440), span(2560, 0, 1920, 1080)];
        let (px, py) = (3000, 500);
        let (nx, ny) = local_normalized(&spans[1], px, py);
        let (bx, by) = map_peer_position(&spans, 1, nx, ny);
        assert!((bx - px as f32).abs() <= 1.0, "bx={bx}");
        assert!((by - py as f32).abs() <= 1.0, "by={by}");
    }

    #[test]
    fn local_normalized_corners_and_center() {
        let spans = span(-2560, 0, 2560, 1440);
        // Top-left corner -> (0, 0).
        assert_eq!(local_normalized(&spans, -2560, 0), (0, 0));
        // Bottom-right corner -> full range.
        assert_eq!(local_normalized(&spans, 0, 1440), (65535, 65535));
        // Center ~ half.
        let (x, y) = local_normalized(&spans, -1280, 720);
        assert!((x as i32 - 32767).abs() <= 2, "x={x}");
        assert!((y as i32 - 32767).abs() <= 2, "y={y}");
    }

    #[test]
    fn dedup_new_then_duplicate() {
        let mut ring = DedupRing::new();
        assert!(ring.check_and_insert(1, 5));
        assert!(!ring.check_and_insert(1, 5));
        assert!(ring.check_and_insert(1, 6));
        assert!(ring.check_and_insert(2, 5));
    }

    #[test]
    fn dedup_clear_forgets_seen_pairs() {
        let mut ring = DedupRing::new();
        assert!(ring.check_and_insert(1, 5));
        assert!(!ring.check_and_insert(1, 5));
        ring.clear();
        // The pre-clear pair is "new" again (sleep/resume resync path).
        assert!(ring.check_and_insert(1, 5));
    }

    #[test]
    fn dedup_evicts_beyond_capacity() {
        let mut ring = DedupRing::new();
        for seq in 0..DEDUP_CAPACITY as u16 {
            assert!(ring.check_and_insert(1, seq));
        }
        // One more pushes the oldest (seq 0) out of the ring.
        assert!(ring.check_and_insert(1, DEDUP_CAPACITY as u16));
        assert!(ring.check_and_insert(1, 0)); // forgotten -> "new" again
    }

    #[test]
    fn dedup_forget_drops_only_target_session() {
        let mut ring = DedupRing::new();
        assert!(ring.check_and_insert(2, 1));
        assert!(ring.check_and_insert(3, 1));
        assert!(!ring.check_and_insert(2, 1));
        ring.forget(2);
        // Reused session 2 restarts at seq=1 and is accepted; session 3 is unaffected.
        assert!(ring.check_and_insert(2, 1));
        assert!(!ring.check_and_insert(3, 1));
    }

    #[test]
    fn spatial_round_trip_preserves_aspect_and_cardinal_direction() {
        // Sender: 4:3 primary (1280x960) with a secondary monitor on the LEFT.
        let sender_primary = primary(0, 0, 1280, 960);
        // Receiver: 16:9 primary (1920x1080) with a secondary monitor on the RIGHT.
        let receiver = [primary(0, 0, 1920, 1080), span(1920, 0, 1920, 1080)];

        // 1) Center of sender's 4:3 screen (640, 480) -> ratio (0.6667, 0.5).
        // On 16:9 receiver (h=1080): x = 720 (NOT stretched to 960), y = 540.
        let (rx, ry) = spatial_relative(&sender_primary, 640, 480);
        let (px, py) = map_peer_spatial(&receiver, 0, 32768, 32768, rx, ry);
        assert!((px - 720.0).abs() <= 1.0, "px={px}");
        assert!((py - 540.0).abs() <= 1.0, "py={py}");

        // 2) Sender moves left onto its left secondary monitor (-640, 480):
        // negative rel_x maps to negative x on receiver (off-screen left).
        let (rx, ry) = spatial_relative(&sender_primary, -640, 480);
        assert!(rx < 0);
        let (px, py) = map_peer_spatial(&receiver, 1, 0, 32768, rx, ry);
        assert!((px - (-720.0)).abs() <= 1.0, "px={px}");
        assert!((py - 540.0).abs() <= 1.0, "py={py}");
    }

    #[test]
    fn spatial_falls_back_when_no_valid_primary() {
        assert_eq!(map_peer_spatial(&[], 0, 100, 200, 1024, 1024), (0.0, 0.0));
        let zero_h = [primary(0, 0, 1920, 0)];
        assert_eq!(spatial_relative(&zero_h[0], 500, 500), (0, 0));

        // Primary has height == 0, secondary is valid: map_peer_spatial falls
        // back to monitor-local map_peer_position (monitor_idx 1).
        let mixed = [primary(0, 0, 1920, 0), span(1920, 0, 1000, 1000)];
        let (fx, fy) = map_peer_spatial(&mixed, 1, 65535, 32768, 2048, 2048);
        assert!((fx - 2920.0).abs() <= 1.0, "fx={fx}");
        assert!((fy - 500.0).abs() <= 1.0, "fy={fy}");
    }

    #[test]
    fn primary_span_falls_back_to_largest_and_handles_nonzero_origin() {
        // No monitor flagged primary -> picks the largest by area.
        let unflagged = [span(0, 0, 1280, 720), span(1280, 0, 2560, 1440)];
        let picked = primary_span(&unflagged).expect("largest");
        assert_eq!(
            (picked.left, picked.width, picked.height),
            (1280, 2560, 1440)
        );

        // Non-zero / negative primary origin round-trips accurately.
        let shifted = [primary(-1920, -200, 1920, 1080)];
        let (rx, ry) = spatial_relative(&shifted[0], -960, 340);
        let (px, py) = map_peer_spatial(&shifted, 0, 0, 0, rx, ry);
        assert!((px - (-960.0)).abs() <= 1.0, "px={px}");
        assert!((py - 340.0).abs() <= 1.0, "py={py}");
    }

    #[test]
    fn encode_and_map_peer_layout_preserves_multi_monitor_geometry() {
        // Sender: 1080p primary + left secondary monitor.
        let sender = [primary(0, 0, 1920, 1080), span(-1920, 0, 1920, 1080)];
        let wire = encode_local_layout(&sender);
        assert_eq!(wire.len(), 2);

        // Receiver: 1440p single monitor (2560x1440).
        let receiver = [primary(0, 0, 2560, 1440)];
        let mapped = map_peer_layout(&receiver, &wire);
        assert_eq!(mapped.len(), 2);
        // Primary maps onto receiver's 2560x1440 (within 1 px fixed-point rounding).
        assert_eq!(mapped[0].left, 0);
        assert_eq!(mapped[0].top, 0);
        assert!((mapped[0].right - 2560).abs() <= 2, "r={}", mapped[0].right);
        assert_eq!(mapped[0].bottom, 1440);
        // Sender's left monitor maps to negative X on receiver.
        assert!(mapped[1].left < -2500);
        assert_eq!(mapped[1].right, 0);
        assert_eq!(mapped[1].top, 0);
        assert_eq!(mapped[1].bottom, 1440);
    }

    #[test]
    fn encode_local_layout_caps_monitors_preserves_primary_and_skips_degenerate() {
        // Primary placed LAST (mirrors win::monitors::enumerate sort order):
        // capping at MAX_LAYOUT_MONITORS must still preserve the primary rect.
        let mut many: Vec<MonitorSpan> = (1..=10).map(|i| span(i * 1920, 0, 1920, 1080)).collect();
        many.insert(1, span(0, 0, 0, 1080)); // degenerate
        many.push(primary(0, 0, 1920, 1080));
        let wire = encode_local_layout(&many);
        assert_eq!(wire.len(), MAX_LAYOUT_MONITORS);
        assert_eq!(wire[0].left, 0);
        assert_eq!(wire[0].top, 0);
        assert_eq!(wire[0].bottom, 2048);
        assert!(encode_local_layout(&[]).is_empty());
        assert!(map_peer_layout(&[], &wire).is_empty());
    }
}
