// SPDX-License-Identifier: GPL-3.0-or-later
//! Frame title text (SCOPE.md §5 D1(a), manifest §3).
//!
//! The text stack is [`fontdue`] — a single small pure-Rust crate (TTF
//! parse + glyph coverage rasterization, no system libraries, no
//! fontconfig) — not `cosmic-text`, whose shaping/layout engine
//! (fontdb + rustybuzz + unicode-*, dozens of crates, minutes of CI
//! build) is overkill for a single-line title. Layout for one line —
//! advance widths, kerning, line metrics — is a few lines here.
//!
//! The font is BUNDLED in the repo
//! (`assets/fonts/DejaVuSans-Bold.ttf`, `include_bytes!` below), not
//! loaded from the image: the Genesis image stages no fonts today, and
//! the nested CI environment has none staged either, so a load-from-
//! image design would leave CI with no title. Bundling makes the title
//! render identically everywhere with zero image dependency. The font
//! is DejaVu Sans Bold — freely licensed (Bitstream Vera license,
//! `assets/fonts/LICENSE-DejaVu`, which requires the notice in all
//! copies) with the widest glyph coverage of the free sans faces, so a
//! non-ASCII title renders instead of .notdef boxes.
//!
//! Fallback. `include_bytes!` compiles the font in, so "no font" can
//! only mean the bundled bytes fail to parse (a bad commit) — pinned
//! by a unit test (`bundled_font_parses_and_rasterizes`). At runtime
//! the parse is checked once at startup ([`FrameText::load`]); if it
//! ever fails, the compositor logs `FRAME TEXT font=missing` (loud,
//! and the nested check fails on it — see `nested-check.sh`) and the
//! title slot stays empty with the icon still drawn. The title is
//! never silently blank without a marker. An empty title (the client
//! never set one) falls back to the title-cased bare app id
//! ([`FrameText::display_title`]), so a window always shows a name.

use fontdue::{Font, FontSettings, LineMetrics, Metrics};

use crate::server::{FRAME_BORDER_WIDTH, FRAME_TITLE_BAR_HEIGHT};

/// The title font size (manifest §3: 16 bold).
pub const TITLE_FONT_PX: f32 = 16.0;
/// The bundled font's name, for the startup marker.
pub const FONT_NAME: &str = "DejaVuSans-Bold";

/// The bundled font bytes (see the module docs for why they are
/// bundled, and `assets/fonts/LICENSE-DejaVu` for the license).
static FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/DejaVuSans-Bold.ttf");

/// The frame title font: the bundled DejaVu Sans Bold parsed once at
/// startup, or `None` when the bundled bytes fail to parse (a bad
/// commit — the unit test pins the parse, so this is defense only).
pub struct FrameText {
    font: Option<Font>,
}

/// Geometry for one [`FrameText::draw_title`] call: the text's left
/// edge in logical pixels, its baseline in buffer pixels (see
/// [`FrameText::baseline`]), the output scale, and the glyph color.
pub struct TitleDraw {
    pub origin_x: i32,
    pub baseline: f32,
    pub scale: i32,
    pub color: [u8; 3],
}

impl FrameText {
    /// Parse the bundled font. Emits nothing itself — the caller logs
    /// the `FRAME TEXT` startup marker from [`FrameText::available`].
    pub fn load() -> Self {
        Self {
            font: Font::from_bytes(FONT_BYTES, FontSettings::default()).ok(),
        }
    }

    /// True when the bundled font parsed and titles can render.
    pub fn available(&self) -> bool {
        self.font.is_some()
    }

