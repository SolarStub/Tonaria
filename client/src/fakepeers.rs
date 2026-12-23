//! Fake-peer simulation for stage-1 local rendering (dev mode).
//!
//! Deterministic human-like wanderers inside the virtual-screen bounds emit
//! ~30 Hz position samples into the same [`crate::interp`] buffers that real
//! network peers feed. Each peer moves toward a random target with a
//! brake-limited speed profile (accelerate from rest, cruise at its own max
//! speed, ease into the stop), rests in micro-pauses between targets, and
//! occasionally "clicks" (button bit on the emitted sample). Samples keep
//! flowing during pauses so the receiver interpolation buffer stays warm.
//! Pure logic; unit-tested.

/// Sample emission interval (~30 Hz POS cadence per MASTER_PLAN). Note: the
/// gate is sampled at render-tick boundaries, so the effective cadence lands
/// on the tick grid (e.g. ~34 ms on 144 Hz, ~48 ms on 60 Hz); the receiver
/// jitter buffer absorbs the quantization.
pub const EMIT_INTERVAL_MS: u64 = 33;

/// Human-like motion tuning (px, px/s, px/s^2, ms).
const TARGET_MARGIN_PX: f32 = 60.0;
const MIN_TARGET_DIST_PX: f32 = 140.0;
const ARRIVE_EPSILON_PX: f32 = 3.0;
const ACCEL_PX_S2: f32 = 5000.0;
const BRAKE_PX_S2: f32 = 6500.0;
const PAUSE_MIN_MS: u64 = 90;
const PAUSE_MAX_MS: u64 = 340;
const CLICK_CHANCE: f32 = 0.35;
const CLICK_DURATION_MS: u64 = 130;
/// Integration clamp: a sleep/resume clock jump must not teleport the peer.
const MAX_STEP_MS: u64 = 100;
/// Per-peer cruise speed base and increment (px/s).
const SPEED_BASE_PX_S: f32 = 600.0;
const SPEED_STEP_PX_S: f32 = 150.0;

/// Virtual-screen rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Bounds {
    pub fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn center(&self) -> (f32, f32) {
        (
            (self.left + self.right) / 2.0,
            (self.top + self.bottom) / 2.0,
        )
    }

    /// Bounds invariant helper; exercised by tests and consumed by the
    /// stage-1 net increment for remote-monitor mapping validation.
    #[allow(dead_code)]
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

/// One emitted sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Emitted {
    /// Peer index (stable per sim).
    pub index: usize,
    pub x: f32,
    pub y: f32,
    pub seq: u32,
    /// Button bit (1 = pressed) while a click window is open.
    pub buttons: u8,
}

/// Deterministic xorshift64* RNG: fixed seeds per peer keep the demo
/// reproducible across runs (and the unit tests stable). Shared with the
/// dev-only sandbox bot sim (same determinism contract).
#[derive(Debug, Clone)]
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform float in `[lo, hi)`.
    pub(crate) fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next_u64() >> 40) as f32 / ((1u32 << 24) as f32);
        lo + (hi - lo) * unit
    }
}

/// Motion state of one peer.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Moving,
    Pausing,
}

#[derive(Debug, Clone)]
struct HumanPeer {
    x: f32,
    y: f32,
    target_x: f32,
    target_y: f32,
    speed_px_s: f32,
    max_speed_px_s: f32,
    phase: Phase,
    pause_until_ms: u64,
    click_until_ms: u64,
    seq: u32,
    last_emit_ms: Option<u64>,
    rng: Rng,
}

/// N deterministic human-like wanderers emitting samples on a shared clock.
#[derive(Debug, Clone)]
pub struct FakePeerSim {
    peers: Vec<HumanPeer>,
    bounds: Bounds,
}

