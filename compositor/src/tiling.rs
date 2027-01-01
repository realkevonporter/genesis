// SPDX-License-Identifier: GPL-3.0-or-later
//! Tiling / snap (Phase C7).
//!
//! Drag a window to an output edge and it snaps to a half on release;
//! to a corner, a quarter. A translucent preview of the target rect
//! shows while the pointer is in a zone, and dragging a snapped window
//! away restores its pre-snap geometry. Keyboard snap and the tiling
//! layout come over the bridge (`window-snap` / `window-unsnap` /
//! `window-tile` in `runtime_bridge.rs`) — the Shell decides the keys
//! (C10's shortcut table is undecided), so Genesis invents no
//! compositor keybinding here.
//!
//! The snap rect is a FRAME rect; the configure carries the content
//! size and the surface maps to the frame origin + insets — the same
//! conversion maximize uses (`maximized_content_size` /
//! `surface_location_for_frame_origin` in `server.rs`). There is no
//! second window model: windows are the Smithay `Window`s in the
//! `SurfaceRegistry`, and the state ops delegate to the
//! foreign-toplevel manager functions where they own state
//! (maximize/fullscreen/minimize), exactly like the C5 window ops.
//!
//! Rules, each with its reason:
//!
//! * The top edge maximizes, not a top half: both reference OSes
//!   maximize on a top-edge drag (Windows Snap, macOS Sonoma
//!   drag-to-top fills the screen). It goes through the manager
//!   (`manager_set_maximized`), not the snap record — a maximized
//!   window is maximized, not snapped.
//! * A snap zone counts only on the union boundary: in extend mode
//!   the shared edge is interior, so dragging across it never snaps
//!   — the window crosses to the other display instead (see
//!   `snap_zone_for_point`).
//! * The pre-snap geometry is the geometry BEFORE the drag that
//!   produced the snap (captured at grab start, see `MoveGrab`):
//   dragging a snapped window away and re-snapping it elsewhere keeps
//!   the original floating geometry as the restore point. Re-snapping
//!   without an intervening drag keeps the original too.
//! * The snap record exists iff the window's geometry was produced by
//!   a snap and nothing since has moved/resized it. A move/resize
//!   (bridge op or resize grab) or entering maximized/fullscreen
//!   clears it without restoring; minimizing keeps it (restore
//!   returns to the snapped rect); workspace switches keep it (the
//!   workspace location save/restore is orthogonal).
//! * `window-tile` on a floating workspace is the one-shot layout
//!   op it always was; on a tiling workspace it re-joins every
//!   floating exception and re-tiles. Persistent mode is the
//!   per-workspace flag above, not a second layout engine — both
//!   paths share `layout_current_workspace`.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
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
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    animation::AnimationKind,
    frame::rounded_rect_cov,
    marker,
    server::{maximized_content_size, surface_location_for_frame_origin, GenesisState},
    window_ops::WindowStatus,
};

/// How close to an output edge the pointer must be to enter a snap
/// zone (logical px). The frame's resize hit zone is the same width
/// (see `FRAME_HIT_EDGE`) — the snap zone is the edge band a drag
/// naturally reaches.
pub const SNAP_EDGE_PX: i32 = 8;

/// The preview fill's alpha (0..255) — visible over any window, but
/// the window underneath still reads through it.
pub const SNAP_PREVIEW_ALPHA: u8 = 110;

/// The preview's corner radius (logical px) — the frame radius, so
/// the preview reads as a window-shaped highlight.
pub const SNAP_PREVIEW_RADIUS: f32 = 10.0;

/// The preview fill color [R, G, B] — the default accent violet
/// (`#5B5BD6`, the manifest's default). The compositor does not know
/// the user's accent (no bridge op carries it today), so the preview
/// uses the default.
pub const SNAP_PREVIEW_COLOR: [u8; 3] = [0x5B, 0x5B, 0xD6];

/// A snap zone: the half / quarter / maximize a drag or a
/// `window-snap` op targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum SnapZone {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl SnapZone {
    /// Parse the bridge `direction` value.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "left" => Some(SnapZone::Left),
            "right" => Some(SnapZone::Right),
            "top" => Some(SnapZone::Top),
            "bottom" => Some(SnapZone::Bottom),
            "top-left" => Some(SnapZone::TopLeft),
            "top-right" => Some(SnapZone::TopRight),
            "bottom-left" => Some(SnapZone::BottomLeft),
            "bottom-right" => Some(SnapZone::BottomRight),
            _ => None,
        }
    }

    /// The bridge spelling of this zone.
    pub fn as_str(&self) -> &'static str {
        match self {
            SnapZone::Left => "left",
            SnapZone::Right => "right",
            SnapZone::Top => "top",
            SnapZone::Bottom => "bottom",
            SnapZone::TopLeft => "top-left",
            SnapZone::TopRight => "top-right",
            SnapZone::BottomLeft => "bottom-left",
            SnapZone::BottomRight => "bottom-right",
        }
    }
}

/// The snap zone a point is in, if any, for an output at
/// `output_geo` in a desktop whose union is `union`. An edge counts
/// only when it lies on the union boundary — the shared edge in
/// extend mode is interior, so it never snaps. Corners win over
/// edges (same precedence as `frame_zone_for_rect`). `None` when the
/// point is outside the output or not near an outer edge. Pure, so
/// it is unit-testable without a display.
pub fn snap_zone_for_point(
    point: Point<i32, Logical>,
    output_geo: Rectangle<i32, Logical>,
    union: Rectangle<i32, Logical>,
) -> Option<SnapZone> {
    if !output_geo.contains(point) {
        return None;
    }
    let left = output_geo.loc.x == union.loc.x && point.x - output_geo.loc.x < SNAP_EDGE_PX;
    let right = output_geo.loc.x + output_geo.size.w == union.loc.x + union.size.w
        && output_geo.loc.x + output_geo.size.w - point.x <= SNAP_EDGE_PX;
    let top = output_geo.loc.y == union.loc.y && point.y - output_geo.loc.y < SNAP_EDGE_PX;
    let bottom = output_geo.loc.y + output_geo.size.h == union.loc.y + union.size.h
        && output_geo.loc.y + output_geo.size.h - point.y <= SNAP_EDGE_PX;
    match (top, bottom, left, right) {
        (true, _, true, _) => Some(SnapZone::TopLeft),
        (true, _, _, true) => Some(SnapZone::TopRight),
        (_, true, true, _) => Some(SnapZone::BottomLeft),
        (_, true, _, true) => Some(SnapZone::BottomRight),
        (true, _, _, _) => Some(SnapZone::Top),
        (_, true, _, _) => Some(SnapZone::Bottom),
        (_, _, true, _) => Some(SnapZone::Left),
        (_, _, _, true) => Some(SnapZone::Right),
        _ => None,
    }
}

