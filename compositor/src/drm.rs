// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone backend — DRM/KMS + udev + libseat + libinput (Stage 3).
//!
//! Genesis runs without a parent compositor: one DRM/KMS output at its
//! native mode, libinput devices through the libseat session, and
//! hardware-backed rendering through a GBM swapchain. The shape follows
//! Smithay's own reference compositor (`anvil`, `udev.rs`): a calloop
//! event loop with one source per backend (Wayland socket, display fd,
//! bridge socket, udev, libinput, session notifier, DRM notifier,
//! signals), and a [`DrmCompositor`] that owns damage tracking
//! (`backend::renderer::damage`, via its internal `OutputDamageTracker`),
//! vsync (DRM page-flip), direct scanout where the hardware allows, and
//! the hardware cursor plane.
//!
//! ## Scope (P1: multi-output)
//!
//! * Multi-output (P1): every connected connector with a mode is
//!   claimed at startup, on every usable DRM device — the internal
//!   panel and any external display. The primary output is the
//!   internal panel when one is claimed, else the first output
//!   claimed (the choice is inline in `run_standalone`, step 4).
//!   Each output has its own
//!   connector, CRTC, mode, and `DrmCompositor` + GBM surface; a
//!   second DRM device (the HDMI port on the dGPU, if that is where
//!   it lives) is claimed the same way, with its own GBM device and
//!   renderer. Further devices are still logged when they yield no
//!   connected connector.
//! * Hotplug (P1): a connector becoming connected after startup is
//!   claimed live, and a connector disconnecting is released live.
//!   The signal is the udev `Changed` event on the DRM device — the
//!   kernel sends a DRM uevent with action "change" when a
//!   connector's status changes, and Smithay's `UdevBackend` maps
//!   it to `UdevEvent::Changed` (its own source comment: "New
//!   connector"). The compositor re-probes the device's connectors
//!   (`get_connector(handle, force_probe = true)`) and diffs them
//!   against the claimed set; a `Changed` event alone does not name
//!   the connector, so the re-probe is the source of truth. A newly
//!   appearing DRM device arrives as `UdevEvent::Added` and is
//!   claimed the same way as at startup. A device skipped at startup
//!   (or on `Added`) for having no connected connector is retained
//!   by id and path (`SkippedDevices`); a later `Changed` claims it
//!   when a cable is plugged in — the after-boot plug-in case, where
//!   the device never entered the claimed set and the event would
//!   otherwise be dropped as "not claimed".
//! * Mode setting is the mirror mode at startup (P2): the common
//!   mode (§3(d) of the HDMI scope) — the highest size every claimed
//!   connector supports, preferring the external display's preferred
//!   mode when it is in the intersection; each connector keeps its
//!   native mode (preferred, else largest) when there is no common
//!   size. A hotplugged connector joins the mirror at the primary's
//!   mode size when it supports it, else its native mode — the
//!   primary's mode never changes after startup, so a hotplug never
//!   re-modesets the internal display.
//!   Fractional scale (`--scale`, default 1) and static rotation
//!   (`--rotate`, set at startup) only.
//! * Rendering (P2): the same scene — the primary output's scene,
//!   layer surfaces included — is rendered through every claimed
//!   output's `DrmCompositor`. The scene is collected once per
//!   renderer (for the primary output) and the same element list is
//!   presented on each output of that renderer's device, so the
//!   external display shows the desktop, not just the windows:
//!   layer surfaces live only on the primary output's layer map, so
//!   collecting per output would leave the shell (wallpaper, top
//!   bar, dock) off the external display. Frame callbacks and
//!   presentation feedback are sent per output, from that output's
//!   VBlank, for the surfaces visible on it — never at queue time
//!   and never because a different output presented. A secondary
//!   output's render failure is logged and skipped, never fatal —
//!   the internal display is never disturbed by the external one.
//! * Arrangement (P3 — extend): the bridge `display-mode` op
//!   switches between mirror and extend. Extend maps the outputs
//!   side by side in the space (primary at (0, 0), secondaries
//!   beside it), and each output renders its own scene — the part
//!   of the desktop that overlaps it — collected per output through
//!   the same `render_elements_for_output` the nested backend uses
//!   (which filters by overlap and translates to output-local
//!   coordinates). Layer surfaces live only on the primary's layer
//!   map, so the shell stays on the internal display; the pointer
//!   roams the union and its cursor renders only on the output
//!   containing it. Switching re-modesets secondary outputs only
//!   (the primary's mode never changes after startup, P2's
//!   invariant): to extend, each secondary goes to its remembered
//!   mode or its native mode; back to mirror, to the common mirror
//!   size when it has a mode at that size. A failed modeset is
//!   logged and the old mode kept — never fatal, never touching
//!   the primary. Windows migrate off a removed output (or off the
//!   secondaries on a switch back to mirror) into the primary;
//!   per-display memory (arrangement side + mode, keyed by
//!   connector name) is recorded on release and restored on
//!   re-plug. While locked, every output shows the lock scene
//!   (mirror-style), whatever the arrangement.
//! * Rendering is the GLES renderer primary
//!   (`backend::renderer::gles` + `wayland::dmabuf` + GBM allocator)
//!   with the Pixman renderer as fallback when GLES init fails or when
//!   forced off (`--no-gles` / `SEVYN_NO_GLES=1`). The fallback is
//!   provable by booting with GLES forced off: the `READY` marker then
//!   reports `renderer=pixman`. One exception is not a fallback but a
//!   fail-safe: a device on the `nouveau` kernel driver never gets a
//!   GLES renderer (see `renderer_policy`) — on the 2012 MacBook Pro
//!   (HD 4000 panel + GT 650M/nouveau HDMI) opening an app killed the
//!   compositor, the first toplevel dmabuf import / program compile
//!   into nouveau being a native Mesa crash no error handling can
//!   catch. Nouveau outputs render through Pixman (CPU), so no client
//!   buffer is ever imported into nouveau GL and no custom program is
//!   compiled there; the dmabuf-feedback intersection then also keeps
//!   clients on Linear buffers that Pixman can map.
//! * The hardware cursor plane is used when the DRM compositor can
//!   place the cursor element on it; otherwise the cursor element is
//!   composited by the renderer (the GL fallback). The cursor element
//!   comes from the client-set cursor surface (see `server.rs`); when
//!   no client sets one, the built-in 16x16 default arrow (`cursor.rs`)
//!   is drawn instead, so the pointer is never invisible — same
//!   plane-or-GL rule, via `render::DrmRenderElements`.
//! * No Stage 4 manager global yet (the manager track's work):
//!   foreign-toplevel list/manager and pointer-constraints are
//!   not in this backend. The clipboard (`wl_data_device`) IS:
//!   it lives in the shared `GenesisState`, not in either backend,
//!   so both backends serve it. The adoption mechanism itself (bridge
//!   ops, placement, clipping, focus policy — Stage 4, track 1) is
//!   shared with the nested backend through `adoption.rs` +
//!   `render.rs` and is live here too.
//!
//! * Frame pacing: an output with a page-flip outstanding never
//!   renders or queues another frame over it — damage coalesces
//!   until its VBlank. Smithay's `queue_frame` overwrites the queued
//!   frame while a flip is pending, so rendering over an outstanding
//!   flip advances damage/buffer-age without scanout (the MacBook
//!   Installer alternating blank blue / content with a cursor trail).
//!   A flip outstanding past the watchdog budget is logged once and
//!   still waited on; only past the much longer recovery budget is
//!   the output reset (`clear` + modeset + full-damage frame), with
//!   backoff between attempts — never a render over the lost flip.
//!
//! ## Failure modes
//!
//! * No DRM device, no usable connector, or no libseat session: the
//!   process fails cleanly with a named error on stderr and exit 1 —
//!   never a panic, never a hung black screen. (In this sandbox there
//!   is no `/dev/dri` and no seat, so `--standalone` fails here with
//!   `no DRM device found` / `failed to open libseat session`; the
//!   real standalone proof is worker 3's QEMU/KVM run.)
//! * The PRIMARY output's device is removed while running: the
//!   compositor logs `SEVYN DRM OUTPUT LOST`, asks its surfaces to
//!   close, and exits 1. The supervisor / recovery console owns
//!   restart (see COMPOSITOR_PLAN.md, "Failure without fallback").
//!   Losing a SECONDARY output (connector unplug, or its device
//!   going away) is a soft release: the output is unmapped, its
//!   compositor is dropped (which clears the CRTC), and the internal
//!   display continues uninterrupted. An HDMI unplug never kills
//!   the compositor.
//! * SIGTERM / SIGINT: clean exit 0 — every surface is asked to close
//!   first, then the DRM device is dropped, which closes the DRM fd
//!   and releases DRM master (see "DRM master release" below).
//! * Idle: after 5 minutes with no input and nothing inhibiting idle,
//!   the display powers off via `set_dpms(false)`; any input or a new
//!   idle-inhibitor powers it back on (see `idle.rs`).
//!
//! ## DRM master release
//!
//! DRM master is held by the open DRM fd (`DrmDeviceFd::new` acquires
//! it) and released when that fd closes. On a clean exit the device is
//! dropped explicitly; on a panic the default `panic = "unwind"`
//! unwinds the stack, running the same drops — and even on `SIGKILL`
//! the kernel closes the process's fds, which releases master. What
//! cannot be guaranteed is console/VT state after a crash mid-modeset:
//! the kernel VT switch hands the console back to the recovery
//! environment, which is the plan's guarantee, not a compositor one.
//! The panic hook (installed once in `main`, see `logging.rs`) logs
//! `SEVYN CRASH ...` to stdout and `/tmp/genesis.log` (plan item 10).

use std::{
    collections::{HashMap, HashSet},
    os::unix::io::{AsRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use calloop::{
    generic::Generic,
    signals::{Signal, Signals},
    timer::{TimeoutAction, Timer},
    EventLoop, Interest, LoopHandle, LoopSignal, Mode as CalloopMode, PostAction,
    RegistrationToken,
};
use smithay::{
    backend::{
        allocator::{
            dmabuf::Dmabuf,
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Fourcc,
        },
        drm::{
            compositor::{DrmCompositor, FrameFlags},
            exporter::gbm::GbmFramebufferExporter,
            DrmDevice, DrmDeviceFd, DrmDeviceNotifier, DrmEvent, DrmEventMetadata, DrmEventTime,
            DrmNode,
        },
        egl::{EGLContext, EGLDisplay},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            element::{
                memory::MemoryRenderBufferRenderElement, surface::WaylandSurfaceRenderElement,
                utils::CropRenderElement, Element, Kind, RenderElement, Wrap,
            },
            gles::{GlesRenderer, GlesTexProgram, GlesTexture},
            pixman::PixmanRenderer,
            Bind, Color32F, ExportMem, ImportAll, ImportDma, ImportDmaWl, ImportMem, ImportMemWl,
            Offscreen, Renderer, Texture,
        },
        session::{libseat::LibSeatSession, Event as SessionEvent, Session},
        udev::{UdevBackend, UdevEvent},
    },
    desktop::space::SpaceRenderElements,
    output::{Mode, Output},
    reexports::{
        drm::control::{
            connector, crtc, property, Device as ControlDevice, Mode as DrmMode, ModeTypeFlags,
        },
        input::Libinput,
        rustix::fs::OFlags,
        wayland_server::{Client, Display, DisplayHandle},
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::{dmabuf::DmabufFeedbackBuilder, socket::ListeningSocketSource},
};

use crate::{
    color::{
        drm_color::ConnectorColorState,
        pipeline::{
            apply_connector_color_state, color_element_for, compile_color_program,
            compile_rounded_color_program, ensure_color_programs, query_connector_color_caps,
            reevaluate_hdr_signalling, transform_for_surface, ConnectorColorCaps, OutputColorState,
        },
    },
    diag,
    display::{
        dedup_modes, DisplayMode, DisplaySide, DriverInfo, ModeInfo, OutputDisplay, PresentStats,
    },
    input as input_mod,
    logind::LogindClient,
    marker, output as output_mod,
    power::{execute_suspend, suspend_target, PowerAction},
    render::{
        adopted_elements, cursor_element, default_cursor_element, lock_surface_elements,
        monotonic_now, popup_elements, re_render_animated_windows, relocate_layer_elements,
        send_frames_for_output, send_presentation_feedback_for_output, splice_adopted,
        wrap_animated_elements, DrmGlesRenderElements, DrmRenderElements, PresentTiming,
        RelocateLayer,
    },
    rounded::{
        ensure_rounded_program, roundable_windows, rounded_color_element_for, rounded_element_for,
        toplevel_surface_map,
    },
    runtime_bridge::BridgeServer,
    server::{ClientEvent, ClientState, GenesisState},
};

/// The standalone backend's configuration, from the CLI (see `main.rs`).
pub struct StandaloneConfig {
    pub socket_name: String,
    pub scale: f64,
    pub rotate: Transform,
    pub no_gles: bool,
    /// The Runtime pid passed with `--runtime-pid`, if any (Stage 4:
    /// the bridge socket then admits only that pid).
    pub runtime_pid: Option<u32>,
}

/// Parse `--scale N`: a fractional scale, greater than 0
/// (C3 — `1.5` is a valid scale; whole values behave exactly as
/// the old integer scale). Rejects zero, negative, non-finite,
/// and non-numeric values.
pub fn parse_scale(text: &str) -> Result<f64, String> {
    let scale: f64 = text
        .parse()
        .map_err(|_| format!("bad --scale {text:?}, expected a number > 0"))?;
    if !scale.is_finite() || scale <= 0.0 {
        return Err(format!("bad --scale {text:?}, expected a number > 0"));
    }
    Ok(scale)
}

/// Parse `--rotate DEG`: a static output rotation, 0/90/180/270.
pub fn parse_rotate(text: &str) -> Result<Transform, String> {
    match text {
        "0" => Ok(Transform::Normal),
        "90" => Ok(Transform::_90),
        "180" => Ok(Transform::_180),
        "270" => Ok(Transform::_270),
        _ => Err(format!("bad --rotate {text:?}, expected 0, 90, 180 or 270")),
    }
}

/// The standalone backend's renderer: GLES primary, Pixman fallback.
///
/// The enum exists so the dmabuf handler (on `GenesisState`, see
/// `server.rs`) can import client dmabufs into whichever renderer is
/// active, and so the render path can dispatch on the concrete
/// renderer type. The renderer lives in `GenesisState` (not in the
/// backend struct) for exactly that reason.
pub enum DrmRenderer {
    /// Boxed: the GLES renderer is ~6 KB, the Pixman one ~64 B —
    /// an unboxed variant would make every `DrmRenderer` 6 KB.
    Gles(Box<GlesRenderer>),
    Pixman(PixmanRenderer),
}

impl DrmRenderer {
    /// `gles` or `pixman`, for the `READY` marker.
    pub fn kind(&self) -> &'static str {
        match self {
            DrmRenderer::Gles(_) => "gles",
            DrmRenderer::Pixman(_) => "pixman",
        }
    }

    /// The dmabuf formats this renderer can import, for the dmabuf
    /// feedback and for the DRM compositor's scanout negotiation.
    pub fn dmabuf_formats(&self) -> FormatSet {
        match self {
            DrmRenderer::Gles(renderer) => renderer.dmabuf_formats(),
            DrmRenderer::Pixman(renderer) => renderer.dmabuf_formats(),
        }
    }

    /// Import a client dmabuf into this renderer, for later sampling.
    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            DrmRenderer::Gles(renderer) => {
                renderer.import_dmabuf(dmabuf, None)?;
                Ok(())
            }
            DrmRenderer::Pixman(renderer) => {
                renderer.import_dmabuf(dmabuf, None)?;
                Ok(())
            }
        }
    }
}

/// The dmabuf formats every claimed DRM device can import: the
/// intersection of the devices' `dmabuf_formats()` sets, for the
/// client-facing `zwp_linux_dmabuf_v1` feedback (HDMI defect 1).
///
/// A `Format` is one (fourcc, modifier) pair, so the set
/// intersection is per-format AND per-modifier: a tiled format the
/// secondary renderer cannot import (Intel Y-tiling on the GF65's
/// iGPU, which nouveau rejects and Pixman cannot map) is dropped
/// from the advertisement, and clients allocate a buffer every
/// renderer can import instead of one the secondary silently drops
/// from its scene. A single device's intersection is the set itself,
/// so single-GPU behaviour is unchanged.
///
/// There is deliberately no Linear-only fallback: each set IS the
/// renderer's importable set (Pixman hardcodes its formats x
/// Linear; GLES reports the EGL query result), so any `{code,
/// Linear}` pair common to all devices is already in the
/// intersection — a separate fallback could never add anything.
/// An empty intersection advertises the empty set and clients fall
/// back to SHM (correct, just not zero-copy).
fn intersect_dmabuf_formats(sets: &[FormatSet]) -> FormatSet {
    let mut sets = sets.iter();
    let Some(first) = sets.next() else {
        return FormatSet::default();
    };
    let mut acc = first.clone();
    for other in sets {
        acc = acc.intersection(other).cloned().collect();
        if acc.iter().next().is_none() {
            break;
        }
    }
    acc
}

/// The feedback formats for a primary renderer plus zero or more
/// secondary renderers: the intersection of all their format sets.
/// Split out from `rebuild_dmabuf_feedback` so the rebuild path's
/// core computation is unit-testable without a renderer: adding a
/// device narrows the set, removing one widens it again.
fn feedback_formats(primary: &FormatSet, secondaries: &[FormatSet]) -> FormatSet {
    let mut sets: Vec<FormatSet> = Vec::with_capacity(secondaries.len() + 1);
    sets.push(primary.clone());
    sets.extend(secondaries.iter().cloned());
    intersect_dmabuf_formats(&sets)
}

/// Rebuild the client-facing dmabuf feedback from the currently
/// claimed devices and push it to the advertised global (HDMI
/// defect 1, hotplug half).
///
/// Step 8 of `run_standalone` builds the feedback once from the
/// devices claimed at startup; a TV plugged in after boot is
/// claimed later (`claim_new_device`) and was never folded in, so
/// clients kept allocating Intel-tiled dmabufs the secondary
/// renderer drops. Call this whenever the device set changes —
/// after a hotplug claim and after a device removal — and the
/// intersection is recomputed and pushed to every client that
/// bound the default feedback (Smithay `set_default_feedback`
/// sends the new feedback to all known feedback objects and is a
/// no-op when nothing changed).
///
/// On first call (`state.dmabuf_global` is `None`, i.e. step 8)
/// the global is created; later calls update it in place. Clients
/// allocate against the feedback they received at surface
/// creation, so already-running apps pick the new feedback up on
/// relaunch (or on their next buffer allocation after the feedback
/// event); the shell, if on the SHM path, is unaffected either
/// way. A mode flip (`apply_display_mode_change`) needs no call:
/// it changes no device, so the intersection is unchanged.
/// Returns an error string when the formats cannot be read or the
/// feedback cannot be built — the caller decides whether that is
/// fatal (startup) or a `diag!` (hotplug).
fn rebuild_dmabuf_feedback(
    state: &mut GenesisState,
    devices: &[DrmDeviceState],
    dh: &DisplayHandle,
) -> Result<(), String> {
    let Some(main_device) = devices.first() else {
        return Err("no DRM devices claimed".to_string());
    };
    let main_device = main_device
        .device_fd
        .dev_id()
        .map_err(|err| format!("cannot read DRM device id: {err}"))?;
    state.screencopy_state.dmabuf_device = Some(main_device);
    let Some(primary_renderer) = state.drm_renderer.as_ref() else {
        return Err("no primary DRM renderer".to_string());
    };
    let mut secondary_formats: Vec<FormatSet> = Vec::with_capacity(devices.len().saturating_sub(1));
    for device in devices.iter().skip(1) {
        let Some(renderer) = device.renderer.as_ref() else {
            return Err(format!(
                "no renderer on secondary DRM device {}",
                device.dev_id
            ));
        };
        secondary_formats.push(renderer.dmabuf_formats());
    }
    let formats = feedback_formats(&primary_renderer.dmabuf_formats(), &secondary_formats);
    marker!(
        "DMABUF FEEDBACK devices={} formats={}",
        secondary_formats.len() + 1,
        formats.iter().count()
    );
    let feedback = DmabufFeedbackBuilder::new(main_device, formats)
        .build()
        .map_err(|err| format!("cannot build dmabuf feedback: {err}"))?;
    match &state.dmabuf_global {
        Some(global) => {
            state.dmabuf_state.set_default_feedback(global, &feedback);
        }
        None => {
            state.dmabuf_global = Some(
                state
                    .dmabuf_state
                    .create_global_with_default_feedback::<GenesisState>(dh, &feedback),
            );
        }
    }
    Ok(())
}

/// The GBM swapchain allocator behind the DRM compositor.
/// (`GbmAllocator<A>` is generic over the fd type `A`, wrapping a
/// `GbmDevice<A>` internally.)
type DrmSwapchain = GbmAllocator<DrmDeviceFd>;
/// The framebuffer exporter for GBM buffers.
type DrmExporter = GbmFramebufferExporter<DrmDeviceFd>;
/// The DRM compositor for the one output: GBM swapchain, GBM
/// framebuffer exporter, no per-frame user data, GBM on a DRM fd.
type GenesisDrmCompositor = DrmCompositor<DrmSwapchain, DrmExporter, (), DrmDeviceFd>;

/// One claimed DRM device: the `DrmDevice` + the GBM/EGL state behind
/// it, and the outputs claimed on it.
///
/// A device is opened once; outputs are claimed and released on it
/// over its lifetime (hotplug). The primary device is `devices[0]` in
/// [`DrmBackend`]; the primary output is its `outputs[0]`.
struct DrmDeviceState {
    /// The DRM device (modesetting, page-flip events). Dropping it
    /// closes the DRM fd, which releases DRM master — see the module
    /// docs. (The GBM device holds its own clone of the fd.)
    device: DrmDevice,
    /// The kernel device id, for matching udev events.
    dev_id: libc::dev_t,
    /// The DRM fd, kept so the GBM device and the dmabuf import node
    /// can be built from it. (The GBM device holds its own clone.)
    device_fd: DrmDeviceFd,
    /// The GBM device behind this device's swapchains. Shared by
    /// every output on this device (each output's compositor gets a
    /// fresh allocator/exporter from it — see `claim_output`).
    gbm: GbmDevice<DrmDeviceFd>,
    /// The EGL display the GLES renderer was created from, if any.
    /// Never read after construction: it is kept alive for as long
    /// as a GLES renderer lives on this device (the primary device's
    /// renderer is owned by `GenesisState`; the drop order in
    /// `StandaloneLoop` drops the state first).
    #[allow(dead_code)]
    egl_display: Option<EGLDisplay>,
    /// The renderer for this device's outputs. `None` on the primary
    /// device: its renderer lives in `GenesisState.drm_renderer`
    /// (the dmabuf handler imports client buffers into it).
    /// Secondary devices keep theirs here; P2 renders their outputs
    /// through it (see `render_drm`).
    renderer: Option<DrmRenderer>,
    /// The rounded-corner program compiled on this device's
    /// renderer, if any. A GL program lives in its renderer's
    /// context and is not valid on another device's renderer, so
    /// each device compiles its own (P2) — see
    /// `rounded::compile_rounded_program`. `None` on the primary
    /// device: its program lives in `GenesisState.rounded_program`.
    rounded_program: Option<GlesTexProgram>,
    /// Whether this device's rounded-corner program failed to
    /// compile: the device renders square and never retries.
    rounded_program_failed: bool,
    /// The color-conversion program compiled on this device's renderer
    /// (C17 — same per-renderer rule as the rounded program). `None`
    /// on the primary device: its program lives in
    /// `GenesisState.color_program`.
    color_program: Option<GlesTexProgram>,
    /// The combined rounded+color program on this device's renderer
    /// (C17). `None` on the primary device: its program lives in
    /// `GenesisState.rounded_color_program`.
    rounded_color_program: Option<GlesTexProgram>,
    /// Whether this device's color programs failed to compile: the
    /// device renders unconverted and never retries.
    color_program_failed: bool,
    /// Outputs claimed on this device, primary first within the device.
    outputs: Vec<DrmOutput>,
    /// The DRM notifier for this device, until its calloop source is
    /// inserted (see `drain_pending_notifiers`). `None` once inserted.
    notifier: Option<DrmDeviceNotifier>,
    /// The calloop token for this device's DRM notifier source, once
    /// inserted. `None` before insertion or after removal.
    notifier_token: Option<RegistrationToken>,
}

impl DrmDeviceState {
    /// Set the DPMS state of one of this device's outputs:
    /// `on = true` powers the panel on, `on = false` powers it off
    /// (DPMS Off). This is the hook the idle work calls:
    /// `poll_idle_outputs` (see `idle.rs`) reports a transition
    /// once, and the standalone loop applies it here. Any input
    /// wakes the display by the caller setting DPMS back on.
    pub fn set_dpms(&mut self, connector: connector::Handle, on: bool) -> Result<(), String> {
        let wanted = if on { "On" } else { "Off" };
        let properties = self
            .device
            .get_properties(connector)
            .map_err(|err| format!("DPMS: cannot read connector properties: {err}"))?;
        let map = properties
            .as_hashmap(&self.device)
            .map_err(|err| format!("DPMS: cannot resolve connector properties: {err}"))?;
        let Some(info) = map.get("DPMS") else {
            return Err("DPMS: connector has no DPMS property".to_string());
        };
        // The DPMS property is an enum (On/Standby/Suspend/Off, values
        // 0/1/2/3 by the KMS ABI); resolve the wanted name from the
        // enum rather than assuming the numeric value.
        let value = match info.value_type() {
            property::ValueType::Enum(values) => {
                let (raw_values, names) = values.values();
                names
                    .iter()
                    .zip(raw_values.iter())
                    .find(|(name, _)| name.name().to_string_lossy() == wanted)
                    .map(|(_, value)| *value)
                    .ok_or_else(|| format!("DPMS: no {wanted} value in DPMS enum"))?
            }
            _ => {
                return Err("DPMS: connector DPMS property is not an enum".to_string());
            }
        };
        self.device
            .set_property(connector, info.handle(), value)
            .map_err(|err| format!("DPMS: cannot set DPMS {wanted}: {err}"))?;
        if let Some(output) = self.outputs.iter_mut().find(|o| o.connector == connector) {
            output.dpms_on = on;
        }
        Ok(())
    }

    /// Whether DPMS currently has the given output's panel on.
    #[allow(dead_code)]
    pub fn dpms_on(&self, connector: connector::Handle) -> bool {
        self.outputs
            .iter()
            .find(|o| o.connector == connector)
            .map(|o| o.dpms_on)
            .unwrap_or(false)
    }
}

/// One claimed output on a device: its connector, CRTC, and mode, the
/// wl output it drives, and the DRM compositor presenting on it.
/// Dropping the compositor drops its surface, which clears the CRTC
/// (Smithay's `DrmSurface` drop) — releasing an output is a drop.
pub struct DrmOutput {
    /// The connector driving the output (for DPMS + the connector name).
    connector: connector::Handle,
    /// The CRTC driving the output.
    crtc: crtc::Handle,
    /// The output's mode (the mirror mode at claim — the common
    /// mode at startup, the primary's mode size on hotplug — or the
    /// connector's native mode when there is no common size). Read
    /// back by P2: the primary output's mode size is the mirror size
    /// a hotplugged connector joins at (see
    /// `DrmBackend::mirror_mode_size`). Re-modeset by P3 (extend):
    /// a switch changes this to the secondary's native / remembered
    /// / mirror mode (see `apply_display_mode_change`) — the
    /// primary's mode never changes after startup.
    mode: DrmMode,
    /// Every mode the connector reports (P3): the mode switch and
    /// the remembered-mode restore pick from this list, so a
    /// re-modeset never invents a mode the display did not report.
    modes: Vec<DrmMode>,
    /// The connector's native mode (preferred, else largest, else
    /// highest refresh — see `native_mode`): the mode a secondary
    /// output runs in extend when no mode is remembered for it.
    native_mode: DrmMode,
    /// The wl output this DRM output drives (the same object as the
    /// entry in `GenesisState.outputs`).
    output: Output,
    /// The DRM compositor: damage tracking, vsync, scanout, cursor plane.
    compositor: GenesisDrmCompositor,
    /// Whether DPMS currently has the panel on.
    dpms_on: bool,
    /// The connector's color capabilities, queried once at claim (C17):
    /// Colorspace enum, HDR metadata handle, max-bpc range, and the
    /// parsed EDID. `None` fields mean "leave that aspect alone".
    color_caps: ConnectorColorCaps,
    /// The connector color state last applied to this output (C17):
    /// the render path re-applies when `color_states` moves (the
    /// `color-set` bridge op), so the connector property tracks the
    /// shader target.
    applied_color_state: Option<ConnectorColorState>,
    /// Whether the connector advertises adaptive sync
    /// (`vrr_capable`, queried at claim into `color_caps`).
    vrr_capable: bool,
    /// The CRTC `VRR_ENABLED` property handle, when the CRTC
    /// exposes one. `None` means VRR can never be enabled here.
    vrr_prop: Option<property::Handle>,
    /// The VRR state last applied to the CRTC (`None` = never
    /// applied / unsupported, so the first apply always writes).
    vrr_applied: Option<bool>,
    /// Per-output frame pacing (HDMI mirror/extend decoupling):
    /// when the frame currently queued on this output was queued,
    /// awaiting its page-flip (VBlank). `None` when no flip is
    /// outstanding and the output may render. While `Some`, renders
    /// for THIS output are skipped/coalesced (see
    /// `frame_pacing_decision`) so a slow secondary (a 4K TV at
    /// 30 Hz, or a flip that never lands) can neither block the
    /// primary's render nor be re-rendered at pointer-motion rate.
    frame_pending_since: Option<Instant>,
    /// Damage arrived while a flip was outstanding: the latest
    /// scene must render once the flip lands, coalescing every
    /// intermediate motion/commit into that one frame.
    redraw_pending: bool,
    /// The `FRAME WATCHDOG` line for the current outstanding flip
    /// has been logged: bounded logging — one line per lost/late
    /// flip, never one per render round. Reset when a flip lands
    /// or a new frame queues.
    watchdog_logged: bool,
    /// Consecutive watchdog-recovery attempts for this output
    /// without a presented frame between them, for the recovery
    /// backoff. Reset by any VBlank.
    recovery_attempts: u32,
    /// Earliest instant the next watchdog recovery may run after a
    /// failed attempt (the backoff deadline). `None` when recovery
    /// is not in backoff.
    next_recovery_at: Option<Instant>,
}