/// Random target inside the margins, at least [`MIN_TARGET_DIST_PX`] away
/// from the current position (deterministic via `rng`; up to 8 attempts,
/// falling back to the last candidate).
fn pick_target(bounds: &Bounds, x: f32, y: f32, rng: &mut Rng) -> (f32, f32) {
    let left = bounds.left + TARGET_MARGIN_PX;
    let right = bounds.right - TARGET_MARGIN_PX;
    let top = bounds.top + TARGET_MARGIN_PX;
    let bottom = bounds.bottom - TARGET_MARGIN_PX;
    if right <= left || bottom <= top {
        return bounds.center(); // degenerate bounds: stay put
    }
    let min_sq = MIN_TARGET_DIST_PX * MIN_TARGET_DIST_PX;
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

/// Advance one peer's motion model by `dt_ms`. Integration happens between
/// emission points; rendered smoothness comes from the receiver interpolation
/// buffer (samples are exact curve points, playback interpolates them).
fn step_peer(peer: &mut HumanPeer, bounds: &Bounds, now_ms: u64, dt_ms: u64) {
    if peer.phase == Phase::Pausing {
        if now_ms >= peer.pause_until_ms {
            let (tx, ty) = pick_target(bounds, peer.x, peer.y, &mut peer.rng);
            peer.target_x = tx;
            peer.target_y = ty;
            peer.speed_px_s = 0.0;
            peer.phase = Phase::Moving;
        }
        return; // stationary while pausing (samples keep the buffer warm)
    }

    let dx = peer.target_x - peer.x;
    let dy = peer.target_y - peer.y;
    let remaining = (dx * dx + dy * dy).sqrt();
    if remaining <= ARRIVE_EPSILON_PX {
        arrive(peer, now_ms);
        return;
    }

    // Brake-limited desired speed: sqrt(2*a*d) arrives at the target at rest.
    let desired = peer
        .max_speed_px_s
        .min((2.0 * BRAKE_PX_S2 * remaining).sqrt());
    let dt_s = dt_ms as f32 / 1000.0;
    let delta = (desired - peer.speed_px_s).clamp(-BRAKE_PX_S2 * dt_s, ACCEL_PX_S2 * dt_s);
    peer.speed_px_s = (peer.speed_px_s + delta).max(0.0);
    let step = peer.speed_px_s * dt_s;
    if step >= remaining {
        peer.x = peer.target_x;
        peer.y = peer.target_y;
        arrive(peer, now_ms);
    } else {
        peer.x += dx / remaining * step;
        peer.y += dy / remaining * step;
    }
}

/// Target reached: rest in a micro-pause, occasionally clicking.
fn arrive(peer: &mut HumanPeer, now_ms: u64) {
    peer.speed_px_s = 0.0;
    peer.phase = Phase::Pausing;
    let span = (PAUSE_MAX_MS - PAUSE_MIN_MS) as f32;
    peer.pause_until_ms = now_ms + PAUSE_MIN_MS + peer.rng.range(0.0, span) as u64;
    if peer.rng.range(0.0, 1.0) < CLICK_CHANCE {
        peer.click_until_ms = now_ms + CLICK_DURATION_MS;
    }
}

impl FakePeerSim {
    pub fn new(count: usize, bounds: Bounds) -> Self {
        let (cx, cy) = bounds.center();
        let peers = (0..count)
            .map(|i| {
                let mut rng =
                    Rng(0x9E37_79B9_7F4A_7C15
                        ^ ((i as u64 + 1).wrapping_mul(0x2545_F491_4F6C_DD1D)));
                // Staggered start near the center; first target picked right
                // away so the very first emission already moves.
                let angle = rng.range(0.0, std::f32::consts::TAU);
                let radius = rng.range(0.0, 200.0);
                let x = cx + angle.cos() * radius;
                let y = cy + angle.sin() * radius;
                let (target_x, target_y) = pick_target(&bounds, x, y, &mut rng);
                HumanPeer {
                    x,
                    y,
                    target_x,
                    target_y,
                    speed_px_s: 0.0,
                    max_speed_px_s: SPEED_BASE_PX_S + SPEED_STEP_PX_S * i as f32,
                    phase: Phase::Moving,
                    pause_until_ms: 0,
                    click_until_ms: 0,
                    seq: 0,
                    last_emit_ms: None,
                    rng,
                }
            })
            .collect();
        Self { peers, bounds }
    }

    /// Advance the simulation; returns samples for peers due to emit.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Emitted> {
        let mut out = Vec::new();
        for (index, peer) in self.peers.iter_mut().enumerate() {
            let due = match peer.last_emit_ms {
                None => true,
                Some(last) => now_ms.saturating_sub(last) >= EMIT_INTERVAL_MS,
            };
            if !due {
                continue;
            }
            let dt_ms = peer
                .last_emit_ms
                .map(|last| now_ms.saturating_sub(last).min(MAX_STEP_MS))
                .unwrap_or(0);
            peer.last_emit_ms = Some(now_ms);
            peer.seq = peer.seq.wrapping_add(1);
            step_peer(peer, &self.bounds, now_ms, dt_ms);
            let buttons = u8::from(now_ms < peer.click_until_ms);
            out.push(Emitted {
                index,
                x: peer.x,
                y: peer.y,
                seq: peer.seq,
                buttons,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> Bounds {
        // Dual-monitor virtual screen (secondary to the left, negative coords).
        Bounds::new(-2560.0, 0.0, 2560.0, 1440.0)
    }

    /// Run the sim at a fixed tick grid and collect (t, emitted) per peer.
    fn run(sim: &mut FakePeerSim, end_ms: u64, step_ms: u64) -> Vec<Vec<(u64, Emitted)>> {
        let mut per_peer: Vec<Vec<(u64, Emitted)>> = (0..3).map(|_| Vec::new()).collect();
        let mut t = 0u64;
        while t <= end_ms {
            for emitted in sim.tick(t) {
                per_peer[emitted.index].push((t, emitted));
            }
            t += step_ms;
        }
        per_peer
    }

    #[test]
    fn first_tick_emits_every_peer_once() {
        let mut sim = FakePeerSim::new(3, bounds());
        let emitted = sim.tick(0);
        assert_eq!(emitted.len(), 3);
        let indices: Vec<usize> = emitted.iter().map(|e| e.index).collect();
        assert_eq!(indices, vec![0, 1, 2]);
        assert!(emitted.iter().all(|e| e.seq == 1));
    }

    #[test]
    fn emission_cadence_is_30hz() {
        let mut sim = FakePeerSim::new(3, bounds());
        assert_eq!(sim.tick(0).len(), 3);
        assert!(sim.tick(10).is_empty());
        assert_eq!(sim.tick(EMIT_INTERVAL_MS).len(), 3);
        assert!(sim.tick(EMIT_INTERVAL_MS + 32).is_empty());
        assert_eq!(sim.tick(EMIT_INTERVAL_MS + 33).len(), 3);
    }

    #[test]
    fn positions_stay_within_bounds() {
        let mut sim = FakePeerSim::new(3, bounds());
        let b = bounds();
        for t in (0..50_000u64).step_by(97) {
            for e in sim.tick(t) {
                assert!(
                    b.contains(e.x, e.y),
                    "peer {} escaped bounds at ({}, {})",
                    e.index,
                    e.x,
                    e.y
                );
            }
        }
    }

    #[test]
    fn simulation_is_deterministic() {
        let mut a = FakePeerSim::new(3, bounds());
        let mut b = FakePeerSim::new(3, bounds());
        for t in [0u64, 33, 66, 1000, 5000] {
            assert_eq!(a.tick(t), b.tick(t));
        }
    }

    #[test]
    fn seq_increases_per_peer() {
        let mut sim = FakePeerSim::new(1, bounds());
        for expected in 1..=5u32 {
            let emitted = sim.tick(expected as u64 * EMIT_INTERVAL_MS);
            assert_eq!(emitted[0].seq, expected);
        }
    }

    /// The speed profile must ease in from rest: the first inter-sample
    /// displacements grow while the peer accelerates toward cruise speed.
    #[test]
    fn speed_ramps_up_from_rest() {
        let mut sim = FakePeerSim::new(3, bounds());
        let per_peer = run(&mut sim, 300, 16);
        for series in &per_peer {
            assert!(series.len() >= 3, "need at least 3 emissions");
            let first = (series[1].1.x - series[0].1.x).hypot(series[1].1.y - series[0].1.y);
            let second = (series[2].1.x - series[1].1.x).hypot(series[2].1.y - series[1].1.y);
            assert!(
                second > first,
                "displacement must grow during acceleration: {first} -> {second}"
            );
        }
    }

    /// Peers rest in micro-pauses between targets: some peer emits the same
    /// position in consecutive samples within a few seconds.
    #[test]
    fn micro_pauses_occur() {
        let mut sim = FakePeerSim::new(3, bounds());
        let per_peer = run(&mut sim, 8_000, 16);
        let paused = per_peer.iter().any(|series| {
            series
                .windows(2)
                .any(|w| w[0].1.x == w[1].1.x && w[0].1.y == w[1].1.y)
        });
        assert!(paused, "expected at least one micro-pause in 8 s");
    }

    /// Rare clicks happen: the button bit rises for some peer over 30 s
    /// (arrival-anchored, ~35% per arrival, deterministic seeds).
    #[test]
    fn occasional_clicks_are_emitted() {
        let mut sim = FakePeerSim::new(3, bounds());
        let per_peer = run(&mut sim, 30_000, 16);
        let clicked = per_peer
            .iter()
            .any(|series| series.iter().any(|(_, e)| e.buttons == 1));
        assert!(clicked, "expected at least one click in 30 s");
    }

    /// Displacement between emissions never exceeds the peer's cruise speed
    /// times the emission interval (speed cap respected through braking).
    #[test]
    fn displacement_respects_speed_cap() {
        let mut sim = FakePeerSim::new(3, bounds());
        let per_peer = run(&mut sim, 20_000, 16);
        for (index, series) in per_peer.iter().enumerate() {
            let cap = SPEED_BASE_PX_S + SPEED_STEP_PX_S * index as f32;
            let max_ms = series
                .windows(2)
                .map(|w| w[1].0 - w[0].0)
                .max()
                .unwrap_or(EMIT_INTERVAL_MS);
            let budget = cap * (max_ms as f32 / 1000.0) + ARRIVE_EPSILON_PX;
            for w in series.windows(2) {
                let dx = w[1].1.x - w[0].1.x;
                let dy = w[1].1.y - w[0].1.y;
                assert!(
                    dx.hypot(dy) <= budget,
                    "peer {index} exceeded the speed cap: {} > {budget}",
                    dx.hypot(dy)
                );
            }
        }
    }
}
