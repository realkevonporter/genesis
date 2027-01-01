// SPDX-License-Identifier: GPL-3.0-or-later
//! Server-side window frames (SCOPE.md §1 G2, manifest §3, D2(a)).
//!
//! Every toplevel renders with a compositor-drawn frame: a 40px title
//! bar in the window's app color, a 1px edge ring (D5(a) — a dark
//! hairline, macOS-style, replacing the earlier white hairline that
//! vanished on light fills), radius-10 outer corners, and the three
//! window buttons as macOS traffic-light circles at the right end
//! (red close, yellow minimize, green maximize — item 6, Kevon's
//! 2026-12-02 call: traffic lights on the RIGHT, the left-side
//! macOS position is not wanted), the 20px app icon, and the title
//! in 16 bold (D1(a) — see below). A macOS-style drop shadow sits
//! under every normal-state window (see [`ShadowElement`]): a soft
//! blurred rounded-rect halo, biased downward, stronger on the
//! active window — the shadow is what separates a window from the
//! desktop, so it is part of the frame, not an effect. Maximized
//! windows get no shadow (they touch the screen edges, as on macOS)
//! but keep their rounded corners (macOS keeps a zoomed window's
//! corners rounded; see `rounded.rs::is_roundable`).
//!
//! Client-side decoration (the developer header opt-out,
//! `window.header: false`, see `decoration.rs`): the client draws
//! its own header (toolbar + traffic lights) inside its content, so
//! Genesis draws NO title bar, buttons, icon, or title for that
//! window. The frame rect shrinks to the content plus the 1px ring
//! on every side (top inset 1, not 41), and the frame raster is the
//! ring only — transparent inside, so a transparent client pixel
//! shows what is under the window, never the app-color fill. The
//! shadow and rounded corners stay: the window still separates from
//! the desktop and keeps the same outline, and the 8px resize hit
//! zones are unchanged (see `server::frame_zone_for_rect`).
//!
//! How it is drawn. The frame is a [`MemoryRenderBuffer`] rasterized
//! on the CPU once per frame state and cached on the state (see
//! [`CachedFrameBuffer`]): the raster is a full rounded-rect fill of
//! the app color over the whole frame rect, with the 1px ring along
//! its outline and the traffic-light circles in the title bar. It is
//! inserted into the element list immediately AFTER its window's
//! root element — below the client surface in draw order (first in
//! the list is topmost), above everything below the window — and
//! popups stay above it (separate draw call in the nested backend,
//! overlay planes on DRM). The fill must sit below the client: it is
//! opaque over the whole frame rect, so above the client it would
//! cover the content. Below the client it shows exactly where the
//! client does not — the title bar, the ring, and the corner gaps
//! the client's own rounding leaves (see below).
//!
//! Title text + app icon (D1(a)). After the fill/buttons pass, a
//! second pass composites the 20px app icon and the 16-bold title
//! into the title bar: the icon comes from [`crate::icon`] (the
//! image's `title/<app-id>.png`, or the monogram fallback), the title
//! from [`crate::text`] (the bundled DejaVu Sans Bold, or the
//! title-cased app id when the client set no title). The title dims
//! to secondary on an inactive window; the traffic-light circles go
//! gray (macOS); the icon does not dim — it is the app mark, like
//! the dock tile. The second pass runs only on cache-miss rebuilds,
//! so the fast path below is untouched.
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
//! past the frame's rounded outline. The Pixman fallback renders
//! frames too since C18 (the generic `FrameElement`, see
//! `pixman_round.rs` for its rounding).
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
//! (`keyboard_focus_id`); inactive windows show gray traffic lights
//! and dim their title text to secondary (manifest §3; the fill and
//! the ring stay, so per-app header colors keep matching). The icon
//! does not dim (see above). Hover is derived at collect time from
//! `pointer_location` — the topmost window whose frame zone is
//! `Button` owns it — and pointer motion already requests a redraw
//! every move, so hover darkening + the hover glyph track the
//! pointer. Pressed is tracked by `input.rs` `pointer_button` on
//! `GenesisState` (`frame_button_pressed`): Smithay's
//! `PointerHandle` exposes no pressed-button query, so the press has
//! to be recorded there — a press over a frame button arms it, a
//! release clears it, and the darkening shows only while the pointer
//! still hovers that button. The press/release hook also requests
//! the redraw the darkening needs, since a button press on an
//! already-focused window requests no redraw on its own. Touch never
//! arms the pressed darkening (touch presses do not go through
//! `pointer_button`); G3's button actions are the pointer path, and
//! the touch path can arm it when it lands.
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
            ImportMem, Renderer,
        },
    },
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState,
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    adoption::Adoption,
    icon::{Icon, IconSource, ICON_SIZE},
    rounded::CORNER_RADIUS_LOGICAL,
    server::{
        frame_zone_for_rect, FrameZone, GenesisState, FRAME_BORDER_WIDTH, FRAME_CONTROL_ZONE_WIDTH,
        FRAME_TITLE_BAR_HEIGHT,
    },
    text::{FrameText, TitleDraw},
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
/// The macOS traffic-light colors (item 6): close red, minimize
/// yellow, maximize green. Inactive windows show all three gray,
/// as on macOS.
const TRAFFIC_CLOSE: [u8; 3] = [0xFF, 0x5F, 0x57];
const TRAFFIC_MINIMIZE: [u8; 3] = [0xFE, 0xBC, 0x2E];
const TRAFFIC_MAXIMIZE: [u8; 3] = [0x28, 0xC8, 0x40];
const TRAFFIC_INACTIVE: [u8; 3] = [0xD6, 0xD6, 0xD6];
/// The traffic-light circle diameter, in logical pixels (macOS
/// 12pt). The circles sit centered in the 28px button rects — the
/// rects are the hit targets (G3) and do not move, so the circles
/// read 28px apart (16px gaps) rather than macOS's 20px pitch;
/// moving the circles to macOS pitch would decouple the drawn
/// circle from its hit rect, so the pitch stays with the rects.
pub const TRAFFIC_LIGHT_DIAMETER: i32 = 12;
/// The traffic-light glyph box, in logical pixels: the glyphs span
/// ~7px inside the 12px circle, as on macOS.
const TRAFFIC_GLYPH_BOX: f32 = 7.0;
/// The traffic-light glyph stroke, in logical pixels.
const TRAFFIC_GLYPH_STROKE: f32 = 1.5;
/// The traffic-light glyph alpha: macOS draws the glyphs dark and
/// translucent over the colored circle, and only on hover/press.
const TRAFFIC_GLYPH_ALPHA: f32 = 0.55;
/// How much a hovered / pressed traffic light darkens (toward
/// black): hover shows the glyph and darkens slightly, pressed
/// darkens further.
const TRAFFIC_HOVER_DARKEN: f32 = 0.12;
const TRAFFIC_PRESSED_DARKEN: f32 = 0.25;
/// How much the circle's outer 1px rim darkens (macOS's subtle rim).
const TRAFFIC_RIM_DARKEN: f32 = 0.15;
/// The 1px edge ring (D5(a)): a dark hairline, as macOS draws it —
/// black at 20% reads on light and saturated fills (where the old
/// white 8% hairline vanished) and stays subtle on dark fills. The
/// shadow carries most of the separation; the ring is the crisp edge.
const RING_RGB: [u8; 3] = [0x00, 0x00, 0x00];
const RING_ALPHA: f32 = 51.0 / 255.0;

/// Window button size (manifest token `window.controlSize`).
pub const BUTTON_SIZE: i32 = 28;
/// Right padding of the button row (manifest token
/// `window.titleBarPadRight`).
pub const BUTTON_RIGHT_PAD: i32 = 12;
/// AA coverage of a point in a circle (1px edge fade).
fn circle_cov(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    let d = (dx * dx + dy * dy).sqrt() - r;
    1.0 - smoothstep(-0.5, 0.5, d)
}

