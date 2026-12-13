// SPDX-License-Identifier: GPL-3.0-or-later
//! Suspend / resume + lid (Phase C15).
//!
//! The lid switch arrives from libinput (`InputEvent::SwitchToggle`,
//! see `input.rs`): `Lid` + `On` is closed, `Lid` + `Off` is opened.
//! The default lid policy is **clamshell** — stay awake on an
//! external display, internal panel off (Kevon's decision,
//! 2026-12-05: clamshell when an external display is connected,
//! sleep otherwise). `Sleep` is the other value of the same single
//! decision point, settable via the `power-lid-policy` bridge op
//! (see DESIGN.md).
//!
//! Suspend itself is the **direct kernel path**: the backend writes
//! `"mem"` to `/sys/power/state`. The write blocks until resume, so
//! the pre-suspend work (lock request, DPMS off, DRM pause) happens
//! before it and the post-resume work (DRM activate, DPMS on,
//! `resumed` event) after it returns. No D-Bus, no new dependency,
//! no spawned process. logind integration for suspends Genesis
//! does not initiate (`PrepareForSleep`, session Lock/Unlock,
//! delay inhibitors) lives in `logind.rs`; the executor here is
//! still one function (`execute_suspend`), so routing our own
//! suspend through logind later remains a local swap.
//!
//! Structure, deliberately split for testability (no unit test in
//! this tree constructs a full `GenesisState`):
//!
//! * `PowerState` — the pure state machine (policy, lid, phase,
//!   counts). Unit-tested exhaustively here, no backend needed.
//! * `GenesisState` methods (`on_lid_switch`, `request_suspend`,
//!   `poll_power`, `begin_suspend`, `finish_resume`,
//!   `abort_suspend`) — thin wrappers that call the machine and add
//!   the side effects (bridge events, markers, DPMS flags, the idle
//!   clock). Covered by the nested check (`suspend-check.sh`).
//! * The backends (`drm.rs`, `backend.rs`) — apply the
//!   `PowerAction` the poll returns: pause/activate the DRM devices
//!   around the blocking write (standalone), or dry-run it (nested).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Serialize;
use smithay::output::Output;

use crate::{diag, marker, server::GenesisState};

/// How long the compositor waits for the Shell to lock the session
/// after queueing `lock-requested` before suspending anyway. The
/// Shell's lock client needs time to connect and lock; if the grace
/// expires unlocked, suspend proceeds (the event was queued, and on
/// resume, if still unlocked, `lock-requested` is queued again —
/// fail-closed toward locked-on-resume).
pub const SUSPEND_LOCK_GRACE: Duration = Duration::from_secs(1);

/// The kernel suspend-state path. Writing `"mem"` suspends to RAM;
/// the write blocks until resume.
pub const SUSPEND_STATE_PATH_DEFAULT: &str = "/sys/power/state";

/// Env var overriding the suspend-state path. The test hook: the
/// check points it at a temp file and asserts `"mem"` was written.
/// Never set by init or by the image.
pub const SUSPEND_STATE_PATH_ENV: &str = "SEVYN_SUSPEND_STATE_PATH";

/// Env var gating the `lid-simulate` bridge op. Test infrastructure
/// (same precedent as `SEVYN_TEST_PANIC`): off unless set to
/// exactly `"1"`, never set by init or by the image.
pub const LID_SIMULATE_ENV: &str = "SEVYN_TEST_LID";

/// The lid policy — the single decision point (see DESIGN.md).
/// `Clamshell` is the default; it stays awake on an external
/// display with the internal panel off, and falls back to `Sleep`
/// when no external display is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LidPolicy {
    Sleep,
    Clamshell,
}

impl LidPolicy {
    /// Parse a `power-lid-policy` value (`"sleep"` / `"clamshell"`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "sleep" => Some(LidPolicy::Sleep),
            "clamshell" => Some(LidPolicy::Clamshell),
            _ => None,
        }
    }
}

/// Where the suspend state machine is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuspendPhase {
    Awake,
    /// A suspend was requested; the lock grace is running.
    PreSuspend {
        deadline: Instant,
        reason: String,
    },
    /// The sysfs write is in flight (blocked until resume).
    Suspended {
        reason: String,
    },
}

impl SuspendPhase {
    /// The phase name for `power-state` replies.
    pub fn name(&self) -> &'static str {
        match self {
            SuspendPhase::Awake => "awake",
            SuspendPhase::PreSuspend { .. } => "pre-suspend",
            SuspendPhase::Suspended { .. } => "suspended",
        }
    }
}

