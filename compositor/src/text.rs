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
/// The menu font's name, for the startup marker.
pub const MENU_FONT_NAME: &str = "DejaVuSans";

/// The bundled font bytes (see the module docs for why they are
/// bundled, and `assets/fonts/LICENSE-DejaVu` for the license).
static FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/DejaVuSans-Bold.ttf");
/// The bundled menu font bytes: DejaVu Sans regular — the menu
/// labels are 14 normal / 13 normal (`type.menuLabel` /
/// `type.menuShortcut`, manifest §5), and rendering them in bold
/// would be wrong. Same Bitstream Vera license, same source as the
/// bold face (`assets/fonts/LICENSE-DejaVu`).
static MENU_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/DejaVuSans.ttf");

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
    /// no-op when the font is unavailable. Shares the glyph-blit
    /// loop with [`MenuText::draw_line`] (`draw_text_line` below),
    /// so a coverage-blending change lands in one place.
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
        let pen_x = draw.origin_x as f32 * draw.scale as f32;
        draw_text_line(
            font,
            pixels,
            buf_w,
            buf_h,
            text,
            px,
            pen_x,
            draw.baseline,
            draw.color,
        );
    }
}

/// The menu label font size (manifest §5: `type.menuLabel` 14 normal).
pub const MENU_LABEL_PX: f32 = 14.0;
/// The menu shortcut font size (manifest §5: `type.menuShortcut` 13 normal).
pub const MENU_SHORTCUT_PX: f32 = 13.0;

/// The regular-weight font the menu renderer draws with (M2). Same
/// load-once pattern as [`FrameText`], over the regular face
/// (`MENU_FONT_BYTES`); the menu labels are 14 normal / 13 normal,
/// and rendering them in the bold face would be wrong.
pub struct MenuText {
    font: Option<Font>,
}

impl MenuText {
    /// Parse the bundled regular font once, at startup. On parse
    /// failure the font is `None` and every method below degrades
    /// (no text, no measurement) rather than panicking — the
    /// rasterizer still draws the menu chrome.
    pub fn load() -> Self {
        Self {
            font: Font::from_bytes(MENU_FONT_BYTES, FontSettings::default()).ok(),
        }
    }

    /// Whether the regular font parsed (a bad commit would fail
    /// here; pinned by the `menu_font_parses_and_rasterizes` test).
    pub fn available(&self) -> bool {
        self.font.is_some()
    }

    /// The advance width of `text` at `px`, kerning included.
    /// Returns 0.0 when the font is unavailable.
    pub fn measure(&self, text: &str, px: f32) -> f32 {
        let Some(font) = self.font.as_ref() else {
            return 0.0;
        };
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

    /// The baseline (relative to the top of a row of `row_height`)
    /// that centers the line box in the row. Falls back to the
    /// row's middle when the font is unavailable. (fontdue's
    /// `descent` is the signed descender — negative — so the line
    /// height is `ascent - descent`, as the frame's `baseline`.)
    pub fn baseline_offset(&self, px: f32, row_height: f32) -> f32 {
        let Some(font) = self.font.as_ref() else {
            return row_height / 2.0;
        };
        let (ascent, descent) = match font.horizontal_line_metrics(px) {
            Some(m) => (m.ascent, m.descent),
            None => (px * 0.8, -px * 0.2),
        };
        (row_height - (ascent - descent)) / 2.0 + ascent
    }

    /// Truncate `text` to fit `max_width` at `px`, appending "…"
    /// (the same contract as [`FrameText::truncate`]: the whole
    /// string when it fits, the longest fitting prefix + "…" when
    /// it does not, the empty string when even the ellipsis does
    /// not fit). The whole string when the font is unavailable.
    pub fn truncate(&self, text: &str, max_width: f32, px: f32) -> String {
        if self.measure(text, px) <= max_width || text.is_empty() {
            return text.to_string();
        }
        let Some(font) = self.font.as_ref() else {
            return text.to_string();
        };
        let ellipsis_w = font.metrics('…', px).advance_width;
        if ellipsis_w > max_width {
            return String::new();
        }
        let mut out = String::new();
        let mut width = 0.0;
        let mut prev: Option<char> = None;
        for ch in text.chars() {
            if let Some(prev) = prev {
                width += font.horizontal_kern(prev, ch, px).unwrap_or(0.0);
            }
            let advance = font.metrics(ch, px).advance_width;
            if width + advance + ellipsis_w > max_width {
                break;
            }
            width += advance;
            out.push(ch);
            prev = Some(ch);
        }
        out.push('…');
        out
    }

    /// Rasterize one glyph at `px` size, if the font is available.
    /// Test-only: the menu rasterizer depends on `✓`, `›`, and `…`
    /// having real bitmaps in this face (see
    /// `menu_glyphs_rasterize`).
    #[cfg(test)]
    pub fn rasterize(&self, ch: char, px: f32) -> Option<(Metrics, Vec<u8>)> {
        self.font.as_ref().map(|font| font.rasterize(ch, px))
    }

    /// Draw one line of menu text into a `[B, G, R, A]` buffer at
    /// the given buffer-pixel origin and baseline, in `color`. A
    /// no-op when the font is unavailable.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_line(
        &self,
        pixels: &mut [u8],
        buf_w: i32,
        buf_h: i32,
        text: &str,
        px: f32,
        origin_x: f32,
        baseline: f32,
        color: [u8; 3],
    ) {
        let Some(font) = self.font.as_ref() else {
            return;
        };
        draw_text_line(
            font, pixels, buf_w, buf_h, text, px, origin_x, baseline, color,
        );
    }
}

