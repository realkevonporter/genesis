//! Remote desktop: the `zwlr_virtual_pointer_manager_v1` protocol
//! (pointer injection for a remote client) + the remote-session
//! model (who is watching / driving, and how the Shell revokes it).
//!
//! C16. The screencast half is C1 (`screencopy.rs`) — a remote
//! client captures through `wlr-screencopy` /
//! `ext-image-copy-capture`; this module is the input half, plus
//! the session bookkeeping that joins the two halves into one
//! "remote session".
//!
//! Binding is open (same precedent as C12's virtual keyboard and
//! the session lock): every local client may bind the manager.
//! The network transport + auth is the product half (out of scope,
//! SCOPE.md §5) — the transport daemon runs locally and is the
//! client that binds these protocols. The compositor never sees
//! the network.
//!
//! Injection goes through the same routing as physical input
//! (`input.rs`): constraints, grabs, raise + click-to-focus, and
//! idle wake all apply identically to remote input. A remote
//! click raises + focuses exactly like a local one.
//!
//! A session is a client holding ≥1 virtual pointer or ≥1 `ext`
//! capture session. `wlr` one-shot frames do NOT create sessions
//! (they are screenshots, not streams; the `ext` session is the
//! streaming primitive). The OSK is not a session either — it
//! holds a virtual *keyboard* (C12), which this model does not
//! track; a remote client types through the same protocol, but
//! it also holds a virtual pointer and a capture session, so the
//! session still identifies it.

use serde::Serialize;
use smithay::{
    backend::input::{Axis, AxisRelativeDirection, AxisSource, ButtonState},
    reexports::wayland_server::{
        backend::{protocol::ProtocolError, ClientId, GlobalId},
        protocol::{wl_output::WlOutput, wl_pointer},
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    },
    utils::{Logical, Point, Rectangle},
};
use wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1;
use wayland_protocols_wlr::virtual_pointer::v1::server::{
    zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
    zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
};

use crate::{
    input::{
        pointer_axis_full, pointer_button, pointer_motion, pointer_relative_motion,
        VirtualAxisFrame,
    },
    marker,
    server::GenesisState,
};

/// The advertised `zwlr_virtual_pointer_manager_v1` version: 2, the
/// latest in the XML (v2 adds `create_virtual_pointer_with_output`).
pub const VIRTUAL_POINTER_MANAGER_VERSION: u32 = 2;

// ---------------------------------------------------------------------------
// Remote sessions
// ---------------------------------------------------------------------------

/// What a remote session is doing: injecting pointer input,
/// capturing the screen, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteKind {
    Pointer,
    Capture,
}

impl RemoteKind {
    fn name(self) -> &'static str {
        match self {
            RemoteKind::Pointer => "pointer",
            RemoteKind::Capture => "capture",
        }
    }
}

/// A live resource owned by a remote session, for the revoke kill.
/// `Client::kill` alone only marks the client killed server-side:
/// the socket is closed by the next `dispatch_all_clients` cleanup,
/// and that cleanup only runs after at least one client event was
/// dispatched — with no client activity after the kill (the usual
/// case: the revoked client is blocked waiting, nothing else moves),
/// the killed socket is never closed and the revoked client lingers
/// forever. `post_error` instead SENDS the `wl_display.error` event
/// to the client (and flushes), so the client's dispatch fails at
/// once; it also kills the client server-side, so this is the whole
/// revoke. Updated on every note, so it is most likely alive; a
/// dead resource degrades gracefully (the send is ignored, the
/// kill still runs — the `Client::kill` fallback below).
#[derive(Debug, Clone)]
pub enum KillTarget {
    Pointer(ZwlrVirtualPointerV1),
    Capture(ExtImageCopyCaptureSessionV1),
}

impl KillTarget {
    fn post_error(&self) {
        match self {
            KillTarget::Pointer(resource) => {
                resource.post_error(0u32, "remote session revoked");
            }
            KillTarget::Capture(resource) => {
                resource.post_error(0u32, "remote session revoked");
            }
        }
    }
}

