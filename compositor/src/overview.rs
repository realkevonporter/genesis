// SPDX-License-Identifier: GPL-3.0-or-later
//! Overview / Exposé (Phase C6) — scaled live window thumbnails.
//!
//! F3 (or a three-finger swipe up on the trackpad) opens the
//! overview: every window of the current workspace, scaled live into
//! a grid, over a dimmed desktop. Clicking a thumbnail (or
//! arrowing to it and pressing Enter) raises + focuses it and closes
//! the overview. Dragging a thumbnail to the screen's left or right
//! edge moves the window to the adjacent workspace.
//!
//! Policy (Kevon, 2026-12-05 — see C6-DECISIONS.md): F3 AND
//! three-finger swipe up open it; NO hot corner. The overview is
//! per-output (in extend mode each output shows its own windows);
//! the workspace model is global, the overview is not.
//!
//! Rendering follows the menu pattern (`menu.rs`): one cached
//! [`MemoryRenderBuffer`] per output covers the dim + the per-cell
//! labels + the hover highlight; the thumbnails are live surface
//! elements constrained into their cells
//! (`constrain_as_render_elements`, Fit). While a thumbnail is being
//! dragged, its constrain rect follows the pointer (the chrome stays
//! put). A window with no committed buffer yet shows its app icon in
//! the cell instead. Minimized windows show their last content (the
//! surface keeps its last buffer while unmapped).
//!
//! The overview is modal like the switcher: keys go to the overview
//! while it is open, and the pointer is routed to its cells (a
//! pointer press on empty space does NOT pass through to the windows
//! underneath — the overview eats it, macOS-style).

use std::collections::HashMap;

use smithay::{
    backend::{
        allocator::Fourcc,
        input::TouchSlot,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                utils::{constrain_as_render_elements, ConstrainAlign, ConstrainScaleBehavior},
                Element, Id, Kind, RenderElement,
            },
            gles::{GlesError, GlesFrame, GlesRenderer},
        },
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    frame::rounded_rect_cov,
    marker,
    menu::{MENU_SURFACE, MENU_TEXT_PRIMARY},
    server::GenesisState,
    switcher::switcher_display,
};

/// A constrained live-window thumbnail element: a window's surface
/// tree, rescaled + relocated + cropped into its cell. This is the
/// concrete type `constrain_as_render_elements` produces for a
/// `Window` under the GLES renderer.
pub type ThumbnailElement = smithay::backend::renderer::element::utils::CropRenderElement<
    smithay::backend::renderer::element::utils::RelocateRenderElement<
        smithay::backend::renderer::element::utils::RescaleRenderElement<
            smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement<GlesRenderer>,
        >,
    >,
>;

/// The overview grid's outer padding (logical px).
pub const OVERVIEW_PAD: i32 = 48;
/// The gap between cells (logical px).
pub const OVERVIEW_GAP: i32 = 16;
/// The label row under each thumbnail (logical px).
pub const OVERVIEW_LABEL_H: i32 = 28;
/// The label text size (px).
pub const OVERVIEW_LABEL_PX: f32 = 13.0;
/// The dim's alpha over the desktop (0..255).
pub const OVERVIEW_DIM_ALPHA: u8 = 140;
/// The drag edge: a pointer release within this many logical px of
/// the screen's left/right edge moves the window to that workspace.
pub const OVERVIEW_DRAG_EDGE_PX: i32 = 64;
/// The movement below which a press + release is a click (pick),
/// not a drag (logical px).
pub const OVERVIEW_CLICK_PX: f64 = 8.0;
/// A three-finger swipe up must travel this far (logical px),
/// predominantly vertical, to open the overview.
pub const SWIPE_UP_PX: f64 = 100.0;

/// The overview grid's layout: the grid rect and one cell rect per
/// item (thumbnail + label row), in global logical space, plus the
/// column count (arrow-key navigation moves by `cols` per row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewLayout {
    pub rect: Rectangle<i32, Logical>,
    pub cells: Vec<Rectangle<i32, Logical>>,
    pub cols: usize,
}

