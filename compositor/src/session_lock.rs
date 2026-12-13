// SPDX-License-Identifier: GPL-3.0-or-later
//! `ext-session-lock-v1` — the session lock (lock-screen program, P1).
//!
//! The lock screen is two halves (see `~/workspace/sevynos-lock-screen/SCOPE.md`
//! §1): the UI lives in the shell, the *lock itself* lives here, in the
//! compositor, because only the compositor controls what is drawn and
//! where input goes. This module is the compositor half:
//!
//! * the `ext_session_lock_manager_v1` global + handler (Smithay 0.7.0
//!   ships `session_lock`; Genesis wires it — see `COMPOSITOR_PLAN.md`),
//! * the locked render list (only lock surfaces render while locked),
//! * locked input routing (all input to the lock surface; toplevel
//!   activation refused while locked),
//! * the `SEVYN LOCK` / `SEVYN UNLOCK` markers, the bridge
//!   `lock-status` op, and the unsolicited `locked` / `unlocked`
//!   bridge events the Shell subscribes to (see `runtime_bridge.rs`:
//!   every bridge connection receives them, and the
//!   `lock-subscribe` op returns the current state plus a snapshot
//!   event, so a subscriber never has to poll `lock-status`).
//!
//! ## Protocol shape (verified against Smithay 0.7.0, not assumed)
//!
//! * `SessionLockManagerState::new::<D, _>(&dh, |_| true)` creates the
//!   manager global. `delegate_session_lock!(GenesisState)` wires the
//!   dispatch; [`GenesisState`](crate::server::GenesisState) implements
//!   [`SessionLockHandler`].
//! * A client asks to lock (`manager.lock`); Smithay calls
//!   [`SessionLockHandler::lock`] with a [`SessionLocker`]. The
//!   confirmation is **held**, not confirmed at once: the client is told
//!   `locked` only after a frame rendered while locked has been
//!   presented (see `confirm_pending_lock`, called by both backends
//!   after a presented frame). Before the lock surface exists that
//!   frame is lock surfaces only (none yet) over the clear colour;
//!   once the lock surface appears, the blurred snapshot of the
//!   pre-lock scene joins below it (P1-B — see `blur.rs`), so the
//!   confirmation frame is never a sharp desktop. Dropping the
//!   confirmation sends `finished` (the lock failed); a second lock
//!   request while already locked is refused exactly that way.
//! * The client then creates its lock surface (`get_lock_surface`) for
//!   an output. Genesis configures it at *that* output's logical size
//!   (`new_surface` — the requested `wl_output` is resolved against
//!   the outputs Genesis owns, never assumed to be the primary); the
//!   surface must ack the configure and attach a buffer of exactly
//!   that size before committing (Smithay enforces both — see the
//!   `session_lock` module in the Smithay source). The surface's
//!   output association and configured size are recorded
//!   ([`LockSurfaceEntry`]) so rendering can pick the surface that
//!   belongs to each output — and, when a client created only one
//!   surface (the current SevynOS host creates one, for the primary),
//!   scale that surface to fill a larger output instead of leaving
//!   it in the top-left quadrant (see `render::lock_surface_elements`
//!   and [`lock_fill_scale`]).
//! * Unlock is an explicit act: the client calls `unlock_and_destroy`,
//!   Smithay calls [`SessionLockHandler::unlock`], Genesis clears the
//!   locked state and restores focus to the topmost window.
//!
//! ## Fail-closed — and the supervisor recovery (A3)
//!
//! Smithay 0.7.0 has no `destroyed` handler for the lock object: a lock
//! client that disconnects (killed, crashed) without unlocking never
//! triggers `unlock()`. Genesis's `locked` flag is cleared only in
//! `unlock()`, so the session stays locked — the lock surface is gone
//! (pruned by `prune_lock_surfaces`, run every loop iteration), the
//! scene renders the clear colour only (the blurred backdrop needs a
//! live lock surface — P1-B — so it never appears here), and input
//! goes nowhere. A
//! later lock attempt is refused (`finished`) while the flag stands.
//! The session-lock check proves this by killing the lock client and
//! asserting the session is still locked (see
//! `compositor/tests/session-lock-check.sh`, L4).
//!
//! The one recovery that is not a reboot is the supervisor-initiated
//! unlock (A3, Kevon's decision 2026-12-04): the Runtime — the session
//! supervisor, pid-bound at launch via `--runtime-pid` — may ask the
//! compositor over the bridge (`supervisor-unlock`, see
//! `runtime_bridge.rs`) to unlock a session whose lock client is dead.
//! It is gated twice: the request must come from the supervisor's pid,
//! and the session must have no live lock surface (the lock client
//! really is dead). A live lock surface refuses it — the supervisor
//! cannot unlock a lock screen that is still up. This is a recovery
//! path for a dead lock client, not a general unlock API: there is
//! still no unlock-by-other-means for anyone else.
//!
//! ## What is NOT locked
//!
//! * Window-state requests (maximize / minimize / fullscreen, via the
//!   manager or xdg-shell) are **not** refused while locked: they change
//!   no visible pixels and move no focus. Only focus, activation, and
//!   input are gated. The session-lock check relies on this: it uses a
//!   manager maximize while locked to force a toplevel re-commit, which
//!   is how the "toplevel is not presented" half of the render proof
//!   is observed (its presentation feedback is discarded).
//! * Genesis never sees the passcode. Verification happens in the lock
//!   client against the root-only record; the compositor only ever
//!   learns "unlock" or "still locked". No passcode, salt, or hash
//!   exists anywhere in this tree.
//!
//! ## The `sevyn-lock` name
//!
//! A session-lock surface carries no layer namespace, so the capture
//! S3 token rule (`capture.rs`, which matches layer namespaces and
//! toplevel app ids / titles) cannot see it: the S3 rule is extended
//! here with an explicit locked-state check
//! (`sensitive_surface_visible` refuses whenever `is_locked()`).
//! The `sevyn-lock` string is the lock surface's identity where a name
//! is needed (the test lock client's log lines, the P3 lock client's
//! surface naming) — it must not be renamed, because the relay's
//! screen-observation auto-pause keys on it.