/// The FRAME rect a snap to `zone` occupies in `work_area` (the
/// output's work area — below the top bar on the primary, the whole
/// output elsewhere). Halves for the side edges, quarters for the
/// corners, the bottom half for the bottom edge, and the whole work
/// area for the top edge (maximize — see the module docs). Pure,
/// unit-tested.
pub fn snap_frame_rect(
    zone: SnapZone,
    work_area: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let x = work_area.loc.x;
    let y = work_area.loc.y;
    let w = work_area.size.w;
    let h = work_area.size.h;
    match zone {
        SnapZone::Left => Rectangle::new(Point::from((x, y)), Size::from((w / 2, h))),
        SnapZone::Right => Rectangle::new(Point::from((x + w / 2, y)), Size::from((w - w / 2, h))),
        SnapZone::Top => work_area,
        SnapZone::Bottom => Rectangle::new(Point::from((x, y + h / 2)), Size::from((w, h - h / 2))),
        SnapZone::TopLeft => Rectangle::new(Point::from((x, y)), Size::from((w / 2, h / 2))),
        SnapZone::TopRight => {
            Rectangle::new(Point::from((x + w / 2, y)), Size::from((w - w / 2, h / 2)))
        }
        SnapZone::BottomLeft => {
            Rectangle::new(Point::from((x, y + h / 2)), Size::from((w / 2, h - h / 2)))
        }
        SnapZone::BottomRight => Rectangle::new(
            Point::from((x + w / 2, y + h / 2)),
            Size::from((w - w / 2, h - h / 2)),
        ),
    }
}

/// The tiling grid for `count` windows in `work_area`: `cols =
/// ceil(sqrt(count))`, `rows = ceil(count / cols)`; each row's
/// windows split the row width evenly and rows split the height
/// evenly, with exact-fill boundary arithmetic so the grid fills the
/// work area exactly (cells differ by at most 1 px). Row 0 holds
/// `cols` windows, the last row holds the remainder stretched to the
/// full width. Pure, unit-tested.
pub fn tile_layout(
    count: usize,
    work_area: Rectangle<i32, Logical>,
) -> Vec<Rectangle<i32, Logical>> {
    if count == 0 {
        return Vec::new();
    }
    let cols = (count as f64).sqrt().ceil() as i32;
    let rows = count.div_ceil(cols as usize) as i32;
    let mut cells = Vec::with_capacity(count);
    for row in 0..rows {
        let row_top = work_area.loc.y + work_area.size.h * row / rows;
        let row_bottom = work_area.loc.y + work_area.size.h * (row + 1) / rows;
        let row_count = (count as i32 - row * cols).min(cols).max(0);
        for col in 0..row_count {
            let cell_left = work_area.loc.x + work_area.size.w * col / row_count;
            let cell_right = work_area.loc.x + work_area.size.w * (col + 1) / row_count;
            cells.push(Rectangle::new(
                Point::from((cell_left, row_top)),
                Size::from((cell_right - cell_left, row_bottom - row_top)),
            ));
        }
    }
    cells
}

/// A snapped window: the zone it snapped to, and the geometry to
/// restore on un-snap (surface location + content size, before the
/// snap). The record is the restore point — it never moves while the
/// window is snapped, even across re-snaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapRecord {
    pub zone: SnapZone,
    pub pre_snap: Rectangle<i32, Logical>,
}

/// The live drag preview: the zone the pointer is in and the frame
/// rect the window will occupy on release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapPreview {
    pub zone: SnapZone,
    pub rect: Rectangle<i32, Logical>,
}

/// The tiling-mode state a `tiling-mode` / `tiling-state` bridge
/// reply carries: the mode for one workspace plus its windows'
/// resulting states, in workspace order.
#[derive(Debug, Clone)]
pub struct TilingStatus {
    pub enabled: bool,
    pub workspace: usize,
    pub windows: Vec<WindowStatus>,
}

/// The tiling state, owned by `GenesisState`.
#[derive(Debug, Default)]
pub struct TilingState {
    /// Snapped windows, by registry id.
    pub snaps: HashMap<u64, SnapRecord>,
    /// Floating exceptions: windows in a tiling workspace that
    /// are NOT managed by the grid (see the module docs).
    pub floating: HashSet<u64>,
    /// Each managed window's pre-tile geometry (surface location
    /// and content size, captured when it joined the grid) — the
    /// restore point when tiling mode turns off. An explicit
    /// float drops the entry: a floated window keeps the geometry
    /// the user gave it, it is not yanked back on toggle-off.
    pub pre_tile: HashMap<u64, Rectangle<i32, Logical>>,
    /// The work areas at the last re-tile, by output name — a
    /// change (output resize, top-bar exclusive zone, display
    /// arrangement) re-tiles the current tiling workspace from
    /// `reconcile_tiling`, the one place that runs every loop
    /// round regardless of which backend moved the output.
    pub last_work_areas: Vec<(String, Rectangle<i32, Logical>)>,
    /// The live drag preview, if the pointer is in a snap zone.
    pub preview: Option<SnapPreview>,
    /// Rasterized preview buffers, keyed by (width, height, raster
    /// scale) — the buffer depends on size, not location, so one
    /// buffer serves every zone rect of that size. Pruned to the
    /// live preview's key on insert (see
    /// `insert_snap_preview_elements`), so the cache holds at most
    /// one buffer.
    pub preview_buffers: HashMap<(i32, i32, i32), MemoryRenderBuffer>,
}

impl GenesisState {
    /// The snap record for a window, if it is snapped.
    pub(crate) fn snap_record(&self, surface_id: u64) -> Option<SnapRecord> {
        self.tiling.snaps.get(&surface_id).copied()
    }

    /// A window's current content size: the pending configure size
    /// while one is outstanding, else the committed geometry. The
    /// pending size is the size the window IS moving to — capturing
    /// the committed size as a restore point right after a restore
    /// would resurrect the pre-restore size (the client had not
    /// committed the restore yet). The same convention as
    /// `window_status` (see `window_ops.rs`).
    pub(crate) fn window_current_size(&self, surface_id: u64) -> Option<Size<i32, Logical>> {
        let record = self.registry.get(surface_id)?;
        let pending = record.toplevel.with_pending_state(|pending| pending.size);
        Some(pending.unwrap_or_else(|| record.window.geometry().size))
    }