impl DrmOutput {
    /// The connector's mode for a size, from its reported modes:
    /// its preferred mode at that size, else the highest refresh at
    /// that size. `None` when it reports no mode at that size (the
    /// caller keeps the current mode — the P2 §3(d) fallback).
    fn mode_for_size(&self, size: (u16, u16)) -> Option<DrmMode> {
        let modes: Vec<MirrorMode> = self.modes.iter().map(MirrorMode::from).collect();
        let want = mirror_mode_for_size(&modes, size)?;
        self.modes
            .iter()
            .find(|mode| MirrorMode::from(*mode) == want)
            .copied()
    }
}

/// What the render path may do with one output this round, from
/// its frame-pacing state (see `DrmOutput::frame_pending_since`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramePacing {
    /// No flip outstanding: render now.
    Render,
    /// A flip is outstanding and still within its budget: skip
    /// this output and coalesce the damage into the frame that
    /// renders when the flip lands.
    SkipCoalesce,
    /// A flip has been outstanding past its watchdog budget (the
    /// VBlank is late or lost): STILL skip — never render or queue
    /// over an outstanding flip. Smithay's `queue_frame` overwrites
    /// the queued frame while a flip is pending, so the old
    /// render-anyway watchdog advanced damage and buffer ages
    /// without scanout: alternating stale/blank buffers and cursor
    /// trails on the MacBook's LVDS + gmux/nouveau pair. The wait is
    /// logged once per flip; recovery is `WatchdogRecover`.
    WatchdogWait,
    /// A flip has been outstanding past the recovery budget: the
    /// VBlank is lost, not late. Reset the output (clear the
    /// surface, which drops Smithay's pending/queued frames,
    /// re-modeset, force full damage) and render one fresh frame —
    /// the only path that renders after a lost flip, and it renders
    /// onto a reset compositor, never over the outstanding flip.
    WatchdogRecover,
}

impl FramePacing {
    /// Whether this decision forbids collecting/rendering the
    /// output's scene this round (the collect itself imports client
    /// buffers into the device renderer, so a gated output must be
    /// skipped before the collect, not just before the queue).
    fn blocks_render(self) -> bool {
        matches!(self, FramePacing::SkipCoalesce | FramePacing::WatchdogWait)
    }
}

/// How long a queued frame may await its page-flip before the
/// watchdog names it late: three refresh periods, clamped to
/// [50 ms, 500 ms]. Three periods tolerates a flip landing a frame
/// late (and the render that queued it having started just after a
/// VBlank); the floor keeps a 240 Hz panel from watchdogging on
/// ordinary scheduling jitter, the ceiling keeps a 24 Hz TV's late
/// flip named inside half a second. An unknown refresh (0) assumes
/// 60 Hz. Crossing this budget only logs (once) and keeps waiting —
/// see `FramePacing::WatchdogWait`.
fn frame_watchdog_timeout(refresh_mhz: u32) -> Duration {
    let refresh_mhz = if refresh_mhz > 0 { refresh_mhz } else { 60_000 };
    // Three periods in nanoseconds, rounded to nearest so the
    // common rates land on exact millisecond budgets.
    let three_periods_ns =
        (3_000_000_000_000u64 + u64::from(refresh_mhz) / 2) / u64::from(refresh_mhz);
    Duration::from_nanos(three_periods_ns)
        .clamp(Duration::from_millis(50), Duration::from_millis(500))
}

/// How long a queued frame may await its page-flip before the
/// watchdog recovers the output by resetting it: thirty refresh
/// periods, clamped to [1 s, 2 s]. Deliberately far past the
/// watchdog budget — a reset blanks the output for a modeset, so it
/// must only fire when the VBlank is certainly lost (a gmux switch,
/// a DPMS/modeset race), never on a slow TV or scheduling jitter.
/// An unknown refresh (0) assumes 60 Hz.
fn frame_recovery_timeout(refresh_mhz: u32) -> Duration {
    let refresh_mhz = if refresh_mhz > 0 { refresh_mhz } else { 60_000 };
    let thirty_periods_ns =
        (30_000_000_000_000u64 + u64::from(refresh_mhz) / 2) / u64::from(refresh_mhz);
    Duration::from_nanos(thirty_periods_ns).clamp(Duration::from_secs(1), Duration::from_secs(2))
}

/// Backoff before the next watchdog recovery after a failed one:
/// 1 s doubling per consecutive failure, capped at 8 s, so a
/// permanently dead output resets at most once per backoff instead
/// of modeset-spamming. `attempts` is the consecutive-failure count
/// including the one just observed (1 = first failure).
fn recovery_backoff(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(3);
    Duration::from_secs(1u64 << shift)
}

/// Earliest instant the next watchdog recovery may run after an
/// attempt (failed OR successful): `now + recovery_backoff`. A
/// successful recovery used to set no deadline, so an output whose
/// VBlank stays lost after every reset re-modeset — blacking the
/// screen — once per recovery budget (1–2 s) forever. Bounding
/// the success path too spaces repeated resets 1 s, 2 s, 4 s,
/// then 8 s apart; any presented frame (VBlank) clears the
/// attempt count and the deadline, so a transient loss that
/// recovers and presents is never delayed. Pure — unit-tested.
fn next_recovery_deadline(now: Instant, attempts: u32) -> Instant {
    now + recovery_backoff(attempts)
}

/// The pacing decision for one output: `pending_age` is how long
/// its queued frame has awaited a page-flip (`None` = no flip
/// outstanding). Pure — the unit tests pin the boundaries. The
/// load-bearing invariant: no age, however large, returns a plain
/// render over an outstanding flip; past the recovery budget the
/// answer is a reset, not a render.
fn frame_pacing_decision(pending_age: Option<Duration>, refresh_mhz: u32) -> FramePacing {
    match pending_age {
        None => FramePacing::Render,
        Some(age) if age >= frame_recovery_timeout(refresh_mhz) => FramePacing::WatchdogRecover,
        Some(age) if age >= frame_watchdog_timeout(refresh_mhz) => FramePacing::WatchdogWait,
        Some(_) => FramePacing::SkipCoalesce,
    }
}

/// Backoff before retrying a failed primary render (boot-plugged
/// hardening): 100 ms doubling per consecutive failure, capped at
/// 2 s. Without it a persistently failing render (a modeset the
/// TV rejects, a dead flip) retries at client-commit rate — the
/// render-loop CPU spin behind the boot-plugged fans-loud crash.
/// `failures` is the consecutive-failure count including the one
/// just observed (1 = first failure).
fn render_retry_delay(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(5);
    Duration::from_millis((100u64 << shift).min(2_000))
}

impl DrmOutput {
    /// This output's refresh rate in millihertz, from its mode.
    fn refresh_mhz(&self) -> u32 {
        mode_refresh_mhz(&self.mode)
    }

    /// Gate one render of this output on its pacing state. On a
    /// blocking decision the damage is recorded in
    /// `redraw_pending` so the VBlank handler (or the watchdog
    /// timer) re-arms `needs_redraw` for exactly one coalesced
    /// frame. A recovery decision is downgraded to a wait while a
    /// previous recovery's backoff is still running.
    fn pacing_gate(&mut self, now: Instant) -> FramePacing {
        let decision = frame_pacing_decision(
            self.frame_pending_since
                .map(|since| now.saturating_duration_since(since)),
            self.refresh_mhz(),
        );
        let decision = match decision {
            FramePacing::WatchdogRecover if self.next_recovery_at.is_some_and(|at| now < at) => {
                FramePacing::WatchdogWait
            }
            other => other,
        };
        if decision.blocks_render() {
            self.redraw_pending = true;
        }
        decision
    }

    /// Record a queued frame: its flip is now outstanding.
    fn frame_queued(&mut self, now: Instant) {
        self.frame_pending_since = Some(now);
        self.redraw_pending = false;
        self.watchdog_logged = false;
    }

    /// The outstanding flip landed (VBlank): clear the pending
    /// state and report whether coalesced damage is waiting, so
    /// the caller can re-arm `needs_redraw`.
    fn frame_presented(&mut self) -> bool {
        self.frame_pending_since = None;
        self.watchdog_logged = false;
        self.recovery_attempts = 0;
        self.next_recovery_at = None;
        std::mem::take(&mut self.redraw_pending)
    }

    /// Abandon the outstanding-flip state without a VBlank
    /// (modeset, resume, session re-activation): pacing must not
    /// wait for a flip that will never report. Coalesced damage is
    /// kept — the caller re-arms `needs_redraw`. Smithay's own
    /// pending frame is the caller's modeset/reset to clear; if it
    /// survives, the next queued frame waits on it and the watchdog
    /// recovery is the backstop.
    fn abandon_flip(&mut self) {
        self.frame_pending_since = None;
        self.watchdog_logged = false;
        self.next_recovery_at = None;
    }

    /// Log the `FRAME WATCHDOG` line for the current outstanding
    /// flip, at most once per flip (bounded logging). Returns
    /// whether it logged.
    fn log_watchdog_once(&mut self, now: Instant) -> bool {
        if self.watchdog_logged {
            return false;
        }
        let Some(since) = self.frame_pending_since else {
            return false;
        };
        self.watchdog_logged = true;
        diag!(
            "FRAME WATCHDOG output={} flip outstanding {}ms (budget {}ms); waiting, not rendering over it",
            self.output.name(),
            now.saturating_duration_since(since).as_millis(),
            frame_watchdog_timeout(self.refresh_mhz()).as_millis()
        );
        true
    }

    /// When the watchdog next needs the loop awake for this
    /// output: the watchdog-budget deadline while the late flip is
    /// still unlogged, then the recovery deadline (or the recovery
    /// backoff deadline). Armed whenever a flip is outstanding —
    /// not only when damage coalesced — so a lost VBlank recovers
    /// even on an idle desktop. `None` when no flip is outstanding.
    fn watchdog_deadline(&self, now: Instant) -> Option<Instant> {
        let since = self.frame_pending_since?;
        if !self.watchdog_logged {
            let deadline = since + frame_watchdog_timeout(self.refresh_mhz());
            if now < deadline {
                return Some(deadline);
            }
            // Past the budget and unlogged: wake now to log it.
            return Some(now);
        }
        if let Some(at) = self.next_recovery_at {
            if now < at {
                return Some(at);
            }
        }
        Some(since + frame_recovery_timeout(self.refresh_mhz()))
    }
}

/// DRM devices skipped because they had no connected connector
/// with a mode — present at startup (or appearing on `Added`)
/// with nothing plugged in. The kernel device id is the key: a
/// udev `Changed` event carries only the id, not the node path, so
/// the path must be retained here for the claim on plug-in. A
/// device is either claimed (`DrmBackend::devices`) or skipped,
/// never both: claiming takes the entry out, and a `Removed`
/// event forgets it, so a stale path is never claimed for a reused
/// id. The bookkeeping is pure (no DRM calls) and unit-tested
/// below; the claim itself goes through `claim_new_device`, which
/// is DRM-coupled and not unit-testable.
#[derive(Default)]
struct SkippedDevices {
    entries: Vec<(libc::dev_t, PathBuf)>,
}

impl SkippedDevices {
    /// Remember a skipped device. Replaces any earlier entry for
    /// the same id — a re-skip means the newer path wins.
    fn retain(&mut self, dev_id: libc::dev_t, path: PathBuf) {
        if let Some(entry) = self.entries.iter_mut().find(|(id, _)| *id == dev_id) {
            entry.1 = path;
        } else {
            self.entries.push((dev_id, path));
        }
    }

    /// Take the retained entry for `dev_id`, if any — the caller
    /// claims the device. `None` when it was never skipped.
    fn take(&mut self, dev_id: libc::dev_t) -> Option<PathBuf> {
        let position = self.entries.iter().position(|(id, _)| *id == dev_id)?;
        Some(self.entries.remove(position).1)
    }

    /// Drop the retained entry for `dev_id` (device removed).
    /// A no-op when it was never skipped.
    fn forget(&mut self, dev_id: libc::dev_t) {
        self.entries.retain(|(id, _)| *id != dev_id);
    }
}

/// The standalone backend's mutable state, held in the loop data.
struct DrmBackend {
    /// The libseat session: opens devices, owns the VT. Never read
    /// after construction — it is kept alive for the loop's lifetime
    /// because dropping the session closes the seat.
    #[allow(dead_code)]
    session: LibSeatSession,
    /// Claimed DRM devices, in claim order. The primary device is
    /// `devices[0]`; the primary output is its `outputs[0]`. The loop
    /// never runs without at least one device and one output, and
    /// losing the primary output stops the loop (see `run_standalone`).
    devices: Vec<DrmDeviceState>,
    /// Devices skipped at startup (or on `Added`) for having no
    /// connected connector with a mode, by kernel device id — see
    /// `SkippedDevices`. A later udev `Changed` claims them when a
    /// cable is plugged in (after-boot plug-in); a `Removed`
    /// forgets them.
    skipped_devices: SkippedDevices,
    /// True while the session is paused (VT switched away): rendering
    /// is skipped until activation.
    paused: bool,
}

impl DrmBackend {
    /// The mirror mode's size: the primary output's mode size. A
    /// hotplugged connector joins the mirror at this size when it
    /// supports it (P2); the primary's mode never changes after
    /// startup, so the internal display is never re-modeset by a
    /// hotplug event. `(0, 0)` when there is no primary output —
    /// it matches no real mode, so a join with it falls back to the
    /// connector's native mode.
    fn mirror_mode_size(&self, primary_name: &str) -> (u16, u16) {
        self.devices
            .iter()
            .flat_map(|device| device.outputs.iter())
            .find(|output| output.output.name() == primary_name)
            .map(|output| output.mode.size())
            .unwrap_or((0, 0))
    }

    /// Abandon every output's outstanding-flip state (session
    /// re-activation, resume): flips queued before the pause will
    /// never report a VBlank, so pacing must not wait for one.
    /// Coalesced damage is kept — the caller re-arms `needs_redraw`.
    fn reset_frame_pacing(&mut self) {
        for device in &mut self.devices {
            for output in &mut device.outputs {
                output.abandon_flip();
            }
        }
    }

    /// The earliest watchdog deadline among outputs with a flip
    /// outstanding (see `DrmOutput::watchdog_deadline`).
    fn earliest_watchdog_deadline(&self, now: Instant) -> Option<Instant> {
        self.devices
            .iter()
            .flat_map(|device| device.outputs.iter())
            .filter_map(|output| output.watchdog_deadline(now))
            .min()
    }

    /// Find a device by kernel device id.
    fn device_mut(&mut self, dev_id: libc::dev_t) -> Option<&mut DrmDeviceState> {
        self.devices
            .iter_mut()
            .find(|device| device.dev_id == dev_id)
    }
}

/// The calloop loop data.
///
/// Field order matters for drop: `state` (which owns the GLES renderer)
/// drops before `drm` (which owns the EGL display the renderer was
/// created from).
struct StandaloneLoop {
    state: GenesisState,
    display: Display<GenesisState>,
    bridge: BridgeServer,
    /// logind transport (see `logind.rs`); `None` when there is
    /// no usable system bus (seatd session, no logind).
    logind: Option<LogindClient>,
    drm: DrmBackend,
    /// Wayland clients, kept alive for the connection's lifetime.
    clients: Vec<Client>,
    /// Set when the claimed output's device was removed: the loop stops
    /// and `run_standalone` reports it as a fatal error.
    output_lost: bool,
    /// Process start, for the startup budget record.
    started_at: Instant,
    /// When the Wayland socket was up (for `socket_up_ms`).
    socket_up_at: Option<Instant>,
    /// One calloop source per live bridge connection (see
    /// `sync_bridge_sources`): the loop must wake when a request
    /// arrives on an existing connection, not only on new ones.
    /// Keyed by the watch dup's own fd number, which is unique
    /// while the dup lives.
    bridge_sources: HashMap<RawFd, RegistrationToken>,
    /// DRM device ids whose notifier source still needs inserting.
    /// A device claimed on a hotplug `Added` event brings a
    /// notifier, but the udev callback has no loop handle to insert
    /// it with — so the callback records the device id here and the
    /// per-round callback (which does have the handle) drains the
    /// list (see `drain_pending_notifiers`).
    pending_notifiers: Vec<libc::dev_t>,
    /// Notifier tokens whose source still needs removing (their
    /// device was released on a hotplug `Removed` event). Drained
    /// with `pending_notifiers`.
    pending_notifier_removals: Vec<RegistrationToken>,
    /// The one-shot submenu hover timer's token (M3), if armed: the
    /// calloop `Timer` that wakes the loop at a pending submenu
    /// hover's deadline (see `arm_menu_hover_timer`). `None` while
    /// no hover is pending, so an idle compositor wakes for nothing.
    menu_timer_token: Option<RegistrationToken>,
    /// The one-shot slow-keys timer's token (C14), if armed: the
    /// calloop `Timer` that wakes the loop at the earliest pending
    /// slow-keys press's deadline (see `arm_slow_keys_timer`).
    /// `None` while slow keys are off or nothing is pending.
    slow_keys_timer_token: Option<RegistrationToken>,
    /// The one-shot power timer's token (C15), if armed: the calloop
    /// `Timer` that wakes the loop at a pending suspend's lock-grace
    /// deadline (see `arm_power_timer`). `None` while no suspend is
    /// pending, so an idle compositor wakes for nothing.
    power_timer_token: Option<RegistrationToken>,
    /// The number for the next wl output name (`SEVYN-2`,
    /// `SEVYN-3`, …). The primary is `SEVYN-1`; the counter only
    /// ever increases, so a name is never reused within a run.
    next_output_number: u32,
    /// Consecutive failed primary renders, for the retry backoff
    /// (see `render_retry_delay`). Reset by any successful round.
    render_failures: u32,
    /// Earliest instant the next render may run after a failure.
    /// `None` when no backoff is in effect.
    render_retry_at: Option<Instant>,
    /// The one-shot render-retry timer's token, if armed (see
    /// `arm_render_retry_timer`).
    render_retry_timer_token: Option<RegistrationToken>,
    /// The one-shot frame-pacing watchdog timer's token, if armed
    /// (see `arm_pacing_watchdog_timer`).
    pacing_timer_token: Option<RegistrationToken>,
}

/// Open a DRM device node through the session and wrap it in a
/// [`DrmDevice`]. `DrmDeviceFd::new` acquires DRM master for the fd.
/// The notifier is the calloop source for page-flip (VBlank) events.
fn open_drm_device(
    session: &mut LibSeatSession,
    path: &Path,
) -> Result<(DrmDevice, DrmDeviceFd, DrmDeviceNotifier), String> {
    let fd = session
        .open(path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK)
        .map_err(|err| format!("cannot open DRM device {}: {err:?}", path.display()))?;
    let device_fd = DrmDeviceFd::new(fd.into());
    let (device, notifier) = DrmDevice::new(device_fd.clone(), true)
        .map_err(|err| format!("cannot use DRM device {}: {err}", path.display()))?;
    Ok((device, device_fd, notifier))
}

/// A connected connector with a mode, picked from a device at startup
/// or on hotplug. `is_internal` names an internal panel
/// (eDP/LVDS/DSI) — the primary-output candidate (the choice is
/// inline in `run_standalone`, step 4).
struct PickedConnector {
    connector: connector::Handle,
    crtc: crtc::Handle,
    mode: DrmMode,
    /// Every mode the connector reports: the mirror-mode selection
    /// (P2) needs the full list, not just the native mode — and a
    /// hotplugged connector joins the mirror at the primary's mode
    /// size only when its list contains a mode at that size.
    modes: Vec<DrmMode>,
    physical_mm: Option<(u32, u32)>,
    is_internal: bool,
}

impl PickedConnector {
    /// Set this pick's mode to the connector's mode for the given
    /// size: its preferred mode at that size, else the highest
    /// refresh at that size. Returns `false` — and the pick keeps
    /// its current mode — when the connector reports no mode at
    /// that size. Used for the mirror size at claim (P2) and for a
    /// remembered mode on re-plug in extend (P3).
    fn apply_mode_size(&mut self, size: (u16, u16)) -> bool {
        let modes: Vec<MirrorMode> = self.modes.iter().map(MirrorMode::from).collect();
        let Some(want) = mirror_mode_for_size(&modes, size) else {
            return false;
        };
        let Some(mode) = self
            .modes
            .iter()
            .find(|mode| MirrorMode::from(*mode) == want)
        else {
            return false;
        };
        self.mode = *mode;
        true
    }
}

impl PickedConnector {
    /// The wl output description for this pick: the mode size and
    /// refresh from the pick, the caller's name/scale/rotate, and
    /// the caller's `location` — the P1 mirror location (0, 0), or
    /// the P3 extend position beside the primary (see
    /// `location_for_pick`).
    fn output_spec<'a>(
        &'a self,
        name: &'a str,
        scale: f64,
        rotate: Transform,
        location: Point<i32, Logical>,
    ) -> output_mod::OutputSpec<'a> {
        let (mode_w, mode_h) = self.mode.size();
        output_mod::OutputSpec {
            physical_size: Size::from((mode_w as i32, mode_h as i32)),
            scale,
            transform: rotate,
            physical_mm: self.physical_mm,
            refresh: mode_refresh_mhz(&self.mode) as i32,
            model: "Genesis DRM output",
            name,
            location,
        }
    }
}

/// A CRTC for a connector: the first encoder's, else the first CRTC on
/// the device — skipping any CRTC already driving another output. Two
/// outputs cannot share a CRTC, so the second connector on a device
/// needs a free pipe (the GF65's Intel GPU has three).
fn pick_crtc(
    device: &DrmDevice,
    crtcs: &[crtc::Handle],
    info: &connector::Info,
    used_crtcs: &HashSet<crtc::Handle>,
) -> Option<crtc::Handle> {
    let from_encoders = info.encoders().iter().find_map(|encoder| {
        let crtc = device.get_encoder(*encoder).ok()?.crtc()?;
        if used_crtcs.contains(&crtc) {
            None
        } else {
            Some(crtc)
        }
    });
    from_encoders.or_else(|| {
        crtcs
            .iter()
            .find(|crtc| !used_crtcs.contains(crtc))
            .copied()
    })
}

/// A connector mode reduced to what mirror selection needs: size,
/// refresh, and whether it is the connector's preferred mode.
/// `DrmMode` wraps the raw `drm_mode_modeinfo` and has no public
/// constructor, so the selection logic works on this plain struct
/// and converts at the boundary — which also keeps the selection
/// unit-testable without a DRM device. Two connectors' `DrmMode`s
/// for "the same" mode differ in clock and blanking timings, so
/// modes are never compared with `==`: only by size (and, within a
/// size, by refresh / preferred).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MirrorMode {
    width: u16,
    height: u16,
    refresh: u32,
    preferred: bool,
}

impl From<&DrmMode> for MirrorMode {
    fn from(mode: &DrmMode) -> Self {
        let (width, height) = mode.size();
        Self {
            width,
            height,
            refresh: mode.vrefresh(),
            preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
        }
    }
}

/// Pick the mirror size for a set of claimed connectors (HDMI
/// §3(d)). `connectors` is one `(modes, is_internal, native_size)`
/// per claimed connector, primary first: the connector's reported
/// modes, whether it is an internal panel, and the size of the mode
/// it would use on its own (its native mode).
///
/// - No external connector: the primary's native size — a single
///   output keeps exactly today's behaviour.
/// - Otherwise: the largest size every connector supports (by
///   area), preferring the first external connector's preferred
///   mode's size when it is in the intersection.
/// - `None` when the size intersection is empty: each connector
///   keeps its native mode and the external display scales (the
///   §3(d) fallback).
fn pick_mirror_size(connectors: &[(&[MirrorMode], bool, (u16, u16))]) -> Option<(u16, u16)> {
    let (_, _, native_size) = connectors.first()?;
    if !connectors.iter().any(|(_, is_internal, _)| !is_internal) {
        return Some(*native_size);
    }
    let mut common: HashSet<(u16, u16)> = connectors[0]
        .0
        .iter()
        .map(|mode| (mode.width, mode.height))
        .collect();
    for (modes, _, _) in &connectors[1..] {
        let sizes: HashSet<(u16, u16)> =
            modes.iter().map(|mode| (mode.width, mode.height)).collect();
        common.retain(|size| sizes.contains(size));
    }
    if common.is_empty() {
        return None;
    }
    let external_preferred = connectors
        .iter()
        .find(|(_, is_internal, _)| !is_internal)
        .and_then(|(modes, _, _)| modes.iter().find(|mode| mode.preferred))
        .map(|mode| (mode.width, mode.height));
    if let Some(size) = external_preferred {
        if common.contains(&size) {
            return Some(size);
        }
    }
    common
        .into_iter()
        .max_by_key(|(width, height)| (u32::from(*width) * u32::from(*height), *width, *height))
}

/// The mode for a mirror size, from one connector's modes: its
/// preferred mode at that size, else the highest refresh at that
/// size. `None` when the connector reports no mode at that size —
/// the caller keeps the connector's native mode.
fn mirror_mode_for_size(modes: &[MirrorMode], size: (u16, u16)) -> Option<MirrorMode> {
    modes
        .iter()
        .filter(|mode| (mode.width, mode.height) == size)
        .max_by_key(|mode| (mode.preferred, mode.refresh))
        .copied()
}

/// A connector's native mode: the preferred mode, else the largest by
/// area (ties: the highest refresh).
fn native_mode(info: &connector::Info) -> DrmMode {
    *info
        .modes()
        .iter()
        .max_by_key(|mode| {
            let (w, h) = mode.size();
            let preferred = mode.mode_type().contains(ModeTypeFlags::PREFERRED);
            (preferred, w as u32 * h as u32, mode.vrefresh())
        })
        .expect("modes is non-empty")
}

/// Pick every connected connector with a mode on a device, skipping
/// CRTCs already in use (by this or another output on the device).
/// Used at startup (claim all) and on hotplug re-probe (claim the
/// newly connected ones). `force_probe` re-asks the kernel for the
/// connector state — `true` on hotplug re-probe (the status may have
/// changed since the last query), `false` at startup (fresh state).
fn pick_all_outputs(
    device: &DrmDevice,
    used_crtcs: &HashSet<crtc::Handle>,
    force_probe: bool,
) -> Result<Vec<PickedConnector>, String> {
    let resources = device
        .resource_handles()
        .map_err(|err| format!("cannot list DRM resources: {err}"))?;
    let mut picks = Vec::new();
    let mut used = used_crtcs.clone();
    for handle in resources.connectors() {
        let info = match device.get_connector(*handle, force_probe) {
            Ok(info) => info,
            Err(err) => {
                diag!("cannot read connector {handle:?}: {err}");
                continue;
            }
        };
        if info.state() != connector::State::Connected {
            continue;
        }
        if info.modes().is_empty() {
            diag!("connector {handle:?} is connected but reports no modes");
            continue;
        }
        let Some(crtc) = pick_crtc(device, resources.crtcs(), &info, &used) else {
            diag!("connector {handle:?} has no free CRTC (all pipes in use)");
            continue;
        };
        used.insert(crtc);
        let mode = native_mode(&info);
        let is_internal = matches!(
            info.interface(),
            connector::Interface::EmbeddedDisplayPort
                | connector::Interface::LVDS
                | connector::Interface::DSI
        );
        picks.push(PickedConnector {
            connector: *handle,
            crtc,
            mode,
            modes: info.modes().to_vec(),
            physical_mm: info.size(),
            is_internal,
        });
    }
    Ok(picks)
}

/// The mirror size for a set of picks (P2): [`pick_mirror_size`]
/// over the picks' mode lists, primary first. Used at startup, over
/// every claimed connector on every device, before any output is
/// claimed — the picks' modes are rewritten to it by the caller.
fn pick_mirror_size_for_picks<'a>(
    picks: impl Iterator<Item = &'a PickedConnector>,
) -> Option<(u16, u16)> {
    let picks: Vec<&PickedConnector> = picks.collect();
    let converted: Vec<Vec<MirrorMode>> = picks
        .iter()
        .map(|pick| pick.modes.iter().map(MirrorMode::from).collect())
        .collect();
    let connectors: Vec<(&[MirrorMode], bool, (u16, u16))> = picks
        .iter()
        .zip(converted.iter())
        .map(|(pick, modes)| (modes.as_slice(), pick.is_internal, pick.mode.size()))
        .collect();
    pick_mirror_size(&connectors)
}

/// An opened DRM device that yielded at least one connected
/// connector at startup: the device, its fd, its notifier (until
/// its calloop source is inserted), and its picks.
struct OpenedDevice {
    dev_id: libc::dev_t,
    path: PathBuf,
    device: DrmDevice,
    device_fd: DrmDeviceFd,
    notifier: DrmDeviceNotifier,
    picks: Vec<PickedConnector>,
}

/// Which renderer a DRM device gets. `Pixman` carries the reason
/// for the log marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RendererPolicy {
    Gles,
    Pixman(&'static str),
}

/// The renderer policy for one device, from its kernel driver name
/// (`None` when sysfs does not say) and the forced-off flag. Pure —
/// the unit tests pin it.
///
/// `nouveau` never gets GLES. On the 2012 MacBook Pro the HDMI
/// output lives on the GT 650M/nouveau while the panel is HD 4000;
/// connecting the TV was fine, but opening an app — the first
/// toplevel whose dmabuf the secondary renderer imports and whose
/// rounded/color programs it compiles — killed the compositor.
/// Handled GL errors in this path are already non-fatal, so the
/// kill is a native Mesa/nouveau crash on import/compile, which no
/// `Result` can catch. The fail-safe is to never hand nouveau a GL
/// context at all: its outputs render through Pixman (CPU), client
/// buffers are mapped, not GL-imported, and no custom program is
/// compiled there. The dmabuf-feedback intersection with Pixman's
/// Linear-only formats keeps clients allocating buffers Pixman can
/// map. Every other driver keeps GLES (the GF65's single iGPU is
/// untouched); an unknown driver keeps GLES too — only the proven
/// killer is fenced off.
fn renderer_policy(driver: Option<&str>, no_gles: bool) -> RendererPolicy {
    if no_gles {
        return RendererPolicy::Pixman("gles-disabled");
    }
    match driver {
        Some("nouveau") => RendererPolicy::Pixman("nouveau-failsafe"),
        _ => RendererPolicy::Gles,
    }
}

/// The kernel driver name for a DRM node (`/dev/dri/card1` →
/// `nouveau` / `i915` / …), from the sysfs driver symlink.
/// `None` when the node has no sysfs entry or no driver bound —
/// the policy then keeps GLES.
fn drm_driver_name(path: &Path) -> Option<String> {
    let node = path.file_name()?;
    let link = Path::new("/sys/class/drm")
        .join(node)
        .join("device")
        .join("driver");
    let target = std::fs::read_link(link).ok()?;
    target.file_name()?.to_str().map(str::to_string)
}

