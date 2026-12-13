// SPDX-License-Identifier: GPL-3.0-or-later
//! Output management (Phase C2): `wlr-output-management`.
//!
//! Clients (the Settings UI, a display-control tool) query and
//! change modes, scale, transform, and arrangement at runtime
//! through the `zwlr_output_manager_v1` global — the protocol the
//! P5 Settings UI rides on. Before C2, scale and transform were
//! global startup flags (`--scale`, `--rotate`) and the mode was
//! switchable only over the bridge (`display-mode` /
//! `display-output`, see `runtime_bridge.rs`); C2 makes all of it
//! per-output and runtime.
//!
//! ## Protocol shape (version 4)
//!
//! * The manager advertises one head per output (`head` event) and
//!   a `done(serial)` after every change. A head carries its name,
//!   description, physical size, modes (`mode` events, each with
//!   size / refresh / preferred), and its current state (`enabled`,
//!   `current_mode`, `position`, `transform`, `scale`). Heads are
//!   advertised even when disabled; a head that disappears gets
//!   `finished`. Make/model/serial are never sent — the DRM stack
//!   Genesis uses does not surface EDID. Adaptive sync is never
//!   sent — Genesis has no VRR.
//! * A client creates a configuration with the serial from the
//!   last `done`, configures every head (`enable_head` /
//!   `disable_head`), then `apply`s or `test`s it. The compositor
//!   answers `succeeded`, `failed`, or `cancelled` (stale serial —
//!   the state moved since the client read it). A configuration
//!   that omits a head, configures one twice, sets a property
//!   twice, or is used after apply/test is a protocol error.
//! * `set_mode` must name a mode advertised for that head;
//!   `set_custom_mode` must name a size the head reports (and a
//!   refresh it reports at that size, when non-zero). A
//!   non-positive scale is a protocol error (`InvalidScale`).
//!   A flipped transform is a valid enum value Genesis cannot
//!   apply, so it fails the configuration at apply/test time
//!   (there is no protocol error for it). Enabling adaptive sync
//!   fails the same way; disabling it is accepted.
//!
//! ## What Genesis supports
//!
//! * Per-output fractional scale and rotation, runtime mode
//!   switching, and arrangement (mirror / extend left / right)
//!   derived from the heads' positions — the same two layouts the
//!   bridge ops support (see `display.rs`,
//!   `arrangement_for_positions`). A position layout Genesis
//!   cannot express (primary off the origin, a head at a non-zero
//!   y, a head not abutting the primary, a mix of mirror and
//!   extend) fails the configuration.
//! * Scale is fractional (C3): a `set_scale` stores the factor as
//!   given and the head advertises it back; the wl-output scale
//!   event carries its ceiling, and clients that understand
//!   `wp-fractional-scale` get the fraction as their preferred
//!   scale (see `fractional_scale.rs`).
//! * Disabling a head powers it off (DPMS) and unmaps it from the
//!   space; the primary can never be disabled. The record stays,
//!   so re-enabling restores the mode, scale, and transform.
//!
//! ## Apply path
//!
//! The request handlers validate fully and mutate the per-output
//! runtime records (`GenesisState::output_runtime`, see
//! `display.rs`) plus the arrangement (`display_mode`), then arm
//! the dirty flag — the same pending mechanism the bridge ops use.
//! The standalone backend applies it in the loop
//! (`apply_display_mode_change`, see `drm.rs`): the modeset, the
//! space re-map, and the window migration; a failed modeset keeps
//! the old mode and the corrected state is re-broadcast. The
//! nested backend applies it in its own loop hook (there is no
//! modeset — the winit window is the mode). The `succeeded`
//! event is sent after validation and mutation; the new state is
//! broadcast to every bound manager (`done` with a fresh serial).
//! The one thing validation cannot prove is the modeset itself —
//! actual modeset on a real output needs real hardware, so the
//! real proof is the GF65 plus a real display, owed after merge
//! (see the module tests for what is covered without hardware).
//!
//! ## State
//!
//! `OutputManagementState` lives in `GenesisState` (like
//! `ScreencopyState`). Bound managers are kept for broadcast;
//! advertised heads and modes are tracked per manager so a mode
//! resource is created once per manager and reused for
//! `current_mode`, and a removed head/mode gets `finished`.

use std::collections::HashMap;

use smithay::{
    reexports::wayland_server::{
        backend::GlobalId, protocol::wl_output, Client, DataInit, Dispatch, DisplayHandle,
        GlobalDispatch, New, Resource, WEnum,
    },
    utils::{Logical, Point, Size, Transform},
};
use wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};

use crate::{
    display::{
        arrangement_for_positions, custom_mode, logical_size, validate_scale, DisplayMode,
        ModeInfo, OutputPosition, OutputRuntime,
    },
    marker,
    server::GenesisState,
};

/// The advertised `zwlr_output_manager_v1` version: 4, the latest
/// in the XML (v4 adds adaptive sync, which Genesis never sends).
pub const MANAGER_VERSION: u32 = 4;

/// What a mode resource identifies: the output it belongs to and
/// the mode it advertises. The `set_mode` handler reads this back
/// from the mode the client passes, so a mode from another head is
/// caught as `InvalidMode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeKey {
    pub output: String,
    pub mode: ModeInfo,
}

/// Which mode a head configuration asks for: an advertised mode
/// (`set_mode`) or a validated custom mode (`set_custom_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeChoice {
    Mode(ModeInfo),
    Custom(ModeInfo),
}

/// One head's configuration inside a configuration object: the
/// properties the client set, each with a set-flag so setting the
/// same property twice is a protocol error (`AlreadySet`).
#[derive(Debug, Clone, Default)]
pub struct HeadConfig {
    pub mode: Option<ModeChoice>,
    pub position: Option<Point<i32, Logical>>,
    pub transform: Option<Transform>,
    pub scale: Option<f64>,
    pub adaptive_sync: Option<bool>,
    mode_set: bool,
    position_set: bool,
    transform_set: bool,
    scale_set: bool,
    adaptive_sync_set: bool,
}

impl HeadConfig {
    fn new() -> Self {
        Self::default()
    }
}

