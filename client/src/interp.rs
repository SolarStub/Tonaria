//! Adaptive cursor netcode: sender cadence/brake policy + receiver
//! interpolation buffer + damped dead-reckoning + visual error blending.
//!
//! Pure logic, no WinAPI or network:
//! - [`PosSender`]: adaptive active send rate scaled by room peer count
//!   (60 Hz for 2-4 peers, 45 Hz for 5-8, 30 Hz for 9-16; slow-drift
//!   throttle), immediate braking/turn flush, and a 20 ms stop-confirmation
//!   packet so abrupt stops arrive before the receiver buffer runs dry.
//! - [`PeerMotion`]: unwraps sender-side `ts_ms: u16` onto a monotonic
//!   timeline, tracks clock offset + transit-delta network jitter (immune to
//!   150 ms idle keepalives), adapts playback delay (36-150 ms) to active
//!   cadence and jitter, interpolates with a monotone cubic Hermite spline
//!   (Fritsch-Carlson: zero overshoot on sharp stops/edges), extrapolates
//!   gaps with exponentially damped velocity (80 ms cap, 35 ms decay tau),
//!   and blends recovery discontinuities smoothly via [`ErrorBlender`] (zero
//!   hard teleports).
//! - Stale helpers (`STALE_MS` / `STALE_REMOVE_MS` / `breathing_alpha`).
//!
//! Wire contract: `PROTOCOL.md` (seq ordering, ts_ms, stale thresholds).

use std::collections::VecDeque;

/// Playback delay bounds (ms) and the jitter gain applied to the delay.
pub const DELAY_MIN_MS: f64 = 36.0;
pub const DELAY_MAX_MS: f64 = 150.0;
/// Base delay floor ceiling for 30 Hz senders when jitter is zero.
const BASE_DELAY_MAX_MS: f64 = 55.0;
/// Multiplier from active sender interval EWMA to zero-jitter base delay.
const INTERVAL_DELAY_FACTOR: f64 = 1.45;
pub const JITTER_GAIN: f64 = 2.5;

/// Dead-reckoning cap (ms): extrapolate at most this far past the last sample.
pub const DEAD_RECKON_MAX_MS: f64 = 80.0;
/// Exponential velocity decay constant (ms) during dead reckoning: a real
/// human hand decelerates rapidly if no new motion arrives.
pub const DEAD_RECKON_TAU_MS: f32 = 35.0;

/// Minimum sender-time span (ms) used to estimate end velocity (guards
/// against dividing by tiny dt on bunched samples).
const VELOCITY_MIN_DT_MS: u64 = 10;
/// Maximum sender-time lookback (ms) for end velocity (stale keepalives
/// contribute zero velocity).
const VELOCITY_MAX_WINDOW_MS: u64 = 65;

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

/// Visual error blender decay time constant (ms): absorbs recovery jumps
/// after packet loss / dead reckoning over ~2-4 frames with zero lag added
/// to normal continuous interpolation.
pub const ERROR_BLEND_TAU_MS: f32 = 35.0;
/// Maximum discontinuity absorbed by the blender (px); larger warps snap
/// quickly instead of dragging across monitors.
const ERROR_BLEND_MAX_PX: f32 = 350.0;
/// Error magnitude below which the residual snaps to exact zero (keeps
/// demand-driven idle CPU at ~0%).
const ERROR_BLEND_EPS_PX: f32 = 0.25;

/// Sender POS policy constants (PROTOCOL.md).
pub const POS_MOVE_THRESHOLD_PX: i32 = 2;
pub const POS_KEEPALIVE_MS: u64 = 150;
/// Active POS cadence tiers by peer count (excluding self):
/// 2-4 room members -> 60 Hz, 5-8 -> 45 Hz, 9-16 -> 30 Hz.
pub const POS_INTERVAL_SMALL_ROOM_MS: u64 = 16;
pub const POS_INTERVAL_MEDIUM_ROOM_MS: u64 = 22;
pub const POS_INTERVAL_LARGE_ROOM_MS: u64 = 33;
/// Minimum interval for urgent turn/brake/stop flushes (~111 Hz ceiling,
/// strictly inside the server's 120 POS/s sustained budget).
pub const POS_BRAKE_MIN_INTERVAL_MS: u64 = 9;
/// Stillness duration (ms) after active movement that triggers an immediate
/// final stop-confirmation packet (avoids false stops between 125 Hz mouse
/// reports on 165 Hz displays while arriving before the receiver buffer empties).
pub const POS_STOP_SETTLE_MS: u64 = 20;
/// Below this cursor speed (px/s), gentle drift relaxes to 30 Hz to save bandwidth.
const POS_SLOW_DRIFT_SPEED_PX_S: f32 = 120.0;
/// Minimum prior speed (px/s) for a sharp reversal/deceleration bypass flush.
const POS_SHARP_BRAKE_MIN_PRIOR_PX_S: f32 = 400.0;
/// Speed drop ratio (< 35% of prior speed) that qualifies as sudden braking.
const POS_SHARP_DECEL_RATIO: f32 = 0.35;

/// Adaptive active POS send interval (ms) for `peer_count` remote peers in the
/// room (total members = `peer_count + 1`). Pure + unit-tested.
pub fn adaptive_pos_interval_ms(peer_count: usize) -> u64 {
    match peer_count {
        0..=3 => POS_INTERVAL_SMALL_ROOM_MS,
        4..=7 => POS_INTERVAL_MEDIUM_ROOM_MS,
        _ => POS_INTERVAL_LARGE_ROOM_MS,
    }
}

/// Event-driven local POS send scheduler with adaptive room tickrate,
/// sharp-turn/deceleration bypass, and stop-confirmation flush. Pure.
#[derive(Debug, Default, Clone)]
pub struct PosSender {
    last_sent: Option<(i32, i32, u64)>,
    last_cursor: Option<(i32, i32)>,
    last_move_ms: u64,
    last_vel: (f32, f32),
    moving: bool,
}

impl PosSender {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear state on rejoin / sleep-resume discontinuity.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Decide whether a `POS` packet should be emitted at `now_ms` for local
    /// cursor `(x, y)` given `peer_count` remote peers in the room.
    ///
    /// Call [`Self::mark_sent`] only after the packet is actually queued
    /// (e.g. skipped ticks during inter-monitor gaps must not advance the gate).
    pub fn should_send(&mut self, now_ms: u64, x: i32, y: i32, peer_count: usize) -> bool {
        if self.last_cursor.is_none_or(|(cx, cy)| cx != x || cy != y) {
            self.last_move_ms = now_ms;
            self.last_cursor = Some((x, y));
        }

        let Some((sx, sy, sent_ms)) = self.last_sent else {
            return true;
        };

        let dx = x - sx;
        let dy = y - sy;
        let dt_ms = now_ms.saturating_sub(sent_ms);
        let moved = dx.abs() > POS_MOVE_THRESHOLD_PX || dy.abs() > POS_MOVE_THRESHOLD_PX;

        if moved {
            let base = adaptive_pos_interval_ms(peer_count);
            if dt_ms == 0 {
                return false;
            }
            let dt_s = dt_ms as f32 / 1000.0;
            let vx = dx as f32 / dt_s;
            let vy = dy as f32 / dt_s;
            let speed = (vx * vx + vy * vy).sqrt();

            // Sharp direction reversal (> 90 deg) or sudden deceleration bypasses
            // the normal cadence (gated at POS_BRAKE_MIN_INTERVAL_MS).
            let last_speed =
                (self.last_vel.0 * self.last_vel.0 + self.last_vel.1 * self.last_vel.1).sqrt();
            if dt_ms >= POS_BRAKE_MIN_INTERVAL_MS && last_speed >= POS_SHARP_BRAKE_MIN_PRIOR_PX_S {
                let reversed = vx * self.last_vel.0 + vy * self.last_vel.1 < 0.0;
                let sharp_decel = speed < last_speed * POS_SHARP_DECEL_RATIO;
                if reversed || sharp_decel {
                    return true;
                }
            }

            let target_interval = if speed < POS_SLOW_DRIFT_SPEED_PX_S {
                base.max(POS_INTERVAL_LARGE_ROOM_MS)
            } else {
                base
            };
            dt_ms >= target_interval
        } else {
            // Immediate stop-confirmation flush once cursor has settled after movement.
            if self.moving
                && now_ms.saturating_sub(self.last_move_ms) >= POS_STOP_SETTLE_MS
                && dt_ms >= POS_BRAKE_MIN_INTERVAL_MS
            {
                return true;
            }
            dt_ms >= POS_KEEPALIVE_MS
        }
    }