/// One remote client: the virtual pointers and `ext` capture
/// sessions it holds. One client = one session; the session ends
/// when both counts reach zero.
pub struct RemoteSession {
    /// Compositor-assigned session id (unique, increasing).
    pub id: u64,
    /// The client's id, for release-by-id from `destroyed`
    /// callbacks (which only see a `ClientId`).
    pub client_id: ClientId,
    /// Cloned handle, for the revoke kill.
    pub client: Client,
    /// Virtual pointers currently held.
    pub pointers: usize,
    /// `ext` capture sessions currently held.
    pub captures: usize,
    /// A numeric object id owned by this client + its interface,
    /// for the revoke kill's `ProtocolError` fallback (updated on
    /// every note, so it is most likely alive). The kill itself
    /// does not depend on the object being alive.
    pub object_id: u32,
    pub object_interface: &'static str,
    /// A live resource owned by this client, for the revoke kill's
    /// `post_error` (see [`KillTarget`]); `None` until the first
    /// note sets it.
    pub kill_target: Option<KillTarget>,
}

impl RemoteSession {
    /// The kinds this session is doing right now, for the
    /// `remote-state` op and the started event.
    pub fn kinds(&self) -> Vec<&'static str> {
        let mut kinds = Vec::new();
        if self.pointers > 0 {
            kinds.push(RemoteKind::Pointer.name());
        }
        if self.captures > 0 {
            kinds.push(RemoteKind::Capture.name());
        }
        kinds
    }
}

/// The remote sessions: which clients are watching / driving the
/// desktop right now.
#[derive(Default)]
pub struct RemoteState {
    sessions: Vec<RemoteSession>,
    next_id: u64,
}

impl RemoteState {
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            next_id: 1,
        }
    }

    pub fn sessions(&self) -> &[RemoteSession] {
        &self.sessions
    }

    /// The session for a client, creating it when missing.
    /// Returns the index + whether this started a new session.
    fn session_for(&mut self, client: &Client) -> (usize, bool) {
        if let Some(i) = self
            .sessions
            .iter()
            .position(|s| s.client_id == client.id())
        {
            (i, false)
        } else {
            let id = self.next_id;
            self.next_id += 1;
            self.sessions.push(RemoteSession {
                id,
                client_id: client.id(),
                client: client.clone(),
                pointers: 0,
                captures: 0,
                object_id: 0,
                object_interface: "",
                kill_target: None,
            });
            (self.sessions.len() - 1, true)
        }
    }

    /// Register a virtual pointer for a client. Returns the
    /// session id, whether this started a new session, and the
    /// session's kinds after the note.
    pub fn note_pointer(
        &mut self,
        client: &Client,
        object_id: u32,
        object_interface: &'static str,
    ) -> (u64, bool, Vec<&'static str>) {
        let (i, started) = self.session_for(client);
        let session = &mut self.sessions[i];
        session.pointers += 1;
        session.object_id = object_id;
        session.object_interface = object_interface;
        (session.id, started, session.kinds())
    }

    /// Register an `ext` capture session for a client. Same
    /// return shape as [`note_pointer`].
    pub fn note_capture(
        &mut self,
        client: &Client,
        object_id: u32,
        object_interface: &'static str,
    ) -> (u64, bool, Vec<&'static str>) {
        let (i, started) = self.session_for(client);
        let session = &mut self.sessions[i];
        session.captures += 1;
        session.object_id = object_id;
        session.object_interface = object_interface;
        (session.id, started, session.kinds())
    }

    /// Set the live resource a revoke posts its error on (see
    /// [`KillTarget`]). Called at creation, after the note — the
    /// resource is the one the client just created, so it is alive;
    /// a later note replaces it. No-op for an unknown client.
    pub fn set_kill_target(&mut self, client: &Client, target: KillTarget) {
        if let Some(session) = self
            .sessions
            .iter_mut()
            .find(|s| s.client_id == client.id())
        {
            session.kill_target = Some(target);
        }
    }

    /// Release one held thing for a client. Returns the session
    /// id when this ended the session.
    fn release(
        &mut self,
        client_id: ClientId,
        done: impl FnOnce(&mut RemoteSession) -> bool,
    ) -> Option<u64> {
        let i = self
            .sessions
            .iter()
            .position(|s| s.client_id == client_id)?;
        let ended = done(&mut self.sessions[i]);
        if ended {
            Some(self.sessions.remove(i).id)
        } else {
            None
        }
    }

    /// Release a virtual pointer held by a client.
    pub fn release_pointer(&mut self, client_id: ClientId) -> Option<u64> {
        self.release(client_id, |s| {
            s.pointers = s.pointers.saturating_sub(1);
            s.pointers == 0 && s.captures == 0
        })
    }

    /// Release an `ext` capture session held by a client.
    pub fn release_capture(&mut self, client_id: ClientId) -> Option<u64> {
        self.release(client_id, |s| {
            s.captures = s.captures.saturating_sub(1);
            s.pointers == 0 && s.captures == 0
        })
    }

    /// Remove a session by id; returns the record (the caller
    /// kills the client from it). Unknown id → None.
    pub fn revoke(&mut self, session: u64) -> Option<RemoteSession> {
        let i = self.sessions.iter().position(|s| s.id == session)?;
        Some(self.sessions.remove(i))
    }
}

