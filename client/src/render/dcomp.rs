//! R2 pipeline: Direct2D draw -> DirectComposition surface -> DWM commit.
//!
//! Why not UpdateLayeredWindow (R1): on the development machine (Windows 10
//! 22H2) ULW returns success but DWM never composites the layered bitmap
//! (verified by experiment: a class background brush paints, ULW content
//! does not). DirectComposition composites correctly here and keeps the
//! frame GPU-resident (no CPU readback, no per-monitor DIB), which also
//! brings process memory back into the stage-1 budget.
//!
//! Surfaces are created with `DXGI_ALPHA_MODE_PREMULTIPLIED`, matching the
//! premultiplied output of Direct2D drawing.

use std::collections::HashMap;
use std::rc::Rc;

use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, HWND, POINT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1Brush, ID2D1DeviceContext, ID2D1Factory, ID2D1Factory1,
    ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND,
    D2D1_DASH_STYLE_SOLID, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_LINE_JOIN_ROUND, D2D1_STROKE_STYLE_PROPERTIES1,
    D2D1_STROKE_TRANSFORM_TYPE_FIXED,
};
// Dev-only sandbox debug stand: custom dash style for the virtual 4:3 frame.
#[cfg(feature = "dev")]
use windows::Win32::Graphics::Direct2D::{
    D2D1_CAP_STYLE_FLAT, D2D1_DASH_STYLE_CUSTOM, D2D1_LINE_JOIN_MITER,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice3, IDCompositionDevice, IDCompositionSurface, IDCompositionTarget,
    IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows_numerics::Vector2;

use crate::error::OverlayError;
#[cfg(feature = "dev")]
use crate::interp::PlaybackMode;
#[cfg(feature = "dev")]
use crate::netdebug::NetDebugOverlay;
use crate::offscreen::{INDICATOR_GAP_PX, INDICATOR_RADIUS_PX};
use crate::render::text::{format_idle_ms, rasterize_text};
#[cfg(feature = "dev")]
use crate::render::SceneSandboxFrame;
use crate::render::{
    DirtyRect, OverlayRenderer, Scene, SceneDroplet, SceneFlash, SceneIndicator, SceneRipple,
    SceneSegment, SceneSpark, EXIT_BUTTON_MARGIN, EXIT_BUTTON_SIZE,
};

/// Transparent color used to clear the surface before drawing.
const TRANSPARENT: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 0.0,
};

/// Shared GPU context: D3D11 device, DXGI device, D2D factory/device and the
/// DirectComposition device. Created once per process; rendering happens on
/// the UI thread.
pub struct GpuContext {
    /// Kept alive so the D3D11 device (and its DXGI/D2D/DComp interfaces)
    /// outlive every composition surface; not used directly after creation.
    #[allow(dead_code)]
    device: ID3D11Device,
    dcomp: IDCompositionDevice,
    /// Dev-only sandbox dash pattern (8 px dash / 6 px gap) for the virtual
    /// 4:3 frame and the debug projection guide line; factory-lifetime COM object.
    #[cfg(feature = "dev")]
    pub sandbox_dash: ID2D1StrokeStyle,
    /// Round-cap solid stroke for liquid-membrane ripples, droplet capsules,
    /// and off-screen indicator line art; factory-lifetime COM object.
    pub round_cap: ID2D1StrokeStyle,
}

impl GpuContext {
    pub fn create() -> Result<Self, OverlayError> {
        let mut device: Option<ID3D11Device> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device
                .ok_or_else(|| OverlayError::Msg("D3D11CreateDevice returned no device".into()))?;
            let dxgi: IDXGIDevice = device.cast()?;
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let factory1: ID2D1Factory1 = factory.cast()?;
            // The DComp device must be created from a D2D device for
            // device-context drawing on composition surfaces.
            let d2d_device = factory1.CreateDevice(&dxgi)?;
            let d2d_unk: windows::core::IUnknown = d2d_device.cast()?;
            let dcomp = DCompositionCreateDevice3(&d2d_unk)?;
            // Dev-only sandbox dash style: created once from the factory
            // (independent of any device context) and shared by renderers.
            #[cfg(feature = "dev")]
            let sandbox_dash: ID2D1StrokeStyle = {
                let props = D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_FLAT,
                    endCap: D2D1_CAP_STYLE_FLAT,
                    dashCap: D2D1_CAP_STYLE_FLAT,
                    lineJoin: D2D1_LINE_JOIN_MITER,
                    miterLimit: 2.0,
                    dashStyle: D2D1_DASH_STYLE_CUSTOM,
                    dashOffset: 0.0,
                    transformType: D2D1_STROKE_TRANSFORM_TYPE_FIXED,
                };
                factory1
                    .CreateStrokeStyle(&props, Some(&[8.0, 6.0]))?
                    .cast()?
            };
            // Round-cap solid stroke: smooth organic ends for membrane ripples,
            // droplet capsules, and off-screen indicator line art.
            let round_cap: ID2D1StrokeStyle = {
                let props = D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 2.0,
                    dashStyle: D2D1_DASH_STYLE_SOLID,
                    dashOffset: 0.0,
                    transformType: D2D1_STROKE_TRANSFORM_TYPE_FIXED,
                };
                factory1.CreateStrokeStyle(&props, None)?.cast()?
            };
            Ok(Self {
                device,
                dcomp,
                #[cfg(feature = "dev")]
                sandbox_dash,
                round_cap,
            })
        }
    }
}

/// Per-monitor renderer: a DirectComposition surface rooted at the overlay
/// window, drawn with Direct2D and committed to DWM.
pub struct DCompRenderer {
    gpu: Rc<GpuContext>,
    /// Monitor top-left in virtual-screen physical pixels (scene culling).
    origin: (i32, i32),
    width: u32,
    height: u32,
    surface: IDCompositionSurface,
    visual: IDCompositionVisual,
    /// Owns the composition root; dropping it unroots the visual.
    #[allow(dead_code)]
    target: IDCompositionTarget,
    brush: Option<ID2D1SolidColorBrush>,
    /// Cache of rasterized strings (QA finding 3): nick badges are static
    /// per peer, so re-rasterizing them every frame wastes CPU; keyed by
    /// text + quantized color, bounded (cleared wholesale on overflow).
    text_cache: HashMap<(String, u32, u32, u32), Rc<crate::render::text::TextPixels>>,
}

impl DCompRenderer {
    pub fn create(
        gpu: Rc<GpuContext>,
        hwnd: HWND,
        width: u32,
        height: u32,
        origin: (i32, i32),
    ) -> Result<Self, OverlayError> {
        let surface = create_surface(&gpu, width, height)?;
        let visual = unsafe { gpu.dcomp.CreateVisual()? };
        let surface_unk: windows::core::IUnknown = surface.cast()?;
        unsafe {
            visual.SetContent(&surface_unk)?;
        }
        let target = unsafe { gpu.dcomp.CreateTargetForHwnd(hwnd, true)? };
        unsafe {
            target.SetRoot(&visual)?;
        }
        Ok(Self {
            gpu,
            origin,
            width,
            height,
            surface,
            visual,
            target,
            brush: None,
            text_cache: HashMap::new(),
        })
    }

    /// Device-context brush for drawing (created lazily, shared by reference).
    fn ensure_brush(
        &mut self,
        rt: &ID2D1DeviceContext,
    ) -> Result<ID2D1SolidColorBrush, OverlayError> {
        if self.brush.is_none() {
            unsafe {
                self.brush = Some(rt.CreateSolidColorBrush(&TRANSPARENT, None)?);
            }
        }
        Ok(self.brush.clone().expect("brush just created"))
    }

    /// Rasterized text, cached per (text, quantized color): the tooltip
    /// changes at most once per second and nicks never change mid-episode,
    /// so per-frame GDI rasterization is pure waste (QA finding 3).
    /// Bounded: cleared wholesale when full.
    fn text_pixels(
        &mut self,
        text: &str,
        color: (f32, f32, f32),
    ) -> Option<Rc<crate::render::text::TextPixels>> {
        let key = (
            text.to_string(),
            (color.0.clamp(0.0, 1.0) * 255.0).round() as u32,
            (color.1.clamp(0.0, 1.0) * 255.0).round() as u32,
            (color.2.clamp(0.0, 1.0) * 255.0).round() as u32,
        );
        if let Some(cached) = self.text_cache.get(&key) {
            return Some(cached.clone());
        }
        let tb = Rc::new(rasterize_text(text, color, TEXT_FONT_PX)?);
        if self.text_cache.len() >= TEXT_CACHE_MAX {
            self.text_cache.clear();
        }
        self.text_cache.insert(key, Rc::clone(&tb));
        Some(tb)
    }
}

/// Classic pointer-arrow outline points (unit scale, tip at the origin).
const ARROW_POINTS: [(f32, f32); 7] = [
    (0.0, 0.0),
    (0.0, 16.0),
    (4.4, 12.6),
    (7.2, 18.6),
    (9.9, 17.3),
    (7.1, 11.5),
    (12.2, 11.3),
];

/// Consecutive segment pairs, including the closing edge.
const ARROW_SEGMENTS: [(usize, usize); 7] =
    [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (5, 6), (6, 0)];

/// Arrow scale and scene-cull margin (px).
const ARROW_SCALE: f32 = 1.15;
pub const CULL_MARGIN: f32 = 32.0;

/// Click feedback: an expanding, fading ring around the cursor tip. Stroked
/// as a 24-segment circle (consistent with the arrow: windows-rs 0.101
/// exposes no polygon-fill sink).
fn draw_click_ring(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    color: (f32, f32, f32),
    phase: f32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let radius = 6.0 + 20.0 * phase;
    let alpha = 0.55 * (1.0 - phase);
    unsafe {
        brush.SetColor(&D2D1_COLOR_F {
            r: color.0,
            g: color.1,
            b: color.2,
            a: alpha,
        });
        const SEGMENTS: usize = 24;
        let step = std::f32::consts::TAU / SEGMENTS as f32;
        for index in 0..SEGMENTS {
            let a0 = step * index as f32;
            let a1 = step * (index + 1) as f32;
            rt.DrawLine(
                Vector2::new(x + radius * a0.cos(), y + radius * a0.sin()),
                Vector2::new(x + radius * a1.cos(), y + radius * a1.sin()),
                &brush_ref,
                2.0,
                None,
            );
        }
    }
    Ok(())
}

