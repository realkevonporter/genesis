// SPDX-License-Identifier: GPL-3.0-or-later
//! Idle policy + DPMS (Stage 3, per-output since C18).
//!
//! Two halves, deliberately separate:
//!
//! * **Client idle notifications** (`ext-idle-notify-v1`) are
//!   Smithay's [`IdleNotifierState`]: a client asks for a notification
//!   with its own timeout and gets `idled` / `resumed` events. The
//!   compositor only has to feed it activity — every input event calls
//!   [`GenesisState::note_input_activity`], which forwards to
//!   [`IdleNotifierState::notify_activity`]. The notifier's timers run
//!   on a dedicated calloop loop owned by the state (see
//!   [`GenesisState::pump_idle_timers`]): Smithay's notifier needs a
//!   `LoopHandle<'static, GenesisState>`, and the backends' loops are
//!   `EventLoop<StandaloneLoop>` (standalone) or no calloop loop at
//!   all (nested), so neither can supply one. The dedicated loop holds
//!   only the notifier's timers and is pumped with a zero timeout on
//!   every backend iteration — no extra thread, no extra wakeups
//!   beyond the timers themselves.
//! * **DPMS** is the compositor's own policy, not the clients'.
//!   Since C18 it is **per output**: each output has its own idle
//!   clock (`OutputIdle::last_activity`), its own timeout (its own
//!   value, or the global `GenesisState::idle_timeout`), and its own
//!   off flag — so an idle laptop with HDMI attached powers only
//!   the outputs that have actually been idle, and input wakes only
//!   the output it happened on. Activity is attributed by the
//!   input choke points in `input.rs` (pointer motion/button/axis
//!   → the output under the pointer; keys → the focused surface's
//!   output; touch/tablet → the output under the event; anything
//!   without a location → all outputs). A client's notification
//!   timeout does not drive DPMS — a video player asking for a 10 s
//!   idle notification does not power the panel off at 10 s.
//!
//! The global timeout is configurable (C18): the env var
//! `SEVYN_IDLE_TIMEOUT_SECS` at startup, the `idle-timeout`
//! bridge op at runtime (global, or per output with `"output"`).
//! The Settings UI (a SevynOS follow-up) writes it through that
//! op; the compositor holds the value only for the session.
//!
//! An explicit per-output policy (`dpms-set`) overrides idle for
//! that output: `on=false` holds it off (input does not wake it),
//! `on=true` holds it on (idle does not turn it off), and `auto`
//! clears the policy back to idle-driven. The policy is what makes
//! "power only the chosen output" a user action, not just a timer.
//!
//! [`GenesisState::poll_idle_outputs`] is the backend-facing half:
//! the backends call it once per iteration and apply the returned
//! transitions through `DrmOutput::set_dpms` (standalone, via
//! `apply_dpms`) or log them as a no-op (nested). Each transition
//! is reported exactly once; the backend owns the hardware call
//! and its errors. The old global `poll_idle` is gone — the global
//! `dpms_off` / `wants_dpms` fields remain only for the suspend
//! path (`power.rs`), which powers everything off at once.
//!
//! Idle-inhibit (`zwp_idle_inhibit_manager_v1`) holds the display on:
//! [`IdleInhibitHandler::inhibit`] records the inhibiting surface and
//! wakes the display if it is already off; `uninhibit` drops it. The
//! inhibitor list is pruned of dead surfaces on every poll, so a
//! client that disconnects without destroying its inhibitor cannot
//! hold the display on forever — Smithay only calls `uninhibit` on
//! an explicit `Destroy` request, so the prune is the safety net.
//! An inhibitor holds ALL outputs on (it is seat-global, like the
//! notifier) — per-output inhibit is not a protocol concept. It
//! also holds off **idle suspend** (the final stage of the idle
//! ladder, in `power.rs`): DPMS-off here and the shell-side lock
//! happen first, and only a machine idle far longer than either,
//! with nothing inhibiting, suspends itself.

use std::time::{Duration, Instant};

use serde::Serialize;
use smithay::reexports::wayland_server::Resource;
use smithay::{reexports::wayland_server::protocol::wl_surface::WlSurface, utils::IsAlive};

use crate::{marker, server::GenesisState};

