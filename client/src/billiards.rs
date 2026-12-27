//! Pure Billiards (9-ball mini-pool) physics, turn rules, and wire codec.
//!
//! No WinAPI, no rendering. Coordinates inside the table are normalized to
//! `x in [0.0, 2.0]`, `y in [0.0, 1.0]` (true 2:1 pool table geometry) so
//! circle-circle collisions and speeds are isotropic without aspect distortion.
//!
//! Input UX (hybrid click-free + LMB):
//! - During your turn (`Aiming`), moving the cursor inside the table aims the
//!   cue from the cue ball toward the cursor; distance controls shot power.
//! - Holding the cursor still for [`SHOT_DWELL_MS`] (~750 ms) fires the shot
//!   automatically (works in click-through overlay mode without stealing focus).
//! - Clicking LMB while aiming inside the table also fires immediately.

use crate::membrane::Rect;

/// Table aspect ratio (width / height = 2:1).
pub const TABLE_ASPECT: f32 = 2.0;
/// Table height as a fraction of the primary monitor height.
pub const TABLE_HEIGHT_FRAC: f32 = 0.54;
/// Maximum table width as a fraction of the primary monitor width.
pub const TABLE_MAX_WIDTH_FRAC: f32 = 0.84;

/// Number of balls: index 0 = cue ball (white), indices 1..=9 = object balls.
pub const BALL_COUNT: usize = 10;
/// Winning score (first to pocket 5 of the 9 object balls).
pub const TARGET_SCORE: u8 = 5;

/// Ball radius in table-height units (table is `2.0 x 1.0`).
pub const BALL_RADIUS: f32 = 0.032;
/// Pocket capture radius in table-height units.
pub const POCKET_RADIUS: f32 = 0.056;
/// 6 standard pockets (4 corners + 2 side-centers) in `[0..2] x [0..1]`.
pub const POCKETS: [(f32, f32); 6] = [
    (0.02, 0.02),
    (1.0, 0.005),
    (1.98, 0.02),
    (0.02, 0.98),
    (1.0, 0.995),
    (1.98, 0.98),
];

/// Cue ball default spot (`x = 0.45`, `y = 0.50`).
const CUE_SPOT: (f32, f32) = (0.45, 0.50);
/// Fixed physics substep (s) for crisp, deterministic ball collisions.
const FIXED_STEP_S: f32 = 1.0 / 120.0;
/// Maximum shot speed (table heights / s) at power = 1.0.
const MAX_SHOT_SPEED: f32 = 3.2;
const MIN_SHOT_SPEED: f32 = 0.35;
/// Exponential rolling friction per second + stop speed cutoff.
const FRICTION_PER_S: f32 = 1.45;
const LINEAR_DRAG_PER_S: f32 = 0.08;
const STOP_SPEED: f32 = 0.018;
/// Coefficient of restitution for cushion and ball-ball collisions.
const CUSHION_RESTITUTION: f32 = 0.86;
const BALL_RESTITUTION: f32 = 0.95;

/// Stationary hover duration (ms) inside the table to fire a shot without clicks.
pub const SHOT_DWELL_MS: f32 = 750.0;
/// Cursor movement tolerance (px, scaled) while charging a dwell shot.
const SHOT_STILL_PX: f32 = 8.0;
/// Results auto-cleanup timeout (ms).
pub const RESULTS_TIMEOUT_MS: f32 = 15_000.0;

/// Compact wire snapshot size: 15 B header + 10 * 4 B ball positions = 55 B (<= 64 B cap).
pub const SNAPSHOT_WIRE_LEN: usize = 15 + BALL_COUNT * 4;

/// Phase of a Billiards match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BilliardsPhase {
    Aiming = 0,
    Rolling = 1,
    Finished = 2,
}

impl BilliardsPhase {
    fn from_wire(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Aiming),
            1 => Some(Self::Rolling),
            2 => Some(Self::Finished),
            _ => None,
        }
    }
}

