// SPDX-License-Identifier: GPL-3.0-or-later
//! `zwlr_foreign_toplevel_manager_v1` (Stage 4) + `ext-foreign-toplevel-list-v1`.
//!
//! The manager global is the one gap Smithay 0.7.0 leaves Genesis (see
//! COMPOSITOR_PLAN.md, "Language: Rust"): Smithay ships
//! `wayland::foreign_toplevel_list` (the list-only
//! `ext-foreign-toplevel-list-v1`) but no
//! `zwlr_foreign_toplevel_manager_v1`. Genesis implements the manager
//! global itself on top of `wayland-server`, using the maintained
//! generated types from `wayland-protocols-wlr`
//! (`foreign_toplevel::v1`, server module). The protocol's role is
//! listing / control / association ONLY — never the embedding:
//! adoption is compositor-internal scene placement, owned by the
//! adoption track, and no manager request can place a surface.
//!
//! What the manager offers (protocol version 3 — v3 adds the
//! `parent` event, sent to v3 handles whenever a toplevel's
//! `xdg_toplevel.set_parent` parent changes, including to null
//! when the parent closes or is unset):
//!
//! * On bind, a `toplevel` event for every currently open toplevel,
//!   each followed by its `title`, `app_id`, `output_enter` (the one
//!   output), `state`, and `done` — and the same events as toplevels
//!   open, close, or change title / app_id / state.
//! * The handle requests, acting on the named toplevel: `activate`,
//!   `close`, `set_minimized` / `unset_minimized`, `set_maximized` /
//!   `unset_maximized`, `set_fullscreen` / `unset_fullscreen`,
//!   `set_rectangle` (a minimize hint only — it is NOT placement).
//!   `stop` ends the manager's stream (`finished` is sent back).
//! * `close` forwards to the compositor's existing close path
//!   ([`GenesisState::close_surface`]); maximize / fullscreen set
//!   the corresponding xdg-toplevel state and send a configure with
//!   a CONTENT size — maximized configures the work-area size minus
//!   the frame insets (the frame stays visible, its top at the
//!   work-area origin), fullscreen configures the full output size
//!   with no frame — and unmaximize / unfullscreen restore the
//!   content size saved on entry (G4). Minimize has NO xdg-toplevel
//!   state — xdg-shell defines none — so it is manager-side
//!   bookkeeping, reported in the `state` array: the window is
//!   unmapped from the scene (it stops rendering and receiving
//!   input) until it is unminimized, and a configure is still sent
//!   so the client knows something changed.
//!
//!   Manager state survives a host remap (G4): when a surface dies
//!   its state (maximized / fullscreen / minimized, the saved
//!   location + size, the minimize hint) is retained under its
//!   Runtime session id, and the new surface the same session opens
//!   restores it — see [`RetainedManagerState`].
//!
//! What it deliberately does NOT do:
//!
//! * No adoption flag in the protocol — there is none. The manager
//!   reports every toplevel (adopted or not) with its app_id / title /
//!   state; the Shell hides adopted surfaces from the window list
//!   because the Runtime tells it the toplevel is adopted, not
//!   because the manager says so.
//! * No direct activation of an adopted surface: a manager `activate`
//!   for an adopted toplevel is IGNORED (marker `MANAGER ACTIVATE
//!   IGNORED ... adopted`). Adopted surfaces are activated only
//!   through their Browser window's focus.
//! * No placement, no move/resize requests — the protocol has none,
//!   and `set_rectangle` is stored as a minimize hint and nothing
//!   more.
//!
//! Adoption interface (resolved at Stage 4 integration): the
//! manager queries the adoption track's real registry —
//! [`GenesisState::is_adopted`] is defined in `adoption.rs` and
//! reads the live adoption records, and
//! [`GenesisState::adopted_browser_window`] (also `adoption.rs`)
//! maps an adopted surface to its Browser window. This module
//! owns no adoption state of its own: the manager's ignored-
//! activation rule (`manager_activate`) and the xdg-activation
//! handler (`server.rs`) both call the same real `is_adopted`.
//! The integrated proof is harness A11 (`tests/adoption-check.sh`):
//! a direct manager activation of a really adopted surface is
//! IGNORED while its Browser window still activates.
//!
//! Wiring: the state lives on [`GenesisState`] as
//! `foreign_toplevel_manager_state` (this module) and
//! `foreign_toplevel_list_state` (Smithay's list state); the delegate
//! macros live in `server.rs`. The per-loop sync
//! ([`GenesisState::sync_foreign_toplevels`]) runs at the end of
//! `reconcile_surfaces`, so announcements lag a toplevel's creation
//! by at most one main-loop iteration.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use smithay::{
    desktop::Window,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState,
        wayland_server::{
            backend::GlobalId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New,
            Resource, Weak,
        },
    },
    utils::{Logical, Point, Rectangle, Size},
    wayland::{
        foreign_toplevel_list::{
            ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
        },
        shell::xdg::ToplevelSurface,
    },
};
use wayland_protocols_wlr::foreign_toplevel::v1::server::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use crate::{
    marker,
    runtime_bridge::SessionId,
    server::{maximized_content_size, surface_location_for_frame_origin, GenesisState},
};

/// The advertised `zwlr_foreign_toplevel_manager_v1` version: 3.
/// v3 adds the `parent` event; Genesis sends it (see
/// `sync_foreign_toplevels`), to v3 handles only — a client that
/// bound v2 never sees an event its version does not define.
pub const MANAGER_VERSION: u32 = 3;

/// Whether a handle may receive the v3 `parent` event.
fn parent_event_allowed(handle_version: u32) -> bool {
    handle_version >= 3
}

/// Global data for the manager global. There is no filter: every
/// client may bind the manager (the Shell is the intended client, and
/// the protocol is listing/control only — adoption itself is
/// privileged and goes over the Runtime socket, not this global).
#[derive(Debug)]
pub struct ForeignToplevelManagerGlobalData;

/// One manager-protocol state value, in the order the XML numbers
/// them (`wlr-foreign-toplevel-management-unstable-v1.xml`, enum
/// `state`: maximized 0, minimized 1, activated 2, fullscreen 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagerStateFlag {
    Maximized,
    Minimized,
    Activated,
    Fullscreen,
}

impl ManagerStateFlag {
    fn value(self) -> u32 {
        match self {
            ManagerStateFlag::Maximized => 0,
            ManagerStateFlag::Minimized => 1,
            ManagerStateFlag::Activated => 2,
            ManagerStateFlag::Fullscreen => 3,
        }
    }

    fn name(self) -> &'static str {
        match self {
            ManagerStateFlag::Maximized => "maximized",
            ManagerStateFlag::Minimized => "minimized",
            ManagerStateFlag::Activated => "activated",
            ManagerStateFlag::Fullscreen => "fullscreen",
        }
    }
}

/// The manager-protocol state of a toplevel: the pending
/// xdg-toplevel states (Maximized / Activated / Fullscreen) plus the
/// manager's own Minimized flag — xdg-shell has NO minimized state,
/// so minimization is manager-side bookkeeping (see
/// `manager_set_minimized`), reported here in the `state` array.
/// The state is read from the pending xdg state — the state the
/// compositor intends, which is what a manager client must see
/// immediately after it requests a change (the acked `current_state`
/// would lag one client roundtrip behind a request the manager itself
/// just made).
///
/// Reading through `with_pending_state` is safe here: when no pending
/// state exists it clones the current state into the pending slot,
/// and `has_pending_changes` compares the two, so a read creates no
/// spurious configure.
fn toplevel_manager_states(toplevel: &ToplevelSurface, minimized: bool) -> Vec<ManagerStateFlag> {
    let mut flags = Vec::new();
    toplevel.with_pending_state(|pending| {
        if pending.states.contains(ToplevelState::Maximized) {
            flags.push(ManagerStateFlag::Maximized);
        }
        if minimized {
            flags.push(ManagerStateFlag::Minimized);
        }
        if pending.states.contains(ToplevelState::Activated) {
            flags.push(ManagerStateFlag::Activated);
        }
        if pending.states.contains(ToplevelState::Fullscreen) {
            flags.push(ManagerStateFlag::Fullscreen);
        }
    });
    flags
}

/// Encode manager state flags as the `state` event's array: one
/// little-endian u32 per flag, in XML enum order.
fn encode_state(flags: &[ManagerStateFlag]) -> Vec<u8> {
    flags
        .iter()
        .flat_map(|flag| flag.value().to_le_bytes())
        .collect()
}

