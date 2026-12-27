//! Renderer contract and the active backend.
//!
//! R2 (`dcomp`): Direct2D draw -> DirectComposition surface -> DWM commit.
//! R1 (UpdateLayeredWindow + CPU DIB) was removed: ULW does not composite on
//! the development machine and its CPU readback broke the memory budget.

pub mod dcomp;
pub mod text;

/// One cursor to draw in scene space (virtual-screen physical pixels).
#[derive(Debug, Clone)]
pub struct SceneCursor {
    pub x: f32,
    pub y: f32,
    /// RGB fill color, 0..1 per channel (deterministic per session; stage-2
    /// "цвета ников").
    pub color: (f32, f32, f32),
    /// Click feedback: pulse phase 0..1 (expanding fading ring); `None` =
    /// no click in flight.
    pub click: Option<f32>,
    /// Bad-link glyph: breathing alpha (0.6..0.9, ~3 s cycle) while the
    /// peer is stale; `None` = fresh peer. The cursor itself is
    /// deliberately NOT dimmed (user decision 2026-12-22; issue 006 /
    /// PROTOCOL.md "Reliability": stale > 300 ms -> indicator).
    pub bad_link_alpha: Option<f32>,
    /// Nick badge text beside the cursor (stage-4 nick badges); `None` = no
    /// badge (nick unknown yet, e.g. dev fake peers).
    pub nick: Option<String>,
    /// zZz animation phase (0..1, looping) while the peer is asleep; `None` =
    /// awake (stage-4 AFK).
    pub zzz: Option<f32>,
    /// Idle time (ms) to show when the local cursor hovers this sleeping
    /// peer; `None` = no tooltip (stage-4 AFK hover).
    pub idle_ms: Option<u64>,
    /// True while the peer is in an active game window (renders compact
    /// gamepad badge beside the cursor, issue 012).
    pub in_game: bool,
    /// True while the peer's cursor is captured and parked in the bottom-right
    /// corner (renders a subtle parking halo behind the cursor, issue 012).
    pub parked: bool,
}

/// One membrane segment in scene space (virtual-screen physical px). The
/// membrane is invisible by default (live-demo decision 2026-12-22); knock
/// waves light segments on demand.
#[derive(Debug, Clone, Copy)]
pub struct SceneSegment {
    pub ax: f32,
    pub ay: f32,
    pub bx: f32,
    pub by: f32,
}

/// A knock wave frame (stage 5.1, RGB-strip additive model, user spec round
/// 3): per-segment summed light across all live waves. Overlapping waves
/// accumulate brightness (clamped); the color stays the pure profile color
/// (the white blend was removed, user spec round 6).
#[derive(Debug, Clone)]
pub struct SceneFlash {
    /// Per-segment color (light-weighted dominant wave color, pure profile
    /// color — no white mix); same order/index as the membrane.
    pub colors: Vec<(f32, f32, f32)>,
    /// Per-segment summed intensity (0..1, clamped) for alpha.
    pub lights: Vec<f32>,
}

/// One impact spark in scene space (stage 5.1): a short glowing streak
/// along the velocity, white -> profile color by age, alpha -> 0.
#[derive(Debug, Clone, Copy)]
pub struct SceneSpark {
    pub x: f32,
    pub y: f32,
    /// Velocity (px/s): the streak points along it.
    pub vx: f32,
    pub vy: f32,
    /// Streak size (px): doubles as the stroke width.
    pub size: f32,
    /// Profile color (the spark's sender).
    pub color: (f32, f32, f32),
    /// Age fraction (0 = born, 1 = dead): drives the color shift.
    pub age: f32,
    /// Alpha at the current life (quadratic fade to 0).
    pub alpha: f32,
}

/// The room ball position in scene space (stage 5.1).
#[derive(Debug, Clone, Copy)]
pub struct SceneBall {
    pub x: f32,
    pub y: f32,
}

