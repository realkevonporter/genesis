// SPDX-License-Identifier: GPL-3.0-or-later
//! Frame title-bar icons (SCOPE.md §5 D1(a)).
//!
//! The icon channel rides the same app identity as G2's color map
//! (`frame::app_frame_color`): the client's `xdg_toplevel` app id,
//! `sevyn.` prefix stripped. The icon is a file in the image —
//! `/usr/share/sevyn/shell/icons/title/<bare-app-id>.png`, the 20x20
//! glyph-only variant SevynOS stages into the Genesis image
//! (`build-genesis-image.sh`, built by `v2/shell/icons/build_icons.py`;
//! the 16 stock icons are build-failed if missing). The client sends
//! nothing new for its icon: the app id it already sets selects it.
//!
//! Decode uses the existing `png` crate (already a direct dependency,
//! used by `capture.rs`) — no new dependency. Icons load lazily per
//! app id on first frame need and are cached here; a missing,
//! undecodable, or odd-format file falls back to the monogram — the
//! first letter of the display title, bold, in the glyph color,
//! centered in the 20px slot — the same fallback the dock uses for a
//! missing icon, so a missing asset is visible, never a blank hole.
//!
//! Test seam: `SEVYN_ICON_DIR` overrides the icon root (the `title/`
//! subdir is still appended), so the checks can stage a generated test
//! icon without touching `/usr/share` — the same pattern as G5's
//! `XCURSOR_PATH` override.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use crate::text::FrameText;

/// The icon's side length in logical pixels (manifest §3: 20px app
/// icon in the title bar).
pub const ICON_SIZE: i32 = 20;

/// The icon root in the image (see the module docs).
pub const ICON_DIR_DEFAULT: &str = "/usr/share/sevyn/shell/icons";

/// Where an icon's pixels came from — the marker and the frame cache
/// key both name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconSource {
    /// A `title/<app-id>.png` file decoded from the icon dir.
    File,
    /// The monogram fallback (no usable file for this app id).
    Monogram,
}

/// One 20x20 RGBA icon, normalized at load time: file icons are
/// resampled to 20x20 if they arrive at another size; the monogram is
/// rendered at 20x20. `pixels` is straight-alpha RGBA, row-major.
#[derive(Debug, Clone)]
pub struct Icon {
    pub pixels: Vec<u8>,
    pub source: IconSource,
}

impl Icon {
    /// A small FNV-1a hash of the pixels, for the frame cache key
    /// (`frame::FrameKey`): two windows with the same title but
    /// different icons must not share a cached buffer.
    pub fn hash(&self) -> u64 {
        let mut hash: u64 = 0xcbf29ce484222325;
        for &byte in &self.pixels {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash
    }
}

/// The per-app icon cache, held on the state (`GenesisState::icon_cache`).
/// File icons are keyed by bare app id; monograms by their letter, so
/// a title change that changes the first letter re-renders.
pub struct IconCache {
    icons: HashMap<String, Icon>,
}

impl IconCache {
    pub fn new() -> Self {
        Self {
            icons: HashMap::new(),
        }
    }

    /// The icon root: `$SEVYN_ICON_DIR` when set (the checks' seam),
    /// else the image path.
    pub fn icon_root() -> PathBuf {
        Self::icon_root_from(std::env::var("SEVYN_ICON_DIR").ok().as_deref())
    }

    /// The root resolution as a pure function, so the tests can pin
    /// the precedence without touching the process environment.
    fn icon_root_from(var: Option<&str>) -> PathBuf {
        match var {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => PathBuf::from(ICON_DIR_DEFAULT),
        }
    }

    /// The icon for an app id: the `title/<bare>.png` file when it
    /// decodes, else the monogram for the display title's first
    /// letter. The result is cached and returned by value (a 1600
    /// byte clone) so no borrow of the state is held across the frame
    /// buffer insert.
    pub fn icon_for(&mut self, app_id: &str, display_title: &str, text: &FrameText) -> Icon {
        let root = Self::icon_root();
        self.icon_for_root(app_id, display_title, text, &root)
    }