/// No input for this long, with nothing inhibiting idle, powers the
/// display off (standalone) — the `swayidle`-style default, 5 minutes.
/// The default; the live value is `GenesisState::idle_timeout`.
pub const IDLE_DPMS_TIMEOUT: Duration = Duration::from_secs(300);

/// Env var overriding the startup idle timeout, in seconds.
/// `0` means never power off for idle. Invalid / absent = the
/// default (300s). Never set by init or by the image.
pub const IDLE_TIMEOUT_ENV: &str = "SEVYN_IDLE_TIMEOUT_SECS";

/// The largest idle timeout the bridge op accepts, in seconds
/// (one day). Larger values are refused as malformed.
pub const MAX_IDLE_TIMEOUT_SECS: u64 = 86_400;

/// One output's idle state (C18): its own clock, its own timeout,
/// its own off flag, and an explicit DPMS policy from `dpms-set`.
#[derive(Debug, Clone)]
pub struct OutputIdle {
    /// Last input activity attributed to this output.
    pub last_activity: Instant,
    /// This output's timeout (`None` = the global timeout).
    pub timeout: Option<Duration>,
    /// True while this output is powered off for idle (or by an
    /// explicit `dpms-set` off).
    pub off: bool,
    /// An explicit DPMS policy from `dpms-set`: `Some(false)`
    /// holds the output off, `Some(true)` holds it on, `None`
    /// means idle-driven.
    pub explicit: Option<bool>,
}

impl OutputIdle {
    fn new(now: Instant) -> Self {
        Self {
            last_activity: now,
            timeout: None,
            off: false,
            explicit: None,
        }
    }

    /// This output's timeout: its own value, else the global one.
    fn timeout(&self, global: Duration) -> Duration {
        self.timeout.unwrap_or(global)
    }
}

/// One output in an `idle-state` / `dpms-state` reply (C18).
#[derive(Debug, Serialize)]
pub struct OutputIdleJson {
    pub name: String,
    pub timeout_secs: u64,
    pub idle_secs: u64,
    pub off: bool,
    pub explicit: Option<bool>,
}

/// The `idle-state` / `dpms-state` reply (C18): the global timeout
/// plus one entry per live output.
#[derive(Debug, Serialize)]
pub struct IdleStateJson {
    pub timeout_secs: u64,
    pub outputs: Vec<OutputIdleJson>,
}

/// Read the startup idle timeout from the environment. `0` means
/// never; invalid / absent / over the cap = the default.
pub fn idle_timeout_from_env() -> Duration {
    std::env::var(IDLE_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&secs| secs <= MAX_IDLE_TIMEOUT_SECS)
        .map(Duration::from_secs)
        .unwrap_or(IDLE_DPMS_TIMEOUT)
}

impl GenesisState {
    /// Record input activity: reset the DPMS idle clock, tell the
    /// idle-notifier (so clients get `resumed` and their timers
    /// restart), and — if the display was powered off for idle —
    /// request a wake. Called from the input choke points in
    /// `input.rs` (pointer motion/button/axis, keys, touch), so both
    /// backends feed it through the same path. This is the GLOBAL
    /// half only (the notifier + the suspend override); the
    /// per-output clocks are reset by `note_input_activity_on` /
    /// `note_input_activity_all`, which call this first.
    pub fn note_input_activity(&mut self) {
        self.last_activity = Instant::now();
        let seat = self.seat.clone();
        self.idle_notifier_state.notify_activity(&seat);
        if self.dpms_off {
            self.dpms_off = false;
            self.wants_dpms = Some(true);
        }
    }

    /// The per-output idle state for an output, creating it (seeded
    /// from the global clock) on first use. A new output (hotplug)
    /// starts with the global clock, so it does not power off the
    /// instant it appears.
    pub fn output_idle_state(&mut self, name: &str) -> &mut OutputIdle {
        let now = self.last_activity;
        self.output_idle
            .entry(name.to_string())
            .or_insert_with(|| OutputIdle::new(now))
    }

