// SPDX-License-Identifier: GPL-3.0-or-later
//! Server-side window frames (SCOPE.md §1 G2, manifest §3, D2(a)).
//!
//! Every toplevel renders with a compositor-drawn frame: a 40px title
//! bar in the window's app color, a 1px edge ring (D5(a), the dock's
//! `#ffffff14` hairline), radius-10 outer corners, and the three
//! window buttons (minimize —, maximize ▢, close ✕) as geometry at
//! the right end. Title text + app icon are NOT here — that is the
//! D1(a) follow-up piece (the title bar is fill + buttons for now).
//!
//! How it is drawn. The frame is a [`MemoryRenderBuffer`] rasterized
//! on the CPU once per frame state and cached on the state (see
//! [`CachedFrameBuffer`]): the raster is a full rounded-rect fill of
//! the app color over the whole frame rect, with the 1px ring along
//! its outline and the button glyphs in the title bar. It is inserted
//! into the element list immediately AFTER its window's root element
//! — below the client surface in draw order (first in the list is
//! topmost), above everything below the window — and popups stay
//! above it (separate draw call in the nested backend, overlay planes
//! on DRM). The fill must sit below the client: it is opaque over
//! the whole frame rect, so above the client it would cover the
//! content. Below the client it shows exactly where the client does
//! not — the title bar, the ring, and the corner gaps the client's
//! own rounding leaves (see below).
//!
//! Why the client keeps its rounding. The frame owns the outer
//! radius, but the frame's 1px ring does NOT cover the client
//! surface's bottom corners: they poke ~2.7px past the frame's
//! radius-10 arc (the client sits 1px inside the frame on every
//! side). Per the G2 build detail the client element therefore keeps
//! its rounding — `RoundedCornersElement` is unchanged, and its
//! rounded corners show the frame's fill behind them (the title bar
//! wraps the content's rounded top corners; the bottom gap reads as
//! frame). Retiring it would leave square client pixels sticking out
//! past the frame's rounded outline. The Pixman fallback never sees
//! a frame element and renders square, as today (see `rounded.rs`).
//!
//! Per-app color (D2(a)). The color channel is an app-id → color map
//! in Genesis, keyed by the client's `xdg_toplevel` app id — the
//! registry id the host launches with (`--app <id>`, the same id
//! `appd` registers the `--color` under). The values are the stock
//! apps' registry colors, the same ones the host paints its title bar
//! with today, so the checks keep matching per-app header colors.
//! Unknown app ids (including the harness's `sevyn.*` ids after the
//! prefix is stripped) fall back to the neutral surface color.
//!
//! States. Active is the keyboard-focused window
//! (`keyboard_focus_id`); inactive windows dim their button glyphs
//! to secondary (manifest §3 — the title text dims with them in the
//! D1(a) piece; the fill and the ring stay, so per-app header colors
//! keep matching). Hover is derived at collect time from
//! `pointer_location` — the topmost window whose frame zone is
//! `Button` owns it — and pointer motion already requests a redraw
//! every move, so hover fills track the pointer. Pressed is tracked
//! by `input.rs` `pointer_button` on `GenesisState`
//! (`frame_button_pressed`): Smithay's `PointerHandle` exposes no
//! pressed-button query, so the press has to be recorded there — a
//! press over a frame button arms it, a release clears it, and the
//! fill shows only while the pointer still hovers that button. The
//! press/release hook also requests the redraw the fill needs, since
//! a button press on an already-focused window requests no redraw
//! on its own. Touch never arms the pressed fill (touch presses do
//! not go through `pointer_button`); G3's button actions are the
//! pointer path, and the touch path can arm it when it lands.
//! Fullscreen windows get no frame (fullscreen is a mode, not a
//! maximize — G4); normal and maximized windows do (a maximized
//! window's frame is correct once G4 configures content sizes;
//! before that the frame pokes above the work area, dev-only — no
//! pin carries G1–G2 yet).

use std::collections::HashMap;

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                Element, Id, Kind, RenderElement,
            },
            gles::{GlesError, GlesFrame, GlesRenderer},
        },
    },
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState,
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    rounded::CORNER_RADIUS_LOGICAL,
    server::{
        frame_zone_for_rect, FrameZone, GenesisState, FRAME_BORDER_WIDTH, FRAME_CONTROL_ZONE_WIDTH,
        FRAME_TITLE_BAR_HEIGHT,
    },
};

