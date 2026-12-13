// SPDX-License-Identifier: GPL-3.0-or-later
//! The built-in default cursor (Stage 3) and the cursor theme (G5).
//!
//! Worker 1 renders only a client-set cursor surface; when no client
//! sets one, nothing is drawn and the pointer is invisible. This module
//! is the fix: a small embedded arrow bitmap, built once at startup
//! into a [`MemoryRenderBuffer`], drawn whenever there is no
//! client-set cursor surface and the cursor is not hidden.
//!
//! The arrow is 16x16 logical pixels, white fill with a 1 px black
//! outline (the outline is the fill dilated by one pixel), hotspot
//! (0, 0) — the tip. It is the fallback, not the whole story: G5
//! loads the `Adwaita` XCursor theme from `/usr/share/icons`
//! (staged into the Genesis image by SevynOS PR #226) and renders
//! each named shape from the theme at its native size and hotspot
//! (24x24, per-shape hotspot — the arrow's tip is (3, 1), the
//! I-beam and the resize arrows are centred). See [`CursorTheme`].
//!
//! The element is created with [`Kind::Cursor`], so the DRM
//! compositor considers it for the hardware cursor plane when it
//! fits the device's cursor size (16x16 always fits a real cursor
//! plane; a 24x24 themed shape fits most planes, and is composited
//! by the renderer — the GL fallback — when it does not). That is
//! the plan's "hardware cursor plane when available, GL cursor
//! fallback" for the no-client-cursor case.

use std::{collections::HashMap, path::PathBuf};

use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    input::pointer::CursorIcon,
    output::Output,
    utils::{Size, Transform},
};

/// The default cursor's size in logical pixels (square).
pub const CURSOR_SIZE: i32 = 16;

/// The cursor theme's nominal size in pixels: the frame size the
/// loader picks out of each XCursor file (every Adwaita cursor file
/// carries 24/32/48/64/96 px frames; 24 px is the `XCURSOR_SIZE`
/// default). Overridable with `XCURSOR_SIZE`.
pub const CURSOR_THEME_SIZE: u32 = 24;

/// The cursor theme loaded at startup (staged into the Genesis image
/// by SevynOS PR #226). Overridable with `XCURSOR_THEME`.
pub const CURSOR_THEME_NAME: &str = "Adwaita";

/// The XCursor file magic (`"Xcur"`, little-endian).
const XCURSOR_MAGIC: u32 = 0x7275_6358;
/// The XCursor table-of-contents entry type for an image chunk.
const XCURSOR_IMAGE_CHUNK: u32 = 0xfffd_0002;
/// The header size of an XCursor image chunk: 16 bytes of chunk
/// header (size, type, subtype, version) + 20 bytes of image fields
/// (width, height, xhot, yhot, delay). The pixels follow at this
/// offset, as raw ARGB `u32`s in little-endian byte order — which is
/// exactly the in-memory byte order `Fourcc::Argb8888` expects
/// (`[B, G, R, A]` per pixel), so the pixel bytes are copied
/// verbatim, never re-encoded.
const XCURSOR_IMAGE_HEADER_SIZE: usize = 36;

/// The arrow's fill, one inclusive x-range per row, plus the diagonal
/// tail. Rows 0–8 are the arrowhead (a right triangle: tip at (0, 0),
/// widening down-right); rows 9–15 are the 2 px wide diagonal tail
/// running down-right from the head. Row 8 spans x 0–8 and the tail
/// starts at x 5–6 on row 9, so head and tail are one connected shape.
const FILL_ROWS: &[(i32, i32)] = &[
    (0, 0),   // row 0
    (0, 1),   // row 1
    (0, 2),   // row 2
    (0, 3),   // row 3
    (0, 4),   // row 4
    (0, 5),   // row 5
    (0, 6),   // row 6
    (0, 7),   // row 7
    (0, 8),   // row 8: head base
    (5, 6),   // row 9
    (6, 7),   // row 10
    (7, 8),   // row 11
    (8, 9),   // row 12
    (9, 10),  // row 13
    (10, 11), // row 14
    (11, 12), // row 15
];

fn is_fill(x: i32, y: i32) -> bool {
    if !(0..CURSOR_SIZE).contains(&y) || !(0..CURSOR_SIZE).contains(&x) {
        return false;
    }
    let (start, end) = FILL_ROWS[y as usize];
    (start..=end).contains(&x)
}