    /// A window's committed geometry: while a geometry animation
    /// is in flight, its target rect — the geometry the last op
    /// set, which the pixels are still moving toward; otherwise
    /// the current space location + the pending-aware size (see
    /// `window_current_size`). Status replies, snap restore
    /// points, grab starts, and the pre-minimize save all read
    /// this, so an op that arrives mid-animation observes the
    /// committed geometry, not the transient intermediate the
    /// space location happens to hold. (Under slow software
    /// rendering a loop round can take ~200 ms, so the animation
    /// barely advances between two bridge ops that arrive 200 ms
    /// apart — the intermediate is usually still the from-rect.)
    /// `None` when the window is unmapped (no space location).
    pub(crate) fn window_committed_rect(&self, surface_id: u64) -> Option<Rectangle<i32, Logical>> {
        if let Some(target) = self.geometry_target_for(surface_id) {
            return Some(target);
        }
        let record = self.registry.get(surface_id)?;
        let location = self.space.element_location(&record.window)?;
        let size = self.window_current_size(surface_id)?;
        Some(Rectangle::new(location, size))
    }

    /// Clear a window's snap record without restoring (the window
    /// keeps its current geometry — it is no longer snapped). Used
    /// by the geometry-changing paths (see the module docs).
    pub(crate) fn clear_snap(&mut self, surface_id: u64) {
        self.tiling.snaps.remove(&surface_id);
    }

    /// Apply a FRAME rect to a window: configure the content size
    /// (the frame rect minus the insets) and map the surface to the
    /// frame origin + insets, easing through the geometry
    /// animation `kind` when animations are on.
    pub(crate) fn apply_window_rect(
        &mut self,
        surface_id: u64,
        frame_rect: Rectangle<i32, Logical>,
        kind: Option<AnimationKind>,
    ) {
        let mode = self.decoration_for_id(surface_id);
        self.apply_surface_rect(
            surface_id,
            surface_location_for_frame_origin(frame_rect.loc, mode),
            maximized_content_size(frame_rect.size, mode),
            kind,
        );
    }

    /// Apply a SURFACE rect to a window: configure the content size
    /// directly and map the surface to the location. This is the
    /// un-snap path — the snap record stores a surface rect
    /// (surface location + content size), not a frame rect, so it
    /// must not go through the frame conversion (which would
    /// subtract the insets a second time and configure 638x438 for
    /// a 640x480 window).
    fn apply_surface_rect(
        &mut self,
        surface_id: u64,
        location: Point<i32, Logical>,
        content: Size<i32, Logical>,
        kind: Option<AnimationKind>,
    ) {
        let Some(record) = self.registry.get(surface_id) else {
            return;
        };
        let toplevel = record.toplevel.clone();
        let window = record.window.clone();
        let mapped = self.space.element_location(&window).is_some();
        // Animated: the geometry animation's ticks send the
        // intermediate configures + moves and its completion the
        // final one (see `animation.rs`). It chains from an
        // in-flight geometry animation's current rect, so a
        // re-tile mid-ease never jumps. `try_start_*` refuses
        // when animations are off, while locked, when unmapped,
        // or when already there — those land instantly below.
        if let Some(kind) = kind {
            let target = Rectangle::new(location, content);
            if self.try_start_geometry_animation(kind, surface_id, target) {
                return;
            }
        }
        // Instant: a snap/tile/unsnap wins over any in-flight
        // animation. The clones above drop the registry borrow
        // first — the cancel needs `&mut self`.
        self.cancel_animation(surface_id);
        toplevel.with_pending_state(|pending| pending.size = Some(content));
        toplevel.send_configure();
        // An unmapped window (minimized, or on a hidden workspace
        // whose tiling mode just turned off) takes the configure
        // only — mapping it here would pop it into the scene.
        // The caller retargets its saved location instead.
        if mapped {
            self.space.map_element(window, location, false);
        }
        self.needs_redraw = true;
    }

    /// Whether persistent tiling mode is on for the workspace a
    /// window lives in.
    pub(crate) fn tiling_enabled_for_window(&self, surface_id: u64) -> bool {
        self.workspace_of(surface_id)
            .map(|index| self.workspaces.tiling_at(index))
            .unwrap_or(false)
    }

    /// Whether a window is managed by its workspace's tiling grid
    /// right now: the workspace tiles, the window is not a
    /// floating exception, and it is not adopted (adopted
    /// surfaces are placed by the adoption track). Minimized /
    /// maximized / fullscreen managed windows stay managed —
    /// they are excluded from the grid while in that state and
    /// re-join on the way out.
    pub(crate) fn window_is_tiled(&self, surface_id: u64) -> bool {
        self.registry.get(surface_id).is_some()
            && !self.is_adopted(surface_id)
            && !self.tiling.floating.contains(&surface_id)
            && self.tiling_enabled_for_window(surface_id)
    }

    /// Capture a window's pre-tile geometry when it joins the
    /// grid (a no-op when one is already captured, or when the
    /// window has no committed geometry yet — a hidden
    /// workspace's window captures on the switch that shows it,
    /// before the re-tile moves it).
    fn capture_pre_tile(&mut self, surface_id: u64) {
        if self.tiling.pre_tile.contains_key(&surface_id) {
            return;
        }
        if let Some(rect) = self.window_committed_rect(surface_id) {
            if rect.size.w > 0 && rect.size.h > 0 {
                self.tiling.pre_tile.insert(surface_id, rect);
            }
        }
    }

    /// Make a managed window a floating exception (an explicit
    /// geometry op or drag takes it out of the grid). Drops its
    /// pre-tile restore point — see `TilingState::pre_tile`.
    /// Returns whether it was managed. The caller re-tiles the
    /// rest after applying its own geometry.
    pub(crate) fn float_for_geometry_op(&mut self, surface_id: u64) -> bool {
        if !self.window_is_tiled(surface_id) {
            return false;
        }
        self.tiling.floating.insert(surface_id);
        self.tiling.pre_tile.remove(&surface_id);
        marker!("WINDOW FLOAT id={surface_id} floating=true");
        true
    }

