// SPDX-License-Identifier: GPL-3.0-or-later
//! Runtime bridge — the versioned surface ↔ Runtime-session association.
//!
//! Stage 2's part of the Runtime↔compositor interface (see
//! COMPOSITOR_PLAN.md, Stage 2 milestone 6: "the compositor associates that
//! surface with a Runtime session", and milestone 10: "the Runtime records
//! the stopped state").
//!
//! What exists in Stage 2:
//!
//! * [`SessionId`] — the opaque id of a Runtime session. Until the Runtime
//!   exists and passes real session ids over the bridge socket (Stage 4),
//!   the id is derived deterministically from the client pid:
//!   `runtime:<pid>`. That derivation is provisional and documented here,
//!   not a Runtime API: no Runtime behaviour is invented.
//! * [`SessionAssociation`] — the record for one surface: protocol version,
//!   session id, surface id, app id, client pid. [`associate`] emits the
//!   `SESSION ASSOCIATED` marker; [`disassociate`] emits `SESSION STOPPED`.
//!   Those markers are the record the (future) Runtime consumes: the
//!   compositor writes them, the Runtime reads them. The Runtime itself
//!   recording the stopped state is a Stage 4+ consumer of this record.
//! * The bridge socket (see `backend.rs`): a Unix socket speaking
//!   newline-delimited JSON, protocol version [`BRIDGE_PROTOCOL_VERSION`],
//!   with the Stage 2 op set (`ping`, `close`) plus the Stage 4 adoption
//!   ops (`adopt`, `move`, `resize`, `release` — see `adoption.rs`).
//!   The op set is additive within the version, and the socket path and
//!   auth story (`SO_PEERCRED`, same-uid peer, mode 0600) are the plan's;
//!   Stage 4 adds pid-binding to the known Runtime pid (see
//!   `--runtime-pid` and `BridgeServer::bind`). Screen capture adds the
//!   `capture` op (see `capture.rs` for the readback and the S3 rule):
//!   `{"v": 1, "op": "capture"}` renders the scene once into an
//!   offscreen target and writes `/data/screen/latest.png` (overwritten
//!   on every capture — S4 keeps exactly one frame), replying
//!   `{"ok": true, "op": "capture", "width": <w>, "height": <h>,
//!   "path": "<path>"}`. An optional absolute `"path"` overrides the
//!   output (for tests — the CI user cannot write `/data`); a
//!   relative or empty path is `"malformed request"`. The reply is
//!   deferred one loop iteration: the handler only records the
//!   request, and the backend resolves it after the next render, so
//!   the reply arrives on the same connection shortly after the
//!   request. When a sensitive surface is visible the op refuses
//!   outright (`{"ok": false, "error": "refused: sensitive surface"}`)
//!   and writes nothing, leaving the last good frame untouched.
//!   Menus add `menu-set` / `menu-clear` / `menu-open` / `menu-close`
//!   (see `menu.rs`): one menu per op, the bridge's 4 KB line cap
//!   forcing the shape. The events `menu-picked` / `menu-dismissed` /
//!   `focus-changed` ride the `chromium_died` unsolicited-event
//!   pattern (`pending_bridge_events`, drained by `poll`).
//!   The session lock adds the `lock-status` op (see
//!   `session_lock.rs`): `{"v": 1, "op": "lock-status"}` replies
//!   `{"ok": true, "op": "lock-status", "locked": <bool>}` — the
//!   locked-state query every lock consumer (AI, relay, capture)
//!   asks instead of tracking the protocol itself. It takes no
//!   session and never engages or releases the lock. The supervisor
//!   recovery (A3) adds `supervisor-unlock` (see `session_lock.rs`):
//!   `{"v": 1, "op": "supervisor-unlock"}` unlocks a session whose
//!   lock client died with no live lock surface — the same unlock the
//!   client itself would have taken. It is honored only from the
//!   supervisor (the Runtime, pid-bound at launch via `--runtime-pid`):
//!   without a runtime pid there is no supervisor identity and the op
//!   is refused outright, and any other peer is refused too
//!   (fail-closed — an unverified request is never honored). A live
//!   lock surface refuses it as well (`"lock client alive"`): the
//!   supervisor cannot unlock a lock screen that is still up.
//!   HDMI extend adds `display-mode` / `display-status` (see
//!   `display.rs`): `{"v": 1, "op": "display-mode", "mode":
//!   "extend", "side": "right"}` arms extend (side defaults to
//!   right; `"mirror"` arms mirror), replying the mode in effect;
//!   `display-status` replies the mode plus every output's name,
//!   space geometry, and which is primary. Each output also carries
//!   the game-present truth the engine's adaptive layer keys on:
//!   exact refresh (`refresh_mhz`, 59940 ≠ 60000), kernel driver
//!   name/version, HDR capability/signalling/peak/EOTFs, VRR
//!   supported/enabled/range (absent range = unknown, never
//!   guessed), and the last kernel page-flip sequence + monotonic
//!   timestamp. All additive within protocol v1.
//!
//! What does NOT exist yet (documented next steps, not silent gaps):
//!
//! * No Runtime process, so nothing consumes the markers yet and no
//!   session id arrives from the Runtime — except through the bridge
//!   ops themselves, which is how the adoption check drives it.
//! * No separate `register` op: a Runtime (re)connection is itself the
//!   re-registration (see `BridgeServer::poll`).

use crate::marker;

/// The bridge protocol version. Every bridge message carries `"v": 1`.
/// Ops are additive within a version; a version bump is a deliberate,
/// documented change, not drift.
pub const BRIDGE_PROTOCOL_VERSION: u32 = 1;

/// The Unix socket path, relative to `$XDG_RUNTIME_DIR`.
/// Mirrors the plan's `/run/sevyn-compositor.sock` (on SevynOS
/// `$XDG_RUNTIME_DIR` is `/run/user/<uid>`; the plan's `/run/...` path is
/// the same socket seen from the system side).
pub const BRIDGE_SOCKET_NAME: &str = "sevyn-compositor.sock";

/// The opaque id of a Runtime session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(pub String);

impl SessionId {
    /// Provisional derivation (see the module docs): until the Runtime
    /// passes real session ids, a session is identified by its client pid.
    pub fn for_client_pid(pid: u32) -> Self {
        SessionId(format!("runtime:{pid}"))
    }