    /// Record that a `POS` packet was emitted for `(x, y)` at `now_ms`.
    pub fn mark_sent(&mut self, now_ms: u64, x: i32, y: i32) {
        if let Some((sx, sy, sent_ms)) = self.last_sent {
            let dx = x - sx;
            let dy = y - sy;
            let dt_ms = now_ms.saturating_sub(sent_ms);
            let moved = dx.abs() > POS_MOVE_THRESHOLD_PX || dy.abs() > POS_MOVE_THRESHOLD_PX;
            if moved && dt_ms > 0 {
                let dt_s = dt_ms as f32 / 1000.0;
                self.last_vel = (dx as f32 / dt_s, dy as f32 / dt_s);
                self.moving = true;
            } else {
                self.last_vel = (0.0, 0.0);
                self.moving = false;
            }
        } else {
            self.last_vel = (0.0, 0.0);
            self.moving = false;
        }
        self.last_sent = Some((x, y, now_ms));
    }
}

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
const MAX_VELOCITY: f32 = 5_000.0;

/// EWMA weights for transit-delta jitter, active interval, and clock offset.
const EWMA_ALPHA: f64 = 0.15;
const CLOCK_FAST_ALPHA: f64 = 0.25;
const CLOCK_SLOW_ALPHA: f64 = 0.05;
/// Sudden offset jump (ms) treated as a clock discontinuity only after
/// [`CLOCK_SNAP_STREAK`] consecutive packets agree (so a single >500 ms
/// Wi-Fi/bufferbloat spike never snaps playback backwards).
const CLOCK_SNAP_MS: f64 = 500.0;
const CLOCK_SNAP_STREAK: u8 = 3;
/// Cap on per-packet offset error fed into slow upward drift (ms), preventing
/// one huge delayed spike from dragging `clock_offset_ms` far upward.
const CLOCK_DRIFT_CLAMP_MS: f64 = 200.0;
/// Intervals longer than this (ms) are treated as idle keepalives and excluded
/// from the active-cadence estimator.
const ACTIVE_INTERVAL_CAP_MS: f64 = 65.0;

/// Playback regime used to produce a rendered sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackMode {
    /// Playback clock has not yet passed the earliest buffered sample.
    Warmup,
    /// True interpolation (monotone Hermite or lerp) between two received samples.
    Interp,
    /// Exponentially damped dead-reckoning past the latest received sample.
    Predict,
    /// Frozen at the damped dead-reckoning cap past [`DEAD_RECKON_MAX_MS`].
    Freeze,
}

/// Rendered cursor position paired with its playback regime.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackSample {
    pub x: f32,
    pub y: f32,
    pub mode: PlaybackMode,
}

/// One received position sample fed into [`PeerMotion::push`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Receiver-side monotonic arrival time (ms).
    pub recv_ms: u64,
    /// Sender-side wire timestamp (`ts_ms` u16, wraps mod 65536).
    pub sender_ts_ms: u16,
    pub x: f32,
    pub y: f32,
    /// Per-sender wire `u16` sequence; samples with seq <= last accepted
    /// (wrap-aware mod 65536) are dropped.
    pub seq: u16,
}

/// Internal buffered sample with unwrapped monotonic sender timestamp.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BufferedSample {
    recv_ms: u64,
    sender_ms: u64,
    x: f32,
    y: f32,
}

/// True when `a` is at or behind `b` in wrap-around `u16` sequence order
/// (valid for monotonic sequences spanning less than half the 16-bit space).
fn seq_at_or_before(a: u16, b: u16) -> bool {
    a == b || (a.wrapping_sub(b) & 0x8000) != 0
}

/// Pure visual error blender: absorbs recovery discontinuities (leaving
/// `Predict`/`Freeze` or receiving a fresh sample while in `Predict`/`Freeze`)
/// into a decaying offset so packet loss never causes a single-frame teleport,
/// while adding zero latency to continuous `Interp -> Interp` motion.
#[derive(Debug, Default, Clone)]
struct ErrorBlender {
    err_x: f32,
    err_y: f32,
    last_disp: Option<(f32, f32)>,
    last_mode: Option<PlaybackMode>,
    last_gen: u64,
    last_now_ms: u64,
}

impl ErrorBlender {
    fn apply(&mut self, now_ms: u64, raw: PlaybackSample, sample_gen: u64) -> PlaybackSample {
        let Some((prev_x, prev_y)) = self.last_disp else {
            self.last_disp = Some((raw.x, raw.y));
            self.last_mode = Some(raw.mode);
            self.last_gen = sample_gen;
            self.last_now_ms = now_ms;
            return raw;
        };

        let dt_ms = now_ms.saturating_sub(self.last_now_ms).min(100) as f32;
        self.last_now_ms = now_ms;

        // Absorb discontinuity ONLY when recovering out of Predict/Freeze or
        // when a new packet arrives while already predicting/frozen.
        let prev_predicted = matches!(
            self.last_mode,
            Some(PlaybackMode::Predict | PlaybackMode::Freeze)
        );
        let discontinuity = (prev_predicted && raw.mode == PlaybackMode::Interp)
            || (prev_predicted && sample_gen != self.last_gen);

        if discontinuity {
            let mut ex = prev_x - raw.x;
            let mut ey = prev_y - raw.y;
            let mag = (ex * ex + ey * ey).sqrt();
            if mag > ERROR_BLEND_MAX_PX {
                let scale = ERROR_BLEND_MAX_PX / mag;
                ex *= scale;
                ey *= scale;
            }
            self.err_x = ex;
            self.err_y = ey;
        }

        // Exponentially decay any active error offset.
        if self.err_x != 0.0 || self.err_y != 0.0 {
            if dt_ms > 0.0 {
                let decay = (-dt_ms / ERROR_BLEND_TAU_MS).exp();
                self.err_x *= decay;
                self.err_y *= decay;
            }
            if (self.err_x * self.err_x + self.err_y * self.err_y).sqrt() < ERROR_BLEND_EPS_PX {
                self.err_x = 0.0;
                self.err_y = 0.0;
            }
        }

        let disp = PlaybackSample {
            x: raw.x + self.err_x,
            y: raw.y + self.err_y,
            mode: raw.mode,
        };
        self.last_disp = Some((disp.x, disp.y));
        self.last_mode = Some(raw.mode);
        self.last_gen = sample_gen;
        disp
    }
}