/// What a lid close does, given the policy and whether an external
/// display is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidAction {
    /// Suspend the machine (Sleep policy, or Clamshell with no
    /// external display — the clamshell fallback).
    Suspend,
    /// Stay awake, power the internal panel off (Clamshell with an
    /// external display).
    ClamshellOff,
}

/// The lid-close decision table (pure — unit-tested).
pub fn lid_close_action(policy: LidPolicy, has_external: bool) -> LidAction {
    match (policy, has_external) {
        (LidPolicy::Sleep, _) => LidAction::Suspend,
        (LidPolicy::Clamshell, true) => LidAction::ClamshellOff,
        (LidPolicy::Clamshell, false) => LidAction::Suspend,
    }
}

/// Whether a DRM connector name is the internal panel. `eDP` is the
/// laptop panel; `LVDS` is the pre-eDP name. Unknown connectors count
/// as **external** — the safe direction for clamshell: an unknown
/// display keeps the machine awake rather than sleeping on a user
/// who may be presenting.
pub fn is_internal_panel(connector: &str) -> bool {
    connector.starts_with("eDP") || connector.starts_with("LVDS")
}

/// What the per-round `poll_power` asks the backend to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerAction {
    /// Nothing pending.
    None,
    /// The lock grace elapsed (or the session locked): suspend now.
    SuspendNow { reason: String },
    /// The clamshell lid state changed: re-apply per-output DPMS.
    DpmsApply,
}

/// The suspend / lid state. Lives on `GenesisState` as `power`.
#[derive(Debug)]
pub struct PowerState {
    /// True while the lid is closed. Defaults to open at startup;
    /// the first toggle syncs it (a boot with the lid shut is a
    /// known gap — see DESIGN.md).
    pub lid_closed: bool,
    /// The lid policy (default `Clamshell`).
    pub lid_policy: LidPolicy,
    /// The suspend phase.
    pub phase: SuspendPhase,
    /// Completed suspends (the sysfs write was issued).
    pub suspend_count: u32,
    /// Completed resumes (the sysfs write returned).
    pub resume_count: u32,
    /// The internal panel is held off by a clamshell lid-close (not
    /// by idle). Read by `dpms_on_for`, not by the idle path.
    pub internal_panel_off: bool,
    /// A re-apply of per-output DPMS is pending (clamshell lid
    /// transition). Taken exactly once by `poll`.
    pub dpms_dirty: bool,
    /// Test-only external-display override, set by `lid-simulate`
    /// (see the bridge op); `None` in production.
    pub simulated_external: Option<bool>,
    /// A resume happened and the outputs have not been re-modeset
    /// yet: panel state after a real resume is not trusted, so the
    /// DRM backend re-applies every output's current mode
    /// (`use_mode` + `reset_state`) on its next round and clears
    /// this. Nested mode just clears it (no modeset exists there).
    pub resume_modeset_pending: bool,
}

impl Default for PowerState {
    fn default() -> Self {
        Self {
            lid_closed: false,
            lid_policy: LidPolicy::Clamshell,
            phase: SuspendPhase::Awake,
            suspend_count: 0,
            resume_count: 0,
            internal_panel_off: false,
            dpms_dirty: false,
            simulated_external: None,
            resume_modeset_pending: false,
        }
    }
}

impl PowerState {
    /// Arm a suspend: `Awake` → `PreSuspend` with a lock-grace
    /// deadline. Returns false (no change) when a suspend is
    /// already pending or in flight — requests are idempotent.
    pub fn request_suspend(&mut self, reason: &str, now: Instant) -> bool {
        if !matches!(self.phase, SuspendPhase::Awake) {
            return false;
        }
        self.phase = SuspendPhase::PreSuspend {
            deadline: now + SUSPEND_LOCK_GRACE,
            reason: reason.to_string(),
        };
        true
    }

    /// Cancel a pending suspend (lid opened during the grace):
    /// `PreSuspend` → `Awake`. Returns false when nothing was
    /// pending.
    pub fn cancel_suspend(&mut self) -> bool {
        if matches!(self.phase, SuspendPhase::PreSuspend { .. }) {
            self.phase = SuspendPhase::Awake;
            return true;
        }
        false
    }

    /// The lock-grace deadline, when a suspend is pending — what
    /// the standalone backend arms its one-shot timer on.
    pub fn deadline(&self) -> Option<Instant> {
        if let SuspendPhase::PreSuspend { deadline, .. } = self.phase {
            Some(deadline)
        } else {
            None
        }
    }