/// Draw one peer cursor as a glowing arrow outline at local (x, y).
///
/// windows-rs 0.101 exposes no polygon-fill sink (BeginFigure/EndFigure are
/// absent) and no pre-transform on the render target, so the arrow is stroked
/// with DrawLine: a soft wide glow pass plus a crisp opaque core pass. D2D
/// draw calls are void; failures surface at EndDraw. The arrow is never
/// dimmed: the stale state is conveyed solely by the breathing bad-link
/// glyph (user decision 2026-12-22; issue 006).
fn draw_arrow(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    color: (f32, f32, f32),
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let point = |index: usize| {
        let (px, py) = ARROW_POINTS[index];
        Vector2::new(x + px * ARROW_SCALE, y + py * ARROW_SCALE)
    };
    // Glow pass: wide and translucent; core pass: crisp and opaque.
    unsafe {
        brush.SetColor(&D2D1_COLOR_F {
            r: color.0,
            g: color.1,
            b: color.2,
            a: 0.30,
        });
        for &(from, to) in &ARROW_SEGMENTS {
            rt.DrawLine(point(from), point(to), &brush_ref, 4.5, None);
        }
        brush.SetColor(&D2D1_COLOR_F {
            r: color.0,
            g: color.1,
            b: color.2,
            a: 1.0,
        });
        for &(from, to) in &ARROW_SEGMENTS {
            rt.DrawLine(point(from), point(to), &brush_ref, 1.8, None);
        }
    }
    Ok(())
}

/// Bad-link glyph offset from the cursor tip and half-size (px): the X sits
/// upper-right of the arrow body, the one region the arrow never covers.
const BAD_LINK_OFFSET: (f32, f32) = (14.0, 0.0);
const BAD_LINK_HALF: f32 = 4.5;

/// Compact stroke-only gamepad badge beside a peer cursor in a game (issue 012).
const GAMEPAD_OFFSET: (f32, f32) = (18.0, -3.0);

fn draw_gamepad_badge(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    color: (f32, f32, f32),
    offset_x_extra: f32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let cx = x + GAMEPAD_OFFSET.0 + offset_x_extra;
    let cy = y + GAMEPAD_OFFSET.1;
    // Compact gamepad silhouette (width ~14 px, height ~9 px): top edge,
    // rounded handles left/right, recessed bottom bridge.
    let pts = [
        (cx - 5.0, cy - 3.5),
        (cx + 5.0, cy - 3.5),
        (cx + 7.0, cy - 1.5),
        (cx + 7.0, cy + 3.5),
        (cx + 4.5, cy + 4.5),
        (cx + 2.5, cy + 2.0),
        (cx - 2.5, cy + 2.0),
        (cx - 4.5, cy + 4.5),
        (cx - 7.0, cy + 3.5),
        (cx - 7.0, cy - 1.5),
    ];
    unsafe {
        // Dark contrast halo for legibility on bright wallpapers.
        brush.SetColor(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.65,
        });
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            rt.DrawLine(
                Vector2::new(a.0, a.1),
                Vector2::new(b.0, b.1),
                &brush_ref,
                2.8,
                None,
            );
        }
        // Colored gamepad outline + D-pad + action dots.
        brush.SetColor(&D2D1_COLOR_F {
            r: color.0,
            g: color.1,
            b: color.2,
            a: 0.95,
        });
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            rt.DrawLine(
                Vector2::new(a.0, a.1),
                Vector2::new(b.0, b.1),
                &brush_ref,
                1.4,
                None,
            );
        }
        // D-pad cross on the left side.
        rt.DrawLine(
            Vector2::new(cx - 5.2, cy - 0.5),
            Vector2::new(cx - 2.2, cy - 0.5),
            &brush_ref,
            1.2,
            None,
        );
        rt.DrawLine(
            Vector2::new(cx - 3.7, cy - 2.0),
            Vector2::new(cx - 3.7, cy + 1.0),
            &brush_ref,
            1.2,
            None,
        );
        // Two tiny action buttons on the right side.
        rt.DrawLine(
            Vector2::new(cx + 2.4, cy - 1.4),
            Vector2::new(cx + 3.6, cy - 1.4),
            &brush_ref,
            1.5,
            None,
        );
        rt.DrawLine(
            Vector2::new(cx + 4.0, cy + 0.2),
            Vector2::new(cx + 5.2, cy + 0.2),
            &brush_ref,
            1.5,
            None,
        );
    }
    Ok(())
}

/// Subtle circular dock halo drawn behind a parked in-game cursor (issue 012).
fn draw_park_halo(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    color: (f32, f32, f32),
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let cx = x + 6.0;
    let cy = y + 8.0;
    let radius = 20.0;
    let segs = 16usize;
    unsafe {
        brush.SetColor(&D2D1_COLOR_F {
            r: color.0,
            g: color.1,
            b: color.2,
            a: 0.22,
        });
        for i in 0..segs {
            let a0 = (i as f32 / segs as f32) * std::f32::consts::TAU;
            let a1 = ((i + 1) as f32 / segs as f32) * std::f32::consts::TAU;
            rt.DrawLine(
                Vector2::new(cx + radius * a0.cos(), cy + radius * a0.sin()),
                Vector2::new(cx + radius * a1.cos(), cy + radius * a1.sin()),
                &brush_ref,
                1.5,
                None,
            );
        }
    }
    Ok(())
}

/// Draw the bad-link X (two stroked segments) beside a stale peer cursor —
/// the game-style "connection lost" mark (issue 006). `alpha` is the
/// breathing oscillation from the caller (0.6..0.9, ~3 s cycle). Stroke-only,
/// matching the arrow/click-ring drawing approach; no text infrastructure
/// needed.
fn draw_bad_link(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    color: (f32, f32, f32),
    alpha: f32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let cx = x + BAD_LINK_OFFSET.0;
    let cy = y + BAD_LINK_OFFSET.1;
    unsafe {
        brush.SetColor(&D2D1_COLOR_F {
            r: color.0,
            g: color.1,
            b: color.2,
            a: alpha,
        });
        rt.DrawLine(
            Vector2::new(cx - BAD_LINK_HALF, cy - BAD_LINK_HALF),
            Vector2::new(cx + BAD_LINK_HALF, cy + BAD_LINK_HALF),
            &brush_ref,
            2.0,
            None,
        );
        rt.DrawLine(
            Vector2::new(cx - BAD_LINK_HALF, cy + BAD_LINK_HALF),
            Vector2::new(cx + BAD_LINK_HALF, cy - BAD_LINK_HALF),
            &brush_ref,
            2.0,
            None,
        );
    }
    Ok(())
}

/// One "z" glyph as three stroked segments (top bar, diagonal, bottom bar) —
/// the stroke-only approach used for the arrow / click-ring / bad-link
/// (windows-rs 0.101 exposes no polygon-fill sink). `size` is the glyph width
/// in px; (x, y) is the top-left corner.
fn draw_z_glyph(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    size: f32,
    alpha: f32,
    color: (f32, f32, f32),
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    unsafe {
        brush.SetColor(&D2D1_COLOR_F {
            r: color.0,
            g: color.1,
            b: color.2,
            a: alpha,
        });
        rt.DrawLine(
            Vector2::new(x, y),
            Vector2::new(x + size, y),
            &brush_ref,
            1.8,
            None,
        );
        rt.DrawLine(
            Vector2::new(x + size, y),
            Vector2::new(x, y + size),
            &brush_ref,
            1.8,
            None,
        );
        rt.DrawLine(
            Vector2::new(x, y + size),
            Vector2::new(x + size, y + size),
            &brush_ref,
            1.8,
            None,
        );
    }
    Ok(())
}

/// zZz emanating from a sleeping peer's cursor (stage-4 AFK). `phase` is a
/// 0..1 loop (the app derives it from the sleep onset). Three staggered-life
/// "z" glyphs drift up-right, grow slightly, and fade in/out, so the sleep
/// reads as "emanating" rather than a static label (the static label is the
/// future reduced-motion option). Stroke-only, matching the other glyphs.
fn draw_zzz(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
    color: (f32, f32, f32),
    phase: f32,
) -> Result<(), OverlayError> {
    // Origin: upper-right of the cursor tip (the region the arrow never
    // covers, same principle as the bad-link X offset).
    let origin_x = x + 13.0;
    let origin_y = y - 4.0;
    for index in 0..3u32 {
        let life = (phase + index as f32 / 3.0) % 1.0;
        let px = origin_x + 20.0 * life;
        let py = origin_y - 24.0 * life;
        let size = 6.0 + 5.0 * life;
        // Fade in over the first 20% of the life, then fade out.
        let alpha = if life < 0.2 {
            life / 0.2
        } else {
            1.0 - (life - 0.2) / 0.8
        };
        let alpha = 0.9 * alpha.clamp(0.0, 1.0);
        draw_z_glyph(rt, brush, px, py, size, alpha, color)?;
    }
    Ok(())
}

/// Nick badge / idle tooltip font height (physical px, scene space).
const TEXT_FONT_PX: i32 = 13;
/// Max cached rasterized strings before the cache is cleared wholesale.
const TEXT_CACHE_MAX: usize = 64;
/// Nick badge offset from the cursor tip (right of the arrow body).
const NICK_OFFSET: (f32, f32) = (16.0, 2.0);
/// Idle tooltip offset from the cursor tip (below the badge).
const IDLE_OFFSET: (f32, f32) = (16.0, 20.0);

/// Knock wave render (user spec round 5/6 — thin glassy sheen, pure color):
/// a thin bright core pass plus a light semi-transparent halo, ALWAYS in the
/// profile color (no white). The summed light carries the strength: a weak
/// touch renders a dim delicate sheen, a strong hit / fast series ramps the
/// core alpha toward 1.0 (dense). The halo width (7 px) exceeds the
/// sub-segment spacing (4 px), so adjacent lit sub-segments overlap into a
/// continuous, absolutely smooth gradient along the edge.
const FLASH_CORE_WIDTH: f32 = 1.8;
const FLASH_CORE_ALPHA: f32 = 1.0;
const FLASH_HALO_WIDTH: f32 = 7.0;
const FLASH_HALO_ALPHA: f32 = 0.22;
/// Room ball color (stage 5.1): soft blue-white, distinct from peer colors.
const BALL_COLOR: (f32, f32, f32) = (0.82, 0.86, 1.0);
/// Ball draw radius — the physics constant ([`crate::toy::BALL_RADIUS_PX`])
/// is the single source of truth, so draw and physics can never drift apart
/// (QA MINOR DRY fix round).
const BALL_RADIUS_DRAW: f32 = crate::toy::BALL_RADIUS_PX;

