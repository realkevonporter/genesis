// SPDX-License-Identifier: GPL-3.0-or-later
//! `xdg-decoration` — the developer window-header opt-out.
//!
//! Genesis advertises `zxdg_decoration_manager_v1`. The default for
//! every toplevel is server-side decoration: Genesis draws the 40px
//! title bar with traffic lights, icon, and title (see `frame.rs`),
//! exactly as before this protocol existed. A client that draws its
//! own header inside its content — manifest `window.header: false`,
//! e.g. Falcon/PWAs drawing traffic lights in their toolbar —
//! requests client-side mode, and Genesis then draws no title bar
//! for that window: the frame is the 1px border ring only (plus
//! shadow and rounded corners), the top inset drops from 41 to 1,
//! and the content fills the window. `unset_mode` (or destroying the
//! decoration object and re-requesting) returns to the server-side
//! default.
//!
//! Geometry on a mode change. The window's FRAME origin never moves
//! — the user sees the same window outline, with the header
//! appearing/disappearing inside it:
//!
//! * Floating: the surface shifts by the top-inset delta (up 40
//!   going client-side, down 40 coming back), content size
//!   unchanged. The shift is clamped so the content top never goes
//!   above the output union (a window dragged with its title bar
//!   off-screen keeps its content at the top edge instead of
//!   pushing its own toolbar off-screen).
//! * Maximized / snapped / tiled: the frame rect is fixed (work
//!   area / snap rect / grid cell), so the content is reconfigured
//!   to the new mode's content size — maximized content grows by
//!   exactly the 40px title bar going client-side — and the surface
//!   moves to the frame origin + the new insets.
//! * Fullscreen: no frame either way; only the mode configure.
//! * Minimized / hidden-workspace: nothing maps; the saved restore
//!   locations shift by the inset delta (see
//!   `manager_shift_saved_locations`) and the expanded/snapped
//!   configure size still updates, so the window reappears in the
//!   new mode at the same frame origin.
//!
//! Input follows from the geometry: `frame_zone_for_rect` has no
//! title-bar/button zone in client-side mode, so clicks on the
//! client's toolbar reach the client; the 8px resize edges/corners
//! work on every side in both modes (the top edge band extends 7px
//! into the content, exactly as the side/bottom bands already did).
//! Moving a headerless window is the client's job (`xdg_toplevel`
//! move request from its toolbar drag), which Genesis already
//! honours (see `xdg_shell.rs`).

use smithay::{
    reexports::wayland_protocols::xdg::{
        decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as ProtocolMode,
        shell::server::xdg_toplevel::State as ToplevelState,
    },
    utils::{Logical, Point},
    wayland::shell::xdg::{decoration::XdgDecorationHandler, ToplevelSurface},
};

use crate::{
    marker,
    server::{
        frame_top_inset, maximized_content_size, surface_location_for_frame_origin, GenesisState,
    },
    surface_registry::DecorationMode,
    tiling::{snap_frame_rect, SnapZone},
};

impl From<DecorationMode> for ProtocolMode {
    fn from(mode: DecorationMode) -> Self {
        match mode {
            DecorationMode::ServerSide => ProtocolMode::ServerSide,
            DecorationMode::ClientSide => ProtocolMode::ClientSide,
        }
    }
}

impl From<ProtocolMode> for DecorationMode {
    fn from(mode: ProtocolMode) -> Self {
        match mode {
            ProtocolMode::ClientSide => DecorationMode::ClientSide,
            // ServerSide, and any future mode this build does not
            // know: the compositor default.
            _ => DecorationMode::ServerSide,
        }
    }
}

/// What a decoration-mode change does to a window's geometry, from
/// the window's state alone. Pure, so the decision table is
/// unit-testable without a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeChangeGeometry {
    /// Fullscreen: no frame in either mode — configure only.
    ConfigureOnly,
    /// Maximized: reconfigure to the work area minus the new insets.
    Maximized,
    /// Snapped: re-apply the snap frame rect under the new insets.
    Snapped(SnapZone),
    /// Managed by the tiling grid: re-tile (the cell is the frame
    /// rect; the content size follows the new insets).
    Retile,
    /// Floating (or minimized/hidden): shift the surface by the
    /// inset delta, keeping the frame origin and content size.
    Floating,
}