/// One billiard ball in table coordinates (`[0..2] x [0..1]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoolBall {
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub pocketed: bool,
}

/// Compact wire snapshot (`ACT_STATE`, 55 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BilliardsSnapshot {
    pub phase: BilliardsPhase,
    pub host_session: u16,
    pub guest_session: u16,
    /// `1 = host`, `2 = guest`.
    pub turn: u8,
    pub score_host: u8,
    pub score_guest: u8,
    pub aim_angle: f32,
    pub aim_power: f32,
    pub rematch_mask: u8,
    pub winner: u8,
    pub pocketed_mask: u16,
    pub balls: [(f32, f32); BALL_COUNT],
}

impl BilliardsSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SNAPSHOT_WIRE_LEN);
        out.push(self.phase as u8);
        out.extend_from_slice(&self.host_session.to_le_bytes());
        out.extend_from_slice(&self.guest_session.to_le_bytes());
        out.push(self.turn);
        out.push(self.score_host);
        out.push(self.score_guest);
        let ang_i16 = (self.aim_angle * 10_000.0)
            .round()
            .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        out.extend_from_slice(&ang_i16.to_le_bytes());
        let pow_u8 = (self.aim_power.clamp(0.0, 1.0) * 255.0).round() as u8;
        out.push(pow_u8);
        out.push(self.rematch_mask);
        out.push(self.winner);
        out.extend_from_slice(&self.pocketed_mask.to_le_bytes());
        for &(x, y) in &self.balls {
            let nx = ((x / TABLE_ASPECT).clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
            let ny = (y.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
            out.extend_from_slice(&nx.to_le_bytes());
            out.extend_from_slice(&ny.to_le_bytes());
        }
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != SNAPSHOT_WIRE_LEN {
            return None;
        }
        let phase = BilliardsPhase::from_wire(data[0])?;
        let host_session = u16::from_le_bytes([data[1], data[2]]);
        let guest_session = u16::from_le_bytes([data[3], data[4]]);
        let turn = data[5];
        if turn != 1 && turn != 2 {
            return None;
        }
        let score_host = data[6];
        let score_guest = data[7];
        let aim_angle = f32::from(i16::from_le_bytes([data[8], data[9]])) / 10_000.0;
        let aim_power = f32::from(data[10]) / 255.0;
        let rematch_mask = data[11];
        let winner = data[12];
        let pocketed_mask = u16::from_le_bytes([data[13], data[14]]);
        let mut balls = [(0.0f32, 0.0f32); BALL_COUNT];
        for (i, slot) in balls.iter_mut().enumerate() {
            let off = 15 + i * 4;
            let nx = u16::from_le_bytes([data[off], data[off + 1]]);
            let ny = u16::from_le_bytes([data[off + 2], data[off + 3]]);
            *slot = (
                (f32::from(nx) / f32::from(u16::MAX)) * TABLE_ASPECT,
                f32::from(ny) / f32::from(u16::MAX),
            );
        }
        Some(Self {
            phase,
            host_session,
            guest_session,
            turn,
            score_host,
            score_guest,
            aim_angle,
            aim_power,
            rematch_mask,
            winner,
            pocketed_mask,
            balls,
        })
    }
}

