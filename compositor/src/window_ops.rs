// SPDX-License-Identifier: GPL-3.0-or-later
//! Programmatic window operations + force-kill (Phase C5).
//!
//! The bridge ops the Shell uses to drive window geometry and lifecycle
//! without pointer input, plus the force-kill path for a hung client and
//! the activation-token policy (validation + urgency / demand attention).
//!
//! The ops reuse the existing window model — there is no second one:
//! windows are the Smithay `Window`s in the `SurfaceRegistry`
//! (`server.rs` / `surface_registry.rs`), and the state ops delegate to
//! the foreign-toplevel manager functions (`manager_set_minimized` /
//! `manager_set_maximized` / `manager_set_fullscreen` in
//! `foreign_toplevel.rs`), which own the xdg-toplevel state, the
//! configure sizes, and the saved restore location/size. The geometry
//! clamps mirror the pointer grabs (`grabs.rs`) exactly, so a
//! programmatic move/resize can never place a window where a drag
//! could not.
//!
//! Addressing: an op names its window by `surface_id` when given (the
//! exact window) or by `session` (the first registry record for that
//! session — the bridge convention, matching `close`). Neither
//! resolving is `"unknown window"`.
//!
//! Rules, each with its reason (see the bridge dispatch in
//! `runtime_bridge.rs` for the wire shape):
//!
//! * Adopted surfaces (Chromium inside a Browser window) are placed by
//!   the adoption track, not by window ops — move / resize / minimize /
//!   maximize / restore / fullscreen refuse them with `"adopted
//!   surface"`; the caller drives the Browser window instead (or the
//!   adoption ops). `window-status` still answers for them: observation
//!   is harmless.
//! * Move / resize of a minimized window restores it first — the
//!   manager precedent (maximize / fullscreen restore a minimized
//!   window first, because a maximized / fullscreen window is visible
//!   by definition; the same holds for a window being placed or sized).
//! * Move / resize of a maximized or fullscreen window is refused
//!   (`"window maximized"` / `"window fullscreen"`): its position is
//!   the work-area / output origin and its size is the work-area /
//!   output size by definition. The caller restores first.
//! * `window-restore` returns the window to a plain windowed window in
//!   one call: it unminimizes, unmaximizes, and unfullscreens, in that
//!   order. A window already windowed is an ok no-op.
//! * `close` already exists on the bridge — it is not duplicated here.
//!
//! Force-kill (`force_kill_session`): the supervisor's escalation when
//! a client ignores `close`. The compositor tears the session's
//! surfaces down — unmap, drop the manager entry WITHOUT retaining its
//! state (a force-killed client must not resurrect maximized /
//! minimized state if its session id is ever reused), remove the
//! registry record, emit `SESSION STOPPED … reason="force-killed"` —
//! releases any adoption, clears the session's menus, and restores
//! focus to the topmost remaining window. It replies with the client
//! pid (parsed from the `runtime:<pid>` session id) so the supervisor
//! can SIGKILL the process. **The compositor never calls `kill()`
//! itself.** The Shell flow is `close` → timeout → `force-kill` → the
//! supervisor SIGKILLs the pid from the reply.
//!
//! Activation (`validate_activation_token`, applied in
//! `server.rs::request_activation`): a token is usable for 10 s after
//! creation (Smithay's doc example); a token carrying an `app_id` may
//! only activate a surface whose app id matches (when the target has
//! one); a token with no serial — no user gesture behind it — marks
//! the target urgent instead of stealing focus when the target is not
//! already focused. Consuming the token (one-shot) happens only on
//! success (activate or mark-urgent); a refusal leaves the token
//! untouched, so a mismatch refusal can be retried against the right
//! surface. Urgency is recorded on the manager entry, cleared when the
//! window gains keyboard focus (`set_keyboard_focus`), and read by the
//! Shell through `window-status` — it is NOT in the manager `state`
//! array, whose protocol enum has no urgent value.

use std::time::{Duration, Instant};

use serde::Serialize;
use smithay::{
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState,
    utils::{Logical, Point, Rectangle, Size},
};

use crate::{
    animation::AnimationKind,
    display::MIN_VISIBLE_PX,
    grabs::{MIN_RESIZE_H, MIN_RESIZE_W},
    marker,
    runtime_bridge::{disassociate, SessionId},
    server::GenesisState,
};