    /// The title a frame shows: the client's toplevel title as-is,
    /// or — when the client never set one — the bare app id with its
    /// first letter upper-cased (`sevyn.` stripped, as in
    /// `frame::app_frame_color`); when there is no app id either, the
    /// platform name. A window always shows a name.
    pub fn display_title(title: &str, app_id: &str) -> String {
        if !title.trim().is_empty() {
            return title.to_string();
        }
        let bare = app_id.strip_prefix("sevyn.").unwrap_or(app_id);
        let mut chars = bare.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => "Sevyn".to_string(),
        }
    }

    /// The line metrics at the title size and output scale, if the
    /// font is available.
    fn line_metrics(&self, scale: i32) -> Option<LineMetrics> {
        let font = self.font.as_ref()?;
        font.horizontal_line_metrics(TITLE_FONT_PX * scale as f32)
    }

    /// The title baseline in buffer pixels: the line box
    /// (ascent − descent) centered in the 40px title bar, below the
    /// 1px top border. `None` when the font is unavailable.
    pub fn baseline(&self, scale: i32) -> Option<f32> {
        let metrics = self.line_metrics(scale)?;
        let line_height = metrics.ascent - metrics.descent;
        Some(
            (FRAME_BORDER_WIDTH as f32
                + (FRAME_TITLE_BAR_HEIGHT as f32 - line_height) / 2.0
                + metrics.ascent)
                * scale as f32,
        )
    }

    /// The width of `text` at the title size, in logical pixels
    /// (advance widths + kerning). 0.0 when the font is unavailable.
    pub fn measure(&self, text: &str) -> f32 {
        let Some(font) = self.font.as_ref() else {
            return 0.0;
        };
        let px = TITLE_FONT_PX;
        let mut width = 0.0;
        let mut prev: Option<char> = None;
        for ch in text.chars() {
            if let Some(prev) = prev {
                width += font.horizontal_kern(prev, ch, px).unwrap_or(0.0);
            }
            width += font.metrics(ch, px).advance_width;
            prev = Some(ch);
        }
        width
    }

    /// `text` cut to `max_width` logical pixels with a "…" suffix
    /// (U+2026, present in DejaVu). The text is returned unchanged
    /// when it already fits; when even the ellipsis does not fit, the
    /// empty string is returned (the frame is too narrow to show
    /// anything — the 480px minimum makes this unreachable).
    pub fn truncate(&self, text: &str, max_width: f32) -> String {
        if self.measure(text) <= max_width {
            return text.to_string();
        }
        let ellipsis = '…';
        let ellipsis_width = self.measure(&ellipsis.to_string());
        if ellipsis_width > max_width {
            return String::new();
        }
        let mut out = String::new();
        let mut width = 0.0;
        for ch in text.chars() {
            let advance = {
                let Some(font) = self.font.as_ref() else {
                    break;
                };
                let kern = out
                    .chars()
                    .last()
                    .and_then(|prev| font.horizontal_kern(prev, ch, TITLE_FONT_PX))
                    .unwrap_or(0.0);
                font.metrics(ch, TITLE_FONT_PX).advance_width + kern
            };
            if width + advance + ellipsis_width > max_width {
                break;
            }
            width += advance;
            out.push(ch);
        }
        out.push(ellipsis);
        out
    }

    /// Rasterize one glyph at `px` size, if the font is available.
    /// The bitmap is a coverage vector (0 = 0%, 255 = 100%), row-major
    /// from the bitmap's top-left corner (see `fontdue`).
    pub fn rasterize(&self, ch: char, px: f32) -> Option<(Metrics, Vec<u8>)> {
        self.font.as_ref().map(|font| font.rasterize(ch, px))
    }

    /// Draw one line of text into a frame buffer (`[B, G, R, A]` per
    /// pixel, the `frame.rs` convention), at the geometry in `draw`.
    /// The glyph color is blended over the existing pixels at the
    /// coverage alpha; pixels outside the buffer are clipped. A
    /// no-op when the font is unavailable.
    pub fn draw_title(
        &self,
        pixels: &mut [u8],
        buf_w: i32,
        buf_h: i32,
        text: &str,
        draw: &TitleDraw,
    ) {
        let Some(font) = self.font.as_ref() else {
            return;
        };
        let px = TITLE_FONT_PX * draw.scale as f32;
        let mut pen_x = draw.origin_x as f32 * draw.scale as f32;
        let mut prev: Option<char> = None;
        for ch in text.chars() {
            if let Some(prev) = prev {
                pen_x += font.horizontal_kern(prev, ch, px).unwrap_or(0.0);
            }
            let (metrics, bitmap) = font.rasterize(ch, px);
            // The bitmap's bottom edge is `ymin` above the baseline
            // (fontdue `Metrics`: `ymin` may be negative for
            // descenders), its left edge `xmin` right of the pen.
            let dst_x0 = pen_x.floor() as i32 + metrics.xmin;
            let dst_y0 = draw.baseline.round() as i32 - metrics.ymin - metrics.height as i32;
            for row in 0..metrics.height as i32 {
                let y = dst_y0 + row;
                if y < 0 || y >= buf_h {
                    continue;
                }
                for col in 0..metrics.width as i32 {
                    let x = dst_x0 + col;
                    if x < 0 || x >= buf_w {
                        continue;
                    }
                    let coverage = bitmap[(row as usize) * metrics.width + col as usize];
                    if coverage == 0 {
                        continue;
                    }
                    let a = coverage as f32 / 255.0;
                    let off = ((y * buf_w + x) * 4) as usize;
                    // Pixels are [B, G, R, A]; the title bar is
                    // opaque here, so only the color is blended.
                    pixels[off] = blend_channel(draw.color[2], a, pixels[off]);
                    pixels[off + 1] = blend_channel(draw.color[1], a, pixels[off + 1]);
                    pixels[off + 2] = blend_channel(draw.color[0], a, pixels[off + 2]);
                }
            }
            pen_x += metrics.advance_width;
            prev = Some(ch);
        }
    }
}