    /// The per-round poll: `SuspendNow` when the grace elapsed (or
    /// the session locked), `DpmsApply` when a clamshell lid
    /// transition is pending, else `None`. The DPMS flag is taken
    /// exactly once; the suspend decision is re-checked every round
    /// until the backend acts on it.
    pub fn poll(&mut self, locked: bool, now: Instant) -> PowerAction {
        if let SuspendPhase::PreSuspend { deadline, reason } = &self.phase {
            if locked || now >= *deadline {
                return PowerAction::SuspendNow {
                    reason: reason.clone(),
                };
            }
        }
        if self.dpms_dirty {
            self.dpms_dirty = false;
            return PowerAction::DpmsApply;
        }
        PowerAction::None
    }

    /// Mark the suspend as actually happening (the backend calls
    /// this just before the sysfs write).
    pub fn begin_suspend(&mut self, reason: &str) {
        self.phase = SuspendPhase::Suspended {
            reason: reason.to_string(),
        };
        self.suspend_count += 1;
    }

    /// Mark a completed resume (the backend calls this after the
    /// sysfs write returns).
    pub fn finish_resume(&mut self) {
        self.phase = SuspendPhase::Awake;
        self.resume_count += 1;
    }

    /// Mark a suspend that never happened (the sysfs write failed).
    pub fn abort_suspend(&mut self) {
        self.phase = SuspendPhase::Awake;
    }
}

/// Where the suspend write goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuspendTarget {
    /// Write `"mem"` here (the real sysfs path, or the test
    /// override from `SEVYN_SUSPEND_STATE_PATH`).
    Sysfs(PathBuf),
    /// Nested mode with no override: record the request, write
    /// nothing.
    DryRun,
}

/// Resolve the suspend target: the `SEVYN_SUSPEND_STATE_PATH`
/// override wins when set (test hook); otherwise the real sysfs
/// path standalone, a dry run nested.
pub fn suspend_target(standalone: bool) -> SuspendTarget {
    if let Ok(path) = std::env::var(SUSPEND_STATE_PATH_ENV) {
        if !path.is_empty() {
            return SuspendTarget::Sysfs(PathBuf::from(path));
        }
    }
    if standalone {
        SuspendTarget::Sysfs(PathBuf::from(SUSPEND_STATE_PATH_DEFAULT))
    } else {
        SuspendTarget::DryRun
    }
}

/// Perform the suspend write. Blocks until resume for the sysfs
/// path (the kernel holds the write across suspend); the dry run
/// returns at once. Returns the write error, if any — the caller
/// aborts the suspend on `Err`.
pub fn execute_suspend(target: &SuspendTarget) -> Result<(), String> {
    match target {
        SuspendTarget::DryRun => {
            diag!("power: suspend dry-run (nested mode): no sysfs write");
            Ok(())
        }
        SuspendTarget::Sysfs(path) => std::fs::write(path, b"mem")
            .map_err(|err| format!("suspend: cannot write {}: {err}", path.display())),
    }
}

/// The `power-state` reply body.
#[derive(Debug, Serialize)]
pub struct PowerStateJson {
    pub lid_closed: bool,
    pub lid_policy: LidPolicy,
    pub phase: String,
    pub suspend_count: u32,
    pub resume_count: u32,
    pub dpms_on: bool,
    pub has_external: bool,
    pub internal_panel_off: bool,
    /// logind transport connected (see `logind.rs`).
    pub logind_connected: bool,
    /// A logind sleep delay inhibitor is currently held.
    pub logind_inhibitor_held: bool,
    /// A resume re-modeset is armed and not yet applied.
    pub resume_modeset_pending: bool,
}

/// Build the `power-state` reply body from the state.
pub fn power_json(state: &GenesisState) -> PowerStateJson {
    PowerStateJson {
        lid_closed: state.power.lid_closed,
        lid_policy: state.power.lid_policy,
        phase: state.power.phase.name().to_string(),
        suspend_count: state.power.suspend_count,
        resume_count: state.power.resume_count,
        dpms_on: !state.dpms_off,
        has_external: state.has_external_output(),
        internal_panel_off: state.power.internal_panel_off,
        logind_connected: state.logind.connected,
        logind_inhibitor_held: state.logind.inhibitor_held,
        resume_modeset_pending: state.power.resume_modeset_pending,
    }
}