/// The off-screen indicator (production + dev sandbox): a glowing circle with
/// a cursor icon + a compact triangular arrow nose, floating inside the
/// nearest monitor edge (`anchor_x`/`anchor_y` = the damped `inner_rect`
/// indicator center), pointing at the peer's off-screen position
/// (`cursor_x`/`cursor_y`). `scale` is the elastic appearance factor
/// (`0 -> ~1.1 -> 1`); `arrow_len`/`arrow_base` shape the nose from the
/// out-of-view distance; `depth_scale`/`brightness` recede the badge with
/// distance.
#[derive(Debug, Clone, Copy)]
pub struct SceneIndicator {
    pub anchor_x: f32,
    pub anchor_y: f32,
    pub cursor_x: f32,
    pub cursor_y: f32,
    /// RGB profile color (0..1 per channel).
    pub color: (f32, f32, f32),
    /// Elastic appearance scale (0..~1.1).
    pub scale: f32,
    /// Arrow-nose length (px, from the out-of-view distance).
    pub arrow_len: f32,
    /// Arrow-nose base width (px, from the out-of-view distance).
    pub arrow_base: f32,
    /// Distance depth cue: badge scale multiplier (1.0 near -> 0.82 far).
    pub depth_scale: f32,
    /// Distance depth cue: brightness (alpha) multiplier (1.0 near -> 0.7 far).
    pub brightness: f32,
    /// Dev sandbox debug aid: draw a faint dashed guide line to the cursor.
    /// Always `false` for production peers.
    pub show_guide_line: bool,
}

/// A membrane rupture ripple segment (liquid membrane): a soft colored band
/// along a boundary/seam line. Endpoints in virtual-screen physical px +
/// profile RGB color + fade alpha (0..1, renderer applies the 0.35 peak).
#[derive(Debug, Clone, Copy)]
pub struct SceneRipple {
    pub ax: f32,
    pub ay: f32,
    pub bx: f32,
    pub by: f32,
    pub color: (f32, f32, f32),
    pub alpha: f32,
}

/// A glowing droplet particle (seam ejection or indicator retraction):
/// center + unit stretch direction + size factor (1..0) + profile RGB color +
/// fade alpha (0..1).
#[derive(Debug, Clone, Copy)]
pub struct SceneDroplet {
    pub x: f32,
    pub y: f32,
    pub dir_x: f32,
    pub dir_y: f32,
    pub size: f32,
    pub color: (f32, f32, f32),
    pub alpha: f32,
}

// ---------------------------------------------------------------------------
// Dev-only sandbox debug stand (virtual 4:3 neighbor): the dashed 4:3 frame
// and the wall-bumping bot marker. Compiled out of release builds
// (project-boundaries rule 3: dev markers never reach release artifacts).
// ---------------------------------------------------------------------------

/// One live wall-hit highlight on the sandbox frame: the segment to draw
/// (virtual-screen physical px) and its fade alpha (0..1).
#[cfg(feature = "dev")]
#[derive(Debug, Clone, Copy)]
pub struct SceneSandboxHit {
    pub ax: f32,
    pub ay: f32,
    pub bx: f32,
    pub by: f32,
    pub alpha: f32,
}

/// The virtual 4:3 neighbor frame (thin dashed rect) + its live highlights.
#[cfg(feature = "dev")]
#[derive(Debug, Clone)]
pub struct SceneSandboxFrame {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub hits: Vec<SceneSandboxHit>,
}

/// The sandbox bot marker position (virtual-screen physical px).
#[cfg(feature = "dev")]
#[derive(Debug, Clone, Copy)]
pub struct SceneSandboxBot {
    pub x: f32,
    pub y: f32,
}

/// Opt-in top-left per-peer network statistics HUD (todo 004).
#[derive(Debug, Clone)]
pub struct SceneNetStatsHud {
    /// Target monitor origin (primary monitor top-left in virtual pixels).
    pub origin: (i32, i32),
    /// `(line_text, rgb_color)` rows rendered top-to-bottom.
    pub lines: Vec<(String, (f32, f32, f32))>,
}