use smithay::{
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    utils::{Logical, Size},
    wayland::session_lock::{
        LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
    },
};

use crate::{marker, server::GenesisState};

/// The user pressed a lock key (Phase C10). Sent to every connected
/// bridge client (the Shell / Runtime acts on it — its lock client
/// calls `manager.lock`). No session field: the lock is session-wide,
/// not per-window. Rides the unsolicited-event pattern
/// (`pending_bridge_events`, drained by `BridgeServer::poll`).
pub fn lock_requested_event() -> String {
    serde_json::json!({
        "v": 1,
        "event": "lock-requested",
    })
    .to_string()
}

/// Why a lock-state bridge event fired. The Shell keys its lock UI
/// off `locked`; `reason` distinguishes a normal unlock from the
/// supervisor recovery and from the fail-closed dead-client state,
/// where the session is still locked but no lock surface exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStateReason {
    /// A lock client engaged the lock (`manager.lock`).
    Locked,
    /// The lock client unlocked (`unlock_and_destroy`).
    Unlocked,
    /// The supervisor recovered a dead lock client (A3).
    SupervisorUnlock,
    /// The lock client died while locked; still locked, no surface.
    LockClientDied,
    /// Current-state snapshot sent to a new bridge connection.
    Snapshot,
}

impl LockStateReason {
    pub fn name(self) -> &'static str {
        match self {
            LockStateReason::Locked => "locked",
            LockStateReason::Unlocked => "unlocked",
            LockStateReason::SupervisorUnlock => "supervisor-unlock",
            LockStateReason::LockClientDied => "lock-client-died",
            LockStateReason::Snapshot => "snapshot",
        }
    }
}

