// SPDX-License-Identifier: GPL-3.0-or-later
//! Window switcher (Phase C6) — Cmd-Tab / Alt-Tab, compositor-rendered.
//!
//! The switcher is a modal overlay: while it is open, keys go to the
//! switcher, never to the focused app (the menu grab's rule), and the
//! scene draws the switcher pill above the windows.
//!
//! Policy (Kevon, 2026-12-05 — see C6-DECISIONS.md): BOTH keys work.
//! Cmd-Tab switches between **apps** (macOS style — one item per app,
//! the app's most-recent window); Alt-Tab switches between **windows**
//! (Windows style — the flat MRU list). The first Tab press opens the
//! switcher with the second item selected (the current window is first
//! in MRU, so the second item is where you land); further Tab presses
//! advance, Shift-Tab / Left goes back, and releasing the held modifier
//! commits. Esc cancels with no focus change. A pointer click on an
//! item commits it.
//!
//! The MRU list (`GenesisState::mru`, most-recent-first) is the
//! switcher's source: it is updated on every keyboard-focus change
//! (`set_keyboard_focus` / `focus_adopted` — see `note_focus`), so the
//! switcher always lists windows in the order the user last looked at
//! them. The switcher is global (macOS): it lists windows from every
//! workspace, and committing to a window on another workspace switches
//! to that workspace first.
//!
//! Rendering follows the menu pattern (`menu.rs`): the pill chrome is
//! a rasterized [`MemoryRenderBuffer`] (rounded pill, labels, selected
//! highlight), cached on the state keyed by the items + selection +
//! raster scale; the thumbnails are live surface elements constrained
//! into their cells (`constrain_as_render_elements`, Fit). A window
//! with no committed buffer yet shows its app icon in the cell
//! instead. Minimized windows show their last content (the surface
//! keeps its last buffer while unmapped).

use smithay::{
    backend::renderer::{
        element::{
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            utils::{constrain_as_render_elements, ConstrainAlign, ConstrainScaleBehavior},
            Element, Id, Kind, RenderElement,
        },
        gles::{GlesError, GlesFrame, GlesRenderer},
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    frame::rounded_rect_cov,
    marker,
    menu::{MENU_ACCENT_FILL, MENU_RING, MENU_SURFACE, MENU_TEXT_PRIMARY},
    server::GenesisState,
};
use smithay::input::keyboard::Keysym;

/// The switcher pill's corner radius (logical px).
pub const SWITCHER_RADIUS: i32 = 12;
/// The pill's outer padding (logical px).
pub const SWITCHER_PAD: i32 = 12;
/// The gap between cells (logical px).
pub const SWITCHER_GAP: i32 = 8;
/// A cell's thumbnail width at full size (logical px); the height is
/// 10/16 of it, plus the label row below.
pub const SWITCHER_CELL_W: i32 = 160;
/// The label row under each thumbnail (logical px).
pub const SWITCHER_LABEL_H: i32 = 24;
/// The label text size (px).
pub const SWITCHER_LABEL_PX: f32 = 13.0;
/// The app-icon fallback size in a cell (logical px).
pub const SWITCHER_ICON_SIZE: i32 = 40;

/// Which list the switcher shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitcherMode {
    /// One item per app (Cmd-Tab, macOS).
    Apps,
    /// One item per window (Alt-Tab, Windows).
    Windows,
}

/// The live switcher state. `items` are registry ids in MRU order;
/// `selected` is the item the release will commit. The held modifier
/// is the mode's (Cmd for apps, Alt for windows — see
/// `is_held_release`), so it is not stored separately.
#[derive(Debug, Clone)]
pub struct SwitcherState {
    pub mode: SwitcherMode,
    pub items: Vec<u64>,
    pub selected: usize,
}

/// The switcher pill's layout: the pill rect and one cell rect per
/// item (thumbnail + label), in global logical space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitcherLayout {
    pub rect: Rectangle<i32, Logical>,
    pub cells: Vec<Rectangle<i32, Logical>>,
}