// ---------------------------------------------------------------------------
// Bridge events + `GenesisState` helpers (same shape as C15's power)
// ---------------------------------------------------------------------------

/// Bridge event: a remote session started (a client now holds a
/// virtual pointer or an `ext` capture session).
pub fn remote_session_started_event(session: u64, kinds: &[&str]) -> String {
    serde_json::json!({
        "v": 1,
        "event": "remote-session-started",
        "session": session,
        "kinds": kinds,
    })
    .to_string()
}

/// Bridge event: a remote session ended (its last pointer /
/// capture was destroyed, or the client disconnected).
pub fn remote_session_stopped_event(session: u64) -> String {
    serde_json::json!({
        "v": 1,
        "event": "remote-session-stopped",
        "session": session,
    })
    .to_string()
}

/// Bridge event: a remote session was revoked by the Shell.
pub fn remote_session_revoked_event(session: u64) -> String {
    serde_json::json!({
        "v": 1,
        "event": "remote-session-revoked",
        "session": session,
    })
    .to_string()
}

/// One session in a `remote-state` / `remote-revoke` reply.
#[derive(Debug, Serialize)]
pub struct RemoteSessionJson {
    pub session: u64,
    pub kinds: Vec<&'static str>,
    pub pointers: usize,
    pub captures: usize,
}

/// The `remote` object for `remote-state` / `remote-revoke`
/// replies: the live sessions with their kinds + counts.
#[derive(Debug, Serialize)]
pub struct RemoteStateJson {
    pub sessions: Vec<RemoteSessionJson>,
}

/// Build the `remote-state` reply body from the state.
pub fn remote_json(state: &GenesisState) -> RemoteStateJson {
    RemoteStateJson {
        sessions: state
            .remote
            .sessions()
            .iter()
            .map(|s| RemoteSessionJson {
                session: s.id,
                kinds: s.kinds(),
                pointers: s.pointers,
                captures: s.captures,
            })
            .collect(),
    }
}

impl GenesisState {
    /// Register a virtual pointer for a client (called from the
    /// virtual-pointer delegate). Queues `remote-session-started`
    /// when this starts a session.
    pub(crate) fn remote_note_pointer(
        &mut self,
        client: &Client,
        object_id: u32,
        object_interface: &'static str,
    ) {
        let (id, started, kinds) = self
            .remote
            .note_pointer(client, object_id, object_interface);
        if started {
            self.pending_bridge_events
                .push(remote_session_started_event(id, &kinds));
            marker!(
                "REMOTE SESSION STARTED session={} kinds={}",
                id,
                kinds.join(",")
            );
        }
    }

    /// Set the live resource a revoke posts its error on (see
    /// [`KillTarget`]). Called at creation, after the note.
    pub(crate) fn remote_set_kill_target(&mut self, client: &Client, target: KillTarget) {
        self.remote.set_kill_target(client, target);
    }

    /// Release a virtual pointer held by a client (called from
    /// the pointer's `destroyed` callback). Queues
    /// `remote-session-stopped` when this ends the session.
    pub(crate) fn remote_release_pointer(&mut self, client_id: ClientId) {
        if let Some(session) = self.remote.release_pointer(client_id) {
            self.pending_bridge_events
                .push(remote_session_stopped_event(session));
            marker!("REMOTE SESSION STOPPED session={}", session);
        }
    }

    /// Register an `ext` capture session for a client (called
    /// from `screencopy.rs`). Queues `remote-session-started`
    /// when this starts a session.
    pub(crate) fn remote_note_capture(
        &mut self,
        client: &Client,
        object_id: u32,
        object_interface: &'static str,
    ) {
        let (id, started, kinds) = self
            .remote
            .note_capture(client, object_id, object_interface);
        if started {
            self.pending_bridge_events
                .push(remote_session_started_event(id, &kinds));
            marker!(
                "REMOTE SESSION STARTED session={} kinds={}",
                id,
                kinds.join(",")
            );
        }
    }