    /// `icon_for` against an explicit root (the tests' entry point —
    /// no environment involved).
    fn icon_for_root(
        &mut self,
        app_id: &str,
        display_title: &str,
        text: &FrameText,
        root: &Path,
    ) -> Icon {
        let bare = app_id.strip_prefix("sevyn.").unwrap_or(app_id);
        if let Some(icon) = self.icons.get(bare) {
            return icon.clone();
        }
        if let Some(pixels) = load_icon_file(&root.join("title").join(format!("{bare}.png"))) {
            let icon = Icon {
                pixels,
                source: IconSource::File,
            };
            self.icons.insert(bare.to_string(), icon.clone());
            return icon;
        }
        let letter = display_title.chars().next().unwrap_or('S');
        let key = format!("monogram:{letter}");
        if let Some(icon) = self.icons.get(&key) {
            return icon.clone();
        }
        let icon = Icon {
            pixels: render_monogram(letter, text),
            source: IconSource::Monogram,
        };
        self.icons.insert(key, icon.clone());
        icon
    }
}

/// Decode a title icon PNG to normalized 20x20 straight-alpha RGBA.
/// Only 8-bit RGB/RGBA is accepted — the `title/` icons are generated
/// as RGBA8 by `build_icons.py`, so anything else is a broken asset
/// and falls back to the monogram rather than rendering wrong.
/// A non-20x20 image is resampled to 20x20 (nearest neighbor).
fn load_icon_file(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let decoder = png::Decoder::new(BufReader::new(file));
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..frame.buffer_size()];
    let rgba: Vec<u8> = match frame.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for px in bytes.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        _ => return None,
    };
    if width == ICON_SIZE as u32 && height == ICON_SIZE as u32 {
        return Some(rgba);
    }
    // Nearest-neighbor resample to the 20x20 slot.
    let mut out = vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize];
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let sx = (x * width as i32 / ICON_SIZE) as usize;
            let sy = (y * height as i32 / ICON_SIZE) as usize;
            let src = (sy * width as usize + sx) * 4;
            let dst = ((y * ICON_SIZE + x) * 4) as usize;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    Some(out)
}