/// Compute the switcher layout for `count` items on an output with
/// geometry `output_geo`. The pill is centered on the output; cells
/// shrink below the full 160 px width when that many would not fit.
/// Pure, unit-tested.
pub fn switcher_layout(count: usize, output_geo: Rectangle<i32, Logical>) -> SwitcherLayout {
    let output_size = output_geo.size;
    if count == 0 {
        let rect = Rectangle::new(
            Point::from((
                output_geo.loc.x + output_size.w / 2,
                output_geo.loc.y + output_size.h / 2,
            )),
            Size::from((0, 0)),
        );
        return SwitcherLayout {
            rect,
            cells: Vec::new(),
        };
    }
    let avail_w = (output_size.w - 2 * SWITCHER_PAD).max(SWITCHER_CELL_W);
    let total_gap = SWITCHER_GAP * (count as i32 - 1);
    let cell_w = ((avail_w - total_gap) / count as i32).clamp(1, SWITCHER_CELL_W);
    let thumb_h = cell_w * 10 / 16;
    let cell_h = thumb_h + SWITCHER_LABEL_H;
    let pill_w = 2 * SWITCHER_PAD + count as i32 * cell_w + total_gap;
    let pill_h = 2 * SWITCHER_PAD + cell_h;
    let rect = Rectangle::new(
        Point::from((
            output_geo.loc.x + (output_size.w - pill_w) / 2,
            output_geo.loc.y + (output_size.h - pill_h) / 2,
        )),
        Size::from((pill_w, pill_h)),
    );
    let cells = (0..count)
        .map(|i| {
            Rectangle::new(
                Point::from((
                    rect.loc.x + SWITCHER_PAD + i as i32 * (cell_w + SWITCHER_GAP),
                    rect.loc.y + SWITCHER_PAD,
                )),
                Size::from((cell_w, cell_h)),
            )
        })
        .collect();
    SwitcherLayout { rect, cells }
}

/// The thumbnail rect inside a cell (the label row is below it).
pub fn switcher_thumb_rect(cell: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    Rectangle::new(
        cell.loc,
        Size::from((cell.size.w, cell.size.h - SWITCHER_LABEL_H)),
    )
}

/// Which switcher mode a Tab press opens, from the keysym and the
/// current modifier state. `None` when this is not a switcher
/// trigger: the Tab press is not consumed then, and the client gets
/// it. Cmd wins when both Cmd and Alt are held (Cmd is the primary
/// modifier on this keyboard). The keysym (not a raw keycode) is the
/// match: Smithay's `Keycode::raw()` is the evdev code + 8 on both
/// backends (Winit adds 8 to the scancode, libinput adds 8 to the
/// evdev key — the Wayland wl_keyboard convention), so raw evdev
/// numbers never match it; the xkb keysym is backend-independent
/// (see `input::handle_global_key`, which resolves it the same way the
/// menu grab does). `ISO_Left_Tab` is Shift-Tab — the same physical
/// key, and the direction comes from `modifiers.shift` at the call
/// site, not from the keysym.
pub fn switcher_trigger(keysym: Keysym, logo: bool, alt: bool) -> Option<SwitcherMode> {
    if !matches!(keysym, Keysym::Tab | Keysym::ISO_Left_Tab) {
        return None;
    }
    if logo {
        Some(SwitcherMode::Apps)
    } else if alt {
        Some(SwitcherMode::Windows)
    } else {
        None
    }
}

/// Whether a modifier-key release is the held modifier's release for
/// the switcher mode — the release that commits. Keysyms, for the
/// same reason as `switcher_trigger`: a raw keycode is evdev + 8
/// here, and the modifier's keysym is stable across backends.
pub fn is_held_release(keysym: Keysym, mode: SwitcherMode) -> bool {
    match mode {
        SwitcherMode::Apps => matches!(keysym, Keysym::Super_L | Keysym::Super_R),
        SwitcherMode::Windows => matches!(keysym, Keysym::Alt_L | Keysym::Alt_R),
    }
}

/// One switcher item's display identity: the app id and title to
/// show under its thumbnail. An adopted Chromium window shows its
/// Browser window's identity (the user thinks of it as the Browser
/// app, not as Chromium).
pub fn switcher_display(state: &GenesisState, id: u64) -> (String, String) {
    let Some(record) = state.registry.get(id) else {
        return (String::new(), String::new());
    };
    if let Some(adoption) = state.adoption_for_chromium_window(&record.window.clone()) {
        if let Some(browser) = state.registry.get(adoption.browser_surface_id) {
            return (browser.app_id.clone(), browser.title.clone());
        }
    }
    (record.app_id.clone(), record.title.clone())
}

