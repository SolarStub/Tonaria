//! Coordinate normalization: physical pixels <-> normalized u16 (0..=65535).
//!
//! The same pair of functions serves two contexts (MASTER_PLAN section 2, conflict 6):
//! - monitor-local coordinates inside one monitor (`POS.monitor_idx`);
//! - virtual-screen coordinates relative to the virtual origin.
//!
//! A recipient maps received coordinates onto its own layout proportionally;
//! physical fidelity across different monitor arrangements is not guaranteed
//! (accepted Figma-share-view compromise).

/// Map a pixel offset within one dimension to a normalized u16.
///
/// `px` is clamped to `size_px`; `size_px == 0` maps to 0. The right edge
/// (`px == size_px`) maps to 65535.
pub fn px_to_norm(px: u32, size_px: u32) -> u16 {
    if size_px == 0 {
        return 0;
    }
    let px = px.min(size_px);
    let scaled = (u64::from(px) * 65535 + u64::from(size_px) / 2) / u64::from(size_px);
    // scaled <= 65535 by construction.
    scaled as u16
}

/// Map a normalized u16 back to a pixel offset within one dimension.
///
/// `norm == 65535` maps to `size_px`; `size_px == 0` maps to 0.
pub fn norm_to_px(norm: u16, size_px: u32) -> u32 {
    if size_px == 0 {
        return 0;
    }
    let scaled = (u64::from(norm) * u64::from(size_px) + 65535 / 2) / 65535;
    scaled as u32
}

/// Fixed-point scale for spatial coordinates relative to the sender's primary
/// monitor height (`2048 = 1.0` primary height, signed `i16` range `~±16.0`
/// heights with subpixel precision).
pub const REL_SCALE: f32 = 2048.0;

/// Encode a spatial ratio (offset / primary_height) into signed fixed-point
/// `i16` using [`REL_SCALE`]. Non-finite inputs map safely: `NaN -> 0`,
/// `-inf -> i16::MIN`, `+inf -> i16::MAX`.
pub fn rel_to_fixed(ratio: f32) -> i16 {
    if ratio.is_nan() {
        return 0;
    }
    let scaled = (ratio * REL_SCALE).round();
    scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Decode a signed fixed-point `i16` spatial coordinate back to a ratio of
/// primary monitor height.
pub fn fixed_to_rel(val: i16) -> f32 {
    f32::from(val) / REL_SCALE
}

/// Fixed-point scale for spatial velocity relative to primary monitor height
/// per second (`256 = 1.0` primary height / s, signed `i16` range `~±128` H/s).
pub const VEL_SCALE: f32 = 256.0;

/// Encode a spatial velocity (primary heights / s) into signed fixed-point
/// `i16` using [`VEL_SCALE`]. Non-finite inputs map safely: `NaN -> 0`,
/// `-inf -> i16::MIN`, `+inf -> i16::MAX`.
pub fn vel_to_fixed(vel_heights_per_s: f32) -> i16 {
    if vel_heights_per_s.is_nan() {
        return 0;
    }
    let scaled = (vel_heights_per_s * VEL_SCALE).round();
    scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Decode a signed fixed-point `i16` spatial velocity back to primary heights
/// per second.
pub fn fixed_to_vel(val: i16) -> f32 {
    f32::from(val) / VEL_SCALE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_and_zero() {
        assert_eq!(px_to_norm(0, 1920), 0);
        assert_eq!(px_to_norm(1920, 1920), 65535);
        assert_eq!(norm_to_px(0, 1920), 0);
        assert_eq!(norm_to_px(65535, 1920), 1920);
    }

    #[test]
    fn zero_size_is_safe() {
        assert_eq!(px_to_norm(10, 0), 0);
        assert_eq!(norm_to_px(10, 0), 0);
    }

    #[test]
    fn clamps_out_of_range_px() {
        assert_eq!(px_to_norm(9999, 1920), 65535);
    }

    #[test]
    fn monotonic() {
        let size = 2560;
        let mut prev = 0;
        for px in 0..=size {
            let n = px_to_norm(px, size);
            assert!(n >= prev, "not monotonic at px={px}");
            prev = n;
        }
    }

    #[test]
    fn round_trip_within_one_px() {
        for size in [1280u32, 1920, 2560, 3840] {
            for px in (0..=size).step_by(size as usize / 64 + 1) {
                let back = norm_to_px(px_to_norm(px, size), size);
                assert!(
                    back as i64 - px as i64 <= 1 && px as i64 - back as i64 <= 1,
                    "px={px} size={size} back={back}"
                );
            }
        }
    }

    #[test]
    fn norm_round_trip_is_subpixel() {
        // norm->px rounds to <= 0.5 px; that is <= 0.5 * 65535 / size norm
        // quanta, plus the final rounding of <= 0.5 quanta.
        for size in [1280u32, 1920, 2560, 3840] {
            let tolerance = 65535 / (2 * size) + 2;
            for norm in (0..=65535u32).step_by(65535 / 64 + 1) {
                let back = px_to_norm(norm_to_px(norm as u16, size), size);
                let diff = i32::from(back) - i32::from(norm as u16);
                assert!(
                    diff.abs() <= tolerance as i32,
                    "norm={norm} size={size} back={back}"
                );
            }
        }
    }

    #[test]
    fn rel_fixed_round_trip_and_extremes() {
        assert_eq!(rel_to_fixed(0.0), 0);
        assert_eq!(fixed_to_rel(0), 0.0);
        assert_eq!(rel_to_fixed(1.0), 2048);
        assert_eq!(fixed_to_rel(2048), 1.0);
        assert_eq!(rel_to_fixed(-1.0), -2048);
        assert_eq!(fixed_to_rel(-2048), -1.0);

        // Typical 16:9 width ratio and negative secondary-monitor offset.
        for ratio in [-3.5f32, -1.7778, -0.5, 0.25, 1.3333, 1.7778, 4.25] {
            let encoded = rel_to_fixed(ratio);
            let decoded = fixed_to_rel(encoded);
            assert!(
                (decoded - ratio).abs() <= 0.5 / REL_SCALE + 1e-6,
                "ratio={ratio} encoded={encoded} decoded={decoded}"
            );
        }

        // Saturation and non-finite guards.
        assert_eq!(rel_to_fixed(100.0), i16::MAX);
        assert_eq!(rel_to_fixed(-100.0), i16::MIN);
        assert_eq!(rel_to_fixed(f32::INFINITY), i16::MAX);
        assert_eq!(rel_to_fixed(f32::NEG_INFINITY), i16::MIN);
        assert_eq!(rel_to_fixed(f32::NAN), 0);
    }

    #[test]
    fn vel_fixed_round_trip_and_extremes() {
        assert_eq!(vel_to_fixed(0.0), 0);
        assert_eq!(fixed_to_vel(0), 0.0);
        assert_eq!(vel_to_fixed(1.0), 256);
        assert_eq!(fixed_to_vel(256), 1.0);
        assert_eq!(vel_to_fixed(-1.5), -384);
        assert_eq!(fixed_to_vel(-384), -1.5);
        assert_eq!(vel_to_fixed(500.0), i16::MAX);
        assert_eq!(vel_to_fixed(-500.0), i16::MIN);
        assert_eq!(vel_to_fixed(f32::INFINITY), i16::MAX);
        assert_eq!(vel_to_fixed(f32::NEG_INFINITY), i16::MIN);
        assert_eq!(vel_to_fixed(f32::NAN), 0);
    }
}