    /// Release an `ext` capture session held by a client (called
    /// from `screencopy.rs`). Queues `remote-session-stopped`
    /// when this ends the session.
    pub(crate) fn remote_release_capture(&mut self, client_id: ClientId) {
        if let Some(session) = self.remote.release_capture(client_id) {
            self.pending_bridge_events
                .push(remote_session_stopped_event(session));
            marker!("REMOTE SESSION STOPPED session={}", session);
        }
    }

    /// Revoke a remote session: remove the record, disconnect the
    /// client with a protocol error, queue
    /// `remote-session-revoked`. Unknown session → Err.
    pub(crate) fn remote_revoke(&mut self, session: u64) -> Result<(), String> {
        let Some(record) = self.remote.revoke(session) else {
            return Err(format!("unknown remote session {session}"));
        };
        // Post the protocol error on a live resource of the client:
        // `post_error` SENDS the `wl_display.error` event (and
        // flushes), so the client's dispatch fails at once, and it
        // kills the client server-side too. `Client::kill` alone
        // would leave the socket open until the next
        // `dispatch_all_clients` cleanup — which only runs after a
        // client event was dispatched, so with nothing moving the
        // revoked client would linger forever (see `KillTarget`).
        // A dead resource degrades to the `Client::kill` fallback
        // (the send is ignored, the kill still runs).
        if let Some(target) = &record.kill_target {
            target.post_error();
        } else {
            let error = ProtocolError {
                code: 0,
                object_id: record.object_id,
                object_interface: record.object_interface.to_string(),
                message: "remote session revoked".to_string(),
            };
            record.client.kill(&self.dh, error);
        }
        self.pending_bridge_events
            .push(remote_session_revoked_event(session));
        marker!("REMOTE SESSION REVOKED session={}", session);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Virtual pointer
// ---------------------------------------------------------------------------

/// Axis values accumulated from a virtual pointer's `axis` /
/// `axis_discrete` / `axis_source` / `axis_stop` requests since
/// the last `frame` — the `wl_pointer` framing model. Pure state
/// machine; `take` produces the frame `pointer_axis_full`
/// injects.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct PendingAxis {
    has: bool,
    horizontal: Option<f64>,
    horizontal_v120: Option<i32>,
    vertical: Option<f64>,
    vertical_v120: Option<i32>,
    source: Option<AxisSource>,
    horizontal_stop: bool,
    vertical_stop: bool,
    time: u32,
}

impl PendingAxis {
    pub fn axis(&mut self, axis: Axis, value: f64, time: u32) {
        self.has = true;
        self.time = time;
        match axis {
            Axis::Horizontal => self.horizontal = Some(value),
            Axis::Vertical => self.vertical = Some(value),
        }
    }

    pub fn axis_discrete(&mut self, axis: Axis, value: f64, discrete: i32, time: u32) {
        self.has = true;
        self.time = time;
        match axis {
            Axis::Horizontal => {
                self.horizontal = Some(value);
                self.horizontal_v120 = Some(discrete);
            }
            Axis::Vertical => {
                self.vertical = Some(value);
                self.vertical_v120 = Some(discrete);
            }
        }
    }

    pub fn axis_source(&mut self, source: AxisSource) {
        self.has = true;
        self.source = Some(source);
    }

    pub fn axis_stop(&mut self, axis: Axis, time: u32) {
        self.has = true;
        self.time = time;
        match axis {
            Axis::Horizontal => self.horizontal_stop = true,
            Axis::Vertical => self.vertical_stop = true,
        }
    }