/// Create the renderer for a GBM device: GLES primary, Pixman
/// fallback — and Pixman unconditionally on `nouveau` (see
/// `renderer_policy`). Returns the renderer and the EGL display to
/// keep alive while a GLES renderer lives (`None` for Pixman).
fn create_renderer(
    gbm: &GbmDevice<DrmDeviceFd>,
    no_gles: bool,
    path: &Path,
) -> Result<(DrmRenderer, Option<EGLDisplay>), String> {
    let driver = drm_driver_name(path);
    match renderer_policy(driver.as_deref(), no_gles) {
        RendererPolicy::Gles => match create_gles_renderer(gbm) {
            Ok((renderer, display)) => {
                return Ok((DrmRenderer::Gles(Box::new(renderer)), Some(display)))
            }
            Err(err) => {
                diag!("GLES renderer init failed ({err}); falling back to Pixman");
            }
        },
        RendererPolicy::Pixman(reason) => {
            marker!(
                "RENDERER FAILSAFE path={} driver={} renderer=pixman reason={reason}",
                path.display(),
                driver.as_deref().unwrap_or("unknown")
            );
        }
    }
    let renderer =
        PixmanRenderer::new().map_err(|err| format!("Pixman renderer init failed: {err:?}"))?;
    Ok((DrmRenderer::Pixman(renderer), None))
}

fn create_gles_renderer(
    gbm: &GbmDevice<DrmDeviceFd>,
) -> Result<(GlesRenderer, EGLDisplay), String> {
    let display = unsafe { EGLDisplay::new(gbm.clone()) }
        .map_err(|err| format!("EGL display on GBM failed: {err}"))?;
    let context = EGLContext::new(&display).map_err(|err| format!("EGL context failed: {err}"))?;
    let renderer = unsafe { GlesRenderer::new(context) }
        .map_err(|err| format!("GlesRenderer failed: {err}"))?;
    Ok((renderer, display))
}

/// Render one frame through the DRM compositor, if there is damage.
/// Returns `true` when a frame was queued (page-flip scheduled).
/// The renderer is taken out of the state for the render and put back
/// afterwards: the borrow cannot overlap the state's own borrow.
///
/// A pending capture is served after the presented frame, even when
/// the frame itself failed or was empty: the offscreen render is
/// independent of the DRM compositor's damage tracker and page-flip
/// queue, so a capture request always gets its reply.
/// Render one frame through the DRM compositor, if there is damage.
/// Returns `true` when a frame was queued on any output
/// (page-flip scheduled). The renderer is taken out of the state for
/// the render and put back afterwards: the borrow cannot overlap the
/// state's own borrow.
///
/// P2 (mirror): the scene is collected once per renderer — for the
/// primary output — and the same element list is presented on every
/// claimed output of that renderer's device (see `render_with` and
/// the `render_device_*` helpers). Layer surfaces live only on the
/// primary output's layer map, so collecting per output would leave
/// the shell (wallpaper, top bar, dock) off the external display;
/// the primary's scene is the whole desktop, and every output shows
/// it. A secondary output's render failure is logged and skipped,
/// never fatal — the internal display is never disturbed by the
/// external one (HDMI §3(b)).
///
/// P3 (extend): each output renders its own scene, collected per
/// output (see `collect_drm_scene`) — the part of the desktop that
/// overlaps it. The primary's output is still the failure that
/// propagates; a secondary's collect/render failure is logged and
/// skipped, never fatal.
///
/// Frame callbacks and presentation feedback are NOT sent here:
/// queueing a frame is not presenting it. Each output's VBlank
/// handler sends them for the surfaces visible on that output
/// (`send_frames_for_output`), so a client is released by the
/// scanout of a frame it is actually in, at that output's rate —
/// not by another output queueing, and not before any flip lands.
///
/// A pending capture is served after the presented frame, even when
/// the frame itself failed or was empty: the offscreen render is
/// independent of the DRM compositor's damage tracker and page-flip
/// queue, so a capture request always gets its reply. The capture
/// renders the primary's scene only.
fn render_drm(data: &mut StandaloneLoop) -> Result<bool, Box<dyn std::error::Error>> {
    let StandaloneLoop { state, drm, .. } = data;
    // C9: advance the animation clock once per round, before any
    // collect — progress is a pure function of wall-clock time, and
    // while any animation is active `needs_redraw` stays set (see
    // `advance_animations`). Runs even while paused, so an animation
    // completes on schedule rather than freezing with the panel off.
    state.advance_animations();
    if drm.paused {
        crate::capture::fail_pending_capture(state, "output paused");
        crate::screencopy::fail_pending_screencopy(state);
        return Ok(false);
    }
    // Mirror fast path (HDMI decoupling): when every enabled
    // output's previous flip is still outstanding (and none is due
    // watchdog recovery), skip the whole round — including the
    // shared scene collect, which is the expensive part a
    // pointer-motion storm would otherwise pay per motion while
    // presenting nothing, and which imports client buffers into
    // each device renderer. Damage coalesces in each output's
    // `redraw_pending`; the first VBlank (or the watchdog timer)
    // re-arms exactly one frame with the latest scene.
    // Capture/screencopy requests are exempt: they render
    // offscreen and must always get their reply. Extend mode
    // gates per output before its collect instead (below), since
    // one output may be ready while another is not.
    if !state.display_mode.is_extend()
        && state.capture_request.is_none()
        && !state.screencopy_state.has_pending_frames()
    {
        let now = Instant::now();
        let mut any_enabled = false;
        let mut all_pending = true;
        for device in drm.devices.iter_mut() {
            for output in device.outputs.iter_mut() {
                if !state.output_enabled(&output.output) {
                    continue;
                }
                any_enabled = true;
                let decision = output.pacing_gate(now);
                if decision == FramePacing::WatchdogWait {
                    output.log_watchdog_once(now);
                }
                if !decision.blocks_render() {
                    all_pending = false;
                }
            }
        }
        if any_enabled && all_pending {
            state.needs_redraw = false;
            return Ok(false);
        }
    }
    // Lock engage / lock-surface commit / unlock (and every round
    // a lock confirmation is still pending) owe a full-damage
    // frame on every output: clearing the buffer ages makes the
    // damage trackers report the whole output, so the locked
    // scene can never be skipped as an empty frame and stall the
    // confirmation (GF65 black-with-cursor, 2026-12-13).
    if state.take_lock_full_damage() {
        for device in drm.devices.iter_mut() {
            for output in device.outputs.iter_mut() {
                output.compositor.reset_buffer_ages();
            }
        }
        if state.is_locked() {
            marker!(
                "LOCK FRAME backend=drm full_damage=true confirm_pending={}",
                state.lock_confirmation_pending()
            );
        }
    }
    let Some(primary_device) = drm.devices.first_mut() else {
        crate::capture::fail_pending_capture(state, "no output");
        crate::screencopy::fail_pending_screencopy(state);
        return Ok(false);
    };
    // C17: re-evaluate HDR signalling for the round (a description
    // change, map/unmap, or destroy is picked up on the next frame),
    // then apply any color state that moved since the last frame.
    reevaluate_hdr_signalling(state);
    apply_pending_color_states(state, &primary_device.device, &mut primary_device.outputs);
    apply_pending_vrr(state, &primary_device.device, &mut primary_device.outputs);
    let Some((primary_output, extra_outputs)) = primary_device.outputs.split_first_mut() else {
        crate::capture::fail_pending_capture(state, "no output");
        crate::screencopy::fail_pending_screencopy(state);
        return Ok(false);
    };
    let Some(renderer) = state.drm_renderer.take() else {
        crate::capture::fail_pending_capture(state, "no renderer");
        crate::screencopy::fail_pending_screencopy(state);
        return Ok(false);
    };
    // The primary output's wl output, for the capture pass (the
    // capture always renders the primary's scene).
    let primary_wl = state.output.clone();
    let mut presented_any = false;
    let mut presented_primary = false;
    // The primary render's error propagates, as before: a frame
    // collect failure or a primary present failure is the render
    // error for the round. Secondary outputs never propagate (see
    // the `render_device_*` helpers).
    let mut primary_result: Result<(), Box<dyn std::error::Error>> = Ok(());
    // Defect-2 diagnostic (optional, off by default): time the
    // primary render and each secondary device render, so the log
    // names the slow renderer with numbers instead of a guess.
    let render_timing = std::env::var("SEVYN_RENDER_TIMING")
        .map(|v| v == "1")
        .unwrap_or(false);
    let primary_started = Instant::now();
    match renderer {
        DrmRenderer::Gles(mut renderer) => {
            // Polish surface (b): compile the rounded-corner program on
            // the first frame (lazy — the renderer is created above).
            ensure_rounded_program(state, &mut renderer);
            let program = state.rounded_program.clone();
            // C17: compile the color programs on the first frame too
            // (same lazy rule — the renderer is created above).
            ensure_color_programs(state, &mut renderer);
            let color_program = state.color_program.clone();
            let rounded_color_program = state.rounded_color_program.clone();
            // The frame and the capture collect independently, as
            // before: a frame collect failure propagates as the render
            // error, while a capture collect failure becomes the
            // capture's error reply.
            if state.display_mode.is_extend() {
                // P3 (extend): each output renders its own scene —
                // the part of the desktop that overlaps it. The
                // primary's collect/render failure propagates; a
                // secondary's is logged and skipped, never fatal.
                for (index, output) in std::iter::once(&mut *primary_output)
                    .chain(extra_outputs.iter_mut())
                    .enumerate()
                {
                    let is_primary = index == 0;
                    let wl = output.output.clone();
                    // Phase C2: a disabled output is powered off
                    // and unmapped — nothing is presented to it.
                    if !state.output_enabled(&wl) {
                        continue;
                    }
                    // Frame pacing: a flip still outstanding on this
                    // output skips even the scene collect (the collect
                    // imports client buffers into this renderer) —
                    // the damage coalesces into the frame after the
                    // flip lands. A watchdog-wait logs once and also
                    // skips: never render over an outstanding flip.
                    let decision = output.pacing_gate(Instant::now());
                    if decision == FramePacing::WatchdogWait {
                        output.log_watchdog_once(Instant::now());
                    }
                    if decision.blocks_render() {
                        continue;
                    }
                    match collect_drm_elements_gles(
                        state,
                        &mut renderer,
                        program.as_ref(),
                        color_program.as_ref(),
                        rounded_color_program.as_ref(),
                        &wl,
                        true,
                    ) {
                        Ok(elements) => match render_output(
                            output,
                            &mut *renderer,
                            &elements,
                            state.cursor_hidden,
                            state.is_locked(),
                        ) {
                            Ok(true) => {
                                presented_any = true;
                                if is_primary {
                                    presented_primary = true;
                                }
                            }
                            Ok(false) => {}
                            Err(err) => {
                                if is_primary {
                                    primary_result = Err(err);
                                } else {
                                    diag!("render failed on output {}: {err}", output.output.name())
                                }
                            }
                        },
                        Err(err) => {
                            if is_primary {
                                primary_result = Err(err);
                            } else {
                                diag!(
                                    "cannot collect scene for output {}: {err}",
                                    output.output.name()
                                )
                            }
                        }
                    }
                }
            } else {
                match collect_drm_elements_gles(
                    state,
                    &mut renderer,
                    program.as_ref(),
                    color_program.as_ref(),
                    rounded_color_program.as_ref(),
                    &primary_wl,
                    true,
                ) {
                    Ok(elements) => {
                        match render_output(
                            primary_output,
                            &mut *renderer,
                            &elements,
                            state.cursor_hidden,
                            state.is_locked(),
                        ) {
                            Ok(true) => {
                                presented_primary = true;
                                presented_any = true;
                            }
                            Ok(false) => {}
                            Err(err) => primary_result = Err(err),
                        }
                        for output in extra_outputs.iter_mut() {
                            // Phase C2: a disabled output is powered
                            // off — nothing is presented to it (mirror
                            // re-uses the primary's elements).
                            if !state.output_enabled(&output.output) {
                                continue;
                            }
                            match render_output(
                                output,
                                &mut *renderer,
                                &elements,
                                state.cursor_hidden,
                                state.is_locked(),
                            ) {
                                Ok(true) => presented_any = true,
                                Ok(false) => {}
                                Err(err) => {
                                    diag!("render failed on output {}: {err}", output.output.name())
                                }
                            }
                        }
                    }
                    Err(err) => primary_result = Err(err),
                }
            }
            if let Some(request) = state.capture_request.take() {
                match collect_drm_elements_gles(
                    state,
                    &mut renderer,
                    program.as_ref(),
                    color_program.as_ref(),
                    rounded_color_program.as_ref(),
                    &primary_wl,
                    true,
                ) {
                    Ok(elements) => run_capture_drm::<
                        GlesRenderer,
                        GlesTexture,
                        DrmGlesRenderElements,
                    >(state, &mut *renderer, request, &elements),
                    Err(err) => crate::capture::resolve_capture(
                        state,
                        request,
                        Err(format!("capture failed: cannot collect scene: {err}")),
                    ),
                }
            }
            // Phase C1: serve pending screencopy frames (each output
            // with pending frames gets its own scene collect +
            // offscreen render, on the primary device's renderer).
            run_screencopy_drm::<GlesRenderer, GlesTexture, DrmGlesRenderElements, _>(
                state,
                &mut renderer,
                |state, renderer, output| {
                    collect_drm_elements_gles(
                        state,
                        renderer,
                        program.as_ref(),
                        color_program.as_ref(),
                        rounded_color_program.as_ref(),
                        output,
                        false,
                    )
                },
            );
            state.drm_renderer = Some(DrmRenderer::Gles(renderer));
        }
        DrmRenderer::Pixman(mut renderer) => {
            if state.display_mode.is_extend() {
                // P3 (extend): each output renders its own scene —
                // see the GLES arm above.
                for (index, output) in std::iter::once(&mut *primary_output)
                    .chain(extra_outputs.iter_mut())
                    .enumerate()
                {
                    let is_primary = index == 0;
                    let wl = output.output.clone();
                    // Phase C2: a disabled output is powered off
                    // and unmapped — nothing is presented to it.
                    if !state.output_enabled(&wl) {
                        continue;
                    }
                    // Frame pacing: a flip still outstanding on this
                    // output skips even the scene collect (the collect
                    // imports client buffers into this renderer) —
                    // the damage coalesces into the frame after the
                    // flip lands. A watchdog-wait logs once and also
                    // skips: never render over an outstanding flip.
                    let decision = output.pacing_gate(Instant::now());
                    if decision == FramePacing::WatchdogWait {
                        output.log_watchdog_once(Instant::now());
                    }
                    if decision.blocks_render() {
                        continue;
                    }
                    match collect_drm_elements(state, &mut renderer, &wl, true) {
                        Ok(elements) => match render_output(
                            output,
                            &mut renderer,
                            &elements,
                            state.cursor_hidden,
                            state.is_locked(),
                        ) {
                            Ok(true) => {
                                presented_any = true;
                                if is_primary {
                                    presented_primary = true;
                                }
                            }
                            Ok(false) => {}
                            Err(err) => {
                                if is_primary {
                                    primary_result = Err(err);
                                } else {
                                    diag!("render failed on output {}: {err}", output.output.name())
                                }
                            }
                        },
                        Err(err) => {
                            if is_primary {
                                primary_result = Err(err);
                            } else {
                                diag!(
                                    "cannot collect scene for output {}: {err}",
                                    output.output.name()
                                )
                            }
                        }
                    }
                }
            } else {
                match collect_drm_elements(state, &mut renderer, &primary_wl, true) {
                    Ok(elements) => {
                        match render_output(
                            primary_output,
                            &mut renderer,
                            &elements,
                            state.cursor_hidden,
                            state.is_locked(),
                        ) {
                            Ok(true) => {
                                presented_primary = true;
                                presented_any = true;
                            }
                            Ok(false) => {}
                            Err(err) => primary_result = Err(err),
                        }
                        for output in extra_outputs.iter_mut() {
                            // Phase C2: a disabled output is powered
                            // off — nothing is presented to it (mirror
                            // re-uses the primary's elements).
                            if !state.output_enabled(&output.output) {
                                continue;
                            }
                            match render_output(
                                output,
                                &mut renderer,
                                &elements,
                                state.cursor_hidden,
                                state.is_locked(),
                            ) {
                                Ok(true) => presented_any = true,
                                Ok(false) => {}
                                Err(err) => {
                                    diag!("render failed on output {}: {err}", output.output.name())
                                }
                            }
                        }
                    }
                    Err(err) => primary_result = Err(err),
                }
            }
            if let Some(request) = state.capture_request.take() {
                match collect_drm_elements(state, &mut renderer, &primary_wl, true) {
                    Ok(elements) => run_capture_drm::<
                        PixmanRenderer,
                        pixman::Image<'static, 'static>,
                        DrmRenderElements<PixmanRenderer>,
                    >(state, &mut renderer, request, &elements),
                    Err(err) => crate::capture::resolve_capture(
                        state,
                        request,
                        Err(format!("capture failed: cannot collect scene: {err}")),
                    ),
                }
            }
            // Phase C1: serve pending screencopy frames (see the GLES
            // arm above).
            run_screencopy_drm::<
                PixmanRenderer,
                pixman::Image<'static, 'static>,
                DrmRenderElements<PixmanRenderer>,
                _,
            >(state, &mut renderer, |state, renderer, output| {
                collect_drm_elements(state, renderer, output, false)
            });
            state.drm_renderer = Some(DrmRenderer::Pixman(renderer));
        }
    }
    // Secondary devices: each renders the same scene through its own
    // renderer (see the `render_device_*` helpers). Their errors are
    // logged there, never propagated — and a panic in a secondary
    // render (a driver-binding assertion, say) is caught and the
    // device disabled, so the external GPU can never take the
    // internal display down with it. A native crash cannot be
    // caught; that is what the nouveau Pixman fail-safe is for.
    let primary_ms = primary_started.elapsed().as_millis();
    let mut secondary_ms: Vec<u128> = Vec::new();
    for device_state in drm.devices.iter_mut().skip(1) {
        let Some(renderer) = device_state.renderer.take() else {
            continue;
        };
        let device_started = Instant::now();
        let dev_id = device_state.dev_id;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut renderer = renderer;
            let presented = match &mut renderer {
                DrmRenderer::Gles(renderer) => render_device_gles(state, device_state, renderer),
                DrmRenderer::Pixman(renderer) => {
                    render_device_pixman(state, device_state, renderer)
                }
            };
            (renderer, presented)
        }));
        match outcome {
            Ok((renderer, presented)) => {
                if presented {
                    presented_any = true;
                }
                device_state.renderer = Some(renderer);
            }
            Err(_) => {
                // The renderer was dropped by the unwind; leaving
                // `device_state.renderer` empty disables the device
                // for the rest of the run (its outputs freeze on
                // their last frame / clear on release). The primary
                // device and the session continue.
                marker!(
                    "SECONDARY RENDER PANIC device={dev_id} disabled=true primary_continues=true"
                );
            }
        }
        if render_timing {
            secondary_ms.push(device_started.elapsed().as_millis());
        }
    }
    if render_timing {
        diag!(
            "render timing primary_ms={} secondary_ms={:?}",
            primary_ms,
            secondary_ms
        );
    }
    // The primary render's error propagates (as before), and
    // `needs_redraw` stays set so the next round retries. Frame
    // callbacks / presentation feedback are the VBlank handler's,
    // per output — a queued frame has not presented yet.
    primary_result?;
    if presented_any && state.frames_presented == 0 {
        let first_frame_ms = state.start_time.elapsed().as_millis();
        marker!(
            "FIRST FRAME PRESENTED output={}x{} backend=drm first_frame_ms={}",
            state.output_size.w,
            state.output_size.h,
            first_frame_ms
        );
        // The startup budget is recorded in the log for acceptance:
        // socket up ≤ 2 s, first frame ≤ 3 s from exec.
        diag!(
            "startup: socket up in {} ms, first frame in {} ms (budgets: 2000 ms / 3000 ms)",
            data.socket_up_at
                .map(|at| at.duration_since(data.started_at).as_millis())
                .unwrap_or(0),
            data.started_at.elapsed().as_millis()
        );
    }
    if presented_any {
        state.frames_presented += 1;
        // A cleared frame was just presented while locked: the
        // pending lock confirmation may now be sent (see
        // `session_lock.rs`). ANY output counts, not only the
        // claim-order primary: with an external display the
        // primary (laptop panel) may never present — lid/output
        // correlation — while the HDMI output presents every
        // frame, and gating confirmation on the primary left the
        // host waiting out its lock timeout on a black screen
        // with a moving cursor (GF65, 2026-12-13).
        if state.lock_confirmation_pending() {
            marker!(
                "LOCK FRAME backend=drm presented_primary={presented_primary} presented_any=true"
            );
        }
        state.confirm_pending_lock();
    } else if state.lock_confirmation_pending() {
        // Nothing presented this round (pacing skip, disabled
        // outputs, empty frame): the confirmation is still owed.
        // Pacing/VBlank and output-enable re-arm the redraw; the
        // full-damage forcing above makes the next presented
        // round confirm. Name the wait so the log distinguishes
        // it from a dead lock client.
        marker!(
            "LOCK CONFIRM WAIT backend=drm presented_primary={presented_primary} presented_any=false"
        );
    }
    state.needs_redraw = false;
    Ok(presented_any)
}

/// Re-apply any output color state that moved since the last apply
/// (C17): the `color-set` bridge op changes `state.color_states`, and
/// the connector property must track the shader target or the display
/// shows the wrong mode (PQ pixels on an SDR-signalled panel, or the
/// reverse). A no-op when nothing moved. Some drivers treat a
/// `Colorspace` change as a full modeset — the set is best-effort here
/// and any failure is logged, never fatal (see
/// `apply_connector_color_state`).
fn apply_pending_color_states(state: &GenesisState, device: &DrmDevice, outputs: &mut [DrmOutput]) {
    for output in outputs.iter_mut() {
        let Some(want) = state
            .color_states
            .get(&output.output.name())
            .map(OutputColorState::connector_state)
        else {
            continue;
        };
        if output.applied_color_state == Some(want) {
            continue;
        }
        match apply_connector_color_state(device, output.connector, &output.color_caps, &want) {
            Ok(_) => {
                output.applied_color_state = Some(want);
                marker!(
                    "COLOR applied connector state for {} (hdr={})",
                    output.output.name(),
                    want.hdr_metadata.is_some()
                );
            }
            Err(err) => {
                diag!(
                    "COLOR: cannot apply connector color state for {}: {err}",
                    output.output.name()
                );
            }
        }
    }
}

/// The CRTC `VRR_ENABLED` property handle, when the CRTC exposes
/// one (adaptive sync). Queried once at claim, like the connector
/// color caps.
fn query_vrr_prop(device: &DrmDevice, crtc_handle: crtc::Handle) -> Option<property::Handle> {
    let properties = device.get_properties(crtc_handle).ok()?;
    let map = properties.as_hashmap(device).ok()?;
    map.get("VRR_ENABLED").map(|info| info.handle())
}

/// The VRR state wanted for one output: the bridge override when
/// forced, else auto — on while any window is fullscreen (the
/// game/video case adaptive sync exists for; a variable-refresh
/// desktop flickers on some panels, so the desktop stays fixed).
/// Never on for a connector that does not advertise `vrr_capable`
/// or a CRTC without `VRR_ENABLED`.
fn vrr_wanted(state: &GenesisState, output: &DrmOutput) -> bool {
    if !output.vrr_capable || output.vrr_prop.is_none() {
        return false;
    }
    if let Some(forced) = state.vrr_forced.get(&output.output.name()) {
        return *forced;
    }
    if state
        .registry
        .records()
        .iter()
        .any(|record| state.manager_is_fullscreen(record.id))
    {
        return true;
    }
    // A direct-swapchain game adoption is the other adaptive-sync
    // case: the game presents at its own rate into a windowed
    // rect, so waiting for a fullscreen window would leave it at
    // fixed refresh with tearing/judder the panel could absorb.
    state
        .adoptions
        .iter()
        .any(|adoption| adoption.kind == crate::adoption::AdoptionKind::Game)
}

/// Whether `apply_pending_vrr` must write `VRR_ENABLED` for one
/// output. Only a real transition we own is written:
///
/// * never for a connector that does not advertise `vrr_capable`
///   or a CRTC without the property — Genesis never enabled VRR
///   there, so there is nothing to disable;
/// * never the initial `want == false` state (`applied == None`):
///   the first frame after boot must not poke the CRTC with a
///   legacy property set (a modeset-path commit on i915) just to
///   restate the fixed-refresh desktop. That boot poke was the
///   only new hardware touch #82 made before the first presented
///   frame on a non-VRR panel, and it landed in the same nightly
///   as the GF65 black-screen-with-cursor report — the locked /
///   unlocked scene code itself was unchanged. If a previous
///   compositor instance left VRR on, the first fullscreen or
///   forced transition still writes; the desktop simply does not
///   force it off at startup.
/// * a transition away from a state Genesis itself applied
///   (`applied == Some(true)`, `want == false`) always writes, so
///   leaving fullscreen still restores fixed refresh.
fn vrr_write_needed(
    locked: bool,
    capable: bool,
    has_prop: bool,
    applied: Option<bool>,
    want: bool,
) -> bool {
    // No VRR writes while locked: a legacy `VRR_ENABLED` set is a
    // modeset-path commit on i915, and the locked session must
    // not poke the CRTC while its only job is presenting the
    // lock surface (GF65 black-with-cursor, 2026-12-13). The
    // wanted state is applied on the first unlocked frame.
    !locked && capable && has_prop && applied != Some(want) && !(applied.is_none() && !want)
}

/// Apply any VRR state that moved since the last apply, beside
/// `apply_pending_color_states`: the bridge `display-vrr` override
/// and fullscreen enter/exit both land here on the next frame.
/// Best-effort legacy property set (the DPMS pattern); a failure is
/// logged once per transition attempt and never fatal — the frame
/// still presents at fixed refresh.
fn apply_pending_vrr(state: &mut GenesisState, device: &DrmDevice, outputs: &mut [DrmOutput]) {
    for output in outputs.iter_mut() {
        let want = vrr_wanted(state, output);
        if !vrr_write_needed(
            state.is_locked(),
            output.vrr_capable,
            output.vrr_prop.is_some(),
            output.vrr_applied,
            want,
        ) {
            // Record the unwritten baseline so a later transition
            // to `want == true` is still seen as a move.
            if !state.is_locked() && output.vrr_applied.is_none() && !want {
                output.vrr_applied = Some(false);
            }
            continue;
        }
        let Some(handle) = output.vrr_prop else {
            continue;
        };
        match device.set_property(output.crtc, handle, u64::from(want)) {
            Ok(()) => {
                output.vrr_applied = Some(want);
                marker!(
                    "VRR {} output={} capable={}",
                    if want { "enabled" } else { "disabled" },
                    output.output.name(),
                    output.vrr_capable
                );
            }
            Err(err) => {
                // Remember the attempt so a driver that refuses the
                // legacy set is not spammed every frame; the next
                // wanted-state transition retries.
                output.vrr_applied = Some(want);
                diag!(
                    "VRR: cannot set VRR_ENABLED={} for {}: {err}",
                    want,
                    output.output.name()
                );
            }
        }
    }
    // Mirror the applied state into the bridge-facing record so
    // `display-status` reports VRR as it is, not only as requested.
    for output in outputs.iter() {
        if let Some(entry) = state.output_display.get_mut(output.output.name().as_str()) {
            entry.vrr_enabled = output.vrr_applied;
            entry.vrr_capable = output.vrr_capable;
            entry.vrr_crtc = output.vrr_prop.is_some();
        }
    }
}

/// Whether any enabled output on this device may render this
/// round (no flip outstanding, or watchdog recovery due). Checked
/// before the scene collect and before any program compile: the
/// collect imports client buffers into the device renderer, so a
/// fully gated device must not collect at all — on a secondary GPU
/// that import is exactly the work that must not happen while its
/// flip is still outstanding. Logs the bounded watchdog line for
/// outputs in `WatchdogWait`.
fn device_has_renderable_output(state: &GenesisState, device: &mut DrmDeviceState) -> bool {
    let now = Instant::now();
    let mut renderable = false;
    for output in device.outputs.iter_mut() {
        if !state.output_enabled(&output.output) {
            continue;
        }
        let decision = output.pacing_gate(now);
        if decision == FramePacing::WatchdogWait {
            output.log_watchdog_once(now);
        }
        if !decision.blocks_render() {
            renderable = true;
        }
    }
    renderable
}

/// Render the primary's scene on every output of one secondary
/// device through that device's GLES renderer; returns whether any
/// output presented a frame. The scene is collected once (for the
/// primary output — see `render_drm`) and the same element list is
/// presented on each of the device's outputs, so the external
/// display shows the whole desktop including the shell. In extend
/// (P3) each output collects its own scene instead (the part of the
/// desktop that overlaps it). A per-output failure is logged and
/// skipped, never fatal.
fn render_device_gles(
    state: &mut GenesisState,
    device: &mut DrmDeviceState,
    renderer: &mut GlesRenderer,
) -> bool {
    // Pacing before collect/compile: a gated device imports
    // nothing and compiles nothing this round.
    if !device_has_renderable_output(state, device) {
        return false;
    }
    // C17: apply any color state that moved since the last frame.
    apply_pending_color_states(state, &device.device, &mut device.outputs);
    apply_pending_vrr(state, &device.device, &mut device.outputs);
    if device.rounded_program.is_none() && !device.rounded_program_failed {
        match crate::rounded::compile_rounded_program(renderer) {
            Some(program) => device.rounded_program = Some(program),
            None => device.rounded_program_failed = true,
        }
    }
    let program = device.rounded_program.clone();
    // C17: per-device color programs (same lazy rule as the rounded
    // program — a GL program lives in its renderer's context).
    if device.color_program.is_none() && !device.color_program_failed {
        match compile_color_program(renderer) {
            Some(program) => device.color_program = Some(program),
            None => device.color_program_failed = true,
        }
    }
    if device.rounded_color_program.is_none() && !device.color_program_failed {
        match compile_rounded_color_program(renderer) {
            Some(program) => device.rounded_color_program = Some(program),
            None => device.color_program_failed = true,
        }
    }
    let color_program = device.color_program.clone();
    let rounded_color_program = device.rounded_color_program.clone();
    if state.display_mode.is_extend() {
        let mut presented = false;
        for output in device.outputs.iter_mut() {
            let wl = output.output.clone();
            // Phase C2: a disabled output is powered off and
            // unmapped — nothing is presented to it.
            if !state.output_enabled(&wl) {
                continue;
            }
            // Frame pacing: a flip still outstanding on this
            // output skips even the scene collect (the collect
            // imports client buffers into this renderer) — the
            // damage coalesces into the frame after the flip lands.
            // A watchdog-wait logs once and also skips: never
            // render over an outstanding flip.
            let decision = output.pacing_gate(Instant::now());
            if decision == FramePacing::WatchdogWait {
                output.log_watchdog_once(Instant::now());
            }
            if decision.blocks_render() {
                continue;
            }
            match collect_drm_elements_gles(
                state,
                renderer,
                program.as_ref(),
                color_program.as_ref(),
                rounded_color_program.as_ref(),
                &wl,
                true,
            ) {
                Ok(elements) => {
                    match render_output(
                        output,
                        renderer,
                        &elements,
                        state.cursor_hidden,
                        state.is_locked(),
                    ) {
                        Ok(true) => presented = true,
                        Ok(false) => {}
                        Err(err) => {
                            diag!("render failed on output {}: {err}", output.output.name())
                        }
                    }
                }
                Err(err) => {
                    diag!(
                        "cannot collect scene for output {}: {err}",
                        output.output.name()
                    )
                }
            }
        }
        return presented;
    }
    let primary_wl = state.output.clone();
    let elements = match collect_drm_elements_gles(
        state,
        renderer,
        program.as_ref(),
        color_program.as_ref(),
        rounded_color_program.as_ref(),
        &primary_wl,
        true,
    ) {
        Ok(elements) => elements,
        Err(err) => {
            diag!(
                "cannot collect scene for DRM device {}: {err}",
                device.dev_id
            );
            return false;
        }
    };
    let mut presented = false;
    for output in device.outputs.iter_mut() {
        // Phase C2: a disabled output is powered off — nothing is
        // presented to it.
        if !state.output_enabled(&output.output) {
            continue;
        }
        match render_output(
            output,
            renderer,
            &elements,
            state.cursor_hidden,
            state.is_locked(),
        ) {
            Ok(true) => presented = true,
            Ok(false) => {}
            Err(err) => diag!("render failed on output {}: {err}", output.output.name()),
        }
    }
    presented
}