    /// Record input activity on one output (C18): the global note,
    /// plus reset that output's idle clock. If the output was
    /// powered off for idle, it wakes — unless an explicit
    /// `dpms-set` off policy holds it off (the policy wins over
    /// input). The wake is queued as a pending transition, reported
    /// exactly once by `poll_idle_outputs`.
    pub fn note_input_activity_on(&mut self, output: &smithay::output::Output) {
        self.note_input_activity();
        let name = output.name();
        let state = self.output_idle_state(&name);
        state.last_activity = Instant::now();
        if state.off && state.explicit != Some(false) {
            state.off = false;
            self.queue_dpms_transition(name, true);
        }
    }

    /// Record input activity on every output (C18): the global note,
    /// plus reset every known output's clock and wake any that are
    /// idle-off (unless an explicit off policy holds them). Used
    /// for input with no attributable output (a touch release) and
    /// for system wakes (resume, lid open — the user is back, so
    /// everything powers on).
    pub fn note_input_activity_all(&mut self) {
        self.note_input_activity();
        let now = Instant::now();
        let names: Vec<String> = self.output_idle.keys().cloned().collect();
        for name in names {
            let Some(state) = self.output_idle.get_mut(&name) else {
                continue;
            };
            state.last_activity = now;
            if state.off && state.explicit != Some(false) {
                state.off = false;
                self.queue_dpms_transition(name, true);
            }
        }
    }

    /// Queue a per-output DPMS transition, deduplicated: an output
    /// has at most one pending transition, and the latest one wins
    /// (a wake queued after an off replaces it).
    fn queue_dpms_transition(&mut self, name: String, on: bool) {
        self.pending_dpms.retain(|(n, _)| *n != name);
        self.pending_dpms.push((name, on));
    }

    /// Pump the idle-notifier's timers. Call once per backend
    /// iteration (both backends); a zero-timeout dispatch, so it
    /// costs nothing when no timer is due.
    pub fn pump_idle_timers(&mut self) {
        let Some(mut idle_loop) = self.idle_loop.take() else {
            return;
        };
        let _ = idle_loop.dispatch(Some(Duration::ZERO), self);
        self.idle_loop = Some(idle_loop);
    }

    /// The per-output DPMS transitions the backends should apply,
    /// each reported exactly once: `("NAME", false)` powers that
    /// output off (idle), `("NAME", true)` powers it back on
    /// (input or a cleared policy). Empty when nothing changed.
    /// The idle half: an output with no explicit policy powers off
    /// after its timeout (its own, else the global) of no
    /// attributed activity, with nothing inhibiting idle. A timeout
    /// of 0 means never. The marker fires here, once per
    /// transition, so both backends share one assertion point.
    pub fn poll_idle_outputs(&mut self) -> Vec<(String, bool)> {
        let mut transitions = std::mem::take(&mut self.pending_dpms);
        self.prune_inhibitors();
        let global_timeout = self.idle_timeout;
        // Hoisted: the inhibitor list is pruned above and stable
        // for this poll, so the loop below does not borrow it while
        // holding a per-output state borrow.
        let inhibited = !self.idle_inhibitors.is_empty();
        let names: Vec<String> = self.outputs.iter().map(|o| o.name()).collect();
        for name in names {
            let state = self.output_idle_state(&name);
            if state.explicit.is_some() {
                continue;
            }
            let timeout = state.timeout(global_timeout);
            if !state.off
                && timeout.as_secs() > 0
                && !inhibited
                && state.last_activity.elapsed() >= timeout
            {
                state.off = true;
                transitions.push((name, false));
            }
        }
        for (name, on) in &transitions {
            marker!("IDLE DPMS {} output={name}", if *on { "ON" } else { "OFF" });
        }
        transitions
    }

    /// Set the idle timeout (bridge `idle-timeout`): the global
    /// timeout, or one output's when `output` names it. `0` means
    /// never power off for idle. Returns false (no change) when
    /// the output is unknown.
    pub fn set_idle_timeout(&mut self, timeout: Duration, output: Option<&str>) -> bool {
        match output {
            None => {
                self.idle_timeout = timeout;
                marker!("IDLE TIMEOUT secs={}", timeout.as_secs());
                true
            }
            Some(name) => {
                if !self.outputs.iter().any(|o| o.name() == name) {
                    return false;
                }
                self.output_idle_state(name).timeout = Some(timeout);
                marker!("IDLE TIMEOUT output={name} secs={}", timeout.as_secs());
                true
            }
        }
    }