/// Bridge event: the session lock state changed (or, with
/// `reason: "snapshot"`, the current state for a new subscriber).
/// `event` is `"locked"` / `"unlocked"` so a subscriber can match
/// either the event name or the `locked` boolean; both always agree.
pub fn lock_state_changed_event(locked: bool, reason: LockStateReason) -> String {
    serde_json::json!({
        "v": 1,
        "event": if locked { "locked" } else { "unlocked" },
        "locked": locked,
        "reason": reason.name(),
    })
    .to_string()
}

/// Bridge event: something outside the lock client asked for an
/// unlock (logind `Session.Unlock`, see `logind.rs`). This is a
/// *request* to the Shell's lock client, never an unlock by itself:
/// Genesis cannot release an `ext-session-lock-v1` lock, and the
/// lock client still decides (its own auth policy applies).
pub fn unlock_requested_event(source: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "unlock-requested",
        "source": source,
    })
    .to_string()
}

/// The lock surface's identity string, where a name is needed (see the
/// module docs — the session-lock surface itself has no layer
/// namespace, so this is a label, not a protocol field).
pub const LOCK_SURFACE_LABEL: &str = "sevyn-lock";

/// One live lock surface plus the output it was created for and the
/// logical size it was configured at. The association is what lets
/// each output render its own lock surface when the client created
/// one per output; the configured size is what the scale-to-fill
/// fallback divides by when it did not (see [`lock_fill_scale`]).
pub struct LockSurfaceEntry {
    pub surface: LockSurface,
    /// Name of the output the client requested (`SEVYN-1`, …), or the
    /// primary's name when the requested resource was unknown.
    pub output_name: String,
    /// Logical size sent in the configure for this surface.
    pub configured_size: Size<i32, Logical>,
}

/// Pick which lock surface renders on `output_name`: the surface
/// created for that output when one exists, else the first surface
/// (the single-surface fallback — it is then scaled to fill, see
/// [`lock_fill_scale`]). `None` only when there are no surfaces.
/// Pure over the output names so the choice is unit-testable without
/// a Wayland client.
pub fn choose_lock_surface(output_names: &[&str], output_name: &str) -> Option<usize> {
    if output_names.is_empty() {
        return None;
    }
    Some(
        output_names
            .iter()
            .position(|name| *name == output_name)
            .unwrap_or(0),
    )
}

/// The per-axis render scale that makes a lock surface configured at
/// `configured` logical pixels fill a `target` logical-pixel output
/// whose own scale is `output_scale`. A surface configured for the
/// output it renders on yields exactly `output_scale` on both axes
/// (no distortion, the pre-existing behaviour); the single
/// 1920x1080 surface covering a 3840x2160 output at scale 1 yields
/// (2.0, 2.0) — fullscreen instead of the top-left quadrant. Axes
/// scale independently (scale-to-fill, not letterbox): a lock screen
/// must cover every pixel, and a client that creates per-output
/// surfaces never takes the distorted path. Non-positive sizes or
/// scale fall back to the plain output scale rather than dividing
/// by zero.
pub fn lock_fill_scale(
    configured: Size<i32, Logical>,
    target: Size<i32, Logical>,
    output_scale: f64,
) -> (f64, f64) {
    if configured.w <= 0
        || configured.h <= 0
        || target.w <= 0
        || target.h <= 0
        || !output_scale.is_finite()
        || output_scale <= 0.0
    {
        let scale = if output_scale.is_finite() && output_scale > 0.0 {
            output_scale
        } else {
            1.0
        };
        return (scale, scale);
    }
    (
        output_scale * target.w as f64 / configured.w as f64,
        output_scale * target.h as f64 / configured.h as f64,
    )
}