/// The neutral frame color for unknown app ids (manifest dark
/// `surface` / `elevated`).
pub const FRAME_DEFAULT_COLOR: [u8; 3] = [0x1F, 0x29, 0x37];

/// Button glyph color on the active window (manifest dark
/// `textPrimary`).
const GLYPH_ACTIVE: [u8; 3] = [0xFA, 0xFA, 0xFA];
/// Button glyph color on an inactive window (manifest dark
/// `textSecondary` — inactive dims title + controls to secondary).
const GLYPH_INACTIVE: [u8; 3] = [0xD1, 0xD5, 0xDB];
/// Button hover fill (manifest dark `hover` token).
const HOVER_FILL: [u8; 3] = [0x37, 0x41, 0x51];
/// Button pressed fill: the hover token darkened 25%. No pressed
/// token exists in the manifest; the hover token is the anchor.
const PRESSED_FILL: [u8; 3] = [0x29, 0x31, 0x3D];
/// The 1px edge ring (D5(a)): the dock's glass edge
/// (`DOCK_GLASS_EDGE`), the manifest dark `borderHairline`.
const RING_RGB: [u8; 3] = [0xFF, 0xFF, 0xFF];
const RING_ALPHA: f32 = 0x14 as f32 / 255.0;

/// Window button size (manifest token `window.controlSize`).
pub const BUTTON_SIZE: i32 = 28;
/// Window button corner radius (manifest token
/// `window.controlRadius`).
pub const BUTTON_RADIUS: i32 = 6;
/// Right padding of the button row (manifest token
/// `window.titleBarPadRight`).
pub const BUTTON_RIGHT_PAD: i32 = 12;
/// Glyph bounding box inside a button, in logical pixels (the host
/// renders — at 16px, ▢ at 14px, the close symbol at 16px).
const GLYPH_BOX: i32 = 12;
/// Glyph stroke width, in logical pixels.
const GLYPH_STROKE: i32 = 2;

/// The three window buttons, left to right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameButton {
    Minimize,
    Maximize,
    Close,
}

/// The frame's color for an app id (D2(a)): the stock apps' registry
/// colors — the same values the host paints its title bar with, so
/// the checks keep matching per-app header colors. A `sevyn.`
/// prefix (the harness's ids) is stripped before lookup; anything
/// else unknown falls back to the neutral frame color.
pub fn app_frame_color(app_id: &str) -> [u8; 3] {
    match app_id {
        "browser" => [0x0E, 0xA5, 0xE9],
        "calculator" => [0x8B, 0x5C, 0xF6],
        "calendar" => [0xEF, 0x44, 0x44],
        "camera" => [0x14, 0xB8, 0xA6],
        "files" => [0x3B, 0x82, 0xF6],
        "installer" => [0x25, 0x63, 0xEB],
        "messages" => [0x22, 0xC5, 0x5E],
        "music" => [0xEC, 0x48, 0x99],
        "notes" => [0xEA, 0xB3, 0x08],
        "photos" => [0xF5, 0x9E, 0x0B],
        "settings" => [0x6B, 0x72, 0x80],
        "store" => [0xF9, 0x73, 0x16],
        "terminal" => [0x11, 0x18, 0x27],
        "tokrah" => [0xE5, 0x2B, 0x42],
        "video-calls" => [0x7C, 0x3A, 0xED],
        "voice-calls" => [0x0D, 0x94, 0x88],
        _ => {
            if let Some(bare) = app_id.strip_prefix("sevyn.") {
                return app_frame_color(bare);
            }
            FRAME_DEFAULT_COLOR
        }
    }
}

