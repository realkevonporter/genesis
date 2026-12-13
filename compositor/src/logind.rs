// SPDX-License-Identifier: GPL-3.0-or-later
//! logind integration: `PrepareForSleep`, session `Lock`/`Unlock`,
//! delay inhibitors, and the locked hint.
//!
//! Phase C15 suspends through the direct kernel path (`power.rs`)
//! and named logind as the follow-up. This module is that follow-up,
//! for the suspends Genesis does *not* initiate itself — `systemctl
//! suspend`, a logind lid action, another session's request — plus
//! the session lock signals `loginctl lock-session` sends:
//!
//! * At startup Genesis takes a logind **delay inhibitor**
//!   (`Inhibit("sleep", …, "delay")`). When logind is about to
//!   suspend it emits `PrepareForSleep(true)` and waits (up to
//!   `InhibitDelayMaxSec`) for delay inhibitors to be released.
//!   Genesis queues `lock-requested` for the Shell, and releases
//!   the inhibitor once the session is locked — or after the same
//!   [`SUSPEND_LOCK_GRACE`] the C15 path uses, whichever comes
//!   first, so a Shell that never locks cannot wedge suspend
//!   forever. On `PrepareForSleep(false)` (resume) Genesis powers
//!   the displays back on, queues `resumed`, re-requests a lock if
//!   still unlocked (fail-closed, like C15), arms a resume
//!   re-modeset (see `power.rs` / `drm.rs`), and takes a fresh
//!   delay inhibitor for the next suspend.
//! * The session object's `Lock` signal queues `lock-requested`
//!   (Genesis cannot lock itself — `ext-session-lock-v1` is
//!   client-initiated). `Unlock` queues an `unlock-requested`
//!   bridge event for the Shell's lock client; it never unlocks
//!   anything by itself (see `session_lock.rs`).
//! * Every lock-state change publishes `Session.SetLockedHint`, so
//!   `loginctl` and other sessions see the truth.
//!
//! ## Transport, and why it is hand-rolled
//!
//! There is no D-Bus crate in the lockfile, and the compositor's
//! dependency discipline (see `Cargo.toml`) is to not add one
//! lightly: a full client crate pulls an async runtime or a large
//! closure into a compositor that otherwise speaks only Wayland
//! and its own bridge socket. What Genesis needs from the system
//! bus is narrow and stable — authenticate, `Hello`, two
//! `AddMatch` rules, `Inhibit` (whose reply carries a Unix fd),
//! `GetSessionByPID`/`GetSession`, `SetLockedHint`, and three
//! signals — so this module speaks that subset of the D-Bus wire
//! protocol directly over the system-bus Unix socket: `AUTH
//! EXTERNAL`, `NEGOTIATE_UNIX_FD`, little-endian messages with the
//! `s`/`o`/`g`/`b`/`u`/`h` types only, `SCM_RIGHTS` for the
//! inhibitor fd. The encoder/decoder is pure and unit-tested; the
//! socket half degrades to "no logind" (one diagnostic, no retry
//! loop) when the bus is absent — nested mode, CI, and seatd
//! sessions all run exactly as before. `SEVYN_LOGIND_BUS_PATH`
//! overrides the socket path (the test hook; never set by init).
//!
//! What this does NOT do: initiate suspend through logind (the C15
//! kernel path stays the initiator for lid/menu suspends — the
//! executor swap `power.rs` promised is still one function, and
//! routing our own suspend through logind would make
//! `PrepareForSleep` fire for it too, which the handlers here
//! already tolerate), handle `PrepareForShutdown`, or watch
//! session `Active` changes (VT switching is libseat's job).

use std::io::{Read, Write};
use std::os::unix::{
    io::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    net::UnixStream,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::{
    diag, marker,
    power::{resumed_event, suspending_event, SUSPEND_LOCK_GRACE},
    server::GenesisState,
    session_lock::unlock_requested_event,
};

/// Env var overriding the system-bus socket path. The test hook
/// (same precedent as `SEVYN_SUSPEND_STATE_PATH`): points the
/// transport at a fake bus. Never set by init or by the image.
pub const LOGIND_BUS_PATH_ENV: &str = "SEVYN_LOGIND_BUS_PATH";

/// Env var gating the `logind-simulate` bridge op. Test
/// infrastructure (same precedent as `SEVYN_TEST_LID`): off unless
/// set to exactly `"1"`, never set by init or by the image.
pub const LOGIND_SIMULATE_ENV: &str = "SEVYN_TEST_LOGIND";

const LOGIN1_DESTINATION: &str = "org.freedesktop.login1";
const LOGIN1_MANAGER_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER_INTERFACE: &str = "org.freedesktop.login1.Manager";
const LOGIN1_SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";
const DBUS_DESTINATION: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";

/// A logind signal Genesis acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogindEvent {
    /// `Manager.PrepareForSleep`: true = about to suspend (delay
    /// inhibitors are being waited on), false = just resumed.
    PrepareForSleep(bool),
    /// `Session.Lock`: lock this session.
    SessionLock,
    /// `Session.Unlock`: unlock this session (a request to the
    /// lock client, never an unlock by itself).
    SessionUnlock,
}

impl LogindEvent {
    /// Parse a `logind-simulate` value.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "prepare-sleep" => Some(LogindEvent::PrepareForSleep(true)),
            "resumed" => Some(LogindEvent::PrepareForSleep(false)),
            "session-lock" => Some(LogindEvent::SessionLock),
            "session-unlock" => Some(LogindEvent::SessionUnlock),
            _ => None,
        }
    }
}