/// True when a segment lies entirely outside the surface (bbox vs monitor
/// rect + cull margin).
fn segment_outside(ax: f32, ay: f32, bx: f32, by: f32, width: u32, height: u32) -> bool {
    let w = width as f32;
    let h = height as f32;
    let min_x = ax.min(bx);
    let max_x = ax.max(bx);
    let min_y = ay.min(by);
    let max_y = ay.max(by);
    max_x < -CULL_MARGIN
        || min_x > w + CULL_MARGIN
        || max_y < -CULL_MARGIN
        || min_y > h + CULL_MARGIN
}

/// Draw one knock wave (user spec round 5 — thin glassy sheen): per-segment
/// glow intensity in the sender's color, as TWO passes — a light
/// semi-transparent halo (~7 px) plus a thin bright core (~1.8 px). The halo
/// overlaps adjacent sub-segments (spacing 4 px) into a continuous smooth
/// gradient. `lights[i]` is the app-computed envelope for membrane segment
/// `i` (0 = dark). Scene-space coordinates are offset by the monitor origin.
fn draw_flash(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    segments: &[SceneSegment],
    flash: &SceneFlash,
    origin: (i32, i32),
    width: u32,
    height: u32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    for ((seg, color), light) in segments
        .iter()
        .zip(flash.colors.iter())
        .zip(flash.lights.iter())
    {
        let light = light.clamp(0.0, 1.0);
        if light <= 0.003 {
            continue;
        }
        let ax = seg.ax - origin.0 as f32;
        let ay = seg.ay - origin.1 as f32;
        let bx = seg.bx - origin.0 as f32;
        let by = seg.by - origin.1 as f32;
        if segment_outside(ax, ay, bx, by, width, height) {
            continue;
        }
        unsafe {
            // Halo pass: light semi-transparent sheen.
            brush.SetColor(&D2D1_COLOR_F {
                r: color.0,
                g: color.1,
                b: color.2,
                a: (FLASH_HALO_ALPHA * light).min(1.0),
            });
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                FLASH_HALO_WIDTH,
                None,
            );
            // Core pass: thin bright line.
            brush.SetColor(&D2D1_COLOR_F {
                r: color.0,
                g: color.1,
                b: color.2,
                a: (FLASH_CORE_ALPHA * light).min(1.0),
            });
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                FLASH_CORE_WIDTH,
                None,
            );
        }
    }
    Ok(())
}

/// Draw the impact sparks (stage 5.1): short glowing streaks along the
/// velocity, white -> profile color by age, alpha -> 0 (user spec
/// 2026-12-22). Scene-space coordinates are offset by the monitor origin.
fn draw_sparks(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    sparks: &[SceneSpark],
    origin: (i32, i32),
    width: u32,
    height: u32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    const STREAK_LEN: f32 = 3.0; // streak length multiplier over `size`
    for spark in sparks {
        if spark.alpha <= 0.003 {
            continue;
        }
        let x = spark.x - origin.0 as f32;
        let y = spark.y - origin.1 as f32;
        if x < -CULL_MARGIN
            || y < -CULL_MARGIN
            || x > width as f32 + CULL_MARGIN
            || y > height as f32 + CULL_MARGIN
        {
            continue;
        }
        // Velocity unit vector; the streak trails behind the motion.
        let speed = (spark.vx * spark.vx + spark.vy * spark.vy).sqrt();
        let (ux, uy) = if speed > 1e-3 {
            (spark.vx / speed, spark.vy / speed)
        } else {
            (1.0, 0.0)
        };
        let len = spark.size * STREAK_LEN;
        // White -> profile color by age (user spec).
        let t = spark.age.clamp(0.0, 1.0);
        unsafe {
            brush.SetColor(&D2D1_COLOR_F {
                r: 1.0 + (spark.color.0 - 1.0) * t,
                g: 1.0 + (spark.color.1 - 1.0) * t,
                b: 1.0 + (spark.color.2 - 1.0) * t,
                a: spark.alpha.clamp(0.0, 1.0),
            });
            rt.DrawLine(
                Vector2::new(x, y),
                Vector2::new(x - ux * len, y - uy * len),
                &brush_ref,
                spark.size,
                None,
            );
        }
    }
    Ok(())
}

/// On-screen exit-capture button (stage 5.1 demo fix): stroked circle + X,
/// top-right of the surface. Stroke-only, matching the other glyphs. The
/// wproc hit-tests the same geometry (shared constants).
fn draw_exit_button(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    width: u32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let radius = EXIT_BUTTON_SIZE / 2.0;
    let cx = width as f32 - EXIT_BUTTON_MARGIN - radius;
    let cy = EXIT_BUTTON_MARGIN + radius;
    unsafe {
        brush.SetColor(&D2D1_COLOR_F {
            r: 0.92,
            g: 0.94,
            b: 1.0,
            a: 0.8,
        });
        const SEGMENTS: usize = 16;
        let step = std::f32::consts::TAU / SEGMENTS as f32;
        for index in 0..SEGMENTS {
            let a0 = step * index as f32;
            let a1 = step * (index + 1) as f32;
            rt.DrawLine(
                Vector2::new(cx + radius * a0.cos(), cy + radius * a0.sin()),
                Vector2::new(cx + radius * a1.cos(), cy + radius * a1.sin()),
                &brush_ref,
                2.2,
                None,
            );
        }
        let inner = radius * 0.45;
        rt.DrawLine(
            Vector2::new(cx - inner, cy - inner),
            Vector2::new(cx + inner, cy + inner),
            &brush_ref,
            2.2,
            None,
        );
        rt.DrawLine(
            Vector2::new(cx - inner, cy + inner),
            Vector2::new(cx + inner, cy - inner),
            &brush_ref,
            2.2,
            None,
        );
    }
    Ok(())
}

/// Draw the room ball (stage 5.1): glow + core stroke circle, the
/// stroke-only approach of the click ring. 16 segments: at the ball radius
/// ([`crate::toy::BALL_RADIUS_PX`]) the chord error is subpixel, and every
/// saved DrawLine call counts at 165 Hz.
fn draw_ball(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    unsafe {
        const SEGMENTS: usize = 16;
        let step = std::f32::consts::TAU / SEGMENTS as f32;
        brush.SetColor(&D2D1_COLOR_F {
            r: BALL_COLOR.0,
            g: BALL_COLOR.1,
            b: BALL_COLOR.2,
            a: 0.22,
        });
        for index in 0..SEGMENTS {
            let a0 = step * index as f32;
            let a1 = step * (index + 1) as f32;
            rt.DrawLine(
                Vector2::new(
                    x + BALL_RADIUS_DRAW * a0.cos(),
                    y + BALL_RADIUS_DRAW * a0.sin(),
                ),
                Vector2::new(
                    x + BALL_RADIUS_DRAW * a1.cos(),
                    y + BALL_RADIUS_DRAW * a1.sin(),
                ),
                &brush_ref,
                6.0,
                None,
            );
        }
        brush.SetColor(&D2D1_COLOR_F {
            r: BALL_COLOR.0,
            g: BALL_COLOR.1,
            b: BALL_COLOR.2,
            a: 0.85,
        });
        for index in 0..SEGMENTS {
            let a0 = step * index as f32;
            let a1 = step * (index + 1) as f32;
            rt.DrawLine(
                Vector2::new(
                    x + BALL_RADIUS_DRAW * a0.cos(),
                    y + BALL_RADIUS_DRAW * a0.sin(),
                ),
                Vector2::new(
                    x + BALL_RADIUS_DRAW * a1.cos(),
                    y + BALL_RADIUS_DRAW * a1.sin(),
                ),
                &brush_ref,
                2.5,
                None,
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Dev-only sandbox debug stand render (virtual 4:3 neighbor). Debug colors,
// no product palette yet (user spec: the final visual comes later).
// ---------------------------------------------------------------------------

/// Frame: white dashes (semi-transparent), hits: amber, bot + projection:
/// cyan (one "bot view" family).
#[cfg(feature = "dev")]
const SANDBOX_FRAME_COLOR: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 0.45,
};
#[cfg(feature = "dev")]
const SANDBOX_HIT_CORE: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 1.0,
    g: 0.72,
    b: 0.25,
    a: 0.9,
};
#[cfg(feature = "dev")]
const SANDBOX_HIT_HALO: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 1.0,
    g: 0.72,
    b: 0.25,
    a: 0.28,
};
#[cfg(feature = "dev")]
const SANDBOX_BOT_COLOR: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.35,
    g: 0.85,
    b: 1.0,
    a: 0.9,
};

/// The virtual 4:3 frame: four dashed edges + the live wall-hit highlights
/// (solid amber core + faint halo, alpha-faded by the app). D2D clips off-
/// surface coordinates, so no per-edge culling.
#[cfg(feature = "dev")]
fn draw_sandbox_frame(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    dash: &ID2D1StrokeStyle,
    frame: &SceneSandboxFrame,
    origin: (i32, i32),
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let ox = origin.0 as f32;
    let oy = origin.1 as f32;
    let lx = frame.left - ox;
    let ty = frame.top - oy;
    let rx = frame.right - ox;
    let by = frame.bottom - oy;
    unsafe {
        brush.SetColor(&SANDBOX_FRAME_COLOR);
        let edges = [
            (Vector2::new(lx, ty), Vector2::new(rx, ty)),
            (Vector2::new(rx, ty), Vector2::new(rx, by)),
            (Vector2::new(rx, by), Vector2::new(lx, by)),
            (Vector2::new(lx, by), Vector2::new(lx, ty)),
        ];
        for (a, b) in edges {
            rt.DrawLine(a, b, &brush_ref, 1.5, Some(dash));
        }
        for hit in &frame.hits {
            let a = Vector2::new(hit.ax - ox, hit.ay - oy);
            let b = Vector2::new(hit.bx - ox, hit.by - oy);
            let mut halo = SANDBOX_HIT_HALO;
            halo.a *= hit.alpha;
            brush.SetColor(&halo);
            rt.DrawLine(a, b, &brush_ref, 7.0, None);
            let mut core = SANDBOX_HIT_CORE;
            core.a *= hit.alpha;
            brush.SetColor(&core);
            rt.DrawLine(a, b, &brush_ref, 3.0, None);
        }
    }
    Ok(())
}