/// The traffic-light fill for a button: macOS red/yellow/green on
/// the active window, gray on an inactive one.
fn traffic_light_color(button: FrameButton, active: bool) -> [u8; 3] {
    if !active {
        return TRAFFIC_INACTIVE;
    }
    match button {
        FrameButton::Minimize => TRAFFIC_MINIMIZE,
        FrameButton::Maximize => TRAFFIC_MAXIMIZE,
        FrameButton::Close => TRAFFIC_CLOSE,
    }
}

/// Title-bar content layout (D1(a), manifest §3): the 20px icon sits
/// 12px in from the left border (mirroring the 12px right pad of the
/// button row), the title starts 8px after the icon. The title must
/// stop 8px before the 100px control zone.
pub const TITLE_LEFT_PAD: i32 = 12;
pub const TITLE_ICON_GAP: i32 = 8;
pub const TITLE_RIGHT_GAP: i32 = 8;

/// The icon rect for a frame (frame-relative, logical pixels): the
/// 20px icon vertically centered in the 40px title bar.
pub fn icon_rect() -> Rectangle<i32, Logical> {
    Rectangle::new(
        Point::from((
            FRAME_BORDER_WIDTH + TITLE_LEFT_PAD,
            FRAME_BORDER_WIDTH + (FRAME_TITLE_BAR_HEIGHT - ICON_SIZE) / 2,
        )),
        Size::from((ICON_SIZE, ICON_SIZE)),
    )
}

/// The title's left edge (frame-relative, logical pixels): after the
/// icon plus the gap.
pub const TITLE_X: i32 = FRAME_BORDER_WIDTH + TITLE_LEFT_PAD + ICON_SIZE + TITLE_ICON_GAP;

/// The macOS-style drop shadow (item 5): the shadow rect is the
/// frame rect expanded by these margins — wider at the bottom than
/// the top, so the shadow sits low, as on macOS. The blur (see
/// `rasterize_shadow`) spreads the mask a further 24 logical px
/// (three passes of radius 8), so every pad must exceed 24 or the
/// halo is clipped at the buffer edge instead of fading to zero
/// inside it — the old 16px top pad cut the shadow off in a hard
/// straight band above the window. 32 leaves an 8px zero margin.
pub const SHADOW_PAD_X: i32 = 32;
pub const SHADOW_PAD_TOP: i32 = 32;
pub const SHADOW_PAD_BOTTOM: i32 = 40;
/// One box-blur pass radius, in logical pixels. Three separable
/// passes of this radius approximate a Gaussian with sigma ~8px —
/// the soft macOS falloff, not a hard offset copy.
pub const SHADOW_BLUR_RADIUS: i32 = 8;
/// Peak shadow alpha: active windows cast the full shadow, inactive
/// windows a lighter one (macOS dims the inactive window's shadow
/// with the window).
pub const SHADOW_ALPHA_ACTIVE: u8 = 115;
pub const SHADOW_ALPHA_INACTIVE: u8 = 72;

/// The shadow rect for a frame rect (frame-relative output
/// coordinates are the frame's own origin; the caller adds the
/// frame's location): the frame expanded by the shadow margins.
pub fn shadow_rect(frame: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    Rectangle::new(
        Point::from((frame.loc.x - SHADOW_PAD_X, frame.loc.y - SHADOW_PAD_TOP)),
        Size::from((
            frame.size.w + 2 * SHADOW_PAD_X,
            frame.size.h + SHADOW_PAD_TOP + SHADOW_PAD_BOTTOM,
        )),
    )
}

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
    /// Client-side decoration: ring-only raster, no title bar. A
    /// mode flip re-rasters even at the same size.
    header: bool,
    scale: i32,
    color: [u8; 3],
    active: bool,
    hover: Option<FrameButton>,
    pressed: Option<FrameButton>,
    /// Phase C14: high contrast changes the fill (black), the ring
    /// (white), and the title glyphs (white) — a toggle must
    /// re-raster even when the color alone would match.
    high_contrast: bool,
    /// The display title (see `FrameText::display_title`) — a title
    /// change re-rasters the frame.
    title: String,
    /// The icon's pixel hash (`Icon::hash`) — a different icon (or a
    /// file appearing where the monogram was) re-rasters the frame.
    icon_hash: u64,
}

/// One window's rasterized frame buffer, cached on the state
/// (`GenesisState::frame_buffers`, keyed by registry id). The
/// texture import is cached per buffer by Smithay, so reusing the
/// buffer across frames uploads nothing.
pub struct CachedFrameBuffer {
    buffer: MemoryRenderBuffer,
    key: FrameKey,
}

/// Everything one window's shadow depends on. The shadow is a pure
/// function of the frame size and the active state (the mask is the
/// frame's rounded rect, blurred) — it does not depend on the frame
/// color, the title, or the buttons, so hover/pressed rebuilds of
/// the frame never re-raster the shadow.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ShadowKey {
    size: (i32, i32),
    scale: i32,
    active: bool,
}

/// One window's rasterized shadow buffer, cached on the state
/// (`GenesisState::shadow_buffers`, keyed by registry id).
pub struct CachedShadowBuffer {
    buffer: MemoryRenderBuffer,
    key: ShadowKey,
}

/// One box-blur pass over an alpha channel, horizontal when
/// `horizontal` is true, vertical otherwise. A prefix-sum sliding
/// window (edges clamped by replication): O(w*h) per pass, no
/// per-pixel window sum. `scratch` is reused across calls (at least
/// `max(w, h) + 1` entries).
fn blur_pass(
    src: &[u8],
    dst: &mut [u8],
    w: usize,
    h: usize,
    radius: usize,
    horizontal: bool,
    scratch: &mut Vec<u32>,
) {
    if horizontal {
        for y in 0..h {
            let row = &src[y * w..(y + 1) * w];
            scratch.clear();
            scratch.push(0);
            for x in 0..w {
                scratch.push(scratch[x] + row[x] as u32);
            }
            let out = &mut dst[y * w..(y + 1) * w];
            for (x, slot) in out.iter_mut().enumerate() {
                let x0 = x.saturating_sub(radius);
                let x1 = (x + radius + 1).min(w);
                let n = (x1 - x0) as u32;
                *slot = ((scratch[x1] - scratch[x0] + n / 2) / n) as u8;
            }
        }
    } else {
        for x in 0..w {
            scratch.clear();
            scratch.push(0);
            for y in 0..h {
                scratch.push(scratch[y] + src[y * w + x] as u32);
            }
            for y in 0..h {
                let y0 = y.saturating_sub(radius);
                let y1 = (y + radius + 1).min(h);
                let n = (y1 - y0) as u32;
                dst[y * w + x] = ((scratch[y1] - scratch[y0] + n / 2) / n) as u8;
            }
        }
    }
}

