//! Room ball toy: deterministic fixed-step local simulation (pure).
//!
//! The ball is a room object (stage 5.1): every client simulates it locally
//! from the same relayed push events (`TOY_EVENT`). Fixed-step integration
//! (chunk-rate independent) keeps trajectories identical across clients for
//! the same impulse sequence; the residual divergence from event loss/timing
//! is the accepted toy-grade compromise (plan 5.1). No WinAPI.

use crate::membrane::{self, Rect, Segment};
use tonaria_protocol::types::TOY_IMPULSE_SCALE;

/// Ball radius (px, scene space).
pub const BALL_RADIUS_PX: f32 = 18.0;
/// Velocity decay per second (fraction of velocity lost per second).
pub const BALL_DRAG_PER_S: f32 = 0.6;
/// Bounce energy retention (0..1) against walls and seams.
pub const BALL_RESTITUTION: f32 = 0.8;
/// Speed cap (px/s).
pub const BALL_MAX_SPEED: f32 = 1600.0;
/// Fixed integration step (ms): trajectories never depend on the render
/// tick rate.
pub const BALL_STEP_MS: u64 = 8;
/// Cap per-tick integration time (ms) so modal stalls or clock hitches never
/// launch the ball across monitors in one frame.
pub const BALL_MAX_STEP_MS: u64 = 100;
/// Below this speed the ball rests (px/s).
pub const BALL_REST_SPEED: f32 = 6.0;
/// Reconciliation errors at or below this distance (px) blend smoothly over
/// [`BALL_BLEND_TAU_S`]; larger jumps snap cleanly.
pub const BALL_BLEND_SNAP_PX: f32 = 140.0;
/// Exponential decay time constant (s) for visual reconciliation offset.
pub const BALL_BLEND_TAU_S: f32 = 0.06;

/// The ball: position + velocity (scene px, px/s) with a fixed-step
/// integrator and smooth visual reconciliation against authoritative snapshots.
#[derive(Debug, Clone, PartialEq)]
pub struct Ball {
    pub x: f32,
    pub y: f32,
    /// Velocity in px/s.
    pub vx: f32,
    pub vy: f32,
    /// Unconsumed time below one fixed step (ms).
    pending_ms: u64,
    /// Visual blend residual (px) added to `(x, y)` in [`Self::render_pos`].
    offset_x: f32,
    offset_y: f32,
}

impl Ball {
    /// Ball at rest at (x, y).
    pub fn spawn(x: f32, y: f32) -> Self {
        Self {
            x,
            y,
            vx: 0.0,
            vy: 0.0,
            pending_ms: 0,
            offset_x: 0.0,
            offset_y: 0.0,
        }
    }

    /// Rendered position (scene px), including any active smooth-reconcile
    /// blend offset.
    pub fn render_pos(&self) -> (f32, f32) {
        (self.x + self.offset_x, self.y + self.offset_y)
    }

    /// True while the ball is either moving or finishing a visual blend.
    pub fn is_animating(&self) -> bool {
        self.speed() >= BALL_REST_SPEED || self.offset_x.abs() > 0.25 || self.offset_y.abs() > 0.25
    }

    /// Reconcile local simulation against an authoritative state snapshot.
    /// Small discrepancies blend smoothly; large jumps snap immediately.
    pub fn reconcile(&mut self, target_x: f32, target_y: f32, target_vx: f32, target_vy: f32) {
        if !target_x.is_finite()
            || !target_y.is_finite()
            || !target_vx.is_finite()
            || !target_vy.is_finite()
        {
            return;
        }
        let (rx, ry) = self.render_pos();
        let err_x = rx - target_x;
        let err_y = ry - target_y;
        let err = (err_x * err_x + err_y * err_y).sqrt();
        self.x = target_x;
        self.y = target_y;
        self.vx = target_vx;
        self.vy = target_vy;
        self.clamp_speed();
        if self.speed() < BALL_REST_SPEED {
            self.vx = 0.0;
            self.vy = 0.0;
        }
        self.pending_ms = 0;
        if err <= BALL_BLEND_SNAP_PX {
            self.offset_x = err_x;
            self.offset_y = err_y;
        } else {
            self.offset_x = 0.0;
            self.offset_y = 0.0;
        }
    }