/// The compositor-side lock state. Lives on [`GenesisState`] as
/// `session_lock` (the Smithay manager state itself lives there too,
/// as `session_lock_state` — the same retention pattern as every other
/// protocol state in `server.rs`).
#[derive(Default)]
pub struct SessionLock {
    /// True once a lock has been requested and not yet unlocked. Set in
    /// `lock()`, cleared only in `unlock()` — never on client
    /// disconnect (see the fail-closed note above).
    pub locked: bool,
    /// Live lock surfaces, each with its output association (one per
    /// output when the client creates them that way; a single
    /// primary-output surface is scaled to fill the rest — see
    /// [`LockSurfaceEntry`]). Pruned of dead surfaces every loop
    /// iteration by [`GenesisState::prune_lock_surfaces`].
    pub surfaces: Vec<LockSurfaceEntry>,
    /// The confirmation Smithay handed us in `lock()`, held until a
    /// cleared frame has been presented (see `confirm_pending_lock`).
    pub pending_confirmation: Option<SessionLocker>,
    /// The blurred lock-screen backdrops (P1-B — see `blur.rs`): one
    /// per output, by output name — the pre-lock scene, rendered
    /// offscreen once per lock engagement and box-blurred, drawn
    /// fullscreen behind the lock surface. Cleared on unlock, so a
    /// stale desktop can never survive into the next lock.
    pub blurred_backdrops: crate::blur::BlurredBackdropCache,
    /// A full-damage frame is owed on every output: set when the
    /// lock engages, when a lock surface appears/commits, and on
    /// unlock. The backends consume it (`take_lock_full_damage`)
    /// by clearing their damage history, so the locked scene can
    /// never be skipped as an empty (no-damage) frame — the
    /// empty-frame stall behind the GF65 black-with-cursor report
    /// (2026-12-13): the damage tracker judged the locked scene
    /// unchanged, nothing presented, and the lock confirmation
    /// (gated on a presented frame) never sent.
    pub full_damage_pending: bool,
    /// Whether the first lock-surface commit since the lock
    /// engaged has been logged (`LOCK COMMIT`); reset on engage
    /// and on each new lock surface so a re-created surface logs
    /// its first commit again without flooding on animation.
    pub lock_commit_logged: bool,
}

impl GenesisState {
    /// True while the session is locked (a lock was requested and the
    /// client has not unlocked — including after the lock client died).
    pub fn is_locked(&self) -> bool {
        self.session_lock.locked
    }

    /// True while a lock confirmation is held waiting for a
    /// presented cleared frame (see `confirm_pending_lock`).
    pub fn lock_confirmation_pending(&self) -> bool {
        self.session_lock.pending_confirmation.is_some()
    }

    /// Consume the owed full-damage frame (see
    /// `SessionLock::full_damage_pending`). A pending lock
    /// confirmation also owes full damage every round until it
    /// confirms: the confirmation frame must present even when
    /// the damage tracker thinks nothing changed.
    pub fn take_lock_full_damage(&mut self) -> bool {
        let owed = self.session_lock.full_damage_pending
            || self.session_lock.pending_confirmation.is_some();
        self.session_lock.full_damage_pending = false;
        owed
    }

    /// Queue a `lock-requested` bridge event (Phase C10): the user
    /// pressed a lock key (Ctrl-Cmd-Q or Super+L). Genesis cannot
    /// lock itself — `ext-session-lock-v1` is client-initiated, and
    /// the compositor is the server — so the event is the mechanism:
    /// the Shell / Runtime acts on it (its lock client calls
    /// `manager.lock`). No dedupe: a lock key is an explicit user
    /// action, and every press is a fresh request.
    pub fn queue_lock_requested_event(&mut self) {
        self.pending_bridge_events.push(lock_requested_event());
    }

    /// Queue a `locked` / `unlocked` bridge event for every bridge
    /// subscriber, and record the logind locked-hint to publish
    /// (see `logind.rs` — the transport sends `SetLockedHint` on
    /// its next poll; with no logind the hint is simply dropped).
    pub fn queue_lock_state_changed_event(&mut self, reason: LockStateReason) {
        let locked = self.session_lock.locked;
        self.pending_bridge_events
            .push(lock_state_changed_event(locked, reason));
        self.logind.pending_locked_hint = Some(locked);
    }