/// Compute the overview layout for `count` items on an output with
/// geometry `output_geo`. The grid is centered on the output; cells
/// are uniform (the thumbnails inside are aspect-preserved by the Fit
/// constrain). The column count is the one whose cells best match the
/// output's aspect ratio (a 2x2 grid for 4 windows on a 16:10
/// screen, 3x2 for 6). Pure, unit-tested.
pub fn overview_layout(count: usize, output_geo: Rectangle<i32, Logical>) -> OverviewLayout {
    let output_size = output_geo.size;
    if count == 0 {
        let rect = Rectangle::new(
            Point::from((
                output_geo.loc.x + output_size.w / 2,
                output_geo.loc.y + output_size.h / 2,
            )),
            Size::from((0, 0)),
        );
        return OverviewLayout {
            rect,
            cells: Vec::new(),
            cols: 0,
        };
    }
    let avail_w = (output_size.w - 2 * OVERVIEW_PAD).max(1);
    let avail_h = (output_size.h - 2 * OVERVIEW_PAD).max(1);
    let output_aspect = avail_w as f64 / avail_h as f64;
    let mut best = (1usize, count);
    let mut best_err = f64::MAX;
    for cols in 1..=count {
        let rows = count.div_ceil(cols);
        let cell_w = avail_w as f64 / cols as f64;
        let cell_h = avail_h as f64 / rows as f64;
        let err = (cell_w / cell_h - output_aspect).abs();
        if err < best_err {
            best_err = err;
            best = (cols, rows);
        }
    }
    let (cols, rows) = best;
    let cell_w = (avail_w - OVERVIEW_GAP * (cols as i32 - 1)) / cols as i32;
    let cell_h = (avail_h - OVERVIEW_GAP * (rows as i32 - 1)) / rows as i32;
    let grid_w = cols as i32 * cell_w + OVERVIEW_GAP * (cols as i32 - 1);
    let grid_h = rows as i32 * cell_h + OVERVIEW_GAP * (rows as i32 - 1);
    let rect = Rectangle::new(
        Point::from((
            output_geo.loc.x + (output_size.w - grid_w) / 2,
            output_geo.loc.y + (output_size.h - grid_h) / 2,
        )),
        Size::from((grid_w, grid_h)),
    );
    let cells = (0..count)
        .map(|i| {
            let col = i % cols;
            let row = i / cols;
            Rectangle::new(
                Point::from((
                    rect.loc.x + col as i32 * (cell_w + OVERVIEW_GAP),
                    rect.loc.y + row as i32 * (cell_h + OVERVIEW_GAP),
                )),
                Size::from((cell_w, cell_h)),
            )
        })
        .collect();
    OverviewLayout { rect, cells, cols }
}

/// The thumbnail rect inside a cell (the label row is below it).
pub fn overview_thumb_rect(cell: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    Rectangle::new(
        cell.loc,
        Size::from((cell.size.w, cell.size.h - OVERVIEW_LABEL_H)),
    )
}

/// An in-progress overview drag: the window being dragged and the
/// pointer's start/current positions (global logical space).
#[derive(Debug, Clone)]
pub struct OverviewDrag {
    pub surface_id: u64,
    pub start: Point<f64, Logical>,
    pub current: Point<f64, Logical>,
}

/// The overview's live state: which cell is hovered and any drag in
/// progress. `None` on the state means the overview is closed.
#[derive(Debug, Clone)]
pub struct OverviewState {
    pub hovered: Option<usize>,
    pub drag: Option<OverviewDrag>,
}

/// The outcome of an overview drag's release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverviewDragEnd {
    /// A click (no real movement): pick the window.
    Pick(u64),
    /// Dragged to an edge: move the window to that workspace.
    MoveTo(u64, usize),
    /// Dragged nowhere in particular: nothing happens.
    None,
}

/// The cache key for a rasterized overview chrome buffer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OverviewKey {
    items: Vec<u64>,
    hovered: Option<usize>,
    raster: i32,
}

/// One cached overview chrome buffer.
#[derive(Debug, Clone)]
pub struct CachedOverviewBuffer {
    key: OverviewKey,
    buffer: MemoryRenderBuffer,
}

/// One rendered overview chrome buffer: the dim + labels + hover
/// highlight, covering the whole output. Follows the `MenuElement`
/// pattern in `menu.rs`.
pub struct OverviewElement {
    inner: MemoryRenderBufferRenderElement<GlesRenderer>,
}

impl OverviewElement {
    fn new(inner: MemoryRenderBufferRenderElement<GlesRenderer>) -> Self {
        Self { inner }
    }
}