/// The bot marker: solid core dot + ring (stroke-only family, consistent
/// with the ball/click-ring; FillEllipse is available on the render target).
#[cfg(feature = "dev")]
fn draw_sandbox_bot(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    x: f32,
    y: f32,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    unsafe {
        brush.SetColor(&SANDBOX_BOT_COLOR);
        let dot = D2D1_ELLIPSE {
            point: Vector2::new(x, y),
            radiusX: 4.5,
            radiusY: 4.5,
        };
        rt.FillEllipse(&dot, &brush_ref);
        let mut ring = SANDBOX_BOT_COLOR;
        ring.a = 0.8;
        brush.SetColor(&ring);
        let ring_shape = D2D1_ELLIPSE {
            point: Vector2::new(x, y),
            radiusX: 10.0,
            radiusY: 10.0,
        };
        rt.DrawEllipse(&ring_shape, &brush_ref, 1.8, None);
    }
    Ok(())
}

/// Draw the dev-only netcode diagnostic & A/B overlay (`--net-debug`):
/// - crisp white real hardware cursor trajectory,
/// - phase-colored peer/mirror trajectory (green-cyan = interp, orange = predict, violet = freeze),
/// - red deviation whiskers connecting mirror trail to nearest point on the real path,
/// - vivid red snap/teleport flash lines,
/// - subtle sync dots and dashed error vector,
/// - compact dark-backed A/B telemetry HUD on the primary monitor.
#[cfg(feature = "dev")]
fn draw_net_debug(
    renderer: &mut DCompRenderer,
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    dash: &ID2D1StrokeStyle,
    round: &ID2D1StrokeStyle,
    debug: &NetDebugOverlay,
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let ox = renderer.origin.0 as f32;
    let oy = renderer.origin.1 as f32;
    let w = renderer.width;
    let h = renderer.height;

    unsafe {
        // 1. Real local hardware cursor trajectory (crisp white reference curve).
        for seg in &debug.local_segments {
            let ax = seg.ax - ox;
            let ay = seg.ay - oy;
            let bx = seg.bx - ox;
            let by = seg.by - oy;
            if segment_outside(ax, ay, bx, by, w, h) {
                continue;
            }
            brush.SetColor(&D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.85 * seg.alpha,
            });
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                2.0,
                Some(round),
            );
        }

        // 2. Peer/mirror trajectory colored by playback mode.
        for seg in &debug.trail_segments {
            let ax = seg.ax - ox;
            let ay = seg.ay - oy;
            let bx = seg.bx - ox;
            let by = seg.by - oy;
            if segment_outside(ax, ay, bx, by, w, h) {
                continue;
            }
            let (rgb, width, halo) = match seg.mode {
                PlaybackMode::Warmup | PlaybackMode::Interp => ((0.10, 0.95, 0.60), 2.4, false),
                PlaybackMode::Predict => ((1.0, 0.55, 0.05), 3.4, true),
                PlaybackMode::Freeze => ((0.76, 0.45, 1.0), 2.8, true),
            };
            if halo {
                brush.SetColor(&rgb_color(rgb, 0.28 * seg.alpha));
                rt.DrawLine(
                    Vector2::new(ax, ay),
                    Vector2::new(bx, by),
                    &brush_ref,
                    8.0,
                    Some(round),
                );
            }
            brush.SetColor(&rgb_color(rgb, 0.95 * seg.alpha));
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                width,
                Some(round),
            );
        }

        // 3. Red spatial deviation whiskers (bridge mirror trail to nearest real-path point).
        for w_seg in &debug.whiskers {
            let ax = w_seg.ax - ox;
            let ay = w_seg.ay - oy;
            let bx = w_seg.bx - ox;
            let by = w_seg.by - oy;
            if segment_outside(ax, ay, bx, by, w, h) {
                continue;
            }
            brush.SetColor(&D2D1_COLOR_F {
                r: 1.0,
                g: 0.16,
                b: 0.22,
                a: 0.72 * w_seg.alpha,
            });
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                1.6,
                Some(round),
            );
        }

        // 4. Error vectors (dashed line from local hardware cursor to peer cursor).
        brush.SetColor(&D2D1_COLOR_F {
            r: 1.0,
            g: 0.96,
            b: 0.65,
            a: 0.40,
        });
        for vec in &debug.error_vectors {
            let ax = vec.ax - ox;
            let ay = vec.ay - oy;
            let bx = vec.bx - ox;
            let by = vec.by - oy;
            if segment_outside(ax, ay, bx, by, w, h) {
                continue;
            }
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                1.1,
                Some(dash),
            );
        }

        // 5. Raw received sync points (compact pale-cyan markers showing wire cadence).
        for dot in &debug.sync_dots {
            let x = dot.x - ox;
            let y = dot.y - oy;
            if x < -CULL_MARGIN
                || y < -CULL_MARGIN
                || x > w as f32 + CULL_MARGIN
                || y > h as f32 + CULL_MARGIN
            {
                continue;
            }
            let inner = D2D1_ELLIPSE {
                point: Vector2::new(x, y),
                radiusX: 1.8,
                radiusY: 1.8,
            };
            brush.SetColor(&D2D1_COLOR_F {
                r: 0.75,
                g: 0.98,
                b: 1.0,
                a: 0.75 * dot.alpha,
            });
            rt.FillEllipse(&inner, &brush_ref);
        }

        // 6. Red snap / teleport flashes (thick glowing jump vector + destination ring).
        for snap in &debug.snaps {
            let ax = snap.ax - ox;
            let ay = snap.ay - oy;
            let bx = snap.bx - ox;
            let by = snap.by - oy;
            if segment_outside(ax, ay, bx, by, w, h) {
                continue;
            }
            brush.SetColor(&D2D1_COLOR_F {
                r: 1.0,
                g: 0.12,
                b: 0.18,
                a: 0.38 * snap.alpha,
            });
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                11.0,
                Some(round),
            );
            brush.SetColor(&D2D1_COLOR_F {
                r: 1.0,
                g: 0.16,
                b: 0.22,
                a: 1.0 * snap.alpha,
            });
            rt.DrawLine(
                Vector2::new(ax, ay),
                Vector2::new(bx, by),
                &brush_ref,
                3.4,
                Some(round),
            );
            let ring = D2D1_ELLIPSE {
                point: Vector2::new(bx, by),
                radiusX: 8.5,
                radiusY: 8.5,
            };
            rt.DrawEllipse(&ring, &brush_ref, 2.4, None);
        }
    }

    // 7. Compact HUD panel on the primary monitor (top-left).
    if debug.hud_origin == Some(renderer.origin) && !debug.hud_lines.is_empty() {
        let mut bitmaps = Vec::with_capacity(debug.hud_lines.len());
        let mut max_w = 0u32;
        let mut total_h = 0u32;
        let old_active = debug.mode == crate::netdebug::NetcodeMode::Old;
        for (idx, line) in debug.hud_lines.iter().enumerate() {
            let color = if idx == 0 {
                if old_active {
                    (1.0, 0.72, 0.25)
                } else {
                    (0.30, 0.96, 0.70)
                }
            } else if idx == 1 {
                (0.75, 0.85, 0.95)
            } else if line.starts_with("> NEW") {
                (0.30, 0.96, 0.70)
            } else if line.starts_with("> OLD") {
                (1.0, 0.72, 0.25)
            } else if line.ends_with("PREDICT") {
                (1.0, 0.68, 0.20)
            } else if line.ends_with("FREEZE") {
                (0.85, 0.58, 1.0)
            } else {
                (0.94, 0.96, 1.0)
            };
            if let Some(tb) = renderer.text_pixels(line, color) {
                max_w = max_w.max(tb.width);
                total_h = total_h.saturating_add(tb.height + 4);
                bitmaps.push(tb);
            }
        }
        if !bitmaps.is_empty() {
            let pad = 10.0f32;
            let left = 16.0f32;
            let top = 16.0f32;
            let rect = D2D_RECT_F {
                left,
                top,
                right: left + max_w as f32 + pad * 2.0,
                bottom: top + total_h as f32 + pad * 2.0 - 4.0,
            };
            let border = if old_active {
                D2D1_COLOR_F {
                    r: 1.0,
                    g: 0.62,
                    b: 0.15,
                    a: 0.65,
                }
            } else {
                D2D1_COLOR_F {
                    r: 0.25,
                    g: 0.90,
                    b: 0.68,
                    a: 0.55,
                }
            };
            unsafe {
                brush.SetColor(&D2D1_COLOR_F {
                    r: 0.04,
                    g: 0.05,
                    b: 0.08,
                    a: 0.84,
                });
                rt.FillRectangle(&rect, &brush_ref);
                brush.SetColor(&border);
                rt.DrawRectangle(&rect, &brush_ref, 1.4, None);
            }
            let mut y = top + pad;
            for tb in &bitmaps {
                draw_text_pixels(rt, tb, left + pad, y)?;
                y += (tb.height + 4) as f32;
            }
        }
    }
    Ok(())
}

/// Build a D2D color from a profile RGB tuple and alpha.
fn rgb_color(rgb: (f32, f32, f32), a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: rgb.0,
        g: rgb.1,
        b: rgb.2,
        a,
    }
}

/// Blend a profile RGB color toward white (`mix` in 0..1) for crisp inner
/// cores (indicator dart, arrow nose, droplet core) that stay readable across
/// every peer profile color.
fn lightened_color(rgb: (f32, f32, f32), mix: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: rgb.0 + (1.0 - rgb.0) * mix,
        g: rgb.1 + (1.0 - rgb.1) * mix,
        b: rgb.2 + (1.0 - rgb.2) * mix,
        a,
    }
}