/// Render the primary's scene on every output of one secondary
/// device through that device's Pixman renderer; returns whether
/// any output presented a frame. Same contract as
/// `render_device_gles` (a per-output failure is logged and
/// skipped, never fatal); the Pixman path renders square, as the
/// primary device's Pixman fallback does.
fn render_device_pixman(
    state: &mut GenesisState,
    device: &mut DrmDeviceState,
    renderer: &mut PixmanRenderer,
) -> bool {
    // Pacing before collect: a gated device maps no client
    // buffers this round.
    if !device_has_renderable_output(state, device) {
        return false;
    }
    if state.display_mode.is_extend() {
        let mut presented = false;
        for output in device.outputs.iter_mut() {
            let wl = output.output.clone();
            // Phase C2: a disabled output is powered off and
            // unmapped — nothing is presented to it.
            if !state.output_enabled(&wl) {
                continue;
            }
            // Frame pacing: a flip still outstanding on this
            // output skips even the scene collect (the collect
            // imports client buffers into this renderer) — the
            // damage coalesces into the frame after the flip lands.
            // A watchdog-wait logs once and also skips: never
            // render over an outstanding flip.
            let decision = output.pacing_gate(Instant::now());
            if decision == FramePacing::WatchdogWait {
                output.log_watchdog_once(Instant::now());
            }
            if decision.blocks_render() {
                continue;
            }
            match collect_drm_elements(state, renderer, &wl, true) {
                Ok(elements) => {
                    match render_output(
                        output,
                        renderer,
                        &elements,
                        state.cursor_hidden,
                        state.is_locked(),
                    ) {
                        Ok(true) => presented = true,
                        Ok(false) => {}
                        Err(err) => {
                            diag!("render failed on output {}: {err}", output.output.name())
                        }
                    }
                }
                Err(err) => {
                    diag!(
                        "cannot collect scene for output {}: {err}",
                        output.output.name()
                    )
                }
            }
        }
        return presented;
    }
    let primary_wl = state.output.clone();
    let elements = match collect_drm_elements(state, renderer, &primary_wl, true) {
        Ok(elements) => elements,
        Err(err) => {
            diag!(
                "cannot collect scene for DRM device {}: {err}",
                device.dev_id
            );
            return false;
        }
    };
    let mut presented = false;
    for output in device.outputs.iter_mut() {
        // Phase C2: a disabled output is powered off — nothing is
        // presented to it.
        if !state.output_enabled(&output.output) {
            continue;
        }
        match render_output(
            output,
            renderer,
            &elements,
            state.cursor_hidden,
            state.is_locked(),
        ) {
            Ok(true) => presented = true,
            Ok(false) => {}
            Err(err) => diag!("render failed on output {}: {err}", output.output.name()),
        }
    }
    presented
}

/// Assemble the DRM scene's element list in front-to-back order
/// (topmost first), as `DrmCompositor::render_frame` requires
/// (Smithay 0.7: "`elements` for this frame in front-to-back
/// order"). The space elements already arrive front-to-back
/// (`render_elements_for_output` sorts by descending z-index, and
/// `splice_adopted` keeps adopted content above its Browser window);
/// the cursor and the popups do not, so they are placed here:
///
/// - the cursor first: it is the topmost element in the scene. The
///   old code appended it last ("last so it is topmost"), which is
///   painter's order — but `render_frame` walks the list
///   front-to-back and the damage tracker reverses it to draw, so
///   the cursor was drawn FIRST (bottommost) in the framebuffer and
///   every opaque surface drawn after it covered it. That is the
///   GF65 symptom: the cursor showed through the transparent
///   dock/top-bar glass but vanished over the opaque wallpaper and
///   app windows. (Overlay-plane scanout is off — see `render_with`
///   — so no plane covered it; the draw order did.)
/// - popups next, above the space: the nested backend draws them on
///   top of the space, and a popup under the wallpaper would be
///   invisible. They sit below the cursor, which is always topmost.
/// - the space last (bottommost), adopted already spliced in.
///
/// While locked the space is the lock surfaces only and the popups
/// are empty (`popup_elements` returns none then); the cursor still
/// goes first, above the lock surface. (The blurred backdrop, P1-B,
/// is the last element of the space list — below the lock surfaces,
/// above nothing.)
fn assemble_drm_scene<E>(cursor: Option<E>, popups: Vec<E>, space: Vec<E>) -> Vec<E> {
    let mut elements =
        Vec::with_capacity(usize::from(cursor.is_some()) + popups.len() + space.len());
    if let Some(cursor) = cursor {
        elements.push(cursor);
    }
    elements.extend(popups);
    elements.extend(space);
    elements
}

/// Re-insert the cursor element at the front of the scene list
/// (topmost in front-to-back order), after the overlay insertions.
/// Every overlay insertion (`insert_menu_elements`,
/// `insert_switcher_elements`, `insert_overview_elements`,
/// `insert_snap_preview_elements`, `insert_drag_elements`) prepends
/// its elements in front of the list — in front of the cursor
/// `assemble_drm_scene` put first — so without this the menu, the
/// switcher, the overview, the snap preview, and the drag icon all
/// render above the cursor (Issue 3: the cursor is hidden under
/// every open menu on the GF65). A no-op when the scene has no
/// cursor element (hidden cursor, or the pointer on another output).
/// The cursor is the one element marked `Kind::Cursor` (see
/// `render::cursor_element` / `render::default_cursor_element`).
fn bring_cursor_to_front<E: Element>(mut elements: Vec<E>) -> Vec<E> {
    let cursor_pos = elements
        .iter()
        .position(|element| element.kind() == Kind::Cursor);
    if let Some(pos) = cursor_pos {
        let cursor = elements.remove(pos);
        elements.insert(0, cursor);
    }
    elements
}

/// Collect the DRM scene's element list (cursor + popups + space +
/// adopted), in front-to-back order (topmost first) — the order
/// `DrmCompositor::render_frame` requires. Shared by the presented
/// frame and the capture pass so both render the same scene —
/// including the cursor, which the standalone backend draws but the
/// nested backend leaves to the parent compositor.
///
/// The scene is collected for one output (`output`): in mirror (P2)
/// the caller collects for the primary and presents the same list
/// on every claimed output, because the layer surfaces live only on
/// the primary output's layer map — collecting per output would
/// leave the shell off the external display. In extend (P3) the
/// caller collects once per output, and each output's scene is only
/// the part of the desktop that overlaps it: `render_elements_for_
/// output` filters by overlap and translates to output-local
/// coordinates, the layer surfaces come from that output's own
/// layer map (secondaries have none — the shell stays on the
/// primary), popups/adoptions are filtered and translated the same
/// way, and the cursor renders only on the output containing the
/// pointer.
///
/// While locked, the scene is the lock surface only, on every
/// output: the surface created for that output renders at its
/// local origin (or the single primary surface, scaled to fill —
/// see `render::lock_surface_elements`), so the lock screen
/// covers both displays fullscreen, whatever the arrangement.
/// The blurred backdrop below it (P1-B) is appended by the
/// wrappers, not here.
///
/// Generic over the element enum `E` so the GLES and Pixman paths
/// share one scene body: the GLES path uses the concrete
/// `DrmGlesRenderElements` (which can hold the rounded variant) and
/// the Pixman path the generic `DrmRenderElements<R>`. The variants
/// convert via the macro-generated `From` impls.
fn collect_drm_scene<R, E>(
    state: &GenesisState,
    renderer: &mut R,
    output: &smithay::output::Output,
) -> Result<(Vec<E>, usize), Box<dyn std::error::Error>>
where
    R: Renderer + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: 'static,
    E: Element
        + RelocateLayer
        + From<WaylandSurfaceRenderElement<R>>
        + From<Wrap<WaylandSurfaceRenderElement<R>>>
        + From<CropRenderElement<WaylandSurfaceRenderElement<R>>>
        + From<MemoryRenderBufferRenderElement<R>>,
{
    // Phase C2: this output's runtime scale (the popups, cursor,
    // and adopted elements take the scale explicitly). C3: the
    // scale is fractional — the space elements are scaled by the
    // output itself, and the popups / cursor / adopted elements
    // take the fractional scale.
    let scale = state.output_scale_for(output);
    // `render_elements_for_output` takes the frame alpha, not the
    // scale: the space elements are scaled by the output itself.
    // Popups and the cursor take the fractional scale explicitly.
    // (Layer surfaces are included in the space elements via the
    // output's LayerMap — see `space_render_elements`.)
    // The space returns `Surface` elements for layer surfaces and
    // `Element(Wrap<...>)` elements for windows; both convert into
    // the scene enum's leaf variants.
    //
    // While locked, the scene is the lock surfaces only (see
    // `render::lock_surface_elements`): the space, adoptions, and
    // popups are all skipped. The cursor still renders — the pointer
    // is over the lock surface, and the lock client needs to see it.
    // (The blurred backdrop below the lock surfaces, P1-B, is
    // appended by the wrappers after this returns.)
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    let space: Vec<E> = if state.is_locked() {
        lock_surface_elements(state, renderer, output, scale)
            .into_iter()
            .map(E::from)
            .collect()
    } else {
        state
            .space
            .render_elements_for_output(renderer, output, 1.0)?
            .into_iter()
            .map(|element| match element {
                SpaceRenderElements::Surface(element) => E::from(element),
                SpaceRenderElements::Element(element) => E::from(element),
                SpaceRenderElements::_GenericCatcher(_) => unreachable!(),
            })
            .collect()
    };
    // C12: the space places layer surfaces at their surface-tree
    // origin, ignoring the arrange position — relocate them to
    // their arranged geometry (see
    // `render::relocate_layer_elements`).
    let space = relocate_layer_elements(space, output, scale);
    // C9 Pass A: re-render transform-animating windows at their
    // animated alpha, before the adoption splice and the rounding
    // swap (see `render::re_render_animated_windows`).
    let mut space = re_render_animated_windows(state, renderer, space, output, scale);
    if !state.is_locked() {
        // Stage 4: each adoption's clipped Chromium elements, spliced in
        // immediately above its Browser window's elements — the same
        // placement and clipping as the nested backend (see `render.rs`).
        let adopted: Vec<(smithay::desktop::Window, Vec<E>)> =
            adopted_elements(state, renderer, scale, output_geo)
                .into_iter()
                .map(|(window, cropped)| (window, cropped.into_iter().map(E::from).collect()))
                .collect();
        space = splice_adopted(space, adopted);
    }
    let mut popups: Vec<E> = popup_elements(state, renderer, scale, output)
        .into_iter()
        .map(E::from)
        .collect();
    // Phase C12: the IME popup, with the xdg popups (same list,
    // same suppression rules — see `input_method.rs`).
    popups.extend(
        crate::input_method::ime_popup_elements(state, renderer, scale, output)
            .into_iter()
            .map(E::from),
    );
    // The cursor, on the output containing the pointer only (P3):
    // the pointer location is global, so the output the pointer is
    // on is the one whose geometry contains it (the shared edge
    // belongs to both — the cursor renders at the edge on each, the
    // offscreen half clipped). The client-set surface wins when it
    // rendered; when it did not — no surface set, or a set surface
    // that yielded no element (Bug 1: a client cursor surface with
    // no committed buffer, which used to blank the pointer because
    // the default arrow was suppressed whenever a surface merely
    // existed) — the built-in arrow is the fallback, so the scene
    // is never cursor-less except when the focused client
    // explicitly hid the cursor. `assemble_drm_scene` puts it first
    // (topmost in front-to-back order); the old code appended it
    // last, which drew it bottommost and hid it under every opaque
    // surface.
    let pointer = state.pointer_location;
    let pointer_here = pointer.x >= output_geo.loc.x as f64
        && pointer.x <= (output_geo.loc.x + output_geo.size.w) as f64
        && pointer.y >= output_geo.loc.y as f64
        && pointer.y <= (output_geo.loc.y + output_geo.size.h) as f64;
    let local_pointer = Point::from((
        pointer.x - output_geo.loc.x as f64,
        pointer.y - output_geo.loc.y as f64,
    ));
    let client_cursor = if pointer_here {
        cursor_element(state, renderer, scale, local_pointer)
    } else {
        None
    };
    let client_cursor_rendered = client_cursor.is_some();
    let cursor: Option<E> = if let Some(cursor) = client_cursor {
        Some(E::from(cursor))
    } else if pointer_here {
        default_cursor_element(
            state,
            renderer,
            scale,
            crate::cursor::effective_cursor_scale(output, scale),
            client_cursor_rendered,
            local_pointer,
        )
        .map(E::from)
    } else {
        None
    };
    let protected_prefix = usize::from(cursor.is_some()) + popups.len();
    Ok((assemble_drm_scene(cursor, popups, space), protected_prefix))
}

/// The Pixman path's scene: the generic enum, with roundable
/// toplevel windows rounded via the offscreen round-trip (C18 —
/// see `pixman_round.rs`) and frames + shadows inserted (C18 —
/// see `frame::insert_frame_elements`). The Pixman fallback
/// renders rounded corners, frames, and shadows now, like the
/// GLES path — it only lacks the color-conversion swap (C17 is
/// GLES-only: the Pixman path has no color program).
fn collect_drm_elements(
    state: &mut GenesisState,
    renderer: &mut PixmanRenderer,
    output: &smithay::output::Output,
    magnify: bool,
) -> Result<Vec<DrmRenderElements<PixmanRenderer>>, Box<dyn std::error::Error>> {
    let (mut elements, protected_prefix) = collect_drm_scene(state, renderer, output)?;
    // P1-B: the blurred lock-screen backdrop (see `blur.rs`) — the
    // pre-lock scene, blurred, drawn fullscreen below the lock
    // surfaces (last in the space list is bottommost). The rounding
    // swap and frame insertion below only match Wrapped roots, so
    // the Memory backdrop passes through untouched; the magnifier
    // is disabled while locked, so no recollect drops it.
    // `ensure_blurred_backdrop` is a no-op while no lock surface
    // is live (fail-closed: clear colour only) and fails soft to
    // the lock surfaces alone.
    if state.is_locked() {
        let scale = state.output_scale_for(output);
        if let Some(backdrop) = crate::blur::ensure_blurred_backdrop::<
            PixmanRenderer,
            pixman::Image<'static, 'static>,
            DrmRenderElements<PixmanRenderer>,
        >(state, renderer, output, scale)
        {
            elements.push(DrmRenderElements::Memory(backdrop));
        }
    }
    // Generic backdrop-blur regions (bridge `backdrop-blur`):
    // below cursor/popups/Top/Overlay, above the rest.
    {
        let scale = state.output_scale_for(output);
        let blur: Vec<DrmRenderElements<PixmanRenderer>> = crate::blur::region_blur_elements::<
            PixmanRenderer,
            pixman::Image<'static, 'static>,
            DrmRenderElements<PixmanRenderer>,
        >(state, renderer, output, scale)
        .into_iter()
        .map(DrmRenderElements::Memory)
        .collect();
        elements =
            crate::render::insert_backdrop_blur_elements(elements, blur, output, protected_prefix);
    }
    // C18: Pixman rounding — swap roundable Wrapped roots for
    // rounded memory elements (fail-soft to square per window).
    // The swap is the same shape as the GLES path's
    // (`collect_drm_elements_gles`): only Wrapped roots are
    // replaced, in place, so stacking order is preserved — and
    // the rounded element reports the source surface's id, so
    // the frame insertion below matches it.
    let roundable = crate::rounded::roundable_windows(state);
    if !roundable.is_empty() {
        let scale = Scale::from(state.output_scale_for(output));
        crate::pixman_round::prune_pixman_rounded_buffers(state, &roundable);
        elements = elements
            .into_iter()
            .map(|element| {
                let DrmRenderElements::Wrapped(wrapped) = &element else {
                    return element;
                };
                let Some(surface) = roundable.get(wrapped.id()) else {
                    return element;
                };
                let Some(rounded) = crate::pixman_round::pixman_rounded_element_for(
                    state,
                    renderer,
                    surface,
                    wrapped.location(scale),
                    state.output_scale_for(output),
                    wrapped.alpha(),
                    wrapped.kind(),
                ) else {
                    return element;
                };
                DrmRenderElements::PixmanRounded(rounded)
            })
            .collect();
    }
    // G2: frame elements, same insertion as the nested backend and
    // the GLES path. P3: the frames are translated into this
    // output's local space (see `frame::insert_frame_elements`).
    let scale = state.output_scale_for(output);
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    elements =
        crate::frame::insert_frame_elements(state, renderer, elements, scale, output_geo.loc);
    // C9 Pass B: the animation wrap runs after the frame insertion
    // (the GLES path wraps after its frame insertion too — see
    // `collect_drm_elements_gles`).
    let mut elements = wrap_animated_elements(state, elements, output, scale);
    // C14: the magnifier present pass — last, after the animation
    // wrap. Only the presented frame magnifies (`magnify` is false
    // for capture and screencopy, which keep the unmagnified scene).
    if magnify {
        elements = crate::render::apply_magnifier_with_recollect(
            state,
            elements,
            output,
            scale,
            |state| collect_drm_elements(state, renderer, output, false),
        );
    }
    Ok(elements)
}

/// The GLES path's scene: the concrete enum, with normal-state
/// toplevel windows rounded (polish surface (b)). The swap is the
/// same shape as the nested backend's (`backend.rs`): only Wrapped
/// roots are replaced, in place, so stacking order is preserved.
/// `rounded_program` is the program compiled on THIS renderer
/// (`None` when compilation failed — windows render square): a
/// program is a GL object in its renderer's context and is not
/// valid on another renderer's (P2: each DRM device compiles its
/// own — see `rounded::compile_rounded_program`).
fn collect_drm_elements_gles(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    rounded_program: Option<&GlesTexProgram>,
    color_program: Option<&GlesTexProgram>,
    rounded_color_program: Option<&GlesTexProgram>,
    output: &smithay::output::Output,
    magnify: bool,
) -> Result<Vec<DrmGlesRenderElements>, Box<dyn std::error::Error>> {
    let (mut elements, protected_prefix) = collect_drm_scene(state, renderer, output)?;
    // P1-B: the blurred lock-screen backdrop (see `blur.rs`) — the
    // pre-lock scene, blurred, drawn fullscreen below the lock
    // surfaces (last in the space list is bottommost). The rounding
    // / color swaps and frame insertion below only match Wrapped
    // roots, so the Memory backdrop passes through untouched; the
    // magnifier is disabled while locked, so no recollect drops
    // it. `ensure_blurred_backdrop` is a no-op while no lock
    // surface is live (fail-closed: clear colour only) and fails
    // soft to the lock surfaces alone.
    if state.is_locked() {
        let scale = state.output_scale_for(output);
        if let Some(backdrop) = crate::blur::ensure_blurred_backdrop::<
            GlesRenderer,
            GlesTexture,
            DrmGlesRenderElements,
        >(state, renderer, output, scale)
        {
            elements.push(DrmGlesRenderElements::Memory(backdrop));
        }
    }
    // Generic backdrop-blur regions (bridge `backdrop-blur`):
    // below cursor/popups/Top/Overlay, above the rest; menu and
    // overlays insert above it below.
    {
        let scale = state.output_scale_for(output);
        let blur: Vec<DrmGlesRenderElements> =
            crate::blur::region_blur_elements::<GlesRenderer, GlesTexture, DrmGlesRenderElements>(
                state, renderer, output, scale,
            )
            .into_iter()
            .map(DrmGlesRenderElements::Memory)
            .collect();
        elements =
            crate::render::insert_backdrop_blur_elements(elements, blur, output, protected_prefix);
    }
    if let Some(program) = rounded_program {
        let roundable = roundable_windows(state);
        if !roundable.is_empty() {
            let scale = Scale::from(state.output_scale_for(output));
            elements = elements
                .into_iter()
                .map(|element| {
                    let DrmGlesRenderElements::Wrapped(wrapped) = &element else {
                        return element;
                    };
                    let Some(surface) = roundable.get(wrapped.id()) else {
                        return element;
                    };
                    let Some(rounded) = rounded_element_for(
                        renderer,
                        program,
                        surface,
                        wrapped.location(scale),
                        wrapped.alpha(),
                        wrapped.kind(),
                    ) else {
                        return element;
                    };
                    DrmGlesRenderElements::Rounded(rounded)
                })
                .collect();
        }
    }
    // C17: swap color-converting surfaces in, after the rounding
    // swap (a roundable+HDR window's Rounded element is rebuilt
    // through the combined rounded+color program). Only toplevel
    // roots convert: layer surfaces are Shell UI (sRGB, no
    // description) and adopted (Cropped) elements cannot be rebuilt
    // — their crop rect is private to `CropRenderElement` — so
    // Chromium HDR is a follow-up, not this piece.
    if let Some(color_program) = color_program {
        if let Some(output_state) = state.color_states.get(&output.name()).cloned() {
            let surfaces = toplevel_surface_map(state);
            let scale = Scale::from(state.output_scale_for(output));
            elements = elements
                .into_iter()
                .map(|element| match &element {
                    DrmGlesRenderElements::Wrapped(wrapped) => {
                        let Some(surface) = surfaces.get(wrapped.id()) else {
                            return element;
                        };
                        let Some(color) = color_element_for(
                            renderer,
                            color_program,
                            surface,
                            &output_state,
                            wrapped.location(scale),
                            wrapped.alpha(),
                            wrapped.kind(),
                        ) else {
                            return element;
                        };
                        DrmGlesRenderElements::ColorSurface(color)
                    }
                    DrmGlesRenderElements::Surface(surface_element) => {
                        let Some(surface) = surfaces.get(surface_element.id()) else {
                            return element;
                        };
                        let Some(color) = color_element_for(
                            renderer,
                            color_program,
                            surface,
                            &output_state,
                            surface_element.location(scale),
                            surface_element.alpha(),
                            surface_element.kind(),
                        ) else {
                            return element;
                        };
                        DrmGlesRenderElements::ColorSurface(color)
                    }
                    DrmGlesRenderElements::Rounded(rounded) => {
                        let Some(surface) = surfaces.get(rounded.id()) else {
                            return element;
                        };
                        let Some(combined) = rounded_color_program else {
                            return element;
                        };
                        let Some(transform) = transform_for_surface(surface, &output_state) else {
                            return element;
                        };
                        let Some(color) = rounded_color_element_for(
                            renderer,
                            combined,
                            surface,
                            rounded.location(scale),
                            rounded.alpha(),
                            rounded.kind(),
                            transform,
                        ) else {
                            return element;
                        };
                        DrmGlesRenderElements::Rounded(color)
                    }
                    _ => element,
                })
                .collect();
        }
    }
    // G2: frame elements, same insertion as the nested backend.
    // P3: the frames are translated into this output's local space
    // (see `frame::insert_frame_elements`).
    let scale = state.output_scale_for(output);
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    elements =
        crate::frame::insert_frame_elements(state, renderer, elements, scale, output_geo.loc);
    // M2: the open menu, at the front of the list (topmost), above
    // the frames. The Pixman fallback (`collect_drm_elements`)
    // never calls this — it renders square, as the frame does.
    elements = crate::menu::insert_menu_elements(state, renderer, elements, scale, output_geo);
    // C6: the open switcher, at the front of the list (topmost),
    // above the menu. The switcher and the overview are mutually
    // exclusive (opening one closes the other).
    elements =
        crate::switcher::insert_switcher_elements(state, renderer, elements, scale, output_geo);
    // C6: the open overview, at the very front (topmost). The
    // popups collected below are suppressed while it is open (see
    // `render::popup_elements`).
    elements =
        crate::overview::insert_overview_elements(state, renderer, elements, scale, output_geo);
    // C7: the snap preview, at the very front (topmost) — it shows
    // where the dragged window will land.
    elements =
        crate::tiling::insert_snap_preview_elements(state, renderer, elements, scale, output_geo);
    // C11: the drag icon + drop highlight, at the very front
    // (topmost) — the icon above the highlight, both above the
    // target window. A no-op when no drag is active.
    elements = crate::drag::insert_drag_elements(state, renderer, elements, scale, output_geo);
    // Issue 3 (drag/drop/focus): the cursor back on top — every
    // overlay insertion above prepended in front of the cursor
    // `assemble_drm_scene` put first, so the menu, switcher,
    // overview, snap preview, and drag icon all rendered above it.
    // Re-inserted here, after the last insertion and before the
    // animation wrap (which preserves order), so the cursor stays
    // the first element of the presented frame. The Pixman path
    // needs no equivalent: it never inserts overlays, so its cursor
    // is already first — though it never renders menus at all, which
    // is a separate gap (see the PR body).
    elements = bring_cursor_to_front(elements);
    // C9 Pass B: wrap transform-animating windows in
    // Relocate<Rescale<...>> around their animated centers — last,
    // after every insertion, so the menu / switcher / overview /
    // snap preview stay untransformed.
    elements = wrap_animated_elements(state, elements, output, scale);
    // C14: the magnifier present pass — last, after the animation
    // wrap. Only the presented frame magnifies (`magnify` is false
    // for capture and screencopy, which keep the unmagnified scene).
    if magnify {
        elements = crate::render::apply_magnifier_with_recollect(
            state,
            elements,
            output,
            scale,
            |state| {
                collect_drm_elements_gles(
                    state,
                    renderer,
                    rounded_program,
                    color_program,
                    rounded_color_program,
                    output,
                    false,
                )
            },
        );
    }
    Ok(elements)
}

/// Serve one pending capture on the standalone backend: re-check the
/// S3 rule against the scene as it stands now, render the scene into
/// an offscreen target with the concrete renderer, and resolve the
/// request (PNG written, or refusal) into `state.capture_reply`.
/// `T` names the renderer's offscreen target (`GlesTexture` /
/// Pixman `Image`) — the two `render_drm` arms pass it explicitly,
/// since Smithay implements `Offscreen` for both. The capture
/// renders into its own offscreen target, never into the DRM
/// swapchain, and never touches the damage tracker or page-flip
/// queue. Its pixels are proven downstream (the QMP screendump
/// oracle in the SevynOS m13 check), not in this repo's CI — CI has
/// no DRM device.
fn run_capture_drm<R, T, E>(
    state: &mut GenesisState,
    renderer: &mut R,
    request: crate::capture::CaptureRequest,
    elements: &[E],
) where
    R: Renderer + Offscreen<T> + ExportMem + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::fmt::Debug + 'static,
    E: RenderElement<R>,
{
    if let Some(detail) = crate::capture::sensitive_surface_visible(state) {
        marker!("CAPTURE REFUSED reason=sensitive-surface detail={detail}");
        state.capture_reply = Some(crate::runtime_bridge::capture_err_json(
            "refused: sensitive surface",
        ));
        return;
    }
    // The offscreen buffer is the output's physical size (the mode
    // size through the output transform — the same size the DRM
    // compositor presents).
    let size = state
        .output_transform
        .transform_size(state.output_physical_size);
    let outcome = crate::capture::capture_offscreen::<R, T, E>(renderer, elements, size);
    crate::capture::resolve_capture(state, request, outcome);
}

/// Serve pending screencopy frames on the DRM backend: for each
/// output with pending frames, collect that output's scene (via the
/// caller's collector — the GLES path's rounded collect, or the
/// Pixman path's generic one) and resolve its frames (pixels
/// written, `ready` sent). The primary device's renderer serves
/// every output (the collectors take the target output); secondary
/// devices' renderers are not needed. A no-op when nothing is
/// pending. A collect failure fails only that output's frames.
fn run_screencopy_drm<R, T, E, F>(state: &mut GenesisState, renderer: &mut R, mut collect: F)
where
    R: Renderer + Offscreen<T> + ExportMem + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::fmt::Debug + 'static,
    E: RenderElement<R>
        + From<WaylandSurfaceRenderElement<R>>
        + From<MemoryRenderBufferRenderElement<R>>,
    F: FnMut(
        &mut GenesisState,
        &mut R,
        &smithay::output::Output,
    ) -> Result<Vec<E>, Box<dyn std::error::Error>>,
{
    if !state.screencopy_state.has_pending_frames() {
        return;
    }
    let outputs = state.screencopy_state.pending_outputs();
    for output in outputs {
        let Some(mode) = output.current_mode() else {
            crate::screencopy::fail_screencopy_for_output(state, &output);
            continue;
        };
        // The offscreen buffer is the output's physical size (the
        // mode size through the output transform — the same size the
        // DRM compositor presents).
        let size = output.current_transform().transform_size(mode.size);
        match collect(state, renderer, &output) {
            Ok(elements) => {
                crate::screencopy::resolve_screencopy_for_output::<R, T, E>(
                    state, renderer, &output, elements, size,
                );
            }
            Err(err) => {
                marker!("SCREENCOPY FAILED reason=cannot collect scene: {err}");
                crate::screencopy::fail_screencopy_for_output(state, &output);
            }
        }
    }
}