impl Element for OverviewElement {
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

impl RenderElement<GlesRenderer> for OverviewElement {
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

/// The windows the overview shows on an output: the current
/// workspace's windows whose geometry overlaps `output_geo`
/// (per-output, like the popup elements). The order is the
/// workspace's window order.
pub fn overview_items(state: &GenesisState, output_geo: Rectangle<i32, Logical>) -> Vec<u64> {
    state
        .workspaces
        .current_windows()
        .to_vec()
        .into_iter()
        .filter(|&id| {
            let Some(record) = state.registry.get(id) else {
                return false;
            };
            let window = record.window.clone();
            let Some(location) = state
                .space
                .element_location(&window)
                .or_else(|| state.manager_saved_location(id))
            else {
                return false;
            };
            let geometry = window.geometry();
            let rect = Rectangle::new(location, geometry.size);
            rect.overlaps(output_geo)
        })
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

/// Fill a rounded rect (buffer pixels) with `color` at alpha `a`,
/// blended over the existing pixels at the AA coverage. The buffer's
/// alpha channel is set to the max of the existing alpha and `a`.
fn fill_rounded_rect_alpha(
    pixels: &mut [u8],
    buf_w: i32,
    buf_h: i32,
    rect: Rectangle<i32, Buffer>,
    radius: f32,
    color: [u8; 3],
    alpha: u8,
) {
    let rect_f = Rectangle::<f32, Buffer>::new(
        Point::from((rect.loc.x as f32, rect.loc.y as f32)),
        Size::from((rect.size.w as f32, rect.size.h as f32)),
    );
    for row in rect.loc.y..(rect.loc.y + rect.size.h) {
        for col in rect.loc.x..(rect.loc.x + rect.size.w) {
            let cov = rounded_rect_cov(col as f32 + 0.5, row as f32 + 0.5, rect_f, radius);
            if cov <= 0.0 {
                continue;
            }
            let a = cov * alpha as f32 / 255.0;
            blend_pixel(pixels, buf_w, buf_h, col, row, color, a);
            let off = ((row * buf_w + col) * 4) as usize;
            pixels[off + 3] = pixels[off + 3].max((a * 255.0) as u8);
        }
    }
}

/// Rasterize the overview chrome into `[B, G, R, A]` buffer pixels
/// (the `frame.rs` convention), at `scale`, for an output of
/// `output_size`: the dim over the whole output, each cell's label
/// (app name, truncated, on a small dark pill for legibility), and
/// the hovered cell's highlight. The thumbnails are live elements
/// drawn above this buffer, not part of it. `layout` is in the
/// output's local space (loc 0,0); `hovered` is the hovered cell
/// index, if any.
fn rasterize_overview(
    layout: &OverviewLayout,
    labels: &[String],
    hovered: Option<usize>,
    output_size: Size<i32, Logical>,
    scale: i32,
    menu_text: &crate::text::MenuText,
) -> Vec<u8> {
    let buf_w = output_size.w * scale;
    let buf_h = output_size.h * scale;
    let mut pixels = vec![0u8; (buf_w * buf_h * 4) as usize];
    // The dim: every pixel semi-transparent black.
    for off in (0..pixels.len()).step_by(4) {
        pixels[off + 3] = OVERVIEW_DIM_ALPHA;
    }
    for (i, cell) in layout.cells.iter().enumerate() {
        let cell_buf = Rectangle::<i32, Buffer>::new(
            Point::from((cell.loc.x * scale, cell.loc.y * scale)),
            Size::from((cell.size.w * scale, cell.size.h * scale)),
        );
        if Some(i) == hovered {
            fill_rounded_rect_alpha(
                &mut pixels,
                buf_w,
                buf_h,
                cell_buf,
                12.0 * scale as f32,
                MENU_SURFACE,
                200,
            );
        }
        let label = labels.get(i).cloned().unwrap_or_default();
        if label.is_empty() {
            continue;
        }
        let max_w = (cell.size.w - 16) as f32 * scale as f32;
        let truncated = menu_text.truncate(&label, max_w, OVERVIEW_LABEL_PX * scale as f32);
        let width = menu_text.measure(&truncated, OVERVIEW_LABEL_PX * scale as f32);
        let label_w = (width + 16.0 * scale as f32) as i32;
        let label_h = OVERVIEW_LABEL_H * scale;
        let label_x = cell_buf.loc.x + (cell_buf.size.w - label_w) / 2;
        let label_y = cell_buf.loc.y + cell_buf.size.h - label_h;
        fill_rounded_rect_alpha(
            &mut pixels,
            buf_w,
            buf_h,
            Rectangle::new(
                Point::from((label_x, label_y)),
                Size::from((label_w, label_h)),
            ),
            6.0 * scale as f32,
            [0x00, 0x00, 0x00],
            160,
        );
        let origin_x = label_x as f32 + 8.0 * scale as f32;
        let baseline = label_y as f32
            + menu_text.baseline_offset(
                OVERVIEW_LABEL_PX * scale as f32,
                OVERVIEW_LABEL_H as f32 * scale as f32,
            );
        menu_text.draw_line(
            &mut pixels,
            buf_w,
            buf_h,
            &truncated,
            OVERVIEW_LABEL_PX * scale as f32,
            origin_x,
            baseline,
            MENU_TEXT_PRIMARY,
        );
    }
    pixels
}

impl GenesisState {
    /// Open the overview (a no-op when it is already open or the
    /// current workspace has no windows on this output). Opening
    /// the overview closes the switcher; opening the switcher
    /// closes the overview — the two never overlap.
    pub fn overview_open(&mut self) {
        if self.is_locked() {
            return;
        }
        self.take_open_menu();
        self.switcher_cancel();
        // An in-progress touch sequence is cancelled to its client
        // (a no-op when none is active): the overview is modal, and
        // the client must not keep a touch point it will never see
        // released. The three-finger swipe itself is the common case
        // — its downs were delivered before the gesture fired.
        self.touch_frame_pending = false;
        let touch = self.touch.clone();
        touch.cancel(self);
        if self.overview.is_some() {
            return;
        }
        self.overview = Some(OverviewState {
            hovered: None,
            drag: None,
        });
        self.needs_redraw = true;
        marker!("OVERVIEW OPEN");
    }

    /// Close the overview (a no-op when it is already closed).
    pub fn overview_close(&mut self) {
        if self.overview.take().is_some() {
            self.needs_redraw = true;
            marker!("OVERVIEW CLOSE");
        }
    }

    /// Toggle the overview (F3).
    pub fn overview_toggle(&mut self) {
        if self.overview.is_some() {
            self.overview_close();
        } else {
            self.overview_open();
        }
    }

    /// The overview item under a pointer location (global logical
    /// space), if the overview is open and the point is inside a
    /// cell. The label row is part of the cell.
    pub fn overview_item_at(
        &self,
        location: Point<f64, Logical>,
        output_geo: Rectangle<i32, Logical>,
    ) -> Option<u64> {
        self.overview.as_ref()?;
        let items = overview_items(self, output_geo);
        let layout = overview_layout(items.len(), output_geo);
        for (i, cell) in layout.cells.iter().enumerate() {
            let inside = location.x >= cell.loc.x as f64
                && location.x < (cell.loc.x + cell.size.w) as f64
                && location.y >= cell.loc.y as f64
                && location.y < (cell.loc.y + cell.size.h) as f64;
            if inside {
                return items.get(i).copied();
            }
        }
        None
    }

    /// Update the hovered cell from a pointer location (global
    /// logical space). `None` when the pointer is not over a cell.
    pub fn overview_hover(
        &mut self,
        location: Point<f64, Logical>,
        output_geo: Rectangle<i32, Logical>,
    ) {
        if self.overview.is_none() {
            return;
        }
        if self
            .overview
            .as_ref()
            .is_some_and(|overview| overview.drag.is_some())
        {
            return;
        }
        // The items + layout are computed before the mutable borrow
        // below (the borrow checker will not let `overview_items`
        // borrow `self` while `self.overview` is borrowed mutably).
        let items = overview_items(self, output_geo);
        let layout = overview_layout(items.len(), output_geo);
        let mut hovered = None;
        for (i, cell) in layout.cells.iter().enumerate() {
            let inside = location.x >= cell.loc.x as f64
                && location.x < (cell.loc.x + cell.size.w) as f64
                && location.y >= cell.loc.y as f64
                && location.y < (cell.loc.y + cell.size.h) as f64;
            if inside {
                hovered = Some(i);
                break;
            }
        }
        if let Some(overview) = self.overview.as_mut() {
            if overview.hovered != hovered {
                overview.hovered = hovered;
                self.needs_redraw = true;
            }
        }
    }

    /// Move the hovered cell by (`dx`, `dy`) cells (arrow keys).
    /// `dx` is ±1 (left/right), `dy` is ±`cols` (up/down). With no
    /// hover yet, any arrow sets it to the first cell. Clamped to
    /// the grid (no wrapping — the selection stops at the edge).
    pub fn overview_arrow(&mut self, dx: isize, dy: isize, output_geo: Rectangle<i32, Logical>) {
        if self.overview.is_none() {
            return;
        }
        if self
            .overview
            .as_ref()
            .is_some_and(|overview| overview.drag.is_some())
        {
            return;
        }
        // The items + layout + target are computed before the
        // mutable borrow below (see `overview_hover`).
        let items = overview_items(self, output_geo);
        if items.is_empty() {
            return;
        }
        let layout = overview_layout(items.len(), output_geo);
        let cols = layout.cols.max(1) as isize;
        let count = items.len() as isize;
        let hovered = self.overview.as_ref().and_then(|overview| overview.hovered);
        let next = match hovered {
            None => 0,
            Some(hovered) => {
                let hovered = hovered as isize;
                // Columns: stay in the same row (a right arrow on
                // the last cell of a row does not wrap to the next
                // row's first cell).
                let col = hovered % cols;
                let mut next = hovered;
                if dx > 0 && col + 1 < cols && hovered + 1 < count {
                    next = hovered + 1;
                } else if dx < 0 && col > 0 {
                    next = hovered - 1;
                }
                if dy > 0 {
                    next = (next + cols).min(count - 1);
                } else if dy < 0 {
                    next = (next - cols).max(0);
                }
                next
            }
        };
        let next = next as usize;
        if let Some(overview) = self.overview.as_mut() {
            if overview.hovered != Some(next) {
                overview.hovered = Some(next);
                self.needs_redraw = true;
            }
        }
    }

    /// Pick a window: raise + focus it and close the overview. The
    /// window is on the current workspace by construction (the
    /// overview only shows the current workspace).
    pub fn overview_pick(&mut self, id: u64) {
        let Some(window) = self.registry.get(id).map(|record| record.window.clone()) else {
            return;
        };
        self.overview_close();
        if self.manager_is_minimized(id) {
            self.manager_set_minimized(id, false);
        }
        self.space.raise_element(&window, true);
        self.set_keyboard_focus(Some(&window));
        self.needs_redraw = true;
        marker!("OVERVIEW PICK id={id}");
    }

    /// Start an overview drag on a window (pointer down on its
    /// cell).
    pub fn overview_drag_start(&mut self, id: u64, at: Point<f64, Logical>) {
        let Some(overview) = self.overview.as_mut() else {
            return;
        };
        overview.drag = Some(OverviewDrag {
            surface_id: id,
            start: at,
            current: at,
        });
        overview.hovered = None;
        self.needs_redraw = true;
    }

    /// Move an overview drag (pointer motion while dragging). The
    /// dragged thumbnail follows the pointer (see
    /// `overview_elements`).
    pub fn overview_drag_move(&mut self, at: Point<f64, Logical>) {
        let Some(overview) = self.overview.as_mut() else {
            return;
        };
        if let Some(drag) = overview.drag.as_mut() {
            drag.current = at;
            self.needs_redraw = true;
        }
    }

    /// End an overview drag (pointer release) and apply the outcome:
    /// a click picks the window; a release near the left/right edge
    /// moves it to the adjacent workspace (the overview stays open
    /// after a move, so the user can keep arranging); anything else
    /// does nothing. Returns the outcome for the caller to log.
    pub fn overview_drag_end(&mut self, output_geo: Rectangle<i32, Logical>) -> OverviewDragEnd {
        let Some(overview) = self.overview.as_mut() else {
            return OverviewDragEnd::None;
        };
        let Some(drag) = overview.drag.take() else {
            return OverviewDragEnd::None;
        };
        let dx = drag.current.x - drag.start.x;
        let dy = drag.current.y - drag.start.y;
        let moved = (dx * dx + dy * dy).sqrt();
        if moved < OVERVIEW_CLICK_PX {
            let id = drag.surface_id;
            self.overview_pick(id);
            return OverviewDragEnd::Pick(id);
        }
        let current = self.workspaces.current;
        if drag.current.x - output_geo.loc.x as f64 <= OVERVIEW_DRAG_EDGE_PX as f64 {
            if current > 0 {
                let id = drag.surface_id;
                if let Err(err) = self.workspace_move_window(id, current - 1) {
                    marker!("OVERVIEW DRAG MOVE FAILED id={id} err={err}");
                    return OverviewDragEnd::None;
                }
                marker!("OVERVIEW DRAG MOVE id={id} workspace={}", current - 1);
                return OverviewDragEnd::MoveTo(id, current - 1);
            }
        } else if drag.current.x - output_geo.loc.x as f64
            >= (output_geo.size.w - OVERVIEW_DRAG_EDGE_PX) as f64
        {
            let id = drag.surface_id;
            let target = current + 1;
            if let Err(err) = self.workspace_move_window(id, target) {
                marker!("OVERVIEW DRAG MOVE FAILED id={id} err={err}");
                return OverviewDragEnd::None;
            }
            marker!("OVERVIEW DRAG MOVE id={id} workspace={target}");
            return OverviewDragEnd::MoveTo(id, target);
        }
        OverviewDragEnd::None
    }
}

/// The overview elements for an output, front-to-back: the dim +
/// labels chrome first, then the thumbnails (the chrome is behind
/// the thumbnails in the scene, so the thumbnails draw over it).
/// A no-op when the overview is closed.
pub fn overview_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<E>
where
    E: Element + From<OverviewElement> + From<ThumbnailElement>,
{
    let Some(overview) = state.overview.clone() else {
        return Vec::new();
    };
    let items = overview_items(state, output_geo);
    if items.is_empty() {
        return Vec::new();
    }
    let layout = overview_layout(items.len(), output_geo);
    // Front-to-back (see `render::splice_adopted`): the first element
    // in the list is drawn last — on top. The thumbnails go FIRST
    // (on top of the dim), and the chrome — dim + hover card +
    // labels — goes LAST in the overlay (under the thumbnails, above
    // the full-size windows the overlay replaces). The switcher
    // already orders this way (`switcher_elements`); the overview
    // had it backwards, and the dim darkened the thumbnails to
    // (115,0,0) instead of their live red. The hover card is a
    // background behind the thumbnail and the labels sit in the
    // label row below it, so neither is hidden by the reorder.
    let mut out: Vec<E> = Vec::with_capacity(items.len() + 1);
    let drag = overview.drag.clone();
    for (i, &id) in items.iter().enumerate() {
        let Some(record) = state.registry.get(id) else {
            continue;
        };
        let window = record.window.clone();
        let location = state
            .space
            .element_location(&window)
            .or_else(|| state.manager_saved_location(id));
        let Some(location) = location else {
            continue;
        };
        let geometry = window.geometry();
        let cell = layout.cells[i];
        let mut thumb = overview_thumb_rect(cell);
        // A dragged thumbnail follows the pointer.
        if let Some(drag) = &drag {
            if drag.surface_id == id {
                let dx = (drag.current.x - drag.start.x) as i32;
                let dy = (drag.current.y - drag.start.y) as i32;
                thumb.loc.x += dx;
                thumb.loc.y += dy;
            }
        }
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
        let elements: Vec<ThumbnailElement> = constrain_as_render_elements(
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
        out.extend(elements.into_iter().map(E::from));
    }
    if let Some(chrome) = overview_chrome_element(
        state, renderer, &layout, &overview, &items, scale, output_geo,
    ) {
        out.push(E::from(chrome));
    }
    out
}

/// The overview chrome element (the dim + labels + hover buffer),
/// covering the whole output. The buffer is cached on the state
/// keyed by the items + hovered cell + raster scale.
fn overview_chrome_element(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    layout: &OverviewLayout,
    overview: &OverviewState,
    items: &[u64],
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Option<OverviewElement> {
    let raster = crate::display::raster_scale(scale);
    let key = OverviewKey {
        items: items.to_vec(),
        hovered: overview.hovered,
        raster,
    };
    let labels: Vec<String> = items
        .iter()
        .map(|&id| {
            let (app_id, title) = switcher_display(state, id);
            crate::text::FrameText::display_title(&title, &app_id)
        })
        .collect();
    // The chrome buffer is in the output's local space; the layout
    // is global, so translate it before rasterizing.
    let local_layout = OverviewLayout {
        rect: Rectangle::new(layout.rect.loc - output_geo.loc, layout.rect.size),
        cells: layout
            .cells
            .iter()
            .map(|cell| Rectangle::new(cell.loc - output_geo.loc, cell.size))
            .collect(),
        cols: layout.cols,
    };
    let buffer = match state.overview_buffers.get("overview") {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            let pixels = rasterize_overview(
                &local_layout,
                &labels,
                overview.hovered,
                output_geo.size,
                raster,
                &state.menu_text,
            );
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                Size::from((output_geo.size.w * raster, output_geo.size.h * raster)),
                raster,
                Transform::Normal,
                Some(Vec::new()),
            );
            state.overview_buffers.insert(
                "overview".to_string(),
                CachedOverviewBuffer {
                    buffer: buffer.clone(),
                    key,
                },
            );
            buffer
        }
    };
    let location = Point::<f64, Physical>::from((0.0, 0.0));
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        &buffer,
        None,
        None,
        Some(output_geo.size),
        Kind::Unspecified,
    )
    .ok()
    .map(OverviewElement::new)
}

/// The overview overlay elements, inserted at the front of the
/// scene's element list (topmost) — thumbnails first (on top of the
/// dim), chrome last in the overlay (under the thumbnails, above the
/// full-size windows). A no-op when the overview is closed. Follows
/// the `insert_menu_elements` shape (generic over the scene enum).
pub fn insert_overview_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    elements: Vec<E>,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<E>
where
    E: Element + From<OverviewElement> + From<ThumbnailElement>,
{
    if state.overview.is_none() || state.is_locked() {
        return elements;
    }
    let mut overlay = overview_elements(state, renderer, scale, output_geo);
    let mut out = Vec::with_capacity(overlay.len() + elements.len());
    out.append(&mut overlay);
    out.extend(elements);
    out
}

/// The three-finger swipe-up tracker: the input path feeds it touch
/// down/motion/up events, and it reports when the gesture fires.
/// Pure state machine — the compositor's touch handlers call it and
/// open the overview on `true`.
///
/// A touch-down that makes 3 active slots suppresses the normal
/// raise/focus for those slots (the input path asks
/// `active_count()`); a fourth finger cancels the candidate.
#[derive(Debug, Default)]
pub struct TouchSwipeTracker {
    slots: HashMap<TouchSlot, TouchPoint>,
    fired: bool,
}

#[derive(Debug, Clone, Copy)]
struct TouchPoint {
    start: Point<f64, Logical>,
    last: Point<f64, Logical>,
}

impl TouchSwipeTracker {
    /// Feed a touch down. Returns `true` when this down makes 3
    /// active slots (the caller then suppresses raise/focus for
    /// those slots).
    pub fn down(&mut self, slot: TouchSlot, at: Point<f64, Logical>) -> bool {
        self.slots.insert(
            slot,
            TouchPoint {
                start: at,
                last: at,
            },
        );
        if self.slots.len() > 3 {
            self.slots.clear();
            self.fired = false;
        }
        self.slots.len() == 3
    }

