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
//! Three triggers feed the same machine: the lid (above), the
//! power / sleep keys (`input.rs` — a short press sleeps, the keys
//! are consumed and never reach clients), and the **idle-suspend
//! policy**: after a long stretch with no input and no idle
//! inhibitor, the machine suspends on its own. Idle suspend is the
//! final stage of the idle ladder — per-output DPMS-off (5 min
//! default, `idle.rs`) and the shell-side lock happen first; this
//! only stops a locked, dark machine from staying awake forever.
//! Its threshold depends on AC vs battery (15 min on battery,
//! 30 min on AC by default, `0` = never), settable via the
//! `power-policy-set` bridge op, which also carries the lid action
//! (`"suspend"` / `"lock"` / `"ignore"` — what a lid close does
//! before the clamshell policy above applies).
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

/// Default idle-suspend threshold on battery, in seconds (15 min).
/// `0` means never idle-suspend.
pub const IDLE_SUSPEND_BATTERY_SECS_DEFAULT: u64 = 900;

/// Default idle-suspend threshold on AC power, in seconds
/// (30 min). Longer than battery: a plugged-in machine is usually
/// a desktop or a docked laptop someone may come back to.
/// `0` means never idle-suspend.
pub const IDLE_SUSPEND_AC_SECS_DEFAULT: u64 = 1800;

/// Env vars overriding the startup idle-suspend thresholds, in
/// seconds (`0` = never; invalid / over the cap = the default).
/// Same shape as `SEVYN_IDLE_TIMEOUT_SECS` (see `idle.rs`); the
/// runtime value is set via the `power-policy-set` bridge op.
pub const IDLE_SUSPEND_BATTERY_ENV: &str = "SEVYN_IDLE_SUSPEND_BATTERY_SECS";
pub const IDLE_SUSPEND_AC_ENV: &str = "SEVYN_IDLE_SUSPEND_AC_SECS";

/// Where AC state is read from: one directory per power supply,
/// each with `type` (`Mains` / `USB` / `Battery` / …) and, for
/// supplies that can be online, `online` (`1` / `0`).
pub const POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";

/// How often the AC state is re-scanned. The scan is a handful of
/// small sysfs reads, but `poll_power` runs every backend round —
/// unplug detection within half a minute is plenty for a threshold
/// measured in minutes.
pub const AC_RESCAN_INTERVAL: Duration = Duration::from_secs(30);

/// Read a startup idle-suspend threshold from the environment.
/// `0` means never; invalid / absent / over the cap (one day, the
/// `idle.rs` cap) = the default.
pub fn idle_suspend_secs_from_env(var: &str, default: u64) -> u64 {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&secs| secs <= crate::idle::MAX_IDLE_TIMEOUT_SECS)
        .unwrap_or(default)
}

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

/// What a lid close does, as set by the user (the `lid_action`
/// field of `power-policy-set`). This sits **above** `LidPolicy`:
/// `Suspend` is the historical behavior — the clamshell policy
/// decides (stay awake on an external display, sleep otherwise);
/// `Lock` only requests a lock and never suspends; `Ignore` does
/// nothing at all (the `lid-changed` event still goes out, so the
/// Shell can react itself). The default is `Suspend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LidActionSetting {
    Suspend,
    Lock,
    Ignore,
}