/// Human-readable state for markers, e.g. `activated` or
/// `activated,minimized`, or `(none)`.
fn state_names(flags: &[ManagerStateFlag]) -> String {
    if flags.is_empty() {
        "(none)".to_string()
    } else {
        flags
            .iter()
            .map(|flag| flag.name())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Decode a `state` event array back to flags (for markers). Unknown
/// values are dropped — the array only ever holds values this module
/// encoded.
fn decode_state(bytes: &[u8]) -> Vec<ManagerStateFlag> {
    let (chunks, _remainder) = bytes.as_chunks::<4>();
    chunks
        .iter()
        .filter_map(|chunk| {
            let value = u32::from_le_bytes(*chunk);
            match value {
                0 => Some(ManagerStateFlag::Maximized),
                1 => Some(ManagerStateFlag::Minimized),
                2 => Some(ManagerStateFlag::Activated),
                3 => Some(ManagerStateFlag::Fullscreen),
                _ => None,
            }
        })
        .collect()
}

/// How long a toplevel's manager state is retained after its surface
/// dies, waiting for the same session to reappear with a new surface.
/// A host remap recreates the surface in the same call, so the gap
/// is ~0 loop iterations; 10 s is a generous backstop. Past the TTL
/// the entry is dropped at restore time instead of applied: a real
/// close must not leave state behind that a later process reusing
/// the pid could inherit (the session id is `runtime:<pid>` until
/// the Runtime passes real ids). A tighter prune — dropping the
/// retained state the moment the client's Wayland connection goes
/// away — would need a hook in `drain_client_events` (server.rs),
/// which is outside G4's file list; the TTL is the backstop, not
/// the precise mechanism.
const RETAIN_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Manager state retained across a surface's destruction, keyed by
/// the Runtime session id (see `ForeignToplevelManagerState::
/// retained`). The manager entry itself stays surface-keyed while
/// live — the protocol requires it (handle resources are created
/// per-toplevel with the surface id as data, `closed` is sent
/// per-toplevel, the Smithay list handle is per-toplevel) — so what
/// survives a remap is the state, re-applied to the new surface's
/// fresh entry by `ensure_manager_entry`.
#[derive(Debug, Clone)]
struct RetainedManagerState {
    minimized: bool,
    rectangle: Option<(i32, i32, i32, i32)>,
    saved_location: Option<Point<i32, Logical>>,
    minimized_location: Option<Point<i32, Logical>>,
    /// Window location saved when the window left the scene for a
    /// workspace switch (Phase C6, see `apply_workspace_visibility`),
    /// restored when its workspace becomes current again.
    workspace_location: Option<Point<i32, Logical>>,
    saved_size: Option<Size<i32, Logical>>,
    maximized: bool,
    fullscreen: bool,
    /// Whether the window was always-on-top (Phase C8). Retained
    /// like maximized / fullscreen — unlike urgency, which is
    /// transient — so a remapped always-on-top window stays
    /// always-on-top.
    always_on_top: bool,
    retained_at: Instant,
}

impl RetainedManagerState {
    /// Capture the restorable state of a closing entry. `None` when
    /// there is nothing to restore (windowed, unminimized, no saved
    /// location/size, no rectangle) — a plain window leaves no
    /// retained entry behind. The maximized/fullscreen bits come
    /// from the entry's last-sent `state` array, which every manager
    /// request and every sync keeps current (see
    /// `send_manager_state`); the toplevel itself is already gone
    /// by the time the entry closes, so there is nothing else to
    /// read them from.
    fn capture(entry: &ManagedToplevel) -> Option<Self> {
        let flags = decode_state(&entry.state);
        let maximized = flags.contains(&ManagerStateFlag::Maximized);
        let fullscreen = flags.contains(&ManagerStateFlag::Fullscreen);
        if !entry.minimized
            && !maximized
            && !fullscreen
            && !entry.always_on_top
            && entry.saved_location.is_none()
            && entry.minimized_location.is_none()
            && entry.workspace_location.is_none()
            && entry.saved_size.is_none()
            && entry.rectangle.is_none()
        {
            return None;
        }
        Some(Self {
            minimized: entry.minimized,
            rectangle: entry.rectangle,
            saved_location: entry.saved_location,
            minimized_location: entry.minimized_location,
            workspace_location: entry.workspace_location,
            saved_size: entry.saved_size,
            maximized,
            fullscreen,
            always_on_top: entry.always_on_top,
            retained_at: Instant::now(),
        })
    }
}

/// One toplevel as the manager + list protocols see it.
struct ManagedToplevel {
    /// The compositor-assigned surface id (see `SurfaceRegistry`).
    surface_id: u64,
    /// The Runtime session this toplevel belongs to (see
    /// `SurfaceRecord::session`): the key its manager state is
    /// retained under when the surface dies, so a remapped surface
    /// (same session, new surface id) restores it.
    session: SessionId,
    /// One handle resource per bound manager client. Weak: a client
    /// that destroys its handle (or disconnects) drops out of this
    /// list without any action from the compositor.
    handles: Vec<Weak<ZwlrForeignToplevelHandleV1>>,
    /// The Smithay list handle for this toplevel, if the list state
    /// created one (it always does for a live toplevel).
    list_handle: Option<ForeignToplevelHandle>,
    /// Last title / app_id / state array sent to manager clients.
    title: String,
    app_id: String,
    state: Vec<u8>,
    /// Whether the toplevel is minimized. xdg-shell has no minimized
    /// state, so this is manager-side bookkeeping, reported in the
    /// `state` array (see `toplevel_manager_states`).
    minimized: bool,
    /// The last `set_rectangle` minimize hint, if any. Stored only;
    /// it is NOT placement. `None` also means "removed" (a
    /// width=height=0 rectangle clears it).
    rectangle: Option<(i32, i32, i32, i32)>,
    /// Window location saved when the window was maximized or
    /// fullscreened, restored when both are unset. `None` while
    /// neither is set (or while the window was never moved for them).
    saved_location: Option<Point<i32, Logical>>,
    /// The content size saved alongside `saved_location`: the
    /// committed client size before the window expanded. Restored
    /// as `pending.size` when both Maximized and Fullscreen are
    /// unset — the compositor owns restore sizes now (the host's
    /// saved-size machinery went away with S1; a sizeless configure
    /// would leave the client at expanded geometry). `None` while
    /// neither is set.
    saved_size: Option<Size<i32, Logical>>,
    /// Window location saved when the window was minimized, restored
    /// on unminimize. `None` while not minimized.
    minimized_location: Option<Point<i32, Logical>>,
    /// Window location saved when the window left the scene for a
    /// workspace switch (Phase C6, see `apply_workspace_visibility`),
    /// restored when its workspace becomes current again. `None`
    /// while the window is on the current workspace (or was never
    /// switched away). Unlike `saved_location` this is the location
    /// the window was actually at — including the maximized position
    /// for a maximized window — so it never interferes with the
    /// maximize/fullscreen restore.
    workspace_location: Option<Point<i32, Logical>>,
    /// Whether the window is demanding attention (Phase C5): an
    /// activation token with no user gesture behind it marked this
    /// window instead of stealing focus. NOT part of the manager
    /// `state` array — the protocol's enum has no urgent value — and
    /// NOT retained across a surface's death: urgency is transient,
    /// cleared when the window gains keyboard focus. The Shell reads
    /// it through the bridge `window-status` op.
    urgent: bool,
    /// Whether the window is always-on-top (Phase C8): its space
    /// `z_index` is `ALWAYS_ON_TOP_Z_INDEX` (35) instead of
    /// `RenderZindex::Shell` (30), so it renders above normal
    /// windows and below Top layer surfaces. NOT part of the manager
    /// `state` array — the protocol's enum has no always-on-top
    /// value — and IS retained across a surface's death (see
    /// `RetainedManagerState`): an always-on-top window that is
    /// remapped stays always-on-top. The Shell reads it through the
    /// bridge `window-status` op.
    always_on_top: bool,
    /// The surface id of this toplevel's `set_parent` parent, as
    /// last reported to manager clients (`None` = no parent, or a
    /// parent Genesis has no toplevel record for). The sync
    /// resolves the live parent each round and sends the v3
    /// `parent` event when this changes — including when the
    /// parent closes, which resolves to `None` again.
    parent_id: Option<u64>,
}

/// The manager global's state, owned by [`GenesisState`].
pub struct ForeignToplevelManagerState {
    /// Retained so the global stays advertised while the compositor
    /// runs (dropping it would unadvertise the global).
    #[allow(dead_code)]
    global: GlobalId,
    /// Bound manager resources (one per client that bound the
    /// global). A client that sends `stop` — or disconnects — is
    /// removed here, so it receives no further `toplevel` events.
    managers: Vec<ZwlrForeignToplevelManagerV1>,
    /// One entry per live toplevel.
    toplevels: Vec<ManagedToplevel>,
    /// Manager state retained across a surface's destruction, keyed
    /// by the Runtime session id (see [`RetainedManagerState`]).
    /// A remapped surface (same session, new surface id) takes its
    /// session's entry when its manager entry is created, so
    /// maximized / fullscreen / minimized survive the host
    /// destroying and recreating its surface (`Wayland::remap`).
    retained: HashMap<SessionId, RetainedManagerState>,
}

impl ForeignToplevelManagerState {
    /// Create the manager global on the display.
    pub fn new(dh: &DisplayHandle) -> Self {
        let global = dh.create_global::<GenesisState, ZwlrForeignToplevelManagerV1, _>(
            MANAGER_VERSION,
            ForeignToplevelManagerGlobalData,
        );
        Self {
            global,
            managers: Vec::new(),
            toplevels: Vec::new(),
            retained: HashMap::new(),
        }
    }

    fn entry(&self, surface_id: u64) -> Option<&ManagedToplevel> {
        self.toplevels
            .iter()
            .find(|entry| entry.surface_id == surface_id)
    }

    fn entry_mut(&mut self, surface_id: u64) -> Option<&mut ManagedToplevel> {
        self.toplevels
            .iter_mut()
            .find(|entry| entry.surface_id == surface_id)
    }
}

impl GlobalDispatch<ZwlrForeignToplevelManagerV1, ForeignToplevelManagerGlobalData, GenesisState>
    for ForeignToplevelManagerState
{
    fn bind(
        state: &mut GenesisState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _global_data: &ForeignToplevelManagerGlobalData,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        state.manager_bind(resource, data_init);
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, (), GenesisState> for ForeignToplevelManagerState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        match request {
            zwlr_foreign_toplevel_manager_v1::Request::Stop => {
                state.manager_stop(resource);
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwlrForeignToplevelManagerV1,
        _data: &(),
    ) {
        state
            .foreign_toplevel_manager_state
            .managers
            .retain(|manager| manager != resource);
        marker!("MANAGER UNBOUND");
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, u64, GenesisState> for ForeignToplevelManagerState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        _resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        data: &u64,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let surface_id = *data;
        match request {
            zwlr_foreign_toplevel_handle_v1::Request::SetMaximized => {
                state.manager_set_maximized(surface_id, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMaximized => {
                state.manager_set_maximized(surface_id, false);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetMinimized => {
                state.manager_set_minimized(surface_id, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMinimized => {
                state.manager_set_minimized(surface_id, false);
            }
            zwlr_foreign_toplevel_handle_v1::Request::Activate { .. } => {
                state.manager_activate(surface_id);
            }
            zwlr_foreign_toplevel_handle_v1::Request::Close => {
                state.manager_close(surface_id);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetRectangle {
                x,
                y,
                width,
                height,
                ..
            } => {
                state.manager_set_rectangle(surface_id, x, y, width, height);
            }
            zwlr_foreign_toplevel_handle_v1::Request::Destroy => {}
            zwlr_foreign_toplevel_handle_v1::Request::SetFullscreen { .. } => {
                state.manager_set_fullscreen(surface_id, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetFullscreen => {
                state.manager_set_fullscreen(surface_id, false);
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwlrForeignToplevelHandleV1,
        _data: &u64,
    ) {
        // Prune the dead handle from its entry so later event sends
        // do not keep a stale weak around. The entry itself stays
        // until the toplevel closes.
        for entry in &mut state.foreign_toplevel_manager_state.toplevels {
            entry.handles.retain(|weak| {
                weak.upgrade()
                    .map(|handle| &handle != resource)
                    .unwrap_or(false)
            });
        }
    }
}

impl ForeignToplevelListHandler for GenesisState {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list_state
    }
}

impl GenesisState {
    /// The manager-protocol state array for a toplevel, from its
    /// pending xdg-toplevel state plus the manager's own minimized
    /// flag (see `toplevel_manager_states`).
    fn state_array_for(toplevel: &ToplevelSurface, minimized: bool) -> Vec<u8> {
        encode_state(&toplevel_manager_states(toplevel, minimized))
    }

    /// Whether the toplevel is minimized, from its manager entry
    /// (false when there is no entry yet — e.g. before the first
    /// sync created one).
    fn is_minimized(&self, surface_id: u64) -> bool {
        self.foreign_toplevel_manager_state
            .entry(surface_id)
            .map(|entry| entry.minimized)
            .unwrap_or(false)
    }

    /// Whether the toplevel is minimized, for the programmatic
    /// window ops (Phase C5 — see `window_ops.rs`). Same answer as
    /// `is_minimized`; the `manager_is_*` name matches
    /// `manager_is_maximized` / `manager_is_fullscreen`.
    pub(crate) fn manager_is_minimized(&self, surface_id: u64) -> bool {
        self.is_minimized(surface_id)
    }

    /// Whether the toplevel is demanding attention (Phase C5), from
    /// its manager entry (false when there is no entry yet).
    pub(crate) fn manager_is_urgent(&self, surface_id: u64) -> bool {
        self.foreign_toplevel_manager_state
            .entry(surface_id)
            .map(|entry| entry.urgent)
            .unwrap_or(false)
    }

    /// Mark a toplevel as demanding attention (Phase C5). Creates
    /// the manager entry first when there is none yet, so the flag
    /// cannot be lost to the sync. A no-op change emits no marker.
    ///
    /// Only ever called to MARK (urgent = true): clearing must go
    /// through `manager_clear_urgent` instead. Clearing creates the
    /// entry too, and an entry created early — e.g. by the focus
    /// funnel when a remapped surface gains focus before its old
    /// surface has died — makes `ensure_manager_entry` return early
    /// and swallows the G4 retained-state restore (the retained
    /// state does not exist yet at that point, and is never
    /// re-taken once the entry exists).
    pub(crate) fn manager_set_urgent(&mut self, surface_id: u64, urgent: bool) {
        debug_assert!(urgent, "clear urgency via manager_clear_urgent, not here");
        self.ensure_entry_for_record(surface_id);
        let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) else {
            return;
        };
        if entry.urgent == urgent {
            return;
        }
        entry.urgent = urgent;
        let session = entry.session.clone();
        marker!("WINDOW URGENT session={session} surface={surface_id}");
    }

    /// Clear demand-attention on a toplevel (Phase C5). Deliberately
    /// does NOT create the manager entry when there is none yet: a
    /// fresh entry defaults to not-urgent, so there is nothing to
    /// clear, and creating one here would swallow a G4
    /// retained-state restore (see `manager_set_urgent`).
    pub(crate) fn manager_clear_urgent(&mut self, surface_id: u64) {
        let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) else {
            return;
        };
        if !entry.urgent {
            return;
        }
        entry.urgent = false;
        let session = entry.session.clone();
        marker!("WINDOW URGENT CLEARED session={session} surface={surface_id}");
    }

    /// Whether the toplevel is always-on-top (Phase C8), from its
    /// manager entry (false when there is no entry yet).
    pub(crate) fn manager_is_always_on_top(&self, surface_id: u64) -> bool {
        self.foreign_toplevel_manager_state
            .entry(surface_id)
            .map(|entry| entry.always_on_top)
            .unwrap_or(false)
    }

    /// Set / clear always-on-top on a toplevel (Phase C8). Creates
    /// the manager entry first when there is none yet, so the flag
    /// cannot be lost to the sync (same as `manager_set_urgent`).
    /// Applies the layer at once: the window's space `z_index`
    /// becomes `ALWAYS_ON_TOP_Z_INDEX` (35) or back to
    /// `RenderZindex::Shell` (30), and the space is re-sorted with
    /// a no-activation raise — `raise_element(window, false)` never
    /// flips the Activated state; only the user's own raise
    /// activates. A no-op change emits no marker. `raise_element`
    /// is a no-op for an unmapped window, so a minimized window can
    /// be flagged and returns to the top on restore. There is no
    /// separate clear function: the only caller is the bridge op,
    /// an explicit user action on a live window (unlike urgency,
    /// nothing on the focus path clears it — so the C5
    /// `clear_urgent` no-create lesson does not apply).
    pub(crate) fn manager_set_always_on_top(&mut self, surface_id: u64, always_on_top: bool) {
        self.ensure_entry_for_record(surface_id);
        let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) else {
            return;
        };
        if entry.always_on_top == always_on_top {
            return;
        }
        entry.always_on_top = always_on_top;
        let window = match self.registry.get(surface_id) {
            Some(record) => record.window.clone(),
            None => return,
        };
        window.override_z_index(crate::always_on_top::z_index_for(always_on_top));
        self.space.raise_element(&window, false);
        marker!("WINDOW ALWAYS-ON-TOP id={surface_id} always_on_top={always_on_top}");
    }

    /// The last known location of a toplevel that is not currently
    /// mapped (Phase C5, for `window-status`): the location saved on
    /// minimize, else the location saved on maximize/fullscreen,
    /// else `None`. A mapped window reports its live location
    /// instead — see `window_ops.rs`.
    pub(crate) fn manager_saved_location(&self, surface_id: u64) -> Option<Point<i32, Logical>> {
        self.foreign_toplevel_manager_state
            .entry(surface_id)
            .and_then(|entry| entry.minimized_location.or(entry.saved_location))
    }

    /// The saved restore rect (location + content size) for a
    /// window that entered an expanded state, peeked — the takes
    /// happen at the animation's completion or in the instant path
    /// (see `animation.rs` `expanded_geometry`). `None` when
    /// nothing was saved (the window never entered an expanded
    /// state).
    pub(crate) fn manager_saved_rect(&self, surface_id: u64) -> Option<Rectangle<i32, Logical>> {
        let entry = self.foreign_toplevel_manager_state.entry(surface_id)?;
        let location = entry.saved_location?;
        let size = entry.saved_size?;
        Some(Rectangle::new(location, size))
    }

    /// Consume the saved restore values (location + size) for a
    /// window leaving its last expanded state. Called by a geometry
    /// animation's completion — the instant path takes them at the
    /// op instead (see `manager_set_maximized` /
    /// `manager_set_fullscreen_on`).
    pub(crate) fn manager_take_saved(&mut self, surface_id: u64) {
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            entry.saved_location.take();
            entry.saved_size.take();
        }
    }

    /// Save a window's location + content size as its expanded-state
    /// restore point (see `animation.rs` `save_expanded_state`).
    /// A second save is a no-op — the first restore point wins, so
    /// a re-maximize mid-unmaximize keeps the original windowed
    /// geometry.
    pub(crate) fn manager_save_expanded(
        &mut self,
        surface_id: u64,
        location: Option<Point<i32, Logical>>,
        size: Size<i32, Logical>,
    ) {
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            if entry.saved_location.is_none() {
                entry.saved_location = location;
            }
            if entry.saved_size.is_none() {
                entry.saved_size = Some(size);
            }
        }
    }

    /// Save the location a toplevel is leaving the scene from for a
    /// workspace switch (Phase C6): `apply_workspace_visibility`
    /// records it before the unmap, and takes it back on the remap,
    /// so a window returns to exactly where it was instead of the
    /// (0, 0) fallback. Creates the manager entry when there is none
    /// yet — the entry is the save slot.
    pub(crate) fn manager_save_workspace_location(
        &mut self,
        surface_id: u64,
        location: Point<i32, Logical>,
    ) {
        self.ensure_entry_for_record(surface_id);
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            entry.workspace_location = Some(location);
        }
    }

    /// Retarget a minimized window's restore location (persistent
    /// tiling: un-snapping or toggling tiling off while minimized
    /// moves where the window will reappear, without unmapping
    /// anything now).
    pub(crate) fn manager_set_minimized_location(
        &mut self,
        surface_id: u64,
        location: Point<i32, Logical>,
    ) {
        self.ensure_entry_for_record(surface_id);
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            entry.minimized_location = Some(location);
        }
    }

    /// Shift every saved restore location for a window by `delta_y`
    /// (a decoration-mode change, see `decoration.rs`): the saved
    /// locations are SURFACE locations recorded under the old mode's
    /// top inset, and the frame origin they restore to must not move
    /// when the inset changes — so each one moves by the inset
    /// delta, exactly as the live window does. A window with no
    /// manager entry has nothing saved.
    pub(crate) fn manager_shift_saved_locations(&mut self, surface_id: u64, delta_y: i32) {
        if delta_y == 0 {
            return;
        }
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            for location in [
                &mut entry.saved_location,
                &mut entry.minimized_location,
                &mut entry.workspace_location,
            ] {
                if let Some(point) = location.as_mut() {
                    point.y += delta_y;
                }
            }
        }
    }

    /// Take the location saved by `manager_save_workspace_location`
    /// (Phase C6): the workspace remap consumes it, so a later
    /// unminimize / unmaximize cannot mistake it for its own saved
    /// location.
    pub(crate) fn manager_take_workspace_location(
        &mut self,
        surface_id: u64,
    ) -> Option<Point<i32, Logical>> {
        self.foreign_toplevel_manager_state
            .entry_mut(surface_id)
            .and_then(|entry| entry.workspace_location.take())
    }

    /// Drop a toplevel's manager entry WITHOUT retaining its state
    /// (Phase C5, force-kill teardown): unlike
    /// `close_manager_entry`, a force-killed client must not
    /// resurrect maximized / minimized state if its session id is
    /// ever reused, so no retained entry is captured and any
    /// retained state the session already holds is dropped too.
    /// Manager clients still see `closed` — the toplevel is gone.
    pub(crate) fn manager_drop_entry(&mut self, surface_id: u64) {
        let Some(entry) = self
            .foreign_toplevel_manager_state
            .toplevels
            .iter()
            .position(|entry| entry.surface_id == surface_id)
            .map(|index| self.foreign_toplevel_manager_state.toplevels.remove(index))
        else {
            return;
        };
        self.foreign_toplevel_manager_state
            .retained
            .remove(&entry.session);
        for weak in &entry.handles {
            if let Ok(handle) = weak.upgrade() {
                handle.closed();
            }
        }
        if let Some(list_handle) = entry.list_handle {
            list_handle.send_closed();
        }
        marker!("MANAGER TOPLEVEL DROPPED id={surface_id}");
    }

    /// Make sure a manager entry exists for a live toplevel. A
    /// manager request can arrive in the same dispatch round as the
    /// toplevel's creation, before the sync has created the entry —
    /// a request that mutates entry state must not silently lose
    /// the mutation when the sync later creates a fresh entry.
    fn ensure_entry_for_record(&mut self, surface_id: u64) {
        let Some((session, app_id, title, state_bytes)) =
            self.registry.get(surface_id).map(|record| {
                (
                    record.session.clone(),
                    record.app_id.clone(),
                    record.title.clone(),
                    Self::state_array_for(&record.toplevel, false),
                )
            })
        else {
            return;
        };
        self.ensure_manager_entry(surface_id, &session, &app_id, &title, &state_bytes);
    }

    /// Live manager-handle resources for a toplevel (dead weaks
    /// dropped). Collected first so the caller can act on the
    /// compositor state and then send events without holding a
    /// borrow on the manager state.
    fn manager_handles(&self, surface_id: u64) -> Vec<ZwlrForeignToplevelHandleV1> {
        self.foreign_toplevel_manager_state
            .entry(surface_id)
            .map(|entry| {
                entry
                    .handles
                    .iter()
                    .filter_map(|weak| weak.upgrade().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Send the toplevel's current `state` + `done` to every manager
    /// client holding a handle for it, and record what was sent.
    /// Called after a manager request changes the state, and by the
    /// sync when the state changed.
    fn send_manager_state(&mut self, surface_id: u64) {
        let Some(record) = self.registry.get(surface_id) else {
            return;
        };
        let toplevel = record.toplevel.clone();
        let minimized = self.is_minimized(surface_id);
        let state_bytes = Self::state_array_for(&toplevel, minimized);
        let flags = toplevel_manager_states(&toplevel, minimized);
        let handles = self.manager_handles(surface_id);
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            entry.state = state_bytes.clone();
        }
        for handle in &handles {
            handle.state(state_bytes.clone());
            handle.done();
        }
        if !handles.is_empty() {
            marker!(
                "MANAGER STATE id={surface_id} state={}",
                state_names(&flags)
            );
        }
    }

    /// The surface id of a toplevel's `set_parent` parent, resolved
    /// through the registry. `None` when the toplevel has no
    /// parent, is its own parent (a client error Genesis reports
    /// as no parent rather than a self-loop), or the parent is not
    /// a live toplevel Genesis knows (closed, or never registered).
    fn parent_surface_id(&self, surface_id: u64) -> Option<u64> {
        let parent_surface = self.registry.get(surface_id)?.toplevel.parent()?;
        let parent_id = self
            .registry
            .records()
            .iter()
            .find(|record| record.wl_surface() == &parent_surface)
            .map(|record| record.id)?;
        (parent_id != surface_id).then_some(parent_id)
    }

    /// The parent toplevel's handle *for the same manager client*
    /// as `child_handle`: the `parent` event names a handle
    /// resource, and a handle belonging to another client would be
    /// a protocol error on the wire. `None` when the parent has no
    /// handle for this client yet (announced later — the sync
    /// re-sends `parent` once it does, because the resolved parent
    /// id is already recorded and the handle appearing is not a
    /// parent change... so announce order matters: parents are
    /// announced before children in `manager_bind`'s registry
    /// order in practice, and a child announced first gets its
    /// parent event from the next sync's handle check below).
    fn parent_handle_for(
        &self,
        child_handle: &ZwlrForeignToplevelHandleV1,
        parent_id: u64,
    ) -> Option<ZwlrForeignToplevelHandleV1> {
        let client_id = child_handle.client()?.id();
        self.manager_handles(parent_id)
            .into_iter()
            .find(|handle| handle.client().map(|client| client.id()) == Some(client_id.clone()))
    }

    /// Send the v3 `parent` event for one toplevel to every v3
    /// manager handle holding it, resolving the parent handle per
    /// client. Returns true when at least one handle was sent the
    /// event with a resolvable parent (or a null parent, which
    /// always resolves).
    fn send_parent_event(&self, surface_id: u64, parent_id: Option<u64>) -> bool {
        let mut delivered = parent_id.is_none();
        for handle in self.manager_handles(surface_id) {
            if !parent_event_allowed(handle.version()) {
                continue;
            }
            match parent_id {
                Some(parent_id) => match self.parent_handle_for(&handle, parent_id) {
                    Some(parent_handle) => {
                        handle.parent(Some(&parent_handle));
                        delivered = true;
                    }
                    // The parent exists but this client has no
                    // handle for it yet: sending null would lie.
                    // Skip; the sync retries next round.
                    None => continue,
                },
                None => handle.parent(None),
            }
        }
        delivered
    }

    /// A client bound the manager global: register it, then send it
    /// a `toplevel` event (with title / app_id / output_enter /
    /// state / done) for every currently open toplevel.
    fn manager_bind(
        &mut self,
        resource: New<ZwlrForeignToplevelManagerV1>,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());
        self.foreign_toplevel_manager_state
            .managers
            .push(manager.clone());
        // Snapshot the live toplevels first: ensuring entries below
        // borrows the manager state, and the snapshot must not hold
        // a registry borrow across it.
        let live: Vec<(u64, SessionId, String, String, Vec<u8>)> = self
            .registry
            .records()
            .iter()
            .map(|record| {
                (
                    record.id,
                    record.session.clone(),
                    record.app_id.clone(),
                    record.title.clone(),
                    Self::state_array_for(&record.toplevel, self.is_minimized(record.id)),
                )
            })
            .collect();
        for (id, session, app_id, title, state_bytes) in &live {
            let created = self.ensure_manager_entry(*id, session, app_id, title, state_bytes);
            if !created {
                // The entry pre-dates this manager: this manager has
                // not seen the toplevel yet, so announce it to this
                // manager alone.
                self.announce_to_manager(&manager, *id, app_id, title, state_bytes);
            }
        }
        marker!("MANAGER BOUND toplevels={}", live.len());
    }

    /// A manager client sent `stop`: drop it from the list (no
    /// further `toplevel` events) and send `finished`.
    fn manager_stop(&mut self, manager: &ZwlrForeignToplevelManagerV1) {
        self.foreign_toplevel_manager_state
            .managers
            .retain(|bound| bound != manager);
        manager.finished();
        marker!("MANAGER STOPPED");
    }

    /// Create the manager + list entry for a toplevel if it does not
    /// exist yet, announcing it to every bound manager. Returns
    /// whether the entry was created (false = it already existed).
    ///
    /// G4: a remapped surface restores the manager state its session
    /// retained when the old surface died (same session, new surface
    /// id — see `restore_retained_manager_state`). The restore runs
    /// before the announcement, so the first `state` event the
    /// manager clients see already carries the restored states.
    fn ensure_manager_entry(
        &mut self,
        surface_id: u64,
        session: &SessionId,
        app_id: &str,
        title: &str,
        state_bytes: &[u8],
    ) -> bool {
        if self
            .foreign_toplevel_manager_state
            .entry(surface_id)
            .is_some()
        {
            return false;
        }
        // Take any retained state for this session: taking removes
        // it, so the restore runs exactly once. A retained entry
        // past its TTL is dropped instead of applied (see
        // `RETAIN_TTL`).
        let retained = match self.foreign_toplevel_manager_state.retained.remove(session) {
            Some(retained) if retained.retained_at.elapsed() <= RETAIN_TTL => Some(retained),
            Some(_) => {
                marker!("MANAGER RETAINED STALE session={session} dropped");
                None
            }
            None => None,
        };
        let list_handle = self
            .foreign_toplevel_list_state
            .new_toplevel::<Self>(title.to_string(), app_id.to_string());
        let (
            minimized,
            rectangle,
            saved_location,
            saved_size,
            minimized_location,
            workspace_location,
            always_on_top,
        ) = match &retained {
            Some(retained) => (
                retained.minimized,
                retained.rectangle,
                retained.saved_location,
                retained.saved_size,
                retained.minimized_location,
                retained.workspace_location,
                retained.always_on_top,
            ),
            None => (false, None, None, None, None, None, false),
        };
        self.foreign_toplevel_manager_state
            .toplevels
            .push(ManagedToplevel {
                surface_id,
                session: session.clone(),
                handles: Vec::new(),
                list_handle: Some(list_handle),
                title: title.to_string(),
                app_id: app_id.to_string(),
                state: state_bytes.to_vec(),
                minimized,
                rectangle,
                saved_location,
                saved_size,
                minimized_location,
                workspace_location,
                urgent: false,
                always_on_top,
                parent_id: None,
            });
        let mut announced_state = state_bytes.to_vec();
        if let Some(retained) = retained {
            self.restore_retained_manager_state(surface_id, retained);
            // The restore re-applied the xdg states, so the
            // announced state is recomputed from the toplevel
            // (the bytes the caller computed predate the restore).
            if let Some(record) = self.registry.get(surface_id) {
                announced_state =
                    Self::state_array_for(&record.toplevel, self.is_minimized(surface_id));
                if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
                    entry.state = announced_state.clone();
                }
            }
        }
        self.announce_to_managers(surface_id, app_id, title, &announced_state);
        marker!("MANAGER TOPLEVEL id={surface_id} app_id={app_id} title={title}");
        true
    }

    /// G4: re-apply a session's retained manager state to its new
    /// surface. Called from `ensure_manager_entry`, before the new
    /// toplevel is announced — the caller recomputes the announced
    /// state bytes after this returns, so the first `state` event
    /// the manager clients see already carries the restored states.
    /// The configure-size rules mirror the manager setters (see
    /// `manager_set_maximized` / `manager_set_fullscreen`):
    /// fullscreen wins over maximized (armed underneath), maximized
    /// configures the content size, and a windowed restore sends a
    /// sizeless configure — the client keeps the size it committed
    /// for the new surface, and the saved size applies on the later
    /// unmaximize / unfullscreen.
    fn restore_retained_manager_state(&mut self, surface_id: u64, retained: RetainedManagerState) {
        let Some((window, toplevel)) = self
            .registry
            .get(surface_id)
            .map(|record| (record.window.clone(), record.toplevel.clone()))
        else {
            return;
        };
        // Phase C8: the new surface inherits the old window's layer
        // — the z_index lives on the `Window`, and this is a new one.
        // The window is already mapped by `place_window` at this
        // point (or unmapped below, for a minimized restore — the
        // stored z_index still sorts correctly on the later remap),
        // so the re-sort raise lands it in the always-on-top band
        // at once. `activate=false`: the restore must not flip the
        // Activated state.
        if retained.always_on_top {
            window.override_z_index(crate::always_on_top::ALWAYS_ON_TOP_Z_INDEX);
            self.space.raise_element(&window, false);
        }
        let maximized = retained.maximized;
        let fullscreen = retained.fullscreen;
        let minimized = retained.minimized;
        // P3 (extend): the expanded geometry comes from the output
        // the window is on — the primary here, since `place_window`
        // just put it there.
        let output = self.output_for_window(&window);
        toplevel.with_pending_state(|pending| {
            if maximized {
                pending.states.set(ToplevelState::Maximized);
            }
            if fullscreen {
                pending.states.set(ToplevelState::Fullscreen);
            }
            pending.size = if fullscreen {
                Some(self.output_logical_size(&output))
            } else if maximized {
                Some(maximized_content_size(
                    self.work_area_for(&output).size,
                    self.decoration_for_id(surface_id),
                ))
            } else {
                None
            };
        });
        toplevel.send_configure();
        if minimized {
            // Minimized: the new window stays unmapped — its saved
            // location is already on the entry, for the later
            // unminimize. The expanded placement below must not
            // re-map it. And like a direct minimize (see
            // `manager_set_minimized`), keyboard focus moves to the
            // topmost remaining window when the new surface holds
            // it — a minimized window cannot be the focused window.
            self.space.unmap_elem(&window);
            if self.keyboard_focus_id == Some(surface_id) {
                self.keyboard_focus_id = None;
                let topmost = self.space.elements().next_back().cloned();
                self.set_keyboard_focus(topmost.as_ref());
            }
        } else if fullscreen {
            // Fullscreen has no frame: the surface fills the output
            // it is on (P3 — the output's origin, not always (0, 0)).
            let loc = self
                .space
                .output_geometry(&output)
                .map(|geo| geo.loc)
                .unwrap_or(Point::from((0, 0)));
            self.space.map_element(window, loc, false);
        } else if maximized {
            // Maximized: the surface sits so the frame lands at the
            // work-area origin.
            let location = surface_location_for_frame_origin(
                self.work_area_for(&output).loc,
                self.decoration_for_id(surface_id),
            );
            self.space.map_element(window, location, false);
        }
        // A windowed (neither maximized nor fullscreen) restore
        // leaves the window where `place_window` put it: the saved
        // location only exists alongside an expanded state.
        // Gap unit 36: a window recreated minimized never passes
        // through `manager_set_minimized`, so announce it here or
        // the dock never learns it is minimized. (Its app id may
        // still be empty this early; `refresh_metadata` re-announces
        // once the identity arrives.)
        if minimized {
            self.queue_minimized_changed_event(surface_id, true);
        }
        self.needs_redraw = true;
        marker!(
            "MANAGER RESTORE id={surface_id} maximized={maximized} fullscreen={fullscreen} minimized={minimized}"
        );
    }

    /// Send a `toplevel` event (with title / app_id / output_enter /
    /// state / done) for one toplevel to every bound manager client,
    /// and remember the handle resources on the entry.
    fn announce_to_managers(
        &mut self,
        surface_id: u64,
        app_id: &str,
        title: &str,
        state_bytes: &[u8],
    ) {
        let managers = self.foreign_toplevel_manager_state.managers.clone();
        for manager in &managers {
            self.announce_to_manager(manager, surface_id, app_id, title, state_bytes);
        }
    }

    /// The same announcement, to one manager client only.
    fn announce_to_manager(
        &mut self,
        manager: &ZwlrForeignToplevelManagerV1,
        surface_id: u64,
        app_id: &str,
        title: &str,
        state_bytes: &[u8],
    ) {
        let Some(client) = manager.client() else {
            return;
        };
        let Ok(handle) = client.create_resource::<ZwlrForeignToplevelHandleV1, _, Self>(
            &self.dh,
            manager.version(),
            surface_id,
        ) else {
            return;
        };
        manager.toplevel(&handle);
        handle.title(title.to_string());
        handle.app_id(app_id.to_string());
        // Single output: every toplevel is visible on it. The
        // `wl_output` resource is per-client, from the output
        // itself (`Output::client_outputs`).
        if let Some(output) = self.output.client_outputs(&client).next() {
            handle.output_enter(&output);
        }
        handle.state(state_bytes.to_vec());
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            entry.handles.push(handle.downgrade());
        }
        // v3: the parent, when there is one, rides the announcement
        // (before `done`, like title/app_id/state). A parent this
        // client has no handle for yet is left to the sync, which
        // retries until it can be named — `parent_id` on the entry
        // is only recorded once delivered (see the sync).
        if parent_event_allowed(handle.version()) {
            if let Some(parent_id) = self.parent_surface_id(surface_id) {
                if let Some(parent_handle) = self.parent_handle_for(&handle, parent_id) {
                    handle.parent(Some(&parent_handle));
                    if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
                        entry.parent_id = Some(parent_id);
                    }
                }
            }
        }
        handle.done();
    }

    /// The toplevel is gone: send `closed` to every manager client
    /// holding a handle for it, close the list handle, and drop the
    /// entry (plus any adoption record for it).
    ///
    /// G4: before dropping it, retain the entry's state under its
    /// session (see [`RetainedManagerState`]) so a remapped surface
    /// — same session, new surface id — restores it. The
    /// protocol-visible part still closes: the manager clients get
    /// `closed` for the old toplevel and a fresh `toplevel` event
    /// for the new one; only the state bridges the gap.
    fn close_manager_entry(&mut self, surface_id: u64) {
        let Some(entry) = self
            .foreign_toplevel_manager_state
            .toplevels
            .iter()
            .position(|entry| entry.surface_id == surface_id)
            .map(|index| self.foreign_toplevel_manager_state.toplevels.remove(index))
        else {
            return;
        };
        if let Some(retained) = RetainedManagerState::capture(&entry) {
            let session = entry.session.clone();
            self.foreign_toplevel_manager_state
                .retained
                .insert(session.clone(), retained);
            marker!("MANAGER RETAIN id={surface_id} session={session}");
        }
        for weak in &entry.handles {
            if let Ok(handle) = weak.upgrade() {
                handle.closed();
            }
        }
        if let Some(list_handle) = entry.list_handle {
            list_handle.send_closed();
        }
        marker!("MANAGER TOPLEVEL CLOSED id={surface_id}");
    }

    /// Per-loop sync of the manager + list protocols against the
    /// registry. Called at the end of `reconcile_surfaces`, so an
    /// announcement lags a toplevel's creation by at most one
    /// main-loop iteration:
    ///
    /// * entries for new toplevels are created (list handle +
    ///   announcement to every bound manager);
    /// * title / app_id / state changes are sent to every manager
    ///   client holding a handle (`title` / `app_id` / `state` +
    ///   `done`) and to the list handle;
    /// * entries for toplevels that are gone are closed.
    pub fn sync_foreign_toplevels(&mut self) {
        let live: Vec<(u64, SessionId, String, String, Vec<u8>)> = self
            .registry
            .records()
            .iter()
            .map(|record| {
                (
                    record.id,
                    record.session.clone(),
                    record.app_id.clone(),
                    record.title.clone(),
                    Self::state_array_for(&record.toplevel, self.is_minimized(record.id)),
                )
            })
            .collect();
        let live_ids: HashSet<u64> = live.iter().map(|(id, _, _, _, _)| *id).collect();
        let gone: Vec<u64> = self
            .foreign_toplevel_manager_state
            .toplevels
            .iter()
            .map(|entry| entry.surface_id)
            .filter(|id| !live_ids.contains(id))
            .collect();
        for id in gone {
            self.close_manager_entry(id);
        }
        for (id, session, app_id, title, state_bytes) in &live {
            let created = self.ensure_manager_entry(*id, session, app_id, title, state_bytes);
            if created {
                continue;
            }
            // The entry exists: send whatever changed. The parent
            // is resolved live each round: `set_parent`, unset, and
            // a parent closing (resolves to None) all surface here
            // as a change against the last reported parent.
            let parent_id = self.parent_surface_id(*id);
            let (title_changed, app_id_changed, state_changed, parent_changed) = {
                let Some(entry) = self.foreign_toplevel_manager_state.entry(*id) else {
                    continue;
                };
                (
                    entry.title != *title,
                    entry.app_id != *app_id,
                    entry.state != *state_bytes,
                    entry.parent_id != parent_id,
                )
            };
            if !title_changed && !app_id_changed && !state_changed && !parent_changed {
                continue;
            }
            let handles = self.manager_handles(*id);
            let list_handle = self
                .foreign_toplevel_manager_state
                .entry(*id)
                .and_then(|entry| entry.list_handle.clone());
            if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(*id) {
                entry.title = title.clone();
                entry.app_id = app_id.clone();
                entry.state = state_bytes.clone();
            }
            for handle in &handles {
                if title_changed {
                    handle.title(title.clone());
                }
                if app_id_changed {
                    handle.app_id(app_id.clone());
                }
                if state_changed {
                    handle.state(state_bytes.clone());
                }
                handle.done();
            }
            if parent_changed {
                // Record the new parent only once it was actually
                // delivered to a v3 handle (or is null): a parent
                // whose handle does not exist for a client yet is
                // retried next round instead of being forgotten.
                // With no v3 handles at all there is nobody to
                // deliver to, and recording it is correct — a v3
                // manager binding later gets the parent in its
                // announcement.
                let has_v3_handle = handles
                    .iter()
                    .any(|handle| parent_event_allowed(handle.version()));
                let delivered = self.send_parent_event(*id, parent_id);
                if delivered || !has_v3_handle {
                    if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(*id) {
                        entry.parent_id = parent_id;
                    }
                    for handle in &handles {
                        if parent_event_allowed(handle.version()) {
                            handle.done();
                        }
                    }
                    marker!(
                        "MANAGER PARENT id={id} parent={}",
                        parent_id
                            .map(|parent| parent.to_string())
                            .unwrap_or_else(|| "(none)".to_string())
                    );
                }
            }
            if let Some(list_handle) = list_handle {
                if title_changed {
                    list_handle.send_title(title);
                }
                if app_id_changed {
                    list_handle.send_app_id(app_id);
                }
                if title_changed || app_id_changed {
                    list_handle.send_done();
                }
            }
            if !handles.is_empty() {
                marker!(
                    "MANAGER TOPLEVEL UPDATE id={id} app_id={app_id} title={title} state={}",
                    state_names(&decode_state(state_bytes))
                );
            }
        }
    }

    /// Manager `activate`: raise the window and give it keyboard
    /// focus — unless the toplevel is adopted, in which case the
    /// request is IGNORED: adopted surfaces are activated only
    /// through their Browser window's focus, never directly.
    /// Activating a minimized window restores it first: a minimized
    /// window cannot be the visible focused window.
    pub fn manager_activate(&mut self, surface_id: u64) {
        if self.is_adopted(surface_id) {
            marker!("MANAGER ACTIVATE IGNORED id={surface_id} adopted");
            return;
        }
        // While locked, a manager activation is refused like any
        // other activation: the lock surface keeps focus (see
        // `session_lock.rs`). The guard in `set_keyboard_focus`
        // would refuse the focus move, but the marker and the raise
        // must not happen either.
        if self.is_locked() {
            marker!("MANAGER ACTIVATE IGNORED id={surface_id} locked");
            return;
        }
        let Some(window) = self
            .registry
            .get(surface_id)
            .map(|record| record.window.clone())
        else {
            marker!("MANAGER ACTIVATE UNKNOWN id={surface_id}");
            return;
        };
        if self.is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        self.space.raise_element(&window, true);
        self.set_keyboard_focus(Some(&window));
        marker!("MANAGER ACTIVATE id={surface_id}");
    }

    /// Manager `close`: forward to the compositor's existing close
    /// path (the client is asked to close; when it goes away the
    /// sync sends `closed`).
    pub fn manager_close(&mut self, surface_id: u64) {
        // C9: a mapped window with a buffer fades out first — the
        // close event is deferred to the Close animation's
        // completion. Otherwise the client is asked to close at
        // once (see `close_window`).
        let ok = self.close_window(surface_id);
        marker!("MANAGER CLOSE id={surface_id} ok={ok}");
    }

    /// Manager `set_minimized` / `unset_minimized`. xdg-shell has
    /// NO minimized state, so minimization is manager-side
    /// bookkeeping: the flag is recorded on the entry and reported
    /// in the manager `state` array, and a configure is still sent
    /// so the client knows something changed. Minimizing also
    /// unmaps the window from the scene (it stops rendering and
    /// stops receiving input) and moves keyboard focus to the
    /// topmost remaining window when it had focus; unminimizing
    /// re-maps it at its saved location.
    pub fn manager_set_minimized(&mut self, surface_id: u64, minimized: bool) {
        self.ensure_entry_for_record(surface_id);
        let Some((window, toplevel)) = self
            .registry
            .get(surface_id)
            .map(|record| (record.window.clone(), record.toplevel.clone()))
        else {
            marker!("MANAGER MINIMIZE UNKNOWN id={surface_id}");
            return;
        };
        let already = self.is_minimized(surface_id);
        if already == minimized {
            // Already in the requested state: still re-send the
            // configure + state echo so the manager client sees a
            // response to its request.
            toplevel.send_configure();
            self.send_manager_state(surface_id);
            marker!("MANAGER MINIMIZE id={surface_id} minimized={minimized} (unchanged)");
            return;
        }
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            entry.minimized = minimized;
        }
        toplevel.send_configure();
        if minimized {
            // C9: the pre-minimize location is the committed
            // geometry — while a geometry animation is in flight,
            // its target (the maximized rect for a
            // maximized-then-minimized window), not the
            // intermediate spot the pixels are passing through.
            // The later unminimize maps at this location.
            let location = self
                .window_committed_rect(surface_id)
                .map(|rect| rect.loc)
                .or_else(|| self.space.element_location(&window));
            if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
                entry.minimized_location = location;
            }
            // C9: the unmap is deferred to the Minimize animation's
            // completion — the Shell sees minimized immediately
            // (flag + configure + state echo above) and the window
            // shrinks to the dock instead of vanishing. Focus moves
            // now (the window is leaving, even though it is still
            // visible): the topmost window EXCLUDING the minimizing
            // one, because it is still mapped until the animation
            // completes.
            let animated = self.start_minimize_animation(surface_id);
            if !animated {
                self.space.unmap_elem(&window);
            }
            if self.keyboard_focus_id == Some(surface_id) {
                self.keyboard_focus_id = None;
                let topmost = self
                    .space
                    .elements()
                    .rev()
                    .find(|other| **other != window)
                    .cloned();
                self.set_keyboard_focus(topmost.as_ref());
            }
        } else {
            let location = self
                .foreign_toplevel_manager_state
                .entry_mut(surface_id)
                .and_then(|entry| entry.minimized_location.take());
            if let Some(location) = location {
                self.space.map_element(window, location, false);
                // C9: animate up from the dock (a no-op when
                // animations are off — the map above is the whole
                // restore then).
                self.start_unminimize_animation(surface_id);
            }
        }
        self.send_manager_state(surface_id);
        // Gap unit 36: broadcast the change so the shell's dock can
        // show / drop the minimized tile. Only on a real change —
        // the unchanged early-return above emits nothing.
        self.queue_minimized_changed_event(surface_id, minimized);
        marker!("MANAGER MINIMIZE id={surface_id} minimized={minimized}");
        // Persistent tiling: minimizing closes the grid gap
        // behind the window; unminimizing re-joins it (the
        // geometry ease to its cell replaces the dock-grow
        // transform — one animation per window). No-op on a
        // floating workspace.
        self.retile_current_workspace();
    }

    /// Manager `set_maximized` / `unset_maximized`: set the
    /// xdg-toplevel Maximized state and send a configure with a
    /// CONTENT size — maximized configures the work-area size minus
    /// the frame insets (the frame stays visible around the content,
    /// its top at the work-area origin), unless the window is
    /// fullscreen, in which case the configure keeps the output size:
    /// arming maximized underneath fullscreen must not shrink the
    /// window. Unmaximizing restores the content size saved on entry
    /// (see `move_for_expanded_state`); while fullscreen is still
    /// set the window stays fullscreen-sized, so the configure stays
    /// sizeless and the saved size is kept for the later fullscreen
    /// exit. Maximizing moves the window to the work-area origin,
    /// saving its location; unmaximizing restores it once neither
    /// Maximized nor Fullscreen remains. Maximizing a minimized
    /// window restores it first — a maximized window is visible by
    /// definition, so the two states are contradictory.
    ///
    /// P3 (extend): the work area and the fullscreen size come from
    /// the output the window is on — a window maximized on the
    /// second display fills the second display, not the primary.
    pub fn manager_set_maximized(&mut self, surface_id: u64, maximized: bool) {
        self.ensure_entry_for_record(surface_id);
        if maximized && self.is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        let Some((window, toplevel)) = self
            .registry
            .get(surface_id)
            .map(|record| (record.window.clone(), record.toplevel.clone()))
        else {
            marker!("MANAGER MAXIMIZE UNKNOWN id={surface_id}");
            return;
        };
        // P3: the output the window is on decides the geometry.
        let output = self.output_for_window(&window);
        let already = toplevel
            .with_pending_state(|pending| pending.states.contains(ToplevelState::Maximized));
        if already == maximized {
            toplevel.send_configure();
            self.send_manager_state(surface_id);
            marker!("MANAGER MAXIMIZE id={surface_id} maximized={maximized} (unchanged)");
            return;
        }
        // C9: the configure size + animation target (peeked, never
        // taken — the saved values are consumed at the animation's
        // completion, or by the instant path below). The state bit
        // is set the same in both paths; only the configure + move
        // differ (animated ticks vs instant).
        let (pending_size, target) = self.expanded_geometry(surface_id, maximized, false, &output);
        toplevel.with_pending_state(|pending| {
            if maximized {
                pending.states.set(ToplevelState::Maximized);
            } else {
                pending.states.unset(ToplevelState::Maximized);
            }
            pending.size = pending_size;
        });
        // Entering saves the restore point first (see
        // `save_expanded_state`): the animated path needs it before
        // the animation starts, and the instant path's
        // `move_for_expanded_state` re-saves it as a no-op.
        if maximized {
            self.save_expanded_state(surface_id, &window);
        }
        // Animated: no configure is sent now — the client must not
        // jump to the target size. The animation's ticks send the
        // intermediate configures and its completion sends the
        // final one + the move.
        if let Some(target) = target {
            let kind = if maximized {
                crate::animation::AnimationKind::Maximize
            } else {
                crate::animation::AnimationKind::Unmaximize
            };
            if self.try_start_geometry_animation(kind, surface_id, target) {
                self.send_manager_state(surface_id);
                marker!("MANAGER MAXIMIZE id={surface_id} maximized={maximized}");
                // Persistent tiling: entering maximized frees the
                // cell for the rest at once. Leaving defers the
                // re-tile to the animation's completion (see
                // `complete_animation`) — re-tiling now would
                // cancel the unmaximize ease and strand the saved
                // restore point.
                if maximized {
                    self.retile_current_workspace();
                }
                return;
            }
        }
        // Instant path (today's behaviour): the restore size is
        // consumed now — the animated path defers the take to the
        // animation's completion.
        if !maximized && !self.manager_is_fullscreen(surface_id) {
            if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
                entry.saved_size.take();
            }
        }
        toplevel.send_configure();
        self.move_for_expanded_state(surface_id, &window, maximized, false, &output);
        self.send_manager_state(surface_id);
        marker!("MANAGER MAXIMIZE id={surface_id} maximized={maximized}");
        // Persistent tiling (instant path): entering frees the
        // cell, leaving re-joins it.
        self.retile_current_workspace();
    }

    /// Manager `set_fullscreen` / `unset_fullscreen`: set the
    /// xdg-toplevel Fullscreen state and send a configure (with the
    /// output size while fullscreen — fullscreen is a mode, not a
    /// maximize: the content fills the screen with NO frame, as on
    /// macOS). The window fullscreens on the output it is on, unless
    /// the caller names one (see `manager_set_fullscreen_on`). The
    /// window moves to that output's origin while fullscreen, like
    /// maximize. Entering fullscreen on a minimized window restores
    /// it first, like maximize. Exiting fullscreen onto a
    /// still-maximized window lands maximized: the configure carries
    /// the maximized content size and the window moves to the
    /// work-area origin (a sizeless configure would leave the
    /// client at fullscreen geometry). Exiting to windowed restores
    /// the content size saved on entry (G4 — see
    /// `move_for_expanded_state`).
    pub fn manager_set_fullscreen(&mut self, surface_id: u64, fullscreen: bool) {
        self.manager_set_fullscreen_on(surface_id, fullscreen, None);
    }

    /// Fullscreen with an explicit target output (P3): the output
    /// the client named in its `fullscreen_request`, or `None` for
    /// the output the window is on. The configure size and the
    /// placement both come from the target — a window fullscreened
    /// on the external display fills the external display only.
    pub fn manager_set_fullscreen_on(
        &mut self,
        surface_id: u64,
        fullscreen: bool,
        target: Option<smithay::output::Output>,
    ) {
        self.ensure_entry_for_record(surface_id);
        if fullscreen && self.is_minimized(surface_id) {
            self.manager_set_minimized(surface_id, false);
        }
        let Some((window, toplevel)) = self
            .registry
            .get(surface_id)
            .map(|record| (record.window.clone(), record.toplevel.clone()))
        else {
            marker!("MANAGER FULLSCREEN UNKNOWN id={surface_id}");
            return;
        };
        // P3: the target output decides the geometry — the named
        // output when the caller gave one, else the output the
        // window is on.
        let target = target.unwrap_or_else(|| self.output_for_window(&window));
        let already = toplevel
            .with_pending_state(|pending| pending.states.contains(ToplevelState::Fullscreen));
        if already == fullscreen {
            toplevel.send_configure();
            self.send_manager_state(surface_id);
            marker!("MANAGER FULLSCREEN id={surface_id} fullscreen={fullscreen} (unchanged)");
            return;
        }
        // C9: the configure size + animation target (peeked, never
        // taken — see `manager_set_maximized`). The state bit is set
        // the same in both paths; only the configure + move differ.
        let (pending_size, target_rect) =
            self.expanded_geometry(surface_id, fullscreen, true, &target);
        toplevel.with_pending_state(|pending| {
            if fullscreen {
                pending.states.set(ToplevelState::Fullscreen);
            } else {
                pending.states.unset(ToplevelState::Fullscreen);
            }
            pending.size = pending_size;
        });
        // Entering saves the restore point first (see
        // `manager_set_maximized`).
        if fullscreen {
            self.save_expanded_state(surface_id, &window);
        }
        // Animated: no configure is sent now (see
        // `manager_set_maximized`).
        if let Some(rect) = target_rect {
            let kind = if fullscreen {
                crate::animation::AnimationKind::Fullscreen
            } else {
                crate::animation::AnimationKind::Unfullscreen
            };
            if self.try_start_geometry_animation(kind, surface_id, rect) {
                self.send_manager_state(surface_id);
                marker!(
                    "MANAGER FULLSCREEN id={surface_id} fullscreen={fullscreen} output={}",
                    target.name()
                );
                // Persistent tiling: as maximize — entering frees
                // the cell now, leaving re-tiles at completion.
                if fullscreen {
                    self.retile_current_workspace();
                }
                return;
            }
        }
        // Instant path (today's behaviour): the restore size is
        // consumed now — the animated path defers the take to the
        // animation's completion.
        if !fullscreen && !self.manager_is_maximized(surface_id) {
            if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
                entry.saved_size.take();
            }
        }
        toplevel.send_configure();
        self.move_for_expanded_state(surface_id, &window, fullscreen, true, &target);
        self.send_manager_state(surface_id);
        marker!(
            "MANAGER FULLSCREEN id={surface_id} fullscreen={fullscreen} output={}",
            target.name()
        );
        // Persistent tiling (instant path): as maximize.
        self.retile_current_workspace();
    }

    /// Whether the toplevel currently carries the Maximized state
    /// (pending state — the state the next configure will carry).
    /// Unknown surface ids read as not maximized.
    pub fn manager_is_maximized(&self, surface_id: u64) -> bool {
        self.registry
            .get(surface_id)
            .map(|record| {
                record
                    .toplevel
                    .with_pending_state(|pending| pending.states.contains(ToplevelState::Maximized))
            })
            .unwrap_or(false)
    }

    /// Whether the toplevel currently carries the Fullscreen state
    /// (pending state). Unknown surface ids read as not fullscreen.
    pub fn manager_is_fullscreen(&self, surface_id: u64) -> bool {
        self.registry
            .get(surface_id)
            .map(|record| {
                record.toplevel.with_pending_state(|pending| {
                    pending.states.contains(ToplevelState::Fullscreen)
                })
            })
            .unwrap_or(false)
    }

    /// G3: the ▢ frame button toggles ONLY the maximized bit, in
    /// every state (Kevon's ruling, #219's swap design): while
    /// fullscreen it arms/disarms maximized underneath (no visible
    /// change — see `manager_set_maximized`); on fullscreen exit
    /// the window lands maximized if armed. The title-bar
    /// double-click is the fullscreen toggle instead.
    pub fn manager_toggle_maximized(&mut self, surface_id: u64) {
        let maximized = self.manager_is_maximized(surface_id);
        self.manager_set_maximized(surface_id, !maximized);
    }

    /// G3: the title-bar double-click toggles ONLY the fullscreen
    /// bit, in every state — the mirror of
    /// [`manager_toggle_maximized`]: while maximized it enters /
    /// exits fullscreen and returns to maximized, since the
    /// maximized bit is remembered underneath (see
    /// `manager_set_fullscreen`).
    pub fn manager_toggle_fullscreen(&mut self, surface_id: u64) {
        let fullscreen = self.manager_is_fullscreen(surface_id);
        self.manager_set_fullscreen(surface_id, !fullscreen);
    }

    /// Shared maximize/fullscreen placement: on entering either
    /// state, save the window's location and content size (once)
    /// and move it — the SURFACE is mapped so the FRAME lands at the
    /// work-area origin for maximize (below the top bar), to (0, 0)
    /// for fullscreen (the top bar hides with it, which is correct:
    /// the bar is part of the shell's Background layer surface,
    /// underneath windows; fullscreen has no frame, so the surface
    /// IS at the origin). Arming maximized underneath a fullscreen
    /// window moves nothing — the window stays fullscreen until
    /// fullscreen exits. On leaving one, restore the saved location
    /// only when neither Maximized nor Fullscreen remains; when
    /// Maximized remains, move the window so its frame lands at the
    /// work-area origin instead (it lands maximized, below the top
    /// bar). The saved location is kept in that case for the later
    /// unmaximize restore. Leaving the last expanded state while
    /// minimized moves nothing (the window stays unmapped) but
    /// retargets the minimized location to the saved location —
    /// otherwise the later unminimize would restore the window to
    /// the expanded position it was minimized from.
    fn move_for_expanded_state(
        &mut self,
        surface_id: u64,
        window: &Window,
        entering: bool,
        fullscreen: bool,
        target: &smithay::output::Output,
    ) {
        if entering {
            // The restore point (see `save_expanded_state`): the
            // animated path already saved it at the op's start, so
            // this is a no-op there — the `is_none` guards make a
            // second save harmless.
            self.save_expanded_state(surface_id, window);
            // Maximized fills the work area (below the top bar);
            // fullscreen covers the whole output (the top bar hides
            // with it). Arming maximized underneath a fullscreen
            // window moves nothing: the window stays fullscreen
            // (at the output size — see manager_set_maximized)
            // until fullscreen exits. P3: the placement is on the
            // target output — fullscreen maps to the target's
            // origin, maximized to the target's work-area origin.
            if fullscreen {
                let loc = self
                    .space
                    .output_geometry(target)
                    .map(|geo| geo.loc)
                    .unwrap_or(Point::from((0, 0)));
                self.space.map_element(window.clone(), loc, false);
            } else if !self
                .registry
                .get(surface_id)
                .map(|record| {
                    record.toplevel.with_pending_state(|pending| {
                        pending.states.contains(ToplevelState::Fullscreen)
                    })
                })
                .unwrap_or(false)
            {
                // G4: the surface is mapped so the FRAME lands at
                // the work-area origin (the surface sits (1, 41)
                // inside the frame); mapping the surface to the
                // origin would put the frame at (-1, -41).
                let location = surface_location_for_frame_origin(
                    self.work_area_for(target).loc,
                    self.decoration_for_id(surface_id),
                );
                self.space.map_element(window.clone(), location, false);
            }
        } else {
            let (maximized, fullscreen) = self
                .registry
                .get(surface_id)
                .map(|record| {
                    record.toplevel.with_pending_state(|pending| {
                        (
                            pending.states.contains(ToplevelState::Maximized),
                            pending.states.contains(ToplevelState::Fullscreen),
                        )
                    })
                })
                .unwrap_or((false, false));
            // A minimized window stays unmapped: leaving
            // maximized/fullscreen must not make it visible again
            // while it is still flagged minimized. The saved
            // location is left in place for the later restore.
            if !maximized && !fullscreen && !self.is_minimized(surface_id) {
                let location = self
                    .foreign_toplevel_manager_state
                    .entry_mut(surface_id)
                    .and_then(|entry| entry.saved_location.take());
                if let Some(location) = location {
                    self.space.map_element(window.clone(), location, false);
                }
            } else if !maximized && !fullscreen && self.is_minimized(surface_id) {
                // G4: leaving the last expanded state while
                // minimized — the window stays unmapped, but the
                // location the later unminimize restores to must
                // become the saved (pre-expansion) location: the
                // minimized location still holds the expanded
                // position the window was minimized from.
                if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
                    if let Some(saved) = entry.saved_location.take() {
                        entry.minimized_location = Some(saved);
                    }
                }
            } else if maximized && !fullscreen && !self.is_minimized(surface_id) {
                // Leaving fullscreen onto a still-maximized window:
                // it lands maximized, its frame at the work-area
                // origin (below the top bar). The saved location
                // stays put for the later unmaximize restore.
                let location = surface_location_for_frame_origin(
                    self.work_area_for(target).loc,
                    self.decoration_for_id(surface_id),
                );
                self.space.map_element(window.clone(), location, false);
            }
        }
        self.needs_redraw = true;
    }

    /// Retarget every manager entry's saved restore locations that
    /// point at a removed output (`from`) onto the primary (`to`) —
    /// P3 unplug migration (see `GenesisState::
    /// migrate_windows_from_output` in `server.rs`). The saved
    /// location (pre-maximize / pre-fullscreen) and the minimized
    /// location are both restore points: left pointing at a gone
    /// output, a later unmaximize / unfullscreen / unminimize would
    /// restore the window off-screen. Locations already on the
    /// primary are untouched.
    pub fn retarget_manager_locations(
        &mut self,
        from: Rectangle<i32, Logical>,
        to: Rectangle<i32, Logical>,
    ) {
        let ids: Vec<u64> = self
            .registry
            .records()
            .iter()
            .map(|record| record.id)
            .collect();
        for id in ids {
            let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(id) else {
                continue;
            };
            for location in [&mut entry.saved_location, &mut entry.minimized_location] {
                if let Some(point) = location.as_mut() {
                    if from.contains(*point) {
                        *point = crate::display::migrate_location(
                            *point,
                            from,
                            to,
                            crate::display::MIN_VISIBLE_PX,
                        );
                    }
                }
            }
        }
    }

    /// Manager `set_rectangle`: store the minimize hint. It is NOT
    /// placement — nothing moves. A width=height=0 rectangle clears
    /// the stored hint (per the protocol). A negative width or height
    /// is invalid: the request is ignored (the protocol's
    /// `invalid_rectangle` error is not posted — see README).
    pub fn manager_set_rectangle(
        &mut self,
        surface_id: u64,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) {
        self.ensure_entry_for_record(surface_id);
        if width < 0 || height < 0 {
            marker!("MANAGER SET_RECTANGLE INVALID id={surface_id} width={width} height={height}");
            return;
        }
        if let Some(entry) = self.foreign_toplevel_manager_state.entry_mut(surface_id) {
            entry.rectangle = if width == 0 && height == 0 {
                None
            } else {
                Some((x, y, width, height))
            };
        }
        marker!("MANAGER SET_RECTANGLE id={surface_id} x={x} y={y} width={width} height={height}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `state` event array is one little-endian u32 per flag, in
    /// the XML enum's order (maximized 0, minimized 1, activated 2,
    /// fullscreen 3).
    /// v3 is advertised and the `parent` event is gated on the
    /// handle's bound version: a v2 client must never receive an
    /// event its version does not define.
    #[test]
    fn parent_event_is_v3_only() {
        assert_eq!(MANAGER_VERSION, 3);
        assert!(!parent_event_allowed(1));
        assert!(!parent_event_allowed(2));
        assert!(parent_event_allowed(3));
    }

    #[test]
    fn state_array_encodes_xml_values() {
        let flags = vec![
            ManagerStateFlag::Maximized,
            ManagerStateFlag::Activated,
            ManagerStateFlag::Fullscreen,
        ];
        assert_eq!(
            encode_state(&flags),
            [0u32, 2, 3]
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect::<Vec<u8>>()
        );
        assert_eq!(state_names(&flags), "maximized,activated,fullscreen");
        assert_eq!(encode_state(&[]), Vec::<u8>::new());
        assert_eq!(state_names(&[]), "(none)");
        assert_eq!(decode_state(&encode_state(&flags)), flags);
        assert_eq!(decode_state(&[9, 0, 0, 0]), Vec::<ManagerStateFlag>::new());
    }

    // The ignored-activation rule (`manager_activate` refusing a
    // direct activation of an adopted surface) has no unit test
    // here: it reads the adoption track's real registry
    // (`GenesisState::is_adopted`, adoption.rs), which needs a live
    // adoption to exercise. The proof is harness A11
    // (`tests/adoption-check.sh`): a really adopted surface's
    // direct manager activation is IGNORED while its Browser
    // window still activates.

    /// G4: `RetainedManagerState::capture` — a plain windowed entry
    /// retains nothing; an expanded / minimized entry retains its
    /// state, with the maximized/fullscreen bits read from the
    /// last-sent state array.
    #[test]
    fn retained_state_capture() {
        use smithay::utils::Size;
        fn entry(flags: &[ManagerStateFlag]) -> ManagedToplevel {
            ManagedToplevel {
                surface_id: 3,
                session: SessionId::for_client_pid(1234),
                handles: Vec::new(),
                list_handle: None,
                title: String::new(),
                app_id: "sevyn.m1.frame".to_string(),
                state: encode_state(flags),
                minimized: false,
                rectangle: None,
                saved_location: None,
                saved_size: None,
                minimized_location: None,
                workspace_location: None,
                urgent: false,
                always_on_top: false,
                parent_id: None,
            }
        }
        // Plain windowed: nothing to restore.
        assert!(RetainedManagerState::capture(&entry(&[])).is_none());
        // Always-on-top alone: retained, and only the flag.
        let mut aot = entry(&[]);
        aot.always_on_top = true;
        let retained = RetainedManagerState::capture(&aot).expect("always-on-top retains");
        assert!(retained.always_on_top);
        assert!(!retained.maximized);
        assert!(!retained.fullscreen);
        assert!(!retained.minimized);
        // Maximized: retained, with the saved location + size.
        let mut maximized = entry(&[ManagerStateFlag::Maximized]);
        maximized.saved_location = Some(Point::from((176, 196)));
        maximized.saved_size = Some(Size::from((800, 300)));
        let retained = RetainedManagerState::capture(&maximized).expect("maximized retains");
        assert!(retained.maximized);
        assert!(!retained.fullscreen);
        assert!(!retained.minimized);
        assert_eq!(retained.saved_location, Some(Point::from((176, 196))));
        assert_eq!(retained.saved_size, Some(Size::from((800, 300))));
        // Minimized + fullscreen + a minimize hint: retained whole.
        let mut minimized = entry(&[ManagerStateFlag::Fullscreen]);
        minimized.minimized = true;
        minimized.rectangle = Some((10, 20, 30, 40));
        minimized.minimized_location = Some(Point::from((1, 41)));
        let retained = RetainedManagerState::capture(&minimized).expect("minimized retains");
        assert!(retained.fullscreen);
        assert!(retained.minimized);
        assert_eq!(retained.rectangle, Some((10, 20, 30, 40)));
        assert_eq!(retained.minimized_location, Some(Point::from((1, 41))));
    }

    /// C5 regression (Genesis #47 CI): clearing urgency must not
    /// create the manager entry. `set_keyboard_focus` clears
    /// urgency on every focus change; a remapped surface gains
    /// focus before its old surface dies, and an entry created at
    /// that point makes `ensure_manager_entry` return early, so the
    /// G4 retained-state restore never runs (nested-check step 8:
    /// "timed out waiting for manager restore after remap").
    #[test]
    fn clear_urgent_creates_no_manager_entry() {
        use smithay::reexports::wayland_server::Display;
        use smithay::utils::Size;
        let display = Display::<GenesisState>::new().expect("wayland display");
        let mut state = GenesisState::new(display.handle(), Size::from((1280, 800)));
        assert!(state.foreign_toplevel_manager_state.entry(7).is_none());
        state.manager_clear_urgent(7);
        assert!(state.foreign_toplevel_manager_state.entry(7).is_none());
        assert!(!state.manager_is_urgent(7));
    }
}
