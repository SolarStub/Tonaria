//! Impact sparks (stage 5.1): short-lived glowing streaks from the knock
//! point, user spec 2026-12-22 / round 9 — an intensity GATE: below
//! [`SPARK_INTENSITY_THRESHOLD`] (light, everyday edge touches) NO sparks
//! spawn (the smooth wave alone carries the touch); at/above the threshold
//! the count scales 3..14 with the impact intensity. Strictly inside the
//! screen (±65° fan around the inward edge normal), randomized
//! speed/size/lifetime, drag + slight gravity, drawn as short strokes along
//! the velocity with a white -> profile-color shift and alpha -> 0 fade.
//! Pure and seeded (deterministic given the same seed).

/// Tiny deterministic PRNG (xorshift64*), no dependencies. Seeded per knock
/// so each impact looks different but replays identically for tests.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1) // zero state would stick; force odd
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// Uniform float in 0..1.
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / ((1u64 << 24) as f32)
    }

    /// Uniform float in `[lo, hi)`.
    pub fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + self.next_f32() * (hi - lo)
    }
}

/// One spark: scene position, velocity, streak size, brightness, life.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spark {
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    /// Streak size (px): doubles as the stroke width; the drawn streak is
    /// ~3x this along the velocity.
    pub size: f32,
    /// Brightness at birth (0..1).
    pub brightness: f32,
    /// Remaining life (ms).
    pub life_ms: u32,
    /// Total life (ms).
    pub max_life_ms: u32,
    /// Profile color (the spark's sender); rendered white -> color by age.
    pub color: (f32, f32, f32),
}

/// Spark intensity gate (user spec round 9): below this knock intensity
/// (light, everyday edge touches) NO sparks spawn — the smooth wave alone
/// carries the touch.
pub const SPARK_INTENSITY_THRESHOLD: f32 = 0.45;
/// Spark count range (user spec round 9): 3 at the intensity threshold .. 14
/// at maximum intensity (1.0). Below the threshold the count is 0.
pub const SPARK_COUNT_MIN: usize = 3;
pub const SPARK_COUNT_MAX: usize = 14;
/// Speed range (px/s).
pub const SPARK_SPEED_MIN: f32 = 120.0;
pub const SPARK_SPEED_MAX: f32 = 450.0;
/// Size range (px).
pub const SPARK_SIZE_MIN: f32 = 1.5;
pub const SPARK_SIZE_MAX: f32 = 3.5;
/// Lifetime range (ms).
pub const SPARK_LIFE_MIN_MS: u32 = 200;
pub const SPARK_LIFE_MAX_MS: u32 = 500;
/// Fan half-angle around the inward normal (degrees, user spec: strictly
/// inside the screen).
pub const SPARK_FAN_HALF_ANGLE_DEG: f32 = 65.0;
/// Slight downward gravity (px/s^2).
pub const SPARK_GRAVITY_PX_S2: f32 = 300.0;
/// Velocity drag per second (fraction lost per second, exponential-ish).
pub const SPARK_DRAG_PER_S: f32 = 1.6;
/// Hard cap on live sparks (safety net; realistic drumming stays far below
/// it — waves/sparks are otherwise removed only at zero light, user spec
/// round 3).
pub const SPARK_MAX_LIVE: usize = 256;

/// Spark count from the knock intensity (user spec round 9): 0 below
/// [`SPARK_INTENSITY_THRESHOLD`] (light touches spawn nothing), then linear
/// 3..14 from the threshold to maximum intensity (1.0). Pure.
pub fn spark_count(intensity: f32) -> usize {
    if intensity < SPARK_INTENSITY_THRESHOLD {
        return 0;
    }
    let t = ((intensity - SPARK_INTENSITY_THRESHOLD) / (1.0 - SPARK_INTENSITY_THRESHOLD))
        .clamp(0.0, 1.0);
    SPARK_COUNT_MIN + ((SPARK_COUNT_MAX - SPARK_COUNT_MIN) as f32 * t).round() as usize
}