/// The scanout flags for one presented frame. While locked, no
/// element is ever plane-promoted: the lock surface (fullscreen,
/// opaque — exactly the shape direct scanout promotes, on the
/// primary plane when it is the only element and on an overlay
/// plane when the cursor is hidden) always composites into the
/// primary framebuffer with the cursor and the blurred backdrop.
/// A lock screen is static, so scanout buys nothing there, and a
/// plane-promoted lock buffer that scans out black is
/// indistinguishable from the fail-closed clear colour — the
/// GF65 black-screen-with-cursor shape. Unlocked, overlay
/// scanout stays gated on the hidden cursor (see `render_with`).
fn frame_flags(allow_overlay_scanout: bool, locked: bool) -> FrameFlags {
    if locked {
        FrameFlags::empty()
    } else if allow_overlay_scanout {
        FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT
    } else {
        FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
    }
}

/// Render the scene with one concrete renderer and queue the frame.
/// `DrmCompositor::render_frame` consults its internal damage tracker
/// (`backend::renderer::damage`'s `OutputDamageTracker`): only damaged
/// regions redraw, and an unchanged scene reports an empty frame, in
/// which case nothing is queued. A queued frame is submitted to the
/// CRTC and presented on the next page-flip (vsync); the cursor
/// element, first in the front-to-back list and marked `Kind::Cursor`,
/// is composited into the primary plane via GL — the hardware cursor
/// plane is disabled (A1: it does not display on the GF65's Intel
/// GPU, so the cursor was invisible). The client-set surface when it
/// rendered, the built-in default arrow otherwise, including when
/// a client-set surface yielded no element
/// (see `render::default_cursor_element`). Elements are
/// wrapped in a `DrmRenderElements` enum because the default arrow is a
/// memory-backed element, not a surface element. The element list is
/// collected by the caller (`render_drm` arm) so the GLES path can use
/// the concrete `DrmGlesRenderElements` and the Pixman path the generic
/// `DrmRenderElements<R>`. Frame callbacks and presentation-time
/// feedback are NOT sent here: P2 presents the same scene on several
/// outputs, and the caller (`render_drm`) sends them once per round,
/// when any output presented — a surface's content is "presented"
/// only when it reaches a screen, and it reaches every screen in
/// the same round.
fn render_with<R, E>(
    compositor: &mut GenesisDrmCompositor,
    renderer: &mut R,
    elements: &[E],
    allow_overlay_scanout: bool,
    locked: bool,
) -> Result<bool, Box<dyn std::error::Error>>
where
    R: Renderer + Bind<Dmabuf> + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: 'static,
    E: RenderElement<R>,
{
    // The cursor is compositor-owned (S1 removed the host's setCursor)
    // and is drawn as the topmost element of the framebuffer scene,
    // composited into the primary plane via GL. The hardware cursor
    // plane is DISABLED (A1): Genesis #29 put the cursor on it, but
    // it does not display on the GF65's Intel GPU, so the cursor was
    // invisible on every app. Overlay-plane scanout must stay OFF:
    // an app window promoted to an overlay plane sits above the
    // primary plane, so a cursor composited into the framebuffer is
    // hidden underneath it. (That was the first guess for the GF65
    // symptom — cursor visible over the desktop/dock, invisible over
    // every app window — but it was refuted: only
    // ALLOW_PRIMARY_PLANE_SCANOUT is passed here, so no element is
    // ever assigned to an overlay plane. The real cause was the
    // scene order: the cursor was appended last in `collect_drm_scene`
    // ("last so it is topmost", painter's order), but `render_frame`
    // expects front-to-back and the damage tracker reverses the list
    // to draw, so the cursor was drawn FIRST — bottommost — and every
    // opaque surface covered it. See `assemble_drm_scene`.)
    //
    // Overlay-plane direct scanout is therefore allowed exactly
    // when no cursor is being composited into the primary plane:
    // the client hid it (`state.cursor_hidden` — fullscreen video
    // and games, the direct-scanout case), so there is no pointer
    // for an overlay-promoted window to cover. The moment the
    // cursor reappears the flag drops and every element returns to
    // the primary plane. Primary-plane scanout (a single fullscreen
    // element replacing the framebuffer) is always allowed: the
    // cursor element, when present, is part of that same scene and
    // Smithay only takes the fast path when the whole scene is the
    // one element.
    let flags = frame_flags(allow_overlay_scanout, locked);
    let frame = compositor.render_frame(
        renderer,
        elements,
        Color32F::new(0.05, 0.05, 0.08, 1.0),
        flags,
    )?;
    if frame.is_empty {
        return Ok(false);
    }
    compositor.queue_frame(())?;
    Ok(true)
}

/// Reset an output whose flip never landed (watchdog recovery):
/// clear the DRM surface — which drops Smithay's pending/queued/
/// next frames, the state a render over the outstanding flip would
/// have corrupted — re-apply its mode, and force the next frame
/// full-damage with cleared buffer ages. On success the pacing
/// state is abandoned and the caller renders one fresh frame onto
/// the reset compositor. On failure the flip stays outstanding.
/// Either way the attempt count grows and the next recovery waits
/// out its backoff (`next_recovery_deadline`) — a dead output is
/// reset at a bounded rate, never modeset-spammed, and never
/// rendered over.
fn recover_output(output: &mut DrmOutput, now: Instant) -> bool {
    output.recovery_attempts = output.recovery_attempts.saturating_add(1);
    let attempt = output.recovery_attempts;
    let result = output
        .compositor
        .clear()
        .map_err(|err| format!("{err:?}"))
        .and_then(|()| {
            output
                .compositor
                .use_mode(output.mode)
                .map_err(|err| format!("{err:?}"))
        })
        .and_then(|()| {
            output
                .compositor
                .reset_state()
                .map_err(|err| format!("{err:?}"))
        });
    match result {
        Ok(()) => {
            output.compositor.reset_buffer_ages();
            output.compositor.reset_buffers();
            output.abandon_flip();
            // Bound the NEXT recovery even though this one
            // succeeded (see `next_recovery_deadline`): if the
            // fresh frame's VBlank is lost too, the reset that
            // follows waits out the backoff instead of blacking
            // the output once per recovery budget. Set after
            // `abandon_flip`, which clears the deadline.
            output.next_recovery_at = Some(next_recovery_deadline(now, attempt));
            output.redraw_pending = true;
            marker!(
                "FRAME WATCHDOG RECOVERED output={} attempt={attempt} reset=clear+modeset",
                output.output.name()
            );
            true
        }
        Err(err) => {
            let backoff = recovery_backoff(attempt);
            output.next_recovery_at = Some(next_recovery_deadline(now, attempt));
            diag!(
                "FRAME WATCHDOG output={} recovery attempt={attempt} failed ({err}); retry in {}ms, still not rendering over the flip",
                output.output.name(),
                backoff.as_millis()
            );
            false
        }
    }
}

/// Render one output through `render_with`, gated on the output's
/// frame pacing: while its previous frame's page-flip is
/// outstanding the render is skipped and the damage coalesced
/// (`Ok(false)` — nothing presented, nothing lost: the VBlank
/// handler or the watchdog timer re-arms the redraw), so each
/// output renders at most once per its own refresh and a slow/dead
/// secondary never blocks or re-renders with the primary. Past the
/// watchdog budget the wait is logged once and STILL skipped —
/// rendering over an outstanding flip overwrites Smithay's queued
/// frame and advances damage/ages without scanout. Past the
/// recovery budget the output is reset first (`recover_output`)
/// and only then rendered. Only a queued frame marks the flip
/// outstanding; an empty (no-damage) frame and a failed render
/// leave the output renderable on the next round.
fn render_output<R, E>(
    output: &mut DrmOutput,
    renderer: &mut R,
    elements: &[E],
    allow_overlay_scanout: bool,
    locked: bool,
) -> Result<bool, Box<dyn std::error::Error>>
where
    R: Renderer + Bind<Dmabuf> + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: 'static,
    E: RenderElement<R>,
{
    let now = Instant::now();
    match output.pacing_gate(now) {
        FramePacing::Render => {}
        FramePacing::SkipCoalesce => return Ok(false),
        FramePacing::WatchdogWait => {
            output.log_watchdog_once(now);
            return Ok(false);
        }
        FramePacing::WatchdogRecover => {
            output.log_watchdog_once(now);
            if !recover_output(output, now) {
                return Ok(false);
            }
        }
    }
    let presented = render_with(
        &mut output.compositor,
        renderer,
        elements,
        allow_overlay_scanout,
        locked,
    )?;
    if presented {
        output.frame_queued(Instant::now());
    } else {
        // No damage: the coalesced scene is already on screen.
        output.redraw_pending = false;
    }
    Ok(presented)
}

/// Accept one new Wayland client into the display, recording its pid
/// like the nested backend does.
fn accept_client(data: &mut StandaloneLoop, stream: std::os::unix::net::UnixStream) {
    let mut dh = data.display.handle();
    let client_data = Arc::new(ClientState {
        events: data.state.client_events.clone(),
        ..Default::default()
    });
    match dh.insert_client(stream, client_data) {
        Ok(client) => {
            let pid = client
                .get_credentials(&dh)
                .ok()
                .map(|credentials| credentials.pid as u32);
            if let Some(pid) = pid {
                if let Some(client_state) = client.get_data::<ClientState>() {
                    if let Ok(mut slot) = client_state.pid.lock() {
                        *slot = Some(pid);
                    }
                }
            }
            if let Ok(mut events) = data.state.client_events.lock() {
                events.push(ClientEvent::Connected { pid });
            }
            data.clients.push(client);
        }
        Err(err) => diag!("failed to accept a Wayland client: {err}"),
    }
}

/// Run the standalone compositor until shutdown. Returns `Ok(())` on a
/// clean exit (signal); errors are fatal startup/runtime failures and
/// are reported by `main`.
/// Keep one calloop source per live bridge connection: readability
/// on a connection fd wakes the loop so a request is served in the
/// round it arrives. The listener fd alone (registered at setup)
/// only fires on *new* connections — data on an existing connection
/// never wakes the loop, and a request sits until some other source
/// fires. That is exactly what the first standalone adoption run
/// showed: every bridge request timed out at the Runtime while the
/// compositor only processed it once a QMP pointer move woke the
/// loop. Called at the end of every dispatch round (the listener
/// firing guarantees a round runs on every new connection, so a
/// fresh connection is watched from the next round on). Sources for
/// dead connections are removed in the same pass; the map is keyed
/// by the watch dup's own fd number, which is unique while the dup
/// lives, so a recycled stream number cannot alias a stale source.
/// Arm the one-shot submenu hover timer (M3): when a submenu hover
/// is pending and no timer is armed, insert a calloop `Timer` for
/// its deadline. The timer's callback opens the submenu through
/// `poll_menu_hover` and drops itself; a stale firing (the hover
/// moved on, or the menu closed) is a no-op, and the next round
/// re-arms for the current deadline — the loop is self-healing, and
/// no timer exists while no hover is pending, so an idle compositor
/// wakes for nothing. The round closure calls this after every
/// dispatch (it holds the loop handle — the libinput callback that
/// starts the hover does not).
fn arm_menu_hover_timer(handle: &LoopHandle<'_, StandaloneLoop>, data: &mut StandaloneLoop) {
    if data.menu_timer_token.is_some() {
        return;
    }
    let Some(deadline) = data.state.menu_hover_deadline() else {
        return;
    };
    match handle.insert_source(
        Timer::from_deadline(deadline),
        |_, _, data: &mut StandaloneLoop| {
            data.state.poll_menu_hover();
            data.menu_timer_token = None;
            TimeoutAction::Drop
        },
    ) {
        Ok(token) => data.menu_timer_token = Some(token),
        Err(err) => diag!("menu hover timer insert failed: {err}"),
    }
}

/// Arm the one-shot slow-keys timer (C14): when a slow-keys press
/// is pending and no timer is armed, insert a calloop `Timer` for
/// its deadline. The timer's callback forwards the press through
/// `poll_slow_keys` and drops itself; a stale firing (slow keys
/// disabled, or the press released early) is a no-op, and the next
/// round re-arms for the current deadline — the loop is
/// self-healing, and no timer exists while nothing is pending, so
/// an idle compositor wakes for nothing. The round closure calls
/// this after every dispatch (it holds the loop handle — the
/// libinput callback that starts the hold does not).
fn arm_slow_keys_timer(handle: &LoopHandle<'_, StandaloneLoop>, data: &mut StandaloneLoop) {
    if data.slow_keys_timer_token.is_some() {
        return;
    }
    let Some(deadline) = data.state.slow_keys_deadline() else {
        return;
    };
    match handle.insert_source(
        Timer::from_deadline(deadline),
        |_, _, data: &mut StandaloneLoop| {
            data.state.poll_slow_keys();
            data.slow_keys_timer_token = None;
            TimeoutAction::Drop
        },
    ) {
        Ok(token) => data.slow_keys_timer_token = Some(token),
        Err(err) => diag!("slow keys timer insert failed: {err}"),
    }
}

/// Arm the one-shot power timer (C15): when a suspend is pending,
/// the loop blocks on events, so without the timer a quiet system
/// would never reach the lock-grace deadline (the same reason the
/// menu hover and slow-keys polls need timers — see
/// `arm_slow_keys_timer`). The timer callback applies the power
/// poll, which suspends when the grace elapsed.
fn arm_power_timer(handle: &LoopHandle<'_, StandaloneLoop>, data: &mut StandaloneLoop) {
    if data.power_timer_token.is_some() {
        return;
    }
    let Some(deadline) = data.state.power_deadline() else {
        return;
    };
    match handle.insert_source(
        Timer::from_deadline(deadline),
        |_, _, data: &mut StandaloneLoop| {
            apply_power_action(data);
            data.power_timer_token = None;
            TimeoutAction::Drop
        },
    ) {
        Ok(token) => data.power_timer_token = Some(token),
        Err(err) => diag!("power timer insert failed: {err}"),
    }
}

/// Arm the one-shot render-retry timer: after a failed primary
/// render the retry waits out its backoff (see
/// `render_retry_delay`) even if no input/client event wakes the
/// loop — the timer re-arms `needs_redraw` at the deadline and
/// the round callback renders. Same self-healing shape as
/// `arm_power_timer`.
fn arm_render_retry_timer(handle: &LoopHandle<'_, StandaloneLoop>, data: &mut StandaloneLoop) {
    if data.render_retry_timer_token.is_some() {
        return;
    }
    let Some(deadline) = data.render_retry_at else {
        return;
    };
    match handle.insert_source(
        Timer::from_deadline(deadline),
        |_, _, data: &mut StandaloneLoop| {
            data.render_retry_timer_token = None;
            data.state.needs_redraw = true;
            TimeoutAction::Drop
        },
    ) {
        Ok(token) => data.render_retry_timer_token = Some(token),
        Err(err) => diag!("render retry timer insert failed: {err}"),
    }
}

/// Arm the one-shot frame-pacing watchdog timer: an output whose
/// page-flip never lands (lost VBlank) wakes the loop at its
/// watchdog deadline (to log the late flip once) and again at its
/// recovery deadline (to reset the output), with no input needed.
/// The timer only re-arms `needs_redraw`; the render round's gates
/// make the watchdog call. If the flip lands first, the VBlank
/// handler renders the coalesced frame and this firing is a
/// harmless extra round (no damage — an empty frame).
fn arm_pacing_watchdog_timer(handle: &LoopHandle<'_, StandaloneLoop>, data: &mut StandaloneLoop) {
    if data.pacing_timer_token.is_some() {
        return;
    }
    let Some(deadline) = data.drm.earliest_watchdog_deadline(Instant::now()) else {
        return;
    };
    match handle.insert_source(
        Timer::from_deadline(deadline),
        |_, _, data: &mut StandaloneLoop| {
            data.pacing_timer_token = None;
            data.state.needs_redraw = true;
            TimeoutAction::Drop
        },
    ) {
        Ok(token) => data.pacing_timer_token = Some(token),
        Err(err) => diag!("pacing watchdog timer insert failed: {err}"),
    }
}

/// Apply the per-output DPMS state: for each enabled output, set
/// DPMS to what `GenesisState::dpms_on_for` says (global idle /
/// suspend off, or the internal panel held off by a clamshell lid
/// close). Returns true when any set succeeded. Used by the idle
/// transition (after `poll_idle_outputs`) and by the power DPMS re-apply
/// (clamshell lid transitions) — one choke point, so an idle wake
/// or a resume never re-powers a closed panel.
fn apply_dpms(state: &GenesisState, drm: &mut DrmBackend) -> bool {
    let mut applied = false;
    for device_state in &mut drm.devices {
        let targets: Vec<(connector::Handle, bool)> = device_state
            .outputs
            .iter()
            .filter(|output| state.output_enabled(&output.output))
            .map(|output| (output.connector, state.dpms_on_for(&output.output)))
            .collect();
        for (connector, on) in targets {
            match device_state.set_dpms(connector, on) {
                Ok(()) => applied = true,
                Err(err) => diag!("DPMS set failed (on={on}): {err}"),
            }
        }
    }
    applied
}

/// Resume re-modeset: after a resume (C15 sysfs or logind
/// PrepareForSleep(false)), panel state is not trusted — re-apply
/// every output's current mode (`use_mode` + `reset_state`, the
/// same pair the display-mode switch uses) so the next frame
/// commits a full modeset, and abandon outstanding-flip pacing
/// (a flip queued before suspend will never report a VBlank).
/// A failure is logged and the flag still clears: retrying a
/// modeset every round would spin, and the next hotplug/DPMS
/// transition re-applies state anyway.
fn apply_resume_modeset(data: &mut StandaloneLoop) {
    if !data.state.power.resume_modeset_pending || data.drm.paused {
        return;
    }
    data.state.power.resume_modeset_pending = false;
    for device in data.drm.devices.iter_mut() {
        for output in device.outputs.iter_mut() {
            output.abandon_flip();
            let mode = output.mode;
            match output.compositor.use_mode(mode) {
                Ok(()) => {
                    if let Err(err) = output.compositor.reset_state() {
                        diag!(
                            "resume modeset: reset_state failed for output {}: {err:?}",
                            output.output.name()
                        );
                    } else {
                        let (w, h) = mode.size();
                        marker!(
                            "RESUME MODESET name={} mode={w}x{h}@{}",
                            output.output.name(),
                            mode.vrefresh()
                        );
                    }
                }
                Err(err) => diag!(
                    "resume modeset failed for output {}: {err:?}",
                    output.output.name()
                ),
            }
        }
    }
    data.state.needs_redraw = true;
}

/// Apply the per-round power poll: suspend when the lock grace
/// elapsed (or the session locked), re-apply per-output DPMS on a
/// clamshell lid transition. Called from the run callback (and from
/// the power timer) — see `power.rs`.
fn apply_power_action(data: &mut StandaloneLoop) {
    match data.state.poll_power() {
        PowerAction::None => {}
        PowerAction::DpmsApply => {
            if apply_dpms(&data.state, &mut data.drm) {
                marker!("DPMS APPLY");
            }
        }
        PowerAction::SuspendNow { reason } => {
            suspend_now_standalone(data, &reason);
        }
    }
}

/// Suspend now (standalone): pause the DRM devices exactly like
/// VT-switch-away, write the suspend state (blocks until resume),
/// then re-activate the devices and run the post-resume handling.
/// On a write error the devices are re-activated and the suspend
/// is aborted (displays back on, phase awake).
fn suspend_now_standalone(data: &mut StandaloneLoop, reason: &str) {
    data.state.begin_suspend(reason);
    for device_state in &mut data.drm.devices {
        device_state.device.pause();
    }
    data.drm.paused = true;
    let target = suspend_target(data.state.standalone);
    match execute_suspend(&target) {
        Ok(()) => {
            for device_state in &mut data.drm.devices {
                if let Err(err) = device_state.device.activate(false) {
                    diag!("failed to re-activate DRM device: {err}");
                }
            }
            data.drm.paused = false;
            data.drm.reset_frame_pacing();
            data.state.needs_redraw = true;
            data.state.finish_resume();
        }
        Err(err) => {
            for device_state in &mut data.drm.devices {
                if let Err(err) = device_state.device.activate(false) {
                    diag!("failed to re-activate DRM device: {err}");
                }
            }
            data.drm.paused = false;
            data.drm.reset_frame_pacing();
            data.state.abort_suspend(&err);
        }
    }
}

fn sync_bridge_sources(handle: &LoopHandle<'_, StandaloneLoop>, data: &mut StandaloneLoop) {
    let live: HashMap<RawFd, OwnedFd> = data
        .bridge
        .connection_watch_fds()
        .into_iter()
        .map(|fd| (fd.as_raw_fd(), fd))
        .collect();
    data.bridge_sources.retain(|fd, token| {
        if live.contains_key(fd) {
            true
        } else {
            handle.remove(*token);
            false
        }
    });
    for (fd, owned) in live {
        if data.bridge_sources.contains_key(&fd) {
            continue;
        }
        match handle.insert_source(
            Generic::new(owned, Interest::READ, CalloopMode::Level),
            |_, _, data: &mut StandaloneLoop| {
                data.bridge.poll(&mut data.state);
                Ok(PostAction::Continue)
            },
        ) {
            Ok(token) => {
                data.bridge_sources.insert(fd, token);
            }
            Err(err) => {
                diag!("bridge: cannot watch a connection fd: {err:?}");
            }
        }
    }
}

/// The human-readable name of a connector (`HDMI-A-1`, `eDP-1`, …),
/// for markers and diagnostics.
fn connector_name(device: &DrmDevice, connector: connector::Handle) -> String {
    device
        .get_connector(connector, false)
        .map(|info| format!("{:?}-{}", info.interface(), info.interface_id()))
        .unwrap_or_else(|_| format!("connector-{connector:?}"))
}

impl DrmDeviceState {
    /// Claim one picked connector on this device: create its wl
    /// output, register it with the state, modeset its surface, and
    /// build its DRM compositor. `renderer_formats` / `cursor_size`
    /// come from this device's renderer (the primary device's live
    /// in the state — see the caller). The caller pushes the returned
    /// `DrmOutput` into `self.outputs`. Claiming requests a redraw:
    /// a hotplugged output must light up with the desktop in the
    /// next round, not wait for the next damage event — and its
    /// compositor's damage tracker starts with the scene damaged, so
    /// the first render presents (P2).
    fn claim_output(
        &mut self,
        dh: &DisplayHandle,
        state: &mut GenesisState,
        pick: &PickedConnector,
        spec: output_mod::OutputSpec<'_>,
        renderer_formats: FormatSet,
        cursor_size: Size<u32, Buffer>,
    ) -> Result<DrmOutput, String> {
        let (mode_w, mode_h) = pick.mode.size();
        let name = spec.name;
        // The spec carries the location (mirror (0, 0) or the P3
        // extend position) — read it before the spec is moved into
        // the output creation below. The space mapping and the
        // advertised `wl_output` location are the same point.
        let location = spec.location;
        let wl_output = output_mod::create_output_with(dh, spec);
        state.add_output(wl_output.clone(), location);
        state.needs_redraw = true;
        let conn_name = connector_name(&self.device, pick.connector);
        let surface = self
            .device
            .create_surface(pick.crtc, pick.mode, &[pick.connector])
            .map_err(|err| format!("cannot create DRM surface for {conn_name}: {err}"))?;
        let allocator = GbmAllocator::new(
            self.gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );
        let import_node = DrmNode::from_file(self.device_fd.clone()).ok();
        let exporter = GbmFramebufferExporter::new(self.gbm.clone(), import_node);
        let compositor = DrmCompositor::new(
            &wl_output,
            surface,
            None,
            allocator,
            exporter,
            [Fourcc::Argb8888, Fourcc::Xrgb8888],
            renderer_formats,
            cursor_size,
            Some(self.gbm.clone()),
        )
        .map_err(|err| format!("cannot create DRM compositor for {conn_name}: {err:?}"))?;
        marker!(
            "OUTPUT CLAIMED name={name} connector={conn_name} mode={mode_w}x{mode_h}@{}",
            pick.mode.vrefresh()
        );
        // P5: record the per-output display info (connector, current
        // mode, reported modes) in the state, so the bridge
        // `display-output` / `display-status` ops can read it
        // without the DRM devices.
        // EDID identity before the head is advertised, so
        // make/model/serial ride the first head description.
        let color_caps = query_connector_color_caps(&self.device, pick.connector);
        let (make, model, serial) = match &color_caps.edid {
            Some(edid) => (Some(edid.make()), Some(edid.model()), edid.serial_text()),
            None => (None, None, None),
        };
        let modes: Vec<ModeInfo> = pick.modes.iter().map(mode_info).collect();
        state.output_display.insert(
            name.to_string(),
            OutputDisplay {
                connector: conn_name.clone(),
                mode: mode_info(&pick.mode),
                modes: dedup_modes(&modes),
                make,
                model,
                serial,
                vrr_capable: color_caps.vrr_capable,
                vrr_crtc: query_vrr_prop(&self.device, pick.crtc).is_some(),
                vrr_enabled: None,
                vrr_range_hz: color_caps
                    .edid
                    .as_ref()
                    .and_then(|edid| edid.vertical_range_hz),
                driver: query_driver_info(&self.device),
                present: PresentStats::default(),
            },
        );
        // Phase C2: advertise the head to every bound output
        // manager now that the runtime record (`add_output`) and
        // the mode list (above) both exist, so the head's modes
        // are the full reported list.
        crate::output_management::OutputManagementState::head_added(state, dh, name);
        // C17: derive the output's color state from its EDID
        // (queried above for identity) — an HDR-capable display
        // starts HDR-signalled, an SDR one starts SDR.
        if let Some(edid) = &color_caps.edid {
            let output_state = OutputColorState::from_edid(edid);
            // The output starts SDR; HDR is signalled later, once HDR
            // content is present (see `reevaluate_hdr_signalling`).
            if output_state.hdr_capable() {
                marker!(
                    "COLOR HDR-capable output {}: EDID reports HDR ({}), starts SDR",
                    name,
                    edid.manufacturer
                );
            }
            state.color_states.insert(name.to_string(), output_state);
        }
        let connector_state = state
            .color_states
            .get(name)
            .map(OutputColorState::connector_state);
        if let Some(connector_state) = connector_state {
            match apply_connector_color_state(
                &self.device,
                pick.connector,
                &color_caps,
                &connector_state,
            ) {
                Ok(_) => {}
                Err(err) => diag!("COLOR: cannot apply connector color state for {name}: {err}"),
            }
        }
        Ok(DrmOutput {
            connector: pick.connector,
            crtc: pick.crtc,
            mode: pick.mode,
            modes: pick.modes.clone(),
            native_mode: native_mode_from_modes(&pick.modes),
            output: wl_output,
            compositor,
            dpms_on: true,
            vrr_capable: color_caps.vrr_capable,
            vrr_prop: query_vrr_prop(&self.device, pick.crtc),
            vrr_applied: None,
            color_caps,
            applied_color_state: connector_state,
            frame_pending_since: None,
            redraw_pending: false,
            watchdog_logged: false,
            recovery_attempts: 0,
            next_recovery_at: None,
        })
    }
}

/// The native mode for a mode list: preferred, else largest by
/// area, ties by highest refresh — the same rule as
/// `native_mode` (which takes a connector `Info`), over the list
/// itself, so a claimed output can recover its native mode without
/// re-probing the connector.
fn native_mode_from_modes(modes: &[DrmMode]) -> DrmMode {
    *modes
        .iter()
        .max_by_key(|mode| {
            let (w, h) = mode.size();
            let preferred = mode.mode_type().contains(ModeTypeFlags::PREFERRED);
            (preferred, w as u32 * h as u32, mode.vrefresh())
        })
        .expect("modes is non-empty")
}

/// A DRM mode as bridge-facing mode info (P5): size, refresh, and
/// whether the display marks it preferred.
fn mode_info(mode: &DrmMode) -> ModeInfo {
    let (w, h) = mode.size();
    ModeInfo {
        w,
        h,
        // `ModeInfo.refresh` is millihertz (the protocol's unit),
        // computed exactly from the pixel clock + totals so a
        // 59.94 Hz mode is 59940, not the whole-hertz `vrefresh`
        // rounded to 60. `vrefresh` is only the fallback for a
        // synthetic mode with no timing to compute from.
        refresh: mode_refresh_mhz(mode),
        preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
    }
}

/// A DRM mode's exact refresh in millihertz (see
/// `display::refresh_mhz`); whole-hertz `vrefresh` only when the
/// mode carries no timing to compute from. Every consumer — the
/// wl_output mode, the runtime record, presentation feedback's
/// refresh period, the bridge reply — reads this one value, so
/// they can never disagree about the rate a game is pacing to.
fn mode_refresh_mhz(mode: &DrmMode) -> u32 {
    crate::display::refresh_mhz(mode.clock(), mode.hsync().2, mode.vsync().2, mode.vscan())
        .unwrap_or_else(|| mode.vrefresh() * 1000)
}

/// The kernel driver behind a DRM device (`DRM_IOCTL_VERSION`),
/// for the bridge `display-status` reply / benchmark-profile
/// identity. `None` when the query fails — the reply then omits
/// the driver instead of guessing one from the node name.
fn query_driver_info(device: &DrmDevice) -> Option<DriverInfo> {
    use smithay::reexports::drm::Device as _;
    let driver = device.get_driver().ok()?;
    Some(DriverInfo {
        name: driver.name().to_string_lossy().into_owned(),
        version: driver.version,
        date: driver.date().to_string_lossy().into_owned(),
    })
}

/// The space location for a newly claimed output (P3): mirror maps
/// every output at (0, 0) — one logical output. Extend puts a
/// secondary beside the union of the outputs already claimed, on
/// the arrangement's side — right of the rightmost, left of the
/// leftmost — so a second external display stacks beside the first
/// instead of on top of it (a third display is out of scope, but
/// the geometry stays sane if one appears).
fn location_for_pick(
    state: &GenesisState,
    pick: &PickedConnector,
    scale: f64,
    rotate: Transform,
) -> Point<i32, Logical> {
    let DisplayMode::Extend { side } = state.display_mode else {
        return Point::from((0, 0));
    };
    let secondary = crate::display::logical_size(
        Size::from((pick.mode.size().0 as i32, pick.mode.size().1 as i32)),
        scale,
        rotate,
    );
    // The first secondary goes beside the primary (see
    // `extend_location`); a further secondary goes beyond the union
    // edge, so it stacks beside the first instead of on top of it
    // (a third display is out of scope, but the geometry stays sane
    // if one appears).
    if state.outputs.len() == 1 {
        return crate::display::extend_location(state.output_size, secondary, side);
    }
    let union = state.union_rect();
    match side {
        crate::display::DisplaySide::Right => Point::from((union.loc.x + union.size.w, 0)),
        crate::display::DisplaySide::Left => Point::from((union.loc.x - secondary.w, 0)),
        crate::display::DisplaySide::Below => Point::from((0, union.loc.y + union.size.h)),
        crate::display::DisplaySide::Above => Point::from((0, union.loc.y - secondary.h)),
    }
}