/// Interpolation state for one peer. Samples carry receiver arrival time and
/// wrapping 16-bit sender timestamps; wrap-aware `u16` seq guards duplicates.
#[derive(Debug, Clone)]
pub struct PeerMotion {
    samples: VecDeque<BufferedSample>,
    last_seq: u16,
    last_sender_ts16: Option<u16>,
    sender_ts_unwrapped: u64,
    clock_offset_ms: f64,
    clock_jump_streak: u8,
    delay_ms: f64,
    jitter_ewma_ms: f64,
    active_interval_ewma_ms: f64,
    sample_gen: u64,
    blender: ErrorBlender,
}

impl PeerMotion {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            last_seq: 0,
            last_sender_ts16: None,
            sender_ts_unwrapped: 0,
            clock_offset_ms: 0.0,
            clock_jump_streak: 0,
            delay_ms: DELAY_MIN_MS,
            jitter_ewma_ms: 0.0,
            active_interval_ewma_ms: 0.0,
            sample_gen: 0,
            blender: ErrorBlender::default(),
        }
    }

    /// Current playback delay (ms); exposed for tests and telemetry.
    #[allow(dead_code)]
    pub fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    /// Current transit-delta jitter EWMA estimate (ms); exposed for tests and telemetry.
    #[allow(dead_code)]
    pub fn jitter_ewma_ms(&self) -> f64 {
        self.jitter_ewma_ms
    }

    /// Reset to a fresh state (sleep/resume resync): samples, the seq gate,
    /// clock offset, jitter/delay estimates, and error blender are all stale
    /// across a clock discontinuity (MASTER_PLAN §4 "Sleep/hibernate").
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Accept a sample; returns false when dropped as stale/duplicate.
    /// Seq comparison is wrap-aware on wire `u16` (`65535 -> 0`).
    pub fn push(&mut self, sample: Sample) -> bool {
        if !self.samples.is_empty() && seq_at_or_before(sample.seq, self.last_seq) {
            return false;
        }

        // Unwrap 16-bit sender timestamp onto a monotonic 64-bit sender clock.
        // Only update `last_sender_ts16` on init or accepted forward deltas:
        // overwriting it on a backwards/glitched timestamp would inject huge
        // phantom forward time on the next valid packet.
        let sender_ms = if let Some(prev_ts16) = self.last_sender_ts16 {
            let delta = sample.sender_ts_ms.wrapping_sub(prev_ts16);
            if delta < 0x8000 {
                self.sender_ts_unwrapped =
                    self.sender_ts_unwrapped.saturating_add(u64::from(delta));
                self.last_sender_ts16 = Some(sample.sender_ts_ms);
            }
            self.sender_ts_unwrapped
        } else {
            self.sender_ts_unwrapped = u64::from(sample.sender_ts_ms);
            self.last_sender_ts16 = Some(sample.sender_ts_ms);
            self.sender_ts_unwrapped
        };

        let sample_offset = sample.recv_ms as f64 - sender_ms as f64;
        if let Some(last) = self.samples.back().copied() {
            let recv_delta = sample.recv_ms.saturating_sub(last.recv_ms) as f64;
            let sender_delta = sender_ms.saturating_sub(last.sender_ms) as f64;

            // True network transit jitter (RFC 3550): idle pauses advance both
            // clocks equally, so keepalives contribute 0 jitter!
            let transit_jitter = (recv_delta - sender_delta).abs();
            self.jitter_ewma_ms =
                (1.0 - EWMA_ALPHA) * self.jitter_ewma_ms + EWMA_ALPHA * transit_jitter;

            // Track active sender cadence (ignore 150 ms keepalive gaps).
            if sender_delta > 0.0 && sender_delta <= ACTIVE_INTERVAL_CAP_MS {
                if self.active_interval_ewma_ms == 0.0 {
                    self.active_interval_ewma_ms = sender_delta;
                } else {
                    self.active_interval_ewma_ms = (1.0 - EWMA_ALPHA)
                        * self.active_interval_ewma_ms
                        + EWMA_ALPHA * sender_delta;
                }
            }

            // Asymmetric clock-offset tracking: follow lower transit times
            // quickly (baseline one-way latency) and drift up slowly (clamped)
            // so a single >500 ms delayed spike never jumps playback backwards.
            // A sustained discontinuity (>= CLOCK_SNAP_STREAK consecutive
            // packets) snaps cleanly and prunes stale pre-jump samples.
            let offset_err = sample_offset - self.clock_offset_ms;
            if offset_err.abs() > CLOCK_SNAP_MS {
                self.clock_jump_streak = self.clock_jump_streak.saturating_add(1);
                if self.clock_jump_streak >= CLOCK_SNAP_STREAK {
                    self.clock_offset_ms = sample_offset;
                    self.clock_jump_streak = 0;
                    self.samples.clear();
                } else {
                    let clamped = offset_err.clamp(-CLOCK_DRIFT_CLAMP_MS, CLOCK_DRIFT_CLAMP_MS);
                    let alpha = if clamped < 0.0 {
                        CLOCK_FAST_ALPHA
                    } else {
                        CLOCK_SLOW_ALPHA
                    };
                    self.clock_offset_ms += alpha * clamped;
                }
            } else {
                self.clock_jump_streak = 0;
                if offset_err < 0.0 {
                    self.clock_offset_ms += CLOCK_FAST_ALPHA * offset_err;
                } else {
                    self.clock_offset_ms += CLOCK_SLOW_ALPHA * offset_err;
                }
            }

            let base_delay = if self.active_interval_ewma_ms > 0.0 {
                (self.active_interval_ewma_ms * INTERVAL_DELAY_FACTOR)
                    .clamp(DELAY_MIN_MS, BASE_DELAY_MAX_MS)
            } else {
                DELAY_MIN_MS
            };
            self.delay_ms =
                (base_delay + JITTER_GAIN * self.jitter_ewma_ms).clamp(DELAY_MIN_MS, DELAY_MAX_MS);
        } else {
            self.clock_offset_ms = sample_offset;
            self.clock_jump_streak = 0;
            self.delay_ms = DELAY_MIN_MS;
        }

        self.samples.push_back(BufferedSample {
            recv_ms: sample.recv_ms,
            sender_ms,
            x: sample.x,
            y: sample.y,
        });
        while self.samples.len() > SAMPLE_CAPACITY {
            self.samples.pop_front();
        }
        self.last_seq = sample.seq;
        self.sample_gen = self.sample_gen.wrapping_add(1);
        true
    }

    /// Position to render at `now_ms` (raw stateless evaluation); `None` only
    /// when the buffer is empty.
    #[allow(dead_code)]
    pub fn render_at(&self, now_ms: u64) -> Option<(f32, f32)> {
        self.render_sample(now_ms).map(|s| (s.x, s.y))
    }

    /// Raw position plus active playback regime (`Warmup`/`Interp`/`Predict`/
    /// `Freeze`) at `now_ms`; `None` only when the buffer is empty.
    pub fn render_sample(&self, now_ms: u64) -> Option<PlaybackSample> {
        let first = *self.samples.front()?;
        let last = *self.samples.back()?;
        let target = (now_ms as f64 - self.clock_offset_ms - self.delay_ms).max(0.0);

        if target <= first.sender_ms as f64 {
            return Some(PlaybackSample {
                x: first.x,
                y: first.y,
                mode: PlaybackMode::Warmup,
            });
        }
        if target >= last.sender_ms as f64 {
            let age_ms = (target - last.sender_ms as f64) as f32;
            let (vx, vy) = self.velocity();
            let (eff_s, mode) = if age_ms > DEAD_RECKON_MAX_MS as f32 {
                (
                    damped_travel_s(DEAD_RECKON_MAX_MS as f32),
                    PlaybackMode::Freeze,
                )
            } else {
                (damped_travel_s(age_ms), PlaybackMode::Predict)
            };
            return Some(PlaybackSample {
                x: last.x + vx * eff_s,
                y: last.y + vy * eff_s,
                mode,
            });
        }

        // Bracketing segment on the sender timeline: monotone cubic Hermite
        // (Fritsch-Carlson) when a 4-point window is available (smooth arcs
        // with guaranteed zero overshoot on stops/reversals), lerp otherwise.
        let mut prev_idx = 0usize;
        let mut next_idx = None;
        for (index, sample) in self.samples.iter().enumerate() {
            if (sample.sender_ms as f64) <= target {
                prev_idx = index;
            } else {
                next_idx = Some(index);
                break;
            }
        }
        let next_idx = next_idx?;
        let prev = self.samples[prev_idx];
        let next = self.samples[next_idx];
        let span = next.sender_ms.saturating_sub(prev.sender_ms);
        let ratio = if span > 0 {
            ((target - prev.sender_ms as f64) / span as f64) as f32
        } else {
            0.0
        };
        let (x, y) = if ratio <= 0.0 || ratio >= 1.0 {
            lerp_point(prev, next, ratio)
        } else {
            match (
                prev_idx
                    .checked_sub(1)
                    .and_then(|index| self.samples.get(index).copied()),
                self.samples.get(next_idx + 1).copied(),
            ) {
                (Some(p0), Some(p3)) => monotone_hermite_point(p0, prev, next, p3, ratio),
                _ => lerp_point(prev, next, ratio),
            }
        };
        Some(PlaybackSample {
            x,
            y,
            mode: PlaybackMode::Interp,
        })
    }

    /// Position to render at `now_ms` with smooth visual discontinuity
    /// blending (zero hard teleports on packet-loss / dead-reckoning recovery).
    pub fn render_blended(&mut self, now_ms: u64) -> Option<PlaybackSample> {
        let raw = self.render_sample(now_ms)?;
        Some(self.blender.apply(now_ms, raw, self.sample_gen))
    }

    /// Milliseconds since the last accepted sample arrived (receiver clock);
    /// `None` while the buffer is empty. Consumed by the stale-peer indicator.
    pub fn age_ms(&self, now_ms: u64) -> Option<u64> {
        self.samples
            .back()
            .map(|last| now_ms.saturating_sub(last.recv_ms))
    }

    /// Locally estimated end velocity (px/s) on the sender timeline, using a
    /// lookback window of at least [`VELOCITY_MIN_DT_MS`] (guards against tiny
    /// dt spikes) and at most [`VELOCITY_MAX_WINDOW_MS`] (stale keepalives
    /// report zero velocity).
    fn velocity(&self) -> (f32, f32) {
        let len = self.samples.len();
        if len < 2 {
            return (0.0, 0.0);
        }
        let last = self.samples[len - 1];
        let mut chosen = None;
        for idx in (0..len - 1).rev() {
            let prev = self.samples[idx];
            let dt = last.sender_ms.saturating_sub(prev.sender_ms);
            if dt > VELOCITY_MAX_WINDOW_MS {
                break;
            }
            if dt >= VELOCITY_MIN_DT_MS {
                chosen = Some((prev, dt));
                break;
            }
        }
        let Some((prev, dt_ms)) = chosen else {
            return (0.0, 0.0);
        };
        let dt_s = dt_ms as f32 / 1000.0;
        let vx = (last.x - prev.x) / dt_s;
        let vy = (last.y - prev.y) / dt_s;
        let speed = (vx * vx + vy * vy).sqrt();
        if speed > MAX_VELOCITY {
            let scale = MAX_VELOCITY / speed;
            (vx * scale, vy * scale)
        } else {
            (vx, vy)
        }
    }
}

