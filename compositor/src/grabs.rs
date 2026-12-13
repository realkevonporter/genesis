// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive move / resize pointer grabs for xdg-toplevel windows.
//!
//! The host starts an interactive move/resize from a title-bar (44 px)
//! or edge (8 px) pointer press via `xdg_toplevel_move` /
//! `xdg_toplevel_resize` (see the SevynOS host, `wayland.cc`
//! `onPointerButton`). Smithay delivers those requests to
//! `XdgShellHandler::move_request` / `resize_request`; without those
//! handlers the requests are silently dropped (the Smithay 0.7
//! defaults are no-ops) and the window never moves — which is what
//! the SevynOS genesis-check proved on PR #185: drag produced no
//! measurable move, resize width stayed put, and no new
//! `SEVYN SURFACE COMMITTED` size ever arrived.
//!
//! These grabs are the compositor side of that contract. They are
//! started from `xdg_shell.rs` (`move_request` / `resize_request`)
//! with the pointer's current focus kept (`Focus::Keep` — the
//! window stays focused while it is dragged) and end on the left
//! button release. Geometry changes set `needs_redraw`: both
//! backends render only when that flag is set.
//!
//! The compositor also starts the same grabs itself, from a frame
//! press (see `input.rs` — title bar → move, edge/corner → resize);
//! both paths funnel through `start_move_grab` / `start_resize_grab`
//! below.

use smithay::{
    backend::input::ButtonState,
    desktop::Window,
    input::{
        keyboard::KeyboardGrab,
        pointer::{
            AxisFrame, ButtonEvent, Focus, GrabStartData, MotionEvent, PointerGrab,
            PointerInnerHandle, RelativeMotionEvent,
        },
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, Rectangle, Size},
    wayland::shell::xdg::ToplevelSurface,
};

use crate::{display::MIN_VISIBLE_PX, marker, server::GenesisState};

/// Linux input-event code for the left mouse button (`BTN_LEFT`,
/// `0x110`). The grab ends when this button is released.
const BTN_LEFT: u32 = 272;

/// Compositor-side sanity floor for an interactive resize. The host
/// applies its own minimum on configure (`wayland.cc` clamps to
/// `kMinWidth`/`kMinHeight`); this floor only stops a wild drag
/// from producing a degenerate configure.
/// The smallest content size a resize (pointer grab or programmatic,
/// see `window_ops.rs`) may produce. Shared so the two paths can never
/// drift apart.
pub(crate) const MIN_RESIZE_W: i32 = 320;
pub(crate) const MIN_RESIZE_H: i32 = 200;

/// A grab that is no longer over a live window ends itself instead
/// of moving a dead one.
fn window_alive(data: &GenesisState, window: &Window) -> bool {
    data.space.elements().any(|element| element == window)
}

/// Interactive move: the window follows the pointer from its grab
/// start, clamped so at least `MIN_VISIBLE_PX` stays on the output.
/// The grab's `motion` also tracks the snap zone for the preview,
/// and its `button` (release) snaps the window when the pointer is
/// in a zone (Phase C7 — see `tiling.rs`).
pub struct MoveGrab {
    window: Window,
    start_data: GrabStartData<GenesisState>,
    start_window_location: Point<i32, Logical>,
    /// The dragged window's registry id, when it has one — the
    /// release snap needs it (a `Window` alone has no id).
    id: Option<u64>,
    /// The window's geometry at grab start (surface location +
    /// content size) — the restore point for a snap at the end of
    /// this drag. When the drag started on a snapped window, this is
    /// the pre-snap rect the un-snap restored to (see
    /// `start_move_grab`); otherwise it is the geometry at grab
    /// start.
    start_geometry: Rectangle<i32, Logical>,
}

impl MoveGrab {
    pub fn new(
        window: Window,
        start_data: GrabStartData<GenesisState>,
        start_window_location: Point<i32, Logical>,
        start_geometry: Rectangle<i32, Logical>,
        id: Option<u64>,
    ) -> Self {
        Self {
            window,
            start_data,
            start_window_location,
            start_geometry,
            id,
        }
    }
}

