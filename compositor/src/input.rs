// SPDX-License-Identifier: GPL-3.0-or-later
//! Input routing — pointer + keyboard, and the Stage 2 focus policy.
//!
//! How input flows in the nested compositor: the parent compositor sends
//! pointer/keyboard events to the winit window; the winit backend turns
//! them into Smithay [`InputEvent`]s; this module hit-tests them against
//! the compositor-owned scene (`Space<Window>`) and routes them to the
//! surface actually under the pointer, or to the keyboard-focused surface.
//!
//! How input flows standalone (Stage 3): libinput delivers pointer /
//! keyboard / touch events from the kernel devices; [`dispatch_libinput_event`]
//! routes them through the *same* hit-test and focus rules. Pointer
//! motion is relative (deltas accumulate, clamped to the output) or
//! absolute (transformed from physical panel pixels through
//! [`physical_to_logical`]); touch follows the pointer rule — down
//! raises and focuses the touched window, motion/up go to the surface
//! under the touch point, and every touch event is framed to the client.
//!
//! Touch was verified against the pointer rule in Stage 3 (not just
//! asserted): `touch_down` calls the same [`hit_test`] as
//! `pointer_button` and raises + click-to-focuses on a hit, `touch_motion`
//! hit-tests the same way `pointer_motion` does, and a touch on empty
//! space delivers to no surface — exactly the pointer's empty-space
//! rule. No fix was needed; the only touch/pointer difference is
//! deliberate (touch motion never moves *pointer* focus).
//!
//! ## Stage 2 focus policy (the default, until the Shell defines its own)
//!
//! * A new toplevel takes keyboard focus and is marked `Activated`
//!   (see `xdg_shell.rs`).
//! * Pointer motion moves *pointer* focus only — the leaf surface under
//!   the pointer (subsurfaces included, via `Window::surface_under`).
//!   Moving the pointer never steals keyboard focus.
//! * Pointer press on a window raises it to the top of the stacking order
//!   and moves *keyboard* focus to it (click-to-focus).
//! * Pointer press on empty space clears pointer focus; keyboard focus is
//!   unchanged.
//! * When the focused toplevel goes away, focus moves to the topmost
//!   remaining window, or to none (see `reconcile_surfaces`).
//!
//! This policy is the compositor's default, not the Shell's policy: the
//! Shell defines window/focus policy for the product (see COMPOSITOR_PLAN.md,
//! "Window / focus policy"), and Genesis is the mechanism. When the Shell
//! arrives, this module is where its policy lands.
//!
//! ## Stage 4 adoption focus policy (see COMPOSITOR_PLAN.md, Stage 4)
//!
//! * Pointer hit-test runs adoption-first: inside a Browser window's
//!   adopted content rect, the pointer hits the adopted Chromium
//!   surface; elsewhere in the window it hits the Browser chrome.
//! * Clicking the content rect focuses the Chromium surface (keys go
//!   to the page) while the `Activated` state stays on the Browser
//!   toplevel; clicking the chrome focuses the Browser app.
//! * The adopted toplevel is never activated except through the
//!   Browser window's focus, and never raised on its own — a press
//!   inside the rect raises the Browser window.
//! * Pointer hover alone never moves keyboard focus (the Stage 2 rule
//!   stands): keys go to the page after a click on the content, not
//!   merely because the pointer is over it. This is the one reading
//!   of the plan's "when the Browser window is focused and the pointer
//!   is over the content rect, keys go to the page" that is consistent
//!   with the hover rule; see `compositor/README.md` for the
//!   ambiguity note.
//!
//! ## Locked input routing (session lock, see `session_lock.rs`)
//!
//! While locked, [`hit_test`] returns only the lock surface: the lock
//! surface covers the whole output, so every pointer / touch point
//! hits it, and no toplevel or layer can be hit at all. A press on it
//! focuses it (never raises anything — it is not in the `Space`) and
//! keys go to it; a press anywhere else is impossible, because there
//! is no "anywhere else". Move / resize / popup grabs are refused at
//! their request sites (`xdg_shell.rs`), and toplevel / layer /
//! adopted focus moves are refused in `GenesisState` (`server.rs`,
//! `adoption.rs`), so no path can move focus off the lock surface
//! while locked. When the lock client dies without unlocking, the
//! lock surface is gone and the hit-test finds nothing: input is
//! dropped, and the session stays locked (fail-closed).
//!
//! ## Layer surfaces (the Shell migration)
//!
//! The Shell is a layer-shell `Background` surface, not a toplevel —
//! so it can never be raised above app windows (it is not in the
//! `Space` at all). The hit-test runs in stacking order: `Overlay`
//! and `Top` layers first, then the `Space` (toplevels, adoption
//! first), then `Bottom` and `Background` layers. A press on a layer
//! surface never raises anything; when the layer can receive keyboard
//! focus (`Exclusive` / `OnDemand` interactivity) the press moves
//! keyboard focus to it (see `GenesisState::set_keyboard_focus_layer`)
//! and clears the `Activated` state on every toplevel. A press on
//! empty space still leaves keyboard focus unchanged.
//!
//! Pointer motion, scroll, and touch motion route to the leaf surface
//! under the pointer whatever it is — toplevel or layer — through the
//! same [`hit_test`].
//!
//! ## Frame hit-test (G1, server-side window frames)
//!
//! The compositor owns the window frame (see `server.rs` — frame
//! rect = client rect expanded by the insets). [`hit_test`] consults
//! the frame rect *before* any surface hit, topmost window first: a
//! point in a non-content frame zone hits the frame, never a client.
//! A title-bar press starts a `MoveGrab`, an edge/corner press starts
//! a `ResizeGrab` (all eight edges), a title-bar double-click (same
//! window, <500ms) is detected here and toggles fullscreen in G3,
//! and pointer motion selects the resize cursor shape for the zone
//! (G1 selects the name only; G5 renders named shapes). A touch on
//! the frame raises + focuses the window but starts no grab.

use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, AxisRelativeDirection, AxisSource, ButtonState, Event,
            GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent, GestureSwipeUpdateEvent,
            InputBackend, InputEvent, KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent,
            PointerButtonEvent, PointerMotionEvent, ProximityState, TabletToolDescriptor,
            TabletToolEvent, TabletToolProximityEvent, TouchEvent, TouchSlot,
        },
        libinput::LibinputInputBackend,
        winit::WinitInput,
    },
    desktop::{layer_map_for_output, LayerSurface, Window, WindowSurfaceType},
    input::{
        keyboard::{FilterResult, Keysym, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent as PinchUpdate,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent as SwipeUpdate,
            MotionEvent, RelativeMotionEvent,
        },
        touch::{DownEvent, MotionEvent as TouchMotion, UpEvent},
    },
    reexports::{
        input::{
            event::{
                pointer::ButtonState as InputButtonState,
                switch::{Switch as InputSwitch, SwitchState as InputSwitchState},
                tablet_tool::TipState as InputTipState,
            },
            DeviceCapability as InputDeviceCapability,
        },
        wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Physical, Point, Raw, Serial, Size, Transform},
    wayland::{
        shell::wlr_layer::Layer as WlrLayer,
        tablet_manager::{TabletDescriptor, TabletSeatTrait, TabletToolHandle},
    },
};

use crate::{
    accessibility::StickyModifier,
    diag,
    frame::FrameButton,
    grabs::{start_move_grab, start_resize_grab},
    marker,
    server::{FrameZone, GenesisState},
    tablet::tool_type_label,
    tablet::TabletAxes,
};

/// Double-click window for the title bar (ms): a second title-bar
/// press on the same window within this long is a double-click.
/// Matches the host's 500ms (`wayland.cc` `onPointerButton`) and the
/// genesis-check's double-click cadence.
const TITLE_BAR_DOUBLE_CLICK_MS: u32 = 500;

/// Map a point from an absolute input device's physical output space
/// (the panel's native pixels, untransformed) into logical compositor
/// space: apply the output transform, then divide by the integer scale.
///
/// The transform direction is the inverse of the render transform
/// (the renderer maps logical → physical with `transform.invert()`),
/// so physical → logical applies `transform` itself. Pure function,
/// unit-tested below.
pub(crate) fn physical_to_logical(
    point: Point<f64, Physical>,
    physical_size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
) -> Point<f64, Logical> {
    // C3: the scale is fractional — an absolute device reports in
    // physical pixels, and the logical point is the physical point
    // through the transform, divided by the fractional scale.
    let transformed = transform.transform_point_in(point, &physical_size.to_f64());
    // A non-finite/non-positive scale would poison the pointer
    // with inf/NaN; treat it as 1.0 (the protocol layer validates
    // scales before they are stored — this guards the rest).
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    Point::from((transformed.x / scale, transformed.y / scale))
}

/// Clamp a logical pointer location inside the union of the mapped
/// outputs. P3 (extend): the pointer roams the union, crossing the
/// shared edge between displays. In mirror every output is at
/// (0, 0), so the union is the primary's rect — the clamp is
/// unchanged there.
fn clamp_to_output(state: &GenesisState, location: Point<f64, Logical>) -> Point<f64, Logical> {
    crate::display::clamp_point_to_rect(location, state.union_rect())
}

/// What the pointer hit: a toplevel window in the `Space`, a layer
/// surface in the output's `LayerMap`, or — while locked — the lock
/// surface (see `session_lock.rs`). A lock hit never raises (the lock
/// surface is not in the `Space`) and never carries a registry id or a
/// layer namespace — the pointer/keyboard focus markers report `lock`
/// for it. `pub(crate)` — the drag policy (`drag.rs`) matches on
/// this to decide drop eligibility and the target rect.
pub(crate) enum HitTarget {
    Window(Window),
    Layer(LayerSurface),
    Lock(WlSurface),
}

/// What a hit-test found: a leaf surface (toplevel or layer), a
/// window frame zone, or the open menu (M3). A frame hit has no leaf
/// surface — a press on the frame never reaches a client (see
/// [`hit_test`]); a menu hit likewise never reaches a client — the
/// menu grab owns the pointer while the menu is open. `pub(crate)`
/// — the drag policy (`drag.rs`) needs the target.
pub(crate) enum Hit {
    Surface(HitTarget, WlSurface, Point<i32, Logical>),
    Frame(Window, FrameZone),
    Menu,
}

impl Hit {
    /// The leaf surface and its origin for pointer/touch focus, if
    /// this hit has one. A frame hit focuses no surface.
    pub(crate) fn surface_focus(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        match self {
            Hit::Surface(_, surface, origin) => Some((surface.clone(), origin.to_f64())),
            Hit::Frame(..) | Hit::Menu => None,
        }
    }
}

/// The pointer/keyboard-focus id + layer + lock flag for a hit: the
/// registry id of the hit window, the namespace of a hit layer, or
/// neither for a frame hit / empty space. A lock hit sets the lock
/// flag (see `HitTarget`).
fn focus_id_and_layer(
    state: &GenesisState,
    hit: &Option<Hit>,
) -> (Option<u64>, Option<String>, bool) {
    match hit {
        Some(Hit::Surface(HitTarget::Window(window), _, _)) => (
            state
                .registry
                .records()
                .iter()
                .find(|record| record.window == *window)
                .map(|record| record.id),
            None,
            false,
        ),
        Some(Hit::Surface(HitTarget::Layer(layer), _, _)) => {
            (None, Some(layer.namespace().to_string()), false)
        }
        Some(Hit::Surface(HitTarget::Lock(_), _, _)) => (None, None, true),
        _ => (None, None, false),
    }
}

/// Hit-test one layer of the output's `LayerMap` (topmost surface on
/// that layer first). Returns the layer surface, the leaf surface under
/// the pointer, and the leaf surface's origin in **global compositor
/// space** — or `None` when the pointer is over no surface on that
/// layer.
fn layer_hit_test(
    state: &GenesisState,
    location: Point<f64, Logical>,
    layer: WlrLayer,
) -> Option<(LayerSurface, WlSurface, Point<i32, Logical>)> {
    let layer_map = layer_map_for_output(&state.output);
    let surface = layer_map.layer_under(layer, location)?;
    let geometry = layer_map.layer_geometry(surface)?;
    let layer_point = location - geometry.loc.to_f64();
    let (leaf, leaf_location) = surface.surface_under(layer_point, WindowSurfaceType::ALL)?;
    Some((surface.clone(), leaf, geometry.loc + leaf_location))
}

