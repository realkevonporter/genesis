// SPDX-License-Identifier: GPL-3.0-or-later
//! Pointer constraints + relative pointer (Phase C4):
//! `zwp_pointer_constraints_v1` (locked + confined pointer),
//! `zwp_relative_pointer_manager_v1` (relative motion), and
//! `zwp_keyboard_shortcuts_inhibit_manager_v1` (keyboard grabs
//! alongside, per SCOPE.md C4).
//!
//! Smithay 0.7 ships all three protocols (`PointerConstraintsState`,
//! `RelativePointerManagerState`, `KeyboardShortcutsInhibitState` +
//! their delegate macros), so Genesis does not implement the wire
//! protocol itself — this module is the Genesis wiring around them:
//! the states owned by `GenesisState`, the activation policy, the
//! motion-path enforcement, and the per-loop sync that keeps the
//! constraint lifecycle honest.
//!
//! ## Activation policy
//!
//! A constraint is active only while its surface has pointer focus
//! (the protocol's rule). Smithay creates the constraint on the
//! `lock_pointer` / `confine_pointer` request and calls
//! `new_constraint`; Genesis activates it at once when the surface
//! already has pointer focus (the usual case — a game clicks, then
//! locks), and the per-loop sync activates it when focus arrives
//! later. Smithay deactivates automatically when the pointer leaves
//! the surface (`WlSurface::leave` calls `deactivate()` — and a
//! oneshot constraint is destroyed there), so Genesis never
//! deactivates for focus loss; it only observes the end of a lock
//! (see the sync below).
//!
//! ## Motion-path enforcement (`input.rs`)
//!
//! Every pointer motion — absolute (winit + libinput absolute
//! devices) and relative (libinput) — funnels through one routing
//! function that enforces the active constraint on the currently
//! focused surface *before* the hit-test:
//!
//! * **Locked:** the absolute location is held (the pointer does
//!   not move), but the relative delta still flows to the client —
//!   that is the whole point of a lock (the game rotates its camera
//!   from the deltas while the cursor stays put).
//! * **Confined:** the attempted location is clamped to the
//!   constraint region (surface-local rects, translated to global
//!   space through the focused surface's origin); the relative
//!   delta is the *attempted* movement, not the clamped one —
//!   relative motion is the raw device movement.
//! * **No constraint:** the location is clamped to the output union
//!   as before.
//!
//! The relative event is emitted on every motion (except a zero
//! delta), alongside the absolute one. The winit backend reports
//! only absolute motion (`type PointerMotionEvent = UnusedEvent`),
//! so the absolute path synthesizes the relative delta from the
//! attempted movement; the libinput path passes the backend's real
//! accelerated + unaccelerated deltas. A client that bound a
//! relative pointer gets the deltas either way; a client that did
//! not bind one sees nothing (`PointerHandle::relative_motion`
//! delivers only to bound relative-pointer objects).
//!
//! ## The per-loop sync (`sync_pointer_constraints`, from
//! `reconcile_surfaces`)
//!
//! Two things the handlers cannot see, so the sync owns them:
//!
//! * **Focus-arrival activation** — a constraint created while its
//!   surface was unfocused activates when focus lands on it.
//! * **Lock end** — the client can destroy the locked-pointer
//!   object (or lose focus) with no handler callback to Genesis.
//!   The sync notices the lock is gone and, exactly once: warps
//!   the pointer to the last cursor-position hint (the position the
//!   client was rendering its cursor at — the protocol's unlock
//!   behaviour), unhides the compositor cursor, and markers the
//!   warp. While a lock is active it (re-)asserts
//!   `cursor_hidden`, because a `cursor_image` call in the same
//!   loop could clear it — the sync runs after every dispatch and
//!   before the render, so the hide always wins for the frame.
//!
//! The sync only ever *clears* `cursor_hidden` when it was the one
//! that set it for a lock (`lock_hidden`); a client's own
//! `set_cursor(NULL)` hide is untouched.
//!
//! ## Keyboard shortcuts inhibit
//!
//! Genesis defines no compositor keybindings yet (see `input.rs` —
//! every key forwards), so an inhibitor changes no key routing
//! today; what C4 lands is the protocol + the activation lifecycle
//! (active while the inhibitor's surface has keyboard focus,
//! inactive when focus leaves), so the C10 global-shortcut story
//! has something real to consult. `focus_changed` is the funnel:
//! it inactivates the recorded inhibitor when focus moves off its
//! surface and activates the new focus's inhibitor, if it has one.
//!
//! ## What this does NOT prove
//!
//! The libinput relative-delta path (real accelerated /
//! unaccelerated deltas) runs only on DRM hardware — the nested
//! backend has no relative source, so CI proves the synthesized
//! path and the shared routing function. The on-device proof — a
//! fullscreen game locks the pointer, relative motion drives it,
//! Esc unlocks and the cursor returns to the hint — needs the GF65
//! and a real pointer, owed after merge (see the
//! pointer-constraints check's header for what CI proves instead).