/// Clamp a dragged window's location so at least `MIN_VISIBLE_PX`
/// stays inside the output union (P3: the union spans the primary
/// and the TV in extend, so a drag crosses the shared edge onto
/// the second display; in mirror the union is the primary).
///
/// Panic-proof by construction (drag-to-TV hardening): each
/// axis's max bound is raised to at least its min bound before
/// clamping, so a degenerate union — the TV unplugged mid-drag
/// shrinking the union under the window, a secondary smaller than
/// `MIN_VISIBLE_PX`, a window wider than the union — clamps to
/// the min edge instead of panicking in `i32::clamp` (which
/// requires min <= max). The old inline clamp panicked whenever
/// `union.size.h < MIN_VISIBLE_PX`.
fn clamped_move_location(
    new_loc: Point<i32, Logical>,
    size: Size<i32, Logical>,
    union: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    let min_x = union.loc.x + MIN_VISIBLE_PX - size.w;
    let max_x = (union.loc.x + union.size.w - MIN_VISIBLE_PX).max(min_x);
    let min_y = union.loc.y;
    let max_y = (union.loc.y + union.size.h - MIN_VISIBLE_PX).max(min_y);
    Point::from((new_loc.x.clamp(min_x, max_x), new_loc.y.clamp(min_y, max_y)))
}

impl PointerGrab<GenesisState> for MoveGrab {
    fn motion(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // The client still gets pointer motion (its focus is kept).
        handle.motion(data, focus, event);
        if !window_alive(data, &self.window) {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        let delta = event.location - self.start_data.location;
        let new_loc: Point<i32, Logical> =
            (self.start_window_location.to_f64() + delta).to_i32_round();
        // P3 (extend): the drag roams the union of the outputs, so
        // a window can be dragged across the shared edge onto the
        // second display. In mirror the union is the primary's rect
        // — the clamp is unchanged there. The window may hang
        // partly off the union's edges, but never lose more than
        // `MIN_VISIBLE_PX` of itself.
        let union = data.union_rect();
        let size = self.window.geometry().size;
        let clamped = clamped_move_location(new_loc, size, union);
        let (x, y) = (clamped.x, clamped.y);
        // C9: the drag wins over any in-flight animation (a no-op
        // once the first motion has cancelled it).
        if let Some(id) = self.id {
            data.cancel_animation(id);
        }
        data.space.map_element(self.window.clone(), (x, y), false);
        data.needs_redraw = true;
        // C7: the snap preview follows the pointer zone while
        // dragging. Maximized / fullscreen windows cannot snap
        // (`window_snap` refuses them), so no preview shows for
        // them. The zone is the pointer's, not the window's — the
        // pointer is what reaches the edge.
        let output = data.output_for_point(event.location.to_i32_round());
        let output_geo = data
            .space
            .output_geometry(&output)
            .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), data.output_size));
        let zone =
            crate::tiling::snap_zone_for_point(event.location.to_i32_round(), output_geo, union);
        let expanded = self
            .id
            .map(|id| data.manager_is_maximized(id) || data.manager_is_fullscreen(id))
            .unwrap_or(false);
        let next = if expanded {
            None
        } else {
            zone.map(|zone| {
                let work_area = data.work_area_for(&output);
                crate::tiling::SnapPreview {
                    zone,
                    rect: crate::tiling::snap_frame_rect(zone, work_area),
                }
            })
        };
        if data.tiling.preview != next {
            match next {
                Some(preview) => {
                    marker!(
                        "SNAP PREVIEW zone={} rect={}x{}+{},{}",
                        preview.zone.as_str(),
                        preview.rect.size.w,
                        preview.rect.size.h,
                        preview.rect.loc.x,
                        preview.rect.loc.y
                    );
                }
                None => {
                    marker!("SNAP PREVIEW CLEAR");
                }
            }
            data.tiling.preview = next;
            data.needs_redraw = true;
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if event.button == BTN_LEFT && event.state == ButtonState::Released {
            // C7: release in a snap zone snaps the window to the
            // preview zone — the restore point is the geometry at
            // grab start, so a re-snap restores to where the window
            // was before the drag. Otherwise the window stays where
            // the drag left it.
            if let Some(preview) = data.tiling.preview.take() {
                if let Some(id) = self.id {
                    let _ =
                        data.window_snap_with_restore(id, preview.zone, Some(self.start_geometry));
                }
            }
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<GenesisState> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut GenesisState) {
        // C7: a grab ending any other way (the window died, the grab
        // was cancelled) drops the preview without snapping. After a
        // release the button handler already took it, so this is a
        // no-op there.
        if data.tiling.preview.take().is_some() {
            marker!("SNAP PREVIEW CLEAR");
        }
    }
}