    /// Set (or clear) an explicit per-output DPMS policy (bridge
    /// `dpms-set`): `Some(on)` holds the output on/off regardless
    /// of idle; `None` clears the policy back to idle-driven (and
    /// wakes the output — the idle timer will turn it off again
    /// after the timeout if there is no activity). Applies
    /// immediately: the transition is queued for the next backend
    /// round. Returns false when the output is unknown.
    pub fn set_dpms_policy(&mut self, output_name: &str, on: Option<bool>) -> bool {
        if !self.outputs.iter().any(|o| o.name() == output_name) {
            return false;
        }
        let name = output_name.to_string();
        let state = self.output_idle_state(&name);
        match on {
            Some(want_on) => {
                state.explicit = Some(want_on);
                let now_off = !want_on;
                if state.off != now_off {
                    state.off = now_off;
                    self.queue_dpms_transition(name, want_on);
                }
                marker!("DPMS POLICY output={output_name} on={want_on}");
            }
            None => {
                state.explicit = None;
                if state.off {
                    state.off = false;
                    self.queue_dpms_transition(name.clone(), true);
                }
                marker!("DPMS POLICY output={output_name} auto");
            }
        }
        true
    }

    /// The `idle-state` / `dpms-state` reply: the global timeout
    /// plus one entry per live output.
    pub fn idle_json(&self) -> IdleStateJson {
        let now = Instant::now();
        let outputs = self
            .outputs
            .iter()
            .map(|output| {
                let name = output.name();
                let state = self.output_idle.get(&name);
                let timeout = state.and_then(|s| s.timeout).unwrap_or(self.idle_timeout);
                OutputIdleJson {
                    name,
                    timeout_secs: timeout.as_secs(),
                    idle_secs: state
                        .map(|s| now.duration_since(s.last_activity).as_secs())
                        .unwrap_or(0),
                    off: state.map(|s| s.off).unwrap_or(false),
                    explicit: state.and_then(|s| s.explicit),
                }
            })
            .collect();
        IdleStateJson {
            timeout_secs: self.idle_timeout.as_secs(),
            outputs,
        }
    }

    /// Record an idle-inhibitor surface (from
    /// `IdleInhibitHandler::inhibit`). Inhibiting wakes the display
    /// if it is already off, and holds it on while held.
    pub fn add_inhibitor(&mut self, surface: WlSurface) {
        if !self
            .idle_inhibitors
            .iter()
            .any(|inhibitor| inhibitor.id() == surface.id())
        {
            self.idle_inhibitors.push(surface);
        }
        self.idle_notifier_state.set_is_inhibited(true);
        if self.dpms_off {
            self.dpms_off = false;
            self.wants_dpms = Some(true);
        }
        // C18: an inhibitor also wakes every idle-off output (the
        // inhibitor is seat-global, like the notifier).
        self.note_input_activity_all();
    }

    /// Drop an idle-inhibitor surface (from
    /// `IdleInhibitHandler::uninhibit`).
    pub fn remove_inhibitor(&mut self, surface: &WlSurface) {
        self.idle_inhibitors
            .retain(|inhibitor| inhibitor.id() != surface.id());
        self.prune_inhibitors();
    }

    /// Whether idle is currently inhibited, after pruning dead
    /// inhibitor surfaces. The idle-suspend policy (`power.rs`)
    /// consults this every round: a video player holding an
    /// inhibitor must never be suspended under.
    pub fn idle_inhibited(&mut self) -> bool {
        self.prune_inhibitors();
        !self.idle_inhibitors.is_empty()
    }

    /// Global idle time: how long since the last input activity
    /// on any output (the seat-global clock every input choke
    /// point resets). The idle-suspend policy's clock; DPMS uses
    /// the per-output clocks instead.
    pub fn global_idle(&self) -> Duration {
        self.last_activity.elapsed()
    }

    /// Drop inhibitors whose surfaces are dead (client gone without
    /// destroying the inhibitor) and sync the notifier's inhibited
    /// flag with what is actually held. Called on every poll.
    fn prune_inhibitors(&mut self) {
        self.idle_inhibitors.retain(|surface| surface.alive());
        self.idle_notifier_state
            .set_is_inhibited(!self.idle_inhibitors.is_empty());
    }
}