    /// Feed a touch motion. Returns `true` once, when all three
    /// active slots have moved up by more than `SWIPE_UP_PX`,
    /// predominantly vertical.
    pub fn motion(&mut self, slot: TouchSlot, at: Point<f64, Logical>) -> bool {
        let Some(point) = self.slots.get_mut(&slot) else {
            return false;
        };
        point.last = at;
        if self.fired || self.slots.len() != 3 {
            return false;
        }
        let all_up = self.slots.values().all(|point| {
            let dy = point.start.y - point.last.y;
            let dx = (point.last.x - point.start.x).abs();
            dy > SWIPE_UP_PX && dy > dx
        });
        if all_up {
            self.fired = true;
            self.slots.clear();
            return true;
        }
        false
    }

    /// Feed a touch up / cancel.
    pub fn up(&mut self, slot: TouchSlot) {
        self.slots.remove(&slot);
        if self.slots.is_empty() {
            self.fired = false;
        }
    }

    /// Cancel the whole sequence (the touch was cancelled).
    pub fn cancel(&mut self) {
        self.slots.clear();
        self.fired = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    fn output() -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((0, 0)), Size::from((1280, 800)))
    }

    #[test]
    fn layout_single_item_is_centered() {
        let layout = overview_layout(1, output());
        assert_eq!(layout.cells.len(), 1);
        let cell = layout.cells[0];
        assert_eq!(cell.size.w, 1280 - 2 * OVERVIEW_PAD);
        assert_eq!(cell.size.h, 800 - 2 * OVERVIEW_PAD);
        assert_eq!(layout.rect.loc.x, OVERVIEW_PAD);
        assert_eq!(layout.rect.loc.y, OVERVIEW_PAD);
    }