    /// The current lock state as a snapshot event, for the
    /// `lock-subscribe` bridge op (see `runtime_bridge.rs`).
    pub fn lock_state_snapshot_event(&self) -> String {
        lock_state_changed_event(self.session_lock.locked, LockStateReason::Snapshot)
    }

    /// The live lock surfaces' `WlSurface`s, for render / frame /
    /// presentation gating (see `render.rs`).
    pub fn lock_surfaces(&self) -> Vec<WlSurface> {
        self.session_lock
            .surfaces
            .iter()
            .filter(|entry| entry.surface.alive())
            .map(|entry| entry.surface.wl_surface().clone())
            .collect()
    }

    /// The lock surface to render on `output`, with the logical size
    /// it was configured at: the surface created for that output, or
    /// — when the client created none for it — the first live lock
    /// surface, which the caller scales to fill this output (see
    /// [`lock_fill_scale`]). `None` when no lock surface is live
    /// (the fail-closed dead-client state renders the clear colour).
    pub fn lock_surface_for_output(
        &self,
        output: &smithay::output::Output,
    ) -> Option<(WlSurface, Size<i32, Logical>)> {
        let live: Vec<&LockSurfaceEntry> = self
            .session_lock
            .surfaces
            .iter()
            .filter(|entry| entry.surface.alive())
            .collect();
        let names: Vec<&str> = live
            .iter()
            .map(|entry| entry.output_name.as_str())
            .collect();
        let index = choose_lock_surface(&names, &output.name())?;
        let entry = live[index];
        Some((entry.surface.wl_surface().clone(), entry.configured_size))
    }

    /// True when `surface` is a live lock surface.
    pub fn is_lock_surface(&self, surface: &WlSurface) -> bool {
        self.session_lock
            .surfaces
            .iter()
            .any(|entry| entry.surface.alive() && entry.surface.wl_surface() == surface)
    }

    /// Drop dead lock surfaces (the lock client died without
    /// unlocking). A removed surface is marked; when none remain while
    /// locked, keyboard focus is cleared to no surface — keys go
    /// nowhere until a new lock surface appears, and the session stays
    /// locked (fail-closed). Called every loop iteration by both
    /// backends, after `reconcile_surfaces`.
    pub fn prune_lock_surfaces(&mut self) {
        let before = self.session_lock.surfaces.len();
        self.session_lock
            .surfaces
            .retain(|entry| entry.surface.alive());
        let removed = before - self.session_lock.surfaces.len();
        if removed > 0 {
            marker!(
                "LOCK SURFACE DESTROYED count={removed} locked={} live={}",
                self.session_lock.locked,
                self.session_lock.surfaces.len()
            );
            if self.session_lock.locked && self.session_lock.surfaces.is_empty() {
                // Fail-closed, and say so on the bridge: subscribers
                // must learn the lock screen is gone while the
                // session stays locked (the supervisor recovery is
                // the only way out from here).
                self.queue_lock_state_changed_event(LockStateReason::LockClientDied);
                let serial = self.next_serial();
                let keyboard = self.keyboard.clone();
                keyboard.set_focus(self, None, serial);
                self.keyboard_focus_id = None;
                self.pointer_focus_id = None;
                self.pointer_focus_layer = None;
                self.pointer_focus_lock = false;
                self.session_lock.full_damage_pending = true;
                self.needs_redraw = true;
            }
        }
    }

    /// Confirm a pending lock after a cleared frame was presented.
    /// Called by both backends after a frame is submitted while locked.
    /// A no-op when no confirmation is pending (already confirmed, or
    /// never locked). The client learns `locked` only from this call —
    /// never from `lock()` itself.
    pub fn confirm_pending_lock(&mut self) {
        if let Some(confirmation) = self.session_lock.pending_confirmation.take() {
            confirmation.lock();
            // Name the fail-closed shape in the log: locked with
            // no live lock surface paints the clear colour plus
            // the cursor and nothing else (black screen, moving
            // cursor). A surface may still arrive after this
            // frame; if the screen stays black, this marker plus
            // the absence of `LOCK SURFACE` is the diagnosis.
            let live = self
                .session_lock
                .surfaces
                .iter()
                .filter(|entry| entry.surface.alive())
                .count();
            marker!("LOCK CONFIRMED live_lock_surfaces={live}");
        }
    }

