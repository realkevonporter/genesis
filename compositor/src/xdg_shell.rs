// SPDX-License-Identifier: GPL-3.0-or-later
//! `xdg-shell` handling — toplevel lifecycle and popups.
//!
//! A new toplevel is: wrapped in a [`Window`](smithay::desktop::Window),
//! placed by the compositor (see [`GenesisState::place_window`]), registered
//! in the surface registry, associated with a Runtime session (see
//! `runtime_bridge`), and given keyboard focus. The compositor — never the
//! client — decides where the window goes and whether it is activated.
//!
//! Popups are tracked in the `PopupManager` and rendered above their
//! parent toplevel (see `backend.rs`). A popup grab is honoured through
//! the same manager. This is the minimal correct xdg-shell surface: no
//! popup is ever silently dropped.

use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::{
    ResizeEdge, State as ToplevelState,
};
use smithay::{
    desktop::{PopupKind, Window},
    reexports::wayland_server::{
        protocol::{wl_output::WlOutput, wl_seat::WlSeat},
        Resource,
    },
    utils::{Logical, Point, Rectangle, Serial},
    wayland::{
        compositor::with_states,
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgToplevelSurfaceData,
        },
    },
};

use crate::{
    grabs::{start_move_grab, start_resize_grab},
    marker,
    runtime_bridge::{self, SessionAssociation, SessionId},
    server::GenesisState,
};