    #[test]
    fn layout_four_items_is_a_two_by_two_grid() {
        let layout = overview_layout(4, output());
        assert_eq!(layout.cells.len(), 4);
        // Two columns, two rows; cells in row-major order.
        assert_eq!(layout.cells[0].loc.x, layout.cells[2].loc.x);
        assert_eq!(layout.cells[1].loc.x, layout.cells[3].loc.x);
        assert_eq!(layout.cells[0].loc.y, layout.cells[1].loc.y);
        assert_eq!(layout.cells[2].loc.y, layout.cells[3].loc.y);
        assert!(layout.cells[1].loc.x > layout.cells[0].loc.x);
        assert!(layout.cells[2].loc.y > layout.cells[0].loc.y);
    }

    #[test]
    fn layout_six_items_is_three_by_two() {
        let layout = overview_layout(6, output());
        assert_eq!(layout.cells.len(), 6);
        // Three columns, two rows.
        assert_eq!(layout.cells[0].loc.y, layout.cells[1].loc.y);
        assert_eq!(layout.cells[0].loc.y, layout.cells[2].loc.y);
        assert!(layout.cells[3].loc.y > layout.cells[0].loc.y);
        assert!(layout.cells[1].loc.x > layout.cells[0].loc.x);
        assert!(layout.cells[2].loc.x > layout.cells[1].loc.x);
    }