/// One live configuration object: the serial it was created with,
/// whether apply/test already answered it, the enabled heads with
/// their properties, and the heads it disables.
#[derive(Debug)]
pub struct Configuration {
    pub serial: u32,
    pub used: bool,
    pub heads: HashMap<String, HeadConfig>,
    pub disabled: Vec<String>,
}

impl Configuration {
    fn new(serial: u32) -> Self {
        Self {
            serial,
            used: false,
            heads: HashMap::new(),
            disabled: Vec::new(),
        }
    }
}

/// A head resource advertised to one manager: the manager it was
/// sent to, the output it describes, and the resource itself, so
/// a removed head gets `finished` on exactly that manager.
#[derive(Debug)]
struct AdvertisedHead {
    manager: ZwlrOutputManagerV1,
    output: String,
    resource: ZwlrOutputHeadV1,
}

/// A mode resource advertised to one manager, for one head: the
/// manager, the output, the mode, and the resource — created once
/// per manager and reused for `current_mode`, finished when the
/// mode leaves the head's list.
#[derive(Debug)]
struct AdvertisedMode {
    manager: ZwlrOutputManagerV1,
    output: String,
    mode: ModeInfo,
    resource: ZwlrOutputModeV1,
}

/// The resolved, validated form of a configuration: per output the
/// mode/scale/transform/position/enabled to apply, plus the
/// arrangement the positions imply. Produced by the pure
/// `resolve_configuration` (unit-tested); the request handler
/// applies it to the runtime records.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedConfiguration {
    pub heads: Vec<(String, ResolvedHead)>,
    pub arrangement: DisplayMode,
}

/// One head's resolved state.
///
/// `PartialEq` but not `Eq` — the fractional scale is an `f64`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedHead {
    pub mode: (u16, u16),
    pub refresh: u32,
    pub scale: f64,
    pub transform: Transform,
    pub position: Point<i32, Logical>,
    pub enabled: bool,
}

/// The output-management state, owned by `GenesisState`.
pub struct OutputManagementState {
    /// Retained so the global stays advertised (dropping a
    /// `GlobalId` unadvertises its global).
    #[allow(dead_code)]
    manager_global: GlobalId,
    /// Bound managers, for broadcast.
    managers: Vec<ZwlrOutputManagerV1>,
    /// Configuration serial: incremented per broadcast, handed to
    /// clients in `done`, checked in `create_configuration` /
    /// apply (a stale serial cancels the configuration).
    serial: u32,
    /// Live configurations by id.
    next_config: u64,
    configurations: HashMap<u64, Configuration>,
    /// Heads advertised to each manager.
    heads: Vec<AdvertisedHead>,
    /// Modes advertised to each manager, per head.
    modes: Vec<AdvertisedMode>,
}

impl OutputManagementState {
    /// Advertise the manager global on the display.
    pub fn new(dh: &DisplayHandle) -> Self {
        let manager_global =
            dh.create_global::<GenesisState, ZwlrOutputManagerV1, _>(MANAGER_VERSION, ());
        Self {
            manager_global,
            managers: Vec::new(),
            serial: 0,
            next_config: 1,
            configurations: HashMap::new(),
            heads: Vec::new(),
            modes: Vec::new(),
        }
    }
}

/// Smithay's `Transform` from the `wl_output::Transform` a client
/// sends in `set_transform` — the reverse of the screencopy
/// helper (`wl_output_transform`, see `screencopy.rs`).
fn smithay_transform(transform: wl_output::Transform) -> Transform {
    match transform {
        wl_output::Transform::Normal => Transform::Normal,
        wl_output::Transform::_90 => Transform::_90,
        wl_output::Transform::_180 => Transform::_180,
        wl_output::Transform::_270 => Transform::_270,
        wl_output::Transform::Flipped => Transform::Flipped,
        wl_output::Transform::Flipped90 => Transform::Flipped90,
        wl_output::Transform::Flipped180 => Transform::Flipped180,
        wl_output::Transform::Flipped270 => Transform::Flipped270,
        _ => Transform::Normal,
    }
}

/// Smithay's `Transform` as the `wl_output::Transform` the head's
/// `transform` event carries (the screencopy helper, duplicated
/// here so this module does not depend on `screencopy.rs`).
fn wl_output_transform(transform: Transform) -> wl_output::Transform {
    match transform {
        Transform::Normal => wl_output::Transform::Normal,
        Transform::_90 => wl_output::Transform::_90,
        Transform::_180 => wl_output::Transform::_180,
        Transform::_270 => wl_output::Transform::_270,
        Transform::Flipped => wl_output::Transform::Flipped,
        Transform::Flipped90 => wl_output::Transform::Flipped90,
        Transform::Flipped180 => wl_output::Transform::Flipped180,
        Transform::Flipped270 => wl_output::Transform::Flipped270,
    }
}

/// A flipped transform: Genesis renders rotations only, so a
/// configuration asking for a flip cannot be applied.
fn is_flipped(transform: Transform) -> bool {
    matches!(
        transform,
        Transform::Flipped | Transform::Flipped90 | Transform::Flipped180 | Transform::Flipped270
    )
}

