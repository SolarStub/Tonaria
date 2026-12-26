//! Deterministic per-peer profile color (stage-2 remainder: "цвета ников").
//!
//! MASTER_PLAN §6: "У каждого профиля индивидуальный цвет (цвет из roster,
//! `session_id -> color`)". Pure and stable across runs: a session id maps to
//! a hue at fixed saturation/lightness so a peer's cursor, nick badge and zZz
//! stay visually consistent and distinct from other members. No WinAPI.

/// Saturation and lightness fixed for legibility on the transparent overlay
/// (medium-bright, never near-white or near-black).
const SAT: f32 = 0.62;
const LIGHT: f32 = 0.60;

/// Deterministic color for a session id: a golden-angle hue spread so the
/// common case (small sequential session ids, 1..=16) lands far apart on the
/// hue wheel instead of clustering near 0. Returns RGB in 0..1 per channel.
pub fn session_color(session: u16) -> (f32, f32, f32) {
    let hue = ((f32::from(session) * 137.508) % 360.0) / 360.0;
    hsl_to_rgb(hue, SAT, LIGHT)
}

/// Standard HSL -> RGB (hue/sat/light in 0..1). Pure.
fn hsl_to_rgb(hue: f32, sat: f32, light: f32) -> (f32, f32, f32) {
    let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
    let h = (hue % 1.0) * 6.0;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = light - c / 2.0;
    (r + m, g + m, b + m)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic: the same session always maps to the same color.
    #[test]
    fn deterministic() {
        assert_eq!(session_color(1), session_color(1));
        assert_eq!(session_color(42), session_color(42));
        assert_ne!(session_color(1), session_color(2));
    }

    /// In gamut: every channel stays within 0..1 for the whole session range.
    #[test]
    fn in_gamut() {
        for session in 0..=u16::MAX {
            let (r, g, b) = session_color(session);
            assert!(
                (0.0..=1.0).contains(&r) && (0.0..=1.0).contains(&g) && (0.0..=1.0).contains(&b),
                "session {session} out of gamut: {r}, {g}, {b}"
            );
        }
    }

    /// Distinct: consecutive small session ids (the common room case) do not
    /// collide on the same RGB.
    #[test]
    fn consecutive_sessions_differ() {
        let colors: Vec<(f32, f32, f32)> = (1..=16).map(session_color).collect();
        for pair in colors.windows(2) {
            assert_ne!(pair[0], pair[1]);
        }
    }

    /// Legible: colors are neither near-black nor near-white (the fixed
    /// saturation/lightness keep a floor on brightness and a ceiling on wash).
    #[test]
    fn legible_brightness() {
        for session in 1..=16 {
            let (r, g, b) = session_color(session);
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            assert!(luma > 0.25, "session {session} too dark: {luma}");
            assert!(luma < 0.95, "session {session} too bright: {luma}");
        }
    }
}