/// The cursor pixels as ARGB8888 bytes (`[B, G, R, A]` per pixel in
/// memory order on little-endian): white fill, black 1 px outline
/// (any transparent pixel 8-adjacent to a fill pixel), transparent
/// elsewhere.
pub fn default_cursor_pixels() -> Vec<u8> {
    let mut pixels = Vec::with_capacity((CURSOR_SIZE * CURSOR_SIZE * 4) as usize);
    for y in 0..CURSOR_SIZE {
        for x in 0..CURSOR_SIZE {
            if is_fill(x, y) {
                pixels.extend_from_slice(&[255, 255, 255, 255]);
            } else {
                let outlined = (-1..=1)
                    .any(|dy| (-1..=1).any(|dx| (dx != 0 || dy != 0) && is_fill(x + dx, y + dy)));
                if outlined {
                    pixels.extend_from_slice(&[0, 0, 0, 255]);
                } else {
                    pixels.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
    }
    pixels
}

/// Build the default cursor's render buffer (once, at startup; the
/// buffer is cloned into the state and re-used every frame — the
/// texture is imported once per element creation, not re-decoded).
pub fn build_default_cursor_buffer() -> MemoryRenderBuffer {
    let pixels = default_cursor_pixels();
    MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        Size::from((CURSOR_SIZE, CURSOR_SIZE)),
        1,
        Transform::Normal,
        None,
    )
}

/// The reference density the nominal cursor size is authored at:
/// 24 px at 96 DPI is a ~6.4 mm arrow. An output denser than
/// this needs a proportionally larger cursor to keep the same
/// physical size; a coarser one (an 86" 4K TV is ~51 DPI) keeps
/// the nominal size — shrinking it to true physical size would
/// make it a 13 px speck at viewing distance.
pub const CURSOR_REFERENCE_DPI: f64 = 96.0;

/// The effective cursor scale for one output: the factor the
/// nominal cursor size is multiplied by to get its physical
/// (framebuffer) size on that output, so the cursor keeps a
/// consistent physical/relative size across displays instead of
/// being authored once for the primary and wrong everywhere else.
///
/// The factor is the largest of:
/// - the output scale itself (the pre-existing behaviour: a
///   scale-2 output already doubles the cursor via Smithay's
///   `physical_size(scale)` — never shrink below that);
/// - the DPI factor `dpi / 96` from the connector's physical
///   size, so a HiDPI panel running at scale 1 (the GF65's
///   ~141 DPI internal display) gets a physically consistent
///   cursor instead of a 4.3 mm one;
/// - the resolution factor `short_side / 1080`, capped at 2, so
///   a 4K TV in extend (3840x2160 at scale 1, where the nominal
///   cursor is half its relative size on the 1080p primary)
///   draws the cursor at the same fraction of the screen.
///
/// Clamped to [1, 3]: never smaller than nominal, never absurd
/// on a misreporting EDID. A missing physical size (0 mm) is
/// treated as exactly the reference DPI — the same fallback
/// `create_output_with` advertises — so unknown displays keep
/// the nominal cursor. Pure; unit-tested below.
pub fn cursor_scale_for_output(
    output_scale: f64,
    mode_size: (i32, i32),
    physical_mm: (i32, i32),
) -> f64 {
    let output_scale = if output_scale.is_finite() && output_scale > 0.0 {
        output_scale
    } else {
        1.0
    };
    let dpi_factor = if physical_mm.0 > 0 && mode_size.0 > 0 {
        let dpi = f64::from(mode_size.0) / (f64::from(physical_mm.0) / 25.4);
        dpi / CURSOR_REFERENCE_DPI
    } else {
        1.0
    };
    let short_side = mode_size.0.min(mode_size.1).max(0);
    let resolution_factor = (f64::from(short_side) / 1080.0).clamp(1.0, 2.0);
    output_scale
        .max(dpi_factor)
        .max(resolution_factor)
        .clamp(1.0, 3.0)
}

/// [`cursor_scale_for_output`] for a live wl output: mode size
/// and physical size from the output itself. No mode (not yet
/// claimed) keeps the output scale.
pub fn effective_cursor_scale(output: &Output, output_scale: f64) -> f64 {
    let mode_size = output
        .current_mode()
        .map(|mode| (mode.size.w, mode.size.h))
        .unwrap_or((0, 0));
    let physical = output.physical_properties().size;
    cursor_scale_for_output(output_scale, mode_size, (physical.w, physical.h))
}

/// The logical size to hand Smithay for a cursor of `nominal`
/// size on an output with the given scales: Smithay multiplies
/// the logical size by `output_scale` for the framebuffer, so
/// the logical size carries the remaining
/// `effective / output_scale` ratio (always >= 1 — see
/// [`cursor_scale_for_output`]). Rounded, minimum 1 px.
pub fn cursor_logical_size(
    nominal: (i32, i32),
    effective_scale: f64,
    output_scale: f64,
) -> (i32, i32) {
    let ratio = cursor_size_ratio(effective_scale, output_scale);
    (
        ((f64::from(nominal.0) * ratio).round() as i32).max(1),
        ((f64::from(nominal.1) * ratio).round() as i32).max(1),
    )
}

/// The hotspot scaled by the same ratio as the size, so the tip
/// stays on the pointer when the cursor grows.
pub fn cursor_scaled_hotspot(
    hotspot: (i32, i32),
    effective_scale: f64,
    output_scale: f64,
) -> (f64, f64) {
    let ratio = cursor_size_ratio(effective_scale, output_scale);
    (f64::from(hotspot.0) * ratio, f64::from(hotspot.1) * ratio)
}

fn cursor_size_ratio(effective_scale: f64, output_scale: f64) -> f64 {
    let output_scale = if output_scale.is_finite() && output_scale > 0.0 {
        output_scale
    } else {
        1.0
    };
    let effective_scale = if effective_scale.is_finite() && effective_scale > 0.0 {
        effective_scale
    } else {
        output_scale
    };
    (effective_scale / output_scale).max(1.0)
}

/// One decoded XCursor image: the first frame at the nominal size.
/// Animated files (`wait`, `progress`) carry hundreds of frames; only
/// the first is decoded — the cursor is a still image, and decoding
/// the rest would cost megabytes for frames that are never shown.
pub struct ParsedCursor {
    /// Raw pixel bytes, `[B, G, R, A]` per pixel (see
    /// [`XCURSOR_IMAGE_HEADER_SIZE`]).
    pub pixels: Vec<u8>,
    pub width: i32,
    pub height: i32,
    /// The hotspot in image coordinates (the point that sits exactly
    /// on the pointer location).
    pub hotspot: (i32, i32),
}

fn u32_le(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
}

/// Parse an XCursor file (`man 3 Xcursor` layout, verified against
/// the real Adwaita files): 16-byte header (magic, header size,
/// version, table-of-contents count), then one 12-byte TOC entry per
/// image chunk (type, subtype = nominal size, file position), then
/// the image chunks. Returns the first image chunk whose subtype is
/// `nominal_size` — for animated files that is frame 0. `None` when
/// the file is malformed, truncated, or carries no frame at the
/// nominal size (the caller falls back to the built-in arrow).
pub fn parse_xcursor(data: &[u8], nominal_size: u32) -> Option<ParsedCursor> {
    if data.len() < 16 || u32_le(data, 0)? != XCURSOR_MAGIC {
        return None;
    }
    let toc_count = u32_le(data, 12)? as usize;
    if toc_count == 0 || toc_count > 1024 {
        return None;
    }
    let toc_bytes = 16usize.checked_add(toc_count.checked_mul(12)?)?;
    if toc_bytes > data.len() {
        return None;
    }
    for i in 0..toc_count {
        let entry = 16 + i * 12;
        let chunk_type = u32_le(data, entry)?;
        let subtype = u32_le(data, entry + 4)?;
        let position = u32_le(data, entry + 8)? as usize;
        if chunk_type != XCURSOR_IMAGE_CHUNK || subtype != nominal_size {
            continue;
        }
        // A malformed chunk is skipped, not fatal: a later chunk at
        // the same size (another animation frame) may still parse.
        if let Some(parsed) = parse_xcursor_image(data, position) {
            return Some(parsed);
        }
    }
    None
}

fn parse_xcursor_image(data: &[u8], position: usize) -> Option<ParsedCursor> {
    if data.len() < position + XCURSOR_IMAGE_HEADER_SIZE {
        return None;
    }
    if u32_le(data, position)? as usize != XCURSOR_IMAGE_HEADER_SIZE {
        return None;
    }
    let width = u32_le(data, position + 16)?;
    let height = u32_le(data, position + 20)?;
    let xhot = u32_le(data, position + 24)?;
    let yhot = u32_le(data, position + 28)?;
    if width == 0 || height == 0 || width > 256 || height > 256 {
        return None;
    }
    if xhot >= width || yhot >= height {
        return None;
    }
    let pixel_len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let pixels_start = position + XCURSOR_IMAGE_HEADER_SIZE;
    let pixels = data
        .get(pixels_start..pixels_start.checked_add(pixel_len)?)?
        .to_vec();
    Some(ParsedCursor {
        pixels,
        width: width as i32,
        height: height as i32,
        hotspot: (xhot as i32, yhot as i32),
    })
}

/// One themed cursor shape, ready to render: its buffer at its
/// native size, plus the hotspot the render path subtracts from the
/// pointer location (see `render.rs`, `default_cursor_element`).
pub struct ThemedCursor {
    pub buffer: MemoryRenderBuffer,
    pub hotspot: (i32, i32),
    pub size: (i32, i32),
}

impl ThemedCursor {
    fn from_parsed(parsed: ParsedCursor) -> Self {
        let size = (parsed.width, parsed.height);
        let buffer = MemoryRenderBuffer::from_slice(
            &parsed.pixels,
            Fourcc::Argb8888,
            Size::from(size),
            1,
            Transform::Normal,
            None,
        );
        Self {
            buffer,
            hotspot: parsed.hotspot,
            size,
        }
    }
}

/// Every [`CursorIcon`] variant, so the loader can load each shape
/// by name. `CursorIcon` has no iterator; this list is the
/// enumeration (checked against `cursor-icon` 1.2.0 — 36 variants),
/// and [`theme_name_for_icon`]'s exhaustive match is what proves the
/// mapping covers them all.
const ALL_ICONS: &[CursorIcon] = &[
    CursorIcon::Default,
    CursorIcon::ContextMenu,
    CursorIcon::Help,
    CursorIcon::Pointer,
    CursorIcon::Progress,
    CursorIcon::Wait,
    CursorIcon::Cell,
    CursorIcon::Crosshair,
    CursorIcon::Text,
    CursorIcon::VerticalText,
    CursorIcon::Alias,
    CursorIcon::Copy,
    CursorIcon::Move,
    CursorIcon::NoDrop,
    CursorIcon::NotAllowed,
    CursorIcon::Grab,
    CursorIcon::Grabbing,
    CursorIcon::EResize,
    CursorIcon::NResize,
    CursorIcon::NeResize,
    CursorIcon::NwResize,
    CursorIcon::SResize,
    CursorIcon::SeResize,
    CursorIcon::SwResize,
    CursorIcon::WResize,
    CursorIcon::EwResize,
    CursorIcon::NsResize,
    CursorIcon::NeswResize,
    CursorIcon::NwseResize,
    CursorIcon::ColResize,
    CursorIcon::RowResize,
    CursorIcon::AllScroll,
    CursorIcon::ZoomIn,
    CursorIcon::ZoomOut,
    CursorIcon::DndAsk,
    CursorIcon::AllResize,
];

/// The XCursor theme file name for a [`CursorIcon`]. Names are the
/// freedesktop names Adwaita ships: `left_ptr` is a symlink to the
/// `default` file, `xterm` is a symlink to `text`, `hand2` to
/// `pointer` — `std::fs::read` follows symlinks, so those resolve.
/// Shapes Adwaita does not ship (`dnd-ask`, and `all-resize`, which
/// is mapped to the `move` arrows instead) simply never load, and
/// the render path falls back to the themed arrow for them.
pub fn theme_name_for_icon(icon: CursorIcon) -> &'static str {
    match icon {
        CursorIcon::Default => "left_ptr",
        CursorIcon::ContextMenu => "context-menu",
        CursorIcon::Help => "help",
        CursorIcon::Pointer => "pointer",
        CursorIcon::Progress => "progress",
        CursorIcon::Wait => "wait",
        CursorIcon::Cell => "cell",
        CursorIcon::Crosshair => "crosshair",
        CursorIcon::Text => "text",
        CursorIcon::VerticalText => "vertical-text",
        CursorIcon::Alias => "alias",
        CursorIcon::Copy => "copy",
        CursorIcon::Move => "move",
        CursorIcon::NoDrop => "no-drop",
        CursorIcon::NotAllowed => "not-allowed",
        CursorIcon::Grab => "grab",
        CursorIcon::Grabbing => "grabbing",
        CursorIcon::EResize => "e-resize",
        CursorIcon::NResize => "n-resize",
        CursorIcon::NeResize => "ne-resize",
        CursorIcon::NwResize => "nw-resize",
        CursorIcon::SResize => "s-resize",
        CursorIcon::SeResize => "se-resize",
        CursorIcon::SwResize => "sw-resize",
        CursorIcon::WResize => "w-resize",
        CursorIcon::EwResize => "ew-resize",
        CursorIcon::NsResize => "ns-resize",
        CursorIcon::NeswResize => "nesw-resize",
        CursorIcon::NwseResize => "nwse-resize",
        CursorIcon::ColResize => "col-resize",
        CursorIcon::RowResize => "row-resize",
        CursorIcon::AllScroll => "all-scroll",
        CursorIcon::ZoomIn => "zoom-in",
        CursorIcon::ZoomOut => "zoom-out",
        CursorIcon::DndAsk => "dnd-ask",
        CursorIcon::AllResize => "move",
        // `CursorIcon` is `#[non_exhaustive]`: a future variant
        // falls back to the arrow, the same fallback the render
        // path applies when a shape file is missing.
        _ => "left_ptr",
    }
}

/// The cursor theme, loaded once at startup (see
/// [`CursorTheme::load`]). A shape that fails to load — missing file,
/// unparsable file, no frame at the nominal size — is simply absent
/// from `shapes`; the render path falls back per shape (themed arrow,
/// then the built-in arrow), never fatally.
pub struct CursorTheme {
    /// The theme name that was attempted (`Adwaita` unless
    /// `XCURSOR_THEME` said otherwise), even when nothing loaded —
    /// the startup `CURSOR THEME` marker names it either way.
    pub name: String,
    /// One entry per shape that loaded successfully.
    pub shapes: HashMap<CursorIcon, ThemedCursor>,
}

impl CursorTheme {
    /// Load the theme named by `XCURSOR_THEME` (default
    /// [`CURSOR_THEME_NAME`]) from the `XCURSOR_PATH` search path
    /// (default `$HOME/.icons`, then `/usr/share/icons`), at the
    /// nominal size named by `XCURSOR_SIZE` (default
    /// [`CURSOR_THEME_SIZE`]). Theme inheritance (`index.theme`
    /// `Inherits=`) is not followed: Adwaita ships every shape G5
    /// needs, and the fallback covers the rest. Never fails — a
    /// missing theme loads zero shapes and the built-in arrow is
    /// drawn instead.
    pub fn load() -> Self {
        let name = std::env::var("XCURSOR_THEME").unwrap_or_else(|_| CURSOR_THEME_NAME.to_string());
        let nominal_size = std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|size| (8..=128).contains(size))
            .unwrap_or(CURSOR_THEME_SIZE);
        let search_paths: Vec<PathBuf> = match std::env::var("XCURSOR_PATH") {
            Ok(paths) => std::env::split_paths(&paths).collect(),
            Err(_) => {
                let mut paths = Vec::new();
                if let Ok(home) = std::env::var("HOME") {
                    paths.push(PathBuf::from(home).join(".icons"));
                }
                paths.push(PathBuf::from("/usr/share/icons"));
                paths
            }
        };
        Self::load_from(&name, &search_paths, nominal_size)
    }

    /// Load the named theme from the given search paths at the given
    /// nominal size. Split out of [`CursorTheme::load`] so tests can
    /// load a hand-built theme from a temp dir without touching the
    /// process environment. The first search path holding a parsable
    /// file for a shape wins.
    pub fn load_from(name: &str, search_paths: &[PathBuf], nominal_size: u32) -> Self {
        let mut shapes = HashMap::new();
        for icon in ALL_ICONS {
            let theme_name = theme_name_for_icon(*icon);
            for dir in search_paths {
                let path = dir.join(name).join("cursors").join(theme_name);
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                let Some(parsed) = parse_xcursor(&bytes, nominal_size) else {
                    continue;
                };
                shapes.insert(*icon, ThemedCursor::from_parsed(parsed));
                break;
            }
        }
        Self {
            name: name.to_string(),
            shapes,
        }
    }

    /// The number of shapes that loaded (0 when the theme is absent
    /// — the startup marker reports it, and the render path falls
    /// back to the built-in arrow).
    pub fn loaded_shapes(&self) -> usize {
        self.shapes.len()
    }

    /// The themed cursor for a shape, if it loaded.
    pub fn buffer_for(&self, shape: CursorIcon) -> Option<&ThemedCursor> {
        self.shapes.get(&shape)
    }
}