    #[test]
    fn layout_follows_a_nonzero_output_offset() {
        let geo = Rectangle::new(Point::from((1280, 0)), Size::from((1280, 800)));
        let layout = overview_layout(1, geo);
        assert_eq!(layout.cells[0].loc.x, 1280 + OVERVIEW_PAD);
        assert_eq!(layout.cells[0].loc.y, OVERVIEW_PAD);
    }

    #[test]
    fn layout_cells_stay_inside_the_output() {
        for count in 1..=12 {
            let layout = overview_layout(count, output());
            assert_eq!(layout.cells.len(), count);
            for cell in &layout.cells {
                assert!(cell.loc.x >= OVERVIEW_PAD);
                assert!(cell.loc.y >= OVERVIEW_PAD);
                assert!(cell.loc.x + cell.size.w <= 1280 - OVERVIEW_PAD);
                assert!(cell.loc.y + cell.size.h <= 800 - OVERVIEW_PAD);
            }
        }
    }

    #[test]
    fn layout_zero_items_is_empty() {
        let layout = overview_layout(0, output());
        assert!(layout.cells.is_empty());
    }

    #[test]
    fn thumb_rect_is_the_cell_minus_the_label_row() {
        let layout = overview_layout(2, output());
        let thumb = overview_thumb_rect(layout.cells[0]);
        assert_eq!(thumb.loc, layout.cells[0].loc);
        assert_eq!(thumb.size.w, layout.cells[0].size.w);
        assert_eq!(thumb.size.h, layout.cells[0].size.h - OVERVIEW_LABEL_H);
    }