/// Rasterize one window's shadow to ARGB8888 bytes (`[B, G, R, A]`
/// per pixel): the frame's rounded-rect mask, blurred three times
/// (a box-blur triple approximates a Gaussian — the soft macOS
/// falloff), then scaled to the active/inactive peak alpha. Black
/// everywhere the mask is; fully transparent outside the blur's
/// reach. The buffer is the shadow rect (see [`shadow_rect`]) at
/// the output scale, so the blur radius scales with it.
fn rasterize_shadow(frame_size: Size<i32, Logical>, scale: i32, active: bool) -> Vec<u8> {
    let rect = shadow_rect(Rectangle::new(Point::from((0, 0)), frame_size));
    let w = (rect.size.w * scale).max(0) as usize;
    let h = (rect.size.h * scale).max(0) as usize;
    let mut pixels = vec![0u8; w * h * 4];
    if w == 0 || h == 0 {
        return pixels;
    }
    let radius = CORNER_RADIUS_LOGICAL * scale as f32;
    let blur_r = (SHADOW_BLUR_RADIUS * scale).max(0) as usize;
    // The mask in shadow-buffer pixels: the frame rect sits at
    // (SHADOW_PAD_X, SHADOW_PAD_TOP) inside the shadow rect. The
    // SDF runs only in the band the blur can reach (the blur's
    // support is 3 * radius); deep interior is opaque mask, far
    // exterior is zero — the same fast-path shape as the frame
    // raster, for the same reason (this runs on resize drags).
    let support = (3 * blur_r + 1) as f32;
    let mask_x0 = SHADOW_PAD_X as f32 * scale as f32;
    let mask_y0 = SHADOW_PAD_TOP as f32 * scale as f32;
    let mask_w = frame_size.w as f32 * scale as f32;
    let mask_h = frame_size.h as f32 * scale as f32;
    let mut alpha = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            // Cheap inside/outside tests first: well inside the
            // mask rect (inset by radius + support) is opaque; well
            // outside it (expanded by support) is zero.
            let inside = px >= mask_x0 + radius + support
                && px < mask_x0 + mask_w - radius - support
                && py >= mask_y0 + radius + support
                && py < mask_y0 + mask_h - radius - support;
            if inside {
                alpha[y * w + x] = 255;
                continue;
            }
            let outside = px < mask_x0 - support
                || px >= mask_x0 + mask_w + support
                || py < mask_y0 - support
                || py >= mask_y0 + mask_h + support;
            if outside {
                continue;
            }
            let d = rounded_rect_sdf(px - mask_x0, py - mask_y0, mask_w, mask_h, radius);
            let cov = 1.0 - smoothstep(-0.5, 0.5, d);
            if cov > 0.0 {
                alpha[y * w + x] = (cov * 255.0).round() as u8;
            }
        }
    }
    // Three separable box-blur passes (horizontal + vertical each)
    // approximate the Gaussian falloff.
    let mut tmp = vec![0u8; w * h];
    let mut scratch: Vec<u32> = Vec::with_capacity(w.max(h) + 1);
    for _ in 0..3 {
        blur_pass(&alpha, &mut tmp, w, h, blur_r, true, &mut scratch);
        blur_pass(&tmp, &mut alpha, w, h, blur_r, false, &mut scratch);
    }
    let peak = if active {
        SHADOW_ALPHA_ACTIVE
    } else {
        SHADOW_ALPHA_INACTIVE
    } as u32;
    for (i, a) in alpha.iter().enumerate() {
        pixels[i * 4 + 3] = ((*a as u32 * peak + 127) / 255) as u8;
    }
    pixels
}

/// A window's shadow element: a [`MemoryRenderBufferRenderElement`]
/// wrapper, generic over the renderer (C18 — the Pixman path
/// constructs one too now, so the Pixman fallback renders shadows).
/// The wrapper exists so the shadow has its own variant in the
/// element enums.
pub struct ShadowElement<R: Renderer> {
    inner: MemoryRenderBufferRenderElement<R>,
}

impl<R: Renderer> ShadowElement<R> {
    fn new(inner: MemoryRenderBufferRenderElement<R>) -> Self {
        Self { inner }
    }
}

impl<R: Renderer> Element for ShadowElement<R> {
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
        // The shadow never reaches full opacity (peak alpha < 1),
        // so it claims nothing opaque.
        smithay::backend::renderer::utils::OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R: Renderer + ImportMem> RenderElement<R> for ShadowElement<R>
where
    R::TextureId: 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        self.inner.draw(frame, src, dst, damage, opaque_regions)
    }
}

/// Build (or reuse from the cache) one window's shadow element, or
/// `None` when the window is maximized (no shadow — it touches the
/// screen edges) or the buffer import fails. The caller keeps
/// rendering without the shadow that frame and retries next frame.
fn shadow_element<R>(
    state: &mut GenesisState,
    renderer: &mut R,
    spec: &FrameSpec,
    scale: f64,
) -> Option<ShadowElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Send + Clone + 'static,
{
    if spec.maximized {
        return None;
    }
    // C3: the buffer is rasterized at the ceiling of the
    // fractional scale (the cache key names that raster scale);
    // the element is placed at the fractional factor below.
    let raster = crate::display::raster_scale(scale);
    let key = ShadowKey {
        size: (spec.rect.size.w, spec.rect.size.h),
        scale: raster,
        active: spec.active,
    };
    let rect = shadow_rect(spec.rect);
    let buffer = match state.shadow_buffers.get(&spec.record_id) {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            let pixels = rasterize_shadow(spec.rect.size, raster, spec.active);
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                Size::from((rect.size.w * raster, rect.size.h * raster)),
                raster,
                Transform::Normal,
                None,
            );
            state.shadow_buffers.insert(
                spec.record_id,
                CachedShadowBuffer {
                    buffer: buffer.clone(),
                    key,
                },
            );
            buffer
        }
    };
    let location =
        Point::<f64, Physical>::from((rect.loc.x as f64 * scale, rect.loc.y as f64 * scale));
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        &buffer,
        // C9: the shadow fades with its window (frame alpha).
        Some(spec.alpha),
        None,
        Some(rect.size),
        Kind::Unspecified,
    )
    .ok()
    .map(ShadowElement::new)
}

/// One window's frame, as the collect sites need it.
#[derive(Clone)]
struct FrameSpec {
    /// The window root element's id (the toplevel surface's
    /// Wayland-resource id) — the insertion match key.
    id: Id,
    /// The registry id — the cache key.
    record_id: u64,
    rect: Rectangle<i32, Logical>,
    /// Whether Genesis draws the title bar (server-side). False for
    /// a client-side (headerless) window: ring-only frame.
    header: bool,
    color: [u8; 3],
    active: bool,
    /// Phase C14: high contrast — the fill is black, the ring
    /// white, the title glyphs white (see `rasterize_frame`).
    high_contrast: bool,
    /// Whether the window is maximized: maximized windows keep
    /// their frame and their rounded corners but get no shadow
    /// (they touch the screen edges, as on macOS).
    maximized: bool,
    hover: Option<FrameButton>,
    pressed: Option<FrameButton>,
    /// The display title (`FrameText::display_title` of the record's
    /// title + app id) — what the title bar shows.
    title: String,
    /// The registry app id — what selects the icon (see `icon.rs`).
    app_id: String,
    /// The frame + shadow alpha this frame (C9): the transform
    /// animation's alpha, fading 1→0 for a fullscreen-enter
    /// geometry animation and 0→1 for unfullscreen, 1.0
    /// otherwise (see `frame_alpha_for`). NOT part of the buffer
    /// cache key — the raster is reused and only the element's
    /// alpha changes, so no re-raster per animation frame.
    alpha: f32,
}