/// Record a secondary output's per-display memory on release (P3):
/// the arrangement side in effect and the mode size it was running,
/// keyed by connector name — so a re-plug restores both. Only in
/// extend mode: mirror has no arrangement to remember, and a
/// mirror release must not overwrite the extend memory a re-plug
/// would restore. The primary is never recorded (it never leaves).
fn record_display_memory(state: &mut GenesisState, connector_name: &str, output: &DrmOutput) {
    if state
        .outputs
        .first()
        .is_some_and(|primary| *primary == output.output)
    {
        return;
    }
    let DisplayMode::Extend { side } = state.display_mode else {
        return;
    };
    state.remember_display(connector_name, side, output.mode.size());
}

/// Insert the calloop source for one device's DRM notifier
/// (page-flip completion + device errors). The closure matches the
/// VBlank CRTC to the output on that device, so the right
/// compositor's `frame_submitted` runs. Used at startup and by
/// `drain_pending_notifiers` for hotplug-added devices.
fn insert_drm_notifier_source(
    handle: &LoopHandle<'_, StandaloneLoop>,
    notifier: DrmDeviceNotifier,
    dev_id: libc::dev_t,
) -> Result<RegistrationToken, calloop::InsertError<DrmDeviceNotifier>> {
    handle.insert_source(
        notifier,
        move |event, metadata: &mut Option<DrmEventMetadata>, data: &mut StandaloneLoop| match event
        {
            DrmEvent::VBlank(crtc) => {
                if let Some(device) = data.drm.device_mut(dev_id) {
                    if let Some(output) = device.outputs.iter_mut().find(|o| o.crtc == crtc) {
                        // A frame was just presented: this is the frame
                        // boundary for the interactive-resize throttle
                        // (Option B — see `grabs.rs`): at most one
                        // configure per presented frame, with the
                        // latest recorded size. `Ok(None)` means no
                        // frame was pending, so nothing was presented
                        // and nothing flushes.
                        let presented = match output.compositor.frame_submitted() {
                            Ok(Some(_)) => {
                                data.state.flush_pending_resize_configure();
                                true
                            }
                            Ok(None) => false,
                            Err(err) => {
                                diag!("frame_submitted failed: {err:?}");
                                false
                            }
                        };
                        if presented {
                            // Per-output frame callbacks +
                            // presentation feedback, at scanout:
                            // the surfaces visible on THIS output
                            // are released by THIS output's VBlank,
                            // never by another output queueing a
                            // frame (the old any-output round rule
                            // released clients before any flip
                            // landed, feeding render-over-flip).
                            // The feedback carries the kernel's
                            // own flip timestamp + sequence when
                            // the event has them (frame-pacing
                            // ground truth for DRS), never a
                            // userspace clock reading dressed up
                            // as hardware timing.
                            let wl = output.output.clone();
                            let time = data.state.start_time.elapsed().as_millis() as u32;
                            let timing = match metadata.as_ref() {
                                Some(meta) => match meta.time {
                                    DrmEventTime::Monotonic(flip_time) => {
                                        PresentTiming::kernel(flip_time, meta.sequence)
                                    }
                                    DrmEventTime::Realtime(_) => {
                                        PresentTiming::kernel_sequence_only(
                                            monotonic_now(),
                                            meta.sequence,
                                        )
                                    }
                                },
                                None => PresentTiming::submitted(
                                    monotonic_now(),
                                    data.state.frames_presented,
                                ),
                            };
                            // Record the pacing ground truth for
                            // bridge readers (the engine daemon
                            // is not the Wayland client, so it
                            // cannot read wp_presentation itself).
                            if let Some(entry) =
                                data.state.output_display.get_mut(wl.name().as_str())
                            {
                                entry.present.record(
                                    timing.seq as u32,
                                    timing.hw_clock.then(|| {
                                        u64::try_from(timing.time.as_nanos()).unwrap_or(u64::MAX)
                                    }),
                                );
                            }
                            send_frames_for_output(&data.state, &wl, time);
                            send_presentation_feedback_for_output(&data.state, &wl, timing);
                        }
                        // Frame pacing: the flip landed (or errored —
                        // either way it is no longer outstanding), so
                        // this output may render again. Coalesced
                        // damage re-arms the redraw for one frame
                        // carrying the latest scene.
                        if output.frame_presented() {
                            data.state.needs_redraw = true;
                        }
                    }
                }
            }
            DrmEvent::Error(err) => diag!("DRM device error: {err}"),
        },
    )
}

/// Drain the pending DRM notifier work (see `StandaloneLoop`): remove
/// the sources of released devices, then insert the sources of
/// devices claimed on hotplug. Called from the per-round callback,
/// which is where the loop handle lives.
fn drain_pending_notifiers(handle: &LoopHandle<'_, StandaloneLoop>, data: &mut StandaloneLoop) {
    for token in data.pending_notifier_removals.drain(..) {
        handle.remove(token);
    }
    for dev_id in data.pending_notifiers.drain(..) {
        let Some(device_state) = data.drm.device_mut(dev_id) else {
            continue;
        };
        let Some(notifier) = device_state.notifier.take() else {
            continue;
        };
        match insert_drm_notifier_source(handle, notifier, dev_id) {
            Ok(token) => {
                if let Some(device_state) = data.drm.device_mut(dev_id) {
                    device_state.notifier_token = Some(token);
                }
            }
            Err(err) => diag!("cannot watch DRM device {dev_id}: {err:?}"),
        }
    }
}

/// Release one output from a device: unmap it from the state and
/// return its `DrmOutput` for the caller to drop (dropping the
/// compositor clears the CRTC). Returns `None` when the connector is
/// not claimed on this device.
fn release_output(
    state: &mut GenesisState,
    device_state: &mut DrmDeviceState,
    connector: connector::Handle,
) -> Option<DrmOutput> {
    let position = device_state
        .outputs
        .iter()
        .position(|o| o.connector == connector)?;
    let removed = device_state.outputs.remove(position);
    // P3: remember this output's arrangement + mode before it
    // leaves, so a re-plug restores it (extend only; the primary is
    // never recorded — see `record_display_memory`).
    let conn_name = connector_name(&device_state.device, removed.connector);
    record_display_memory(state, &conn_name, &removed);
    // P5: drop its per-output display info with it — a re-plug
    // re-claims the output and re-populates the entry.
    state.output_display.remove(removed.output.name().as_str());
    if !state.remove_output(&removed.output) {
        diag!(
            "OUTPUT RELEASED name={} connector={connector:?}: not in state outputs",
            removed.output.name()
        );
    }
    Some(removed)
}

/// Claim a newly appearing DRM device (udev `Added`): open it, and if
/// it has connected connectors, build its device state (GBM +
/// renderer) and claim its outputs. A device with no connected
/// connector is logged and retained in `skipped_devices` (by id and
/// path) so a later `Changed` can claim it when a cable is plugged
/// in (after-boot plug-in). The notifier is recorded for the
/// per-round drain (`pending_notifiers`). `mirror_size` is the
/// primary output's mode size (P2): a connector on the new device
/// joins the mirror at that size when it supports it, else its
/// native mode — the primary's mode never changes (see
/// `DrmBackend::mirror_mode_size`).
#[allow(clippy::too_many_arguments)]
fn claim_new_device(
    session: &mut LibSeatSession,
    devices: &mut Vec<DrmDeviceState>,
    state: &mut GenesisState,
    dh: &DisplayHandle,
    pending_notifiers: &mut Vec<libc::dev_t>,
    skipped_devices: &mut SkippedDevices,
    device_id: libc::dev_t,
    path: &Path,
    scale: f64,
    rotate: Transform,
    no_gles: bool,
    next_output_number: &mut u32,
    mirror_size: (u16, u16),
) {
    let (device, device_fd, notifier) = match open_drm_device(session, path) {
        Ok(triple) => triple,
        Err(err) => {
            diag!("cannot open new DRM device {}: {err}", path.display());
            return;
        }
    };
    let mut picks = match pick_all_outputs(&device, &HashSet::new(), false) {
        Ok(picks) => picks,
        Err(err) => {
            diag!(
                "cannot list connectors on new DRM device {}: {err}",
                path.display()
            );
            return;
        }
    };
    if picks.is_empty() {
        diag!(
            "new DRM device {} has no connected connector; ignoring",
            path.display()
        );
        // Retained (not dropped): a cable plugged in later raises
        // `Changed`, and the handler claims the device from this
        // list (after-boot plug-in).
        skipped_devices.retain(device_id, path.to_path_buf());
        return;
    }
    // Join rules (P2 mirror / P3 extend): mirror joins at the
    // primary's mode size when the connector supports it; `(0, 0)`
    // means no primary output (it matches no real mode) and every
    // pick keeps its native mode. Extend restores the remembered
    // mode for the connector when it still reports a mode at that
    // size, else keeps native — the primary's mode never changes.
    match state.display_mode {
        DisplayMode::Mirror => {
            if mirror_size != (0, 0) {
                for pick in picks.iter_mut() {
                    if !pick.apply_mode_size(mirror_size) {
                        diag!(
                            "new DRM device {}: connector {:?} has no mode for mirror size {}x{}; using native",
                            path.display(),
                            pick.connector,
                            mirror_size.0,
                            mirror_size.1
                        );
                    }
                }
            }
        }
        DisplayMode::Extend { .. } => {
            for pick in picks.iter_mut() {
                let conn_name = connector_name(&device, pick.connector);
                if let Some(remembered) = state.remembered_display(&conn_name) {
                    if pick.apply_mode_size(remembered.mode) {
                        diag!(
                            "new DRM device {}: connector {conn_name} restored remembered mode {}x{}",
                            path.display(),
                            remembered.mode.0,
                            remembered.mode.1
                        );
                    } else {
                        diag!(
                            "new DRM device {}: connector {conn_name} no longer has a mode at {}x{}; using native",
                            path.display(),
                            remembered.mode.0,
                            remembered.mode.1
                        );
                    }
                }
            }
        }
    }
    let gbm = match GbmDevice::new(device_fd.clone()) {
        Ok(gbm) => gbm,
        Err(err) => {
            diag!("cannot create GBM device for {}: {err}", path.display());
            return;
        }
    };
    let (renderer, egl_display) = match create_renderer(&gbm, no_gles, path) {
        Ok(pair) => pair,
        Err(err) => {
            diag!("no renderer available for {}: {err}", path.display());
            return;
        }
    };
    let renderer_formats = renderer.dmabuf_formats();
    let cursor_size = device.cursor_size();
    let mut device_state = DrmDeviceState {
        device,
        dev_id: device_id,
        device_fd,
        gbm,
        egl_display,
        renderer: Some(renderer),
        rounded_program: None,
        rounded_program_failed: false,
        color_program: None,
        rounded_color_program: None,
        color_program_failed: false,
        outputs: Vec::new(),
        notifier: Some(notifier),
        notifier_token: None,
    };
    for pick in &picks {
        let name = format!("SEVYN-{next_output_number}");
        *next_output_number += 1;
        let conn_name = connector_name(&device_state.device, pick.connector);
        let location = location_for_pick(state, pick, scale, rotate);
        match device_state.claim_output(
            dh,
            state,
            pick,
            pick.output_spec(&name, scale, rotate, location),
            renderer_formats.clone(),
            cursor_size,
        ) {
            Ok(output) => {
                diag!("OUTPUT CLAIMED name={name} connector={conn_name} (device added)");
                device_state.outputs.push(output);
            }
            Err(err) => {
                diag!(
                    "cannot claim output on new DRM device {}: {err}",
                    path.display()
                );
            }
        }
    }
    if device_state.outputs.is_empty() {
        diag!(
            "new DRM device {} yielded no claimable output",
            path.display()
        );
        return;
    }
    pending_notifiers.push(device_id);
    devices.push(device_state);
}

/// Re-probe a known device after a udev `Changed` event and
/// claim/release the difference. The `Changed` event does not name
/// the connector, so the re-probe (`force_probe = true`) is the
/// source of truth. Returns `true` when the primary connector was
/// lost — the caller takes the fatal path; the primary output is
/// never released here. `mirror_size` is the primary output's mode
/// size (P2): a newly connected connector joins the mirror at that
/// size when it supports it, else its native mode — the primary's
/// mode never changes, so the internal display is never re-modeset
/// (see `DrmBackend::mirror_mode_size`).
#[allow(clippy::too_many_arguments)]
fn reprobe_device(
    device_state: &mut DrmDeviceState,
    state: &mut GenesisState,
    dh: &DisplayHandle,
    scale: f64,
    rotate: Transform,
    primary_connector: Option<connector::Handle>,
    next_output_number: &mut u32,
    mirror_size: (u16, u16),
) -> bool {
    // The renderer formats come from this device's renderer — the
    // primary device's lives in the state, secondary devices keep
    // theirs in the device state.
    let (renderer_formats, cursor_size) = if let Some(renderer) = device_state.renderer.as_ref() {
        (renderer.dmabuf_formats(), device_state.device.cursor_size())
    } else {
        let Some(renderer) = state.drm_renderer.as_ref() else {
            diag!("no renderer for DRM device {}", device_state.dev_id);
            return false;
        };
        (renderer.dmabuf_formats(), device_state.device.cursor_size())
    };
    let mut used: HashSet<crtc::Handle> = device_state.outputs.iter().map(|o| o.crtc).collect();
    // Re-probe the connector STATES (force_probe = true): which
    // connectors are connected with modes right now. This is the
    // source of truth for the release decision — it must NOT go
    // through `pick_all_outputs`, whose CRTC assignment would drop
    // an already-claimed connector from the list when no CRTC is
    // free and falsely report it as disconnected.
    let resources = match device_state.device.resource_handles() {
        Ok(resources) => resources,
        Err(err) => {
            diag!("cannot re-probe DRM device {}: {err}", device_state.dev_id);
            return false;
        }
    };
    let mut connected: Vec<(connector::Handle, connector::Info)> = Vec::new();
    for handle in resources.connectors() {
        let info = match device_state.device.get_connector(*handle, true) {
            Ok(info) => info,
            Err(err) => {
                diag!("cannot re-probe connector {handle:?}: {err}");
                continue;
            }
        };
        if info.state() == connector::State::Connected && !info.modes().is_empty() {
            connected.push((*handle, info));
        }
    }
    // Claim newly connected connectors (skip the ones already claimed).
    for (handle, info) in &connected {
        if device_state.outputs.iter().any(|o| o.connector == *handle) {
            continue;
        }
        let Some(crtc) = pick_crtc(&device_state.device, resources.crtcs(), info, &used) else {
            diag!("hotplugged connector {handle:?} has no free CRTC (all pipes in use)");
            continue;
        };
        let mut pick = PickedConnector {
            connector: *handle,
            crtc,
            mode: native_mode(info),
            modes: info.modes().to_vec(),
            physical_mm: info.size(),
            is_internal: matches!(
                info.interface(),
                connector::Interface::EmbeddedDisplayPort
                    | connector::Interface::LVDS
                    | connector::Interface::DSI
            ),
        };
        // Join rules (P2 mirror / P3 extend): mirror joins at the
        // primary's mode size when the connector supports it; `(0,
        // 0)` means no primary output (it matches no real mode) and
        // the pick keeps its native mode. Extend restores the
        // remembered mode for the connector when it still reports a
        // mode at that size, else keeps native — the primary's mode
        // never changes.
        match state.display_mode {
            DisplayMode::Mirror => {
                if mirror_size != (0, 0) && !pick.apply_mode_size(mirror_size) {
                    diag!(
                        "hotplugged connector {handle:?} has no mode for mirror size {}x{}; using native",
                        mirror_size.0,
                        mirror_size.1
                    );
                }
            }
            DisplayMode::Extend { .. } => {
                let conn_name = connector_name(&device_state.device, pick.connector);
                if let Some(remembered) = state.remembered_display(&conn_name) {
                    if pick.apply_mode_size(remembered.mode) {
                        diag!(
                            "hotplugged connector {conn_name} restored remembered mode {}x{}",
                            remembered.mode.0,
                            remembered.mode.1
                        );
                    } else {
                        diag!(
                            "hotplugged connector {conn_name} no longer has a mode at {}x{}; using native",
                            remembered.mode.0,
                            remembered.mode.1
                        );
                    }
                }
            }
        }
        let name = format!("SEVYN-{next_output_number}");
        *next_output_number += 1;
        let conn_name = connector_name(&device_state.device, pick.connector);
        let location = location_for_pick(state, &pick, scale, rotate);
        match device_state.claim_output(
            dh,
            state,
            &pick,
            pick.output_spec(&name, scale, rotate, location),
            renderer_formats.clone(),
            cursor_size,
        ) {
            Ok(output) => {
                diag!("OUTPUT CLAIMED name={name} connector={conn_name} (hotplug)");
                used.insert(pick.crtc);
                device_state.outputs.push(output);
            }
            Err(err) => {
                diag!("cannot claim hotplugged output: {err}");
            }
        }
    }
    // Release newly disconnected connectors.
    let mut primary_lost = false;
    let released: Vec<connector::Handle> = device_state
        .outputs
        .iter()
        .filter(|o| !connected.iter().any(|(handle, _)| *handle == o.connector))
        .map(|o| o.connector)
        .collect();
    for connector in released {
        if Some(connector) == primary_connector {
            primary_lost = true;
            continue;
        }
        if let Some(removed) = release_output(state, device_state, connector) {
            diag!(
                "OUTPUT RELEASED name={} connector={connector:?} (unplugged)",
                removed.output.name()
            );
            drop(removed);
        }
    }
    primary_lost
}

/// One moved secondary output in `apply_display_mode_change`: its
/// geometry before the switch, its geometry after, and its wl
/// output — the window post-pass (migrate / shift) works from the
/// old geometry and the moved output.
type MovedOutput = (Rectangle<i32, Logical>, Rectangle<i32, Logical>, Output);

/// Apply a pending display-mode switch (P3): the bridge
/// `display-mode` op only sets `state.display_mode` + the dirty
/// flag (see `set_display_mode`); this runs once per round from the
/// run callback (see `run_standalone`), where the DRM backend is at
/// hand. The primary output is never re-modeset (P2's invariant —
/// its mode is the mirror size and the anchor of the arrangement);
/// only secondary outputs move:
///
/// 1. Per secondary output, pick the target mode: mirror → the
///    mode at the primary's mode size when the connector has one,
///    else keep the current mode (P2 §3(d) fallback); extend →
///    the remembered mode for the connector when it still reports
///    a mode at that size, else the native mode. A modeset failure
///    is logged and the old mode kept — never fatal, never touching
///    the primary. The modeset is `use_mode` (pending mode +
///    swapchain resize, applied on the next commit) followed by
///    `reset_state`, so the next frame is forced full — otherwise
///    an empty-damage frame would never commit the modeset.
/// 2. Re-map every output in the space at its new location —
///    mirror (0, 0), extend beside the union on the arrangement's
///    side, in claim order (see `location_for_pick`) — and announce
///    the new mode + location to clients via
///    `change_current_state`.
/// 3. Move the windows with their output: switching to mirror
///    migrates windows off each secondary's old geometry into the
///    primary (fullscreen → maximized, see
///    `migrate_windows_from_output`); staying in extend with a
///    moved output shifts its windows along with it (see
///    `shift_windows_from_output`). The pointer is clamped to the
///    new union, and a redraw is forced.
///
/// A switch with no secondaries claimed is a no-op that clears the
/// dirty flag — the mode is armed and applies when one hotplugs
/// (see the join rules in `claim_new_device` /
/// `reprobe_device`).
fn apply_display_mode_change(state: &mut GenesisState, drm: &mut DrmBackend) {
    let new_mode = state.display_mode;
    let primary_name = state.output.name();
    let primary_mode_size = drm
        .devices
        .iter()
        .flat_map(|device| device.outputs.iter())
        .find(|output| output.output.name() == primary_name)
        .map(|output| output.mode.size())
        .unwrap_or((0, 0));
    // Phase C2: whether any output's effective state diverged from
    // what the protocol / bridge asked for (a failed modeset or
    // DPMS set) — only then is the corrected state re-broadcast;
    // the requester already broadcast the intended state.
    let mut needs_broadcast = false;
    // (old geometry, new geometry, wl output) per moved secondary,
    // for the window post-pass below.
    let mut moved: Vec<MovedOutput> = Vec::new();

    // Phase C2: the primary's scale/transform (its mode is fixed —
    // see `resolve_configuration`). A protocol scale/rotation on
    // the primary updates the wl output state, the global scale /
    // transform (the primary IS the global default), and the
    // logical size; the secondaries' locations below follow the
    // new primary width. A no-op when nothing changed. C3: the
    // scale is fractional — the wl output takes the integer
    // variant for whole values and the fractional variant
    // otherwise (see `display::scale_for_output`).
    {
        let primary = state.output.clone();
        if let Some(runtime) = state.output_runtime.get(&primary.name()).copied() {
            // `output::Scale` (the wl-output scale enum), not
            // `utils::Scale` (the render-element scale).
            let current_scale = primary.current_scale().fractional_scale();
            if runtime.scale != current_scale || runtime.transform != primary.current_transform() {
                primary.change_current_state(
                    None,
                    Some(runtime.transform),
                    Some(crate::display::scale_for_output(runtime.scale)),
                    Some(Point::from((0, 0))),
                );
                state.output_scale = runtime.scale;
                state.output_transform = runtime.transform;
                state.output_size = crate::display::logical_size(
                    state.output_physical_size,
                    runtime.scale,
                    runtime.transform,
                );
                state.space.map_output(&primary, Point::from((0, 0)));
            }
        }
    }

    // Phase C2: power outputs on/off per their runtime record, in
    // a separate pass — `set_dpms` borrows the device mutably, so
    // it cannot run while an output is borrowed by the modeset loop
    // below. The trigger is the space mapping, not the DPMS flag:
    // the idle path powers panels off without unmapping, so only a
    // mapping change (disabled ↔ enabled) means the protocol moved
    // the output. An enabled output that is mapped, or a disabled
    // one that is already unmapped, needs no call.
    let mut dpms_actions: Vec<(usize, connector::Handle, bool)> = Vec::new();
    for (dev_idx, device) in drm.devices.iter().enumerate() {
        for output in device.outputs.iter() {
            if output.output.name() == primary_name {
                continue;
            }
            let enabled = state.output_enabled(&output.output);
            let mapped = state.space.output_geometry(&output.output).is_some();
            if enabled != mapped {
                dpms_actions.push((dev_idx, output.connector, enabled));
            }
        }
    }
    for (dev_idx, connector, on) in dpms_actions {
        if let Err(err) = drm.devices[dev_idx].set_dpms(connector, on) {
            diag!(
                "display mode: DPMS {} failed for connector {connector:?}: {err}",
                if on { "on" } else { "off" }
            );
            needs_broadcast = true;
        }
    }

    for device in drm.devices.iter_mut() {
        for output in device.outputs.iter_mut() {
            if output.output.name() == primary_name {
                continue;
            }
            // A modeset/disable abandons any flip queued on the old
            // mode — its VBlank may never arrive, and the modeset
            // itself only commits on the next rendered frame, so
            // pacing must not gate that frame. Coalesced damage is
            // kept; the switch forces a redraw below.
            output.abandon_flip();
            let wl = output.output.clone();
            let name = wl.name();
            // Phase C2: this output's runtime record — the mode /
            // scale / transform / enabled the protocol or bridge
            // asked for. The fallback is the global startup
            // scale/transform when the output has no record yet.
            let runtime = state.output_runtime.get(&name).copied();
            let (scale, transform) = runtime
                .map(|runtime| (runtime.scale, runtime.transform))
                .unwrap_or((state.output_scale, state.output.current_transform()));
            let old_geo = state.space.output_geometry(&wl).unwrap_or_else(|| {
                let (w, h) = output.mode.size();
                Rectangle::new(
                    Point::from((0, 0)),
                    crate::display::logical_size(
                        Size::from((w as i32, h as i32)),
                        scale,
                        transform,
                    ),
                )
            });
            // Phase C2: a disabled output is unmapped and skipped —
            // no modeset, no remap. Its windows migrate to the
            // primary (like an unplug), so none is stranded
            // off-screen. The DPMS-off already ran in the pre-pass.
            if !runtime.map(|runtime| runtime.enabled).unwrap_or(true) {
                state.space.unmap_output(&wl);
                state.migrate_windows_from_output(old_geo);
                continue;
            }
            let conn_name = connector_name(&device.device, output.connector);
            // The target mode (C2): the runtime record's mode when
            // the output reports one at that size (a protocol or
            // bridge mode request), else the arrangement-derived
            // target — mirror wants the primary's size, extend wants
            // the remembered mode or native.
            let target_mode = runtime
                .and_then(|runtime| output.mode_for_size((runtime.mode.0, runtime.mode.1)))
                .or_else(|| match new_mode {
                    DisplayMode::Mirror => output.mode_for_size(primary_mode_size),
                    DisplayMode::Extend { .. } => match state.remembered_display(&conn_name) {
                        Some(remembered) => output
                            .mode_for_size(remembered.mode)
                            .or(Some(output.native_mode)),
                        None => Some(output.native_mode),
                    },
                });
            let mut effective_mode = output.mode;
            if let Some(mode) = target_mode.filter(|mode| *mode != output.mode) {
                match output.compositor.use_mode(mode) {
                    Ok(()) => {
                        if let Err(err) = output.compositor.reset_state() {
                            diag!(
                                "display mode: reset_state failed for output {}: {err:?}; keeping mode",
                                wl.name()
                            );
                        } else {
                            output.mode = mode;
                            effective_mode = mode;
                            // P5: the mode in effect changed — keep
                            // the state-side display info in sync, so
                            // the bridge `display-status` reply
                            // reports the real mode, not the
                            // pre-switch one.
                            if let Some(entry) = state.output_display.get_mut(wl.name().as_str()) {
                                entry.mode = mode_info(&mode);
                            }
                            let (w, h) = mode.size();
                            marker!(
                                "DISPLAY MODESET name={} connector={conn_name} mode={w}x{h}@{}",
                                wl.name(),
                                mode.vrefresh()
                            );
                        }
                    }
                    Err(err) => {
                        diag!(
                            "display mode: modeset failed for output {} (keeping {:?}): {err:?}",
                            wl.name(),
                            output.mode.size()
                        );
                        // Phase C2: the effective mode differs from
                        // the advertised one — the corrected state
                        // is re-broadcast below.
                        needs_broadcast = true;
                    }
                }
            }
            // The new location, from the mode actually in effect
            // (a failed modeset keeps the old size — the location
            // must follow the real mode, not the wanted one) and
            // this output's runtime scale/transform (C2).
            let target_loc = match new_mode.side() {
                Some(side) => {
                    let logical = crate::display::logical_size(
                        Size::from((
                            effective_mode.size().0 as i32,
                            effective_mode.size().1 as i32,
                        )),
                        scale,
                        transform,
                    );
                    let union = state.union_rect();
                    match side {
                        DisplaySide::Right => Point::from((union.loc.x + union.size.w, 0)),
                        DisplaySide::Left => Point::from((union.loc.x - logical.w, 0)),
                        DisplaySide::Below => Point::from((0, union.loc.y + union.size.h)),
                        DisplaySide::Above => Point::from((0, union.loc.y - logical.h)),
                    }
                }
                None => Point::from((0, 0)),
            };
            let new_geo = Rectangle::new(
                target_loc,
                crate::display::logical_size(
                    Size::from((
                        effective_mode.size().0 as i32,
                        effective_mode.size().1 as i32,
                    )),
                    scale,
                    transform,
                ),
            );
            state.space.map_output(&wl, target_loc);
            let (w, h) = effective_mode.size();
            wl.change_current_state(
                Some(Mode {
                    size: Size::from((w as i32, h as i32)),
                    refresh: mode_refresh_mhz(&effective_mode) as i32,
                }),
                // Phase C2: the runtime scale/transform are applied
                // to the wl output here, with the mode + location.
                // C3: the scale is fractional (see
                // `display::scale_for_output`).
                Some(transform),
                Some(crate::display::scale_for_output(scale)),
                Some(target_loc),
            );
            // Phase C2: sync the runtime record to the effective
            // state — a failed modeset keeps the old mode, so the
            // record must say so (and the corrected state is
            // broadcast below).
            if let Some(record) = state.output_runtime.get_mut(&name) {
                record.mode = effective_mode.size();
                record.refresh = mode_refresh_mhz(&effective_mode);
                record.location = target_loc;
            }
            moved.push((old_geo, new_geo, wl));
        }
    }
    // Move the windows with their outputs (see the doc comment).
    match new_mode {
        DisplayMode::Mirror => {
            for (old_geo, new_geo, _) in &moved {
                if *old_geo != *new_geo {
                    state.migrate_windows_from_output(*old_geo);
                }
            }
        }
        DisplayMode::Extend { .. } => {
            for (old_geo, new_geo, wl) in &moved {
                let delta = new_geo.loc - old_geo.loc;
                state.shift_windows_from_output(*old_geo, delta, wl);
            }
        }
    }
    state.clamp_pointer_to_union();
    state.needs_redraw = true;
    state.display_mode_dirty = false;
    marker!(
        "DISPLAY MODE mode={} side={} outputs={}",
        new_mode.as_str(),
        new_mode.side().map_or("-", |side| side.as_str()),
        state.outputs.len()
    );
    // Phase C2: a failed modeset / DPMS set left the effective
    // state different from the advertised one — re-broadcast the
    // truth to every bound output manager.
    if needs_broadcast {
        let dh = state.dh.clone();
        crate::output_management::OutputManagementState::broadcast(state, &dh);
    }
}