/// The logind state mirrored on [`GenesisState`] (the transport
/// itself lives in the backends, like `BridgeServer`). Pure: the
/// decisions are unit-tested here without a bus.
#[derive(Debug, Default)]
pub struct LogindState {
    /// The transport connected and completed its handshake.
    pub connected: bool,
    /// A delay inhibitor fd is currently held.
    pub inhibitor_held: bool,
    /// The logind session object path, once resolved.
    pub session_path: Option<String>,
    /// `PrepareForSleep(true)` arrived and the inhibitor has not
    /// been released yet: release when locked, or at this deadline.
    pub release_deadline: Option<Instant>,
    /// A `SetLockedHint` value waiting for the transport's next
    /// poll. Latest wins — hints are state, not a queue.
    pub pending_locked_hint: Option<bool>,
    /// Completed logind suspend preparations / resumes seen.
    pub prepare_count: u32,
    pub resume_count: u32,
}

impl LogindState {
    /// Whether the delay inhibitor should be released now: a
    /// suspend is pending and either the session locked (the whole
    /// point of the delay) or the lock grace expired.
    pub fn should_release_inhibitor(&self, locked: bool, now: Instant) -> bool {
        match self.release_deadline {
            Some(deadline) => locked || now >= deadline,
            None => false,
        }
    }
}

impl GenesisState {
    /// A logind signal arrived (transport poll, or the
    /// `logind-simulate` test op — same handlers either way).
    pub fn on_logind_event(&mut self, event: LogindEvent) {
        match event {
            LogindEvent::PrepareForSleep(true) => {
                self.logind.prepare_count += 1;
                self.logind.release_deadline = Some(Instant::now() + SUSPEND_LOCK_GRACE);
                marker!("LOGIND PREPARE-FOR-SLEEP");
                // Lock before the machine sleeps, and tell the
                // Shell a suspend is coming (pause media, save
                // state) — the same two events the C15 path queues.
                // DPMS is logind/the kernel's business from here;
                // Genesis only holds the delay inhibitor until the
                // lock lands (see `poll_logind`).
                self.queue_lock_requested_event();
                self.pending_bridge_events.push(suspending_event("logind"));
            }
            LogindEvent::PrepareForSleep(false) => {
                self.logind.resume_count += 1;
                self.logind.release_deadline = None;
                marker!("LOGIND RESUMED");
                // Same post-resume contract as C15's finish_resume,
                // minus the phase machine (logind owned this
                // suspend): displays on, idle clock reset, resumed
                // event, lock re-requested when still unlocked,
                // and a re-modeset armed — the panel state after a
                // real resume is not trusted.
                self.dpms_off = false;
                self.wants_dpms = Some(true);
                self.note_input_activity_all();
                self.power.resume_modeset_pending = true;
                self.needs_redraw = true;
                self.pending_bridge_events.push(resumed_event());
                if !self.is_locked() {
                    self.queue_lock_requested_event();
                }
            }
            LogindEvent::SessionLock => {
                marker!("LOGIND SESSION LOCK");
                self.queue_lock_requested_event();
            }
            LogindEvent::SessionUnlock => {
                marker!("LOGIND SESSION UNLOCK");
                // A request to the lock client, never an unlock:
                // Genesis cannot release an ext-session-lock, and
                // logind asking must not become a way around the
                // lock screen's own auth.
                self.pending_bridge_events
                    .push(unlock_requested_event("logind"));
            }
        }
    }

    /// Per-round logind poll for the backends: true when the
    /// transport should release the delay inhibitor now (locked,
    /// or grace expired). Consumes the deadline exactly once.
    pub fn poll_logind_release(&mut self) -> bool {
        if self
            .logind
            .should_release_inhibitor(self.is_locked(), Instant::now())
        {
            self.logind.release_deadline = None;
            return true;
        }
        false
    }
}

// ---------------------------------------------------------------------
// D-Bus wire subset
// ---------------------------------------------------------------------

/// One D-Bus argument, restricted to the types Genesis sends or
/// receives. `Fd` is an index into the message's Unix-fd array on
/// the wire; the transport maps it to a received descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    Str(String),
    ObjectPath(String),
    Signature(String),
    Bool(bool),
    U32(u32),
    Fd(u32),
    Byte(u8),
}