/// Hit-test the pointer location against the scene. Returns the hit
/// target, the leaf surface under the pointer, and the leaf surface's
/// origin in **global compositor space** — or `None` when the pointer
/// is over empty space.
///
/// Stacking order (topmost first): `Overlay` and `Top` layers, then
/// the `Space` (toplevels, frame first, adoption next — see below),
/// then `Bottom` and `Background` layers. The Shell is a `Background`
/// layer, so a click on empty desktop hits it last and can never raise
/// it above an app window; a click on an app window hits the window
/// first.
///
/// Frame-first (G1): before any surface hit, the topmost window whose
/// frame rect contains the point wins — a press on the frame never
/// reaches a client, and a frame overlapping a lower window's client
/// area wins over it (the frame is drawn above). A point in the
/// frame's content zone falls through to the surface/adoption logic
/// below: the frame test only claims non-content zones.
///
/// Stage 4 (adoption) runs first inside the `Space` test: a position
/// inside a Browser window's adopted content rect hits the adopted
/// Chromium surface; anywhere else in the window it hits the Browser
/// chrome surfaces (the normal `Space` hit-test below — the adopted
/// window is not in the `Space`, so the space test can only ever
/// return the Browser window there). The adopted window's location is
/// its Browser window's output position plus the rect origin, computed
/// from the live scene.
///
/// The global origin is what Smithay's input handles expect:
/// `PointerHandle::motion` and `TouchHandle::down` both document the
/// focus point as "the coordinates of [the surface's] origin in the
/// global compositor space". (`Window::surface_under` returns the
/// origin in window-local space, so the window's own location is added
/// here; a window-local origin would silently misroute surface-local
/// coordinates for any window not at (0, 0).)
fn hit_test(state: &GenesisState, location: Point<f64, Logical>) -> Option<Hit> {
    // While locked, only the lock surface exists for input: it covers
    // the whole output under the pointer, so every point hits it — and no
    // toplevel, layer, or adopted surface can be hit at all. When the
    // lock client died without unlocking there is no lock surface
    // left, so nothing is hit and the input is dropped (the session
    // stays locked — see `session_lock.rs`).
    if state.is_locked() {
        // The surface for the output under the pointer (or the
        // single-surface fallback), with that output's origin — in
        // extend a lock surface on the second display starts at
        // that display's location, not (0, 0), so surface-local
        // coordinates land on the surface the user sees there.
        let output = state.output_for_point(Point::from((
            location.x.floor() as i32,
            location.y.floor() as i32,
        )));
        let origin = state
            .space
            .output_geometry(&output)
            .map(|geo| geo.loc)
            .unwrap_or_else(|| Point::from((0, 0)));
        return state
            .lock_surface_for_output(&output)
            .map(|(surface, _configured)| {
                Hit::Surface(HitTarget::Lock(surface.clone()), surface, origin)
            });
    }

    // The open menu is topmost (M3, design §5.2): a point inside any
    // level of its chain hits the menu, before Overlay/Top layers.
    // A menu hit focuses no surface — the menu grab owns the pointer
    // while the menu is open, and a press outside the menu dismisses
    // it there (see `MenuGrab`).
    if state.menu_contains_point(location) {
        return Some(Hit::Menu);
    }

    // Layers above windows first.
    for layer in [WlrLayer::Overlay, WlrLayer::Top] {
        if let Some((surface, leaf, origin)) = layer_hit_test(state, location, layer) {
            return Some(Hit::Surface(HitTarget::Layer(surface), leaf, origin));
        }
    }
    // Frame-first (G1): the topmost window whose frame rect contains
    // the point. A non-content zone returns a frame hit; a content
    // zone breaks to the surface/adoption logic below.
    for window in state.space.elements().rev() {
        let Some(zone) = state.frame_zone(window, location) else {
            continue;
        };
        if zone != FrameZone::Content {
            return Some(Hit::Frame(window.clone(), zone));
        }
        break;
    }
    // The topmost Space element at the point, if any. A floating
    // window stacked above the Browser wins the hit even inside the
    // adopted rect: the adoption check below must not shadow Space
    // windows — the render order already draws the adopted content
    // below any window stacked above the Browser (see
    // `splice_adopted`), so input must agree, or a window overlapping
    // the Browser's content area is visible but unclickable there.
    // Only the adoption's own Browser window falls through to the
    // adoption check: a point inside its rect is Browser content
    // (the adopted Chromium), a point outside it is Browser chrome.
    let space_hit = state
        .space
        .element_under(location)
        .and_then(|(window, window_location)| {
            let window_point = location - window_location.to_f64();
            window
                .surface_under(window_point, WindowSurfaceType::ALL)
                .map(|(surface, surface_location)| {
                    (window, window_location, surface, surface_location)
                })
        });
    if let Some((window, window_location, surface, surface_location)) = space_hit.clone() {
        if state.adoption_for_browser_window(window).is_none() {
            return Some(Hit::Surface(
                HitTarget::Window(window.clone()),
                surface,
                window_location + surface_location,
            ));
        }
    }
    for adoption in state.adoptions.clone() {
        // Game adoptions are pixels-only: input inside the rect
        // stays with the host app window (fall through to the
        // Space hit below), never the sevyn-gamed surface.
        if adoption.kind == crate::adoption::AdoptionKind::Game {
            continue;
        }
        let Some(rect) = state.adopted_global_rect(&adoption) else {
            continue;
        };
        let inside = location.x >= rect.loc.x as f64
            && location.x < (rect.loc.x + rect.size.w) as f64
            && location.y >= rect.loc.y as f64
            && location.y < (rect.loc.y + rect.size.h) as f64;
        if !inside {
            continue;
        }
        let Some(chromium) = state
            .registry
            .get(adoption.chromium_surface_id)
            .map(|record| record.window.clone())
        else {
            continue;
        };
        // The adopted window's BUFFER origin, not its geometry
        // origin: `surface_under` takes a buffer-relative point, and
        // the focus origin Smithay expects is the leaf surface's
        // buffer origin in global space. Real Chromium's geometry is
        // inset by its shadow margins (geometry.loc = (16,10)), so
        // the geometry origin misroutes every pointer event 16 px
        // left / 10 px up — the scrollbar (rightmost ~15 px of
        // content) is unreachable, and every click lands 16 left /
        // 10 up. `adopted_buffer_origin` is what the render path
        // already uses (see `adopted_elements`).
        let Some(adopted_buffer_origin) = state.adopted_buffer_origin(&adoption) else {
            continue;
        };
        let window_point = location - adopted_buffer_origin.to_f64();
        let (surface, surface_location) =
            chromium.surface_under(window_point, WindowSurfaceType::ALL)?;
        return Some(Hit::Surface(
            HitTarget::Window(chromium),
            surface,
            adopted_buffer_origin + surface_location,
        ));
    }
    if let Some((window, window_location, surface, surface_location)) = space_hit {
        return Some(Hit::Surface(
            HitTarget::Window(window.clone()),
            surface,
            window_location + surface_location,
        ));
    }
    // Layers below windows last.
    for layer in [WlrLayer::Bottom, WlrLayer::Background] {
        if let Some((surface, leaf, origin)) = layer_hit_test(state, location, layer) {
            return Some(Hit::Surface(HitTarget::Layer(surface), leaf, origin));
        }
    }
    None
}

/// The click-to-focus target for a pressed window: an adopted Chromium
/// window focuses through its Browser window (the `Activated` state
/// stays on the Browser toplevel, keys go to the page); any other
/// window focuses directly. Returns the window to raise: the Browser
/// window for an adopted hit (the whole window, content included,
/// comes forward), the pressed window otherwise.
fn focus_target(state: &GenesisState, window: &Window) -> (Window, Option<Window>) {
    if let Some(browser) = state
        .adoption_for_chromium_window(window)
        .and_then(|adoption| {
            state
                .registry
                .get(adoption.browser_surface_id)
                .map(|record| record.window.clone())
        })
    {
        (browser, Some(window.clone()))
    } else {
        (window.clone(), None)
    }
}

/// Whether a title-bar press is a double-click: the previous
/// title-bar press was on the same window and within
/// [`TITLE_BAR_DOUBLE_CLICK_MS`]. Pure function, unit-tested below.
/// The window is compared by registry id; a press with no registry
/// record (`None`) is never a double-click.
fn is_title_bar_double_click(
    last_title_press: Option<(u64, u32)>,
    window_id: Option<u64>,
    time: u32,
) -> bool {
    let Some(id) = window_id else {
        return false;
    };
    last_title_press.is_some_and(|(last_id, last_time)| {
        last_id == id && time.wrapping_sub(last_time) < TITLE_BAR_DOUBLE_CLICK_MS
    })
}

/// The named cursor shape a frame zone selects, if any. Only the
/// resize zones select a shape — the title bar keeps the default
/// arrow and content keeps the client cursor rules. G1 only *selects*
/// the shape name (see `pointer_motion`); rendering named shapes is
/// G5's piece.
fn cursor_shape_for_zone(zone: FrameZone) -> Option<CursorIcon> {
    match zone {
        FrameZone::Top | FrameZone::Bottom => Some(CursorIcon::NsResize),
        FrameZone::Left | FrameZone::Right => Some(CursorIcon::EwResize),
        FrameZone::TopLeft | FrameZone::BottomRight => Some(CursorIcon::NwseResize),
        FrameZone::TopRight | FrameZone::BottomLeft => Some(CursorIcon::NeswResize),
        _ => None,
    }
}

/// The `ResizeEdge` a frame zone starts a resize grab for, if any.
fn resize_edge_for_zone(zone: FrameZone) -> Option<ResizeEdge> {
    match zone {
        FrameZone::Top => Some(ResizeEdge::Top),
        FrameZone::Bottom => Some(ResizeEdge::Bottom),
        FrameZone::Left => Some(ResizeEdge::Left),
        FrameZone::Right => Some(ResizeEdge::Right),
        FrameZone::TopLeft => Some(ResizeEdge::TopLeft),
        FrameZone::TopRight => Some(ResizeEdge::TopRight),
        FrameZone::BottomLeft => Some(ResizeEdge::BottomLeft),
        FrameZone::BottomRight => Some(ResizeEdge::BottomRight),
        _ => None,
    }
}

/// Route a pointer motion event: update pointer focus to the leaf surface
/// under the pointer (or clear it over empty space).
///
/// Absolute motion (winit + libinput absolute devices): the relative
/// delta is synthesized from the attempted movement, since these
/// backends report no relative deltas (the winit backend's
/// `PointerMotionEvent` is `UnusedEvent`).
pub fn pointer_motion(
    state: &mut GenesisState,
    location: Point<f64, Logical>,
    serial: Serial,
    time: u32,
) {
    let previous = state.pointer_location;
    let delta = location - previous;
    route_pointer_motion(
        state,
        location,
        serial,
        time,
        delta,
        delta,
        (time as u64) * 1000,
    );
}

/// Warp the pointer to `location` (bridge `pointer-warp`, see
/// `pointer_warp.rs`): the same motion router as device motion —
/// constraint enforcement, hit test, pointer focus — but with a
/// zero relative delta, so no relative-motion event is synthesized
/// for a move no device made.
pub fn pointer_warp_motion(state: &mut GenesisState, location: Point<f64, Logical>) {
    let serial = state.next_serial();
    let time = state.start_time.elapsed().as_millis() as u32;
    route_pointer_motion(
        state,
        location,
        serial,
        time,
        Point::from((0.0, 0.0)),
        Point::from((0.0, 0.0)),
        (time as u64) * 1000,
    );
}

/// Route a relative pointer motion event (libinput): the backend
/// reports real accelerated + unaccelerated deltas, and the absolute
/// location accumulates the accelerated one. The constraint
/// enforcement and the hit-test in `route_pointer_motion` are the
/// same as for absolute motion — one routing function for both.
pub fn pointer_relative_motion(
    state: &mut GenesisState,
    delta: Point<f64, Logical>,
    delta_unaccel: Point<f64, Logical>,
    utime: u64,
    serial: Serial,
    time: u32,
) {
    let attempted = state.pointer_location + delta;
    route_pointer_motion(state, attempted, serial, time, delta, delta_unaccel, utime);
}

/// The one pointer-motion router, for absolute and relative motion
/// alike. Enforces the active pointer constraint on the currently
/// focused surface *before* the hit-test (see
/// `pointer_constraints.rs`): a locked constraint holds the
/// absolute location (the relative delta still flows to the client);
/// a confined one clamps the attempted location to the constraint
/// region; with no constraint the location is clamped to the output
/// union as before. The relative event is emitted on every motion
/// with a non-zero delta, alongside the absolute one — a client
/// that bound a relative pointer gets the deltas either way.
fn route_pointer_motion(
    state: &mut GenesisState,
    attempted: Point<f64, Logical>,
    serial: Serial,
    time: u32,
    rel_delta: Point<f64, Logical>,
    rel_unaccel: Point<f64, Logical>,
    utime: u64,
) {
    // Any input is activity: it resets the DPMS idle clock, tells the
    // idle-notifier, and wakes the display if it was powered off for
    // idle (see `idle.rs`). Every routing function below does the same;
    // these are the choke points for both backends. Since C18 the
    // activity is attributed per output (the output under the
    // pointer here) — only that output's idle clock resets and only
    // that output wakes.
    let output = state.output_for_point(attempted.to_i32_round());
    state.note_input_activity_on(&output);
    // Phase C4: constraint enforcement on the current focus (a
    // constraint is only active while its surface has pointer
    // focus). The relative delta is the *attempted* movement — the
    // raw device movement, not the clamped one. A locked constraint
    // holds the location and suppresses the absolute motion event
    // entirely (see below) — the flag is carried out of the match
    // for that.
    let (location, locked) =
        match state.pointer.current_focus().as_ref().and_then(|surface| {
            crate::pointer_constraints::active_constraint(surface, &state.pointer)
        }) {
            Some(constraint) if constraint.locked => (state.pointer_location, true),
            Some(constraint) => (
                match (constraint.region.as_ref(), state.pointer_focus_origin) {
                    (Some(region), Some(origin)) => {
                        crate::pointer_constraints::clamp_to_region(region, origin, attempted)
                    }
                    // No region, or no recorded origin (cannot happen while
                    // a constraint is active — the origin is set on the
                    // focus computation that activated it): fall back to the
                    // output clamp rather than wedging the pointer.
                    _ => clamp_to_output(state, attempted),
                },
                false,
            ),
            None => (clamp_to_output(state, attempted), false),
        };
    state.pointer_location = location;
    // The cursor is drawn at `pointer_location` at render time, and
    // both backends render only when `needs_redraw` is set — so motion
    // must request a frame, or the cursor only jumps when an unrelated
    // event (a click, a surface commit) draws one.
    state.needs_redraw = true;
    // Phase C6: while the switcher or overview is open, pointer
    // motion moves the cursor but never reaches a client — the
    // overlays own the pointer (the overview updates its hover and
    // its drag; the switcher has no hover state). The hit-test and
    // focus below are skipped, so pointer focus stays where it was
    // when the overlay opened; the next motion after it closes
    // re-computes it (and a press re-syncs it first — see
    // `pointer_button`).
    if state.switcher.is_some() || state.overview.is_some() {
        if state.overview.is_some() {
            let geo = state.primary_output_geo();
            state.overview_hover(location, geo);
            state.overview_drag_move(location);
        }
        return;
    }
    let hit = hit_test(state, location);
    let focus = hit.as_ref().and_then(|hit| hit.surface_focus());
    // Phase C11: while a drag is active, the drop target follows
    // the pointer (the highlight moves with it) and the drag
    // position tracks the location, so the icon tracks the input.
    // The focus handed to the pointer below is filtered: an
    // ineligible hit (frame, menu, lock, empty space) gets `None`,
    // so the `DnDGrab` never sends `enter` to a refused surface
    // (it sends `leave` to the previous target instead). The
    // POINTER FOCUS marker below still reports the real hit.
    if let Some(drag) = &mut state.drag.active {
        drag.position = location;
    }
    if state.drag.active.is_some() {
        state.drag_update_target(&hit);
    }
    let drag_focus = if state.drag.active.is_some() && !state.drag_focus_eligible(&hit) {
        None
    } else {
        focus.clone()
    };
    // The focused surface's global origin, for the pointer-constraints
    // module (surface-local regions and cursor-position hints are
    // translated through it). Updated on every focus computation, not
    // just on focus change — the origin moves when the window does.
    state.pointer_focus_origin = focus.as_ref().map(|(_, origin)| *origin);
    // Pointer focus is reported against the toplevel record that owns
    // the leaf surface under the pointer (subsurfaces are not registry
    // entries; the window is). A layer hit has no registry record, so
    // the id stays `None` and the marker reports the layer namespace.
    // A frame hit focuses no surface; a lock hit reports `lock` (see
    // `HitTarget`).
    let (focus_id, focus_layer, focus_lock) = focus_id_and_layer(state, &hit);
    if focus_id != state.pointer_focus_id
        || focus_layer != state.pointer_focus_layer
        || focus_lock != state.pointer_focus_lock
    {
        state.pointer_focus_id = focus_id;
        state.pointer_focus_layer = focus_layer.clone();
        state.pointer_focus_lock = focus_lock;
        marker!(
            "POINTER FOCUS surface={} x={} y={}",
            focus_id
                .map(|id| id.to_string())
                .or_else(|| focus_layer.map(|namespace| format!("layer={namespace}")))
                .or_else(|| focus_lock.then_some("lock".to_string()))
                .unwrap_or_else(|| "(none)".to_string()),
            location.x as i32,
            location.y as i32
        );
    }
    // Frame cursor shape (G1 selects the name only): over a resize
    // zone the compositor's cursor shape is the zone's resize arrow;
    // elsewhere the client cursor rules apply. Not while a grab is
    // active — the grab owns the pointer then, and the zone under it
    // moves with the window. A change is markered (the nested
    // harness asserts the shape per zone); G5 renders the shape.
    if !state.pointer.is_grabbed() {
        let shape = match &hit {
            Some(Hit::Frame(_, zone)) => cursor_shape_for_zone(*zone),
            _ => None,
        };
        if shape != state.frame_cursor_shape {
            state.frame_cursor_shape = shape;
            marker!(
                "FRAME CURSOR shape={}",
                shape
                    .map(|shape| format!("{shape:?}"))
                    .unwrap_or_else(|| "none".to_string())
            );
        }
    }
    // Relative motion first, then absolute: the client reads the
    // deltas alongside the position they belong to. A zero delta
    // (a re-delivered absolute position, or a libinput event with no
    // movement) emits nothing — the client already has that position.
    let mut sent = false;
    if rel_delta != Point::from((0.0, 0.0)) || rel_unaccel != Point::from((0.0, 0.0)) {
        let relative = RelativeMotionEvent {
            delta: rel_delta,
            delta_unaccel: rel_unaccel,
            utime,
        };
        let pointer = state.pointer.clone();
        pointer.relative_motion(state, drag_focus.clone(), &relative);
        sent = true;
    }
    // No absolute motion while locked: the pointer did not move, and
    // Smithay sends a `wl_pointer.motion` event for every
    // `pointer.motion` call, even at an unchanged location — which
    // would violate the lock (the client must see no absolute motion
    // at all while locked; the pointer-constraints check asserts
    // exactly that). The focus is unchanged too (the location is
    // held), so there is nothing to report.
    if !locked {
        let event = MotionEvent {
            location,
            serial,
            time,
        };
        let pointer = state.pointer.clone();
        pointer.motion(state, drag_focus, &event);
        sent = true;
    }
    // wl_pointer.frame after motion (damage-limited present,
    // 2026-12-14): button and axis already framed their events,
    // motion never did — so a client pacing work per frame group
    // (the shell host coalesces pointer motion to one delivery per
    // frame, latest position wins) only ever flushed on its
    // dispatch-round backstop, and a dock drag rendered at whatever
    // rate the dispatch loop happened to turn over instead of one
    // fresh position per frame. Frame every motion group that sent
    // an event, exactly as button/axis do. A locked motion with no
    // relative delta sent nothing and frames nothing.
    if sent {
        let pointer = state.pointer.clone();
        pointer.frame(state);
    }
}