impl XdgShellHandler for GenesisState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let window = Window::new_wayland_window(surface.clone());

        // The client pid, from the Wayland connection credentials, is the
        // association key until the Runtime passes real session ids.
        let pid = surface
            .wl_surface()
            .client()
            .and_then(|client| client.get_credentials(&self.dh).ok())
            .map(|credentials| credentials.pid as u32);

        // The surface starts activated: a new toplevel takes keyboard
        // focus (the Stage 2 default focus policy, see `input.rs`).
        // While locked it does not: the lock surface keeps focus, and
        // the new toplevel waits behind it (see `session_lock.rs`).
        if !self.is_locked() {
            surface.with_pending_state(|state| {
                state.states.set(ToplevelState::Activated);
            });
        }
        surface.send_configure();

        self.place_window(&window);
        let session = pid
            .map(SessionId::for_client_pid)
            .unwrap_or_else(|| SessionId::unknown(self.registry.records().len() as u64 + 1));
        let id = self.registry.register(
            surface.clone(),
            window.clone(),
            String::new(),
            String::new(),
            session.clone(),
        );
        // Phase C14: the screen reader hears the window open (the
        // app id / title arrive later, via `refresh_metadata`, and
        // the reader learns them from the focus event + state).
        self.queue_accessibility_window_event(&session.to_string(), id, "", "", true);
        // Phase C6: a new toplevel joins the current workspace.
        self.workspaces.add_window(id);
        marker!(
            "SURFACE CREATED id={id} session={session} pid={}",
            pid.map(|pid| pid.to_string())
                .unwrap_or_else(|| "(unknown)".to_string())
        );
        runtime_bridge::associate(&SessionAssociation {
            session,
            surface_id: id,
            app_id: String::new(),
            pid,
        });
        self.set_keyboard_focus(Some(&window));
        self.needs_redraw = true;
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        // The registry reconciliation in the main loop emits the
        // `SESSION STOPPED` marker and unmaps the window; here we only
        // make sure the window leaves the scene immediately.
        if let Some(record) = self.registry.for_toplevel(&surface) {
            let window = record.window.clone();
            self.space.unmap_elem(&window);
        }
        self.needs_redraw = true;
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        // `xdg_toplevel.set_parent` (or unset): the manager sync
        // resolves the live parent each round and sends the v3
        // `parent` event on change (see `foreign_toplevel.rs`);
        // running it now keeps the event in the same dispatch
        // round as the request instead of a loop iteration later.
        if let Some(record) = self.registry.for_toplevel(&surface) {
            let id = record.id;
            marker!("TOPLEVEL PARENT CHANGED id={id}");
        }
        self.sync_foreign_toplevels();
    }

    fn move_request(&mut self, surface: ToplevelSurface, _seat: WlSeat, serial: Serial) {
        // Interactive move, started by the host from a title-bar
        // press via `xdg_toplevel_move`. Stage 2 has exactly one
        // seat (see `grab` below), so the request always targets it.
        // Without this handler Smithay drops the request and the
        // window never moves (SevynOS PR #185 genesis-check).
        //
        // While locked, no move grab may start: a grab would route
        // pointer events to the toplevel behind the lock surface
        // (see `session_lock.rs`).
        if self.is_locked() {
            marker!("MOVE IGNORED locked");
            return;
        }
        let Some(window) = self
            .registry
            .for_toplevel(&surface)
            .map(|record| record.window.clone())
        else {
            return;
        };
        start_move_grab(self, window, serial);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: WlSeat,
        serial: Serial,
        edges: ResizeEdge,
    ) {
        // Interactive resize, started by the host from an edge press
        // via `xdg_toplevel_resize`. Same one-seat note as above;
        // without this handler the request is dropped and the window
        // never resizes (SevynOS PR #185 genesis-check).
        //
        // While locked, no resize grab may start, for the same reason
        // as `move_request` above (see `session_lock.rs`).
        if self.is_locked() {
            marker!("RESIZE IGNORED locked");
            return;
        }
        if edges == ResizeEdge::None {
            return;
        }
        let Some(window) = self
            .registry
            .for_toplevel(&surface)
            .map(|record| record.window.clone())
        else {
            return;
        };
        start_resize_grab(self, window, surface, edges, serial);
    }

    // Client-initiated maximize / fullscreen (polish surface (b)):
    // the client asks via `xdg_toplevel.set_maximized` /
    // `set_fullscreen` — the host's double-click maximize and its
    // middle-button fullscreen both go through here. Smithay's
    // default for these requests is a bare `send_configure()` (or
    // nothing), so without these handlers the request is silently
    // dropped: the client defers presents awaiting a configure that
    // never comes and the window freezes (SevynOS #203
    // genesis-check: `WAYLAND maximize` logged, no configure, fps
    // 0.0). Delegate to the foreign-toplevel manager path, which
    // sets the state, configures the work-area / output size, and
    // moves the window — one code path for both triggers, so a
    // manager request and a client request agree. An unregistered
    // surface falls back to Smithay's default configure.
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        let Some(id) = self.registry.for_toplevel(&surface).map(|record| record.id) else {
            surface.send_configure();
            return;
        };
        self.manager_set_maximized(id, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        let Some(id) = self.registry.for_toplevel(&surface).map(|record| record.id) else {
            surface.send_configure();
            return;
        };
        self.manager_set_maximized(id, false);
    }

    // Client-initiated minimize: the client asks via
    // `xdg_toplevel.set_minimized` — a headerless window's own
    // traffic lights (Falcon, window header opt-out) drive this,
    // since it has no compositor frame button. Smithay's default
    // for this request is an empty handler, so without this the
    // request is silently dropped and the yellow light does
    // nothing (Kevon GF65 2027-01-01). Delegate to the same
    // manager path the frame button and the foreign-toplevel
    // manager use — one code path for every trigger. While
    // locked, no minimize may start: it would move keyboard
    // focus behind the lock surface (see `move_request`).
    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if self.is_locked() {
            marker!("MINIMIZE IGNORED locked");
            return;
        }
        let Some(id) = self.registry.for_toplevel(&surface).map(|record| record.id) else {
            return;
        };
        self.manager_set_minimized(id, true);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, output: Option<WlOutput>) {
        let Some(id) = self.registry.for_toplevel(&surface).map(|record| record.id) else {
            surface.send_configure();
            return;
        };
        // P3: the client's requested output is real now — a window
        // fullscreens on the output it names, or the one it is on.
        // The named output resolves through the outputs the
        // compositor owns; an unknown one (a stale resource) falls
        // back to the window's output.
        let target =
            output.and_then(|wl| self.outputs.iter().find(|output| output.owns(&wl)).cloned());
        self.manager_set_fullscreen_on(id, true, target);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        let Some(id) = self.registry.for_toplevel(&surface).map(|record| record.id) else {
            surface.send_configure();
            return;
        };
        self.manager_set_fullscreen(id, false);
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        if let Err(err) = self
            .popup_manager
            .track_popup(PopupKind::Xdg(surface.clone()))
        {
            marker!("POPUP TRACK FAILED error={err:?}");
            return;
        }
        // Gap fill 3: the positioner's geometry, constrained to
        // the output union — a popup anchored near an edge is
        // pulled back on-screen instead of hanging off it.
        let geometry = self.constrain_popup(&surface, &positioner);
        surface.with_pending_state(|state| {
            state.geometry = geometry;
            state.positioner = positioner;
        });
        if let Err(err) = surface.send_configure() {
            marker!("POPUP CONFIGURE FAILED error={err:?}");
        }
        self.needs_redraw = true;
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        self.popup_manager.cleanup();
        self.needs_redraw = true;
    }

    fn grab(&mut self, surface: PopupSurface, _seat: WlSeat, serial: Serial) {
        // Stage 2 has exactly one seat, so the grab always targets it.
        // The grab root is the popup's parent toplevel surface.
        //
        // While locked, no popup grab may start: a grab would route
        // pointer events to the popup's toplevel behind the lock
        // surface (see `session_lock.rs`).
        if self.is_locked() {
            marker!("POPUP GRAB IGNORED locked");
            return;
        }
        let Some(root) = surface.get_parent_surface() else {
            return;
        };
        let seat = self.seat.clone();
        if let Err(err) =
            self.popup_manager
                .grab_popup(root, PopupKind::Xdg(surface), &seat, serial)
        {
            marker!("POPUP GRAB FAILED error={err:?}");
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        // Gap fill 3: a real reposition. The new positioner's
        // geometry (constrained to the output union, like
        // `new_popup`) becomes the pending state and
        // `send_repositioned` confirms it with the client's token
        // — the configure + `repositioned` pair the protocol
        // requires before the new position takes effect. Before
        // this the request was silently dropped and the popup
        // stayed where it first landed.
        let geometry = self.constrain_popup(&surface, &positioner);
        surface.with_pending_state(|state| {
            state.geometry = geometry;
            state.positioner = positioner;
        });
        surface.send_repositioned(token);
        marker!(
            "POPUP REPOSITIONED x={} y={} w={} h={}",
            geometry.loc.x,
            geometry.loc.y,
            geometry.size.w,
            geometry.size.h
        );
        self.needs_redraw = true;
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        self.note_metadata_changed(&surface);
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        self.note_metadata_changed(&surface);
    }
}