/// The cache key for a rasterized switcher chrome buffer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SwitcherKey {
    mode: u8,
    items: Vec<u64>,
    selected: usize,
    raster: i32,
}

/// One cached switcher chrome buffer.
#[derive(Debug, Clone)]
pub struct CachedSwitcherBuffer {
    key: SwitcherKey,
    buffer: MemoryRenderBuffer,
}

/// One rendered switcher pill: the cached [`MemoryRenderBuffer`] as a
/// [`RenderElement`], following the `MenuElement` pattern in
/// `menu.rs`.
pub struct SwitcherElement {
    inner: MemoryRenderBufferRenderElement<GlesRenderer>,
}

impl SwitcherElement {
    fn new(inner: MemoryRenderBufferRenderElement<GlesRenderer>) -> Self {
        Self { inner }
    }
}

impl Element for SwitcherElement {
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
        scale: Scale<f64>,
    ) -> smithay::backend::renderer::utils::OpaqueRegions<i32, Physical> {
        self.inner.opaque_regions(scale)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for SwitcherElement {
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

/// The opaque regions of a switcher buffer: the pill rect minus the
/// four corner squares (the radius-12 arc passes through them — the
/// same shape as the menu's `menu_opaque_regions`).
fn switcher_opaque_regions(size: Size<i32, Logical>, scale: i32) -> Vec<Rectangle<i32, Buffer>> {
    let r = SWITCHER_RADIUS * scale;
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

/// Blend `color` over the pixel at (x, y) at coverage `a` (0..1),
/// leaving the alpha channel untouched.
fn blend_pixel(pixels: &mut [u8], buf_w: i32, buf_h: i32, x: i32, y: i32, color: [u8; 3], a: f32) {
    if x < 0 || y < 0 || x >= buf_w || y >= buf_h || a <= 0.0 {
        return;
    }
    let off = ((y * buf_w + x) * 4) as usize;
    pixels[off] = crate::text::blend_channel(color[2], a, pixels[off]);
    pixels[off + 1] = crate::text::blend_channel(color[1], a, pixels[off + 1]);
    pixels[off + 2] = crate::text::blend_channel(color[0], a, pixels[off + 2]);
}

/// Fill a rounded rect (buffer pixels) with `color`, blended over
/// the existing pixels at the AA coverage.
fn fill_rounded_rect(
    pixels: &mut [u8],
    buf_w: i32,
    buf_h: i32,
    rect: Rectangle<i32, Buffer>,
    radius: f32,
    color: [u8; 3],
) {
    let rect_f = Rectangle::<f32, Buffer>::new(
        Point::from((rect.loc.x as f32, rect.loc.y as f32)),
        Size::from((rect.size.w as f32, rect.size.h as f32)),
    );
    for row in rect.loc.y..(rect.loc.y + rect.size.h) {
        for col in rect.loc.x..(rect.loc.x + rect.size.w) {
            let cov = rounded_rect_cov(col as f32 + 0.5, row as f32 + 0.5, rect_f, radius);
            if cov > 0.0 {
                blend_pixel(pixels, buf_w, buf_h, col, row, color, cov);
            }
        }
    }
}

/// Blit a 20x20 app icon into the cell, scaled to `SWITCHER_ICON_SIZE`
/// by nearest-neighbour (the icon is a 20x20 RGBA buffer; the cell
/// fallback shows it at 2x). The icon pixels are straight-alpha RGBA;
/// the blit blends over the pill surface at the pixel alpha.
fn blit_icon(
    pixels: &mut [u8],
    buf_w: i32,
    buf_h: i32,
    icon_pixels: &[u8],
    dst: Rectangle<i32, Buffer>,
) {
    let src_w = 20i32;
    let src_h = 20i32;
    if dst.size.w <= 0 || dst.size.h <= 0 || icon_pixels.len() < (src_w * src_h * 4) as usize {
        return;
    }
    for row in 0..dst.size.h {
        for col in 0..dst.size.w {
            let sx = (col * src_w / dst.size.w).clamp(0, src_w - 1);
            let sy = (row * src_h / dst.size.h).clamp(0, src_h - 1);
            let soff = ((sy * src_w + sx) * 4) as usize;
            let a = icon_pixels[soff + 3] as f32 / 255.0;
            if a <= 0.0 {
                continue;
            }
            let x = dst.loc.x + col;
            let y = dst.loc.y + row;
            if x < 0 || y < 0 || x >= buf_w || y >= buf_h {
                continue;
            }
            let off = ((y * buf_w + x) * 4) as usize;
            let rgb = [
                icon_pixels[soff],
                icon_pixels[soff + 1],
                icon_pixels[soff + 2],
            ];
            pixels[off] = crate::text::blend_channel(rgb[2], a, pixels[off]);
            pixels[off + 1] = crate::text::blend_channel(rgb[1], a, pixels[off + 1]);
            pixels[off + 2] = crate::text::blend_channel(rgb[0], a, pixels[off + 2]);
        }
    }
}

/// Rasterize the switcher chrome into `[B, G, R, A]` buffer pixels
/// (the `frame.rs` convention), at `scale`, for `layout`: the pill
/// (dark surface + 1px hairline ring, the menu's surface), the
/// selected cell's violet highlight, each cell's label (app name,
/// truncated to the cell width), and — for cells whose window has no
/// thumbnail — the app icon at 2x. The thumbnails themselves are
/// live elements drawn above this buffer, not part of it.
#[allow(clippy::too_many_arguments)]
fn rasterize_switcher(
    layout: &SwitcherLayout,
    labels: &[String],
    selected: usize,
    has_thumbnail: &[bool],
    icon_pixels: &[Option<Vec<u8>>],
    scale: i32,
    menu_text: &crate::text::MenuText,
) -> Vec<u8> {
    let size = layout.rect.size;
    let buf_w = size.w * scale;
    let buf_h = size.h * scale;
    let mut pixels = vec![0u8; (buf_w * buf_h * 4) as usize];
    let pill = Rectangle::<i32, Buffer>::new(Point::from((0, 0)), Size::from((buf_w, buf_h)));
    fill_rounded_rect(
        &mut pixels,
        buf_w,
        buf_h,
        pill,
        SWITCHER_RADIUS as f32 * scale as f32,
        MENU_SURFACE,
    );
    // The 1px hairline ring: the outer coverage minus the inner
    // coverage, blended white at 0x14 — the menu's ring.
    let ring_outer = SWITCHER_RADIUS as f32 * scale as f32;
    let ring_inner = ((SWITCHER_RADIUS - 1).max(0)) as f32 * scale as f32;
    let pill_f = Rectangle::<f32, Buffer>::new(
        Point::from((0.0, 0.0)),
        Size::from((buf_w as f32, buf_h as f32)),
    );
    for row in 0..buf_h {
        for col in 0..buf_w {
            let cov_out = rounded_rect_cov(col as f32 + 0.5, row as f32 + 0.5, pill_f, ring_outer);
            let cov_in = rounded_rect_cov(col as f32 + 0.5, row as f32 + 0.5, pill_f, ring_inner);
            let ring = (cov_out - cov_in).clamp(0.0, 1.0) * 0x14 as f32 / 255.0;
            if ring > 0.0 {
                blend_pixel(&mut pixels, buf_w, buf_h, col, row, MENU_RING, ring);
            }
        }
    }
    for (i, cell) in layout.cells.iter().enumerate() {
        let cell_buf = Rectangle::<i32, Buffer>::new(
            Point::from((
                (cell.loc.x - layout.rect.loc.x) * scale,
                (cell.loc.y - layout.rect.loc.y) * scale,
            )),
            Size::from((cell.size.w * scale, cell.size.h * scale)),
        );
        if i == selected {
            fill_rounded_rect(
                &mut pixels,
                buf_w,
                buf_h,
                cell_buf,
                8.0 * scale as f32,
                MENU_ACCENT_FILL,
            );
        }
        if !has_thumbnail.get(i).copied().unwrap_or(false) {
            if let Some(Some(icon)) = icon_pixels.get(i) {
                let icon_dst = Rectangle::<i32, Buffer>::new(
                    Point::from((
                        cell_buf.loc.x + (cell_buf.size.w - SWITCHER_ICON_SIZE * scale) / 2,
                        cell_buf.loc.y
                            + (cell_buf.size.h
                                - SWITCHER_LABEL_H * scale
                                - SWITCHER_ICON_SIZE * scale)
                                / 2,
                    )),
                    Size::from((SWITCHER_ICON_SIZE * scale, SWITCHER_ICON_SIZE * scale)),
                );
                blit_icon(&mut pixels, buf_w, buf_h, icon, icon_dst);
            }
        }
        let label = labels.get(i).cloned().unwrap_or_default();
        if !label.is_empty() {
            let max_w = (cell.size.w - 8) as f32 * scale as f32;
            let truncated = menu_text.truncate(&label, max_w, SWITCHER_LABEL_PX * scale as f32);
            let width = menu_text.measure(&truncated, SWITCHER_LABEL_PX * scale as f32);
            let origin_x = cell_buf.loc.x as f32 + (cell_buf.size.w as f32 - width) / 2.0;
            let baseline = cell_buf.loc.y as f32 + cell_buf.size.h as f32
                - SWITCHER_LABEL_H as f32 * scale as f32
                + menu_text.baseline_offset(
                    SWITCHER_LABEL_PX * scale as f32,
                    SWITCHER_LABEL_H as f32 * scale as f32,
                );
            menu_text.draw_line(
                &mut pixels,
                buf_w,
                buf_h,
                &truncated,
                SWITCHER_LABEL_PX * scale as f32,
                origin_x,
                baseline,
                MENU_TEXT_PRIMARY,
            );
        }
    }
    pixels
}

/// The switcher items for a mode, from the MRU list: the flat MRU
/// (windows mode) or one item per app — each app's most-recent
/// window (apps mode). Only windows that still exist (in the
/// registry) are listed. The current window is first in MRU, so the
/// caller opens with the second item selected.
pub(crate) fn switcher_items(state: &GenesisState, mode: SwitcherMode) -> Vec<u64> {
    match mode {
        SwitcherMode::Windows => state
            .mru
            .iter()
            .copied()
            .filter(|id| state.registry.get(*id).is_some())
            .collect(),
        SwitcherMode::Apps => {
            let mut seen: Vec<String> = Vec::new();
            let mut items = Vec::new();
            for id in &state.mru {
                let Some(record) = state.registry.get(*id) else {
                    continue;
                };
                // The app key is the app id, falling back to the
                // session (an app that never set an app id still
                // groups with itself, not with every other
                // app-id-less window).
                let (app_id, _) = switcher_display(state, *id);
                let key = if app_id.is_empty() {
                    format!("session:{}", record.session)
                } else {
                    format!("app:{app_id}")
                };
                if seen.contains(&key) {
                    continue;
                }
                seen.push(key);
                items.push(*id);
            }
            items
        }
    }
}

impl GenesisState {
    /// Record a keyboard-focus change in the MRU list (most-recent
    /// first). Called from `set_keyboard_focus` and `focus_adopted`
    /// — the two places keyboard focus moves. A window already in
    /// the list moves to the front; the list is unbounded (it holds
    /// one entry per live window at most — dead ids are pruned in
    /// `reconcile_surfaces`).
    pub fn note_focus(&mut self, id: u64) {
        if self.registry.get(id).is_none() {
            return;
        }
        self.mru.retain(|mru| *mru != id);
        self.mru.insert(0, id);
    }

    /// Open the switcher in `mode`. A no-op when there are no
    /// windows to switch between (the switcher never opens empty).
    /// The first Tab press already advanced once (see the module
    /// docs), so the selection starts on the second item.
    pub fn switcher_open(&mut self, mode: SwitcherMode) {
        if self.is_locked() {
            return;
        }
        self.take_open_menu();
        self.overview_close();
        // An in-progress touch sequence is cancelled to its client
        // (a no-op when none is active): the switcher is modal, and
        // the client must not keep a touch point it will never see
        // released.
        let touch = self.touch.clone();
        touch.cancel(self);
        let items = switcher_items(self, mode);
        if items.is_empty() {
            return;
        }
        let selected = if items.len() > 1 { 1 } else { 0 };
        let count = items.len();
        self.switcher = Some(SwitcherState {
            mode,
            items,
            selected,
        });
        self.needs_redraw = true;
        marker!(
            "SWITCHER OPEN mode={} items={count}",
            match mode {
                SwitcherMode::Apps => "apps",
                SwitcherMode::Windows => "windows",
            }
        );
    }

    /// Advance the selection (Tab) or go back (Shift-Tab / Left).
    pub fn switcher_advance(&mut self, forward: bool) {
        let Some(switcher) = &mut self.switcher else {
            return;
        };
        if switcher.items.is_empty() {
            return;
        }
        let len = switcher.items.len();
        switcher.selected = if forward {
            (switcher.selected + 1) % len
        } else {
            (switcher.selected + len - 1) % len
        };
        let id = switcher.items[switcher.selected];
        self.needs_redraw = true;
        marker!("SWITCHER SELECT id={id}");
    }

    /// Commit the selected item: switch to its workspace when it is
    /// not the current one, then raise + focus it. The MRU update
    /// in `set_keyboard_focus` puts it first.
    pub fn switcher_commit(&mut self) {
        let Some(switcher) = self.switcher.take() else {
            return;
        };
        let Some(&id) = switcher.items.get(switcher.selected) else {
            return;
        };
        let Some(window) = self.registry.get(id).map(|record| record.window.clone()) else {
            return;
        };
        if let Some(workspace) = self.workspace_of(id) {
            if workspace != self.workspaces.current {
                self.workspace_switch(workspace);
            }
        }
        if self.manager_is_minimized(id) {
            self.manager_set_minimized(id, false);
        }
        self.space.raise_element(&window, true);
        self.set_keyboard_focus(Some(&window));
        self.needs_redraw = true;
        marker!("SWITCHER COMMIT id={id}");
    }

    /// Commit a specific item by id (a pointer click picks what it
    /// points at, not the keyboard-selected item): select it, then
    /// commit as usual.
    pub fn switcher_commit_id(&mut self, id: u64) {
        if let Some(switcher) = &mut self.switcher {
            if let Some(index) = switcher.items.iter().position(|item| *item == id) {
                switcher.selected = index;
            }
        }
        self.switcher_commit();
    }

    /// Cancel the switcher with no focus change.
    pub fn switcher_cancel(&mut self) {
        if self.switcher.take().is_some() {
            self.needs_redraw = true;
            marker!("SWITCHER CANCEL");
        }
    }

    /// The switcher item under a pointer location (global logical
    /// space), if the switcher is open and the point is inside a
    /// cell. The label row is part of the cell (a click on the label
    /// picks the item too).
    pub fn switcher_item_at(&self, location: Point<f64, Logical>) -> Option<u64> {
        let switcher = self.switcher.as_ref()?;
        let output_geo = self.primary_output_geo();
        let layout = switcher_layout(switcher.items.len(), output_geo);
        for (i, cell) in layout.cells.iter().enumerate() {
            let inside = location.x >= cell.loc.x as f64
                && location.x < (cell.loc.x + cell.size.w) as f64
                && location.y >= cell.loc.y as f64
                && location.y < (cell.loc.y + cell.size.h) as f64;
            if inside {
                return switcher.items.get(i).copied();
            }
        }
        None
    }
}

/// The live thumbnail elements for the switcher, one per item that
/// has a committed buffer, plus the chrome element — front-to-back
/// order (thumbnails first, chrome behind them, the scene after).
/// Returns the elements and, per item, whether it got a thumbnail
/// (the chrome needs that for the icon fallback).
pub fn switcher_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<E>
where
    E: Element + From<SwitcherElement> + From<crate::overview::ThumbnailElement>,
{
    let Some(switcher) = state.switcher.clone() else {
        return Vec::new();
    };
    let layout = switcher_layout(switcher.items.len(), output_geo);
    let mut thumbnails: Vec<E> = Vec::new();
    let mut has_thumbnail: Vec<bool> = Vec::with_capacity(switcher.items.len());
    for (i, &id) in switcher.items.iter().enumerate() {
        let Some(record) = state.registry.get(id) else {
            has_thumbnail.push(false);
            continue;
        };
        let window = record.window.clone();
        // A window's scene location is gone while it is unmapped
        // (minimized, or on another workspace) — but the surface
        // keeps its last buffer, so the thumbnail constrains from
        // the saved location instead. A window with neither has
        // nothing to show, and the chrome draws its app icon.
        let location = state
            .space
            .element_location(&window)
            .or_else(|| state.manager_saved_location(id));
        let Some(location) = location else {
            has_thumbnail.push(false);
            continue;
        };
        let geometry = window.geometry();
        let cell = layout.cells[i];
        let thumb = switcher_thumb_rect(cell);
        let reference = Rectangle::<i32, Physical>::new(
            Point::from((
                (location.x as f64 * scale) as i32,
                (location.y as f64 * scale) as i32,
            )),
            Size::from((
                (geometry.size.w as f64 * scale) as i32,
                (geometry.size.h as f64 * scale) as i32,
            )),
        );
        let constrain = Rectangle::<i32, Physical>::new(
            Point::from((
                ((thumb.loc.x - output_geo.loc.x) as f64 * scale) as i32,
                ((thumb.loc.y - output_geo.loc.y) as f64 * scale) as i32,
            )),
            Size::from((
                (thumb.size.w as f64 * scale) as i32,
                (thumb.size.h as f64 * scale) as i32,
            )),
        );
        let origin = Point::<i32, Physical>::from((
            (location.x as f64 * scale) as i32,
            (location.y as f64 * scale) as i32,
        ));
        let elements: Vec<crate::overview::ThumbnailElement> = constrain_as_render_elements(
            &window,
            renderer,
            origin,
            1.0,
            constrain,
            reference,
            ConstrainScaleBehavior::Fit,
            ConstrainAlign::CENTER,
            Scale::from(scale),
        )
        .collect();
        has_thumbnail.push(!elements.is_empty());
        thumbnails.extend(elements.into_iter().map(E::from));
    }
    let mut out: Vec<E> = Vec::with_capacity(thumbnails.len() + 1);
    out.extend(thumbnails);
    if let Some(chrome) = switcher_chrome_element(
        state,
        renderer,
        &layout,
        &switcher,
        &has_thumbnail,
        scale,
        output_geo,
    ) {
        out.push(E::from(chrome));
    }
    out
}

/// The switcher chrome element (the rasterized pill), translated
/// into the output's local space. `None` when there is nothing to
/// draw (no items) or the buffer cannot be built.
fn switcher_chrome_element(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    layout: &SwitcherLayout,
    switcher: &SwitcherState,
    has_thumbnail: &[bool],
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Option<SwitcherElement> {
    if layout.cells.is_empty() {
        return None;
    }
    let raster = crate::display::raster_scale(scale);
    let key = SwitcherKey {
        mode: match switcher.mode {
            SwitcherMode::Apps => 0,
            SwitcherMode::Windows => 1,
        },
        items: switcher.items.clone(),
        selected: switcher.selected,
        raster,
    };
    // The identities are computed first (an immutable borrow), so
    // the icon lookup below can take `icon_cache` mutably without
    // fighting a whole-state borrow.
    let identities: Vec<(String, String)> = switcher
        .items
        .iter()
        .map(|&id| switcher_display(state, id))
        .collect();
    let labels: Vec<String> = identities
        .iter()
        .map(|(app_id, title)| crate::text::FrameText::display_title(title, app_id))
        .collect();
    let icon_pixels: Vec<Option<Vec<u8>>> = identities
        .iter()
        .enumerate()
        .map(|(i, (app_id, title))| {
            if has_thumbnail.get(i).copied().unwrap_or(false) {
                return None;
            }
            let icon = state.icon_cache.icon_for(app_id, title, &state.frame_text);
            Some(icon.pixels.clone())
        })
        .collect();
    let buffer = match state.switcher_buffers.get("switcher") {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            let pixels = rasterize_switcher(
                layout,
                &labels,
                switcher.selected,
                has_thumbnail,
                &icon_pixels,
                raster,
                &state.menu_text,
            );
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                smithay::backend::allocator::Fourcc::Argb8888,
                Size::from((layout.rect.size.w * raster, layout.rect.size.h * raster)),
                raster,
                Transform::Normal,
                Some(switcher_opaque_regions(layout.rect.size, raster)),
            );
            state.switcher_buffers.insert(
                "switcher".to_string(),
                CachedSwitcherBuffer {
                    buffer: buffer.clone(),
                    key,
                },
            );
            buffer
        }
    };
    let local = Rectangle::new(layout.rect.loc - output_geo.loc, layout.rect.size);
    let location =
        Point::<f64, Physical>::from((local.loc.x as f64 * scale, local.loc.y as f64 * scale));
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        &buffer,
        None,
        None,
        Some(local.size),
        Kind::Unspecified,
    )
    .ok()
    .map(SwitcherElement::new)
}

/// The switcher overlay elements, inserted at the front of the
/// scene's element list (topmost) — thumbnails first, chrome behind
/// them. A no-op when the switcher is closed. Follows the
/// `insert_menu_elements` shape (generic over the scene enum).
pub fn insert_switcher_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    elements: Vec<E>,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<E>
where
    E: Element + From<SwitcherElement> + From<crate::overview::ThumbnailElement>,
{
    if state.switcher.is_none() || state.is_locked() {
        return elements;
    }
    let mut overlay = switcher_elements(state, renderer, scale, output_geo);
    let mut out = Vec::with_capacity(overlay.len() + elements.len());
    out.append(&mut overlay);
    out.extend(elements);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    fn output() -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((0, 0)), Size::from((1280, 800)))
    }

    #[test]
    fn trigger_cmd_tab_is_apps() {
        assert_eq!(
            switcher_trigger(Keysym::Tab, true, false),
            Some(SwitcherMode::Apps)
        );
    }

    #[test]
    fn trigger_alt_tab_is_windows() {
        assert_eq!(
            switcher_trigger(Keysym::Tab, false, true),
            Some(SwitcherMode::Windows)
        );
    }

    #[test]
    fn trigger_cmd_wins_when_both_held() {
        assert_eq!(
            switcher_trigger(Keysym::Tab, true, true),
            Some(SwitcherMode::Apps)
        );
    }

    #[test]
    fn trigger_tab_alone_is_nothing() {
        assert_eq!(switcher_trigger(Keysym::Tab, false, false), None);
    }

    #[test]
    fn trigger_other_keys_are_nothing() {
        assert_eq!(switcher_trigger(Keysym::Return, true, false), None);
        assert_eq!(switcher_trigger(Keysym::F3, false, false), None);
    }

    #[test]
    fn held_release_matches_the_mode() {
        assert!(is_held_release(Keysym::Super_L, SwitcherMode::Apps));
        assert!(is_held_release(Keysym::Super_R, SwitcherMode::Apps));
        assert!(!is_held_release(Keysym::Alt_L, SwitcherMode::Apps));
        assert!(is_held_release(Keysym::Alt_L, SwitcherMode::Windows));
        assert!(is_held_release(Keysym::Alt_R, SwitcherMode::Windows));
        assert!(!is_held_release(Keysym::Super_L, SwitcherMode::Windows));
    }

    #[test]
    fn layout_centers_a_single_item() {
        let layout = switcher_layout(1, output());
        assert_eq!(layout.cells.len(), 1);
        let cell = layout.cells[0];
        assert_eq!(cell.size.w, SWITCHER_CELL_W);
        assert_eq!(cell.size.h, SWITCHER_CELL_W * 10 / 16 + SWITCHER_LABEL_H);
        // Centered: pill left + pill width / 2 == output center.
        assert_eq!(
            layout.rect.loc.x + layout.rect.size.w / 2,
            640,
            "pill is horizontally centered"
        );
        assert_eq!(
            layout.rect.loc.y + layout.rect.size.h / 2,
            400,
            "pill is vertically centered"
        );
    }

    #[test]
    fn layout_cells_shrink_to_fit_many_items() {
        // 10 items at full width would need 10*160 + 9*8 + 24 = 1696
        // px — wider than the 1280 output, so cells shrink.
        let layout = switcher_layout(10, output());
        assert_eq!(layout.cells.len(), 10);
        assert!(layout.rect.size.w <= 1280);
        assert_eq!(
            layout.rect.loc.x + layout.rect.size.w,
            1280 - layout.rect.loc.x
        );
        for cell in &layout.cells {
            assert!(cell.size.w < SWITCHER_CELL_W);
            assert!(cell.size.w > 0);
        }
    }

    #[test]
    fn layout_zero_items_is_empty() {
        let layout = switcher_layout(0, output());
        assert!(layout.cells.is_empty());
        assert_eq!(layout.rect.size.w, 0);
    }

    #[test]
    fn layout_follows_a_nonzero_output_offset() {
        let geo = Rectangle::new(Point::from((1280, 0)), Size::from((1280, 800)));
        let layout = switcher_layout(1, geo);
        assert_eq!(
            layout.rect.loc.x + layout.rect.size.w / 2,
            1280 + 640,
            "pill is centered on the second output"
        );
    }

    #[test]
    fn thumb_rect_is_the_cell_minus_the_label_row() {
        let layout = switcher_layout(2, output());
        let thumb = switcher_thumb_rect(layout.cells[0]);
        assert_eq!(thumb.loc, layout.cells[0].loc);
        assert_eq!(thumb.size.w, layout.cells[0].size.w);
        assert_eq!(thumb.size.h, layout.cells[0].size.h - SWITCHER_LABEL_H);
    }
}