/// Route a pointer button event. On press, raise the window under the
/// pointer and move keyboard focus to it (click-to-focus).
///
/// Stage 4: a press inside an adopted content rect raises the Browser
/// window (the whole window, content included) and focuses the
/// Chromium surface through it — the `Activated` state stays on the
/// Browser toplevel (see `GenesisState::focus_adopted`). A press on
/// the chrome focuses the Browser app. The adopted toplevel is never
/// raised or activated on its own.
///
/// Frame (G1): a press on a frame zone raises + focuses the window
/// and starts the zone's grab (title bar → move, edge/corner →
/// resize) instead of reaching a client; a title-bar double-click is
/// detected here (G3 toggles fullscreen for it).
///
/// A press on a layer surface never raises anything (layers are not
/// in the `Space`): when the layer can receive keyboard focus it
/// takes it (see `GenesisState::set_keyboard_focus_layer`); a layer
/// that never wants keys leaves keyboard focus where it is.
/// Route a pointer button event to the switcher / overview (Phase
/// C6) while either is open. Returns true when the event was
/// consumed (the caller returns without the normal press handling
/// or the `pointer.button` fall-through).
///
/// * Switcher: a press on an item commits it; a press elsewhere
///   cancels (click-away dismiss). A release while the switcher is
///   still open is consumed (the switcher takes no drag).
/// * Overview: a press on a cell starts a drag; a press elsewhere
///   dismisses the overview. A release ends the drag (a click picks
///   the window; a release near an edge moves it to the adjacent
///   workspace).
///
/// A release after an overlay-closing press is NOT consumed here
/// (the overlay is already closed, so this returns false) — it
/// falls through below as a lone release, which the client ignores.
fn handle_c6_pointer_button(state: &mut GenesisState, button_state: ButtonState) -> bool {
    if state.switcher.is_some() {
        if button_state == ButtonState::Pressed {
            let location = state.pointer_location;
            match state.switcher_item_at(location) {
                Some(id) => state.switcher_commit_id(id),
                None => state.switcher_cancel(),
            }
        }
        return true;
    }
    if state.overview.is_some() {
        let geo = state.primary_output_geo();
        if button_state == ButtonState::Pressed {
            let location = state.pointer_location;
            match state.overview_item_at(location, geo) {
                Some(id) => state.overview_drag_start(id, location),
                None => state.overview_close(),
            }
        } else if state
            .overview
            .as_ref()
            .is_some_and(|overview| overview.drag.is_some())
        {
            // The outcome is markered by `overview_drag_end` /
            // `overview_pick` themselves.
            state.overview_drag_end(geo);
        }
        return true;
    }
    false
}

/// Linux input-event code for the right mouse button (`BTN_RIGHT`).
const BTN_RIGHT: u32 = 273;

pub fn pointer_button(
    state: &mut GenesisState,
    button: u32,
    button_state: ButtonState,
    serial: Serial,
    time: u32,
) {
    // C18: a press belongs to the output under the pointer.
    let output = state.output_for_point(state.pointer_location.to_i32_round());
    state.note_input_activity_on(&output);
    // Server DnD anchor: remember the held press (a Shell-surface
    // press sets no grab, so drag-start needs this record).
    let press_focus = hit_test(state, state.pointer_location)
        .as_ref()
        .and_then(|hit| hit.surface_focus());
    state.note_pointer_button(button, button_state == ButtonState::Pressed, press_focus);
    // G2: a button release clears the pressed-button fill (the press
    // arm below sets it). A redraw is requested when the tracked
    // press actually changes, or the fill would stick until the next
    // motion event.
    if button_state == ButtonState::Released && state.frame_button_pressed.take().is_some() {
        state.needs_redraw = true;
    }
    // Phase C6: while the switcher or overview is open, the overlays
    // own the pointer — a press commits / cancels / starts a drag /
    // dismisses, and the event never reaches a client (modal, like
    // the menu grab). A release after an overlay-closing press falls
    // through below (a lone release the client ignores) — the
    // handler only consumes releases while an overlay is still open.
    if handle_c6_pointer_button(state, button_state) {
        return;
    }
    // Gap fill 3: right-click is the compositor's context-menu
    // trigger where Genesis owns the surface — a window frame or
    // bare desktop. A right-click on client content still forwards
    // to the client (apps own their content menus and answer with
    // an inline `menu-open`); a frame press never reaches a client
    // anyway, and before this it started a move/resize/button
    // action on ANY button. The press is consumed here: dispatching
    // it onward would hand it to the just-started menu grab, which
    // would read it as a pick/click-away on the menu it just opened.
    if button_state == ButtonState::Pressed
        && button == BTN_RIGHT
        && state.open_menu.is_none()
        && !state.is_locked()
        && state.switcher.is_none()
        && state.overview.is_none()
    {
        let hit = hit_test(state, state.pointer_location);
        let frame_window = match &hit {
            Some(Hit::Frame(window, _)) => Some(window.clone()),
            _ => None,
        };
        if frame_window.is_some() || hit.is_none() {
            let (x, y) = (
                state.pointer_location.x as i32,
                state.pointer_location.y as i32,
            );
            let mut opened = false;
            let mut session = String::new();
            let mut app_id = String::new();
            if let Some(window) = &frame_window {
                let (raise, adopted) = focus_target(state, window);
                state.space.raise_element(&raise, true);
                match adopted {
                    Some(chromium) => state.focus_adopted(&raise, &chromium),
                    None => state.set_keyboard_focus(Some(&raise)),
                }
                if let Some(record) = state
                    .registry
                    .records()
                    .iter()
                    .find(|record| record.window == *window)
                {
                    session = record.session.to_string();
                    app_id = record.app_id.clone();
                    opened = state.open_context_menu(&record.session.clone(), x, y);
                }
            }
            if opened {
                crate::grabs::start_menu_grabs(state);
            } else {
                state.queue_context_menu_requested(&session, &app_id, x, y);
            }
            marker!("POINTER BUTTON button={button} state=pressed surface=context");
            return;
        }
    }
    if button_state == ButtonState::Pressed {
        // A menu is open: the menu grab owns the press (pick /
        // submenu-open / click-away dismiss — see `MenuGrab`). The
        // normal press handling below (raise + click-to-focus, frame
        // grabs) must NOT run: a click-away dismisses the menu
        // without raising or focusing the window behind it, and a
        // click on a row must not reach a client. The fall-through
        // to `pointer.button` still runs — it dispatches to the grab.
        if state.open_menu.is_none() {
            let hit = hit_test(state, state.pointer_location);
            // Re-sync the pointer (dispatch) focus to the surface
            // actually under the pointer at press time, when it
            // disagrees with the motion focus. The dispatch focus is
            // set by motion events only, so after a drag/resize it
            // can be stale: the pointer rests on the window but the
            // focus still points at the shell (it flipped to the
            // shell mid-drag, while the window was still growing
            // under the pointer, and no motion event re-ran the hit
            // test after the drag ended — the pointer did not move).
            // The press would then go to the shell and the window
            // would never see it: no resize grab on an edge
            // drag-back, no move grab, no double-click. A press must
            // go to the surface under the pointer, so update the
            // focus from this press-time hit test before dispatching
            // — the same focus `pointer_motion` would compute at this
            // location. A no-op when the focus already agrees.
            let (focus_id, focus_layer, focus_lock) = focus_id_and_layer(state, &hit);
            if focus_id != state.pointer_focus_id
                || focus_layer != state.pointer_focus_layer
                || focus_lock != state.pointer_focus_lock
            {
                state.pointer_focus_id = focus_id;
                state.pointer_focus_layer = focus_layer.clone();
                state.pointer_focus_lock = focus_lock;
                state.pointer_focus_origin = hit
                    .as_ref()
                    .and_then(|hit| hit.surface_focus())
                    .map(|(_, o)| o);
                marker!(
                    "POINTER FOCUS surface={} x={} y={}",
                    focus_id
                        .map(|id| id.to_string())
                        .or_else(|| focus_layer.map(|namespace| format!("layer={namespace}")))
                        .or_else(|| focus_lock.then_some("lock".to_string()))
                        .unwrap_or_else(|| "(none)".to_string()),
                    state.pointer_location.x as i32,
                    state.pointer_location.y as i32
                );
                let focus = hit.as_ref().and_then(|hit| hit.surface_focus());
                let motion = MotionEvent {
                    location: state.pointer_location,
                    serial,
                    time,
                };
                state.pointer.clone().motion(state, focus, &motion);
            }
            match hit {
                Some(Hit::Surface(HitTarget::Window(window), _surface, _location)) => {
                    let (raise, adopted) = focus_target(state, &window);
                    state.space.raise_element(&raise, true);
                    match adopted {
                        Some(chromium) => state.focus_adopted(&raise, &chromium),
                        None => state.set_keyboard_focus(Some(&raise)),
                    }
                }
                Some(Hit::Surface(HitTarget::Layer(layer), surface, _))
                    if layer.can_receive_keyboard_focus() =>
                {
                    state.set_keyboard_focus_layer(Some(&surface));
                }
                // A layer that never wants keys: the press still goes to
                // the layer surface (via pointer focus), but keyboard
                // focus stays where it is.
                Some(Hit::Surface(HitTarget::Layer(..), _, _)) => {}
                // A press on the lock surface focuses it (never raises:
                // it is not in the `Space`). While locked this is the
                // only hit possible (see `hit_test`).
                Some(Hit::Surface(HitTarget::Lock(surface), _, _)) => {
                    state.set_keyboard_focus_lock(&surface);
                }
                // A press on the frame never reaches a client: the
                // window still raises + focuses (click-to-focus), then
                // the zone decides the grab. The title bar moves (a
                // double-click toggles fullscreen, G3); edges/corners
                // resize, all eight; buttons fire their manager action
                // on press (G3). The press itself is not forwarded
                // below: falling through to `pointer.button` routes it
                // to the just-set grab (or to no focus when no grab
                // started).
                Some(Hit::Frame(window, zone)) => {
                    let (raise, adopted) = focus_target(state, &window);
                    state.space.raise_element(&raise, true);
                    match adopted {
                        Some(chromium) => state.focus_adopted(&raise, &chromium),
                        None => state.set_keyboard_focus(Some(&raise)),
                    }
                    match zone {
                        FrameZone::TitleBar => {
                            let window_id = state
                                .registry
                                .records()
                                .iter()
                                .find(|record| record.window == window)
                                .map(|record| record.id);
                            let double_click =
                                is_title_bar_double_click(state.last_title_press, window_id, time);
                            if double_click {
                                state.last_title_press = None;
                                if let Some(id) = window_id {
                                    marker!("FRAME DOUBLE CLICK id={id}");
                                    // G3: toggle fullscreen for this
                                    // window — the #219 swap, now
                                    // compositor-side (▢ is maximize).
                                    state.manager_toggle_fullscreen(id);
                                }
                            } else {
                                state.last_title_press = window_id.map(|id| (id, time));
                                start_move_grab(state, window, serial);
                            }
                        }
                        FrameZone::Top
                        | FrameZone::Bottom
                        | FrameZone::Left
                        | FrameZone::Right
                        | FrameZone::TopLeft
                        | FrameZone::TopRight
                        | FrameZone::BottomLeft
                        | FrameZone::BottomRight => {
                            if let (Some(toplevel), Some(edge)) =
                                (window.toplevel().cloned(), resize_edge_for_zone(zone))
                            {
                                start_resize_grab(state, window, toplevel, edge, serial);
                            }
                        }
                        // G2: the press arms this button's pressed fill
                        // (see `frame.rs` `frame_specs`); the release
                        // clears it at the top of this function. G3: the
                        // press also fires the button's action, via the
                        // manager path — minimize minimizes, ▢ toggles
                        // ONLY the maximized bit in every state (arming
                        // maximized underneath fullscreen), close asks
                        // the client to close. The action fires on
                        // press, like the host's old RN buttons
                        // (`onPress`): a press-drag-off still triggers.
                        // The button is swallowed either way — the press
                        // never reaches a client (no grab starts, and
                        // the fall-through below routes to no focus).
                        FrameZone::Button => {
                            let target = state
                                .registry
                                .records()
                                .iter()
                                .find(|record| record.window == window)
                                .map(|record| record.id);
                            if let (Some(id), Some(rect)) = (target, state.frame_rect(&window)) {
                                if let Some(button) =
                                    crate::frame::button_at(rect, state.pointer_location)
                                {
                                    state.frame_button_pressed = Some((id, button));
                                    state.needs_redraw = true;
                                    match button {
                                        FrameButton::Minimize => {
                                            state.manager_set_minimized(id, true)
                                        }
                                        FrameButton::Maximize => state.manager_toggle_maximized(id),
                                        FrameButton::Close => state.manager_close(id),
                                    }
                                }
                            }
                        }
                        // Content never reaches this arm: `hit_test`
                        // only returns non-content frame zones.
                        FrameZone::Content => {}
                    }
                }
                // A menu hit never reaches the match: the guard above
                // skips the whole press handling while a menu is open
                // (the grab owns the press). Unreachable in practice.
                Some(Hit::Menu) => {}
                None => {}
            }
        }
    }
    let surface_label = state
        .pointer_focus_id
        .map(|id| id.to_string())
        .or_else(|| {
            state
                .pointer_focus_layer
                .as_ref()
                .map(|namespace| format!("layer={namespace}"))
        })
        .or_else(|| state.pointer_focus_lock.then_some("lock".to_string()))
        .unwrap_or_else(|| "(none)".to_string());
    marker!(
        "POINTER BUTTON button={button} state={} surface={surface_label}",
        match button_state {
            ButtonState::Pressed => "pressed",
            ButtonState::Released => "released",
        },
    );
    let event = ButtonEvent {
        button,
        state: button_state,
        serial,
        time,
    };
    let pointer = state.pointer.clone();
    pointer.button(state, &event);
    pointer.frame(state);
}