    /// Fallback when the client pid is unknown (should not happen for a
    /// local Wayland client; kept so association never silently fails).
    pub fn unknown(surface_id: u64) -> Self {
        SessionId(format!("runtime:unknown-{surface_id}"))
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One surface ↔ session association, at bridge protocol version 1.
/// (The version itself lives in [`BRIDGE_PROTOCOL_VERSION`]; the record
/// is always written at the current version.)
#[derive(Debug, Clone)]
pub struct SessionAssociation {
    pub session: SessionId,
    /// The compositor's surface id (see `surface_registry`).
    pub surface_id: u64,
    /// The client's `xdg_toplevel` app id, when it has set one.
    pub app_id: String,
    /// The client's pid from the Wayland connection credentials.
    pub pid: Option<u32>,
}

/// Record a new association: emit the `SESSION ASSOCIATED` marker.
pub fn associate(association: &SessionAssociation) {
    marker!(
        "SESSION ASSOCIATED session={} surface={} app_id={} pid={}",
        association.session,
        association.surface_id,
        if association.app_id.is_empty() {
            "(none)"
        } else {
            &association.app_id
        },
        association
            .pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "(unknown)".to_string())
    );
}

/// Record the end of an association: emit the `SESSION STOPPED` marker.
///
/// `reason` is `closed` when the Shell asked for the close through the
/// bridge, `disconnected` when the client went away on its own. The
/// Runtime consumes this marker to record the stopped state (ADR-0006
/// milestone 10); until the Runtime exists, the marker is the record.
pub fn disassociate(session: &SessionId, surface_id: u64, reason: &str) {
    marker!("SESSION STOPPED session={session} surface={surface_id} reason={reason}");
}
// The bridge socket server: the Unix socket the Runtime talks to.
// (Moved here from backend.rs in Stage 3 so the standalone backend can
// serve the same channel; the protocol is unchanged.)

use std::{
    io::{Read, Write},
    os::unix::{
        io::{AsRawFd, BorrowedFd, OwnedFd},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use crate::{diag, server::GenesisState};
use smithay::{reexports::wayland_server::Resource, wayland::text_input::TextInputSeat};

/// The full `SO_PEERCRED` credentials of the peer on a Unix socket.
fn peer_cred(stream: &UnixStream) -> Option<libc::ucred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ret = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if ret == 0 {
        Some(cred)
    } else {
        None
    }
}

/// A content rect in Browser-window-local coordinates, as sent by the
/// Runtime in `adopt` / `move` / `resize`.
#[derive(Debug, Clone, Copy, Deserialize)]
struct RectJson {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// One bridge request (one JSON object per line).
#[derive(Debug, Deserialize)]
struct BridgeRequest {
    /// Must equal [`BRIDGE_PROTOCOL_VERSION`].
    v: u32,
    op: String,
    /// The session to act on (required for `close`, `adopt`, `move`,
    /// `resize`, `release`).
    session: Option<String>,
    /// The Chromium pid, for `adopt` only.
    chromium_pid: Option<u32>,
    /// Adoption kind for `adopt`/`move`/`resize`/`release`:
    /// absent or "browser" = Chromium into Browser; "game" =
    /// sevyn-gamed swapchain surface into the app window rect.
    kind: Option<String>,
    /// The content rect, for `adopt` / `move` / `resize` only.
    rect: Option<RectJson>,
    /// The output path, for `capture` only (absolute; the default is
    /// [`crate::capture::DEFAULT_CAPTURE_PATH`]).
    path: Option<String>,
    /// The menu object (`menu-set`) or menu id string (`menu-open` by
    /// id). A `serde_json::Value` because the field is an object for
    /// `menu-set` and a string for `menu-open` — one field name, two
    /// shapes, interpreted per op (see `menu.rs`).
    menu: Option<serde_json::Value>,
    /// Inline items (`menu-open` for an ad-hoc popup).
    items: Option<Vec<crate::menu::MenuItem>>,
    /// The anchor (`menu-open` only) / the frame origin
    /// (`window-move` only). The `menu-open` anchor is
    /// surface-local — the pointer position inside the opener's
    /// own window; Genesis translates it by the opener window's
    /// origin before placing the menu (see `menu.rs`
    /// `menu_anchor_global`).
    x: Option<i32>,
    /// The anchor (`menu-open` only) / the frame origin
    /// (`window-move` only). Surface-local, as `x`.
    y: Option<i32>,
    /// The surface id, for the `window-*` ops only: the exact window
    /// to act on. When absent the op resolves by `session` instead
    /// (see `window_ops.rs`).
    surface_id: Option<u64>,
    /// Fullscreen on / off, for `window-fullscreen` only.
    fullscreen: Option<bool>,
    /// Always-on-top on / off, for `window-always-on-top` only.
    always_on_top: Option<bool>,
    /// Text input active / inactive, for `text-input-active` only
    /// (gap unit 18).
    active: Option<bool>,
    /// The snap direction, for `window-snap` only (`"left"` /
    /// `"right"` / `"top"` / `"bottom"` / `"top-left"` /
    /// `"top-right"` / `"bottom-left"` / `"bottom-right"`).
    direction: Option<String>,
    /// The display mode, for `display-mode` only (`"mirror"` /
    /// `"extend"`).
    mode: Option<String>,
    /// The extend side, for `display-mode` only (`"left"` /
    /// `"right"`; defaults to `"right"`).
    side: Option<String>,
    /// The output name, for `display-output` only (`"SEVYN-2"`).
    output: Option<String>,
    /// The mode width, for `display-output` only / the content width,
    /// for `window-resize` only.
    w: Option<u16>,
    /// The mode height, for `display-output` only / the content
    /// height, for `window-resize` only.
    h: Option<u16>,
    /// The workspace index, for `workspace-switch` /
    /// `workspace-move-window` only. An `i32` (not `usize`) so a
    /// negative index deserializes and is refused as "malformed
    /// request" instead of failing the whole line's parse.
    index: Option<i32>,
    /// Animations on / off, for `animation-config` only.
    enabled: Option<bool>,
    /// The base animation duration in ms, for `animation-config`
    /// only (refused above 2000 ms — see
    /// `MAX_ANIMATION_DURATION_MS`).
    duration_ms: Option<u32>,
    /// The animation curve name, for `animation-config` only
    /// (`"ease-out"` / `"ease-in"` / `"ease-in-out"` / `"linear"`).
    curve: Option<String>,
    /// The accessibility settings object, for `accessibility-set`
    /// only (see `accessibility.rs` `apply_accessibility_set`).
    accessibility: Option<serde_json::Value>,
    /// The lid policy, for `power-lid-policy` only (`"sleep"` /
    /// `"clamshell"`) / the placement policy, for
    /// `placement-policy` only (`"cascade"` / `"center"`).
    policy: Option<String>,
    /// The accent color, for `menu-appearance` only (`"#RRGGBB"`).
    accent: Option<String>,
    /// The lid state, for `lid-simulate` only (`true` = closed).
    closed: Option<bool>,
    /// A simulated external display, for `lid-simulate` only (test
    /// hook — see `power.rs`).
    external: Option<bool>,
    /// The suspend reason, for `power-suspend` only (free text;
    /// defaults to `"bridge"`).
    reason: Option<String>,
    /// The idle-suspend threshold on battery in seconds, for
    /// `power-policy-set` only. `0` means never idle-suspend on
    /// battery; refused above `MAX_IDLE_TIMEOUT_SECS` (one day).
    /// Absent keeps the current value.
    idle_suspend_battery_secs: Option<u64>,
    /// The idle-suspend threshold on AC power in seconds, for
    /// `power-policy-set` only. `0` means never idle-suspend on
    /// AC; refused above `MAX_IDLE_TIMEOUT_SECS` (one day).
    /// Absent keeps the current value.
    idle_suspend_ac_secs: Option<u64>,
    /// What a lid close does, for `power-policy-set` only
    /// (`"suspend"` / `"lock"` / `"ignore"`). Absent keeps the
    /// current value.
    lid_action: Option<String>,
    /// The remote session id, for `remote-revoke` only.
    remote_session: Option<u64>,
    /// HDR signalling on / off, for `color-set` only.
    hdr: Option<bool>,
    /// The keyboard layout, for `xkb-layout` only (e.g. `"de"`).
    /// Required; `variant` / `model` / `options` below are
    /// optional and keep their current value when omitted.
    layout: Option<String>,
    /// The keyboard variant, for `xkb-layout` only.
    variant: Option<String>,
    /// The keyboard model, for `xkb-layout` only.
    model: Option<String>,
    /// The keyboard options, for `xkb-layout` only.
    options: Option<String>,
    /// The idle timeout in seconds, for `idle-timeout` only.
    /// `0` means never power off for idle; refused above
    /// `MAX_IDLE_TIMEOUT_SECS` (one day).
    timeout_secs: Option<u64>,
    /// DPMS on / off, for `dpms-set` only (`true` = hold on,
    /// `false` = hold off). Absent (with `auto` absent) is a
    /// malformed request.
    on: Option<bool>,
    /// Clear the explicit DPMS policy, for `dpms-set` only
    /// (`true` = back to idle-driven).
    auto: Option<bool>,
    /// The key-repeat rate (repeats/sec, 0 disables), for
    /// `key-repeat-set` only; omitted keeps the current value.
    repeat_rate: Option<i32>,
    /// The key-repeat delay in ms, for `key-repeat-set` only;
    /// omitted keeps the current value.
    repeat_delay_ms: Option<i32>,
    /// Blur region id / radius, for `backdrop-blur` only.
    /// Also the shortcut id, for `global-shortcuts-unbind` only
    /// (absent unbinds the session's whole set).
    id: Option<String>,
    radius: Option<f32>,
    /// The shortcuts to bind, for `global-shortcuts-bind` only
    /// (portal shape — see `global_shortcuts.rs`).
    shortcuts: Option<Vec<crate::global_shortcuts::ShortcutRequest>>,
    /// Floating exception on / off, for `window-float` only.
    floating: Option<bool>,
    /// The warp aim, for `pointer-warp` only (`"focused-window"` /
    /// `"primary-output"`; absent aims by `x`/`y`, `surface_id` /
    /// `session`, or `output` — see `pointer_warp.rs`).
    target: Option<String>,
    /// The server-drag payload, for `drag-start` only (see
    /// `drag.rs`).
    drag: Option<crate::drag::ServerDragRequest>,
}

/// One output in a `display-status` reply.
#[derive(Debug, Serialize)]
struct DisplayStatusOutput {
    name: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    primary: bool,
    /// The mode width in effect (physical pixels).
    mode_w: u16,
    /// The mode height in effect (physical pixels).
    mode_h: u16,
    /// The mode refresh rate in effect (Hz, rounded down from
    /// millihertz for existing readers).
    refresh: u32,
    /// The exact mode refresh rate in millihertz (59940 for a
    /// 59.94 Hz mode). This is the value benchmark profiles key
    /// on; `refresh` alone would collide 59.94 with 60.
    refresh_mhz: u32,
    /// The fractional output scale in effect (read-only in P5;
    /// fractional since C3 — a JSON number, 1.5 for a 1.5x scale).
    scale: f64,
    /// Whether the output is enabled (Phase C2 — a disabled
    /// output is powered off and unmapped; its geometry below is
    /// its stored location + logical size, not a live mapping).
    enabled: bool,
    /// EDID identity, when the connector reported one.
    #[serde(skip_serializing_if = "Option::is_none")]
    make: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    serial: Option<String>,
    /// Every mode the output reports (empty in nested mode — no
    /// DRM output is claimed there, so there is no mode list).
    modes: Vec<DisplayStatusMode>,
    /// Whether the connector advertises adaptive sync.
    vrr_capable: bool,
    /// Whether VRR can actually be enabled here: connector
    /// `vrr_capable` AND a CRTC `VRR_ENABLED` property. A capable
    /// connector without the CRTC switch reports `false` —
    /// honestly unsupported, not promised.
    vrr_supported: bool,
    /// The VRR state last applied to the CRTC, absent until the
    /// first apply (the fixed-refresh desktop baseline).
    #[serde(skip_serializing_if = "Option::is_none")]
    vrr_enabled: Option<bool>,
    /// Adaptive-sync window in hertz from the EDID range limits,
    /// present only when VRR is supported and the sink reported a
    /// range. Absent means unknown, never guessed.
    #[serde(skip_serializing_if = "Option::is_none")]
    vrr_min_hz: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vrr_max_hz: Option<u16>,
    /// The VRR override in effect: `true`/`false` when forced via
    /// `display-vrr`, absent when auto (fullscreen/game-driven).
    #[serde(skip_serializing_if = "Option::is_none")]
    vrr_forced: Option<bool>,
    /// Whether the sink can take an HDR signal (EDID PQ/HLG +
    /// Type-1 metadata) — the tonemap target decision input.
    hdr_capable: bool,
    /// Whether HDR is currently signalled on this output.
    hdr_signalled: bool,
    /// Sink-desired peak luminance in cd/m² when HDR-capable and
    /// the EDID states a preference; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    hdr_peak_luminance: Option<u16>,
    /// HDR EOTFs the sink accepts (`"pq"` / `"hlg"`), empty when
    /// not HDR-capable.
    hdr_eotfs: Vec<String>,
    /// Kernel graphics driver behind this output, absent when the
    /// version query failed (nested mode has no DRM device).
    #[serde(skip_serializing_if = "Option::is_none")]
    driver: Option<DisplayStatusDriver>,
    /// Frames the kernel has presented on this output since claim.
    present_frames: u64,
    /// Kernel page-flip sequence of the last presented frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    present_sequence: Option<u32>,
    /// `CLOCK_MONOTONIC` nanoseconds of the last presented frame,
    /// when the kernel timestamped it in that domain. The DRS
    /// pacing ground truth for bridge readers.
    #[serde(skip_serializing_if = "Option::is_none")]
    present_monotonic_ns: Option<u64>,
}

/// The kernel driver in a `display-status` reply: the
/// benchmark-profile identity component a driver update changes.
#[derive(Debug, Serialize)]
struct DisplayStatusDriver {
    name: String,
    /// `major.minor.patchlevel`.
    version: String,
    date: String,
}

/// One reported mode in a `display-status` reply.
#[derive(Debug, Serialize)]
struct DisplayStatusMode {
    w: u16,
    h: u16,
    refresh: u32,
    /// Exact refresh in millihertz (see `DisplayStatusOutput`).
    refresh_mhz: u32,
    preferred: bool,
}

/// One output's color state in a `color-state` / `color-set` reply
/// (C17): the target the compositor converts surfaces to on that
/// output, plus whether the display can do HDR at all (from its
/// EDID — an SDR display refuses `color-set` with `hdr: true`).
#[derive(Debug, Serialize)]
struct ColorStateJson {
    name: String,
    /// Whether the output is HDR-signalled (PQ/BT.2020 target).
    hdr: bool,
    /// Whether the display reports HDR capability (EDID).
    hdr_capable: bool,
    /// The target primaries (`"bt2020"` / `"srgb"`).
    primaries: String,
    /// The target EOTF (`"pq"` / `"srgb"`).
    eotf: String,
    /// The target peak luminance in cd/m².
    peak_luminance: u16,
}

/// One bridge response (one JSON object per line).
#[derive(Debug, Serialize)]
struct BridgeResponse {
    v: u32,
    ok: bool,
    op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// The captured frame width, for `capture` success only.
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    /// The captured frame height, for `capture` success only.
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    /// The PNG that was written, for `capture` success only.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    /// The locked state, for `lock-status` only (see `session_lock.rs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    locked: Option<bool>,
    /// The display mode, for `display-mode` / `display-status`
    /// only (`"mirror"` / `"extend"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    /// The extend side, for `display-status` only (`"left"` /
    /// `"right"`; absent in mirror mode).
    #[serde(skip_serializing_if = "Option::is_none")]
    side: Option<String>,
    /// The outputs, for `display-status` only: name, space
    /// geometry, and which is primary.
    #[serde(skip_serializing_if = "Option::is_none")]
    outputs: Option<Vec<DisplayStatusOutput>>,
    /// The window's state, for the `window-*` ops only (see
    /// `window_ops::WindowStatus`): the resulting state after the
    /// op, or the observed state for `window-status`.
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<crate::window_ops::WindowStatus>,
    /// The tiled windows' states, for `window-tile` only (see
    /// `window_ops::WindowStatus`): the resulting states of the
    /// windows the tile arranged, in workspace order.
    #[serde(skip_serializing_if = "Option::is_none")]
    windows: Option<Vec<crate::window_ops::WindowStatus>>,
    /// The workspace list, for the `workspace-*` ops only (see
    /// `workspaces::WorkspaceList`): the resulting state after the
    /// op, or the observed state for `workspace-list`.
    #[serde(skip_serializing_if = "Option::is_none")]
    workspaces: Option<crate::workspaces::WorkspaceList>,
    /// The current workspace index, for the `workspace-*` ops only.
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<usize>,
    /// The client pid, for `force-kill` only: the pid the supervisor
    /// should SIGKILL. Absent when the session id carries no pid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    /// The animation config, for `animation-config` only (C9): the
    /// config in effect after the op.
    #[serde(skip_serializing_if = "Option::is_none")]
    animation: Option<AnimationConfigJson>,
    /// Whether the OSK is summoned, for the `osk-show` /
    /// `osk-hide` / `osk-state` ops only (Phase C12).
    #[serde(skip_serializing_if = "Option::is_none")]
    summoned: Option<bool>,
    /// The tablets, for the `tablet-state` op only (Phase C13):
    /// one entry per registered tablet, each with the tools last
    /// seen on it. Empty when no tablet is connected.
    #[serde(skip_serializing_if = "Option::is_none")]
    tablets: Option<Vec<crate::tablet::TabletStatusJson>>,
    /// The accessibility state, for the `accessibility-state` /
    /// `accessibility-set` ops only (Phase C14): the full state
    /// plus the current focus.
    #[serde(skip_serializing_if = "Option::is_none")]
    accessibility: Option<crate::accessibility::AccessibilityStateJson>,
    /// The power state, for the `power-state` / `power-suspend` /
    /// `power-lid-policy` / `power-policy-set` / `lid-simulate`
    /// ops only (Phase C15): lid, policy, phase, counts, DPMS,
    /// idle-suspend thresholds, lid action, AC state.
    #[serde(skip_serializing_if = "Option::is_none")]
    power: Option<crate::power::PowerStateJson>,
    /// The remote sessions, for the `remote-state` /
    /// `remote-revoke` ops only (Phase C16): the live sessions
    /// with their kinds + counts.
    #[serde(skip_serializing_if = "Option::is_none")]
    remote: Option<crate::remote::RemoteStateJson>,
    /// The color states, for the `color-state` / `color-set` ops
    /// only (Phase C17): one entry per output.
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<Vec<ColorStateJson>>,
    /// The keyboard layout, for the `xkb-state` / `xkb-layout`
    /// ops only (Phase C18).
    #[serde(skip_serializing_if = "Option::is_none")]
    xkb: Option<crate::xkb::XkbStateJson>,
    /// The idle + DPMS state, for the `idle-state` /
    /// `idle-timeout` / `dpms-state` / `dpms-set` ops only
    /// (Phase C18): the global timeout + one entry per output.
    #[serde(skip_serializing_if = "Option::is_none")]
    idle: Option<crate::idle::IdleStateJson>,
    /// The shortcut results / bindings, for the
    /// `global-shortcuts-*` ops only (see `global_shortcuts.rs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    shortcuts: Option<Vec<crate::global_shortcuts::ShortcutJson>>,
    /// Where the pointer is / landed, for `pointer-warp` /
    /// `pointer-state` only (see `pointer_warp.rs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pointer: Option<crate::pointer_warp::PointerJson>,
    /// Whether persistent tiling mode is on, for `tiling-mode` /
    /// `tiling-state` only (see `tiling.rs`); `current` carries
    /// the workspace index and `windows` its windows' states.
    #[serde(skip_serializing_if = "Option::is_none")]
    tiling: Option<bool>,
    /// The drag state, for `drag-start` / `drag-state` only (see
    /// `drag.rs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    drag: Option<crate::drag::DragStateJson>,
}

/// The animation config, for `animation-config` replies (C9): the
/// config in effect after the op. `curve` is the configured
/// override's name, or `"default"` when each kind uses its own
/// default curve.
#[derive(Debug, Serialize)]
struct AnimationConfigJson {
    enabled: bool,
    duration_ms: u32,
    curve: String,
}

impl BridgeResponse {
    fn ok(op: &str, session: Option<String>) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn err(op: &str, error: &str) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: false,
            op: op.to_string(),
            session: None,
            error: Some(error.to_string()),
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn lock_status_ok(op: &str, locked: bool) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: Some(locked),
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn capture_ok(width: u32, height: u32, path: &str) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: "capture".to_string(),
            session: None,
            error: None,
            width: Some(width),
            height: Some(height),
            path: Some(path.to_string()),
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `display-mode` / `display-status` / `display-output`
    /// reply: the mode in effect, the extend side (status only —
    /// the mode switch itself carries no side, and the output op
    /// reports the arrangement, not a side), plus the outputs
    /// (status only — the mode switch and the output op carry no
    /// output list).
    fn display_ok(
        op: &str,
        mode: &str,
        side: Option<&str>,
        outputs: Option<Vec<DisplayStatusOutput>>,
    ) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: Some(mode.to_string()),
            side: side.map(|s| s.to_string()),
            outputs,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `window-*` reply: the window's resulting (or observed)
    /// state (see `window_ops::WindowStatus`).
    fn window_ok(
        op: &str,
        session: Option<String>,
        status: crate::window_ops::WindowStatus,
    ) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: Some(status),
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `window-tile` reply: the tiled windows' resulting states
    /// (see `window_ops::WindowStatus`), in workspace order.
    fn windows_ok(op: &str, windows: Vec<crate::window_ops::WindowStatus>) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: Some(windows),
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `tiling-mode` / `tiling-state` reply: the mode in
    /// effect for one workspace (`tiling` + `current` = its
    /// index) and its windows' resulting states.
    fn tiling_ok(op: &str, status: crate::tiling::TilingStatus) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: Some(status.windows),
            workspaces: None,
            current: Some(status.workspace),
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: Some(status.enabled),
            drag: None,
        }
    }

    /// The `workspace-*` reply: the resulting (or observed)
    /// workspace list (see `workspaces::WorkspaceList`).
    fn workspace_ok(op: &str, list: crate::workspaces::WorkspaceList) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: Some(list.clone()),
            current: Some(list.current),
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `force-kill` reply: the session and the client pid the
    /// supervisor should SIGKILL.
    fn force_kill_ok(session: String, pid: Option<u32>) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: "force-kill".to_string(),
            session: Some(session),
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `animation-config` reply (C9): the config in effect
    /// after the op.
    fn animation_ok(config: &crate::animation::AnimationConfig) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: "animation-config".to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: Some(AnimationConfigJson {
                enabled: config.enabled,
                duration_ms: config.duration_ms,
                curve: config
                    .curve
                    .map(|curve| curve.name().to_string())
                    .unwrap_or_else(|| "default".to_string()),
            }),
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn osk_ok(op: &str, summoned: bool) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: Some(summoned),
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn tablet_ok(op: &str, tablets: Vec<crate::tablet::TabletStatusJson>) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: Some(tablets),
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn accessibility_ok(op: &str, state: crate::accessibility::AccessibilityStateJson) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: Some(state),
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn power_ok(op: &str, state: crate::power::PowerStateJson) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: Some(state),
            remote: None,
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    fn remote_ok(op: &str, state: crate::remote::RemoteStateJson) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: Some(state),
            color: None,
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `color-state` / `color-set` reply: one color state per
    /// output (C17).
    fn color_ok(op: &str, color: Vec<ColorStateJson>) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: Some(color),
            xkb: None,
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `xkb-state` / `xkb-layout` reply: the current keyboard
    /// layout (C18).
    fn xkb_ok(op: &str, xkb: crate::xkb::XkbStateJson) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: Some(xkb),
            idle: None,
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }

    /// The `idle-state` / `idle-timeout` / `dpms-state` /
    /// `dpms-set` reply: the global timeout + one entry per
    /// output (C18).
    fn idle_ok(op: &str, idle: crate::idle::IdleStateJson) -> Self {
        Self {
            v: BRIDGE_PROTOCOL_VERSION,
            ok: true,
            op: op.to_string(),
            session: None,
            error: None,
            width: None,
            height: None,
            path: None,
            locked: None,
            mode: None,
            side: None,
            outputs: None,
            window: None,
            windows: None,
            workspaces: None,
            current: None,
            pid: None,
            animation: None,
            summoned: None,
            tablets: None,
            accessibility: None,
            power: None,
            remote: None,
            color: None,
            xkb: None,
            idle: Some(idle),
            shortcuts: None,
            pointer: None,
            tiling: None,
            drag: None,
        }
    }
}

impl BridgeResponse {
    /// The `global-shortcuts-*` reply: per-shortcut results for
    /// bind, the live bindings for list/unbind.
    fn shortcuts_ok(
        op: &str,
        session: Option<String>,
        shortcuts: Vec<crate::global_shortcuts::ShortcutJson>,
    ) -> Self {
        let mut response = Self::ok(op, session);
        response.shortcuts = Some(shortcuts);
        response
    }

    /// The `pointer-warp` / `pointer-state` reply.
    fn pointer_ok(op: &str, pointer: crate::pointer_warp::PointerJson) -> Self {
        let mut response = Self::ok(op, None);
        response.pointer = Some(pointer);
        response
    }

    fn drag_ok(op: &str, drag: crate::drag::DragStateJson) -> Self {
        let mut response = Self::ok(op, None);
        response.drag = Some(drag);
        response
    }
}

/// Serialise a capture success reply. The backends build the reply
/// for a capture they resolved (see `capture.rs`); the JSON goes to
/// `GenesisState::capture_reply` and `BridgeServer::poll` drains it.
pub(crate) fn capture_ok_json(width: u32, height: u32, path: &str) -> String {
    serde_json::to_string(&BridgeResponse::capture_ok(width, height, path))
        .unwrap_or_else(|_| "{\"v\":1,\"ok\":true,\"op\":\"capture\"}".to_string())
}

/// Serialise a capture failure reply (readback / write error, or a
/// sensitive surface found at capture time).
pub(crate) fn capture_err_json(error: &str) -> String {
    serde_json::to_string(&BridgeResponse::err("capture", error))
        .unwrap_or_else(|_| "{\"v\":1,\"ok\":false,\"op\":\"capture\"}".to_string())
}

/// One connected bridge client, with its buffered input and output.
struct BridgeConnection {
    stream: UnixStream,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    /// The session this connection speaks for, derived from its pid at
    /// accept time (the same `runtime:<pid>` derivation the bridge ops
    /// use). When the connection drops, its menus are discarded with
    /// it (see `poll`).
    session: SessionId,
    /// The peer's pid from `SO_PEERCRED` at accept time, for the
    /// supervisor-only ops (`supervisor-unlock` — see
    /// `handle_bridge_request`): the op is honored only when this pid
    /// is the Runtime pid passed with `--runtime-pid`.
    peer_pid: u32,
    /// A dup of the stream's fd, kept so the standalone backend can
    /// watch the connection for readability (see
    /// [`BridgeServer::connection_watch_fds`]). It is a separate fd
    /// number from the stream's, so closing the stream in `poll`
    /// cannot recycle the number under a registered calloop source.
    watch_fd: OwnedFd,
}

/// Try to flush one connection's outbox (non-blocking). Returns true
/// if the connection is dead and must be dropped. A partial write
/// drains what went out and leaves the rest for the next poll;
/// WouldBlock is not an error.
fn flush_connection(connection: &mut BridgeConnection) -> bool {
    if connection.outgoing.is_empty() {
        return false;
    }
    match connection.stream.write(&connection.outgoing) {
        Ok(written) => {
            connection.outgoing.drain(..written);
            false
        }
        Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(_) => true,
    }
}

/// The bridge socket server. Shared by the nested and standalone
/// backends (both serve the same Runtime channel).
pub(crate) struct BridgeServer {
    listener: UnixListener,
    connections: Vec<BridgeConnection>,
    /// The socket path, for removal at shutdown.
    pub(crate) path: PathBuf,
    /// The Runtime pid passed with `--runtime-pid`, if any. When set,
    /// the bridge admits ONLY that pid (see `poll`); when unset, the
    /// Stage 2/3 same-uid auth stands.
    runtime_pid: Option<u32>,
    /// True once a Runtime connection has ever been accepted. The
    /// degraded transition (last connection drops) only fires after
    /// one has existed — a compositor that has never seen the Runtime
    /// is not degraded, it is just waiting.
    had_connection: bool,
}