    /// A move drag starting on a managed window: float it and
    /// restore its pre-tile geometry instantly (the drag proceeds
    /// from the floating rect, exactly like un-snapping), then
    /// re-tile the rest. Returns the restored rect — the drag's
    /// snap restore point. `None` when the window is not managed.
    pub(crate) fn float_for_move_grab(
        &mut self,
        surface_id: u64,
    ) -> Option<Rectangle<i32, Logical>> {
        if !self.window_is_tiled(surface_id) {
            return None;
        }
        let rect = self
            .tiling
            .pre_tile
            .get(&surface_id)
            .copied()
            .or_else(|| self.window_committed_rect(surface_id))?;
        self.tiling.floating.insert(surface_id);
        self.tiling.pre_tile.remove(&surface_id);
        marker!("WINDOW FLOAT id={surface_id} floating=true");
        self.apply_surface_rect(surface_id, rect.loc, rect.size, None);
        self.retile_current_workspace();
        Some(rect)
    }

    /// Snap a window to `zone` (bridge `window-snap`, and the move
    /// grab's release). `pre_snap` overrides the restore point when
    /// given — the drag path passes the geometry at grab start, so a
    /// window dragged to an edge restores to where it was before the
    /// drag, not to where the drag left it; the bridge op passes
    /// `None` (the current geometry is the restore point). The Top
    /// zone maximizes through the manager instead (see the module
    /// docs) and records no snap.
    pub(crate) fn window_snap_with_restore(
        &mut self,
        surface_id: u64,
        zone: SnapZone,
        pre_snap: Option<Rectangle<i32, Logical>>,
    ) -> Result<WindowStatus, &'static str> {
        let window = self.op_window(surface_id)?;
        if zone == SnapZone::Top {
            self.manager_set_maximized(surface_id, true);
            marker!("WINDOW SNAP id={surface_id} zone=top (maximize)");
            return self.window_status(surface_id);
        }
        if self.manager_is_maximized(surface_id) {
            return Err("window maximized");
        }
        if self.manager_is_fullscreen(surface_id) {
            return Err("window fullscreen");
        }
        // Persistent tiling: snapping a managed window floats it
        // (the snap rect is the user's explicit geometry; the
        // grid closes the gap behind it). The un-snap restore
        // point is its pre-tile geometry, captured before the
        // float drops it. Float before unminimizing, so the
        // unminimize re-tile does not pull it back into a cell.
        let pre_tile = self.tiling.pre_tile.get(&surface_id).copied();
        let floated = self.float_for_geometry_op(surface_id);
        if self.manager_is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        let output = self.output_for_window(&window);
        let work_area = self.work_area_for(&output);
        let frame_rect = snap_frame_rect(zone, work_area);
        // Keep the original restore point across re-snaps.
        let restore = match (pre_snap, self.tiling.snaps.get(&surface_id)) {
            (Some(rect), _) => rect,
            (None, Some(record)) => record.pre_snap,
            (None, None) if floated => pre_tile.unwrap_or_else(|| {
                self.window_committed_rect(surface_id)
                    .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), window.geometry().size))
            }),
            // The committed geometry (see `window_committed_rect`):
            // while a geometry animation is in flight the space
            // location is a transient intermediate, and capturing
            // it as the restore point would resurrect it on
            // unsnap instead of the geometry the last op set.
            (None, None) => self
                .window_committed_rect(surface_id)
                .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), window.geometry().size)),
        };
        self.apply_window_rect(surface_id, frame_rect, Some(AnimationKind::Snap));
        self.tiling.snaps.insert(
            surface_id,
            SnapRecord {
                zone,
                pre_snap: restore,
            },
        );
        marker!("WINDOW SNAP id={surface_id} zone={}", zone.as_str());
        if floated {
            self.retile_current_workspace();
        }
        self.window_status(surface_id)
    }

    /// Snap a window to `zone` (bridge `window-snap`): the current
    /// geometry is the restore point.
    pub(crate) fn window_snap(
        &mut self,
        surface_id: u64,
        zone: SnapZone,
    ) -> Result<WindowStatus, &'static str> {
        self.window_snap_with_restore(surface_id, zone, None)
    }

    /// Un-snap a window (bridge `window-unsnap`): ease back to
    /// the pre-snap geometry and clear the record. A window that
    /// is not snapped is an ok no-op. In a tiling workspace the
    /// window stays a floating exception at its pre-snap rect —
    /// `window-float` with `floating: false` re-joins the grid.
    pub(crate) fn window_unsnap(&mut self, surface_id: u64) -> Result<WindowStatus, &'static str> {
        self.window_unsnap_kind(surface_id, Some(AnimationKind::Unsnap))
    }

    /// Un-snap instantly (the move grab's start): the drag must
    /// proceed from the restored rect at once, not chase an
    /// easing window.
    pub(crate) fn window_unsnap_instant(
        &mut self,
        surface_id: u64,
    ) -> Result<WindowStatus, &'static str> {
        self.window_unsnap_kind(surface_id, None)
    }

    fn window_unsnap_kind(
        &mut self,
        surface_id: u64,
        kind: Option<AnimationKind>,
    ) -> Result<WindowStatus, &'static str> {
        let _window = self.op_window(surface_id)?;
        if let Some(record) = self.tiling.snaps.remove(&surface_id) {
            // The record stores a surface rect — apply it as one
            // (see `apply_surface_rect`). A minimized window
            // stays unmapped; its restore location retargets.
            if self.manager_is_minimized(surface_id) {
                self.manager_set_minimized_location(surface_id, record.pre_snap.loc);
            }
            self.apply_surface_rect(surface_id, record.pre_snap.loc, record.pre_snap.size, kind);
            marker!(
                "WINDOW UNSNAP id={surface_id} zone={}",
                record.zone.as_str()
            );
        }
        self.window_status(surface_id)
    }

    /// Tile the current workspace (bridge `window-tile`): arrange
    /// its visible windows in a grid filling the work area. On a
    /// floating workspace this is the one-shot op: minimized and
    /// adopted windows are skipped, maximized/fullscreen windows
    /// are restored first (C5 precedent), then tiled. On a tiling
    /// workspace it re-joins every floating exception to the grid
    /// and re-tiles. Returns the tiled windows' statuses, in
    /// workspace order. No windows → an empty list.
    pub(crate) fn window_tile(&mut self) -> Vec<WindowStatus> {
        if self.workspaces.current_tiling() {
            let ids: Vec<u64> = self.workspaces.current_windows().to_vec();
            for id in ids {
                self.tiling.floating.remove(&id);
                self.tiling.snaps.remove(&id);
            }
            return self.retile_current_workspace();
        }
        self.layout_current_workspace(true, true)
    }

    /// Re-tile the current workspace when persistent tiling mode
    /// is on: every managed visible window takes its grid cell
    /// (eased). A no-op returning an empty list on a floating
    /// workspace, so every lifecycle hook (open / close /
    /// minimize / maximize / workspace switch / work-area change)
    /// can call it unconditionally.
    pub(crate) fn retile_current_workspace(&mut self) -> Vec<WindowStatus> {
        if !self.workspaces.current_tiling() {
            return Vec::new();
        }
        self.tiling.last_work_areas = self
            .outputs
            .iter()
            .map(|output| (output.name(), self.work_area_for(output)))
            .collect();
        self.layout_current_workspace(false, false)
    }

    /// The shared grid layout: arrange the current workspace's
    /// eligible windows in `tile_layout` cells, one output at a
    /// time (a window tiles into the work area of the output its
    /// centre is on — in extend mode each output tiles its own
    /// windows), easing each into its cell. Minimized and adopted
    /// windows are always skipped. `include_floating` admits
    /// floating exceptions (the one-shot op); `restore_expanded`
    /// restores maximized/fullscreen windows into the grid (the
    /// one-shot op) instead of excluding them while expanded
    /// (persistent mode). A window already exactly in its cell
    /// is left alone — no configure, no animation restart — so
    /// re-tiles triggered by unrelated lifecycle events do not
    /// churn every window.
    fn layout_current_workspace(
        &mut self,
        include_floating: bool,
        restore_expanded: bool,
    ) -> Vec<WindowStatus> {
        let ids: Vec<u64> = self.workspaces.current_windows().to_vec();
        let mut targets: Vec<u64> = Vec::new();
        for id in ids {
            let Some(record) = self.registry.get(id) else {
                continue;
            };
            if self.is_adopted(id) || self.manager_is_minimized(id) {
                continue;
            }
            if !include_floating && self.tiling.floating.contains(&id) {
                continue;
            }
            if !restore_expanded
                && (self.manager_is_maximized(id) || self.manager_is_fullscreen(id))
            {
                continue;
            }
            if self.space.element_location(&record.window).is_none() {
                continue;
            }
            targets.push(id);
        }
        if targets.is_empty() {
            return Vec::new();
        }
        // Group by output (centre decides, like `output_for_window`).
        let mut by_output: Vec<(smithay::output::Output, Vec<u64>)> = Vec::new();
        for id in targets {
            let Some(record) = self.registry.get(id) else {
                continue;
            };
            let output = self.output_for_window(&record.window);
            match by_output
                .iter_mut()
                .find(|(existing, _)| *existing == output)
            {
                Some((_, group)) => group.push(id),
                None => by_output.push((output, vec![id])),
            }
        }
        let mut statuses = Vec::new();
        for (output, group) in by_output {
            let work_area = self.work_area_for(&output);
            let cells = tile_layout(group.len(), work_area);
            for (id, cell) in group.into_iter().zip(cells) {
                if restore_expanded {
                    if self.manager_is_maximized(id) {
                        self.manager_set_maximized(id, false);
                    }
                    if self.manager_is_fullscreen(id) {
                        self.manager_set_fullscreen(id, false);
                    }
                }
                self.tiling.snaps.remove(&id);
                if self.workspaces.current_tiling() {
                    // Joining (or already in) the grid: remember
                    // where it floated, for toggle-off.
                    self.capture_pre_tile(id);
                }
                let mode = self.decoration_for_id(id);
                let target = Rectangle::new(
                    surface_location_for_frame_origin(cell.loc, mode),
                    maximized_content_size(cell.size, mode),
                );
                if self.window_committed_rect(id) != Some(target) {
                    self.apply_window_rect(id, cell, Some(AnimationKind::Tile));
                    marker!("WINDOW TILE id={id}");
                }
                if let Ok(status) = self.window_status(id) {
                    statuses.push(status);
                }
            }
        }
        self.needs_redraw = true;
        statuses
    }

    /// The tiling-mode state of the workspace at `index` (bridge
    /// `tiling-state`): the flag plus its windows' states. An
    /// index past the end reads as a floating empty workspace.
    pub(crate) fn tiling_status(&self, index: usize) -> TilingStatus {
        let windows = self
            .workspaces
            .workspaces
            .get(index)
            .map(|workspace| workspace.windows.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| self.window_status(id).ok())
            .collect();
        TilingStatus {
            enabled: self.workspaces.tiling_at(index),
            workspace: index,
            windows,
        }
    }

    /// Set / toggle persistent tiling mode on the workspace at
    /// `index` (bridge `tiling-mode`, Super+T for the current
    /// workspace). `enabled: None` toggles. Turning on: every
    /// window joins the grid (floating exceptions and snap
    /// records clear, pre-tile geometry captures) and the
    /// workspace re-tiles when it is the visible one — a hidden
    /// workspace tiles on the switch that shows it. Turning off:
    /// every managed window eases back to its pre-tile geometry;
    /// floating exceptions, snapped, maximized, and fullscreen
    /// windows keep theirs (a minimized managed window's restore
    /// location retargets instead of unmapping anything).
    pub(crate) fn set_tiling_mode(&mut self, index: usize, enabled: Option<bool>) -> TilingStatus {
        let enabled = enabled.unwrap_or(!self.workspaces.tiling_at(index));
        let previous = self.workspaces.set_tiling(index, enabled);
        let ids: Vec<u64> = self
            .workspaces
            .workspaces
            .get(index)
            .map(|workspace| workspace.windows.clone())
            .unwrap_or_default();
        if enabled {
            for id in &ids {
                self.tiling.floating.remove(id);
                self.tiling.snaps.remove(id);
                if !self.is_adopted(*id) {
                    self.capture_pre_tile(*id);
                }
            }
            if index == self.workspaces.current {
                self.retile_current_workspace();
            }
        } else if previous {
            for id in &ids {
                if self.tiling.floating.remove(id) {
                    self.tiling.pre_tile.remove(id);
                    continue;
                }
                let Some(rect) = self.tiling.pre_tile.remove(id) else {
                    continue;
                };
                if self.is_adopted(*id)
                    || self.manager_is_maximized(*id)
                    || self.manager_is_fullscreen(*id)
                {
                    continue;
                }
                if self.manager_is_minimized(*id) {
                    self.manager_set_minimized_location(*id, rect.loc);
                }
                if index != self.workspaces.current {
                    self.manager_save_workspace_location(*id, rect.loc);
                }
                self.apply_surface_rect(*id, rect.loc, rect.size, Some(AnimationKind::Tile));
            }
            self.needs_redraw = true;
        }
        marker!("TILING MODE workspace={index} enabled={enabled}");
        self.tiling_status(index)
    }

    /// Float a window out of its workspace's tiling grid, or
    /// re-join it (bridge `window-float`). Floating keeps the
    /// window's current geometry and re-tiles the rest;
    /// re-joining captures the current geometry as the pre-tile
    /// restore point, clears any snap, restores a minimized
    /// window first, and re-tiles. A maximized/fullscreen window
    /// refuses to float (restore first — the snap precedent);
    /// on a floating workspace both directions are ok no-ops
    /// beyond recording the exception.
    pub(crate) fn window_float(
        &mut self,
        surface_id: u64,
        floating: bool,
    ) -> Result<WindowStatus, &'static str> {
        self.op_window(surface_id)?;
        if floating {
            if self.manager_is_maximized(surface_id) {
                return Err("window maximized");
            }
            if self.manager_is_fullscreen(surface_id) {
                return Err("window fullscreen");
            }
            self.tiling.floating.insert(surface_id);
            self.tiling.pre_tile.remove(&surface_id);
            marker!("WINDOW FLOAT id={surface_id} floating=true");
            self.retile_current_workspace();
        } else {
            self.tiling.floating.remove(&surface_id);
            self.tiling.snaps.remove(&surface_id);
            marker!("WINDOW FLOAT id={surface_id} floating=false");
            if self.manager_is_minimized(surface_id) {
                // The unminimize hook re-tiles, this window
                // included.
                self.manager_set_minimized(surface_id, false);
            }
            self.capture_pre_tile(surface_id);
            self.retile_current_workspace();
        }
        self.window_status(surface_id)
    }

    /// Drop tiling records for windows that are no longer in the
    /// registry, re-tile when a managed window died (the grid
    /// closes the gap), and re-tile when a work area changed
    /// under the current tiling workspace (output resize, top
    /// bar, display arrangement). Called from
    /// `reconcile_surfaces` (see `server.rs`), next to
    /// `reconcile_workspaces`. The live preview is owned by the
    /// move grab, which clears it on release / unset — it is not
    /// pruned here.
    pub(crate) fn reconcile_tiling(&mut self) {
        let mut died_managed = false;
        for map_id in self
            .tiling
            .pre_tile
            .keys()
            .chain(self.tiling.floating.iter())
            .copied()
            .collect::<Vec<u64>>()
        {
            if self.registry.get(map_id).is_none() {
                died_managed = true;
            }
        }
        self.tiling
            .snaps
            .retain(|id, _| self.registry.get(*id).is_some());
        self.tiling
            .floating
            .retain(|id| self.registry.get(*id).is_some());
        self.tiling
            .pre_tile
            .retain(|id, _| self.registry.get(*id).is_some());
        if !self.workspaces.current_tiling() {
            return;
        }
        let work_areas: Vec<(String, Rectangle<i32, Logical>)> = self
            .outputs
            .iter()
            .map(|output| (output.name(), self.work_area_for(output)))
            .collect();
        if died_managed
            || (!self.tiling.last_work_areas.is_empty()
                && work_areas != self.tiling.last_work_areas)
        {
            self.retile_current_workspace();
        }
    }
}

