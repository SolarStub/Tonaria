//! Room "Activities" ("Дела") framework + Ping-Pong mini-game (pure; no WinAPI).
//!
//! Provides a unified opt-in lifecycle (`Idle -> Lobby -> Active -> Results ->
//! Cleanup`) inspired by GTA Online freemode activities: any room member can
//! propose an activity, peers confirm participation by hovering their cursor
//! inside a dwell-to-join circle (works in click-through overlay mode without
//! stealing window focus), and disconnect/cancel guarantees clean teardown.
//!
//! All coordinates inside the Ping-Pong court are normalized `0.0..=1.0`,
//! mapped onto a resolution-agnostic 16:9 court centered on the user's primary
//! monitor (~65% height). OS cursor is never locked (`ClipCursor` forbidden):
//! the paddle tracks the cursor's Y coordinate along a virtual vertical rail.

use crate::billiards::{
    decode_aim_input, encode_aim_input, table_rect, BilliardsPhase, BilliardsSnapshot,
    BilliardsState, BilliardsView,
};
use crate::membrane::Rect;
use tonaria_protocol::types::{
    ACTIVITY_BILLIARDS, ACTIVITY_PING_PONG, ACT_CANCEL, ACT_INPUT, ACT_JOIN, ACT_PROPOSE, ACT_STATE,
};

/// Default winning score for a Ping-Pong match.
pub const DEFAULT_TARGET_SCORE: u8 = 5;
/// Hover duration (ms) inside a dwell circle to confirm join / rematch.
pub const DWELL_CONFIRM_MS: u64 = 1_000;
/// Lobby invite timeout (ms) when nobody joins.
pub const LOBBY_TIMEOUT_MS: u64 = 30_000;
/// Post-match results screen timeout (ms) before auto-cleanup.
pub const RESULTS_TIMEOUT_MS: u64 = 12_000;
/// Pre-match countdown duration (ms).
pub const COUNTDOWN_MS: u64 = 2_400;
/// Brief pause (ms) after each scored point before next serve.
pub const POINT_PAUSE_MS: u64 = 900;
/// Host authoritative state broadcast cadence (ms, ~33 Hz).
pub const STATE_SYNC_INTERVAL_MS: u64 = 30;
/// Guest paddle input send cadence (ms, ~45 Hz).
pub const INPUT_SYNC_INTERVAL_MS: u64 = 22;
/// How long (ms) a cancelled `match_id` stays suppressed so in-flight
/// periodic `ACT_STATE` snapshots cannot resurrect a locally cancelled match.
pub const CANCELLED_MATCH_TTL_MS: u64 = 10_000;
/// Remote (guest/spectator) staleness timeout (ms): drop back to `Idle` if
/// the authoritative host stops sending `ACT_STATE` snapshots.
pub const REMOTE_STATE_TIMEOUT_MS: u64 = 5_000;
/// Dynamic lag-compensation grace window (ms) bounds on the host after the
/// ball passes the right (guest) paddle line: adapts to live guest RTT
/// (`rtt / 2 + 25`, clamped to `35..=130 ms`, fallback `70 ms` when RTT is
/// unknown) to avoid both missed saves at high ping and backtrack at low ping.
pub const GUEST_GRACE_MIN_MS: f32 = 35.0;
pub const GUEST_GRACE_MAX_MS: f32 = 130.0;
pub const GUEST_GRACE_DEFAULT_MS: f32 = 70.0;
/// Cooldown (ms) after a guest's local client-side paddle bounce so one
/// approach cannot emit duplicate hit confirmations.
const GUEST_BOUNCE_COOLDOWN_MS: f32 = 250.0;
/// Exact visual paddle vertical catch margin multiplier (1.0 = matches ball core).
const PADDLE_CATCH_MULT: f32 = 1.0;

/// Compute host lag-compensation grace window (ms) from measured guest RTT.
pub fn dynamic_guest_grace_ms(guest_rtt_ms: Option<u32>) -> f32 {
    match guest_rtt_ms {
        Some(rtt) => (rtt as f32 * 0.5 + 25.0).clamp(GUEST_GRACE_MIN_MS, GUEST_GRACE_MAX_MS),
        None => GUEST_GRACE_DEFAULT_MS,
    }
}

/// Court aspect ratio (width / height).
pub const COURT_ASPECT: f32 = 16.0 / 9.0;
/// Court height as a fraction of the primary monitor height.
pub const COURT_HEIGHT_FRAC: f32 = 0.65;
/// Maximum court width as a fraction of the primary monitor width (for 4:3).
pub const COURT_MAX_WIDTH_FRAC: f32 = 0.86;

/// Paddle horizontal anchor (normalized court X) for host (left) and guest (right).
pub const PADDLE_HOST_X: f32 = 0.045;
pub const PADDLE_GUEST_X: f32 = 1.0 - PADDLE_HOST_X;
/// Paddle half-height (normalized court Y; total height = 0.20 of court).
pub const PADDLE_HALF_H: f32 = 0.10;
/// Paddle half-width (normalized court X).
pub const PADDLE_HALF_W: f32 = 0.009;
/// Ball radius in normalized court Y units (X radius = `BALL_RADIUS_Y / COURT_ASPECT`).
pub const BALL_RADIUS_Y: f32 = 0.019;
pub const BALL_RADIUS_X: f32 = BALL_RADIUS_Y / COURT_ASPECT;

/// Initial serve speed (court widths / s) and per-hit speedup / cap.
const SERVE_SPEED: f32 = 0.60;
const HIT_SPEED_MULT: f32 = 1.06;
const MAX_BALL_SPEED: f32 = 1.35;
/// Fixed physics substep (s) so host simulation is framerate-independent.
const FIXED_STEP_S: f32 = 1.0 / 120.0;
/// Maximum dt clamp (s) to survive frame stalls cleanly.
const MAX_DT_S: f32 = 0.08;

/// Spatial fixed-point scales for compact wire snapshots.
const POS_SCALE: f32 = 16_384.0;
const VEL_SCALE: f32 = 2_048.0;

/// Supported room activity types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    PingPong,
    Billiards,
}

impl ActivityKind {
    pub fn to_wire(self) -> u8 {
        match self {
            Self::PingPong => ACTIVITY_PING_PONG,
            Self::Billiards => ACTIVITY_BILLIARDS,
        }
    }

    pub fn from_wire(raw: u8) -> Option<Self> {
        match raw {
            ACTIVITY_PING_PONG => Some(Self::PingPong),
            ACTIVITY_BILLIARDS => Some(Self::Billiards),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::PingPong => "Пинг-понг",
            Self::Billiards => "Бильярд",
        }
    }
}

/// Phase of an active Ping-Pong match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchPhase {
    Countdown = 0,
    Playing = 1,
    PointPause = 2,
    Finished = 3,
}

impl MatchPhase {
    fn from_wire(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Countdown),
            1 => Some(Self::Playing),
            2 => Some(Self::PointPause),
            3 => Some(Self::Finished),
            _ => None,
        }
    }
}

/// Outbound wire message requested by the activity manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundActivity {
    pub kind: u8,
    pub op: u8,
    pub match_id: u16,
    pub data: Vec<u8>,
    pub reliable: bool,
}

/// Compact wire snapshot of a Ping-Pong match (`ACT_STATE`, 24 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PingPongSnapshot {
    pub phase: MatchPhase,
    pub host_session: u16,
    pub guest_session: u16,
    pub score_host: u8,
    pub score_guest: u8,
    pub target_score: u8,
    pub ball_x: f32,
    pub ball_y: f32,
    pub ball_vx: f32,
    pub ball_vy: f32,
    pub paddle_host_y: f32,
    pub paddle_guest_y: f32,
    pub timer_ms: u16,
    pub rematch_mask: u8,
    /// `0 = none`, `1 = host`, `2 = guest`.
    pub winner: u8,
}

const SNAPSHOT_WIRE_LEN: usize = 24;

impl PingPongSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SNAPSHOT_WIRE_LEN);
        out.push(self.phase as u8);
        out.extend_from_slice(&self.host_session.to_le_bytes());
        out.extend_from_slice(&self.guest_session.to_le_bytes());
        out.push(self.score_host);
        out.push(self.score_guest);
        out.push(self.target_score);
        out.extend_from_slice(&encode_pos(self.ball_x).to_le_bytes());
        out.extend_from_slice(&encode_pos(self.ball_y).to_le_bytes());
        out.extend_from_slice(&encode_vel(self.ball_vx).to_le_bytes());
        out.extend_from_slice(&encode_vel(self.ball_vy).to_le_bytes());
        out.extend_from_slice(&encode_u16_norm(self.paddle_host_y).to_le_bytes());
        out.extend_from_slice(&encode_u16_norm(self.paddle_guest_y).to_le_bytes());
        out.extend_from_slice(&self.timer_ms.to_le_bytes());
        out.push(self.rematch_mask);
        out.push(self.winner);
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != SNAPSHOT_WIRE_LEN {
            return None;
        }
        let phase = MatchPhase::from_wire(data[0])?;
        let host_session = u16::from_le_bytes([data[1], data[2]]);
        let guest_session = u16::from_le_bytes([data[3], data[4]]);
        let score_host = data[5];
        let score_guest = data[6];
        let target_score = data[7].max(1);
        let ball_x = decode_pos(i16::from_le_bytes([data[8], data[9]]));
        let ball_y = decode_pos(i16::from_le_bytes([data[10], data[11]]));
        let ball_vx = decode_vel(i16::from_le_bytes([data[12], data[13]]));
        let ball_vy = decode_vel(i16::from_le_bytes([data[14], data[15]]));
        let paddle_host_y = decode_u16_norm(u16::from_le_bytes([data[16], data[17]]));
        let paddle_guest_y = decode_u16_norm(u16::from_le_bytes([data[18], data[19]]));
        let timer_ms = u16::from_le_bytes([data[20], data[21]]);
        let rematch_mask = data[22];
        let winner = data[23];
        Some(Self {
            phase,
            host_session,
            guest_session,
            score_host,
            score_guest,
            target_score,
            ball_x,
            ball_y,
            ball_vx,
            ball_vy,
            paddle_host_y,
            paddle_guest_y,
            timer_ms,
            rematch_mask,
            winner,
        })
    }
}