/// Bridge event: the lid changed state.
pub fn lid_changed_event(closed: bool) -> String {
    serde_json::json!({
        "v": 1,
        "event": "lid-changed",
        "closed": closed,
    })
    .to_string()
}

/// Bridge event: a suspend was requested (the Shell acts during
/// the lock grace — pause media, save state).
pub fn suspending_event(reason: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "suspending",
        "reason": reason,
    })
    .to_string()
}

/// Bridge event: the machine resumed (the sysfs write returned).
pub fn resumed_event() -> String {
    serde_json::json!({
        "v": 1,
        "event": "resumed",
    })
    .to_string()
}

/// Bridge event: a suspend was requested and then cancelled (lid
/// opened during the lock grace).
pub fn suspend_cancelled_event(reason: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "suspend-cancelled",
        "reason": reason,
    })
    .to_string()
}

/// Bridge event: the sysfs write failed and the suspend was
/// aborted (displays back on, phase awake).
pub fn suspend_failed_event(error: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "suspend-failed",
        "error": error,
    })
    .to_string()
}

impl GenesisState {
    /// Whether an external display is currently enabled: any
    /// enabled output whose connector is not the internal panel.
    /// The test-only `simulated_external` override wins when set.
    /// In nested mode `output_display` is empty, so this is false.
    pub fn has_external_output(&self) -> bool {
        if let Some(external) = self.power.simulated_external {
            return external;
        }
        self.outputs.iter().any(|output| {
            self.output_enabled(output)
                && self
                    .output_display
                    .get(&output.name())
                    .map(|display| !is_internal_panel(&display.connector))
                    .unwrap_or(false)
        })
    }

    /// Whether the given output's panel should be on: false while
    /// the global DPMS-off (suspend) is set, false while this
    /// output's own idle-off / explicit off policy holds it off
    /// (C18 — see `idle.rs`), and false for the internal panel
    /// while a clamshell lid-close holds it off. The backends'
    /// DPMS apply loops consult this per output, so an idle wake
    /// or a resume never re-powers a closed panel, and a
    /// protocol-disabled output stays off (the existing
    /// `output_enabled` filter is unchanged).
    pub fn dpms_on_for(&self, output: &Output) -> bool {
        if self.dpms_off {
            return false;
        }
        // C18: this output's own idle-off (or an explicit
        // `dpms-set` off) holds only this output off.
        if self
            .output_idle
            .get(&output.name())
            .map(|state| state.off)
            .unwrap_or(false)
        {
            return false;
        }
        let internal = self
            .output_display
            .get(&output.name())
            .map(|display| is_internal_panel(&display.connector))
            .unwrap_or(false);
        !(internal && self.power.internal_panel_off)
    }

    /// A lid switch toggle arrived (libinput arm, or the
    /// `lid-simulate` test op). Duplicate states are a no-op.
    pub fn on_lid_switch(&mut self, closed: bool) {
        if self.power.lid_closed == closed {
            diag!("lid unchanged (closed={closed})");
            return;
        }
        self.power.lid_closed = closed;
        self.pending_bridge_events.push(lid_changed_event(closed));
        marker!("LID {}", if closed { "CLOSED" } else { "OPENED" });
        if closed {
            match lid_close_action(self.power.lid_policy, self.has_external_output()) {
                LidAction::Suspend => self.request_suspend("lid-closed"),
                LidAction::ClamshellOff => {
                    self.power.internal_panel_off = true;
                    self.power.dpms_dirty = true;
                    diag!("lid closed (clamshell): internal panel off, staying awake");
                }
            }
            return;
        }
        // Opened.
        if self.power.cancel_suspend() {
            // The lid opened during the lock grace: the suspend is
            // off. The `suspending` event already went out, so the
            // Shell learns it was cancelled.
            self.dpms_off = false;
            self.wants_dpms = Some(true);
            self.pending_bridge_events
                .push(suspend_cancelled_event("lid-opened"));
            marker!("SUSPEND CANCELLED reason=lid-opened");
        }
        if self.power.internal_panel_off {
            self.power.internal_panel_off = false;
            self.power.dpms_dirty = true;
        }
        // C18: a lid open is a system wake — every output powers
        // on, not just the one under the pointer.
        self.note_input_activity_all();
    }