    /// Re-project the ball across a monitor topology/resolution change (e.g.
    /// fullscreen game mode switch) preserving its primary-relative position,
    /// then clamp inside the new virtual bounds (or `fallback` if degenerate).
    pub fn remap_to_topology(
        &mut self,
        old_primary: Option<Rect>,
        new_primary: Option<Rect>,
        new_bounds: Rect,
        fallback: (f32, f32),
    ) {
        if let (Some(old_p), Some(new_p)) = (old_primary, new_primary) {
            let old_h = (old_p.bottom - old_p.top) as f32;
            let new_h = (new_p.bottom - new_p.top) as f32;
            if old_h > 0.0 && new_h > 0.0 {
                let rel_x = (self.x - old_p.left as f32) / old_h;
                let rel_y = (self.y - old_p.top as f32) / old_h;
                self.x = new_p.left as f32 + rel_x * new_h;
                self.y = new_p.top as f32 + rel_y * new_h;
                let scale = new_h / old_h;
                self.vx *= scale;
                self.vy *= scale;
                self.clamp_speed();
            }
        }
        let left = new_bounds.left as f32 + BALL_RADIUS_PX;
        let right = new_bounds.right as f32 - BALL_RADIUS_PX;
        let top = new_bounds.top as f32 + BALL_RADIUS_PX;
        let bottom = new_bounds.bottom as f32 - BALL_RADIUS_PX;
        if right > left && bottom > top {
            if self.x < left || self.x > right {
                self.x = self.x.clamp(left, right);
                self.vx = 0.0;
            }
            if self.y < top || self.y > bottom {
                self.y = self.y.clamp(top, bottom);
                self.vy = 0.0;
            }
        } else {
            self.x = fallback.0;
            self.y = fallback.1;
            self.vx = 0.0;
            self.vy = 0.0;
        }
        self.offset_x = 0.0;
        self.offset_y = 0.0;
        self.pending_ms = 0;
    }

    /// Current speed (px/s).
    pub fn speed(&self) -> f32 {
        (self.vx * self.vx + self.vy * self.vy).sqrt()
    }

    /// Apply a wire impulse (i8 components scaled by `TOY_IMPULSE_SCALE`).
    pub fn apply_impulse(&mut self, ix: i8, iy: i8) {
        self.vx += f32::from(ix) * TOY_IMPULSE_SCALE as f32;
        self.vy += f32::from(iy) * TOY_IMPULSE_SCALE as f32;
        self.clamp_speed();
    }

    /// Integrate `elapsed_ms` in fixed sub-steps: move, drag, bounce off the
    /// virtual-screen bounds and the seam segments. Sub-step leftovers stay
    /// pending, so chunking the same total elapsed time never changes the
    /// trajectory (determinism across clients). Per-call `elapsed_ms` is capped
    /// at [`BALL_MAX_STEP_MS`] to absorb modal stalls cleanly.
    pub fn step(&mut self, elapsed_ms: u64, bounds: Rect, seams: &[Segment]) {
        let clamped_ms = elapsed_ms.min(BALL_MAX_STEP_MS);
        self.pending_ms += clamped_ms;
        while self.pending_ms >= BALL_STEP_MS {
            self.pending_ms -= BALL_STEP_MS;
            self.integrate_one_step(bounds, seams);
        }
        if clamped_ms > 0 && (self.offset_x != 0.0 || self.offset_y != 0.0) {
            let dt = clamped_ms as f32 / 1000.0;
            let decay = (-dt / BALL_BLEND_TAU_S).exp();
            self.offset_x *= decay;
            self.offset_y *= decay;
            if self.offset_x.abs() < 0.25 {
                self.offset_x = 0.0;
            }
            if self.offset_y.abs() < 0.25 {
                self.offset_y = 0.0;
            }
        }
    }