/// The three button rects for a frame width (frame-relative,
/// logical pixels): minimize, maximize, close, left to right. The
/// host's layout, kept: adjacent 28px buttons at the right end of
/// the title bar inside the 12px right padding, vertically centered
/// in the 40px bar (6px padding top and bottom). G3 reuses these
/// rects for the button hit-test.
pub fn button_rects(frame_width: i32) -> [Rectangle<i32, Logical>; 3] {
    let y = FRAME_BORDER_WIDTH + (FRAME_TITLE_BAR_HEIGHT - BUTTON_SIZE) / 2;
    let close_x = frame_width - FRAME_BORDER_WIDTH - BUTTON_RIGHT_PAD - BUTTON_SIZE;
    // The buttons must sit inside the 100px control zone (G1's
    // `FrameZone::Button`).
    debug_assert!(close_x - 2 * BUTTON_SIZE >= frame_width - FRAME_CONTROL_ZONE_WIDTH);
    [
        Rectangle::new(
            Point::from((close_x - 2 * BUTTON_SIZE, y)),
            Size::from((BUTTON_SIZE, BUTTON_SIZE)),
        ),
        Rectangle::new(
            Point::from((close_x - BUTTON_SIZE, y)),
            Size::from((BUTTON_SIZE, BUTTON_SIZE)),
        ),
        Rectangle::new(
            Point::from((close_x, y)),
            Size::from((BUTTON_SIZE, BUTTON_SIZE)),
        ),
    ]
}

/// The button at a point in frame coordinates, if the point is on a
/// button. The caller checks the frame zone first (G1's
/// `FrameZone::Button` is the rightmost 100px of the title-bar band,
/// which contains these rects).
pub fn button_at(
    frame: Rectangle<i32, Logical>,
    point: Point<f64, Logical>,
) -> Option<FrameButton> {
    let local_x = point.x - frame.loc.x as f64;
    let local_y = point.y - frame.loc.y as f64;
    for (rect, button) in button_rects(frame.size.w).iter().zip([
        FrameButton::Minimize,
        FrameButton::Maximize,
        FrameButton::Close,
    ]) {
        if local_x >= rect.loc.x as f64
            && local_x < (rect.loc.x + rect.size.w) as f64
            && local_y >= rect.loc.y as f64
            && local_y < (rect.loc.y + rect.size.h) as f64
        {
            return Some(button);
        }
    }
    None
}

/// Everything one window's frame pixels depend on. The cached
/// buffer is rebuilt only when this key changes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FrameKey {
    size: (i32, i32),
    scale: i32,
    color: [u8; 3],
    active: bool,
    hover: Option<FrameButton>,
    pressed: Option<FrameButton>,
}

/// One window's rasterized frame buffer, cached on the state
/// (`GenesisState::frame_buffers`, keyed by registry id). The
/// texture import is cached per buffer by Smithay, so reusing the
/// buffer across frames uploads nothing.
pub struct CachedFrameBuffer {
    buffer: MemoryRenderBuffer,
    key: FrameKey,
}

/// One window's frame, as the collect sites need it.
struct FrameSpec {
    /// The window root element's id (the toplevel surface's
    /// Wayland-resource id) — the insertion match key.
    id: Id,
    /// The registry id — the cache key.
    record_id: u64,
    rect: Rectangle<i32, Logical>,
    color: [u8; 3],
    active: bool,
    hover: Option<FrameButton>,
    pressed: Option<FrameButton>,
}

/// The frame specs for every framed window this frame: mapped
/// toplevels with a committed buffer, except fullscreen (no frame).
/// The hovered/pressed button is computed once, for the topmost
/// window whose frame zone is `Button` under the pointer.
fn frame_specs(state: &GenesisState) -> Vec<FrameSpec> {
    let pointer = state.pointer_location;
    // The pressed button is tracked by `input.rs` `pointer_button`
    // (Smithay's `PointerHandle` exposes no pressed-button query):
    // a press over a frame button arms it, a release clears it. A
    // button only shows its pressed fill while the pointer is still
    // hovering it — press, drag off, and the fill lifts.
    let pressed = state.frame_button_pressed;
    // The topmost frame rect containing the pointer decides the
    // hover: a `Button` zone there hovers that button; any other zone
    // of that window (or its client area) means no button hovers —
    // lower windows are occluded by this window's frame.
    let mut hover: Option<(u64, FrameButton)> = None;
    for window in state.space.elements().rev() {
        let Some(rect) = state.frame_rect(window) else {
            continue;
        };
        let Some(zone) = frame_zone_for_rect(rect, pointer) else {
            continue;
        };
        if zone == FrameZone::Button {
            if let Some(button) = button_at(rect, pointer) {
                if let Some(record) = state
                    .registry
                    .records()
                    .iter()
                    .find(|record| record.window == *window)
                {
                    hover = Some((record.id, button));
                }
            }
        }
        break;
    }
    let mut specs = Vec::new();
    for record in state.registry.records() {
        if !record.has_buffer {
            continue;
        }
        let Some(rect) = state.frame_rect(&record.window) else {
            continue;
        };
        if rect.size.w <= 0 || rect.size.h <= 0 {
            continue;
        }
        // Fullscreen has no frame (G4's rule, applied here so the
        // frame never draws over a fullscreen client that fills the
        // output). Maximized windows keep their frame.
        let fullscreen = record
            .toplevel
            .with_pending_state(|pending| pending.states.contains(ToplevelState::Fullscreen));
        if fullscreen {
            continue;
        }
        let (button_hover, button_pressed) = match hover {
            Some((id, button)) if id == record.id => {
                let pressed = match pressed {
                    Some((pressed_id, pressed_button))
                        if pressed_id == id && pressed_button == button =>
                    {
                        Some(button)
                    }
                    _ => None,
                };
                (Some(button), pressed)
            }
            _ => (None, None),
        };
        specs.push(FrameSpec {
            id: Id::from_wayland_resource(record.wl_surface()),
            record_id: record.id,
            rect,
            color: app_frame_color(&record.app_id),
            active: state.keyboard_focus_id == Some(record.id),
            hover: button_hover,
            pressed: button_pressed,
        });
    }
    specs
}