fn mode_change_geometry(
    fullscreen: bool,
    maximized: bool,
    snapped: Option<SnapZone>,
    tiled: bool,
    minimized: bool,
) -> ModeChangeGeometry {
    if fullscreen {
        // Maximized armed underneath fullscreen is not visible; it
        // picks the new mode up when fullscreen exits.
        ModeChangeGeometry::ConfigureOnly
    } else if maximized {
        ModeChangeGeometry::Maximized
    } else if let Some(zone) = snapped {
        ModeChangeGeometry::Snapped(zone)
    } else if tiled && !minimized {
        ModeChangeGeometry::Retile
    } else {
        // A minimized tiled window takes the floating path: its
        // minimized location shifts by the delta (the cell's frame
        // origin is fixed), and unminimizing re-tiles it anyway.
        ModeChangeGeometry::Floating
    }
}

/// A floating window's surface location after a mode change: shifted
/// by the top-inset delta so the frame origin stays put, clamped so
/// the content top never goes above `union_top`. Pure.
fn floating_location_after_mode_change(
    location: Point<i32, Logical>,
    old: DecorationMode,
    new: DecorationMode,
    union_top: i32,
) -> Point<i32, Logical> {
    let delta = frame_top_inset(new) - frame_top_inset(old);
    Point::from((location.x, (location.y + delta).max(union_top)))
}

impl XdgDecorationHandler for GenesisState {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        // The default is server-side: a client that binds the
        // manager but never requests a mode keeps the Genesis title
        // bar. This must be stated explicitly — Smithay's configure
        // defaults an unset decoration mode to client-side.
        self.apply_decoration_mode(&toplevel, DecorationMode::ServerSide);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: ProtocolMode) {
        self.apply_decoration_mode(&toplevel, DecorationMode::from(mode));
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        // No preference: back to the compositor default.
        self.apply_decoration_mode(&toplevel, DecorationMode::ServerSide);
    }
}