/// Blend `color` over the pixel at (x, y) at coverage `a` (0..1),
/// leaving the alpha channel untouched. Pixels are [B, G, R, A];
/// `color` is [R, G, B]. Mirrors `overview::blend_pixel`.
fn blend_pixel(pixels: &mut [u8], buf_w: i32, buf_h: i32, x: i32, y: i32, color: [u8; 3], a: f32) {
    if x < 0 || y < 0 || x >= buf_w || y >= buf_h || a <= 0.0 {
        return;
    }
    let off = ((y * buf_w + x) * 4) as usize;
    pixels[off] = crate::text::blend_channel(color[2], a, pixels[off]);
    pixels[off + 1] = crate::text::blend_channel(color[1], a, pixels[off + 1]);
    pixels[off + 2] = crate::text::blend_channel(color[0], a, pixels[off + 2]);
}

/// Rasterize the snap preview into `[B, G, R, A]` buffer pixels (the
/// `frame.rs` convention), at `raster`, for a rect of `size`: a
/// rounded rect (the frame radius) in the default accent violet at
/// `SNAP_PREVIEW_ALPHA`. The buffer is transparent outside the rect,
/// so the desktop shows through around it.
fn rasterize_snap_preview(size: Size<i32, Logical>, raster: i32) -> Vec<u8> {
    let buf_w = size.w * raster;
    let buf_h = size.h * raster;
    let mut pixels = vec![0u8; (buf_w * buf_h * 4) as usize];
    let rect_f = Rectangle::<f32, Buffer>::new(
        Point::from((0.0, 0.0)),
        Size::from((buf_w as f32, buf_h as f32)),
    );
    let radius = SNAP_PREVIEW_RADIUS * raster as f32;
    for row in 0..buf_h {
        for col in 0..buf_w {
            let cov = rounded_rect_cov(col as f32 + 0.5, row as f32 + 0.5, rect_f, radius);
            if cov <= 0.0 {
                continue;
            }
            let a = cov * SNAP_PREVIEW_ALPHA as f32 / 255.0;
            blend_pixel(&mut pixels, buf_w, buf_h, col, row, SNAP_PREVIEW_COLOR, a);
            let off = ((row * buf_w + col) * 4) as usize;
            pixels[off + 3] = pixels[off + 3].max((a * 255.0) as u8);
        }
    }
    pixels
}