/// Blend one channel of a foreground color over a background channel
/// at coverage `a` (0..1).
fn blend_channel(fg: u8, a: f32, bg: u8) -> u8 {
    (fg as f32 * a + bg as f32 * (1.0 - a)).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_font_parses_and_rasterizes() {
        let text = FrameText::load();
        assert!(text.available(), "bundled DejaVuSans-Bold failed to parse");
        // 'A' at 16px has a real bitmap (not an empty .notdef).
        let (metrics, bitmap) = text.rasterize('A', TITLE_FONT_PX).unwrap();
        assert!(metrics.width > 0 && metrics.height > 0);
        assert!(bitmap.iter().any(|&c| c > 0));
        // The ellipsis used for truncation is in the font.
        assert!(text.rasterize('…', TITLE_FONT_PX).unwrap().0.width > 0);
    }

    #[test]
    fn line_metrics_center_the_title() {
        let text = FrameText::load();
        // DejaVu Sans Bold 16px: ascent ~14.9, descent ~-3.8, so the
        // line box is ~18.6px and the baseline sits at
        // 1 + (40 - 18.6)/2 + 14.9 ≈ 26.6 in logical pixels.
        let baseline = text.baseline(1).unwrap();
        assert!((20.0..32.0).contains(&baseline), "baseline {baseline}");
        let metrics = text.line_metrics(1).unwrap();
        assert!(metrics.ascent > 0.0 && metrics.descent < 0.0);
    }

    #[test]
    fn display_title_falls_back_to_the_app_id() {
        assert_eq!(FrameText::display_title("Terminal", "terminal"), "Terminal");
        assert_eq!(FrameText::display_title("", "terminal"), "Terminal");
        assert_eq!(FrameText::display_title("", "sevyn.browser"), "Browser");
        assert_eq!(FrameText::display_title("", ""), "Sevyn");
        // A whitespace-only title is empty.
        assert_eq!(FrameText::display_title("   ", "settings"), "Settings");
    }

    #[test]
    fn measure_and_truncate() {
        let text = FrameText::load();
        let title = "sevyn-m1-test";
        let width = text.measure(title);
        // 13 chars at 16px bold: ~9px each.
        assert!(width > 80.0 && width < 160.0, "width {width}");
        assert_eq!(text.truncate(title, width + 1.0), title);
        let cut = text.truncate(title, 40.0);
        assert!(cut.ends_with('…'), "cut {cut}");
        assert!(text.measure(&cut) <= 40.0, "cut width");
        assert_eq!(text.truncate(title, 1.0), "");
    }
}