fn encode_pos(v: f32) -> i16 {
    (v * POS_SCALE)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn decode_pos(v: i16) -> f32 {
    f32::from(v) / POS_SCALE
}

fn encode_vel(v: f32) -> i16 {
    (v * VEL_SCALE)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn decode_vel(v: i16) -> f32 {
    f32::from(v) / VEL_SCALE
}

fn encode_u16_norm(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
}

fn decode_u16_norm(v: u16) -> f32 {
    f32::from(v) / f32::from(u16::MAX)
}

/// Compute the centered 16:9 court rect (physical px) on the primary monitor.
pub fn court_rect(primary: Rect) -> (f32, f32, f32, f32) {
    let pw = (primary.right - primary.left).max(1) as f32;
    let ph = (primary.bottom - primary.top).max(1) as f32;
    let mut h = ph * COURT_HEIGHT_FRAC;
    let mut w = h * COURT_ASPECT;
    if w > pw * COURT_MAX_WIDTH_FRAC {
        w = pw * COURT_MAX_WIDTH_FRAC;
        h = w / COURT_ASPECT;
    }
    let left = primary.left as f32 + (pw - w) * 0.5;
    let top = primary.top as f32 + (ph - h) * 0.5;
    (left, top, left + w, top + h)
}

/// Geometry of the lobby dwell-to-join circle (physical px on primary monitor).
pub fn lobby_join_zone(primary: Rect, scale: f32) -> (f32, f32, f32) {
    let cx = (primary.left + primary.right) as f32 * 0.5;
    let top = primary.top as f32 + 128.0 * scale;
    let radius = 42.0 * scale;
    (cx, top, radius)
}

/// Geometry of the post-match rematch dwell circle (centered in the court).
pub fn rematch_zone(court: (f32, f32, f32, f32), scale: f32) -> (f32, f32, f32) {
    let cx = (court.0 + court.2) * 0.5;
    let cy = court.1 + (court.3 - court.1) * 0.64;
    let radius = 40.0 * scale;
    (cx, cy, radius)
}

/// Renderable view of the current activity (consumed by `Scene`).
#[derive(Debug, Clone, PartialEq)]
pub enum ActivityView {
    Lobby {
        title: String,
        subtitle: String,
        /// Remaining seconds in lobby.
        remaining_s: u8,
        /// `Some((cx, cy, radius, progress 0..=1))` for guests who can join.
        join_zone: Option<(f32, f32, f32, f32)>,
        is_host: bool,
    },
    PingPong {
        court: (f32, f32, f32, f32),
        host_session: u16,
        guest_session: u16,
        score_host: u8,
        score_guest: u8,
        ball_x: f32,
        ball_y: f32,
        paddle_host_y: f32,
        paddle_guest_y: f32,
        phase: MatchPhase,
        /// Countdown digit (`3`/`2`/`1`) or status text.
        banner: Option<String>,
        /// Post-match rematch dwell circle `(cx, cy, radius, progress, label)`.
        rematch_zone: Option<(f32, f32, f32, f32, String)>,
    },
    Billiards(BilliardsView),
}

/// Internal lobby state.
#[derive(Debug, Clone)]
struct LobbyState {
    kind: ActivityKind,
    match_id: u16,
    host_session: u16,
    started_ms: u64,
    target_score: u8,
    dwell_ms: f32,
    join_sent: bool,
}

/// Internal active Ping-Pong match state.
#[derive(Debug, Clone)]
struct PingPongState {
    match_id: u16,
    host_session: u16,
    guest_session: u16,
    target_score: u8,
    phase: MatchPhase,
    score_host: u8,
    score_guest: u8,
    ball_x: f32,
    ball_y: f32,
    ball_vx: f32,
    ball_vy: f32,
    paddle_host_y: f32,
    paddle_guest_y: f32,
    phase_timer_ms: f32,
    serve_to_right: bool,
    rematch_mask: u8,
    winner: u8,
    rematch_dwell_ms: f32,
    rematch_sent: bool,
    /// Fixed-step accumulator (host only).
    accum_s: f32,
    /// Last broadcast / input send timestamps.
    last_sync_ms: u64,
    last_input_ms: u64,
    last_sent_paddle_y: f32,
    /// Last accepted remote snapshot sequence (guest/spectator).
    last_state_seq: Option<u16>,
    /// Last accepted guest input sequence (host).
    last_input_seq: Option<u16>,
    /// Monotonic timestamp (ms) of the last accepted host `ACT_STATE` (guest/spectator).
    last_remote_state_ms: u64,
    /// Lag compensation: host grace timer (ms) before scoring a goal past the
    /// guest's paddle (0 = inactive), waiting for guest hit confirmation.
    guest_grace_ms: f32,
    /// Lag compensation: monotonic hit counter sent by guest (`1..=255`).
    local_hit_seq: u8,
    /// Lag compensation: last guest `hit_seq` already applied by host.
    last_confirmed_hit_seq: u8,
    /// Lag compensation: guest cooldown (ms) after local client-side bounce.
    guest_bounce_cooldown_ms: f32,
    /// Smooth visual correction offset for guest ball interpolation.
    err_x: f32,
    err_y: f32,
}

impl PingPongState {
    fn new(
        match_id: u16,
        host_session: u16,
        guest_session: u16,
        target_score: u8,
        now_ms: u64,
    ) -> Self {
        Self {
            match_id,
            host_session,
            guest_session,
            target_score: target_score.max(1),
            phase: MatchPhase::Countdown,
            score_host: 0,
            score_guest: 0,
            ball_x: 0.5,
            ball_y: 0.5,
            ball_vx: 0.0,
            ball_vy: 0.0,
            paddle_host_y: 0.5,
            paddle_guest_y: 0.5,
            phase_timer_ms: COUNTDOWN_MS as f32,
            serve_to_right: (match_id & 1) == 0,
            rematch_mask: 0,
            winner: 0,
            rematch_dwell_ms: 0.0,
            rematch_sent: false,
            accum_s: 0.0,
            last_sync_ms: 0,
            last_input_ms: 0,
            last_sent_paddle_y: 0.5,
            last_state_seq: None,
            last_input_seq: None,
            last_remote_state_ms: now_ms,
            guest_grace_ms: 0.0,
            local_hit_seq: 0,
            last_confirmed_hit_seq: 0,
            guest_bounce_cooldown_ms: 0.0,
            err_x: 0.0,
            err_y: 0.0,
        }
    }

    fn reset_round(&mut self) {
        self.phase = MatchPhase::Countdown;
        self.score_host = 0;
        self.score_guest = 0;
        self.ball_x = 0.5;
        self.ball_y = 0.5;
        self.ball_vx = 0.0;
        self.ball_vy = 0.0;
        self.phase_timer_ms = COUNTDOWN_MS as f32;
        self.serve_to_right = !self.serve_to_right;
        self.rematch_mask = 0;
        self.winner = 0;
        self.rematch_dwell_ms = 0.0;
        self.rematch_sent = false;
        self.accum_s = 0.0;
        self.guest_grace_ms = 0.0;
        self.guest_bounce_cooldown_ms = 0.0;
        self.err_x = 0.0;
        self.err_y = 0.0;
    }

    fn launch_serve(&mut self) {
        self.ball_x = 0.5;
        self.ball_y = 0.5;
        // Deterministic mild launch angle based on score + match_id.
        let seed = (self.match_id as u32)
            .wrapping_add((self.score_host as u32) * 7 + (self.score_guest as u32) * 13);
        let frac = ((seed % 5) as f32 - 2.0) / 2.0; // -1.0 .. 1.0
        let angle = frac * 0.38; // ~ +/- 22 deg
        let dir = if self.serve_to_right { 1.0 } else { -1.0 };
        self.ball_vx = dir * SERVE_SPEED * angle.cos();
        self.ball_vy = SERVE_SPEED * angle.sin() * COURT_ASPECT;
        self.phase = MatchPhase::Playing;
        self.phase_timer_ms = 0.0;
    }

    fn snapshot(&self) -> PingPongSnapshot {
        PingPongSnapshot {
            phase: self.phase,
            host_session: self.host_session,
            guest_session: self.guest_session,
            score_host: self.score_host,
            score_guest: self.score_guest,
            target_score: self.target_score,
            ball_x: self.ball_x,
            ball_y: self.ball_y,
            ball_vx: self.ball_vx,
            ball_vy: self.ball_vy,
            paddle_host_y: self.paddle_host_y,
            paddle_guest_y: self.paddle_guest_y,
            timer_ms: self.phase_timer_ms.clamp(0.0, f32::from(u16::MAX)) as u16,
            rematch_mask: self.rematch_mask,
            winner: self.winner,
        }
    }

    /// Step authoritative host physics by `dt_s`. Returns `true` if a discrete
    /// event (phase change, paddle hit, point scored) warrants immediate sync.
    fn step_host(&mut self, dt_s: f32, guest_grace_limit_ms: f32) -> bool {
        let mut important_event = false;
        match self.phase {
            MatchPhase::Countdown | MatchPhase::PointPause => {
                self.phase_timer_ms -= dt_s * 1000.0;
                if self.phase_timer_ms <= 0.0 {
                    self.launch_serve();
                    important_event = true;
                }
            }
            MatchPhase::Playing => {
                self.accum_s += dt_s;
                while self.accum_s >= FIXED_STEP_S {
                    self.accum_s -= FIXED_STEP_S;
                    if self.step_ball_fixed(FIXED_STEP_S, guest_grace_limit_ms) {
                        important_event = true;
                        if self.phase != MatchPhase::Playing {
                            self.accum_s = 0.0;
                            break;
                        }
                    }
                }
            }
            MatchPhase::Finished => {
                self.phase_timer_ms -= dt_s * 1000.0;
            }
        }
        important_event
    }

    /// One fixed-step ball integration. Returns `true` on paddle hit or score.
    fn step_ball_fixed(&mut self, dt: f32, guest_grace_limit_ms: f32) -> bool {
        let mut hit_or_score = false;

        // If waiting in the lag-compensation grace window for a guest hit
        // confirmation, count down before awarding a goal to the host.
        if self.guest_grace_ms > 0.0 {
            self.guest_grace_ms -= dt * 1000.0;
            if self.guest_grace_ms <= 0.0 {
                self.guest_grace_ms = 0.0;
                self.score_host = self.score_host.saturating_add(1);
                self.serve_to_right = true;
                self.finish_or_pause();
                return true;
            }
            return false;
        }

        self.ball_x += self.ball_vx * dt;
        self.ball_y += self.ball_vy * dt;

        // Top / bottom wall bounce.
        if self.ball_y - BALL_RADIUS_Y < 0.0 {
            self.ball_y = BALL_RADIUS_Y;
            self.ball_vy = self.ball_vy.abs();
        } else if self.ball_y + BALL_RADIUS_Y > 1.0 {
            self.ball_y = 1.0 - BALL_RADIUS_Y;
            self.ball_vy = -self.ball_vy.abs();
        }

        // Left paddle (host).
        let left_face = PADDLE_HOST_X + PADDLE_HALF_W;
        if self.ball_vx < 0.0
            && self.ball_x - BALL_RADIUS_X <= left_face
            && self.ball_x >= PADDLE_HOST_X - PADDLE_HALF_W
            && (self.ball_y - self.paddle_host_y).abs()
                <= PADDLE_HALF_H + BALL_RADIUS_Y * PADDLE_CATCH_MULT
        {
            self.ball_x = left_face + BALL_RADIUS_X;
            let rel = ((self.ball_y - self.paddle_host_y) / PADDLE_HALF_H).clamp(-1.0, 1.0);
            let speed = (self.ball_vx.hypot(self.ball_vy / COURT_ASPECT) * HIT_SPEED_MULT)
                .clamp(SERVE_SPEED, MAX_BALL_SPEED);
            let angle = rel * 0.88; // up to ~50 deg
            self.ball_vx = speed * angle.cos();
            self.ball_vy = speed * angle.sin() * COURT_ASPECT;
            hit_or_score = true;
        }

        // Right paddle (guest).
        let right_face = PADDLE_GUEST_X - PADDLE_HALF_W;
        if self.ball_vx > 0.0
            && self.ball_x + BALL_RADIUS_X >= right_face
            && self.ball_x <= PADDLE_GUEST_X + PADDLE_HALF_W
            && (self.ball_y - self.paddle_guest_y).abs()
                <= PADDLE_HALF_H + BALL_RADIUS_Y * PADDLE_CATCH_MULT
        {
            self.bounce_off_guest_paddle(self.ball_y, self.paddle_guest_y);
            hit_or_score = true;
        }

        // Goal check: left goal is immediate (host is local); right goal opens
        // a brief lag-compensation grace window for the guest's hit-confirm.
        if self.ball_x < -BALL_RADIUS_X {
            self.score_guest = self.score_guest.saturating_add(1);
            self.serve_to_right = false;
            self.finish_or_pause();
            hit_or_score = true;
        } else if self.ball_x > 1.0 + BALL_RADIUS_X {
            self.guest_grace_ms = guest_grace_limit_ms;
        }

        hit_or_score
    }

    /// Apply a right-paddle (guest) bounce with clamped deflection angle and speedup.
    fn bounce_off_guest_paddle(&mut self, hit_ball_y: f32, paddle_y: f32) {
        let right_face = PADDLE_GUEST_X - PADDLE_HALF_W;
        self.ball_x = right_face - BALL_RADIUS_X;
        self.ball_y = hit_ball_y.clamp(BALL_RADIUS_Y, 1.0 - BALL_RADIUS_Y);
        let rel = ((self.ball_y - paddle_y) / PADDLE_HALF_H).clamp(-1.0, 1.0);
        let speed = (self.ball_vx.hypot(self.ball_vy / COURT_ASPECT) * HIT_SPEED_MULT)
            .clamp(SERVE_SPEED, MAX_BALL_SPEED);
        let angle = rel * 0.88;
        self.ball_vx = -speed * angle.cos();
        self.ball_vy = speed * angle.sin() * COURT_ASPECT;
        self.guest_grace_ms = 0.0;
    }

    /// Guest-side client hit detection: when the ball reaches the guest's
    /// local paddle on their own screen, immediately bounce locally (zero
    /// perceived lag) and return `(hit_seq, hit_ball_y)` to confirm to host.
    fn check_guest_local_bounce(&mut self, dt_s: f32) -> Option<(u8, f32)> {
        if self.guest_bounce_cooldown_ms > 0.0 {
            self.guest_bounce_cooldown_ms =
                (self.guest_bounce_cooldown_ms - dt_s * 1000.0).max(0.0);
        }
        if self.phase != MatchPhase::Playing
            || self.ball_vx <= 0.0
            || self.guest_bounce_cooldown_ms > 0.0
        {
            return None;
        }
        let vis_x = self.ball_x + self.err_x;
        let vis_y = self.ball_y + self.err_y;
        let right_face = PADDLE_GUEST_X - PADDLE_HALF_W;
        if vis_x + BALL_RADIUS_X >= right_face
            && vis_x <= PADDLE_GUEST_X + PADDLE_HALF_W
            && (vis_y - self.paddle_guest_y).abs()
                <= PADDLE_HALF_H + BALL_RADIUS_Y * PADDLE_CATCH_MULT
        {
            self.bounce_off_guest_paddle(vis_y, self.paddle_guest_y);
            self.err_x = 0.0;
            self.err_y = 0.0;
            self.guest_bounce_cooldown_ms = GUEST_BOUNCE_COOLDOWN_MS;
            self.local_hit_seq = self.local_hit_seq.wrapping_add(1);
            if self.local_hit_seq == 0 {
                self.local_hit_seq = 1;
            }
            return Some((self.local_hit_seq, self.ball_y));
        }
        None
    }

    fn finish_or_pause(&mut self) {
        self.ball_x = 0.5;
        self.ball_y = 0.5;
        self.ball_vx = 0.0;
        self.ball_vy = 0.0;
        if self.score_host >= self.target_score {
            self.phase = MatchPhase::Finished;
            self.winner = 1;
            self.phase_timer_ms = RESULTS_TIMEOUT_MS as f32;
        } else if self.score_guest >= self.target_score {
            self.phase = MatchPhase::Finished;
            self.winner = 2;
            self.phase_timer_ms = RESULTS_TIMEOUT_MS as f32;
        } else {
            self.phase = MatchPhase::PointPause;
            self.phase_timer_ms = POINT_PAUSE_MS as f32;
        }
    }

    /// Guest/spectator local dead-reckoning + smooth error decay between snapshots.
    fn step_remote(&mut self, dt_s: f32) {
        if self.phase == MatchPhase::Playing {
            self.ball_x = (self.ball_x + self.ball_vx * dt_s)
                .clamp(-BALL_RADIUS_X * 3.0, 1.0 + BALL_RADIUS_X * 3.0);
            self.ball_y =
                (self.ball_y + self.ball_vy * dt_s).clamp(BALL_RADIUS_Y, 1.0 - BALL_RADIUS_Y);
        }
        let decay = (-dt_s / 0.06).exp();
        self.err_x *= decay;
        self.err_y *= decay;
        if self.err_x.abs() < 1e-4 {
            self.err_x = 0.0;
        }
        if self.err_y.abs() < 1e-4 {
            self.err_y = 0.0;
        }
    }

    /// If the guest just performed a local client-side bounce, ignore older
    /// in-flight host snapshots still moving right until the host confirms.
    fn apply_snapshot(&mut self, snap: PingPongSnapshot, local_is_guest: bool) {
        let phase_changed = self.phase != snap.phase;
        let vis_x = self.ball_x + self.err_x;
        let vis_y = self.ball_y + self.err_y;
        self.phase = snap.phase;
        self.host_session = snap.host_session;
        self.guest_session = snap.guest_session;
        self.score_host = snap.score_host;
        self.score_guest = snap.score_guest;
        self.target_score = snap.target_score;
        let preserve_local_bounce = local_is_guest
            && !phase_changed
            && snap.phase == MatchPhase::Playing
            && self.guest_bounce_cooldown_ms > 0.0
            && self.ball_vx < 0.0
            && snap.ball_vx > 0.0;
        if !preserve_local_bounce {
            self.ball_x = snap.ball_x;
            self.ball_y = snap.ball_y;
            self.ball_vx = snap.ball_vx;
            self.ball_vy = snap.ball_vy;
        }
        self.paddle_host_y = snap.paddle_host_y;
        if !local_is_guest {
            self.paddle_guest_y = snap.paddle_guest_y;
        }
        self.phase_timer_ms = f32::from(snap.timer_ms);
        self.rematch_mask = snap.rematch_mask;
        self.winner = snap.winner;
        if phase_changed {
            self.err_x = 0.0;
            self.err_y = 0.0;
            self.guest_bounce_cooldown_ms = 0.0;
            if snap.phase == MatchPhase::Countdown {
                self.rematch_dwell_ms = 0.0;
                self.rematch_sent = false;
            }
        } else if !preserve_local_bounce {
            let dx = vis_x - self.ball_x;
            let dy = vis_y - self.ball_y;
            if dx.hypot(dy) < 0.25 {
                self.err_x = dx;
                self.err_y = dy;
            } else {
                self.err_x = 0.0;
                self.err_y = 0.0;
            }
        }
    }
}

/// Top-level state machine for room activities.
#[derive(Debug, Default)]
pub struct ActivityManager {
    state: ActivityInternal,
    next_match_id: u16,
    last_tick_ms: Option<u64>,
    /// Recently cancelled `(match_id, cancelled_at_ms)` entries so in-flight
    /// `ACT_STATE` frames cannot resurrect a locally cancelled activity.
    cancelled_matches: Vec<(u16, u64)>,
}

#[derive(Debug, Default)]
enum ActivityInternal {
    #[default]
    Idle,
    Lobby(LobbyState),
    PingPong(PingPongState),
    Billiards(BilliardsState),
}

impl ActivityManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.state, ActivityInternal::Idle)
    }

    /// Guest session id when an active match is running (used to query live RTT).
    pub fn guest_session(&self) -> Option<u16> {
        match &self.state {
            ActivityInternal::PingPong(p) => Some(p.guest_session),
            ActivityInternal::Billiards(b) => Some(b.guest_session),
            _ => None,
        }
    }

    /// Reset to `Idle` (used on room disconnect / rejoin / sleep resume).
    pub fn clear(&mut self) {
        self.state = ActivityInternal::Idle;
        self.last_tick_ms = None;
        self.cancelled_matches.clear();
    }

    fn record_cancelled(&mut self, match_id: u16, now_ms: u64) {
        self.cancelled_matches.retain(|&(id, ts)| {
            id != match_id && now_ms.saturating_sub(ts) < CANCELLED_MATCH_TTL_MS
        });
        self.cancelled_matches.push((match_id, now_ms));
    }

    fn is_cancelled(&mut self, match_id: u16, now_ms: u64) -> bool {
        self.cancelled_matches
            .retain(|&(_, ts)| now_ms.saturating_sub(ts) < CANCELLED_MATCH_TTL_MS);
        self.cancelled_matches.iter().any(|&(id, _)| id == match_id)
    }

    /// Local user proposes a new activity from the tray menu.
    pub fn propose(
        &mut self,
        kind: ActivityKind,
        self_session: u16,
        now_ms: u64,
    ) -> Option<OutboundActivity> {
        if self_session == 0 {
            return None;
        }
        self.next_match_id = self.next_match_id.wrapping_add(1).max(1);
        let match_id = self.next_match_id ^ self_session.rotate_left(5);
        let match_id = if match_id == 0 { 1 } else { match_id };
        self.state = ActivityInternal::Lobby(LobbyState {
            kind,
            match_id,
            host_session: self_session,
            started_ms: now_ms,
            target_score: DEFAULT_TARGET_SCORE,
            dwell_ms: 0.0,
            join_sent: false,
        });
        self.last_tick_ms = Some(now_ms);
        Some(OutboundActivity {
            kind: kind.to_wire(),
            op: ACT_PROPOSE,
            match_id,
            data: vec![DEFAULT_TARGET_SCORE],
            reliable: true,
        })
    }

    /// Local user cancels / leaves the current activity.
    pub fn cancel(&mut self, now_ms: u64) -> Option<OutboundActivity> {
        let (kind, match_id) = match &self.state {
            ActivityInternal::Idle => return None,
            ActivityInternal::Lobby(l) => (l.kind.to_wire(), l.match_id),
            ActivityInternal::PingPong(p) => (ACTIVITY_PING_PONG, p.match_id),
            ActivityInternal::Billiards(b) => (ACTIVITY_BILLIARDS, b.match_id),
        };
        self.state = ActivityInternal::Idle;
        self.record_cancelled(match_id, now_ms);
        Some(OutboundActivity {
            kind,
            op: ACT_CANCEL,
            match_id,
            data: Vec::new(),
            reliable: true,
        })
    }

    /// Tear down the activity if a participant left the room.
    pub fn on_peer_leave(&mut self, session: u16) {
        let should_clear = match &self.state {
            ActivityInternal::Idle => false,
            ActivityInternal::Lobby(l) => l.host_session == session,
            ActivityInternal::PingPong(p) => {
                p.host_session == session || p.guest_session == session
            }
            ActivityInternal::Billiards(b) => {
                b.host_session == session || b.guest_session == session
            }
        };
        if should_clear {
            self.state = ActivityInternal::Idle;
        }
    }

    /// Handle an incoming `ACTIVITY` wire frame. May return an immediate
    /// outbound frame (e.g. host broadcasting initial `ACT_STATE` on join).
    #[allow(clippy::too_many_arguments)]
    pub fn on_remote(
        &mut self,
        sender: u16,
        kind: u8,
        op: u8,
        match_id: u16,
        data: &[u8],
        seq: u16,
        self_session: u16,
        now_ms: u64,
    ) -> Option<OutboundActivity> {
        let act_kind = ActivityKind::from_wire(kind)?;
        match op {
            ACT_PROPOSE => {
                let target_score = data.first().copied().unwrap_or(DEFAULT_TARGET_SCORE).max(1);
                // Accept proposal when idle or when the same host re-proposes.
                let accept = match &self.state {
                    ActivityInternal::Idle => true,
                    ActivityInternal::Lobby(l) => l.host_session == sender,
                    ActivityInternal::PingPong(p) => p.phase == MatchPhase::Finished,
                    ActivityInternal::Billiards(b) => b.phase == BilliardsPhase::Finished,
                };
                if accept {
                    self.state = ActivityInternal::Lobby(LobbyState {
                        kind: act_kind,
                        match_id,
                        host_session: sender,
                        started_ms: now_ms,
                        target_score,
                        dwell_ms: 0.0,
                        join_sent: false,
                    });
                    self.last_tick_ms = Some(now_ms);
                }
                None
            }
            ACT_JOIN => match &mut self.state {
                ActivityInternal::Lobby(l)
                    if l.match_id == match_id
                        && l.host_session == self_session
                        && sender != self_session =>
                {
                    match l.kind {
                        ActivityKind::PingPong => {
                            let mut pp = PingPongState::new(
                                match_id,
                                self_session,
                                sender,
                                l.target_score,
                                now_ms,
                            );
                            pp.last_sync_ms = now_ms;
                            let snap = pp.snapshot().encode();
                            self.state = ActivityInternal::PingPong(pp);
                            Some(OutboundActivity {
                                kind: ACTIVITY_PING_PONG,
                                op: ACT_STATE,
                                match_id,
                                data: snap,
                                reliable: false,
                            })
                        }
                        ActivityKind::Billiards => {
                            let bb = BilliardsState::new(match_id, self_session, sender, now_ms);
                            let snap = bb.snapshot().encode();
                            self.state = ActivityInternal::Billiards(bb);
                            Some(OutboundActivity {
                                kind: ACTIVITY_BILLIARDS,
                                op: ACT_STATE,
                                match_id,
                                data: snap,
                                reliable: false,
                            })
                        }
                    }
                }
                ActivityInternal::PingPong(p)
                    if p.match_id == match_id
                        && p.host_session == self_session
                        && p.phase == MatchPhase::Finished
                        && sender == p.guest_session =>
                {
                    p.rematch_mask |= 0b10;
                    if p.rematch_mask == 0b11 {
                        p.reset_round();
                    }
                    p.last_sync_ms = now_ms;
                    Some(OutboundActivity {
                        kind: ACTIVITY_PING_PONG,
                        op: ACT_STATE,
                        match_id,
                        data: p.snapshot().encode(),
                        reliable: false,
                    })
                }
                ActivityInternal::Billiards(b)
                    if b.match_id == match_id
                        && b.host_session == self_session
                        && b.phase == BilliardsPhase::Finished
                        && sender == b.guest_session =>
                {
                    b.rematch_mask |= 0b10;
                    if b.rematch_mask == 0b11 {
                        b.reset_round();
                    }
                    b.last_sync_ms = now_ms;
                    Some(OutboundActivity {
                        kind: ACTIVITY_BILLIARDS,
                        op: ACT_STATE,
                        match_id,
                        data: b.snapshot().encode(),
                        reliable: false,
                    })
                }
                _ => None,
            },
            ACT_CANCEL => {
                let matches_id = match &self.state {
                    ActivityInternal::Idle => false,
                    ActivityInternal::Lobby(l) => {
                        l.match_id == match_id && l.host_session == sender
                    }
                    ActivityInternal::PingPong(p) => {
                        p.match_id == match_id
                            && (p.host_session == sender || p.guest_session == sender)
                    }
                    ActivityInternal::Billiards(b) => {
                        b.match_id == match_id
                            && (b.host_session == sender || b.guest_session == sender)
                    }
                };
                if matches_id {
                    self.state = ActivityInternal::Idle;
                    self.record_cancelled(match_id, now_ms);
                }
                None
            }
            ACT_STATE => match act_kind {
                ActivityKind::PingPong => {
                    let snap = PingPongSnapshot::decode(data)?;
                    // Reject degenerate sessions and frames not sent by the
                    // claimed host (prevents spoofing/hijacking).
                    if snap.host_session == 0
                        || snap.guest_session == 0
                        || snap.host_session == snap.guest_session
                        || snap.host_session != sender
                        || self_session == snap.host_session
                    {
                        return None;
                    }
                    let local_is_guest = self_session == snap.guest_session;
                    match &mut self.state {
                        ActivityInternal::PingPong(p)
                            if p.match_id == match_id && p.host_session == sender =>
                        {
                            if let Some(prev) = p.last_state_seq {
                                if !seq_newer_u16(seq, prev) {
                                    return None;
                                }
                            }
                            p.last_state_seq = Some(seq);
                            p.last_remote_state_ms = now_ms;
                            p.apply_snapshot(snap, local_is_guest);
                        }
                        ActivityInternal::Lobby(l)
                            if l.match_id == match_id && l.host_session == sender =>
                        {
                            let mut pp = PingPongState::new(
                                match_id,
                                snap.host_session,
                                snap.guest_session,
                                snap.target_score,
                                now_ms,
                            );
                            pp.last_state_seq = Some(seq);
                            pp.apply_snapshot(snap, local_is_guest);
                            self.state = ActivityInternal::PingPong(pp);
                        }
                        ActivityInternal::Idle => {
                            if self.is_cancelled(match_id, now_ms) {
                                return None;
                            }
                            // Spectator joining mid-match.
                            let mut pp = PingPongState::new(
                                match_id,
                                snap.host_session,
                                snap.guest_session,
                                snap.target_score,
                                now_ms,
                            );
                            pp.last_state_seq = Some(seq);
                            pp.apply_snapshot(snap, local_is_guest);
                            self.state = ActivityInternal::PingPong(pp);
                        }
                        _ => {}
                    }
                    None
                }
                ActivityKind::Billiards => {
                    let snap = BilliardsSnapshot::decode(data)?;
                    if snap.host_session == 0
                        || snap.guest_session == 0
                        || snap.host_session == snap.guest_session
                        || snap.host_session != sender
                        || self_session == snap.host_session
                    {
                        return None;
                    }
                    let local_is_turn = self_session == snap.guest_session && snap.turn == 2;
                    match &mut self.state {
                        ActivityInternal::Billiards(b)
                            if b.match_id == match_id && b.host_session == sender =>
                        {
                            if let Some(prev) = b.last_state_seq {
                                if !seq_newer_u16(seq, prev) {
                                    return None;
                                }
                            }
                            b.last_state_seq = Some(seq);
                            b.last_remote_state_ms = now_ms;
                            b.apply_snapshot(snap, local_is_turn);
                        }
                        ActivityInternal::Lobby(l)
                            if l.match_id == match_id && l.host_session == sender =>
                        {
                            let mut bb = BilliardsState::new(
                                match_id,
                                snap.host_session,
                                snap.guest_session,
                                now_ms,
                            );
                            bb.last_state_seq = Some(seq);
                            bb.apply_snapshot(snap, local_is_turn);
                            self.state = ActivityInternal::Billiards(bb);
                        }
                        ActivityInternal::Idle => {
                            if self.is_cancelled(match_id, now_ms) {
                                return None;
                            }
                            let mut bb = BilliardsState::new(
                                match_id,
                                snap.host_session,
                                snap.guest_session,
                                now_ms,
                            );
                            bb.last_state_seq = Some(seq);
                            bb.apply_snapshot(snap, local_is_turn);
                            self.state = ActivityInternal::Billiards(bb);
                        }
                        _ => {}
                    }
                    None
                }
            },
            ACT_INPUT => match act_kind {
                ActivityKind::PingPong => {
                    if data.len() != 2 && data.len() != 4 {
                        return None;
                    }
                    let paddle_y = decode_u16_norm(u16::from_le_bytes([data[0], data[1]]))
                        .clamp(PADDLE_HALF_H, 1.0 - PADDLE_HALF_H);
                    let hit_confirm = if data.len() == 4 && data[2] != 0 {
                        Some((data[2], f32::from(data[3]) / 255.0))
                    } else {
                        None
                    };
                    if let ActivityInternal::PingPong(p) = &mut self.state {
                        if p.match_id == match_id
                            && p.host_session == self_session
                            && p.guest_session == sender
                        {
                            if let Some(prev) = p.last_input_seq {
                                if !seq_newer_u16(seq, prev) {
                                    return None;
                                }
                            }
                            p.last_input_seq = Some(seq);
                            p.paddle_guest_y = paddle_y;

                            // Lag compensation: accept guest's local hit confirmation
                            // when the ball is approaching or inside the dynamic grace
                            // window, requiring both exact paddle contact and proximity
                            // to the host's ball Y so air-backtrack saves cannot occur.
                            if let Some((hit_seq, hit_ball_y)) = hit_confirm {
                                if hit_seq != p.last_confirmed_hit_seq
                                    && p.phase == MatchPhase::Playing
                                    && ((p.ball_vx > 0.0 && p.ball_x >= 0.65)
                                        || p.guest_grace_ms > 0.0)
                                    && (hit_ball_y - paddle_y).abs()
                                        <= PADDLE_HALF_H + BALL_RADIUS_Y * 1.05
                                    && (hit_ball_y - p.ball_y).abs() <= 0.20
                                {
                                    p.last_confirmed_hit_seq = hit_seq;
                                    p.bounce_off_guest_paddle(hit_ball_y, paddle_y);
                                    p.last_sync_ms = now_ms;
                                    return Some(OutboundActivity {
                                        kind: ACTIVITY_PING_PONG,
                                        op: ACT_STATE,
                                        match_id,
                                        data: p.snapshot().encode(),
                                        reliable: false,
                                    });
                                }
                            }
                        }
                    }
                    None
                }
                ActivityKind::Billiards => {
                    let (shoot, angle, power) = decode_aim_input(data)?;
                    if let ActivityInternal::Billiards(b) = &mut self.state {
                        if b.match_id == match_id
                            && b.host_session == self_session
                            && b.guest_session == sender
                            && b.phase == BilliardsPhase::Aiming
                            && b.turn == 2
                        {
                            // Reliable `shoot=true` bypasses unreliable preview `last_input_seq`
                            // so a 300 ms retry can never be dropped behind a newer `shoot=false`
                            // preview; `apply_shot` transitions out of `Aiming`, naturally
                            // deduplicating duplicate shot retries.
                            if !shoot {
                                if let Some(prev) = b.last_input_seq {
                                    if !seq_newer_u16(seq, prev) {
                                        return None;
                                    }
                                }
                                b.last_input_seq = Some(seq);
                            }
                            b.aim_angle = angle;
                            b.aim_power = power;
                            if shoot && b.apply_shot(angle, power) {
                                b.last_sync_ms = now_ms;
                                return Some(OutboundActivity {
                                    kind: ACTIVITY_BILLIARDS,
                                    op: ACT_STATE,
                                    match_id,
                                    data: b.snapshot().encode(),
                                    reliable: false,
                                });
                            }
                        }
                    }
                    None
                }
            },
            _ => None,
        }
    }

    /// Advance the active activity by one tick. Returns outbound wire frames
    /// to transmit (if any).
    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &mut self,
        now_ms: u64,
        cursor: (i32, i32),
        lmb_down: bool,
        primary: Rect,
        scale: f32,
        self_session: u16,
        guest_rtt_ms: Option<u32>,
    ) -> Vec<OutboundActivity> {
        let dt_s = self
            .last_tick_ms
            .map(|prev| (now_ms.saturating_sub(prev) as f32 / 1000.0).min(MAX_DT_S))
            .unwrap_or(0.0);
        self.last_tick_ms = Some(now_ms);
        let mut out = Vec::new();

        match &mut self.state {
            ActivityInternal::Idle => {}
            ActivityInternal::Lobby(l) => {
                if now_ms.saturating_sub(l.started_ms) >= LOBBY_TIMEOUT_MS {
                    let is_host = l.host_session == self_session;
                    let kind = l.kind.to_wire();
                    let match_id = l.match_id;
                    self.state = ActivityInternal::Idle;
                    if is_host {
                        out.push(OutboundActivity {
                            kind,
                            op: ACT_CANCEL,
                            match_id,
                            data: Vec::new(),
                            reliable: true,
                        });
                    }
                    return out;
                }
                if l.host_session != self_session && !l.join_sent && self_session != 0 {
                    let (zx, zy, zr) = lobby_join_zone(primary, scale);
                    let inside = ((cursor.0 as f32 - zx).hypot(cursor.1 as f32 - zy)) <= zr;
                    if inside {
                        l.dwell_ms = (l.dwell_ms + dt_s * 1000.0).min(DWELL_CONFIRM_MS as f32);
                        if l.dwell_ms >= DWELL_CONFIRM_MS as f32 {
                            l.join_sent = true;
                            out.push(OutboundActivity {
                                kind: l.kind.to_wire(),
                                op: ACT_JOIN,
                                match_id: l.match_id,
                                data: Vec::new(),
                                reliable: true,
                            });
                        }
                    } else {
                        l.dwell_ms = (l.dwell_ms - dt_s * 2000.0).max(0.0);
                    }
                }
            }
            ActivityInternal::PingPong(p) => {
                let court = court_rect(primary);
                let court_h = (court.3 - court.1).max(1.0);
                let norm_y = ((cursor.1 as f32 - court.1) / court_h)
                    .clamp(PADDLE_HALF_H, 1.0 - PADDLE_HALF_H);
                let is_host = p.host_session == self_session;
                let is_guest = p.guest_session == self_session;

                if is_host {
                    p.paddle_host_y = norm_y;
                    let grace_ms = dynamic_guest_grace_ms(guest_rtt_ms);
                    let important = p.step_host(dt_s, grace_ms);

                    // Post-match rematch dwell for host.
                    if p.phase == MatchPhase::Finished && !p.rematch_sent {
                        let (zx, zy, zr) = rematch_zone(court, scale);
                        let inside = ((cursor.0 as f32 - zx).hypot(cursor.1 as f32 - zy)) <= zr;
                        if inside {
                            p.rematch_dwell_ms =
                                (p.rematch_dwell_ms + dt_s * 1000.0).min(DWELL_CONFIRM_MS as f32);
                            if p.rematch_dwell_ms >= DWELL_CONFIRM_MS as f32 {
                                p.rematch_sent = true;
                                p.rematch_mask |= 0b01;
                                if p.rematch_mask == 0b11 {
                                    p.reset_round();
                                }
                                p.last_sync_ms = now_ms;
                                out.push(OutboundActivity {
                                    kind: ACTIVITY_PING_PONG,
                                    op: ACT_STATE,
                                    match_id: p.match_id,
                                    data: p.snapshot().encode(),
                                    reliable: false,
                                });
                            }
                        } else {
                            p.rematch_dwell_ms = (p.rematch_dwell_ms - dt_s * 2000.0).max(0.0);
                        }
                    }

                    if p.phase == MatchPhase::Finished && p.phase_timer_ms <= 0.0 {
                        let match_id = p.match_id;
                        self.state = ActivityInternal::Idle;
                        out.push(OutboundActivity {
                            kind: ACTIVITY_PING_PONG,
                            op: ACT_CANCEL,
                            match_id,
                            data: Vec::new(),
                            reliable: true,
                        });
                        return out;
                    }

                    if important || now_ms.saturating_sub(p.last_sync_ms) >= STATE_SYNC_INTERVAL_MS
                    {
                        p.last_sync_ms = now_ms;
                        out.push(OutboundActivity {
                            kind: ACTIVITY_PING_PONG,
                            op: ACT_STATE,
                            match_id: p.match_id,
                            data: p.snapshot().encode(),
                            reliable: false,
                        });
                    }
                } else {
                    if now_ms.saturating_sub(p.last_remote_state_ms) >= REMOTE_STATE_TIMEOUT_MS {
                        self.state = ActivityInternal::Idle;
                        return out;
                    }
                    p.step_remote(dt_s);
                    if is_guest {
                        p.paddle_guest_y = norm_y;
                        // Lag compensation: detect local paddle hit on guest's screen
                        // and confirm immediately to host (4-byte ACT_INPUT).
                        if let Some((hit_seq, hit_ball_y)) = p.check_guest_local_bounce(dt_s) {
                            p.last_input_ms = now_ms;
                            p.last_sent_paddle_y = norm_y;
                            let mut payload = Vec::with_capacity(4);
                            payload.extend_from_slice(&encode_u16_norm(norm_y).to_le_bytes());
                            payload.push(hit_seq);
                            payload.push((hit_ball_y.clamp(0.0, 1.0) * 255.0).round() as u8);
                            out.push(OutboundActivity {
                                kind: ACTIVITY_PING_PONG,
                                op: ACT_INPUT,
                                match_id: p.match_id,
                                data: payload,
                                reliable: false,
                            });
                        } else {
                            let moved = (norm_y - p.last_sent_paddle_y).abs() > 0.002;
                            if p.phase != MatchPhase::Finished
                                && (moved || now_ms.saturating_sub(p.last_input_ms) >= 120)
                                && now_ms.saturating_sub(p.last_input_ms) >= INPUT_SYNC_INTERVAL_MS
                            {
                                p.last_input_ms = now_ms;
                                p.last_sent_paddle_y = norm_y;
                                let wire_y = encode_u16_norm(norm_y).to_le_bytes().to_vec();
                                out.push(OutboundActivity {
                                    kind: ACTIVITY_PING_PONG,
                                    op: ACT_INPUT,
                                    match_id: p.match_id,
                                    data: wire_y,
                                    reliable: false,
                                });
                            }
                        }

                        // Post-match rematch dwell for guest.
                        if p.phase == MatchPhase::Finished && !p.rematch_sent {
                            let (zx, zy, zr) = rematch_zone(court, scale);
                            let inside = ((cursor.0 as f32 - zx).hypot(cursor.1 as f32 - zy)) <= zr;
                            if inside {
                                p.rematch_dwell_ms = (p.rematch_dwell_ms + dt_s * 1000.0)
                                    .min(DWELL_CONFIRM_MS as f32);
                                if p.rematch_dwell_ms >= DWELL_CONFIRM_MS as f32 {
                                    p.rematch_sent = true;
                                    out.push(OutboundActivity {
                                        kind: ACTIVITY_PING_PONG,
                                        op: ACT_JOIN,
                                        match_id: p.match_id,
                                        data: Vec::new(),
                                        reliable: true,
                                    });
                                }
                            } else {
                                p.rematch_dwell_ms = (p.rematch_dwell_ms - dt_s * 2000.0).max(0.0);
                            }
                        }
                    }
                }
            }
            ActivityInternal::Billiards(b) => {
                let table = table_rect(primary);
                let is_host = b.host_session == self_session;
                let is_guest = b.guest_session == self_session;
                let lmb_just_pressed = lmb_down && !b.prev_lmb_down;
                b.prev_lmb_down = lmb_down;

                if is_host {
                    let mut important = false;
                    if b.phase == BilliardsPhase::Aiming && b.turn == 1 {
                        if let Some((ang, pow)) =
                            b.update_local_aim(cursor, lmb_just_pressed, primary, table)
                        {
                            if b.apply_shot(ang, pow) {
                                important = true;
                            }
                        }
                    }
                    if b.step_host(dt_s) {
                        important = true;
                    }

                    // Host post-match rematch dwell.
                    if b.phase == BilliardsPhase::Finished && !b.rematch_sent {
                        let (zx, zy, zr) = rematch_zone(table, scale);
                        let inside = ((cursor.0 as f32 - zx).hypot(cursor.1 as f32 - zy)) <= zr;
                        if inside {
                            b.rematch_dwell_ms =
                                (b.rematch_dwell_ms + dt_s * 1000.0).min(DWELL_CONFIRM_MS as f32);
                            if b.rematch_dwell_ms >= DWELL_CONFIRM_MS as f32 {
                                b.rematch_sent = true;
                                b.rematch_mask |= 0b01;
                                if b.rematch_mask == 0b11 {
                                    b.reset_round();
                                }
                                important = true;
                            }
                        } else {
                            b.rematch_dwell_ms = (b.rematch_dwell_ms - dt_s * 2000.0).max(0.0);
                        }
                    }

                    if b.phase == BilliardsPhase::Finished && b.results_timer_ms <= 0.0 {
                        let match_id = b.match_id;
                        self.state = ActivityInternal::Idle;
                        out.push(OutboundActivity {
                            kind: ACTIVITY_BILLIARDS,
                            op: ACT_CANCEL,
                            match_id,
                            data: Vec::new(),
                            reliable: true,
                        });
                        return out;
                    }

                    let sync_ms = if b.phase == BilliardsPhase::Rolling {
                        STATE_SYNC_INTERVAL_MS
                    } else {
                        65
                    };
                    if important || now_ms.saturating_sub(b.last_sync_ms) >= sync_ms {
                        b.last_sync_ms = now_ms;
                        out.push(OutboundActivity {
                            kind: ACTIVITY_BILLIARDS,
                            op: ACT_STATE,
                            match_id: b.match_id,
                            data: b.snapshot().encode(),
                            reliable: false,
                        });
                    }
                } else {
                    if now_ms.saturating_sub(b.last_remote_state_ms) >= REMOTE_STATE_TIMEOUT_MS {
                        self.state = ActivityInternal::Idle;
                        return out;
                    }
                    if is_guest {
                        if b.phase == BilliardsPhase::Aiming && b.turn == 2 && !b.shot_sent_pending
                        {
                            if let Some((ang, pow)) =
                                b.update_local_aim(cursor, lmb_just_pressed, primary, table)
                            {
                                b.shot_sent_pending = true;
                                b.last_input_ms = now_ms;
                                out.push(OutboundActivity {
                                    kind: ACTIVITY_BILLIARDS,
                                    op: ACT_INPUT,
                                    match_id: b.match_id,
                                    data: encode_aim_input(true, ang, pow),
                                    reliable: true,
                                });
                            } else if now_ms.saturating_sub(b.last_input_ms) >= 65 {
                                b.last_input_ms = now_ms;
                                out.push(OutboundActivity {
                                    kind: ACTIVITY_BILLIARDS,
                                    op: ACT_INPUT,
                                    match_id: b.match_id,
                                    data: encode_aim_input(false, b.aim_angle, b.aim_power),
                                    reliable: false,
                                });
                            }
                        }

                        if b.phase == BilliardsPhase::Finished && !b.rematch_sent {
                            let (zx, zy, zr) = rematch_zone(table, scale);
                            let inside = ((cursor.0 as f32 - zx).hypot(cursor.1 as f32 - zy)) <= zr;
                            if inside {
                                b.rematch_dwell_ms = (b.rematch_dwell_ms + dt_s * 1000.0)
                                    .min(DWELL_CONFIRM_MS as f32);
                                if b.rematch_dwell_ms >= DWELL_CONFIRM_MS as f32 {
                                    b.rematch_sent = true;
                                    out.push(OutboundActivity {
                                        kind: ACTIVITY_BILLIARDS,
                                        op: ACT_JOIN,
                                        match_id: b.match_id,
                                        data: Vec::new(),
                                        reliable: true,
                                    });
                                }
                            } else {
                                b.rematch_dwell_ms = (b.rematch_dwell_ms - dt_s * 2000.0).max(0.0);
                            }
                        }
                    }
                }
            }
        }

        out
    }

    /// Build a renderer-ready snapshot of the current activity.
    pub fn view(
        &self,
        now_ms: u64,
        primary: Rect,
        scale: f32,
        self_session: u16,
        nick_of: &dyn Fn(u16) -> String,
    ) -> Option<ActivityView> {
        match &self.state {
            ActivityInternal::Idle => None,
            ActivityInternal::Lobby(l) => {
                let elapsed = now_ms.saturating_sub(l.started_ms);
                let remaining_s = (LOBBY_TIMEOUT_MS.saturating_sub(elapsed) / 1000) as u8;
                let is_host = l.host_session == self_session;
                let title = if is_host {
                    format!("Дело: {} — ждём соперника", l.kind.display_name())
                } else {
                    format!(
                        "{} зовёт в {}",
                        nick_of(l.host_session),
                        l.kind.display_name()
                    )
                };
                let subtitle = if is_host {
                    format!("Осталось {remaining_s} с · отмена в трее")
                } else if l.join_sent {
                    "Подтверждено, запуск…".to_string()
                } else {
                    format!("Наведи курсор в круг · {remaining_s} с")
                };
                let join_zone = if !is_host {
                    let (zx, zy, zr) = lobby_join_zone(primary, scale);
                    let progress = (l.dwell_ms / DWELL_CONFIRM_MS as f32).clamp(0.0, 1.0);
                    Some((zx, zy, zr, progress))
                } else {
                    None
                };
                Some(ActivityView::Lobby {
                    title,
                    subtitle,
                    remaining_s,
                    join_zone,
                    is_host,
                })
            }
            ActivityInternal::PingPong(p) => {
                let court = court_rect(primary);
                let banner = match p.phase {
                    MatchPhase::Countdown => {
                        let secs = (p.phase_timer_ms / 800.0).ceil().clamp(1.0, 3.0) as u8;
                        Some(format!("{secs}"))
                    }
                    MatchPhase::PointPause => Some("Гол!".to_string()),
                    MatchPhase::Finished => {
                        let win_session = if p.winner == 1 {
                            p.host_session
                        } else {
                            p.guest_session
                        };
                        Some(format!("Победил {}!", nick_of(win_session)))
                    }
                    MatchPhase::Playing => None,
                };
                let is_player = self_session == p.host_session || self_session == p.guest_session;
                let rematch_zone = if p.phase == MatchPhase::Finished && is_player {
                    let (zx, zy, zr) = rematch_zone(court, scale);
                    let progress = if p.rematch_sent {
                        1.0
                    } else {
                        (p.rematch_dwell_ms / DWELL_CONFIRM_MS as f32).clamp(0.0, 1.0)
                    };
                    let label = if p.rematch_sent {
                        "Ждём соперника".to_string()
                    } else {
                        "Реванш".to_string()
                    };
                    Some((zx, zy, zr, progress, label))
                } else {
                    None
                };
                Some(ActivityView::PingPong {
                    court,
                    host_session: p.host_session,
                    guest_session: p.guest_session,
                    score_host: p.score_host,
                    score_guest: p.score_guest,
                    ball_x: (p.ball_x + p.err_x).clamp(0.0, 1.0),
                    ball_y: (p.ball_y + p.err_y).clamp(0.0, 1.0),
                    paddle_host_y: p.paddle_host_y,
                    paddle_guest_y: p.paddle_guest_y,
                    phase: p.phase,
                    banner,
                    rematch_zone,
                })
            }
            ActivityInternal::Billiards(b) => {
                let table = table_rect(primary);
                let mut balls = [(0.0f32, 0.0f32, false); crate::billiards::BALL_COUNT];
                for (i, ball) in b.balls.iter().enumerate() {
                    balls[i] = (ball.x, ball.y, ball.pocketed);
                }
                let turn_session = if b.turn == 1 {
                    b.host_session
                } else {
                    b.guest_session
                };
                let is_my_turn = self_session == turn_session;
                let banner = match b.phase {
                    BilliardsPhase::Aiming => {
                        if is_my_turn {
                            "Ваш ход · прицел мышкой, удар ЛКМ".to_string()
                        } else {
                            format!("Ход: {}", nick_of(turn_session))
                        }
                    }
                    BilliardsPhase::Rolling => format!("Удар: {}", nick_of(turn_session)),
                    BilliardsPhase::Finished => {
                        let win_session = if b.winner == 1 {
                            b.host_session
                        } else {
                            b.guest_session
                        };
                        format!("Победил {}!", nick_of(win_session))
                    }
                };
                let aim = if b.phase == BilliardsPhase::Aiming && b.aim_power > 0.01 {
                    Some((b.aim_angle, b.aim_power))
                } else {
                    None
                };
                let is_player = self_session == b.host_session || self_session == b.guest_session;
                let rematch_zone = if b.phase == BilliardsPhase::Finished && is_player {
                    let (zx, zy, zr) = rematch_zone(table, scale);
                    let progress = if b.rematch_sent {
                        1.0
                    } else {
                        (b.rematch_dwell_ms / DWELL_CONFIRM_MS as f32).clamp(0.0, 1.0)
                    };
                    let label = if b.rematch_sent {
                        "Ждём соперника".to_string()
                    } else {
                        "Реванш".to_string()
                    };
                    Some((zx, zy, zr, progress, label))
                } else {
                    None
                };
                Some(ActivityView::Billiards(BilliardsView {
                    table,
                    host_session: b.host_session,
                    guest_session: b.guest_session,
                    turn: b.turn,
                    score_host: b.score_host,
                    score_guest: b.score_guest,
                    balls,
                    phase: b.phase,
                    aim,
                    banner,
                    rematch_zone,
                }))
            }
        }
    }
}