/// Guest -> host `ACT_INPUT` payload for Billiards (4 bytes LE):
/// `op_tag = 0` (live aim preview: `angle_i16, power_u8`) or `op_tag = 1` (shoot!).
pub fn encode_aim_input(shoot: bool, angle: f32, power: f32) -> Vec<u8> {
    let ang_i16 = (angle * 10_000.0)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    let pow_u8 = (power.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut out = Vec::with_capacity(4);
    out.push(u8::from(shoot));
    out.extend_from_slice(&ang_i16.to_le_bytes());
    out.push(pow_u8);
    out
}

pub fn decode_aim_input(data: &[u8]) -> Option<(bool, f32, f32)> {
    if data.len() != 4 {
        return None;
    }
    let shoot = match data[0] {
        0 => false,
        1 => true,
        _ => return None,
    };
    let angle = f32::from(i16::from_le_bytes([data[1], data[2]])) / 10_000.0;
    let power = f32::from(data[3]) / 255.0;
    Some((shoot, angle, power))
}

/// Compute the centered 2:1 pool table rect (physical px) on the primary monitor.
pub fn table_rect(primary: Rect) -> (f32, f32, f32, f32) {
    let pw = (primary.right - primary.left).max(1) as f32;
    let ph = (primary.bottom - primary.top).max(1) as f32;
    let mut h = ph * TABLE_HEIGHT_FRAC;
    let mut w = h * TABLE_ASPECT;
    if w > pw * TABLE_MAX_WIDTH_FRAC {
        w = pw * TABLE_MAX_WIDTH_FRAC;
        h = w / TABLE_ASPECT;
    }
    let left = primary.left as f32 + (pw - w) * 0.5;
    let top = primary.top as f32 + (ph - h) * 0.5;
    (left, top, left + w, top + h)
}

/// Standard vibrant RGB colors for balls 0..=9 (0 = white cue ball, 1..9 = pool colors).
pub fn ball_color(index: usize) -> (f32, f32, f32) {
    match index {
        0 => (0.98, 0.98, 0.96), // white cue ball
        1 => (0.98, 0.82, 0.18), // yellow
        2 => (0.24, 0.56, 0.98), // blue
        3 => (0.94, 0.28, 0.28), // red
        4 => (0.68, 0.36, 0.94), // purple
        5 => (0.98, 0.54, 0.18), // orange
        6 => (0.22, 0.80, 0.44), // green
        7 => (0.76, 0.24, 0.36), // burgundy
        8 => (0.16, 0.18, 0.22), // 8-ball black
        _ => (0.32, 0.88, 0.92), // cyan 9-ball
    }
}

/// Build the initial 9-ball diamond rack + cue ball.
pub fn initial_rack() -> [PoolBall; BALL_COUNT] {
    let mut balls = [PoolBall {
        x: 0.0,
        y: 0.0,
        vx: 0.0,
        vy: 0.0,
        pocketed: false,
    }; BALL_COUNT];
    balls[0].x = CUE_SPOT.0;
    balls[0].y = CUE_SPOT.1;

    // 9-ball diamond: columns of 1, 2, 3, 2, 1 balls centered around (1.42, 0.50).
    let d = BALL_RADIUS * 2.04;
    let dx = d * 0.866_025_4; // cos(30 deg)
    let apex_x = 1.32;
    let cy = 0.50;
    let coords = [
        (apex_x, cy),                      // 1
        (apex_x + dx, cy - d * 0.5),       // 2
        (apex_x + dx, cy + d * 0.5),       // 3
        (apex_x + 2.0 * dx, cy - d),       // 4
        (apex_x + 2.0 * dx, cy),           // 5 (center)
        (apex_x + 2.0 * dx, cy + d),       // 6
        (apex_x + 3.0 * dx, cy - d * 0.5), // 7
        (apex_x + 3.0 * dx, cy + d * 0.5), // 8
        (apex_x + 4.0 * dx, cy),           // 9
    ];
    for (i, &(x, y)) in coords.iter().enumerate() {
        balls[i + 1].x = x;
        balls[i + 1].y = y;
    }
    balls
}

/// Renderable view of an active Billiards match.
#[derive(Debug, Clone, PartialEq)]
pub struct BilliardsView {
    pub table: (f32, f32, f32, f32),
    pub host_session: u16,
    pub guest_session: u16,
    pub turn: u8,
    pub score_host: u8,
    pub score_guest: u8,
    pub balls: [(f32, f32, bool); BALL_COUNT],
    pub phase: BilliardsPhase,
    /// Active aim preview `(angle, power, charge_progress 0..=1)` when aiming.
    pub aim: Option<(f32, f32, f32)>,
    /// Status banner (e.g. "Ход: Алиса" or "Победил Боб!").
    pub banner: String,
    /// Post-match rematch dwell circle `(cx, cy, radius, progress, label)`.
    pub rematch_zone: Option<(f32, f32, f32, f32, String)>,
}

/// Internal Billiards match state (owned by `ActivityManager`).
#[derive(Debug, Clone)]
pub struct BilliardsState {
    pub match_id: u16,
    pub host_session: u16,
    pub guest_session: u16,
    pub phase: BilliardsPhase,
    /// `1 = host`, `2 = guest`.
    pub turn: u8,
    pub score_host: u8,
    pub score_guest: u8,
    pub balls: [PoolBall; BALL_COUNT],
    pub aim_angle: f32,
    pub aim_power: f32,
    pub rematch_mask: u8,
    pub winner: u8,
    pub results_timer_ms: f32,
    pub rematch_dwell_ms: f32,
    pub rematch_sent: bool,
    /// Shot-tracking counters for the current rolling turn.
    scored_this_shot: u8,
    cue_scratched_this_shot: bool,
    /// Local dwell-to-shoot state.
    pub shot_anchor: Option<(i32, i32)>,
    pub shot_dwell_ms: f32,
    pub prev_lmb_down: bool,
    /// Guest-only: true after firing `shoot=true` until host transitions out of `Aiming`.
    pub shot_sent_pending: bool,
    /// Fixed-step physics accumulator (host).
    accum_s: f32,
    pub last_sync_ms: u64,
    pub last_input_ms: u64,
    pub last_state_seq: Option<u16>,
    pub last_input_seq: Option<u16>,
    pub last_remote_state_ms: u64,
}

impl BilliardsState {
    pub fn new(match_id: u16, host_session: u16, guest_session: u16, now_ms: u64) -> Self {
        Self {
            match_id,
            host_session,
            guest_session,
            phase: BilliardsPhase::Aiming,
            turn: if (match_id & 1) == 0 { 1 } else { 2 },
            score_host: 0,
            score_guest: 0,
            balls: initial_rack(),
            aim_angle: 0.0,
            aim_power: 0.0,
            rematch_mask: 0,
            winner: 0,
            results_timer_ms: RESULTS_TIMEOUT_MS,
            rematch_dwell_ms: 0.0,
            rematch_sent: false,
            scored_this_shot: 0,
            cue_scratched_this_shot: false,
            shot_anchor: None,
            shot_dwell_ms: 0.0,
            prev_lmb_down: false,
            shot_sent_pending: false,
            accum_s: 0.0,
            last_sync_ms: now_ms,
            last_input_ms: now_ms,
            last_state_seq: None,
            last_input_seq: None,
            last_remote_state_ms: now_ms,
        }
    }

    pub fn reset_round(&mut self) {
        self.phase = BilliardsPhase::Aiming;
        self.turn = if self.turn == 1 { 2 } else { 1 };
        self.score_host = 0;
        self.score_guest = 0;
        self.balls = initial_rack();
        self.aim_angle = 0.0;
        self.aim_power = 0.0;
        self.rematch_mask = 0;
        self.winner = 0;
        self.results_timer_ms = RESULTS_TIMEOUT_MS;
        self.rematch_dwell_ms = 0.0;
        self.rematch_sent = false;
        self.scored_this_shot = 0;
        self.cue_scratched_this_shot = false;
        self.shot_anchor = None;
        self.shot_dwell_ms = 0.0;
        self.shot_sent_pending = false;
        self.accum_s = 0.0;
    }

    pub fn snapshot(&self) -> BilliardsSnapshot {
        let mut pocketed_mask = 0u16;
        let mut balls = [(0.0f32, 0.0f32); BALL_COUNT];
        for (i, b) in self.balls.iter().enumerate() {
            if b.pocketed {
                pocketed_mask |= 1 << i;
            }
            balls[i] = (b.x, b.y);
        }
        BilliardsSnapshot {
            phase: self.phase,
            host_session: self.host_session,
            guest_session: self.guest_session,
            turn: self.turn,
            score_host: self.score_host,
            score_guest: self.score_guest,
            aim_angle: self.aim_angle,
            aim_power: self.aim_power,
            rematch_mask: self.rematch_mask,
            winner: self.winner,
            pocketed_mask,
            balls,
        }
    }

    pub fn apply_snapshot(&mut self, snap: BilliardsSnapshot, local_is_turn: bool) {
        let phase_changed = self.phase != snap.phase;
        self.phase = snap.phase;
        self.host_session = snap.host_session;
        self.guest_session = snap.guest_session;
        self.turn = snap.turn;
        self.score_host = snap.score_host;
        self.score_guest = snap.score_guest;
        if !local_is_turn || snap.phase != BilliardsPhase::Aiming {
            self.aim_angle = snap.aim_angle;
            self.aim_power = snap.aim_power;
        }
        self.rematch_mask = snap.rematch_mask;
        self.winner = snap.winner;
        for (i, &(x, y)) in snap.balls.iter().enumerate() {
            self.balls[i].x = x;
            self.balls[i].y = y;
            self.balls[i].pocketed = (snap.pocketed_mask & (1 << i)) != 0;
        }
        if phase_changed {
            self.shot_anchor = None;
            self.shot_dwell_ms = 0.0;
            self.shot_sent_pending = false;
            if snap.phase == BilliardsPhase::Aiming {
                self.rematch_dwell_ms = 0.0;
                self.rematch_sent = false;
            }
        }
    }

    /// Strike the cue ball with `(angle, power)`. Only valid in `Aiming`.
    pub fn apply_shot(&mut self, angle: f32, power: f32) -> bool {
        if self.phase != BilliardsPhase::Aiming || self.balls[0].pocketed {
            return false;
        }
        let p = power.clamp(0.08, 1.0);
        let speed = MIN_SHOT_SPEED + (MAX_SHOT_SPEED - MIN_SHOT_SPEED) * p;
        self.balls[0].vx = speed * angle.cos();
        self.balls[0].vy = speed * angle.sin();
        self.phase = BilliardsPhase::Rolling;
        self.scored_this_shot = 0;
        self.cue_scratched_this_shot = false;
        self.aim_power = 0.0;
        self.shot_anchor = None;
        self.shot_dwell_ms = 0.0;
        true
    }

    /// Update local aim from cursor position inside `table` + dwell/LMB shot trigger.
    /// `lmb_just_pressed` is computed by the caller from continuous per-tick
    /// `prev_lmb_down` tracking so holding LMB in an underlying app across a
    /// turn transition never fires an unintended shot.
    /// Returns `Some((angle, power))` when the local player fires a shot.
    pub fn update_local_aim(
        &mut self,
        cursor: (i32, i32),
        lmb_just_pressed: bool,
        table: (f32, f32, f32, f32),
        scale: f32,
        dt_s: f32,
    ) -> Option<(f32, f32)> {
        if self.phase != BilliardsPhase::Aiming {
            self.shot_anchor = None;
            self.shot_dwell_ms = 0.0;
            return None;
        }

        let (tl, tt, tr, tb) = table;
        let tw = (tr - tl).max(1.0);
        let th = (tb - tt).max(1.0);
        let cx = cursor.0 as f32;
        let cy = cursor.1 as f32;
        let inside = cx >= tl && cx <= tr && cy >= tt && cy <= tb;
        if !inside {
            self.aim_power = 0.0;
            self.shot_anchor = None;
            self.shot_dwell_ms = 0.0;
            return None;
        }

        let tx = ((cx - tl) / tw) * TABLE_ASPECT;
        let ty = (cy - tt) / th;
        let dx = tx - self.balls[0].x;
        let dy = ty - self.balls[0].y;
        let dist = dx.hypot(dy);
        if dist < BALL_RADIUS * 1.1 {
            self.aim_power = 0.0;
            self.shot_anchor = None;
            self.shot_dwell_ms = 0.0;
            return None;
        }
        self.aim_angle = dy.atan2(dx);
        self.aim_power = ((dist - BALL_RADIUS) / 0.72).clamp(0.10, 1.0);

        if lmb_just_pressed {
            return Some((self.aim_angle, self.aim_power));
        }

        // Click-free dwell shot: hold cursor still within SHOT_STILL_PX for SHOT_DWELL_MS.
        let still_tol = SHOT_STILL_PX * scale;
        match self.shot_anchor {
            Some((ax, ay))
                if ((cursor.0 - ax) as f32).hypot((cursor.1 - ay) as f32) <= still_tol =>
            {
                self.shot_dwell_ms = (self.shot_dwell_ms + dt_s * 1000.0).min(SHOT_DWELL_MS);
                if self.shot_dwell_ms >= SHOT_DWELL_MS {
                    self.shot_anchor = None;
                    self.shot_dwell_ms = 0.0;
                    return Some((self.aim_angle, self.aim_power));
                }
            }
            _ => {
                self.shot_anchor = Some(cursor);
                self.shot_dwell_ms = 0.0;
            }
        }
        None
    }

    /// Step host physics by `dt_s`. Returns `true` when phase changed (shot settled / finished).
    pub fn step_host(&mut self, dt_s: f32) -> bool {
        match self.phase {
            BilliardsPhase::Aiming => false,
            BilliardsPhase::Finished => {
                self.results_timer_ms -= dt_s * 1000.0;
                false
            }
            BilliardsPhase::Rolling => {
                self.accum_s += dt_s;
                let mut settled = false;
                while self.accum_s >= FIXED_STEP_S {
                    self.accum_s -= FIXED_STEP_S;
                    if self.step_physics_fixed(FIXED_STEP_S) {
                        self.resolve_turn_end();
                        self.accum_s = 0.0;
                        settled = true;
                        break;
                    }
                }
                settled
            }
        }
    }

    /// One fixed-step physics integration; returns `true` when all balls come to rest.
    fn step_physics_fixed(&mut self, dt: f32) -> bool {
        let exp_damp = (-FRICTION_PER_S * dt).exp();
        for b in &mut self.balls {
            if b.pocketed {
                continue;
            }
            b.x += b.vx * dt;
            b.y += b.vy * dt;

            // Rolling drag (exponential + linear cutoff so balls settle crisply).
            b.vx *= exp_damp;
            b.vy *= exp_damp;
            let spd = b.vx.hypot(b.vy);
            if spd > 0.0 {
                let next_spd = (spd - LINEAR_DRAG_PER_S * dt).max(0.0);
                if next_spd < STOP_SPEED {
                    b.vx = 0.0;
                    b.vy = 0.0;
                } else {
                    let s = next_spd / spd;
                    b.vx *= s;
                    b.vy *= s;
                }
            }

            // Pocket check BEFORE cushion bounce so corner balls drop cleanly.
            let mut in_pocket = false;
            for &(px, py) in &POCKETS {
                if (b.x - px).hypot(b.y - py) <= POCKET_RADIUS {
                    in_pocket = true;
                    break;
                }
            }
            if in_pocket {
                b.pocketed = true;
                b.vx = 0.0;
                b.vy = 0.0;
                continue;
            }

            // Cushion bounces.
            if b.x < BALL_RADIUS {
                b.x = BALL_RADIUS;
                b.vx = b.vx.abs() * CUSHION_RESTITUTION;
            } else if b.x > TABLE_ASPECT - BALL_RADIUS {
                b.x = TABLE_ASPECT - BALL_RADIUS;
                b.vx = -b.vx.abs() * CUSHION_RESTITUTION;
            }
            if b.y < BALL_RADIUS {
                b.y = BALL_RADIUS;
                b.vy = b.vy.abs() * CUSHION_RESTITUTION;
            } else if b.y > 1.0 - BALL_RADIUS {
                b.y = 1.0 - BALL_RADIUS;
                b.vy = -b.vy.abs() * CUSHION_RESTITUTION;
            }
        }

        // Elastic ball-ball collisions (2 iterations handle tight rack breaks cleanly).
        let min_dist = BALL_RADIUS * 2.0;
        for _ in 0..2 {
            for i in 0..BALL_COUNT {
                if self.balls[i].pocketed {
                    continue;
                }
                for j in (i + 1)..BALL_COUNT {
                    if self.balls[j].pocketed {
                        continue;
                    }
                    let dx = self.balls[j].x - self.balls[i].x;
                    let dy = self.balls[j].y - self.balls[i].y;
                    let dist = dx.hypot(dy);
                    if dist >= min_dist || dist < 1e-6 {
                        continue;
                    }
                    let nx = dx / dist;
                    let ny = dy / dist;
                    let overlap = (min_dist - dist) * 0.5;
                    self.balls[i].x -= nx * overlap;
                    self.balls[i].y -= ny * overlap;
                    self.balls[j].x += nx * overlap;
                    self.balls[j].y += ny * overlap;

                    let rvx = self.balls[j].vx - self.balls[i].vx;
                    let rvy = self.balls[j].vy - self.balls[i].vy;
                    let rel_normal = rvx * nx + rvy * ny;
                    if rel_normal < 0.0 {
                        let impulse = -(1.0 + BALL_RESTITUTION) * rel_normal * 0.5;
                        self.balls[i].vx -= impulse * nx;
                        self.balls[i].vy -= impulse * ny;
                        self.balls[j].vx += impulse * nx;
                        self.balls[j].vy += impulse * ny;
                    }
                }
            }
        }

        // Track newly pocketed balls during this shot.
        if self.balls[0].pocketed && !self.cue_scratched_this_shot {
            self.cue_scratched_this_shot = true;
        }
        let total_pocketed_objects = self.balls[1..].iter().filter(|b| b.pocketed).count() as u8;
        let prev_total = self.score_host.saturating_add(self.score_guest);
        if total_pocketed_objects > prev_total {
            let gained = total_pocketed_objects - prev_total;
            self.scored_this_shot = self.scored_this_shot.saturating_add(gained);
            if self.turn == 1 {
                self.score_host = self.score_host.saturating_add(gained);
            } else {
                self.score_guest = self.score_guest.saturating_add(gained);
            }
        }

        // Check if all active balls have stopped.
        self.balls
            .iter()
            .all(|b| b.pocketed || (b.vx == 0.0 && b.vy == 0.0))
    }

    fn resolve_turn_end(&mut self) {
        // Respot cue ball if scratched.
        if self.balls[0].pocketed {
            self.respot_cue_ball();
        }
        let remaining_objects = self.balls[1..].iter().filter(|b| !b.pocketed).count();
        if self.score_host >= TARGET_SCORE
            || self.score_guest >= TARGET_SCORE
            || remaining_objects == 0
        {
            self.phase = BilliardsPhase::Finished;
            self.winner = if self.score_host >= self.score_guest {
                1
            } else {
                2
            };
            self.results_timer_ms = RESULTS_TIMEOUT_MS;
            return;
        }
        // Keep turn only if shooter scored at least one object ball without scratching.
        if self.scored_this_shot == 0 || self.cue_scratched_this_shot {
            self.turn = if self.turn == 1 { 2 } else { 1 };
        }
        self.phase = BilliardsPhase::Aiming;
    }

    fn respot_cue_ball(&mut self) {
        let mut x = CUE_SPOT.0;
        let y = CUE_SPOT.1;
        // Shift left slightly if another ball occupies the cue spot.
        for _ in 0..8 {
            let clear = self.balls[1..]
                .iter()
                .all(|b| b.pocketed || (b.x - x).hypot(b.y - y) >= BALL_RADIUS * 2.15);
            if clear {
                break;
            }
            x = (x - BALL_RADIUS * 2.2).max(BALL_RADIUS * 1.5);
        }
        self.balls[0] = PoolBall {
            x,
            y,
            vx: 0.0,
            vy: 0.0,
            pocketed: false,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_round_trip_fits_wire_budget_and_rejects_bad_data() {
        const { assert!(SNAPSHOT_WIRE_LEN <= tonaria_protocol::types::MAX_ACTIVITY_DATA_LEN) };
        let state = BilliardsState::new(3, 1, 2, 100);
        let snap = state.snapshot();
        let bytes = snap.encode();
        assert_eq!(bytes.len(), SNAPSHOT_WIRE_LEN);
        let decoded = BilliardsSnapshot::decode(&bytes).expect("valid snapshot");
        assert_eq!(decoded.phase, snap.phase);
        assert_eq!(decoded.turn, snap.turn);
        assert_eq!(decoded.pocketed_mask, 0);
        for i in 0..BALL_COUNT {
            assert!((decoded.balls[i].0 - snap.balls[i].0).abs() < 0.001);
            assert!((decoded.balls[i].1 - snap.balls[i].1).abs() < 0.001);
        }
        assert!(BilliardsSnapshot::decode(&bytes[..20]).is_none());
        let mut bad_turn = bytes.clone();
        bad_turn[5] = 0;
        assert!(BilliardsSnapshot::decode(&bad_turn).is_none());
    }

    #[test]
    fn aim_input_round_trip_and_negative_guard() {
        let enc = encode_aim_input(true, -1.2345, 0.75);
        let (shoot, ang, pow) = decode_aim_input(&enc).expect("decodes");
        assert!(shoot);
        assert!((ang - (-1.2345)).abs() < 0.001);
        assert!((pow - 0.75).abs() < 0.01);
        assert!(decode_aim_input(&[2, 0, 0, 0]).is_none());
        assert!(decode_aim_input(&[0, 0]).is_none());
    }

    #[test]
    fn break_shot_scatters_rack_and_settles_to_aiming() {
        let mut st = BilliardsState::new(2, 1, 2, 0);
        assert_eq!(st.turn, 1);
        assert!(st.apply_shot(0.0, 0.9));
        assert_eq!(st.phase, BilliardsPhase::Rolling);
        let mut settled = false;
        for _ in 0..600 {
            if st.step_host(1.0 / 60.0) {
                settled = true;
                break;
            }
        }
        assert!(settled, "balls must come to rest");
        assert!(matches!(
            st.phase,
            BilliardsPhase::Aiming | BilliardsPhase::Finished
        ));
        // Object ball 1 moved significantly from initial apex.
        let rack = initial_rack();
        let moved = (st.balls[1].x - rack[1].x).hypot(st.balls[1].y - rack[1].y);
        assert!(moved > 0.1 || st.balls[1].pocketed);
    }

    #[test]
    fn pocketing_object_ball_awards_point_and_keeps_turn_while_scratch_switches() {
        let mut st = BilliardsState::new(2, 1, 2, 0);
        st.turn = 1;
        // Place ball 1 right next to top-right pocket and nudge it in.
        st.balls[1].x = 1.92;
        st.balls[1].y = 0.08;
        st.balls[1].vx = 0.5;
        st.balls[1].vy = -0.5;
        st.phase = BilliardsPhase::Rolling;
        for _ in 0..240 {
            if st.step_host(1.0 / 60.0) {
                break;
            }
        }
        assert!(st.balls[1].pocketed);
        assert_eq!(st.score_host, 1);
        assert_eq!(st.turn, 1, "scoring without scratch keeps turn");

        // Scratch cue ball into top-left pocket -> respots cue ball & passes turn to guest.
        st.balls[0].x = 0.08;
        st.balls[0].y = 0.08;
        st.balls[0].vx = -0.6;
        st.balls[0].vy = -0.6;
        st.phase = BilliardsPhase::Rolling;
        st.scored_this_shot = 0;
        st.cue_scratched_this_shot = false;
        for _ in 0..240 {
            if st.step_host(1.0 / 60.0) {
                break;
            }
        }
        assert!(!st.balls[0].pocketed, "cue ball must respot");
        assert_eq!(st.turn, 2, "scratch must switch turn");
    }
}