/// Game-style off-screen indicator (production + dev sandbox): a glowing
/// circle (semi-transparent background + thin outline) with a small cursor
/// dart inside pointing at the off-screen cursor, plus a compact triangular
/// arrow nose outside the circle (~4 px gap) rotated along the cursor vector.
/// The nose sharpens with distance via `arrow_len`/`arrow_base`; `scale` is
/// the elastic appearance factor, and `depth_scale`/`brightness` recede the
/// badge as the peer moves farther away while the circle stays on its fixed
/// `inner_rect` inset line.
fn draw_indicator(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    dash: Option<&ID2D1StrokeStyle>,
    drop: &ID2D1StrokeStyle,
    proj: &SceneIndicator,
    origin: (i32, i32),
) -> Result<(), OverlayError> {
    const RADIUS: f32 = INDICATOR_RADIUS_PX;
    const GAP: f32 = INDICATOR_GAP_PX;
    let brush_ref: ID2D1Brush = brush.cast()?;
    let ox = origin.0 as f32;
    let oy = origin.1 as f32;
    let cx = proj.anchor_x - ox;
    let cy = proj.anchor_y - oy;
    let cur_x = proj.cursor_x - ox;
    let cur_y = proj.cursor_y - oy;
    let spawn = proj.scale.clamp(0.0, 1.2);
    let scale = spawn * proj.depth_scale;
    let alpha_scale = spawn.min(1.0) * proj.brightness;
    let mut dx = cur_x - cx;
    let mut dy = cur_y - cy;
    let dlen = (dx * dx + dy * dy).sqrt();
    if dlen < 1e-3 {
        dx = 0.0;
        dy = -1.0;
    } else {
        dx /= dlen;
        dy /= dlen;
    }
    let px = -dy;
    let py = dx;
    let radius = RADIUS * scale;
    unsafe {
        // Optional faint dashed guide line (dev sandbox legibility only).
        if proj.show_guide_line {
            if let Some(dash_style) = dash {
                let line = rgb_color(proj.color, 0.3 * alpha_scale);
                brush.SetColor(&line);
                rt.DrawLine(
                    Vector2::new(cx, cy),
                    Vector2::new(cur_x, cur_y),
                    &brush_ref,
                    1.0,
                    Some(dash_style),
                );
            }
        }
        if radius <= 0.05 {
            return Ok(());
        }
        // Circle: soft glow + semi-transparent background + thin outline.
        let glow = rgb_color(proj.color, 0.12 * alpha_scale);
        brush.SetColor(&glow);
        let glow_dot = D2D1_ELLIPSE {
            point: Vector2::new(cx, cy),
            radiusX: radius + 3.0,
            radiusY: radius + 3.0,
        };
        rt.FillEllipse(&glow_dot, &brush_ref);
        let body_dot = D2D1_ELLIPSE {
            point: Vector2::new(cx, cy),
            radiusX: radius,
            radiusY: radius,
        };
        let body = rgb_color(proj.color, 0.22 * alpha_scale);
        brush.SetColor(&body);
        rt.FillEllipse(&body_dot, &brush_ref);
        let outline = rgb_color(proj.color, 0.9 * alpha_scale);
        brush.SetColor(&outline);
        rt.DrawEllipse(&body_dot, &brush_ref, 1.8, None);
        // Cursor dart inside, rotated to point toward the off-screen cursor.
        let s = radius * 0.72;
        let ang = dy.atan2(dx) + std::f32::consts::PI / 2.0;
        let cos = ang.cos();
        let sin = ang.sin();
        let rot = |x: f32, y: f32| {
            Vector2::new(cx + (x * cos - y * sin) * s, cy + (x * sin + y * cos) * s)
        };
        let tip = rot(0.0, -0.62);
        let right = rot(0.42, 0.5);
        let notch = rot(0.0, 0.22);
        let left = rot(-0.42, 0.5);
        let icon = lightened_color(proj.color, 0.72, 0.95 * alpha_scale);
        brush.SetColor(&icon);
        rt.DrawLine(tip, right, &brush_ref, 1.6, Some(drop));
        rt.DrawLine(right, notch, &brush_ref, 1.6, Some(drop));
        rt.DrawLine(notch, left, &brush_ref, 1.6, Some(drop));
        rt.DrawLine(left, tip, &brush_ref, 1.6, Some(drop));
        // Compact triangular arrow nose outside the circle.
        let base_cx = cx + dx * (radius + GAP * scale);
        let base_cy = cy + dy * (radius + GAP * scale);
        let half_base = proj.arrow_base * scale * 0.5;
        let apex = Vector2::new(
            base_cx + dx * proj.arrow_len * scale,
            base_cy + dy * proj.arrow_len * scale,
        );
        let bl = Vector2::new(base_cx + px * half_base, base_cy + py * half_base);
        let br = Vector2::new(base_cx - px * half_base, base_cy - py * half_base);
        let nose = lightened_color(proj.color, 0.72, 0.9 * alpha_scale);
        brush.SetColor(&nose);
        rt.DrawLine(bl, br, &brush_ref, 2.0, Some(drop));
        rt.DrawLine(br, apex, &brush_ref, 2.0, Some(drop));
        rt.DrawLine(apex, bl, &brush_ref, 2.0, Some(drop));
    }
    Ok(())
}

/// Membrane rupture ripples: a soft wide halo + delicate main band in the
/// peer's profile color (peak band alpha 0.35). No sparks.
fn draw_ripples(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    drop: &ID2D1StrokeStyle,
    ripples: &[SceneRipple],
    origin: (i32, i32),
) -> Result<(), OverlayError> {
    const PEAK_ALPHA: f32 = 0.35;
    let brush_ref: ID2D1Brush = brush.cast()?;
    let ox = origin.0 as f32;
    let oy = origin.1 as f32;
    unsafe {
        for r in ripples {
            let a = Vector2::new(r.ax - ox, r.ay - oy);
            let b = Vector2::new(r.bx - ox, r.by - oy);
            let outer = rgb_color(r.color, PEAK_ALPHA * r.alpha * 0.35);
            brush.SetColor(&outer);
            rt.DrawLine(a, b, &brush_ref, 20.0, Some(drop));
            let band = rgb_color(r.color, PEAK_ALPHA * r.alpha);
            brush.SetColor(&band);
            rt.DrawLine(a, b, &brush_ref, 8.0, Some(drop));
        }
    }
    Ok(())
}

/// Glowing droplets (seam ejection / indicator retraction): halo + core
/// capsule stretched along the flight/retraction axis.
fn draw_droplets(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    drop: &ID2D1StrokeStyle,
    droplets: &[SceneDroplet],
    origin: (i32, i32),
) -> Result<(), OverlayError> {
    let brush_ref: ID2D1Brush = brush.cast()?;
    let ox = origin.0 as f32;
    let oy = origin.1 as f32;
    unsafe {
        for d in droplets {
            let size = d.size.clamp(0.0, 1.0);
            if size <= 0.0 {
                continue;
            }
            let cx = d.x - ox;
            let cy = d.y - oy;
            let half = 14.0 * size;
            let a = Vector2::new(cx - d.dir_x * half, cy - d.dir_y * half);
            let b = Vector2::new(cx + d.dir_x * half, cy + d.dir_y * half);
            let halo = rgb_color(d.color, 0.40 * d.alpha);
            brush.SetColor(&halo);
            rt.DrawLine(a, b, &brush_ref, 16.0 * size, Some(drop));
            let core = lightened_color(d.color, 0.72, 0.95 * d.alpha);
            brush.SetColor(&core);
            rt.DrawLine(a, b, &brush_ref, 9.0 * size, Some(drop));
        }
    }
    Ok(())
}

/// Draw rasterized text (premultiplied BGRA from [`rasterize_text`]) at local
/// (x, y): upload the bits as a D2D bitmap and draw it 1:1. The GDI-mask
/// output is already premultiplied and tinted, so no brush tinting is needed.
fn draw_text_pixels(
    rt: &ID2D1DeviceContext,
    tb: &crate::render::text::TextPixels,
    x: f32,
    y: f32,
) -> Result<(), OverlayError> {
    let size = D2D_SIZE_U {
        width: tb.width,
        height: tb.height,
    };
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 1.0,
        dpiY: 1.0,
        ..Default::default()
    };
    // Floor to whole pixels: the 1:1 bitmap then samples exactly on texel
    // centers (no LINEAR blur at fractional scene coordinates).
    let dest = D2D_RECT_F {
        left: x.floor(),
        top: y.floor(),
        right: x.floor() + tb.width as f32,
        bottom: y.floor() + tb.height as f32,
    };
    // ID2D1Bitmap1 derefs to its parent ID2D1Bitmap, which is what DrawBitmap
    // takes. The device-context DrawBitmap is void: failures surface at
    // EndDraw, matching the rest of this renderer.
    unsafe {
        let bitmap = rt.CreateBitmap(
            size,
            Some(tb.pixels.as_ptr() as *const core::ffi::c_void),
            tb.width * 4,
            &props,
        )?;
        let parent: &ID2D1Bitmap = &bitmap;
        rt.DrawBitmap(
            parent,
            Some(&dest),
            1.0,
            D2D1_INTERPOLATION_MODE_LINEAR,
            None,
            None,
        );
    }
    Ok(())
}

impl OverlayRenderer for DCompRenderer {
    fn resize(&mut self, width: u32, height: u32) -> Result<(), OverlayError> {
        if width == 0 || height == 0 {
            return Err(OverlayError::Msg("overlay size must be positive".into()));
        }
        let surface = create_surface(&self.gpu, width, height)?;
        let surface_unk: windows::core::IUnknown = surface.cast()?;
        unsafe {
            self.visual.SetContent(&surface_unk)?;
        }
        self.surface = surface;
        self.width = width;
        self.height = height;
        self.brush = None;
        Ok(())
    }