use smithay::{
    input::pointer::PointerHandle,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::RegionAttributes,
        keyboard_shortcuts_inhibit::{
            KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState,
            KeyboardShortcutsInhibitor, KeyboardShortcutsInhibitorSeat,
        },
        pointer_constraints::{
            with_pointer_constraint, PointerConstraint, PointerConstraintsHandler,
            PointerConstraintsState as SmithayPointerConstraintsState,
        },
        relative_pointer::RelativePointerManagerState,
    },
};

use crate::{marker, server::GenesisState};

/// A live constraint on the focused surface, as the motion path
/// needs it: whether it locks or confines, and the region it applies
/// to (surface-local, `None` = the whole surface). Read from
/// Smithay's store — never cached, so a client-side `set_region`
/// takes effect on the next motion.
#[derive(Debug, Clone)]
pub struct ActiveConstraint {
    /// True = locked (hold the pointer), false = confined (clamp it).
    pub locked: bool,
    /// The constraint region, surface-local. `None` confines/locks
    /// to the whole surface.
    pub region: Option<RegionAttributes>,
}

/// The constraint on `surface` for `pointer`, if it is currently
/// active. `None` covers both "no constraint" and "constraint
/// created but not yet activated" (not focused) — the motion path
/// treats both as unconstrained.
pub fn active_constraint(
    surface: &WlSurface,
    pointer: &PointerHandle<GenesisState>,
) -> Option<ActiveConstraint> {
    with_pointer_constraint(surface, pointer, |constraint| {
        let constraint = constraint?;
        if !constraint.is_active() {
            return None;
        }
        match &*constraint {
            PointerConstraint::Locked(locked) => Some(ActiveConstraint {
                locked: true,
                region: locked.region().cloned(),
            }),
            PointerConstraint::Confined(confined) => Some(ActiveConstraint {
                locked: false,
                region: confined.region().cloned(),
            }),
        }
    })
}

/// Whether `surface` has a constraint for `pointer` that exists but
/// is not active yet (created while unfocused). The per-loop sync
/// activates it when focus arrives.
fn has_inactive_constraint(surface: &WlSurface, pointer: &PointerHandle<GenesisState>) -> bool {
    with_pointer_constraint(surface, pointer, |constraint| {
        constraint.is_some_and(|constraint| !constraint.is_active())
    })
}

/// Activate the constraint on `surface` for `pointer`, if it exists
/// and is not active yet. A no-op when there is none, or it is
/// already active.
fn activate_constraint(surface: &WlSurface, pointer: &PointerHandle<GenesisState>) {
    with_pointer_constraint(surface, pointer, |constraint| {
        if let Some(constraint) = constraint {
            if !constraint.is_active() {
                constraint.activate();
            }
        }
    });
}