    fn integrate_one_step(&mut self, bounds: Rect, seams: &[Segment]) {
        let dt = BALL_STEP_MS as f32 / 1000.0;
        self.x += self.vx * dt;
        self.y += self.vy * dt;

        // Drag toward rest.
        let decay = (1.0 - BALL_DRAG_PER_S * dt).max(0.0);
        self.vx *= decay;
        self.vy *= decay;
        if self.speed() < BALL_REST_SPEED {
            self.vx = 0.0;
            self.vy = 0.0;
        }
        self.clamp_speed();

        // Virtual-screen bounds (radius-aware).
        let left = bounds.left as f32 + BALL_RADIUS_PX;
        let right = bounds.right as f32 - BALL_RADIUS_PX;
        let top = bounds.top as f32 + BALL_RADIUS_PX;
        let bottom = bounds.bottom as f32 - BALL_RADIUS_PX;
        if right > left {
            if self.x < left {
                self.x = left;
                self.vx = -self.vx * BALL_RESTITUTION;
            } else if self.x > right {
                self.x = right;
                self.vx = -self.vx * BALL_RESTITUTION;
            }
        }
        if bottom > top {
            if self.y < top {
                self.y = top;
                self.vy = -self.vy * BALL_RESTITUTION;
            } else if self.y > bottom {
                self.y = bottom;
                self.vy = -self.vy * BALL_RESTITUTION;
            }
        }

        // Seam bounce: reflect off internal membrane segments.
        for seg in seams.iter().filter(|seg| seg.seam) {
            let (cx, cy) = membrane::closest_point(seg, self.x, self.y);
            let dx = self.x - cx;
            let dy = self.y - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist >= BALL_RADIUS_PX || dist < 1e-4 {
                continue;
            }
            // Unit normal of the segment (either orientation).
            let nx = -(seg.by - seg.ay) as f32;
            let ny = (seg.bx - seg.ax) as f32;
            let len = (nx * nx + ny * ny).sqrt();
            if len < 1e-4 {
                continue;
            }
            let nx = nx / len;
            let ny = ny / len;
            let side = if dx * nx + dy * ny >= 0.0 { 1.0 } else { -1.0 };
            let vn = self.vx * nx + self.vy * ny;
            if vn * side < 0.0 {
                // Moving into the seam: reflect about the normal.
                self.vx = (self.vx - 2.0 * vn * nx) * BALL_RESTITUTION;
                self.vy = (self.vy - 2.0 * vn * ny) * BALL_RESTITUTION;
            }
            // Rest the ball on its side of the seam, tangent-locked.
            self.x = cx + nx * side * BALL_RADIUS_PX;
            self.y = cy + ny * side * BALL_RADIUS_PX;
        }
    }