impl GenesisState {
    /// Apply a negotiated decoration mode to a toplevel: record it,
    /// fix the geometry (see the module docs), and configure the
    /// client with the mode (Smithay sends the decoration configure
    /// ahead of the xdg configure when the pending mode changed).
    fn apply_decoration_mode(&mut self, toplevel: &ToplevelSurface, mode: DecorationMode) {
        // The pending mode goes on first, so every configure sent
        // below carries it.
        toplevel.with_pending_state(|pending| {
            pending.decoration_mode = Some(ProtocolMode::from(mode));
        });
        let Some((id, window, old)) = self
            .registry
            .for_toplevel(toplevel)
            .map(|record| (record.id, record.window.clone(), record.decoration))
        else {
            // No record (a decoration for a toplevel the registry
            // has not seen — not reachable through the normal
            // get_toplevel flow, which registers synchronously):
            // still answer the negotiation honestly.
            toplevel.send_configure();
            return;
        };
        if old == mode {
            // No geometry change; the configure still goes out so
            // the client learns the mode it is in (the
            // `new_decoration` default answer).
            toplevel.send_configure();
            return;
        }
        if let Some(record) = self.registry.get_mut(id) {
            record.decoration = mode;
        }
        let delta = frame_top_inset(mode) - frame_top_inset(old);
        // Saved restore points are surface locations recorded under
        // the old inset; shift them so their frame origins stay put.
        self.manager_shift_saved_locations(id, delta);
        if let Some(snap) = self.tiling.snaps.get_mut(&id) {
            snap.pre_snap.loc.y += delta;
        }
        if let Some(pre_tile) = self.tiling.pre_tile.get_mut(&id) {
            pre_tile.loc.y += delta;
        }
        // A geometry animation's target was computed under the old
        // insets; the mode change wins instantly.
        self.cancel_animation(id);

        let (fullscreen, maximized) = toplevel.with_pending_state(|pending| {
            (
                pending.states.contains(ToplevelState::Fullscreen),
                pending.states.contains(ToplevelState::Maximized),
            )
        });
        let minimized = self.manager_is_minimized(id);
        let geometry = mode_change_geometry(
            fullscreen,
            maximized,
            self.snap_record(id).map(|snap| snap.zone),
            self.window_is_tiled(id),
            minimized,
        );
        match geometry {
            ModeChangeGeometry::ConfigureOnly => {
                toplevel.send_configure();
            }
            ModeChangeGeometry::Maximized => {
                let output = self.output_for_window(&window);
                let work_area = self.work_area_for(&output);
                let location = surface_location_for_frame_origin(work_area.loc, mode);
                toplevel.with_pending_state(|pending| {
                    pending.size = Some(maximized_content_size(work_area.size, mode));
                });
                toplevel.send_configure();
                if minimized {
                    self.manager_set_minimized_location(id, location);
                } else if self.space.element_location(&window).is_some() {
                    self.space.map_element(window, location, false);
                }
            }
            ModeChangeGeometry::Snapped(zone) => {
                let output = self.output_for_window(&window);
                let frame_rect = snap_frame_rect(zone, self.work_area_for(&output));
                if minimized {
                    // Stays unmapped; the restore location is the
                    // snapped surface location under the new insets.
                    self.manager_set_minimized_location(
                        id,
                        surface_location_for_frame_origin(frame_rect.loc, mode),
                    );
                }
                // Instant (no ease): the header appearing/disappearing
                // is not a move the user dragged. Sends the configure
                // with the new content size + decoration mode; an
                // unmapped window takes the configure only.
                self.apply_window_rect(id, frame_rect, None);
            }
            ModeChangeGeometry::Retile => {
                self.retile_current_workspace();
                // The re-tile may ease (its configures follow) or
                // skip a hidden-workspace window; the decoration
                // configure goes out now either way.
                toplevel.send_configure();
            }
            ModeChangeGeometry::Floating => {
                if let Some(location) = self.space.element_location(&window) {
                    let union_top = self.union_rect().loc.y;
                    let location =
                        floating_location_after_mode_change(location, old, mode, union_top);
                    self.space.map_element(window, location, false);
                }
                toplevel.send_configure();
            }
        }
        marker!("DECORATION id={id} mode={}", mode.as_str());
        self.needs_redraw = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_mode_round_trips() {
        assert_eq!(
            DecorationMode::from(ProtocolMode::ServerSide),
            DecorationMode::ServerSide
        );
        assert_eq!(
            DecorationMode::from(ProtocolMode::ClientSide),
            DecorationMode::ClientSide
        );
        assert_eq!(
            ProtocolMode::from(DecorationMode::ServerSide),
            ProtocolMode::ServerSide
        );
        assert_eq!(
            ProtocolMode::from(DecorationMode::ClientSide),
            ProtocolMode::ClientSide
        );
        // The default is server-side (the Genesis title bar).
        assert_eq!(DecorationMode::default(), DecorationMode::ServerSide);
        assert!(DecorationMode::ServerSide.has_header());
        assert!(!DecorationMode::ClientSide.has_header());
    }

    #[test]
    fn floating_shift_keeps_the_frame_origin() {
        // First cascaded window, server-side: surface (1, 41), frame
        // (0, 0). Going client-side the surface rises to (1, 1) —
        // the content top takes the title bar's place, frame origin
        // unmoved — and coming back restores (1, 41) exactly.
        let loc = Point::from((1, 41));
        let client = floating_location_after_mode_change(
            loc,
            DecorationMode::ServerSide,
            DecorationMode::ClientSide,
            0,
        );
        assert_eq!(client, Point::from((1, 1)));
        assert_eq!(
            floating_location_after_mode_change(
                client,
                DecorationMode::ClientSide,
                DecorationMode::ServerSide,
                0
            ),
            loc
        );
        // A window dragged with its title bar off-screen (surface at
        // the union top) keeps its content at the top going
        // client-side instead of pushing its toolbar off-screen.
        assert_eq!(
            floating_location_after_mode_change(
                Point::from((100, 0)),
                DecorationMode::ServerSide,
                DecorationMode::ClientSide,
                0
            ),
            Point::from((100, 0))
        );
        // Same mode: no shift.
        assert_eq!(
            floating_location_after_mode_change(
                loc,
                DecorationMode::ServerSide,
                DecorationMode::ServerSide,
                0
            ),
            loc
        );
    }

    #[test]
    fn mode_change_geometry_decision_table() {
        use ModeChangeGeometry::*;
        // Fullscreen wins over everything (maximized armed
        // underneath picks the mode up on exit).
        assert_eq!(
            mode_change_geometry(true, true, None, false, false),
            ConfigureOnly
        );
        assert_eq!(
            mode_change_geometry(true, false, Some(SnapZone::Left), true, false),
            ConfigureOnly
        );
        // Maximized next, then snapped, then tiled.
        assert_eq!(
            mode_change_geometry(false, true, Some(SnapZone::Left), true, false),
            Maximized
        );
        assert_eq!(
            mode_change_geometry(false, true, None, false, true),
            Maximized
        );
        assert_eq!(
            mode_change_geometry(false, false, Some(SnapZone::Right), true, false),
            Snapped(SnapZone::Right)
        );
        assert_eq!(
            mode_change_geometry(false, false, Some(SnapZone::Right), false, true),
            Snapped(SnapZone::Right)
        );
        assert_eq!(
            mode_change_geometry(false, false, None, true, false),
            Retile
        );
        // Minimized tiled and plain floating take the shift path.
        assert_eq!(
            mode_change_geometry(false, false, None, true, true),
            Floating
        );
        assert_eq!(
            mode_change_geometry(false, false, None, false, false),
            Floating
        );
        assert_eq!(
            mode_change_geometry(false, false, None, false, true),
            Floating
        );
    }
}