/// The closest point in one rectangle to `point` (the point itself
/// when it is inside). Pure function, unit-tested below.
fn closest_point_in_rect(
    rect: Rectangle<f64, Logical>,
    point: Point<f64, Logical>,
) -> Point<f64, Logical> {
    Point::from((
        point.x.clamp(rect.loc.x, rect.loc.x + rect.size.w),
        point.y.clamp(rect.loc.y, rect.loc.y + rect.size.h),
    ))
}

/// Whether a (global) point is inside a region, in closed float
/// semantics: a point on a rect's boundary counts as inside it.
/// The rects are surface-local (`origin` is the surface's global
/// origin); they are walked in order, so a later rect overrides an
/// earlier one — the same rule as `RegionAttributes::contains`,
/// except that one takes an integer point and uses half-open rects,
/// which would call a point sitting exactly on an Add rect's edge
/// "outside" it. Pure function, unit-tested below (via
/// `clamp_to_region`).
fn point_in_region(
    region: &RegionAttributes,
    origin: Point<f64, Logical>,
    point: Point<f64, Logical>,
) -> bool {
    use smithay::wayland::compositor::RectangleKind;
    let local = point - origin;
    let mut contains = false;
    for (kind, rect) in &region.rects {
        let rect = Rectangle::<f64, Logical>::new(rect.loc.to_f64(), rect.size.to_f64());
        // An Add rect is closed (a point on its boundary is in the
        // region); a Subtract rect is open (a point on the hole's
        // boundary is *outside* the hole — it sits on the edge of
        // the allowed region). Using the same closed test for both
        // would reject every boundary candidate the clamp
        // generates for a hole.
        let inside = match kind {
            RectangleKind::Add => point_in_rect_closed(rect, local),
            RectangleKind::Subtract => {
                local.x > rect.loc.x
                    && local.x < rect.loc.x + rect.size.w
                    && local.y > rect.loc.y
                    && local.y < rect.loc.y + rect.size.h
            }
        };
        if inside {
            contains = matches!(kind, RectangleKind::Add);
        }
    }
    contains
}

/// Whether a point is inside one closed rectangle (boundary
/// counts). Pure helper for the clamp below.
fn point_in_rect_closed(rect: Rectangle<f64, Logical>, point: Point<f64, Logical>) -> bool {
    point.x >= rect.loc.x
        && point.x <= rect.loc.x + rect.size.w
        && point.y >= rect.loc.y
        && point.y <= rect.loc.y + rect.size.h
}

/// The closest point on a rectangle's boundary to a point inside
/// it (the point itself is on the boundary when it sits on an
/// edge). Ties — a point dead-centre in a hole is equidistant from
/// all four edges — break to the left edge first, then right, top,
/// bottom, so the result is deterministic. Pure function,
/// unit-tested below (via `clamp_to_region`).
fn closest_point_on_rect_boundary(
    rect: Rectangle<f64, Logical>,
    point: Point<f64, Logical>,
) -> Point<f64, Logical> {
    let left = Point::from((rect.loc.x, point.y));
    let right = Point::from((rect.loc.x + rect.size.w, point.y));
    let top = Point::from((point.x, rect.loc.y));
    let bottom = Point::from((point.x, rect.loc.y + rect.size.h));
    let mut best = left;
    let mut best_dist = (point.x - left.x).powi(2) + (point.y - left.y).powi(2);
    for candidate in [right, top, bottom] {
        let dist = (point.x - candidate.x).powi(2) + (point.y - candidate.y).powi(2);
        if dist < best_dist {
            best = candidate;
            best_dist = dist;
        }
    }
    best
}