fn seq_newer_u16(seq: u16, last: u16) -> bool {
    seq != last && seq.wrapping_sub(last) < 0x8000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn primary_1080p() -> Rect {
        Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    }

    #[test]
    fn snapshot_wire_round_trip_and_truncation_guard() {
        let snap = PingPongSnapshot {
            phase: MatchPhase::Playing,
            host_session: 1,
            guest_session: 2,
            score_host: 3,
            score_guest: 2,
            target_score: 5,
            ball_x: 0.42,
            ball_y: 0.73,
            ball_vx: -0.85,
            ball_vy: 0.55,
            paddle_host_y: 0.30,
            paddle_guest_y: 0.80,
            timer_ms: 450,
            rematch_mask: 0b01,
            winner: 0,
        };
        let bytes = snap.encode();
        assert_eq!(bytes.len(), SNAPSHOT_WIRE_LEN);
        let decoded = PingPongSnapshot::decode(&bytes).expect("valid snapshot");
        assert_eq!(decoded.phase, snap.phase);
        assert_eq!(decoded.host_session, 1);
        assert_eq!(decoded.guest_session, 2);
        assert_eq!(decoded.score_host, 3);
        assert_eq!(decoded.score_guest, 2);
        assert!((decoded.ball_x - snap.ball_x).abs() < 0.001);
        assert!((decoded.ball_y - snap.ball_y).abs() < 0.001);
        assert!((decoded.ball_vx - snap.ball_vx).abs() < 0.002);
        assert!((decoded.ball_vy - snap.ball_vy).abs() < 0.002);
        assert!((decoded.paddle_host_y - snap.paddle_host_y).abs() < 0.001);
        assert!((decoded.paddle_guest_y - snap.paddle_guest_y).abs() < 0.001);

        // Negative cases: truncated or invalid phase.
        assert!(PingPongSnapshot::decode(&bytes[..10]).is_none());
        let mut bad_phase = bytes.clone();
        bad_phase[0] = 99;
        assert!(PingPongSnapshot::decode(&bad_phase).is_none());
    }

    #[test]
    fn lobby_dwell_triggers_join_and_starts_match() {
        let primary = primary_1080p();
        let mut host = ActivityManager::new();
        let mut guest = ActivityManager::new();

        let prop = host
            .propose(ActivityKind::PingPong, 1, 1_000)
            .expect("propose frame");
        assert_eq!(prop.op, ACT_PROPOSE);
        assert!(prop.reliable);

        guest.on_remote(
            1,
            prop.kind,
            prop.op,
            prop.match_id,
            &prop.data,
            1,
            2,
            1_020,
        );
        assert!(guest.is_active());

        // Hover outside zone: does not trigger join.
        let out = guest.tick(1_500, (10, 10), false, primary, 1.0, 2, None);
        assert!(out.is_empty());

        // Hover inside dwell circle for > 1000 ms across ticks -> emits ACT_JOIN.
        let (zx, zy, _) = lobby_join_zone(primary, 1.0);
        let mut join_msg = None;
        for step in 1..=25 {
            let msgs = guest.tick(
                1_500 + step * 50,
                (zx as i32, zy as i32),
                false,
                primary,
                1.0,
                2,
                None,
            );
            if let Some(m) = msgs.into_iter().find(|m| m.op == ACT_JOIN) {
                join_msg = Some(m);
                break;
            }
        }
        let join = join_msg.expect("guest emitted ACT_JOIN after dwell");
        assert_eq!(join.match_id, prop.match_id);

        // Host receives ACT_JOIN -> starts PingPong and emits initial ACT_STATE.
        let state_msg = host
            .on_remote(
                2,
                join.kind,
                join.op,
                join.match_id,
                &join.data,
                2,
                1,
                2_800,
            )
            .expect("host emitted initial ACT_STATE");
        assert_eq!(state_msg.op, ACT_STATE);

        // Guest applies initial state -> both are in PingPong Countdown.
        guest.on_remote(
            1,
            state_msg.kind,
            state_msg.op,
            state_msg.match_id,
            &state_msg.data,
            3,
            2,
            2_820,
        );
        let v = guest
            .view(2_820, primary, 1.0, 2, &|s| format!("P{s}"))
            .expect("guest view");
        assert!(matches!(
            v,
            ActivityView::PingPong {
                phase: MatchPhase::Countdown,
                ..
            }
        ));
    }

    #[test]
    fn paddle_bounce_and_score_progression_to_finish() {
        let mut pp = PingPongState::new(7, 1, 2, 2, 0);
        pp.launch_serve();
        assert_eq!(pp.phase, MatchPhase::Playing);

        // Force ball straight into left paddle -> bounces right and speeds up.
        pp.ball_x = PADDLE_HOST_X + PADDLE_HALF_W + BALL_RADIUS_X + 0.002;
        pp.ball_y = 0.5;
        pp.paddle_host_y = 0.5;
        pp.ball_vx = -0.7;
        pp.ball_vy = 0.0;
        let hit = pp.step_ball_fixed(FIXED_STEP_S, GUEST_GRACE_DEFAULT_MS);
        assert!(hit);
        assert!(pp.ball_vx > 0.7, "ball should reverse and accelerate");

        // Force two goals past right edge -> host wins at target_score = 2
        // (after the lag-compensation grace window expires).
        pp.ball_x = 1.05;
        pp.ball_vx = 0.8;
        pp.step_ball_fixed(FIXED_STEP_S, GUEST_GRACE_DEFAULT_MS); // enters guest grace window
        assert!(pp.guest_grace_ms > 0.0);
        for _ in 0..30 {
            if pp.step_ball_fixed(FIXED_STEP_S, GUEST_GRACE_DEFAULT_MS) {
                break;
            }
        }
        assert_eq!(pp.score_host, 1);
        assert_eq!(pp.phase, MatchPhase::PointPause);

        pp.launch_serve();
        pp.ball_x = 1.05;
        pp.ball_vx = 0.8;
        pp.step_ball_fixed(FIXED_STEP_S, GUEST_GRACE_DEFAULT_MS);
        for _ in 0..30 {
            if pp.step_ball_fixed(FIXED_STEP_S, GUEST_GRACE_DEFAULT_MS) {
                break;
            }
        }
        assert_eq!(pp.score_host, 2);
        assert_eq!(pp.phase, MatchPhase::Finished);
        assert_eq!(pp.winner, 1);
    }

    #[test]
    fn ping_pong_lag_comp_guest_hit_confirm_saves_ball_in_grace_window() {
        let mut host = ActivityManager::new();
        let prop = host.propose(ActivityKind::PingPong, 1, 100).unwrap();
        let _ = host.on_remote(2, prop.kind, ACT_JOIN, prop.match_id, &[], 1, 1, 110);

        // Dynamic grace scales smoothly with RTT and clamps cleanly.
        assert_eq!(dynamic_guest_grace_ms(None), GUEST_GRACE_DEFAULT_MS);
        assert_eq!(dynamic_guest_grace_ms(Some(10)), GUEST_GRACE_MIN_MS);
        assert!((dynamic_guest_grace_ms(Some(100)) - 75.0).abs() < 0.5);
        assert_eq!(dynamic_guest_grace_ms(Some(300)), GUEST_GRACE_MAX_MS);

        // Simulate high-RTT miss on host: ball passes right edge while host
        // still had stale guest paddle at y=0.1 -> host opens grace window.
        if let ActivityInternal::PingPong(p) = &mut host.state {
            p.launch_serve();
            p.paddle_guest_y = 0.1;
            p.ball_x = 1.03;
            p.ball_y = 0.5;
            p.ball_vx = 0.8;
            p.ball_vy = 0.0;
            p.step_ball_fixed(FIXED_STEP_S, dynamic_guest_grace_ms(Some(100)));
            assert!(p.guest_grace_ms > 0.0, "host must open grace window");
            assert_eq!(p.score_host, 0, "no immediate goal before grace expires");
        }

        // Off-trajectory air-backtrack hit_confirm (ball is at y=0.5, guest claims
        // y=0.85, delta 0.35 > 0.20) must be rejected without saving the ball.
        let mut bogus = Vec::with_capacity(4);
        bogus.extend_from_slice(&encode_u16_norm(0.85).to_le_bytes());
        bogus.push(9);
        bogus.push((0.85f32 * 255.0).round() as u8);
        assert!(host
            .on_remote(
                2,
                ACTIVITY_PING_PONG,
                ACT_INPUT,
                prop.match_id,
                &bogus,
                2,
                1,
                180
            )
            .is_none());

        // Within the dynamic 75 ms grace window (for 100 ms RTT), guest's valid
        // hit confirmation arrives with paddle_y = 0.5 and hit_ball_y = 0.5 -> bounce!
        let mut input = Vec::with_capacity(4);
        input.extend_from_slice(&encode_u16_norm(0.5).to_le_bytes());
        input.push(1); // hit_seq = 1
        input.push(128); // hit_ball_y ~= 0.5
        let reply = host
            .on_remote(
                2,
                ACTIVITY_PING_PONG,
                ACT_INPUT,
                prop.match_id,
                &input,
                3,
                1,
                200,
            )
            .expect("host immediately broadcasts bounce state");
        assert_eq!(reply.op, ACT_STATE);
        let snap = PingPongSnapshot::decode(&reply.data).unwrap();
        assert_eq!(snap.score_host, 0, "guest save prevented goal");
        assert!(snap.ball_vx < 0.0, "ball reversed back toward host");

        // Duplicate hit_seq must be ignored.
        assert!(host
            .on_remote(
                2,
                ACTIVITY_PING_PONG,
                ACT_INPUT,
                prop.match_id,
                &input,
                4,
                1,
                210
            )
            .is_none());

        // Guest local bounce triggers while crossing paddle plane and ignores
        // stale rightward host snapshots during cooldown; misses past paddle do not save.
        let mut guest_pp = PingPongState::new(prop.match_id, 1, 2, 5, 100);
        guest_pp.launch_serve();
        guest_pp.paddle_guest_y = 0.5;
        guest_pp.ball_x = PADDLE_GUEST_X - PADDLE_HALF_W - BALL_RADIUS_X + 0.002;
        guest_pp.ball_y = 0.5;
        guest_pp.ball_vx = 0.8;
        let (hseq, _) = guest_pp
            .check_guest_local_bounce(0.016)
            .expect("guest registers local bounce");
        assert_eq!(hseq, 1);
        assert!(guest_pp.ball_vx < 0.0);
        let mut stale_right = guest_pp.snapshot();
        stale_right.ball_vx = 0.8;
        guest_pp.apply_snapshot(stale_right, true);
        assert!(
            guest_pp.ball_vx < 0.0,
            "stale rightward snap overwrote local bounce"
        );

        let mut missed = PingPongState::new(prop.match_id, 1, 2, 5, 100);
        missed.launch_serve();
        missed.paddle_guest_y = 0.5;
        missed.ball_x = 1.01;
        missed.ball_y = 0.5;
        missed.ball_vx = 0.8;
        assert!(missed.check_guest_local_bounce(0.016).is_none());

        // Exact-hitbox guard (PADDLE_CATCH_MULT = 1.0): ball just outside
        // PADDLE_HALF_H + BALL_RADIUS_Y misses cleanly.
        let mut edge_miss = PingPongState::new(prop.match_id, 1, 2, 5, 100);
        edge_miss.launch_serve();
        edge_miss.paddle_guest_y = 0.5;
        edge_miss.ball_x = PADDLE_GUEST_X - PADDLE_HALF_W - BALL_RADIUS_X + 0.002;
        edge_miss.ball_y = 0.5 + PADDLE_HALF_H + BALL_RADIUS_Y + 0.005;
        edge_miss.ball_vx = 0.8;
        assert!(edge_miss.check_guest_local_bounce(0.016).is_none());
    }

    #[test]
    fn billiards_lobby_join_and_guest_shot_flow() {
        let primary = primary_1080p();
        let mut host = ActivityManager::new();
        let mut guest = ActivityManager::new();
        let prop = host.propose(ActivityKind::Billiards, 1, 100).unwrap();
        guest.on_remote(1, prop.kind, prop.op, prop.match_id, &prop.data, 1, 2, 110);
        let init = host
            .on_remote(2, prop.kind, ACT_JOIN, prop.match_id, &[], 2, 1, 120)
            .expect("host sends initial billiards state");
        assert_eq!(init.kind, ACTIVITY_BILLIARDS);
        if let ActivityInternal::Billiards(b) = &mut host.state {
            b.turn = 2;
        }
        let mut snap = BilliardsSnapshot::decode(&init.data).unwrap();
        snap.turn = 2;
        guest.on_remote(
            1,
            ACTIVITY_BILLIARDS,
            ACT_STATE,
            prop.match_id,
            &snap.encode(),
            3,
            2,
            130,
        );
        assert!(matches!(
            guest.view(130, primary, 1.0, 2, &|s| format!("P{s}")),
            Some(ActivityView::Billiards(_))
        ));

        // Even if a newer unreliable preview (seq=11) arrives BEFORE a reordered
        // reliable shot retry (seq=10), the host still executes the guest's shot.
        let preview = encode_aim_input(false, 0.25, 0.6);
        let shot = encode_aim_input(true, 0.25, 0.8);
        assert!(host
            .on_remote(
                2,
                ACTIVITY_BILLIARDS,
                ACT_INPUT,
                prop.match_id,
                &preview,
                11,
                1,
                150
            )
            .is_none());
        let state_after = host
            .on_remote(
                2,
                ACTIVITY_BILLIARDS,
                ACT_INPUT,
                prop.match_id,
                &shot,
                10,
                1,
                160,
            )
            .expect("reliable shot retry must survive reordered preview");
        let after_snap = BilliardsSnapshot::decode(&state_after.data).unwrap();
        assert_eq!(after_snap.phase, BilliardsPhase::Rolling);
    }

    #[test]
    fn peer_leave_and_cancel_clean_up_active_match() {
        let mut host = ActivityManager::new();
        let prop = host.propose(ActivityKind::PingPong, 1, 100).unwrap();
        host.on_remote(2, prop.kind, ACT_JOIN, prop.match_id, &[], 1, 1, 200);
        assert!(host.is_active());
        host.on_peer_leave(2);
        assert!(!host.is_active());

        let prop2 = host.propose(ActivityKind::PingPong, 1, 300).unwrap();
        let cancel = host.cancel(350).expect("cancel frame");
        assert_eq!(cancel.op, ACT_CANCEL);
        assert_eq!(cancel.match_id, prop2.match_id);
        assert!(!host.is_active());
    }

    #[test]
    fn cancel_prevents_in_flight_state_resurrection_and_remote_times_out() {
        let primary = primary_1080p();
        let mut host = ActivityManager::new();
        let mut guest = ActivityManager::new();
        let prop = host.propose(ActivityKind::PingPong, 1, 100).unwrap();
        guest.on_remote(1, prop.kind, prop.op, prop.match_id, &prop.data, 1, 2, 110);
        let init_state = host
            .on_remote(2, prop.kind, ACT_JOIN, prop.match_id, &[], 2, 1, 120)
            .unwrap();
        guest.on_remote(
            1,
            init_state.kind,
            init_state.op,
            init_state.match_id,
            &init_state.data,
            3,
            2,
            130,
        );
        assert!(guest.is_active());

        // Guest cancels locally -> Idle; in-flight ACT_STATE for the same
        // match_id must NOT resurrect the match.
        let _ = guest.cancel(500).expect("cancel");
        assert!(!guest.is_active());
        guest.on_remote(
            1,
            init_state.kind,
            init_state.op,
            init_state.match_id,
            &init_state.data,
            4,
            2,
            520,
        );
        assert!(
            !guest.is_active(),
            "in-flight ACT_STATE resurrected a cancelled match"
        );

        // Fresh match: if host goes silent beyond REMOTE_STATE_TIMEOUT_MS,
        // guest/spectator drops cleanly back to Idle.
        let mut spec = ActivityManager::new();
        spec.on_remote(
            1,
            init_state.kind,
            init_state.op,
            init_state.match_id,
            &init_state.data,
            5,
            3,
            1_000,
        );
        assert!(spec.is_active());
        spec.tick(
            1_000 + REMOTE_STATE_TIMEOUT_MS - 100,
            (0, 0),
            false,
            primary,
            1.0,
            3,
            None,
        );
        assert!(spec.is_active());
        spec.tick(
            1_000 + REMOTE_STATE_TIMEOUT_MS,
            (0, 0),
            false,
            primary,
            1.0,
            3,
            None,
        );
        assert!(!spec.is_active(), "silent remote match must time out");
    }

    #[test]
    fn act_state_rejects_third_peer_hijack_and_degenerate_sessions() {
        let primary = primary_1080p();
        let mut guest = ActivityManager::new();
        guest.on_remote(1, ACTIVITY_PING_PONG, ACT_PROPOSE, 42, &[5], 1, 2, 100);

        // Degenerate snapshots (zero or equal sessions) are rejected even when Idle.
        let mut idle = ActivityManager::new();
        let bad_zero = PingPongSnapshot {
            phase: MatchPhase::Playing,
            host_session: 1,
            guest_session: 0,
            score_host: 0,
            score_guest: 0,
            target_score: 5,
            ball_x: 0.5,
            ball_y: 0.5,
            ball_vx: 0.0,
            ball_vy: 0.0,
            paddle_host_y: 0.5,
            paddle_guest_y: 0.5,
            timer_ms: 0,
            rematch_mask: 0,
            winner: 0,
        };
        idle.on_remote(
            1,
            ACTIVITY_PING_PONG,
            ACT_STATE,
            42,
            &bad_zero.encode(),
            1,
            2,
            100,
        );
        assert!(!idle.is_active());

        // Peer C (session 3) tries to hijack Lobby owned by Host 1 for match_id 42.
        let hijack = PingPongSnapshot {
            host_session: 3,
            guest_session: 2,
            score_host: 4,
            ..bad_zero
        };
        guest.on_remote(
            3,
            ACTIVITY_PING_PONG,
            ACT_STATE,
            42,
            &hijack.encode(),
            2,
            2,
            110,
        );
        let v = guest
            .view(110, primary, 1.0, 2, &|s| format!("P{s}"))
            .unwrap();
        assert!(
            matches!(v, ActivityView::Lobby { .. }),
            "third-peer ACT_STATE hijacked lobby"
        );

        // Real host 1 starts match; peer C still cannot hijack active match.
        let legit = PingPongSnapshot {
            host_session: 1,
            guest_session: 2,
            score_host: 0,
            ..bad_zero
        };
        guest.on_remote(
            1,
            ACTIVITY_PING_PONG,
            ACT_STATE,
            42,
            &legit.encode(),
            3,
            2,
            120,
        );
        guest.on_remote(
            3,
            ACTIVITY_PING_PONG,
            ACT_STATE,
            42,
            &hijack.encode(),
            4,
            2,
            130,
        );
        let v = guest
            .view(130, primary, 1.0, 2, &|s| format!("P{s}"))
            .unwrap();
        match v {
            ActivityView::PingPong {
                host_session,
                score_host,
                ..
            } => {
                assert_eq!(host_session, 1);
                assert_eq!(score_host, 0);
            }
            _ => panic!("expected PingPong"),
        }
    }

    #[test]
    fn seq_freshness_rejects_reordered_state_and_input_across_u16_wrap() {
        let primary = primary_1080p();
        let mut host = ActivityManager::new();
        let mut guest = ActivityManager::new();
        let prop = host.propose(ActivityKind::PingPong, 1, 100).unwrap();
        let init = host
            .on_remote(2, prop.kind, ACT_JOIN, prop.match_id, &[], 1, 1, 110)
            .unwrap();
        guest.on_remote(
            1,
            init.kind,
            init.op,
            init.match_id,
            &init.data,
            u16::MAX,
            2,
            120,
        );

        // Older seq (u16::MAX - 1) must be ignored; wrapped newer seq (0) accepted.
        let mut snap = PingPongSnapshot::decode(&init.data).unwrap();
        snap.score_host = 4;
        guest.on_remote(
            1,
            init.kind,
            init.op,
            init.match_id,
            &snap.encode(),
            u16::MAX - 1,
            2,
            130,
        );
        if let Some(ActivityView::PingPong { score_host, .. }) =
            guest.view(130, primary, 1.0, 2, &|s| format!("P{s}"))
        {
            assert_eq!(score_host, 0, "stale seq overwrote state");
        }
        snap.score_host = 2;
        guest.on_remote(
            1,
            init.kind,
            init.op,
            init.match_id,
            &snap.encode(),
            0,
            2,
            140,
        );
        if let Some(ActivityView::PingPong { score_host, .. }) =
            guest.view(140, primary, 1.0, 2, &|s| format!("P{s}"))
        {
            assert_eq!(score_host, 2, "wrapped seq 0 should be accepted");
        }

        // Guest input across u16 wrap on host.
        let y_high = encode_u16_norm(0.8).to_le_bytes();
        let y_low = encode_u16_norm(0.2).to_le_bytes();
        host.on_remote(
            2,
            ACTIVITY_PING_PONG,
            ACT_INPUT,
            prop.match_id,
            &y_high,
            u16::MAX,
            1,
            150,
        );
        host.on_remote(
            2,
            ACTIVITY_PING_PONG,
            ACT_INPUT,
            prop.match_id,
            &y_low,
            u16::MAX - 2,
            1,
            160,
        );
        if let Some(ActivityView::PingPong { paddle_guest_y, .. }) =
            host.view(160, primary, 1.0, 1, &|s| format!("P{s}"))
        {
            assert!(
                (paddle_guest_y - 0.8).abs() < 0.01,
                "stale ACT_INPUT applied"
            );
        }
        host.on_remote(
            2,
            ACTIVITY_PING_PONG,
            ACT_INPUT,
            prop.match_id,
            &y_low,
            1,
            1,
            170,
        );
        if let Some(ActivityView::PingPong { paddle_guest_y, .. }) =
            host.view(170, primary, 1.0, 1, &|s| format!("P{s}"))
        {
            assert!(
                (paddle_guest_y - 0.2).abs() < 0.01,
                "wrapped ACT_INPUT rejected"
            );
        }
    }

    #[test]
    fn non_participant_cancel_ignored_and_rematch_cycle_resets_round() {
        let primary = primary_1080p();
        let mut host = ActivityManager::new();
        let prop = host.propose(ActivityKind::PingPong, 1, 100).unwrap();
        let _ = host.on_remote(2, prop.kind, ACT_JOIN, prop.match_id, &[], 1, 1, 110);

        // Third-party cancel (session 3) is ignored.
        host.on_remote(3, prop.kind, ACT_CANCEL, prop.match_id, &[], 2, 1, 120);
        assert!(host.is_active());

        // Force Finished state and confirm rematch from both guest and host.
        if let ActivityInternal::PingPong(p) = &mut host.state {
            p.score_host = 5;
            p.phase = MatchPhase::Finished;
            p.winner = 1;
            p.phase_timer_ms = RESULTS_TIMEOUT_MS as f32;
        }
        // Guest sends ACT_JOIN for rematch -> bit1 set, still Finished waiting for host.
        let _ = host.on_remote(2, prop.kind, ACT_JOIN, prop.match_id, &[], 3, 1, 200);
        assert!(matches!(
            host.view(200, primary, 1.0, 1, &|s| format!("P{s}")),
            Some(ActivityView::PingPong {
                phase: MatchPhase::Finished,
                ..
            })
        ));
        // Host hovers rematch circle for > 1000 ms -> both ready -> resets to Countdown 0:0.
        let (rx, ry, _) = rematch_zone(court_rect(primary), 1.0);
        for step in 1..=25 {
            let _ = host.tick(
                200 + step * 50,
                (rx as i32, ry as i32),
                false,
                primary,
                1.0,
                1,
                None,
            );
        }
        match host.view(1_600, primary, 1.0, 1, &|s| format!("P{s}")) {
            Some(ActivityView::PingPong {
                phase: MatchPhase::Countdown,
                score_host: 0,
                score_guest: 0,
                ..
            }) => {}
            other => panic!("expected reset Countdown 0:0, got {other:?}"),
        }
    }

    #[test]
    fn court_rect_respects_aspect_on_ultrawide_and_4_by_3() {
        let wide = court_rect(Rect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1080,
        });
        let w = wide.2 - wide.0;
        let h = wide.3 - wide.1;
        assert!((w / h - COURT_ASPECT).abs() < 0.01);
        assert!((h - 1080.0 * COURT_HEIGHT_FRAC).abs() < 1.0);

        let narrow = court_rect(Rect {
            left: 0,
            top: 0,
            right: 1024,
            bottom: 768,
        });
        let nw = narrow.2 - narrow.0;
        let nh = narrow.3 - narrow.1;
        assert!((nw / nh - COURT_ASPECT).abs() < 0.01);
        assert!(nw <= 1024.0 * COURT_MAX_WIDTH_FRAC + 0.5);
    }
}