/// Validate a configuration against the current outputs, purely
/// (no state access — unit-tested below). `outputs` is
/// (name, reported modes, current runtime record) per output, in
/// `GenesisState::outputs` order; `primary` is the primary
/// output's name; `heads` are the configuration's enabled heads
/// and `disabled` the heads it disables.
///
/// Every output must be configured (the caller protocol-errors
/// `UnconfiguredHead` before calling this — the check is not
/// repeated here). Returns `None` when the configuration cannot
/// be applied: the primary is disabled, a head asks for adaptive
/// sync or a flipped transform, or the positions do not form a
/// mirror or extend layout. A head that sets no property keeps
/// its current mode / scale / transform / position.
pub fn resolve_configuration(
    outputs: &[(String, Vec<ModeInfo>, OutputRuntime)],
    primary: &str,
    primary_mode_change_allowed: bool,
    heads: &HashMap<String, HeadConfig>,
    disabled: &[String],
) -> Option<ResolvedConfiguration> {
    if disabled.iter().any(|name| name == primary) {
        return None;
    }
    let mut resolved: Vec<(String, ResolvedHead)> = Vec::new();
    for (name, _modes, runtime) in outputs {
        if disabled.iter().any(|disabled_name| disabled_name == name) {
            resolved.push((
                name.clone(),
                ResolvedHead {
                    mode: runtime.mode,
                    refresh: runtime.refresh,
                    scale: runtime.scale,
                    transform: runtime.transform,
                    position: runtime.location,
                    enabled: false,
                },
            ));
            continue;
        }
        let config = heads.get(name)?;
        if config.adaptive_sync == Some(true) {
            return None;
        }
        let transform = config.transform.unwrap_or(runtime.transform);
        if is_flipped(transform) {
            return None;
        }
        let (mode, refresh) = match config.mode {
            Some(ModeChoice::Mode(mode)) | Some(ModeChoice::Custom(mode)) => {
                ((mode.w, mode.h), mode.refresh)
            }
            None => (runtime.mode, runtime.refresh),
        };
        // The primary's mode is fixed on the standalone backend
        // (P2 invariant — the panel's native mode; the bridge
        // `display-output` op refuses it too): a configuration that
        // changes it — size or refresh — fails. Its scale and
        // transform may still change. The nested backend's primary
        // is the winit window, whose mode IS changeable (the
        // nested apply re-issues the wl mode), so the caller
        // allows the change there.
        if name == primary
            && !primary_mode_change_allowed
            && (mode, refresh) != (runtime.mode, runtime.refresh)
        {
            return None;
        }
        resolved.push((
            name.clone(),
            ResolvedHead {
                mode,
                refresh,
                scale: config.scale.unwrap_or(runtime.scale),
                transform,
                position: config.position.unwrap_or(runtime.location),
                enabled: true,
            },
        ));
    }
    // The arrangement the enabled heads' positions imply.
    let positions: Vec<OutputPosition> = resolved
        .iter()
        .filter(|(_, head)| head.enabled)
        .map(|(name, head)| {
            (
                name.clone(),
                head.position,
                logical_size(
                    Size::from((i32::from(head.mode.0), i32::from(head.mode.1))),
                    head.scale,
                    head.transform,
                ),
            )
        })
        .collect();
    let arrangement = arrangement_for_positions(&positions, primary)?;
    Some(ResolvedConfiguration {
        heads: resolved,
        arrangement,
    })
}

/// The modes an output reports, for advertising and validation:
/// the standalone backend's `output_display` list; the nested
/// backend has no DRM modes, so its single output reports only
/// its current size (the mode the winit window is).
fn modes_for_output(state: &GenesisState, name: &str) -> Vec<ModeInfo> {
    if let Some(display) = state.output_display.get(name) {
        return display.modes.clone();
    }
    // Nested (or an output not yet claimed): the current size is
    // the only valid mode.
    let Some(runtime) = state.output_runtime.get(name) else {
        return Vec::new();
    };
    vec![ModeInfo {
        w: runtime.mode.0,
        h: runtime.mode.1,
        refresh: runtime.refresh,
        preferred: true,
    }]
}

/// The (name, modes, runtime) triples `resolve_configuration`
/// reads, in `state.outputs` order.
fn output_triples(state: &GenesisState) -> Vec<(String, Vec<ModeInfo>, OutputRuntime)> {
    state
        .outputs
        .iter()
        .map(|output| {
            let name = output.name();
            let modes = modes_for_output(state, &name);
            let runtime = state.output_runtime.get(&name).copied().unwrap_or_else(|| {
                // An output with no runtime record yet (added
                // before C2's record was initialized): the
                // current wl state, at scale 1, enabled.
                let mode = output
                    .current_mode()
                    .map(|mode| {
                        (
                            u16::try_from(mode.size.w).unwrap_or(0),
                            u16::try_from(mode.size.h).unwrap_or(0),
                        )
                    })
                    .unwrap_or((0, 0));
                OutputRuntime::new(
                    mode,
                    0,
                    1.0,
                    output.current_transform(),
                    output.current_location(),
                )
            });
            (name, modes, runtime)
        })
        .collect()
}

impl OutputManagementState {
    /// The modes to advertise for an output, and the mode resource
    /// for its current mode, for one manager: create a mode
    /// resource for every newly reported mode (sending
    /// `head.mode` plus size / refresh / preferred), finish mode
    /// resources whose mode left the list, and return the resource
    /// for `current` (for the head's `current_mode` event).
    /// `head` is the head resource the modes belong to.
    fn sync_modes(
        state: &mut GenesisState,
        dh: &DisplayHandle,
        manager: &ZwlrOutputManagerV1,
        head: &ZwlrOutputHeadV1,
        output_name: &str,
        modes: &[ModeInfo],
        current: Option<ModeInfo>,
    ) -> Option<ZwlrOutputModeV1> {
        // Finish modes that left the list.
        let mut finished: Vec<ZwlrOutputModeV1> = Vec::new();
        state.output_management_state.modes.retain(|advertised| {
            let keep = !(advertised.manager == *manager
                && advertised.output == output_name
                && !modes.contains(&advertised.mode));
            if !keep {
                finished.push(advertised.resource.clone());
            }
            keep
        });
        for mode in finished {
            mode.finished();
        }
        // Create resources for newly reported modes.
        let client = manager.client()?;
        for mode in modes {
            let already = state
                .output_management_state
                .modes
                .iter()
                .any(|advertised| {
                    advertised.manager == *manager
                        && advertised.output == output_name
                        && advertised.mode == *mode
                });
            if already {
                continue;
            }
            let Ok(resource) = client.create_resource::<ZwlrOutputModeV1, _, GenesisState>(
                dh,
                manager.version(),
                ModeKey {
                    output: output_name.to_string(),
                    mode: *mode,
                },
            ) else {
                continue;
            };
            head.mode(&resource);
            resource.size(i32::from(mode.w), i32::from(mode.h));
            if mode.refresh != 0 {
                resource.refresh(mode.refresh as i32);
            }
            if mode.preferred {
                resource.preferred();
            }
            state.output_management_state.modes.push(AdvertisedMode {
                manager: manager.clone(),
                output: output_name.to_string(),
                mode: *mode,
                resource,
            });
        }
        // The resource for the current mode, if any.
        let current = current?;
        state
            .output_management_state
            .modes
            .iter()
            .find(|advertised| {
                advertised.manager == *manager
                    && advertised.output == output_name
                    && advertised.mode == current
            })
            .map(|advertised| advertised.resource.clone())
    }