/// The frame's opaque regions, in buffer pixels: the frame rect
/// minus the four corner squares (the radius-10 arc passes through
/// them, so they are only partly opaque — claiming them would hide
/// the wallpaper underneath the rounded corners from the damage
/// tracker). Three rects: top band, middle band, bottom band.
fn opaque_regions(size: Size<i32, Logical>, scale: i32) -> Vec<Rectangle<i32, Buffer>> {
    let r = CORNER_RADIUS_LOGICAL as i32 * scale;
    let w = size.w * scale;
    let h = size.h * scale;
    [
        Rectangle::new(Point::from((r, 0)), Size::from((w - 2 * r, r))),
        Rectangle::new(Point::from((0, r)), Size::from((w, h - 2 * r))),
        Rectangle::new(Point::from((r, h - r)), Size::from((w - 2 * r, r))),
    ]
    .into_iter()
    .filter(|rect| rect.size.w > 0 && rect.size.h > 0)
    .collect()
}

/// GLSL-style smoothstep on [0, 1].
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The signed distance to a rounded rect, in pixels — the same SDF
/// as the `RoundedCornersElement` shader (see `rounded.rs`).
fn rounded_rect_sdf(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let qx = (px - w * 0.5).abs() - (w * 0.5 - r);
    let qy = (py - h * 0.5).abs() - (h * 0.5 - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// AA coverage of a point in a rounded rect (1px edge fade).
fn rounded_rect_cov(px: f32, py: f32, rect: Rectangle<f32, Buffer>, r: f32) -> f32 {
    let d = rounded_rect_sdf(
        px - rect.loc.x,
        py - rect.loc.y,
        rect.size.w,
        rect.size.h,
        r,
    );
    1.0 - smoothstep(0.0, 1.0, d)
}

/// AA coverage of a point in an axis-aligned rect (1px edge fade).
fn rect_cov(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = (px - x0).min(x1 - px);
    let dy = (py - y0).min(y1 - py);
    (dx.min(dy) + 0.5).clamp(0.0, 1.0)
}

/// AA coverage of a button glyph at a point (buffer pixels). The
/// glyphs are geometry, as the scope requires: a horizontal bar for
/// minimize, a hollow square for maximize, two diagonal bars for
/// close — each in a 12-logical-px box centered in the button.
fn glyph_cov(button: FrameButton, px: f32, py: f32, rect: Rectangle<i32, Buffer>) -> f32 {
    let scale = rect.size.w as f32 / BUTTON_SIZE as f32;
    let cx = rect.loc.x as f32 + rect.size.w as f32 * 0.5;
    let cy = rect.loc.y as f32 + rect.size.h as f32 * 0.5;
    let g = GLYPH_BOX as f32 * scale * 0.5;
    let half_stroke = GLYPH_STROKE as f32 * scale * 0.5;
    match button {
        FrameButton::Minimize => {
            rect_cov(px, py, cx - g, cy - half_stroke, cx + g, cy + half_stroke)
        }
        FrameButton::Maximize => {
            let outer = rect_cov(px, py, cx - g, cy - g, cx + g, cy + g);
            let inner_g = g - GLYPH_STROKE as f32 * scale;
            let inner = rect_cov(
                px,
                py,
                cx - inner_g,
                cy - inner_g,
                cx + inner_g,
                cy + inner_g,
            );
            outer * (1.0 - inner)
        }
        FrameButton::Close => {
            let u = px - cx;
            let v = py - cy;
            let diag = |d: f32| (half_stroke - d + 0.5).clamp(0.0, 1.0);
            let strokes = diag((u - v).abs() / std::f32::consts::SQRT_2)
                .max(diag((u + v).abs() / std::f32::consts::SQRT_2));
            strokes * rect_cov(px, py, cx - g, cy - g, cx + g, cy + g)
        }
    }
}

/// Blend a foreground color over a background color at coverage
/// `a` (0..1). Colors are RGB triples.
fn blend(fg: [u8; 3], a: f32, bg: [u8; 3]) -> [u8; 3] {
    [
        (fg[0] as f32 * a + bg[0] as f32 * (1.0 - a)).round() as u8,
        (fg[1] as f32 * a + bg[1] as f32 * (1.0 - a)).round() as u8,
        (fg[2] as f32 * a + bg[2] as f32 * (1.0 - a)).round() as u8,
    ]
}

/// Rasterize one frame to ARGB8888 bytes (`[B, G, R, A]` per pixel,
/// the cursor's convention — see `cursor.rs`). The fill is the app
/// color over the whole rounded rect; the ring blends along the
/// outer 1-logical-px band; button hover/pressed fills and glyphs
/// paint over the title bar.
fn rasterize_frame(spec: &FrameSpec, scale: i32) -> Vec<u8> {
    let w = spec.rect.size.w * scale;
    let h = spec.rect.size.h * scale;
    let mut pixels = vec![0u8; (w * h * 4).max(0) as usize];
    if w <= 0 || h <= 0 {
        return pixels;
    }
    let radius = CORNER_RADIUS_LOGICAL * scale as f32;
    let ring_w = scale as f32;
    let buttons: [Rectangle<i32, Buffer>; 3] = button_rects(spec.rect.size.w).map(|rect| {
        Rectangle::new(
            Point::from((rect.loc.x * scale, rect.loc.y * scale)),
            Size::from((rect.size.w * scale, rect.size.h * scale)),
        )
    });
    let button_kinds = [
        FrameButton::Minimize,
        FrameButton::Maximize,
        FrameButton::Close,
    ];
    let glyph = if spec.active {
        GLYPH_ACTIVE
    } else {
        GLYPH_INACTIVE
    };
    // The three buttons are adjacent in one row: pixels outside
    // that row (expanded 1px for the AA falloff) skip the button
    // math entirely — the raster only runs on state changes, but
    // there is no reason to pay it for the whole window.
    let btn_x0 = buttons[0].loc.x as f32 - 1.0;
    let btn_x1 = (buttons[2].loc.x + buttons[2].size.w) as f32 + 1.0;
    let btn_y0 = buttons[0].loc.y as f32 - 1.0;
    let btn_y1 = (buttons[0].loc.y + buttons[0].size.h) as f32 + 1.0;
    // Fast path: the fill is flat everywhere except the perimeter
    // band (the rounded corners' AA fade and the ring along the
    // outer edge) and the button row. The SDF + smoothstep runs
    // only in that band — a 802x342 frame drops from ~30ms to
    // ~3ms in debug, which matters because the first framed render
    // sits on the client's presentation-feedback path (the
    // nested-check's immediate grep after READY gives it a ~200ms
    // window on a loaded runner; the flat raster ate most of it).
    // Interior pixels are the app color at full alpha, exactly as
    // the SDF computes them (cov 1, no ring) — the raster unit
    // tests assert the exact pixels, so any drift here fails them.
    let band = radius;
    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let (mut rgb, alpha) =
                if px < band || px >= w as f32 - band || py < band || py >= h as f32 - band {
                    let d = rounded_rect_sdf(px, py, w as f32, h as f32, radius);
                    let cov = 1.0 - smoothstep(0.0, 1.0, d);
                    if cov <= 0.0 {
                        continue;
                    }
                    let mut rgb = spec.color;
                    if d >= -ring_w {
                        rgb = blend(RING_RGB, RING_ALPHA, rgb);
                    }
                    (rgb, (cov * 255.0).round() as u8)
                } else {
                    (spec.color, 255)
                };
            if px >= btn_x0 && px < btn_x1 && py >= btn_y0 && py < btn_y1 {
                for (rect, button) in buttons.iter().zip(button_kinds) {
                    // The button's hover/pressed fill, if any.
                    let fill = if spec.pressed == Some(button) {
                        Some(PRESSED_FILL)
                    } else if spec.hover == Some(button) {
                        Some(HOVER_FILL)
                    } else {
                        None
                    };
                    if let Some(fill) = fill {
                        let bcov = rounded_rect_cov(
                            px,
                            py,
                            Rectangle::new(
                                Point::from((rect.loc.x as f32, rect.loc.y as f32)),
                                Size::from((rect.size.w as f32, rect.size.h as f32)),
                            ),
                            BUTTON_RADIUS as f32 * scale as f32,
                        );
                        if bcov > 0.0 {
                            rgb = blend(fill, bcov, rgb);
                        }
                    }
                    let gcov = glyph_cov(button, px, py, *rect);
                    if gcov > 0.0 {
                        rgb = blend(glyph, gcov, rgb);
                    }
                }
            }
            let off = ((y * w + x) * 4) as usize;
            pixels[off] = rgb[2];
            pixels[off + 1] = rgb[1];
            pixels[off + 2] = rgb[0];
            pixels[off + 3] = alpha;
        }
    }
    pixels
}