/// One rendered snap preview buffer: the translucent target rect,
/// covering one zone rect. Follows the `MenuElement` pattern in
/// `menu.rs`.
pub struct SnapPreviewElement {
    inner: MemoryRenderBufferRenderElement<GlesRenderer>,
}

impl SnapPreviewElement {
    fn new(inner: MemoryRenderBufferRenderElement<GlesRenderer>) -> Self {
        Self { inner }
    }
}

impl Element for SnapPreviewElement {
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

impl RenderElement<GlesRenderer> for SnapPreviewElement {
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

/// The snap preview element, inserted at the front of the scene's
/// element list (topmost) — above the windows it previews over. A
/// no-op when no preview is live or the compositor is locked.
/// Follows the `insert_menu_elements` shape (generic over the scene
/// enum). The preview rect is placed in global space, so it is
/// translated into this output's local space and skipped when it
/// does not overlap this output.
pub fn insert_snap_preview_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    elements: Vec<E>,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<E>
where
    E: Element + From<SnapPreviewElement>,
{
    let Some(preview) = state.tiling.preview else {
        return elements;
    };
    if state.is_locked() {
        return elements;
    }
    let rect = preview.rect;
    if rect.size.w <= 0 || rect.size.h <= 0 {
        return elements;
    }
    let raster = crate::display::raster_scale(scale);
    let key = (rect.size.w, rect.size.h, raster);
    let buffer = match state.tiling.preview_buffers.get(&key) {
        Some(buffer) => buffer.clone(),
        None => {
            let pixels = rasterize_snap_preview(rect.size, raster);
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                Size::from((rect.size.w * raster, rect.size.h * raster)),
                raster,
                Transform::Normal,
                None,
            );
            state.tiling.preview_buffers.insert(key, buffer.clone());
            buffer
        }
    };
    // Prune the cache to the live preview's key (at most one buffer).
    state.tiling.preview_buffers.retain(|k, _| *k == key);
    // P3: the preview rect is in global space — translate into this
    // output's local space. A rect on the other display does not
    // belong in this output's scene at all.
    let local = Rectangle::new(rect.loc - output_geo.loc, rect.size);
    let local_area = Rectangle::new(Point::from((0, 0)), output_geo.size);
    if !local.overlaps(local_area) {
        return elements;
    }
    let location =
        Point::<f64, Physical>::from((local.loc.x as f64 * scale, local.loc.y as f64 * scale));
    let Some(element) = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        &buffer,
        None,
        None,
        Some(local.size),
        Kind::Unspecified,
    )
    .ok()
    .map(SnapPreviewElement::new) else {
        return elements;
    };
    let mut out = Vec::with_capacity(elements.len() + 1);
    out.push(E::from(element));
    out.extend(elements);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::{Point, Rectangle, Size};

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    fn point(x: i32, y: i32) -> Point<i32, Logical> {
        Point::from((x, y))
    }