impl Value {
    fn signature(&self) -> &'static str {
        match self {
            Value::Str(_) => "s",
            Value::ObjectPath(_) => "o",
            Value::Signature(_) => "g",
            Value::Bool(_) => "b",
            Value::U32(_) => "u",
            Value::Fd(_) => "h",
            Value::Byte(_) => "y",
        }
    }

    fn alignment(&self) -> usize {
        match self {
            Value::Str(_)
            | Value::ObjectPath(_)
            | Value::Bool(_)
            | Value::U32(_)
            | Value::Fd(_) => 4,
            Value::Signature(_) | Value::Byte(_) => 1,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        pad_to(out, self.alignment());
        match self {
            Value::Str(text) | Value::ObjectPath(text) => {
                out.extend_from_slice(&(text.len() as u32).to_le_bytes());
                out.extend_from_slice(text.as_bytes());
                out.push(0);
            }
            Value::Signature(text) => {
                out.push(text.len() as u8);
                out.extend_from_slice(text.as_bytes());
                out.push(0);
            }
            Value::Bool(value) => out.extend_from_slice(&u32::from(*value).to_le_bytes()),
            Value::U32(value) | Value::Fd(value) => out.extend_from_slice(&value.to_le_bytes()),
            Value::Byte(value) => out.push(*value),
        }
    }

    fn decode(signature: u8, bytes: &[u8], offset: &mut usize) -> Option<Value> {
        align_offset(offset, alignment_of(signature)?);
        match signature {
            b's' | b'o' => {
                let len = read_u32(bytes, offset)? as usize;
                let start = *offset;
                let end = start.checked_add(len)?;
                let text = std::str::from_utf8(bytes.get(start..end)?)
                    .ok()?
                    .to_string();
                if bytes.get(end) != Some(&0) {
                    return None;
                }
                *offset = end + 1;
                Some(if signature == b's' {
                    Value::Str(text)
                } else {
                    Value::ObjectPath(text)
                })
            }
            b'g' => {
                let len = *bytes.get(*offset)? as usize;
                *offset += 1;
                let start = *offset;
                let end = start.checked_add(len)?;
                let text = std::str::from_utf8(bytes.get(start..end)?)
                    .ok()?
                    .to_string();
                if bytes.get(end) != Some(&0) {
                    return None;
                }
                *offset = end + 1;
                Some(Value::Signature(text))
            }
            b'b' => Some(Value::Bool(read_u32(bytes, offset)? != 0)),
            b'u' => Some(Value::U32(read_u32(bytes, offset)?)),
            b'h' => Some(Value::Fd(read_u32(bytes, offset)?)),
            b'y' => {
                let value = *bytes.get(*offset)?;
                *offset += 1;
                Some(Value::Byte(value))
            }
            _ => None,
        }
    }
}

fn alignment_of(signature: u8) -> Option<usize> {
    match signature {
        b's' | b'o' | b'b' | b'u' | b'h' => Some(4),
        b'g' | b'y' => Some(1),
        _ => None,
    }
}

fn pad_to(out: &mut Vec<u8>, alignment: usize) {
    while !out.len().is_multiple_of(alignment) {
        out.push(0);
    }
}

fn align_offset(offset: &mut usize, alignment: usize) {
    *offset = offset.div_ceil(alignment) * alignment;
}

fn read_u32(bytes: &[u8], offset: &mut usize) -> Option<u32> {
    let slice = bytes.get(*offset..*offset + 4)?;
    *offset += 4;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

const MESSAGE_METHOD_CALL: u8 = 1;
const MESSAGE_ERROR: u8 = 3;
const MESSAGE_SIGNAL: u8 = 4;

/// Header field codes (D-Bus specification, "Message Format").
const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;
const FIELD_UNIX_FDS: u8 = 9;

/// A decoded message: the header fields Genesis reads plus the
/// body values (decoded per the signature field; an undecodable
/// body yields no values rather than failing the message — a
/// signal with a body we do not understand is ignored upstream).
#[derive(Debug, Default)]
struct Message {
    kind: u8,
    path: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    error_name: Option<String>,
    reply_serial: Option<u32>,
    signature: String,
    unix_fds: u32,
    body: Vec<Value>,
}

/// Encode a method call. Header fields in code order; the body is
/// the arguments in order. Alignment is computed from the start
/// of the message, as the specification requires.
fn encode_method_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    args: &[Value],
) -> Vec<u8> {
    let signature: String = args.iter().map(|arg| arg.signature()).collect();
    let mut body = Vec::new();
    // The body starts on an 8-byte boundary; encode it relative to
    // a padded start so argument alignment matches the wire. The
    // header length is not known yet, but it always ends padded to
    // 8, so body-relative alignment from 0 is wire alignment.
    for arg in args {
        arg.encode(&mut body);
    }
    let fields: [(u8, Value); 5] = [
        (FIELD_PATH, Value::ObjectPath(path.to_string())),
        (FIELD_INTERFACE, Value::Str(interface.to_string())),
        (FIELD_MEMBER, Value::Str(member.to_string())),
        (FIELD_DESTINATION, Value::Str(destination.to_string())),
        (FIELD_SIGNATURE, Value::Signature(signature)),
    ];
    let mut header_fields = Vec::new();
    // Header-field structs are 8-aligned; the array data starts at
    // offset 16 (12 fixed + 4 length), already 8-aligned.
    for (code, value) in &fields {
        pad_to(&mut header_fields, 8);
        // Struct offsets are message offsets: header_fields begins
        // at 16, a multiple of 8, so padding relative to its own
        // length is the same padding.
        header_fields.push(*code);
        Value::Signature(value.signature().to_string()).encode(&mut header_fields);
        value.encode(&mut header_fields);
    }
    // little-endian, method call, no flags, protocol version 1
    let mut out = vec![b'l', MESSAGE_METHOD_CALL, 0, 1];
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&(header_fields.len() as u32).to_le_bytes());
    out.extend_from_slice(&header_fields);
    pad_to(&mut out, 8);
    out.extend_from_slice(&body);
    out
}