/// The scroll amounts for an axis event, in lines: the continuous
/// amount when the backend supplies one, else the discrete (v120)
/// amount as lines (120 = one wheel notch). Smithay's winit backend
/// reports `amount() == None` for a discrete wheel click
/// (`LineDelta`), so without the v120 fallback a wheel click
/// arrives as 0.0 and nothing scrolls — the menu scroll (M3) is
/// what exposed it (the libinput backend reports a continuous
/// amount for wheels, so the DRM path was already fine). Both
/// dispatch sites below use this, so clients get real wheel amounts
/// too (previously 0.0 in nested mode).
fn axis_amounts<B: InputBackend>(event: &impl PointerAxisEvent<B>) -> (f64, f64) {
    let amount = |axis: Axis| {
        event
            .amount(axis)
            .or_else(|| event.amount_v120(axis).map(|v120| v120 / 120.0))
            .unwrap_or(0.0)
    };
    (amount(Axis::Horizontal), amount(Axis::Vertical))
}

/// One scroll frame, as accumulated from a virtual pointer's axis
/// requests between two `frame` requests (C16) — or as built by
/// `pointer_axis` from a backend event. The v120 steps carry the
/// discrete wheel notches; `stop` ends a finger scroll.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VirtualAxisFrame {
    pub horizontal: Option<f64>,
    pub horizontal_v120: Option<i32>,
    pub vertical: Option<f64>,
    pub vertical_v120: Option<i32>,
    pub source: Option<AxisSource>,
    /// The physical motion direction per axis, as the backend
    /// reports it (C18: libinput reports Inverted for natural
    /// scrolling; the winit backend reports Identical). The
    /// virtual-pointer path has no relative-direction request, so
    /// it stays Identical there.
    pub relative_direction: (AxisRelativeDirection, AxisRelativeDirection),
    pub horizontal_stop: bool,
    pub vertical_stop: bool,
    pub time: u32,
}

/// Build a full scroll frame from a backend axis event (C18): the
/// continuous amounts (the `axis_amounts` rule), the discrete v120
/// steps, the source, and the per-axis relative direction — all of
/// which the old `pointer_axis` path dropped. The stop rule is
/// libinput's zero-value convention: a finger scroll ends with a
/// zero-value axis event (no amount, no v120), and that event IS
/// the stop signal — there is no separate stop in the
/// `PointerAxisEvent` trait. A Wheel or Continuous zero never
/// means stop (a wheel click always carries a nonzero v120).
pub fn axis_frame_from_event<B: InputBackend>(
    event: &impl PointerAxisEvent<B>,
    time: u32,
) -> VirtualAxisFrame {
    let (horizontal, vertical) = axis_amounts(event);
    let v120 = |axis: Axis| event.amount_v120(axis).map(|v| v as i32);
    let stop = |axis: Axis| {
        event.source() == AxisSource::Finger
            && event.amount(axis).is_some_and(|v| v == 0.0)
            && event.amount_v120(axis).is_none()
    };
    VirtualAxisFrame {
        horizontal: Some(horizontal),
        horizontal_v120: v120(Axis::Horizontal),
        vertical: Some(vertical),
        vertical_v120: v120(Axis::Vertical),
        source: Some(event.source()),
        relative_direction: (
            event.relative_direction(Axis::Horizontal),
            event.relative_direction(Axis::Vertical),
        ),
        horizontal_stop: stop(Axis::Horizontal),
        vertical_stop: stop(Axis::Vertical),
        time,
    }
}

/// Route a pointer axis (scroll) frame to the surface under the
/// pointer. The virtual-pointer path (C16) calls this with the
/// frame accumulated since the last `frame` request; the backends
/// go through `pointer_axis`, which builds the same shape. A frame
/// with no non-zero axis and no stop injects nothing.
pub fn pointer_axis_full(state: &mut GenesisState, frame: VirtualAxisFrame) {
    // C18: a scroll belongs to the output under the pointer.
    let output = state.output_for_point(state.pointer_location.to_i32_round());
    state.note_input_activity_on(&output);
    // Phase C6: while the switcher or overview is open, scroll
    // never reaches a client (modal — the wheel would scroll the
    // window underneath the overlay).
    if state.switcher.is_some() || state.overview.is_some() {
        return;
    }
    let has_value =
        frame.horizontal.is_some_and(|v| v != 0.0) || frame.vertical.is_some_and(|v| v != 0.0);
    if !has_value && !frame.horizontal_stop && !frame.vertical_stop {
        return;
    }
    if let Some(value) = frame.horizontal {
        if value != 0.0 {
            marker!("AXIS HORIZONTAL value={}", value);
        }
    }
    if let Some(value) = frame.vertical {
        if value != 0.0 {
            marker!("AXIS VERTICAL value={}", value);
        }
    }
    let pointer = state.pointer.clone();
    pointer.axis(
        state,
        AxisFrame {
            source: frame.source,
            relative_direction: frame.relative_direction,
            time: frame.time,
            axis: (
                frame.horizontal.unwrap_or(0.0),
                frame.vertical.unwrap_or(0.0),
            ),
            v120: match (frame.horizontal_v120, frame.vertical_v120) {
                (Some(h), Some(v)) => Some((h, v)),
                (Some(h), None) => Some((h, 0)),
                (None, Some(v)) => Some((0, v)),
                (None, None) => None,
            },
            stop: (frame.horizontal_stop, frame.vertical_stop),
        },
    );
    pointer.frame(state);
}

/// What the C14 accessibility filter does with a sticky-tracked
/// modifier press/release: forward it, swallow it, or swallow it
/// and set the modifier's xkb depressed bit (see
/// `accessibility.rs` `StickyOutcome`).
fn sticky_verdict(state: &mut GenesisState, m: StickyModifier, pressed: bool) -> FilterResult<()> {
    use crate::accessibility::StickyOutcome;
    let outcome = if pressed {
        state.accessibility.sticky_press(m)
    } else {
        state.accessibility.sticky_release(m)
    };
    match outcome {
        StickyOutcome::Forward => FilterResult::Forward,
        StickyOutcome::Intercept => FilterResult::Intercept(()),
        StickyOutcome::InterceptAndSet(set) => {
            state.a11y_set_modifier_bit(m, set);
            FilterResult::Intercept(())
        }
    }
}

/// Route a keyboard event to the keyboard-focused surface. Most keys
/// are forwarded (the filter returns `Forward`); the global
/// shortcuts — the switcher / overview / workspace keys (Phase C6)
/// and the lock / snap keys (Phase C10) — are intercepted in
/// `handle_global_key` (the chords live in the `keybindings.rs`
/// table) before the client sees them.
///
/// Phase C14: the filter is the accessibility pipeline, in this
/// order — bounce (drop fast repeats), slow (defer the press until
/// its delay elapses), global keys, sticky (latch / lock / consume).
/// The filter runs inside `input_intercept` (Smithay's documented
/// async-decision split): a slow-keys press is intercepted there
/// and forwarded later by `poll_slow_keys` with the ORIGINAL
/// serial/time. A forwarded non-modifier press consumes latched
/// sticky modifiers AFTER the forward, so the press sees them (see
/// `accessibility_after_forward`).
pub fn keyboard_key(
    state: &mut GenesisState,
    keycode: Keycode,
    key_state: KeyState,
    serial: Serial,
    time: u32,
) {
    use crate::accessibility::AccessibilityState;
    // Power / sleep keys, matched on the raw evdev code first
    // (KEY_POWER = 116, KEY_SLEEP = 142; Smithay's `Keycode::raw()`
    // is evdev + 8 on both backends — see `handle_global_key`).
    // The keymap does not always map these to XF86PowerOff /
    // XF86Sleep, and a power key must work regardless of layout,
    // lock state, modal state, or the accessibility pipeline
    // (bounce / slow keys must never delay or drop it). Short
    // press = sleep. The press, its repeats, and the release are
    // all consumed here — never forwarded to a client, and the
    // press does not count as input activity (it is putting the
    // machine to sleep, not waking it). Keysym-mapped presses
    // that arrive under a different raw code take the
    // `handle_global_key` branch instead; both share the
    // held-edge tracking in `power.rs`, so a press can only fire
    // once however it is matched.
    let suspend_key = match keycode.raw() {
        124 => Some(crate::keybindings::SuspendKey::Power),
        150 => Some(crate::keybindings::SuspendKey::Sleep),
        _ => None,
    };
    if let Some(key) = suspend_key {
        let pressed = key_state == KeyState::Pressed;
        if state
            .power
            .suspend_key_edge(key == crate::keybindings::SuspendKey::Sleep, pressed)
        {
            marker!(
                "{} KEY",
                match key {
                    crate::keybindings::SuspendKey::Power => "POWER",
                    crate::keybindings::SuspendKey::Sleep => "SLEEP",
                }
            );
            state.request_suspend(key.reason());
        }
        return;
    }
    // C18: a key belongs to the focused surface's output (else the
    // output under the pointer) — typing wakes only that output.
    let output = state
        .keyboard
        .current_focus()
        .and_then(|surface| crate::fractional_scale::output_for_surface(state, &surface))
        .unwrap_or_else(|| state.output_for_point(state.pointer_location.to_i32_round()));
    state.note_input_activity_on(&output);
    // While locked, keyboard focus is the lock surface (the id stays
    // `None` — a lock surface has no registry record), so the marker
    // reports `lock` instead of `(none)` (see `focus_changed`).
    let focus_label = state
        .keyboard_focus_id
        .map(|id| id.to_string())
        .or_else(|| {
            state
                .keyboard
                .current_focus()
                .filter(|surface| state.is_lock_surface(surface))
                .map(|_| "lock".to_string())
        })
        .unwrap_or_else(|| "(none)".to_string());
    marker!(
        "KEY key={keycode:?} state={} focus={focus_label}",
        match key_state {
            KeyState::Pressed => "pressed",
            KeyState::Released => "released",
        },
    );
    // Phases C6 + C10: the global shortcuts (switcher / overview /
    // workspace keys, lock keys, snap keys) intercept before the
    // client sees the key, through `keyboard.input`'s filter — the
    // filter resolves the keysym (a raw keycode is evdev + 8 here,
    // so it is never matched directly; see `handle_global_key`)
    // and the verdict decides whether the key is forwarded. A
    // committing modifier release still forwards, so the client's
    // modifier state stays in sync (see
    // `GlobalKey::CommitRelease`).
    let keyboard = state.keyboard.clone();
    let pressed = key_state == KeyState::Pressed;
    let (verdict, mods_changed) =
        keyboard.input_intercept(state, keycode, key_state, |state, modifiers, keysym| {
            let keysym = keysym.modified_sym();
            // C14 (1): bounce keys — a press within the delay of the
            // previous press of the same keycode is dropped, and its
            // release is dropped too (the client never saw the
            // press, so it must never see the release).
            if state.accessibility.bounce_enabled {
                if pressed {
                    if state.accessibility.bounce_drop(keycode) {
                        marker!("BOUNCE KEYS DROP key={keycode:?}");
                        return FilterResult::Intercept(());
                    }
                } else if state.accessibility.bounce_release(keycode) {
                    return FilterResult::Intercept(());
                }
            }
            // C14 (2): slow keys — hold the press until its delay
            // elapses (`poll_slow_keys` forwards it with the original
            // serial/time); a release before the deadline drops it.
            // `mods_changed` for the later forward is whether this
            // key changes the xkb modifier state (see
            // `keysym_is_modifier`).
            if state.accessibility.slow_enabled {
                if pressed {
                    state.accessibility.slow_defer(
                        keycode,
                        serial,
                        time,
                        AccessibilityState::keysym_is_modifier(keysym),
                    );
                    return FilterResult::Intercept(());
                }
                if state.accessibility.slow_cancel(keycode) {
                    return FilterResult::Intercept(());
                }
            }
            // C14 (3): the global shortcuts. A committing switcher
            // release still forwards — and it must never latch (see
            // the C14 design), so the sticky bookkeeping forgets it.
            match handle_global_key(state, keysym, modifiers, key_state) {
                GlobalKey::Forward => {}
                GlobalKey::Swallowed => return FilterResult::Intercept(()),
                GlobalKey::CommitRelease => {
                    if let Some(m) = AccessibilityState::modifier_for_keysym(keysym) {
                        state.accessibility.sticky_note_forwarded_release(m);
                    }
                    return FilterResult::Forward;
                }
            }
            // C14 (4): sticky keys. A non-modifier press marks held
            // modifiers used, and arms the latch-consume that runs
            // after the forward.
            if state.accessibility.sticky_enabled {
                if let Some(m) = AccessibilityState::modifier_for_keysym(keysym) {
                    return sticky_verdict(state, m, pressed);
                }
                if pressed {
                    state.accessibility.sticky_mark_used();
                    if state.accessibility.sticky_any_latched() {
                        state.accessibility.consume_latched_after_forward = true;
                    }
                }
            }
            FilterResult::Forward
        });
    if let FilterResult::Forward = verdict {
        keyboard.input_forward(state, keycode, key_state, serial, time, mods_changed);
        // C14: a forwarded press consumes latched sticky modifiers
        // after the forward (so the press sees them).
        state.accessibility_after_forward(key_state);
    }
}

/// What `keyboard_key` does with a key after the global-shortcut
/// interception.
enum GlobalKey {
    /// Not a global key: forward to the focused client as usual.
    Forward,
    /// Consumed by the switcher/overview or a global shortcut: do
    /// not forward.
    Swallowed,
    /// The held modifier's release: it committed the switcher, and
    /// the release itself is still forwarded to the (newly focused)
    /// client so its modifier state stays in sync (the press went
    /// through before the switcher opened; a swallowed release
    /// would leave Cmd/Alt stuck down in the client).
    CommitRelease,
}

