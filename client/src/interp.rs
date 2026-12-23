//! Adaptive interpolation buffer for peer cursor motion (stage 1).
//!
//! Pure logic, no WinAPI or network: samples arrive tagged with sender-side
//! monotonic timestamps; playback happens at `now - delay_ms`, where the
//! delay adapts to observed jitter. Gaps are dead-reckoned with locally
//! estimated velocity, capped; beyond the cap the position freezes at the
//! cap-clamped extrapolation (a vanished peer stays drawable — the upstream
//! bad-link indicator takes over; issue 006). The module also owns the pure
//! stale helpers (`STALE_MS` / `STALE_REMOVE_MS` thresholds and the
//! `breathing_alpha` glyph oscillation).
//! Wire contract: `PROTOCOL.md` (seq ordering, stale thresholds).

use std::collections::VecDeque;

/// Playback delay bounds (ms) and the jitter gain applied to the delay.
pub const DELAY_MIN_MS: f64 = 60.0;
pub const DELAY_MAX_MS: f64 = 150.0;
pub const JITTER_GAIN: f64 = 2.0;

/// Dead-reckoning cap (ms): extrapolate at most this far past the last sample.
pub const DEAD_RECKON_MAX_MS: f64 = 200.0;

/// Stale threshold (ms): no sample for this long -> the bad-link indicator
/// appears (PROTOCOL.md "Reliability": stale > 300 ms -> indicator; the
/// cursor itself is deliberately NOT dimmed — user decision 2026-12-22).
pub const STALE_MS: u64 = 300;

/// Removal threshold (ms): stale beyond this -> the peer slot is dropped
/// (PROTOCOL.md: "> 5 s or PEER_LEAVE -> remove"). PEER_LEAVE remains the
/// authoritative removal; this is the safety net for missed leaves.
pub const STALE_REMOVE_MS: u64 = 5_000;

/// Breathing cycle (ms) and alpha bounds of the bad-link glyph (the zZz
/// breathing precedent from MASTER_PLAN: alpha 0.6->0.9, ~3 s cycle).
pub const BREATHING_PERIOD_MS: u64 = 3_000;
pub const BREATHING_MIN_ALPHA: f32 = 0.6;
pub const BREATHING_MAX_ALPHA: f32 = 0.9;

/// Breathing alpha of the bad-link glyph at phase `phase_ms` (ms since the
/// stale state began): a smooth sine oscillation between
/// [`BREATHING_MIN_ALPHA`] and [`BREATHING_MAX_ALPHA`] with period
/// [`BREATHING_PERIOD_MS`]. Pure (unit-tested).
pub fn breathing_alpha(phase_ms: u64) -> f32 {
    let angle = 2.0 * std::f32::consts::PI * (phase_ms % BREATHING_PERIOD_MS) as f32
        / BREATHING_PERIOD_MS as f32;
    let mid = (BREATHING_MIN_ALPHA + BREATHING_MAX_ALPHA) / 2.0;
    let amp = (BREATHING_MAX_ALPHA - BREATHING_MIN_ALPHA) / 2.0;
    mid + amp * angle.sin()
}

/// Bound samples kept per peer (older ones are never read back).
const SAMPLE_CAPACITY: usize = 64;

/// Velocity clamp for dead reckoning (px/s).
const MAX_VELOCITY: f32 = 8000.0;

/// EWMA weight for interval and jitter estimation.
const EWMA_ALPHA: f64 = 0.2;

/// One received position sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Monotonic milliseconds (sender-side timestamp).
    pub t_ms: u64,
    pub x: f32,
    pub y: f32,
    /// Per-sender sequence; samples with seq <= the last accepted are dropped.
    pub seq: u32,
}

/// True when `a` is at or behind `b` in wrap-around sequence order
/// (valid for monotonic sequences spanning less than half the space).
fn seq_at_or_before(a: u32, b: u32) -> bool {
    a == b || (a.wrapping_sub(b) & 0x8000_0000) != 0
}