/// Effective travel time (seconds) for exponentially damped dead reckoning:
/// integral of `exp(-t / tau)` over `[0, age_ms]`.
fn damped_travel_s(age_ms: f32) -> f32 {
    if age_ms <= 0.0 {
        return 0.0;
    }
    let tau_s = DEAD_RECKON_TAU_MS / 1000.0;
    tau_s * (1.0 - (-age_ms / DEAD_RECKON_TAU_MS).exp())
}

/// Linear interpolation between two samples at parameter `ratio`.
fn lerp_point(a: BufferedSample, b: BufferedSample, ratio: f32) -> (f32, f32) {
    (a.x + (b.x - a.x) * ratio, a.y + (b.y - a.y) * ratio)
}

/// Fritsch-Carlson monotone cubic tangent (per-axis, velocity units px/ms)
/// between adjacent secants `d_left` and `d_right`:
/// - Zero at any local extremum, direction reversal, or flat stop (`d_left * d_right <= 0`).
/// - Weighted harmonic mean clamped to `3 * min(|d_left|, |d_right|)` otherwise,
///   guaranteeing zero overshoot beyond `[prev, next]` while preserving smooth
///   curved arcs.
fn monotone_tangent(d_left: f32, d_right: f32, dt_left: f32, dt_right: f32) -> f32 {
    if !d_left.is_finite() || !d_right.is_finite() || d_left * d_right <= 0.0 {
        return 0.0;
    }
    // Non-uniform-time Brodlie weighted harmonic mean, then Fritsch-Carlson clamp.
    let w1 = 2.0 * dt_right + dt_left;
    let w2 = dt_right + 2.0 * dt_left;
    let slope = (w1 + w2) / (w1 / d_left + w2 / d_right);
    let max_mag = 3.0 * d_left.abs().min(d_right.abs());
    slope.clamp(-max_mag, max_mag)
}