impl BridgeServer {
    pub(crate) fn bind(
        runtime_dir: &std::path::Path,
        runtime_pid: Option<u32>,
    ) -> std::io::Result<Self> {
        let path = runtime_dir.join(BRIDGE_SOCKET_NAME);
        // A stale socket from a crashed run would make bind fail; remove
        // it first (a live compositor would still hold the file open, so
        // this only ever removes a dead socket).
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        // Mode 0600: only the platform user may talk to the compositor.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            listener,
            connections: Vec::new(),
            path,
            runtime_pid,
            had_connection: false,
        })
    }

    /// Accept pending connections (same-uid peers only; when
    /// `--runtime-pid` was given, only that pid) and serve one
    /// complete request line per connection per call. Never blocks.
    /// A duplicated fd for the listener, for calloop sources: the
    /// standalone backend polls this fd and calls [`Self::poll`] when it
    /// is readable. (A dup, not a borrow: the event loop owns the source
    /// while the server lives in the loop data.)
    pub(crate) fn poll_fd(&self) -> std::io::Result<std::os::unix::io::OwnedFd> {
        let borrowed = unsafe { BorrowedFd::borrow_raw(self.listener.as_raw_fd()) };
        borrowed.try_clone_to_owned()
    }

    /// One dup per live connection, for the standalone backend to
    /// watch: readability on a connection fd wakes the calloop loop,
    /// so a request on an existing connection is served promptly.
    /// Without this, the loop only wakes on the *listener* fd (a new
    /// connection) and a request sits until some other source — a
    /// pointer move, a client message — happens to fire. That is
    /// exactly what the first standalone adoption run showed: every
    /// bridge request timed out at the Runtime while the compositor
    /// only processed it once a QMP pointer move woke the loop.
    /// Each dup is a separate fd number from its stream's, keyed by
    /// the dup's own number (see `drm.rs`): closing the stream in
    /// `poll` cannot recycle the number under a registered source,
    /// and a fresh connection always gets a fresh dup number.
    pub(crate) fn connection_watch_fds(&self) -> Vec<OwnedFd> {
        self.connections
            .iter()
            .filter_map(|connection| connection.watch_fd.try_clone().ok())
            .collect()
    }

    /// Accept pending connections and serve one complete request line
    /// per connection per call. Never blocks. Also drains the state's
    /// queued bridge events (currently `chromium_died`) into every
    /// connected client, and tracks the Runtime's presence: when the
    /// last connection drops, the state goes degraded (the compositor
    /// keeps presenting the last scene but refuses new adoptions);
    /// when a connection arrives while degraded, the state recovers —
    /// the connection itself is the Runtime's re-registration (there
    /// is no separate register op in the v1 protocol).
    pub(crate) fn poll(&mut self, state: &mut GenesisState) {
        // Drain queued events first, so a `chromium_died` queued by
        // reconciliation in this same round reaches the Runtime on
        // this poll. Events are kept (capped) while no client is
        // connected, so a reconnecting Runtime still learns of them.
        if !self.connections.is_empty() && !state.pending_bridge_events.is_empty() {
            let events: Vec<String> = std::mem::take(&mut state.pending_bridge_events);
            for event in events {
                let mut bytes = event.into_bytes();
                bytes.push(b'\n');
                for connection in &mut self.connections {
                    connection.outgoing.extend_from_slice(&bytes);
                }
            }
        }
        if state.pending_bridge_events.len() > 16 {
            let excess = state.pending_bridge_events.len() - 16;
            state.pending_bridge_events.drain(..excess);
            diag!("bridge: dropped {excess} undelivered bridge event(s)");
        }
        // A resolved capture's reply, drained the same way as the
        // queued events: the handler records the request (see
        // `handle_bridge_request`), the backend resolves it after the
        // next render and stores the serialised reply in
        // `state.capture_reply`, and the next poll delivers it. The
        // reply goes to every connected client — in practice the one
        // Runtime that asked.
        if !self.connections.is_empty() {
            if let Some(reply) = state.capture_reply.take() {
                let mut bytes = reply.into_bytes();
                bytes.push(b'\n');
                for connection in &mut self.connections {
                    connection.outgoing.extend_from_slice(&bytes);
                }
            }
        }

        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    // Trusted channel: the peer must be the same user.
                    // When `--runtime-pid` was given, the peer must
                    // additionally be exactly that pid — no other
                    // same-uid process may adopt surfaces.
                    let cred = peer_cred(&stream);
                    let allowed = cred
                        .map(|cred| {
                            cred.uid == unsafe { libc::getuid() }
                                && self
                                    .runtime_pid
                                    .map(|pid| cred.pid as u32 == pid)
                                    .unwrap_or(true)
                        })
                        .unwrap_or(false);
                    if !allowed {
                        if let Some(pid) = cred.map(|cred| cred.pid) {
                            diag!(
                                "bridge: rejected a connection from pid={pid} (expected runtime pid={})",
                                self.runtime_pid
                                    .map(|pid| pid.to_string())
                                    .unwrap_or_else(|| "(any same-uid)".to_string())
                            );
                        } else {
                            diag!("bridge: rejected a connection from another uid");
                        }
                        continue;
                    }
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    if self.connections.len() >= 8 {
                        diag!("bridge: too many connections, dropping one");
                        continue;
                    }
                    if state.runtime_degraded {
                        state.runtime_degraded = false;
                        crate::marker!(
                            "RUNTIME RECONNECTED degraded cleared: new adoptions accepted again"
                        );
                    }
                    self.had_connection = true;
                    // The peer's pid, for the supervisor-only ops
                    // (see `handle_bridge_request`): `cred` is always
                    // `Some` past the allow check above; pid 0 is the
                    // unreachable fallback (no real peer has pid 0).
                    let peer_pid = cred.map(|cred| cred.pid as u32).unwrap_or(0);
                    // The peer's session id, derived from its pid at
                    // accept time (the same derivation the bridge ops
                    // use): when this connection drops, its menus are
                    // discarded with it. `cred` is always `Some` past
                    // the allow check above; pid 0 is the unreachable
                    // fallback (no real peer has pid 0).
                    let session = SessionId::for_client_pid(peer_pid);
                    // A dup of the stream's fd for the standalone
                    // backend to watch (see `connection_watch_fds`).
                    // The dup is taken here, at accept, so its number
                    // is stable for the connection's lifetime.
                    let watch_fd = {
                        let borrowed = unsafe { BorrowedFd::borrow_raw(stream.as_raw_fd()) };
                        match borrowed.try_clone_to_owned() {
                            Ok(fd) => fd,
                            Err(_) => continue,
                        }
                    };
                    self.connections.push(BridgeConnection {
                        stream,
                        incoming: Vec::new(),
                        outgoing: Vec::new(),
                        session,
                        peer_pid,
                        watch_fd,
                    });
                }
                Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        let mut index = 0;
        while index < self.connections.len() {
            // The requesting peer's identity, for the supervisor-only
            // ops (see `handle_bridge_request`): the peer pid from
            // `SO_PEERCRED` at accept time, and the Runtime pid the
            // compositor was launched with (if any).
            let peer_pid = self.connections[index].peer_pid;
            let runtime_pid = self.runtime_pid;
            let mut drop_connection = false;
            let mut response: Option<BridgeResponse> = None;
            {
                let connection = &mut self.connections[index];
                // Flush pending output first.
                if flush_connection(connection) {
                    drop_connection = true;
                }
                // Read what is available.
                if !drop_connection {
                    let mut chunk = [0u8; 4096];
                    loop {
                        match connection.stream.read(&mut chunk) {
                            Ok(0) => {
                                drop_connection = true;
                                break;
                            }
                            Ok(read) => {
                                connection.incoming.extend_from_slice(&chunk[..read]);
                                if connection.incoming.len() > 4096 {
                                    drop_connection = true;
                                    break;
                                }
                            }
                            Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                break;
                            }
                            Err(ref err) if err.kind() == std::io::ErrorKind::Interrupted => {
                                continue;
                            }
                            Err(_) => {
                                drop_connection = true;
                                break;
                            }
                        }
                    }
                }
                // One complete line is one request. A `capture`
                // request has no immediate reply: the handler records
                // it and the backend resolves it after the next
                // render (see `handle_bridge_request`), so `None`
                // here means "reply deferred", not "no reply".
                if !drop_connection {
                    if let Some(newline) = connection.incoming.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = connection.incoming.drain(..=newline).collect();
                        response = handle_bridge_request(state, &line, peer_pid, runtime_pid);
                    }
                }
            }
            if let Some(response) = response {
                let mut bytes = serde_json::to_vec(&response).unwrap_or_default();
                bytes.push(b'\n');
                self.connections[index].outgoing.extend_from_slice(&bytes);
                // Flush the reply in this same poll instead of leaving
                // it for the next one: the next poll only runs when
                // some source fires, and a request that triggers no
                // render or input would leave its reply stuck in the
                // outbox until the Runtime does something else (the
                // first standalone adoption run showed exactly that:
                // a `close`'s {"ok":true} never arrived). A partial
                // write or WouldBlock leaves the rest for the next
                // poll's flush.
                if flush_connection(&mut self.connections[index]) {
                    drop_connection = true;
                }
            }
            if drop_connection {
                // The connection is gone: its menus go with it (M1).
                // The session is cloned before the remove so the
                // clear runs even for a connection that never sent a
                // menu op (a no-op then). M2: a dead owner's menu is
                // cleared from state but its pixels linger until the
                // next redraw — the run loop only renders when
                // `needs_redraw` is set, so a drop that had menus
                // requests one (a drop with no menus is a no-op).
                let session = self.connections[index].session.clone();
                let had_menus = state.menus.contains_key(&session)
                    || state
                        .open_menu
                        .as_ref()
                        .is_some_and(|open| open.session == session);
                state.clear_session_menus(&session);
                // Its global shortcuts go with it too (a session
                // named for this connection's pid; bindings the
                // Shell named for app sessions are cleared when
                // the last connection drops, below).
                state.unbind_global_shortcuts(&session.0, None);
                if had_menus {
                    state.needs_redraw = true;
                }
                self.connections.remove(index);
            } else {
                index += 1;
            }
        }

        // The Runtime is gone: no bridge client remains. The
        // compositor keeps presenting the last scene, but new
        // adoptions are refused until the Runtime reconnects and
        // re-registers (see `poll`'s doc comment) — a degraded state,
        // marked, not a silent hang.
        if self.connections.is_empty() && self.had_connection && !state.runtime_degraded {
            // Nobody can receive shortcut activations now: drop
            // every app binding so no stale chord keeps swallowing
            // keys (see `global_shortcuts.rs`).
            let cleared = state.global_shortcuts.clear_all();
            if cleared > 0 {
                crate::marker!("GLOBAL SHORTCUTS CLEARED removed={cleared} bridge dropped");
            }
            state.runtime_degraded = true;
            crate::marker!(
                "RUNTIME DISCONNECTED degraded: refusing new adoptions until the Runtime reconnects"
            );
        }
    }
}

/// Handle one bridge request line. `close` is the Shell asking the
/// compositor to close an application (ADR-0006 milestone 9); `ping` is
/// the liveness check; `lock-status` reports the session-lock state
/// (see `session_lock.rs`). `supervisor-unlock` recovers a session
/// whose lock client died (A3, see `session_lock.rs`) — it is honored
/// only when `peer_pid` is the Runtime pid the compositor was launched
/// with (`runtime_pid`); without a runtime pid there is no supervisor
/// identity and the op is refused outright, and any other peer is
/// refused too (fail-closed). Phase C5 adds the programmatic window
/// ops `window-move` / `window-resize` / `window-minimize` /
/// `window-maximize` / `window-restore` / `window-fullscreen` /
/// `window-status` / `window-snap` / `window-unsnap` /
/// `window-tile` / `window-always-on-top` (see `window_ops.rs` /
/// `tiling.rs` / `always_on_top.rs`) and the supervisor-only
/// `force-kill`, gated exactly like `supervisor-unlock`. Stage 4 adds `adopt` / `move` / `resize` /
/// `release` (see `adoption.rs` for the semantics and the exact error
/// strings). Screen capture adds `capture` (see `capture.rs`): it
/// records the request in `state.capture_request` and returns `None`
/// — the reply is deferred until the backend resolves the capture
/// after the next render. Every other op returns its reply
/// immediately (`Some`). A malformed request — bad JSON, a missing
/// required field, a non-positive rect dimension — is `"malformed
/// request"`; the adoption failures themselves carry their own
/// strings. A sensitive surface visible at request time refuses the
/// capture at once (`"refused: sensitive surface"`); the backend
/// re-checks at capture time, so a surface that appears between the
/// request and the render is still caught.
/// One `ColorStateJson` per output, in output order (C17): the target
/// the compositor converts surfaces to, plus whether the display can
/// do HDR at all (from its EDID — an SDR display refuses `color-set`
/// with `hdr: true`).
fn color_states_json(state: &GenesisState) -> Vec<ColorStateJson> {
    use crate::color::pipeline::EotfCode;
    state
        .outputs
        .iter()
        .map(|output| {
            let name = output.name();
            let color = state.color_states.get(&name);
            let (primaries, eotf, peak, hdr) = match color {
                Some(color) => (
                    if color.primaries
                        == crate::color::management::Chromaticities::from_named(
                            crate::color::management::Primaries::Bt2020,
                        )
                    {
                        "bt2020"
                    } else {
                        "srgb"
                    },
                    match color.eotf {
                        EotfCode::Pq => "pq",
                        EotfCode::Hlg => "hlg",
                        EotfCode::Linear => "linear",
                        EotfCode::Srgb => "srgb",
                    },
                    color.peak_luminance,
                    color.hdr_signalled,
                ),
                None => ("srgb", "srgb", 100, false),
            };
            ColorStateJson {
                name,
                hdr,
                hdr_capable: color.map(|c| c.hdr_capable()).unwrap_or(false),
                primaries: primaries.to_string(),
                eotf: eotf.to_string(),
                peak_luminance: peak,
            }
        })
        .collect()
}