    /// Give keyboard focus to the lock surface (or clear it). Like
    /// `set_keyboard_focus_layer`: every toplevel is deactivated and
    /// keyboard focus moves straight to the lock surface. Called when
    /// the lock surface commits (see `server.rs` `commit`) and on
    /// pointer / touch press over it (see `input.rs`).
    pub fn set_keyboard_focus_lock(&mut self, surface: &WlSurface) {
        let serial = self.next_serial();
        for toplevel in self.xdg_shell_state.toplevel_surfaces() {
            toplevel.with_pending_state(|state| {
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState;
                state.states.unset(ToplevelState::Activated);
            });
            toplevel.send_configure();
        }
        let keyboard = self.keyboard.clone();
        keyboard.set_focus(self, Some(surface.clone()), serial);
        self.keyboard_focus_id = None;
        self.needs_redraw = true;
    }
    /// The unlock itself, shared by the client's `unlock()` and the
    /// supervisor recovery below: confirm any pending lock, clear the
    /// locked flag and the lock surfaces, request a redraw, and
    /// restore keyboard focus to the topmost window plus pointer
    /// focus at the current pointer location (A2's re-dispatch — see
    /// `unlock`). The caller is responsible for the gating: the
    /// client path is the protocol's own `unlock`, and the supervisor
    /// path is gated in [`GenesisState::supervisor_unlock`].
    fn unlock_locked_session(&mut self, reason: LockStateReason) {
        // The client asked to unlock before the cleared frame was
        // presented (a ~one-frame race): confirm first, so the pending
        // confirmation is not dropped into a `finished` for a client
        // that already unlocked. In practice the client only unlocks
        // after receiving `locked`, so this is normally a no-op.
        self.confirm_pending_lock();
        self.session_lock.locked = false;
        self.session_lock.surfaces.clear();
        // P1-B: the blurred backdrops go with the lock — a stale
        // desktop must never survive into the next engagement (the
        // next lock re-snapshots from the then-current scene).
        self.session_lock.blurred_backdrops.clear();
        self.session_lock.full_damage_pending = true;
        self.needs_redraw = true;
        marker!("SEVYN UNLOCK");
        self.queue_lock_state_changed_event(reason);
        // Focus returns to the topmost window, exactly like a focused
        // toplevel going away (see `reconcile_surfaces`).
        let topmost = self.space.elements().next_back().cloned();
        self.set_keyboard_focus(topmost.as_ref());
        // Pointer focus too: it still points at the cleared lock
        // surface (lock() cleared it to nothing, and nothing has
        // re-dispatched it since), so re-dispatch it at the current
        // pointer location — the client under the pointer gets a
        // motion event and the POINTER FOCUS marker moves off the
        // lock surface. Without this, pointer input after unlock goes
        // nowhere until the user moves the pointer.
        let location = self.pointer_location;
        let serial = self.next_serial();
        let time = self.start_time.elapsed().as_millis() as u32;
        crate::input::pointer_motion(self, location, serial, time);
    }