/// Interpolation state for one peer. Samples must arrive with non-decreasing
/// `t_ms` (per-sender monotonic clock); seq ordering guards duplicates.
#[derive(Debug, Clone)]
pub struct PeerMotion {
    samples: VecDeque<Sample>,
    last_seq: u32,
    delay_ms: f64,
    jitter_ewma_ms: f64,
    interval_ewma_ms: f64,
}

impl PeerMotion {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            last_seq: 0,
            delay_ms: DELAY_MIN_MS,
            jitter_ewma_ms: 0.0,
            interval_ewma_ms: 0.0,
        }
    }

    /// Current playback delay (ms); exposed for tests and telemetry.
    /// The stage-1 net increment consumes this for jitter reporting.
    #[allow(dead_code)]
    pub fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    /// Reset to a fresh state (sleep/resume resync): samples, the seq gate,
    /// and the jitter/delay estimates are all stale across a clock
    /// discontinuity (MASTER_PLAN §4 "Sleep/hibernate").
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Accept a sample; returns false when dropped as stale/duplicate.
    /// Seq comparison is wrap-aware (the wire seq is u16 and wraps; this
    /// layer stores u32 but must survive that mapping).
    pub fn push(&mut self, sample: Sample) -> bool {
        if !self.samples.is_empty() && seq_at_or_before(sample.seq, self.last_seq) {
            return false;
        }
        if let Some(last) = self.samples.back().copied() {
            let interval = sample.t_ms.saturating_sub(last.t_ms) as f64;
            if self.interval_ewma_ms == 0.0 {
                self.interval_ewma_ms = interval;
            } else {
                let jitter = (interval - self.interval_ewma_ms).abs();
                self.jitter_ewma_ms =
                    (1.0 - EWMA_ALPHA) * self.jitter_ewma_ms + EWMA_ALPHA * jitter;
                self.interval_ewma_ms =
                    (1.0 - EWMA_ALPHA) * self.interval_ewma_ms + EWMA_ALPHA * interval;
                self.delay_ms = (DELAY_MIN_MS + JITTER_GAIN * self.jitter_ewma_ms)
                    .clamp(DELAY_MIN_MS, DELAY_MAX_MS);
            }
        }
        self.samples.push_back(sample);
        while self.samples.len() > SAMPLE_CAPACITY {
            self.samples.pop_front();
        }
        self.last_seq = sample.seq;
        true
    }

    /// Position to render at `now_ms`; `None` only when the buffer is
    /// empty. Beyond the dead-reckoning cap the position freezes at the
    /// cap-clamped extrapolation (continuous with the dead-reckoning
    /// phase); the upstream bad-link indicator takes over from there
    /// (issue 006).
    pub fn render_at(&self, now_ms: u64) -> Option<(f32, f32)> {
        let first = *self.samples.front()?;
        let last = *self.samples.back()?;
        let target = (now_ms as f64 - self.delay_ms).max(0.0);

        if target <= first.t_ms as f64 {
            return Some((first.x, first.y));
        }
        if target >= last.t_ms as f64 {
            let age_ms = (target - last.t_ms as f64) as f32;
            let (vx, vy) = self.velocity();
            if age_ms > DEAD_RECKON_MAX_MS as f32 {
                // Freeze: hold the cap-clamped position instead of
                // returning nothing (a vanished peer stays drawable for
                // the upstream bad-link indicator).
                let cap_s = (DEAD_RECKON_MAX_MS / 1000.0) as f32;
                return Some((last.x + vx * cap_s, last.y + vy * cap_s));
            }
            return Some((last.x + vx * age_ms / 1000.0, last.y + vy * age_ms / 1000.0));
        }

        // Bracketing segment: Catmull-Rom when the full 4-point window is
        // available (smoother arcs than a chord), lerp at buffer edges,
        // during warm-up, or on sharp cusps where a spline would overshoot.
        let mut prev_idx = 0usize;
        let mut next_idx = None;
        for (index, sample) in self.samples.iter().enumerate() {
            if (sample.t_ms as f64) <= target {
                prev_idx = index;
            } else {
                next_idx = Some(index);
                break;
            }
        }
        let next_idx = next_idx?;
        let prev = self.samples[prev_idx];
        let next = self.samples[next_idx];
        let span = next.t_ms - prev.t_ms;
        let ratio = if span > 0 {
            ((target - prev.t_ms as f64) / span as f64) as f32
        } else {
            0.0
        };
        if ratio <= 0.0 || ratio >= 1.0 {
            return Some(lerp_point(prev, next, ratio));
        }
        let (Some(p0), Some(p3)) = (
            prev_idx
                .checked_sub(1)
                .and_then(|index| self.samples.get(index).copied()),
            self.samples.get(next_idx + 1).copied(),
        ) else {
            return Some(lerp_point(prev, next, ratio));
        };
        if is_cusp(p0, prev, next) || is_cusp(prev, next, p3) {
            return Some(lerp_point(prev, next, ratio));
        }
        Some(spline_point(p0, prev, next, p3, ratio))
    }

    /// Milliseconds since the last accepted sample; `None` while the
    /// buffer is empty. Consumed by the stale-peer indicator (STALE_MS /
    /// STALE_REMOVE_MS thresholds) in the app tick.
    pub fn age_ms(&self, now_ms: u64) -> Option<u64> {
        self.samples
            .back()
            .map(|last| now_ms.saturating_sub(last.t_ms))
    }

    /// Locally estimated velocity (px/s) from the last two samples.
    fn velocity(&self) -> (f32, f32) {
        let len = self.samples.len();
        if len < 2 {
            return (0.0, 0.0);
        }
        let prev = self.samples[len - 2];
        let last = self.samples[len - 1];
        let dt_ms = (last.t_ms - prev.t_ms) as f32;
        if dt_ms <= 0.0 {
            return (0.0, 0.0);
        }
        let vx = (last.x - prev.x) * 1000.0 / dt_ms;
        let vy = (last.y - prev.y) * 1000.0 / dt_ms;
        (
            vx.clamp(-MAX_VELOCITY, MAX_VELOCITY),
            vy.clamp(-MAX_VELOCITY, MAX_VELOCITY),
        )
    }
}