    #[test]
    fn swipe_up_fires_only_on_three_fingers_moving_up() {
        let mut tracker = TouchSwipeTracker::default();
        let a = TouchSlot::from(Some(0));
        let b = TouchSlot::from(Some(1));
        let c = TouchSlot::from(Some(2));
        assert!(!tracker.down(a, Point::from((100.0, 500.0))));
        assert!(!tracker.down(b, Point::from((200.0, 500.0))));
        // The third down makes three slots.
        assert!(tracker.down(c, Point::from((300.0, 500.0))));
        // Two fingers up, one still: not a swipe.
        assert!(!tracker.motion(a, Point::from((100.0, 350.0))));
        assert!(!tracker.motion(b, Point::from((200.0, 350.0))));
        // All three up past the threshold: fires.
        assert!(tracker.motion(c, Point::from((300.0, 350.0))));
        // It fires once.
        assert!(!tracker.motion(c, Point::from((300.0, 200.0))));
    }

    #[test]
    fn swipe_down_does_not_fire() {
        let mut tracker = TouchSwipeTracker::default();
        let a = TouchSlot::from(Some(0));
        let b = TouchSlot::from(Some(1));
        let c = TouchSlot::from(Some(2));
        tracker.down(a, Point::from((100.0, 200.0)));
        tracker.down(b, Point::from((200.0, 200.0)));
        tracker.down(c, Point::from((300.0, 200.0)));
        assert!(!tracker.motion(a, Point::from((100.0, 400.0))));
        assert!(!tracker.motion(b, Point::from((200.0, 400.0))));
        assert!(!tracker.motion(c, Point::from((300.0, 400.0))));
    }