/// Interactive resize: the window's size follows the pointer from
/// its grab start, per the requested edge(s); left/top edges move
/// the origin with the size. The new size is applied via a configure
/// at most once per output frame, with the latest computed size
/// (Option B — see `PendingResize`): `motion` only records the
/// latest geometry, and the frame boundary sends it (the DRM
/// backend's VBlank, the nested backend's render). Sending one
/// configure per motion (~125/s) outran the client's per-configure
/// re-layout + blocking present, so the configure queue grew and the
/// window trailed the pointer (resize lag). The client acks and
/// commits; the commit is what the check asserts on.
pub struct ResizeGrab {
    window: Window,
    toplevel: ToplevelSurface,
    edges: ResizeEdge,
    start_data: GrabStartData<GenesisState>,
    start_geometry: Rectangle<i32, Logical>,
    /// The window's space element location at grab start. The
    /// left/top edges move the origin with the size, so the origin
    /// must anchor here — `start_geometry.loc` is window-local
    /// (usually (0, 0)), not the space location, and anchoring on it
    /// teleports a window that is not at the origin (the host never
    /// used the left/top edges, so this never manifested there).
    start_location: Point<i32, Logical>,
}

impl ResizeGrab {
    pub fn new(
        window: Window,
        toplevel: ToplevelSurface,
        edges: ResizeEdge,
        start_data: GrabStartData<GenesisState>,
        start_location: Point<i32, Logical>,
    ) -> Self {
        let start_geometry = window.geometry();
        Self {
            window,
            toplevel,
            edges,
            start_data,
            start_geometry,
            start_location,
        }
    }
}

/// The latest interactive-resize geometry recorded during a drag,
/// waiting for the next output frame (Option B — the resize-lag
/// complement). `ResizeGrab::motion` overwrites it on every motion;
/// the frame boundary drains it with at most one configure carrying
/// the latest size, so a fast drag cannot outrun the client's
/// per-configure re-layout + present. Kept on `GenesisState` (not
/// on the grab) because the frame boundary lives in the backends,
/// which cannot reach the active grab.
pub(crate) struct PendingResize {
    toplevel: ToplevelSurface,
    window: Window,
    size: Size<i32, Logical>,
    loc: Point<i32, Logical>,
    /// The window-local geometry loc at grab start (`start_geometry.loc`,
    /// usually (0, 0)) — carried so the flush can preserve `motion`'s
    /// exact `map_element` condition (`new_loc != start.loc`).
    start_loc: Point<i32, Logical>,
}

impl GenesisState {
    /// Send the pending interactive-resize configure, if any (the
    /// frame-boundary flush for Option B). A no-op when nothing is
    /// pending. The window is re-checked alive first: it may have
    /// died between the motion that recorded the geometry and this
    /// frame, and a configure to a dead toplevel must not go out.
    /// Sets `needs_redraw` so the moved frame is presented.
    pub(crate) fn flush_pending_resize_configure(&mut self) {
        let Some(pending) = self.pending_resize_configure.take() else {
            return;
        };
        if !window_alive(self, &pending.window) {
            return;
        }
        pending.toplevel.with_pending_state(|state| {
            state.size = Some(pending.size);
        });
        pending.toplevel.send_configure();
        if pending.loc != pending.start_loc {
            self.space.map_element(pending.window, pending.loc, false);
        }
        self.needs_redraw = true;
    }
}

/// The resize geometry for a pointer delta: whole-pixel size per
/// edge, clamped to `MIN_RESIZE_W/H` and the output union, with
/// left/top edges moving the origin so the opposite edge stays put.
/// Pure — the unit tests pin the rounding / clamp / origin rules
/// `motion` relies on, so the throttle cannot silently change them.
fn resize_geometry(
    start: Rectangle<i32, Logical>,
    start_location: Point<i32, Logical>,
    edges: ResizeEdge,
    dx: i32,
    dy: i32,
    union: Rectangle<i32, Logical>,
) -> (Size<i32, Logical>, Point<i32, Logical>) {
    let mut w = start.size.w;
    let mut h = start.size.h;
    match edges {
        ResizeEdge::Top => h = start.size.h - dy,
        ResizeEdge::Bottom => h = start.size.h + dy,
        ResizeEdge::Left => w = start.size.w - dx,
        ResizeEdge::Right => w = start.size.w + dx,
        ResizeEdge::TopLeft => {
            w = start.size.w - dx;
            h = start.size.h - dy;
        }
        ResizeEdge::BottomLeft => {
            w = start.size.w - dx;
            h = start.size.h + dy;
        }
        ResizeEdge::TopRight => {
            w = start.size.w + dx;
            h = start.size.h - dy;
        }
        ResizeEdge::BottomRight => {
            w = start.size.w + dx;
            h = start.size.h + dy;
        }
        ResizeEdge::None => {}
        // Non-exhaustive: a future protocol value resizes nothing.
        _ => {}
    }
    // P3 (extend): a resize may grow the window up to the union,
    // not just the primary — a window on the second display
    // resizes against the desktop it is on. In mirror the union
    // is the primary's rect, unchanged.
    // The union bound is raised to at least the floor: a union
    // smaller than the minimum window (output removed mid-resize)
    // must clamp to the floor, never panic in `i32::clamp`.
    w = w.clamp(MIN_RESIZE_W, union.size.w.max(MIN_RESIZE_W));
    h = h.clamp(MIN_RESIZE_H, union.size.h.max(MIN_RESIZE_H));
    // Left/top edges move the origin with the size, so the
    // opposite edge stays put. The origin anchors on the space
    // element location at grab start (see `start_location`),
    // not on the window-local geometry loc.
    let mut x = start_location.x;
    let mut y = start_location.y;
    if matches!(
        edges,
        ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft
    ) {
        x = (start_location.x + (start.size.w - w)).max(union.loc.x);
    }
    if matches!(
        edges,
        ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight
    ) {
        y = (start_location.y + (start.size.h - h)).max(union.loc.y);
    }
    (Size::from((w, h)), Point::from((x, y)))
}

