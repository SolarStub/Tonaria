//! Text rasterization for the nick badge and the AFK idle tooltip (stage 4).
//!
//! Win10-safe GDI-mask path (client README "Known gaps"): the DIB is zeroed,
//! GDI renders the string in white with a transparent bk-mode, and the
//! glyph pixels come out as white * coverage in RGB (GDI's TextOut does NOT
//! write the alpha channel of a 32-bit DIB — verified empirically). The
//! buffer is therefore built from the RGB intensity (coverage), tinted to
//! the target color and premultiplied for the premultiplied DComp surface.
//! The renderer then hands the bits to D2D via `ID2D1DeviceContext::CreateBitmap`.
//! No DirectWrite on the device context.

use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DeleteDC, DeleteObject,
    GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, TextOutW, ANTIALIASED_QUALITY,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DEFAULT_CHARSET, DIB_RGB_COLORS, LOGFONTW, TRANSPARENT,
};

/// A rasterized string: premultiplied BGRA, top-down rows (`pitch = width * 4`).
pub struct TextPixels {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Rasterize `text` with GDI into a premultiplied BGRA buffer tinted `color`
/// (RGB 0..1) at `font_height_px`. Returns `None` on GDI failure or empty text.
pub fn rasterize_text(
    text: &str,
    color: (f32, f32, f32),
    font_height_px: i32,
) -> Option<TextPixels> {
    if text.is_empty() || font_height_px <= 0 {
        return None;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
        // Font: Segoe UI, semi-bold, antialiased, at the requested character
        // height (negative lfHeight = em height in device pixels).
        let lf = LOGFONTW {
            lfHeight: -font_height_px,
            lfWeight: 600,
            lfCharSet: DEFAULT_CHARSET,
            lfQuality: ANTIALIASED_QUALITY,
            lfFaceName: {
                let mut face = [0u16; 32];
                for (slot, ch) in "Segoe UI".encode_utf16().enumerate() {
                    face[slot] = ch;
                }
                face
            },
            ..Default::default()
        };
        let font = CreateFontIndirectW(&lf);
        if font.is_invalid() {
            let _ = DeleteDC(hdc);
            return None;
        }
        SelectObject(hdc, font.into());
        // Measure the extent (the DIB is sized to it).
        let mut extent = SIZE { cx: 0, cy: 0 };
        if !GetTextExtentPoint32W(hdc, &wide, &mut extent).as_bool() {
            let _ = DeleteObject(font.into());
            let _ = DeleteDC(hdc);
            return None;
        }
        let width = (extent.cx as u32).max(1);
        let height = (extent.cy as u32).max(1);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: height as i32, // positive = bottom-up DIB (flipped below)
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let dib = match CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(dib) => dib,
            Err(_) => {
                let _ = DeleteObject(font.into());
                let _ = DeleteDC(hdc);
                return None;
            }
        };
        if dib.is_invalid() || bits.is_null() {
            let _ = DeleteObject(dib.into());
            let _ = DeleteObject(font.into());
            let _ = DeleteDC(hdc);
            return None;
        }
        SelectObject(hdc, dib.into());
        // Deterministic mask: zero the DIB first (CreateDIBSection contents
        // are unspecified), then white text on the zeroed background comes
        // out as white * coverage in RGB.
        std::ptr::write_bytes(bits, 0, (width * height) as usize * 4);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(0x00FF_FFFF));
        let _ = TextOutW(hdc, 0, 0, &wide);

        // Read the bottom-up DIB into a top-down premultiplied, tinted
        // buffer; coverage = RGB intensity of the white glyphs.
        let row_bytes = (width * 4) as usize;
        let mut pixels = vec![0u8; (width * height) as usize * 4];
        let src = bits as *const u8;
        let cr = (color.0.clamp(0.0, 1.0) * 255.0) as u32;
        let cg = (color.1.clamp(0.0, 1.0) * 255.0) as u32;
        let cb = (color.2.clamp(0.0, 1.0) * 255.0) as u32;
        for row in 0..height as usize {
            // Bottom-up DIB: memory row 0 is the image's bottom row.
            let src_row = (height as usize - 1 - row) * row_bytes;
            for col in 0..width as usize {
                let si = src_row + col * 4;
                let di = (row * width as usize + col) * 4;
                let b = *src.add(si) as u32;
                let g = *src.add(si + 1) as u32;
                let r = *src.add(si + 2) as u32;
                let a = b.max(g).max(r);
                pixels[di] = (cb * a / 255) as u8; // B
                pixels[di + 1] = (cg * a / 255) as u8; // G
                pixels[di + 2] = (cr * a / 255) as u8; // R
                pixels[di + 3] = a as u8;
            }
        }

        let _ = DeleteObject(dib.into());
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(hdc);
        Some(TextPixels {
            pixels,
            width,
            height,
        })
    }
}

/// Human-readable idle duration for the AFK tooltip (Russian UI text; the
/// machine-facing side stays English). Under a minute -> "N сек"; a whole
/// number of minutes -> "N мин"; otherwise "N мин M сек". Pure and unit-tested.
pub fn format_idle_ms(ms: u64) -> String {
    let total_sec = ms / 1000;
    if total_sec < 60 {
        format!("{total_sec} сек")
    } else {
        let min = total_sec / 60;
        let sec = total_sec % 60;
        if sec == 0 {
            format!("{min} мин")
        } else {
            format!("{min} мин {sec} сек")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{format_idle_ms, rasterize_text};

    #[test]
    fn seconds_below_a_minute() {
        assert_eq!(format_idle_ms(0), "0 сек");
        assert_eq!(format_idle_ms(30_000), "30 сек");
        assert_eq!(format_idle_ms(59_999), "59 сек");
    }

    #[test]
    fn whole_minutes_drop_the_seconds() {
        assert_eq!(format_idle_ms(60_000), "1 мин");
        assert_eq!(format_idle_ms(120_000), "2 мин");
        assert_eq!(format_idle_ms(10 * 60_000), "10 мин");
    }

    #[test]
    fn minutes_plus_seconds() {
        assert_eq!(format_idle_ms(150_000), "2 мин 30 сек");
        assert_eq!(format_idle_ms(61_000), "1 мин 1 сек");
    }

    /// GDI mask path must produce real glyph coverage: non-empty buffer,
    /// non-zero alpha somewhere, and premultiplied consistency everywhere
    /// (every channel <= alpha). Runs GDI in the test process (Win10+).
    #[test]
    fn rasterizes_non_empty_coverage() {
        let tb = rasterize_text("Tonaria", (1.0, 0.5, 0.0), 20).expect("GDI rasterize");
        assert!(tb.width > 0 && tb.height > 0);
        assert_eq!(tb.pixels.len(), (tb.width * tb.height) as usize * 4);
        let mut max_alpha = 0u8;
        for chunk in tb.pixels.as_chunks::<4>().0 {
            assert!(chunk[0] <= chunk[3] && chunk[1] <= chunk[3] && chunk[2] <= chunk[3]);
            max_alpha = max_alpha.max(chunk[3]);
        }
        assert!(max_alpha > 0, "glyph coverage must be non-zero");
    }
}