    /// Send one head's dynamic properties (the ones that change
    /// at runtime) to a manager: `enabled`, and — when enabled —
    /// `current_mode`, `position`, `transform`, `scale`. The mode
    /// list is synced first so `current_mode` names a resource
    /// the client already has.
    fn send_head_state(
        state: &mut GenesisState,
        dh: &DisplayHandle,
        manager: &ZwlrOutputManagerV1,
        head: &ZwlrOutputHeadV1,
        output_name: &str,
    ) {
        let Some(runtime) = state.output_runtime.get(output_name).copied() else {
            return;
        };
        head.enabled(if runtime.enabled { 1 } else { 0 });
        if !runtime.enabled {
            return;
        }
        let modes = modes_for_output(state, output_name);
        let current = modes
            .iter()
            .find(|mode| mode.w == runtime.mode.0 && mode.h == runtime.mode.1)
            .copied()
            // The current mode is not in the reported list (the
            // nested backend reports only the current size, so this
            // is the standalone fallback): report the runtime mode
            // itself.
            .or(Some(ModeInfo {
                w: runtime.mode.0,
                h: runtime.mode.1,
                refresh: runtime.refresh,
                preferred: true,
            }));
        let current_resource =
            Self::sync_modes(state, dh, manager, head, output_name, &modes, current);
        if let Some(mode) = current_resource {
            head.current_mode(&mode);
        }
        head.position(runtime.location.x, runtime.location.y);
        head.transform(wl_output_transform(runtime.transform));
        head.scale(runtime.scale);
    }

    /// Send one head's full description to a manager that has not
    /// seen it yet: the static properties plus the dynamic state.
    /// Called on bind and when a head appears.
    fn send_head_full(
        state: &mut GenesisState,
        dh: &DisplayHandle,
        manager: &ZwlrOutputManagerV1,
        head: &ZwlrOutputHeadV1,
        output_name: &str,
    ) {
        let Some(output) = state
            .outputs
            .iter()
            .find(|output| output.name() == output_name)
        else {
            return;
        };
        let output = output.clone();
        head.name(output.name());
        head.description(output.description());
        if let Some(entry) = state.output_display.get(output_name) {
            if let Some(make) = &entry.make {
                head.make(make.clone());
            }
            if let Some(model) = &entry.model {
                head.model(model.clone());
            }
            if let Some(serial) = &entry.serial {
                head.serial_number(serial.clone());
            }
        }
        let physical = output.physical_properties();
        head.physical_size(physical.size.w, physical.size.h);
        Self::send_head_state(state, dh, manager, head, output_name);
    }

    /// Advertise the full current state to one manager (on bind):
    /// a head per output with all its properties, then `done`.
    /// The serial is not bumped — the new manager reads the
    /// current serial.
    fn announce_to_manager(
        state: &mut GenesisState,
        dh: &DisplayHandle,
        manager: &ZwlrOutputManagerV1,
    ) {
        let output_names: Vec<String> = state.outputs.iter().map(|output| output.name()).collect();
        for name in &output_names {
            let Some(client) = manager.client() else {
                return;
            };
            let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, _, GenesisState>(
                dh,
                manager.version(),
                name.clone(),
            ) else {
                continue;
            };
            manager.head(&head);
            state.output_management_state.heads.push(AdvertisedHead {
                manager: manager.clone(),
                output: name.clone(),
                resource: head.clone(),
            });
            Self::send_head_full(state, dh, manager, &head, name);
        }
        manager.done(state.output_management_state.serial);
    }

    /// Broadcast the current state to every bound manager, with a
    /// fresh serial: the dynamic properties of every head (plus
    /// any mode-list changes), then `done`. Static properties
    /// (name, description, physical size) were sent when the head
    /// was created and do not change.
    pub fn broadcast(state: &mut GenesisState, dh: &DisplayHandle) {
        state.output_management_state.serial = state.output_management_state.serial.wrapping_add(1);
        let serial = state.output_management_state.serial;
        let managers = state.output_management_state.managers.clone();
        for manager in &managers {
            let heads: Vec<(String, ZwlrOutputHeadV1)> = state
                .output_management_state
                .heads
                .iter()
                .filter(|advertised| advertised.manager == *manager)
                .map(|advertised| (advertised.output.clone(), advertised.resource.clone()))
                .collect();
            for (name, head) in &heads {
                Self::send_head_state(state, dh, manager, head, name);
            }
            manager.done(serial);
        }
    }

    /// A head appeared (an output was claimed): advertise it to
    /// every bound manager, then `done` with a fresh serial. The
    /// new head's properties were already sent above, so only the
    /// `done` is broadcast (a full broadcast would re-send them).
    pub fn head_added(state: &mut GenesisState, dh: &DisplayHandle, output_name: &str) {
        let managers = state.output_management_state.managers.clone();
        for manager in &managers {
            let Some(client) = manager.client() else {
                continue;
            };
            let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, _, GenesisState>(
                dh,
                manager.version(),
                output_name.to_string(),
            ) else {
                continue;
            };
            manager.head(&head);
            state.output_management_state.heads.push(AdvertisedHead {
                manager: manager.clone(),
                output: output_name.to_string(),
                resource: head.clone(),
            });
            Self::send_head_full(state, dh, manager, &head, output_name);
        }
        let serial = {
            state.output_management_state.serial =
                state.output_management_state.serial.wrapping_add(1);
            state.output_management_state.serial
        };
        for manager in &managers {
            manager.done(serial);
        }
    }