    /// Request a suspend (bridge `power-suspend` op, or a lid
    /// close). Arms the lock grace, queues `lock-requested` (the
    /// Shell locks — Genesis cannot lock itself) and `suspending`,
    /// and powers the displays off now. Idempotent: a repeat
    /// request while one is pending changes nothing.
    pub fn request_suspend(&mut self, reason: &str) {
        if !self.power.request_suspend(reason, Instant::now()) {
            diag!("suspend requested while already pending: ignoring");
            return;
        }
        self.queue_lock_requested_event();
        self.pending_bridge_events.push(suspending_event(reason));
        marker!("SUSPENDING reason={reason}");
        self.dpms_off = true;
        self.wants_dpms = Some(false);
    }

    /// The per-round power poll, for the backends' run callbacks
    /// (same position as `poll_idle_outputs` / `poll_slow_keys`).
    pub fn poll_power(&mut self) -> PowerAction {
        self.power.poll(self.is_locked(), Instant::now())
    }

    /// The lock-grace deadline, when a suspend is pending — what
    /// the standalone backend arms its one-shot timer on.
    pub fn power_deadline(&self) -> Option<Instant> {
        self.power.deadline()
    }

    /// Mark the suspend as happening (the backend calls this just
    /// before the sysfs write).
    pub fn begin_suspend(&mut self, reason: &str) {
        self.power.begin_suspend(reason);
        marker!("SUSPENDED reason={reason}");
    }

    /// Post-resume (the backend calls this after the sysfs write
    /// returns): counts the resume, powers the displays back on
    /// (per-output — the internal panel stays off while the lid is
    /// closed), resets the idle clock, emits `resumed`, and
    /// re-requests a lock when still unlocked.
    pub fn finish_resume(&mut self) {
        self.power.finish_resume();
        // Panel state after a real resume is not trusted: arm the
        // re-modeset the DRM backend applies next round.
        self.power.resume_modeset_pending = true;
        self.dpms_off = false;
        self.wants_dpms = Some(true);
        // C18: a resume is a system wake — every output powers on.
        self.note_input_activity_all();
        marker!(
            "RESUMED after {} suspend{}",
            self.power.suspend_count,
            if self.power.suspend_count == 1 {
                ""
            } else {
                "s"
            }
        );
        self.pending_bridge_events.push(resumed_event());
        if !self.is_locked() {
            self.queue_lock_requested_event();
        }
    }