impl PointerGrab<GenesisState> for ResizeGrab {
    fn motion(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, focus, event);
        if !window_alive(data, &self.window) {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        let dx = (event.location.x - self.start_data.location.x).round() as i32;
        let dy = (event.location.y - self.start_data.location.y).round() as i32;
        let (new_size, new_loc) = resize_geometry(
            self.start_geometry,
            self.start_location,
            self.edges,
            dx,
            dy,
            data.union_rect(),
        );
        if new_size != self.start_geometry.size || new_loc != self.start_location {
            // Option B (resize lag): record only the latest geometry
            // — the configure goes out at the next output frame, at
            // most one per frame (see `flush_pending_resize_configure`).
            // Sending one per motion outran the client's per-configure
            // re-layout + blocking present, so the configure queue
            // grew and the window trailed the pointer. `needs_redraw`
            // still fires here, so the frame that flushes the
            // configure is actually produced.
            data.pending_resize_configure = Some(PendingResize {
                toplevel: self.toplevel.clone(),
                window: self.window.clone(),
                size: new_size,
                loc: new_loc,
                start_loc: self.start_geometry.loc,
            });
            data.needs_redraw = true;
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if event.button == BTN_LEFT && event.state == ButtonState::Released {
            // The drag's final geometry must reach the client even
            // if no frame boundary follows: flush any configure
            // still waiting for the next frame before the grab ends,
            // so the window never rests at a stale size.
            data.flush_pending_resize_configure();
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<GenesisState> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut GenesisState) {
        // The grab ended without a release flush (the window died,
        // the grab was replaced): drop any configure still waiting
        // for a frame — its window is gone or another grab owns the
        // pointer now, so the geometry must not go out.
        data.pending_resize_configure.take();
    }
}

/// Build the grab-start data for a move/resize request: the
/// pointer's current focus + location, started by the left button.
pub fn grab_start_data(
    pointer: &smithay::input::pointer::PointerHandle<GenesisState>,
) -> GrabStartData<GenesisState> {
    GrabStartData {
        focus: pointer
            .current_focus()
            .map(|surface| (surface, pointer.current_location())),
        button: BTN_LEFT,
        location: pointer.current_location(),
    }
}

/// Start an interactive move grab on `pointer`, keeping the current
/// focus. Used by `xdg_shell.rs` `move_request` and by `input.rs`
/// frame title-bar presses.
pub fn start_move_grab(data: &mut GenesisState, window: Window, serial: smithay::utils::Serial) {
    let Some(_start_location) = data.space.element_location(&window) else {
        return;
    };
    // C7: dragging a snapped window away un-snaps it first — the
    // window restores to its pre-snap geometry, and the drag
    // proceeds from there. The pre-snap rect is also the drag's
    // restore point, so a re-snap at the end of this drag restores
    // to where the window was before the drag, not to where the drag
    // left it.
    let id = data
        .registry
        .records()
        .iter()
        .find(|record| record.window == window)
        .map(|record| record.id);
    let pre_snap = id.and_then(|id| data.snap_record(id).map(|record| record.pre_snap));
    // Persistent tiling: dragging a managed window floats it and
    // restores its pre-tile geometry instantly (like un-snapping
    // above), and the grid closes the gap. That rect is also the
    // drag's snap restore point.
    let pre_tile = id.and_then(|id| data.float_for_move_grab(id));
    if let Some(id) = id {
        let _ = data.window_unsnap_instant(id);
    }
    let start_window_location = data
        .space
        .element_location(&window)
        .unwrap_or(Point::from((0, 0)));
    let start_geometry = match pre_snap.or(pre_tile) {
        Some(rect) => rect,
        // The committed geometry (see `window_committed_rect`):
        // while a geometry animation is in flight the space
        // location is a transient intermediate, and a snap on
        // release would restore to it instead of the geometry
        // the last op set. (The drag anchor above stays the live
        // location — the pointer delta applies to where the
        // pixels are, not where they are headed.)
        None => id
            .and_then(|id| data.window_committed_rect(id))
            .unwrap_or_else(|| {
                // The current size, pending-aware (see
                // `window_current_size` in `tiling.rs`): the committed
                // geometry lags a configure the client has not acked yet.
                let size = id
                    .and_then(|id| data.window_current_size(id))
                    .unwrap_or_else(|| window.geometry().size);
                Rectangle::new(start_window_location, size)
            }),
    };
    let pointer = data.pointer.clone();
    let start_data = grab_start_data(&pointer);
    marker!("MOVE GRAB START window={:?}", window);
    pointer.set_grab(
        data,
        MoveGrab::new(
            window,
            start_data,
            start_window_location,
            start_geometry,
            id,
        ),
        serial,
        Focus::Keep,
    );
}

/// Start an interactive resize grab on `pointer`, keeping the
/// current focus. Used by `xdg_shell.rs` `resize_request` and by
/// `input.rs` frame edge/corner presses.
pub fn start_resize_grab(
    data: &mut GenesisState,
    window: Window,
    toplevel: ToplevelSurface,
    edges: ResizeEdge,
    serial: smithay::utils::Serial,
) {
    let Some(start_location) = data.space.element_location(&window) else {
        return;
    };
    // C7: a resize leaves the snap rect — the snap record goes (the
    // window keeps its current geometry; it is no longer snapped).
    // Persistent tiling: a resize drag floats a managed window
    // from its cell geometry, and the grid closes the gap.
    if let Some(id) = data
        .registry
        .records()
        .iter()
        .find(|record| record.window == window)
        .map(|record| record.id)
    {
        data.clear_snap(id);
        if data.float_for_geometry_op(id) {
            data.retile_current_workspace();
        }
    }
    let pointer = data.pointer.clone();
    let start_data = grab_start_data(&pointer);
    marker!("RESIZE GRAB START window={:?} edges={:?}", window, edges);
    pointer.set_grab(
        data,
        ResizeGrab::new(window, toplevel, edges, start_data, start_location),
        serial,
        Focus::Keep,
    );
}

// --- Menus (M3, see `menu.rs` + DESIGN.md §5.2) ---------------------------
//
// While a menu is open, Genesis holds a pointer grab + a keyboard
// grab: no pointer or key event reaches a client until the menu
// closes. The grabs are thin adapters over the state machine in
// `menu.rs` — the machine is what the unit tests prove; the grabs
// only translate Smithay callbacks into machine calls and unset
// themselves when the machine closes the menu.
//
// Lifecycle: `start_menu_grabs` runs on every successful `menu-open`
// (see `runtime_bridge.rs`) — opening another menu replaces the
// grabs along with the menu (the menu-bar title-switching path).
// Op closes (`menu-close`, `menu-clear`, a dropped session) do NOT
// unset the grabs: the next input event finds `open_menu` gone and
// the grab unsets itself and forwards the event normally (see
// `menu_gone`), so no timestamp has to be invented for an op close.
// The keyboard grab unsets the pointer grab through
// `data.pointer` (a different lock — safe); the pointer grab
// unsets the keyboard grab through `data.keyboard` (likewise).
// Neither grab ever calls its own handle's `unset_grab` on the
// OTHER device from inside the other's callback — only the
// inner-handle path for itself, which needs no lock.
// The same lock rule bans every other `KeyboardHandle` method
// that locks the keyboard's internal state from inside the
// keyboard grab's `input` — `current_focus()` included: the
// dispatch already holds that lock, so calling one deadlocks the
// compositor on the first keypress (caught by the C8 end-to-end
// case, 2026-12-04 — the grab body must only use the inner
// handle it is given and the state machine).

use smithay::{
    backend::input::KeyState,
    input::{
        keyboard::{KeyboardInnerHandle, ModifiersState},
        SeatHandler,
    },
    utils::Serial,
};

/// The pointer grab for an open menu: motion tracks the hover,
/// a press picks / opens a submenu / dismisses, release clears the
/// pressed fill, the wheel scrolls a tall menu. Nothing is ever
/// forwarded to a client while the menu is open.
pub struct MenuGrab {
    start_data: GrabStartData<GenesisState>,
}

impl MenuGrab {
    pub fn new(start_data: GrabStartData<GenesisState>) -> Self {
        Self { start_data }
    }

    /// The menu is gone (closed by an op while the grab was
    /// installed): unset both grabs and let this event flow to the
    /// client it was meant for. Returns true when the menu is gone.
    fn menu_gone(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        serial: Serial,
        time: u32,
    ) -> bool {
        if data.open_menu.is_some() {
            return false;
        }
        handle.unset_grab(self, data, serial, time, true);
        let keyboard = data.keyboard.clone();
        keyboard.unset_grab(data);
        true
    }

    /// The machine closed the menu (pick / dismiss): unset both
    /// grabs. The event that closed it is consumed — it never
    /// reaches a client (a click-away dismisses without activating
    /// what is behind the menu).
    fn menu_closed(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        serial: Serial,
        time: u32,
    ) {
        handle.unset_grab(self, data, serial, time, true);
        let keyboard = data.keyboard.clone();
        keyboard.unset_grab(data);
    }
}

impl PointerGrab<GenesisState> for MenuGrab {
    fn motion(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        if self.menu_gone(data, handle, event.serial, event.time) {
            handle.motion(data, focus, event);
            return;
        }
        data.menu_pointer_motion(event.location);
    }

    fn relative_motion(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        // Relative motion carries no serial and its timestamp is
        // microseconds; a stale-grab cleanup mints a serial and
        // converts the timestamp for the unset.
        let serial = data.next_serial();
        if self.menu_gone(data, handle, serial, (event.utime / 1000) as u32) {
            handle.relative_motion(data, focus, event);
        }
        // Relative motion carries no location: nothing to hover.
    }

    fn button(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &ButtonEvent,
    ) {
        if self.menu_gone(data, handle, event.serial, event.time) {
            handle.button(data, event);
            return;
        }
        match event.state {
            ButtonState::Pressed => {
                if data.menu_pointer_press(data.pointer_location) {
                    self.menu_closed(data, handle, event.serial, event.time);
                }
            }
            ButtonState::Released => {
                data.menu_pointer_release();
            }
        }
    }

    fn axis(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        details: AxisFrame,
    ) {
        // The frame carries no serial (axis events have none), so a
        // stale-grab cleanup mints one for the unset.
        let serial = data.next_serial();
        if self.menu_gone(data, handle, serial, details.time) {
            handle.axis(data, details);
            return;
        }
        // The frame carries the continuous amounts (see `input.rs`
        // `axis_amounts`: a discrete wheel click is one line).
        data.menu_pointer_axis(data.pointer_location, details.axis.1);
    }

    fn frame(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeBeginEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_swipe_begin(data, event);
        }
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeUpdateEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_swipe_update(data, event);
        }
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureSwipeEndEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_swipe_end(data, event);
        }
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchBeginEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_pinch_begin(data, event);
        }
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchUpdateEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_pinch_update(data, event);
        }
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GesturePinchEndEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_pinch_end(data, event);
        }
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureHoldBeginEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_hold_begin(data, event);
        }
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut GenesisState,
        handle: &mut PointerInnerHandle<'_, GenesisState>,
        event: &smithay::input::pointer::GestureHoldEndEvent,
    ) {
        if data.open_menu.is_none() {
            handle.gesture_hold_end(data, event);
        }
    }

    fn start_data(&self) -> &GrabStartData<GenesisState> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut GenesisState) {}
}