/// Clamp `point` into a constraint region: the closest point in the
/// region's union of rectangles, where "closest" is measured in
/// global logical space and the region rects are surface-local
/// (`origin` is the surface's global origin).
///
/// A point already inside the region is returned unchanged. Every
/// Add rect contributes its closest point, and every Subtract rect
/// the point sits inside contributes its nearest boundary point
/// (the pointer must go around a hole, not into it); candidates
/// that fall in a hole are rejected, and the nearest surviving
/// candidate wins. When no candidate survives (a region that is
/// all holes, or empty) the point is returned unchanged — an empty
/// region confines to nothing, and Genesis treats that degenerate
/// input as unconstrained rather than freezing the pointer on a
/// client bug. Pure function, unit-tested below.
pub fn clamp_to_region(
    region: &RegionAttributes,
    origin: Point<f64, Logical>,
    point: Point<f64, Logical>,
) -> Point<f64, Logical> {
    use smithay::wayland::compositor::RectangleKind;
    if point_in_region(region, origin, point) {
        return point;
    }
    let mut best: Option<(f64, Point<f64, Logical>)> = None;
    let mut fallback: Option<(f64, Point<f64, Logical>)> = None;
    let mut consider = |candidate: Point<f64, Logical>| {
        let dx = candidate.x - point.x;
        let dy = candidate.y - point.y;
        let dist = dx * dx + dy * dy;
        if fallback.as_ref().is_none_or(|(d, _)| dist < *d) {
            fallback = Some((dist, candidate));
        }
        if point_in_region(region, origin, candidate)
            && best.as_ref().is_none_or(|(d, _)| dist < *d)
        {
            best = Some((dist, candidate));
        }
    };
    for (kind, rect) in &region.rects {
        let global = Rectangle::<f64, Logical>::new(origin + rect.loc.to_f64(), rect.size.to_f64());
        match kind {
            RectangleKind::Add => consider(closest_point_in_rect(global, point)),
            RectangleKind::Subtract => {
                if point_in_rect_closed(global, point) {
                    consider(closest_point_on_rect_boundary(global, point));
                }
            }
        }
    }
    best.or(fallback).map(|(_, p)| p).unwrap_or(point)
}

/// The unlock warp target for a cursor-position hint: the hint
/// (global logical coordinates) clamped into the output union, or
/// `None` when there is no hint to warp to. Pure function,
/// unit-tested below.
pub fn warp_target(
    hint: Option<Point<f64, Logical>>,
    union: Rectangle<i32, Logical>,
) -> Option<Point<f64, Logical>> {
    hint.map(|point| {
        Point::from((
            point
                .x
                .clamp(union.loc.x as f64, (union.loc.x + union.size.w) as f64),
            point
                .y
                .clamp(union.loc.y as f64, (union.loc.y + union.size.h) as f64),
        ))
    })
}

/// The C4 state, owned by `GenesisState`.
pub struct PointerConstraints {
    /// The Smithay pointer-constraints state (retained so the global
    /// stays advertised).
    #[allow(dead_code)]
    constraints_state: SmithayPointerConstraintsState,
    /// The Smithay relative-pointer state (retained so the global
    /// stays advertised).
    #[allow(dead_code)]
    relative_pointer_state: RelativePointerManagerState,
    /// The Smithay keyboard-shortcuts-inhibit state (retained so the
    /// global stays advertised).
    shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    /// The last cursor-position hint from the locked surface, in
    /// global logical coordinates — the unlock warp target. `None`
    /// until a locked client sets one (the client is not required
    /// to: a lock with no hint unlocks in place).
    cursor_hint: Option<Point<f64, Logical>>,
    /// Whether the sync hid the compositor cursor for a lock. The
    /// sync only ever clears `cursor_hidden` when this is set, so a
    /// client's own `set_cursor(NULL)` hide survives an unlock.
    lock_hidden: bool,
    /// The surface whose shortcuts inhibitor is currently active
    /// (`None` when none is). The focus hook inactivates it when
    /// focus moves off this surface.
    active_inhibitor: Option<WlSurface>,
}