    /// A head disappeared (an output was released): finish it on
    /// every bound manager (and its modes), then `done` with a
    /// fresh serial.
    pub fn head_removed(state: &mut GenesisState, output_name: &str) {
        let mut finished_heads: Vec<ZwlrOutputHeadV1> = Vec::new();
        state.output_management_state.heads.retain(|advertised| {
            let keep = advertised.output != output_name;
            if !keep {
                finished_heads.push(advertised.resource.clone());
            }
            keep
        });
        let mut finished_modes: Vec<ZwlrOutputModeV1> = Vec::new();
        state.output_management_state.modes.retain(|advertised| {
            let keep = advertised.output != output_name;
            if !keep {
                finished_modes.push(advertised.resource.clone());
            }
            keep
        });
        for head in finished_heads {
            head.finished();
        }
        for mode in finished_modes {
            mode.finished();
        }
        let managers = state.output_management_state.managers.clone();
        let serial = {
            state.output_management_state.serial =
                state.output_management_state.serial.wrapping_add(1);
            state.output_management_state.serial
        };
        for manager in &managers {
            manager.done(serial);
        }
    }
}

impl OutputManagementState {
    /// Mark a configuration used (it has been answered — a
    /// further request on it is a protocol error).
    fn mark_used(state: &mut GenesisState, config_id: u64) {
        if let Some(configuration) = state
            .output_management_state
            .configurations
            .get_mut(&config_id)
        {
            configuration.used = true;
        }
    }

    /// The head config a head-configuration request mutates —
    /// `None` when the configuration is gone or already used (the
    /// caller protocol-errors `AlreadyUsed`).
    fn head_config_mut<'a>(
        state: &'a mut GenesisState,
        config_id: u64,
        output_name: &str,
    ) -> Option<&'a mut HeadConfig> {
        let configuration = state
            .output_management_state
            .configurations
            .get_mut(&config_id)?;
        if configuration.used {
            return None;
        }
        configuration.heads.get_mut(output_name)
    }

    /// Answer a configuration's apply/test request: validate,
    /// mutate (apply only), and send `succeeded` / `failed` /
    /// `cancelled` on the configuration resource.
    ///
    /// Order: a stale serial cancels (the state moved since the
    /// client read it — the client retries with a newer serial);
    /// an omitted head is a protocol error; a configuration that
    /// fails validation gets `failed`; a test that validates gets
    /// `succeeded` with no mutation; an apply that validates
    /// mutates the runtime records + the arrangement, arms the
    /// dirty flag, sends `succeeded`, and broadcasts the new state.
    fn answer_configuration(
        state: &mut GenesisState,
        dh: &DisplayHandle,
        resource: &ZwlrOutputConfigurationV1,
        config_id: u64,
        test_only: bool,
    ) {
        let (serial, used, heads, disabled) = {
            let Some(configuration) = state.output_management_state.configurations.get(&config_id)
            else {
                return;
            };
            (
                configuration.serial,
                configuration.used,
                configuration.heads.clone(),
                configuration.disabled.clone(),
            )
        };
        if used {
            resource.post_error(
                zwlr_output_configuration_v1::Error::AlreadyUsed,
                "configuration already used",
            );
            return;
        }
        if serial != state.output_management_state.serial {
            Self::mark_used(state, config_id);
            resource.cancelled();
            return;
        }
        let output_names: Vec<String> = state.outputs.iter().map(|output| output.name()).collect();
        for name in &output_names {
            if !heads.contains_key(name) && !disabled.contains(name) {
                resource.post_error(
                    zwlr_output_configuration_v1::Error::UnconfiguredHead,
                    format!("head {name} not configured"),
                );
                return;
            }
        }
        let triples = output_triples(state);
        let primary = state.output.name();
        // The nested backend's primary is the winit window, whose
        // mode is changeable; the standalone backend's primary is
        // the panel, whose mode is fixed (P2). `output_display`
        // is empty in nested mode (no DRM output is ever claimed
        // there) and populated by the standalone claim, so it is
        // the backend signal.
        let primary_mode_change_allowed = state.output_display.is_empty();
        let Some(resolved) = resolve_configuration(
            &triples,
            &primary,
            primary_mode_change_allowed,
            &heads,
            &disabled,
        ) else {
            Self::mark_used(state, config_id);
            resource.failed();
            return;
        };
        if !test_only {
            for (name, head) in &resolved.heads {
                if let Some(runtime) = state.output_runtime.get_mut(name) {
                    runtime.mode = head.mode;
                    runtime.refresh = head.refresh;
                    runtime.scale = head.scale;
                    runtime.transform = head.transform;
                    runtime.enabled = head.enabled;
                    runtime.location = head.position;
                }
            }
            state.set_display_mode(resolved.arrangement);
            // The arrangement may be unchanged while a per-output
            // mode / scale / transform moved: the backend apply
            // still runs (see `apply_display_mode_change`).
            state.display_mode_dirty = true;
            state.needs_redraw = true;
        }
        Self::mark_used(state, config_id);
        resource.succeeded();
        if !test_only {
            Self::broadcast(state, dh);
        }
    }
}

impl GlobalDispatch<ZwlrOutputManagerV1, (), GenesisState> for OutputManagementState {
    fn bind(
        state: &mut GenesisState,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let manager = data_init.init(resource, ());
        state.output_management_state.managers.push(manager.clone());
        marker!("OUTPUT MANAGER BOUND");
        Self::announce_to_manager(state, dh, &manager);
    }
}

impl Dispatch<ZwlrOutputManagerV1, (), GenesisState> for OutputManagementState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial } => {
                let config_id = state.output_management_state.next_config;
                state.output_management_state.next_config += 1;
                let _configuration = data_init.init(id, config_id);
                state
                    .output_management_state
                    .configurations
                    .insert(config_id, Configuration::new(serial));
            }
            zwlr_output_manager_v1::Request::Stop => {
                // The client no longer wants events: drop the
                // manager and everything advertised to it, then
                // finish the object.
                state
                    .output_management_state
                    .managers
                    .retain(|manager| manager != resource);
                state
                    .output_management_state
                    .heads
                    .retain(|head| head.manager != *resource);
                state
                    .output_management_state
                    .modes
                    .retain(|mode| mode.manager != *resource);
                resource.finished();
            }
            // The generated request enum is non-exhaustive (a
            // future protocol version may add requests).
            _ => {}
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwlrOutputManagerV1,
        _data: &(),
    ) {
        state
            .output_management_state
            .managers
            .retain(|manager| manager != resource);
        state
            .output_management_state
            .heads
            .retain(|head| head.manager != *resource);
        state
            .output_management_state
            .modes
            .retain(|mode| mode.manager != *resource);
        marker!("OUTPUT MANAGER UNBOUND");
    }
}