/// Render the monogram fallback: the letter in the title font, white,
/// centered in a transparent 20x20 RGBA buffer. When the font itself
/// is unavailable (a bad commit — see `text.rs`), the slot is a solid
/// white 20x20 block: still visible, never a blank hole, and the
/// `FRAME TEXT font=missing` marker says why.
fn render_monogram(letter: char, text: &FrameText) -> Vec<u8> {
    let mut pixels = vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize];
    let Some((metrics, bitmap)) = text.rasterize(letter, 16.0) else {
        // No font at all: a solid block (see the docs above).
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        return pixels;
    };
    if metrics.width == 0 || metrics.height == 0 {
        return pixels;
    }
    // Center the ink in the slot: the bitmap's left edge is `xmin`
    // right of the pen and its bottom edge `ymin` above the baseline.
    let pen_x = (ICON_SIZE as f32 - metrics.width as f32) / 2.0 - metrics.xmin as f32;
    let baseline = (ICON_SIZE as f32 + metrics.height as f32) / 2.0 + metrics.ymin as f32;
    let dst_x0 = pen_x.floor() as i32;
    let dst_y0 = baseline.round() as i32 - metrics.ymin - metrics.height as i32;
    for row in 0..metrics.height as i32 {
        let y = dst_y0 + row;
        if !(0..ICON_SIZE).contains(&y) {
            continue;
        }
        for col in 0..metrics.width as i32 {
            let x = dst_x0 + col;
            if !(0..ICON_SIZE).contains(&x) {
                continue;
            }
            let coverage = bitmap[(row as usize) * metrics.width + col as usize];
            if coverage == 0 {
                continue;
            }
            let off = ((y * ICON_SIZE + x) * 4) as usize;
            pixels[off] = 255;
            pixels[off + 1] = 255;
            pixels[off + 2] = 255;
            pixels[off + 3] = coverage;
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::FrameText;

    fn write_test_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
        let file = File::create(path).unwrap();
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
    }

    #[test]
    fn icon_root_prefers_the_test_seam() {
        assert_eq!(
            IconCache::icon_root_from(Some("/tmp/d1a-test-icons")),
            PathBuf::from("/tmp/d1a-test-icons")
        );
        assert_eq!(
            IconCache::icon_root_from(Some("")),
            PathBuf::from(ICON_DIR_DEFAULT)
        );
        assert_eq!(
            IconCache::icon_root_from(None),
            PathBuf::from(ICON_DIR_DEFAULT)
        );
    }

    #[test]
    fn file_icon_loads_and_monogram_falls_back() {
        let dir = std::env::temp_dir().join("d1a-icon-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("title")).unwrap();
        // A 20x20 magenta field with a white center pixel.
        let mut rgba = vec![0u8; 20 * 20 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 0, 255, 255]);
        }
        let center = (10 * 20 + 10) * 4;
        rgba[center..center + 4].copy_from_slice(&[255, 255, 255, 255]);
        write_test_png(&dir.join("title").join("terminal.png"), 20, 20, &rgba);
        let text = FrameText::load();
        let mut cache = IconCache::new();
        let icon = cache.icon_for_root("terminal", "Terminal", &text, &dir);
        assert_eq!(icon.source, IconSource::File);
        assert_eq!(icon.pixels.len(), 20 * 20 * 4);
        assert_eq!(&icon.pixels[0..4], &[255, 0, 255, 255]);
        assert_eq!(&icon.pixels[center..center + 4], &[255, 255, 255, 255]);
        // The sevyn. prefix strips before lookup.
        let icon2 = cache.icon_for_root("sevyn.terminal", "Terminal", &text, &dir);
        assert_eq!(icon2.source, IconSource::File);
        assert_eq!(icon2.hash(), icon.hash());
        // No file for this app id: the monogram — white letter pixels
        // on transparent, never blank.
        let mono = cache.icon_for_root("no-such-app", "Terminal", &text, &dir);
        assert_eq!(mono.source, IconSource::Monogram);
        assert!(mono.pixels.as_chunks::<4>().0.iter().any(|px| px[3] > 0));
        assert!(mono.pixels.as_chunks::<4>().0.iter().any(|px| px[3] == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn odd_sized_and_rgb_icons_normalize() {
        let dir = std::env::temp_dir().join("d1a-icon-test2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("title")).unwrap();
        // 40x40 RGB (no alpha): top-left quadrant red, rest green.
        let mut rgb = vec![0u8; 40 * 40 * 3];
        for y in 0..40 {
            for x in 0..40 {
                let off = (y * 40 + x) * 3;
                if x < 20 && y < 20 {
                    rgb[off..off + 3].copy_from_slice(&[255, 0, 0]);
                } else {
                    rgb[off..off + 3].copy_from_slice(&[0, 255, 0]);
                }
            }
        }
        let file = File::create(dir.join("title").join("big.png")).unwrap();
        let mut encoder = png::Encoder::new(file, 40, 40);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&rgb)
            .unwrap();
        let text = FrameText::load();
        let mut cache = IconCache::new();
        let icon = cache.icon_for_root("big", "Big", &text, &dir);
        assert_eq!(icon.source, IconSource::File);
        assert_eq!(icon.pixels.len(), 20 * 20 * 4);
        assert_eq!(&icon.pixels[0..4], &[255, 0, 0, 255]);
        assert_eq!(
            &icon.pixels[(19 * 20 + 19) * 4..(19 * 20 + 19) * 4 + 4],
            &[0, 255, 0, 255]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