/// Intercept a key for the global shortcuts (Phases C6 + C10) before
/// it reaches the focused client. The modifier state is read BEFORE
/// `keyboard.input` runs (see `keyboard_key`): the modifiers were
/// pressed in earlier events, so the state already holds them.
/// Returns what `keyboard_key` should do with the key.
///
/// The chords live in one table (`keybindings.rs`): `handle_global_key`
/// resolves the press against it once, then the order below is the
/// policy. The volume keys fire first — even while locked or modal
/// (macOS/Windows behavior; volume is not a security surface) — then,
/// while locked, nothing else fires; the lock keys fire next, before
/// the modal branches, so the user can always lock; the switcher and
/// overview are modal while open (every key goes to them, never to
/// the client); then the launcher key (Cmd+Space) and the screenshot
/// key (Print) fire — lock-style bypasses, before the conflict rule,
/// so no app can swallow them; then a global trigger consults the
/// conflict rule (app wins when focused) before dispatching.
///
/// The switcher and overview are modal while open: every key goes
/// to them, never to the client (the menu grab's rule). The
/// workspace keys are the C6 macOS-convention chords moved one
/// modifier over by C10 (Ctrl+arrows became the snap keys — see the
/// C10 design). While locked, no global key fires.
fn handle_global_key(
    state: &mut GenesisState,
    keysym: Keysym,
    modifiers: &ModifiersState,
    key_state: KeyState,
) -> GlobalKey {
    use crate::keybindings::{match_keybinding, KeyAction};
    use crate::switcher::is_held_release;
    // The keysym (not the raw keycode) is the match: Smithay's
    // `Keycode::raw()` is the evdev code + 8 on both backends (Winit
    // adds 8 to the scancode, libinput adds 8 to the evdev key — the
    // Wayland wl_keyboard convention), so raw evdev numbers never
    // match it. The xkb keysym is backend-independent, resolved by
    // the `keyboard.input` filter (see `keyboard_key`) the same way
    // the menu grab does (`handle.keysym_handle(keycode)
    // .modified_sym()`). The modifiers arrive with it, already
    // updated for this key.
    let pressed = key_state == KeyState::Pressed;
    // The table match is pure (no state): resolve it once, then the
    // branches below consult it. A release never fires a chord — the
    // modal branches handle releases themselves (the held modifier's
    // release commits the switcher), and anything else forwards so
    // the client's modifier state stays in sync.
    let binding = match_keybinding(keysym, modifiers);
    // Power / sleep keys (keysym-mapped presses the raw evdev
    // match in `keyboard_key` did not claim): fire before
    // everything — locked, modal, typing, fullscreen — because
    // putting a locked machine to sleep is the point of the key.
    // Press, repeats, and release are all swallowed (never a
    // client's key); the held-edge tracking in `power.rs` makes
    // exactly the first press fire, so holding the key through a
    // suspend/resume cycle cannot immediately re-suspend.
    if let Some(b) = binding.filter(|b| matches!(b.action, KeyAction::Suspend(_))) {
        if let KeyAction::Suspend(key) = b.action {
            if state
                .power
                .suspend_key_edge(key == crate::keybindings::SuspendKey::Sleep, pressed)
            {
                marker!(
                    "{} KEY",
                    match key {
                        crate::keybindings::SuspendKey::Power => "POWER",
                        crate::keybindings::SuspendKey::Sleep => "SLEEP",
                    }
                );
                state.request_suspend(key.reason());
            }
        }
        return GlobalKey::Swallowed;
    }
    // Gap units 25/27: the volume and brightness keys fire before
    // everything — locked, modal, typing, fullscreen. Media keys
    // are never the app's, and neither volume nor brightness is a
    // security surface (macOS/Windows media keys work on the lock
    // screen; brightness is also the recovery path if the panel
    // is too dim to read it). The step itself is the Shell's:
    // this queues `volume-key` / `brightness-key` and swallows
    // the press. Key repeat is repeated presses, so hold-to-ramp
    // is one step per press. The release forwards below like any
    // chord's.
    if pressed {
        if let Some(b) =
            binding.filter(|b| matches!(b.action, KeyAction::Volume(_) | KeyAction::Brightness(_)))
        {
            match b.action {
                KeyAction::Volume(key) => {
                    state.queue_volume_key_event(key);
                    marker!("VOLUME KEY {}", key.as_str());
                }
                KeyAction::Brightness(key) => {
                    state.queue_brightness_key_event(key);
                    marker!("BRIGHTNESS KEY {}", key.as_str());
                }
                _ => unreachable!("filter admits only volume/brightness"),
            }
            return GlobalKey::Swallowed;
        }
    }
    // Wave 2: releasing a held app global shortcut deactivates it
    // before everything else — even locked or modal — so the
    // owning app never wedges in the held state (push-to-talk).
    // The release is swallowed: its press never reached a client.
    if !pressed && state.global_shortcut_release(keysym) {
        return GlobalKey::Swallowed;
    }
    // While locked, nothing else fires — including the screenshot
    // key (gap unit 24: a screenshot of the lock surface must never
    // be taken; the capture path refuses sensitive surfaces too,
    // belt and braces).
    if state.is_locked() {
        return GlobalKey::Forward;
    }
    // Phase C10: the lock keys (Ctrl-Cmd-Q, Super+L) fire before
    // anything else — including the modal branches below, so the
    // user can always lock, even with the switcher or overview
    // open. They bypass the conflict rule (see below): a fullscreen
    // app must never be able to block locking. Only the press
    // locks; the release forwards, so the client's modifier state
    // stays in sync. The lock itself is a bridge event — Genesis
    // cannot lock (see `session_lock.rs`); the Shell acts on it.
    if pressed {
        if let Some(b) = binding.filter(|b| matches!(b.action, KeyAction::Lock)) {
            state.queue_lock_requested_event();
            marker!("LOCK REQUESTED key={}", b.label);
            return GlobalKey::Swallowed;
        }
    }
    // The switcher is open: Tab / Shift-Tab / arrows advance,
    // Enter commits, Esc cancels, the held modifier's release
    // commits. Every other key is swallowed (modal).
    if let Some(switcher) = &state.switcher {
        let mode = switcher.mode;
        if pressed {
            match keysym {
                Keysym::Tab | Keysym::ISO_Left_Tab => {
                    state.switcher_advance(!modifiers.shift);
                    return GlobalKey::Swallowed;
                }
                Keysym::Left => {
                    state.switcher_advance(false);
                    return GlobalKey::Swallowed;
                }
                Keysym::Right => {
                    state.switcher_advance(true);
                    return GlobalKey::Swallowed;
                }
                Keysym::Return | Keysym::KP_Enter => {
                    state.switcher_commit();
                    return GlobalKey::Swallowed;
                }
                Keysym::Escape => {
                    state.switcher_cancel();
                    return GlobalKey::Swallowed;
                }
                _ => return GlobalKey::Swallowed,
            }
        }
        if is_held_release(keysym, mode) {
            state.switcher_commit();
            return GlobalKey::CommitRelease;
        }
        return GlobalKey::Swallowed;
    }
    // The overview is open: F3 / Esc close, Enter picks the hovered
    // cell, arrows move the hover. Every other key is swallowed.
    if state.overview.is_some() {
        if pressed {
            let geo = state.primary_output_geo();
            match keysym {
                Keysym::F3 | Keysym::Escape => {
                    state.overview_toggle();
                    return GlobalKey::Swallowed;
                }
                Keysym::Return | Keysym::KP_Enter => {
                    if let Some(hovered) = state.overview.as_ref().and_then(|o| o.hovered) {
                        let items = crate::overview::overview_items(state, geo);
                        if let Some(&id) = items.get(hovered) {
                            state.overview_pick(id);
                        }
                    }
                    return GlobalKey::Swallowed;
                }
                Keysym::Left => {
                    state.overview_arrow(-1, 0, geo);
                    return GlobalKey::Swallowed;
                }
                Keysym::Right => {
                    state.overview_arrow(1, 0, geo);
                    return GlobalKey::Swallowed;
                }
                Keysym::Up => {
                    state.overview_arrow(0, -1, geo);
                    return GlobalKey::Swallowed;
                }
                Keysym::Down => {
                    state.overview_arrow(0, 1, geo);
                    return GlobalKey::Swallowed;
                }
                _ => return GlobalKey::Swallowed,
            }
        }
        return GlobalKey::Swallowed;
    }
    // Neither is open: the open triggers. Only presses trigger;
    // releases forward (the client's modifier state stays in sync).
    if !pressed {
        return GlobalKey::Forward;
    }
    // C10 follow-up (Kevon, 2026-12-06): the launcher key
    // (Cmd+Space) opens the shell's Spotlight. It is a lock-style
    // bypass, not an app-wins chord: it fires before the conflict
    // rule below, so no app — neither an inhibitor nor a registered
    // menu shortcut — can swallow it. The shell owns the launcher
    // UI, so this is a bridge event (like `lock-requested`): the
    // Shell acts on it. It sits after the modal branches above, so
    // an open switcher / overview still owns its keys (Cmd+Space
    // does nothing while either is open — the user Esc's out, then
    // it works). The release forwarded above, so the client's
    // modifier state stays in sync.
    if let Some(b) = binding.filter(|b| matches!(b.action, KeyAction::Launcher)) {
        state.queue_launcher_requested_event();
        marker!("LAUNCHER REQUESTED key={}", b.label);
        return GlobalKey::Swallowed;
    }
    // Gap unit 24: the screenshot key (Print) is the same shape —
    // a lock-style bypass after the modal branches, so an open
    // switcher / overview still owns its keys, and no app (neither
    // an inhibitor nor a text field) can swallow Print. Genesis
    // stays a key router: the Shell runs unit 23's
    // `sevyn screenshot`, the one screenshot implementation.
    if let Some(b) = binding.filter(|b| matches!(b.action, KeyAction::Screenshot)) {
        state.queue_screenshot_requested_event();
        marker!("SCREENSHOT REQUESTED key={}", b.label);
        return GlobalKey::Swallowed;
    }
    // Gap fill 3: menu-shortcut dispatch. A chord the focused app
    // registered in its menus runs that menu item — the same
    // `menu-picked` a click queues — and the key is swallowed: it
    // neither reaches the client as a raw key nor fires a global
    // chord it happens to shadow (the app-wins rule, decision 3,
    // now with the item actually running). It sits after the
    // lock/launcher/screenshot bypasses (those always win) and
    // respects an active shortcuts inhibitor (a fullscreen app
    // that claimed the keyboard keeps its keys raw).
    if !state.pointer_constraints.shortcuts_inhibited() {
        if let Some((session, menu_id, item_id)) =
            crate::shortcuts::focused_menu_shortcut_target(state, keysym, modifiers)
        {
            state.dispatch_menu_shortcut(&session, &menu_id, &item_id);
            return GlobalKey::Swallowed;
        }
    }
    // Wave 2: an app-bound global shortcut (see
    // `global_shortcuts.rs`). System chords are reserved at bind
    // time, so a binding can only match when no system row did.
    // The conflict rule still applies: an active inhibitor means
    // the focused app keeps its keys raw. A focused text field
    // does NOT block an app chord (unlike the snap keys) — a
    // push-to-talk key that stops working while typing is useless,
    // and the chord needed a real modifier to bind at all.
    let Some(b) = binding else {
        if state.pointer_constraints.shortcuts_inhibited() {
            return GlobalKey::Forward;
        }
        if state.global_shortcut_press(keysym, modifiers) {
            return GlobalKey::Swallowed;
        }
        return GlobalKey::Forward;
    };
    let action = b.action;
    // The conflict rule (Kevon, C10 decision 3) — APP WINS WHEN
    // FOCUSED: when the focused app wants this key, it gets it.
    // Three signals count: an active keyboard-shortcuts inhibitor
    // on the focused surface (C4), a menu shortcut registered for
    // the focused session, or — for the snap chords only — the
    // focused window's text input being active (gap unit 18: the
    // Ctrl+arrows word-jump in a text field instead of snapping
    // the window). The lock keys never reach here (they returned
    // above).
    if state.pointer_constraints.shortcuts_inhibited() {
        marker!("SHORTCUT CONFLICT key={keysym:?} source=inhibitor");
        return GlobalKey::Forward;
    }
    // Text input (gap unit 18): only the snap chords consult the
    // flag — the switcher / overview / workspace keys keep working
    // while typing (macOS-like). A text field's Ctrl+arrows are a
    // word jump, not a window snap.
    if matches!(action, KeyAction::Snap(_)) && crate::shortcuts::focused_text_input_active(state) {
        marker!("SHORTCUT CONFLICT key={keysym:?} source=text-input");
        return GlobalKey::Forward;
    }
    // Dispatch on the action. Snap keys (Kevon, C10 decision 2):
    // Ctrl+arrows snap the focused window through the C7 machinery
    // (the same function the `window-snap` bridge op calls — one
    // snap path). Ctrl+Down is "less": a snapped window un-snaps,
    // a maximized window restores, anything else takes the bottom
    // half.
    match action {
        KeyAction::Lock
        | KeyAction::Launcher
        | KeyAction::Screenshot
        | KeyAction::Volume(_)
        | KeyAction::Brightness(_)
        | KeyAction::Suspend(_) => {
            unreachable!("bypass chords return before dispatch")
        }
        KeyAction::Snap(zone) => {
            let Some(focused) = state.keyboard_focus_id else {
                return GlobalKey::Swallowed;
            };
            let result = match keysym {
                Keysym::Down => {
                    if state.snap_record(focused).is_some() {
                        state.window_unsnap(focused)
                    } else if state.manager_is_maximized(focused) {
                        state.window_restore(focused)
                    } else {
                        state.window_snap(focused, crate::tiling::SnapZone::Bottom)
                    }
                }
                _ => state.window_snap(focused, zone),
            };
            if let Err(err) = result {
                marker!("WINDOW SNAP FAILED id={focused} err={err}");
            }
            GlobalKey::Swallowed
        }
        KeyAction::TilingToggle => {
            let current = state.workspaces.current;
            let status = state.set_tiling_mode(current, None);
            marker!(
                "TILING TOGGLE key=super+t workspace={current} enabled={}",
                status.enabled
            );
            GlobalKey::Swallowed
        }
        KeyAction::Overview => {
            state.overview_open();
            GlobalKey::Swallowed
        }
        KeyAction::Switcher(mode) => {
            state.switcher_open(mode);
            GlobalKey::Swallowed
        }
        KeyAction::WorkspaceSwitch { left } => {
            let current = state.workspaces.current;
            if left {
                if current > 0 {
                    state.workspace_switch(current - 1);
                }
            } else {
                state.workspace_switch(current + 1);
            }
            GlobalKey::Swallowed
        }
        KeyAction::WorkspaceMove { left } => {
            let Some(focused) = state.keyboard_focus_id else {
                return GlobalKey::Swallowed;
            };
            let current = state.workspaces.current;
            let target = if left {
                current.checked_sub(1)
            } else {
                Some(current + 1)
            };
            if let Some(target) = target {
                if let Err(err) = state.workspace_move_window(focused, target) {
                    marker!("WORKSPACE MOVE FAILED id={focused} err={err}");
                }
            }
            GlobalKey::Swallowed
        }
    }
}

/// Dispatch one winit input event into the routing functions above.
/// Smithay's `Event::time()` is MICROseconds; the routing functions
/// (and the Wayland protocol timestamps they feed) take
/// MILLIseconds, so convert with `time_msec()` — the libinput path
/// (`dispatch_libinput_event`) already does. Passing the raw
/// microsecond value broke every time comparison downstream: the
/// title-bar double-click window (500 ms) never fired, because a
/// 150 ms gap between clicks read as 150,000.
pub fn dispatch_input_event(state: &mut GenesisState, event: InputEvent<WinitInput>) {
    match event {
        InputEvent::Keyboard { event } => {
            let serial = state.next_serial();
            keyboard_key(
                state,
                event.key_code(),
                event.state(),
                serial,
                event.time_msec(),
            );
        }
        InputEvent::PointerMotionAbsolute { event } => {
            let serial = state.next_serial();
            // Absolute positions arrive in the backend's raw coordinate
            // space; at output scale 1 the numbers are the logical ones.
            let position: Point<f64, Raw> = event.position();
            let location = Point::<f64, Logical>::from((position.x, position.y));
            pointer_motion(state, location, serial, event.time_msec());
        }
        InputEvent::PointerButton { event } => {
            let serial = state.next_serial();
            pointer_button(
                state,
                event.button_code(),
                event.state(),
                serial,
                event.time_msec(),
            );
        }
        InputEvent::PointerAxis { event } => {
            let time = event.time_msec();
            pointer_axis_full(state, axis_frame_from_event(&event, time));
        }
        _ => {}
    }
}