/// Bottom-right overlay toast notification (e.g. updater check/download progress).
#[derive(Debug, Clone, PartialEq)]
pub struct SceneToast {
    /// Target monitor origin (primary monitor top-left in virtual pixels).
    pub origin: (i32, i32),
    pub text: String,
    /// Optional progress bar fill (`0.0..=1.0`).
    pub progress: Option<f32>,
    pub accent: (f32, f32, f32),
}

/// Active room activity overlay (lobby invite / Ping-Pong court, todos 007 + 008).
#[derive(Debug, Clone)]
pub struct SceneActivity {
    /// Target monitor origin (primary monitor top-left in virtual pixels).
    pub origin: (i32, i32),
    pub view: crate::activity::ActivityView,
    pub host_color: (f32, f32, f32),
    pub guest_color: (f32, f32, f32),
    pub host_nick: String,
    pub guest_nick: String,
}

/// Everything the overlays draw for one frame.
#[derive(Debug, Clone, Default)]
pub struct Scene {
    pub cursors: Vec<SceneCursor>,
    /// Membrane segments (static per topology; drawn every frame).
    pub membrane: Vec<SceneSegment>,
    /// Active knock waves.
    pub flashes: Vec<SceneFlash>,
    /// Live impact sparks (stage 5.1).
    pub sparks: Vec<SceneSpark>,
    /// The room ball (stage 5.1).
    pub ball: Option<SceneBall>,
    /// Active capture mode: draws the on-screen exit button (stage 5.1 demo
    /// fix — the tray is unreachable while the overlay swallows clicks).
    pub capture_active: bool,
    /// Opt-in per-peer network stats mini-HUD (top-left of primary, todo 004).
    pub net_stats_hud: Option<SceneNetStatsHud>,
    /// Bottom-right update notification toast (with optional download progress bar).
    pub toast: Option<SceneToast>,
    /// Active room activity overlay (lobby dwell-circle / Ping-Pong match).
    pub activity: Option<SceneActivity>,
    /// Off-screen peer indicators (production peers + dev sandbox).
    pub indicators: Vec<SceneIndicator>,
    /// Membrane rupture ripples (peer viewport exit/enter + dev sandbox).
    pub ripples: Vec<SceneRipple>,
    /// Glowing droplets (peer indicator retraction + dev sandbox).
    pub droplets: Vec<SceneDroplet>,
    /// Dev-only sandbox debug stand: the virtual 4:3 neighbor frame.
    #[cfg(feature = "dev")]
    pub sandbox_frame: Option<SceneSandboxFrame>,
    /// Dev-only sandbox debug stand: the bot marker.
    #[cfg(feature = "dev")]
    pub sandbox_bot: Option<SceneSandboxBot>,
    /// Dev-only netcode diagnostic overlay (`--net-debug`): sync points,
    /// phase-colored trajectory trail, red snap vectors, error line, and HUD.
    #[cfg(feature = "dev")]
    pub net_debug: Option<crate::netdebug::NetDebugOverlay>,
}

/// On-screen exit-capture button geometry (stage 5.1): top-right corner of
/// every overlay surface in active mode. Shared contract between the
/// renderer (draw) and the overlay wproc (hit-test).
pub const EXIT_BUTTON_MARGIN: f32 = 24.0;
pub const EXIT_BUTTON_SIZE: f32 = 44.0;

/// A renderable overlay surface for one monitor.
pub trait OverlayRenderer {
    /// (Re)allocate the surface for a new pixel size.
    ///
    /// Wired to WM_SIZE now; topology rebuild (WM_DISPLAYCHANGE /
    /// WM_DPICHANGED) lands with stage 1.
    fn resize(&mut self, width: u32, height: u32) -> Result<(), crate::error::OverlayError>;

    /// Render `scene` and push it to the window.
    ///
    /// `dirty` restricts the updated region (`None` = full surface).
    fn render(
        &mut self,
        scene: &Scene,
        dirty: Option<DirtyRect>,
    ) -> Result<(), crate::error::OverlayError>;
}

/// Rectangle in pixels, relative to the overlay window origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}