impl GenesisState {
    /// A toplevel's app id or title changed after creation. Refresh the
    /// registry record (the main loop's reconciliation also does this; the
    /// handler path makes the update immediate).
    fn note_metadata_changed(&mut self, surface: &ToplevelSurface) {
        let Some(record) = self.registry.for_toplevel(surface) else {
            return;
        };
        let id = record.id;
        let wl_surface = surface.wl_surface().clone();
        let (app_id, title) = with_states(&wl_surface, |states| {
            let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else {
                return (String::new(), String::new());
            };
            let attributes = data.lock().unwrap();
            (
                attributes.app_id.clone().unwrap_or_default(),
                attributes.title.clone().unwrap_or_default(),
            )
        });
        let Some(record) = self.registry.get_mut(id) else {
            return;
        };
        let changed = record.app_id != app_id || record.title != title;
        record.app_id = app_id;
        record.title = title;
        if changed {
            let record = self.registry.get(id).unwrap();
            marker!(
                "SURFACE METADATA id={id} app_id={} title={}",
                if record.app_id.is_empty() {
                    "(none)"
                } else {
                    &record.app_id
                },
                if record.title.is_empty() {
                    "(none)"
                } else {
                    &record.title
                }
            );
        }
    }
}

/// Clamp a popup geometry (parent-relative) so the popup sits
/// inside the output union (global), given the parent's global
/// location. A popup larger than the union pins to the union's
/// top-left. Pure, so the constraint is unit-testable without a
/// client.
pub fn constrain_popup_geometry(
    geometry: Rectangle<i32, Logical>,
    parent_location: Point<i32, Logical>,
    union: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let global: Point<i32, Logical> = Point::from((
        parent_location.x + geometry.loc.x,
        parent_location.y + geometry.loc.y,
    ));
    let max_x = (union.loc.x + union.size.w - geometry.size.w).max(union.loc.x);
    let max_y = (union.loc.y + union.size.h - geometry.size.h).max(union.loc.y);
    let clamped: Point<i32, Logical> = Point::from((
        global.x.clamp(union.loc.x, max_x),
        global.y.clamp(union.loc.y, max_y),
    ));
    Rectangle::new(
        Point::from((clamped.x - parent_location.x, clamped.y - parent_location.y)),
        geometry.size,
    )
}

impl GenesisState {
    /// The constrained geometry for a popup under `positioner`:
    /// the positioner's own geometry, pulled inside the output
    /// union. The parent location comes from the registry window
    /// owning the parent surface; an unknown parent (a layer
    /// popup) constrains against the union origin.
    fn constrain_popup(
        &self,
        surface: &PopupSurface,
        positioner: &PositionerState,
    ) -> Rectangle<i32, Logical> {
        let geometry = positioner.get_geometry();
        let parent_location = surface
            .get_parent_surface()
            .and_then(|parent| {
                self.registry
                    .records()
                    .iter()
                    .find(|record| record.wl_surface() == &parent)
                    .and_then(|record| self.space.element_location(&record.window))
            })
            .unwrap_or(Point::from((0, 0)));
        constrain_popup_geometry(geometry, parent_location, self.union_rect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    #[test]
    fn popup_inside_union_is_unchanged() {
        let geometry = rect(10, 20, 200, 100);
        assert_eq!(
            constrain_popup_geometry(geometry, Point::from((100, 100)), rect(0, 0, 1280, 800)),
            geometry
        );
    }

    #[test]
    fn popup_past_right_and_bottom_edges_pulls_back() {
        // Parent at (1100, 700), popup 200x100 at parent-relative
        // (50, 50): global (1150, 750) hangs off the 1280x800
        // union; it pulls back to global (1080, 700).
        let clamped = constrain_popup_geometry(
            rect(50, 50, 200, 100),
            Point::from((1100, 700)),
            rect(0, 0, 1280, 800),
        );
        assert_eq!(clamped, rect(-20, 0, 200, 100));
    }

    #[test]
    fn popup_larger_than_union_pins_to_origin() {
        let clamped = constrain_popup_geometry(
            rect(30, 30, 2000, 1000),
            Point::from((0, 0)),
            rect(0, 0, 1280, 800),
        );
        assert_eq!(clamped, rect(0, 0, 2000, 1000));
    }
}