    /// Suspend aborted (the sysfs write failed): back to awake
    /// with the displays on.
    pub fn abort_suspend(&mut self, error: &str) {
        self.power.abort_suspend();
        self.dpms_off = false;
        self.wants_dpms = Some(true);
        marker!("SUSPEND FAILED error={error}");
        self.pending_bridge_events.push(suspend_failed_event(error));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn past_deadline() -> Instant {
        Instant::now() - Duration::from_secs(10)
    }

    #[test]
    fn default_policy_is_clamshell() {
        // Kevon's decision (2026-12-05): clamshell is the shipped
        // default — stay awake on an external display, sleep
        // otherwise. Sleep is still selectable via the bridge op,
        // and is still what a clamshell lid close falls back to
        // with no external display (see the decision table).
        assert_eq!(PowerState::default().lid_policy, LidPolicy::Clamshell);
    }

    #[test]
    fn lid_close_decision_table() {
        // Sleep always suspends, external or not.
        assert_eq!(lid_close_action(LidPolicy::Sleep, true), LidAction::Suspend);
        assert_eq!(
            lid_close_action(LidPolicy::Sleep, false),
            LidAction::Suspend
        );
        // Clamshell with an external display stays awake.
        assert_eq!(
            lid_close_action(LidPolicy::Clamshell, true),
            LidAction::ClamshellOff
        );
        // Clamshell with no external display falls back to sleep.
        assert_eq!(
            lid_close_action(LidPolicy::Clamshell, false),
            LidAction::Suspend
        );
    }

    #[test]
    fn internal_panel_detection() {
        assert!(is_internal_panel("eDP-1"));
        assert!(is_internal_panel("eDP-2"));
        assert!(is_internal_panel("LVDS-1"));
        assert!(!is_internal_panel("HDMI-A-1"));
        assert!(!is_internal_panel("DP-1"));
        assert!(!is_internal_panel("DP-2"));
        assert!(!is_internal_panel("DVI-D-1"));
        // Unknown connectors count as external (safe direction).
        assert!(!is_internal_panel("Virtual-1"));
        assert!(!is_internal_panel(""));
    }

    #[test]
    fn lid_policy_parses() {
        assert_eq!(LidPolicy::parse("sleep"), Some(LidPolicy::Sleep));
        assert_eq!(LidPolicy::parse("clamshell"), Some(LidPolicy::Clamshell));
        assert_eq!(LidPolicy::parse("off"), None);
        assert_eq!(LidPolicy::parse(""), None);
    }

    #[test]
    fn request_suspend_is_idempotent() {
        let mut power = PowerState::default();
        assert!(power.request_suspend("lid-closed", Instant::now()));
        // A second request while pending changes nothing.
        assert!(!power.request_suspend("menu", Instant::now()));
        assert!(matches!(power.phase, SuspendPhase::PreSuspend { .. }));
    }

    #[test]
    fn poll_suspends_only_when_locked_or_past_deadline() {
        let mut power = PowerState::default();
        power.request_suspend("menu", Instant::now());
        // Not locked, deadline in the future: no action yet.
        assert_eq!(power.poll(false, Instant::now()), PowerAction::None);
        // Locked before the deadline: suspend now.
        assert_eq!(
            power.poll(true, Instant::now()),
            PowerAction::SuspendNow {
                reason: "menu".to_string(),
            }
        );
        // Not locked, deadline passed: suspend now.
        let mut power = PowerState {
            phase: SuspendPhase::PreSuspend {
                deadline: past_deadline(),
                reason: "menu".to_string(),
            },
            ..Default::default()
        };
        assert_eq!(
            power.poll(false, Instant::now()),
            PowerAction::SuspendNow {
                reason: "menu".to_string(),
            }
        );
    }

    #[test]
    fn cancel_suspend_only_when_pending() {
        let mut power = PowerState::default();
        assert!(!power.cancel_suspend());
        power.request_suspend("lid-closed", Instant::now());
        assert!(power.cancel_suspend());
        assert_eq!(power.phase, SuspendPhase::Awake);
        assert!(!power.cancel_suspend());
    }

    #[test]
    fn begin_and_finish_resume_count() {
        let mut power = PowerState::default();
        power.request_suspend("menu", Instant::now());
        power.begin_suspend("menu");
        assert_eq!(power.suspend_count, 1);
        assert!(matches!(power.phase, SuspendPhase::Suspended { .. }));
        power.finish_resume();
        assert_eq!(power.resume_count, 1);
        assert_eq!(power.phase, SuspendPhase::Awake);
    }

    #[test]
    fn abort_suspend_returns_to_awake() {
        let mut power = PowerState::default();
        power.request_suspend("menu", Instant::now());
        power.begin_suspend("menu");
        power.abort_suspend();
        assert_eq!(power.phase, SuspendPhase::Awake);
        assert_eq!(power.suspend_count, 1);
        assert_eq!(power.resume_count, 0);
    }

    #[test]
    fn dpms_dirty_is_taken_once() {
        let mut power = PowerState {
            dpms_dirty: true,
            ..Default::default()
        };
        assert_eq!(power.poll(false, Instant::now()), PowerAction::DpmsApply);
        assert_eq!(power.poll(false, Instant::now()), PowerAction::None);
    }

    #[test]
    fn executor_writes_mem_to_the_override_path() {
        let dir =
            std::env::temp_dir().join(format!("genesis-c15-suspend-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state");
        let target = SuspendTarget::Sysfs(path.clone());
        assert!(execute_suspend(&target).is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), b"mem");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn executor_reports_an_unwritable_path() {
        let target = SuspendTarget::Sysfs(PathBuf::from("/nonexistent-dir-xyz/state"));
        assert!(execute_suspend(&target).is_err());
    }

    #[test]
    fn dry_run_writes_nothing() {
        assert!(execute_suspend(&SuspendTarget::DryRun).is_ok());
    }

    #[test]
    fn suspend_target_resolution() {
        // No override: standalone → the real sysfs path, nested →
        // dry run. (The test process has no override set — the
        // check script sets it only for the compositor.)
        std::env::remove_var(SUSPEND_STATE_PATH_ENV);
        assert_eq!(
            suspend_target(true),
            SuspendTarget::Sysfs(PathBuf::from(SUSPEND_STATE_PATH_DEFAULT))
        );
        assert_eq!(suspend_target(false), SuspendTarget::DryRun);
        std::env::set_var(SUSPEND_STATE_PATH_ENV, "/tmp/c15-test-state");
        assert_eq!(
            suspend_target(false),
            SuspendTarget::Sysfs(PathBuf::from("/tmp/c15-test-state"))
        );
        std::env::remove_var(SUSPEND_STATE_PATH_ENV);
    }
}