/// Act on a fired multi-touch gesture (see `touch_gestures.rs`):
/// swipe up / pinch opens the overview, swipe down / spread
/// closes it, swipe left/right switches workspace (left = next,
/// the content follows the fingers). The client touch sequence
/// that fed the gesture is cancelled — its downs were delivered,
/// and the client must not keep points it will never see released.
fn apply_touch_gesture(state: &mut GenesisState, gesture: crate::touch_gestures::TouchGesture) {
    use crate::touch_gestures::TouchGesture;
    marker!(
        "TOUCH GESTURE {} fingers={}",
        gesture.name(),
        gesture.fingers()
    );
    match gesture {
        // overview_open cancels the touch sequence itself.
        TouchGesture::SwipeUp | TouchGesture::Pinch => state.overview_open(),
        TouchGesture::SwipeDown | TouchGesture::Spread => {
            state.overview_close();
            state.touch_frame_pending = false;
            let touch = state.touch.clone();
            touch.cancel(state);
        }
        TouchGesture::SwipeLeft | TouchGesture::SwipeRight => {
            let current = state.workspaces.current;
            state.touch_frame_pending = false;
            let touch = state.touch.clone();
            touch.cancel(state);
            if gesture == TouchGesture::SwipeLeft {
                state.workspace_switch(current + 1);
            } else if current > 0 {
                state.workspace_switch(current - 1);
            }
        }
    }
}

/// Route a touch-down event: same rule as a pointer press — raise the
/// window under the touch point and move keyboard focus to it
/// (click-to-focus), then deliver the touch to the leaf surface under
/// the point. A touch on a layer surface focuses it when it can
/// receive keyboard focus (a layer is never raised). A touch on empty
/// space delivers to no surface.
pub fn touch_down(
    state: &mut GenesisState,
    location: Point<f64, Logical>,
    slot: TouchSlot,
    serial: Serial,
    time: u32,
) {
    // C18: a touch belongs to the output under the touch point.
    let output = state.output_for_point(location.to_i32_round());
    state.note_input_activity_on(&output);
    let press_focus = hit_test(state, location)
        .as_ref()
        .and_then(|hit| hit.surface_focus());
    state.note_touch_down(slot, location, press_focus);
    // A menu is open: the touch is the menu's (tap a row to pick,
    // tap outside to dismiss) — it never reaches a client. The
    // press fires on down, like the pointer's press-to-fire.
    if state.open_menu.is_some() {
        state.menu_pointer_press(location);
        return;
    }
    // Phase C6: the switcher / overview own the touch while open —
    // a tap on an item commits / picks it, a tap elsewhere
    // cancels / dismisses. The touch never reaches a client.
    if state.switcher.is_some() {
        match state.switcher_item_at(location) {
            Some(id) => state.switcher_commit_id(id),
            None => state.switcher_cancel(),
        }
        return;
    }
    if state.overview.is_some() {
        // Feed the recognizer first: a three-finger swipe down /
        // four-finger spread closes the overview, so the tap pick
        // defers to release (like the pointer's overview drag)
        // instead of firing on the first finger's down.
        state.touch_gestures.down(slot, location);
        if state.touch_gestures.active_count() == 1 {
            let geo = state.primary_output_geo();
            if let Some(id) = state.overview_item_at(location, geo) {
                state.overview_drag_start(id, location);
            }
        }
        return;
    }
    // Feed the multi-touch recognizer. A down that arms a
    // candidate (3rd/4th finger) suppresses the raise/focus below
    // (the gesture may be a swipe, not a tap) — but the touch
    // event is still delivered to the client, so the
    // `TouchHandle` stays balanced. While locked the recognizer
    // never runs (no gestures while locked).
    let suppress_raise = !state.is_locked() && state.touch_gestures.down(slot, location);
    let hit = hit_test(state, location);
    if !suppress_raise {
        match &hit {
            Some(Hit::Surface(HitTarget::Window(window), _, _)) => {
                let (raise, adopted) = focus_target(state, window);
                state.space.raise_element(&raise, true);
                match adopted {
                    Some(chromium) => state.focus_adopted(&raise, &chromium),
                    None => state.set_keyboard_focus(Some(&raise)),
                }
            }
            Some(Hit::Surface(HitTarget::Layer(layer), surface, _))
                if layer.can_receive_keyboard_focus() =>
            {
                state.set_keyboard_focus_layer(Some(surface));
            }
            // A layer that never wants keys: the touch still goes to the
            // layer surface, but keyboard focus stays where it is.
            Some(Hit::Surface(HitTarget::Layer(..), _, _)) => {}
            // A touch on the lock surface focuses it (never raises).
            // While locked this is the only hit possible (see `hit_test`).
            Some(Hit::Surface(HitTarget::Lock(surface), _, _)) => {
                state.set_keyboard_focus_lock(surface);
            }
            // A touch on the frame raises + focuses the window but
            // starts no grab (G1 wires pointer grabs only) and never
            // reaches a client.
            Some(Hit::Frame(window, _)) => {
                let (raise, adopted) = focus_target(state, window);
                state.space.raise_element(&raise, true);
                match adopted {
                    Some(chromium) => state.focus_adopted(&raise, &chromium),
                    None => state.set_keyboard_focus(Some(&raise)),
                }
            }
            // A menu hit never reaches the match: the guard above
            // routes the touch to the menu machine while a menu is open.
            Some(Hit::Menu) => {}
            None => {}
        }
    }
    let focus = hit.as_ref().and_then(|hit| hit.surface_focus());
    marker!(
        "TOUCH DOWN slot={:?} x={} y={} surface={}",
        slot,
        location.x as i32,
        location.y as i32,
        hit.as_ref()
            .and_then(|hit| match hit {
                Hit::Surface(HitTarget::Window(window), _, _) => state
                    .registry
                    .records()
                    .iter()
                    .find(|record| record.window == *window)
                    .map(|record| record.id.to_string()),
                Hit::Surface(HitTarget::Layer(layer), _, _) =>
                    Some(format!("layer={}", layer.namespace())),
                Hit::Surface(HitTarget::Lock(_), _, _) => Some("lock".to_string()),
                Hit::Frame(_, zone) => Some(format!("frame:{zone:?}")),
                Hit::Menu => Some("menu".to_string()),
            })
            .unwrap_or_else(|| "(none)".to_string())
    );
    let event = DownEvent {
        slot,
        location,
        serial,
        time,
    };
    let touch = state.touch.clone();
    touch.down(state, focus, &event);
    state.touch_frame_pending = true;
}

/// Route a touch-motion event to the surface under the touch point.
/// The touch grab owns the slot once it is down, so motion never
/// re-focuses; the hit-test here only supplies the surface under the
/// point (and its origin) for the grab's bookkeeping / DnD targets,
/// as `TouchHandle::motion` documents. The location is the touch
/// point in logical space.
pub fn touch_motion(
    state: &mut GenesisState,
    location: Point<f64, Logical>,
    slot: TouchSlot,
    time: u32,
) {
    // C18: a touch belongs to the output under the touch point.
    let output = state.output_for_point(location.to_i32_round());
    state.note_input_activity_on(&output);
    // A menu is open: a touch drag tracks the hover like a pointer
    // drag, and never reaches a client.
    if state.open_menu.is_some() {
        state.menu_pointer_motion(location);
        return;
    }
    // While the switcher is open, touch motion never reaches a
    // client (modal). The overview is modal too, but its touch
    // path is live: single-finger motion drags the thumbnail,
    // multi-finger motion feeds the recognizer (swipe down /
    // spread closes).
    if state.switcher.is_some() {
        return;
    }
    if state.overview.is_some() {
        if let Some(gesture) = state.touch_gestures.motion(slot, location) {
            apply_touch_gesture(state, gesture);
        } else if state.touch_gestures.active_count() <= 1 {
            state.overview_drag_move(location);
        }
        return;
    }
    // Feed the recognizer. When a gesture fires it acts (overview /
    // workspace switch) and cancels the in-progress touch sequence
    // to its client; this motion is not delivered.
    if !state.is_locked() {
        if let Some(gesture) = state.touch_gestures.motion(slot, location) {
            apply_touch_gesture(state, gesture);
            return;
        }
    }
    let hit = hit_test(state, location);
    let focus = hit.as_ref().and_then(|hit| hit.surface_focus());
    // Phase C11: touch drags use the same state machine as pointer
    // drags (the DnDGrab is seat-wide, not pointer-specific): the
    // icon follows the touch point and the target follows the hit,
    // and an ineligible hit gets `None` focus so the grab never
    // `enter`s a refused surface.
    if let Some(drag) = &mut state.drag.active {
        drag.position = location;
    }
    if state.drag.active.is_some() {
        state.drag_update_target(&hit);
    }
    let drag_focus = if state.drag.active.is_some() && !state.drag_focus_eligible(&hit) {
        None
    } else {
        focus
    };
    let event = TouchMotion {
        slot,
        location,
        time,
    };
    let touch = state.touch.clone();
    touch.motion(state, drag_focus, &event);
    state.touch_frame_pending = true;
}

/// Route a touch-up event, then frame the sequence to the client.
pub fn touch_up(state: &mut GenesisState, slot: TouchSlot, serial: Serial, time: u32) {
    state.note_touch_up(slot);
    // C18: a release has no location — it counts as activity on
    // every output (the press already attributed the down).
    state.note_input_activity_all();
    // A menu is open: the up only clears the pressed fill (the
    // press fired on down) — it never reaches a client.
    if state.open_menu.is_some() {
        state.menu_pointer_release();
        return;
    }
    // The recognizer stays balanced even when the overview opened
    // mid-gesture (its ups are swallowed below).
    let was_single = state.touch_gestures.active_count() == 1;
    let fired = state.touch_gestures.fired();
    state.touch_gestures.up(slot);
    if state.switcher.is_some() {
        return;
    }
    if state.overview.is_some() {
        // Tap pick / drag outcome on release — only for a genuine
        // single-finger sequence no gesture claimed. A single tap
        // on empty space (no drag started) closes.
        if was_single && !fired {
            let geo = state.primary_output_geo();
            let had_drag = state
                .overview
                .as_ref()
                .is_some_and(|overview| overview.drag.is_some());
            if had_drag {
                state.overview_drag_end(geo);
            } else {
                state.overview_close();
            }
        }
        return;
    }
    let event = UpEvent { slot, serial, time };
    let touch = state.touch.clone();
    touch.up(state, &event);
    state.touch_frame_pending = true;
}

/// Route a touch-cancel event (the touch sequence is void).
pub fn touch_cancel(state: &mut GenesisState) {
    state.drag.touch_press = None;
    // The recognizer resets with the sequence.
    state.touch_gestures.cancel();
    state.touch_frame_pending = false;
    let touch = state.touch.clone();
    touch.cancel(state);
}

/// Flush the pending `wl_touch.frame` (libinput `TouchFrame`):
/// every down/motion/up since the last frame was delivered
/// unframed, so the client sees the whole multi-touch sequence
/// atomically — the frame-grab semantics `wl_touch` specifies.
/// A frame with nothing pending is a no-op (libinput may frame
/// sequences the modal overlays swallowed).
pub fn touch_frame(state: &mut GenesisState) {
    if !state.touch_frame_pending {
        return;
    }
    state.touch_frame_pending = false;
    let touch = state.touch.clone();
    touch.frame(state);
}

// --- Tablet routing (Phase C13) -----------------------------------------
//
// The tablet arms live here with the touch routing because they share
// its rules: the same `hit_test`, the same raise + click-to-focus on
// the press (tip-down), the same menu / switcher / overview guards —
// and the same deliberate difference from the pointer: tablet motion
// never moves *pointer* focus, and no pointer event is ever
// synthesized from a tip (see `tablet.rs`).
//
// Position mapping is the touch path exactly: the tool position is
// absolute, `x_transformed` / `y_transformed` map the tablet area
// onto the output, then `physical_to_logical` (output transform,
// then integer scale) and `clamp_to_output`.

/// The hit label for a tablet marker: the registry id of the hit
/// window, the namespace of a hit layer, `lock`, the frame zone, or
/// `(none)` — the same labels the touch markers use.
fn tablet_hit_label(state: &GenesisState, hit: &Option<Hit>) -> String {
    match hit {
        Some(Hit::Surface(HitTarget::Window(window), _, _)) => state
            .registry
            .records()
            .iter()
            .find(|record| record.window == *window)
            .map(|record| record.id.to_string())
            .unwrap_or_else(|| "(unknown-window)".to_string()),
        Some(Hit::Surface(HitTarget::Layer(layer), _, _)) => {
            format!("layer={}", layer.namespace())
        }
        Some(Hit::Surface(HitTarget::Lock(_), _, _)) => "lock".to_string(),
        Some(Hit::Frame(_, zone)) => format!("frame:{zone:?}"),
        Some(Hit::Menu) => "menu".to_string(),
        None => "(none)".to_string(),
    }
}

/// Ensure a tablet + tool are registered with the seat's tablet seat,
/// returning the tool handle. Idempotent: a registered tool keeps its
/// handle (and its protocol-side focus / tip state). The tablet is
/// registered first — a tool without its tablet would announce a
/// `tool_added` for a tablet the client never saw.
fn ensure_tablet_tool(
    state: &mut GenesisState,
    desc: &TabletToolDescriptor,
    tablet_desc: &TabletDescriptor,
) -> TabletToolHandle {
    if let Some(handle) = state.tablet.tools.get(desc) {
        return handle.clone();
    }
    let dh = state.dh.clone();
    let tablet_seat = state.seat.tablet_seat();
    let tablet = tablet_seat.add_tablet::<GenesisState>(&dh, tablet_desc);
    state.tablet.register_tablet(tablet_desc.clone(), tablet);
    let handle = tablet_seat.add_tool::<GenesisState>(state, &dh, desc);
    state
        .tablet
        .register_tool(desc.clone(), tablet_desc.clone(), handle.clone());
    marker!(
        "TABLET TOOL ADDED tool={} tablet={}",
        tool_type_label(desc.tool_type),
        tablet_desc.name
    );
    handle
}

/// Route a tool motion to the surface under the tool position: the
/// Smithay tool handle takes the focus (and performs the
/// proximity_in / proximity_out transitions when the surface
/// changes). While a menu is open the motion tracks the menu hover
/// like a touch drag and never reaches a client; while the switcher
/// or overview is open it is swallowed (modal, like touch motion).
fn tablet_motion_to(
    state: &mut GenesisState,
    tablet_desc: &TabletDescriptor,
    handle: &TabletToolHandle,
    location: Point<f64, Logical>,
    serial: Serial,
    time: u32,
) {
    if state.open_menu.is_some() {
        state.menu_pointer_motion(location);
        return;
    }
    if state.switcher.is_some() || state.overview.is_some() {
        return;
    }
    let focus = hit_test(state, location).and_then(|hit| hit.surface_focus());
    let Some(tablet) = state.tablet.tablets.get(tablet_desc) else {
        return;
    };
    handle.motion(location, focus, tablet, serial, time);
}