impl LidActionSetting {
    /// Parse a `power-policy-set` `lid_action` value.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "suspend" => Some(LidActionSetting::Suspend),
            "lock" => Some(LidActionSetting::Lock),
            "ignore" => Some(LidActionSetting::Ignore),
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

/// Whether the machine is on AC power, from the power-supply
/// entries `(type, online)` (pure — unit-tested; `online` is the
/// trimmed `online` file, `None` when the supply has none):
///
/// * any `Mains` / `USB` supply with `online == "1"` → AC;
/// * supplies exist but none is online (a battery, an unplugged
///   mains adapter) → battery;
/// * no supplies at all → AC. A desktop (or a VM, or a sandbox)
///   reports no power supplies; treating it as battery would pick
///   the shorter threshold on exactly the machines that never run
///   out of power, so unknown means the longer, desktop-safe
///   timeout.
pub fn ac_online_from_supplies(supplies: &[(&str, Option<&str>)]) -> bool {
    let any_online = supplies
        .iter()
        .any(|(kind, online)| matches!(*kind, "Mains" | "USB") && *online == Some("1"));
    any_online || supplies.is_empty()
}

/// Scan a power-supply directory (normally
/// `/sys/class/power_supply`) and decide AC vs battery. An
/// unreadable directory means no supplies could be seen, which
/// `ac_online_from_supplies` reads as AC (desktop-safe). Entries
/// whose `type` cannot be read are skipped; a supply with no
/// readable `online` counts as present but not online.
pub fn scan_ac_online(dir: &std::path::Path) -> bool {
    let mut owned: Vec<(String, Option<String>)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = std::fs::read_to_string(path.join("type")) else {
                continue;
            };
            let online = std::fs::read_to_string(path.join("online"))
                .ok()
                .map(|text| text.trim().to_string());
            owned.push((kind.trim().to_string(), online));
        }
    }
    let supplies: Vec<(&str, Option<&str>)> = owned
        .iter()
        .map(|(kind, online)| (kind.as_str(), online.as_deref()))
        .collect();
    ac_online_from_supplies(&supplies)
}