    #[test]
    fn snap_zone_parses_bridge_directions() {
        assert_eq!(SnapZone::parse("left"), Some(SnapZone::Left));
        assert_eq!(SnapZone::parse("right"), Some(SnapZone::Right));
        assert_eq!(SnapZone::parse("top"), Some(SnapZone::Top));
        assert_eq!(SnapZone::parse("bottom"), Some(SnapZone::Bottom));
        assert_eq!(SnapZone::parse("top-left"), Some(SnapZone::TopLeft));
        assert_eq!(SnapZone::parse("top-right"), Some(SnapZone::TopRight));
        assert_eq!(SnapZone::parse("bottom-left"), Some(SnapZone::BottomLeft));
        assert_eq!(SnapZone::parse("bottom-right"), Some(SnapZone::BottomRight));
        assert_eq!(SnapZone::parse("up"), None);
        assert_eq!(SnapZone::parse(""), None);
        assert_eq!(SnapZone::parse("Left"), None);
        assert_eq!(SnapZone::Left.as_str(), "left");
        assert_eq!(SnapZone::TopRight.as_str(), "top-right");
    }

    #[test]
    fn snap_zone_left_edge_and_corner() {
        let output = rect(0, 0, 1280, 800);
        let union = rect(0, 0, 1280, 800);
        // Mid-left edge.
        assert_eq!(
            snap_zone_for_point(point(4, 400), output, union),
            Some(SnapZone::Left)
        );
        // 8 px in is outside the zone (the zone is < 8).
        assert_eq!(snap_zone_for_point(point(8, 400), output, union), None);
        // Interior.
        assert_eq!(snap_zone_for_point(point(400, 400), output, union), None);
        // Top-left corner wins over the edges.
        assert_eq!(
            snap_zone_for_point(point(4, 4), output, union),
            Some(SnapZone::TopLeft)
        );
        // Bottom-right corner.
        assert_eq!(
            snap_zone_for_point(point(1279, 799), output, union),
            Some(SnapZone::BottomRight)
        );
        // Top edge mid-way.
        assert_eq!(
            snap_zone_for_point(point(640, 4), output, union),
            Some(SnapZone::Top)
        );
        // Bottom edge mid-way.
        assert_eq!(
            snap_zone_for_point(point(640, 799), output, union),
            Some(SnapZone::Bottom)
        );
        // Right edge mid-way.
        assert_eq!(
            snap_zone_for_point(point(1279, 400), output, union),
            Some(SnapZone::Right)
        );
    }

    #[test]
    fn snap_zone_outside_the_output_is_none() {
        let output = rect(0, 0, 1280, 800);
        let union = rect(0, 0, 1280, 800);
        assert_eq!(snap_zone_for_point(point(-1, 400), output, union), None);
        assert_eq!(snap_zone_for_point(point(1280, 400), output, union), None);
    }

    #[test]
    fn snap_zone_shared_edge_in_extend_never_snaps() {
        // Extend right: primary (0,0,1280,800), secondary
        // (1280,0,1920,1080); the union spans (0,0,3200,1080).
        let union = rect(0, 0, 3200, 1080);
        let primary = rect(0, 0, 1280, 800);
        let secondary = rect(1280, 0, 1920, 1080);
        // The primary's right edge is interior — dragging across it
        // crosses to the second display, it never snaps.
        assert_eq!(snap_zone_for_point(point(1279, 400), primary, union), None);
        // The secondary's left edge is the same interior edge.
        assert_eq!(
            snap_zone_for_point(point(1280, 400), secondary, union),
            None
        );
        // The outer edges still snap: the primary's left, the
        // secondary's right, both tops (both start at y=0).
        assert_eq!(
            snap_zone_for_point(point(4, 400), primary, union),
            Some(SnapZone::Left)
        );
        assert_eq!(
            snap_zone_for_point(point(3199, 400), secondary, union),
            Some(SnapZone::Right)
        );
        assert_eq!(
            snap_zone_for_point(point(640, 4), primary, union),
            Some(SnapZone::Top)
        );
        assert_eq!(
            snap_zone_for_point(point(2000, 4), secondary, union),
            Some(SnapZone::Top)
        );
        // The primary's bottom edge is interior in y (the union
        // runs to 1080 below it): no snap there — below it is still
        // desktop (the taller secondary's area).
        assert_eq!(snap_zone_for_point(point(640, 799), primary, union), None);
        // The secondary's bottom edge IS the union bottom: it snaps.
        assert_eq!(
            snap_zone_for_point(point(2000, 1079), secondary, union),
            Some(SnapZone::Bottom)
        );
        // The primary's top-left corner still wins.
        assert_eq!(
            snap_zone_for_point(point(4, 4), primary, union),
            Some(SnapZone::TopLeft)
        );
    }