fn handle_bridge_request(
    state: &mut GenesisState,
    line: &[u8],
    peer_pid: u32,
    runtime_pid: Option<u32>,
) -> Option<BridgeResponse> {
    let request: BridgeRequest = match serde_json::from_slice(line) {
        Ok(request) => request,
        Err(_) => return Some(BridgeResponse::err("(unparsed)", "malformed request")),
    };
    if request.v != BRIDGE_PROTOCOL_VERSION {
        return Some(BridgeResponse::err(
            &request.op,
            "unsupported protocol version",
        ));
    }
    match request.op.as_str() {
        "ping" => Some(BridgeResponse::ok("ping", None)),
        "lock-status" => Some(BridgeResponse::lock_status_ok(
            "lock-status",
            state.is_locked(),
        )),
        // Lock-state subscription (see `session_lock.rs`): the
        // reply carries the current state, a `reason: "snapshot"`
        // event follows on the unsolicited stream, and every later
        // `locked` / `unlocked` event arrives unsolicited — the
        // Shell subscribes once instead of polling `lock-status`.
        // (The snapshot is opt-in, not sent at accept: bridge
        // clients that read one reply line must not meet an
        // unsolicited event first.)
        "lock-subscribe" => {
            state
                .pending_bridge_events
                .push(state.lock_state_snapshot_event());
            Some(BridgeResponse::lock_status_ok(
                "lock-subscribe",
                state.is_locked(),
            ))
        }
        // OSK summon (Phase C12, see `input_method.rs`):
        // `{"v": 1, "op": "osk-show"}` records the summon, `osk-hide`
        // clears it, `osk-state` reports it. The compositor never
        // summons on its own — focusing a text field leaves the
        // state false; the Shell sends `osk-show` when the user taps
        // the keyboard button, and shows its keyboard layer surface
        // on its own side of that tap. All three are idempotent.
        "osk-show" => {
            let field = state.seat.text_input().focus().and_then(|surface| {
                state
                    .registry
                    .by_object_id(&surface.id())
                    .map(|record| record.id.to_string())
            });
            state.ime.show_osk(field);
            Some(BridgeResponse::osk_ok("osk-show", true))
        }
        "osk-hide" => {
            state.ime.hide_osk();
            Some(BridgeResponse::osk_ok("osk-hide", false))
        }
        "osk-state" => Some(BridgeResponse::osk_ok("osk-state", state.ime.osk_summoned)),
        // Tablet state (Phase C13, see `tablet.rs`): `{"v": 1,
        // "op": "tablet-state"}` reports the registered tablets
        // and the tools last seen on each (type, proximity, tip,
        // pressure, tilt). Read-only: nothing about a tablet is
        // configured through the bridge.
        "tablet-state" => Some(BridgeResponse::tablet_ok(
            "tablet-state",
            state.tablet.status_json(),
        )),
        // Accessibility (Phase C14, see `accessibility.rs`):
        // `{"v": 1, "op": "accessibility-state"}` reports the full
        // state plus the current focus (a reader that connects
        // mid-session syncs from it). `{"v": 1, "op":
        // "accessibility-set", "accessibility": {...}}` applies
        // settings — unknown keys are ignored, a wrong type or an
        // out-of-range value is an error and applies nothing. Both
        // reply with the state in effect after the op.
        "accessibility-state" => Some(BridgeResponse::accessibility_ok(
            "accessibility-state",
            state.accessibility_state_json(),
        )),
        "accessibility-set" => {
            let Some(settings) = request.accessibility else {
                return Some(BridgeResponse::err(
                    "accessibility-set",
                    "malformed request",
                ));
            };
            match state.apply_accessibility_set(&settings) {
                Ok(()) => Some(BridgeResponse::accessibility_ok(
                    "accessibility-set",
                    state.accessibility_state_json(),
                )),
                Err(error) => Some(BridgeResponse::err("accessibility-set", &error)),
            }
        }
        // Display arrangement (HDMI P3, see `display.rs` + `drm.rs`):
        // `{"v": 1, "op": "display-mode", "mode": "extend",
        // "side": "left"}` arms extend (side defaults to "right");
        // `"mode": "mirror"` arms mirror. The op only sets the mode
        // + the dirty flag — the standalone backend applies it
        // (re-modeset + remap + window migration) on its next round,
        // and the nested backend ignores it (one output). Allowed
        // with a single output: the mode is armed and applies when
        // a second display hotplugs. `display-status` reports the
        // mode in effect plus every output's space geometry.
        "display-mode" => {
            use crate::display::{DisplayMode, DisplaySide};
            let mode = match request.mode.as_deref() {
                Some("mirror") => DisplayMode::Mirror,
                Some("extend") => {
                    let side = match request.side.as_deref() {
                        None => DisplaySide::Right,
                        Some(text) => match DisplaySide::parse(text) {
                            Some(side) => side,
                            None => {
                                return Some(BridgeResponse::err(
                                    "display-mode",
                                    "malformed request",
                                ));
                            }
                        },
                    };
                    DisplayMode::Extend { side }
                }
                _ => {
                    return Some(BridgeResponse::err("display-mode", "malformed request"));
                }
            };
            state.set_display_mode(mode);
            Some(BridgeResponse::display_ok(
                "display-mode",
                state.display_mode.as_str(),
                None,
                None,
            ))
        }
        // Per-output mode (HDMI P5, see `display.rs` + `drm.rs`):
        // `{"v": 1, "op": "display-output", "output": "SEVYN-2",
        // "w": 1920, "h": 1080}` sets a secondary output's mode.
        // The requested size is validated against the connector's
        // reported modes (the state-side copy the standalone
        // backend records at claim); the primary is refused — its
        // mode is fixed at startup ("primary output mode is
        // fixed"). The mode is recorded in the per-display memory
        // and the dirty flag is set, so the standalone backend
        // applies it on its next round: in extend it re-modesets
        // that output immediately; in mirror it is remembered and
        // applies when extend is armed (see
        // `apply_display_mode_change`). The nested backend has no
        // mode list, so an output it never claimed is refused as
        // "unknown output".
        "display-output" => {
            use crate::display::mode_at_size;
            let Some(output_name) = request.output.as_deref() else {
                return Some(BridgeResponse::err("display-output", "malformed request"));
            };
            let Some((w, h)) = request.w.zip(request.h) else {
                return Some(BridgeResponse::err("display-output", "malformed request"));
            };
            if w == 0 || h == 0 {
                return Some(BridgeResponse::err("display-output", "malformed request"));
            }
            let Some(entry) = state.output_display.get(output_name) else {
                return Some(BridgeResponse::err("display-output", "unknown output"));
            };
            let is_primary = state
                .outputs
                .first()
                .is_some_and(|primary| primary.name() == output_name);
            if is_primary {
                return Some(BridgeResponse::err(
                    "display-output",
                    "primary output mode is fixed",
                ));
            }
            let Some(mode) = mode_at_size(&entry.modes, w, h) else {
                return Some(BridgeResponse::err(
                    "display-output",
                    "no mode at that size",
                ));
            };
            let connector = entry.connector.clone();
            let side = state
                .remembered_display(&connector)
                .map(|remembered| remembered.side)
                .or(state.display_mode.side())
                .unwrap_or(crate::display::DisplaySide::Right);
            state.remember_display(&connector, side, (w, h));
            // Phase C2: record the requested mode in the runtime
            // record, so the backend apply
            // (`apply_display_mode_change`) modesets to it — the
            // same record the protocol writes.
            if let Some(record) = state.output_runtime.get_mut(output_name) {
                record.mode = (mode.w, mode.h);
                record.refresh = mode.refresh;
            }
            state.display_mode_dirty = true;
            state.needs_redraw = true;
            Some(BridgeResponse::display_ok(
                "display-output",
                state.display_mode.as_str(),
                None,
                None,
            ))
        }
        // Runtime primary switch: {"op":"display-primary","output":"SEVYN-2"}
        "display-primary" => {
            let Some(output_name) = request.output.as_deref() else {
                return Some(BridgeResponse::err("display-primary", "malformed request"));
            };
            if !state.outputs.iter().any(|o| o.name() == output_name) {
                return Some(BridgeResponse::err("display-primary", "unknown output"));
            }
            state.set_primary_output(output_name);
            Some(BridgeResponse::display_ok(
                "display-primary",
                state.display_mode.as_str(),
                state.display_mode.side().map(|s| s.as_str()),
                None,
            ))
        }
        // Generic backdrop blur: {"op":"backdrop-blur","id":"dock",
        // "output":"SEVYN-1","x":..,"y":..,"w":..,"h":..,"radius":16}
        // sets/replaces a region; {"op":"backdrop-blur","id":"dock",
        // "enabled":false} removes it. w/h reuse the u16 fields.
        "backdrop-blur" => {
            let Some(id) = request.id.clone() else {
                return Some(BridgeResponse::err("backdrop-blur", "malformed request"));
            };
            if request.enabled == Some(false) {
                state.backdrop_blur_regions.retain(|r| r.id != id);
                state.needs_redraw = true;
                return Some(BridgeResponse::display_ok(
                    "backdrop-blur",
                    state.display_mode.as_str(),
                    None,
                    None,
                ));
            }
            let (Some(x), Some(y), Some(w), Some(h)) = (request.x, request.y, request.w, request.h)
            else {
                return Some(BridgeResponse::err("backdrop-blur", "malformed request"));
            };
            if w == 0 || h == 0 {
                return Some(BridgeResponse::err("backdrop-blur", "malformed request"));
            }
            let output = request
                .output
                .clone()
                .unwrap_or_else(|| state.output.name());
            if !state.outputs.iter().any(|o| o.name() == output) {
                return Some(BridgeResponse::err("backdrop-blur", "unknown output"));
            }
            let radius = request.radius.unwrap_or(16.0).clamp(1.0, 64.0);
            state.backdrop_blur_regions.retain(|r| r.id != id);
            state.backdrop_blur_regions.push(crate::blur::BlurRegion {
                id,
                output,
                rect: smithay::utils::Rectangle::new(
                    smithay::utils::Point::from((x, y)),
                    smithay::utils::Size::from((i32::from(w), i32::from(h))),
                ),
                radius,
                cached: None,
            });
            state.needs_redraw = true;
            Some(BridgeResponse::display_ok(
                "backdrop-blur",
                state.display_mode.as_str(),
                None,
                None,
            ))
        }
        "display-status" => {
            let side = state.display_mode.side().map(|s| s.as_str());
            let outputs = state
                .outputs
                .iter()
                .enumerate()
                .map(|(index, output)| {
                    let name = output.name();
                    // Phase C2: this output's runtime record — the
                    // per-output scale / enabled flag, and (for a
                    // disabled, unmapped output) the stored location
                    // + logical size, so the reply stays truthful
                    // instead of falling back to the primary's size.
                    let runtime = state.output_runtime.get(&name).copied();
                    let geo = state.space.output_geometry(output).unwrap_or_else(|| {
                        runtime
                            .map(|runtime| {
                                smithay::utils::Rectangle::new(
                                    runtime.location,
                                    crate::display::logical_size(
                                        smithay::utils::Size::from((
                                            i32::from(runtime.mode.0),
                                            i32::from(runtime.mode.1),
                                        )),
                                        runtime.scale,
                                        runtime.transform,
                                    ),
                                )
                            })
                            .unwrap_or_else(|| {
                                smithay::utils::Rectangle::new(
                                    smithay::utils::Point::from((0, 0)),
                                    state.output_size,
                                )
                            })
                    });
                    // The mode in effect + the reported modes, from
                    // the state-side display info the standalone
                    // backend records at claim. In nested mode (or
                    // for an output claimed before P5's map existed)
                    // there is no entry: the geometry is the mode
                    // size at scale 1, there is no refresh to
                    // report, and there is no mode list to pick
                    // from — the UI shows the output read-only.
                    let identity = state
                        .output_display
                        .get(output.name().as_str())
                        .map(|e| (e.make.clone(), e.model.clone(), e.serial.clone()))
                        .unwrap_or((None, None, None));
                    let (mode_w, mode_h, refresh, refresh_mhz, modes) = match state
                        .output_display
                        .get(output.name().as_str())
                    {
                        Some(entry) => (
                            entry.mode.w,
                            entry.mode.h,
                            // The bridge reports hertz;
                            // `ModeInfo.refresh` is millihertz.
                            entry.mode.refresh / 1000,
                            entry.mode.refresh,
                            entry
                                .modes
                                .iter()
                                .map(|mode| DisplayStatusMode {
                                    w: mode.w,
                                    h: mode.h,
                                    refresh: mode.refresh / 1000,
                                    refresh_mhz: mode.refresh,
                                    preferred: mode.preferred,
                                })
                                .collect(),
                        ),
                        None => {
                            // No display info (nested mode): the
                            // runtime record's mode — the physical
                            // size, not the (possibly scaled)
                            // geometry — when there is one.
                            runtime
                                .map(|runtime| {
                                    (
                                        runtime.mode.0,
                                        runtime.mode.1,
                                        // The bridge reports hertz;
                                        // the record is millihertz.
                                        runtime.refresh / 1000,
                                        runtime.refresh,
                                        Vec::new(),
                                    )
                                })
                                .unwrap_or((geo.size.w as u16, geo.size.h as u16, 0, 0, Vec::new()))
                        }
                    };
                    let display_entry = state.output_display.get(output.name().as_str());
                    let vrr_capable = display_entry.map(|e| e.vrr_capable).unwrap_or(false);
                    let vrr_supported = display_entry.map(|e| e.vrr_supported()).unwrap_or(false);
                    let color = state.color_states.get(output.name().as_str());
                    let hdr_caps = color
                        .and_then(|c| c.hdr_caps)
                        .filter(|caps| caps.hdr_capable());
                    DisplayStatusOutput {
                        vrr_capable,
                        vrr_supported,
                        vrr_enabled: display_entry.and_then(|e| e.vrr_enabled),
                        vrr_min_hz: if vrr_supported {
                            display_entry.and_then(|e| e.vrr_range_hz).map(|r| r.0)
                        } else {
                            None
                        },
                        vrr_max_hz: if vrr_supported {
                            display_entry.and_then(|e| e.vrr_range_hz).map(|r| r.1)
                        } else {
                            None
                        },
                        hdr_capable: color.map(|c| c.hdr_capable()).unwrap_or(false),
                        hdr_signalled: color.map(|c| c.hdr_signalled).unwrap_or(false),
                        hdr_peak_luminance: hdr_caps.and_then(|caps| caps.peak_luminance_cd_m2()),
                        hdr_eotfs: hdr_caps
                            .map(|caps| {
                                let mut eotfs = Vec::new();
                                if caps.supports_pq {
                                    eotfs.push("pq".to_string());
                                }
                                if caps.supports_hlg {
                                    eotfs.push("hlg".to_string());
                                }
                                eotfs
                            })
                            .unwrap_or_default(),
                        driver: display_entry.and_then(|e| e.driver.as_ref()).map(|d| {
                            DisplayStatusDriver {
                                name: d.name.clone(),
                                version: d.version_string(),
                                date: d.date.clone(),
                            }
                        }),
                        present_frames: display_entry.map(|e| e.present.frames).unwrap_or(0),
                        present_sequence: display_entry.and_then(|e| e.present.last_sequence),
                        present_monotonic_ns: display_entry
                            .and_then(|e| e.present.last_monotonic_ns),
                        vrr_forced: state.vrr_forced.get(&output.name()).copied(),
                        name: output.name(),
                        x: geo.loc.x,
                        y: geo.loc.y,
                        w: geo.size.w,
                        h: geo.size.h,
                        primary: index == 0,
                        mode_w,
                        mode_h,
                        refresh,
                        refresh_mhz,
                        // Phase C2: the per-output scale, not the
                        // global startup scale.
                        scale: runtime
                            .map(|runtime| runtime.scale)
                            .unwrap_or(state.output_scale),
                        enabled: runtime.map(|runtime| runtime.enabled).unwrap_or(true),
                        make: identity.0,
                        model: identity.1,
                        serial: identity.2,
                        modes,
                    }
                })
                .collect();
            Some(BridgeResponse::display_ok(
                "display-status",
                state.display_mode.as_str(),
                side,
                Some(outputs),
            ))
        }
        // C17: the color state query — one entry per output (the
        // target the compositor converts surfaces to + HDR capability).
        "color-state" => Some(BridgeResponse::color_ok(
            "color-state",
            color_states_json(state),
        )),
        // C17: set an output's HDR signalling (`{"v":1,"op":"color-set",
        // "output":"SEVYN-2","hdr":true}`). Refused when the output is
        // unknown, when `hdr` is missing, and when `hdr: true` is asked
        // of a display whose EDID reports no HDR capability. The state
        // change is picked up by the DRM render path, which re-applies
        // the connector color state on its next frame (see
        // `drm.rs::apply_pending_color_states`); the shader target
        // follows immediately via `color_states`.
        "color-set" => {
            let Some(output_name) = request.output.as_deref() else {
                return Some(BridgeResponse::err("color-set", "malformed request"));
            };
            let Some(hdr) = request.hdr else {
                return Some(BridgeResponse::err("color-set", "malformed request"));
            };
            let Some(color) = state.color_states.get_mut(output_name) else {
                return Some(BridgeResponse::err("color-set", "unknown output"));
            };
            if hdr && !color.hdr_capable() {
                return Some(BridgeResponse::err(
                    "color-set",
                    "output is not HDR-capable",
                ));
            }
            color.set_hdr_signalled(hdr);
            state.needs_redraw = true;
            Some(BridgeResponse::color_ok(
                "color-set",
                color_states_json(state),
            ))
        }
        // Adaptive sync override (`{"v":1,"op":"display-vrr",
        // "output":"SEVYN-1","enabled":true}`; `"auto":true` clears
        // the override back to fullscreen-driven). Refused for an
        // unknown output, a malformed request, and forcing VRR on a
        // connector that does not advertise `vrr_capable`. The DRM
        // render path applies the CRTC `VRR_ENABLED` property on its
        // next frame (see `drm.rs::apply_pending_vrr`).
        "display-vrr" => {
            let Some(output_name) = request.output.as_deref() else {
                return Some(BridgeResponse::err("display-vrr", "malformed request"));
            };
            if !state.outputs.iter().any(|o| o.name() == output_name) {
                return Some(BridgeResponse::err("display-vrr", "unknown output"));
            }
            if request.auto == Some(true) {
                state.vrr_forced.remove(output_name);
            } else if let Some(enabled) = request.enabled {
                let entry = state.output_display.get(output_name);
                let capable = entry.map(|e| e.vrr_capable).unwrap_or(false);
                let supported = entry.map(|e| e.vrr_supported()).unwrap_or(false);
                if enabled && !capable {
                    return Some(BridgeResponse::err(
                        "display-vrr",
                        "output is not VRR-capable",
                    ));
                }
                if enabled && !supported {
                    return Some(BridgeResponse::err(
                        "display-vrr",
                        "output VRR is not supported by its CRTC",
                    ));
                }
                state.vrr_forced.insert(output_name.to_string(), enabled);
            } else {
                return Some(BridgeResponse::err("display-vrr", "malformed request"));
            }
            state.needs_redraw = true;
            let side = state.display_mode.side().map(|s| s.as_str());
            Some(BridgeResponse::display_ok(
                "display-vrr",
                state.display_mode.as_str(),
                side,
                None,
            ))
        }
        // C18: the keyboard layout query — the current selection
        // (see `xkb.rs`).
        "xkb-state" => Some(BridgeResponse::xkb_ok(
            "xkb-state",
            state.xkb_layout.json_with_repeat(state.key_repeat),
        )),
        // Key-repeat query / set (`{"v":1,"op":"key-repeat-set",
        // "repeat_rate":30,"repeat_delay_ms":200}` — either field
        // optional, omitted keeps its current value; rate 0
        // disables repeat). Out-of-range values are refused and
        // the current configuration stays.
        "key-repeat-state" => Some(BridgeResponse::xkb_ok(
            "key-repeat-state",
            state.xkb_layout.json_with_repeat(state.key_repeat),
        )),
        "key-repeat-set" => {
            if request.repeat_rate.is_none() && request.repeat_delay_ms.is_none() {
                return Some(BridgeResponse::err("key-repeat-set", "malformed request"));
            }
            let next = crate::xkb::KeyRepeat {
                rate: request.repeat_rate.unwrap_or(state.key_repeat.rate),
                delay_ms: request.repeat_delay_ms.unwrap_or(state.key_repeat.delay_ms),
            };
            match state.set_key_repeat(next) {
                Ok(()) => Some(BridgeResponse::xkb_ok(
                    "key-repeat-set",
                    state.xkb_layout.json_with_repeat(state.key_repeat),
                )),
                Err(error) => Some(BridgeResponse::err("key-repeat-set", &error)),
            }
        }
        // C18: switch the keyboard layout at runtime
        // (`{"v":1,"op":"xkb-layout","layout":"de"}` — `variant` /
        // `model` / `options` optional, omitted fields keep their
        // current value). A keymap that fails to compile is refused
        // and the old layout stays — the switch never leaves the
        // keyboard without a keymap.
        "xkb-layout" => {
            let Some(layout) = request.layout.as_deref() else {
                return Some(BridgeResponse::err("xkb-layout", "malformed request"));
            };
            if layout.trim().is_empty() {
                return Some(BridgeResponse::err("xkb-layout", "malformed request"));
            }
            let current = state.xkb_layout.clone();
            let next = crate::xkb::XkbLayout {
                layout: layout.trim().to_string(),
                variant: request
                    .variant
                    .clone()
                    .unwrap_or_else(|| current.variant.clone()),
                model: request
                    .model
                    .clone()
                    .unwrap_or_else(|| current.model.clone()),
                options: request
                    .options
                    .clone()
                    .unwrap_or_else(|| current.options.clone()),
            };
            match state.set_xkb_layout(next) {
                Ok(()) => Some(BridgeResponse::xkb_ok(
                    "xkb-layout",
                    state.xkb_layout.json_with_repeat(state.key_repeat),
                )),
                Err(error) => Some(BridgeResponse::err("xkb-layout", &error)),
            }
        }
        // C18: the idle + DPMS state query — the global timeout +
        // one entry per output (see `idle.rs`).
        "idle-state" => Some(BridgeResponse::idle_ok("idle-state", state.idle_json())),
        // C18: set the idle timeout (`{"v":1,"op":"idle-timeout",
        // "timeout_secs":60}` — global; `"output":"SEVYN-2"` sets
        // one output's timeout). `0` means never power off for
        // idle. Refused above one day, and for an unknown output.
        "idle-timeout" => {
            let Some(timeout_secs) = request.timeout_secs else {
                return Some(BridgeResponse::err("idle-timeout", "malformed request"));
            };
            if timeout_secs > crate::idle::MAX_IDLE_TIMEOUT_SECS {
                return Some(BridgeResponse::err("idle-timeout", "malformed request"));
            }
            let timeout = std::time::Duration::from_secs(timeout_secs);
            if !state.set_idle_timeout(timeout, request.output.as_deref()) {
                return Some(BridgeResponse::err("idle-timeout", "unknown output"));
            }
            Some(BridgeResponse::idle_ok("idle-timeout", state.idle_json()))
        }
        // C18: the per-output DPMS state query — the same payload
        // as `idle-state` (the two ops share the state; `dpms-state`
        // is the DPMS-flavoured name for the Settings UI).
        "dpms-state" => Some(BridgeResponse::idle_ok("dpms-state", state.idle_json())),
        // C18: set (or clear) an explicit per-output DPMS policy
        // (`{"v":1,"op":"dpms-set","output":"SEVYN-2","on":false}`
        // holds that output off; `"on":true` holds it on;
        // `"auto":true` clears the policy back to idle-driven).
        // Applies on the next backend round. Refused for an
        // unknown output, and when neither `on` nor `auto` is given.
        "dpms-set" => {
            let Some(output_name) = request.output.as_deref() else {
                return Some(BridgeResponse::err("dpms-set", "malformed request"));
            };
            let policy = if request.auto == Some(true) {
                None
            } else if let Some(on) = request.on {
                Some(on)
            } else {
                return Some(BridgeResponse::err("dpms-set", "malformed request"));
            };
            if !state.set_dpms_policy(output_name, policy) {
                return Some(BridgeResponse::err("dpms-set", "unknown output"));
            }
            Some(BridgeResponse::idle_ok("dpms-set", state.idle_json()))
        }
        // Supervisor unlock (A3, see `session_lock.rs`): recover a
        // session whose lock client died. Honored only from the
        // supervisor — the Runtime, pid-bound at launch. Without a
        // runtime pid there is no supervisor identity, so the op is
        // refused outright; any other peer is refused too. The
        // session state itself is gated in `supervisor_unlock`
        // (not locked, or a live lock surface, both refuse).
        "supervisor-unlock" => {
            match runtime_pid {
                Some(pid) if pid == peer_pid => {}
                _ => {
                    return Some(BridgeResponse::err(
                        "supervisor-unlock",
                        "refused: not the supervisor",
                    ));
                }
            }
            match state.supervisor_unlock() {
                Ok(()) => Some(BridgeResponse::ok("supervisor-unlock", None)),
                Err(error) => Some(BridgeResponse::err("supervisor-unlock", error)),
            }
        }
        "capture" => {
            if state.capture_request.is_some() {
                return Some(BridgeResponse::err("capture", "capture already pending"));
            }
            let output_path = match &request.path {
                Some(path) if !path.is_empty() => {
                    let path = std::path::PathBuf::from(path);
                    if !path.is_absolute() {
                        return Some(BridgeResponse::err("capture", "malformed request"));
                    }
                    path
                }
                Some(_) => return Some(BridgeResponse::err("capture", "malformed request")),
                None => std::path::PathBuf::from(crate::capture::DEFAULT_CAPTURE_PATH),
            };
            if let Some(detail) = crate::capture::sensitive_surface_visible(state) {
                crate::marker!("CAPTURE REFUSED reason=sensitive-surface detail={detail}");
                return Some(BridgeResponse::err("capture", "refused: sensitive surface"));
            }
            state.capture_request = Some(crate::capture::CaptureRequest { output_path });
            state.needs_redraw = true;
            None
        }
        "close" => {
            let Some(session) = request.session else {
                return Some(BridgeResponse::err("close", "malformed request"));
            };
            let Some(record) = state
                .registry
                .by_session(&SessionId(session.clone()))
                .map(|record| record.id)
            else {
                return Some(BridgeResponse::err("close", "unknown session"));
            };
            // C9: a close plays the Close animation (scale 1.0→0.96,
            // alpha 1→0) and sends the close at its completion —
            // `close_window` falls through to the immediate
            // `close_surface` when animations are off, the window
            // has no buffer, or it is unmapped.
            state.close_window(record);
            state.needs_redraw = true;
            Some(BridgeResponse::ok("close", Some(session)))
        }
        // Animation config (Phase C9, see `animation.rs`):
        // `{"v": 1, "op": "animation-config", "enabled": false}`
        // disables all transitions (ops land instantly);
        // `"duration_ms": 2000, "curve": "linear"` stretches them
        // out on a linear curve (the check's deterministic
        // mid-animation captures). Every field is optional — an
        // absent field keeps its current value. A duration above
        // 2000 ms or an unknown curve name is "malformed request"
        // and the config is left untouched. The reply echoes the
        // config in effect.
        "animation-config" => {
            match state.set_animation_config(
                request.enabled,
                request.duration_ms,
                request.curve.as_deref(),
            ) {
                Ok(config) => Some(BridgeResponse::animation_ok(config)),
                Err(error) => Some(BridgeResponse::err("animation-config", error)),
            }
        }
        // Programmatic window ops (Phase C5, see `window_ops.rs`):
        // `window-move` / `window-resize` / `window-minimize` /
        // `window-maximize` / `window-restore` / `window-fullscreen`
        // / `window-status` / `window-snap` / `window-unsnap` /
        // `window-tile` / `window-always-on-top`. A window is named by `surface_id` when
        // given, else by `session` (the bridge convention). The reply
        // carries the window's resulting (or, for `window-status`,
        // observed) state, so the caller needs no second roundtrip.
        // `close` already exists — it is not duplicated here.
        "window-move" => {
            let (Some(x), Some(y)) = (request.x, request.y) else {
                return Some(BridgeResponse::err("window-move", "malformed request"));
            };
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-move", error)),
                };
            match state.window_move(surface_id, x, y) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-move",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-move", error)),
            }
        }
        "window-resize" => {
            let (Some(w), Some(h)) = (request.w, request.h) else {
                return Some(BridgeResponse::err("window-resize", "malformed request"));
            };
            if w == 0 || h == 0 {
                return Some(BridgeResponse::err("window-resize", "malformed request"));
            }
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-resize", error)),
                };
            match state.window_resize(surface_id, w as i32, h as i32) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-resize",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-resize", error)),
            }
        }
        "window-minimize" => {
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-minimize", error)),
                };
            match state.window_minimize(surface_id) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-minimize",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-minimize", error)),
            }
        }
        "window-maximize" => {
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-maximize", error)),
                };
            match state.window_maximize(surface_id) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-maximize",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-maximize", error)),
            }
        }
        "window-restore" => {
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-restore", error)),
                };
            match state.window_restore(surface_id) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-restore",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-restore", error)),
            }
        }
        "window-fullscreen" => {
            let Some(fullscreen) = request.fullscreen else {
                return Some(BridgeResponse::err(
                    "window-fullscreen",
                    "malformed request",
                ));
            };
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-fullscreen", error)),
                };
            match state.window_fullscreen(surface_id, fullscreen) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-fullscreen",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-fullscreen", error)),
            }
        }
        "window-status" => {
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-status", error)),
                };
            match state.window_status(surface_id) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-status",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-status", error)),
            }
        }
        // Center + send-to-back (gap fill 3, see `window_ops.rs`):
        // `window-center` centers the named window in its work
        // area; `window-send-to-back` sinks it below every other
        // window (focus passes to the new topmost). Named by
        // `surface_id` / `session` like the other window ops.
        "window-center" => {
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-center", error)),
                };
            match state.window_center(surface_id) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-center",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-center", error)),
            }
        }
        "window-send-to-back" => {
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => {
                        return Some(BridgeResponse::err("window-send-to-back", error));
                    }
                };
            match state.window_send_to_back(surface_id) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-send-to-back",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-send-to-back", error)),
            }
        }
        // Placement policy (gap fill 3, see `server.rs`):
        // `placement-policy` with `"policy": "cascade" | "center"`
        // sets where new windows land. Remembered per-app
        // locations restore regardless of policy.
        "placement-policy" => {
            let Some(policy) = request
                .policy
                .as_deref()
                .and_then(crate::server::PlacementPolicy::parse)
            else {
                return Some(BridgeResponse::err("placement-policy", "malformed request"));
            };
            state.placement_policy = policy;
            crate::marker!("PLACEMENT POLICY {}", policy.as_str());
            Some(BridgeResponse::ok("placement-policy", request.session))
        }
        // Always-on-top (Phase C8, see `always_on_top.rs`):
        // `window-always-on-top` sets / clears the flag; the reply
        // carries the window's resulting state. A missing
        // `always_on_top` field is "malformed request".
        "window-always-on-top" => {
            let Some(always_on_top) = request.always_on_top else {
                return Some(BridgeResponse::err(
                    "window-always-on-top",
                    "malformed request",
                ));
            };
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-always-on-top", error)),
                };
            match state.window_always_on_top(surface_id, always_on_top) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-always-on-top",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-always-on-top", error)),
            }
        }
        // Text input (gap unit 18, see `window_ops.rs`):
        // `text-input-active` records whether the named window
        // currently has a focused text field. The conflict rule
        // (`input.rs`) consults the flag: while it is set, the
        // Ctrl+arrow snap keys forward to the client (word jump)
        // instead of snapping the window. A missing `active` field
        // is "malformed request"; an unresolvable window is
        // "unknown window". The reply carries the window's
        // resulting state, like `window-always-on-top`.
        "text-input-active" => {
            let Some(active) = request.active else {
                return Some(BridgeResponse::err(
                    "text-input-active",
                    "malformed request",
                ));
            };
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => {
                        return Some(BridgeResponse::err("text-input-active", error));
                    }
                };
            match state.window_text_input_active(surface_id, active) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "text-input-active",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("text-input-active", error)),
            }
        }
        // Tiling / snap (Phase C7, see `tiling.rs`):
        // `window-snap` / `window-unsnap` / `window-tile`. The snap
        // ops name their window the C5 way (by `surface_id` when
        // given, else by `session`); `window-tile` names no window —
        // it tiles the current workspace, and the reply carries the
        // tiled windows' resulting states. A missing or unknown
        // `direction` is "malformed request" (the direction is the
        // op's whole argument).
        "window-snap" => {
            let Some(direction) = request.direction.as_deref() else {
                return Some(BridgeResponse::err("window-snap", "malformed request"));
            };
            let Some(zone) = crate::tiling::SnapZone::parse(direction) else {
                return Some(BridgeResponse::err("window-snap", "malformed request"));
            };
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-snap", error)),
                };
            match state.window_snap(surface_id, zone) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-snap",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-snap", error)),
            }
        }
        "window-unsnap" => {
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-unsnap", error)),
                };
            match state.window_unsnap(surface_id) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-unsnap",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-unsnap", error)),
            }
        }
        "window-tile" => Some(BridgeResponse::windows_ok(
            "window-tile",
            state.window_tile(),
        )),
        // Persistent tiling mode (see `tiling.rs`): `tiling-mode`
        // sets it (`"enabled": true/false`) or toggles it (field
        // absent) on the current workspace, or on `"index"` when
        // given (creating workspaces up to it, the dynamic
        // model); `tiling-state` reads it back. The reply
        // carries `tiling`, `current` (the workspace index), and
        // `windows` (its windows' states). A negative index is
        // "malformed request". Super+T toggles the current
        // workspace from the keyboard — the same path.
        "tiling-mode" => {
            let index = match request.index {
                Some(index) if index < 0 => {
                    return Some(BridgeResponse::err("tiling-mode", "malformed request"));
                }
                Some(index) => index as usize,
                None => state.workspaces.current,
            };
            Some(BridgeResponse::tiling_ok(
                "tiling-mode",
                state.set_tiling_mode(index, request.enabled),
            ))
        }
        "tiling-state" => {
            let index = match request.index {
                Some(index) if index < 0 => {
                    return Some(BridgeResponse::err("tiling-state", "malformed request"));
                }
                Some(index) => index as usize,
                None => state.workspaces.current,
            };
            Some(BridgeResponse::tiling_ok(
                "tiling-state",
                state.tiling_status(index),
            ))
        }
        // Float / re-join (see `tiling.rs`): `window-float` with
        // `"floating": true` takes the named window out of its
        // workspace's tiling grid (the rest re-tile);
        // `false` re-joins it. A missing field is "malformed
        // request".
        "window-float" => {
            let Some(floating) = request.floating else {
                return Some(BridgeResponse::err("window-float", "malformed request"));
            };
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("window-float", error)),
                };
            match state.window_float(surface_id, floating) {
                Ok(status) => Some(BridgeResponse::window_ok(
                    "window-float",
                    request.session,
                    status,
                )),
                Err(error) => Some(BridgeResponse::err("window-float", error)),
            }
        }
        // Workspaces (Phase C6, see `workspaces.rs`):
        // `workspace-list` / `workspace-switch` /
        // `workspace-move-window`. Every reply carries the resulting
        // workspace list, so the caller needs no second roundtrip.
        // `workspace-switch` creates workspaces up to the index
        // (creating is the point — a negative index is "malformed
        // request"). `workspace-move-window` names its window by
        // `surface_id` when given, else by `session` (the C5
        // convention), and reports "unknown window" when neither
        // resolves.
        "workspace-list" => Some(BridgeResponse::workspace_ok(
            "workspace-list",
            state.workspace_list(),
        )),
        "workspace-switch" => {
            let Some(index) = request.index else {
                return Some(BridgeResponse::err("workspace-switch", "malformed request"));
            };
            if index < 0 {
                return Some(BridgeResponse::err("workspace-switch", "malformed request"));
            }
            Some(BridgeResponse::workspace_ok(
                "workspace-switch",
                state.workspace_switch(index as usize),
            ))
        }
        "workspace-move-window" => {
            let Some(index) = request.index else {
                return Some(BridgeResponse::err(
                    "workspace-move-window",
                    "malformed request",
                ));
            };
            if index < 0 {
                return Some(BridgeResponse::err(
                    "workspace-move-window",
                    "malformed request",
                ));
            }
            let surface_id =
                match state.resolve_window(request.session.as_deref(), request.surface_id) {
                    Ok(id) => id,
                    Err(error) => return Some(BridgeResponse::err("workspace-move-window", error)),
                };
            match state.workspace_move_window(surface_id, index as usize) {
                Ok(list) => Some(BridgeResponse::workspace_ok("workspace-move-window", list)),
                Err(error) => Some(BridgeResponse::err("workspace-move-window", error)),
            }
        }
        // Force-kill (Phase C5, see `window_ops.rs`): the
        // supervisor's escalation for a client ignoring `close`.
        // Supervisor-only, exactly like `supervisor-unlock` below:
        // honored only when `peer_pid` is the Runtime pid the
        // compositor was launched with; without a runtime pid there
        // is no supervisor identity and the op is refused outright,
        // and any other peer is refused too (fail-closed).
        "force-kill" => {
            match runtime_pid {
                Some(pid) if pid == peer_pid => {}
                _ => {
                    return Some(BridgeResponse::err(
                        "force-kill",
                        "refused: not the supervisor",
                    ));
                }
            }
            let Some(session) = request.session else {
                return Some(BridgeResponse::err("force-kill", "malformed request"));
            };
            match state.force_kill_session(&SessionId(session.clone())) {
                Ok(pid) => Some(BridgeResponse::force_kill_ok(session, pid)),
                Err(error) => Some(BridgeResponse::err("force-kill", error)),
            }
        }
        "adopt" => {
            let (Some(session), Some(chromium_pid), Some(rect)) =
                (request.session, request.chromium_pid, request.rect)
            else {
                return Some(BridgeResponse::err("adopt", "malformed request"));
            };
            if rect.w <= 0 || rect.h <= 0 {
                return Some(BridgeResponse::err("adopt", "malformed request"));
            }
            let Some(kind) = crate::adoption::AdoptionKind::from_bridge(request.kind.as_deref())
            else {
                return Some(BridgeResponse::err("adopt", "malformed request"));
            };
            match state.adopt(
                &session,
                chromium_pid,
                crate::adoption::ContentRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                },
                kind,
            ) {
                Ok(()) => Some(BridgeResponse::ok("adopt", Some(session))),
                Err(error) => Some(BridgeResponse::err("adopt", error)),
            }
        }
        "move" => {
            let (Some(session), Some(rect)) = (request.session, request.rect) else {
                return Some(BridgeResponse::err("move", "malformed request"));
            };
            if rect.w <= 0 || rect.h <= 0 {
                return Some(BridgeResponse::err("move", "malformed request"));
            }
            let Some(kind) = crate::adoption::AdoptionKind::from_bridge(request.kind.as_deref())
            else {
                return Some(BridgeResponse::err("move", "malformed request"));
            };
            match state.move_adoption(
                &session,
                crate::adoption::ContentRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                },
                kind,
            ) {
                Ok(()) => Some(BridgeResponse::ok("move", Some(session))),
                Err(error) => Some(BridgeResponse::err("move", error)),
            }
        }
        "resize" => {
            let (Some(session), Some(rect)) = (request.session, request.rect) else {
                return Some(BridgeResponse::err("resize", "malformed request"));
            };
            if rect.w <= 0 || rect.h <= 0 {
                return Some(BridgeResponse::err("resize", "malformed request"));
            }
            let Some(kind) = crate::adoption::AdoptionKind::from_bridge(request.kind.as_deref())
            else {
                return Some(BridgeResponse::err("resize", "malformed request"));
            };
            match state.resize_adoption(
                &session,
                crate::adoption::ContentRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                },
                kind,
            ) {
                Ok(()) => Some(BridgeResponse::ok("resize", Some(session))),
                Err(error) => Some(BridgeResponse::err("resize", error)),
            }
        }
        "release" => {
            let Some(session) = request.session else {
                return Some(BridgeResponse::err("release", "malformed request"));
            };
            let Some(kind) = crate::adoption::AdoptionKind::from_bridge(request.kind.as_deref())
            else {
                return Some(BridgeResponse::err("release", "malformed request"));
            };
            match state.release_adoption(&session, kind) {
                Ok(()) => Some(BridgeResponse::ok("release", Some(session))),
                Err(error) => Some(BridgeResponse::err("release", error)),
            }
        }
        // Menus (M1, see `menu.rs`): one menu per op — the bridge's
        // 4 KB incoming-line cap forces one `menu-set` per top-level
        // menu. A `menu-set` from a session that has no surface is
        // accepted (the shell registers the system menu before any app
        // window exists).
        "menu-set" => {
            let Some(session) = request.session else {
                return Some(BridgeResponse::err("menu-set", "malformed request"));
            };
            let Some(menu_value) = request.menu else {
                return Some(BridgeResponse::err("menu-set", "malformed request"));
            };
            let menu: crate::menu::Menu = match serde_json::from_value(menu_value) {
                Ok(menu) => menu,
                Err(_) => return Some(BridgeResponse::err("menu-set", "malformed request")),
            };
            if let Err(error) = menu.validate() {
                return Some(BridgeResponse::err("menu-set", error));
            }
            state.register_menu(&SessionId(session.clone()), menu);
            state.needs_redraw = true;
            Some(BridgeResponse::ok("menu-set", Some(session)))
        }
        "menu-clear" => {
            let Some(session) = request.session else {
                return Some(BridgeResponse::err("menu-clear", "malformed request"));
            };
            state.clear_session_menus(&SessionId(session.clone()));
            state.needs_redraw = true;
            Some(BridgeResponse::ok("menu-clear", Some(session)))
        }
        "menu-open" => {
            let (Some(session), Some(x), Some(y)) = (request.session, request.x, request.y) else {
                return Some(BridgeResponse::err("menu-open", "malformed request"));
            };
            let session_id = SessionId(session.clone());
            match (&request.menu, &request.items) {
                (Some(menu_value), None) => {
                    let Some(menu_id) = menu_value.as_str() else {
                        return Some(BridgeResponse::err("menu-open", "malformed request"));
                    };
                    match state.open_menu_by_id(&session_id, menu_id, x, y) {
                        Ok(()) => {
                            state.needs_redraw = true;
                            // M3: the menu grabs the pointer +
                            // keyboard until it closes (see `grabs.rs`).
                            crate::grabs::start_menu_grabs(state);
                            Some(BridgeResponse::ok("menu-open", Some(session)))
                        }
                        Err(error) => Some(BridgeResponse::err("menu-open", error)),
                    }
                }
                (None, Some(items)) => {
                    if items.is_empty() {
                        return Some(BridgeResponse::err("menu-open", "malformed request"));
                    }
                    for item in items {
                        if let Err(error) = item.validate() {
                            return Some(BridgeResponse::err("menu-open", error));
                        }
                    }
                    state.open_menu_inline(&session_id, items.clone(), x, y);
                    state.needs_redraw = true;
                    // M3: the menu grabs the pointer + keyboard
                    // until it closes (see `grabs.rs`).
                    crate::grabs::start_menu_grabs(state);
                    Some(BridgeResponse::ok("menu-open", Some(session)))
                }
                // Both or neither: ambiguous.
                _ => Some(BridgeResponse::err("menu-open", "malformed request")),
            }
        }
        "menu-close" => {
            let Some(session) = request.session else {
                return Some(BridgeResponse::err("menu-close", "malformed request"));
            };
            state.close_open_menu(&SessionId(session.clone()));
            state.needs_redraw = true;
            Some(BridgeResponse::ok("menu-close", Some(session)))
        }
        // Menu appearance (gap fill 3, see `menu.rs`): the Shell
        // sends the user's light/dark mode and accent —
        // `{"op": "menu-appearance", "mode": "light",
        // "accent": "#5B5BD6"}`. Either field may be sent alone;
        // the other keeps its current value. An unknown mode or a
        // non-`#RRGGBB` accent is "malformed request" and nothing
        // changes. Applies instantly, including to an open menu.
        "menu-appearance" => {
            if request.mode.is_none() && request.accent.is_none() {
                return Some(BridgeResponse::err("menu-appearance", "malformed request"));
            }
            let mut appearance = state.menu_appearance;
            if let Some(mode) = request.mode.as_deref() {
                match mode {
                    "light" => appearance.light = true,
                    "dark" => appearance.light = false,
                    _ => {
                        return Some(BridgeResponse::err("menu-appearance", "malformed request"));
                    }
                }
            }
            if let Some(accent) = request.accent.as_deref() {
                let Some(accent) = crate::menu::MenuAppearance::parse_accent(accent) else {
                    return Some(BridgeResponse::err("menu-appearance", "malformed request"));
                };
                appearance.accent = accent;
            }
            state.set_menu_appearance(appearance);
            Some(BridgeResponse::ok("menu-appearance", request.session))
        }
        // Power / lid (Phase C15, see `power.rs`):
        // `{"v": 1, "op": "power-state"}` reports the lid, policy,
        // phase, counts, DPMS, the idle-suspend thresholds, the
        // lid action and the AC state; `power-suspend` (optional
        // `"reason"`) requests a suspend (the system-menu path);
        // `power-lid-policy` (`"policy": "sleep" | "clamshell"`)
        // sets the lid policy; `power-policy-set` sets the
        // idle-suspend policy and lid action (below);
        // `lid-simulate` (`"closed": bool`, optional
        // `"external": bool`) injects a lid event — test only,
        // gated on `SEVYN_TEST_LID=1`.
        "power-state" => Some(BridgeResponse::power_ok(
            "power-state",
            crate::power::power_json(state),
        )),
        "power-suspend" => {
            let reason = request.reason.as_deref().unwrap_or("bridge");
            state.request_suspend(reason);
            Some(BridgeResponse::power_ok(
                "power-suspend",
                crate::power::power_json(state),
            ))
        }
        "power-lid-policy" => {
            let Some(policy) = request
                .policy
                .as_deref()
                .and_then(crate::power::LidPolicy::parse)
            else {
                return Some(BridgeResponse::err("power-lid-policy", "malformed request"));
            };
            state.power.lid_policy = policy;
            Some(BridgeResponse::power_ok(
                "power-lid-policy",
                crate::power::power_json(state),
            ))
        }
        // The idle-suspend policy + lid action (see `power.rs`):
        // `{"v": 1, "op": "power-policy-set",
        // "idle_suspend_battery_secs": 900,
        // "idle_suspend_ac_secs": 1800, "lid_action": "suspend"}`.
        // Every field is optional — only the provided fields
        // change, so Settings can send one setting at a time (an
        // empty set is a no-op that still replies with the power
        // state). `0` seconds means never idle-suspend on that
        // power source. An unknown `lid_action` or a threshold
        // over the one-day cap is "malformed request" and nothing
        // changes (all fields are validated before any applies).
        "power-policy-set" => {
            let lid_action = match request.lid_action.as_deref() {
                None => None,
                Some(text) => match crate::power::LidActionSetting::parse(text) {
                    Some(action) => Some(action),
                    None => {
                        return Some(BridgeResponse::err("power-policy-set", "malformed request"));
                    }
                },
            };
            for secs in [
                request.idle_suspend_battery_secs,
                request.idle_suspend_ac_secs,
            ]
            .into_iter()
            .flatten()
            {
                if secs > crate::idle::MAX_IDLE_TIMEOUT_SECS {
                    return Some(BridgeResponse::err("power-policy-set", "malformed request"));
                }
            }
            state.apply_power_policy(
                request.idle_suspend_battery_secs,
                request.idle_suspend_ac_secs,
                lid_action,
            );
            Some(BridgeResponse::power_ok(
                "power-policy-set",
                crate::power::power_json(state),
            ))
        }
        "lid-simulate" => {
            if std::env::var(crate::power::LID_SIMULATE_ENV).as_deref() != Ok("1") {
                return Some(BridgeResponse::err(
                    "lid-simulate",
                    "lid-simulate unavailable (SEVYN_TEST_LID=1 not set)",
                ));
            }
            let Some(closed) = request.closed else {
                return Some(BridgeResponse::err("lid-simulate", "malformed request"));
            };
            // The `external` hint, when present, overrides the
            // external-display computation for this one event (so the
            // check can exercise the clamshell branch without
            // hardware); it is cleared right after, so a later real
            // lid event reads the hardware again.
            if let Some(external) = request.external {
                state.power.simulated_external = Some(external);
            }
            state.on_lid_switch(closed);
            state.power.simulated_external = None;
            Some(BridgeResponse::power_ok(
                "lid-simulate",
                crate::power::power_json(state),
            ))
        }
        // logind (see `logind.rs`): `logind-simulate`
        // (`"reason": "prepare-sleep" | "resumed" | "session-lock"
        // | "session-unlock"`) injects a logind signal through the
        // same handlers the transport drives — test only, gated on
        // `SEVYN_TEST_LOGIND=1`, so the check can prove the
        // lock-before-sleep / resume / unlock-request wiring
        // without a system bus.
        "logind-simulate" => {
            if std::env::var(crate::logind::LOGIND_SIMULATE_ENV).as_deref() != Ok("1") {
                return Some(BridgeResponse::err(
                    "logind-simulate",
                    "logind-simulate unavailable (SEVYN_TEST_LOGIND=1 not set)",
                ));
            }
            let Some(event) = request
                .reason
                .as_deref()
                .and_then(crate::logind::LogindEvent::parse)
            else {
                return Some(BridgeResponse::err("logind-simulate", "malformed request"));
            };
            state.on_logind_event(event);
            Some(BridgeResponse::power_ok(
                "logind-simulate",
                crate::power::power_json(state),
            ))
        }
        // Remote desktop (Phase C16, see `remote.rs`):
        // `{"v": 1, "op": "remote-state"}` lists the live
        // sessions; `remote-revoke` (`"remote_session": n`)
        // disconnects the client holding that session.
        "remote-state" => Some(BridgeResponse::remote_ok(
            "remote-state",
            crate::remote::remote_json(state),
        )),
        "remote-revoke" => {
            let Some(session) = request.remote_session else {
                return Some(BridgeResponse::err("remote-revoke", "malformed request"));
            };
            match state.remote_revoke(session) {
                Ok(()) => Some(BridgeResponse::remote_ok(
                    "remote-revoke",
                    crate::remote::remote_json(state),
                )),
                Err(error) => Some(BridgeResponse::err("remote-revoke", &error)),
            }
        }
        // App global shortcuts (Wave 2, see `global_shortcuts.rs`):
        // portal-style bind/list/unbind. Bind replaces the
        // session's set and replies per-shortcut (bound or the
        // refusal reason — system chords are reserved, one owner
        // per trigger); activations ride the unsolicited-event
        // pattern as `global-shortcut-activated` / `-deactivated`.
        "global-shortcuts-bind" => {
            let (Some(session), Some(shortcuts)) = (request.session, request.shortcuts) else {
                return Some(BridgeResponse::err(
                    "global-shortcuts-bind",
                    "malformed request",
                ));
            };
            if shortcuts.len() > crate::global_shortcuts::MAX_SHORTCUTS_PER_BIND {
                return Some(BridgeResponse::err(
                    "global-shortcuts-bind",
                    "too many shortcuts",
                ));
            }
            let results = state.bind_global_shortcuts(&session, &shortcuts);
            Some(BridgeResponse::shortcuts_ok(
                "global-shortcuts-bind",
                Some(session),
                results,
            ))
        }
        "global-shortcuts-list" => Some(BridgeResponse::shortcuts_ok(
            "global-shortcuts-list",
            request.session.clone(),
            state.global_shortcuts.list(request.session.as_deref()),
        )),
        "global-shortcuts-unbind" => {
            let Some(session) = request.session else {
                return Some(BridgeResponse::err(
                    "global-shortcuts-unbind",
                    "malformed request",
                ));
            };
            state.unbind_global_shortcuts(&session, request.id.as_deref());
            Some(BridgeResponse::shortcuts_ok(
                "global-shortcuts-unbind",
                Some(session.clone()),
                state.global_shortcuts.list(Some(&session)),
            ))
        }
        // Pointer warp (Wave 2, see `pointer_warp.rs`): aim by
        // point (`x`/`y`), window (`surface_id` / `session`, or
        // `target: "focused-window"`), or output (`output`, or
        // `target: "primary-output"`). Exactly one aim — a request
        // naming two is malformed, never guessed. The reply
        // reports the actual landing and whether it clamped;
        // locked / pointer-locked / grabbed refuse and move
        // nothing.
        "pointer-state" => Some(BridgeResponse::pointer_ok(
            "pointer-state",
            state.pointer_state_json(),
        )),
        "pointer-warp" => {
            use smithay::utils::{Logical, Point};
            let aim: Result<(Point<f64, Logical>, &'static str), &'static str> = match request
                .target
                .as_deref()
            {
                Some("focused-window") => match state.keyboard_focus_id {
                    Some(id) => state.window_center_point(id).map(|p| (p, "focused-window")),
                    None => Err("no focused window"),
                },
                Some("primary-output") => state.output_center(None).map(|p| (p, "primary-output")),
                Some(_) => Err("malformed request"),
                None => {
                    let aims = usize::from(request.x.is_some() || request.y.is_some())
                        + usize::from(request.surface_id.is_some() || request.session.is_some())
                        + usize::from(request.output.is_some());
                    if aims != 1 {
                        Err("malformed request")
                    } else if let (Some(x), Some(y)) = (request.x, request.y) {
                        Ok((Point::from((x as f64, y as f64)), "point"))
                    } else if request.output.is_some() {
                        state
                            .output_center(request.output.as_deref())
                            .map(|p| (p, "output"))
                    } else if request.x.is_some() || request.y.is_some() {
                        Err("malformed request")
                    } else {
                        match state.resolve_window(request.session.as_deref(), request.surface_id) {
                            Ok(id) => state.window_center_point(id).map(|p| (p, "window")),
                            Err(error) => Err(error),
                        }
                    }
                }
            };
            match aim.and_then(|(point, target)| state.warp_pointer(point, target)) {
                Ok(pointer) => Some(BridgeResponse::pointer_ok("pointer-warp", pointer)),
                Err(error) => Some(BridgeResponse::err("pointer-warp", error)),
            }
        }
        // Server-initiated drag-and-drop (see `drag.rs`): the Shell
        // drags an item OUT of its own surface while its press is
        // held — `{"v":1,"op":"drag-start","drag":{"items":
        // [{"mime":"text/uri-list","data":"file:///…\r\n"}],
        // "actions":["copy"]}}`. Genesis owns the payload, serves
        // it on the target's `receive`, and reports the outcome as
        // unsolicited `drag-accepted` / `drag-action` /
        // `drag-dropped` / `drag-cancelled` / `drag-finished`
        // events. `drag-state` is the read-only query.
        "drag-start" => {
            let Some(drag) = request.drag else {
                return Some(BridgeResponse::err("drag-start", "malformed request"));
            };
            let items = drag
                .items
                .into_iter()
                .map(|item| crate::drag::ServerDragItem {
                    mime: item.mime,
                    data: item.data,
                })
                .collect();
            match state.start_server_drag(items, &drag.actions) {
                Ok(()) => Some(BridgeResponse::drag_ok(
                    "drag-start",
                    state.drag_state_json(),
                )),
                Err(error) => Some(BridgeResponse::err("drag-start", error)),
            }
        }
        "drag-state" => Some(BridgeResponse::drag_ok(
            "drag-state",
            state.drag_state_json(),
        )),
        _ => Some(BridgeResponse::err(&request.op, "unknown op")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> BridgeRequest {
        serde_json::from_slice(line.as_bytes()).unwrap()
    }

    #[test]
    fn menu_set_parses_a_menu_object() {
        let request = parse(
            r#"{"v":1,"op":"menu-set","session":"runtime:123","menu":{"id":"file","title":"File","items":[{"id":"open","label":"Open"},{"separator":true},{"id":"quit","label":"Quit","shortcut":"⌘Q"}]}}"#,
        );
        assert_eq!(request.op, "menu-set");
        assert_eq!(request.session.as_deref(), Some("runtime:123"));
        let menu: crate::menu::Menu = serde_json::from_value(request.menu.unwrap()).unwrap();
        assert_eq!(menu.id, "file");
        assert_eq!(menu.items.len(), 3);
        assert!(menu.validate().is_ok());
        assert!(request.items.is_none());
    }

    #[test]
    fn text_input_active_parses_active_true() {
        let request =
            parse(r#"{"v":1,"op":"text-input-active","session":"runtime:123","active":true}"#);
        assert_eq!(request.op, "text-input-active");
        assert_eq!(request.session.as_deref(), Some("runtime:123"));
        assert_eq!(request.active, Some(true));
    }

    #[test]
    fn text_input_active_parses_active_false() {
        let request =
            parse(r#"{"v":1,"op":"text-input-active","session":"runtime:123","active":false}"#);
        assert_eq!(request.active, Some(false));
    }

    #[test]
    fn text_input_active_without_active_parses_to_none() {
        // The handler refuses this as "malformed request" — the
        // parse itself must not fail the whole line.
        let request = parse(r#"{"v":1,"op":"text-input-active","session":"runtime:123"}"#);
        assert_eq!(request.active, None);
    }

    #[test]
    fn menu_open_by_id_parses_a_string_menu() {
        let request = parse(
            r#"{"v":1,"op":"menu-open","session":"runtime:123","menu":"file","x":120,"y":32}"#,
        );
        assert_eq!(request.op, "menu-open");
        assert_eq!(request.menu.as_ref().unwrap().as_str(), Some("file"));
        assert_eq!(request.x, Some(120));
        assert_eq!(request.y, Some(32));
        assert!(request.items.is_none());
    }

    #[test]
    fn menu_open_inline_parses_items() {
        let request = parse(
            r#"{"v":1,"op":"menu-open","session":"runtime:123","items":[{"id":"copy","label":"Copy"}],"x":400,"y":300}"#,
        );
        assert_eq!(request.op, "menu-open");
        assert!(request.menu.is_none());
        let items = request.items.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "copy");
        assert!(items[0].validate().is_ok());
    }

    #[test]
    fn menu_clear_and_close_parse_without_a_menu() {
        let clear = parse(r#"{"v":1,"op":"menu-clear","session":"runtime:123"}"#);
        assert_eq!(clear.op, "menu-clear");
        assert!(clear.menu.is_none());
        assert!(clear.items.is_none());
        let close = parse(r#"{"v":1,"op":"menu-close","session":"runtime:123"}"#);
        assert_eq!(close.op, "menu-close");
        // Gap fill 3 ops parse with their fields.
        let appearance =
            parse(r##"{"v":1,"op":"menu-appearance","mode":"light","accent":"#5B5BD6"}"##);
        assert_eq!(appearance.op, "menu-appearance");
        assert_eq!(appearance.mode.as_deref(), Some("light"));
        assert_eq!(appearance.accent.as_deref(), Some("#5B5BD6"));
        let center = parse(r#"{"v":1,"op":"window-center","surface_id":7}"#);
        assert_eq!(center.op, "window-center");
        let back = parse(r#"{"v":1,"op":"window-send-to-back","surface_id":7}"#);
        assert_eq!(back.op, "window-send-to-back");
        let policy = parse(r#"{"v":1,"op":"placement-policy","policy":"center"}"#);
        assert_eq!(policy.op, "placement-policy");
        assert_eq!(policy.policy.as_deref(), Some("center"));
        assert!(close.menu.is_none());
    }

    #[test]
    fn supervisor_unlock_parses() {
        let request = parse(r#"{"v":1,"op":"supervisor-unlock"}"#);
        assert_eq!(request.op, "supervisor-unlock");
        assert!(request.session.is_none());
        assert!(request.menu.is_none());
        assert!(request.items.is_none());
    }

    #[test]
    fn window_ops_parse() {
        let request = parse(r#"{"v":1,"op":"window-move","surface_id":7,"x":200,"y":150}"#);
        assert_eq!(request.op, "window-move");
        assert_eq!(request.surface_id, Some(7));
        assert_eq!(request.x, Some(200));
        assert_eq!(request.y, Some(150));
        let request =
            parse(r#"{"v":1,"op":"window-resize","session":"runtime:123","w":800,"h":600}"#);
        assert_eq!(request.op, "window-resize");
        assert_eq!(request.session.as_deref(), Some("runtime:123"));
        assert_eq!(request.w, Some(800));
        assert_eq!(request.h, Some(600));
        let request =
            parse(r#"{"v":1,"op":"window-fullscreen","session":"runtime:123","fullscreen":true}"#);
        assert_eq!(request.op, "window-fullscreen");
        assert_eq!(request.fullscreen, Some(true));
        let request = parse(r#"{"v":1,"op":"window-status","surface_id":7}"#);
        assert_eq!(request.op, "window-status");
        assert_eq!(request.surface_id, Some(7));
        let request = parse(r#"{"v":1,"op":"force-kill","session":"runtime:123"}"#);
        assert_eq!(request.op, "force-kill");
        assert_eq!(request.session.as_deref(), Some("runtime:123"));
    }

    #[test]
    fn display_output_parses_output_and_size() {
        let request =
            parse(r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":1920,"h":1080}"#);
        assert_eq!(request.op, "display-output");
        assert_eq!(request.output.as_deref(), Some("SEVYN-2"));
        assert_eq!(request.w, Some(1920));
        assert_eq!(request.h, Some(1080));
        assert!(request.mode.is_none());
        assert!(request.side.is_none());
    }

    #[test]
    fn display_status_parses_without_display_fields() {
        let request = parse(r#"{"v":1,"op":"display-status"}"#);
        assert_eq!(request.op, "display-status");
        assert!(request.output.is_none());
        assert!(request.w.is_none());
        assert!(request.h.is_none());
    }

    #[test]
    fn display_mode_parses_mode_and_side() {
        let request = parse(r#"{"v":1,"op":"display-mode","mode":"extend","side":"left"}"#);
        assert_eq!(request.op, "display-mode");
        assert_eq!(request.mode.as_deref(), Some("extend"));
        assert_eq!(request.side.as_deref(), Some("left"));
        assert!(request.output.is_none());
    }

    /// A live `GenesisState` with two outputs the way the
    /// standalone backend claims them (see `drm.rs`
    /// `claim_output`): the 1280x800 primary SEVYN-1 on eDP-1
    /// and a 1920x1080 secondary SEVYN-2 on HDMI-A-1, with the
    /// per-output display info the claim records — the modes each
    /// connector reports. The display is returned alongside the
    /// state so it stays alive for the whole test.
    fn two_output_state() -> (
        smithay::reexports::wayland_server::Display<GenesisState>,
        GenesisState,
    ) {
        use crate::display::{ModeInfo, OutputDisplay};
        use smithay::utils::{Logical, Point, Size, Transform};
        let display = smithay::reexports::wayland_server::Display::<GenesisState>::new()
            .expect("wayland display");
        let mut state = GenesisState::new(display.handle(), Size::from((1280, 800)));
        let second = crate::output::create_output_with(
            &display.handle(),
            crate::output::OutputSpec {
                physical_size: Size::from((1920, 1080)),
                scale: 1.0,
                transform: Transform::Normal,
                physical_mm: None,
                refresh: 60000,
                model: "Genesis DRM output",
                name: "SEVYN-2",
                location: Point::from((0, 0)),
            },
        );
        state.add_output(second, Point::<i32, Logical>::from((0, 0)));
        let mode = |w: u16, h: u16, refresh: u32, preferred: bool| ModeInfo {
            w,
            h,
            refresh,
            preferred,
        };
        state.output_display.insert(
            "SEVYN-1".to_string(),
            OutputDisplay {
                connector: "eDP-1".to_string(),
                mode: mode(1280, 800, 60_000, true),
                modes: vec![mode(1280, 800, 60_000, true)],
                make: Some("SAM".to_string()),
                model: Some("Odyssey G9".to_string()),
                serial: Some("H4ZN300123".to_string()),
                vrr_capable: true,
                vrr_crtc: true,
                vrr_enabled: Some(true),
                vrr_range_hz: Some((48, 144)),
                driver: Some(crate::display::DriverInfo {
                    name: "i915".to_string(),
                    version: (1, 6, 0),
                    date: "20240101".to_string(),
                }),
                present: crate::display::PresentStats {
                    frames: 120,
                    last_sequence: Some(4096),
                    last_monotonic_ns: Some(123_456_789),
                },
            },
        );
        state.output_display.insert(
            "SEVYN-2".to_string(),
            OutputDisplay {
                connector: "HDMI-A-1".to_string(),
                mode: mode(1920, 1080, 60_000, true),
                modes: vec![
                    mode(3840, 2160, 30_000, false),
                    mode(1920, 1080, 60_000, true),
                    mode(1280, 720, 60_000, false),
                ],
                make: None,
                model: None,
                serial: None,
                vrr_capable: false,
                vrr_crtc: false,
                vrr_enabled: None,
                vrr_range_hz: None,
                driver: None,
                present: crate::display::PresentStats::default(),
            },
        );
        (display, state)
    }

    /// Run one bridge line against the state and unwrap the reply.
    /// The display ops take no supervisor identity, so the peer
    /// pid / runtime pid are inert here.
    fn bridge(state: &mut GenesisState, line: &str) -> BridgeResponse {
        handle_bridge_request(state, line.as_bytes(), 0, None).expect("bridge reply")
    }

    /// Run one bridge line as a peer pid against a runtime pid
    /// (for the supervisor-gated ops).

    #[test]
    fn global_shortcuts_bind_list_unbind_over_the_bridge() {
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"global-shortcuts-bind","session":"runtime:4242","shortcuts":[{"id":"talk","description":"Push to talk","preferred_trigger":"F9"},{"id":"lock-steal","description":"Nope","preferred_trigger":"LOGO+l"}]}"#,
        );
        assert!(response.ok);
        let shortcuts = response.shortcuts.expect("shortcut results");
        assert!(shortcuts[0].bound);
        assert_eq!(shortcuts[0].trigger, "F9");
        assert!(!shortcuts[1].bound);
        assert_eq!(
            shortcuts[1].error.as_deref(),
            Some("reserved by system shortcut super+l")
        );
        // List sees the bound one; another session cannot take F9.
        let response = bridge(&mut state, r#"{"v":1,"op":"global-shortcuts-list"}"#);
        assert_eq!(response.shortcuts.expect("list").len(), 1);
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"global-shortcuts-bind","session":"runtime:7","shortcuts":[{"id":"talk","description":"Mine","trigger":"F9"}]}"#,
        );
        assert!(!response.shortcuts.expect("results")[0].bound);
        // Unbind frees it.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"global-shortcuts-unbind","session":"runtime:4242","id":"talk"}"#,
        );
        assert!(response.ok);
        assert!(response.shortcuts.expect("remaining").is_empty());
        // Malformed: no session / no shortcuts.
        for line in [
            r#"{"v":1,"op":"global-shortcuts-bind","shortcuts":[]}"#,
            r#"{"v":1,"op":"global-shortcuts-bind","session":"runtime:1"}"#,
            r#"{"v":1,"op":"global-shortcuts-unbind"}"#,
        ] {
            assert!(!bridge(&mut state, line).ok, "line {line} must fail");
        }
    }

    #[test]
    fn pointer_warp_and_state_over_the_bridge() {
        let (_display, mut state) = two_output_state();
        let response = bridge(&mut state, r#"{"v":1,"op":"pointer-warp","x":100,"y":120}"#);
        assert!(response.ok);
        let pointer = response.pointer.expect("pointer");
        assert_eq!((pointer.x, pointer.y), (100.0, 120.0));
        assert!(!pointer.clamped);
        assert_eq!(state.pointer_location.x, 100.0);
        let response = bridge(&mut state, r#"{"v":1,"op":"pointer-state"}"#);
        assert_eq!(response.pointer.expect("pointer").y, 120.0);
        // Off the union: clamped, and the reply says so.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"pointer-warp","x":99999,"y":-50}"#,
        );
        let pointer = response.pointer.expect("pointer");
        assert!(pointer.clamped);
        assert_eq!(pointer.requested_x, 99999.0);
        // Output centre by name and primary target.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"pointer-warp","output":"SEVYN-1"}"#,
        );
        assert!(response.ok);
        assert_eq!(response.pointer.expect("pointer").target, "output");
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"pointer-warp","target":"primary-output"}"#,
        );
        assert!(response.ok);
        // Ambiguous / unknown aims refuse and move nothing.
        let before = state.pointer_location;
        for line in [
            r#"{"v":1,"op":"pointer-warp"}"#,
            r#"{"v":1,"op":"pointer-warp","x":10}"#,
            r#"{"v":1,"op":"pointer-warp","x":10,"y":10,"output":"SEVYN-1"}"#,
            r#"{"v":1,"op":"pointer-warp","output":"SEVYN-99"}"#,
            r#"{"v":1,"op":"pointer-warp","surface_id":99}"#,
            r#"{"v":1,"op":"pointer-warp","target":"focused-window"}"#,
            r#"{"v":1,"op":"pointer-warp","target":"moon"}"#,
        ] {
            assert!(!bridge(&mut state, line).ok, "line {line} must fail");
        }
        assert_eq!(state.pointer_location, before);
    }

    fn bridge_as(
        state: &mut GenesisState,
        line: &str,
        peer_pid: u32,
        runtime_pid: Option<u32>,
    ) -> BridgeResponse {
        handle_bridge_request(state, line.as_bytes(), peer_pid, runtime_pid).expect("bridge reply")
    }

    #[test]
    fn tiling_mode_toggle_state_and_float_errors_over_the_bridge() {
        let (_display, mut state) = two_output_state();
        // Default floating; toggle on, read back, toggle off.
        let response = bridge(&mut state, r#"{"v":1,"op":"tiling-state"}"#);
        assert!(response.ok);
        assert_eq!(response.tiling, Some(false));
        assert_eq!(response.current, Some(0));
        let response = bridge(&mut state, r#"{"v":1,"op":"tiling-mode"}"#);
        assert!(response.ok);
        assert_eq!(response.tiling, Some(true));
        assert!(state.workspaces.current_tiling());
        // Explicit set is idempotent; a named index creates and
        // tiles that workspace without switching to it.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"tiling-mode","enabled":true,"index":2}"#,
        );
        assert!(response.ok);
        assert_eq!(response.tiling, Some(true));
        assert_eq!(response.current, Some(2));
        assert!(state.workspaces.tiling_at(2));
        assert_eq!(state.workspaces.current, 0);
        let response = bridge(&mut state, r#"{"v":1,"op":"tiling-mode","enabled":false}"#);
        assert_eq!(response.tiling, Some(false));
        assert!(!state.workspaces.current_tiling());
        // Negative indices and a missing floating field refuse.
        for line in [
            r#"{"v":1,"op":"tiling-mode","index":-1}"#,
            r#"{"v":1,"op":"tiling-state","index":-1}"#,
            r#"{"v":1,"op":"window-float","surface_id":7}"#,
        ] {
            let response = bridge(&mut state, line);
            assert!(!response.ok, "line {line} must fail");
            assert_eq!(response.error.as_deref(), Some("malformed request"));
        }
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"window-float","surface_id":7,"floating":true}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("unknown window"));
    }

    #[test]
    fn window_move_unknown_surface_id() {
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"window-move","surface_id":7,"x":200,"y":150}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("unknown window"));
    }

    #[test]
    fn window_status_unknown_session() {
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"window-status","session":"runtime:123"}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("unknown window"));
    }

    #[test]
    fn window_move_malformed_without_xy() {
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"window-move","session":"runtime:123"}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("malformed request"));
    }

    #[test]
    fn window_resize_malformed_without_size_or_with_zero_size() {
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"window-resize","session":"runtime:123","w":800}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("malformed request"));
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"window-resize","session":"runtime:123","w":0,"h":600}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("malformed request"));
    }

    #[test]
    fn window_fullscreen_malformed_without_flag() {
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"window-fullscreen","session":"runtime:123"}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("malformed request"));
    }

    #[test]
    fn force_kill_refused_without_runtime_pid() {
        // No runtime pid: there is no supervisor identity, so the op
        // is refused outright — fail-closed, like supervisor-unlock.
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"force-kill","session":"runtime:123"}"#,
        );
        assert!(!response.ok);
        assert_eq!(
            response.error.as_deref(),
            Some("refused: not the supervisor")
        );
    }

    #[test]
    fn force_kill_refused_for_wrong_peer() {
        let (_display, mut state) = two_output_state();
        let response = bridge_as(
            &mut state,
            r#"{"v":1,"op":"force-kill","session":"runtime:123"}"#,
            123,
            Some(999),
        );
        assert!(!response.ok);
        assert_eq!(
            response.error.as_deref(),
            Some("refused: not the supervisor")
        );
    }

    #[test]
    fn force_kill_unknown_session_for_supervisor() {
        // The gate passes (peer is the runtime pid) and the op then
        // fails on the session — the supervisor gets a real error,
        // not a refusal.
        let (_display, mut state) = two_output_state();
        let response = bridge_as(
            &mut state,
            r#"{"v":1,"op":"force-kill","session":"runtime:123"}"#,
            999,
            Some(999),
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("unknown session"));
    }

    #[test]
    fn display_output_accepts_a_reported_mode_and_remembers_it() {
        use crate::display::RememberedDisplay;
        let (_display, mut state) = two_output_state();
        state.needs_redraw = false;
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":1920,"h":1080}"#,
        );
        assert!(response.ok);
        assert!(response.error.is_none());
        assert_eq!(response.mode.as_deref(), Some("mirror"));
        // Recorded in the per-display memory and armed for the
        // backend's next round — the op owns the state, not the
        // modeset (see `drm.rs` `apply_display_mode_change`).
        assert_eq!(
            state.remembered_display("HDMI-A-1"),
            Some(RememberedDisplay {
                side: crate::display::DisplaySide::Right,
                mode: (1920, 1080),
            })
        );
        assert!(state.display_mode_dirty);
        assert!(state.needs_redraw);
    }

    #[test]
    fn display_output_rejects_a_size_the_connector_never_reported() {
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":800,"h":600}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("no mode at that size"));
        // Nothing recorded, nothing armed.
        assert_eq!(state.remembered_display("HDMI-A-1"), None);
        assert!(!state.display_mode_dirty);
    }

    #[test]
    fn display_output_refuses_the_primary_output() {
        // The primary's mode is fixed at startup — Settings shows
        // it read-only, and the bridge refuses a change even
        // though the size is one the connector reports.
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-output","output":"SEVYN-1","w":1280,"h":800}"#,
        );
        assert!(!response.ok);
        assert_eq!(
            response.error.as_deref(),
            Some("primary output mode is fixed")
        );
        assert_eq!(state.remembered_display("eDP-1"), None);
        assert!(!state.display_mode_dirty);
    }

    #[test]
    fn display_output_refuses_an_unknown_output() {
        // The nested backend claims no DRM output, so it has no
        // entry at all — the same refusal a nested client gets.
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-output","output":"SEVYN-9","w":1920,"h":1080}"#,
        );
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("unknown output"));
        assert!(!state.display_mode_dirty);
    }

    #[test]
    fn display_output_rejects_malformed_requests() {
        let (_display, mut state) = two_output_state();
        for line in [
            r#"{"v":1,"op":"display-output","w":1920,"h":1080}"#,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","h":1080}"#,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":1920}"#,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":0,"h":1080}"#,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":1920,"h":0}"#,
        ] {
            let response = bridge(&mut state, line);
            assert!(!response.ok, "line {line} must fail");
            assert_eq!(response.error.as_deref(), Some("malformed request"));
        }
        assert_eq!(state.remembered_display("HDMI-A-1"), None);
        assert!(!state.display_mode_dirty);
    }

    #[test]
    fn display_output_in_mirror_remembers_the_mode_for_extend() {
        // The mode is armed in mirror (the default): the op
        // records it in the per-display memory, and it is still
        // there after extend is armed — the backend's apply reads
        // exactly this memory (see `drm.rs`
        // `apply_display_mode_change`).
        use crate::display::RememberedDisplay;
        let (_display, mut state) = two_output_state();
        assert_eq!(state.display_mode.as_str(), "mirror");
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":1280,"h":720}"#,
        );
        assert!(response.ok);
        assert_eq!(
            state.remembered_display("HDMI-A-1"),
            Some(RememberedDisplay {
                side: crate::display::DisplaySide::Right,
                mode: (1280, 720),
            })
        );
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-mode","mode":"extend","side":"left"}"#,
        );
        assert!(response.ok);
        assert_eq!(state.display_mode.as_str(), "extend");
        assert_eq!(
            state.remembered_display("HDMI-A-1"),
            Some(RememberedDisplay {
                side: crate::display::DisplaySide::Right,
                mode: (1280, 720),
            })
        );
    }

    #[test]
    fn display_output_keeps_a_remembered_side() {
        // The side precedence in the op: a remembered side wins
        // over the current arrangement's side, which wins over the
        // Right default. A display that lived on the left stays on
        // the left when its mode changes.
        use crate::display::{DisplaySide, RememberedDisplay};
        let (_display, mut state) = two_output_state();
        state.remember_display("HDMI-A-1", DisplaySide::Left, (1280, 720));
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-output","output":"SEVYN-2","w":1920,"h":1080}"#,
        );
        assert!(response.ok);
        assert_eq!(
            state.remembered_display("HDMI-A-1"),
            Some(RememberedDisplay {
                side: DisplaySide::Left,
                mode: (1920, 1080),
            })
        );
    }

    #[test]
    fn display_mode_arms_extend_left_and_mirror() {
        use crate::display::{DisplayMode, DisplaySide};
        let (_display, mut state) = two_output_state();
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-mode","mode":"extend","side":"left"}"#,
        );
        assert!(response.ok);
        assert_eq!(response.mode.as_deref(), Some("extend"));
        assert_eq!(
            state.display_mode,
            DisplayMode::Extend {
                side: DisplaySide::Left
            }
        );
        assert!(state.display_mode_dirty);
        let response = bridge(&mut state, r#"{"v":1,"op":"display-mode","mode":"mirror"}"#);
        assert!(response.ok);
        assert_eq!(response.mode.as_deref(), Some("mirror"));
        assert_eq!(state.display_mode, DisplayMode::Mirror);
        assert!(state.display_mode_dirty);
    }

    #[test]
    fn display_mode_defaults_to_the_right_side() {
        use crate::display::{DisplayMode, DisplaySide};
        let (_display, mut state) = two_output_state();
        let response = bridge(&mut state, r#"{"v":1,"op":"display-mode","mode":"extend"}"#);
        assert!(response.ok);
        assert_eq!(
            state.display_mode,
            DisplayMode::Extend {
                side: DisplaySide::Right
            }
        );
    }

    #[test]
    fn display_mode_rejects_a_bad_mode_and_a_bad_side() {
        let (_display, mut state) = two_output_state();
        for line in [
            r#"{"v":1,"op":"display-mode","mode":"sideways"}"#,
            r#"{"v":1,"op":"display-mode"}"#,
            r#"{"v":1,"op":"display-mode","mode":"extend","side":"up"}"#,
        ] {
            let response = bridge(&mut state, line);
            assert!(!response.ok, "line {line} must fail");
            assert_eq!(response.error.as_deref(), Some("malformed request"));
        }
        // Nothing armed by the bad requests.
        assert_eq!(state.display_mode.as_str(), "mirror");
        assert!(!state.display_mode_dirty);
    }

    #[test]
    fn display_mode_rearming_the_same_mode_is_a_no_op() {
        let (_display, mut state) = two_output_state();
        let response = bridge(&mut state, r#"{"v":1,"op":"display-mode","mode":"extend"}"#);
        assert!(response.ok);
        assert!(state.display_mode_dirty);
        // Simulate the backend applying it (the apply owns the
        // clear — see `drm.rs`); re-arming the same mode arms
        // nothing.
        state.display_mode_dirty = false;
        let response = bridge(&mut state, r#"{"v":1,"op":"display-mode","mode":"extend"}"#);
        assert!(response.ok);
        assert!(!state.display_mode_dirty);
    }

    #[test]
    fn display_primary_and_backdrop_blur_ops() {
        use crate::display::{DisplayMode, DisplaySide};
        let (_display, mut state) = two_output_state();
        // Above/below sides arm like left/right.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-mode","mode":"extend","side":"below"}"#,
        );
        assert!(response.ok);
        assert_eq!(
            state.display_mode,
            DisplayMode::Extend {
                side: DisplaySide::Below
            }
        );
        // Primary switch swaps outputs[0] and arms re-apply.
        state.display_mode_dirty = false;
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-primary","output":"SEVYN-2"}"#,
        );
        assert!(response.ok);
        assert_eq!(state.output.name(), "SEVYN-2");
        assert_eq!(state.outputs[0].name(), "SEVYN-2");
        assert!(state.display_mode_dirty);
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-primary","output":"SEVYN-9"}"#,
        );
        assert!(!response.ok);
        // Backdrop blur region set + remove.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"backdrop-blur","id":"dock","x":10,"y":700,"w":400,"h":60,"radius":20}"#,
        );
        assert!(response.ok);
        assert_eq!(state.backdrop_blur_regions.len(), 1);
        assert_eq!(state.backdrop_blur_regions[0].output, "SEVYN-2");
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"backdrop-blur","id":"dock","enabled":false}"#,
        );
        assert!(response.ok);
        assert!(state.backdrop_blur_regions.is_empty());
        // Status carries EDID identity for SEVYN-1.
        let response = bridge(&mut state, r#"{"v":1,"op":"display-status"}"#);
        let outputs = response.outputs.unwrap();
        let sevyn1 = outputs.iter().find(|o| o.name == "SEVYN-1").unwrap();
        assert_eq!(sevyn1.make.as_deref(), Some("SAM"));
        assert_eq!(sevyn1.model.as_deref(), Some("Odyssey G9"));
        assert_eq!(sevyn1.serial.as_deref(), Some("H4ZN300123"));
        assert!(outputs[0].primary);
    }

    #[test]
    fn display_status_reports_modes_side_and_primary() {
        let (_display, mut state) = two_output_state();
        let response = bridge(&mut state, r#"{"v":1,"op":"display-status"}"#);
        assert!(response.ok);
        assert_eq!(response.mode.as_deref(), Some("mirror"));
        assert!(response.side.is_none());
        let outputs = response.outputs.as_ref().unwrap();
        assert_eq!(outputs.len(), 2);
        // The primary: current mode + its reported modes, flagged.
        assert_eq!(outputs[0].name, "SEVYN-1");
        assert!(outputs[0].primary);
        assert_eq!(outputs[0].mode_w, 1280);
        assert_eq!(outputs[0].mode_h, 800);
        assert_eq!(outputs[0].refresh, 60);
        assert_eq!(outputs[0].modes.len(), 1);
        assert_eq!(outputs[0].modes[0].w, 1280);
        // The secondary: the mode in effect + every reported mode,
        // largest first — the order the claim recorded.
        assert_eq!(outputs[1].name, "SEVYN-2");
        assert!(!outputs[1].primary);
        assert_eq!(outputs[1].mode_w, 1920);
        assert_eq!(outputs[1].mode_h, 1080);
        assert_eq!(outputs[1].refresh, 60);
        assert_eq!(outputs[1].modes.len(), 3);
        assert_eq!(outputs[1].modes[0].w, 3840);
        assert_eq!(outputs[1].modes[0].h, 2160);
        assert!(outputs[1].modes[1].preferred);
        // After extend is armed, the status carries the side.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-mode","mode":"extend","side":"left"}"#,
        );
        assert!(response.ok);
        let response = bridge(&mut state, r#"{"v":1,"op":"display-status"}"#);
        assert_eq!(response.mode.as_deref(), Some("extend"));
        assert_eq!(response.side.as_deref(), Some("left"));
    }

    #[test]
    fn display_status_exposes_driver_hdr_vrr_and_present_truth() {
        let (_display, mut state) = two_output_state();
        // SEVYN-1 fixture: VRR supported 48-144, i915 1.6.0,
        // 120 presented frames. Give it HDR caps (PQ, code 138).
        let color = crate::color::pipeline::OutputColorState {
            hdr_caps: Some(crate::color::edid::HdrSinkCaps {
                supports_pq: true,
                supports_hlg: true,
                static_metadata_type1: true,
                desired_max_luminance: 138,
                ..Default::default()
            }),
            ..Default::default()
        };
        state.color_states.insert("SEVYN-1".to_string(), color);
        // SEVYN-2: caps parse but advertise only SDR — not HDR.
        let sdr = crate::color::pipeline::OutputColorState {
            hdr_caps: Some(crate::color::edid::HdrSinkCaps {
                supports_sdr: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        state.color_states.insert("SEVYN-2".to_string(), sdr);

        let response = bridge(&mut state, r#"{"v":1,"op":"display-status"}"#);
        let outputs = response.outputs.as_ref().unwrap();
        assert_eq!(outputs[0].refresh_mhz, 60_000);
        assert_eq!(outputs[0].modes[0].refresh_mhz, 60_000);
        assert!(outputs[0].vrr_supported);
        assert_eq!(outputs[0].vrr_enabled, Some(true));
        assert_eq!(outputs[0].vrr_min_hz, Some(48));
        assert_eq!(outputs[0].vrr_max_hz, Some(144));
        assert!(outputs[0].hdr_capable);
        assert!(!outputs[0].hdr_signalled);
        assert_eq!(outputs[0].hdr_peak_luminance, Some(993));
        assert_eq!(outputs[0].hdr_eotfs, vec!["pq", "hlg"]);
        let driver = outputs[0].driver.as_ref().unwrap();
        assert_eq!(driver.name, "i915");
        assert_eq!(driver.version, "1.6.0");
        assert_eq!(outputs[0].present_frames, 120);
        assert_eq!(outputs[0].present_sequence, Some(4096));
        assert_eq!(outputs[0].present_monotonic_ns, Some(123_456_789));
        // Honest unsupported reporting on the second output.
        assert!(!outputs[1].vrr_supported);
        assert_eq!(outputs[1].vrr_min_hz, None);
        assert!(!outputs[1].hdr_capable);
        assert!(outputs[1].hdr_eotfs.is_empty());
        assert!(outputs[1].driver.is_none());
        assert_eq!(outputs[1].present_frames, 0);
        assert_eq!(outputs[1].present_sequence, None);
        // The wire form carries the new fields (additive JSON).
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains(r#""refresh_mhz":60000"#), "{json}");
        assert!(
            json.contains(r#""driver":{"name":"i915","version":"1.6.0""#),
            "{json}"
        );
    }

    #[test]
    fn display_vrr_force_auto_and_refusals() {
        let (_display, mut state) = two_output_state();
        // SEVYN-1 is VRR-capable in the fixture, SEVYN-2 is not.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-vrr","output":"SEVYN-1","enabled":true}"#,
        );
        assert!(response.ok);
        assert_eq!(state.vrr_forced.get("SEVYN-1"), Some(&true));
        // Status reports capability + the override.
        let response = bridge(&mut state, r#"{"v":1,"op":"display-status"}"#);
        let outputs = response.outputs.as_ref().unwrap();
        assert!(outputs[0].vrr_capable);
        assert_eq!(outputs[0].vrr_forced, Some(true));
        assert!(!outputs[1].vrr_capable);
        assert_eq!(outputs[1].vrr_forced, None);
        // Forcing on a non-capable output is refused.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-vrr","output":"SEVYN-2","enabled":true}"#,
        );
        assert!(!response.ok);
        // Forcing off a non-capable output is fine (it is off anyway).
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-vrr","output":"SEVYN-2","enabled":false}"#,
        );
        assert!(response.ok);
        // Auto clears the override.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-vrr","output":"SEVYN-1","auto":true}"#,
        );
        assert!(response.ok);
        assert!(!state.vrr_forced.contains_key("SEVYN-1"));
        // Unknown output and malformed requests are errors.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-vrr","output":"SEVYN-9","enabled":true}"#,
        );
        assert!(!response.ok);
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"display-vrr","output":"SEVYN-1"}"#,
        );
        assert!(!response.ok);
    }

    #[test]
    fn display_status_without_display_info_falls_back_to_geometry() {
        // No DRM output claimed (nested mode, or an output from
        // before P5's map): the geometry is the mode size at scale
        // 1, and there is no mode list to pick from — the UI shows
        // the output read-only. Phase C2: the mode + refresh come
        // from the runtime record now (the nested output's mode is
        // 1280x800@60Hz), not from the missing display info.
        use smithay::utils::Size;
        let display = smithay::reexports::wayland_server::Display::<GenesisState>::new()
            .expect("wayland display");
        let mut state = GenesisState::new(display.handle(), Size::from((1280, 800)));
        let response = bridge(&mut state, r#"{"v":1,"op":"display-status"}"#);
        assert!(response.ok);
        let outputs = response.outputs.as_ref().unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].name, "SEVYN-1");
        assert!(outputs[0].primary);
        assert_eq!(outputs[0].mode_w, 1280);
        assert_eq!(outputs[0].mode_h, 800);
        assert_eq!(outputs[0].refresh, 60);
        assert!(outputs[0].modes.is_empty());
        assert_eq!(outputs[0].scale, 1.0);
        assert!(outputs[0].enabled);
    }

    #[test]
    fn accessibility_state_reports_defaults() {
        use smithay::utils::Size;
        let display = smithay::reexports::wayland_server::Display::<GenesisState>::new()
            .expect("wayland display");
        let mut state = GenesisState::new(display.handle(), Size::from((1280, 800)));
        let response = bridge(&mut state, r#"{"v":1,"op":"accessibility-state"}"#);
        assert!(response.ok);
        let a11y = response.accessibility.as_ref().unwrap();
        assert!(!a11y.sticky_keys);
        assert!(!a11y.slow_keys);
        assert!(!a11y.bounce_keys);
        assert_eq!(a11y.slow_delay_ms, 500);
        assert_eq!(a11y.bounce_delay_ms, 300);
        assert!(!a11y.high_contrast);
        assert!(!a11y.magnifier);
        assert_eq!(a11y.magnifier_zoom, 2.0);
        assert!(a11y.focus.session.is_empty());
    }

    #[test]
    fn accessibility_set_applies_and_replies_with_new_state() {
        use smithay::utils::Size;
        let display = smithay::reexports::wayland_server::Display::<GenesisState>::new()
            .expect("wayland display");
        let mut state = GenesisState::new(display.handle(), Size::from((1280, 800)));
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"accessibility-set","accessibility":{"sticky_keys":true,"magnifier":true,"magnifier_mode":"lens","magnifier_zoom":3.0,"high_contrast":true}}"#,
        );
        assert!(response.ok);
        let a11y = response.accessibility.as_ref().unwrap();
        assert!(a11y.sticky_keys);
        assert!(a11y.magnifier);
        assert_eq!(
            a11y.magnifier_mode,
            crate::accessibility::MagnifierMode::Lens
        );
        assert_eq!(a11y.magnifier_zoom, 3.0);
        assert!(a11y.high_contrast);
        // Unknown keys are ignored, not an error.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"accessibility-set","accessibility":{"not_a_setting":true}}"#,
        );
        assert!(response.ok);
    }

    #[test]
    fn accessibility_set_malformed_applies_nothing() {
        use smithay::utils::Size;
        let display = smithay::reexports::wayland_server::Display::<GenesisState>::new()
            .expect("wayland display");
        let mut state = GenesisState::new(display.handle(), Size::from((1280, 800)));
        // A wrong type is an error and applies nothing — sticky
        // keys stay off even though the same object also enables
        // the magnifier.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"accessibility-set","accessibility":{"sticky_keys":true,"magnifier_zoom":"far"}}"#,
        );
        assert!(!response.ok);
        assert!(response.error.is_some());
        let response = bridge(&mut state, r#"{"v":1,"op":"accessibility-state"}"#);
        let a11y = response.accessibility.as_ref().unwrap();
        assert!(!a11y.sticky_keys);
        assert!(!a11y.magnifier);
        // No accessibility object at all is malformed.
        let response = bridge(&mut state, r#"{"v":1,"op":"accessibility-set"}"#);
        assert!(!response.ok);
        // An out-of-range zoom is an error, not a clamp.
        let response = bridge(
            &mut state,
            r#"{"v":1,"op":"accessibility-set","accessibility":{"magnifier_zoom":99.0}}"#,
        );
        assert!(!response.ok);
    }

    #[test]
    fn old_ops_still_parse() {
        let ping = parse(r#"{"v":1,"op":"ping"}"#);
        assert_eq!(ping.op, "ping");
        assert!(ping.menu.is_none());
        assert!(ping.items.is_none());
        let adopt = parse(
            r#"{"v":1,"op":"adopt","session":"runtime:123","chromium_pid":456,"rect":{"x":0,"y":0,"w":800,"h":600}}"#,
        );
        assert_eq!(adopt.op, "adopt");
        assert_eq!(adopt.chromium_pid, Some(456));
        assert_eq!(adopt.rect.unwrap().w, 800);
    }
}