/// The keyboard grab for an open menu: every key goes to the menu
/// machine (Down/Up/Left/Right/Enter/Space/Esc/Tab), never to the
/// app behind the menu. Focus changes are swallowed while the grab
/// is held — `keyboard_focus_id` does not change just because a
/// menu is open (design §5.2); the pending focus is restored when
/// the grab unsets.
pub struct MenuKeyboardGrab {
    start_data: smithay::input::keyboard::GrabStartData<GenesisState>,
}

impl MenuKeyboardGrab {
    pub fn new(start_data: smithay::input::keyboard::GrabStartData<GenesisState>) -> Self {
        Self { start_data }
    }
}

impl KeyboardGrab<GenesisState> for MenuKeyboardGrab {
    fn input(
        &mut self,
        data: &mut GenesisState,
        handle: &mut KeyboardInnerHandle<'_, GenesisState>,
        keycode: smithay::input::keyboard::Keycode,
        key_state: KeyState,
        modifiers: Option<ModifiersState>,
        serial: Serial,
        time: u32,
    ) {
        // The menu is gone (closed by an op while the grab was
        // installed): unset both grabs and forward the key to the
        // focused client.
        if data.open_menu.is_none() {
            handle.unset_grab(self, data, serial, true);
            let pointer = data.pointer.clone();
            pointer.unset_grab(data, serial, time);
            handle.input(data, keycode, key_state, modifiers, serial, time);
            return;
        }
        // Only presses act (a release is a no-op — the menu has no
        // key-repeat behaviour and no held-key state).
        if key_state != KeyState::Pressed {
            return;
        }
        let keysym = handle.keysym_handle(keycode).modified_sym();
        data.menu_key(keysym);
        if data.open_menu.is_none() {
            // The key closed the menu (pick / Esc / Tab): unset
            // both grabs. The keyboard grab unsets itself through
            // the inner handle (no lock — `KeyboardHandle::unset_grab`
            // would deadlock on the lock this dispatch already holds);
            // the pointer grab unsets through `data.pointer`.
            handle.unset_grab(self, data, serial, true);
            let pointer = data.pointer.clone();
            pointer.unset_grab(data, serial, time);
        }
    }