    fn clamp_speed(&mut self) {
        let speed = self.speed();
        if speed > BALL_MAX_SPEED {
            let scale = BALL_MAX_SPEED / speed;
            self.vx *= scale;
            self.vy *= scale;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> Rect {
        Rect {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 1000,
        }
    }

    fn seg(ax: i32, ay: i32, bx: i32, by: i32, seam: bool) -> Segment {
        Segment {
            ax,
            ay,
            bx,
            by,
            seam,
        }
    }

    #[test]
    fn resting_ball_stays_put() {
        let mut ball = Ball::spawn(500.0, 500.0);
        ball.step(5000, bounds(), &[]);
        assert_eq!((ball.x, ball.y), (500.0, 500.0));
        assert_eq!(ball.speed(), 0.0);
    }

    #[test]
    fn impulse_scales_by_the_wire_factor() {
        let mut ball = Ball::spawn(500.0, 500.0);
        ball.apply_impulse(8, -4);
        assert_eq!(ball.vx, 8.0 * TOY_IMPULSE_SCALE as f32);
        assert_eq!(ball.vy, -4.0 * TOY_IMPULSE_SCALE as f32);
    }

    #[test]
    fn drag_brings_the_ball_to_rest() {
        let mut ball = Ball::spawn(500.0, 500.0);
        ball.apply_impulse(10, 10);
        // 10 seconds of coasting in realistic ticks: well past the rest threshold.
        for _ in 0..100 {
            ball.step(100, bounds(), &[]);
        }
        assert_eq!(ball.speed(), 0.0);
        assert!(ball.x.is_finite() && ball.y.is_finite());
    }

    #[test]
    fn wall_bounce_reflects_and_stays_inside() {
        let mut ball = Ball::spawn(950.0, 500.0);
        ball.apply_impulse(10, 0); // fast rightward
        for _ in 0..30 {
            ball.step(100, bounds(), &[]);
        }
        assert!(ball.x <= 1000.0 - BALL_RADIUS_PX + 0.001);
        // The impulse reversed at the wall; residual motion is leftward or at rest.
        assert!(ball.vx <= 0.0);
    }

    #[test]
    fn seam_bounce_reflects_and_blocks_crossing() {
        // Horizontal seam at y=500 across the bounds; ball pushed down onto it.
        let seams = [seg(0, 500, 1000, 500, true)];
        let mut ball = Ball::spawn(500.0, 460.0);
        ball.apply_impulse(0, 10); // downward
        for _ in 0..20 {
            ball.step(100, bounds(), &seams);
        }
        // The ball never crossed below the seam (radius-aware rest on top).
        assert!(ball.y <= 500.0 - BALL_RADIUS_PX + 0.001, "y={}", ball.y);
    }

    #[test]
    fn outer_segments_do_not_bounce() {
        // A non-seam segment (outer bound piece) must not act as a barrier.
        let seams = [seg(400, 300, 600, 300, false)];
        let mut ball = Ball::spawn(500.0, 250.0);
        ball.apply_impulse(0, 6); // downward through the outer segment
        for _ in 0..20 {
            ball.step(100, bounds(), &seams);
        }
        assert!(ball.y > 300.0, "y={}", ball.y);
    }

    #[test]
    fn trajectories_are_chunk_rate_independent() {
        // Same impulse + same total elapsed time (within per-tick cap), split
        // differently: the fixed-step integrator yields the identical trajectory.
        let seams = [seg(0, 500, 1000, 500, true)];
        let mut one_shot = Ball::spawn(500.0, 400.0);
        one_shot.apply_impulse(5, 9);
        one_shot.step(80, bounds(), &seams);

        let mut chunked = Ball::spawn(500.0, 400.0);
        chunked.apply_impulse(5, 9);
        for _ in 0..10 {
            chunked.step(8, bounds(), &seams); // 10 x 8 ms = 80 ms
        }

        assert_eq!(one_shot, chunked);
    }

    #[test]
    fn step_caps_huge_stall_dt() {
        let mut capped = Ball::spawn(500.0, 500.0);
        capped.apply_impulse(10, 0);
        capped.step(5_000, bounds(), &[]);

        let mut reference = Ball::spawn(500.0, 500.0);
        reference.apply_impulse(10, 0);
        reference.step(BALL_MAX_STEP_MS, bounds(), &[]);
        assert_eq!(capped, reference);
    }

    #[test]
    fn reconcile_blends_small_errors_and_snaps_large_jumps() {
        let mut ball = Ball::spawn(500.0, 500.0);
        ball.reconcile(540.0, 500.0, 0.0, 0.0);
        // Immediate render position preserves continuity, then decays to target.
        assert!((ball.render_pos().0 - 500.0).abs() < 0.01);
        assert!(ball.is_animating());
        for _ in 0..20 {
            ball.step(30, bounds(), &[]);
        }
        assert!((ball.render_pos().0 - 540.0).abs() < 0.5);
        assert!(!ball.is_animating());

        // Large jump snaps immediately without residual offset.
        ball.reconcile(900.0, 500.0, 0.0, 0.0);
        assert_eq!(ball.render_pos(), (900.0, 500.0));
        // Non-finite inputs are ignored.
        ball.reconcile(f32::NAN, 100.0, 0.0, 0.0);
        assert_eq!(ball.render_pos(), (900.0, 500.0));
    }

    #[test]
    fn remap_to_topology_preserves_primary_relative_position_and_clamps() {
        let old_primary = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let new_primary = Rect {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        let mut ball = Ball::spawn(960.0, 540.0); // center of 1080p primary
        ball.remap_to_topology(
            Some(old_primary),
            Some(new_primary),
            new_primary,
            (640.0, 360.0),
        );
        assert!((ball.x - 640.0).abs() < 0.5);
        assert!((ball.y - 360.0).abs() < 0.5);

        // Ball outside new bounds gets clamped inside.
        let mut outside = Ball::spawn(3000.0, 540.0);
        outside.remap_to_topology(
            Some(old_primary),
            Some(new_primary),
            new_primary,
            (640.0, 360.0),
        );
        assert!(outside.x <= 1280.0 - BALL_RADIUS_PX + 0.01);
        assert_eq!(outside.vx, 0.0);
    }

    #[test]
    fn speed_cap_holds() {
        let mut ball = Ball::spawn(500.0, 500.0);
        // Repeated max impulses: speed never exceeds the cap.
        for _ in 0..50 {
            ball.apply_impulse(i8::MAX, i8::MAX);
        }
        assert!(ball.speed() <= BALL_MAX_SPEED + 0.001);
    }
}