    /// Take the pending state as a frame, resetting to empty.
    /// None when nothing is pending (a `frame` with no axis
    /// requests injects nothing).
    pub fn take(&mut self) -> Option<VirtualAxisFrame> {
        if !self.has {
            return None;
        }
        let frame = VirtualAxisFrame {
            horizontal: self.horizontal,
            horizontal_v120: self.horizontal_v120,
            vertical: self.vertical,
            vertical_v120: self.vertical_v120,
            source: self.source,
            // The virtual-pointer protocol has no
            // relative-direction request: Identical.
            relative_direction: (
                AxisRelativeDirection::Identical,
                AxisRelativeDirection::Identical,
            ),
            horizontal_stop: self.horizontal_stop,
            vertical_stop: self.vertical_stop,
            time: self.time,
        };
        *self = Self::default();
        Some(frame)
    }
}

/// Scale an absolute virtual-pointer position (`x`/`y` in
/// `[0, extent]`) into the output union. Pure — testable without
/// a display. None when an extent is zero (no protocol error is
/// defined for it; the request is ignored + markered).
pub fn absolute_location(
    x: u32,
    y: u32,
    x_extent: u32,
    y_extent: u32,
    union: Rectangle<i32, Logical>,
) -> Option<Point<f64, Logical>> {
    if x_extent == 0 || y_extent == 0 {
        return None;
    }
    Some(Point::from((
        union.loc.x as f64 + (x as f64 / x_extent as f64) * union.size.w as f64,
        union.loc.y as f64 + (y as f64 / y_extent as f64) * union.size.h as f64,
    )))
}

/// Map a wire button state to Smithay's, or None for a value the
/// protocol does not define (no protocol error is defined for
/// it — the request is ignored + markered).
fn map_button_state(state: WEnum<wl_pointer::ButtonState>) -> Option<ButtonState> {
    match state {
        WEnum::Value(wl_pointer::ButtonState::Pressed) => Some(ButtonState::Pressed),
        WEnum::Value(wl_pointer::ButtonState::Released) => Some(ButtonState::Released),
        _ => None,
    }
}

/// Map a wire axis to Smithay's, or None for a value the protocol
/// does not define (the protocol error `InvalidAxis` is posted).
fn map_axis(axis: WEnum<wl_pointer::Axis>) -> Option<Axis> {
    match axis {
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(Axis::Horizontal),
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(Axis::Vertical),
        _ => None,
    }
}

/// Map a wire axis source to Smithay's, or None for a value the
/// protocol does not define (the protocol error
/// `InvalidAxisSource` is posted).
fn map_axis_source(source: WEnum<wl_pointer::AxisSource>) -> Option<AxisSource> {
    match source {
        WEnum::Value(wl_pointer::AxisSource::Wheel) => Some(AxisSource::Wheel),
        WEnum::Value(wl_pointer::AxisSource::Finger) => Some(AxisSource::Finger),
        WEnum::Value(wl_pointer::AxisSource::Continuous) => Some(AxisSource::Continuous),
        WEnum::Value(wl_pointer::AxisSource::WheelTilt) => Some(AxisSource::WheelTilt),
        _ => None,
    }
}

/// One virtual pointer held by a remote client.
struct VirtualPointer {
    resource: ZwlrVirtualPointerV1,
    /// The output the client associated with this pointer
    /// (`create_virtual_pointer_with_output`), if any. Recorded,
    /// not used for mapping in v1: absolute positions scale into
    /// the output union (see [`absolute_location`]).
    #[allow(dead_code)]
    output: Option<WlOutput>,
    /// Buttons currently pressed through this pointer — released
    /// synthetically if the pointer is destroyed while held.
    pressed_buttons: Vec<u32>,
    /// Axis values accumulated since the last `frame`.
    pending_axis: PendingAxis,
    /// Last time the client sent (for release-on-destroy).
    last_time: u32,
}

/// The `zwlr_virtual_pointer_manager_v1` global + the virtual
/// pointers clients hold.
pub struct VirtualPointerState {
    /// Retained so the global stays advertised.
    #[allow(dead_code)]
    manager_global: GlobalId,
    pointers: Vec<VirtualPointer>,
}

impl VirtualPointerState {
    /// Advertise the manager global on the display.
    pub fn new(dh: &DisplayHandle) -> Self {
        let manager_global = dh.create_global::<GenesisState, ZwlrVirtualPointerManagerV1, _>(
            VIRTUAL_POINTER_MANAGER_VERSION,
            (),
        );
        Self {
            manager_global,
            pointers: Vec::new(),
        }
    }