    fn set_focus(
        &mut self,
        _data: &mut GenesisState,
        _handle: &mut KeyboardInnerHandle<'_, GenesisState>,
        _focus: Option<<GenesisState as SeatHandler>::KeyboardFocus>,
        _serial: Serial,
    ) {
        // Swallowed: the menu is a grab, not a focus change.
    }

    fn start_data(&self) -> &smithay::input::keyboard::GrabStartData<GenesisState> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut GenesisState) {}
}

/// Start the menu grabs on `pointer` + `keyboard`: the pointer
/// focus clears (no client gets pointer events while the menu is
/// open) and the keyboard focus stays where it is (the grab swallows
/// focus changes). Called on every successful `menu-open` — opening
/// another menu replaces the grabs along with the menu. No-op when
/// no menu is open (a failed open leaves no grab behind).
pub fn start_menu_grabs(data: &mut GenesisState) {
    if data.open_menu.is_none() {
        return;
    }
    let serial = data.next_serial();
    let pointer = data.pointer.clone();
    let start_data = grab_start_data(&pointer);
    marker!("MENU GRAB START");
    pointer.set_grab(data, MenuGrab::new(start_data), serial, Focus::Clear);
    let keyboard = data.keyboard.clone();
    let keyboard_start_data = smithay::input::keyboard::GrabStartData {
        focus: keyboard.current_focus(),
    };
    keyboard.set_grab(data, MenuKeyboardGrab::new(keyboard_start_data), serial);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    /// The grab-start geometry / location for a 640x480 window at (100, 100)
    /// on a 1920x1080 output.
    fn start() -> (
        Rectangle<i32, Logical>,
        Point<i32, Logical>,
        Rectangle<i32, Logical>,
    ) {
        (
            rect(0, 0, 640, 480),
            Point::from((100, 100)),
            rect(0, 0, 1920, 1080),
        )
    }

    #[test]
    fn resize_geometry_right_edge_grows_and_keeps_origin() {
        let (start_geo, start_loc, union) = start();
        let (size, loc) = resize_geometry(start_geo, start_loc, ResizeEdge::Right, 50, 0, union);
        assert_eq!(size, Size::from((690, 480)));
        assert_eq!(loc, Point::from((100, 100)));
    }

    #[test]
    fn resize_geometry_left_edge_moves_origin_with_size() {
        let (start_geo, start_loc, union) = start();
        // Drag left: the window grows leftwards, the origin moves with it.
        let (size, loc) = resize_geometry(start_geo, start_loc, ResizeEdge::Left, -50, 0, union);
        assert_eq!(size, Size::from((690, 480)));
        assert_eq!(loc, Point::from((50, 100)));
        // Drag right: the window shrinks from the left, the origin follows.
        let (size, loc) = resize_geometry(start_geo, start_loc, ResizeEdge::Left, 100, 0, union);
        assert_eq!(size, Size::from((540, 480)));
        assert_eq!(loc, Point::from((200, 100)));
    }

    #[test]
    fn resize_geometry_top_edge_moves_origin_with_size() {
        let (start_geo, start_loc, union) = start();
        let (size, loc) = resize_geometry(start_geo, start_loc, ResizeEdge::Top, 0, 30, union);
        assert_eq!(size, Size::from((640, 450)));
        assert_eq!(loc, Point::from((100, 130)));
    }

    #[test]
    fn resize_geometry_bottom_right_grows_both() {
        let (start_geo, start_loc, union) = start();
        let (size, loc) = resize_geometry(
            start_geo,
            start_loc,
            ResizeEdge::BottomRight,
            100,
            50,
            union,
        );
        assert_eq!(size, Size::from((740, 530)));
        assert_eq!(loc, Point::from((100, 100)));
    }

    #[test]
    fn resize_geometry_clamps_to_min_size() {
        let (start_geo, start_loc, union) = start();
        // A wild drag inwards never goes below the 320x200 floor.
        let (size, _) = resize_geometry(
            start_geo,
            start_loc,
            ResizeEdge::BottomRight,
            -1000,
            -1000,
            union,
        );
        assert_eq!(size, Size::from((320, 200)));
    }

    #[test]
    fn resize_geometry_clamps_to_output_union() {
        let (start_geo, start_loc, union) = start();
        // A wild drag outwards never grows past the output union.
        let (size, _) = resize_geometry(
            start_geo,
            start_loc,
            ResizeEdge::BottomRight,
            5000,
            5000,
            union,
        );
        assert_eq!(size, Size::from((1920, 1080)));
        // The origin never leaves the union either.
        let (_, loc) = resize_geometry(start_geo, start_loc, ResizeEdge::Left, -5000, 0, union);
        assert_eq!(loc.x, 0);
    }

    #[test]
    fn resize_geometry_no_motion_is_identity() {
        let (start_geo, start_loc, union) = start();
        let (size, loc) = resize_geometry(start_geo, start_loc, ResizeEdge::Right, 0, 0, union);
        assert_eq!(size, Size::from((640, 480)));
        assert_eq!(loc, Point::from((100, 100)));
    }

    #[test]
    fn move_clamp_crosses_onto_the_secondary_display() {
        // Extend: primary 1920x1080 at (0,0), 4K TV beside it —
        // the union spans both, and a drag well onto the TV keeps
        // its location (the crossing itself is not clamped back).
        let union = rect(0, 0, 1920 + 3840, 2160);
        let loc = clamped_move_location(Point::from((3000, 500)), Size::from((800, 600)), union);
        assert_eq!(loc, Point::from((3000, 500)));
        // Straddling the shared edge is allowed.
        let loc = clamped_move_location(Point::from((1700, 100)), Size::from((800, 600)), union);
        assert_eq!(loc, Point::from((1700, 100)));
    }

    #[test]
    fn move_clamp_keeps_min_visible_at_union_edges() {
        let union = rect(0, 0, 1920 + 3840, 2160);
        // Dragged past the TV's right edge: MIN_VISIBLE_PX stays.
        let loc = clamped_move_location(Point::from((9000, 100)), Size::from((800, 600)), union);
        assert_eq!(loc.x, 1920 + 3840 - MIN_VISIBLE_PX);
        // Dragged off the left: all but MIN_VISIBLE_PX may leave.
        let loc = clamped_move_location(Point::from((-9000, -50)), Size::from((800, 600)), union);
        assert_eq!(loc, Point::from((MIN_VISIBLE_PX - 800, 0)));
    }

    #[test]
    fn move_clamp_survives_output_removed_mid_drag() {
        // The TV is unplugged mid-drag: the union shrinks to the
        // primary while the window sits at TV coordinates. The
        // next motion clamps it back onto the primary instead of
        // stranding (or panicking).
        let union = rect(0, 0, 1920, 1080);
        let loc = clamped_move_location(Point::from((3000, 1500)), Size::from((800, 600)), union);
        assert_eq!(
            loc,
            Point::from((1920 - MIN_VISIBLE_PX, 1080 - MIN_VISIBLE_PX))
        );
    }

    #[test]
    fn move_clamp_never_panics_on_degenerate_union() {
        // A union shorter than MIN_VISIBLE_PX panicked the old
        // inline clamp (min > max). It now clamps to the top edge.
        let union = rect(0, 0, 640, 50);
        let loc = clamped_move_location(Point::from((100, 500)), Size::from((800, 600)), union);
        assert_eq!(loc.y, 0);
        // A window wider than the whole union, and an empty union.
        let loc = clamped_move_location(
            Point::from((0, 0)),
            Size::from((4000, 600)),
            rect(0, 0, 1920, 1080),
        );
        assert_eq!(loc.x, 0);
        let loc = clamped_move_location(
            Point::from((10, 10)),
            Size::from((800, 600)),
            rect(0, 0, 0, 0),
        );
        assert_eq!(loc, Point::from((-MIN_VISIBLE_PX, 0)));
    }

    #[test]
    fn resize_geometry_never_panics_on_tiny_union() {
        // Output removed mid-resize: the union is smaller than
        // the 320x200 floor — the size clamps to the floor.
        let (size, _) = resize_geometry(
            rect(0, 0, 640, 480),
            Point::from((0, 0)),
            ResizeEdge::BottomRight,
            500,
            500,
            rect(0, 0, 100, 80),
        );
        assert_eq!(size, Size::from((MIN_RESIZE_W, MIN_RESIZE_H)));
    }
}