/// Route a tablet-tool proximity event: in-proximity registers the
/// tool (lazily, on first sight) and motions it to the surface under
/// the tool (Smithay performs the `proximity_in` on a new focus);
/// out-of-proximity drops the tool's focus and clears the routing
/// state (the tip cannot stay down across it — Smithay sends `up`
/// first).
pub fn tablet_proximity(
    state: &mut GenesisState,
    desc: TabletToolDescriptor,
    tablet_desc: TabletDescriptor,
    location: Point<f64, Logical>,
    in_proximity: bool,
    serial: Serial,
    time: u32,
) {
    // C18: a tablet event belongs to the output under the tool.
    let output = state.output_for_point(location.to_i32_round());
    state.note_input_activity_on(&output);
    let label = tool_type_label(desc.tool_type);
    if !in_proximity {
        if let Some(handle) = state.tablet.tools.get(&desc).cloned() {
            handle.proximity_out(time);
        }
        state.tablet.note_proximity_out(&desc);
        marker!("TABLET PROXIMITY OUT tool={label}");
        return;
    }
    let handle = ensure_tablet_tool(state, &desc, &tablet_desc);
    tablet_motion_to(state, &tablet_desc, &handle, location, serial, time);
    state
        .tablet
        .note_proximity_in(&desc, &tablet_desc, location);
    marker!(
        "TABLET PROXIMITY IN tool={label} tablet={} x={} y={}",
        tablet_desc.name,
        location.x as i32,
        location.y as i32
    );
}

/// Route a tablet-tool axis event: queue the changed axes on the
/// tool handle (pressure / tilt / distance / rotation / slider /
/// wheel — Smithay sends them with the next motion + frame) and
/// motion to the current hit focus, which flushes them. An axis
/// event for a never-seen tool registers it first: libinput can
/// deliver axes with the tip event on devices without distance
/// proximity, so the tool must not depend on a prior proximity
/// event. Axis markers are deliberately absent (axis events stream
/// at pen rate; the values are visible in the client's log and in
/// `tablet-state`).
pub fn tablet_axis(
    state: &mut GenesisState,
    desc: TabletToolDescriptor,
    tablet_desc: TabletDescriptor,
    location: Point<f64, Logical>,
    axes: TabletAxes,
    serial: Serial,
    time: u32,
) {
    // C18: a tablet event belongs to the output under the tool.
    let output = state.output_for_point(location.to_i32_round());
    state.note_input_activity_on(&output);
    let handle = ensure_tablet_tool(state, &desc, &tablet_desc);
    if let Some(pressure) = axes.pressure {
        handle.pressure(pressure);
    }
    if let Some(tilt) = axes.tilt {
        handle.tilt(tilt);
    }
    if let Some(distance) = axes.distance {
        handle.distance(distance);
    }
    if let Some(rotation) = axes.rotation {
        handle.rotation(rotation);
    }
    if let Some(slider) = axes.slider {
        handle.slider_position(slider);
    }
    if let Some((degrees, clicks)) = axes.wheel {
        handle.wheel(degrees, clicks);
    }
    tablet_motion_to(state, &tablet_desc, &handle, location, serial, time);
    state.tablet.note_axis(&desc, axes.pressure, axes.tilt);
}

/// Route a tablet-tool tip event. Tip-down is the press: the guards
/// mirror `touch_down` (menu owns the press, the switcher/overview
/// own it while open), then the window under the tool raises +
/// click-to-focuses (no grab starts, like touch), then `tip_down`.
/// Tip-down without proximity is dropped, not invented (Smithay's
/// `tip_down` is likewise a no-op without a focus). Tip-up mirrors
/// `touch_up` (menu release, overlay swallow, else `tip_up`).
pub fn tablet_tip(
    state: &mut GenesisState,
    desc: TabletToolDescriptor,
    location: Point<f64, Logical>,
    down: bool,
    serial: Serial,
    time: u32,
) {
    // C18: a tablet event belongs to the output under the tool.
    let output = state.output_for_point(location.to_i32_round());
    state.note_input_activity_on(&output);
    let label = tool_type_label(desc.tool_type);
    if down {
        if state.open_menu.is_some() {
            state.menu_pointer_press(location);
            return;
        }
        if state.switcher.is_some() {
            match state.switcher_item_at(location) {
                Some(id) => state.switcher_commit_id(id),
                None => state.switcher_cancel(),
            }
            return;
        }
        if state.overview.is_some() {
            let geo = state.primary_output_geo();
            match state.overview_item_at(location, geo) {
                Some(id) => state.overview_pick(id),
                None => state.overview_close(),
            }
            return;
        }
        let hit = hit_test(state, location);
        match &hit {
            Some(Hit::Surface(HitTarget::Window(window), _, _)) => {
                let (raise, adopted) = focus_target(state, window);
                state.space.raise_element(&raise, true);
                match adopted {
                    Some(chromium) => state.focus_adopted(&raise, &chromium),
                    None => state.set_keyboard_focus(Some(&raise)),
                }
            }
            Some(Hit::Surface(HitTarget::Layer(layer), surface, _))
                if layer.can_receive_keyboard_focus() =>
            {
                state.set_keyboard_focus_layer(Some(surface));
            }
            Some(Hit::Surface(HitTarget::Layer(..), _, _)) => {}
            Some(Hit::Surface(HitTarget::Lock(surface), _, _)) => {
                state.set_keyboard_focus_lock(surface);
            }
            Some(Hit::Frame(window, _)) => {
                let (raise, adopted) = focus_target(state, window);
                state.space.raise_element(&raise, true);
                match adopted {
                    Some(chromium) => state.focus_adopted(&raise, &chromium),
                    None => state.set_keyboard_focus(Some(&raise)),
                }
            }
            Some(Hit::Menu) => {}
            None => {}
        }
        if !state.tablet.note_tip_down(&desc) {
            marker!("TABLET TIP DOWN tool={label} ignored-not-in-proximity");
            return;
        }
        if let Some(handle) = state.tablet.tools.get(&desc).cloned() {
            handle.tip_down(serial, time);
        }
        marker!(
            "TABLET TIP DOWN tool={label} surface={}",
            tablet_hit_label(state, &hit)
        );
    } else {
        if state.open_menu.is_some() {
            state.menu_pointer_release();
            return;
        }
        if state.switcher.is_some() || state.overview.is_some() {
            return;
        }
        state.tablet.note_tip_up(&desc);
        if let Some(handle) = state.tablet.tools.get(&desc).cloned() {
            handle.tip_up(time);
        }
        marker!("TABLET TIP UP tool={label}");
    }
}

/// Route a tablet-tool button event to the tool's focused surface.
/// While a modal (menu / switcher / overview) owns input the button
/// goes nowhere: the tool's focus is a surface behind the modal,
/// and Smithay would send the button to it.
pub fn tablet_button(
    state: &mut GenesisState,
    desc: TabletToolDescriptor,
    button: u32,
    button_state: ButtonState,
    serial: Serial,
    time: u32,
) {
    // C18: a tool button carries no location — the tool sits at the
    // pointer, so it belongs to the output under the pointer.
    let output = state.output_for_point(state.pointer_location.to_i32_round());
    state.note_input_activity_on(&output);
    if state.open_menu.is_some() || state.switcher.is_some() || state.overview.is_some() {
        return;
    }
    let Some(handle) = state.tablet.tools.get(&desc).cloned() else {
        return;
    };
    handle.button(button, button_state, serial, time);
    marker!(
        "TABLET BUTTON tool={} button={} state={button_state:?}",
        tool_type_label(desc.tool_type),
        button
    );
}

/// Register a tablet that just appeared (device add with the
/// `TabletTool` capability): the seat announces it to every bound
/// tablet seat, and the `tablet-state` reply lists it from now on.
/// Tools are NOT registered here — they appear lazily on first
/// proximity, so clients never learn about tools nobody uses.
pub fn tablet_device_added(state: &mut GenesisState, desc: TabletDescriptor) {
    let dh = state.dh.clone();
    let tablet_seat = state.seat.tablet_seat();
    let handle = tablet_seat.add_tablet::<GenesisState>(&dh, &desc);
    state.tablet.register_tablet(desc.clone(), handle);
    marker!("TABLET ADDED name={}", desc.name);
}

/// Unregister a tablet that just disappeared: its tools drop with
/// it (dropping a Smithay tool handle sends `removed` to its
/// clients). The tablet object itself has no protocol removal
/// event — it simply stops being announced to new seats.
pub fn tablet_device_removed(state: &mut GenesisState, desc: TabletDescriptor) {
    state.tablet.unregister_tablet(&desc);
    marker!("TABLET REMOVED name={}", desc.name);
}