impl Dispatch<ZwlrOutputHeadV1, String, GenesisState> for OutputManagementState {
    fn request(
        _state: &mut GenesisState,
        _client: &Client,
        _resource: &ZwlrOutputHeadV1,
        request: zwlr_output_head_v1::Request,
        _data: &String,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        // The client releases the head; cleanup is in
        // `destroyed` (the resource dies with the request).
        if let zwlr_output_head_v1::Request::Release = request {}
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwlrOutputHeadV1,
        data: &String,
    ) {
        // The head is gone: drop its advertisement, and finish
        // the modes that belonged to it (they die with the head).
        let output_name = data.clone();
        let manager = state
            .output_management_state
            .heads
            .iter()
            .find(|head| head.resource == *resource)
            .map(|head| head.manager.clone());
        state
            .output_management_state
            .heads
            .retain(|head| head.resource != *resource);
        if let Some(manager) = manager {
            let mut finished: Vec<ZwlrOutputModeV1> = Vec::new();
            state.output_management_state.modes.retain(|mode| {
                let keep = !(mode.manager == manager && mode.output == output_name);
                if !keep {
                    finished.push(mode.resource.clone());
                }
                keep
            });
            for mode in finished {
                mode.finished();
            }
        }
    }
}

impl Dispatch<ZwlrOutputModeV1, ModeKey, GenesisState> for OutputManagementState {
    fn request(
        _state: &mut GenesisState,
        _client: &Client,
        _resource: &ZwlrOutputModeV1,
        request: zwlr_output_mode_v1::Request,
        _data: &ModeKey,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        // The client releases the mode; cleanup is in
        // `destroyed`.
        if let zwlr_output_mode_v1::Request::Release = request {}
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwlrOutputModeV1,
        _data: &ModeKey,
    ) {
        state
            .output_management_state
            .modes
            .retain(|mode| mode.resource != *resource);
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, u64, GenesisState> for OutputManagementState {
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &u64,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let config_id = *data;
        match request {
            zwlr_output_configuration_v1::Request::EnableHead { id, head } => {
                let Some(output_name) = head.data::<String>().cloned() else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::UnconfiguredHead,
                        "head not advertised by this compositor",
                    );
                    return;
                };
                let Some(configuration) = state
                    .output_management_state
                    .configurations
                    .get_mut(&config_id)
                else {
                    return;
                };
                if configuration.used {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                }
                if configuration.heads.contains_key(&output_name)
                    || configuration.disabled.contains(&output_name)
                {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyConfiguredHead,
                        format!("head {output_name} already configured"),
                    );
                    return;
                }
                let _head_config = data_init.init(id, (config_id, output_name.clone()));
                configuration.heads.insert(output_name, HeadConfig::new());
            }
            zwlr_output_configuration_v1::Request::DisableHead { head } => {
                let Some(output_name) = head.data::<String>().cloned() else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::UnconfiguredHead,
                        "head not advertised by this compositor",
                    );
                    return;
                };
                let Some(configuration) = state
                    .output_management_state
                    .configurations
                    .get_mut(&config_id)
                else {
                    return;
                };
                if configuration.used {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                }
                if configuration.heads.contains_key(&output_name)
                    || configuration.disabled.contains(&output_name)
                {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyConfiguredHead,
                        format!("head {output_name} already configured"),
                    );
                    return;
                }
                configuration.disabled.push(output_name);
            }
            zwlr_output_configuration_v1::Request::Apply => {
                Self::answer_configuration(state, dh, resource, config_id, false);
            }
            zwlr_output_configuration_v1::Request::Test => {
                Self::answer_configuration(state, dh, resource, config_id, true);
            }
            // The client discards the configuration; cleanup is
            // in `destroyed`.
            zwlr_output_configuration_v1::Request::Destroy => {}
            // The generated request enum is non-exhaustive.
            _ => {}
        }
    }

    fn destroyed(
        state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ZwlrOutputConfigurationV1,
        data: &u64,
    ) {
        state.output_management_state.configurations.remove(data);
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, (u64, String), GenesisState>
    for OutputManagementState
{
    fn request(
        state: &mut GenesisState,
        _client: &Client,
        resource: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &(u64, String),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, GenesisState>,
    ) {
        let (config_id, output_name) = data;
        match request {
            zwlr_output_configuration_head_v1::Request::SetMode { mode } => {
                let Some(key) = mode.data::<ModeKey>().cloned() else {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidMode,
                        "mode not advertised by this compositor",
                    );
                    return;
                };
                if key.output != *output_name {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidMode,
                        "mode does not belong to this head",
                    );
                    return;
                }
                let Some(head_config) = Self::head_config_mut(state, *config_id, output_name)
                else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                };
                if head_config.mode_set {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::AlreadySet,
                        "mode already set",
                    );
                    return;
                }
                head_config.mode_set = true;
                head_config.mode = Some(ModeChoice::Mode(key.mode));
            }
            zwlr_output_configuration_head_v1::Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                let modes = modes_for_output(state, output_name);
                let Some(head_config) = Self::head_config_mut(state, *config_id, output_name)
                else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                };
                if head_config.mode_set {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::AlreadySet,
                        "mode already set",
                    );
                    return;
                }
                let in_range = width > 0
                    && height > 0
                    && refresh >= 0
                    && width <= i32::from(u16::MAX)
                    && height <= i32::from(u16::MAX);
                let mode = in_range
                    .then(|| custom_mode(&modes, width as u16, height as u16, refresh as u32))
                    .flatten();
                let Some(mode) = mode else {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidCustomMode,
                        "custom mode is not a mode this head reports",
                    );
                    return;
                };
                head_config.mode_set = true;
                head_config.mode = Some(ModeChoice::Custom(mode));
            }
            zwlr_output_configuration_head_v1::Request::SetPosition { x, y } => {
                let Some(head_config) = Self::head_config_mut(state, *config_id, output_name)
                else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                };
                if head_config.position_set {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::AlreadySet,
                        "position already set",
                    );
                    return;
                }
                head_config.position_set = true;
                head_config.position = Some(Point::from((x, y)));
            }
            zwlr_output_configuration_head_v1::Request::SetTransform { transform } => {
                let transform = match transform {
                    WEnum::Value(transform) => smithay_transform(transform),
                    WEnum::Unknown(value) => {
                        resource.post_error(
                            zwlr_output_configuration_head_v1::Error::InvalidTransform,
                            format!("transform {value} outside enum"),
                        );
                        return;
                    }
                };
                let Some(head_config) = Self::head_config_mut(state, *config_id, output_name)
                else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                };
                if head_config.transform_set {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::AlreadySet,
                        "transform already set",
                    );
                    return;
                }
                head_config.transform_set = true;
                head_config.transform = Some(transform);
            }
            zwlr_output_configuration_head_v1::Request::SetScale { scale } => {
                let Some(scale) = validate_scale(scale) else {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidScale,
                        "scale negative, zero, or non-finite",
                    );
                    return;
                };
                let Some(head_config) = Self::head_config_mut(state, *config_id, output_name)
                else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                };
                if head_config.scale_set {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::AlreadySet,
                        "scale already set",
                    );
                    return;
                }
                head_config.scale_set = true;
                head_config.scale = Some(scale);
            }
            zwlr_output_configuration_head_v1::Request::SetAdaptiveSync { state: sync } => {
                let enabled = match sync {
                    WEnum::Value(zwlr_output_head_v1::AdaptiveSyncState::Disabled) => false,
                    WEnum::Value(zwlr_output_head_v1::AdaptiveSyncState::Enabled) => true,
                    // Unknown value, or a future variant: not a
                    // valid adaptive-sync state.
                    _ => {
                        resource.post_error(
                            zwlr_output_configuration_head_v1::Error::InvalidAdaptiveSyncState,
                            "adaptive sync state outside enum",
                        );
                        return;
                    }
                };
                let Some(head_config) = Self::head_config_mut(state, *config_id, output_name)
                else {
                    resource.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyUsed,
                        "configuration already used",
                    );
                    return;
                };
                if head_config.adaptive_sync_set {
                    resource.post_error(
                        zwlr_output_configuration_head_v1::Error::AlreadySet,
                        "adaptive sync already set",
                    );
                    return;
                }
                head_config.adaptive_sync_set = true;
                head_config.adaptive_sync = Some(enabled);
            }
            // The generated request enum is non-exhaustive.
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut GenesisState,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &ZwlrOutputConfigurationHeadV1,
        _data: &(u64, String),
    ) {
        // The head's properties live in the configuration until
        // the configuration itself is destroyed or applied: a
        // destroyed head-configuration object does not
        // un-configure its head.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::DisplaySide;

    fn mode_info(w: u16, h: u16, refresh: u32, preferred: bool) -> ModeInfo {
        ModeInfo {
            w,
            h,
            refresh,
            preferred,
        }
    }

    fn runtime(mode: (u16, u16), scale: f64, location: (i32, i32)) -> OutputRuntime {
        OutputRuntime::new(
            mode,
            60_000,
            scale,
            Transform::Normal,
            Point::from(location),
        )
    }

    fn outputs(
        entries: &[(&str, Vec<ModeInfo>, OutputRuntime)],
    ) -> Vec<(String, Vec<ModeInfo>, OutputRuntime)> {
        entries
            .iter()
            .map(|(name, modes, runtime)| (name.to_string(), modes.clone(), *runtime))
            .collect()
    }

    fn head() -> HeadConfig {
        HeadConfig::new()
    }

    fn configured(entries: &[(&str, HeadConfig)]) -> HashMap<String, HeadConfig> {
        entries
            .iter()
            .map(|(name, config)| (name.to_string(), config.clone()))
            .collect()
    }

    #[test]
    fn resolve_single_output_no_change_is_mirror() {
        let outs = outputs(&[(
            "SEVYN-1",
            vec![mode_info(1920, 1080, 60_000, true)],
            runtime((1920, 1080), 1.0, (0, 0)),
        )]);
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", head())]),
            &[],
        )
        .expect("a no-op configuration resolves");
        assert_eq!(resolved.arrangement, DisplayMode::Mirror);
        assert_eq!(resolved.heads.len(), 1);
        let (_, head) = &resolved.heads[0];
        assert_eq!(head.mode, (1920, 1080));
        assert_eq!(head.scale, 1.0);
        assert!(head.enabled);
    }

    #[test]
    fn resolve_scale_change_keeps_mirror() {
        let outs = outputs(&[(
            "SEVYN-1",
            vec![mode_info(1920, 1080, 60_000, true)],
            runtime((1920, 1080), 1.0, (0, 0)),
        )]);
        let mut config = head();
        config.scale = Some(2.0);
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", config)]),
            &[],
        )
        .expect("a scale change resolves");
        assert_eq!(resolved.heads[0].1.scale, 2.0);
        assert_eq!(resolved.arrangement, DisplayMode::Mirror);
    }

    #[test]
    fn resolve_fractional_scale_change_keeps_the_fraction() {
        // C3: a fractional `set_scale` is stored as given — no
        // rounding to the nearest integer — and the arrangement
        // still resolves (the positions use the fractional logical
        // size: 1280x800 at 1.5 is 853x533, still mirror at (0,0)).
        let outs = outputs(&[(
            "SEVYN-1",
            vec![mode_info(1280, 800, 60_000, true)],
            runtime((1280, 800), 1.0, (0, 0)),
        )]);
        let mut config = head();
        config.scale = Some(1.5);
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", config)]),
            &[],
        )
        .expect("a fractional scale change resolves");
        assert_eq!(resolved.heads[0].1.scale, 1.5);
        assert_eq!(resolved.arrangement, DisplayMode::Mirror);
    }

    #[test]
    fn resolve_positions_translate_to_extend() {
        let outs = outputs(&[
            (
                "SEVYN-1",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
            (
                "SEVYN-2",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
        ]);
        let mut secondary = head();
        secondary.position = Some(Point::from((1920, 0)));
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", head()), ("SEVYN-2", secondary)]),
            &[],
        )
        .expect("extend-right resolves");
        assert_eq!(
            resolved.arrangement,
            DisplayMode::Extend {
                side: DisplaySide::Right
            }
        );
        let mut secondary = head();
        secondary.position = Some(Point::from((-1920, 0)));
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", head()), ("SEVYN-2", secondary)]),
            &[],
        )
        .expect("extend-left resolves");
        assert_eq!(
            resolved.arrangement,
            DisplayMode::Extend {
                side: DisplaySide::Left
            }
        );
    }

    #[test]
    fn resolve_rejects_mixed_positions() {
        // One secondary mirrored, the other extended — Genesis
        // cannot express that.
        let mut second = head();
        second.position = Some(Point::from((0, 0)));
        let mut third = head();
        third.position = Some(Point::from((1920, 0)));
        let outs = outputs(&[
            (
                "SEVYN-1",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
            (
                "SEVYN-2",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
            (
                "SEVYN-3",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
        ]);
        assert_eq!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-1", head()), ("SEVYN-2", second), ("SEVYN-3", third),]),
                &[],
            ),
            None
        );
    }

    #[test]
    fn resolve_rejects_a_disabled_primary() {
        let outs = outputs(&[
            (
                "SEVYN-1",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
            (
                "SEVYN-2",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
        ]);
        assert_eq!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-2", head())]),
                &["SEVYN-1".to_string()],
            ),
            None
        );
    }

    #[test]
    fn resolve_disabling_a_secondary_keeps_mirror() {
        let outs = outputs(&[
            (
                "SEVYN-1",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
            (
                "SEVYN-2",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (1920, 0)),
            ),
        ]);
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", head())]),
            &["SEVYN-2".to_string()],
        )
        .expect("disabling a secondary resolves");
        assert_eq!(resolved.arrangement, DisplayMode::Mirror);
        let (_, secondary) = &resolved.heads[1];
        assert!(!secondary.enabled);
    }

    #[test]
    fn resolve_rejects_adaptive_sync_and_flips() {
        let outs = outputs(&[(
            "SEVYN-1",
            vec![mode_info(1920, 1080, 60_000, true)],
            runtime((1920, 1080), 1.0, (0, 0)),
        )]);
        let mut sync = head();
        sync.adaptive_sync = Some(true);
        assert_eq!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-1", sync)]),
                &[],
            ),
            None
        );
        let mut sync = head();
        sync.adaptive_sync = Some(false);
        assert!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-1", sync)]),
                &[],
            )
            .is_some(),
            "disabling adaptive sync is accepted"
        );
        let mut flipped = head();
        flipped.transform = Some(Transform::Flipped);
        assert_eq!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-1", flipped)]),
                &[],
            ),
            None
        );
    }

    #[test]
    fn resolve_mode_change_and_unset_keeps_current() {
        // The mode change is on a secondary: the primary's mode
        // is fixed (see `resolve_rejects_a_primary_mode_change`).
        let outs = outputs(&[
            (
                "SEVYN-1",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
            (
                "SEVYN-2",
                vec![
                    mode_info(1920, 1080, 60_000, true),
                    mode_info(1280, 720, 60_000, false),
                ],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
        ]);
        let mut config = head();
        config.mode = Some(ModeChoice::Mode(mode_info(1280, 720, 60_000, false)));
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", head()), ("SEVYN-2", config)]),
            &[],
        )
        .expect("a mode change resolves");
        assert_eq!(resolved.heads[1].1.mode, (1280, 720));
        // A head that sets nothing keeps its current state.
        let resolved = resolve_configuration(
            &outs,
            "SEVYN-1",
            false,
            &configured(&[("SEVYN-1", head()), ("SEVYN-2", head())]),
            &[],
        )
        .expect("an empty head config resolves");
        assert_eq!(resolved.heads[1].1.mode, (1920, 1080));
        assert_eq!(resolved.heads[1].1.scale, 1.0);
    }

    #[test]
    fn resolve_rejects_a_primary_mode_change() {
        // The primary's mode is fixed on the standalone backend
        // (P2 invariant): a configuration that changes it — size or
        // refresh — fails, while its scale may still change. The
        // nested backend's primary is the winit window, whose mode
        // is changeable, so the same change resolves there.
        let outs = outputs(&[(
            "SEVYN-1",
            vec![
                mode_info(1920, 1080, 60_000, true),
                mode_info(1280, 720, 60_000, false),
            ],
            runtime((1920, 1080), 1.0, (0, 0)),
        )]);
        let mut config = head();
        config.mode = Some(ModeChoice::Mode(mode_info(1280, 720, 60_000, false)));
        assert_eq!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-1", config.clone())]),
                &[],
            ),
            None
        );
        assert!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                true,
                &configured(&[("SEVYN-1", config)]),
                &[],
            )
            .is_some(),
            "the nested primary's mode may change"
        );
        let mut config = head();
        config.scale = Some(2.0);
        assert!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-1", config)]),
                &[],
            )
            .is_some(),
            "the primary's scale may still change"
        );
    }

    #[test]
    fn resolve_missing_head_is_none() {
        let outs = outputs(&[
            (
                "SEVYN-1",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
            (
                "SEVYN-2",
                vec![mode_info(1920, 1080, 60_000, true)],
                runtime((1920, 1080), 1.0, (0, 0)),
            ),
        ]);
        // SEVYN-2 is in neither heads nor disabled.
        assert_eq!(
            resolve_configuration(
                &outs,
                "SEVYN-1",
                false,
                &configured(&[("SEVYN-1", head())]),
                &[]
            ),
            None
        );
    }
}