/// Whether a window is the active app for its frame: it has keyboard
/// focus itself, or it is a Browser window owning the adopted Chromium
/// surface that has keyboard focus.
///
/// The adopted toplevel is never activated as a standalone window
/// (`Activated` stays on the Browser, keys go to Chromium — see
/// `adoption.rs`), so a Browser whose page has focus would otherwise
/// render inactive: gray traffic lights and a dimmed title, which read
/// as the browser's original chrome instead of the red/yellow/green
/// traffic lights.
fn window_is_active(
    keyboard_focus_id: Option<u64>,
    record_id: u64,
    adoptions: &[Adoption],
) -> bool {
    keyboard_focus_id == Some(record_id)
        || adoptions.iter().any(|adoption| {
            adoption.browser_surface_id == record_id
                && Some(adoption.chromium_surface_id) == keyboard_focus_id
        })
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
        let Some(zone) = frame_zone_for_rect(rect, pointer, state.decoration_for_window(window))
        else {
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
        // C9: a window animating into/out of fullscreen keeps its
        // frame — the pending Fullscreen bit is set at the
        // animation's start, so the skip rule would drop the frame
        // for the whole transition; `frame_alpha_for` fades it out
        // (entering) / in (leaving) instead.
        if fullscreen && !state.animations.is_animating(record.id) {
            continue;
        }
        let maximized = record
            .toplevel
            .with_pending_state(|pending| pending.states.contains(ToplevelState::Maximized));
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
        let active = window_is_active(state.keyboard_focus_id, record.id, &state.adoptions);
        // Phase C14: high contrast collapses every per-app title
        // colour to black (the fill, the ring, and the title glyphs
        // all change — see `rasterize_frame`).
        let high_contrast = state.accessibility.high_contrast;
        let color = if high_contrast {
            crate::accessibility::AccessibilityState::hc_title_bg()
        } else {
            app_frame_color(&record.app_id)
        };
        let header = record.decoration.has_header();
        specs.push(FrameSpec {
            id: Id::from_wayland_resource(record.wl_surface()),
            record_id: record.id,
            rect,
            header,
            color,
            active,
            high_contrast,
            maximized,
            hover: button_hover,
            pressed: button_pressed,
            // Headerless: no title is drawn, so none is carried —
            // a title change must not re-raster the ring.
            title: if header {
                FrameText::display_title(&record.title, &record.app_id)
            } else {
                String::new()
            },
            app_id: record.app_id.clone(),
            alpha: state.frame_alpha_for(record.id),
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

/// AA coverage of a point in a rounded rect (1px edge fade,
/// centred on the geometric edge — a pixel centred on the arc is
/// ~50% covered, matching the client shader in `rounded.rs`;
/// the old [0, 1] band displaced every CPU edge ~0.5px outward
/// from the client's). Shared with the menu rasterizer
/// (`menu.rs`), which paints the same rounded-rect surface and
/// hover fills.
pub(crate) fn rounded_rect_cov(px: f32, py: f32, rect: Rectangle<f32, Buffer>, r: f32) -> f32 {
    let d = rounded_rect_sdf(
        px - rect.loc.x,
        py - rect.loc.y,
        rect.size.w,
        rect.size.h,
        r,
    );
    1.0 - smoothstep(-0.5, 0.5, d)
}

/// AA coverage of a point in an axis-aligned rect (1px edge fade).
fn rect_cov(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = (px - x0).min(x1 - px);
    let dy = (py - y0).min(y1 - py);
    (dx.min(dy) + 0.5).clamp(0.0, 1.0)
}

/// AA coverage of a button glyph at a point (buffer pixels). The
/// glyphs are geometry: a horizontal bar for minimize, a hollow
/// square for maximize (the ▢ ruling — ▢ maximizes, it never meant
/// fullscreen, so the traffic-light green keeps the ▢, not macOS's
/// fullscreen arrows), two diagonal bars for close — each in a
/// `glyph_box`-logical-px box centered in the button, drawn with a
/// `stroke`-logical-px stroke.
fn glyph_cov(
    button: FrameButton,
    px: f32,
    py: f32,
    rect: Rectangle<i32, Buffer>,
    glyph_box: f32,
    stroke: f32,
) -> f32 {
    let scale = rect.size.w as f32 / BUTTON_SIZE as f32;
    let cx = rect.loc.x as f32 + rect.size.w as f32 * 0.5;
    let cy = rect.loc.y as f32 + rect.size.h as f32 * 0.5;
    let g = glyph_box * scale * 0.5;
    let half_stroke = stroke * scale * 0.5;
    match button {
        FrameButton::Minimize => {
            rect_cov(px, py, cx - g, cy - half_stroke, cx + g, cy + half_stroke)
        }
        FrameButton::Maximize => {
            let outer = rect_cov(px, py, cx - g, cy - g, cx + g, cy + g);
            let inner_g = g - stroke * scale;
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
/// outer 1-logical-px band; the traffic-light circles (with their
/// hover/pressed darkening and hover glyphs) paint over the title
/// bar. A second pass then composites the 20px
/// app icon and the 16-bold title into the title bar (D1(a)) — after
/// the main loop, so the fast path above is untouched.
fn rasterize_frame(spec: &FrameSpec, scale: i32, text: &FrameText, icon: &Icon) -> Vec<u8> {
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
    let glyph = if spec.high_contrast {
        // Phase C14: high contrast titles are white, active or not
        // (the inactive secondary grey is unreadable on black).
        crate::accessibility::AccessibilityState::hc_title_text()
    } else if spec.active {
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
                    let cov = 1.0 - smoothstep(-0.5, 0.5, d);
                    if cov <= 0.0 {
                        continue;
                    }
                    if !spec.header {
                        // Headerless: the ring only. The interior
                        // (including the corner gaps the client's
                        // own rounding leaves) stays transparent —
                        // the client owns its header and corners.
                        let (ring_rgb, ring_alpha) = if spec.high_contrast {
                            (
                                crate::accessibility::AccessibilityState::hc_title_ring(),
                                1.0,
                            )
                        } else {
                            (RING_RGB, RING_ALPHA)
                        };
                        let ring_cov = smoothstep(-ring_w - 0.5, -ring_w + 0.5, d);
                        let a = cov * ring_alpha * ring_cov;
                        if a <= 0.0 {
                            continue;
                        }
                        let rgb = [
                            (ring_rgb[0] as f32 * a).round() as u8,
                            (ring_rgb[1] as f32 * a).round() as u8,
                            (ring_rgb[2] as f32 * a).round() as u8,
                        ];
                        (rgb, (a * 255.0).round() as u8)
                    } else {
                        let mut rgb = spec.color;
                        // Phase C14: high contrast — the ring is a full
                        // white hairline, not the default 20% black
                        // blend (invisible on the black fill).
                        let (ring_rgb, ring_alpha) = if spec.high_contrast {
                            (
                                crate::accessibility::AccessibilityState::hc_title_ring(),
                                1.0,
                            )
                        } else {
                            (RING_RGB, RING_ALPHA)
                        };
                        // The ring's inner boundary fades over 1px
                        // instead of stair-stepping along the arc.
                        let ring_cov = smoothstep(-ring_w - 0.5, -ring_w + 0.5, d);
                        if ring_cov > 0.0 {
                            rgb = blend(ring_rgb, ring_alpha * ring_cov, rgb);
                        }
                        // Premultiply by coverage: the buffer is
                        // Argb8888 (premultiplied), so full-strength
                        // RGB at low alpha would add a bright stepped
                        // fringe under ONE/ONE_MINUS_SRC_ALPHA.
                        let rgb = [
                            (rgb[0] as f32 * cov).round() as u8,
                            (rgb[1] as f32 * cov).round() as u8,
                            (rgb[2] as f32 * cov).round() as u8,
                        ];
                        (rgb, (cov * 255.0).round() as u8)
                    }
                } else if spec.header {
                    (spec.color, 255)
                } else {
                    // Headerless interior: transparent (see above).
                    continue;
                };
            if spec.header && px >= btn_x0 && px < btn_x1 && py >= btn_y0 && py < btn_y1 {
                for (rect, button) in buttons.iter().zip(button_kinds) {
                    // The traffic-light circle (item 6): a 12px
                    // circle centered in the 28px hit rect. The
                    // rects are the hit targets (G3) and do not
                    // move — only the drawn shape changes.
                    let bscale = rect.size.w as f32 / BUTTON_SIZE as f32;
                    let cx = rect.loc.x as f32 + rect.size.w as f32 * 0.5;
                    let cy = rect.loc.y as f32 + rect.size.h as f32 * 0.5;
                    let cr = TRAFFIC_LIGHT_DIAMETER as f32 * bscale * 0.5;
                    let ccov = circle_cov(px, py, cx, cy, cr);
                    if ccov <= 0.0 {
                        continue;
                    }
                    let mut fill = traffic_light_color(button, spec.active);
                    // Hover darkens slightly, pressed further (the
                    // glyph appears with both — macOS shows the
                    // glyph only on hover/press).
                    let show_glyph = if spec.pressed == Some(button) {
                        fill = blend([0, 0, 0], TRAFFIC_PRESSED_DARKEN, fill);
                        true
                    } else if spec.hover == Some(button) {
                        fill = blend([0, 0, 0], TRAFFIC_HOVER_DARKEN, fill);
                        true
                    } else {
                        false
                    };
                    // The outer 1px rim darkens (macOS's subtle rim).
                    let dist = ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt();
                    let rim = smoothstep(cr - bscale, cr, dist);
                    if rim > 0.0 {
                        fill = blend([0, 0, 0], TRAFFIC_RIM_DARKEN * rim, fill);
                    }
                    rgb = blend(fill, ccov, rgb);
                    if show_glyph {
                        let gcov = glyph_cov(
                            button,
                            px,
                            py,
                            *rect,
                            TRAFFIC_GLYPH_BOX,
                            TRAFFIC_GLYPH_STROKE,
                        );
                        if gcov > 0.0 {
                            rgb = blend([0, 0, 0], gcov * TRAFFIC_GLYPH_ALPHA, rgb);
                        }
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
    // Second pass (D1(a)): the icon + title. The icon blits
    // straight-alpha RGBA over the fill (nearest-neighbor from its
    // native 20x20 to the scaled slot); the title draws in the glyph
    // color — active textPrimary, inactive textSecondary (manifest
    // §3) — truncated with "…" before the control zone.
    if !spec.header {
        return pixels;
    }
    blit_icon(&mut pixels, w, h, icon, scale);
    if let Some(baseline) = text.baseline(scale) {
        let max_title_w =
            (spec.rect.size.w - FRAME_CONTROL_ZONE_WIDTH - TITLE_RIGHT_GAP - TITLE_X).max(0) as f32;
        let title = text.truncate(&spec.title, max_title_w);
        text.draw_title(
            &mut pixels,
            w,
            h,
            &title,
            &TitleDraw {
                origin_x: TITLE_X,
                baseline,
                scale,
                color: glyph,
            },
        );
    }
    pixels
}

/// Blit a normalized 20x20 straight-alpha RGBA icon into a frame
/// buffer (`[B, G, R, A]` per pixel) at its title-bar rect, scaled
/// to the output scale (nearest neighbor). Source-over blending;
/// fully transparent source pixels leave the fill alone.
fn blit_icon(pixels: &mut [u8], buf_w: i32, buf_h: i32, icon: &Icon, scale: i32) {
    let rect = icon_rect();
    let dst_size = ICON_SIZE * scale;
    let dst_x0 = rect.loc.x * scale;
    let dst_y0 = rect.loc.y * scale;
    for dy in 0..dst_size {
        let y = dst_y0 + dy;
        if y < 0 || y >= buf_h {
            continue;
        }
        let sy = dy * ICON_SIZE / dst_size;
        for dx in 0..dst_size {
            let x = dst_x0 + dx;
            if x < 0 || x >= buf_w {
                continue;
            }
            let sx = dx * ICON_SIZE / dst_size;
            let src = ((sy * ICON_SIZE + sx) * 4) as usize;
            let sa = icon.pixels[src + 3] as f32 / 255.0;
            if sa <= 0.0 {
                continue;
            }
            let off = ((y * buf_w + x) * 4) as usize;
            // Icon pixels are RGBA; the buffer is [B, G, R, A] —
            // blend as [R, G, B] triples and store back reversed.
            let dst = [pixels[off + 2], pixels[off + 1], pixels[off]];
            let src_rgb = [icon.pixels[src], icon.pixels[src + 1], icon.pixels[src + 2]];
            let out = blend(src_rgb, sa, dst);
            pixels[off] = out[2];
            pixels[off + 1] = out[1];
            pixels[off + 2] = out[0];
        }
    }
}

/// A window's frame element: a [`MemoryRenderBufferRenderElement`]
/// wrapper, generic over the renderer (C18 — the Pixman path
/// constructs one too now). The wrapper exists so the frame has
/// its own variant in the element enums.
pub struct FrameElement<R: Renderer> {
    inner: MemoryRenderBufferRenderElement<R>,
}

impl<R: Renderer> FrameElement<R> {
    fn new(inner: MemoryRenderBufferRenderElement<R>) -> Self {
        Self { inner }
    }
}

impl<R: Renderer> Element for FrameElement<R> {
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

impl<R: Renderer + ImportMem> RenderElement<R> for FrameElement<R>
where
    R::TextureId: 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        self.inner.draw(frame, src, dst, damage, opaque_regions)
    }
}

/// Build (or reuse from the cache) one window's frame element, or
/// `None` when the buffer import fails — the caller keeps rendering
/// without the frame that frame and retries next frame.
fn frame_element<R>(
    state: &mut GenesisState,
    renderer: &mut R,
    spec: &FrameSpec,
    scale: f64,
) -> Option<FrameElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Send + Clone + 'static,
{
    // The icon is resolved per app id (cached on the state) and
    // cloned — 1600 bytes — so no borrow of the state is held across
    // the frame-buffer insert below.
    let icon = state
        .icon_cache
        .icon_for(&spec.app_id, &spec.title, &state.frame_text);
    // C3: the buffer is rasterized at the ceiling of the
    // fractional scale (the cache key names that raster scale);
    // the element is placed at the fractional factor below.
    let raster = crate::display::raster_scale(scale);
    let key = FrameKey {
        size: (spec.rect.size.w, spec.rect.size.h),
        header: spec.header,
        scale: raster,
        color: spec.color,
        active: spec.active,
        hover: spec.hover,
        pressed: spec.pressed,
        high_contrast: spec.high_contrast,
        title: spec.title.clone(),
        icon_hash: icon.hash(),
    };
    let buffer = match state.frame_buffers.get(&spec.record_id) {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            // The title/icon the frame is (re-)rendering with: the
            // nested check pins this marker (see `nested-check.sh`).
            // It fires on the first raster and whenever the title or
            // the icon source changes — hover/pressed rebuilds, whose
            // keys differ only there, stay silent.
            let changed = spec.header
                && match state.frame_buffers.get(&spec.record_id) {
                    Some(cached) => {
                        cached.key.title != key.title || cached.key.icon_hash != key.icon_hash
                    }
                    None => true,
                };
            if changed {
                let source = match icon.source {
                    IconSource::File => "file",
                    IconSource::Monogram => "monogram",
                };
                crate::marker!(
                    "FRAME TITLE id={} title={} icon={}",
                    spec.record_id,
                    spec.title,
                    source
                );
            }
            let pixels = rasterize_frame(spec, raster, &state.frame_text, &icon);
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                Size::from((spec.rect.size.w * raster, spec.rect.size.h * raster)),
                raster,
                Transform::Normal,
                // Headerless frames are transparent inside: claim
                // no opaque regions, or the damage tracker would
                // skip repainting what shows through the client.
                spec.header.then(|| opaque_regions(spec.rect.size, raster)),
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
        spec.rect.loc.x as f64 * scale,
        spec.rect.loc.y as f64 * scale,
    ));
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        &buffer,
        // C9: the frame fades with its window (frame alpha).
        Some(spec.alpha),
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
/// and above everything below the window), with the window's shadow
/// immediately after the frame (below the frame, above everything
/// below the window). Follows the
/// `RoundedCornersElement` insertion pattern: the same pass runs in
/// `collect_nested_elements`, `collect_drm_elements_gles`, and —
/// since C18, when the renderer is generic — `collect_drm_elements`
/// (the Pixman path renders frames and shadows too now).
/// `scale` is the output's fractional scale (C3): the buffers
/// are rasterized at its ceiling (see `display::raster_scale`)
/// and placed at the fractional factor, so a frame at 1.5x is
/// crisp, not a blurry upscale.
/// `origin` is the target output's origin in the space (P3 — (0, 0)
/// for the nested backend and for the primary output): the frame is
/// built from the window's spec (global space coords), translated
/// into the output's local space. A frame whose window is not in
/// this output's scene never matches an element id, so it is built
/// but never inserted — the buffer cache still benefits the output
/// the window is on.
pub fn insert_frame_elements<R, E>(
    state: &mut GenesisState,
    renderer: &mut R,
    elements: Vec<E>,
    scale: f64,
    origin: Point<i32, Logical>,
) -> Vec<E>
where
    R: Renderer + ImportMem,
    R::TextureId: Send + Clone + 'static,
    E: Element + From<FrameElement<R>> + From<ShadowElement<R>>,
{
    let specs = frame_specs(state);
    if specs.is_empty() {
        return elements;
    }
    // Prune buffers of windows that are gone (or no longer framed).
    state
        .frame_buffers
        .retain(|id, _| specs.iter().any(|spec| spec.record_id == *id));
    state
        .shadow_buffers
        .retain(|id, _| specs.iter().any(|spec| spec.record_id == *id));
    let mut by_id: HashMap<Id, FrameElement<R>> = HashMap::new();
    let mut shadows: HashMap<Id, ShadowElement<R>> = HashMap::new();
    for spec in &specs {
        // P3: the frame rect is global; the element is positioned in
        // the output's local space. The cache keys (size, color,
        // active, hover, pressed, title, icon) are position-free,
        // so translating the rect never invalidates a buffer.
        let spec = FrameSpec {
            rect: Rectangle::new(spec.rect.loc - origin, spec.rect.size),
            ..spec.clone()
        };
        if let Some(element) = frame_element(state, renderer, &spec, scale) {
            by_id.insert(spec.id.clone(), element);
            // The shadow rides with the frame: a frame that failed
            // to import this frame gets no shadow either, so a
            // shadow never floats under an invisible window.
            if let Some(shadow) = shadow_element(state, renderer, &spec, scale) {
                shadows.insert(spec.id.clone(), shadow);
            }
        }
    }
    if by_id.is_empty() {
        return elements;
    }
    let mut out = Vec::with_capacity(elements.len() + by_id.len() + shadows.len());
    for element in elements {
        let frame = by_id.remove(element.id());
        let shadow = frame.as_ref().and_then(|_| shadows.remove(element.id()));
        out.push(element);
        if let Some(frame) = frame {
            out.push(E::from(frame));
        }
        if let Some(shadow) = shadow {
            out.push(E::from(shadow));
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
            header: true,
            color: app_frame_color("terminal"),
            active: true,
            high_contrast: false,
            maximized: false,
            hover: None,
            pressed: None,
            title: "Terminal".to_string(),
            app_id: "terminal".to_string(),
            alpha: 1.0,
        }
    }

    /// Rasterize a spec with the real bundled font and a fully
    /// transparent icon (so the fill/glyph tests see no title-bar
    /// overlay from the icon slot).
    fn frame_pixels(spec: &FrameSpec, scale: i32) -> Vec<u8> {
        let text = FrameText::load();
        let icon = Icon {
            pixels: vec![0; 20 * 20 * 4],
            source: IconSource::Monogram,
        };
        rasterize_frame(spec, scale, &text, &icon)
    }

    /// A 20x20 magenta field with a white center pixel, as a test icon.
    fn magenta_icon() -> Icon {
        let mut pixels = vec![0u8; 20 * 20 * 4];
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 0, 255, 255]);
        }
        let center = (10 * 20 + 10) * 4;
        pixels[center..center + 4].copy_from_slice(&[255, 255, 255, 255]);
        Icon {
            pixels,
            source: IconSource::File,
        }
    }

    /// Count pixels in a rect whose color differs from `rgb`
    /// (per-channel tolerance 0 — exact match counts as same).
    fn count_diff(
        pixels: &[u8],
        w: i32,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        rgb: [u8; 3],
    ) -> usize {
        let mut count = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                let px = pixel(pixels, w, x, y);
                if px[0] != rgb[2] || px[1] != rgb[1] || px[2] != rgb[0] {
                    count += 1;
                }
            }
        }
        count
    }

    /// Count pixels in a rect exactly equal to `rgba` ([B, G, R, A]).
    fn count_color(
        pixels: &[u8],
        w: i32,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        rgba: [u8; 4],
    ) -> usize {
        let mut count = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                if pixel(pixels, w, x, y) == rgba {
                    count += 1;
                }
            }
        }
        count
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
        let pixels = frame_pixels(&spec, 1);
        assert_eq!(pixels.len(), 802 * 342 * 4);
        // Title bar, past the title text ("Terminal" ends ~x=111)
        // and away from buttons and corners: Terminal's color.
        assert_eq!(pixel(&pixels, 802, 200, 20), [0x27, 0x18, 0x11, 255]);
        // Content area: the fill is opaque there too (the client
        // surface draws over it).
        assert_eq!(pixel(&pixels, 802, 400, 200), [0x27, 0x18, 0x11, 255]);
        // Outside the radius-10 outer corners: transparent. (The
        // 1px AA fade is centred on the arc, so coverage reaches
        // zero 0.5px outside it.)
        assert_eq!(pixel(&pixels, 802, 1, 1), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 1, 340), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 800, 1), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 800, 340), [0, 0, 0, 0]);
        // Just inside the top-left arc: opaque fill.
        assert_eq!(pixel(&pixels, 802, 20, 20), [0x27, 0x18, 0x11, 255]);
    }

    #[test]
    fn headerless_frame_is_ring_only() {
        // Client-side decoration: an 800x300 client frames to
        // 802x302 (ring on every side, no title bar). The raster is
        // the 1px ring only — interior, toolbar band, and button
        // row all transparent, so the client's own header shows
        // with nothing of Genesis's over or under it.
        let mut spec = terminal_spec();
        spec.header = false;
        spec.rect = Rectangle::new(Point::from((0, 0)), Size::from((802, 302)));
        spec.title = String::new();
        let pixels = frame_pixels(&spec, 1);
        assert_eq!(pixels.len(), 802 * 302 * 4);
        // Interior + the band where the title bar / traffic lights
        // would be: fully transparent (no fill, no buttons, no
        // icon, no title).
        assert_eq!(pixel(&pixels, 802, 400, 150), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 200, 20), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 775, 21), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 23, 20), [0, 0, 0, 0]);
        // The ring: black at 20% (alpha 51) on every edge, exactly
        // the hairline the server-side frame blends over its fill.
        assert_eq!(pixel(&pixels, 802, 400, 0), [0, 0, 0, 51]);
        assert_eq!(pixel(&pixels, 802, 0, 150), [0, 0, 0, 51]);
        assert_eq!(pixel(&pixels, 802, 801, 150), [0, 0, 0, 51]);
        assert_eq!(pixel(&pixels, 802, 400, 301), [0, 0, 0, 51]);
        // Outside the rounded corners: transparent, as server-side.
        assert_eq!(pixel(&pixels, 802, 1, 1), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 802, 800, 300), [0, 0, 0, 0]);
        // No traffic-light colors anywhere in the raster.
        for color in [TRAFFIC_CLOSE, TRAFFIC_MINIMIZE, TRAFFIC_MAXIMIZE] {
            assert_eq!(
                count_color(
                    &pixels,
                    802,
                    0,
                    0,
                    802,
                    302,
                    [color[2], color[1], color[0], 255]
                ),
                0
            );
        }
    }

    #[test]
    fn edge_ring_blends_dark_over_the_fill() {
        let spec = terminal_spec();
        let pixels = frame_pixels(&spec, 1);
        // Left edge, mid-height: black at 20% over #111827.
        // r = 17*0.8 = 14, g = 24*0.8 = 19, b = 39*0.8 = 31.
        assert_eq!(pixel(&pixels, 802, 0, 200), [31, 19, 14, 255]);
        // Top edge, mid-width: the same ring.
        assert_eq!(pixel(&pixels, 802, 400, 0), [31, 19, 14, 255]);
    }

    #[test]
    fn high_contrast_frame_is_black_with_a_white_ring() {
        let mut spec = terminal_spec();
        spec.high_contrast = true;
        spec.color = crate::accessibility::AccessibilityState::hc_title_bg();
        let pixels = frame_pixels(&spec, 1);
        // Title bar fill: black, not Terminal's #111827.
        assert_eq!(pixel(&pixels, 802, 200, 20), [0, 0, 0, 255]);
        // The ring is a full white hairline over the black fill.
        assert_eq!(pixel(&pixels, 802, 0, 200), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 802, 400, 0), [255, 255, 255, 255]);
        // The traffic lights keep their semantic colors.
        assert_eq!(pixel(&pixels, 802, 775, 21), [0x57, 0x5F, 0xFF, 255]);
    }

    #[test]
    fn traffic_lights_render_mac_colors_when_active() {
        let spec = terminal_spec();
        let pixels = frame_pixels(&spec, 1);
        // No hover: the circle centres are the plain macOS colors,
        // no glyph — minimize yellow, maximize green, close red
        // (stored [B, G, R, A]).
        assert_eq!(pixel(&pixels, 802, 719, 21), [0x2E, 0xBC, 0xFE, 255]);
        assert_eq!(pixel(&pixels, 802, 747, 21), [0x40, 0xC8, 0x28, 255]);
        assert_eq!(pixel(&pixels, 802, 775, 21), [0x57, 0x5F, 0xFF, 255]);
        // The maximize glyph is hidden without hover: the ▢ top edge
        // (747, 17) is plain green.
        assert_eq!(pixel(&pixels, 802, 747, 17), [0x40, 0xC8, 0x28, 255]);
        // Between the circles, and outside them: the title color —
        // the circles do not touch.
        assert_eq!(pixel(&pixels, 802, 733, 21), [0x27, 0x18, 0x11, 255]);
        assert_eq!(pixel(&pixels, 802, 770, 10), [0x27, 0x18, 0x11, 255]);
    }

    #[test]
    fn traffic_light_glyphs_appear_on_hover() {
        // Close, hovered: the ✕ centre is black at 55% over the
        // hover-darkened red (224,84,77) → (101,38,35).
        let mut spec = terminal_spec();
        spec.hover = Some(FrameButton::Close);
        let pixels = frame_pixels(&spec, 1);
        assert_eq!(pixel(&pixels, 802, 775, 21), [35, 38, 101, 255]);
        // Minimize, hovered: the − centre is black at 55% over the
        // hover-darkened yellow (224,165,40) — at 75% coverage
        // (the 1.5px bar's edge passes 0.25px from this pixel's
        // centre) → (132,97,24).
        spec.hover = Some(FrameButton::Minimize);
        let pixels = frame_pixels(&spec, 1);
        assert_eq!(pixel(&pixels, 802, 719, 21), [24, 97, 132, 255]);
        // Maximize, hovered: the ▢ top edge (747, 17) carries the
        // glyph at 50% coverage over the hover-darkened green
        // (35,176,56) → (25,128,41).
        spec.hover = Some(FrameButton::Maximize);
        let pixels = frame_pixels(&spec, 1);
        assert_eq!(pixel(&pixels, 802, 747, 17), [41, 128, 25, 255]);
        // The other buttons stay their plain colors under a hover.
        assert_eq!(pixel(&pixels, 802, 719, 21), [0x2E, 0xBC, 0xFE, 255]);
        assert_eq!(pixel(&pixels, 802, 775, 21), [0x57, 0x5F, 0xFF, 255]);
    }

    #[test]
    fn inactive_traffic_lights_are_gray() {
        let mut spec = terminal_spec();
        spec.active = false;
        let pixels = frame_pixels(&spec, 1);
        // All three circles gray (#D6D6D6), as on macOS.
        assert_eq!(pixel(&pixels, 802, 719, 21), [0xD6, 0xD6, 0xD6, 255]);
        assert_eq!(pixel(&pixels, 802, 747, 21), [0xD6, 0xD6, 0xD6, 255]);
        assert_eq!(pixel(&pixels, 802, 775, 21), [0xD6, 0xD6, 0xD6, 255]);
        // The fill itself stays the app color (the checks keep
        // matching per-app header colors on inactive windows too) —
        // past the title text, which ends ~x=111.
        assert_eq!(pixel(&pixels, 802, 200, 20), [0x27, 0x18, 0x11, 255]);
    }

    /// A minimal adoption for the `window_is_active` tests: Browser
    /// record `browser` owns the adopted Chromium record `chromium`.
    fn adoption(browser: u64, chromium: u64) -> Adoption {
        Adoption {
            kind: crate::adoption::AdoptionKind::Browser,
            browser_session: "test".to_string(),
            browser_surface_id: browser,
            chromium_surface_id: chromium,
            chromium_pid: 1234,
            rect: crate::adoption::ContentRect {
                x: 0,
                y: 152,
                w: 800,
                h: 348,
            },
        }
    }

    #[test]
    fn browser_owning_focused_adoption_is_active() {
        // Direct focus: the window itself has keyboard focus.
        assert!(window_is_active(Some(7), 7, &[]));
        // The Browser owns the adopted Chromium surface that has
        // keyboard focus: the Browser is the active app even though
        // keys go to Chromium, so its traffic lights stay colored.
        let adoptions = vec![adoption(7, 9)];
        assert!(window_is_active(Some(9), 7, &adoptions));
    }

    #[test]
    fn browser_is_inactive_without_focus_or_adoption() {
        // No keyboard focus at all.
        assert!(!window_is_active(None, 7, &[]));
        // Focus is on an unrelated window.
        assert!(!window_is_active(Some(5), 7, &[]));
        // Focus is on an adopted Chromium owned by a DIFFERENT
        // Browser window: this Browser is not active.
        let adoptions = vec![adoption(7, 9)];
        assert!(!window_is_active(Some(9), 5, &adoptions));
        // The Browser owns an adoption, but focus is on a window
        // that is not its Chromium surface.
        assert!(!window_is_active(Some(5), 7, &adoptions));
    }

    #[test]
    fn traffic_light_hover_and_pressed_darken() {
        // Inside the close circle but off the ✕ (775, 16): hover
        // darkens the red 12% → (224,84,77); pressed darkens it
        // 25% → (191,71,65).
        let mut spec = terminal_spec();
        spec.hover = Some(FrameButton::Close);
        let pixels = frame_pixels(&spec, 1);
        assert_eq!(pixel(&pixels, 802, 775, 16), [77, 84, 224, 255]);
        // The other buttons stay their plain colors.
        assert_eq!(pixel(&pixels, 802, 719, 21), [0x2E, 0xBC, 0xFE, 255]);
        spec.hover = None;
        spec.pressed = Some(FrameButton::Close);
        let pixels = frame_pixels(&spec, 1);
        assert_eq!(pixel(&pixels, 802, 775, 16), [65, 71, 191, 255]);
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

    #[test]
    fn icon_rect_and_title_start_match_the_layout() {
        assert_eq!(
            icon_rect(),
            Rectangle::new(Point::from((13, 11)), Size::from((20, 20)))
        );
        assert_eq!(TITLE_X, 41);
    }

    #[test]
    fn title_text_renders_in_the_title_bar() {
        let spec = terminal_spec();
        let pixels = frame_pixels(&spec, 1);
        // "Terminal" starts at x=41: the title region holds many
        // glyph pixels (active #FAFAFA) over the Terminal fill.
        let glyphs = count_color(&pixels, 802, 41, 8, 130, 33, [250, 250, 250, 255]);
        assert!(glyphs > 50, "glyph pixels in title region: {glyphs}");
        // Past the title the bar is plain fill again, up to the
        // buttons (which start at x=705).
        assert_eq!(pixel(&pixels, 802, 200, 20), [0x27, 0x18, 0x11, 255]);
        // The title never reaches the button zone.
        assert_eq!(
            count_diff(&pixels, 802, 130, 8, 705, 33, [0x11, 0x18, 0x27]),
            0
        );
    }

    #[test]
    fn inactive_title_dims_to_secondary() {
        let mut spec = terminal_spec();
        spec.active = false;
        let pixels = frame_pixels(&spec, 1);
        // The title glyphs dim to #D1D5DB and no active-white glyph
        // pixel remains in the title region.
        let dimmed = count_color(&pixels, 802, 41, 8, 130, 33, [0xDB, 0xD5, 0xD1, 255]);
        assert!(dimmed > 50, "dimmed glyph pixels: {dimmed}");
        assert_eq!(
            count_color(&pixels, 802, 41, 8, 130, 33, [250, 250, 250, 255]),
            0
        );
    }

    #[test]
    fn icon_blits_at_the_title_bar_left() {
        let spec = terminal_spec();
        let text = FrameText::load();
        let pixels = rasterize_frame(&spec, 1, &text, &magenta_icon());
        // The icon rect is x 13..33, y 11..31: magenta at its corners,
        // white at its center, plain fill just outside it.
        assert_eq!(pixel(&pixels, 802, 13, 11), [255, 0, 255, 255]);
        assert_eq!(pixel(&pixels, 802, 32, 30), [255, 0, 255, 255]);
        assert_eq!(pixel(&pixels, 802, 23, 21), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 802, 12, 20), [0x27, 0x18, 0x11, 255]);
        assert_eq!(pixel(&pixels, 802, 33, 20), [0x27, 0x18, 0x11, 255]);
    }

    #[test]
    fn long_title_truncates_before_the_buttons() {
        let mut spec = terminal_spec();
        spec.title = "A very long window title that must not reach the buttons".to_string();
        let pixels = frame_pixels(&spec, 1);
        // Title pixels exist, but none at or past the control zone
        // (x >= 702): the ellipsis cut holds.
        let glyphs = count_diff(&pixels, 802, 41, 8, 694, 33, [0x11, 0x18, 0x27]);
        assert!(glyphs > 100, "glyph pixels: {glyphs}");
        // The gap between the truncated title (ends ≤ x=694) and the
        // first button (x=705) is plain fill.
        assert_eq!(
            count_diff(&pixels, 802, 694, 8, 705, 33, [0x11, 0x18, 0x27]),
            0
        );
    }

    #[test]
    fn title_and_icon_scale_with_output_scale() {
        let spec = terminal_spec();
        let text = FrameText::load();
        let pixels = rasterize_frame(&spec, 2, &text, &magenta_icon());
        assert_eq!(pixels.len(), 802 * 2 * 342 * 2 * 4);
        // Icon rect doubles: x 26..66, y 22..62.
        assert_eq!(pixel(&pixels, 802 * 2, 26, 22), [255, 0, 255, 255]);
        assert_eq!(pixel(&pixels, 802 * 2, 46, 42), [255, 255, 255, 255]);
        // Title glyphs render at 32px in the doubled title band.
        let glyphs = count_color(&pixels, 802 * 2, 82, 16, 260, 66, [250, 250, 250, 255]);
        assert!(glyphs > 50, "scaled glyph pixels: {glyphs}");
    }

    fn shadow_alpha(pixels: &[u8], w: i32, x: i32, y: i32) -> u8 {
        pixel(pixels, w, x, y)[3]
    }

    #[test]
    fn shadow_rect_expands_frame_with_downward_bias() {
        let frame = Rectangle::new(Point::from((0, 0)), Size::from((802, 342)));
        assert_eq!(
            shadow_rect(frame),
            Rectangle::new(Point::from((-32, -32)), Size::from((866, 414)))
        );
        // The shadow sits lower than it sits high (macOS bias).
        assert!(SHADOW_PAD_BOTTOM > SHADOW_PAD_TOP);
    }

    #[test]
    fn box_blur_preserves_flat_fields() {
        // A flat 255 field stays 255, a flat 0 field stays 0 — the
        // blur neither invents nor destroys alpha.
        let mut scratch = Vec::new();
        let mut src = vec![255u8; 10 * 6];
        let mut dst = vec![0u8; 10 * 6];
        blur_pass(&src, &mut dst, 10, 6, 2, true, &mut scratch);
        blur_pass(&dst, &mut src, 10, 6, 2, false, &mut scratch);
        assert!(src.iter().all(|a| *a == 255));
        let mut src = vec![0u8; 10 * 6];
        blur_pass(&src, &mut dst, 10, 6, 2, true, &mut scratch);
        blur_pass(&dst, &mut src, 10, 6, 2, false, &mut scratch);
        assert!(src.iter().all(|a| *a == 0));
    }

    #[test]
    fn box_blur_fades_a_step_edge() {
        // Left half opaque, right half clear: after a blur the
        // pixels near the edge are strictly between, and the falloff
        // is symmetric about the edge.
        let mut scratch = Vec::new();
        let mut src = vec![0u8; 40 * 4];
        for y in 0..4 {
            for x in 0..20 {
                src[y * 40 + x] = 255;
            }
        }
        let mut dst = vec![0u8; 40 * 4];
        blur_pass(&src, &mut dst, 40, 4, 2, true, &mut scratch);
        // Just left of the edge: faded, not full. Just right of it:
        // present, not zero. Far from the edge: untouched.
        assert!(dst[2 * 40 + 19] > 0 && dst[2 * 40 + 19] < 255);
        assert!(dst[2 * 40 + 20] > 0 && dst[2 * 40 + 20] < 255);
        assert_eq!(dst[2 * 40 + 0], 255);
        assert_eq!(dst[2 * 40 + 39], 0);
        assert_eq!(dst[2 * 40 + 19] + dst[2 * 40 + 20], 255);
    }

    #[test]
    fn shadow_raster_alpha_profile() {
        // Frame 802x342 at scale 1: the shadow buffer is 866x414
        // (32px pads left/right/top, 40 bottom).
        let pixels = rasterize_shadow(Size::from((802, 342)), 1, true);
        assert_eq!(pixels.len(), 866 * 414 * 4);
        // Deep under the window: the active peak alpha.
        assert_eq!(shadow_alpha(&pixels, 866, 433, 203), SHADOW_ALPHA_ACTIVE);
        // Far outside the blur's reach: fully transparent.
        assert_eq!(shadow_alpha(&pixels, 866, 0, 0), 0);
        assert_eq!(shadow_alpha(&pixels, 866, 865, 203), 0);
        // Just outside the frame's right edge: faded, not full and
        // not zero — the soft falloff, not a hard copy.
        let edge = shadow_alpha(&pixels, 866, 840, 203);
        assert!(edge > 0 && edge < SHADOW_ALPHA_ACTIVE, "edge alpha: {edge}");
        // The falloff is symmetric left/right (the downward bias is
        // vertical only).
        assert_eq!(shadow_alpha(&pixels, 866, 25, 203), edge);
        // The shadow is black everywhere (RGB 0); only alpha varies.
        let centre = pixel(&pixels, 866, 433, 203);
        assert_eq!([centre[0], centre[1], centre[2]], [0, 0, 0]);
        // Inactive windows cast the lighter shadow.
        let pixels = rasterize_shadow(Size::from((802, 342)), 1, false);
        assert_eq!(shadow_alpha(&pixels, 866, 433, 203), SHADOW_ALPHA_INACTIVE);
    }

    #[test]
    fn shadow_fades_to_zero_inside_every_border() {
        // Regression: the 16px top pad was inside the blur's 24px
        // support, so the halo clipped at the buffer's top edge in
        // a hard straight band. Every border must now be zero, and
        // the top profile must fade monotonically to it.
        let pixels = rasterize_shadow(Size::from((802, 342)), 1, true);
        let (w, h) = (866, 414);
        for x in 0..w {
            assert_eq!(shadow_alpha(&pixels, w, x, 0), 0, "top border x={x}");
            assert_eq!(shadow_alpha(&pixels, w, x, h - 1), 0, "bottom x={x}");
        }
        for y in 0..h {
            assert_eq!(shadow_alpha(&pixels, w, 0, y), 0, "left border y={y}");
            assert_eq!(shadow_alpha(&pixels, w, w - 1, y), 0, "right y={y}");
        }
        let mut prev = 0;
        for y in 0..=32 {
            let a = shadow_alpha(&pixels, w, 433, y);
            assert!(a >= prev, "top fade not monotonic at y={y}: {a} < {prev}");
            prev = a;
        }
        assert!(prev > 0 && prev < SHADOW_ALPHA_ACTIVE);
    }

    #[test]
    fn corner_coverage_is_centred_and_premultiplied() {
        // A pixel centred exactly on the arc is ~50% covered (the
        // client shader's band), not 100% (the old [0, 1] band).
        let rect = Rectangle::new(
            Point::from((0.0f32, 0.0f32)),
            Size::from((100.0f32, 100.0f32)),
        );
        let cov = rounded_rect_cov(50.0, 0.0, rect, 10.0);
        assert!((cov - 0.5).abs() < 0.01, "arc-centre cov: {cov}");
        assert!(rounded_rect_cov(50.0, -0.6, rect, 10.0) < 0.01);
        assert!(rounded_rect_cov(50.0, 0.6, rect, 10.0) > 0.99);
        // Frame corner pixels are premultiplied: no channel may
        // exceed alpha (full RGB at low alpha fringed bright).
        let spec = terminal_spec();
        let pixels = frame_pixels(&spec, 1);
        for y in 0..12 {
            for x in 0..12 {
                let px = pixel(&pixels, 802, x, y);
                assert!(
                    px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
                    "not premultiplied at ({x},{y}): {px:?}"
                );
            }
        }
        let mut prev = 255u8;
        for i in (0..10).rev() {
            let a = pixel(&pixels, 802, i, i)[3];
            assert!(a <= prev, "corner alpha not monotonic at {i}");
            prev = a;
        }
    }
}