/// How long an activation token stays usable after creation.
pub const ACTIVATION_TOKEN_MAX_AGE: Duration = Duration::from_secs(10);

/// Clamp a programmatic move to the output union, mirroring
/// `MoveGrab` exactly: the window may hang partly off the union's
/// edges, but never lose more than `MIN_VISIBLE_PX` of itself — and
/// the frame's top never goes above the union's top, so the title bar
/// stays reachable.
pub fn clamp_window_move(
    location: Point<i32, Logical>,
    size: Size<i32, Logical>,
    union: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    Point::from((
        location.x.clamp(
            union.loc.x + MIN_VISIBLE_PX - size.w,
            union.loc.x + union.size.w - MIN_VISIBLE_PX,
        ),
        location
            .y
            .clamp(union.loc.y, union.loc.y + union.size.h - MIN_VISIBLE_PX),
    ))
}

/// Clamp a programmatic resize to the output union, mirroring
/// `ResizeGrab` exactly: the `MIN_RESIZE_*` floor, capped at the
/// union size.
pub fn clamp_window_resize(
    size: Size<i32, Logical>,
    union: Rectangle<i32, Logical>,
) -> Size<i32, Logical> {
    Size::from((
        size.w.clamp(MIN_RESIZE_W, union.size.w),
        size.h.clamp(MIN_RESIZE_H, union.size.h),
    ))
}

/// The outcome of validating an activation token against its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationDecision {
    /// Focus the target (raise + keyboard focus), as today.
    Activate,
    /// Do not steal focus: mark the target urgent instead.
    MarkUrgent,
}

/// Decide what an activation token does to its target, from the
/// token's own data only — no compositor state, so this is unit
/// testable without a display. `now` is injected so the 10 s age
/// rule is testable without sleeping.
pub fn validate_activation_token(
    token_timestamp: Instant,
    token_app_id: Option<&str>,
    token_has_serial: bool,
    target_app_id: &str,
    target_focused: bool,
    now: Instant,
) -> Result<ActivationDecision, &'static str> {
    if now.saturating_duration_since(token_timestamp) > ACTIVATION_TOKEN_MAX_AGE {
        return Err("activation token expired");
    }
    if let Some(app_id) = token_app_id {
        if !target_app_id.is_empty() && app_id != target_app_id {
            return Err("activation token app_id mismatch");
        }
    }
    if !token_has_serial && !target_focused {
        return Ok(ActivationDecision::MarkUrgent);
    }
    Ok(ActivationDecision::Activate)
}

/// A window's observable state, as the bridge `window-status` op
/// reports it (and as every window-op reply carries it, so the caller
/// sees the resulting state without a second roundtrip).
///
/// `x` / `y` is the surface location — the live space location while
/// the window is mapped, else the location saved on minimize (where
/// it will reappear) or on maximize / fullscreen, else (0, 0). This
/// is the compositor's own coordinate: the frame origin is
/// (`x` − 1, `y` − 41) (1 px border, 40 px title bar + 1 px border),
/// and `window-move` takes the same surface location
/// (`space.map_element` places the surface, not the frame — the same
/// convention `place_window` and the pointer grabs use). `w` / `h`
/// is the content size the compositor last configured (the pending
/// size while a configure is outstanding — the size the window is
/// moving to), falling back to the committed geometry.
#[derive(Debug, Clone, Serialize)]
pub struct WindowStatus {
    pub surface_id: u64,
    pub session: String,
    pub app_id: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub minimized: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub activated: bool,
    pub urgent: bool,
    /// Whether the window is always-on-top (Phase C8) — above
    /// normal toplevels, below Top layer surfaces.
    pub always_on_top: bool,
    /// Whether the window has an animation in flight (Phase C9).
    pub animating: bool,
    /// The snap zone the window is snapped to, if any (Phase C7) —
    /// absent when the window is floating (or maximized, which is
    /// reported as `maximized` instead).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snap: Option<String>,
    /// Whether persistent tiling mode is on for the window's
    /// workspace.
    pub tiling: bool,
    /// Whether the window is managed by that tiling grid (false
    /// for a floating exception or an adopted surface).
    pub tiled: bool,
    /// Whether the window is a floating exception in a tiling
    /// workspace.
    pub floating: bool,
}