/// Monotone cubic Hermite evaluation over `prev -> next` at `ratio` in `(0, 1)`.
/// Guaranteed to stay inside the axis-aligned bounding box of `(prev, next)`
/// (zero overshoot on abrupt braking or screen-edge hits).
fn monotone_hermite_point(
    p0: BufferedSample,
    prev: BufferedSample,
    next: BufferedSample,
    p3: BufferedSample,
    ratio: f32,
) -> (f32, f32) {
    let dt0 = prev.sender_ms.saturating_sub(p0.sender_ms) as f32;
    let dt1 = next.sender_ms.saturating_sub(prev.sender_ms) as f32;
    let dt2 = p3.sender_ms.saturating_sub(next.sender_ms) as f32;
    if dt0 <= 0.0 || dt1 <= 0.0 || dt2 <= 0.0 {
        return lerp_point(prev, next, ratio);
    }

    let d0_x = (prev.x - p0.x) / dt0;
    let d1_x = (next.x - prev.x) / dt1;
    let d2_x = (p3.x - next.x) / dt2;
    let m1_x = monotone_tangent(d0_x, d1_x, dt0, dt1) * dt1;
    let m2_x = monotone_tangent(d1_x, d2_x, dt1, dt2) * dt1;

    let d0_y = (prev.y - p0.y) / dt0;
    let d1_y = (next.y - prev.y) / dt1;
    let d2_y = (p3.y - next.y) / dt2;
    let m1_y = monotone_tangent(d0_y, d1_y, dt0, dt1) * dt1;
    let m2_y = monotone_tangent(d1_y, d2_y, dt1, dt2) * dt1;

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

// ---------------------------------------------------------------------------
// Dev-only legacy netcode (pre-overhaul baseline for live A/B comparison in
// `--net-debug`; compiled out of release builds).
// ---------------------------------------------------------------------------

#[cfg(feature = "dev")]
const LEGACY_DELAY_MIN_MS: f64 = 60.0;
#[cfg(feature = "dev")]
const LEGACY_DELAY_MAX_MS: f64 = 150.0;
#[cfg(feature = "dev")]
const LEGACY_JITTER_GAIN: f64 = 2.0;
#[cfg(feature = "dev")]
const LEGACY_EWMA_ALPHA: f64 = 0.2;
#[cfg(feature = "dev")]
const LEGACY_DEAD_RECKON_MAX_MS: f64 = 200.0;
#[cfg(feature = "dev")]
const LEGACY_MAX_VELOCITY: f32 = 8_000.0;
#[cfg(feature = "dev")]
const LEGACY_POS_MIN_INTERVAL_MS: u64 = 33;

/// Dev-only faithful replica of the pre-overhaul POS sender (> 2 px @ 30 Hz
/// cap, 150 ms idle keepalive, no brake/stop flush).
#[cfg(feature = "dev")]
#[derive(Debug, Default, Clone)]
pub struct LegacyPosSender {
    last_sent: Option<(i32, i32)>,
    last_sent_ms: u64,
}

#[cfg(feature = "dev")]
impl LegacyPosSender {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn should_send(&self, now_ms: u64, x: i32, y: i32) -> bool {
        let Some((lx, ly)) = self.last_sent else {
            return true;
        };
        let moved =
            (lx - x).abs() > POS_MOVE_THRESHOLD_PX || (ly - y).abs() > POS_MOVE_THRESHOLD_PX;
        let min_interval = if moved {
            LEGACY_POS_MIN_INTERVAL_MS
        } else {
            POS_KEEPALIVE_MS
        };
        now_ms.saturating_sub(self.last_sent_ms) >= min_interval
    }

    pub fn mark_sent(&mut self, now_ms: u64, x: i32, y: i32) {
        self.last_sent = Some((x, y));
        self.last_sent_ms = now_ms;
    }
}

#[cfg(feature = "dev")]
#[derive(Debug, Clone, Copy)]
struct LegacySample {
    t_ms: u64,
    x: f32,
    y: f32,
}

/// Dev-only faithful replica of the pre-overhaul interpolation buffer (arrival
/// timestamps, 60-150 ms raw-interval jitter delay, Catmull-Rom with cusp lerp,
/// 200 ms linear undamped dead reckoning, no error blending).
#[cfg(feature = "dev")]
#[derive(Debug, Clone)]
pub struct LegacyPeerMotion {
    samples: VecDeque<LegacySample>,
    last_seq: u16,
    delay_ms: f64,
    jitter_ewma_ms: f64,
    interval_ewma_ms: f64,
}

#[cfg(feature = "dev")]
impl LegacyPeerMotion {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            last_seq: 0,
            delay_ms: LEGACY_DELAY_MIN_MS,
            jitter_ewma_ms: 0.0,
            interval_ewma_ms: 0.0,
        }
    }

    pub fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    pub fn jitter_ewma_ms(&self) -> f64 {
        self.jitter_ewma_ms
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn push(&mut self, sample: Sample) -> bool {
        if !self.samples.is_empty() && seq_at_or_before(sample.seq, self.last_seq) {
            return false;
        }
        if let Some(last) = self.samples.back().copied() {
            let interval = sample.recv_ms.saturating_sub(last.t_ms) as f64;
            if self.interval_ewma_ms == 0.0 {
                self.interval_ewma_ms = interval;
            } else {
                let jitter = (interval - self.interval_ewma_ms).abs();
                self.jitter_ewma_ms =
                    (1.0 - LEGACY_EWMA_ALPHA) * self.jitter_ewma_ms + LEGACY_EWMA_ALPHA * jitter;
                self.interval_ewma_ms = (1.0 - LEGACY_EWMA_ALPHA) * self.interval_ewma_ms
                    + LEGACY_EWMA_ALPHA * interval;
                self.delay_ms = (LEGACY_DELAY_MIN_MS + LEGACY_JITTER_GAIN * self.jitter_ewma_ms)
                    .clamp(LEGACY_DELAY_MIN_MS, LEGACY_DELAY_MAX_MS);
            }
        }
        self.samples.push_back(LegacySample {
            t_ms: sample.recv_ms,
            x: sample.x,
            y: sample.y,
        });
        while self.samples.len() > SAMPLE_CAPACITY {
            self.samples.pop_front();
        }
        self.last_seq = sample.seq;
        true
    }

    pub fn age_ms(&self, now_ms: u64) -> Option<u64> {
        self.samples
            .back()
            .map(|last| now_ms.saturating_sub(last.t_ms))
    }

    pub fn render_sample(&self, now_ms: u64) -> Option<PlaybackSample> {
        let first = *self.samples.front()?;
        let last = *self.samples.back()?;
        let target = (now_ms as f64 - self.delay_ms).max(0.0);

        if target <= first.t_ms as f64 {
            return Some(PlaybackSample {
                x: first.x,
                y: first.y,
                mode: PlaybackMode::Warmup,
            });
        }
        if target >= last.t_ms as f64 {
            let age_ms = (target - last.t_ms as f64) as f32;
            let (vx, vy) = self.velocity();
            if age_ms > LEGACY_DEAD_RECKON_MAX_MS as f32 {
                let cap_s = (LEGACY_DEAD_RECKON_MAX_MS / 1000.0) as f32;
                return Some(PlaybackSample {
                    x: last.x + vx * cap_s,
                    y: last.y + vy * cap_s,
                    mode: PlaybackMode::Freeze,
                });
            }
            return Some(PlaybackSample {
                x: last.x + vx * age_ms / 1000.0,
                y: last.y + vy * age_ms / 1000.0,
                mode: PlaybackMode::Predict,
            });
        }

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
        let span = next.t_ms.saturating_sub(prev.t_ms);
        let ratio = if span > 0 {
            ((target - prev.t_ms as f64) / span as f64) as f32
        } else {
            0.0
        };
        let (x, y) = if ratio <= 0.0 || ratio >= 1.0 {
            legacy_lerp(prev, next, ratio)
        } else {
            match (
                prev_idx
                    .checked_sub(1)
                    .and_then(|i| self.samples.get(i).copied()),
                self.samples.get(next_idx + 1).copied(),
            ) {
                (Some(p0), Some(p3))
                    if !legacy_is_cusp(p0, prev, next) && !legacy_is_cusp(prev, next, p3) =>
                {
                    legacy_spline(p0, prev, next, p3, ratio)
                }
                _ => legacy_lerp(prev, next, ratio),
            }
        };
        Some(PlaybackSample {
            x,
            y,
            mode: PlaybackMode::Interp,
        })
    }

    fn velocity(&self) -> (f32, f32) {
        let len = self.samples.len();
        if len < 2 {
            return (0.0, 0.0);
        }
        let prev = self.samples[len - 2];
        let last = self.samples[len - 1];
        let dt_ms = last.t_ms.saturating_sub(prev.t_ms) as f32;
        if dt_ms <= 0.0 {
            return (0.0, 0.0);
        }
        let vx = (last.x - prev.x) * 1000.0 / dt_ms;
        let vy = (last.y - prev.y) * 1000.0 / dt_ms;
        (
            vx.clamp(-LEGACY_MAX_VELOCITY, LEGACY_MAX_VELOCITY),
            vy.clamp(-LEGACY_MAX_VELOCITY, LEGACY_MAX_VELOCITY),
        )
    }
}