/// A window's frame element: a [`MemoryRenderBufferRenderElement`]
/// wrapper, GLES-only like [`crate::rounded::RoundedCornersElement`]
/// (the Pixman path never constructs one). The wrapper exists so the
/// frame has its own variant in the GLES element enums — the generic
/// enums cannot hold the memory-backed element alongside the
/// rounded variant.
pub struct FrameElement {
    inner: MemoryRenderBufferRenderElement<GlesRenderer>,
}

impl FrameElement {
    fn new(inner: MemoryRenderBufferRenderElement<GlesRenderer>) -> Self {
        Self { inner }
    }
}

impl Element for FrameElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> smithay::backend::renderer::utils::CommitCounter {
        self.inner.current_commit()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<smithay::backend::renderer::utils::CommitCounter>,
    ) -> smithay::backend::renderer::utils::DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(
        &self,
        _scale: Scale<f64>,
    ) -> smithay::backend::renderer::utils::OpaqueRegions<i32, Physical> {
        self.inner.opaque_regions(_scale)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for FrameElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        self.inner.draw(frame, src, dst, damage, opaque_regions)
    }
}

/// Build (or reuse from the cache) one window's frame element, or
/// `None` when the buffer import fails — the caller keeps rendering
/// without the frame that frame and retries next frame.
fn frame_element(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    spec: &FrameSpec,
    scale: i32,
) -> Option<FrameElement> {
    let key = FrameKey {
        size: (spec.rect.size.w, spec.rect.size.h),
        scale,
        color: spec.color,
        active: spec.active,
        hover: spec.hover,
        pressed: spec.pressed,
    };
    let buffer = match state.frame_buffers.get(&spec.record_id) {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            let pixels = rasterize_frame(spec, scale);
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                Size::from((spec.rect.size.w * scale, spec.rect.size.h * scale)),
                scale,
                Transform::Normal,
                Some(opaque_regions(spec.rect.size, scale)),
            );
            state.frame_buffers.insert(
                spec.record_id,
                CachedFrameBuffer {
                    buffer: buffer.clone(),
                    key,
                },
            );
            buffer
        }
    };
    let location = Point::<f64, Physical>::from((
        spec.rect.loc.x as f64 * scale as f64,
        spec.rect.loc.y as f64 * scale as f64,
    ));
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        &buffer,
        None,
        None,
        Some(spec.rect.size),
        Kind::Unspecified,
    )
    .ok()
    .map(FrameElement::new)
}