/// Dispatch one libinput input event into the routing functions above.
/// This is the standalone backend's input path; it shares the hit-test
/// and focus policy with the nested winit path — only the event source
/// and the coordinate spaces differ:
///
/// * relative pointer motion arrives as deltas, accumulated onto the
///   pointer location and clamped to the output;
/// * absolute pointer motion and touch positions arrive in physical
///   panel pixels and are mapped through [`physical_to_logical`]
///   (output transform, then integer scale).
pub fn dispatch_libinput_event(state: &mut GenesisState, event: InputEvent<LibinputInputBackend>) {
    match event {
        InputEvent::Keyboard { event } => {
            let serial = state.next_serial();
            keyboard_key(
                state,
                event.key_code(),
                event.state(),
                serial,
                event.time_msec(),
            );
        }
        InputEvent::PointerMotion { event } => {
            // Phase C4: libinput reports real relative deltas
            // (accelerated + unaccelerated) — route them as relative
            // motion, which accumulates the absolute location from
            // them and emits the `zwp_relative_pointer` event.
            let serial = state.next_serial();
            pointer_relative_motion(
                state,
                event.delta(),
                event.delta_unaccel(),
                event.time(),
                serial,
                event.time_msec(),
            );
        }
        InputEvent::PointerMotionAbsolute { event } => {
            let serial = state.next_serial();
            let physical = Point::<f64, Physical>::from((
                event.x_transformed(state.output_physical_size.w),
                event.y_transformed(state.output_physical_size.h),
            ));
            let location = clamp_to_output(
                state,
                physical_to_logical(
                    physical,
                    state.output_physical_size,
                    state.output_transform,
                    state.output_scale,
                ),
            );
            pointer_motion(state, location, serial, event.time_msec());
        }
        InputEvent::PointerButton { event } => {
            let serial = state.next_serial();
            pointer_button(
                state,
                event.button_code(),
                event.state(),
                serial,
                event.time_msec(),
            );
        }
        InputEvent::PointerAxis { event } => {
            let time = event.time_msec();
            pointer_axis_full(state, axis_frame_from_event(&event, time));
        }
        InputEvent::TouchDown { event } => {
            let serial = state.next_serial();
            let physical = Point::<f64, Physical>::from((
                event.x_transformed(state.output_physical_size.w),
                event.y_transformed(state.output_physical_size.h),
            ));
            let location = clamp_to_output(
                state,
                physical_to_logical(
                    physical,
                    state.output_physical_size,
                    state.output_transform,
                    state.output_scale,
                ),
            );
            touch_down(state, location, event.slot(), serial, event.time_msec());
        }
        InputEvent::TouchMotion { event } => {
            let physical = Point::<f64, Physical>::from((
                event.x_transformed(state.output_physical_size.w),
                event.y_transformed(state.output_physical_size.h),
            ));
            let location = clamp_to_output(
                state,
                physical_to_logical(
                    physical,
                    state.output_physical_size,
                    state.output_transform,
                    state.output_scale,
                ),
            );
            touch_motion(state, location, event.slot(), event.time_msec());
        }
        InputEvent::TouchUp { event } => {
            let serial = state.next_serial();
            touch_up(state, event.slot(), serial, event.time_msec());
        }
        InputEvent::TouchCancel { event } => {
            diag!("touch cancelled slot={:?}", event.slot());
            touch_cancel(state);
        }
        InputEvent::TouchFrame { .. } => {
            touch_frame(state);
        }
        // Pointer gestures (`zwp_pointer_gestures_v1`): libinput
        // trackpad swipe / pinch / hold, delivered to the
        // pointer-focused client through Smithay's gesture
        // routing (focus + grab aware). The compositor's own
        // three-finger overview swipe is the *touch* tracker
        // above; trackpad gestures belong to the client, as on
        // every mature desktop.
        InputEvent::GestureSwipeBegin { event } => {
            let serial = state.next_serial();
            marker!("GESTURE SWIPE BEGIN fingers={}", event.fingers());
            let pointer = state.pointer.clone();
            pointer.gesture_swipe_begin(
                state,
                &GestureSwipeBeginEvent {
                    serial,
                    time: event.time_msec(),
                    fingers: event.fingers(),
                },
            );
        }
        InputEvent::GestureSwipeUpdate { event } => {
            let pointer = state.pointer.clone();
            pointer.gesture_swipe_update(
                state,
                &SwipeUpdate {
                    time: event.time_msec(),
                    delta: event.delta(),
                },
            );
        }
        InputEvent::GestureSwipeEnd { event } => {
            let serial = state.next_serial();
            marker!("GESTURE SWIPE END cancelled={}", event.cancelled());
            let pointer = state.pointer.clone();
            pointer.gesture_swipe_end(
                state,
                &GestureSwipeEndEvent {
                    serial,
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            );
        }
        InputEvent::GesturePinchBegin { event } => {
            let serial = state.next_serial();
            marker!("GESTURE PINCH BEGIN fingers={}", event.fingers());
            let pointer = state.pointer.clone();
            pointer.gesture_pinch_begin(
                state,
                &GesturePinchBeginEvent {
                    serial,
                    time: event.time_msec(),
                    fingers: event.fingers(),
                },
            );
        }
        InputEvent::GesturePinchUpdate { event } => {
            let pointer = state.pointer.clone();
            pointer.gesture_pinch_update(
                state,
                &PinchUpdate {
                    time: event.time_msec(),
                    delta: event.delta(),
                    scale: event.scale(),
                    rotation: event.rotation(),
                },
            );
        }
        InputEvent::GesturePinchEnd { event } => {
            let serial = state.next_serial();
            marker!("GESTURE PINCH END cancelled={}", event.cancelled());
            let pointer = state.pointer.clone();
            pointer.gesture_pinch_end(
                state,
                &GesturePinchEndEvent {
                    serial,
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            );
        }
        InputEvent::GestureHoldBegin { event } => {
            let serial = state.next_serial();
            marker!("GESTURE HOLD BEGIN fingers={}", event.fingers());
            let pointer = state.pointer.clone();
            pointer.gesture_hold_begin(
                state,
                &GestureHoldBeginEvent {
                    serial,
                    time: event.time_msec(),
                    fingers: event.fingers(),
                },
            );
        }
        InputEvent::GestureHoldEnd { event } => {
            let serial = state.next_serial();
            marker!("GESTURE HOLD END cancelled={}", event.cancelled());
            let pointer = state.pointer.clone();
            pointer.gesture_hold_end(
                state,
                &GestureHoldEndEvent {
                    serial,
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            );
        }
        InputEvent::DeviceAdded { mut device } => {
            diag!("input device added: {device:?}");
            // libinput ships tap-to-click disabled by default; the
            // compositor must opt each touchpad in. Without this a
            // tap produces no button event at all (physical click is
            // hardware and keeps working), which is exactly the
            // GF65/Mac symptom. Tap-and-drag rides along so a tap
            // followed by a finger-down drags, matching macOS.
            let tap_fingers = device.config_tap_finger_count();
            if tap_fingers > 0 {
                let tap = device.config_tap_set_enabled(true);
                let drag = device.config_tap_set_drag_enabled(true);
                diag!(
                    "tap-to-click fingers={tap_fingers} enabled={tap:?} drag={drag:?} device={device:?}"
                );
            }
            if device.has_capability(InputDeviceCapability::TabletTool) {
                tablet_device_added(state, TabletDescriptor::from(&device));
            }
        }
        InputEvent::DeviceRemoved { device } => {
            diag!("input device removed: {device:?}");
            if device.has_capability(InputDeviceCapability::TabletTool) {
                tablet_device_removed(state, TabletDescriptor::from(&device));
            }
        }
        InputEvent::TabletToolProximity { event } => {
            let tablet_desc = TabletDescriptor::from(&event.device());
            let physical = Point::<f64, Physical>::from((
                event.x_transformed(state.output_physical_size.w),
                event.y_transformed(state.output_physical_size.h),
            ));
            let location = clamp_to_output(
                state,
                physical_to_logical(
                    physical,
                    state.output_physical_size,
                    state.output_transform,
                    state.output_scale,
                ),
            );
            let serial = state.next_serial();
            tablet_proximity(
                state,
                event.tool(),
                tablet_desc,
                location,
                event.state() == ProximityState::In,
                serial,
                event.time_msec(),
            );
        }
        InputEvent::TabletToolAxis { event } => {
            let tablet_desc = TabletDescriptor::from(&event.device());
            let physical = Point::<f64, Physical>::from((
                event.x_transformed(state.output_physical_size.w),
                event.y_transformed(state.output_physical_size.h),
            ));
            let location = clamp_to_output(
                state,
                physical_to_logical(
                    physical,
                    state.output_physical_size,
                    state.output_transform,
                    state.output_scale,
                ),
            );
            let wheel = if event.wheel_has_changed() {
                Some((event.wheel_delta(), event.wheel_delta_discrete()))
            } else {
                None
            };
            let serial = state.next_serial();
            tablet_axis(
                state,
                event.tool(),
                tablet_desc,
                location,
                TabletAxes {
                    pressure: event.pressure_has_changed().then(|| event.pressure()),
                    tilt: event.tilt_has_changed().then(|| event.tilt()),
                    distance: event.distance_has_changed().then(|| event.distance()),
                    rotation: event.rotation_has_changed().then(|| event.rotation()),
                    slider: event.slider_has_changed().then(|| event.slider_position()),
                    wheel,
                },
                serial,
                event.time_msec(),
            );
        }
        InputEvent::TabletToolTip { event } => {
            let physical = Point::<f64, Physical>::from((
                event.x_transformed(state.output_physical_size.w),
                event.y_transformed(state.output_physical_size.h),
            ));
            let location = clamp_to_output(
                state,
                physical_to_logical(
                    physical,
                    state.output_physical_size,
                    state.output_transform,
                    state.output_scale,
                ),
            );
            let serial = state.next_serial();
            tablet_tip(
                state,
                event.tool(),
                location,
                event.tip_state() == InputTipState::Down,
                serial,
                event.time_msec(),
            );
        }
        InputEvent::TabletToolButton { event } => {
            // The libinput event carries the input crate's button
            // state (its inherent method shadows Smithay's trait
            // method); map it to Smithay's at the boundary.
            let button_state = match event.button_state() {
                InputButtonState::Pressed => ButtonState::Pressed,
                InputButtonState::Released => ButtonState::Released,
            };
            let serial = state.next_serial();
            tablet_button(
                state,
                event.tool(),
                event.button(),
                button_state,
                serial,
                event.time_msec(),
            );
        }
        InputEvent::SwitchToggle { event } => {
            // Phase C15: the lid switch. The input crate's inherent
            // methods shadow Smithay's trait methods (the C13
            // lesson), so call the inherent ones: `switch()` is the
            // input crate's (`Option<InputSwitch>`), `switch_state()`
            // the input crate's (`InputSwitchState`). For the lid,
            // `On` is closed and `Off` is opened (documented in the
            // vendored `input` 0.9.1 source). TabletMode (a
            // convertible flipping) is logged and ignored — C15 is
            // lid-only by scope. `Switch` is non-exhaustive, so a
            // future switch kind falls through to the wildcard.
            match event.switch() {
                Some(InputSwitch::Lid) => {
                    let closed = event.switch_state() == InputSwitchState::On;
                    state.on_lid_switch(closed);
                }
                Some(InputSwitch::TabletMode) => {
                    diag!("tablet-mode switch ignored (C15: lid only)");
                }
                Some(_) => {}
                None => {}
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::{Point, Size, Transform};

    #[test]
    fn physical_to_logical_normal_scale_1() {
        let size = Size::from((1920, 1080));
        let point = physical_to_logical(Point::from((960.0, 540.0)), size, Transform::Normal, 1.0);
        assert_eq!((point.x as i32, point.y as i32), (960, 540));
    }

    #[test]
    fn physical_to_logical_scale_2() {
        let size = Size::from((1920, 1080));
        let point = physical_to_logical(Point::from((960.0, 540.0)), size, Transform::Normal, 2.0);
        assert_eq!((point.x as i32, point.y as i32), (480, 270));
    }

    #[test]
    fn physical_to_logical_fractional_scale() {
        // C3: 1920x1080 at 1.5 — the center maps to (640, 360)
        // logical, and a quarter-point maps to (320, 180).
        let size = Size::from((1920, 1080));
        let point = physical_to_logical(Point::from((960.0, 540.0)), size, Transform::Normal, 1.5);
        assert_eq!((point.x as i32, point.y as i32), (640, 360));
        let point = physical_to_logical(Point::from((480.0, 270.0)), size, Transform::Normal, 1.5);
        assert_eq!((point.x as i32, point.y as i32), (320, 180));
    }

    #[test]
    fn physical_to_logical_rotated_90() {
        // 1920x1080 panel rotated 90°: logical space is 1080x1920.
        // The physical top-left corner maps to the logical top-right.
        let size = Size::from((1920, 1080));
        let point = physical_to_logical(Point::from((0.0, 0.0)), size, Transform::_90, 1.0);
        assert_eq!((point.x as i32, point.y as i32), (1080, 0));
        let point = physical_to_logical(Point::from((1920.0, 1080.0)), size, Transform::_90, 1.0);
        assert_eq!((point.x as i32, point.y as i32), (0, 1920));
    }

    #[test]
    fn physical_to_logical_rotated_180() {
        let size = Size::from((1920, 1080));
        let point = physical_to_logical(Point::from((0.0, 0.0)), size, Transform::_180, 1.0);
        assert_eq!((point.x as i32, point.y as i32), (1920, 1080));
    }

    #[test]
    fn title_bar_double_click_window() {
        // Same window, inside the 500ms window: a double-click.
        assert!(is_title_bar_double_click(Some((3, 1000)), Some(3), 1499));
        // Exactly 500ms later: not a double-click (strictly less).
        assert!(!is_title_bar_double_click(Some((3, 1000)), Some(3), 1500));
        // A different window: not a double-click.
        assert!(!is_title_bar_double_click(Some((3, 1000)), Some(4), 1100));
        // No previous press: not a double-click.
        assert!(!is_title_bar_double_click(None, Some(3), 1100));
        // No registry record for the window: never a double-click.
        assert!(!is_title_bar_double_click(Some((3, 1000)), None, 1100));
        // Millisecond timestamps wrap: a 100ms gap across the wrap
        // is still a double-click.
        assert!(is_title_bar_double_click(
            Some((3, u32::MAX - 50)),
            Some(3),
            49
        ));
    }

    #[test]
    fn cursor_shape_for_zone_resize_edges() {
        assert_eq!(
            cursor_shape_for_zone(FrameZone::Top),
            Some(CursorIcon::NsResize)
        );
        assert_eq!(
            cursor_shape_for_zone(FrameZone::Bottom),
            Some(CursorIcon::NsResize)
        );
        assert_eq!(
            cursor_shape_for_zone(FrameZone::Left),
            Some(CursorIcon::EwResize)
        );
        assert_eq!(
            cursor_shape_for_zone(FrameZone::Right),
            Some(CursorIcon::EwResize)
        );
        assert_eq!(
            cursor_shape_for_zone(FrameZone::TopLeft),
            Some(CursorIcon::NwseResize)
        );
        assert_eq!(
            cursor_shape_for_zone(FrameZone::BottomRight),
            Some(CursorIcon::NwseResize)
        );
        assert_eq!(
            cursor_shape_for_zone(FrameZone::TopRight),
            Some(CursorIcon::NeswResize)
        );
        assert_eq!(
            cursor_shape_for_zone(FrameZone::BottomLeft),
            Some(CursorIcon::NeswResize)
        );
        assert_eq!(cursor_shape_for_zone(FrameZone::TitleBar), None);
        assert_eq!(cursor_shape_for_zone(FrameZone::Button), None);
        assert_eq!(cursor_shape_for_zone(FrameZone::Content), None);
    }

    #[test]
    fn resize_edge_for_zone_all_eight() {
        assert_eq!(resize_edge_for_zone(FrameZone::Top), Some(ResizeEdge::Top));
        assert_eq!(
            resize_edge_for_zone(FrameZone::Bottom),
            Some(ResizeEdge::Bottom)
        );
        assert_eq!(
            resize_edge_for_zone(FrameZone::Left),
            Some(ResizeEdge::Left)
        );
        assert_eq!(
            resize_edge_for_zone(FrameZone::Right),
            Some(ResizeEdge::Right)
        );
        assert_eq!(
            resize_edge_for_zone(FrameZone::TopLeft),
            Some(ResizeEdge::TopLeft)
        );
        assert_eq!(
            resize_edge_for_zone(FrameZone::TopRight),
            Some(ResizeEdge::TopRight)
        );
        assert_eq!(
            resize_edge_for_zone(FrameZone::BottomLeft),
            Some(ResizeEdge::BottomLeft)
        );
        assert_eq!(
            resize_edge_for_zone(FrameZone::BottomRight),
            Some(ResizeEdge::BottomRight)
        );
        assert_eq!(resize_edge_for_zone(FrameZone::TitleBar), None);
        assert_eq!(resize_edge_for_zone(FrameZone::Button), None);
        assert_eq!(resize_edge_for_zone(FrameZone::Content), None);
    }

    /// A fake axis event for `axis_frame_from_event` tests: every
    /// field is settable, so the v120 / source / stop / direction
    /// rules are testable without a backend.
    struct FakeAxisEvent {
        amount_h: Option<f64>,
        amount_v: Option<f64>,
        v120_h: Option<f64>,
        v120_v: Option<f64>,
        source: AxisSource,
        direction: AxisRelativeDirection,
    }

    impl FakeAxisEvent {
        fn wheel(v120_v: f64) -> Self {
            Self {
                amount_h: None,
                amount_v: None,
                v120_h: None,
                v120_v: Some(v120_v),
                source: AxisSource::Wheel,
                direction: AxisRelativeDirection::Identical,
            }
        }
    }

    impl smithay::backend::input::Event<smithay::backend::winit::WinitInput> for FakeAxisEvent {
        fn time(&self) -> u64 {
            0
        }

        fn device(&self) -> smithay::backend::winit::WinitVirtualDevice {
            smithay::backend::winit::WinitVirtualDevice
        }
    }

    impl PointerAxisEvent<smithay::backend::winit::WinitInput> for FakeAxisEvent {
        fn amount(&self, axis: Axis) -> Option<f64> {
            match axis {
                Axis::Horizontal => self.amount_h,
                Axis::Vertical => self.amount_v,
            }
        }

        fn amount_v120(&self, axis: Axis) -> Option<f64> {
            match axis {
                Axis::Horizontal => self.v120_h,
                Axis::Vertical => self.v120_v,
            }
        }

        fn source(&self) -> AxisSource {
            self.source
        }

        fn relative_direction(&self, _axis: Axis) -> AxisRelativeDirection {
            self.direction
        }
    }

    #[test]
    fn axis_frame_wheel_v120() {
        // A wheel click: no continuous amount, v120 -120 (one notch
        // up). The frame carries the discrete steps + the Wheel
        // source, and the continuous value falls back to v120/120.
        let frame = axis_frame_from_event(&FakeAxisEvent::wheel(-120.0), 100);
        assert_eq!(frame.vertical, Some(-1.0));
        assert_eq!(frame.vertical_v120, Some(-120));
        assert_eq!(frame.source, Some(AxisSource::Wheel));
        assert!(!frame.vertical_stop);
        assert!(!frame.horizontal_stop);
    }

    #[test]
    fn axis_frame_finger_stop() {
        // A finger scroll ending: a zero-value axis event with no
        // v120 is the stop signal (libinput's convention).
        let event = FakeAxisEvent {
            amount_h: None,
            amount_v: Some(0.0),
            v120_h: None,
            v120_v: None,
            source: AxisSource::Finger,
            direction: AxisRelativeDirection::Identical,
        };
        let frame = axis_frame_from_event(&event, 100);
        assert!(frame.vertical_stop);
        assert!(!frame.horizontal_stop);
    }

    #[test]
    fn axis_frame_finger_nonzero_no_stop() {
        // A finger scroll in progress: nonzero amount, no stop.
        let event = FakeAxisEvent {
            amount_h: None,
            amount_v: Some(5.0),
            v120_h: None,
            v120_v: None,
            source: AxisSource::Finger,
            direction: AxisRelativeDirection::Identical,
        };
        let frame = axis_frame_from_event(&event, 100);
        assert!(!frame.vertical_stop);
        assert_eq!(frame.vertical, Some(5.0));
    }

    #[test]
    fn axis_frame_wheel_zero_no_stop() {
        // A zero never means stop for a wheel (a wheel click always
        // carries a nonzero v120; a zero here is just no movement).
        let event = FakeAxisEvent {
            amount_h: None,
            amount_v: Some(0.0),
            v120_h: None,
            v120_v: Some(0.0),
            source: AxisSource::Wheel,
            direction: AxisRelativeDirection::Identical,
        };
        let frame = axis_frame_from_event(&event, 100);
        assert!(!frame.vertical_stop);
    }

    #[test]
    fn axis_frame_continuous_amount_and_direction() {
        // A continuous (pixel) scroll keeps its amount and passes
        // the backend's relative direction through (natural
        // scrolling reports Inverted on libinput).
        let event = FakeAxisEvent {
            amount_h: Some(2.5),
            amount_v: Some(3.5),
            v120_h: None,
            v120_v: None,
            source: AxisSource::Continuous,
            direction: AxisRelativeDirection::Inverted,
        };
        let frame = axis_frame_from_event(&event, 100);
        assert_eq!(frame.horizontal, Some(2.5));
        assert_eq!(frame.vertical, Some(3.5));
        assert_eq!(frame.horizontal_v120, None);
        assert_eq!(frame.vertical_v120, None);
        assert_eq!(frame.source, Some(AxisSource::Continuous));
        assert_eq!(
            frame.relative_direction,
            (
                AxisRelativeDirection::Inverted,
                AxisRelativeDirection::Inverted
            )
        );
        assert!(!frame.vertical_stop);
    }
}
