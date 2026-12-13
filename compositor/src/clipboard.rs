// SPDX-License-Identifier: GPL-3.0-or-later
//! Text clipboard — the `wl_data_device` selection (copy/paste),
//! primary selection (select / middle-click paste), and data
//! control (clipboard-manager access without focus).
//!
//! The compositor advertises `wl_data_device_manager` (Smithay's
//! `selection` module) so one client can set the selection and
//! another can read it: the copy side offers `text/plain` and serves
//! the bytes on request; the paste side receives the offer and reads
//! them. That is the whole clipboard story in v1 — the protocol
//! moves bytes between clients, and the compositor never sees them:
//! the only marker here lists MIME types, never contents, and no
//! clipboard state is ever logged or persisted.
//!
//! Two rules from the protocol shape the wiring:
//!
//! * **Only the focused client may set the selection.** Smithay
//!   enforces it in `set_selection` (the setter must hold keyboard
//!   focus). [`note_keyboard_focus`] is called from
//!   `SeatHandler::focus_changed` so the data-device focus follows
//!   keyboard focus — the selection is offered to the newly focused
//!   client, and a client that just took focus can set it.
//! * **Drag-and-drop is not this module.** `DataDeviceHandler`
//!   requires the DnD grab traits, so they live in `drag.rs` —
//!   the drag policy (icon, highlight, eligibility) is a piece
//!   of its own (Phase C11).

use smithay::{
    delegate_data_control, delegate_data_device, delegate_ext_data_control,
    delegate_primary_selection,
    input::Seat,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Client, Resource},
    wayland::selection::{
        data_device::{set_data_device_focus, DataDeviceHandler, DataDeviceState},
        ext_data_control::{
            DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
        },
        primary_selection::{set_primary_focus, PrimarySelectionHandler, PrimarySelectionState},
        wlr_data_control::{
            DataControlHandler as WlrDataControlHandler, DataControlState as WlrDataControlState,
        },
        SelectionHandler, SelectionSource, SelectionTarget,
    },
};

use crate::{marker, server::GenesisState};

impl SelectionHandler for GenesisState {
    type SelectionUserData = ();

    /// A client set (or cleared) the selection. The marker names
    /// the MIME types only — the bytes themselves never pass
    /// through the compositor, and nothing here may ever log them.
    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        let label = match ty {
            SelectionTarget::Clipboard => "CLIPBOARD SELECTION",
            SelectionTarget::Primary => "PRIMARY SELECTION",
        };
        match source {
            None => marker!("{label} cleared"),
            Some(source) => {
                let mimes = source.mime_types();
                marker!(
                    "{label} mime={}",
                    if mimes.is_empty() {
                        "(none)".to_string()
                    } else {
                        mimes.join(",")
                    }
                );
            }
        }
    }
}

impl DataDeviceHandler for GenesisState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

delegate_data_device!(GenesisState);

/// Primary selection (`zwp_primary_selection_device_manager_v1`):
/// select-to-copy / middle-click paste, the X11 tradition every
/// mature desktop keeps. Same focus rule as the clipboard —
/// only the keyboard-focused client may set it, and the offer
/// follows keyboard focus (`note_keyboard_focus`).
impl PrimarySelectionHandler for GenesisState {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

delegate_primary_selection!(GenesisState);

/// Data control (`zwlr_data_control_manager_v1` +
/// `ext_data_control_manager_v1`): clipboard-manager access —
/// read/set the selection (and primary selection) without
/// holding keyboard focus. This is how clipboard history /
/// sync tools work on every mature desktop. Clients here are
/// same-uid platform processes (the session-lock / IME filter
/// precedent), so the globals are open; contents still never
/// pass through or get logged by the compositor.
impl WlrDataControlHandler for GenesisState {
    fn data_control_state(&self) -> &WlrDataControlState {
        &self.wlr_data_control_state
    }
}

delegate_data_control!(GenesisState);

impl ExtDataControlHandler for GenesisState {
    fn data_control_state(&self) -> &ExtDataControlState {
        &self.ext_data_control_state
    }
}

delegate_ext_data_control!(GenesisState);

/// Route the clipboard (data-device) focus to the client owning the
/// newly keyboard-focused surface, or clear it when keyboard focus
/// is gone. Called from `SeatHandler::focus_changed`: the current
/// selection is offered to the newly focused client (if it has a
/// data device), and only that client may set a new selection.
pub fn note_keyboard_focus(
    state: &GenesisState,
    seat: &Seat<GenesisState>,
    focused: Option<&WlSurface>,
) {
    let client: Option<Client> = focused.and_then(|surface| surface.client());
    set_data_device_focus(&state.dh, seat, client.clone());
    set_primary_focus(&state.dh, seat, client);
}