impl GenesisState {
    /// Resolve a window-op target: `surface_id` wins when given (the
    /// exact window); else `session` resolves to the first registry
    /// record for that session. Neither resolving is `"unknown
    /// window"`.
    pub(crate) fn resolve_window(
        &self,
        session: Option<&str>,
        surface_id: Option<u64>,
    ) -> Result<u64, &'static str> {
        if let Some(id) = surface_id {
            if self.registry.get(id).is_some() {
                return Ok(id);
            }
            return Err("unknown window");
        }
        let Some(session) = session else {
            return Err("unknown window");
        };
        self.registry
            .records()
            .iter()
            .find(|record| record.session.0 == session)
            .map(|record| record.id)
            .ok_or("unknown window")
    }

    /// The live window for a state op: the record must exist, and the
    /// surface must not be adopted (adopted surfaces are placed by
    /// the adoption track — see the module docs).
    pub(crate) fn op_window(
        &self,
        surface_id: u64,
    ) -> Result<smithay::desktop::Window, &'static str> {
        let Some(record) = self.registry.get(surface_id) else {
            return Err("unknown window");
        };
        if self.is_adopted(surface_id) {
            return Err("adopted surface");
        }
        Ok(record.window.clone())
    }

    /// Set / clear the text-input flag on a window (bridge op
    /// `text-input-active`, gap unit 18 — see `runtime_bridge.rs`).
    ///
    /// The flag is pure observation state, not placement: it is set
    /// through the registry record directly, so adopted surfaces
    /// (Chromium inside a Browser window) are NOT refused the way
    /// `op_window` refuses them — an adopted text field still
    /// word-jumps, and the flag is what the conflict rule
    /// (`input.rs`) consults for it. The marker fires only on a
    /// change; a repeat of the current value is a silent ok.
    pub(crate) fn window_text_input_active(
        &mut self,
        surface_id: u64,
        active: bool,
    ) -> Result<WindowStatus, &'static str> {
        let Some(record) = self.registry.get_mut(surface_id) else {
            return Err("unknown window");
        };
        if record.text_input_active != active {
            record.text_input_active = active;
            marker!("TEXT INPUT ACTIVE id={surface_id} active={active}");
        }
        self.window_status(surface_id)
    }

    /// Move a window to (x, y) — surface location, clamped like a
    /// drag (see `clamp_window_move`). A minimized window is restored
    /// first; a maximized / fullscreen window is refused (restore
    /// first). Does not raise or focus the window: a move is pure
    /// geometry.
    pub(crate) fn window_move(
        &mut self,
        surface_id: u64,
        x: i32,
        y: i32,
    ) -> Result<WindowStatus, &'static str> {
        let window = self.op_window(surface_id)?;
        if self.manager_is_maximized(surface_id) {
            return Err("window maximized");
        }
        if self.manager_is_fullscreen(surface_id) {
            return Err("window fullscreen");
        }
        // Persistent tiling: an explicit move floats a managed
        // window (before unminimizing, so the unminimize re-tile
        // does not pull it into a cell); the grid closes the gap.
        let floated = self.float_for_geometry_op(surface_id);
        if self.manager_is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        // C7: a move leaves the snap rect — the snap record goes
        // (the window keeps its new geometry; it is no longer
        // snapped).
        self.clear_snap(surface_id);
        let size = self
            .window_committed_rect(surface_id)
            .map(|rect| rect.size)
            .unwrap_or_else(|| window.geometry().size);
        let location = clamp_window_move(Point::from((x, y)), size, self.union_rect());
        // The move eases (geometry animation, chaining from any
        // in-flight ease); instant when animations are off.
        if !self.try_start_geometry_animation(
            AnimationKind::Move,
            surface_id,
            Rectangle::new(location, size),
        ) {
            self.cancel_animation(surface_id);
            self.space.map_element(window, location, false);
        }
        self.needs_redraw = true;
        marker!(
            "WINDOW MOVE id={surface_id} x={} y={}",
            location.x,
            location.y
        );
        if floated {
            self.retile_current_workspace();
        }
        self.window_status(surface_id)
    }

    /// Resize a window's content to (w, h), clamped like a drag
    /// (see `clamp_window_resize`): the configure carries the
    /// clamped size and the client commits it. A minimized window is
    /// restored first; a maximized / fullscreen window is refused
    /// (restore first).
    pub(crate) fn window_resize(
        &mut self,
        surface_id: u64,
        w: i32,
        h: i32,
    ) -> Result<WindowStatus, &'static str> {
        let _window = self.op_window(surface_id)?;
        if self.manager_is_maximized(surface_id) {
            return Err("window maximized");
        }
        if self.manager_is_fullscreen(surface_id) {
            return Err("window fullscreen");
        }
        let floated = self.float_for_geometry_op(surface_id);
        if self.manager_is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        // C7: a resize leaves the snap rect — the snap record goes
        // (see `window_move`).
        self.clear_snap(surface_id);
        let Some(toplevel) = self
            .registry
            .get(surface_id)
            .map(|record| record.toplevel.clone())
        else {
            return Err("unknown window");
        };
        let size = clamp_window_resize(Size::from((w, h)), self.union_rect());
        // The resize eases from the committed location; instant
        // (a bare configure) when animations are off or the
        // window is unmapped.
        let location = self
            .window_committed_rect(surface_id)
            .map(|rect| rect.loc)
            .unwrap_or(Point::from((0, 0)));
        if !self.try_start_geometry_animation(
            AnimationKind::Resize,
            surface_id,
            Rectangle::new(location, size),
        ) {
            self.cancel_animation(surface_id);
            toplevel.with_pending_state(|pending| pending.size = Some(size));
            toplevel.send_configure();
        }
        self.needs_redraw = true;
        marker!("WINDOW RESIZE id={surface_id} w={} h={}", size.w, size.h);
        if floated {
            self.retile_current_workspace();
        }
        self.window_status(surface_id)
    }

    /// Center a window in its output's work area (bridge op
    /// `window-center`, gap fill 3). Same refusals as
    /// `window_move`: a minimized window restores first, a
    /// maximized / fullscreen window is refused. Does not raise
    /// or focus — pure geometry, like a move.
    pub(crate) fn window_center(&mut self, surface_id: u64) -> Result<WindowStatus, &'static str> {
        let window = self.op_window(surface_id)?;
        if self.manager_is_maximized(surface_id) {
            return Err("window maximized");
        }
        if self.manager_is_fullscreen(surface_id) {
            return Err("window fullscreen");
        }
        let floated = self.float_for_geometry_op(surface_id);
        if self.manager_is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        self.clear_snap(surface_id);
        let output = self.output_for_window(&window);
        let work = self.work_area_for(&output);
        let size = self
            .window_committed_rect(surface_id)
            .map(|rect| rect.size)
            .unwrap_or_else(|| window.geometry().size);
        let mode = self.decoration_for_id(surface_id);
        let frame_size = crate::server::frame_size_for_client(size, mode);
        let location = crate::server::centered_location(work, frame_size, mode);
        if !self.try_start_geometry_animation(
            AnimationKind::Move,
            surface_id,
            Rectangle::new(location, size),
        ) {
            self.cancel_animation(surface_id);
            self.space.map_element(window, location, false);
        }
        self.needs_redraw = true;
        marker!(
            "WINDOW CENTER id={surface_id} x={} y={}",
            location.x,
            location.y
        );
        if floated {
            self.retile_current_workspace();
        }
        self.window_status(surface_id)
    }

    /// Send a window to the back of the stacking order (bridge op
    /// `window-send-to-back`, gap fill 3): every other window ends
    /// up above it. Smithay's `Space` has raise but no lower, so
    /// the others are raised in their current order — the target
    /// sinks to the bottom of its band and the rest keep their
    /// relative order. An always-on-top window loses the flag
    /// first (back means back). If the sent window had keyboard
    /// focus, focus passes to the new topmost window, so keys
    /// never go to a buried window.
    pub(crate) fn window_send_to_back(
        &mut self,
        surface_id: u64,
    ) -> Result<WindowStatus, &'static str> {
        let window = self.op_window(surface_id)?;
        if self.manager_is_always_on_top(surface_id) {
            self.manager_set_always_on_top(surface_id, false);
        }
        let others: Vec<smithay::desktop::Window> = self
            .space
            .elements()
            .filter(|element| *element != &window)
            .cloned()
            .collect();
        for other in &others {
            self.space.raise_element(other, false);
        }
        if self.keyboard_focus_id == Some(surface_id) {
            let topmost = self.space.elements().next_back().cloned();
            self.set_keyboard_focus(topmost.as_ref());
        }
        self.needs_redraw = true;
        marker!("WINDOW SEND TO BACK id={surface_id}");
        self.window_status(surface_id)
    }

    /// Minimize a window (manager bookkeeping + unmap).
    pub(crate) fn window_minimize(
        &mut self,
        surface_id: u64,
    ) -> Result<WindowStatus, &'static str> {
        self.op_window(surface_id)?;
        self.manager_set_minimized(surface_id, true);
        self.window_status(surface_id)
    }

    /// Maximize a window (work-area content size; restores a
    /// minimized window first, like the manager request).
    pub(crate) fn window_maximize(
        &mut self,
        surface_id: u64,
    ) -> Result<WindowStatus, &'static str> {
        self.op_window(surface_id)?;
        self.manager_set_maximized(surface_id, true);
        self.window_status(surface_id)
    }

    /// Restore a window to a plain windowed window in one call:
    /// unminimize, unmaximize, and unfullscreen, in that order. A
    /// window already windowed is an ok no-op.
    pub(crate) fn window_restore(&mut self, surface_id: u64) -> Result<WindowStatus, &'static str> {
        self.op_window(surface_id)?;
        if self.manager_is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        if self.manager_is_maximized(surface_id) {
            self.manager_set_maximized(surface_id, false);
        }
        if self.manager_is_fullscreen(surface_id) {
            self.manager_set_fullscreen(surface_id, false);
        }
        self.window_status(surface_id)
    }

    /// Fullscreen a window on the output it is on (`fullscreen`
    /// true) or take it out of fullscreen (`false`). Restores a
    /// minimized window first, like the manager request.
    pub(crate) fn window_fullscreen(
        &mut self,
        surface_id: u64,
        fullscreen: bool,
    ) -> Result<WindowStatus, &'static str> {
        self.op_window(surface_id)?;
        self.manager_set_fullscreen(surface_id, fullscreen);
        self.window_status(surface_id)
    }

    /// A window's observable state (see `WindowStatus`). Read-only:
    /// answering for an adopted surface is fine.
    pub(crate) fn window_status(&self, surface_id: u64) -> Result<WindowStatus, &'static str> {
        let Some(record) = self.registry.get(surface_id) else {
            return Err("unknown window");
        };
        let toplevel = &record.toplevel;
        let (maximized, fullscreen, activated, pending_size) =
            toplevel.with_pending_state(|pending| {
                (
                    pending.states.contains(ToplevelState::Maximized),
                    pending.states.contains(ToplevelState::Fullscreen),
                    pending.states.contains(ToplevelState::Activated),
                    pending.size,
                )
            });
        let mut size = pending_size.unwrap_or_else(|| record.window.geometry().size);
        let mut location = self
            .space
            .element_location(&record.window)
            .or_else(|| self.manager_saved_location(surface_id))
            .unwrap_or(Point::from((0, 0)));
        // C9: while a geometry animation is in flight, the status
        // reports the target — the size already does (the pending
        // size is set at the op's start), and the pre-C9 contract
        // is that the status reflects the geometry the op just
        // set, not the transient intermediate the pixels are
        // passing through.
        if let Some(target) = self.geometry_target_for(surface_id) {
            location = target.loc;
            size = target.size;
        }
        Ok(WindowStatus {
            surface_id,
            session: record.session.to_string(),
            app_id: record.app_id.clone(),
            title: record.title.clone(),
            x: location.x,
            y: location.y,
            w: size.w,
            h: size.h,
            minimized: self.manager_is_minimized(surface_id),
            maximized,
            fullscreen,
            activated,
            urgent: self.manager_is_urgent(surface_id),
            always_on_top: self.manager_is_always_on_top(surface_id),
            animating: self.animations.is_animating(surface_id),
            snap: self
                .tiling
                .snaps
                .get(&surface_id)
                .map(|record| record.zone.as_str().to_string()),
            tiling: self.tiling_enabled_for_window(surface_id),
            tiled: self.window_is_tiled(surface_id),
            floating: self.tiling.floating.contains(&surface_id),
        })
    }

    /// Force-kill a session: tear every one of its surfaces down
    /// (see the module docs). Returns the client pid the supervisor
    /// should SIGKILL — parsed from the `runtime:<pid>` session id;
    /// `None` when the session id carries no pid (an `unknown`
    /// session), in which case the supervisor kills by whatever
    /// handle it launched the client with. Unknown session is
    /// `"unknown session"`.
    pub(crate) fn force_kill_session(
        &mut self,
        session: &SessionId,
    ) -> Result<Option<u32>, &'static str> {
        let ids: Vec<u64> = self
            .registry
            .records()
            .iter()
            .filter(|record| &record.session == session)
            .map(|record| record.id)
            .collect();
        if ids.is_empty() {
            return Err("unknown session");
        }
        let pid = session
            .0
            .strip_prefix("runtime:")
            .and_then(|rest| rest.parse::<u32>().ok());
        let mut focus_lost = false;
        for id in &ids {
            if self.keyboard_focus_id == Some(*id) {
                focus_lost = true;
            }
            // C9: a killed window's animation ends with it — a
            // completion must never run into a removed record.
            self.cancel_animation(*id);
            if let Some(record) = self.registry.remove(*id) {
                self.space.unmap_elem(&record.window);
                self.manager_drop_entry(*id);
                disassociate(session, *id, "force-killed");
            }
        }
        // A dead Chromium / Browser notifies the Runtime the same way
        // a disconnect does (see `reconcile_surfaces`), and a killed
        // Browser session releases its adoption outright.
        self.reconcile_adoptions(&ids);
        let _ = self.release_adoption(&session.to_string(), crate::adoption::AdoptionKind::Browser);
        let _ = self.release_adoption(&session.to_string(), crate::adoption::AdoptionKind::Game);
        self.clear_session_menus(session);
        if focus_lost {
            self.keyboard_focus_id = None;
            let topmost = self.space.elements().next_back().cloned();
            self.set_keyboard_focus(topmost.as_ref());
        }
        self.needs_redraw = true;
        marker!(
            "CLIENT FORCE-KILLED session={session} pid={} surfaces={}",
            pid.map(|pid| pid.to_string())
                .unwrap_or_else(|| "(unknown)".to_string()),
            ids.len()
        );
        Ok(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn union() -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((0, 0)), Size::from((1280, 800)))
    }

    #[test]
    fn clamp_move_keeps_an_interior_move() {
        let moved = clamp_window_move(Point::from((200, 150)), Size::from((640, 480)), union());
        assert_eq!(moved, Point::from((200, 150)));
    }

    #[test]
    fn clamp_move_keeps_100px_visible_on_every_edge() {
        // Far left: the window's right edge stops at x=100.
        let moved = clamp_window_move(Point::from((-2000, 100)), Size::from((640, 480)), union());
        assert_eq!(moved.x, 100 - 640);
        // Far right: the window's left edge stops at 1280-100.
        let moved = clamp_window_move(Point::from((5000, 100)), Size::from((640, 480)), union());
        assert_eq!(moved.x, 1280 - 100);
        // Far above: the frame top never goes above the union top.
        let moved = clamp_window_move(Point::from((100, -2000)), Size::from((640, 480)), union());
        assert_eq!(moved.y, 0);
        // Far below: the window's top stops at 800-100.
        let moved = clamp_window_move(Point::from((100, 5000)), Size::from((640, 480)), union());
        assert_eq!(moved.y, 800 - 100);
    }

    #[test]
    fn clamp_move_matches_the_grab_on_a_second_display_union() {
        // Extend: the union spans both outputs; a move onto the
        // second display is kept, a move past its far edge clamps.
        let wide = Rectangle::new(Point::from((0, 0)), Size::from((3200, 800)));
        let moved = clamp_window_move(Point::from((2000, 100)), Size::from((640, 480)), wide);
        assert_eq!(moved, Point::from((2000, 100)));
        let moved = clamp_window_move(Point::from((5000, 100)), Size::from((640, 480)), wide);
        assert_eq!(moved.x, 3200 - 100);
    }

    #[test]
    fn clamp_resize_keeps_an_interior_size() {
        let sized = clamp_window_resize(Size::from((800, 600)), union());
        assert_eq!(sized, Size::from((800, 600)));
    }

    #[test]
    fn clamp_resize_enforces_the_floor_and_the_union_cap() {
        // Below the floor: 320x200.
        let sized = clamp_window_resize(Size::from((10, 10)), union());
        assert_eq!(sized, Size::from((320, 200)));
        // Above the union: the union size.
        let sized = clamp_window_resize(Size::from((5000, 5000)), union());
        assert_eq!(sized, Size::from((1280, 800)));
        // One dimension each way.
        let sized = clamp_window_resize(Size::from((100, 900)), union());
        assert_eq!(sized, Size::from((320, 800)));
    }

    /// A live `GenesisState` for the resolve tests (the menu
    /// tests' pattern — see `menu.rs`): a real in-process Wayland
    /// display (never listened on) + the 1280x800 output the
    /// checks use. No surfaces are registered, so every resolve
    /// is an unknown window.
    fn test_state() -> GenesisState {
        use smithay::reexports::wayland_server::Display;
        let display = Display::<GenesisState>::new().expect("wayland display");
        let dh = display.handle();
        GenesisState::new(dh, Size::from((1280, 800)))
    }

    #[test]
    fn resolve_window_unknown_session_is_unknown_window() {
        let state = test_state();
        assert_eq!(
            state.resolve_window(Some("runtime:999"), None),
            Err("unknown window")
        );
    }

    #[test]
    fn resolve_window_unknown_surface_id_is_unknown_window() {
        let state = test_state();
        assert_eq!(state.resolve_window(None, Some(99)), Err("unknown window"));
    }

    #[test]
    fn resolve_window_neither_session_nor_surface_is_unknown_window() {
        let state = test_state();
        assert_eq!(state.resolve_window(None, None), Err("unknown window"));
    }

    #[test]
    fn text_input_active_unknown_window_is_unknown_window() {
        // The flag setter resolves through the registry, so a
        // missing record is "unknown window" — the same error the
        // bridge handler returns. Set / clear on a live record is
        // proven by the global-shortcuts check (case 13), which
        // drives the op against a real client.
        let mut state = test_state();
        assert_eq!(
            state.window_text_input_active(99, true).err(),
            Some("unknown window")
        );
    }

    #[test]
    fn activation_token_fresh_with_serial_activates() {
        let now = Instant::now();
        let decision = validate_activation_token(now, None, true, "sevyn.app", false, now);
        assert_eq!(decision, Ok(ActivationDecision::Activate));
    }

    #[test]
    fn activation_token_without_serial_marks_urgent_when_unfocused() {
        let now = Instant::now();
        let decision = validate_activation_token(now, None, false, "sevyn.app", false, now);
        assert_eq!(decision, Ok(ActivationDecision::MarkUrgent));
    }

    #[test]
    fn activation_token_without_serial_activates_when_already_focused() {
        let now = Instant::now();
        let decision = validate_activation_token(now, None, false, "sevyn.app", true, now);
        assert_eq!(decision, Ok(ActivationDecision::Activate));
    }

    #[test]
    fn activation_token_expired_after_ten_seconds() {
        let created = Instant::now();
        let now = created + Duration::from_secs(11);
        let decision = validate_activation_token(created, None, true, "sevyn.app", false, now);
        assert_eq!(decision, Err("activation token expired"));
    }

    #[test]
    fn activation_token_at_exactly_ten_seconds_still_valid() {
        let created = Instant::now();
        let now = created + Duration::from_secs(10);
        let decision = validate_activation_token(created, None, true, "sevyn.app", false, now);
        assert_eq!(decision, Ok(ActivationDecision::Activate));
    }

    #[test]
    fn activation_token_app_id_must_match_the_target() {
        let now = Instant::now();
        let decision =
            validate_activation_token(now, Some("sevyn.other"), true, "sevyn.app", false, now);
        assert_eq!(decision, Err("activation token app_id mismatch"));
        let decision =
            validate_activation_token(now, Some("sevyn.app"), true, "sevyn.app", false, now);
        assert_eq!(decision, Ok(ActivationDecision::Activate));
    }

    #[test]
    fn activation_token_without_app_id_activates_any_target() {
        let now = Instant::now();
        let decision = validate_activation_token(now, None, true, "sevyn.app", false, now);
        assert_eq!(decision, Ok(ActivationDecision::Activate));
    }

    #[test]
    fn activation_token_app_id_is_not_checked_when_target_has_none() {
        let now = Instant::now();
        let decision = validate_activation_token(now, Some("sevyn.app"), true, "", false, now);
        assert_eq!(decision, Ok(ActivationDecision::Activate));
    }
}