pub fn run_standalone(config: StandaloneConfig) -> Result<(), Box<dyn std::error::Error>> {
    let started_at = Instant::now();
    // The panic hook is installed once in `main` (`logging.rs`); it
    // only logs, and the panic still unwinds, so the drops below still
    // run and the DRM fd still closes (see the module docs on DRM
    // master). No hook is installed here.

    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map_err(|_| "XDG_RUNTIME_DIR is not set; the Wayland socket has nowhere to live")?;

    // 1. Session first: the seat name drives udev discovery, and the
    // session opens the DRM and input devices.
    let (mut session, session_notifier) = LibSeatSession::new()
        .map_err(|err| format!("failed to open libseat session (no seat/logind?): {err:?}"))?;
    let seat = session.seat();

    // 2. Udev discovery for this seat.
    let udev_backend = UdevBackend::new(&seat)
        .map_err(|err| format!("failed to start udev discovery for seat {seat}: {err}"))?;
    let devices: Vec<(libc::dev_t, PathBuf)> = udev_backend
        .device_list()
        .map(|(id, path)| (id, path.to_path_buf()))
        .collect();
    if devices.is_empty() {
        return Err(format!(
            "no DRM device found for seat {seat} (no /dev/dri/card* on this seat)"
        )
        .into());
    }

    // 3. Open every DRM device and enumerate its connected
    // connectors. A device that fails to open, or yields no
    // connected connector with a mode, is logged and skipped — a
    // device with no connector is retained by id and path
    // (`skipped_devices`), so a later udev `Changed` can claim it
    // when a cable is plugged in (after-boot plug-in). Each entry
    // keeps its notifier until its calloop source is inserted
    // (step 9).
    let mut opened: Vec<OpenedDevice> = Vec::new();
    let mut skipped_devices = SkippedDevices::default();
    let mut last_error = String::new();
    for (dev_id, path) in &devices {
        let (device, device_fd, notifier) = match open_drm_device(&mut session, path) {
            Ok(triple) => triple,
            Err(err) => {
                diag!("skipping DRM device {}: {err}", path.display());
                last_error = err;
                continue;
            }
        };
        match pick_all_outputs(&device, &HashSet::new(), false) {
            Ok(picks) if !picks.is_empty() => {
                diag!(
                    "DRM device {} has {} connected connector(s)",
                    path.display(),
                    picks.len()
                );
                opened.push(OpenedDevice {
                    dev_id: *dev_id,
                    path: path.clone(),
                    device,
                    device_fd,
                    notifier,
                    picks,
                });
            }
            Ok(_) => {
                diag!(
                    "DRM device {} has no connected connector with a mode; skipping",
                    path.display()
                );
                // Retained (not dropped): a cable plugged in later
                // raises `Changed`, and the handler claims the
                // device from this list (after-boot plug-in).
                skipped_devices.retain(*dev_id, path.clone());
                last_error = "no connected connector with a mode".to_string();
            }
            Err(err) => {
                diag!("skipping DRM device {}: {err}", path.display());
                last_error = err;
            }
        }
    }
    if opened.is_empty() {
        return Err(format!("no usable DRM output on any device: {last_error}").into());
    }

    // 3b. P2 (mirror): one mode for every claimed output — the
    // common mode (HDMI §3(d)): the highest size every connector
    // supports, preferring the first external connector's preferred
    // mode when it is in the intersection. Each pick's mode becomes
    // its connector's mode for that size; a connector with no mode
    // at the size keeps its native mode (no common size — the
    // external display scales). The primary pick below therefore
    // already carries the mirror mode, and the `READY` / `OUTPUT
    // CLAIMED` lines name it per output — the GF65 proof reads the
    // picked mode from the log.
    {
        let total: usize = opened.iter().map(|device| device.picks.len()).sum();
        match pick_mirror_size_for_picks(opened.iter().flat_map(|device| device.picks.iter())) {
            Some(size) => {
                let mut applied = 0;
                for opened_device in opened.iter_mut() {
                    for pick in opened_device.picks.iter_mut() {
                        if pick.apply_mode_size(size) {
                            applied += 1;
                        }
                    }
                }
                marker!(
                    "MIRROR MODE mode={}x{} outputs={} common={}/{}",
                    size.0,
                    size.1,
                    total,
                    applied,
                    total
                );
            }
            None => {
                marker!(
                    "MIRROR MODE fallback=native-per-output reason=no-common-mode outputs={total}"
                );
            }
        }
    }

    // 4. The primary output: the internal panel when one is claimed,
    // else the first output claimed. The
    // primary device is moved first and its primary pick first, so
    // the claim order below is primary-first and the
    // `devices[0].outputs[0]` invariant holds.
    let primary_device_idx = opened
        .iter()
        .position(|opened_device| opened_device.picks.iter().any(|pick| pick.is_internal))
        .unwrap_or(0);
    let primary_pick_idx = opened[primary_device_idx]
        .picks
        .iter()
        .position(|pick| pick.is_internal)
        .unwrap_or(0);
    if primary_device_idx != 0 {
        opened.swap(0, primary_device_idx);
    }
    if primary_pick_idx != 0 {
        opened[0].picks.swap(0, primary_pick_idx);
    }
    let primary_pick = &opened[0].picks[0];
    // The primary pick's fields are copied out here: the primary
    // surface is created from `opened[0]` below (a mutable borrow),
    // so no borrow of `opened` may survive past this point.
    let primary_connector = primary_pick.connector;
    let primary_crtc = primary_pick.crtc;
    let primary_mode = primary_pick.mode;
    let primary_modes = primary_pick.modes.clone();
    let primary_native = native_mode_from_modes(&primary_modes);
    let primary_physical_mm = primary_pick.physical_mm;
    let (mode_w, mode_h) = primary_pick.mode.size();
    let mode_refresh = primary_pick.mode.vrefresh();
    let mode_size = Size::<i32, Physical>::from((mode_w as i32, mode_h as i32));
    let logical_size = crate::display::logical_size(mode_size, config.scale, config.rotate);
    let primary_name = connector_name(&opened[0].device, primary_pick.connector);
    diag!(
        "DRM output: {primary_name} mode {mode_w}x{mode_h}@{mode_refresh} scale={} rotate={:?}",
        config.scale,
        config.rotate
    );

    // 5. The DRM surface for the primary output.
    let primary_surface = opened[0]
        .device
        .create_surface(primary_crtc, primary_mode, &[primary_connector])
        .map_err(|err| format!("cannot create DRM surface for {primary_name}: {err}"))?;

    // 6. The Wayland display and the compositor state, with the
    // primary output at the native mode / scale / rotation.
    let mut display: Display<GenesisState> = Display::new()?;
    let dh: DisplayHandle = display.handle();
    let mut state = GenesisState::new_standalone(
        dh.clone(),
        logical_size,
        mode_size,
        config.scale,
        config.rotate,
        primary_physical_mm,
        (mode_refresh * 1000) as i32,
    );

    // 7. GBM + renderer + DRM compositor per device, then every
    // additional claimed output. The primary device's renderer goes
    // in the state (the dmabuf handler imports into it); secondary
    // devices keep theirs in the device state (P2 renders through
    // it). `primary_surface` is consumed by the primary device's
    // first output.
    let no_gles = config.no_gles
        || std::env::var("SEVYN_NO_GLES")
            .map(|v| v == "1")
            .unwrap_or(false);
    let mut next_output_number = 2u32;
    let mut primary_surface = Some(primary_surface);
    let mut renderer_kind = "pixman";
    let mut devices: Vec<DrmDeviceState> = Vec::new();
    for (device_idx, opened_device) in opened.into_iter().enumerate() {
        let OpenedDevice {
            dev_id,
            path,
            device,
            device_fd,
            notifier,
            picks,
        } = opened_device;
        let is_primary_device = device_idx == 0;
        // A secondary device that cannot build a GBM device or a
        // renderer is skipped, never fatal: the internal display
        // must come up even when the HDMI GPU is unusable (the
        // MacBook's nouveau half). Only the primary device's
        // failure stops startup.
        let gbm = match GbmDevice::new(device_fd.clone()) {
            Ok(gbm) => gbm,
            Err(err) if !is_primary_device => {
                diag!(
                    "skipping secondary DRM device {}: cannot create GBM device: {err}",
                    path.display()
                );
                continue;
            }
            Err(err) => {
                return Err(
                    format!("cannot create GBM device for {}: {err}", path.display()).into(),
                )
            }
        };
        let (renderer, egl_display) = match create_renderer(&gbm, no_gles, &path) {
            Ok(pair) => pair,
            Err(err) if !is_primary_device => {
                diag!(
                    "skipping secondary DRM device {}: no renderer available: {err}",
                    path.display()
                );
                continue;
            }
            Err(err) => {
                return Err(format!("no renderer available for {}: {err}", path.display()).into())
            }
        };
        let renderer_formats = renderer.dmabuf_formats();
        let cursor_size = device.cursor_size();
        let mut device_state = DrmDeviceState {
            device,
            dev_id,
            device_fd,
            gbm,
            egl_display,
            renderer: None,
            rounded_program: None,
            rounded_program_failed: false,
            color_program: None,
            rounded_color_program: None,
            color_program_failed: false,
            outputs: Vec::new(),
            notifier: Some(notifier),
            notifier_token: None,
        };
        if is_primary_device {
            renderer_kind = renderer.kind();
            // The primary compositor, from the surface created in
            // step 5. (The primary output itself is `state.output`,
            // created by `new_standalone`.)
            let surface = primary_surface
                .take()
                .expect("primary surface created in step 5");
            let allocator = GbmAllocator::new(
                device_state.gbm.clone(),
                GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            );
            let import_node = DrmNode::from_file(device_state.device_fd.clone()).ok();
            let exporter = GbmFramebufferExporter::new(device_state.gbm.clone(), import_node);
            let compositor: GenesisDrmCompositor = DrmCompositor::new(
                &state.output,
                surface,
                None,
                allocator,
                exporter,
                [Fourcc::Argb8888, Fourcc::Xrgb8888],
                renderer_formats.clone(),
                cursor_size,
                Some(device_state.gbm.clone()),
            )
            .map_err(|err| format!("cannot create DRM compositor for {primary_name}: {err:?}"))?;
            marker!(
                "OUTPUT CLAIMED name=SEVYN-1 connector={primary_name} mode={mode_w}x{mode_h}@{}",
                mode_refresh
            );
            // A1: the cursor-plane decision, logged once at startup so
            // the GF65 log proves which plane the cursor is on. The
            // hardware cursor plane is disabled (it does not display
            // on the GF65's Intel GPU) — the cursor is composited
            // into the primary plane via GL (see `render_with`).
            marker!("CURSOR PLANE mode=gl");
            state.drm_renderer = Some(renderer);
            // C17: the primary output's color caps + EDID (the same
            // query `claim_output` runs for later outputs). The output
            // name is `state.output`'s name (SEVYN-1 at startup).
            let primary_name = state.output.name();
            let primary_color_caps =
                query_connector_color_caps(&device_state.device, primary_connector);
            {
                let (make, model, serial) = match &primary_color_caps.edid {
                    Some(edid) => (Some(edid.make()), Some(edid.model()), edid.serial_text()),
                    None => (None, None, None),
                };
                state
                    .output_display
                    .entry(primary_name.clone())
                    .or_insert_with(|| OutputDisplay {
                        connector: connector_name(&device_state.device, primary_connector),
                        mode: mode_info(&primary_mode),
                        modes: dedup_modes(
                            &primary_modes.iter().map(mode_info).collect::<Vec<_>>(),
                        ),
                        make: make.clone(),
                        model: model.clone(),
                        serial: serial.clone(),
                        vrr_capable: primary_color_caps.vrr_capable,
                        vrr_crtc: query_vrr_prop(&device_state.device, primary_crtc).is_some(),
                        vrr_enabled: None,
                        vrr_range_hz: primary_color_caps
                            .edid
                            .as_ref()
                            .and_then(|edid| edid.vertical_range_hz),
                        driver: query_driver_info(&device_state.device),
                        present: PresentStats::default(),
                    });
                if let Some(entry) = state.output_display.get_mut(&primary_name) {
                    if entry.make.is_none() {
                        entry.make = make;
                        entry.model = model;
                        entry.serial = serial;
                    }
                    entry.vrr_capable = primary_color_caps.vrr_capable;
                    entry.vrr_crtc = query_vrr_prop(&device_state.device, primary_crtc).is_some();
                    if entry.vrr_range_hz.is_none() {
                        entry.vrr_range_hz = primary_color_caps
                            .edid
                            .as_ref()
                            .and_then(|edid| edid.vertical_range_hz);
                    }
                    if entry.driver.is_none() {
                        entry.driver = query_driver_info(&device_state.device);
                    }
                }
            }
            if let Some(edid) = &primary_color_caps.edid {
                let output_state = OutputColorState::from_edid(edid);
                // The output starts SDR; HDR is signalled later, once
                // HDR content is present (see `reevaluate_hdr_signalling`).
                if output_state.hdr_capable() {
                    marker!(
                        "COLOR HDR-capable output {}: EDID reports HDR ({}), starts SDR",
                        primary_name,
                        edid.manufacturer
                    );
                }
                state
                    .color_states
                    .insert(primary_name.clone(), output_state);
            }
            if let Some(connector_state) = state
                .color_states
                .get(&primary_name)
                .map(OutputColorState::connector_state)
            {
                if let Err(err) = apply_connector_color_state(
                    &device_state.device,
                    primary_connector,
                    &primary_color_caps,
                    &connector_state,
                ) {
                    diag!("COLOR: cannot apply connector color state for {primary_name}: {err}");
                }
            }
            device_state.outputs.push(DrmOutput {
                connector: primary_connector,
                crtc: primary_crtc,
                mode: primary_mode,
                // The literal sits in the device loop, so the
                // compiler cannot prove this arm runs once — clone
                // the (small) mode list instead of moving it.
                modes: primary_modes.clone(),
                native_mode: primary_native,
                output: state.output.clone(),
                compositor,
                dpms_on: true,
                vrr_capable: primary_color_caps.vrr_capable,
                vrr_prop: query_vrr_prop(&device_state.device, primary_crtc),
                vrr_applied: None,
                color_caps: primary_color_caps,
                applied_color_state: state
                    .color_states
                    .get(&primary_name)
                    .map(OutputColorState::connector_state),
                frame_pending_since: None,
                redraw_pending: false,
                watchdog_logged: false,
                recovery_attempts: 0,
                next_recovery_at: None,
            });
            // Additional connectors on the primary device.
            for pick in picks.iter().skip(1) {
                let name = format!("SEVYN-{next_output_number}");
                next_output_number += 1;
                let location = location_for_pick(&state, pick, config.scale, config.rotate);
                let output = device_state.claim_output(
                    &dh,
                    &mut state,
                    pick,
                    pick.output_spec(&name, config.scale, config.rotate, location),
                    renderer_formats.clone(),
                    cursor_size,
                )?;
                device_state.outputs.push(output);
            }
        } else {
            // A secondary device: its renderer lives in the device
            // state (P2 renders through it).
            device_state.renderer = Some(renderer);
            for pick in &picks {
                let name = format!("SEVYN-{next_output_number}");
                next_output_number += 1;
                let location = location_for_pick(&state, pick, config.scale, config.rotate);
                let output = device_state.claim_output(
                    &dh,
                    &mut state,
                    pick,
                    pick.output_spec(&name, config.scale, config.rotate, location),
                    renderer_formats.clone(),
                    cursor_size,
                )?;
                device_state.outputs.push(output);
            }
        }
        devices.push(device_state);
    }

    // 8. The dmabuf global, so clients can submit zero-copy buffers:
    // feedback built from the intersection of ALL claimed devices'
    // formats, so a buffer allocated against it imports on every
    // renderer (HDMI defect 1: the secondary renderer silently
    // drops surfaces whose Intel-tiled dmabufs it cannot import).
    // An empty intersection advertises the empty set and clients
    // fall back to SHM. The same helper re-runs on hotplug, when
    // the device set changes (see `rebuild_dmabuf_feedback`).
    rebuild_dmabuf_feedback(&mut state, &devices, &dh)?;

    // 8. The bridge socket (same channel as nested mode).
    let bridge = BridgeServer::bind(&runtime_dir, config.runtime_pid)?;

    // 9. The event loop and its sources.
    let mut event_loop: EventLoop<StandaloneLoop> = EventLoop::try_new()?;
    let loop_handle = event_loop.handle();
    let stop_signal: LoopSignal = event_loop.get_signal();

    let socket_source = ListeningSocketSource::with_name(&config.socket_name)?;
    let socket_name = socket_source.socket_name().to_string_lossy().into_owned();
    loop_handle.insert_source(socket_source, |stream, _, data| {
        accept_client(data, stream);
    })?;

    let display_fd = display
        .backend()
        .poll_fd()
        .try_clone_to_owned()
        .map_err(|err| format!("cannot duplicate Wayland display poll fd: {err}"))?;
    loop_handle.insert_source(
        Generic::new(display_fd, Interest::READ, CalloopMode::Level),
        |_, _, data: &mut StandaloneLoop| {
            if let Err(err) = data.display.dispatch_clients(&mut data.state) {
                diag!("dispatch_clients failed: {err}");
            }
            if let Err(err) = data.display.flush_clients() {
                diag!("flush_clients failed: {err}");
            }
            Ok(PostAction::Continue)
        },
    )?;

    let bridge_fd = bridge.poll_fd()?;
    loop_handle.insert_source(
        Generic::new(bridge_fd, Interest::READ, CalloopMode::Level),
        |_, _, data: &mut StandaloneLoop| {
            data.bridge.poll(&mut data.state);
            Ok(PostAction::Continue)
        },
    )?;

    // Libinput: pointer/keyboard/touch from the kernel devices, opened
    // through the libseat session.
    let mut libinput_context =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
    libinput_context
        .udev_assign_seat(&seat)
        .map_err(|err| format!("libinput cannot take seat {seat}: {err:?}"))?;
    let libinput_backend = LibinputInputBackend::new(libinput_context);
    loop_handle.insert_source(libinput_backend, |event, _, data: &mut StandaloneLoop| {
        input_mod::dispatch_libinput_event(&mut data.state, event);
    })?;

    // Udev: device add/change/remove. Hotplug lives here (see the
    // module docs): `Changed` on a known device re-probes its
    // connectors and claims/releases the difference; `Added` claims
    // a newly appearing device; `Removed` releases a secondary
    // device's outputs, and stops the loop only when the device
    // holds the primary output.
    let stop_on_output_lost = stop_signal.clone();
    let scale = config.scale;
    let rotate = config.rotate;
    loop_handle.insert_source(
        udev_backend,
        move |event, _, data: &mut StandaloneLoop| match event {
            UdevEvent::Added { device_id, path } => {
                let dh = data.display.handle();
                // Computed before the mutable borrows below: the
                // mirror size is a value, copied out here.
                let mirror_size = data.drm.mirror_mode_size(&data.state.output.name());
                let devices_before = data.drm.devices.len();
                claim_new_device(
                    &mut data.drm.session,
                    &mut data.drm.devices,
                    &mut data.state,
                    &dh,
                    &mut data.pending_notifiers,
                    &mut data.drm.skipped_devices,
                    device_id,
                    &path,
                    scale,
                    rotate,
                    no_gles,
                    &mut data.next_output_number,
                    mirror_size,
                );
                // Hotplug claim changes the device set: the dmabuf
                // feedback was built at startup from the startup
                // set only, so rebuild it to include the new
                // device (HDMI defect 1 — a TV plugged in after
                // boot). A claim that adds no device (no connected
                // connector) leaves the feedback untouched.
                if data.drm.devices.len() != devices_before {
                    if let Err(err) =
                        rebuild_dmabuf_feedback(&mut data.state, &data.drm.devices, &dh)
                    {
                        diag!("cannot rebuild dmabuf feedback after hotplug: {err}");
                    }
                }
            }
            UdevEvent::Changed { device_id } => {
                let dh = data.display.handle();
                let primary_connector = data
                    .drm
                    .devices
                    .first()
                    .and_then(|device| device.outputs.first())
                    .map(|output| output.connector);
                // Computed before the mutable device borrow below.
                let mirror_size = data.drm.mirror_mode_size(&data.state.output.name());
                let Some(device_state) = data.drm.device_mut(device_id) else {
                    // Never claimed: the device was skipped at
                    // startup (or on `Added`) for having no
                    // connected connector — a cable may have been
                    // plugged in since. Claim it like a newly
                    // appearing device instead of dropping the
                    // event (the after-boot HDMI plug-in case: the
                    // card exists at boot with nothing connected,
                    // so it never entered the claimed set).
                    if let Some(path) = data.drm.skipped_devices.take(device_id) {
                        diag!(
                            "DRM device changed: id {device_id} (was skipped); claiming {}",
                            path.display()
                        );
                        let devices_before = data.drm.devices.len();
                        claim_new_device(
                            &mut data.drm.session,
                            &mut data.drm.devices,
                            &mut data.state,
                            &dh,
                            &mut data.pending_notifiers,
                            &mut data.drm.skipped_devices,
                            device_id,
                            &path,
                            scale,
                            rotate,
                            no_gles,
                            &mut data.next_output_number,
                            mirror_size,
                        );
                        // Same device-set change as the `Added` arm:
                        // rebuild the feedback so the newly claimed
                        // device's formats constrain client buffers
                        // (HDMI defect 1).
                        if data.drm.devices.len() != devices_before {
                            if let Err(err) =
                                rebuild_dmabuf_feedback(&mut data.state, &data.drm.devices, &dh)
                            {
                                diag!("cannot rebuild dmabuf feedback after hotplug: {err}");
                            }
                        }
                    } else {
                        diag!("DRM device changed: id {device_id} (not claimed)");
                    }
                    return;
                };
                let primary_lost = reprobe_device(
                    device_state,
                    &mut data.state,
                    &dh,
                    scale,
                    rotate,
                    primary_connector,
                    &mut data.next_output_number,
                    mirror_size,
                );
                if primary_lost {
                    marker!("DRM OUTPUT LOST device={device_id} (primary connector disconnected)");
                    data.output_lost = true;
                    stop_on_output_lost.stop();
                }
            }
            UdevEvent::Removed { device_id } => {
                let Some(position) = data
                    .drm
                    .devices
                    .iter()
                    .position(|device| device.dev_id == device_id)
                else {
                    // It may have been skipped (never claimed) —
                    // forget it so a later `Changed` for a reused
                    // id cannot claim the stale path.
                    data.drm.skipped_devices.forget(device_id);
                    diag!("unclaimed DRM device removed: id {device_id}");
                    return;
                };
                if position == 0 {
                    // The primary device is gone: the fatal path, as
                    // before. (Devices are kept in claim order with
                    // the primary device first, so position 0 is the
                    // primary device.)
                    marker!("DRM OUTPUT LOST device={device_id}");
                    data.output_lost = true;
                    stop_on_output_lost.stop();
                    return;
                }
                let removed_device = data.drm.devices.remove(position);
                if let Some(token) = removed_device.notifier_token {
                    data.pending_notifier_removals.push(token);
                }
                for output in removed_device.outputs {
                    // P3: remember the arrangement + mode before
                    // the output leaves (extend only — see
                    // `record_display_memory`).
                    let conn_name = connector_name(&removed_device.device, output.connector);
                    record_display_memory(&mut data.state, &conn_name, &output);
                    data.state.remove_output(&output.output);
                    diag!(
                        "OUTPUT RELEASED name={} connector={:?} (device removed)",
                        output.output.name(),
                        output.connector
                    );
                    drop(output);
                }
                diag!("DRM device removed: id {device_id} (secondary; session continues)");
                // The device set shrank: rebuild the feedback so
                // clients allocate against the wider intersection
                // of the remaining devices (HDMI defect 1 — the
                // removed device's constraints no longer apply).
                let dh = data.display.handle();
                if let Err(err) = rebuild_dmabuf_feedback(&mut data.state, &data.drm.devices, &dh) {
                    diag!("cannot rebuild dmabuf feedback after device removal: {err}");
                }
            }
        },
    )?;

    // Session: VT switch away pauses the devices; switch back resumes.
    loop_handle.insert_source(
        session_notifier,
        |event, _, data: &mut StandaloneLoop| match event {
            SessionEvent::PauseSession => {
                for device_state in &mut data.drm.devices {
                    device_state.device.pause();
                }
                data.drm.paused = true;
                diag!("session paused (VT switch away); rendering suspended");
            }
            SessionEvent::ActivateSession => {
                for device_state in &mut data.drm.devices {
                    if let Err(err) = device_state.device.activate(false) {
                        diag!("failed to re-activate DRM device: {err}");
                    }
                }
                data.drm.paused = false;
                // Flips queued before the pause never report:
                // pacing must not wait for their VBlanks.
                data.drm.reset_frame_pacing();
                data.state.needs_redraw = true;
                diag!("session activated; rendering resumed");
            }
        },
    )?;

    // DRM page-flip completion, one source per claimed device:
    // acknowledge the presented frame so the compositor can submit
    // the next one. The run callback below renders if anything needs
    // a redraw. (Hotplug-added devices get their source from the
    // per-round drain — see `drain_pending_notifiers`.)
    let mut startup_notifiers: Vec<(libc::dev_t, DrmDeviceNotifier)> = devices
        .iter_mut()
        .filter_map(|device_state| {
            device_state
                .notifier
                .take()
                .map(|notifier| (device_state.dev_id, notifier))
        })
        .collect();
    for (dev_id, notifier) in startup_notifiers.drain(..) {
        let token = insert_drm_notifier_source(&loop_handle, notifier, dev_id)?;
        if let Some(device_state) = devices.iter_mut().find(|d| d.dev_id == dev_id) {
            device_state.notifier_token = Some(token);
        }
    }

    // Signals: SIGTERM / SIGINT stop the loop for a clean shutdown.
    let stop_on_signal = stop_signal.clone();
    loop_handle.insert_source(
        Signals::new(&[Signal::SIGTERM, Signal::SIGINT])?,
        move |signal, _, _data: &mut StandaloneLoop| {
            diag!("caught signal {signal:?}; shutting down");
            stop_on_signal.stop();
        },
    )?;

    // Children (the Shell, apps) connect through this socket.
    std::env::set_var("WAYLAND_DISPLAY", &socket_name);

    // logind: connect before the loop data takes the state (the
    // handshake mirrors its state into `state.logind`).
    let mut state = state;
    let logind = LogindClient::connect(&mut state);
    let mut loop_data = StandaloneLoop {
        state,
        display,
        bridge,
        logind,
        drm: DrmBackend {
            session,
            devices,
            skipped_devices,
            paused: false,
        },
        clients: Vec::new(),
        output_lost: false,
        started_at,
        socket_up_at: None,
        bridge_sources: HashMap::new(),
        pending_notifiers: Vec::new(),
        pending_notifier_removals: Vec::new(),
        menu_timer_token: None,
        slow_keys_timer_token: None,
        power_timer_token: None,
        next_output_number,
        render_failures: 0,
        render_retry_at: None,
        render_retry_timer_token: None,
        pacing_timer_token: None,
    };

    // logind readability wakes the loop: a PrepareForSleep on an
    // idle desktop must be handled (lock + inhibitor release)
    // without waiting for input. The per-round poll below is the
    // drain safety net, same as the bridge.
    if let Some(logind_fd) = loop_data
        .logind
        .as_ref()
        .and_then(|logind| logind.poll_fd())
    {
        loop_handle.insert_source(
            Generic::new(logind_fd, Interest::READ, CalloopMode::Level),
            |_, _, data: &mut StandaloneLoop| {
                if let Some(logind) = data.logind.as_mut() {
                    logind.poll(&mut data.state);
                }
                Ok(PostAction::Continue)
            },
        )?;
    }

    // The READY marker: the socket is up and the outputs are claimed.
    let socket_up_ms = started_at.elapsed().as_millis();
    loop_data.socket_up_at = Some(Instant::now());
    marker!(
        "READY socket={socket_name} bridge={} output={}x{}@{} backend=drm scale={} renderer={renderer_kind} socket_up_ms={socket_up_ms} runtime_pid={} outputs={}",
        loop_data.bridge.path.display(),
        logical_size.w,
        logical_size.h,
        mode_refresh,
        config.scale,
        config
            .runtime_pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "(any same-uid)".to_string()),
        loop_data.state.outputs.len()
    );

    // The first frame goes out immediately (the empty desktop), so the
    // startup budget is measured against a real present, not the first
    // client commit.
    if let Err(err) = render_drm(&mut loop_data) {
        diag!("first frame failed: {err}");
        loop_data.render_failures = 1;
        loop_data.render_retry_at = Some(Instant::now() + render_retry_delay(1));
        loop_data.state.needs_redraw = true;
    }

    // TEST-ONLY fault injection (Stage 3 milestone 10: "major crashes
    // produce useful logs"). When the environment variable
    // `SEVYN_TEST_PANIC=1` is set, the compositor deliberately panics
    // here — after READY and after the first frame, so the crash path
    // is exercised on a live DRM session: the panic hook emits the
    // `SEVYN CRASH` marker, the unwind drops the DRM device (releasing
    // DRM master), and the process exits 101. This is test
    // infrastructure, not a product feature: it is off unless the
    // variable is set to exactly `1`, it is never set by init or by
    // the image, and `standalone-check.sh` is its only caller. See
    // `compositor/RECOVERY.md`.
    if std::env::var("SEVYN_TEST_PANIC")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        panic!("SEVYN_TEST_PANIC=1: test-only fault injection after READY");
    }

    // Each dispatch round ends here: drain client events, reconcile the
    // surface registry, pump the idle-notifier's timers, apply any
    // pending DPMS transition, and present if anything changed.
    event_loop.run(None, &mut loop_data, |data| {
        data.state.drain_client_events();
        data.state.reconcile_surfaces();
        data.state.prune_lock_surfaces();
        // Refresh the space every round, before any render or
        // flush: this populates each mapped window's output map
        // (what `outputs_for_element` reads) and sends output
        // enter/leave. The DRM backend never called it — only the
        // nested backend did, on resize — so when frame callbacks
        // moved to per-output VBlank release, every mapped window
        // reported no outputs, no VBlank released it, and apps
        // froze after their first frame while the shell (layer
        // surfaces, released unconditionally) stayed alive.
        // Smithay's own guidance: refresh periodically, at best
        // before every Wayland socket flush. The primary-output
        // fallback in `window_released_on` (render.rs) is the
        // belt to this braces.
        data.state.space.refresh();
        if let Some(logind) = data.logind.as_mut() {
            logind.poll(&mut data.state);
        }
        apply_resume_modeset(data);
        data.state.pump_idle_timers();
        // Menus (M3): open any submenu whose hover delay elapsed,
        // and arm the one-shot timer for a pending hover — the loop
        // blocks on events, so without the timer a stationary
        // pointer would never open the submenu (see
        // `arm_menu_hover_timer`).
        data.state.poll_menu_hover();
        arm_menu_hover_timer(&loop_handle, data);
        // C14: forward any slow-keys press whose hold delay
        // elapsed, and arm the one-shot timer for a pending press
        // — the loop blocks on events, so without the timer a held
        // key would never forward (see `arm_slow_keys_timer`).
        data.state.poll_slow_keys();
        arm_slow_keys_timer(&loop_handle, data);
        // Phase C15: the suspend / lid poll, then its one-shot
        // timer (so a quiet system still reaches the lock-grace
        // deadline).
        apply_power_action(data);
        arm_power_timer(&loop_handle, data);
        // Idle/DPMS (see `idle.rs`): transitions are reported
        // exactly once by `poll_idle_outputs`, per output; the
        // hardware call and its errors are this backend's job. A
        // failed DPMS set is logged, never fatal — the display
        // state is then unknown, and the next transition retries it.
        let idle_transitions = data.state.poll_idle_outputs();
        if !idle_transitions.is_empty() {
            // DPMS applies per output — an idle laptop with HDMI
            // attached powers only the outputs that have actually
            // been idle off, and input wakes only the one it
            // happened on. Phase C2: a protocol-disabled output
            // stays off — the idle path must not wake a display
            // the user turned off, and must not re-power one that
            // was never on. Phase C15: the per-output decision is
            // in `apply_dpms`, which holds the internal panel off
            // on a clamshell lid close instead of waking it, and
            // C18: `dpms_on_for` also holds an output whose own
            // idle-off / explicit off policy is set.
            if apply_dpms(&data.state, &mut data.drm) {
                for (name, on) in &idle_transitions {
                    marker!("DPMS output={name} {}", if *on { "ON" } else { "OFF" });
                }
            }
        }
        // P3: a pending display-mode switch applies here, before the
        // render — the bridge op only arms the mode + the dirty
        // flag (see `apply_display_mode_change`), and the switch
        // itself (modesets, remaps, window migration) runs once per
        // round, in the same pattern as the DPMS transition above.
        if data.state.display_mode_dirty {
            apply_display_mode_change(&mut data.state, &mut data.drm);
        }
        // Render, unless a failed primary render's backoff is
        // still running (boot-plugged hardening — a persistently
        // failing render must not retry at client-commit rate and
        // spin the CPU). `needs_redraw` stays set through the
        // backoff; the retry timer wakes the loop at the deadline.
        let retry_due = data
            .render_retry_at
            .map(|at| Instant::now() >= at)
            .unwrap_or(true);
        if data.state.needs_redraw && retry_due {
            match render_drm(data) {
                Ok(_) => {
                    data.render_failures = 0;
                    data.render_retry_at = None;
                }
                Err(err) => {
                    data.render_failures = data.render_failures.saturating_add(1);
                    let delay = render_retry_delay(data.render_failures);
                    data.render_retry_at = Some(Instant::now() + delay);
                    diag!(
                        "render failed ({} consecutive, retry in {}ms): {err}",
                        data.render_failures,
                        delay.as_millis()
                    );
                }
            }
        }
        arm_render_retry_timer(&loop_handle, data);
        arm_pacing_watchdog_timer(&loop_handle, data);
        // Bridge, every round — not just when its fd is readable.
        // The per-connection sources (see `sync_bridge_sources`,
        // below) make readability wake the loop, and `poll` flushes
        // a reply in the same call that handled its request, so a
        // reply no longer waits for the next round. This per-round
        // poll stays as the drain/flush safety net (queued
        // `chromium_died` events, degraded detection, a reply left
        // over from a partial write). The nested backend polls the
        // bridge every round for the same reason (see `backend.rs`).
        data.bridge.poll(&mut data.state);
        sync_bridge_sources(&loop_handle, data);
        // DRM notifier sources for hotplug-added devices (and
        // removals of released ones) — the udev callback has no
        // loop handle, so it records the work here (see
        // `drain_pending_notifiers`).
        drain_pending_notifiers(&loop_handle, data);
        // Flush after every dispatch round. The display-fd source only
        // flushes when a client SENDS something; without this, events
        // queued outside a client dispatch — pointer/keyboard events
        // from libinput, presentation feedback from a render, focus
        // changes from reconcile — sit in the socket buffer until some
        // client happens to send a message, and a quiet client never
        // receives them at all. (That is exactly what the first
        // standalone-check run showed: the POINTER BUTTON / KEY markers
        // fired, but neither test client ever logged the events.) The
        // nested backend flushes after every round for the same reason
        // (see `backend.rs`); the standalone backend must do the same.
        // A failed flush is logged, never fatal — a dead client is
        // reaped by the next dispatch.
        if let Err(err) = data.display.flush_clients() {
            diag!("flush_clients failed: {err}");
        }
    })?;

    // Clean shutdown: ask every application to close, flush, drop the
    // bridge socket, then exit. Dropping `loop_data` closes the DRM fd
    // (releasing DRM master) and the libseat session.
    let mut loop_data = loop_data;
    diag!(
        "shutting down with {} Wayland client(s) connected",
        loop_data.clients.len()
    );
    loop_data.state.close_all_surfaces();
    let _ = loop_data.display.dispatch_clients(&mut loop_data.state);
    let _ = loop_data.display.flush_clients();
    let _ = std::fs::remove_file(&loop_data.bridge.path);
    if loop_data.output_lost {
        return Err("DRM output lost (device removed)".into());
    }
    marker!("SHUTDOWN clean");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::allocator::{Format, Modifier};

    /// The GF65 black-screen guard: the first frame must not poke
    /// `VRR_ENABLED` to restate fixed refresh — not on a panel
    /// without adaptive sync, and not on a capable one either.
    /// Only transitions Genesis owns are written.
    #[test]
    fn vrr_write_needed_skips_the_boot_poke() {
        // Boot, desktop, incapable panel with a CRTC property.
        assert!(!vrr_write_needed(false, false, true, None, false));
        // Boot, desktop, capable panel: still no initial write.
        assert!(!vrr_write_needed(false, true, true, None, false));
        // No property: never.
        assert!(!vrr_write_needed(false, true, false, None, true));
        // Entering fullscreen / forced on: write.
        assert!(vrr_write_needed(false, true, true, None, true));
        assert!(vrr_write_needed(false, true, true, Some(false), true));
        // Leaving fullscreen after Genesis enabled it: write.
        assert!(vrr_write_needed(false, true, true, Some(true), false));
        // Steady state: no write.
        assert!(!vrr_write_needed(false, true, true, Some(true), true));
        assert!(!vrr_write_needed(false, true, true, Some(false), false));
        // While locked: never write, even a transition Genesis
        // owns — the CRTC is not poked until unlock.
        assert!(!vrr_write_needed(true, true, true, None, true));
        assert!(!vrr_write_needed(true, true, true, Some(false), true));
        assert!(!vrr_write_needed(true, true, true, Some(true), false));
    }

    /// While locked the lock surface always composites — never
    /// primary- or overlay-plane scanout, hidden cursor or not.
    #[test]
    fn frame_flags_never_scan_out_while_locked() {
        assert_eq!(frame_flags(true, true), FrameFlags::empty());
        assert_eq!(frame_flags(false, true), FrameFlags::empty());
        assert_eq!(
            frame_flags(true, false),
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT
        );
        assert_eq!(
            frame_flags(false, false),
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
        );
    }

    #[test]
    fn parse_scale_accepts_positive_scales() {
        assert_eq!(parse_scale("1"), Ok(1.0));
        assert_eq!(parse_scale("2"), Ok(2.0));
        assert_eq!(parse_scale("3"), Ok(3.0));
        assert_eq!(parse_scale("1.5"), Ok(1.5));
        assert_eq!(parse_scale("1.25"), Ok(1.25));
    }

    #[test]
    fn parse_scale_rejects_non_positive_and_non_numeric() {
        assert!(parse_scale("0").is_err());
        assert!(parse_scale("-1").is_err());
        assert!(parse_scale("nan").is_err());
        assert!(parse_scale("inf").is_err());
        assert!(parse_scale("two").is_err());
        assert!(parse_scale("").is_err());
    }

    #[test]
    fn parse_rotate_accepts_quarter_turns() {
        assert_eq!(parse_rotate("0"), Ok(Transform::Normal));
        assert_eq!(parse_rotate("90"), Ok(Transform::_90));
        assert_eq!(parse_rotate("180"), Ok(Transform::_180));
        assert_eq!(parse_rotate("270"), Ok(Transform::_270));
    }

    #[test]
    fn parse_rotate_rejects_anything_else() {
        assert!(parse_rotate("45").is_err());
        assert!(parse_rotate("360").is_err());
        assert!(parse_rotate("-90").is_err());
        assert!(parse_rotate("ninety").is_err());
    }

    /// Build a `FormatSet` from (fourcc, modifier) pairs, for the
    /// dmabuf-feedback tests.
    fn formats(pairs: &[(Fourcc, Modifier)]) -> FormatSet {
        pairs
            .iter()
            .map(|(code, modifier)| Format {
                code: *code,
                modifier: *modifier,
            })
            .collect()
    }

    /// A `FormatSet` as a sorted vec, so tests compare sets without
    /// depending on insertion order (`FormatSet` has no `PartialEq`).
    fn sorted(formats: &FormatSet) -> Vec<Format> {
        let mut v: Vec<Format> = formats.iter().cloned().collect();
        v.sort_by_key(|f| (f.code as u32, u64::from(f.modifier)));
        v
    }

    /// The GF65 case (HDMI defect 1): the Intel primary advertises
    /// Xrgb8888/Argb8888 with Y-tiling and Linear; the Pixman
    /// secondary advertises Linear only. The feedback keeps exactly
    /// the Linear pairs — the tiled pairs are dropped, so clients
    /// allocate buffers the secondary can import.
    #[test]
    fn dmabuf_feedback_intersection_keeps_only_shared_pairs() {
        let intel = formats(&[
            (Fourcc::Xrgb8888, Modifier::I915_y_tiled),
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::I915_y_tiled),
            (Fourcc::Argb8888, Modifier::Linear),
        ]);
        let pixman = formats(&[
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::Linear),
        ]);
        assert_eq!(
            sorted(&intersect_dmabuf_formats(&[intel, pixman])),
            sorted(&formats(&[
                (Fourcc::Xrgb8888, Modifier::Linear),
                (Fourcc::Argb8888, Modifier::Linear),
            ]))
        );
    }

    /// A fourcc code present on only one device is dropped from the
    /// feedback, even if the other device shares a different code.
    #[test]
    fn dmabuf_feedback_intersection_drops_unshared_fourcc() {
        let a = formats(&[
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::Linear),
        ]);
        let b = formats(&[(Fourcc::Xrgb8888, Modifier::Linear)]);
        assert_eq!(
            sorted(&intersect_dmabuf_formats(&[a, b])),
            sorted(&formats(&[(Fourcc::Xrgb8888, Modifier::Linear)]))
        );
    }

    /// The same code with disjoint modifiers intersects to nothing:
    /// a modifier is per-pair, not per-code.
    #[test]
    fn dmabuf_feedback_intersection_disjoint_modifiers_is_empty() {
        let a = formats(&[(Fourcc::Xrgb8888, Modifier::I915_y_tiled)]);
        let b = formats(&[(Fourcc::Xrgb8888, Modifier::Linear)]);
        assert!(intersect_dmabuf_formats(&[a, b]).iter().next().is_none());
    }

    /// One device: the intersection is the set itself, so
    /// single-GPU behaviour is unchanged.
    #[test]
    fn dmabuf_feedback_intersection_of_one_set_is_the_set() {
        let only = formats(&[
            (Fourcc::Xrgb8888, Modifier::I915_y_tiled),
            (Fourcc::Xrgb8888, Modifier::Linear),
        ]);
        assert_eq!(
            sorted(&intersect_dmabuf_formats(&[only.clone()])),
            sorted(&only)
        );
    }

    /// No devices: the empty set, not a panic.
    #[test]
    fn dmabuf_feedback_intersection_empty_input_is_empty() {
        assert!(intersect_dmabuf_formats(&[]).iter().next().is_none());
    }

    /// The rebuild path's core computation (primary + secondaries):
    /// plugging in a second device narrows the feedback to the
    /// pairs every device can import — the hotplug half of HDMI
    /// defect 1. Same GF65 shape as the intersection test, through
    /// the entry point the rebuild helper uses.
    #[test]
    fn dmabuf_feedback_rebuild_adds_new_device_narrows() {
        let intel = formats(&[
            (Fourcc::Xrgb8888, Modifier::I915_y_tiled),
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::I915_y_tiled),
            (Fourcc::Argb8888, Modifier::Linear),
        ]);
        let pixman = formats(&[
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::Linear),
        ]);
        assert_eq!(
            sorted(&feedback_formats(&intel, &[pixman])),
            sorted(&formats(&[
                (Fourcc::Xrgb8888, Modifier::Linear),
                (Fourcc::Argb8888, Modifier::Linear),
            ]))
        );
    }

    /// The removal half: when a device leaves, the feedback widens
    /// again to the intersection of the devices that remain — the
    /// removed device's constraints stop applying, so clients can
    /// allocate the tiled formats again.
    #[test]
    fn dmabuf_feedback_rebuild_removes_device_widens() {
        let primary = formats(&[
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::Linear),
        ]);
        let narrow = formats(&[(Fourcc::Xrgb8888, Modifier::Linear)]);
        let wide = formats(&[
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::Linear),
        ]);
        assert_eq!(
            sorted(&feedback_formats(&primary, &[narrow, wide.clone()])),
            sorted(&formats(&[(Fourcc::Xrgb8888, Modifier::Linear)]))
        );
        assert_eq!(
            sorted(&feedback_formats(&primary, &[wide])),
            sorted(&primary)
        );
    }

    /// The DRM scene list is front-to-back (topmost first): the
    /// cursor first, then popups, then the space. A cursor appended
    /// last would be drawn bottommost in the framebuffer and covered
    /// by every opaque surface — the GF65 symptom (visible over the
    /// transparent dock/top bar, invisible over the wallpaper and
    /// app windows).
    #[test]
    fn drm_scene_order_is_front_to_back_cursor_first() {
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        use smithay::backend::renderer::element::{Id, Kind};
        use smithay::backend::renderer::utils::CommitCounter;
        use smithay::utils::{Point, Rectangle, Size};

        fn solid(kind: Kind) -> SolidColorRenderElement {
            SolidColorRenderElement::new(
                Id::new(),
                Rectangle::new(Point::from((0, 0)), Size::from((10, 10))),
                CommitCounter::default(),
                Color32F::new(1.0, 0.0, 0.0, 1.0),
                kind,
            )
        }

        let cursor = solid(Kind::Cursor);
        let popup_a = solid(Kind::Unspecified);
        let popup_b = solid(Kind::Unspecified);
        let space_a = solid(Kind::Unspecified);
        let space_b = solid(Kind::Unspecified);
        let expected = vec![
            cursor.id().clone(),
            popup_a.id().clone(),
            popup_b.id().clone(),
            space_a.id().clone(),
            space_b.id().clone(),
        ];
        let assembled =
            assemble_drm_scene(Some(cursor), vec![popup_a, popup_b], vec![space_a, space_b]);
        let actual: Vec<Id> = assembled.iter().map(|e| e.id().clone()).collect();
        assert_eq!(actual, expected);

        // No cursor: popups still precede the space.
        let popup = solid(Kind::Unspecified);
        let space = solid(Kind::Unspecified);
        let expected = vec![popup.id().clone(), space.id().clone()];
        let assembled = assemble_drm_scene(None, vec![popup], vec![space]);
        let actual: Vec<Id> = assembled.iter().map(|e| e.id().clone()).collect();
        assert_eq!(actual, expected);
    }

    /// `bring_cursor_to_front` restores the cursor to the front
    /// after the overlay insertions prepend in front of it (Issue
    /// 3): a scene of [menu, cursor, popup, space] — the order
    /// `collect_drm_elements_gles` produces with a menu open — comes
    /// back as [cursor, menu, popup, space], and a scene with no
    /// cursor is unchanged.
    #[test]
    fn bring_cursor_to_front_restores_cursor_first() {
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        use smithay::backend::renderer::element::{Id, Kind};
        use smithay::backend::renderer::utils::CommitCounter;
        use smithay::utils::{Point, Rectangle, Size};

        fn solid(kind: Kind) -> SolidColorRenderElement {
            SolidColorRenderElement::new(
                Id::new(),
                Rectangle::new(Point::from((0, 0)), Size::from((10, 10))),
                CommitCounter::default(),
                Color32F::new(1.0, 0.0, 0.0, 1.0),
                kind,
            )
        }

        let menu = solid(Kind::Unspecified);
        let cursor = solid(Kind::Cursor);
        let popup = solid(Kind::Unspecified);
        let space = solid(Kind::Unspecified);
        let expected = vec![
            cursor.id().clone(),
            menu.id().clone(),
            popup.id().clone(),
            space.id().clone(),
        ];
        let ordered = bring_cursor_to_front(vec![menu, cursor, popup, space]);
        let actual: Vec<Id> = ordered.iter().map(|e| e.id().clone()).collect();
        assert_eq!(actual, expected);

        // No cursor: the list is unchanged.
        let a = solid(Kind::Unspecified);
        let b = solid(Kind::Unspecified);
        let expected = vec![a.id().clone(), b.id().clone()];
        let ordered = bring_cursor_to_front(vec![a, b]);
        let actual: Vec<Id> = ordered.iter().map(|e| e.id().clone()).collect();
        assert_eq!(actual, expected);
    }

    /// A `MirrorMode` literal for the selection tests.
    fn mode(width: u16, height: u16, refresh: u32, preferred: bool) -> MirrorMode {
        MirrorMode {
            width,
            height,
            refresh,
            preferred,
        }
    }

    /// §3(d), single output: the mirror size is the primary's native
    /// size — a single output keeps exactly today's behaviour, even
    /// when the connector lists a larger non-preferred mode.
    #[test]
    fn mirror_size_single_output_keeps_native() {
        let modes = [mode(1920, 1080, 60, true), mode(2560, 1440, 60, false)];
        let connectors: [(&[MirrorMode], bool, (u16, u16)); 1] = [(&modes, true, (1920, 1080))];
        assert_eq!(pick_mirror_size(&connectors), Some((1920, 1080)));
    }

    /// §3(d), the typical GF65 case: laptop 1080p + 4K TV → mirror
    /// at 1080p, the highest size both support (the TV upscales).
    #[test]
    fn mirror_size_laptop_plus_4k_tv_is_1080p() {
        let internal = [mode(1920, 1080, 60, true), mode(1280, 720, 60, false)];
        let external = [
            mode(3840, 2160, 30, true),
            mode(1920, 1080, 60, false),
            mode(1280, 720, 60, false),
        ];
        let connectors: [(&[MirrorMode], bool, (u16, u16)); 2] = [
            (&internal, true, (1920, 1080)),
            (&external, false, (3840, 2160)),
        ];
        assert_eq!(pick_mirror_size(&connectors), Some((1920, 1080)));
    }

    /// §3(d): the external's preferred mode wins when it is in the
    /// intersection, even when a larger size is also common.
    #[test]
    fn mirror_size_prefers_external_preferred_when_in_intersection() {
        let internal = [mode(3840, 2160, 30, true), mode(1920, 1080, 60, false)];
        let external = [mode(1920, 1080, 60, true), mode(3840, 2160, 30, false)];
        let connectors: [(&[MirrorMode], bool, (u16, u16)); 2] = [
            (&internal, true, (3840, 2160)),
            (&external, false, (1920, 1080)),
        ];
        assert_eq!(pick_mirror_size(&connectors), Some((1920, 1080)));
    }

    /// §3(d): the external's preferred mode is outside the
    /// intersection, so the mirror is the largest common size.
    #[test]
    fn mirror_size_external_preferred_outside_intersection_falls_to_largest_common() {
        let internal = [mode(2560, 1440, 60, true), mode(1920, 1080, 60, false)];
        let external = [mode(3840, 2160, 30, true), mode(1920, 1080, 60, false)];
        let connectors: [(&[MirrorMode], bool, (u16, u16)); 2] = [
            (&internal, true, (2560, 1440)),
            (&external, false, (3840, 2160)),
        ];
        assert_eq!(pick_mirror_size(&connectors), Some((1920, 1080)));
    }

    /// §3(d) fallback: no common size → `None`, and each connector
    /// keeps its native mode (the external display scales).
    #[test]
    fn mirror_size_empty_intersection_is_none() {
        let internal = [mode(1920, 1080, 60, true)];
        let external = [mode(1280, 1024, 60, true)];
        let connectors: [(&[MirrorMode], bool, (u16, u16)); 2] = [
            (&internal, true, (1920, 1080)),
            (&external, false, (1280, 1024)),
        ];
        assert_eq!(pick_mirror_size(&connectors), None);
    }

    /// The mirror matches on size, not on refresh: the two
    /// connectors need not agree on a refresh rate for the size to
    /// be common (each CRTC runs its own timing for the size).
    #[test]
    fn mirror_size_matches_on_size_not_refresh() {
        let internal = [mode(1920, 1080, 60, true)];
        let external = [mode(1920, 1080, 50, false), mode(1920, 1080, 59, true)];
        let connectors: [(&[MirrorMode], bool, (u16, u16)); 2] = [
            (&internal, true, (1920, 1080)),
            (&external, false, (1920, 1080)),
        ];
        assert_eq!(pick_mirror_size(&connectors), Some((1920, 1080)));
    }

    /// The per-connector mode for a mirror size — the hotplug join
    /// rule: a connector joining the mirror at the primary's mode
    /// size uses its preferred mode at that size, else the highest
    /// refresh at that size; `None` (keep native) when it reports
    /// no mode at that size.
    #[test]
    fn mirror_mode_for_size_prefers_preferred_then_highest_refresh() {
        let modes = [
            mode(1920, 1080, 50, false),
            mode(1920, 1080, 60, true),
            mode(1920, 1080, 75, false),
        ];
        assert_eq!(
            mirror_mode_for_size(&modes, (1920, 1080)),
            Some(mode(1920, 1080, 60, true))
        );
        let modes = [mode(1920, 1080, 50, false), mode(1920, 1080, 75, false)];
        assert_eq!(
            mirror_mode_for_size(&modes, (1920, 1080)),
            Some(mode(1920, 1080, 75, false))
        );
        assert_eq!(mirror_mode_for_size(&modes, (1280, 720)), None);
    }

    /// The after-boot plug-in bookkeeping (pure part): a skipped
    /// device is retained by id and path, and claiming takes it out
    /// — the `Changed` handler's lookup. The claim itself
    /// (`claim_new_device`: open + pick + modeset) is DRM-coupled
    /// and not unit-testable; the real proof is GF65 + a real HDMI
    /// display.
    #[test]
    fn skipped_devices_take_returns_the_path_and_forgets_it() {
        let mut skipped = SkippedDevices::default();
        skipped.retain(1, PathBuf::from("/dev/dri/card1"));
        assert_eq!(skipped.take(1), Some(PathBuf::from("/dev/dri/card1")));
        // Claiming takes the entry out: a second `Changed` for the
        // same id finds nothing to claim (the device is in the
        // claimed set by then).
        assert_eq!(skipped.take(1), None);
    }

    #[test]
    fn skipped_devices_take_returns_none_for_an_unknown_id() {
        let mut skipped = SkippedDevices::default();
        skipped.retain(1, PathBuf::from("/dev/dri/card1"));
        assert_eq!(skipped.take(2), None);
        // The unknown lookup leaves the retained entry alone.
        assert_eq!(skipped.take(1), Some(PathBuf::from("/dev/dri/card1")));
    }

    #[test]
    fn skipped_devices_retain_replaces_the_path_for_the_same_id() {
        let mut skipped = SkippedDevices::default();
        skipped.retain(1, PathBuf::from("/dev/dri/card1"));
        skipped.retain(1, PathBuf::from("/dev/dri/card0"));
        assert_eq!(skipped.take(1), Some(PathBuf::from("/dev/dri/card0")));
    }

    #[test]
    fn skipped_devices_forget_drops_the_entry_and_is_a_no_op_when_absent() {
        let mut skipped = SkippedDevices::default();
        skipped.retain(1, PathBuf::from("/dev/dri/card1"));
        skipped.retain(2, PathBuf::from("/dev/dri/card2"));
        // A `Removed` for one id forgets only that entry.
        skipped.forget(1);
        assert_eq!(skipped.take(1), None);
        assert_eq!(skipped.take(2), Some(PathBuf::from("/dev/dri/card2")));
        // Forgetting an id that was never skipped is a no-op.
        skipped.forget(9);
        assert_eq!(skipped.take(9), None);
    }

    #[test]
    fn skipped_devices_holds_several_ids_independently() {
        let mut skipped = SkippedDevices::default();
        skipped.retain(1, PathBuf::from("/dev/dri/card1"));
        skipped.retain(2, PathBuf::from("/dev/dri/card2"));
        skipped.retain(3, PathBuf::from("/dev/dri/card3"));
        assert_eq!(skipped.take(2), Some(PathBuf::from("/dev/dri/card2")));
        assert_eq!(skipped.take(1), Some(PathBuf::from("/dev/dri/card1")));
        assert_eq!(skipped.take(3), Some(PathBuf::from("/dev/dri/card3")));
        assert_eq!(skipped.take(1), None);
    }

    #[test]
    fn frame_pacing_renders_when_no_flip_outstanding() {
        assert_eq!(frame_pacing_decision(None, 60_000), FramePacing::Render);
        assert_eq!(frame_pacing_decision(None, 0), FramePacing::Render);
    }

    #[test]
    fn frame_pacing_skips_and_coalesces_while_flip_outstanding() {
        // 60 Hz: a flip 1 ms old, and one just inside the watchdog
        // budget (3 periods = 50 ms), both skip — the secondary
        // never re-renders at pointer-motion rate.
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_millis(1)), 60_000),
            FramePacing::SkipCoalesce
        );
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_millis(49)), 60_000),
            FramePacing::SkipCoalesce
        );
        // A 30 Hz TV gets its full three periods (100 ms): at
        // 60 ms the flip is merely slow, not lost.
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_millis(60)), 30_000),
            FramePacing::SkipCoalesce
        );
    }

    #[test]
    fn frame_pacing_watchdog_waits_instead_of_rendering_over_the_flip() {
        // At/past the watchdog budget the output still does NOT
        // render: queueing over the outstanding flip overwrites
        // Smithay's queued frame and advances damage/ages without
        // scanout (the MacBook alternating blank/content). It waits
        // — logged once — until the recovery budget.
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_millis(50)), 60_000),
            FramePacing::WatchdogWait
        );
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_millis(999)), 60_000),
            FramePacing::WatchdogWait
        );
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_millis(100)), 30_000),
            FramePacing::WatchdogWait
        );
        assert!(FramePacing::WatchdogWait.blocks_render());
        assert!(FramePacing::SkipCoalesce.blocks_render());
        assert!(!FramePacing::Render.blocks_render());
        assert!(!FramePacing::WatchdogRecover.blocks_render());
    }

    #[test]
    fn frame_pacing_watchdog_recovers_only_past_the_recovery_budget() {
        // 60 Hz: recovery at 1 s (thirty periods is 500 ms, the
        // floor wins). 24 Hz: 1.25 s. A pathological 1 Hz mode caps
        // at 2 s; unknown refresh assumes 60 Hz.
        assert_eq!(frame_recovery_timeout(60_000), Duration::from_secs(1));
        assert_eq!(frame_recovery_timeout(24_000), Duration::from_millis(1_250));
        assert_eq!(frame_recovery_timeout(1_000), Duration::from_secs(2));
        assert_eq!(frame_recovery_timeout(0), Duration::from_secs(1));
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_secs(1)), 60_000),
            FramePacing::WatchdogRecover
        );
        assert_eq!(
            frame_pacing_decision(Some(Duration::from_secs(5)), 60_000),
            FramePacing::WatchdogRecover
        );
        // No age ever yields a plain render over an outstanding
        // flip — the invariant the old watchdog broke.
        for age_ms in [0, 1, 49, 50, 500, 999, 1_000, 60_000] {
            assert_ne!(
                frame_pacing_decision(Some(Duration::from_millis(age_ms)), 60_000),
                FramePacing::Render,
                "age {age_ms}ms must not render over the flip"
            );
        }
    }

    #[test]
    fn recovery_backoff_doubles_and_caps() {
        assert_eq!(recovery_backoff(1), Duration::from_secs(1));
        assert_eq!(recovery_backoff(2), Duration::from_secs(2));
        assert_eq!(recovery_backoff(3), Duration::from_secs(4));
        assert_eq!(recovery_backoff(4), Duration::from_secs(8));
        assert_eq!(recovery_backoff(100), Duration::from_secs(8));
    }

    #[test]
    fn recovery_backoff_deadline_bounds_successful_recoveries_too() {
        // The deadline `recover_output` now sets on the success
        // path as well as the failure path: repeated resets of an
        // output whose VBlank stays lost space out 1 s, 2 s, 4 s,
        // then 8 s, instead of blacking once per recovery budget.
        let now = Instant::now();
        assert_eq!(next_recovery_deadline(now, 1), now + Duration::from_secs(1));
        assert_eq!(next_recovery_deadline(now, 2), now + Duration::from_secs(2));
        assert_eq!(next_recovery_deadline(now, 3), now + Duration::from_secs(4));
        assert_eq!(next_recovery_deadline(now, 9), now + Duration::from_secs(8));
    }

    #[test]
    fn renderer_policy_fences_nouveau_off_gles() {
        // The MacBook HDMI kill: nouveau never gets a GL context,
        // so no client dmabuf is imported into it and no custom
        // program is compiled there.
        assert_eq!(
            renderer_policy(Some("nouveau"), false),
            RendererPolicy::Pixman("nouveau-failsafe")
        );
        // Every other driver keeps GLES, including unknown.
        assert_eq!(renderer_policy(Some("i915"), false), RendererPolicy::Gles);
        assert_eq!(renderer_policy(Some("amdgpu"), false), RendererPolicy::Gles);
        assert_eq!(renderer_policy(None, false), RendererPolicy::Gles);
        // Forced off wins over everything.
        assert_eq!(
            renderer_policy(Some("i915"), true),
            RendererPolicy::Pixman("gles-disabled")
        );
        assert_eq!(
            renderer_policy(None, true),
            RendererPolicy::Pixman("gles-disabled")
        );
    }

    #[test]
    fn frame_watchdog_timeout_is_three_periods_clamped() {
        assert_eq!(frame_watchdog_timeout(60_000), Duration::from_millis(50));
        assert_eq!(frame_watchdog_timeout(30_000), Duration::from_millis(100));
        assert_eq!(frame_watchdog_timeout(24_000), Duration::from_millis(125));
        // 240 Hz: three periods is 12.5 ms — the 50 ms floor wins.
        assert_eq!(frame_watchdog_timeout(240_000), Duration::from_millis(50));
        // A pathological 1 Hz mode: the 500 ms ceiling wins.
        assert_eq!(frame_watchdog_timeout(1_000), Duration::from_millis(500));
        // Unknown refresh assumes 60 Hz.
        assert_eq!(frame_watchdog_timeout(0), Duration::from_millis(50));
    }

    #[test]
    fn render_retry_delay_backs_off_and_caps() {
        assert_eq!(render_retry_delay(1), Duration::from_millis(100));
        assert_eq!(render_retry_delay(2), Duration::from_millis(200));
        assert_eq!(render_retry_delay(3), Duration::from_millis(400));
        assert_eq!(render_retry_delay(5), Duration::from_millis(1_600));
        assert_eq!(render_retry_delay(6), Duration::from_millis(2_000));
        assert_eq!(render_retry_delay(100), Duration::from_millis(2_000));
    }
}