#[cfg(feature = "dev")]
fn legacy_lerp(a: LegacySample, b: LegacySample, ratio: f32) -> (f32, f32) {
    (a.x + (b.x - a.x) * ratio, a.y + (b.y - a.y) * ratio)
}

#[cfg(feature = "dev")]
fn legacy_is_cusp(p0: LegacySample, mid: LegacySample, p2: LegacySample) -> bool {
    let in_x = mid.x - p0.x;
    let in_y = mid.y - p0.y;
    let out_x = p2.x - mid.x;
    let out_y = p2.y - mid.y;
    in_x * out_x + in_y * out_y < 0.0
}

#[cfg(feature = "dev")]
fn legacy_spline(
    p0: LegacySample,
    prev: LegacySample,
    next: LegacySample,
    p3: LegacySample,
    ratio: f32,
) -> (f32, f32) {
    let span = next.t_ms.saturating_sub(prev.t_ms) as f32;
    let in_span = next.t_ms.saturating_sub(p0.t_ms) as f32;
    let out_span = p3.t_ms.saturating_sub(prev.t_ms) as f32;
    if span <= 0.0 || in_span <= 0.0 || out_span <= 0.0 {
        return legacy_lerp(prev, next, ratio);
    }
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

    fn sample(t: u64, x: f32, y: f32, seq: u16) -> Sample {
        Sample {
            recv_ms: t,
            sender_ts_ms: t as u16,
            x,
            y,
            seq,
        }
    }

    fn sample_with_ts(recv_ms: u64, sender_ts_ms: u16, x: f32, y: f32, seq: u16) -> Sample {
        Sample {
            recv_ms,
            sender_ts_ms,
            x,
            y,
            seq,
        }
    }

    #[test]
    fn empty_renders_none() {
        let mut motion = PeerMotion::new();
        assert_eq!(motion.render_at(1000), None);
        assert_eq!(motion.render_sample(1000), None);
        assert_eq!(motion.render_blended(1000), None);
        assert_eq!(motion.age_ms(0), None);
    }

    #[test]
    fn holds_first_sample_before_buffer_warms() {
        let mut motion = PeerMotion::new();
        motion.push(sample(100, 10.0, 20.0, 1));
        assert_eq!(motion.render_at(0), Some((10.0, 20.0)));
        assert_eq!(motion.render_at(136), Some((10.0, 20.0)));
    }

    #[test]
    fn lerps_between_samples() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        motion.push(sample(100, 100.0, 0.0, 2));
        // Delay is DELAY_MIN_MS (36 ms; 100 ms interval exceeds active cap):
        // now=86 -> target 50 -> halfway.
        assert_eq!(motion.render_at(86), Some((50.0, 0.0)));
    }

    #[test]
    fn stale_and_duplicate_seq_are_dropped() {
        let mut motion = PeerMotion::new();
        assert!(motion.push(sample(0, 1.0, 1.0, 5)));
        assert!(!motion.push(sample(10, 2.0, 2.0, 5)));
        assert!(!motion.push(sample(10, 2.0, 2.0, 3)));
        assert!(motion.push(sample(10, 2.0, 2.0, 6)));
        assert_eq!(motion.render_at(36), Some((1.0, 1.0)));
    }

    #[test]
    fn seq_dedup_is_u16_wrap_aware() {
        let mut motion = PeerMotion::new();
        assert!(motion.push(sample(0, 0.0, 0.0, u16::MAX - 1)));
        assert!(motion.push(sample(10, 1.0, 0.0, u16::MAX)));
        assert!(motion.push(sample(20, 2.0, 0.0, 0))); // wrapped past 65535 -> 0
                                                       // Behind 0 in u16 wrap order: dropped.
        assert!(!motion.push(sample(30, 3.0, 0.0, u16::MAX - 2)));
        assert!(motion.push(sample(40, 4.0, 0.0, 1)));
    }

    #[test]
    fn backwards_sender_ts_does_not_poison_last_sender_ts16() {
        let mut motion = PeerMotion::new();
        assert!(motion.push(sample_with_ts(1000, 30_000, 0.0, 0.0, 1)));
        // Glitched backwards sender_ts_ms (delta >= 0x8000): clamped, must NOT
        // overwrite last_sender_ts16 with 0.
        assert!(motion.push(sample_with_ts(1016, 0, 10.0, 0.0, 2)));
        // Next normal packet advances by +32 ms (NOT +30,032 ms!).
        assert!(motion.push(sample_with_ts(1032, 30_032, 20.0, 0.0, 3)));
        assert_eq!(motion.sender_ts_unwrapped, 30_032);
        assert!(
            motion.jitter_ewma_ms() < 20.0,
            "jitter poisoned: {}",
            motion.jitter_ewma_ms()
        );
    }

    #[test]
    fn single_late_spike_does_not_snap_clock_while_sustained_jump_does() {
        let mut motion = PeerMotion::new();
        for seq in 1..=6u16 {
            let t = u64::from(seq) * 16;
            motion.push(sample_with_ts(t, t as u16, f32::from(seq) * 10.0, 0.0, seq));
        }
        let baseline_offset = motion.clock_offset_ms;
        // Single >500 ms bufferbloat spike must NOT snap clock_offset_ms or wipe samples.
        motion.push(sample_with_ts(662, 112, 70.0, 0.0, 7));
        assert!(
            (motion.clock_offset_ms - baseline_offset).abs() < 20.0,
            "single spike snapped offset: {}",
            motion.clock_offset_ms
        );
        assert!(motion.samples.len() >= 6);
        // Next normal packet resets the jump streak.
        motion.push(sample_with_ts(128, 128, 80.0, 0.0, 8));
        assert_eq!(motion.clock_jump_streak, 0);

        // Sustained >= CLOCK_SNAP_STREAK packets with +2000 ms offset DO snap
        // and prune stale pre-jump samples.
        motion.push(sample_with_ts(2144, 144, 90.0, 0.0, 9));
        motion.push(sample_with_ts(2160, 160, 100.0, 0.0, 10));
        motion.push(sample_with_ts(2176, 176, 110.0, 0.0, 11));
        assert!(
            (motion.clock_offset_ms - 2000.0).abs() < 1.0,
            "sustained jump did not snap: {}",
            motion.clock_offset_ms
        );
        assert_eq!(motion.samples.len(), 1);
    }

    #[test]
    fn sender_ts_unwrap_survives_u16_wrap_and_keeps_idle_jitter_zero() {
        let mut motion = PeerMotion::new();
        // Receiver clock offset is +1000 ms; sender ts wraps 65520 -> 65535 -> 15 -> 165 (keepalive).
        assert!(motion.push(sample_with_ts(1000, 65_520, 0.0, 0.0, 1)));
        assert!(motion.push(sample_with_ts(1015, 65_535, 15.0, 0.0, 2)));
        assert!(motion.push(sample_with_ts(1031, 15, 31.0, 0.0, 3)));
        // 150 ms idle keepalive advances both clocks by 150 ms -> 0 transit jitter!
        assert!(motion.push(sample_with_ts(1181, 165, 31.0, 0.0, 4)));
        assert_eq!(motion.jitter_ewma_ms(), 0.0);
        // Playback during wrapped segment interpolates smoothly.
        let pos = motion.render_at(1055).expect("wrapped pos");
        assert!(pos.0 >= 15.0 && pos.0 <= 31.0, "pos={pos:?}");
    }

    #[test]
    fn dead_reckoning_is_exponentially_damped_and_capped() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        motion.push(sample(50, 50.0, 0.0, 2)); // velocity 1000 px/s (dt=50 ms in active window)
        let delay = motion.delay_ms();
        // Predict at 20 ms past last sample.
        let t_pred = (50.0 + delay + 20.0).round() as u64;
        let pred = motion.render_sample(t_pred).expect("predict");
        assert_eq!(pred.mode, PlaybackMode::Predict);
        // Exponentially damped travel is strictly less than linear (50 + 20 = 70),
        // yet smoothly advances beyond 50.
        assert!(pred.x > 60.0 && pred.x < 70.0, "pred.x={}", pred.x);

        // Well past DEAD_RECKON_MAX_MS: frozen at cap-damped position (~81.4, far less than linear 250).
        let frozen_a = motion.render_sample(1000).expect("freeze a");
        let frozen_b = motion.render_sample(5000).expect("freeze b");
        assert_eq!(frozen_a.mode, PlaybackMode::Freeze);
        assert_eq!(frozen_a, frozen_b);
        assert!(
            frozen_a.x > 75.0 && frozen_a.x < 86.0,
            "frozen.x={}",
            frozen_a.x
        );
    }

    #[test]
    fn delay_stays_within_bounds_under_transit_jitter() {
        let mut motion = PeerMotion::new();
        motion.push(sample_with_ts(100, 0, 0.0, 0.0, 1));
        let mut recv = 100u64;
        for seq in 2..40u16 {
            let sender_ts = (seq - 1) * 16;
            recv += if seq % 2 == 0 { 46 } else { 4 };
            motion.push(sample_with_ts(
                recv,
                sender_ts,
                f32::from(seq) * 10.0,
                0.0,
                seq,
            ));
        }
        assert!(motion.jitter_ewma_ms() > 5.0);
        assert!(motion.delay_ms() > DELAY_MIN_MS);
        assert!(motion.delay_ms() <= DELAY_MAX_MS);
    }

    #[test]
    fn capacity_is_bounded() {
        let mut motion = PeerMotion::new();
        for seq in 0..200u16 {
            motion.push(sample(u64::from(seq) * 16, f32::from(seq), 0.0, seq + 1));
        }
        assert!(motion.samples.len() <= SAMPLE_CAPACITY);
    }

    #[test]
    fn reset_clears_buffer_seq_and_delay() {
        let mut motion = PeerMotion::new();
        motion.push(sample_with_ts(0, 0, 1.0, 1.0, 500));
        motion.push(sample_with_ts(80, 16, 2.0, 2.0, 501));
        motion.push(sample_with_ts(84, 32, 3.0, 3.0, 502));
        assert!(motion.delay_ms() > DELAY_MIN_MS);
        assert!(motion.jitter_ewma_ms() > 0.0);
        assert!(!motion.push(sample(410, 4.0, 4.0, 3)));

        motion.reset();
        assert_eq!(motion.render_at(1000), None);
        assert_eq!(motion.delay_ms(), DELAY_MIN_MS);
        assert_eq!(motion.jitter_ewma_ms(), 0.0);
        assert!(motion.push(sample(410, 4.0, 4.0, 3)));
    }

    #[test]
    fn age_tracks_last_sample_on_receiver_clock() {
        let mut motion = PeerMotion::new();
        assert_eq!(motion.age_ms(1000), None);
        motion.push(sample_with_ts(100, 50_000, 0.0, 0.0, 1));
        assert_eq!(motion.age_ms(400), Some(300));
        motion.push(sample_with_ts(200, 50_100, 1.0, 0.0, 2));
        assert_eq!(motion.age_ms(400), Some(200));
    }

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

    /// Quarter-circle samples at 100 ms spacing (radius 100). Monotone Hermite
    /// stays closer to the true arc (radius 100) than the lerp chord (radius 70.7)
    /// without overshooting it.
    #[test]
    fn spline_beats_lerp_on_circular_motion() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 100.0, 0.0, 1));
        motion.push(sample(100, 0.0, 100.0, 2));
        motion.push(sample(200, -100.0, 0.0, 3));
        motion.push(sample(300, 0.0, -100.0, 4));
        // Target = 186 - 36 = 150 -> midpoint of (0,100) -> (-100,0).
        let (x, y) = motion.render_at(186).expect("position");
        let dist_sq = x * x + y * y;
        assert!(dist_sq > 5000.0, "spline {dist_sq} must beat the chord");
        assert!(dist_sq < 10000.0, "spline {dist_sq} must not overshoot");
    }

    /// Abrupt stop (fast flick into a wall/brake): monotone Hermite NEVER
    /// overshoots beyond the final coordinate (fixes Catmull-Rom ringing + bug 007).
    #[test]
    fn monotone_spline_never_overshoots_on_abrupt_stop() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 200.0, 1));
        motion.push(sample(16, 150.0, 0.0, 2)); // slammed into top edge y=0
        motion.push(sample(36, 150.0, 0.0, 3)); // stop-confirmation packet
        motion.push(sample(186, 150.0, 0.0, 4)); // keepalive
        let delay = motion.delay_ms();
        for t in 0..200u64 {
            let now = (t as f64 + delay).round() as u64;
            if let Some((x, y)) = motion.render_at(now) {
                assert!((0.0..=150.001).contains(&x), "x overshot at t={t}: x={x}");
                assert!(
                    (-0.001..=200.001).contains(&y),
                    "y overshot past top edge at t={t}: y={y}"
                );
            }
        }
    }

    /// Sharp direction reversal stays strictly inside [50, 100].
    #[test]
    fn cusp_never_overshoots() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        motion.push(sample(100, 100.0, 0.0, 2));
        motion.push(sample(200, 50.0, 0.0, 3));
        motion.push(sample(300, -50.0, 0.0, 4));
        for now in 136..236u64 {
            let (x, _) = motion.render_at(now).expect("pos");
            assert!((50.0..=100.0).contains(&x), "overshot at {now}: x={x}");
        }
    }

    #[test]
    fn render_sample_reports_playback_modes() {
        let mut motion = PeerMotion::new();
        assert_eq!(motion.render_sample(100), None);
        motion.push(sample(100, 0.0, 0.0, 1));
        motion.push(sample(200, 100.0, 0.0, 2));
        assert_eq!(
            motion.render_sample(120).map(|s| s.mode),
            Some(PlaybackMode::Warmup)
        );
        // Target = 186 - 36 = 150 -> Interp.
        assert_eq!(
            motion.render_sample(186).map(|s| s.mode),
            Some(PlaybackMode::Interp)
        );
        // Target = 260 - 36 = 224 (24 ms past 200 <= 80 ms) -> Predict.
        assert_eq!(
            motion.render_sample(260).map(|s| s.mode),
            Some(PlaybackMode::Predict)
        );
        // Target = 1000 - 36 = 964 (> 80 ms past 200) -> Freeze.
        assert_eq!(
            motion.render_sample(1000).map(|s| s.mode),
            Some(PlaybackMode::Freeze)
        );
    }

    #[test]
    fn jitter_ewma_ms_tracks_variation_and_resets() {
        let mut motion = PeerMotion::new();
        assert_eq!(motion.jitter_ewma_ms(), 0.0);
        // Uniform transit time -> jitter stays 0 even with varying sender spacing.
        motion.push(sample_with_ts(100, 0, 0.0, 0.0, 1));
        motion.push(sample_with_ts(116, 16, 10.0, 0.0, 2));
        motion.push(sample_with_ts(266, 166, 10.0, 0.0, 3)); // 150 ms keepalive
        assert_eq!(motion.jitter_ewma_ms(), 0.0);
        // Real transit delay spike (+40 ms late) -> jitter rises above 0.
        motion.push(sample_with_ts(322, 182, 20.0, 0.0, 4));
        assert!(motion.jitter_ewma_ms() > 0.0);
        motion.reset();
        assert_eq!(motion.jitter_ewma_ms(), 0.0);
    }

    #[test]
    fn error_blender_smooths_predict_recovery_without_lagging_interp() {
        let mut motion = PeerMotion::new();
        motion.push(sample(0, 0.0, 0.0, 1));
        motion.push(sample(16, 80.0, 0.0, 2)); // 5000 px/s rightward
        let delay = motion.delay_ms();

        // Enter Predict 50 ms past sample 2 -> extrapolates well past x=80.
        let t_pred = (16.0 + delay + 50.0).round() as u64;
        let pred = motion.render_blended(t_pred).expect("predict");
        assert_eq!(pred.mode, PlaybackMode::Predict);
        assert!(pred.x > 160.0, "pred.x={}", pred.x);

        // Late real packets arrive showing the cursor actually reversed to x=60.
        motion.push(sample(60, 60.0, 0.0, 3));
        motion.push(sample(110, 60.0, 0.0, 4));
        let raw_recover = motion.render_sample(t_pred + 16).expect("raw");
        assert_eq!(raw_recover.mode, PlaybackMode::Interp);
        let blended = motion.render_blended(t_pred + 16).expect("blended");
        // Single-frame jump is smoothly attenuated instead of snapping all the way.
        assert!((blended.x - pred.x).abs() < (raw_recover.x - pred.x).abs());
        // Over ~250 ms the blended position converges cleanly to raw.
        let mut converged = blended;
        for step in 1..20u64 {
            converged = motion
                .render_blended(t_pred + 16 + step * 16)
                .expect("step");
        }
        let raw_final = motion.render_sample(t_pred + 16 + 19 * 16).expect("raw");
        assert!(
            (converged.x - raw_final.x).abs() < 1.0,
            "converged={} raw={}",
            converged.x,
            raw_final.x
        );
    }

    #[test]
    fn pos_sender_adapts_rate_by_room_size_and_flushes_on_stop_and_reversal() {
        assert_eq!(adaptive_pos_interval_ms(1), POS_INTERVAL_SMALL_ROOM_MS);
        assert_eq!(adaptive_pos_interval_ms(3), POS_INTERVAL_SMALL_ROOM_MS);
        assert_eq!(adaptive_pos_interval_ms(4), POS_INTERVAL_MEDIUM_ROOM_MS);
        assert_eq!(adaptive_pos_interval_ms(7), POS_INTERVAL_MEDIUM_ROOM_MS);
        assert_eq!(adaptive_pos_interval_ms(8), POS_INTERVAL_LARGE_ROOM_MS);

        let mut sender = PosSender::new();
        // First sample always sends.
        assert!(sender.should_send(0, 100, 100, 1));
        sender.mark_sent(0, 100, 100);

        // Fast rightward flick in small room (1 peer): gated to 16 ms (~60 Hz).
        assert!(!sender.should_send(10, 140, 100, 1));
        assert!(sender.should_send(16, 180, 100, 1));
        sender.mark_sent(16, 180, 100);

        // Sharp reversal (> 90 deg) after 9 ms bypasses 16 ms cadence!
        assert!(!sender.should_send(24, 150, 100, 1));
        assert!(sender.should_send(25, 150, 100, 1));
        sender.mark_sent(25, 150, 100);

        // Abrupt stop at (150, 100): must NOT fire at +10 ms (mouse poll gap guard),
        // MUST flush stop-confirmation at +20 ms (instead of waiting 150 ms!).
        assert!(!sender.should_send(35, 150, 100, 1));
        assert!(sender.should_send(45, 150, 100, 1));
        sender.mark_sent(45, 150, 100);

        // After stop confirmation, stays silent until 150 ms keepalive.
        assert!(!sender.should_send(100, 150, 100, 1));
        assert!(!sender.should_send(194, 150, 100, 1));
        assert!(sender.should_send(195, 150, 100, 1));
    }

    #[test]
    fn pos_sender_sharp_deceleration_bypass_and_zero_dt_guard() {
        let mut sender = PosSender::new();
        assert!(sender.should_send(0, 0, 0, 1));
        sender.mark_sent(0, 0, 0);
        // Same-timestamp dt == 0 must not send or divide by zero.
        assert!(!sender.should_send(0, 50, 0, 1));
        // Fast flick: 80 px in 16 ms = 5000 px/s.
        assert!(sender.should_send(16, 80, 0, 1));
        sender.mark_sent(16, 80, 0);
        // Sharp deceleration in SAME direction (4 px in 10 ms = 400 px/s < 35% of 5000 px/s)
        // bypasses normal 16 ms cadence once dt >= POS_BRAKE_MIN_INTERVAL_MS (9 ms).
        assert!(sender.should_send(26, 84, 0, 1));
    }

    #[test]
    fn pos_sender_relaxes_slow_drift_to_30hz_and_resets() {
        let mut sender = PosSender::new();
        assert!(sender.should_send(0, 100, 100, 1));
        sender.mark_sent(0, 100, 100);
        // Very slow drift (3 px in 28 ms = ~107 px/s < 120 px/s) waits for 33 ms.
        assert!(!sender.should_send(28, 103, 100, 1));
        assert!(sender.should_send(33, 103, 100, 1));
        sender.mark_sent(33, 103, 100);

        sender.reset();
        assert!(sender.should_send(35, 103, 100, 1));
    }

    #[cfg(feature = "dev")]
    #[test]
    fn legacy_baseline_reproduces_linear_overshoot_for_ab_comparison() {
        let mut legacy = LegacyPeerMotion::new();
        legacy.push(sample(0, 0.0, 0.0, 1));
        legacy.push(sample(33, 100.0, 0.0, 2)); // ~3030 px/s
                                                // At now=200 (target=140 -> 107 ms past last sample), linear dead
                                                // reckoning shoots far past x=100 (reproducing the pre-overhaul overshoot).
        let pred = legacy.render_sample(200).expect("legacy predict");
        assert_eq!(pred.mode, PlaybackMode::Predict);
        assert!(pred.x > 400.0, "legacy pred.x={}", pred.x);

        let mut sender = LegacyPosSender::new();
        assert!(sender.should_send(0, 0, 0));
        sender.mark_sent(0, 0, 0);
        // Stopped after moving: legacy stays silent until 150 ms keepalive.
        assert!(!sender.should_send(33, 0, 0));
        assert!(!sender.should_send(149, 0, 0));
        assert!(sender.should_send(150, 0, 0));
    }
}