/// Decode one message from the front of `bytes`. `Ok(None)` means
/// more bytes are needed; `Err` means the stream is not speaking
/// the subset we understand (big-endian, unknown version) and the
/// transport should drop the connection rather than guess.
fn decode_message(bytes: &[u8]) -> Result<Option<(Message, usize)>, String> {
    if bytes.len() < 16 {
        return Ok(None);
    }
    if bytes[0] != b'l' {
        return Err("logind bus: non-little-endian message".to_string());
    }
    if bytes[3] != 1 {
        return Err(format!("logind bus: protocol version {}", bytes[3]));
    }
    let body_len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let serial = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let fields_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let fields_end = 16usize
        .checked_add(fields_len)
        .ok_or("logind bus: header overflow")?;
    let mut body_start = fields_end;
    align_offset(&mut body_start, 8);
    let total = body_start
        .checked_add(body_len)
        .ok_or("logind bus: body overflow")?;
    if bytes.len() < total {
        return Ok(None);
    }
    let _ = serial;
    let mut message = Message {
        kind: bytes[1],
        ..Default::default()
    };
    // Header fields: array of (byte, variant) structs, 8-aligned.
    let mut offset = 16;
    while offset < fields_end {
        align_offset(&mut offset, 8);
        if offset >= fields_end {
            break;
        }
        let code = bytes[offset];
        offset += 1;
        let Some(Value::Signature(variant_signature)) = Value::decode(b'g', bytes, &mut offset)
        else {
            return Err("logind bus: bad header variant".to_string());
        };
        let Some(signature_byte) = variant_signature.bytes().next() else {
            return Err("logind bus: empty header variant".to_string());
        };
        let value = Value::decode(signature_byte, bytes, &mut offset)
            .ok_or("logind bus: bad header value")?;
        match (code, value) {
            (FIELD_PATH, Value::ObjectPath(path)) => message.path = Some(path),
            (FIELD_INTERFACE, Value::Str(interface)) => message.interface = Some(interface),
            (FIELD_MEMBER, Value::Str(member)) => message.member = Some(member),
            (FIELD_ERROR_NAME, Value::Str(name)) => message.error_name = Some(name),
            (FIELD_REPLY_SERIAL, Value::U32(reply)) => message.reply_serial = Some(reply),
            (FIELD_SIGNATURE, Value::Signature(signature)) => message.signature = signature,
            (FIELD_UNIX_FDS, Value::U32(count)) => message.unix_fds = count,
            _ => {}
        }
    }
    let body_bytes = &bytes[body_start..total];
    let mut body_offset = 0;
    for signature_byte in message.signature.bytes() {
        match Value::decode(signature_byte, body_bytes, &mut body_offset) {
            Some(value) => message.body.push(value),
            // A body type outside the subset (a struct, an array):
            // keep what decoded so far and stop. Signals Genesis
            // acts on carry only `b` or nothing.
            None => break,
        }
    }
    Ok(Some((message, total)))
}

/// The system-bus socket path: the test override, else
/// `DBUS_SYSTEM_BUS_ADDRESS` (`unix:path=…`), else the standard
/// path. Abstract sockets (`unix:abstract=…`) are not supported —
/// the system bus is a filesystem socket on every systemd distro.
fn bus_socket_path() -> PathBuf {
    if let Ok(path) = std::env::var(LOGIND_BUS_PATH_ENV) {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Ok(address) = std::env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        for part in address.split(',') {
            if let Some(path) = part.strip_prefix("path=") {
                return PathBuf::from(path);
            }
        }
    }
    PathBuf::from("/run/dbus/system_bus_socket")
}

/// `AUTH EXTERNAL` credential: the uid as hex-encoded ASCII.
fn auth_external_line(uid: u32) -> String {
    let hex: String = uid
        .to_string()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("\0AUTH EXTERNAL {hex}\r\n")
}

/// Match rule for one signal.
fn match_rule(interface: &str, member: &str, path: Option<&str>) -> String {
    match path {
        Some(path) => {
            format!("type='signal',interface='{interface}',member='{member}',path='{path}'")
        }
        None => format!("type='signal',interface='{interface}',member='{member}'"),
    }
}