/// Spawn sparks at an impact: `normal` is the inward edge normal (unit);
/// every spark flies strictly inside the screen within
/// ±[`SPARK_FAN_HALF_ANGLE_DEG`] of it. `intensity` (the linear knock
/// intensity 0..1) gates and scales the count (see [`spark_count`]); below
/// the threshold an empty vector is returned (no sparks at all).
pub fn spawn_sparks(
    rng: &mut Rng,
    hit: (f32, f32),
    normal: (f32, f32),
    intensity: f32,
    color: (f32, f32, f32),
) -> Vec<Spark> {
    let count = spark_count(intensity);
    let base_angle = normal.1.atan2(normal.0);
    let fan = SPARK_FAN_HALF_ANGLE_DEG.to_radians();
    (0..count)
        .map(|_| {
            let angle = base_angle + rng.range(-fan, fan);
            let speed = rng.range(SPARK_SPEED_MIN, SPARK_SPEED_MAX);
            let life = rng.range(SPARK_LIFE_MIN_MS as f32, SPARK_LIFE_MAX_MS as f32) as u32;
            Spark {
                x: hit.0,
                y: hit.1,
                vx: angle.cos() * speed,
                vy: angle.sin() * speed,
                size: rng.range(SPARK_SIZE_MIN, SPARK_SIZE_MAX),
                brightness: rng.range(0.7, 1.0),
                life_ms: life,
                max_life_ms: life,
                color,
            }
        })
        .collect()
}

/// Integrate sparks: gravity down, drag, move; drop expired. `dt_ms` is the
/// tick delta. Pure (frame-rate independent within a tick budget: the
/// constants are per-second rates).
pub fn step_sparks(sparks: &mut Vec<Spark>, dt_ms: u64) {
    let dt = dt_ms as f32 / 1000.0;
    let drag = (1.0 - SPARK_DRAG_PER_S * dt).max(0.0);
    sparks.retain_mut(|spark| {
        spark.life_ms = spark.life_ms.saturating_sub(dt_ms as u32);
        if spark.life_ms == 0 {
            return false;
        }
        spark.vy += SPARK_GRAVITY_PX_S2 * dt;
        spark.vx *= drag;
        spark.vy *= drag;
        spark.x += spark.vx * dt;
        spark.y += spark.vy * dt;
        true
    });
}

/// Age fraction (0 = born, 1 = dead) — drives the white -> color shift and
/// the alpha fade.
pub fn spark_age(spark: &Spark) -> f32 {
    if spark.max_life_ms == 0 {
        return 1.0;
    }
    1.0 - spark.life_ms as f32 / spark.max_life_ms as f32
}