/// Insert every framed window's frame element into the scene's
/// element list, immediately after its window's root element (below
/// the client surface in draw order — first in the list is topmost —
/// and above everything below the window). Follows the
/// `RoundedCornersElement` insertion pattern: the same pass runs in
/// `collect_nested_elements` and `collect_drm_elements_gles`, and
/// the Pixman path never calls it (renders square, as today).
/// `scale` is the backend's integer output scale (1 nested).
pub fn insert_frame_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    elements: Vec<E>,
    scale: i32,
) -> Vec<E>
where
    E: Element + From<FrameElement>,
{
    let specs = frame_specs(state);
    if specs.is_empty() {
        return elements;
    }
    // Prune buffers of windows that are gone (or no longer framed).
    state
        .frame_buffers
        .retain(|id, _| specs.iter().any(|spec| spec.record_id == *id));
    let mut by_id: HashMap<Id, FrameElement> = HashMap::new();
    for spec in &specs {
        if let Some(element) = frame_element(state, renderer, spec, scale) {
            by_id.insert(spec.id.clone(), element);
        }
    }
    if by_id.is_empty() {
        return elements;
    }
    let mut out = Vec::with_capacity(elements.len() + by_id.len());
    for element in elements {
        let frame = by_id.remove(element.id());
        out.push(element);
        if let Some(frame) = frame {
            out.push(E::from(frame));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_spec() -> FrameSpec {
        FrameSpec {
            id: Id::new(),
            record_id: 1,
            rect: Rectangle::new(Point::from((0, 0)), Size::from((802, 342))),
            color: app_frame_color("terminal"),
            active: true,
            hover: None,
            pressed: None,
        }
    }

    fn pixel(pixels: &[u8], w: i32, x: i32, y: i32) -> [u8; 4] {
        let off = ((y * w + x) * 4) as usize;
        pixels[off..off + 4].try_into().unwrap()
    }

    #[test]
    fn app_colors_match_the_registry() {
        assert_eq!(app_frame_color("terminal"), [0x11, 0x18, 0x27]);
        assert_eq!(app_frame_color("calculator"), [0x8B, 0x5C, 0xF6]);
        assert_eq!(app_frame_color("browser"), [0x0E, 0xA5, 0xE9]);
        assert_eq!(app_frame_color("files"), [0x3B, 0x82, 0xF6]);
        assert_eq!(app_frame_color("settings"), [0x6B, 0x72, 0x80]);
    }

    #[test]
    fn unknown_app_ids_fall_back_to_neutral() {
        assert_eq!(app_frame_color(""), FRAME_DEFAULT_COLOR);
        assert_eq!(app_frame_color("sevyn.m1.test"), FRAME_DEFAULT_COLOR);
        assert_eq!(app_frame_color("some-new-app"), FRAME_DEFAULT_COLOR);
        // The harness's sevyn.* ids map through the prefix strip.
        assert_eq!(app_frame_color("sevyn.browser"), [0x0E, 0xA5, 0xE9]);
        assert_eq!(app_frame_color("sevyn.terminal"), [0x11, 0x18, 0x27]);
    }

    #[test]
    fn button_rects_match_the_host_layout() {
        // 802-wide frame: adjacent 28px buttons at the right end,
        // 12px right pad, 1px top border, 6px vertical padding.
        let rects = button_rects(802);
        assert_eq!(
            rects[0],
            Rectangle::new(Point::from((705, 7)), Size::from((28, 28)))
        );
        assert_eq!(
            rects[1],
            Rectangle::new(Point::from((733, 7)), Size::from((28, 28)))
        );
        assert_eq!(
            rects[2],
            Rectangle::new(Point::from((761, 7)), Size::from((28, 28)))
        );
        // The buttons sit inside the 100px control zone.
        assert!(rects[0].loc.x >= 802 - FRAME_CONTROL_ZONE_WIDTH);
    }

    #[test]
    fn button_at_resolves_each_button_and_nothing_else() {
        let frame = Rectangle::new(Point::from((0, 0)), Size::from((802, 342)));
        assert_eq!(
            button_at(frame, Point::from((719.0, 21.0))),
            Some(FrameButton::Minimize)
        );
        assert_eq!(
            button_at(frame, Point::from((747.0, 21.0))),
            Some(FrameButton::Maximize)
        );
        assert_eq!(
            button_at(frame, Point::from((775.0, 21.0))),
            Some(FrameButton::Close)
        );
        assert_eq!(button_at(frame, Point::from((400.0, 20.0))), None);
        assert_eq!(button_at(frame, Point::from((400.0, 100.0))), None);
    }

    #[test]
    fn title_bar_fill_and_rounded_corners() {
        let spec = terminal_spec();
        let pixels = rasterize_frame(&spec, 1);
        assert_eq!(pixels.len(), 802 * 342 * 4);
        // Title bar, away from buttons and corners: Terminal's color.
        assert_eq!(pixel(&pixels, 802, 100, 20), [0x27, 0x18, 0x11, 255]);
        // Content area: the fill is opaque there too (the client
        // surface draws over it).
        assert_eq!(pixel(&pixels, 802, 400, 200), [0x27, 0x18, 0x11, 255]);
        // Outside the radius-10 outer corners: transparent. (The
        // 1px AA fade means the corner-most pixel still carries
        // coverage — (2,2) is ~34% — so the fully-transparent
        // assertions sit one pixel further out.)
        assert_eq!(pixel(&pixels, 802, 1, 1), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 1, 340), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 800, 1), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 800, 340), [0, 0, 0, 0]);
        // Just inside the top-left arc: opaque fill.
        assert_eq!(pixel(&pixels, 802, 20, 20), [0x27, 0x18, 0x11, 255]);
    }

    #[test]
    fn edge_ring_blends_white_over_the_fill() {
        let spec = terminal_spec();
        let pixels = rasterize_frame(&spec, 1);
        // Left edge, mid-height: white at 0x14 over #111827.
        // r = 255*20/255 + 17*235/255 = 36, g = 42, b = 56.
        assert_eq!(pixel(&pixels, 802, 0, 200), [56, 42, 36, 255]);
        // Top edge, mid-width: the same ring.
        assert_eq!(pixel(&pixels, 802, 400, 0), [56, 42, 36, 255]);
    }

    #[test]
    fn close_glyph_renders_white_when_active() {
        let spec = terminal_spec();
        let pixels = rasterize_frame(&spec, 1);
        // The close button's centre (775, 21): both diagonals cross.
        // The active glyph is the manifest textPrimary #FAFAFA
        // (250, not pure white 255).
        assert_eq!(pixel(&pixels, 802, 775, 21), [250, 250, 250, 255]);
        // The minimize bar's centre (719, 21).
        assert_eq!(pixel(&pixels, 802, 719, 21), [250, 250, 250, 255]);
        // The maximize outline's top edge centre (747, 15).
        assert_eq!(pixel(&pixels, 802, 747, 15), [250, 250, 250, 255]);
        // The maximize outline's hollow centre stays title color.
        assert_eq!(pixel(&pixels, 802, 747, 21), [0x27, 0x18, 0x11, 255]);
        // Inside a button but off every glyph: title color.
        assert_eq!(pixel(&pixels, 802, 770, 10), [0x27, 0x18, 0x11, 255]);
    }

    #[test]
    fn inactive_glyphs_dim_to_secondary() {
        let mut spec = terminal_spec();
        spec.active = false;
        let pixels = rasterize_frame(&spec, 1);
        // Close glyph centre: #D1D5DB as [B, G, R, A].
        assert_eq!(pixel(&pixels, 802, 775, 21), [0xDB, 0xD5, 0xD1, 255]);
        // The fill itself stays the app color (the checks keep
        // matching per-app header colors on inactive windows too).
        assert_eq!(pixel(&pixels, 802, 100, 20), [0x27, 0x18, 0x11, 255]);
    }

    #[test]
    fn hover_and_pressed_fills() {
        let mut spec = terminal_spec();
        spec.hover = Some(FrameButton::Close);
        let pixels = rasterize_frame(&spec, 1);
        // Inside the close button, off the glyph: hover fill #374151.
        assert_eq!(pixel(&pixels, 802, 770, 10), [0x51, 0x41, 0x37, 255]);
        // The other buttons stay title color.
        assert_eq!(pixel(&pixels, 802, 714, 10), [0x27, 0x18, 0x11, 255]);
        spec.hover = None;
        spec.pressed = Some(FrameButton::Close);
        let pixels = rasterize_frame(&spec, 1);
        assert_eq!(pixel(&pixels, 802, 770, 10), [0x3D, 0x31, 0x29, 255]);
    }

    #[test]
    fn opaque_regions_exclude_the_corner_squares() {
        let regions = opaque_regions(Size::from((802, 342)), 1);
        assert_eq!(regions.len(), 3);
        // Middle band spans the full width.
        assert_eq!(
            regions[1],
            Rectangle::new(Point::from((0, 10)), Size::from((802, 322)))
        );
        // No region touches a 10x10 corner square.
        for region in &regions {
            assert!(region.loc.x >= 10 || region.size.w == 802);
        }
    }
}