    #[test]
    fn swipe_sideways_does_not_fire() {
        let mut tracker = TouchSwipeTracker::default();
        let a = TouchSlot::from(Some(0));
        let b = TouchSlot::from(Some(1));
        let c = TouchSlot::from(Some(2));
        tracker.down(a, Point::from((100.0, 500.0)));
        tracker.down(b, Point::from((200.0, 500.0)));
        tracker.down(c, Point::from((300.0, 500.0)));
        // 150 px sideways, only 50 up: predominantly horizontal.
        assert!(!tracker.motion(a, Point::from((250.0, 450.0))));
        assert!(!tracker.motion(b, Point::from((350.0, 450.0))));
        assert!(!tracker.motion(c, Point::from((450.0, 450.0))));
    }

    #[test]
    fn fourth_finger_cancels_the_candidate() {
        let mut tracker = TouchSwipeTracker::default();
        let a = TouchSlot::from(Some(0));
        let b = TouchSlot::from(Some(1));
        let c = TouchSlot::from(Some(2));
        let d = TouchSlot::from(Some(3));
        assert!(!tracker.down(a, Point::from((100.0, 500.0))));
        assert!(!tracker.down(b, Point::from((200.0, 500.0))));
        // The third down makes three slots.
        assert!(tracker.down(c, Point::from((300.0, 500.0))));
        // A fourth finger clears the candidate: the motions that
        // follow can no longer fire it.
        assert!(!tracker.down(d, Point::from((400.0, 500.0))));
        assert!(!tracker.motion(a, Point::from((100.0, 300.0))));
        assert!(!tracker.motion(b, Point::from((200.0, 300.0))));
        assert!(!tracker.motion(c, Point::from((300.0, 300.0))));
        assert!(!tracker.motion(d, Point::from((400.0, 300.0))));
    }

    #[test]
    fn swipe_below_threshold_does_not_fire() {
        let mut tracker = TouchSwipeTracker::default();
        let a = TouchSlot::from(Some(0));
        let b = TouchSlot::from(Some(1));
        let c = TouchSlot::from(Some(2));
        tracker.down(a, Point::from((100.0, 500.0)));
        tracker.down(b, Point::from((200.0, 500.0)));
        tracker.down(c, Point::from((300.0, 500.0)));
        assert!(!tracker.motion(a, Point::from((100.0, 450.0))));
        assert!(!tracker.motion(b, Point::from((200.0, 450.0))));
        assert!(!tracker.motion(c, Point::from((300.0, 450.0))));
    }
}