    /// Find a pointer by its resource id.
    fn pointer_mut<'a>(
        state: &'a mut GenesisState,
        resource: &'a ZwlrVirtualPointerV1,
    ) -> Option<&'a mut VirtualPointer> {
        let id = resource.id();
        state
            .virtual_pointer_state
            .pointers
            .iter_mut()
            .find(|p| p.resource.id() == id)
    }

    fn create_pointer(
        state: &mut GenesisState,
        client: &Client,
        data_init: &mut DataInit<'_, GenesisState>,
        id: New<ZwlrVirtualPointerV1>,
        output: Option<WlOutput>,
    ) {
        let resource = data_init.init(id, ());
        state.virtual_pointer_state.pointers.push(VirtualPointer {
            resource: resource.clone(),
            output,
            pressed_buttons: Vec::new(),
            pending_axis: PendingAxis::default(),
            last_time: 0,
        });
        state.remote_note_pointer(
            client,
            resource.id().protocol_id(),
            "zwlr_virtual_pointer_v1",
        );
        state.remote_set_kill_target(client, KillTarget::Pointer(resource.clone()));
        marker!("VIRTUAL POINTER created");
    }

    fn motion(
        state: &mut GenesisState,
        resource: &ZwlrVirtualPointerV1,
        time: u32,
        dx: f64,
        dy: f64,
    ) {
        {
            let Some(p) = Self::pointer_mut(state, resource) else {
                return;
            };
            p.last_time = time;
        }
        let serial = state.next_serial();
        pointer_relative_motion(
            state,
            Point::from((dx, dy)),
            Point::from((dx, dy)),
            u64::from(time),
            serial,
            time,
        );
    }

    fn motion_absolute(
        state: &mut GenesisState,
        resource: &ZwlrVirtualPointerV1,
        time: u32,
        x: u32,
        y: u32,
        x_extent: u32,
        y_extent: u32,
    ) {
        let union = state.union_rect();
        let Some(location) = absolute_location(x, y, x_extent, y_extent, union) else {
            marker!("VIRTUAL POINTER motion_absolute ignored (zero extent)");
            return;
        };
        {
            let Some(p) = Self::pointer_mut(state, resource) else {
                return;
            };
            p.last_time = time;
        }
        let serial = state.next_serial();
        pointer_motion(state, location, serial, time);
    }

    fn button(
        state: &mut GenesisState,
        resource: &ZwlrVirtualPointerV1,
        time: u32,
        button: u32,
        button_state: WEnum<wl_pointer::ButtonState>,
    ) {
        let Some(button_state) = map_button_state(button_state) else {
            marker!("VIRTUAL POINTER button ignored (invalid state)");
            return;
        };
        {
            let Some(p) = Self::pointer_mut(state, resource) else {
                return;
            };
            p.last_time = time;
            match button_state {
                ButtonState::Pressed => {
                    if !p.pressed_buttons.contains(&button) {
                        p.pressed_buttons.push(button);
                    }
                }
                ButtonState::Released => p.pressed_buttons.retain(|b| *b != button),
            }
        }
        let serial = state.next_serial();
        pointer_button(state, button, button_state, serial, time);
    }

    fn axis(
        state: &mut GenesisState,
        resource: &ZwlrVirtualPointerV1,
        time: u32,
        axis: WEnum<wl_pointer::Axis>,
        value: f64,
    ) {
        let Some(axis) = map_axis(axis) else {
            resource.post_error(
                zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                "invalid axis value",
            );
            return;
        };
        if let Some(p) = Self::pointer_mut(state, resource) {
            p.pending_axis.axis(axis, value, time);
            p.last_time = time;
        }
    }

    fn axis_discrete(
        state: &mut GenesisState,
        resource: &ZwlrVirtualPointerV1,
        time: u32,
        axis: WEnum<wl_pointer::Axis>,
        value: f64,
        discrete: i32,
    ) {
        let Some(axis) = map_axis(axis) else {
            resource.post_error(
                zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                "invalid axis value",
            );
            return;
        };
        if let Some(p) = Self::pointer_mut(state, resource) {
            p.pending_axis.axis_discrete(axis, value, discrete, time);
            p.last_time = time;
        }
    }

    fn axis_source(
        state: &mut GenesisState,
        resource: &ZwlrVirtualPointerV1,
        axis_source: WEnum<wl_pointer::AxisSource>,
    ) {
        let Some(source) = map_axis_source(axis_source) else {
            resource.post_error(
                zwlr_virtual_pointer_v1::Error::InvalidAxisSource as u32,
                "invalid axis source value",
            );
            return;
        };
        if let Some(p) = Self::pointer_mut(state, resource) {
            p.pending_axis.axis_source(source);
        }
    }

    fn axis_stop(
        state: &mut GenesisState,
        resource: &ZwlrVirtualPointerV1,
        time: u32,
        axis: WEnum<wl_pointer::Axis>,
    ) {
        let Some(axis) = map_axis(axis) else {
            resource.post_error(
                zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                "invalid axis value",
            );
            return;
        };
        if let Some(p) = Self::pointer_mut(state, resource) {
            p.pending_axis.axis_stop(axis, time);
            p.last_time = time;
        }
    }

    fn frame(state: &mut GenesisState, resource: &ZwlrVirtualPointerV1) {
        let frame = {
            let Some(p) = Self::pointer_mut(state, resource) else {
                return;
            };
            p.pending_axis.take()
        };
        if let Some(frame) = frame {
            pointer_axis_full(state, frame);
        }
    }

    fn pointer_destroyed(
        state: &mut GenesisState,
        client: ClientId,
        resource: &ZwlrVirtualPointerV1,
    ) {
        let id = resource.id();
        let Some(i) = state
            .virtual_pointer_state
            .pointers
            .iter()
            .position(|p| p.resource.id() == id)
        else {
            return;
        };
        let pointer = state.virtual_pointer_state.pointers.remove(i);
        // Release any buttons still held, so the focused app does
        // not see a button held forever when the remote client
        // disconnects mid-press (the done-line: disconnecting
        // leaves the local session intact).
        for button in pointer.pressed_buttons {
            marker!(
                "VIRTUAL POINTER button-released-on-destroy button={}",
                button
            );
            let serial = state.next_serial();
            pointer_button(
                state,
                button,
                ButtonState::Released,
                serial,
                pointer.last_time,
            );
        }
        marker!("VIRTUAL POINTER destroyed");
        state.remote_release_pointer(client);
    }
}