impl PointerConstraints {
    /// Advertise the three globals on the display.
    pub fn new(dh: &smithay::reexports::wayland_server::DisplayHandle) -> Self {
        Self {
            constraints_state: SmithayPointerConstraintsState::new::<GenesisState>(dh),
            relative_pointer_state: RelativePointerManagerState::new::<GenesisState>(dh),
            shortcuts_inhibit_state: KeyboardShortcutsInhibitState::new::<GenesisState>(dh),
            cursor_hint: None,
            lock_hidden: false,
            active_inhibitor: None,
        }
    }

    /// The registry id of a surface for markers, or `"(none)"`
    /// when it has no record (a layer surface, or a surface that
    /// never became a toplevel).
    fn surface_label(state: &GenesisState, surface: &WlSurface) -> String {
        state
            .registry
            .by_object_id(&surface.id())
            .map(|record| record.id.to_string())
            .unwrap_or_else(|| "(none)".to_string())
    }

    /// True when the focused surface has an active
    /// keyboard-shortcuts inhibitor (Phase C4): the focus hook
    /// (`note_keyboard_focus`) activates the inhibitor when focus
    /// lands on its surface and clears it when focus leaves, so this
    /// is true exactly while the focused app has inhibited the
    /// compositor's shortcuts. The C10 conflict rule consults it:
    /// an inhibited app wins the key.
    pub fn shortcuts_inhibited(&self) -> bool {
        self.active_inhibitor.is_some()
    }

    /// Per-loop sync, from `reconcile_surfaces` (after every
    /// dispatch, before the render — see the module docs). Owns
    /// focus-arrival activation and the lock-end transition
    /// (cursor restore + unlock warp).
    pub fn sync_pointer_constraints(state: &mut GenesisState) {
        let focused = state.pointer.current_focus();
        // Focus-arrival activation: a constraint created while its
        // surface was unfocused activates when focus lands on it.
        if let Some(surface) = focused.as_ref() {
            if has_inactive_constraint(surface, &state.pointer) {
                activate_constraint(surface, &state.pointer);
                marker!(
                    "POINTER CONSTRAINT activated surface={}",
                    Self::surface_label(state, surface)
                );
            }
        }
        // Is a locked constraint active on the focused surface?
        let locked_active = focused.as_ref().is_some_and(|surface| {
            active_constraint(surface, &state.pointer).is_some_and(|constraint| constraint.locked)
        });
        if locked_active {
            // (Re-)assert the hide: a `cursor_image` call in this
            // loop could have cleared it, and the render happens
            // after this sync.
            if !state.pointer_constraints.lock_hidden {
                state.pointer_constraints.lock_hidden = true;
                state.cursor_hidden = true;
                state.needs_redraw = true;
                marker!("POINTER LOCK cursor hidden");
            }
        } else if state.pointer_constraints.lock_hidden {
            // The lock ended (client destroyed the object, or focus
            // left and Smithay deactivated it): warp to the last
            // cursor-position hint, if the client set one, and
            // restore the compositor cursor.
            state.pointer_constraints.lock_hidden = false;
            state.cursor_hidden = false;
            if let Some(target) =
                warp_target(state.pointer_constraints.cursor_hint, state.union_rect())
            {
                state.pointer_location = target;
                marker!(
                    "POINTER UNLOCK warp x={} y={}",
                    target.x as i32,
                    target.y as i32
                );
            } else {
                marker!("POINTER UNLOCK no hint");
            }
            state.needs_redraw = true;
        }
    }