    fn render(&mut self, scene: &Scene, _dirty: Option<DirtyRect>) -> Result<(), OverlayError> {
        let mut offset = POINT::default();
        let rt: ID2D1DeviceContext = unsafe {
            self.surface
                .BeginDraw::<ID2D1DeviceContext>(None, &mut offset)
                .map_err(|err| OverlayError::Msg(format!("surface BeginDraw: {err}")))?
        };
        let brush = self.ensure_brush(&rt)?;
        unsafe {
            rt.Clear(Some(&TRANSPARENT));
            // Knock waves + sparks + ball (stage 5.1): the membrane itself
            // is invisible by default (user decision 2026-12-22 — it
            // manifests only as the partial wave when the cursor hits it),
            // so no base line is drawn; the wave lights segments on demand.
            for flash in &scene.flashes {
                draw_flash(
                    &rt,
                    &brush,
                    &scene.membrane,
                    flash,
                    self.origin,
                    self.width,
                    self.height,
                )?;
            }
            draw_sparks(
                &rt,
                &brush,
                &scene.sparks,
                self.origin,
                self.width,
                self.height,
            )?;
            if let Some(ball) = scene.ball {
                let local_x = ball.x - self.origin.0 as f32;
                let local_y = ball.y - self.origin.1 as f32;
                if local_x >= -CULL_MARGIN
                    && local_y >= -CULL_MARGIN
                    && local_x <= self.width as f32 + CULL_MARGIN
                    && local_y <= self.height as f32 + CULL_MARGIN
                {
                    draw_ball(&rt, &brush, local_x, local_y)?;
                }
            }
            // Dev-only sandbox debug stand (virtual 4:3 neighbor): the dashed
            // 4:3 frame and wall-bumping bot marker.
            #[cfg(feature = "dev")]
            if let Some(frame) = &scene.sandbox_frame {
                draw_sandbox_frame(&rt, &brush, &self.gpu.sandbox_dash, frame, self.origin)?;
            }
            // Production + dev: membrane rupture ripples, glowing droplets,
            // and off-screen peer indicators.
            if !scene.ripples.is_empty() {
                draw_ripples(
                    &rt,
                    &brush,
                    &self.gpu.round_cap,
                    &scene.ripples,
                    self.origin,
                )?;
            }
            #[cfg(feature = "dev")]
            if let Some(bot) = scene.sandbox_bot {
                let local_x = bot.x - self.origin.0 as f32;
                let local_y = bot.y - self.origin.1 as f32;
                if local_x >= -CULL_MARGIN
                    && local_y >= -CULL_MARGIN
                    && local_x <= self.width as f32 + CULL_MARGIN
                    && local_y <= self.height as f32 + CULL_MARGIN
                {
                    draw_sandbox_bot(&rt, &brush, local_x, local_y)?;
                }
            }
            if !scene.droplets.is_empty() {
                draw_droplets(
                    &rt,
                    &brush,
                    &self.gpu.round_cap,
                    &scene.droplets,
                    self.origin,
                )?;
            }
            #[cfg(feature = "dev")]
            let guide_dash = Some(&self.gpu.sandbox_dash);
            #[cfg(not(feature = "dev"))]
            let guide_dash: Option<&ID2D1StrokeStyle> = None;
            for indicator in &scene.indicators {
                draw_indicator(
                    &rt,
                    &brush,
                    guide_dash,
                    &self.gpu.round_cap,
                    indicator,
                    self.origin,
                )?;
            }
            // Exit-capture button (active mode only): top-right, always
            // visible — the escape hatch when the tray is unreachable.
            if scene.capture_active {
                draw_exit_button(&rt, &brush, self.width)?;
            }
            // Dev-only netcode diagnostic overlay (`--net-debug`): trails,
            // raw sync dots, snap flashes, error vector, and telemetry HUD.
            #[cfg(feature = "dev")]
            if let Some(debug) = &scene.net_debug {
                let dash = self.gpu.sandbox_dash.clone();
                let round = self.gpu.round_cap.clone();
                draw_net_debug(self, &rt, &brush, &dash, &round, debug)?;
            }
            for cursor in &scene.cursors {
                let local_x = cursor.x - self.origin.0 as f32;
                let local_y = cursor.y - self.origin.1 as f32;
                if local_x < -CULL_MARGIN
                    || local_y < -CULL_MARGIN
                    || local_x > self.width as f32 + CULL_MARGIN
                    || local_y > self.height as f32 + CULL_MARGIN
                {
                    continue;
                }
                if cursor.parked {
                    draw_park_halo(&rt, &brush, local_x, local_y, cursor.color)?;
                }
                draw_arrow(&rt, &brush, local_x, local_y, cursor.color)?;
                if let Some(alpha) = cursor.bad_link_alpha {
                    draw_bad_link(&rt, &brush, local_x, local_y, cursor.color, alpha)?;
                }
                if cursor.in_game {
                    let extra = if cursor.bad_link_alpha.is_some() {
                        12.0
                    } else {
                        0.0
                    };
                    draw_gamepad_badge(&rt, &brush, local_x, local_y, cursor.color, extra)?;
                }
                if let Some(phase) = cursor.click {
                    draw_click_ring(&rt, &brush, local_x, local_y, cursor.color, phase)?;
                }
                if let Some(phase) = cursor.zzz {
                    draw_zzz(&rt, &brush, local_x, local_y, cursor.color, phase)?;
                }
                // Nick badge (stage-4 nick badges; cached rasterization).
                if let Some(nick) = &cursor.nick {
                    if let Some(tb) = self.text_pixels(nick, cursor.color) {
                        draw_text_pixels(
                            &rt,
                            &tb,
                            local_x + NICK_OFFSET.0,
                            local_y + NICK_OFFSET.1,
                        )?;
                    }
                }
                // Idle tooltip: the local cursor hovers this sleeping peer
                // (stage-4 AFK hover); show the peer's idle time.
                if let Some(idle_ms) = cursor.idle_ms {
                    let label = format_idle_ms(idle_ms);
                    if let Some(tb) = self.text_pixels(&label, cursor.color) {
                        draw_text_pixels(
                            &rt,
                            &tb,
                            local_x + IDLE_OFFSET.0,
                            local_y + IDLE_OFFSET.1,
                        )?;
                    }
                }
            }
            // Opt-in top-left per-peer network stats HUD (todo 004).
            if let Some(hud) = &scene.net_stats_hud {
                if hud.origin == self.origin && !hud.lines.is_empty() {
                    let mut rasters = Vec::with_capacity(hud.lines.len());
                    let mut max_w = 0.0f32;
                    let mut total_h = 0.0f32;
                    for (text, color) in &hud.lines {
                        if let Some(tb) = self.text_pixels(text, *color) {
                            max_w = max_w.max(tb.width as f32);
                            total_h += tb.height as f32 + 4.0;
                            rasters.push(tb);
                        }
                    }
                    if !rasters.is_empty() {
                        let pad = 10.0f32;
                        let x0 = 14.0f32;
                        let y0 = 14.0f32;
                        let rect = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                            left: x0,
                            top: y0,
                            right: x0 + max_w + pad * 2.0,
                            bottom: y0 + total_h - 4.0 + pad * 2.0,
                        };
                        let brush_ref: ID2D1Brush = brush.cast()?;
                        brush.SetColor(&D2D1_COLOR_F {
                            r: 0.05,
                            g: 0.06,
                            b: 0.10,
                            a: 0.72,
                        });
                        rt.FillRectangle(&rect, &brush_ref);
                        brush.SetColor(&D2D1_COLOR_F {
                            r: 0.55,
                            g: 0.65,
                            b: 0.85,
                            a: 0.35,
                        });
                        rt.DrawRectangle(&rect, &brush_ref, 1.0, None);
                        let mut cy = y0 + pad;
                        for tb in &rasters {
                            draw_text_pixels(&rt, tb, x0 + pad, cy)?;
                            cy += tb.height as f32 + 4.0;
                        }
                    }
                }
            }
            // Active room activity (lobby dwell-zone or Ping-Pong court, todos 007 + 008).
            if let Some(act) = &scene.activity {
                if act.origin == self.origin {
                    let ox = self.origin.0 as f32;
                    let oy = self.origin.1 as f32;
                    let brush_ref: ID2D1Brush = brush.cast()?;
                    match &act.view {
                        crate::activity::ActivityView::Lobby {
                            title,
                            subtitle,
                            join_zone,
                            ..
                        } => {
                            let title_tb = self.text_pixels(title, (0.95, 0.97, 1.0));
                            let sub_tb = self.text_pixels(subtitle, (0.72, 0.80, 0.92));
                            if let (Some(t1), Some(t2)) = (title_tb, sub_tb) {
                                let pad_x = 16.0f32;
                                let pad_y = 10.0f32;
                                let gap = 4.0f32;
                                let box_w =
                                    (t1.width.max(t2.width) as f32 + pad_x * 2.0).max(240.0);
                                let box_h = t1.height as f32 + t2.height as f32 + gap + pad_y * 2.0;
                                let x0 = (self.width as f32 - box_w) * 0.5;
                                let y0 = 20.0f32;
                                let rect = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                    left: x0,
                                    top: y0,
                                    right: x0 + box_w,
                                    bottom: y0 + box_h,
                                };
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.05,
                                    g: 0.06,
                                    b: 0.11,
                                    a: 0.84,
                                });
                                rt.FillRectangle(&rect, &brush_ref);
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.45,
                                    g: 0.85,
                                    b: 1.0,
                                    a: 0.65,
                                });
                                rt.DrawRectangle(&rect, &brush_ref, 1.2, None);
                                draw_text_pixels(
                                    &rt,
                                    &t1,
                                    x0 + (box_w - t1.width as f32) * 0.5,
                                    y0 + pad_y,
                                )?;
                                draw_text_pixels(
                                    &rt,
                                    &t2,
                                    x0 + (box_w - t2.width as f32) * 0.5,
                                    y0 + pad_y + t1.height as f32 + gap,
                                )?;
                            }
                            if let Some((zx, zy, zr, progress)) = *join_zone {
                                draw_dwell_circle(
                                    &rt,
                                    &brush,
                                    &brush_ref,
                                    zx - ox,
                                    zy - oy,
                                    zr,
                                    progress,
                                    (0.45, 0.95, 0.72),
                                );
                                if let Some(lbl) = self.text_pixels("Войти", (0.96, 0.98, 1.0))
                                {
                                    draw_text_pixels(
                                        &rt,
                                        &lbl,
                                        zx - ox - lbl.width as f32 * 0.5,
                                        zy - oy - lbl.height as f32 * 0.5,
                                    )?;
                                }
                            }
                        }
                        crate::activity::ActivityView::PingPong {
                            court,
                            score_host,
                            score_guest,
                            ball_x,
                            ball_y,
                            paddle_host_y,
                            paddle_guest_y,
                            banner,
                            rematch_zone,
                            ..
                        } => {
                            let cl = court.0 - ox;
                            let ct = court.1 - oy;
                            let cr = court.2 - ox;
                            let cb = court.3 - oy;
                            let cw = (cr - cl).max(1.0);
                            let ch = (cb - ct).max(1.0);

                            // Translucent dark court backdrop.
                            let court_rect =
                                windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                    left: cl,
                                    top: ct,
                                    right: cr,
                                    bottom: cb,
                                };
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.04,
                                g: 0.05,
                                b: 0.09,
                                a: 0.54,
                            });
                            rt.FillRectangle(&court_rect, &brush_ref);
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.72,
                                g: 0.84,
                                b: 1.0,
                                a: 0.42,
                            });
                            rt.DrawRectangle(&court_rect, &brush_ref, 1.5, None);

                            // Center dashed net line.
                            let mid_x = cl + cw * 0.5;
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.22,
                            });
                            let dashes = 14;
                            let seg_h = ch / (dashes as f32 * 2.0);
                            for i in 0..dashes {
                                let y0 = ct + (i as f32 * 2.0 + 0.5) * seg_h;
                                let y1 = (y0 + seg_h).min(cb - 4.0);
                                rt.DrawLine(
                                    Vector2 { x: mid_x, y: y0 },
                                    Vector2 { x: mid_x, y: y1 },
                                    &brush_ref,
                                    1.5,
                                    None,
                                );
                            }

                            // Scoreboard pill above top court border.
                            let score_str = format!(
                                "{}   {} : {}   {}",
                                act.host_nick, score_host, score_guest, act.guest_nick
                            );
                            if let Some(sb) = self.text_pixels(&score_str, (0.96, 0.98, 1.0)) {
                                let pad_x = 14.0f32;
                                let pad_y = 6.0f32;
                                let bw = sb.width as f32 + pad_x * 2.0;
                                let bh = sb.height as f32 + pad_y * 2.0;
                                let bx = mid_x - bw * 0.5;
                                let by = (ct - bh - 10.0).max(8.0);
                                let srect =
                                    windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                        left: bx,
                                        top: by,
                                        right: bx + bw,
                                        bottom: by + bh,
                                    };
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.05,
                                    g: 0.06,
                                    b: 0.11,
                                    a: 0.80,
                                });
                                rt.FillRectangle(&srect, &brush_ref);
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.72,
                                    g: 0.84,
                                    b: 1.0,
                                    a: 0.35,
                                });
                                rt.DrawRectangle(&srect, &brush_ref, 1.0, None);
                                draw_text_pixels(&rt, &sb, bx + pad_x, by + pad_y)?;
                            }

                            // Left (host) & right (guest) paddles with subtle glow.
                            let pw = (crate::activity::PADDLE_HALF_W * 2.0 * cw).max(8.0);
                            let ph = crate::activity::PADDLE_HALF_H * 2.0 * ch;
                            let paddles = [
                                (
                                    cl + crate::activity::PADDLE_HOST_X * cw,
                                    ct + paddle_host_y * ch,
                                    act.host_color,
                                ),
                                (
                                    cl + crate::activity::PADDLE_GUEST_X * cw,
                                    ct + paddle_guest_y * ch,
                                    act.guest_color,
                                ),
                            ];
                            for (px, py, col) in paddles {
                                let halo = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                    left: px - pw * 0.5 - 4.0,
                                    top: py - ph * 0.5 - 4.0,
                                    right: px + pw * 0.5 + 4.0,
                                    bottom: py + ph * 0.5 + 4.0,
                                };
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: col.0,
                                    g: col.1,
                                    b: col.2,
                                    a: 0.28,
                                });
                                rt.FillRectangle(&halo, &brush_ref);
                                let body = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                    left: px - pw * 0.5,
                                    top: py - ph * 0.5,
                                    right: px + pw * 0.5,
                                    bottom: py + ph * 0.5,
                                };
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: col.0,
                                    g: col.1,
                                    b: col.2,
                                    a: 0.96,
                                });
                                rt.FillRectangle(&body, &brush_ref);
                            }

                            // Ball with soft outer halo + bright core.
                            let bx = cl + ball_x * cw;
                            let by = ct + ball_y * ch;
                            let br = (crate::activity::BALL_RADIUS_Y * ch).max(6.0);
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.65,
                                g: 0.90,
                                b: 1.0,
                                a: 0.30,
                            });
                            rt.FillEllipse(
                                &D2D1_ELLIPSE {
                                    point: Vector2 { x: bx, y: by },
                                    radiusX: br * 1.65,
                                    radiusY: br * 1.65,
                                },
                                &brush_ref,
                            );
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.98,
                                g: 0.99,
                                b: 1.0,
                                a: 0.98,
                            });
                            rt.FillEllipse(
                                &D2D1_ELLIPSE {
                                    point: Vector2 { x: bx, y: by },
                                    radiusX: br,
                                    radiusY: br,
                                },
                                &brush_ref,
                            );

                            // Center status banner (countdown / goal / winner).
                            if let Some(text) = banner {
                                if let Some(tb) = self.text_pixels(text, (1.0, 0.98, 0.92)) {
                                    let pad_x = 18.0f32;
                                    let pad_y = 8.0f32;
                                    let bw = tb.width as f32 + pad_x * 2.0;
                                    let bh = tb.height as f32 + pad_y * 2.0;
                                    let rx = mid_x - bw * 0.5;
                                    let ry = ct + ch * 0.34 - bh * 0.5;
                                    let brect =
                                        windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                            left: rx,
                                            top: ry,
                                            right: rx + bw,
                                            bottom: ry + bh,
                                        };
                                    brush.SetColor(&D2D1_COLOR_F {
                                        r: 0.05,
                                        g: 0.06,
                                        b: 0.12,
                                        a: 0.86,
                                    });
                                    rt.FillRectangle(&brect, &brush_ref);
                                    brush.SetColor(&D2D1_COLOR_F {
                                        r: 0.95,
                                        g: 0.85,
                                        b: 0.45,
                                        a: 0.72,
                                    });
                                    rt.DrawRectangle(&brect, &brush_ref, 1.2, None);
                                    draw_text_pixels(&rt, &tb, rx + pad_x, ry + pad_y)?;
                                }
                            }

                            // Post-match rematch dwell circle.
                            if let Some((zx, zy, zr, progress, label)) = rematch_zone {
                                draw_dwell_circle(
                                    &rt,
                                    &brush,
                                    &brush_ref,
                                    zx - ox,
                                    zy - oy,
                                    *zr,
                                    *progress,
                                    (0.55, 0.96, 0.72),
                                );
                                if let Some(lbl) = self.text_pixels(label, (0.96, 0.98, 1.0)) {
                                    draw_text_pixels(
                                        &rt,
                                        &lbl,
                                        zx - ox - lbl.width as f32 * 0.5,
                                        zy - oy - lbl.height as f32 * 0.5,
                                    )?;
                                }
                            }
                        }
                        crate::activity::ActivityView::Billiards(bv) => {
                            let tl = bv.table.0 - ox;
                            let tt = bv.table.1 - oy;
                            let tr = bv.table.2 - ox;
                            let tb = bv.table.3 - oy;
                            let tw = (tr - tl).max(1.0);
                            let th = (tb - tt).max(1.0);
                            let mid_x = tl + tw * 0.5;
                            let rail = (th * 0.04).clamp(10.0, 20.0);

                            // Outer warm wood/slate rail frame.
                            let outer = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                left: tl - rail,
                                top: tt - rail,
                                right: tr + rail,
                                bottom: tb + rail,
                            };
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.16,
                                g: 0.11,
                                b: 0.08,
                                a: 0.88,
                            });
                            rt.FillRectangle(&outer, &brush_ref);
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.78,
                                g: 0.62,
                                b: 0.36,
                                a: 0.55,
                            });
                            rt.DrawRectangle(&outer, &brush_ref, 1.5, None);

                            // Translucent emerald felt surface.
                            let felt = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                left: tl,
                                top: tt,
                                right: tr,
                                bottom: tb,
                            };
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.04,
                                g: 0.24,
                                b: 0.16,
                                a: 0.74,
                            });
                            rt.FillRectangle(&felt, &brush_ref);
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.25,
                                g: 0.72,
                                b: 0.48,
                                a: 0.42,
                            });
                            rt.DrawRectangle(&felt, &brush_ref, 1.5, None);

                            // Baulk line (subtle vertical guide at cue spot).
                            let baulk_x = tl + (0.45 / crate::billiards::TABLE_ASPECT) * tw;
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.12,
                            });
                            rt.DrawLine(
                                Vector2 {
                                    x: baulk_x,
                                    y: tt + 4.0,
                                },
                                Vector2 {
                                    x: baulk_x,
                                    y: tb - 4.0,
                                },
                                &brush_ref,
                                1.0,
                                None,
                            );

                            // 6 pockets.
                            let pr = (crate::billiards::POCKET_RADIUS * th).max(10.0);
                            for &(px, py) in &crate::billiards::POCKETS {
                                let sx = tl + (px / crate::billiards::TABLE_ASPECT) * tw;
                                let sy = tt + py * th;
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.02,
                                    g: 0.02,
                                    b: 0.03,
                                    a: 0.94,
                                });
                                rt.FillEllipse(
                                    &D2D1_ELLIPSE {
                                        point: Vector2 { x: sx, y: sy },
                                        radiusX: pr,
                                        radiusY: pr,
                                    },
                                    &brush_ref,
                                );
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.65,
                                    g: 0.55,
                                    b: 0.36,
                                    a: 0.45,
                                });
                                rt.DrawEllipse(
                                    &D2D1_ELLIPSE {
                                        point: Vector2 { x: sx, y: sy },
                                        radiusX: pr,
                                        radiusY: pr,
                                    },
                                    &brush_ref,
                                    1.2,
                                    None,
                                );
                            }

                            // Scoreboard + turn banner above table.
                            let score_str = format!(
                                "{}  {} : {}  {}   ·   {}",
                                act.host_nick,
                                bv.score_host,
                                bv.score_guest,
                                act.guest_nick,
                                bv.banner
                            );
                            if let Some(sb) = self.text_pixels(&score_str, (0.96, 0.98, 1.0)) {
                                let pad_x = 14.0f32;
                                let pad_y = 6.0f32;
                                let bw = sb.width as f32 + pad_x * 2.0;
                                let bh = sb.height as f32 + pad_y * 2.0;
                                let bx = mid_x - bw * 0.5;
                                let by = (tt - rail - bh - 10.0).max(8.0);
                                let srect =
                                    windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                        left: bx,
                                        top: by,
                                        right: bx + bw,
                                        bottom: by + bh,
                                    };
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.05,
                                    g: 0.06,
                                    b: 0.11,
                                    a: 0.84,
                                });
                                rt.FillRectangle(&srect, &brush_ref);
                                let turn_col = if bv.turn == 1 {
                                    act.host_color
                                } else {
                                    act.guest_color
                                };
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: turn_col.0,
                                    g: turn_col.1,
                                    b: turn_col.2,
                                    a: 0.65,
                                });
                                rt.DrawRectangle(&srect, &brush_ref, 1.2, None);
                                draw_text_pixels(&rt, &sb, bx + pad_x, by + pad_y)?;
                            }

                            // Aim line + cue stick + dwell charge ring.
                            let br = (crate::billiards::BALL_RADIUS * th).max(6.0);
                            if let Some((angle, power, charge)) = bv.aim {
                                let (cbx_t, cby_t, cue_pocketed) = bv.balls[0];
                                if !cue_pocketed {
                                    let cbx = tl + (cbx_t / crate::billiards::TABLE_ASPECT) * tw;
                                    let cby = tt + cby_t * th;
                                    let dir_x = angle.cos();
                                    let dir_y = angle.sin();
                                    let aim_len = (0.25 + power * 0.65) * th;
                                    // Dashed forward aim guide.
                                    brush.SetColor(&D2D1_COLOR_F {
                                        r: 1.0,
                                        g: 1.0,
                                        b: 1.0,
                                        a: 0.55,
                                    });
                                    let steps = 8;
                                    for s in 0..steps {
                                        let t0 = br * 1.3 + (s as f32 / steps as f32) * aim_len;
                                        let t1 = t0 + (aim_len / steps as f32) * 0.55;
                                        rt.DrawLine(
                                            Vector2 {
                                                x: cbx + dir_x * t0,
                                                y: cby + dir_y * t0,
                                            },
                                            Vector2 {
                                                x: cbx + dir_x * t1,
                                                y: cby + dir_y * t1,
                                            },
                                            &brush_ref,
                                            1.6,
                                            None,
                                        );
                                    }
                                    // Cue stick pulled back behind cue ball.
                                    let pullback = br * 1.4 + power * 42.0;
                                    let cue_len = 135.0f32;
                                    let tip_x = cbx - dir_x * pullback;
                                    let tip_y = cby - dir_y * pullback;
                                    let butt_x = tip_x - dir_x * cue_len;
                                    let butt_y = tip_y - dir_y * cue_len;
                                    brush.SetColor(&D2D1_COLOR_F {
                                        r: 0.88,
                                        g: 0.72,
                                        b: 0.48,
                                        a: 0.94,
                                    });
                                    rt.DrawLine(
                                        Vector2 { x: tip_x, y: tip_y },
                                        Vector2 {
                                            x: butt_x,
                                            y: butt_y,
                                        },
                                        &brush_ref,
                                        4.2,
                                        None,
                                    );
                                    // Dwell shot charge ring around cue ball.
                                    if charge > 0.01 {
                                        draw_dwell_circle(
                                            &rt,
                                            &brush,
                                            &brush_ref,
                                            cbx,
                                            cby,
                                            br * 1.8,
                                            charge,
                                            (0.98, 0.85, 0.35),
                                        );
                                    }
                                }
                            }

                            // 10 balls (0 = white cue ball, 1..9 = colorful object balls).
                            for (idx, &(bx_t, by_t, pocketed)) in bv.balls.iter().enumerate() {
                                if pocketed {
                                    continue;
                                }
                                let sx = tl + (bx_t / crate::billiards::TABLE_ASPECT) * tw;
                                let sy = tt + by_t * th;
                                // Subtle contact shadow.
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 0.0,
                                    g: 0.0,
                                    b: 0.0,
                                    a: 0.35,
                                });
                                rt.FillEllipse(
                                    &D2D1_ELLIPSE {
                                        point: Vector2 {
                                            x: sx + 2.0,
                                            y: sy + 2.5,
                                        },
                                        radiusX: br,
                                        radiusY: br,
                                    },
                                    &brush_ref,
                                );
                                let col = crate::billiards::ball_color(idx);
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: col.0,
                                    g: col.1,
                                    b: col.2,
                                    a: 0.98,
                                });
                                rt.FillEllipse(
                                    &D2D1_ELLIPSE {
                                        point: Vector2 { x: sx, y: sy },
                                        radiusX: br,
                                        radiusY: br,
                                    },
                                    &brush_ref,
                                );
                                // Specular highlight dot.
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: 1.0,
                                    g: 1.0,
                                    b: 1.0,
                                    a: 0.55,
                                });
                                rt.FillEllipse(
                                    &D2D1_ELLIPSE {
                                        point: Vector2 {
                                            x: sx - br * 0.3,
                                            y: sy - br * 0.3,
                                        },
                                        radiusX: br * 0.28,
                                        radiusY: br * 0.28,
                                    },
                                    &brush_ref,
                                );
                            }

                            // Post-match rematch dwell circle.
                            if let Some((zx, zy, zr, progress, label)) = &bv.rematch_zone {
                                draw_dwell_circle(
                                    &rt,
                                    &brush,
                                    &brush_ref,
                                    zx - ox,
                                    zy - oy,
                                    *zr,
                                    *progress,
                                    (0.55, 0.96, 0.72),
                                );
                                if let Some(lbl) = self.text_pixels(label, (0.96, 0.98, 1.0)) {
                                    draw_text_pixels(
                                        &rt,
                                        &lbl,
                                        zx - ox - lbl.width as f32 * 0.5,
                                        zy - oy - lbl.height as f32 * 0.5,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
            // Bottom-right overlay toast notification (e.g. update download progress).
            if let Some(toast) = &scene.toast {
                if toast.origin == self.origin && !toast.text.is_empty() {
                    if let Some(tb) = self.text_pixels(&toast.text, (0.94, 0.96, 1.0)) {
                        let pad_x = 14.0f32;
                        let pad_y = 10.0f32;
                        let bar_h = if toast.progress.is_some() { 5.0 } else { 0.0 };
                        let bar_gap = if toast.progress.is_some() { 8.0 } else { 0.0 };
                        let min_w = if toast.progress.is_some() {
                            220.0f32
                        } else {
                            160.0f32
                        };
                        let box_w = (tb.width as f32 + pad_x * 2.0).max(min_w);
                        let box_h = tb.height as f32 + pad_y * 2.0 + bar_gap + bar_h;
                        let x1 = (self.width as f32 - 18.0).max(box_w + 8.0);
                        let y1 = (self.height as f32 - 62.0).max(box_h + 8.0);
                        let x0 = x1 - box_w;
                        let y0 = y1 - box_h;
                        let rect = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                            left: x0,
                            top: y0,
                            right: x1,
                            bottom: y1,
                        };
                        let brush_ref: ID2D1Brush = brush.cast()?;
                        brush.SetColor(&D2D1_COLOR_F {
                            r: 0.05,
                            g: 0.06,
                            b: 0.10,
                            a: 0.82,
                        });
                        rt.FillRectangle(&rect, &brush_ref);
                        brush.SetColor(&D2D1_COLOR_F {
                            r: toast.accent.0,
                            g: toast.accent.1,
                            b: toast.accent.2,
                            a: 0.55,
                        });
                        rt.DrawRectangle(&rect, &brush_ref, 1.0, None);
                        draw_text_pixels(&rt, &tb, x0 + pad_x, y0 + pad_y)?;
                        if let Some(progress) = toast.progress {
                            let p = progress.clamp(0.0, 1.0);
                            let track_x0 = x0 + pad_x;
                            let track_x1 = x1 - pad_x;
                            let track_y0 = y0 + pad_y + tb.height as f32 + bar_gap;
                            let track_y1 = track_y0 + bar_h;
                            let track = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                left: track_x0,
                                top: track_y0,
                                right: track_x1,
                                bottom: track_y1,
                            };
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.14,
                            });
                            rt.FillRectangle(&track, &brush_ref);
                            let fill_w = (track_x1 - track_x0) * p;
                            if fill_w > 0.5 {
                                let fill = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                                    left: track_x0,
                                    top: track_y0,
                                    right: track_x0 + fill_w,
                                    bottom: track_y1,
                                };
                                brush.SetColor(&D2D1_COLOR_F {
                                    r: toast.accent.0,
                                    g: toast.accent.1,
                                    b: toast.accent.2,
                                    a: 0.95,
                                });
                                rt.FillRectangle(&fill, &brush_ref);
                            }
                        }
                    }
                }
            }
        }
        unsafe {
            self.surface
                .EndDraw()
                .map_err(|err| OverlayError::Msg(format!("surface EndDraw: {err}")))?;
            self.gpu
                .dcomp
                .Commit()
                .map_err(|err| OverlayError::Msg(format!("DComp commit: {err}")))?;
        }
        Ok(())
    }
}