/// The idle-suspend decision (pure — unit-tested): suspend when
/// the machine is awake, nothing inhibits idle (a video player
/// holding an idle inhibitor must never be suspended under), the
/// threshold for the current power source is non-zero (`0` =
/// never), and global idle time has reached it. DPMS-off and the
/// shell-side lock are earlier stages of the same ladder (see the
/// module docs); by the time this fires the screen is already
/// dark and the session already locked, so the suspend's lock
/// grace normally completes instantly.
pub fn should_idle_suspend(
    awake: bool,
    inhibited: bool,
    idle: Duration,
    threshold_secs: u64,
) -> bool {
    awake && !inhibited && threshold_secs > 0 && idle >= Duration::from_secs(threshold_secs)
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
    /// Idle-suspend threshold on battery, in seconds (`0` =
    /// never). Startup value from
    /// `SEVYN_IDLE_SUSPEND_BATTERY_SECS`, runtime value from the
    /// `power-policy-set` bridge op.
    pub idle_suspend_battery_secs: u64,
    /// Idle-suspend threshold on AC power, in seconds (`0` =
    /// never). Startup value from `SEVYN_IDLE_SUSPEND_AC_SECS`,
    /// runtime value from the `power-policy-set` bridge op.
    pub idle_suspend_ac_secs: u64,
    /// What a lid close does (default `Suspend` — the clamshell
    /// policy decides). Set via `power-policy-set`.
    pub lid_action: LidActionSetting,
    /// Cached AC state (see `scan_ac_online`); starts as AC (the
    /// desktop-safe reading) and is refreshed by `poll_power` at
    /// most every `AC_RESCAN_INTERVAL`.
    pub on_ac: bool,
    /// When `on_ac` was last scanned (`None` = never; the first
    /// poll scans).
    pub last_ac_check: Option<Instant>,
    /// The power key is currently held. Repeat presses while held
    /// are ignored, so holding the key through a suspend/resume
    /// cycle cannot immediately re-suspend the machine.
    pub power_key_held: bool,
    /// The sleep key is currently held (same rule as
    /// `power_key_held`).
    pub sleep_key_held: bool,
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
            idle_suspend_battery_secs: idle_suspend_secs_from_env(
                IDLE_SUSPEND_BATTERY_ENV,
                IDLE_SUSPEND_BATTERY_SECS_DEFAULT,
            ),
            idle_suspend_ac_secs: idle_suspend_secs_from_env(
                IDLE_SUSPEND_AC_ENV,
                IDLE_SUSPEND_AC_SECS_DEFAULT,
            ),
            lid_action: LidActionSetting::Suspend,
            on_ac: true,
            last_ac_check: None,
            power_key_held: false,
            sleep_key_held: false,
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

    /// The idle-suspend threshold for the cached power source, in
    /// seconds (`0` = never).
    pub fn idle_suspend_threshold_secs(&self) -> u64 {
        if self.on_ac {
            self.idle_suspend_ac_secs
        } else {
            self.idle_suspend_battery_secs
        }
    }

    /// Refresh the cached AC state when the last scan is stale
    /// (or never happened). Called from `poll_power`; the scan
    /// itself is `scan_ac_online` over `POWER_SUPPLY_DIR`.
    pub fn refresh_ac(&mut self, now: Instant) {
        let stale = self
            .last_ac_check
            .map(|last| now.duration_since(last) >= AC_RESCAN_INTERVAL)
            .unwrap_or(true);
        if stale {
            self.on_ac = scan_ac_online(std::path::Path::new(POWER_SUPPLY_DIR));
            self.last_ac_check = Some(now);
        }
    }

    /// A power / sleep key edge arrived. Returns true exactly
    /// once per physical press — the first press, never a repeat
    /// while held and never the release — which is when the
    /// caller requests the suspend. The key is consumed either
    /// way (see `input.rs`).
    pub fn suspend_key_edge(&mut self, sleep: bool, pressed: bool) -> bool {
        let held = if sleep {
            &mut self.sleep_key_held
        } else {
            &mut self.power_key_held
        };
        if pressed {
            if *held {
                return false;
            }
            *held = true;
            true
        } else {
            *held = false;
            false
        }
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
    /// Idle-suspend threshold on battery, in seconds (`0` =
    /// never) — the `power-policy-set` value in effect.
    pub idle_suspend_battery_secs: u64,
    /// Idle-suspend threshold on AC power, in seconds (`0` =
    /// never) — the `power-policy-set` value in effect.
    pub idle_suspend_ac_secs: u64,
    /// What a lid close does (`"suspend"` / `"lock"` /
    /// `"ignore"`) — the `power-policy-set` value in effect.
    pub lid_action: LidActionSetting,
    /// The cached AC state the idle-suspend threshold is chosen
    /// by (refreshed at most every `AC_RESCAN_INTERVAL`).
    pub on_ac: bool,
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
        idle_suspend_battery_secs: state.power.idle_suspend_battery_secs,
        idle_suspend_ac_secs: state.power.idle_suspend_ac_secs,
        lid_action: state.power.lid_action,
        on_ac: state.power.on_ac,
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
            // The user's lid action sits above the clamshell
            // policy: `lock` / `ignore` never reach it.
            match self.power.lid_action {
                LidActionSetting::Suspend => {
                    match lid_close_action(self.power.lid_policy, self.has_external_output()) {
                        LidAction::Suspend => self.request_suspend("lid-closed"),
                        LidAction::ClamshellOff => {
                            self.power.internal_panel_off = true;
                            self.power.dpms_dirty = true;
                            diag!("lid closed (clamshell): internal panel off, staying awake");
                        }
                    }
                }
                LidActionSetting::Lock => {
                    // Lock only: the Shell locks, the machine
                    // stays awake (idle suspend may still take it
                    // later — that is the policy working, not the
                    // lid).
                    self.queue_lock_requested_event();
                    marker!("LID CLOSED action=lock");
                }
                LidActionSetting::Ignore => {
                    // Nothing beyond the `lid-changed` event
                    // already queued above.
                    marker!("LID CLOSED action=ignore");
                }
            }
            return;
        }
        // Opened. Only a lid-initiated suspend is cancelled by the
        // lid opening — a power-key / idle / menu suspend pending
        // in its lock grace is not the lid's to cancel.
        let lid_suspend_pending = matches!(
            &self.power.phase,
            SuspendPhase::PreSuspend { reason, .. } if reason == "lid-closed"
        );
        if lid_suspend_pending && self.power.cancel_suspend() {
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

    /// Apply a `power-policy-set` update: only the provided
    /// fields change. The bridge validates before calling (values
    /// over the cap or an unknown lid action are malformed and
    /// nothing changes), so this only assigns and markers.
    pub fn apply_power_policy(
        &mut self,
        idle_suspend_battery_secs: Option<u64>,
        idle_suspend_ac_secs: Option<u64>,
        lid_action: Option<LidActionSetting>,
    ) {
        if let Some(secs) = idle_suspend_battery_secs {
            self.power.idle_suspend_battery_secs = secs;
        }
        if let Some(secs) = idle_suspend_ac_secs {
            self.power.idle_suspend_ac_secs = secs;
        }
        if let Some(action) = lid_action {
            self.power.lid_action = action;
        }
        marker!(
            "POWER POLICY idle_suspend_battery_secs={} idle_suspend_ac_secs={} lid_action={:?}",
            self.power.idle_suspend_battery_secs,
            self.power.idle_suspend_ac_secs,
            self.power.lid_action,
        );
    }

    /// The per-round power poll, for the backends' run callbacks
    /// (same position as `poll_idle_outputs` / `poll_slow_keys`).
    /// The idle-suspend policy is evaluated here, before the
    /// machine poll, so a threshold crossed this round arms the
    /// lock grace in the same round: global idle time (no input
    /// on any output) against the AC/battery threshold, held off
    /// entirely by an idle inhibitor. This is the final stage of
    /// the idle ladder — DPMS-off (5 min default) and the
    /// shell-side lock happen first (see the module docs).
    pub fn poll_power(&mut self) -> PowerAction {
        let now = Instant::now();
        if matches!(self.power.phase, SuspendPhase::Awake) {
            self.power.refresh_ac(now);
            let threshold = self.power.idle_suspend_threshold_secs();
            if should_idle_suspend(true, self.idle_inhibited(), self.global_idle(), threshold) {
                diag!(
                    "idle suspend: {}s idle >= {threshold}s threshold (on_ac={})",
                    self.global_idle().as_secs(),
                    self.power.on_ac,
                );
                self.request_suspend("idle");
            }
        }
        self.power.poll(self.is_locked(), now)
    }

    /// The next instant the standalone backend must wake for
    /// power: the lock-grace deadline when a suspend is pending,
    /// else the idle-suspend deadline (last activity + the
    /// current threshold) when one is armed — what the standalone
    /// backend arms its one-shot timer on, so a quiet machine
    /// still reaches idle suspend with no input or client event
    /// to wake the loop. An idle deadline already past reports
    /// `None`: `poll_power` ran first this round and either armed
    /// the grace (the grace deadline wins above) or an inhibitor
    /// is holding suspend off, and arming a past deadline would
    /// spin the loop re-firing the timer. The inhibitor release
    /// is itself an event that wakes the loop and re-arms.
    pub fn power_deadline(&self) -> Option<Instant> {
        if let Some(deadline) = self.power.deadline() {
            return Some(deadline);
        }
        if !matches!(self.power.phase, SuspendPhase::Awake) || !self.idle_inhibitors.is_empty() {
            return None;
        }
        let threshold = self.power.idle_suspend_threshold_secs();
        if threshold == 0 {
            return None;
        }
        let deadline = self.last_activity + Duration::from_secs(threshold);
        (deadline > Instant::now()).then_some(deadline)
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
    fn lid_action_setting_parses() {
        assert_eq!(
            LidActionSetting::parse("suspend"),
            Some(LidActionSetting::Suspend)
        );
        assert_eq!(
            LidActionSetting::parse("lock"),
            Some(LidActionSetting::Lock)
        );
        assert_eq!(
            LidActionSetting::parse("ignore"),
            Some(LidActionSetting::Ignore)
        );
        assert_eq!(LidActionSetting::parse("clamshell"), None);
        assert_eq!(LidActionSetting::parse(""), None);
        // The shipped default is the historical behavior.
        assert_eq!(PowerState::default().lid_action, LidActionSetting::Suspend);
    }

    #[test]
    fn ac_detection_from_supplies() {
        // Mains online: AC, whatever the battery says.
        assert!(ac_online_from_supplies(&[
            ("Mains", Some("1")),
            ("Battery", None),
        ]));
        // USB-C power delivery online counts as AC.
        assert!(ac_online_from_supplies(&[
            ("USB", Some("1")),
            ("Battery", None),
        ]));
        // Mains present but unplugged, battery present: battery.
        assert!(!ac_online_from_supplies(&[
            ("Mains", Some("0")),
            ("Battery", None),
        ]));
        // Battery only: battery.
        assert!(!ac_online_from_supplies(&[("Battery", None)]));
        // No supplies at all (desktop / VM): AC — the longer,
        // desktop-safe threshold.
        assert!(ac_online_from_supplies(&[]));
        // A supply with no readable `online` is not online.
        assert!(!ac_online_from_supplies(&[("Mains", None)]));
        // One online supply among offline ones wins.
        assert!(ac_online_from_supplies(&[
            ("Mains", Some("0")),
            ("USB", Some("1")),
        ]));
    }

    #[test]
    fn ac_scan_reads_a_supply_directory() {
        let dir =
            std::env::temp_dir().join(format!("genesis-power-supply-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Missing directory: unreadable = no supplies = AC.
        assert!(scan_ac_online(&dir));
        std::fs::create_dir_all(dir.join("AC")).unwrap();
        std::fs::create_dir_all(dir.join("BAT0")).unwrap();
        std::fs::write(dir.join("AC/type"), "Mains\n").unwrap();
        std::fs::write(dir.join("AC/online"), "0\n").unwrap();
        std::fs::write(dir.join("BAT0/type"), "Battery\n").unwrap();
        assert!(!scan_ac_online(&dir));
        std::fs::write(dir.join("AC/online"), "1\n").unwrap();
        assert!(scan_ac_online(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn idle_suspend_decision_table() {
        let idle = Duration::from_secs(900);
        // Awake, uninhibited, threshold reached: suspend.
        assert!(should_idle_suspend(true, false, idle, 900));
        assert!(should_idle_suspend(true, false, idle, 60));
        // Not yet at the threshold.
        assert!(!should_idle_suspend(
            true,
            false,
            Duration::from_secs(899),
            900
        ));
        // An inhibitor (video playback) holds it off.
        assert!(!should_idle_suspend(true, true, idle, 900));
        // Already suspending / suspended: never re-request.
        assert!(!should_idle_suspend(false, false, idle, 900));
        // 0 = never, however long the idle.
        assert!(!should_idle_suspend(
            true,
            false,
            Duration::from_secs(86_400),
            0
        ));
    }

    #[test]
    fn idle_suspend_threshold_follows_power_source() {
        let mut power = PowerState {
            idle_suspend_battery_secs: 900,
            idle_suspend_ac_secs: 1800,
            ..Default::default()
        };
        power.on_ac = true;
        assert_eq!(power.idle_suspend_threshold_secs(), 1800);
        power.on_ac = false;
        assert_eq!(power.idle_suspend_threshold_secs(), 900);
    }

    #[test]
    fn suspend_key_edge_fires_once_per_press() {
        let mut power = PowerState::default();
        // First press fires; repeats while held and the release
        // do not.
        assert!(power.suspend_key_edge(false, true));
        assert!(!power.suspend_key_edge(false, true));
        assert!(!power.suspend_key_edge(false, true));
        assert!(!power.suspend_key_edge(false, false));
        // A fresh press after release fires again.
        assert!(power.suspend_key_edge(false, true));
        assert!(!power.suspend_key_edge(false, false));
        // The sleep key tracks independently of the power key.
        assert!(power.suspend_key_edge(true, true));
        assert!(!power.suspend_key_edge(true, true));
        assert!(!power.suspend_key_edge(true, false));
        assert!(power.suspend_key_edge(true, true));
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