    #[test]
    fn snap_zone_extend_left_mirrors() {
        // Extend left: secondary (-1920,0,1920,1080), primary
        // (0,0,1920,1080); union (-1920,0,3840,1080).
        let union = rect(-1920, 0, 3840, 1080);
        let primary = rect(0, 0, 1920, 1080);
        let secondary = rect(-1920, 0, 1920, 1080);
        // The shared edge (x=0) never snaps on either side.
        assert_eq!(snap_zone_for_point(point(-1, 400), primary, union), None);
        assert_eq!(snap_zone_for_point(point(-1, 400), secondary, union), None);
        // The outer edges snap.
        assert_eq!(
            snap_zone_for_point(point(-1919, 400), secondary, union),
            Some(SnapZone::Left)
        );
        assert_eq!(
            snap_zone_for_point(point(1919, 400), primary, union),
            Some(SnapZone::Right)
        );
    }

    #[test]
    fn snap_frame_rect_halves_and_quarters() {
        let work = rect(0, 32, 1280, 768);
        assert_eq!(snap_frame_rect(SnapZone::Left, work), rect(0, 32, 640, 768));
        assert_eq!(
            snap_frame_rect(SnapZone::Right, work),
            rect(640, 32, 640, 768)
        );
        assert_eq!(snap_frame_rect(SnapZone::Top, work), work);
        assert_eq!(
            snap_frame_rect(SnapZone::Bottom, work),
            rect(0, 416, 1280, 384)
        );
        assert_eq!(
            snap_frame_rect(SnapZone::TopLeft, work),
            rect(0, 32, 640, 384)
        );
        assert_eq!(
            snap_frame_rect(SnapZone::TopRight, work),
            rect(640, 32, 640, 384)
        );
        assert_eq!(
            snap_frame_rect(SnapZone::BottomLeft, work),
            rect(0, 416, 640, 384)
        );
        assert_eq!(
            snap_frame_rect(SnapZone::BottomRight, work),
            rect(640, 416, 640, 384)
        );
    }

    #[test]
    fn snap_frame_rect_odd_sizes_split_cleanly() {
        // Odd widths/heights: the right/bottom half takes the extra
        // pixel, so the two halves exactly fill the work area.
        let work = rect(0, 0, 1281, 801);
        let left = snap_frame_rect(SnapZone::Left, work);
        let right = snap_frame_rect(SnapZone::Right, work);
        assert_eq!(left.size.w + right.size.w, 1281);
        assert_eq!(left.loc.x + left.size.w, right.loc.x);
        let top_left = snap_frame_rect(SnapZone::TopLeft, work);
        let bottom_left = snap_frame_rect(SnapZone::BottomLeft, work);
        assert_eq!(top_left.size.h + bottom_left.size.h, 801);
        assert_eq!(top_left.loc.y + top_left.size.h, bottom_left.loc.y);
    }

    fn test_state() -> GenesisState {
        use smithay::reexports::wayland_server::Display;
        let display = Display::<GenesisState>::new().expect("wayland display");
        GenesisState::new(display.handle(), Size::from((1280, 800)))
    }

    #[test]
    fn tiling_mode_toggles_per_workspace_and_retile_is_a_floating_no_op() {
        let mut state = test_state();
        assert!(!state.tiling_status(0).enabled);
        assert!(state.retile_current_workspace().is_empty());
        let status = state.set_tiling_mode(0, None);
        assert!(status.enabled);
        assert_eq!(status.workspace, 0);
        assert!(status.windows.is_empty());
        // A named hidden workspace tiles independently.
        assert!(state.set_tiling_mode(1, Some(true)).enabled);
        assert!(state.workspaces.tiling_at(0));
        assert!(state.workspaces.tiling_at(1));
        assert!(!state.set_tiling_mode(0, None).enabled);
        assert!(state.workspaces.tiling_at(1));
        // Past-the-end state reads floating and empty.
        let status = state.tiling_status(99);
        assert!(!status.enabled);
        assert!(status.windows.is_empty());
    }

    #[test]
    fn window_float_unknown_window_is_unknown_window() {
        let mut state = test_state();
        state.set_tiling_mode(0, Some(true));
        assert_eq!(state.window_float(99, true).err(), Some("unknown window"));
        assert_eq!(state.window_float(99, false).err(), Some("unknown window"));
        assert!(!state.window_is_tiled(99));
        assert!(!state.float_for_geometry_op(99));
        assert!(state.float_for_move_grab(99).is_none());
    }

    #[test]
    fn tile_layout_one_fills_the_work_area() {
        let work = rect(0, 32, 1280, 768);
        assert_eq!(tile_layout(1, work), vec![work]);
        assert!(tile_layout(0, work).is_empty());
    }

    #[test]
    fn tile_layout_two_is_side_by_side() {
        let work = rect(0, 32, 1280, 768);
        assert_eq!(
            tile_layout(2, work),
            vec![rect(0, 32, 640, 768), rect(640, 32, 640, 768)]
        );
    }

    #[test]
    fn tile_layout_three_is_two_over_one() {
        let work = rect(0, 32, 1280, 768);
        assert_eq!(
            tile_layout(3, work),
            vec![
                rect(0, 32, 640, 384),
                rect(640, 32, 640, 384),
                rect(0, 416, 1280, 384),
            ]
        );
    }

    #[test]
    fn tile_layout_four_is_two_by_two() {
        let work = rect(0, 32, 1280, 768);
        assert_eq!(
            tile_layout(4, work),
            vec![
                rect(0, 32, 640, 384),
                rect(640, 32, 640, 384),
                rect(0, 416, 640, 384),
                rect(640, 416, 640, 384),
            ]
        );
    }

    #[test]
    fn tile_layout_fills_the_work_area_exactly() {
        // Every cell inside the work area, no gaps, no overlap, and
        // the union of the cells is the work area — for 1..9 windows
        // and an odd-sized work area.
        let work = rect(0, 32, 1281, 769);
        for count in 1..=9 {
            let cells = tile_layout(count, work);
            assert_eq!(cells.len(), count, "count={count}");
            for cell in &cells {
                assert!(cell.loc.x >= work.loc.x);
                assert!(cell.loc.y >= work.loc.y);
                assert!(cell.loc.x + cell.size.w <= work.loc.x + work.size.w);
                assert!(cell.loc.y + cell.size.h <= work.loc.y + work.size.h);
            }
            for (i, a) in cells.iter().enumerate() {
                for b in cells.iter().skip(i + 1) {
                    assert!(!a.overlaps(*b), "count={count} cells overlap");
                }
            }
            let area: i32 = cells.iter().map(|c| c.size.w * c.size.h).sum();
            assert_eq!(area, work.size.w * work.size.h, "count={count}");
        }
    }
}