/// Draw a dwell-to-confirm circle with a smooth radial progress ring (0..=1).
#[allow(clippy::too_many_arguments)]
unsafe fn draw_dwell_circle(
    rt: &ID2D1DeviceContext,
    brush: &ID2D1SolidColorBrush,
    brush_ref: &ID2D1Brush,
    cx: f32,
    cy: f32,
    radius: f32,
    progress: f32,
    accent: (f32, f32, f32),
) {
    let p = progress.clamp(0.0, 1.0);
    // Dark translucent center disc.
    brush.SetColor(&D2D1_COLOR_F {
        r: 0.05,
        g: 0.07,
        b: 0.12,
        a: 0.78 + p * 0.14,
    });
    rt.FillEllipse(
        &D2D1_ELLIPSE {
            point: Vector2 { x: cx, y: cy },
            radiusX: radius,
            radiusY: radius,
        },
        brush_ref,
    );
    // Subtle outer guide ring.
    brush.SetColor(&D2D1_COLOR_F {
        r: accent.0,
        g: accent.1,
        b: accent.2,
        a: 0.32,
    });
    rt.DrawEllipse(
        &D2D1_ELLIPSE {
            point: Vector2 { x: cx, y: cy },
            radiusX: radius,
            radiusY: radius,
        },
        brush_ref,
        2.0,
        None,
    );
    // Progress arc (starts at 12 o'clock, sweeps clockwise).
    if p > 0.005 {
        const STEPS: usize = 36;
        let lit_steps = ((p * STEPS as f32).ceil() as usize).clamp(1, STEPS);
        let arc_r = radius + 2.0;
        brush.SetColor(&D2D1_COLOR_F {
            r: accent.0,
            g: accent.1,
            b: accent.2,
            a: 0.96,
        });
        for i in 0..lit_steps {
            let a0 =
                -std::f32::consts::FRAC_PI_2 + (i as f32 / STEPS as f32) * std::f32::consts::TAU;
            let a1 = -std::f32::consts::FRAC_PI_2
                + (((i + 1) as f32 / STEPS as f32).min(p)) * std::f32::consts::TAU;
            if a1 <= a0 {
                continue;
            }
            rt.DrawLine(
                Vector2 {
                    x: cx + arc_r * a0.cos(),
                    y: cy + arc_r * a0.sin(),
                },
                Vector2 {
                    x: cx + arc_r * a1.cos(),
                    y: cy + arc_r * a1.sin(),
                },
                brush_ref,
                3.5,
                None,
            );
        }
    }
}

fn create_surface(
    gpu: &GpuContext,
    width: u32,
    height: u32,
) -> Result<IDCompositionSurface, OverlayError> {
    if width == 0 || height == 0 {
        return Err(OverlayError::Msg("overlay size must be positive".into()));
    }
    unsafe {
        gpu.dcomp
            .CreateSurface(
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_PREMULTIPLIED,
            )
            .map_err(|err| OverlayError::Msg(format!("CreateSurface: {err}")))
    }
}