/// Classify a decoded message as a logind event, if it is one of
/// the three signals Genesis acts on. Session signals are matched
/// by interface+member (the AddMatch rule already scoped them to
/// our session path; a second session's Lock must not lock us, so
/// the path is checked too when known).
fn classify(message: &Message, session_path: Option<&str>) -> Option<LogindEvent> {
    if message.kind != MESSAGE_SIGNAL {
        return None;
    }
    match (message.interface.as_deref(), message.member.as_deref()) {
        (Some(LOGIN1_MANAGER_INTERFACE), Some("PrepareForSleep")) => match message.body.first() {
            Some(Value::Bool(sleeping)) => Some(LogindEvent::PrepareForSleep(*sleeping)),
            _ => None,
        },
        (Some(LOGIN1_SESSION_INTERFACE), Some("Lock")) => {
            if session_path.is_some() && message.path.as_deref() != session_path {
                return None;
            }
            Some(LogindEvent::SessionLock)
        }
        (Some(LOGIN1_SESSION_INTERFACE), Some("Unlock")) => {
            if session_path.is_some() && message.path.as_deref() != session_path {
                return None;
            }
            Some(LogindEvent::SessionUnlock)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------

/// The logind transport: one system-bus connection plus the delay
/// inhibitor fd. Owned by the backends (like `BridgeServer`);
/// `poll` is non-blocking and never fatal — a dead bus logs once
/// and the client goes inert.
pub struct LogindClient {
    stream: Option<UnixStream>,
    incoming: Vec<u8>,
    /// Descriptors received via SCM_RIGHTS, in arrival order; a
    /// message's `unix_fds` count consumes from the front.
    received_fds: Vec<OwnedFd>,
    next_serial: u32,
    inhibitor_fd: Option<OwnedFd>,
    session_path: Option<String>,
    /// Signals that arrived while a synchronous handshake call was
    /// waiting for its reply; drained by the first `poll`.
    queued_events: Vec<LogindEvent>,
    /// A fresh inhibitor is owed (after a resume released the old
    /// one). Taken in `poll`, where a failure is non-fatal.
    inhibitor_owed: bool,
}

impl LogindClient {
    /// Connect and handshake. `None` when there is no usable bus
    /// (nested mode, CI, seatd): one diagnostic, no logind, and
    /// everything else runs as before. The handshake is
    /// synchronous with a short timeout — it happens once, before
    /// the loop starts, and a wedged bus must not wedge startup.
    pub fn connect(state: &mut GenesisState) -> Option<Self> {
        let path = bus_socket_path();
        let stream = match UnixStream::connect(&path) {
            Ok(stream) => stream,
            Err(err) => {
                diag!(
                    "logind: no system bus at {} ({err}); continuing without logind",
                    path.display()
                );
                return None;
            }
        };
        let mut client = Self {
            stream: Some(stream),
            incoming: Vec::new(),
            received_fds: Vec::new(),
            next_serial: 1,
            inhibitor_fd: None,
            session_path: None,
            queued_events: Vec::new(),
            inhibitor_owed: false,
        };
        match client.handshake() {
            Ok(()) => {
                state.logind.connected = true;
                state.logind.inhibitor_held = client.inhibitor_fd.is_some();
                state.logind.session_path = client.session_path.clone();
                marker!(
                    "LOGIND CONNECTED session={} inhibitor={}",
                    client.session_path.as_deref().unwrap_or("(unknown)"),
                    client.inhibitor_fd.is_some()
                );
                // Publish the current locked state so loginctl is
                // truthful from the start.
                state.logind.pending_locked_hint = Some(state.is_locked());
                Some(client)
            }
            Err(err) => {
                diag!("logind: handshake failed ({err}); continuing without logind");
                None
            }
        }
    }

    fn handshake(&mut self) -> Result<(), String> {
        let stream = self.stream.as_mut().ok_or("no stream")?;
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .map_err(|err| err.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_millis(500)))
            .map_err(|err| err.to_string())?;
        // AUTH EXTERNAL, then fd negotiation, then BEGIN.
        let uid = unsafe { libc::getuid() };
        stream
            .write_all(auth_external_line(uid).as_bytes())
            .map_err(|err| err.to_string())?;
        let reply = read_auth_line(stream)?;
        if !reply.starts_with("OK ") {
            return Err(format!("auth refused: {}", reply.trim()));
        }
        stream
            .write_all(b"NEGOTIATE_UNIX_FD\r\n")
            .map_err(|err| err.to_string())?;
        let reply = read_auth_line(stream)?;
        if !reply.starts_with("AGREE_UNIX_FD") {
            return Err(format!("unix-fd negotiation refused: {}", reply.trim()));
        }
        stream
            .write_all(b"BEGIN\r\n")
            .map_err(|err| err.to_string())?;

        // Hello: our unique name. The reply body is one string.
        self.call(DBUS_DESTINATION, DBUS_PATH, DBUS_INTERFACE, "Hello", &[])?;
        // PrepareForSleep from the manager.
        self.add_match(&match_rule(
            LOGIN1_MANAGER_INTERFACE,
            "PrepareForSleep",
            None,
        ))?;
        // Resolve our session: XDG_SESSION_ID when init set it,
        // else by pid. A failure here is not fatal — PrepareForSleep
        // and the inhibitor still work; only Lock/Unlock and the
        // locked hint need the session object.
        let session = match std::env::var("XDG_SESSION_ID") {
            Ok(id) if !id.is_empty() => self.call(
                LOGIN1_DESTINATION,
                LOGIN1_MANAGER_PATH,
                LOGIN1_MANAGER_INTERFACE,
                "GetSession",
                &[Value::Str(id)],
            ),
            _ => self.call(
                LOGIN1_DESTINATION,
                LOGIN1_MANAGER_PATH,
                LOGIN1_MANAGER_INTERFACE,
                "GetSessionByPID",
                &[Value::U32(std::process::id())],
            ),
        };
        match session {
            Ok(reply) => {
                if let Some(Value::ObjectPath(path)) = reply.body.first() {
                    self.session_path = Some(path.clone());
                }
            }
            Err(err) => diag!("logind: session lookup failed ({err}); Lock/Unlock unavailable"),
        }
        if let Some(path) = self.session_path.clone() {
            self.add_match(&match_rule(LOGIN1_SESSION_INTERFACE, "Lock", Some(&path)))?;
            self.add_match(&match_rule(LOGIN1_SESSION_INTERFACE, "Unlock", Some(&path)))?;
        }
        // The delay inhibitor, held until a suspend is actually
        // coming (see the module docs).
        self.take_inhibitor()?;
        let stream = self.stream.as_mut().ok_or("no stream")?;
        stream
            .set_read_timeout(None)
            .map_err(|err| err.to_string())?;
        stream
            .set_write_timeout(None)
            .map_err(|err| err.to_string())?;
        stream
            .set_nonblocking(true)
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    fn add_match(&mut self, rule: &str) -> Result<(), String> {
        self.call(
            DBUS_DESTINATION,
            DBUS_PATH,
            DBUS_INTERFACE,
            "AddMatch",
            &[Value::Str(rule.to_string())],
        )?;
        Ok(())
    }

    /// Take (or re-take) the sleep delay inhibitor. The reply's
    /// `h` indexes the descriptors that arrived with it.
    fn take_inhibitor(&mut self) -> Result<(), String> {
        let reply = self.call(
            LOGIN1_DESTINATION,
            LOGIN1_MANAGER_PATH,
            LOGIN1_MANAGER_INTERFACE,
            "Inhibit",
            &[
                Value::Str("sleep".to_string()),
                Value::Str("Genesis".to_string()),
                Value::Str("Lock the session before suspend".to_string()),
                Value::Str("delay".to_string()),
            ],
        )?;
        let index = match reply.body.first() {
            Some(Value::Fd(index)) => *index as usize,
            _ => return Err("Inhibit reply carried no fd".to_string()),
        };
        if index >= self.received_fds.len() {
            return Err("Inhibit fd was not delivered".to_string());
        }
        self.inhibitor_fd = Some(self.received_fds.remove(index));
        // Any other descriptors that rode along are not ours to
        // keep.
        self.received_fds.clear();
        Ok(())
    }

    /// Send a method call and read until its reply (or error)
    /// arrives. Signals seen on the way are queued for `poll`.
    /// Handshake-only: the stream is blocking with a timeout here.
    fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        args: &[Value],
    ) -> Result<Message, String> {
        let serial = self.next_serial;
        self.next_serial += 1;
        let bytes = encode_method_call(serial, destination, path, interface, member, args);
        let stream = self.stream.as_mut().ok_or("no stream")?;
        stream.write_all(&bytes).map_err(|err| err.to_string())?;
        loop {
            if let Some(message) = self.next_message()? {
                if message.reply_serial == Some(serial) {
                    if message.kind == MESSAGE_ERROR {
                        return Err(format!(
                            "{member}: {}",
                            message.error_name.as_deref().unwrap_or("error")
                        ));
                    }
                    return Ok(message);
                }
                if let Some(event) = classify(&message, self.session_path.as_deref()) {
                    self.queued_events.push(event);
                }
                continue;
            }
            self.read_more_blocking()?;
        }
    }

    /// Fire-and-forget method call (SetLockedHint): no reply is
    /// read here; a reply that arrives later matches no pending
    /// serial and is ignored by `poll`.
    fn call_no_reply(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        args: &[Value],
    ) -> Result<(), String> {
        let serial = self.next_serial;
        self.next_serial += 1;
        let bytes = encode_method_call(serial, destination, path, interface, member, args);
        let stream = self.stream.as_mut().ok_or("no stream")?;
        stream.write_all(&bytes).map_err(|err| err.to_string())
    }

    /// Pop one complete message from the incoming buffer, if any.
    /// Consumes the message's Unix fds from `received_fds` only
    /// when the caller asks (`take_fds`) — the Inhibit reply needs
    /// them kept, everything else's are dropped by the caller.
    fn next_message(&mut self) -> Result<Option<Message>, String> {
        match decode_message(&self.incoming)? {
            Some((message, consumed)) => {
                self.incoming.drain(..consumed);
                Ok(Some(message))
            }
            None => Ok(None),
        }
    }

    fn read_more_blocking(&mut self) -> Result<(), String> {
        let stream = self.stream.as_ref().ok_or("no stream")?;
        let (bytes, fds) = recv_with_fds(stream)?;
        if bytes.is_empty() {
            return Err("bus closed the connection".to_string());
        }
        self.incoming.extend_from_slice(&bytes);
        self.received_fds.extend(fds);
        Ok(())
    }

    /// A dup of the bus fd, for the standalone backend's calloop
    /// source (readability wakes the loop so a PrepareForSleep is
    /// handled promptly even on an idle desktop).
    pub fn poll_fd(&self) -> Option<OwnedFd> {
        let stream = self.stream.as_ref()?;
        let borrowed = unsafe { BorrowedFd::borrow_raw(stream.as_raw_fd()) };
        borrowed.try_clone_to_owned().ok()
    }

    /// Non-blocking per-round poll: drain signals into the state,
    /// release/re-take the inhibitor, publish the locked hint.
    /// Never fatal: a dead bus logs once and goes inert.
    pub fn poll(&mut self, state: &mut GenesisState) {
        if self.stream.is_none() {
            return;
        }
        for event in std::mem::take(&mut self.queued_events) {
            self.handle_event(state, event);
        }
        // Read everything available.
        loop {
            let received = match self.stream.as_ref() {
                Some(stream) => recv_with_fds(stream),
                None => return,
            };
            match received {
                Ok((bytes, fds)) => {
                    if bytes.is_empty() {
                        self.disconnect(state, "bus closed the connection");
                        return;
                    }
                    self.incoming.extend_from_slice(&bytes);
                    self.received_fds.extend(fds);
                }
                Err(err) if err == "would-block" => break,
                Err(err) => {
                    self.disconnect(state, &err);
                    return;
                }
            }
        }
        loop {
            match self.next_message() {
                Ok(Some(message)) => {
                    // Descriptors attached to messages we did not
                    // ask for are closed, not kept.
                    let attached = message.unix_fds as usize;
                    if attached > 0 && self.received_fds.len() >= attached {
                        self.received_fds.drain(..attached);
                    }
                    if let Some(event) = classify(&message, self.session_path.as_deref()) {
                        self.handle_event(state, event);
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    self.disconnect(state, &err);
                    return;
                }
            }
        }
        // Release the delay inhibitor when the lock landed (or the
        // grace expired): closing the fd is the release, and
        // logind proceeds with the suspend.
        if state.poll_logind_release() {
            if self.inhibitor_fd.take().is_some() {
                marker!("LOGIND INHIBITOR RELEASED locked={}", state.is_locked());
            }
            state.logind.inhibitor_held = false;
        }
        // After a resume, take a fresh inhibitor for next time.
        // This is a synchronous call on a non-blocking stream, so
        // flip to blocking-with-timeout for the round trip.
        if self.inhibitor_owed {
            self.inhibitor_owed = false;
            match self.call_blocking_inhibitor() {
                Ok(()) => {
                    state.logind.inhibitor_held = true;
                    marker!("LOGIND INHIBITOR HELD");
                }
                Err(err) => diag!("logind: re-taking the inhibitor failed ({err})"),
            }
        }
        // Publish the locked hint, latest value only.
        if let Some(locked) = state.logind.pending_locked_hint.take() {
            if let Some(path) = self.session_path.clone() {
                if let Err(err) = self.call_no_reply(
                    LOGIN1_DESTINATION,
                    &path,
                    LOGIN1_SESSION_INTERFACE,
                    "SetLockedHint",
                    &[Value::Bool(locked)],
                ) {
                    diag!("logind: SetLockedHint failed ({err})");
                }
            }
        }
    }

    fn handle_event(&mut self, state: &mut GenesisState, event: LogindEvent) {
        if event == LogindEvent::PrepareForSleep(false) && self.inhibitor_fd.is_none() {
            self.inhibitor_owed = true;
        }
        state.on_logind_event(event);
    }

    fn call_blocking_inhibitor(&mut self) -> Result<(), String> {
        let stream = self.stream.as_mut().ok_or("no stream")?;
        stream
            .set_nonblocking(false)
            .map_err(|err| err.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .map_err(|err| err.to_string())?;
        let result = self.take_inhibitor();
        if let Some(stream) = self.stream.as_mut() {
            let _ = stream.set_read_timeout(None);
            let _ = stream.set_nonblocking(true);
        }
        result
    }

    fn disconnect(&mut self, state: &mut GenesisState, reason: &str) {
        diag!("logind: disconnected ({reason}); continuing without logind");
        marker!("LOGIND DISCONNECTED");
        self.stream = None;
        self.inhibitor_fd = None;
        state.logind.connected = false;
        state.logind.inhibitor_held = false;
        state.logind.release_deadline = None;
    }
}

/// Read one CRLF-terminated auth reply line (blocking, timeout set
/// by the caller). Byte at a time: auth replies are short, and
/// over-reading would swallow the first binary message.
fn read_auth_line(stream: &mut UnixStream) -> Result<String, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = stream.read(&mut byte).map_err(|err| err.to_string())?;
        if read == 0 {
            return Err("bus closed during auth".to_string());
        }
        line.push(byte[0]);
        if line.ends_with(b"\r\n") {
            return String::from_utf8(line).map_err(|_| "non-UTF8 auth reply".to_string());
        }
        if line.len() > 512 {
            return Err("auth reply too long".to_string());
        }
    }
}

/// `recvmsg` with an SCM_RIGHTS buffer: returns the bytes and any
/// descriptors that rode along. `"would-block"` is the sentinel
/// for a non-blocking stream with nothing to read.
fn recv_with_fds(stream: &UnixStream) -> Result<(Vec<u8>, Vec<OwnedFd>), String> {
    let mut buffer = [0u8; 8192];
    let mut iovec = libc::iovec {
        iov_base: buffer.as_mut_ptr() as *mut libc::c_void,
        iov_len: buffer.len(),
    };
    // Room for up to 8 descriptors.
    let mut control = [0u8; 256];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iovec;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    message.msg_controllen = control.len() as _;
    let received = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, 0) };
    if received < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err("would-block".to_string());
        }
        return Err(err.to_string());
    }
    let mut fds = Vec::new();
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header);
                let count = ((*header).cmsg_len as usize - (data as usize - header as usize))
                    / std::mem::size_of::<libc::c_int>();
                for index in 0..count {
                    let fd = *(data as *const libc::c_int).add(index);
                    if fd >= 0 {
                        fds.push(OwnedFd::from_raw_fd(fd));
                    }
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    Ok((buffer[..received as usize].to_vec(), fds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulate_values_parse() {
        assert_eq!(
            LogindEvent::parse("prepare-sleep"),
            Some(LogindEvent::PrepareForSleep(true))
        );
        assert_eq!(
            LogindEvent::parse("resumed"),
            Some(LogindEvent::PrepareForSleep(false))
        );
        assert_eq!(
            LogindEvent::parse("session-lock"),
            Some(LogindEvent::SessionLock)
        );
        assert_eq!(
            LogindEvent::parse("session-unlock"),
            Some(LogindEvent::SessionUnlock)
        );
        assert_eq!(LogindEvent::parse("shutdown"), None);
    }

    #[test]
    fn inhibitor_releases_on_lock_or_grace() {
        let now = Instant::now();
        let mut state = LogindState::default();
        // No suspend pending: never release.
        assert!(!state.should_release_inhibitor(true, now));
        state.release_deadline = Some(now + Duration::from_secs(60));
        // Pending, unlocked, grace running: hold.
        assert!(!state.should_release_inhibitor(false, now));
        // Locked: release at once, grace or not.
        assert!(state.should_release_inhibitor(true, now));
        // Grace expired unlocked: release anyway — a Shell that
        // never locks must not wedge suspend.
        state.release_deadline = Some(now - Duration::from_secs(1));
        assert!(state.should_release_inhibitor(false, now));
    }

    #[test]
    fn auth_line_is_hex_uid() {
        // uid 1000 -> "1000" -> 31 30 30 30.
        assert_eq!(auth_external_line(1000), "\0AUTH EXTERNAL 31303030\r\n");
        assert_eq!(auth_external_line(0), "\0AUTH EXTERNAL 30\r\n");
    }

    #[test]
    fn match_rules_scope_to_the_session() {
        assert_eq!(
            match_rule(LOGIN1_MANAGER_INTERFACE, "PrepareForSleep", None),
            "type='signal',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'"
        );
        assert!(match_rule(
            LOGIN1_SESSION_INTERFACE,
            "Lock",
            Some("/org/freedesktop/login1/session/_31")
        )
        .ends_with("path='/org/freedesktop/login1/session/_31'"));
    }

    #[test]
    fn method_call_round_trips_through_the_decoder() {
        let bytes = encode_method_call(
            7,
            LOGIN1_DESTINATION,
            LOGIN1_MANAGER_PATH,
            LOGIN1_MANAGER_INTERFACE,
            "Inhibit",
            &[
                Value::Str("sleep".to_string()),
                Value::Str("Genesis".to_string()),
                Value::Str("Lock the session before suspend".to_string()),
                Value::Str("delay".to_string()),
            ],
        );
        let (message, consumed) = decode_message(&bytes).unwrap().unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(message.kind, MESSAGE_METHOD_CALL);
        assert_eq!(message.path.as_deref(), Some(LOGIN1_MANAGER_PATH));
        assert_eq!(message.interface.as_deref(), Some(LOGIN1_MANAGER_INTERFACE));
        assert_eq!(message.member.as_deref(), Some("Inhibit"));
        assert_eq!(message.signature, "ssss");
        assert_eq!(
            message.body,
            vec![
                Value::Str("sleep".to_string()),
                Value::Str("Genesis".to_string()),
                Value::Str("Lock the session before suspend".to_string()),
                Value::Str("delay".to_string()),
            ]
        );
    }

    #[test]
    fn bool_and_u32_arguments_round_trip() {
        let bytes = encode_method_call(
            3,
            LOGIN1_DESTINATION,
            "/org/freedesktop/login1/session/_31",
            LOGIN1_SESSION_INTERFACE,
            "SetLockedHint",
            &[Value::Bool(true)],
        );
        let (message, _) = decode_message(&bytes).unwrap().unwrap();
        assert_eq!(message.signature, "b");
        assert_eq!(message.body, vec![Value::Bool(true)]);

        let bytes = encode_method_call(
            4,
            LOGIN1_DESTINATION,
            LOGIN1_MANAGER_PATH,
            LOGIN1_MANAGER_INTERFACE,
            "GetSessionByPID",
            &[Value::U32(4242)],
        );
        let (message, _) = decode_message(&bytes).unwrap().unwrap();
        assert_eq!(message.body, vec![Value::U32(4242)]);
    }

    /// Build a signal message by hand (the encoder only builds
    /// method calls) to prove classification of what logind sends.
    fn signal(interface: &str, member: &str, path: &str, args: &[Value]) -> Message {
        let mut bytes = encode_method_call(9, "", path, interface, member, args);
        bytes[1] = MESSAGE_SIGNAL;
        decode_message(&bytes).unwrap().unwrap().0
    }

    #[test]
    fn prepare_for_sleep_classifies_by_body() {
        let sleeping = signal(
            LOGIN1_MANAGER_INTERFACE,
            "PrepareForSleep",
            LOGIN1_MANAGER_PATH,
            &[Value::Bool(true)],
        );
        assert_eq!(
            classify(&sleeping, None),
            Some(LogindEvent::PrepareForSleep(true))
        );
        let resumed = signal(
            LOGIN1_MANAGER_INTERFACE,
            "PrepareForSleep",
            LOGIN1_MANAGER_PATH,
            &[Value::Bool(false)],
        );
        assert_eq!(
            classify(&resumed, None),
            Some(LogindEvent::PrepareForSleep(false))
        );
    }

    #[test]
    fn session_signals_must_be_ours() {
        let ours = "/org/freedesktop/login1/session/_31";
        let lock = signal(LOGIN1_SESSION_INTERFACE, "Lock", ours, &[]);
        assert_eq!(classify(&lock, Some(ours)), Some(LogindEvent::SessionLock));
        // Another session's Lock must not lock this desktop.
        let theirs = signal(
            LOGIN1_SESSION_INTERFACE,
            "Lock",
            "/org/freedesktop/login1/session/_32",
            &[],
        );
        assert_eq!(classify(&theirs, Some(ours)), None);
        let unlock = signal(LOGIN1_SESSION_INTERFACE, "Unlock", ours, &[]);
        assert_eq!(
            classify(&unlock, Some(ours)),
            Some(LogindEvent::SessionUnlock)
        );
    }

    #[test]
    fn partial_message_waits_for_more_bytes() {
        let bytes =
            encode_method_call(1, DBUS_DESTINATION, DBUS_PATH, DBUS_INTERFACE, "Hello", &[]);
        assert!(decode_message(&bytes[..10]).unwrap().is_none());
        assert!(decode_message(&bytes[..bytes.len() - 1]).unwrap().is_none());
        assert!(decode_message(&bytes).unwrap().is_some());
    }

    #[test]
    fn big_endian_is_refused_not_guessed() {
        let mut bytes =
            encode_method_call(1, DBUS_DESTINATION, DBUS_PATH, DBUS_INTERFACE, "Hello", &[]);
        bytes[0] = b'B';
        assert!(decode_message(&bytes).is_err());
    }
}