/// Linear interpolation between two samples at parameter `ratio`.
fn lerp_point(a: Sample, b: Sample, ratio: f32) -> (f32, f32) {
    (a.x + (b.x - a.x) * ratio, a.y + (b.y - a.y) * ratio)
}

/// True when motion reverses direction at `mid` (`p0 -> mid -> p2`): a sharp
/// cusp where spline tangents would overshoot, so the segment falls back
/// to lerp.
fn is_cusp(p0: Sample, mid: Sample, p2: Sample) -> bool {
    let in_x = mid.x - p0.x;
    let in_y = mid.y - p0.y;
    let out_x = p2.x - mid.x;
    let out_y = p2.y - mid.y;
    in_x * out_x + in_y * out_y < 0.0
}

/// Catmull-Rom (cubic Hermite with central-difference tangents) over the
/// bracketing segment `prev -> next`, parameterized by `ratio` in (0, 1).
/// Tangents are non-uniform-time aware: central differences scaled to the
/// segment span.
fn spline_point(p0: Sample, prev: Sample, next: Sample, p3: Sample, ratio: f32) -> (f32, f32) {
    let span = (next.t_ms - prev.t_ms) as f32;
    let in_span = (next.t_ms - p0.t_ms) as f32;
    let out_span = (p3.t_ms - prev.t_ms) as f32;
    let m1_x = (next.x - p0.x) / in_span * span;
    let m1_y = (next.y - p0.y) / in_span * span;
    let m2_x = (p3.x - prev.x) / out_span * span;
    let m2_y = (p3.y - prev.y) / out_span * span;
    let h = ratio;
    let h2 = h * h;
    let h3 = h2 * h;
    let h00 = 2.0 * h3 - 3.0 * h2 + 1.0;
    let h10 = h3 - 2.0 * h2 + h;
    let h01 = -2.0 * h3 + 3.0 * h2;
    let h11 = h3 - h2;
    (
        h00 * prev.x + h10 * m1_x + h01 * next.x + h11 * m2_x,
        h00 * prev.y + h10 * m1_y + h01 * next.y + h11 * m2_y,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: u64, x: f32, y: f32, seq: u32) -> Sample {
        Sample { t_ms: t, x, y, seq }
    }

    #[test]
    fn empty_renders_none() {
        let motion = PeerMotion::new();
        assert_eq!(motion.render_at(1000), None);
        assert_eq!(motion.age_ms(0), None);
    }

    #[test]
    fn holds_first_sample_before_buffer_warms() {
        let mut motion = PeerMotion::new();
        motion.push(sample(100, 10.0, 20.0, 1));
        assert_eq!(motion.render_at(0), Some((10.0, 20.0)));
        assert_eq!(motion.render_at(160), Some((10.0, 20.0)));
    }

    #[test]
    fn lerps_between_samples() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        motion.push(sample(100, 100.0, 0.0, 2));
        // Delay is 60 ms (one interval measured, jitter still 0):
        // now=110 -> target 50 -> halfway.
        assert_eq!(motion.render_at(110), Some((50.0, 0.0)));
    }

    #[test]
    fn stale_and_duplicate_seq_are_dropped() {
        let mut motion = PeerMotion::new();
        assert!(motion.push(sample(0, 1.0, 1.0, 5)));
        assert!(!motion.push(sample(10, 2.0, 2.0, 5)));
        assert!(!motion.push(sample(10, 2.0, 2.0, 3)));
        assert!(motion.push(sample(10, 2.0, 2.0, 6)));
        assert_eq!(motion.render_at(60), Some((1.0, 1.0)));
    }

    #[test]
    fn seq_dedup_is_wrap_aware() {
        let mut motion = PeerMotion::new();
        assert!(motion.push(sample(0, 0.0, 0.0, u32::MAX - 1)));
        assert!(motion.push(sample(10, 1.0, 0.0, u32::MAX)));
        assert!(motion.push(sample(20, 2.0, 0.0, 0))); // wrapped past zero
                                                       // Behind 0 in wrap order: dropped.
        assert!(!motion.push(sample(30, 3.0, 0.0, u32::MAX - 2)));
        assert!(motion.push(sample(40, 4.0, 0.0, 1)));
    }

    #[test]
    fn dead_reckoning_capped_then_freeze() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        motion.push(sample(100, 100.0, 0.0, 2)); // velocity 1000 px/s
                                                 // now=200 -> target 140 -> age 40 ms -> x=140.
        assert_eq!(motion.render_at(200), Some((140.0, 0.0)));
        // now=1000 -> target 940 -> age 840 ms > cap: frozen at the
        // cap-clamped extrapolation (100 + 1000 px/s * 0.2 s = 300),
        // never None (a vanished peer stays drawable; issue 006).
        assert_eq!(motion.render_at(1000), Some((300.0, 0.0)));
        // Frozen forever after: later now()s hold the same position.
        assert_eq!(motion.render_at(5000), Some((300.0, 0.0)));
    }

    #[test]
    fn delay_stays_within_bounds_under_jitter() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        let mut t = 0u64;
        for seq in 2..40u32 {
            t += if seq % 2 == 0 { 400 } else { 5 };
            motion.push(sample(t, seq as f32, 0.0, seq));
        }
        assert!(motion.delay_ms() >= DELAY_MIN_MS);
        assert!(motion.delay_ms() <= DELAY_MAX_MS);
    }

    #[test]
    fn capacity_is_bounded() {
        let mut motion = PeerMotion::new();
        for seq in 0..200u32 {
            motion.push(sample(seq as u64 * 10, seq as f32, 0.0, seq + 1));
        }
        assert!(motion.samples.len() <= SAMPLE_CAPACITY);
    }

    /// Sleep/resume resync: after `reset` the buffer is empty, the seq gate
    /// is fresh (a replayed low seq is accepted again), and the delay
    /// estimate returns to its minimum (pre-sleep jitter must not pin it).
    #[test]
    fn reset_clears_buffer_seq_and_delay() {
        let mut motion = PeerMotion::new();
        // Warm with jittery intervals so the delay estimate rises.
        motion.push(sample(0, 1.0, 1.0, 500));
        motion.push(sample(400, 2.0, 2.0, 501));
        motion.push(sample(405, 3.0, 3.0, 502));
        assert!(motion.delay_ms() > DELAY_MIN_MS);
        // A low replayed seq would be dropped by the warmed gate.
        assert!(!motion.push(sample(410, 4.0, 4.0, 3)));

        motion.reset();
        assert_eq!(motion.render_at(1000), None);
        assert_eq!(motion.delay_ms(), DELAY_MIN_MS);
        assert!(motion.push(sample(410, 4.0, 4.0, 3)));
    }

    #[test]
    fn age_tracks_last_sample() {
        let mut motion = PeerMotion::new();
        assert_eq!(motion.age_ms(1000), None);
        motion.push(sample(0, 0.0, 0.0, 1));
        assert_eq!(motion.age_ms(300), Some(300));
        motion.push(sample(100, 1.0, 0.0, 2));
        assert_eq!(motion.age_ms(300), Some(200));
    }

    /// Bad-link breathing (issue 006; user decision 2026-12-22): smooth
    /// sine oscillation between the bounds with the fixed period (zZz
    /// precedent: alpha 0.6->0.9, ~3 s cycle). Phase 0 is the mid-range;
    /// max at a quarter period, min at three quarters; periodic; always
    /// inside the bounds.
    #[test]
    fn breathing_alpha_oscillates_within_bounds() {
        let mid = (BREATHING_MIN_ALPHA + BREATHING_MAX_ALPHA) / 2.0;
        assert!((breathing_alpha(0) - mid).abs() < 0.001);
        let quarter = BREATHING_PERIOD_MS / 4;
        assert!(breathing_alpha(quarter) > BREATHING_MAX_ALPHA - 0.001);
        assert!(breathing_alpha(3 * quarter) < BREATHING_MIN_ALPHA + 0.001);
        for phase in 0..6_000u64 {
            let alpha = breathing_alpha(phase);
            assert!(
                (BREATHING_MIN_ALPHA - 0.001..=BREATHING_MAX_ALPHA + 0.001).contains(&alpha),
                "phase {phase} -> {alpha}"
            );
            assert!(
                (alpha - breathing_alpha(phase + BREATHING_PERIOD_MS)).abs() < 0.001,
                "phase {phase} not periodic"
            );
        }
    }

    /// Quarter-circle samples at 100 ms spacing (radius 100). Playback delay
    /// settles at 60 ms, so `render_at(210)` targets t=150: the midpoint of
    /// the segment from (0,100) to (-100,0). The spline must stay closer to
    /// the true arc (radius 100) than the lerp chord (radius 70.7) without
    /// overshooting it.
    #[test]
    fn spline_beats_lerp_on_circular_motion() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 100.0, 0.0, 1));
        motion.push(sample(100, 0.0, 100.0, 2));
        motion.push(sample(200, -100.0, 0.0, 3));
        motion.push(sample(300, 0.0, -100.0, 4));
        let (x, y) = motion.render_at(210).expect("position");
        let dist_sq = x * x + y * y;
        // Lerp chord midpoint: (-50, 50) -> dist^2 = 5000.
        assert!(dist_sq > 5000.0, "spline {dist_sq} must beat the chord");
        // True arc radius^2 = 10000: no overshoot beyond the circle.
        assert!(dist_sq < 10000.0, "spline {dist_sq} must not overshoot");
    }

    /// Sharp direction reversal (cusp) falls back to lerp instead of letting
    /// the spline overshoot: midpoint of (100,0) -> (50,0) is exactly 75.
    #[test]
    fn cusp_falls_back_to_lerp() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        motion.push(sample(100, 100.0, 0.0, 2));
        motion.push(sample(200, 50.0, 0.0, 3));
        motion.push(sample(300, -50.0, 0.0, 4));
        assert_eq!(motion.render_at(210), Some((75.0, 0.0)));
    }
}