    /// Keyboard-focus hook, from `focus_changed` (the funnel every
    /// keyboard-focus change runs through). Inactivates the recorded
    /// inhibitor when focus moved off its surface, and activates the
    /// newly focused surface's inhibitor, if it has one.
    pub fn note_keyboard_focus(state: &mut GenesisState, focused: Option<&WlSurface>) {
        if let Some(active_surface) = state.pointer_constraints.active_inhibitor.clone() {
            let still_focused = focused
                .map(|surface| surface.id() == active_surface.id())
                .unwrap_or(false);
            if !still_focused {
                if let Some(inhibitor) = state
                    .seat
                    .keyboard_shortcuts_inhibitor_for_surface(&active_surface)
                {
                    if inhibitor.is_active() {
                        inhibitor.inactivate();
                        marker!(
                            "KEYBOARD INHIBITOR inactive surface={}",
                            Self::surface_label(state, &active_surface)
                        );
                    }
                }
                state.pointer_constraints.active_inhibitor = None;
            }
        }
        if let Some(surface) = focused {
            if let Some(inhibitor) = state.seat.keyboard_shortcuts_inhibitor_for_surface(surface) {
                if !inhibitor.is_active() {
                    inhibitor.activate();
                    state.pointer_constraints.active_inhibitor = Some(surface.clone());
                    marker!(
                        "KEYBOARD INHIBITOR active surface={}",
                        Self::surface_label(state, surface)
                    );
                }
            }
        }
    }
}

impl PointerConstraintsHandler for GenesisState {
    /// A client created a lock/confine constraint for `surface`:
    /// activate it at once when the surface already has pointer
    /// focus (the usual case); otherwise the per-loop sync activates
    /// it when focus arrives. The handler must not invent a
    /// decision — every same-uid client may lock, like every other
    /// client here; the filter is the open one.
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        let focused = self.pointer.current_focus();
        let is_focused = focused
            .as_ref()
            .map(|focused| focused.id() == surface.id())
            .unwrap_or(false);
        if is_focused {
            activate_constraint(surface, pointer);
            marker!(
                "POINTER CONSTRAINT created surface={} active",
                PointerConstraints::surface_label(self, surface)
            );
        } else {
            marker!(
                "POINTER CONSTRAINT created surface={} pending focus",
                PointerConstraints::surface_label(self, surface)
            );
        }
    }

    /// The locked client committed a cursor-position hint: record
    /// it in global coordinates (surface-local hint + the focused
    /// surface's origin) as the unlock warp target. The hint only
    /// matters while the constraint is active, which requires focus
    /// — a hint from an unfocused surface is ignored.
    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let focused = self.pointer.current_focus();
        let is_focused = focused
            .as_ref()
            .map(|focused| focused.id() == surface.id())
            .unwrap_or(false);
        if !is_focused {
            return;
        }
        let Some(origin) = self.pointer_focus_origin else {
            return;
        };
        let global = origin + location;
        self.pointer_constraints.cursor_hint = Some(global);
        marker!(
            "POINTER CURSOR HINT x={} y={}",
            global.x as i32,
            global.y as i32
        );
    }
}