/// Blit one line of text into a `[B, G, R, A]` buffer at the given
/// buffer-pixel pen origin and baseline, in `color` (the shared
/// glyph-blit loop for [`FrameText::draw_title`] and
/// [`MenuText::draw_line`]). The glyph color is blended over the
/// existing pixels at the coverage alpha; pixels outside the buffer
/// are clipped. (Nine arguments: the blit geometry is the function's
/// whole job, and bundling it into a struct would be churn — the
/// same allowance as the DRM helpers in `drm.rs`.)
#[allow(clippy::too_many_arguments)]
fn draw_text_line(
    font: &Font,
    pixels: &mut [u8],
    buf_w: i32,
    buf_h: i32,
    text: &str,
    px: f32,
    origin_x: f32,
    baseline: f32,
    color: [u8; 3],
) {
    let mut pen_x = origin_x;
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
        let dst_y0 = baseline.round() as i32 - metrics.ymin - metrics.height as i32;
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
                // Pixels are [B, G, R, A]; the surface is opaque
                // here, so only the color is blended.
                pixels[off] = blend_channel(color[2], a, pixels[off]);
                pixels[off + 1] = blend_channel(color[1], a, pixels[off + 1]);
                pixels[off + 2] = blend_channel(color[0], a, pixels[off + 2]);
            }
        }
        pen_x += metrics.advance_width;
        prev = Some(ch);
    }
}

/// Blend one channel of a foreground color over a background channel
/// at coverage `a` (0..1). Shared with the menu rasterizer (`menu.rs`),
/// which blends the edge ring and the hover fill the same way.
pub(crate) fn blend_channel(fg: u8, a: f32, bg: u8) -> u8 {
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

    #[test]
    fn menu_font_parses_and_rasterizes() {
        let text = MenuText::load();
        assert!(text.available(), "bundled DejaVuSans failed to parse");
        // 'A' at 14px has a real bitmap (not an empty .notdef).
        let (metrics, bitmap) = text.rasterize('A', MENU_LABEL_PX).unwrap();
        assert!(metrics.width > 0 && metrics.height > 0);
        assert!(bitmap.iter().any(|&c| c > 0));
    }

    #[test]
    fn menu_glyphs_rasterize() {
        // The menu rasterizer depends on these three glyphs having
        // real bitmaps in the regular face: the checkmark, the
        // submenu arrow, and the truncation ellipsis.
        let text = MenuText::load();
        for ch in ['✓', '›', '…'] {
            let (metrics, bitmap) = text
                .rasterize(ch, MENU_LABEL_PX)
                .unwrap_or_else(|| panic!("no raster for {ch:?}"));
            assert!(metrics.width > 0 && metrics.height > 0, "{ch:?}");
            assert!(bitmap.iter().any(|&c| c > 0), "{ch:?} is blank");
        }
    }

    #[test]
    fn menu_measure_and_truncate() {
        let text = MenuText::load();
        let label = "Open";
        let width = text.measure(label, MENU_LABEL_PX);
        // 4 chars at 14px regular: ~7px each.
        assert!(width > 20.0 && width < 45.0, "width {width}");
        assert_eq!(text.truncate(label, width + 1.0, MENU_LABEL_PX), label);
        let long = "A very long menu label that will not fit";
        let cut = text.truncate(long, 60.0, MENU_LABEL_PX);
        assert!(cut.ends_with('…'), "cut {cut}");
        assert!(text.measure(&cut, MENU_LABEL_PX) <= 60.0, "cut width");
        assert_eq!(text.truncate(long, 1.0, MENU_LABEL_PX), "");
    }

    #[test]
    fn menu_baseline_centers_the_line_box() {
        let text = MenuText::load();
        // DejaVu Sans 14px: ascent ~13.0, descent ~-3.3, so the
        // line box is ~16.3px and the baseline sits at
        // (28 - 16.3)/2 + 13.0 ≈ 18.9 in a 28px row.
        let baseline = text.baseline_offset(MENU_LABEL_PX, 28.0);
        assert!((15.0..23.0).contains(&baseline), "baseline {baseline}");
    }
}