impl GlobalDispatch<ZwlrVirtualPointerManagerV1, (), GenesisState> for VirtualPointerState {
    fn bind(
        _state: &mut GenesisState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrVirtualPointerManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, (), GenesisState> for VirtualPointerState {
    fn request(
        state: &mut GenesisState,
        client: &Client,
        _resource: &ZwlrVirtualPointerManagerV1,
        request: zwlr_virtual_pointer_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        match request {
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointer { seat: _, id } => {
                Self::create_pointer(state, client, data_init, id, None);
            }
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointerWithOutput {
                seat: _,
                output,
                id,
            } => {
                Self::create_pointer(state, client, data_init, id, output);
            }
            zwlr_virtual_pointer_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut GenesisState,
        _client: ClientId,
        _resource: &ZwlrVirtualPointerManagerV1,
        _data: &(),
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerV1, (), GenesisState> for VirtualPointerState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ZwlrVirtualPointerV1,
        request: zwlr_virtual_pointer_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        match request {
            zwlr_virtual_pointer_v1::Request::Motion { time, dx, dy } => {
                Self::motion(state, resource, time, dx, dy);
            }
            zwlr_virtual_pointer_v1::Request::MotionAbsolute {
                time,
                x,
                y,
                x_extent,
                y_extent,
            } => {
                Self::motion_absolute(state, resource, time, x, y, x_extent, y_extent);
            }
            zwlr_virtual_pointer_v1::Request::Button {
                time,
                button,
                state: button_state,
            } => {
                Self::button(state, resource, time, button, button_state);
            }
            zwlr_virtual_pointer_v1::Request::Axis { time, axis, value } => {
                Self::axis(state, resource, time, axis, value);
            }
            zwlr_virtual_pointer_v1::Request::Frame => {
                Self::frame(state, resource);
            }
            zwlr_virtual_pointer_v1::Request::AxisSource { axis_source } => {
                Self::axis_source(state, resource, axis_source);
            }
            zwlr_virtual_pointer_v1::Request::AxisStop { time, axis } => {
                Self::axis_stop(state, resource, time, axis);
            }
            zwlr_virtual_pointer_v1::Request::AxisDiscrete {
                time,
                axis,
                value,
                discrete,
            } => {
                Self::axis_discrete(state, resource, time, axis, value, discrete);
            }
            zwlr_virtual_pointer_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        client: ClientId,
        resource: &ZwlrVirtualPointerV1,
        _data: &(),
    ) {
        Self::pointer_destroyed(state, client, resource);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::{Point, Rectangle, Size};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    fn test_client(
        display: &mut smithay::reexports::wayland_server::Display<GenesisState>,
    ) -> Client {
        let (a, _b) = UnixStream::pair().unwrap();
        display.handle().insert_client(a, Arc::new(())).unwrap()
    }

    #[test]
    fn absolute_location_scales_into_union() {
        let union = Rectangle::new(Point::from((100, 50)), Size::from((800, 600)));
        assert_eq!(
            absolute_location(500, 250, 1000, 500, union).unwrap(),
            Point::from((500.0, 350.0))
        );
        assert_eq!(
            absolute_location(0, 0, 1000, 500, union).unwrap(),
            Point::from((100.0, 50.0))
        );
        assert_eq!(
            absolute_location(1000, 500, 1000, 500, union).unwrap(),
            Point::from((900.0, 650.0))
        );
    }

    #[test]
    fn absolute_location_zero_extent_ignored() {
        let union = Rectangle::new(Point::from((0, 0)), Size::from((800, 600)));
        assert!(absolute_location(1, 1, 0, 500, union).is_none());
        assert!(absolute_location(1, 1, 1000, 0, union).is_none());
    }

    #[test]
    fn pending_axis_accumulates_and_takes() {
        let mut pending = PendingAxis::default();
        assert!(pending.take().is_none());
        pending.axis(Axis::Vertical, 10.0, 100);
        pending.axis_discrete(Axis::Vertical, 10.0, 120, 101);
        pending.axis_source(AxisSource::Wheel);
        pending.axis(Axis::Horizontal, -5.0, 102);
        let frame = pending.take().unwrap();
        assert_eq!(frame.vertical, Some(10.0));
        assert_eq!(frame.vertical_v120, Some(120));
        assert_eq!(frame.horizontal, Some(-5.0));
        assert_eq!(frame.source, Some(AxisSource::Wheel));
        assert_eq!(frame.time, 102);
        assert!(!frame.horizontal_stop && !frame.vertical_stop);
        assert!(pending.take().is_none());
    }

    #[test]
    fn pending_axis_stop_marks_and_resets() {
        let mut pending = PendingAxis::default();
        pending.axis_stop(Axis::Vertical, 200);
        let frame = pending.take().unwrap();
        assert!(frame.vertical_stop);
        assert!(!frame.horizontal_stop);
        assert_eq!(frame.time, 200);
        assert!(pending.take().is_none());
    }

    #[test]
    fn session_starts_on_first_note_and_ends_on_last_release() {
        let mut display =
            smithay::reexports::wayland_server::Display::<GenesisState>::new().unwrap();
        let client = test_client(&mut display);
        let mut remote = RemoteState::new();
        let (id, started, kinds) = remote.note_pointer(&client, 7, "zwlr_virtual_pointer_v1");
        assert!(started);
        assert_eq!(kinds, vec!["pointer"]);
        let (id2, started2, kinds2) =
            remote.note_capture(&client, 8, "ext_image_copy_capture_session_v1");
        assert_eq!(id2, id);
        assert!(!started2);
        assert_eq!(kinds2, vec!["pointer", "capture"]);
        // Releasing the pointer does not end the session (the
        // capture is still held).
        assert!(remote.release_pointer(client.id()).is_none());
        assert_eq!(remote.sessions().len(), 1);
        // Releasing the capture ends it.
        assert_eq!(remote.release_capture(client.id()), Some(id));
        assert!(remote.sessions().is_empty());
    }

    #[test]
    fn sessions_are_per_client_and_ids_increase() {
        let mut display =
            smithay::reexports::wayland_server::Display::<GenesisState>::new().unwrap();
        let client_a = test_client(&mut display);
        let client_b = test_client(&mut display);
        let mut remote = RemoteState::new();
        let (id_a, _, _) = remote.note_pointer(&client_a, 7, "zwlr_virtual_pointer_v1");
        let (id_b, started_b, _) = remote.note_pointer(&client_b, 9, "zwlr_virtual_pointer_v1");
        assert!(started_b);
        assert_ne!(id_a, id_b);
        assert!(id_b > id_a);
        assert_eq!(remote.sessions().len(), 2);
        // Revoking A leaves B alone.
        let revoked = remote.revoke(id_a).unwrap();
        assert_eq!(revoked.client_id, client_a.id());
        assert_eq!(remote.sessions().len(), 1);
        assert_eq!(remote.sessions()[0].id, id_b);
        // Unknown revoke → None.
        assert!(remote.revoke(999_999).is_none());
    }
}