/// Alpha at the current life (quadratic fade to 0, user spec).
pub fn spark_alpha(spark: &Spark) -> f32 {
    let t = spark.life_ms as f32 / spark.max_life_ms as f32;
    (spark.brightness * t * t).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rng_is_deterministic_and_spread() {
        let a: Vec<u64> = {
            let mut r = Rng::new(42);
            (0..8).map(|_| r.next_u64()).collect()
        };
        let b: Vec<u64> = {
            let mut r = Rng::new(42);
            (0..8).map(|_| r.next_u64()).collect()
        };
        assert_eq!(a, b);
        assert!(a.iter().any(|&v| v != 0));
        let f: Vec<f32> = {
            let mut r = Rng::new(7);
            (0..200).map(|_| r.next_f32()).collect()
        };
        assert!(f.iter().all(|v| (0.0..1.0).contains(v)));
        let mean = f.iter().sum::<f32>() / f.len() as f32;
        assert!(mean > 0.35 && mean < 0.65, "uniform-ish mean: {mean}");
    }

    /// Spark count gate + scale (user spec round 9): below the intensity
    /// threshold nothing spawns; at/above it the count grows 3..14.
    #[test]
    fn spark_count_is_gated_and_scales_from_threshold_to_max() {
        let color = (1.0, 0.5, 0.2);
        // Below the threshold (0.45): zero sparks — light touches are quiet.
        assert_eq!(spark_count(0.0), 0);
        assert_eq!(spark_count(0.2), 0);
        assert_eq!(spark_count(SPARK_INTENSITY_THRESHOLD - 0.01), 0);
        assert!(spawn_sparks(&mut Rng::new(1), (0.0, 0.0), (1.0, 0.0), 0.3, color).is_empty());
        // Exactly at the threshold: the minimum burst (3).
        assert_eq!(spark_count(SPARK_INTENSITY_THRESHOLD), SPARK_COUNT_MIN);
        assert_eq!(
            spawn_sparks(
                &mut Rng::new(2),
                (0.0, 0.0),
                (1.0, 0.0),
                SPARK_INTENSITY_THRESHOLD,
                color
            )
            .len(),
            SPARK_COUNT_MIN
        );
        // Maximum intensity: 14; clamped above behaves like 1.0.
        assert_eq!(spark_count(1.0), SPARK_COUNT_MAX);
        assert_eq!(spark_count(5.0), SPARK_COUNT_MAX);
        // Linear midpoint (0.725): strictly between the endpoints (the exact
        // count depends on f32 rounding at the half-step, so bound it).
        let mid = (SPARK_INTENSITY_THRESHOLD + 1.0) / 2.0;
        let c = spark_count(mid);
        assert!(c > SPARK_COUNT_MIN && c < SPARK_COUNT_MAX, "mid count: {c}");
        // Monotonic across the gated range.
        let mut prev = 0;
        for i in 0..=20 {
            let c = spark_count(i as f32 / 20.0);
            assert!(
                c >= prev,
                "not monotonic at {}: {c} < {prev}",
                i as f32 / 20.0
            );
            prev = c;
        }
    }

    #[test]
    fn sparks_fly_strictly_inside_the_fan() {
        let normal = (0.0, -1.0); // inward = up
        let sparks = spawn_sparks(
            &mut Rng::new(5),
            (100.0, 100.0),
            normal,
            1.0,
            (1.0, 1.0, 1.0),
        );
        let base = normal.1.atan2(normal.0); // -90°
        let fan = SPARK_FAN_HALF_ANGLE_DEG.to_radians();
        for spark in &sparks {
            let angle = spark.vy.atan2(spark.vx);
            let mut delta = (angle - base).abs();
            if delta > std::f32::consts::PI {
                delta = std::f32::consts::TAU - delta;
            }
            assert!(
                delta <= fan + 1e-3,
                "spark outside the fan: {delta:?} > {fan:?}"
            );
            // Strictly inside: never pointing outward (down).
            assert!(spark.vy < 0.0, "spark points outward: vy={}", spark.vy);
            let speed = (spark.vx * spark.vx + spark.vy * spark.vy).sqrt();
            assert!(
                (SPARK_SPEED_MIN..=SPARK_SPEED_MAX).contains(&speed),
                "speed {speed}"
            );
            assert!((SPARK_SIZE_MIN..=SPARK_SIZE_MAX).contains(&spark.size));
            assert!(
                (SPARK_LIFE_MIN_MS..=SPARK_LIFE_MAX_MS).contains(&spark.max_life_ms),
                "life {}",
                spark.max_life_ms
            );
        }
    }

    #[test]
    fn step_moves_with_gravity_drag_and_expires() {
        let mut sparks = vec![Spark {
            x: 0.0,
            y: 0.0,
            vx: 300.0,
            vy: 0.0,
            size: 2.0,
            brightness: 1.0,
            life_ms: 300,
            max_life_ms: 300,
            color: (1.0, 1.0, 1.0),
        }];
        // 100 ms: moves right, gains downward velocity (gravity), ages.
        step_sparks(&mut sparks, 100);
        assert_eq!(sparks.len(), 1);
        assert!(sparks[0].x > 0.0, "moved right: {}", sparks[0].x);
        assert!(sparks[0].vy > 0.0, "gravity pulled down: {}", sparks[0].vy);
        assert_eq!(sparks[0].life_ms, 200);
        // Past the lifetime: expired.
        step_sparks(&mut sparks, 250);
        assert!(sparks.is_empty());
    }

    #[test]
    fn alpha_fades_quadratically_and_age_grows() {
        let spark = Spark {
            x: 0.0,
            y: 0.0,
            vx: 0.0,
            vy: 0.0,
            size: 2.0,
            brightness: 1.0,
            life_ms: 150,
            max_life_ms: 300,
            color: (1.0, 1.0, 1.0),
        };
        assert!((spark_alpha(&spark) - 0.25).abs() < 1e-3); // (0.5)^2
        assert!((spark_age(&spark) - 0.5).abs() < 1e-3);
    }
}