    /// Supervisor-initiated unlock (A3): recover a session whose lock
    /// client died with no live lock surface. The supervisor is the
    /// Runtime (see `runtime_bridge.rs` — the caller has already
    /// verified the request came from the supervisor's pid). The gate
    /// here is the lock state itself:
    ///
    /// * not locked → `Err("not locked")`: nothing to recover;
    /// * locked with a live lock surface → `Err("lock client alive")`:
    ///   the lock screen is still up, and the supervisor must not be
    ///   able to unlock it — this is a recovery path, not a general
    ///   unlock API;
    /// * locked with no live lock surface → the same unlock the client
    ///   itself would have taken, plus the `SEVYN SUPERVISOR UNLOCK`
    ///   marker so the recovery is distinguishable in the log.
    pub fn supervisor_unlock(&mut self) -> Result<(), &'static str> {
        if !self.session_lock.locked {
            return Err("not locked");
        }
        if self
            .session_lock
            .surfaces
            .iter()
            .any(|entry| entry.surface.alive())
        {
            return Err("lock client alive");
        }
        marker!("SEVYN SUPERVISOR UNLOCK");
        self.unlock_locked_session(LockStateReason::SupervisorUnlock);
        Ok(())
    }
}

impl SessionLockHandler for GenesisState {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        if self.session_lock.locked {
            // Already locked: refuse by dropping the confirmation —
            // Smithay sends `finished` and the client learns the lock
            // failed. The session stays locked.
            marker!("LOCK IGNORED already-locked");
            return;
        }
        self.session_lock.locked = true;
        self.session_lock.pending_confirmation = Some(confirmation);
        // From this moment no toplevel may hold focus: deactivate
        // them all and clear keyboard focus. Keys go nowhere until
        // the lock surface commits and takes focus (see `commit`).
        for toplevel in self.xdg_shell_state.toplevel_surfaces() {
            toplevel.with_pending_state(|state| {
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState;
                state.states.unset(ToplevelState::Activated);
            });
            toplevel.send_configure();
        }
        let serial = self.next_serial();
        let keyboard = self.keyboard.clone();
        keyboard.set_focus(self, None, serial);
        self.keyboard_focus_id = None;
        self.pointer_focus_id = None;
        self.pointer_focus_layer = None;
        self.pointer_focus_lock = false;
        // Phase C6: a lock closes the switcher and the overview —
        // neither may show or hold input while locked (the lock
        // surface owns the scene from here).
        self.switcher_cancel();
        self.overview_close();
        self.session_lock.full_damage_pending = true;
        self.session_lock.lock_commit_logged = false;
        self.needs_redraw = true;
        marker!("SEVYN LOCK");
        marker!("LOCK CONFIRM WAIT reason=engage");
        self.queue_lock_state_changed_event(LockStateReason::Locked);
    }

    fn unlock(&mut self) {
        self.unlock_locked_session(LockStateReason::Unlocked);
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        // The lock surface covers the whole output it was created
        // for: resolve the requested wl_output against the outputs
        // Genesis owns (the same `owns` resolution xdg fullscreen
        // uses) and configure at THAT output's logical size, so a
        // surface for a 4K TV is configured 3840x2160, not at the
        // primary laptop panel's 1920x1080. An unknown resource (a
        // stale output) falls back to the primary.
        let target = self
            .outputs
            .iter()
            .find(|candidate| candidate.owns(&output))
            .cloned()
            .unwrap_or_else(|| self.output.clone());
        let logical = self.output_logical_size(&target);
        let size = Size::<u32, Logical>::from((logical.w.max(1) as u32, logical.h.max(1) as u32));
        surface.with_pending_state(|state| {
            state.size = Some(size);
        });
        surface.send_configure();
        let output_name = target.name();
        self.session_lock.surfaces.push(LockSurfaceEntry {
            surface,
            output_name: output_name.clone(),
            configured_size: logical,
        });
        marker!(
            "LOCK SURFACE label={LOCK_SURFACE_LABEL} size={}x{} output={output_name}",
            size.w,
            size.h
        );
        self.session_lock.full_damage_pending = true;
        self.session_lock.lock_commit_logged = false;
        self.needs_redraw = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(event: &str) -> serde_json::Value {
        serde_json::from_str(event).unwrap()
    }

    #[test]
    fn locked_event_shape() {
        let event = parse(&lock_state_changed_event(true, LockStateReason::Locked));
        assert_eq!(event["v"], 1);
        assert_eq!(event["event"], "locked");
        assert_eq!(event["locked"], true);
        assert_eq!(event["reason"], "locked");
    }

    #[test]
    fn unlocked_event_shape() {
        let event = parse(&lock_state_changed_event(false, LockStateReason::Unlocked));
        assert_eq!(event["event"], "unlocked");
        assert_eq!(event["locked"], false);
        assert_eq!(event["reason"], "unlocked");
    }

    #[test]
    fn supervisor_and_dead_client_reasons_are_distinct() {
        let supervisor = parse(&lock_state_changed_event(
            false,
            LockStateReason::SupervisorUnlock,
        ));
        assert_eq!(supervisor["event"], "unlocked");
        assert_eq!(supervisor["reason"], "supervisor-unlock");
        // The dead-client event must still report locked: the
        // session did not unlock, only its surface went away.
        let died = parse(&lock_state_changed_event(
            true,
            LockStateReason::LockClientDied,
        ));
        assert_eq!(died["event"], "locked");
        assert_eq!(died["locked"], true);
        assert_eq!(died["reason"], "lock-client-died");
        let snapshot = parse(&lock_state_changed_event(false, LockStateReason::Snapshot));
        assert_eq!(snapshot["reason"], "snapshot");
    }

    #[test]
    fn unlock_requested_is_a_request_not_an_unlock() {
        let event = parse(&unlock_requested_event("logind"));
        assert_eq!(event["event"], "unlock-requested");
        assert_eq!(event["source"], "logind");
        assert!(event.get("locked").is_none());
    }

    #[test]
    fn fill_scale_doubles_a_1080p_surface_on_a_4k_output() {
        // The reported quadrant: one 1920x1080 lock surface, a
        // 3840x2160 TV at scale 1 — fullscreen needs exactly 2x.
        let (x, y) = lock_fill_scale(Size::from((1920, 1080)), Size::from((3840, 2160)), 1.0);
        assert_eq!((x, y), (2.0, 2.0));
    }

    #[test]
    fn fill_scale_is_the_plain_output_scale_when_sizes_match() {
        // A per-output surface configured for the output it renders
        // on is never distorted, at any output scale.
        let (x, y) = lock_fill_scale(Size::from((1920, 1080)), Size::from((1920, 1080)), 1.5);
        assert_eq!((x, y), (1.5, 1.5));
    }

    #[test]
    fn fill_scale_downscales_and_scales_axes_independently() {
        // A larger surface on a smaller output shrinks to fit, and
        // a different aspect ratio fills both axes (no letterbox
        // gap a lock screen could leak the desktop through).
        let (x, y) = lock_fill_scale(Size::from((3840, 2160)), Size::from((1920, 1200)), 1.0);
        assert_eq!(x, 0.5);
        assert!((y - 1200.0 / 2160.0).abs() < f64::EPSILON);
    }

    #[test]
    fn fill_scale_guards_non_positive_inputs() {
        assert_eq!(
            lock_fill_scale(Size::from((0, 1080)), Size::from((1920, 1080)), 2.0),
            (2.0, 2.0)
        );
        assert_eq!(
            lock_fill_scale(Size::from((1920, 1080)), Size::from((1920, 0)), 0.0),
            (1.0, 1.0)
        );
    }

    #[test]
    fn choose_lock_surface_prefers_the_outputs_own_surface() {
        let names = ["SEVYN-1", "SEVYN-2"];
        assert_eq!(choose_lock_surface(&names, "SEVYN-2"), Some(1));
        assert_eq!(choose_lock_surface(&names, "SEVYN-1"), Some(0));
    }

    #[test]
    fn choose_lock_surface_falls_back_to_the_single_surface() {
        // The current host: one surface for the primary, rendered
        // (scaled to fill) on every other output too.
        let names = ["SEVYN-1"];
        assert_eq!(choose_lock_surface(&names, "SEVYN-2"), Some(0));
        assert_eq!(choose_lock_surface(&[], "SEVYN-1"), None);
    }
}