impl KeyboardShortcutsInhibitHandler for GenesisState {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.pointer_constraints.shortcuts_inhibit_state
    }

    /// A client created a shortcuts inhibitor for a surface:
    /// activate it at once when that surface is the keyboard focus;
    /// otherwise the focus hook activates it on arrival.
    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        let surface = inhibitor.wl_surface().clone();
        let focused = self.keyboard.current_focus();
        let is_focused = focused
            .as_ref()
            .map(|focused| focused.id() == surface.id())
            .unwrap_or(false);
        if is_focused && !inhibitor.is_active() {
            inhibitor.activate();
            self.pointer_constraints.active_inhibitor = Some(surface.clone());
            marker!(
                "KEYBOARD INHIBITOR created surface={} active",
                PointerConstraints::surface_label(self, &surface)
            );
        } else {
            marker!(
                "KEYBOARD INHIBITOR created surface={} pending focus",
                PointerConstraints::surface_label(self, &surface)
            );
        }
    }

    /// An inhibitor went away: forget it if it was the active one
    /// (its `inactive` event is not sent on destroy — the object is
    /// gone — so there is nothing to emit, only the record to drop).
    fn inhibitor_destroyed(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        let surface = inhibitor.wl_surface().clone();
        if self
            .pointer_constraints
            .active_inhibitor
            .as_ref()
            .map(|active| active.id() == surface.id())
            .unwrap_or(false)
        {
            self.pointer_constraints.active_inhibitor = None;
        }
        marker!(
            "KEYBOARD INHIBITOR destroyed surface={}",
            PointerConstraints::surface_label(self, &surface)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::{utils::Size, wayland::compositor::RectangleKind};

    fn region(rects: Vec<(RectangleKind, Rectangle<i32, Logical>)>) -> RegionAttributes {
        RegionAttributes { rects }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> (RectangleKind, Rectangle<i32, Logical>) {
        (
            RectangleKind::Add,
            Rectangle::<i32, Logical>::new(Point::from((x, y)), Size::from((w, h))),
        )
    }

    #[test]
    fn clamp_inside_region_is_unchanged() {
        let region = region(vec![rect(100, 100, 200, 100)]);
        let origin = Point::<f64, Logical>::from((1.0, 41.0));
        assert_eq!(
            clamp_to_region(&region, origin, Point::from((150.0, 150.0))),
            Point::from((150.0, 150.0))
        );
    }

    #[test]
    fn clamp_outside_single_rect_goes_to_the_edge() {
        let region = region(vec![rect(100, 100, 200, 100)]);
        let origin = Point::<f64, Logical>::from((1.0, 41.0));
        // Global rect is (101,141)-(301,241); far outside clamps to
        // the nearest corner.
        assert_eq!(
            clamp_to_region(&region, origin, Point::from((1000.0, 700.0))),
            Point::from((301.0, 241.0))
        );
        // Directly above clamps the y only.
        assert_eq!(
            clamp_to_region(&region, origin, Point::from((150.0, 10.0))),
            Point::from((150.0, 141.0))
        );
    }

    #[test]
    fn clamp_two_rects_picks_the_nearest() {
        let region = region(vec![rect(0, 0, 100, 100), rect(300, 0, 100, 100)]);
        let origin = Point::<f64, Logical>::from((0.0, 0.0));
        assert_eq!(
            clamp_to_region(&region, origin, Point::from((250.0, 50.0))),
            Point::from((300.0, 50.0))
        );
        assert_eq!(
            clamp_to_region(&region, origin, Point::from((149.0, 50.0))),
            Point::from((100.0, 50.0))
        );
    }

    #[test]
    fn clamp_hole_rejects_the_nearest_candidate() {
        // Add (0,0)-(200,200), subtract (50,50)-(100,100): a point
        // inside the hole clamps to the hole's nearest edge, not
        // into the hole.
        let region = region(vec![
            rect(0, 0, 200, 200),
            (
                RectangleKind::Subtract,
                Rectangle::<i32, Logical>::new(Point::from((50, 50)), Size::from((100, 100))),
            ),
        ]);
        let origin = Point::<f64, Logical>::from((0.0, 0.0));
        assert_eq!(
            clamp_to_region(&region, origin, Point::from((100.0, 100.0))),
            Point::from((50.0, 100.0))
        );
    }

    #[test]
    fn clamp_empty_region_is_unconstrained() {
        let region = region(vec![]);
        let origin = Point::<f64, Logical>::from((0.0, 0.0));
        assert_eq!(
            clamp_to_region(&region, origin, Point::from((500.0, 500.0))),
            Point::from((500.0, 500.0))
        );
    }

    #[test]
    fn warp_target_clamps_the_hint_to_the_union() {
        let union = Rectangle::<i32, Logical>::new(Point::from((0, 0)), Size::from((1280, 800)));
        assert_eq!(
            warp_target(Some(Point::from((321.0, 281.0))), union),
            Some(Point::from((321.0, 281.0)))
        );
        assert_eq!(
            warp_target(Some(Point::from((2000.0, 900.0))), union),
            Some(Point::from((1280.0, 800.0)))
        );
        assert_eq!(warp_target(None, union), None);
    }
}