/// The shape that is actually drawn this frame: the frame zone's
/// resize shape wins over a client-requested named shape (the zone
/// is under the pointer *now*; a stale client request must not
/// override it), and either beats nothing. Pure function, so the
/// render path can call it every frame — `cursor_image` does not
/// fire on motion between frame zones, so the selection cannot live
/// there (see NOTES.md §2a).
pub fn effective_shape(frame: Option<CursorIcon>, named: Option<CursorIcon>) -> Option<CursorIcon> {
    frame.or(named)
}

/// The themed cursor to draw for the effective shape: the effective
/// shape's buffer when it loaded, else the themed arrow, else `None`
/// (the caller draws the built-in arrow). Pure function, unit-tested
/// below.
pub fn resolve_themed_cursor(
    theme: &CursorTheme,
    frame: Option<CursorIcon>,
    named: Option<CursorIcon>,
) -> Option<&ThemedCursor> {
    effective_shape(frame, named)
        .and_then(|shape| theme.buffer_for(shape))
        .or_else(|| theme.buffer_for(CursorIcon::Default))
}

/// The default icon path of a theme directory, for tests: the
/// `cursors` dir of `name` under `dir`.
#[cfg(test)]
fn theme_cursors_dir(dir: &PathBuf, name: &str) -> PathBuf {
    dir.join(name).join("cursors")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_is_16x16_argb() {
        let pixels = default_cursor_pixels();
        assert_eq!(pixels.len(), 16 * 16 * 4);
    }

    #[test]
    fn cursor_tip_is_white_and_far_corner_is_transparent() {
        let pixels = default_cursor_pixels();
        let at = |x: i32, y: i32| -> [u8; 4] {
            let offset = ((y * CURSOR_SIZE + x) * 4) as usize;
            pixels[offset..offset + 4].try_into().unwrap()
        };
        // Tip of the arrow (hotspot): white, opaque.
        assert_eq!(at(0, 0), [255, 255, 255, 255]);
        // Inside the head: white.
        assert_eq!(at(2, 4), [255, 255, 255, 255]);
        // Just outside the head's edge: the black outline.
        assert_eq!(at(1, 0), [0, 0, 0, 255]);
        // Far corner: transparent.
        assert_eq!(at(15, 15), [0, 0, 0, 0]);
        // Tail pixel: white.
        assert_eq!(at(6, 10), [255, 255, 255, 255]);
    }

    /// Build a minimal valid XCursor file: one TOC entry per chunk,
    /// each chunk `(subtype, hotspot, pixels)` with `width == height
    /// == subtype` (square frames, as the real files are). Layout
    /// mirrors the real Adwaita files (see `parse_xcursor`).
    fn xcursor_bytes(chunks: &[(u32, (u32, u32), Vec<u8>)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&XCURSOR_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        bytes.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        // TOC entries first, then the chunks in order.
        let mut position = 16 + chunks.len() * 12;
        for (subtype, _, pixels) in chunks {
            bytes.extend_from_slice(&XCURSOR_IMAGE_CHUNK.to_le_bytes());
            bytes.extend_from_slice(&subtype.to_le_bytes());
            bytes.extend_from_slice(&(position as u32).to_le_bytes());
            position += XCURSOR_IMAGE_HEADER_SIZE + pixels.len();
        }
        for (subtype, hotspot, pixels) in chunks {
            let size = *subtype;
            bytes.extend_from_slice(&(XCURSOR_IMAGE_HEADER_SIZE as u32).to_le_bytes());
            bytes.extend_from_slice(&XCURSOR_IMAGE_CHUNK.to_le_bytes());
            bytes.extend_from_slice(&subtype.to_le_bytes());
            bytes.extend_from_slice(&1u32.to_le_bytes());
            bytes.extend_from_slice(&size.to_le_bytes());
            bytes.extend_from_slice(&size.to_le_bytes());
            bytes.extend_from_slice(&hotspot.0.to_le_bytes());
            bytes.extend_from_slice(&hotspot.1.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(pixels);
        }
        bytes
    }

    /// A solid `size`x`size` frame of one ARGB colour, as raw bytes.
    fn solid_frame(size: u32, argb: [u8; 4]) -> Vec<u8> {
        // `argb` is [A, R, G, B]; the file stores each pixel as a
        // little-endian u32, i.e. bytes [B, G, R, A] — the same order
        // `Fourcc::Argb8888` expects in memory.
        let pixel = [argb[3], argb[2], argb[1], argb[0]];
        pixel.repeat((size * size) as usize)
    }

    #[test]
    fn parser_reads_first_frame_at_nominal_size() {
        let pixels = solid_frame(2, [255, 255, 0, 0]);
        let bytes = xcursor_bytes(&[(2, (1, 0), pixels.clone())]);
        let parsed = parse_xcursor(&bytes, 2).expect("valid 2px file parses");
        assert_eq!(parsed.width, 2);
        assert_eq!(parsed.height, 2);
        assert_eq!(parsed.hotspot, (1, 0));
        assert_eq!(parsed.pixels, pixels);
    }

    #[test]
    fn parser_takes_first_frame_of_animated_file() {
        // `wait` carries 300 frames at one size: the first wins.
        let first = solid_frame(2, [255, 255, 0, 0]);
        let second = solid_frame(2, [255, 0, 255, 0]);
        let bytes = xcursor_bytes(&[(2, (0, 0), first.clone()), (2, (1, 1), second)]);
        let parsed = parse_xcursor(&bytes, 2).expect("animated file parses");
        assert_eq!(parsed.pixels, first);
        assert_eq!(parsed.hotspot, (0, 0));
    }

    #[test]
    fn parser_rejects_bad_magic_truncated_and_wrong_size() {
        let good = xcursor_bytes(&[(2, (0, 0), solid_frame(2, [255, 0, 0, 0]))]);
        assert!(parse_xcursor(&good, 2).is_some());
        // Wrong magic.
        let mut bad_magic = good.clone();
        bad_magic[0] = 0;
        assert!(parse_xcursor(&bad_magic, 2).is_none());
        // Truncated mid-pixels.
        assert!(parse_xcursor(&good[..good.len() - 4], 2).is_none());
        // Empty.
        assert!(parse_xcursor(&[], 2).is_none());
        // No frame at the nominal size (only a 4px frame, asked for 2).
        let other_size = xcursor_bytes(&[(4, (0, 0), solid_frame(4, [255, 0, 0, 0]))]);
        assert!(parse_xcursor(&other_size, 2).is_none());
        assert!(parse_xcursor(&other_size, 4).is_some());
    }

    #[test]
    fn theme_name_mapping_covers_the_core_shapes() {
        assert_eq!(theme_name_for_icon(CursorIcon::Default), "left_ptr");
        assert_eq!(theme_name_for_icon(CursorIcon::Text), "text");
        assert_eq!(theme_name_for_icon(CursorIcon::Crosshair), "crosshair");
        assert_eq!(theme_name_for_icon(CursorIcon::Pointer), "pointer");
        assert_eq!(theme_name_for_icon(CursorIcon::NsResize), "ns-resize");
        assert_eq!(theme_name_for_icon(CursorIcon::EwResize), "ew-resize");
        assert_eq!(theme_name_for_icon(CursorIcon::NwseResize), "nwse-resize");
        assert_eq!(theme_name_for_icon(CursorIcon::NeswResize), "nesw-resize");
        assert_eq!(theme_name_for_icon(CursorIcon::Move), "move");
        assert_eq!(theme_name_for_icon(CursorIcon::Wait), "wait");
    }

    #[test]
    fn all_icons_map_to_a_theme_name_without_duplicates() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for icon in ALL_ICONS {
            assert!(!theme_name_for_icon(*icon).is_empty());
            assert!(seen.insert(*icon), "duplicate icon in ALL_ICONS: {icon:?}");
        }
        assert_eq!(
            seen.len(),
            36,
            "ALL_ICONS must list every CursorIcon variant"
        );
    }

    #[test]
    fn effective_shape_prefers_frame_over_named() {
        assert_eq!(
            effective_shape(Some(CursorIcon::EwResize), Some(CursorIcon::Text)),
            Some(CursorIcon::EwResize)
        );
        assert_eq!(
            effective_shape(None, Some(CursorIcon::Text)),
            Some(CursorIcon::Text)
        );
        assert_eq!(effective_shape(None, None), None);
        assert_eq!(
            effective_shape(Some(CursorIcon::NsResize), None),
            Some(CursorIcon::NsResize)
        );
    }

    /// A hand-built theme dir: `Adwaita/cursors/default` (a real
    /// XCursor file), `left_ptr` a symlink to it, `text` a second
    /// file with a different hotspot, and no `pointer` file at all.
    fn write_test_theme(root: &PathBuf) {
        let cursors = theme_cursors_dir(root, "Adwaita");
        std::fs::create_dir_all(&cursors).unwrap();
        let arrow = xcursor_bytes(&[(4, (1, 0), solid_frame(4, [255, 255, 255, 255]))]);
        std::fs::write(cursors.join("default"), &arrow).unwrap();
        std::os::unix::fs::symlink("default", cursors.join("left_ptr")).unwrap();
        let text = xcursor_bytes(&[(4, (2, 2), solid_frame(4, [255, 0, 0, 0]))]);
        std::fs::write(cursors.join("text"), &text).unwrap();
    }

    #[test]
    fn loader_reads_theme_incl_symlinks_and_falls_back_per_shape() {
        let root =
            std::env::temp_dir().join(format!("genesis-g5-cursor-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write_test_theme(&root);
        let theme = CursorTheme::load_from("Adwaita", &[root.clone()], 4);
        // `left_ptr` resolves through the symlink to `default`.
        let arrow = theme
            .buffer_for(CursorIcon::Default)
            .expect("arrow loads through the left_ptr symlink");
        assert_eq!(arrow.hotspot, (1, 0));
        assert_eq!(arrow.size, (4, 4));
        let text = theme.buffer_for(CursorIcon::Text).expect("text loads");
        assert_eq!(text.hotspot, (2, 2));
        // No `pointer` file: that shape is absent (per-shape
        // fallback), while the theme itself still counts as loaded.
        assert!(theme.buffer_for(CursorIcon::Pointer).is_none());
        assert_eq!(theme.loaded_shapes(), 2);
        assert_eq!(theme.name, "Adwaita");
        // The effective-shape resolution falls back to the themed
        // arrow for the missing shape, and to the shape itself when
        // it loaded.
        let resolved = resolve_themed_cursor(&theme, None, Some(CursorIcon::Pointer))
            .expect("missing shape resolves to the themed arrow");
        assert_eq!(resolved.hotspot, (1, 0));
        let resolved = resolve_themed_cursor(&theme, None, Some(CursorIcon::Text))
            .expect("loaded shape resolves to itself");
        assert_eq!(resolved.hotspot, (2, 2));
        // Frame shape wins over the named shape in resolution too.
        let resolved =
            resolve_themed_cursor(&theme, Some(CursorIcon::Text), Some(CursorIcon::Pointer))
                .expect("frame shape resolves");
        assert_eq!(resolved.hotspot, (2, 2));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn loader_with_missing_theme_loads_nothing() {
        let root = std::env::temp_dir().join(format!(
            "genesis-g5-cursor-test-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let theme = CursorTheme::load_from("Adwaita", &[root.clone()], 4);
        assert_eq!(theme.loaded_shapes(), 0);
        assert!(resolve_themed_cursor(&theme, None, Some(CursorIcon::Text)).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_scale_keeps_nominal_on_reference_display() {
        // 1920x1080 at exactly 96 DPI (508x286 mm), scale 1: the
        // nominal cursor, unchanged.
        assert_eq!(cursor_scale_for_output(1.0, (1920, 1080), (508, 286)), 1.0);
        // Unknown physical size: reference-DPI fallback.
        assert_eq!(cursor_scale_for_output(1.0, (1920, 1080), (0, 0)), 1.0);
        assert_eq!(cursor_scale_for_output(1.0, (0, 0), (0, 0)), 1.0);
    }

    #[test]
    fn cursor_scale_doubles_on_4k_tv_in_extend() {
        // 86" 4K TV: 3840x2160, ~1905x1072 mm (~51 DPI), scale 1.
        // The resolution factor doubles the cursor so it keeps
        // its relative size vs the 1080p primary instead of
        // shrinking to half.
        assert_eq!(
            cursor_scale_for_output(1.0, (3840, 2160), (1905, 1072)),
            2.0
        );
        // The same TV already at scale 2: no double-counting.
        assert_eq!(
            cursor_scale_for_output(2.0, (3840, 2160), (1905, 1072)),
            2.0
        );
    }

    #[test]
    fn cursor_scale_follows_dpi_on_hidpi_panel() {
        // GF65-class internal panel: 1920x1080 on ~344 mm wide
        // (~142 DPI) at scale 1 — the cursor grows to keep its
        // physical size instead of shrinking to ~4.3 mm.
        let scale = cursor_scale_for_output(1.0, (1920, 1080), (344, 194));
        assert!((scale - 1.475).abs() < 0.01, "scale={scale}");
        // A 27" 4K monitor at scale 2: the output scale already
        // covers the DPI — the cursor stays exactly doubled.
        assert_eq!(cursor_scale_for_output(2.0, (3840, 2160), (597, 336)), 2.0);
    }

    #[test]
    fn cursor_scale_is_clamped_and_sanitized() {
        // A misreporting EDID (tiny mm) cannot blow the cursor up
        // past 3x; a bad scale is treated as 1.
        assert_eq!(cursor_scale_for_output(1.0, (1920, 1080), (10, 6)), 3.0);
        assert_eq!(cursor_scale_for_output(0.0, (1920, 1080), (508, 286)), 1.0);
        assert_eq!(
            cursor_scale_for_output(f64::NAN, (1920, 1080), (508, 286)),
            1.0
        );
        // Portrait output: the short side drives the resolution
        // factor, so a rotated 1080p panel is not "4K".
        assert_eq!(cursor_scale_for_output(1.0, (1080, 1920), (286, 508)), 1.0);
    }

    #[test]
    fn cursor_logical_size_and_hotspot_carry_the_ratio() {
        // TV in extend: effective 2 at output scale 1 — the
        // logical size doubles (Smithay then presents 48 physical
        // px), and the hotspot doubles with it.
        assert_eq!(cursor_logical_size((24, 24), 2.0, 1.0), (48, 48));
        assert_eq!(cursor_scaled_hotspot((3, 1), 2.0, 1.0), (6.0, 2.0));
        // Scale-2 output: effective == output scale, logical size
        // is nominal (Smithay's physical_size doubles it).
        assert_eq!(cursor_logical_size((24, 24), 2.0, 2.0), (24, 24));
        assert_eq!(cursor_scaled_hotspot((3, 1), 2.0, 2.0), (3.0, 1.0));
        // Never below nominal, never below 1 px.
        assert_eq!(cursor_logical_size((24, 24), 1.0, 2.0), (24, 24));
        assert_eq!(cursor_logical_size((0, 0), 2.0, 1.0), (1, 1));
    }
}
