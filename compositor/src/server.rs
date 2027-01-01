// SPDX-License-Identifier: GPL-3.0-or-later
//! Server state — the Smithay `State` and its protocol handlers.
//!
//! [`GenesisState`] owns everything the compositor serves: the Wayland
//! globals (compositor, shm, output, seat, xdg-shell), the single output,
//! the `Space<Window>` scene, the surface registry, and the input handles.
//!
//! Design rules enforced here (see COMPOSITOR_PLAN.md):
//!
//! * **One output.** Stage 2 has exactly one output, mapped into the
//!   scene at (0, 0). Multi-output is an explicit follow-up.
//! * **Compositor-owned placement.** Windows are placed by
//!   [`GenesisState::place_window`] (cascade); clients never position
//!   themselves. Stage 4 adoption moves elements in this same scene.
//! * **No invented policy.** Focus follows the documented Stage 2 default
//!   (see `input.rs`): new toplevel takes focus; pointer press raises and
//!   focuses. The Shell's own focus policy arrives with the Shell.
//! * **No `wlr_*` / C core.** Smithay 0.7 only, Rust end to end.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use calloop::EventLoop;
use smithay::{
    backend::allocator::Buffer,
    backend::input::TabletToolDescriptor,
    backend::renderer::{
        damage::OutputDamageTracker, element::memory::MemoryRenderBuffer, gles::GlesTexProgram,
    },
    delegate_compositor, delegate_content_type, delegate_cursor_shape, delegate_dmabuf,
    delegate_foreign_toplevel_list, delegate_fractional_scale, delegate_idle_inhibit,
    delegate_idle_notify, delegate_input_method_manager, delegate_keyboard_shortcuts_inhibit,
    delegate_layer_shell, delegate_output, delegate_pointer_constraints, delegate_pointer_gestures,
    delegate_presentation, delegate_relative_pointer, delegate_seat, delegate_session_lock,
    delegate_shm, delegate_single_pixel_buffer, delegate_tablet_manager,
    delegate_text_input_manager, delegate_viewporter, delegate_virtual_keyboard_manager,
    delegate_xdg_activation, delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{layer_map_for_output, LayerSurface, PopupManager, Space, Window, WindowSurfaceType},
    input::{
        pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
        touch::TouchHandle,
        Seat, SeatHandler, SeatState,
    },
    output::Output,
    reexports::wayland_server::{
        backend::{ClientData, ClientId, DisconnectReason},
        delegate_dispatch, delegate_global_dispatch,
        protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_surface::WlSurface},
        Client, DisplayHandle, Resource,
    },
    utils::{Logical, Physical, Point, Rectangle, Serial, Size, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{with_states, CompositorClientState, CompositorHandler, CompositorState},
        content_type::ContentTypeState,
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState},
        foreign_toplevel_list::ForeignToplevelListState,
        idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState},
        idle_notify::{IdleNotifierHandler, IdleNotifierState},
        input_method::InputMethodManagerState,
        output::{OutputHandler, OutputManagerState},
        pointer_gestures::PointerGesturesState,
        presentation::PresentationState,
        seat::WaylandFocus,
        selection::{
            data_device::DataDeviceState,
            ext_data_control::DataControlState as ExtDataControlState,
            primary_selection::PrimarySelectionState,
            wlr_data_control::DataControlState as WlrDataControlState,
        },
        session_lock::SessionLockManagerState,
        shell::{
            wlr_layer::{
                Layer as WlrLayer, LayerSurface as WlrLayerSurface, WlrLayerShellHandler,
                WlrLayerShellState,
            },
            xdg::{decoration::XdgDecorationState, XdgShellState},
        },
        shm::{ShmHandler, ShmState},
        single_pixel_buffer::SinglePixelBufferState,
        tablet_manager::{TabletManagerState, TabletSeatHandler},
        text_input::TextInputManagerState,
        viewporter::ViewporterState,
        virtual_keyboard::VirtualKeyboardManagerState,
        xdg_activation::{XdgActivationHandler, XdgActivationState, XdgActivationToken},
    },
};

use wayland_protocols::ext::{
    image_capture_source::v1::server::{
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::server::{
        ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
        ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
        ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    },
};
use wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::WpImageDescriptionInfoV1;
use wayland_protocols_wlr::{
    foreign_toplevel::v1::server::{
        zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
        zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
    },
    output_management::v1::server::{
        zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
        zwlr_output_configuration_v1::ZwlrOutputConfigurationV1,
        zwlr_output_head_v1::ZwlrOutputHeadV1, zwlr_output_manager_v1::ZwlrOutputManagerV1,
        zwlr_output_mode_v1::ZwlrOutputModeV1,
    },
    screencopy::v1::server::{
        zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    },
    virtual_pointer::v1::server::{
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    },
};

use crate::{
    adoption::Adoption,
    color::{
        management::{
            ColorManagementHandler, ColorManagementState, Feature, ImageDescription, Primaries,
            PrimariesOption, RenderIntent, TransferFunction,
        },
        pipeline::OutputColorState,
        representation::{ColorRepresentationHandler, ColorRepresentationState},
    },
    cursor::{build_default_cursor_buffer, effective_shape, CursorTheme},
    diag,
    display::{DisplayMode, DisplaySide, OutputDisplay, OutputRuntime, RememberedDisplay},
    drm::DrmRenderer,
    foreign_toplevel::{ForeignToplevelManagerGlobalData, ForeignToplevelManagerState},
    frame::{CachedFrameBuffer, CachedShadowBuffer, FrameButton},
    grabs::PendingResize,
    icon::IconCache,
    input_method::ImeState,
    marker,
    menu::{CachedMenuBuffer, MenuAppearance, MenuStore, OpenMenu},
    output as output_mod,
    output_management::{ModeKey, OutputManagementState},
    pointer_constraints::PointerConstraints,
    remote::{RemoteState, VirtualPointerState},
    runtime_bridge::{self, SessionId},
    screencopy::ScreencopyState,
    session_lock::SessionLock,
    surface_registry::{DecorationMode, SurfaceRegistry},
    tablet::TabletState,
    text::{FrameText, MenuText, FONT_NAME, MENU_FONT_NAME},
};

/// Events a client reports through its [`ClientData`]. Drained by the main
/// loop after each client dispatch (see `backend.rs`).
#[derive(Debug, Clone)]
pub enum ClientEvent {
    Connected { pid: Option<u32> },
    Disconnected { pid: Option<u32> },
}

/// Per-client data attached to every Wayland connection.
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Client pid from the connection credentials. Set by the main loop
    /// right after insertion (the pid is only knowable once the client
    /// exists); read by `disconnected`.
    pub pid: Mutex<Option<u32>>,
    /// Shared queue back to the compositor state.
    pub events: Arc<Mutex<Vec<ClientEvent>>>,
}

impl Default for ClientState {
    fn default() -> Self {
        Self {
            compositor_state: CompositorClientState::default(),
            pid: Mutex::new(None),
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {
        // The loop reports `Connected` itself once the pid is known
        // (it is not knowable here yet), so there is nothing to do.
    }

    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        let pid = self.pid.lock().ok().and_then(|slot| *slot);
        if let Ok(mut events) = self.events.lock() {
            events.push(ClientEvent::Disconnected { pid });
        }
    }
}

/// The compositor state. Single-threaded: only the main loop touches it.
pub struct GenesisState {
    pub dh: DisplayHandle,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    /// The `zxdg_decoration_manager_v1` global (developer window-header
    /// opt-out, see `decoration.rs`): clients that draw their own
    /// header request client-side decoration; everyone else keeps the
    /// Genesis title bar. Retained so the global stays advertised.
    #[allow(dead_code)]
    pub xdg_decoration_state: XdgDecorationState,
    pub shm_state: ShmState,
    pub seat_state: SeatState<Self>,
    /// Retained even though nothing reads it: the xdg-output-manager
    /// global is created through this state, and keeping the state alive
    /// keeps the constructor's ownership story explicit (a future Smithay
    /// `Drop` that unadvertised the global would otherwise silently
    /// break clients that already bound it).
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    /// Stage 3 protocol states. Each creates one global at startup and
    /// is retained for the same reason as `output_manager_state` (see
    /// `compositor/README.md` for the list and what each one does).
    /// None of these is read after construction except the idle
    /// notifier (see `idle.rs`) and the layer shell (see
    /// `WlrLayerShellHandler` below).
    #[allow(dead_code)]
    pub layer_shell_state: WlrLayerShellState,
    #[allow(dead_code)]
    pub presentation_state: PresentationState,
    #[allow(dead_code)]
    pub viewporter_state: ViewporterState,
    #[allow(dead_code)]
    pub content_type_state: ContentTypeState,
    #[allow(dead_code)]
    pub single_pixel_buffer_state: SinglePixelBufferState,
    #[allow(dead_code)]
    pub xdg_activation_state: XdgActivationState,
    #[allow(dead_code)]
    pub idle_inhibit_state: IdleInhibitManagerState,
    #[allow(dead_code)]
    pub cursor_shape_state: CursorShapeManagerState,
    /// Stage 4: `ext-foreign-toplevel-list-v1` (Smithay ships it) and
    /// the Genesis-implemented `zwlr_foreign_toplevel_manager_v1`
    /// global (see `foreign_toplevel.rs`). Each creates one global
    /// at startup and is retained for the same reason as
    /// `output_manager_state` above.
    pub foreign_toplevel_list_state: ForeignToplevelListState,
    pub foreign_toplevel_manager_state: ForeignToplevelManagerState,
    /// Screencopy (`wlr-screencopy` + `ext-image-copy-capture`, Phase
    /// C1 — see `screencopy.rs`): the three globals + all live
    /// frames/sessions. Created at startup; retained so the globals
    /// stay advertised.
    pub screencopy_state: crate::screencopy::ScreencopyState,
    /// Output management (`wlr-output-management`, Phase C2 — see
    /// `output_management.rs`): the manager global + bound
    /// managers, live configurations, and advertised heads/modes.
    /// Created at startup; retained so the global stays advertised.
    pub output_management_state: crate::output_management::OutputManagementState,
    /// Fractional scaling (`wp-fractional-scale-v1`, Phase C3 —
    /// see `fractional_scale.rs`): the manager global + the
    /// surfaces that bound a fractional-scale object, for the
    /// per-loop preferred-scale sync. Created at startup;
    /// retained so the global stays advertised.
    pub fractional_scale_state: crate::fractional_scale::FractionalScaleState,
    /// Pointer constraints + relative pointer + keyboard-shortcuts
    /// inhibit (Phase C4 — see `pointer_constraints.rs`): the three
    /// globals + the constraint lifecycle state (cursor hint, lock
    /// hide, active inhibitor). Created at startup; retained so the
    /// globals stay advertised.
    pub pointer_constraints: PointerConstraints,
    /// Clipboard (`wl_data_device`, see `clipboard.rs`): the
    /// `wl_data_device_manager` global + per-seat selection state.
    /// Created at startup; retained so the global stays advertised.
    /// The compositor never reads clipboard contents — the marker
    /// in `new_selection` lists MIME types only.
    pub data_device_state: DataDeviceState,
    /// Primary selection + data control (see `clipboard.rs`):
    /// the `zwp_primary_selection_device_manager_v1`,
    /// `zwlr_data_control_manager_v1`, and
    /// `ext_data_control_manager_v1` globals. Retained so the
    /// globals stay advertised.
    #[allow(dead_code)]
    pub primary_selection_state: PrimarySelectionState,
    #[allow(dead_code)]
    pub wlr_data_control_state: WlrDataControlState,
    #[allow(dead_code)]
    pub ext_data_control_state: ExtDataControlState,
    /// Pointer gestures (`zwp_pointer_gestures_v1`): trackpad
    /// swipe / pinch / hold, delivered to the pointer-focused
    /// client (see `input.rs` gesture routing). Retained so the
    /// global stays advertised.
    #[allow(dead_code)]
    pub pointer_gestures_state: PointerGesturesState,
    /// Session lock (`ext-session-lock-v1`, see `session_lock.rs`):
    /// the manager global + the compositor-side lock state (locked
    /// flag, live lock surfaces, pending confirmation). Created at
    /// startup; retained so the global stays advertised.
    pub session_lock_state: SessionLockManagerState,
    pub session_lock: SessionLock,
    /// Input method + virtual keyboard + OSK (Phase C12 — see
    /// `input_method.rs`): the three globals (`zwp_text_input_v3` +
    /// `zwp_input_method_v2` + `zwp_virtual_keyboard_manager_v1`)
    /// + the IME/OSK state (summon flag + live popup surface).
    ///
    /// Created at startup; retained so the globals stay advertised.
    #[allow(dead_code)]
    pub text_input_state: TextInputManagerState,
    #[allow(dead_code)]
    pub input_method_state: InputMethodManagerState,
    #[allow(dead_code)]
    pub virtual_keyboard_state: VirtualKeyboardManagerState,
    pub ime: ImeState,

    /// The `zwp_tablet_manager_v2` global (Phase C13). Created at
    /// startup; retained so the global stays advertised.
    #[allow(dead_code)]
    pub tablet_manager_state: TabletManagerState,
    /// Color management + representation (Phase C17 — see `color/`):
    /// the `wp_color_manager_v1` + `wp_color_representation_manager_v1`
    /// globals. Created at startup; retained so the globals stay advertised.
    #[allow(dead_code)]
    pub color_management_state: ColorManagementState,
    #[allow(dead_code)]
    pub color_representation_state: ColorRepresentationState,
    /// Per-output color state (C17 — see `color/pipeline.rs`), keyed by
    /// output name: the target every surface on that output is converted
    /// to (primaries + EOTF + peak, from the EDID). Initialized to the SDR
    /// default in `add_output`; the DRM claim path replaces it from the
    /// connector's EDID. The render path reads it per frame.
    pub color_states: HashMap<String, OutputColorState>,
    /// Per-output VRR override from the bridge `display-vrr` op,
    /// keyed by output name: `Some(true)` forces adaptive sync on,
    /// `Some(false)` forces it off, absent is auto (on while a
    /// fullscreen window is present — see `drm.rs::apply_pending_vrr`).
    pub vrr_forced: HashMap<String, bool>,
    /// Deferred `wp_image_description_info_v1` sends (C17): the
    /// `schedule_image_description_info` handler queues here, and
    /// `drain_client_events` sends them after the current dispatch
    /// returns — the `done` event destroys the object, so sending it
    /// inside the creating callback would corrupt wayland-backend's
    /// bookkeeping (see `management.rs`).
    pub pending_image_description_info: Vec<(WpImageDescriptionInfoV1, ImageDescription)>,

    // Phase C13: tablet state — the registered tablets + tools
    // (Smithay handles), the tool cursor images clients set (recorded,
    // not rendered in v1), and the per-tool routing state the
    // `tablet-state` bridge op and the unit tests read.
    pub tablet: TabletState,

    // Phase C14: accessibility state — sticky/slow/bounce keys,
    // high contrast, the magnifier, and the screen-reader bridge
    // channel (see `accessibility.rs`). All off by default.
    pub accessibility: crate::accessibility::AccessibilityState,

    // Phase C16: remote desktop — the virtual pointer manager
    // state + the remote sessions (see `remote.rs`).
    pub virtual_pointer_state: VirtualPointerState,
    pub remote: RemoteState,

    pub seat: Seat<Self>,
    /// The seat's keyboard handle (created once; Stage 2 has one seat).
    pub keyboard: smithay::input::keyboard::KeyboardHandle<Self>,
    /// The current keyboard layout selection (C18 — see `xkb.rs`):
    /// the four xkb config fields, from the `SEVYN_XKB_*` env vars
    /// at startup and from the `xkb-layout` bridge op after that.
    pub xkb_layout: crate::xkb::XkbLayout,
    /// The key-repeat configuration in effect (see `xkb.rs`):
    /// from `SEVYN_KEY_REPEAT_*` at startup, bridge
    /// `key-repeat-set` after that.
    pub key_repeat: crate::xkb::KeyRepeat,
    /// A touch event was delivered since the last `wl_touch.frame`
    /// (libinput frame batching — see `input.rs`): the frame is
    /// sent once per libinput `TouchFrame`, not per event, so a
    /// multi-touch sequence arrives at the client atomically.
    pub touch_frame_pending: bool,
    /// The seat's pointer handle.
    pub pointer: smithay::input::pointer::PointerHandle<Self>,
    /// The seat's touch handle (Stage 3: libinput touch; nested mode
    /// never delivers touch events, so this stays idle there).
    pub touch: TouchHandle<Self>,

    /// The scene. Genesis owns the render list and positions each
    /// surface's element — that is the adoption mechanism (Stage 4).
    pub space: Space<Window>,
    /// The primary output: the internal panel when one is claimed,
    /// else the first output claimed at startup (the choice is
    /// inline in `drm.rs` `run_standalone`, step 4). Every
    /// single-output reader in the
    /// compositor — the space's layer maps, the pointer clamp, the
    /// work area, fullscreen/maximized, capture, the lock surface —
    /// reads this output (or the primary-sized fields below it).
    /// That is deliberate in P1 (mirror): there is one logical
    /// output, and the primary IS it. P3 (extend) makes the
    /// per-output readers take an output parameter.
    pub output: smithay::output::Output,
    /// All outputs, primary first (`outputs[0]` is always the same
    /// object as `output`). Additional outputs are added by
    /// [`GenesisState::add_output`] and removed by
    /// [`GenesisState::remove_output`], which keep this list, the
    /// space mapping, and `output` in sync — the primary is never
    /// removed, and `outputs` is never empty while the compositor
    /// runs (losing the primary is fatal; see `drm.rs`).
    pub outputs: Vec<smithay::output::Output>,
    /// The nested backend's damage tracker (C18 — see
    /// `backend.rs` `render_frame`): created lazily from the
    /// output on the first nested frame, then kept across frames
    /// so unchanged scenes skip the submit entirely and changed
    /// scenes submit only their damaged rects. The standalone
    /// backend has its own trackers inside `DrmCompositor`; this
    /// one is nested-only.
    pub nested_damage_tracker: Option<OutputDamageTracker>,
    /// Display arrangement (HDMI P3 — extend mode; see
    /// `display.rs`). Mirror is the default at every boot (P2's
    /// behaviour, unchanged); extend maps the outputs side by side
    /// in the space. The nested backend has one output, so the mode
    /// is meaningless there.
    pub display_mode: DisplayMode,
    /// True after the bridge `display-mode` op changed
    /// `display_mode`, until the standalone backend applies it
    /// (re-modeset + remap — see `drm.rs`,
    /// `apply_display_mode_change`). The bridge handler only owns
    /// the state, not the DRM devices, so the apply is a pending
    /// flag — the same pattern as `capture_request` / `wants_dpms`.
    pub display_mode_dirty: bool,
    /// Generic backdrop-blur regions (bridge `backdrop-blur` op,
    /// see `blur.rs`): shell vibrancy rects per output.
    pub backdrop_blur_regions: Vec<crate::blur::BlurRegion>,
    /// Per-display memory (P3): arrangement side + mode size per
    /// connector name, recorded when a secondary output is released
    /// and consulted when one is claimed (see `display.rs`).
    pub display_memory: HashMap<String, RememberedDisplay>,
    /// Per-output display info (P5): connector, current mode, and
    /// every reported mode per wl output name — the state-side copy
    /// the bridge `display-output` / `display-status` ops read (see
    /// `display.rs`). Populated by the standalone backend at claim,
    /// pruned on release, updated on re-modeset (see `drm.rs`).
    /// Empty in nested mode (no DRM output is ever claimed there).
    pub output_display: HashMap<String, OutputDisplay>,
    /// Per-output runtime configuration (C2): mode, scale,
    /// transform, and enabled per wl output name — the state the
    /// `wlr-output-management` protocol mutates and the backends
    /// apply (see `display.rs`, `output_management.rs`). One
    /// record per output, initialized at claim (standalone) or
    /// construction (nested) from the global startup flags, pruned
    /// on release. The bridge ops read it too (`display-status`
    /// reports the per-output scale from here).
    pub output_runtime: HashMap<String, OutputRuntime>,
    /// The output size in logical pixels (== physical at scale 1).
    pub output_size: Size<i32, Logical>,
    /// The fractional output scale (1.0 in nested mode; `--scale`
    /// standalone). Logical size = transformed physical size /
    /// scale.
    pub output_scale: f64,
    /// The output transform in effect (Normal in nested mode; the
    /// `--rotate` value in standalone mode). Absolute input coordinates
    /// are mapped through this (see `input.rs`).
    pub output_transform: Transform,
    /// The output's physical mode size, before scale/transform. Absolute
    /// input devices report in this space.
    pub output_physical_size: Size<i32, Physical>,

    pub popup_manager: PopupManager,
    pub registry: SurfaceRegistry,

    /// The dmabuf protocol state. Always present; the `zwp_linux_dmabuf_v1`
    /// global itself is only created by the standalone backend (see
    /// `drm.rs`), so nested mode advertises no dmabuf global.
    pub dmabuf_state: DmabufState,
    /// The advertised dmabuf global, if any. Kept alive while advertised:
    /// dropping it would unadvertise the global from live clients.
    pub dmabuf_global: Option<DmabufGlobal>,
    /// The standalone backend's active renderer (GLES primary, Pixman
    /// fallback), if any. Lives here — not in the backend — so the
    /// dmabuf handler can import client dmabufs into it. `None` in
    /// nested mode, where no dmabuf global exists and imports fail.
    pub drm_renderer: Option<DrmRenderer>,
    /// The client-set cursor surface and its hotspot, if a client set
    /// one (`wl_pointer.set_cursor`). The standalone backend renders it
    /// at the pointer location (hardware cursor plane when it fits, GL
    /// compositing otherwise). `None` means no client cursor: named
    /// cursors (`cursor-shape`) carry no buffer, and hidden means hidden
    /// — in the named case the theme's shape for it is drawn instead
    /// (see `cursor_named` / `cursor_theme` / `default_cursor` below).
    pub cursor_surface: Option<(WlSurface, Point<i32, Logical>)>,
    /// The named cursor shape last requested via `cursor-shape`, if
    /// any (`CursorImageStatus::Named`). G5 renders the theme's
    /// shape for it (see `cursor.rs` and `render.rs`,
    /// `default_cursor_element`): the frame zone's shape wins over
    /// this one when the pointer is over a resize zone, and the
    /// themed arrow is the fallback when the theme did not load
    /// the shape. Recorded so the choice is visible, and so the
    /// renderer can vary by it.
    pub cursor_named: Option<CursorIcon>,
    /// True when the client hid the cursor (`CursorImageStatus::Hidden`):
    /// no cursor element at all is drawn, not even the default arrow.
    pub cursor_hidden: bool,
    /// The cursor theme loaded at startup (G5, see `cursor.rs`):
    /// `Adwaita` from `/usr/share/icons` when it is there, empty
    /// when it is not. The render path reads the effective shape's
    /// buffer, hotspot and size from here every frame.
    pub cursor_theme: CursorTheme,
    /// The default arrow, built once at startup. The themed arrow
    /// (24x24, hotspot (3, 1)) when the theme loaded it, else the
    /// built-in 16x16 white arrow (see `cursor.rs`). Drawn by the
    /// standalone backend whenever there is no client-set cursor
    /// surface and the cursor is not hidden — and, via
    /// `resolve_themed_cursor`, only when the theme has no shape for
    /// the effective cursor shape at all — so the pointer is never
    /// invisible.
    pub default_cursor: MemoryRenderBuffer,
    /// The rounded-corner texture program (see `rounded.rs`), compiled
    /// lazily on the first GLES frame and shared by the nested and DRM
    /// backends. `None` until compiled (or when compilation failed —
    /// see `rounded_program_failed`); the Pixman fallback never uses
    /// it and renders square.
    pub rounded_program: Option<GlesTexProgram>,
    /// Set when the rounded-corner program failed to compile: the
    /// compositor keeps rendering square and never retries.
    pub rounded_program_failed: bool,
    /// The color-conversion texture program (C17, see `color/pipeline.rs`),
    /// compiled lazily on the first GLES frame and shared by the nested and
    /// DRM backends. `None` until compiled (or when compilation failed —
    /// see `color_program_failed`); the Pixman fallback never uses it.
    pub color_program: Option<GlesTexProgram>,
    /// Set when the color program failed to compile: the compositor keeps
    /// rendering unconverted and never retries.
    pub color_program_failed: bool,
    /// The rounded+color texture program (C17): the rounded-corner shader
    /// with the color conversion injected, for HDR toplevels that keep both
    /// their corners and their tone mapping. Same lazy-compile story as
    /// `color_program`.
    pub rounded_color_program: Option<GlesTexProgram>,
    /// Set when the rounded+color program failed to compile.
    pub rounded_color_program_failed: bool,
    /// The rasterized frame buffers (see `frame.rs`), one per framed
    /// window, keyed by registry id. Rebuilt only when the frame's
    /// key (size / color / active / hover / pressed / scale) changes;
    /// pruned when the window goes away. The Pixman fallback never
    /// uses them and renders square.
    pub frame_buffers: HashMap<u64, CachedFrameBuffer>,
    /// The rasterized window shadows (see `frame.rs`), one per
    /// framed window, keyed by registry id. Rebuilt only when the
    /// shadow's key (frame size / active / scale) changes; pruned
    /// when the window goes away. The Pixman fallback never uses
    /// them and renders square, shadowless.
    pub shadow_buffers: HashMap<u64, CachedShadowBuffer>,
    /// The frame button the pointer is currently pressing, as
    /// (registry id, button) — set by `input.rs` `pointer_button`
    /// on a press over a frame button, cleared on release (see
    /// `frame.rs` `frame_specs`). Smithay's `PointerHandle` exposes
    /// no pressed-button query, so the press has to be tracked here
    /// for the frame's pressed fill to render.
    pub frame_button_pressed: Option<(u64, FrameButton)>,
    /// The frame title font (D1(a), see `text.rs`): the bundled
    /// DejaVu Sans Bold parsed once at startup. `None` inside means
    /// the bundled bytes failed to parse — the nested check fails on
    /// the `FRAME TEXT font=missing` marker (see `new_inner`).
    pub frame_text: FrameText,
    /// The per-app title-icon cache (D1(a), see `icon.rs`): icons
    /// load lazily per app id on first frame need.
    pub icon_cache: IconCache,

    /// Serials handed to clients for input/focus events.
    serial_counter: u32,
    /// The named cursor shape the frame zone under the pointer selects
    /// (see `input.rs`): a resize shape over an edge/corner, `None`
    /// elsewhere (the client cursor rules apply there). G1 only
    /// *selects* the shape name — rendering named shapes is G5's
    /// piece, and this field is what it reads.
    pub frame_cursor_shape: Option<CursorIcon>,
    /// The last title-bar press (window id, time ms), for
    /// double-click detection (see `input.rs`): a second title-bar
    /// press on the same window within `TITLE_BAR_DOUBLE_CLICK_MS`
    /// is a double-click.
    pub last_title_press: Option<(u64, u32)>,
    /// Last pointer location in output (logical) coordinates.
    pub pointer_location: Point<f64, Logical>,
    /// Global origin of the surface under the pointer (the second
    /// element of the focus hit), updated on every pointer-focus
    /// computation. The pointer-constraints module reads it to
    /// translate surface-local regions and cursor-position hints
    /// into global coordinates (see `pointer_constraints.rs`).
    pub pointer_focus_origin: Option<Point<f64, Logical>>,
    /// Surface id under the pointer, if any.
    pub pointer_focus_id: Option<u64>,
    /// Namespace of the layer surface under the pointer, if any (see
    /// `input.rs` — a layer hit has no registry record, so the id
    /// stays `None` and the marker reports the namespace instead).
    pub pointer_focus_layer: Option<String>,
    /// True when the pointer is over a lock surface (see
    /// `session_lock.rs` — a lock hit has no registry record and no
    /// layer namespace, so the marker reports `lock` instead).
    pub pointer_focus_lock: bool,
    /// Surface id holding keyboard focus, if any.
    pub keyboard_focus_id: Option<u64>,
    /// Set when a frame needs presenting (commit, new surface, resize…).
    pub needs_redraw: bool,
    /// The latest interactive-resize geometry recorded by
    /// `ResizeGrab::motion`, waiting for the next output frame (Option
    /// B — see `grabs.rs`): at most one configure per frame, latest
    /// size wins. `None` when no resize drag has recorded a geometry
    /// since the last frame boundary.
    pub pending_resize_configure: Option<PendingResize>,
    /// Frames presented since start (for the `FIRST FRAME` marker).
    pub frames_presented: u64,
    /// Monotonic start time, for `wl_surface.frame` callbacks.
    pub start_time: std::time::Instant,

    /// The idle-notifier state (`ext-idle-notify-v1`). Its timers run
    /// on `idle_loop` (below) — see `idle.rs` for why the notifier
    /// has its own loop instead of the backends' loops.
    pub idle_notifier_state: IdleNotifierState<Self>,
    /// The dedicated calloop loop for the idle-notifier's timers.
    /// Pumped with a zero timeout on every backend iteration (see
    /// `idle.rs`, `pump_idle_timers`); it holds no other sources.
    pub idle_loop: Option<EventLoop<'static, Self>>,
    /// Surfaces currently holding an idle inhibitor (see `idle.rs`).
    /// Pruned of dead surfaces on every poll.
    pub idle_inhibitors: Vec<WlSurface>,
    /// Last input activity (any pointer/keyboard/touch event), for
    /// the DPMS idle clock.
    pub last_activity: std::time::Instant,
    /// True while the display is powered off for idle. Set when the
    /// backend applies a DPMS-off transition, cleared when input or
    /// a new inhibitor requests a wake.
    pub dpms_off: bool,
    /// A pending DPMS transition for the backend to apply (`Some(true)`
    /// = power on, `Some(false)` = power off). Set by input/inhibit
    /// (wake) on the suspend path (`power.rs`); taken exactly once.
    /// The idle path no longer uses this field — since C18 it is
    /// per output (`output_idle` / `pending_dpms`, see `idle.rs`).
    pub wants_dpms: Option<bool>,
    /// The global idle timeout for DPMS (C18 — see `idle.rs`): from
    /// `SEVYN_IDLE_TIMEOUT_SECS` at startup, the `idle-timeout`
    /// bridge op after that. `0` means never power off for idle.
    pub idle_timeout: std::time::Duration,
    /// The Pixman rounded-corner buffer cache (C18 — see
    /// `pixman_round.rs`): one masked `MemoryRenderBuffer` per
    /// toplevel surface, rebuilt when the surface commits new
    /// content. The Pixman fallback has no shader, so rounding is
    /// an offscreen round-trip; the cache keeps that off the hot
    /// path. Keyed by the surface's element id.
    pub pixman_rounded_buffers:
        HashMap<smithay::backend::renderer::element::Id, crate::pixman_round::CachedPixmanRounded>,
    /// Per-output idle state (C18 — see `idle.rs`): one clock +
    /// timeout + off flag + explicit policy per output, keyed by
    /// output name. Created lazily on first attribution.
    pub output_idle: HashMap<String, crate::idle::OutputIdle>,
    /// Pending per-output DPMS transitions for the backends to
    /// apply, each reported exactly once by `poll_idle_outputs`
    /// (see `idle.rs`): `(output name, true = power on)`.
    pub pending_dpms: Vec<(String, bool)>,
    /// Suspend / lid state (Phase C15 — see `power.rs`): the lid
    /// policy, the lid state, the suspend phase, and the counts.
    pub power: crate::power::PowerState,
    /// logind state (PrepareForSleep / session Lock-Unlock /
    /// delay inhibitor — see `logind.rs`). The transport lives in
    /// the backends; this is the mirrored pure state.
    pub logind: crate::logind::LogindState,
    /// True on the standalone (DRM) backend, false nested. The
    /// suspend executor reads this: standalone writes the real
    /// sysfs path, nested dry-runs (see `power.rs`).
    pub standalone: bool,

    /// Client connect/disconnect events, pushed by `ClientState`.
    pub client_events: Arc<Mutex<Vec<ClientEvent>>>,

    // --- Stage 4 adoption state (see `adoption.rs`). Kept in this
    // clearly separate region: the manager track owns the
    // protocol-state fields elsewhere in this struct, not these.
    /// Live adoptions: one per Browser window (see `adoption.rs`).
    pub adoptions: Vec<Adoption>,
    /// Bridge events queued for the Runtime (currently only
    /// `chromium_died`); drained into bridge connections by
    /// `BridgeServer::poll` (see `runtime_bridge.rs`).
    pub pending_bridge_events: Vec<String>,
    /// True after the Runtime's bridge connection drops, until it
    /// reconnects. While degraded the compositor keeps presenting
    /// the last scene but refuses new adoptions (see
    /// `GenesisState::adopt`).
    pub runtime_degraded: bool,

    // --- Menus (M1: bridge protocol + menu model, see `menu.rs`).
    /// Live menus, keyed by menu id, per bridge connection (session).
    /// The connection is the owner: when a bridge connection drops,
    /// its menus are discarded with it (see `BridgeServer::poll`).
    /// One entry per top-level menu (File, Edit, View, …) plus the
    /// shell's `"system"` menu. M1 is the store + protocol only —
    /// rendering (M2) and input (M3) read it.
    pub menus: MenuStore,
    /// App-bindable global shortcuts (Wave 2): the portal-style
    /// registry sessions bind chords into over the bridge, plus
    /// the chords held right now (see `global_shortcuts.rs`).
    pub global_shortcuts: crate::global_shortcuts::GlobalShortcuts,
    /// The currently open menu, if any: which menu and where it was
    /// anchored, plus hover/pressed state (M3). At most one menu
    /// (plus its submenu chain) is open at a time.
    pub open_menu: Option<OpenMenu>,
    /// The last (session, app_id, title) emitted as a `focus-changed`
    /// bridge event, so the emitter dedupes repeat notifications for
    /// the same focused app (see `menu.rs`).
    pub last_focus_event: Option<(String, String, String)>,
    /// The rasterized menu buffers, keyed by menu id (M2) — at most
    /// the open menu's buffer (see `insert_menu_elements` in
    /// `menu.rs`).
    pub menu_buffers: HashMap<String, CachedMenuBuffer>,
    /// The regular-weight font the menu renderer draws with (M2) —
    /// loaded beside `frame_text` at startup.
    pub menu_text: MenuText,
    /// The menu appearance (gap fill 3): light/dark + accent, as
    /// last sent by the Shell (`menu-appearance`). Dark + violet
    /// until the Shell says otherwise.
    pub menu_appearance: MenuAppearance,
    /// New-window placement policy (gap fill 3): cascade (the
    /// historical default the checks pin) or centered, as set by
    /// the Shell (`placement-policy`).
    pub placement_policy: PlacementPolicy,
    /// Remembered window locations by app id (gap fill 3): where
    /// an app's last window sat when it closed, restored to its
    /// next first window (see `refresh_metadata`).
    pub placement_memory: HashMap<String, Point<i32, Logical>>,

    // --- Phase C6: switcher + overview + workspaces (see
    // `switcher.rs`, `overview.rs`, `workspaces.rs`).
    /// The workspace model: dynamic Spaces, one window set per
    /// workspace, `current` is the visible one.
    pub workspaces: crate::workspaces::WorkspaceState,
    /// The most-recently-focused order, most-recent first — the
    /// switcher's source list. Updated on every keyboard-focus
    /// change (`set_keyboard_focus` / `focus_adopted`).
    pub mru: Vec<u64>,
    /// The live switcher, if open.
    pub switcher: Option<crate::switcher::SwitcherState>,
    /// The live overview, if open.
    pub overview: Option<crate::overview::OverviewState>,
    /// The rasterized switcher chrome buffers, keyed by a constant
    /// name (at most the open switcher's buffer — see
    /// `insert_switcher_elements` in `switcher.rs`).
    pub switcher_buffers: HashMap<String, crate::switcher::CachedSwitcherBuffer>,
    /// The rasterized overview chrome buffers, keyed by a constant
    /// name (at most the open overview's buffer — see
    /// `insert_overview_elements` in `overview.rs`).
    pub overview_buffers: HashMap<String, crate::overview::CachedOverviewBuffer>,
    /// The multi-touch gesture recognizer (see
    /// `touch_gestures.rs`): the input path feeds it touch events
    /// and acts on the gesture it returns.
    pub touch_gestures: crate::touch_gestures::TouchGestureRecognizer,

    // --- Phase C11: drag-and-drop (see `drag.rs`).
    /// The live drag, if any, plus the rasterized drop-highlight
    /// buffers.
    pub drag: crate::drag::DragState,

    // --- Phase C7: tiling / snap (see `tiling.rs`).
    /// The snap records, the live drag preview, and the preview
    /// buffer cache.
    pub tiling: crate::tiling::TilingState,

    // --- Phase C9: animations / transitions (see `animation.rs`).
    /// The live animations + the Shell-driven animation config
    /// (the `animation-config` bridge op). The clock advances in
    /// `advance_animations`, called once per loop round by both
    /// backends.
    pub animations: crate::animation::AnimationState,

    /// A pending screen capture, recorded by the bridge `capture` op
    /// and resolved by the backend after the next render (see
    /// `capture.rs`). At most one is ever pending; a second request
    /// while one is pending is refused outright.
    pub capture_request: Option<crate::capture::CaptureRequest>,
    /// The serialised JSON reply for a resolved capture, drained
    /// into the bridge connections by `BridgeServer::poll`. Set by
    /// the backend that ran the capture; the bridge handler never
    /// sets it (it only records the request).
    pub capture_reply: Option<String>,
}

impl GenesisState {
    pub fn new(dh: DisplayHandle, output_size: Size<i32, Logical>) -> Self {
        let output = output_mod::create_output(&dh, output_size);
        Self::new_inner(
            dh,
            output,
            output_size,
            1.0,
            Transform::Normal,
            Size::from((output_size.w, output_size.h)),
            false,
        )
    }

    /// The standalone backend's constructor: the output is the panel's
    /// native mode at the given integer scale and static rotation.
    /// `refresh` is the mode's refresh rate in millihertz.
    pub fn new_standalone(
        dh: DisplayHandle,
        logical_size: Size<i32, Logical>,
        physical_size: Size<i32, Physical>,
        scale: f64,
        transform: Transform,
        physical_mm: Option<(u32, u32)>,
        refresh: i32,
    ) -> Self {
        let output = output_mod::create_output_with(
            &dh,
            output_mod::OutputSpec {
                physical_size,
                scale,
                transform,
                physical_mm,
                refresh,
                model: "Genesis DRM output",
                name: "SEVYN-1",
                location: Point::from((0, 0)),
            },
        );
        Self::new_inner(
            dh,
            output,
            logical_size,
            scale,
            transform,
            physical_size,
            true,
        )
    }

    /// Register an additional output (P1: a connector claimed at
    /// startup or on hotplug): map it into the space at `location`
    /// and append it to `outputs`. The primary (`outputs[0]`) is
    /// created by the constructors, never here. P1 mirror maps every
    /// output at (0, 0) — one logical output; P3 (extend) will pass
    /// side-by-side locations.
    ///
    /// Phase C2: the output's runtime record is initialized from
    /// its current mode and the global startup scale/transform, so
    /// a fresh claim matches the pre-C2 state exactly; the caller
    /// (the DRM claim path, which has the display handle)
    /// advertises the head afterwards (see `drm.rs`).
    pub fn add_output(&mut self, output: smithay::output::Output, location: Point<i32, Logical>) {
        debug_assert!(
            !self.outputs.contains(&output),
            "add_output: output {} already registered",
            output.name()
        );
        self.space.map_output(&output, location);
        let mode = output
            .current_mode()
            .map(|mode| {
                (
                    u16::try_from(mode.size.w).unwrap_or(0),
                    u16::try_from(mode.size.h).unwrap_or(0),
                )
            })
            .unwrap_or((0, 0));
        let refresh = output
            .current_mode()
            .map(|mode| u32::try_from(mode.refresh).unwrap_or(0))
            .unwrap_or(0);
        self.output_runtime.insert(
            output.name(),
            OutputRuntime::new(
                mode,
                refresh,
                self.output_scale,
                self.output_transform,
                location,
            ),
        );
        // C17: the output starts in SDR mode; the DRM claim path replaces
        // this from the connector's EDID.
        self.color_states
            .insert(output.name(), OutputColorState::default());
        self.outputs.push(output);
    }

    /// The fractional scale in effect for an output (C3): its runtime
    /// record's scale, falling back to the global startup scale
    /// when the output has no record yet. The render path reads
    /// through here (see `drm.rs`, `collect_drm_elements_gles`),
    /// and the fractional-scale sync reads it for the preferred
    /// scale (see `fractional_scale.rs`).
    pub fn output_scale_for(&self, output: &smithay::output::Output) -> f64 {
        self.output_runtime
            .get(&output.name())
            .map(|runtime| runtime.scale)
            .unwrap_or(self.output_scale)
    }

    /// Whether an output is enabled (C2): its runtime record's
    /// flag, true when the output has no record yet. A disabled
    /// output is powered off and unmapped from the space; the
    /// render path skips it (see `drm.rs`).
    pub fn output_enabled(&self, output: &smithay::output::Output) -> bool {
        self.output_runtime
            .get(&output.name())
            .map(|runtime| runtime.enabled)
            .unwrap_or(true)
    }

    /// Release an output (P1: a connector unplugged on hotplug):
    /// unmap it from the space and drop it from `outputs`. Returns
    /// `false` (and does nothing) for the primary output or an
    /// unknown output. The caller drops the output's DRM compositor
    /// after this returns, which clears the CRTC (see `drm.rs`) and
    /// drops the last `Output` handle, destroying its `wl_output`
    /// global — clients see the output go away, which is the
    /// correct hotplug signal.
    ///
    /// P3 (extend): windows that lived on the removed output migrate
    /// to the primary (see `migrate_windows_from_output`) — no window
    /// may be left stranded off-screen — and the pointer is clamped
    /// back into the new union.
    pub fn remove_output(&mut self, output: &smithay::output::Output) -> bool {
        if self
            .outputs
            .first()
            .is_some_and(|primary| primary == output)
        {
            return false;
        }
        let Some(position) = self.outputs.iter().position(|o| o == output) else {
            return false;
        };
        let removed_geo = self.space.output_geometry(output);
        let removed = self.outputs.remove(position);
        self.space.unmap_output(&removed);
        // Phase C1: a removed output stops its screencopy sessions
        // and fails their frames, so no session hangs on a dead output.
        self.screencopy_state.output_removed(&removed);
        // Phase C2: drop the runtime record and finish the head on
        // every bound manager, so no client keeps configuring a
        // dead output.
        let removed_name = removed.name();
        self.output_runtime.remove(&removed_name);
        self.color_states.remove(&removed_name);
        crate::output_management::OutputManagementState::head_removed(self, &removed_name);
        if let Some(removed_geo) = removed_geo {
            self.migrate_windows_from_output(removed_geo);
        }
        true
    }

    /// The bounding rect of all mapped outputs — the union the
    /// pointer roams and windows live in. In mirror every output is
    /// at (0, 0), so the union is the primary's rect; in extend it
    /// spans the outputs. Falls back to the primary-sized rect at
    /// the origin when no output is mapped (never in a running
    /// compositor — `outputs` is never empty).
    pub fn union_rect(&self) -> Rectangle<i32, Logical> {
        let rects: Vec<Rectangle<i32, Logical>> = self
            .outputs
            .iter()
            .filter_map(|output| self.space.output_geometry(output))
            .collect();
        crate::display::union_rect(&rects)
            .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), self.output_size))
    }

    /// The output containing a point in global logical space — the
    /// output the point is on. Falls back to the primary when no
    /// mapped output contains it (a point on a removed output, or
    /// in the gap between outputs — extend never leaves a gap, but
    /// a window mid-migration can sit in one).
    pub fn output_for_point(&self, point: Point<i32, Logical>) -> smithay::output::Output {
        for output in &self.outputs {
            if let Some(geo) = self.space.output_geometry(output) {
                if geo.contains(point) {
                    return output.clone();
                }
            }
        }
        self.output.clone()
    }

    /// The output a window is on, by its centre point — the output
    /// its fullscreen/maximize geometry comes from (P3). A window
    /// straddling the shared edge belongs to the output holding its
    /// centre.
    pub fn output_for_window(&self, window: &Window) -> smithay::output::Output {
        let Some(location) = self.space.element_location(window) else {
            return self.output.clone();
        };
        let size = window.geometry().size;
        let centre = Point::from((location.x + size.w / 2, location.y + size.h / 2));
        self.output_for_point(centre)
    }

    /// An output's logical size, from its space geometry. An output
    /// that is not mapped (disabled, or claimed but not yet placed)
    /// still has a mode: derive its logical size from the mode,
    /// runtime scale, and transform rather than reporting the
    /// primary's size — a lock surface created for that output must
    /// be configured at its real size (see `session_lock.rs`), not
    /// the laptop panel's. Only a mode-less output falls back to
    /// the primary's size.
    pub fn output_logical_size(&self, output: &smithay::output::Output) -> Size<i32, Logical> {
        if let Some(geo) = self.space.output_geometry(output) {
            return geo.size;
        }
        match output.current_mode() {
            Some(mode) => crate::display::logical_size(
                mode.size,
                self.output_scale_for(output),
                output.current_transform(),
            ),
            None => self.output_size,
        }
    }

    /// The work area of an output: the output minus the shell's
    /// exclusive zone (the top bar). A maximized window fills this,
    /// not the whole output. Secondary outputs have no layer
    /// surfaces, so their work area IS the whole output — no top bar
    /// to stay clear of. (The primary-only `work_area` this replaces
    /// is in `foreign_toplevel.rs`.)
    pub fn work_area_for(&self, output: &smithay::output::Output) -> Rectangle<i32, Logical> {
        layer_map_for_output(output).non_exclusive_zone()
    }

    /// Set the display arrangement (bridge `display-mode` op). The
    /// standalone backend applies the change (re-modeset + remap)
    /// from the pending flag on its next round — see `drm.rs`.
    /// Returns whether the mode changed.
    pub fn set_display_mode(&mut self, mode: DisplayMode) -> bool {
        if self.display_mode == mode {
            return false;
        }
        self.display_mode = mode;
        self.display_mode_dirty = true;
        self.needs_redraw = true;
        true
    }

    /// Switch the primary output at runtime (bridge
    /// `display-primary` op): the named output becomes
    /// `outputs[0]` / `state.output` (the arrangement anchor,
    /// capture target, work-area and status primary), its
    /// mode/scale/transform become the global primary fields, and
    /// the arrangement re-applies on the backend's next round
    /// (new primary at the origin, the old primary re-placed as a
    /// secondary). Layer surfaces stay bound to the output their
    /// client chose — the shell re-homes its layers if it wants
    /// them on the new primary. Returns false for an unknown or
    /// already-primary output.
    pub fn set_primary_output(&mut self, name: &str) -> bool {
        let Some(position) = self.outputs.iter().position(|o| o.name() == name) else {
            return false;
        };
        if position == 0 {
            return false;
        }
        let output = self.outputs.remove(position);
        self.outputs.insert(0, output.clone());
        self.output = output.clone();
        if let Some(mode) = output.current_mode() {
            self.output_physical_size = mode.size;
        }
        if let Some(runtime) = self.output_runtime.get(name).copied() {
            self.output_scale = runtime.scale;
            self.output_transform = runtime.transform;
        }
        self.output_size = crate::display::logical_size(
            self.output_physical_size,
            self.output_scale,
            self.output_transform,
        );
        self.display_mode_dirty = true;
        self.needs_redraw = true;
        true
    }

    /// Remember a secondary output's arrangement side + mode size,
    /// keyed by connector name (P3 per-display memory). Recorded by
    /// the standalone backend when the output is released.
    pub fn remember_display(&mut self, connector: &str, side: DisplaySide, mode: (u16, u16)) {
        self.display_memory
            .insert(connector.to_string(), RememberedDisplay { side, mode });
    }

    /// The remembered arrangement for a connector, if any.
    pub fn remembered_display(&self, connector: &str) -> Option<RememberedDisplay> {
        self.display_memory.get(connector).copied()
    }

    /// Clamp the pointer back into the union of the mapped outputs
    /// (after an output is removed or the arrangement changes — the
    /// pointer may have been standing on the gone output).
    pub fn clamp_pointer_to_union(&mut self) {
        let union = self.union_rect();
        self.pointer_location = crate::display::clamp_point_to_rect(self.pointer_location, union);
    }

    /// Migrate every window that lived on a removed output
    /// (`removed_geo` — the output's geometry before it was
    /// unmapped) to the primary. Fullscreen windows come back
    /// maximized on the primary (HDMI §3(c)); maximized windows
    /// re-maximize there (their configured size was the removed
    /// output's work area); plain windows move to the same relative
    /// spot on the primary, clamped on-screen. Saved restore
    /// locations (maximized/fullscreen/minimized) are retargeted
    /// the same way, so a later unmaximize/unminimize never restores
    /// off-screen. Windows already on the primary never move.
    pub fn migrate_windows_from_output(&mut self, removed: Rectangle<i32, Logical>) {
        let Some(primary_geo) = self.space.output_geometry(&self.output.clone()) else {
            return;
        };
        let windows: Vec<Window> = self.space.elements().cloned().collect();
        for window in &windows {
            let Some(location) = self.space.element_location(window) else {
                continue;
            };
            let size = window.geometry().size;
            let centre = Point::from((location.x + size.w / 2, location.y + size.h / 2));
            if !removed.contains(centre) {
                continue;
            }
            let Some(id) = self
                .registry
                .records()
                .iter()
                .find(|record| record.window == *window)
                .map(|record| record.id)
            else {
                continue;
            };
            if self.manager_is_fullscreen(id) {
                // Fullscreen → maximized on the primary (HDMI
                // §3(c)): exit fullscreen (the window lands at its
                // saved location, off-screen on the removed output
                // — invisible, immediately re-maximized), then
                // maximize onto the primary's work area. A window
                // with maximized armed underneath lands maximized
                // from the exit alone; the second call is then a
                // no-op.
                self.manager_set_fullscreen(id, false);
                self.manager_set_maximized(id, true);
            } else if self.manager_is_maximized(id) {
                // Maximized on the removed output: unmaximize (the
                // saved size/location restore is invisible) and
                // re-maximize onto the primary's work area, so the
                // configured size matches the primary.
                self.manager_set_maximized(id, false);
                self.manager_set_maximized(id, true);
            } else {
                let to = crate::display::migrate_location(
                    location,
                    removed,
                    primary_geo,
                    crate::display::MIN_VISIBLE_PX,
                );
                self.space.map_element(window.clone(), to, false);
            }
        }
        // Saved restore locations live in the manager entries (see
        // `foreign_toplevel.rs`): retarget any that point at the
        // removed output, so a later unmaximize / unfullscreen /
        // unminimize never restores off-screen.
        self.retarget_manager_locations(removed, primary_geo);
        self.clamp_pointer_to_union();
        self.needs_redraw = true;
    }

    /// Move the windows on one output along with it when the
    /// arrangement changes underneath them (P3): a side flip
    /// (`extend right` → `extend left`) re-maps the output to the
    /// other side of the primary, and a mode change re-sizes it.
    /// Windows centred on the output's old geometry follow it to
    /// the new one instead of stranding off-screen:
    ///
    /// * fullscreen windows exit and re-enter on the moved output,
    ///   so the configure size and the placement both come from the
    ///   output's new mode and location (re-entering directly is a
    ///   no-op — `manager_set_fullscreen_on` early-returns when the
    ///   state is unchanged, without moving the window);
    /// * maximized windows re-maximize onto the moved output — the
    ///   saved locations are retargeted first, so the unmaximize
    ///   restores onto the output's new geometry and the re-maximize
    ///   (which keys off the window's location) targets it;
    /// * plain windows translate by the delta.
    ///
    /// The caller must have remapped the output already (so
    /// `output_geometry` and `output_for_window` see the new
    /// geometry) and passes the moved output as `target`.
    pub fn shift_windows_from_output(
        &mut self,
        from: Rectangle<i32, Logical>,
        delta: Point<i32, Logical>,
        target: &smithay::output::Output,
    ) {
        if delta == Point::from((0, 0)) {
            return;
        }
        let to = Rectangle::new(from.loc + delta, from.size);
        // Retarget saved restore locations first: the unmaximize
        // below restores onto the moved output, and the re-maximize
        // keys off the window's location.
        self.retarget_manager_locations(from, to);
        let windows: Vec<Window> = self.space.elements().cloned().collect();
        for window in &windows {
            let Some(location) = self.space.element_location(window) else {
                continue;
            };
            let size = window.geometry().size;
            let centre = Point::from((location.x + size.w / 2, location.y + size.h / 2));
            if !from.contains(centre) {
                continue;
            }
            let Some(id) = self
                .registry
                .records()
                .iter()
                .find(|record| record.window == *window)
                .map(|record| record.id)
            else {
                continue;
            };
            if self.manager_is_fullscreen(id) {
                self.manager_set_fullscreen(id, false);
                self.manager_set_fullscreen_on(id, true, Some(target.clone()));
            } else if self.manager_is_maximized(id) {
                self.manager_set_maximized(id, false);
                self.manager_set_maximized(id, true);
            } else {
                self.space
                    .map_element(window.clone(), location + delta, false);
            }
        }
        self.clamp_pointer_to_union();
        self.needs_redraw = true;
    }

    fn new_inner(
        dh: DisplayHandle,
        output: smithay::output::Output,
        output_size: Size<i32, Logical>,
        output_scale: f64,
        output_transform: Transform,
        output_physical_size: Size<i32, Physical>,
        standalone: bool,
    ) -> Self {
        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "sevyn");
        // C18: the keyboard layout comes from the `SEVYN_XKB_*`
        // env vars (empty = the xkb default, us) — see `xkb.rs`.
        let xkb_layout = crate::xkb::XkbLayout::from_env();
        let key_repeat = crate::xkb::KeyRepeat::from_env();
        let keyboard = seat
            .add_keyboard(xkb_layout.to_config(), key_repeat.delay_ms, key_repeat.rate)
            .expect("seat keyboard");
        let pointer = seat.add_pointer();
        let touch = seat.add_touch();
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);

        // Stage 3 protocol globals (see COMPOSITOR_PLAN.md, "Fully
        // equipped"). Each `new` creates its global on the display.
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let presentation_state = PresentationState::new::<Self>(&dh, libc::CLOCK_MONOTONIC as u32);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let content_type_state = ContentTypeState::new::<Self>(&dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let idle_inhibit_state = IdleInhibitManagerState::new::<Self>(&dh);
        let cursor_shape_state = CursorShapeManagerState::new::<Self>(&dh);
        // Stage 4: the list global (Smithay ships it) and the
        // Genesis-implemented manager global (see
        // `foreign_toplevel.rs`).
        let foreign_toplevel_list_state = ForeignToplevelListState::new::<Self>(&dh);
        let foreign_toplevel_manager_state = ForeignToplevelManagerState::new(&dh);
        // Phase C1: the screencopy globals (`wlr-screencopy` +
        // `ext-image-copy-capture` + the output source manager).
        let screencopy_state = crate::screencopy::ScreencopyState::new(&dh);
        // Phase C16: the virtual-pointer global
        // (`zwlr_virtual_pointer_manager_v1`, see `remote.rs`).
        let virtual_pointer_state = crate::remote::VirtualPointerState::new(&dh);
        // Phase C2: the output-management global
        // (`wlr-output-management`).
        let output_management_state = crate::output_management::OutputManagementState::new(&dh);
        // Phase C3: the fractional-scale global
        // (`wp-fractional-scale-v1`).
        let fractional_scale_state = crate::fractional_scale::FractionalScaleState::new(&dh);
        // Phase C4: the pointer-constraints, relative-pointer and
        // keyboard-shortcuts-inhibit globals.
        let pointer_constraints = PointerConstraints::new(&dh);
        // Phase C13: the tablet-manager global
        // (`zwp_tablet_manager_v2`).
        let tablet_manager_state = TabletManagerState::new::<Self>(&dh);
        // Phase C17: the color-management + color-representation globals
        // (`wp_color_manager_v1` v3 + `wp_color_representation_manager_v1`).
        // v1 advertises the parametric transfer functions the shader can
        // convert (PQ + BT.2020 are the HDR pair) and the parametric
        // features, plus ICC-file descriptions (matrix/TRC profiles
        // reduced by `icc.rs`). Every client may
        // bind them — the color clients are same-uid platform processes,
        // like every other client here; the filter is the open one, not a
        // restriction.
        let color_management_state = ColorManagementState::new::<Self, _>(
            &dh,
            [
                TransferFunction::Srgb,
                TransferFunction::ExtSrgb,
                TransferFunction::ExtLinear,
                TransferFunction::St2084Pq,
                TransferFunction::Hlg,
                TransferFunction::Bt1886,
                TransferFunction::Gamma22,
                TransferFunction::Gamma28,
                TransferFunction::St240,
                TransferFunction::CompoundPower24,
            ],
            [
                Primaries::Srgb,
                Primaries::PalM,
                Primaries::Pal,
                Primaries::Ntsc,
                Primaries::GenericFilm,
                Primaries::Bt2020,
                Primaries::Cie1931Xyz,
                Primaries::DciP3,
                Primaries::DisplayP3,
                Primaries::AdobeRgb,
            ],
            [
                Feature::Parametric,
                Feature::SetPrimaries,
                Feature::SetTfPower,
                Feature::SetLuminances,
                Feature::SetMasteringDisplayPrimaries,
                Feature::ExtendedTargetVolume,
                Feature::WindowsScrgb,
                Feature::WindowsBt2100,
                Feature::IccV2V4,
            ],
            [
                RenderIntent::Perceptual,
                RenderIntent::Relative,
                RenderIntent::Saturation,
                RenderIntent::Absolute,
                RenderIntent::RelativeBpc,
                RenderIntent::AbsoluteNoAdaptation,
            ],
            |_| true,
        );
        // H.273 coefficients (identity, BT.709, FCC, BT.601, SMPTE 240,
        // BT.2020, BT.2020 constant-luminance, ICtCp) and chroma locations
        // (type 0–5). The values are recorded per surface (see
        // `representation.rs`); the v1 shader does not consume them — the
        // dmabuf import path owns the YCbCr→RGB conversion.
        let color_representation_state = ColorRepresentationState::new::<Self>(
            &dh,
            [1, 2, 3, 4, 5, 6, 7, 8].into_iter(),
            [1, 2, 3, 4, 5, 6].into_iter(),
        );
        // Clipboard: the `wl_data_device_manager` global, plus
        // primary selection and both data-control managers (see
        // `clipboard.rs`). Data control is given the primary
        // selection state so clipboard managers can read/set the
        // primary selection too.
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let wlr_data_control_state =
            WlrDataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), |_| true);
        let ext_data_control_state =
            ExtDataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), |_| true);
        // Pointer gestures: `zwp_pointer_gestures_v1` (swipe /
        // pinch / hold from libinput trackpads — see `input.rs`).
        let pointer_gestures_state = PointerGesturesState::new::<Self>(&dh);
        // Session lock: the `ext_session_lock_manager_v1` global (see
        // `session_lock.rs`). Every client may bind it — the lock
        // client is a same-uid platform process, like every other
        // client here; the filter is the open one, not a restriction.
        let session_lock_state = SessionLockManagerState::new::<Self, _>(&dh, |_| true);
        // Phase C12: the input-method globals (`zwp_text_input_v3`
        // + `zwp_input_method_v2` +
        // `zwp_virtual_keyboard_manager_v1`, see
        // `input_method.rs`). Every client may bind them — the IME
        // / OSK clients are same-uid platform processes, like every
        // other client here; the filters are the open ones, not
        // restrictions.
        let text_input_state = TextInputManagerState::new::<Self>(&dh);
        let input_method_state = InputMethodManagerState::new::<Self, _>(&dh, |_| true);
        let virtual_keyboard_state = VirtualKeyboardManagerState::new::<Self, _>(&dh, |_| true);
        // The idle-notifier's timers need a `LoopHandle<'static, Self>`,
        // which neither backend's loop can supply (standalone's loop is
        // `EventLoop<StandaloneLoop>`, nested has no calloop loop), so
        // the notifier gets a dedicated loop, pumped every iteration —
        // see `idle.rs`.
        let idle_loop: EventLoop<'static, Self> =
            EventLoop::try_new().expect("idle event loop: cannot create epoll instance");
        let idle_notifier_state = IdleNotifierState::new(&dh, idle_loop.handle());

        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        // G5: load the cursor theme once, at startup, for both
        // backends. The themed arrow becomes the default cursor
        // buffer when it loaded; the built-in arrow stays the
        // fallback. One marker names the outcome, so the log (and
        // the nested check) can tell whether the theme was there —
        // CI runners may or may not have Adwaita installed.
        let cursor_theme = CursorTheme::load();
        let default_cursor = cursor_theme
            .buffer_for(CursorIcon::Default)
            .map(|themed| themed.buffer.clone())
            .unwrap_or_else(build_default_cursor_buffer);
        if cursor_theme.loaded_shapes() > 0 {
            marker!(
                "CURSOR THEME name={} shapes={} source=theme",
                cursor_theme.name,
                cursor_theme.loaded_shapes()
            );
        } else {
            marker!(
                "CURSOR THEME name={} shapes=0 source=fallback",
                cursor_theme.name
            );
        }

        // D1(a): parse the bundled title font once, at startup, for
        // both backends. One marker names the outcome, so the log
        // (and the nested check) can tell whether titles can render
        // — the font is compiled in, so `missing` can only mean the
        // bundled bytes are corrupt (a bad commit, pinned by the
        // `text.rs` unit test).
        let frame_text = FrameText::load();
        if frame_text.available() {
            marker!("FRAME TEXT font={FONT_NAME} source=bundled");
        } else {
            marker!("FRAME TEXT font=missing source=bundled");
        }
        // M2: parse the bundled regular font once, at startup, for
        // the menu renderer — the same marker pattern as the title
        // font, so the log (and the nested check) can tell whether
        // menu labels can render.
        let menu_text = MenuText::load();
        if menu_text.available() {
            marker!("MENU TEXT font={MENU_FONT_NAME} source=bundled");
        } else {
            marker!("MENU TEXT font=missing source=bundled");
        }
        let icon_cache = IconCache::new();

        // The outputs list starts with the one output this constructor
        // was given (the primary); additional outputs join through
        // `add_output` (see `drm.rs`).
        let outputs = vec![output.clone()];

        // Phase C2: the primary's runtime record, from the
        // constructor's mode / scale / transform — the same
        // initialization `add_output` does for later outputs, so a
        // fresh boot matches the pre-C2 state exactly.
        let mut output_runtime = HashMap::new();
        let primary_mode = output
            .current_mode()
            .map(|mode| {
                (
                    u16::try_from(mode.size.w).unwrap_or(0),
                    u16::try_from(mode.size.h).unwrap_or(0),
                )
            })
            .unwrap_or((0, 0));
        let primary_refresh = output
            .current_mode()
            .map(|mode| u32::try_from(mode.refresh).unwrap_or(0))
            .unwrap_or(0);
        output_runtime.insert(
            output.name(),
            OutputRuntime::new(
                primary_mode,
                primary_refresh,
                output_scale,
                output_transform,
                Point::from((0, 0)),
            ),
        );

        // C17: the primary starts in SDR mode, like every output
        // `add_output` registers; the DRM claim path replaces it
        // from the connector's EDID.
        let mut color_states = HashMap::new();
        color_states.insert(
            output.name(),
            crate::color::pipeline::OutputColorState::default(),
        );

        Self {
            dh: dh.clone(),
            compositor_state,
            xdg_shell_state,
            xdg_decoration_state,
            shm_state,
            seat_state,
            output_manager_state,
            layer_shell_state,
            presentation_state,
            viewporter_state,
            content_type_state,
            single_pixel_buffer_state,
            xdg_activation_state,
            idle_inhibit_state,
            cursor_shape_state,
            foreign_toplevel_list_state,
            foreign_toplevel_manager_state,
            screencopy_state,
            output_management_state,
            fractional_scale_state,
            pointer_constraints,
            data_device_state,
            primary_selection_state,
            wlr_data_control_state,
            ext_data_control_state,
            pointer_gestures_state,
            session_lock_state,
            session_lock: SessionLock::default(),
            text_input_state,
            input_method_state,
            virtual_keyboard_state,
            ime: ImeState::default(),
            tablet_manager_state,
            color_management_state,
            color_representation_state,
            color_states,
            vrr_forced: HashMap::new(),
            pending_image_description_info: Vec::new(),
            tablet: TabletState::default(),
            accessibility: crate::accessibility::AccessibilityState::default(),
            virtual_pointer_state,
            remote: RemoteState::new(),
            seat,
            keyboard,
            xkb_layout,
            key_repeat,
            touch_frame_pending: false,
            pointer,
            touch,
            space,
            output,
            outputs,
            nested_damage_tracker: None,
            display_mode: DisplayMode::default(),
            display_mode_dirty: false,
            backdrop_blur_regions: Vec::new(),
            display_memory: HashMap::new(),
            output_display: HashMap::new(),
            output_runtime,
            output_size,
            output_scale,
            output_transform,
            output_physical_size,
            popup_manager: PopupManager::default(),
            registry: SurfaceRegistry::new(),
            dmabuf_state: DmabufState::new(),
            dmabuf_global: None,
            drm_renderer: None,
            cursor_surface: None,
            cursor_named: None,
            cursor_hidden: false,
            cursor_theme,
            default_cursor,
            rounded_program: None,
            rounded_program_failed: false,
            color_program: None,
            color_program_failed: false,
            rounded_color_program: None,
            rounded_color_program_failed: false,
            frame_buffers: HashMap::new(),
            shadow_buffers: HashMap::new(),
            frame_button_pressed: None,
            frame_text,
            icon_cache,
            serial_counter: 1,
            pointer_location: (0.0, 0.0).into(),
            pointer_focus_origin: None,
            pointer_focus_id: None,
            pointer_focus_layer: None,
            frame_cursor_shape: None,
            last_title_press: None,
            pointer_focus_lock: false,
            keyboard_focus_id: None,
            needs_redraw: true,
            pending_resize_configure: None,
            frames_presented: 0,
            start_time: std::time::Instant::now(),
            idle_notifier_state,
            idle_loop: Some(idle_loop),
            idle_inhibitors: Vec::new(),
            last_activity: std::time::Instant::now(),
            dpms_off: false,
            wants_dpms: None,
            idle_timeout: crate::idle::idle_timeout_from_env(),
            output_idle: HashMap::new(),
            pending_dpms: Vec::new(),
            pixman_rounded_buffers: HashMap::new(),
            power: crate::power::PowerState::default(),
            logind: crate::logind::LogindState::default(),
            standalone,
            client_events: Arc::new(Mutex::new(Vec::new())),
            adoptions: Vec::new(),
            pending_bridge_events: Vec::new(),
            runtime_degraded: false,
            menus: MenuStore::new(),
            global_shortcuts: crate::global_shortcuts::GlobalShortcuts::new(),
            open_menu: None,
            last_focus_event: None,
            menu_buffers: HashMap::new(),
            menu_text,
            menu_appearance: MenuAppearance::default(),
            placement_policy: PlacementPolicy::Cascade,
            placement_memory: HashMap::new(),
            workspaces: crate::workspaces::WorkspaceState::new(),
            mru: Vec::new(),
            switcher: None,
            overview: None,
            switcher_buffers: HashMap::new(),
            overview_buffers: HashMap::new(),
            touch_gestures: crate::touch_gestures::TouchGestureRecognizer::default(),
            drag: crate::drag::DragState::default(),
            tiling: crate::tiling::TilingState::default(),
            animations: crate::animation::AnimationState::default(),
            capture_request: None,
            capture_reply: None,
        }
    }

    /// The next serial for client-facing events.
    pub fn next_serial(&mut self) -> Serial {
        let serial = Serial::from(self.serial_counter);
        self.serial_counter = self.serial_counter.wrapping_add(1).max(1);
        serial
    }

    /// Drain client connect/disconnect events into markers. Called by the
    /// main loop after each client dispatch.
    pub fn drain_client_events(&mut self) {
        let events = self
            .client_events
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        for event in events {
            match event {
                ClientEvent::Connected { pid } => {
                    marker!(
                        "CLIENT CONNECTED pid={}",
                        pid.map(|p| p.to_string())
                            .unwrap_or_else(|| "(unknown)".to_string())
                    );
                }
                ClientEvent::Disconnected { pid } => {
                    marker!(
                        "CLIENT DISCONNECTED pid={}",
                        pid.map(|p| p.to_string())
                            .unwrap_or_else(|| "(unknown)".to_string())
                    );
                }
            }
        }
        // C17: send the deferred image-description infos (queued by
        // `schedule_image_description_info` during dispatch) now that the
        // dispatch has returned.
        for (info, desc) in std::mem::take(&mut self.pending_image_description_info) {
            crate::color::management::send_image_description_info(&info, &desc);
        }
    }

    /// Compositor-owned placement. Clients never position
    /// themselves — see the module docs.
    ///
    /// Cascade (the default): new windows step down-right, clamped
    /// inside the output. The on-screen footprint is the *frame*,
    /// not the client: the clamp accounts for the frame insets
    /// (see [`frame_size_for_client`]) or cascaded windows hang
    /// off the output edge by the frame. The first window lands
    /// with its frame at (0, 0) (client at (1, 41)); later
    /// windows cascade from there — (48, 48), (96, 96), ….
    ///
    /// Center (gap fill 3, `placement-policy`): the frame centers
    /// in the primary output's work area, offset by the cascade
    /// step per already-open window so a stack of new windows
    /// does not land exactly on top of itself, clamped on-screen.
    /// A remembered per-app location (see `placement_memory`)
    /// still wins once the app id arrives (`refresh_metadata`).
    pub fn place_window(&mut self, window: &Window) {
        const CASCADE_STEP: i32 = 48;
        let count = self.space.elements().count() as i32;
        let geometry = window.geometry();
        // A new toplevel is not registered yet (and has not negotiated
        // decoration), so this reads the server-side default; the
        // mode-change path repositions the window if the client then
        // requests client-side (see `decoration.rs`).
        let mode = self.decoration_for_window(window);
        let top_inset = frame_top_inset(mode);
        let frame_size = frame_size_for_client(geometry.size, mode);
        let min_x = FRAME_BORDER_WIDTH;
        let min_y = top_inset;
        let max_x = (self.output_size.w - frame_size.w + FRAME_BORDER_WIDTH).max(min_x);
        let max_y = (self.output_size.h - frame_size.h + top_inset).max(min_y);
        let (x, y) = match self.placement_policy {
            PlacementPolicy::Cascade => (
                (count * CASCADE_STEP).clamp(min_x, max_x),
                (count * CASCADE_STEP).clamp(min_y, max_y),
            ),
            PlacementPolicy::Center => {
                let work = self.work_area_for(&self.output.clone());
                let centered = centered_location(work, frame_size, mode);
                (
                    (centered.x + count * CASCADE_STEP).clamp(min_x, max_x),
                    (centered.y + count * CASCADE_STEP).clamp(min_y, max_y),
                )
            }
        };
        self.space.map_element(window.clone(), (x, y), false);
    }

    /// The frame rect for a mapped window: the client rect expanded
    /// by the frame insets (see [`frame_rect_for_client`]). `None`
    /// when the window is not in the space.
    pub fn frame_rect(&self, window: &Window) -> Option<Rectangle<i32, Logical>> {
        let location = self.space.element_location(window)?;
        Some(frame_rect_for_client(
            Rectangle::new(location, window.geometry().size),
            self.decoration_for_window(window),
        ))
    }

    /// The negotiated decoration mode for a window (see
    /// `decoration.rs`): the registry record's mode, or the
    /// server-side default for a window with no record yet (a new
    /// toplevel being placed, an adopted surface before its record).
    pub fn decoration_for_window(&self, window: &Window) -> DecorationMode {
        self.registry
            .records()
            .iter()
            .find(|record| record.window == *window)
            .map(|record| record.decoration)
            .unwrap_or_default()
    }

    /// The negotiated decoration mode for a registry id (the
    /// server-side default for an unknown id).
    pub fn decoration_for_id(&self, surface_id: u64) -> DecorationMode {
        self.registry
            .get(surface_id)
            .map(|record| record.decoration)
            .unwrap_or_default()
    }

    /// The frame zone at a point for a mapped window (see
    /// [`frame_zone_for_rect`]). `None` when the window is not in
    /// the space or the point is outside its frame rect.
    pub fn frame_zone(&self, window: &Window, location: Point<f64, Logical>) -> Option<FrameZone> {
        frame_zone_for_rect(
            self.frame_rect(window)?,
            location,
            self.decoration_for_window(window),
        )
    }

    /// Give keyboard focus to a window (or clear it), updating the
    /// `Activated` state on the affected toplevels. Called on map and on
    /// pointer press (see `input.rs`).
    ///
    /// While locked, focus never moves to a toplevel: the request is
    /// refused (see `session_lock.rs`) and the lock surface keeps
    /// focus. The guard sits here — not just at the call sites — so
    /// the manager `activate` path and reconciliation take the same
    /// refusal.
    ///
    /// The primary output's global geometry (the switcher and
    /// overview center on it). Falls back to a (0,0) rect of
    /// `output_size` when the space has no geometry for it yet.
    pub fn primary_output_geo(&self) -> Rectangle<i32, Logical> {
        self.space
            .output_geometry(&self.output)
            .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), self.output_size))
    }

    /// Stage 4 guard: an adopted Chromium surface is never focused
    /// directly — focus routes through its Browser window (see
    /// `GenesisState::focus_adopted`), so the `Activated` state stays
    /// on the Browser toplevel while keys go to the page.
    pub fn set_keyboard_focus(&mut self, window: Option<&Window>) {
        if self.is_locked() {
            marker!("FOCUS REFUSED locked");
            return;
        }
        if let Some(window) = window {
            if let Some(adoption) = self.adoption_for_chromium_window(window) {
                let browser_surface_id = adoption.browser_surface_id;
                let browser = self
                    .registry
                    .get(browser_surface_id)
                    .map(|record| record.window.clone());
                if let Some(browser) = browser {
                    let chromium = window.clone();
                    self.focus_adopted(&browser, &chromium);
                    return;
                }
            }
        }
        let serial = self.next_serial();
        let target_id = window.and_then(|window| {
            self.registry
                .records()
                .iter()
                .find(|record| record.window == *window)
                .map(|record| record.id)
        });
        if target_id == self.keyboard_focus_id {
            return;
        }
        for toplevel in self.xdg_shell_state.toplevel_surfaces() {
            let target_surface_id =
                window.and_then(|window| window.toplevel().map(|t| t.wl_surface().id()));
            let is_target = target_surface_id
                .as_ref()
                .is_some_and(|id| *id == toplevel.wl_surface().id());
            toplevel.with_pending_state(|state| {
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState;
                if is_target {
                    state.states.set(ToplevelState::Activated);
                } else {
                    state.states.unset(ToplevelState::Activated);
                }
            });
            toplevel.send_configure();
        }
        let focus =
            window.and_then(|window| window.wl_surface().map(|surface| surface.into_owned()));
        let keyboard = self.keyboard.clone();
        keyboard.set_focus(self, focus, serial);
        self.keyboard_focus_id = target_id;
        // Phase C5: gaining keyboard focus clears demand-attention —
        // the window the user is now looking at is no longer urgent.
        // (The adopted-chromium early return above routes through
        // `focus_adopted`, which focuses the Browser window — the
        // urgency lives on the Browser window's surface, and a
        // manager activation reaches here too.) The clear must not
        // create the manager entry: a remapped surface gains focus
        // before its old surface dies, and an early entry swallows
        // the G4 retained-state restore.
        if let Some(id) = target_id {
            self.manager_clear_urgent(id);
            // Phase C6: the MRU list is the switcher's source — a
            // focus change puts the window first.
            self.note_focus(id);
        }
        self.needs_redraw = true;
    }

    /// Give keyboard focus to a layer surface (or clear it). Layers
    /// are not in the `Space` and hold no `Activated` state: every
    /// toplevel is deactivated and keyboard focus moves straight to
    /// the layer's leaf surface. Called on pointer press / touch down
    /// over a layer that can receive keyboard focus (see `input.rs`),
    /// and with `None` when a focused layer surface is destroyed.
    ///
    /// A layer holding focus is untouched by toplevel reconciliation:
    /// `reconcile_surfaces` only moves focus when
    /// `keyboard_focus_id == Some(id)` for a gone record, and a layer
    /// focus keeps that id at `None`.
    ///
    /// While locked, focus never moves to a layer either (see
    /// `set_keyboard_focus` above); the lock surface keeps it.
    pub fn set_keyboard_focus_layer(&mut self, surface: Option<&WlSurface>) {
        if self.is_locked() {
            marker!("FOCUS REFUSED locked layer");
            return;
        }
        let serial = self.next_serial();
        for toplevel in self.xdg_shell_state.toplevel_surfaces() {
            toplevel.with_pending_state(|state| {
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState;
                state.states.unset(ToplevelState::Activated);
            });
            toplevel.send_configure();
        }
        let keyboard = self.keyboard.clone();
        keyboard.set_focus(self, surface.cloned(), serial);
        self.keyboard_focus_id = None;
        self.needs_redraw = true;
    }

    /// Namespace of the mapped layer surface owning `surface`, if the
    /// surface belongs to a layer (toplevel or subsurface leaf).
    /// Used by `focus_changed` and `layer_destroyed` so the
    /// keyboard-focus marker names a layer instead of reporting
    /// `(none)`, and so a destroyed layer can tell whether it held
    /// keyboard focus.
    pub fn layer_namespace_for_surface(&self, surface: &WlSurface) -> Option<String> {
        layer_map_for_output(&self.output)
            .layer_for_surface(surface, WindowSurfaceType::ALL)
            .map(|layer_surface| layer_surface.namespace().to_string())
    }

    /// Ask a surface to close (bridge `close`, or shutdown). The client
    /// is expected to exit; if it disconnects instead, reconciliation
    /// still records the stopped state.
    pub fn close_surface(&mut self, id: u64) -> bool {
        let Some(record) = self.registry.get_mut(id) else {
            return false;
        };
        record.close_requested = true;
        record.toplevel.send_close();
        true
    }

    /// Ask every surface to close (clean shutdown path).
    pub fn close_all_surfaces(&mut self) {
        let ids: Vec<u64> = self
            .registry
            .records()
            .iter()
            .map(|record| record.id)
            .collect();
        for id in ids {
            self.close_surface(id);
        }
    }

    /// Reconcile the registry against the live toplevels. Called every
    /// loop iteration after dispatching clients:
    ///
    /// * refresh app id / title and geometry; emit `SURFACE COMMITTED`
    ///   when a surface first presents a buffer or changes size;
    /// * drop records whose toplevel is gone (closed or disconnected) and
    ///   emit `SESSION STOPPED` for them, moving keyboard focus to the
    ///   topmost remaining window when the focused one went away.
    pub fn reconcile_surfaces(&mut self) {
        let live: Vec<smithay::reexports::wayland_server::backend::ObjectId> = self
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .map(|toplevel| toplevel.wl_surface().id())
            .collect();

        // Refresh metadata + geometry for live surfaces.
        let live_ids: Vec<u64> = self
            .registry
            .records()
            .iter()
            .filter(|record| live.contains(&record.object_id))
            .map(|record| record.id)
            .collect();
        for id in live_ids {
            self.refresh_metadata(id);
            // C9: the record's size before this commit — a (0,0) →
            // real transition is the window's first commit, and the
            // Open animation starts there (not at `new_toplevel`:
            // the window has no buffer yet there, so an animation
            // started there would complete before the client commits
            // and the window would pop in unanimated).
            let was_empty = self
                .registry
                .get(id)
                .map(|record| record.size == (0, 0))
                .unwrap_or(false);
            if let Some(size) = self.registry.refresh_geometry(id) {
                marker!("SURFACE COMMITTED id={id} size={}x{}", size.0, size.1);
                self.needs_redraw = true;
                if was_empty {
                    // Persistent tiling: a window opening into a
                    // tiling workspace takes its cell at once
                    // (the grid re-tiles around it, eased). The
                    // Open animation then stands down for it —
                    // `start_open_animation` refuses to cancel a
                    // geometry ease already in flight.
                    if self.window_is_tiled(id) {
                        self.retile_current_workspace();
                    }
                    self.start_open_animation(id);
                }
            }
        }

        // Drop records whose toplevel is gone.
        let gone: Vec<(u64, SessionId, String, String, bool)> = self
            .registry
            .records()
            .iter()
            .filter(|record| !live.contains(&record.object_id))
            .map(|record| {
                (
                    record.id,
                    record.session.clone(),
                    record.app_id.clone(),
                    record.title.clone(),
                    record.close_requested,
                )
            })
            .collect();
        // Stage 4: drop adoptions whose Browser or Chromium surface is
        // gone first — a dead Chromium notifies the Runtime with the
        // `chromium_died` event (see `adoption.rs`).
        let gone_ids: Vec<u64> = gone.iter().map(|(id, _, _, _, _)| *id).collect();
        self.reconcile_adoptions(&gone_ids);
        let mut focus_lost = false;
        for (id, session, app_id, title, close_requested) in gone {
            if self.keyboard_focus_id == Some(id) {
                focus_lost = true;
            }
            // Phase C14: the screen reader hears the window close
            // (queued before the record is removed — after that the
            // app id / title are gone).
            self.queue_accessibility_window_event(&session.to_string(), id, &app_id, &title, false);
            // Gap unit 36: a minimized window that closes must drop
            // its dock tile — announce `minimized: false` before the
            // record (and its identity) is removed.
            if self.manager_is_minimized(id) {
                self.queue_minimized_changed_event_for(
                    &session.to_string(),
                    &app_id,
                    &title,
                    false,
                );
            }
            // C9: a dead window's animation ends with it — a
            // completion must never run into a removed record (the
            // completion guards on the record, but cancelling here
            // also stops the clock keeping `needs_redraw` set).
            self.cancel_animation(id);
            // Gap fill 3: remember where the window sat, keyed by
            // app id, so the app's next first window reopens there
            // (`refresh_metadata`). A maximized / fullscreen /
            // minimized window's location is a state, not a
            // placement — it is not remembered.
            if !app_id.is_empty()
                && !self.manager_is_maximized(id)
                && !self.manager_is_fullscreen(id)
                && !self.manager_is_minimized(id)
            {
                if let Some(record) = self.registry.get(id) {
                    if let Some(location) = self.space.element_location(&record.window) {
                        self.placement_memory.insert(app_id.clone(), location);
                    }
                }
            }
            if let Some(record) = self.registry.remove(id) {
                self.space.unmap_elem(&record.window);
                let reason = if close_requested {
                    "closed"
                } else {
                    "disconnected"
                };
                runtime_bridge::disassociate(&session, id, reason);
            }
        }
        if focus_lost {
            self.keyboard_focus_id = None;
            let topmost = self.space.elements().next_back().cloned();
            self.set_keyboard_focus(topmost.as_ref());
        }

        // Stage 4: announce new toplevels to manager/list clients,
        // echo title/app_id/state changes, and close entries for
        // toplevels that went away (see `foreign_toplevel.rs`).
        self.sync_foreign_toplevels();
        // Phase C1: send the cursor sessions their `enter` / `leave`
        // / `position` / `hotspot` events for this loop's pointer
        // location (see `screencopy.rs`).
        crate::screencopy::ScreencopyState::sync_cursor_sessions(self);
        // Phase C3: re-resolve every fractional-scale surface's
        // preferred scale from its current output (see
        // `fractional_scale.rs`).
        crate::fractional_scale::FractionalScaleState::sync_preferred_scales(self);
        // Phase C4: activate constraints whose surface gained focus,
        // and end locks whose constraint went away (cursor restore +
        // unlock warp — see `pointer_constraints.rs`).
        PointerConstraints::sync_pointer_constraints(self);
        // Phase C6: dead windows leave the MRU list and the
        // workspaces (see `workspaces.rs`); the switcher/overview
        // close when their selected window is gone.
        self.reconcile_workspaces();
        // Phase C7: dead windows leave the snap records (see
        // `tiling.rs`).
        self.reconcile_tiling();
    }

    /// Refresh a record's app id / title from the toplevel state. Emits a
    /// marker when either changes (they arrive after `new_toplevel`, via
    /// `set_app_id` / `set_title`).
    fn refresh_metadata(&mut self, id: u64) {
        let Some(record) = self.registry.get(id) else {
            return;
        };
        let surface = record.wl_surface().clone();
        let (app_id, title) = with_states(&surface, |states| {
            let Some(data) = states
                .data_map
                .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
            else {
                return (String::new(), String::new());
            };
            let attributes = data.lock().unwrap();
            (
                attributes.app_id.clone().unwrap_or_default(),
                attributes.title.clone().unwrap_or_default(),
            )
        });
        let (changed, old_app_id, old_title, session) = {
            let Some(record) = self.registry.get_mut(id) else {
                return;
            };
            let changed = record.app_id != app_id || record.title != title;
            let old = (
                record.app_id.clone(),
                record.title.clone(),
                record.session.to_string(),
            );
            record.app_id = app_id;
            record.title = title;
            (changed, old.0, old.1, old.2)
        };
        if changed {
            let record = self.registry.get(id).unwrap();
            marker!(
                "SURFACE METADATA id={id} app_id={} title={}",
                if record.app_id.is_empty() {
                    "(none)"
                } else {
                    &record.app_id
                },
                if record.title.is_empty() {
                    "(none)"
                } else {
                    &record.title
                }
            );
            // D1(a): the title (and the icon it selects) is part of
            // the cached frame buffer — a metadata change must
            // re-raster the frame, or a title set after the first
            // frame would never show.
            self.needs_redraw = true;
            // Gap unit 36: a minimized window whose identity arrives
            // (or changes) after the minimize — e.g. a retained-state
            // restore announced with an empty app id — re-announces
            // so the dock tile gets the real app id / title. An app
            // id change first retires the old tile.
            if self.manager_is_minimized(id) {
                let (new_app_id, new_title) = {
                    let record = self.registry.get(id).unwrap();
                    (record.app_id.clone(), record.title.clone())
                };
                if !old_app_id.is_empty() && old_app_id != new_app_id {
                    self.queue_minimized_changed_event_for(
                        &session,
                        &old_app_id,
                        &old_title,
                        false,
                    );
                }
                self.queue_minimized_changed_event_for(&session, &new_app_id, &new_title, true);
            }
            // Gap fill 3: the app id just arrived — if this app has
            // a remembered location and this is its only live
            // window, reopen there instead of at the cascade /
            // center slot `place_window` chose before the id was
            // knowable. A second window of the same app keeps its
            // placed slot (it must not land on its sibling), and a
            // maximized / fullscreen / minimized window keeps its
            // state geometry.
            if old_app_id.is_empty() {
                let app_id_now = self
                    .registry
                    .get(id)
                    .map(|record| record.app_id.clone())
                    .unwrap_or_default();
                if !app_id_now.is_empty()
                    && !self.manager_is_maximized(id)
                    && !self.manager_is_fullscreen(id)
                    && !self.manager_is_minimized(id)
                    // Persistent tiling: a managed window's cell
                    // is its placement — a remembered floating
                    // location must not pull it out of the grid.
                    && !self.window_is_tiled(id)
                {
                    let siblings = self
                        .registry
                        .records()
                        .iter()
                        .filter(|record| record.app_id == app_id_now)
                        .count();
                    if siblings == 1 {
                        if let Some(remembered) = self.placement_memory.get(&app_id_now).copied() {
                            if let Some(window) =
                                self.registry.get(id).map(|record| record.window.clone())
                            {
                                let size = window.geometry().size;
                                let location = crate::window_ops::clamp_window_move(
                                    remembered,
                                    size,
                                    self.union_rect(),
                                );
                                self.space.map_element(window, location, false);
                                marker!(
                                    "PLACEMENT REMEMBERED id={id} app_id={app_id_now} x={} y={}",
                                    location.x,
                                    location.y
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// New-window placement policy (gap fill 3). The Shell sets it
/// with the `placement-policy` bridge op; cascade is the default
/// so a Shell that never sends it sees the historical placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementPolicy {
    Cascade,
    Center,
}

impl PlacementPolicy {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "cascade" => Some(Self::Cascade),
            "center" => Some(Self::Center),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cascade => "cascade",
            Self::Center => "center",
        }
    }
}

/// The client-surface location that centers a frame of
/// `frame_size` in `work_area` (gap fill 3): the frame's top-left
/// is the work area's center minus half the frame, and the client
/// sits inside it by the frame insets. A frame larger than the
/// work area pins to the work area's origin (the caller's clamp
/// keeps it reachable). Pure, for the unit tests.
pub fn centered_location(
    work_area: Rectangle<i32, Logical>,
    frame_size: Size<i32, Logical>,
    mode: DecorationMode,
) -> Point<i32, Logical> {
    let frame_x = work_area.loc.x + ((work_area.size.w - frame_size.w) / 2).max(0);
    let frame_y = work_area.loc.y + ((work_area.size.h - frame_size.h) / 2).max(0);
    Point::from((
        frame_x + FRAME_BORDER_WIDTH,
        frame_y + frame_top_inset(mode),
    ))
}

/// Frame geometry (SCOPE.md §0): the frame is a per-window frame
/// state computed from the client geometry, not a second window —
/// frame rect = client rect expanded by the insets; the space
/// element location stays the *client surface* location and the
/// frame is drawn around it; hit-test consults the frame rect
/// before the surface hit; grabs configure *client* sizes and the
/// frame follows.
///
/// The model assumes `Window::geometry().loc` is (0, 0) for framed
/// toplevels (true for every SevynOS client — only adopted Chromium
/// carries a shadow-margin geometry offset, and adopted windows are
/// not in the `Space`, so they are never framed; see G6).
///
/// Title-bar height (manifest §3, token `window.titleBarHeight`).
pub(crate) const FRAME_TITLE_BAR_HEIGHT: i32 = 40;
/// Visible border ring width — D5(a): a 1px edge ring.
pub(crate) const FRAME_BORDER_WIDTH: i32 = 1;
/// Resize hit-zone width (manifest token `window.resizeEdge`): the
/// outer 8px band of the frame rect is the edge/corner zone. The
/// visible ring is only 1px, so most of the hit zone is invisible
/// (the pointer still grabs it) — it extends 7px into the client
/// area on the sides and bottom, as the host's old 8px strips did.
pub(crate) const FRAME_HIT_EDGE: i32 = 8;
/// Width of the window-button zone at the right end of the title
/// bar (manifest token `window.controlZoneWidth`). G3 owns the exact
/// button rects; G1 only classifies the zone.
pub(crate) const FRAME_CONTROL_ZONE_WIDTH: i32 = 100;
/// Top inset: title bar + top border.
pub(crate) const FRAME_TOP_INSET: i32 = FRAME_TITLE_BAR_HEIGHT + FRAME_BORDER_WIDTH;

/// The frame's top inset for a decoration mode: server-side reserves
/// the title bar + top border above the content; client-side (the
/// developer header opt-out) reserves only the 1px border ring — the
/// client draws its own header inside its content, so the content
/// fills the window and no Genesis title bar exists. The border ring,
/// shadow, and rounded corners stay in both modes (see `frame.rs`:
/// the headerless frame raster is the ring only, transparent inside),
/// and the 8px resize hit zones are unchanged on every edge.
pub(crate) fn frame_top_inset(mode: DecorationMode) -> i32 {
    match mode {
        DecorationMode::ServerSide => FRAME_TOP_INSET,
        DecorationMode::ClientSide => FRAME_BORDER_WIDTH,
    }
}

/// Which part of a window frame a point is in, computed from the
/// frame rect (see [`frame_zone_for_rect`]). `Content` is the client
/// area itself — the surface hit-test resolves it, not the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameZone {
    TitleBar,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Button,
    Content,
}

/// The frame size for a client size: the client size expanded by the
/// frame insets (top = title bar + top border, sides/bottom =
/// border width).
pub(crate) fn frame_size_for_client(
    client: Size<i32, Logical>,
    mode: DecorationMode,
) -> Size<i32, Logical> {
    Size::from((
        client.w + 2 * FRAME_BORDER_WIDTH,
        client.h + frame_top_inset(mode) + FRAME_BORDER_WIDTH,
    ))
}

/// The frame rect for a client rect: the client rect expanded by the
/// frame insets.
pub(crate) fn frame_rect_for_client(
    client: Rectangle<i32, Logical>,
    mode: DecorationMode,
) -> Rectangle<i32, Logical> {
    Rectangle::new(
        Point::from((
            client.loc.x - FRAME_BORDER_WIDTH,
            client.loc.y - frame_top_inset(mode),
        )),
        frame_size_for_client(client.size, mode),
    )
}

/// G4: the content size a maximized window is configured to — the
/// work area minus the frame insets. The frame stays visible around
/// the content (its top at the work-area origin), so `pending.size`
/// is a CONTENT size, not the frame-inclusive size the manager sent
/// before (see `manager_set_maximized`). Clamped to at least 1px per
/// axis: a work area smaller than the insets must never produce a
/// zero or negative configure size. Pure function, unit-tested below.
pub(crate) fn maximized_content_size(
    work_area: Size<i32, Logical>,
    mode: DecorationMode,
) -> Size<i32, Logical> {
    Size::from((
        (work_area.w - 2 * FRAME_BORDER_WIDTH).max(1),
        (work_area.h - frame_top_inset(mode) - FRAME_BORDER_WIDTH).max(1),
    ))
}

/// G4: the surface location that puts the frame at `origin` — the
/// surface sits inside the frame, offset by the left border and the
/// top inset (see [`frame_rect_for_client`]: the frame rect is the
/// client rect expanded by the insets, so the client origin is the
/// frame origin plus the insets). Fullscreen has no frame — the
/// surface IS at the origin — so this helper is only for the
/// maximized placement; see `move_for_expanded_state`. Pure
/// function, unit-tested below.
pub(crate) fn surface_location_for_frame_origin(
    origin: Point<i32, Logical>,
    mode: DecorationMode,
) -> Point<i32, Logical> {
    Point::from((
        origin.x + FRAME_BORDER_WIDTH,
        origin.y + frame_top_inset(mode),
    ))
}

/// The frame zone at a point, or `None` when the point is outside
/// the frame rect. Corners win over edges (the 8px corner square is
/// both a top/bottom and a left/right edge); the button zone is the
/// rightmost 100px of the title-bar band below the top edge zone;
/// the rest of the title-bar band is the title bar; the rest of the
/// client area is content. Pure function, unit-tested below.
pub(crate) fn frame_zone_for_rect(
    frame: Rectangle<i32, Logical>,
    location: Point<f64, Logical>,
    mode: DecorationMode,
) -> Option<FrameZone> {
    let x = location.x - frame.loc.x as f64;
    let y = location.y - frame.loc.y as f64;
    let w = frame.size.w as f64;
    let h = frame.size.h as f64;
    if x < 0.0 || x >= w || y < 0.0 || y >= h {
        return None;
    }
    let edge = FRAME_HIT_EDGE as f64;
    let left = x < edge;
    let right = x >= w - edge;
    let top = y < edge;
    let bottom = y >= h - edge;
    let zone = match (top, bottom, left, right) {
        (true, _, true, _) => FrameZone::TopLeft,
        (true, _, _, true) => FrameZone::TopRight,
        (_, true, true, _) => FrameZone::BottomLeft,
        (_, true, _, true) => FrameZone::BottomRight,
        (true, _, _, _) => FrameZone::Top,
        (_, true, _, _) => FrameZone::Bottom,
        (_, _, true, _) => FrameZone::Left,
        (_, _, _, true) => FrameZone::Right,
        _ => {
            // Client-side has no title-bar band: everything below the
            // top resize edge is client content, so the client's own
            // toolbar (and its traffic lights) takes the clicks —
            // no TitleBar/Button zone ever intercepts them. The 8px
            // resize edges/corners above still win, on the top edge
            // exactly as on the sides and bottom.
            if mode.has_header() && y < FRAME_TOP_INSET as f64 {
                if x >= w - FRAME_CONTROL_ZONE_WIDTH as f64 {
                    FrameZone::Button
                } else {
                    FrameZone::TitleBar
                }
            } else {
                FrameZone::Content
            }
        }
    };
    Some(zone)
}

impl BufferHandler for GenesisState {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl DmabufHandler for GenesisState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    /// A client imported a dmabuf: import it into the standalone
    /// backend's active renderer so it can be sampled later. With no
    /// standalone renderer (nested mode, or before the DRM device is
    /// up) the import fails — clients then fall back to SHM, the same
    /// path the nested check already proves. A failed import here is
    /// per-buffer, never fatal to the compositor.
    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: smithay::backend::allocator::dmabuf::Dmabuf,
        notifier: smithay::wayland::dmabuf::ImportNotifier,
    ) {
        // Defect-1 diagnostic: the buffer's fourcc + modifier at
        // import time — the modifier is otherwise unobservable from
        // the code, and it is what decides whether the secondary
        // renderer can import the buffer.
        let format = dmabuf.format();
        diag!(
            "dmabuf imported format={} modifier={:#x}",
            format.code,
            u64::from(format.modifier)
        );
        let imported = match self.drm_renderer.as_mut() {
            Some(renderer) => renderer.import_dmabuf(&dmabuf).is_ok(),
            None => false,
        };
        if imported {
            let _ = notifier.successful::<Self>();
        } else {
            notifier.failed();
        }
    }
}

impl ColorManagementHandler for GenesisState {
    fn color_management_state(&mut self) -> &mut ColorManagementState {
        &mut self.color_management_state
    }

    fn image_description_changed(&mut self, _surface: &WlSurface) {
        // The surface's committed description changed: the next frame's
        // element collection re-decides the transform, and the output's
        // HDR signalling is re-evaluated. Mark the frame dirty.
        self.needs_redraw = true;
    }

    fn description_for_output(&mut self, output: &smithay::output::Output) -> ImageDescription {
        // The output's signalled description: PQ/BT.2020 while HDR is
        // signalled, sRGB otherwise.
        match self.color_states.get(&output.name()) {
            Some(state) if state.hdr_signalled => ImageDescription {
                transfer: TransferFunction::St2084Pq,
                primaries: PrimariesOption {
                    named: Some(Primaries::Bt2020),
                    values: None,
                },
                max_cll: None,
                max_fall: None,
                mastering_luminance: None,
                mastering_primaries: None,
                luminances: Some((0, u32::from(state.peak_luminance), 100)),
                windows_scrgb: false,
                windows_bt2100: false,
                from_icc: false,
            },
            _ => ImageDescription::SRGB,
        }
    }

    fn preferred_description_for_surface(&mut self, surface: &WlSurface) -> ImageDescription {
        // The description of the output the surface is on: find its window
        // in the space; a surface that is not a toplevel (layer, popup)
        // falls back to the primary output's description.
        let output = self
            .space
            .elements()
            .find(|window| {
                window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == surface)
            })
            .map(|window| self.output_for_window(window))
            .unwrap_or_else(|| self.output.clone());
        self.description_for_output(&output)
    }

    fn schedule_image_description_info(
        &mut self,
        info: WpImageDescriptionInfoV1,
        desc: ImageDescription,
    ) {
        // Queued, not sent: `done` destroys the object, and sending it
        // inside the creating callback would corrupt wayland-backend's
        // bookkeeping. `drain_client_events` sends it after the dispatch.
        self.pending_image_description_info.push((info, desc));
    }
}

impl ColorRepresentationHandler for GenesisState {
    fn color_representation_state(&mut self) -> &mut ColorRepresentationState {
        &mut self.color_representation_state
    }
}

delegate_dmabuf!(GenesisState);
delegate_tablet_manager!(GenesisState);

impl CompositorHandler for GenesisState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("client without ClientState")
            .compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        use smithay::backend::renderer::utils::on_commit_buffer_handler;
        on_commit_buffer_handler::<Self>(surface);
        // A lock surface committing while locked takes keyboard focus:
        // the passcode goes to the lock surface, never to a toplevel
        // behind it (see `session_lock.rs`). A re-commit while it
        // already holds focus is a no-op.
        if self.is_locked() && self.is_lock_surface(surface) {
            // First commit of a lock surface: name it and owe a
            // full-damage frame, so the lock UI paints even if the
            // damage tracker judges the scene unchanged (the
            // black-with-cursor stall, 2026-12-13).
            if !self.session_lock.lock_commit_logged {
                self.session_lock.lock_commit_logged = true;
                marker!("LOCK COMMIT");
            }
            self.session_lock.full_damage_pending = true;
            let already = self
                .keyboard
                .current_focus()
                .is_some_and(|focused| &focused == surface);
            if !already {
                let surface = surface.clone();
                self.set_keyboard_focus_lock(&surface);
            }
        }
        // A commit anywhere in a window's tree can change its bounds.
        for window in self.space.elements() {
            window.on_commit();
        }
        // A Browser window committing a smaller size can leave an
        // adoption rect outliving it (see `adoption.rs`
        // `revalidate_adoptions`): clamp any rect that no longer
        // fits the window's effective size, and configure Chromium
        // to the clamped size.
        self.revalidate_adoptions();
        // A layer surface's commit can change its size/anchors, which
        // changes its arranged geometry in the LayerMap. Re-arranging
        // on every commit is cheap (it walks the mapped layers, usually
        // none) and keeps the map correct without a separate hook.
        // `arrange` only stages the new geometry as pending state —
        // the client learns it from a configure, so forward any pending
        // configure now (a no-op when nothing changed). Without this
        // a layer client keeps the first configure it got: the initial
        // configure is sent from `new_layer_surface`, before the
        // client's `set_size` is even read, so with no requested size
        // yet the arrange falls back to half the output — and the
        // client would render at that fallback size forever, never
        // learning its real size. (The Shell would hit exactly this
        // when it asks for fullscreen.)
        layer_map_for_output(&self.output).arrange();
        for layer in self.layer_shell_state.layer_surfaces() {
            layer.send_pending_configure();
        }
        self.needs_redraw = true;
    }
}

impl ShmHandler for GenesisState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl OutputHandler for GenesisState {}

impl SeatHandler for GenesisState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        // The clipboard follows keyboard focus: the selection is
        // offered to the newly focused client, and only that client
        // may set one (see `clipboard.rs`).
        crate::clipboard::note_keyboard_focus(self, seat, focused);
        // Phase C4: a keyboard-shortcuts inhibitor follows keyboard
        // focus too — active on its surface, inactive anywhere else
        // (see `pointer_constraints.rs`).
        PointerConstraints::note_keyboard_focus(self, focused);
        // Phase C12: no text-input routing here — Smithay's
        // `KeyboardTarget for WlSurface` already routes text-input
        // focus (deactivate + set_focus + enter/leave) before this
        // callback runs; re-routing here would duplicate it (see
        // `input_method.rs`).
        let label = focused.and_then(|surface| {
            self.registry
                .by_object_id(&surface.id())
                .map(|record| record.id.to_string())
                .or_else(|| {
                    self.layer_namespace_for_surface(surface)
                        .map(|namespace| format!("layer={namespace}"))
                })
                .or_else(|| self.is_lock_surface(surface).then_some("lock".to_string()))
        });
        marker!(
            "FOCUS KEYBOARD surface={}",
            label.unwrap_or_else(|| "(none)".to_string())
        );
        // M1: queue the `focus-changed` bridge event — the active-app
        // feed the top bar needs. This callback is the one place every
        // keyboard-focus change funnels through (every focus path calls
        // `keyboard.set_focus`).
        self.queue_focus_changed_event(focused);
    }

    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        // Nested mode: the parent compositor draws the cursor over our
        // window, so this is only read by the standalone backend. A
        // surface cursor is stored with its hotspot; a named cursor
        // (`cursor-shape`) carries no buffer, so it clears the surface
        // and is recorded — the standalone backend then draws the
        // theme's shape for it (see `cursor.rs`, `render.rs`). Hidden
        // clears both: nothing is drawn at all.
        //
        // Observability (Bug 1): the trigger for a vanishing cursor
        // was unknowable on-device because this function logged
        // nothing — so one marker is emitted per transition, naming
        // the focused surface (the client that owns this cursor
        // image), so the GF65 log can say Surface / Named / Hidden.
        let kind = match image {
            CursorImageStatus::Surface(surface) => {
                let hotspot = with_states(&surface, |states| {
                    states
                        .data_map
                        .get::<CursorImageSurfaceData>()
                        .and_then(|attributes| attributes.lock().ok())
                        .map(|attributes| attributes.hotspot)
                        .unwrap_or_default()
                });
                self.cursor_surface = Some((surface, hotspot));
                self.cursor_named = None;
                self.cursor_hidden = false;
                format!("surface hotspot={},{}", hotspot.x, hotspot.y)
            }
            CursorImageStatus::Named(icon) => {
                self.cursor_surface = None;
                self.cursor_named = Some(icon);
                self.cursor_hidden = false;
                format!("named icon={icon:?}")
            }
            CursorImageStatus::Hidden => {
                self.cursor_surface = None;
                self.cursor_named = None;
                self.cursor_hidden = true;
                "hidden".to_string()
            }
        };
        let focus = self
            .pointer_focus_id
            .map(|id| id.to_string())
            .or_else(|| {
                self.pointer_focus_layer
                    .clone()
                    .map(|namespace| format!("layer={namespace}"))
            })
            .or_else(|| self.pointer_focus_lock.then_some("lock".to_string()))
            .unwrap_or_else(|| "(none)".to_string());
        marker!("CURSOR IMAGE kind={kind} focus={focus}");
        // G5: name the effective shape and its source, so the log
        // says which themed shape (if any) the render path draws
        // for this transition. Only when no client surface is drawn
        // — a surface cursor wins over any named shape, so naming a
        // shape for it would lie. This also fires on pointer-focus
        // loss (Smithay calls `cursor_image(Named(Default))` there),
        // and `frame_cursor_shape` is already the zone's shape by
        // then (`input.rs` sets it before `pointer.motion`), so
        // moving onto a resize zone yields
        // `CURSOR SHAPE shape=<resize>` here. It does NOT fire on
        // motion between frame zones (focus stays `None`), so the
        // render path re-selects the shape every frame instead of
        // trusting this marker.
        if !self.cursor_hidden && self.cursor_surface.is_none() {
            if let Some(shape) = effective_shape(self.frame_cursor_shape, self.cursor_named) {
                let source = if self.cursor_theme.buffer_for(shape).is_some() {
                    "theme"
                } else {
                    "fallback"
                };
                marker!("CURSOR SHAPE shape={shape:?} source={source}");
            }
        }
        self.needs_redraw = true;
    }
}

impl WlrLayerShellHandler for GenesisState {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    /// A new layer surface (dock, top bar, panel) was created. It is
    /// mapped into the output's LayerMap — the scene's
    /// `render_elements_for_output` already renders mapped layers
    /// (background/bottom below windows, top/overlay above), so
    /// mapping is the whole render story — and given an initial
    /// configure so the client knows how to size itself. Pointer and
    /// keyboard input are routed to layers by `input.rs` (z-ordered
    /// hit-test; a layer never raises, and takes keyboard focus only
    /// when it can receive it). The remaining step is the client
    /// side: the Shell migrating its chrome onto layer surfaces (a
    /// sevynos change, not a Genesis one).
    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        _output: Option<WlOutput>,
        layer: WlrLayer,
        namespace: String,
    ) {
        // Single output: the requested output is ignored; every layer
        // surface lands on the one output.
        let layer_surface = LayerSurface::new(surface, namespace.clone());
        let mapped = layer_map_for_output(&self.output)
            .map_layer(&layer_surface)
            .is_ok();
        layer_surface.layer_surface().send_configure();
        marker!("LAYER SURFACE namespace={namespace} layer={layer:?} mapped={mapped}");
        self.needs_redraw = true;
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let wl_surface = surface.wl_surface().clone();
        let existing = layer_map_for_output(&self.output)
            .layer_for_surface(&wl_surface, WindowSurfaceType::TOPLEVEL)
            .cloned();
        if let Some(layer_surface) = existing {
            // A destroyed layer that held keyboard focus must release
            // it, or keys would keep going to a dead surface. The
            // focus may sit on a subsurface leaf of the layer, so the
            // check resolves the focused surface through the layer
            // map (not by object id) — and runs before the unmap.
            let had_focus = self
                .keyboard
                .current_focus()
                .and_then(|focused| self.layer_namespace_for_surface(&focused))
                .is_some_and(|namespace| namespace == layer_surface.namespace());
            if had_focus {
                self.set_keyboard_focus_layer(None);
            }
            let namespace = layer_surface.namespace().to_string();
            layer_map_for_output(&self.output).unmap_layer(&layer_surface);
            marker!("LAYER SURFACE DESTROYED namespace={namespace}");
            self.needs_redraw = true;
        }
    }
}

impl IdleInhibitHandler for GenesisState {
    fn inhibit(&mut self, surface: WlSurface) {
        self.add_inhibitor(surface);
        marker!("IDLE INHIBIT count={}", self.idle_inhibitors.len());
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        self.remove_inhibitor(&surface);
        marker!("IDLE UNINHIBIT count={}", self.idle_inhibitors.len());
    }
}

impl IdleNotifierHandler for GenesisState {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.idle_notifier_state
    }
}

// The tablet protocol (Phase C13): the seat's tablet seat is the
// source of tablet + tool handles (`input.rs` registers devices and
// routes events through it); a client-set tool cursor image is
// recorded in `TabletState` and NOT rendered in v1 — the cursor
// renderer knows only the pointer cursor (see DESIGN.md).
impl TabletSeatHandler for GenesisState {
    fn tablet_tool_image(&mut self, tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.tablet.note_tool_image(tool, image);
    }
}

impl XdgActivationHandler for GenesisState {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    /// A client asked to activate a surface (focus handoff, e.g. a
    /// notification click or `xdg-activation` token from another app).
    /// The surface is raised and given keyboard focus, exactly like a
    /// pointer press on it (see `input.rs` click-to-focus).
    ///
    /// Phase C5 token policy (see `window_ops.rs`): a token is usable
    /// for 10 s after creation, and a token carrying an `app_id` may
    /// only activate a surface with that app id. A token with no
    /// serial — no user gesture behind it — marks the target urgent
    /// (demand attention) instead of stealing focus when the target
    /// is not already focused. A token is consumed (one-shot) only on
    /// success; a refusal leaves it untouched, so a mismatch refusal
    /// can be retried against the right surface.
    ///
    /// While locked, every activation is refused: the lock surface
    /// keeps focus, and the request is marked (see `session_lock.rs`).
    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: smithay::wayland::xdg_activation::XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if self.is_locked() {
            let id = self
                .registry
                .records()
                .iter()
                .find(|record| record.object_id == surface.id())
                .map(|record| record.id);
            marker!(
                "ACTIVATION REFUSED locked surface={}",
                id.map(|id| id.to_string())
                    .unwrap_or_else(|| "(none)".to_string())
            );
            return;
        }
        let Some((surface_id, target_app_id, window)) = self
            .registry
            .records()
            .iter()
            .find(|record| record.object_id == surface.id())
            .map(|record| (record.id, record.app_id.clone(), record.window.clone()))
        else {
            return;
        };
        // Stage 4: an adopted Chromium surface is never activated
        // except through its Browser window's focus. Activation
        // requests for adopted surfaces that did not come via the
        // Browser window are ignored (the manager track routes its
        // own activate through `is_adopted` the same way).
        if self.is_adopted(surface_id) {
            marker!("ACTIVATION IGNORED adopted surface={surface_id}");
            return;
        }
        // Phase C5: validate the token before acting on it.
        let target_focused = self.keyboard_focus_id == Some(surface_id);
        match crate::window_ops::validate_activation_token(
            token_data.timestamp,
            token_data.app_id.as_deref(),
            token_data.serial.is_some(),
            &target_app_id,
            target_focused,
            std::time::Instant::now(),
        ) {
            Err(error) => {
                marker!("ACTIVATION REFUSED {error} surface={surface_id}");
                return;
            }
            Ok(crate::window_ops::ActivationDecision::MarkUrgent) => {
                self.activation_state().remove_token(&token);
                self.manager_set_urgent(surface_id, true);
                return;
            }
            Ok(crate::window_ops::ActivationDecision::Activate) => {
                self.activation_state().remove_token(&token);
            }
        }
        self.space.raise_element(&window, true);
        self.set_keyboard_focus(Some(&window));
        marker!(
            "ACTIVATION surface={}",
            self.keyboard_focus_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "(none)".to_string())
        );
    }
}

delegate_foreign_toplevel_list!(GenesisState);
delegate_global_dispatch!(GenesisState: [ZwlrForeignToplevelManagerV1: ForeignToplevelManagerGlobalData] => ForeignToplevelManagerState);
delegate_dispatch!(GenesisState: [ZwlrForeignToplevelManagerV1: ()] => ForeignToplevelManagerState);
delegate_dispatch!(GenesisState: [ZwlrForeignToplevelHandleV1: u64] => ForeignToplevelManagerState);
// Phase C1: screencopy (`wlr-screencopy` + `ext-image-copy-capture`
// + the output source manager). The `ext` source's data is the
// target `Output` it was created from.
delegate_global_dispatch!(GenesisState: [ZwlrScreencopyManagerV1: ()] => ScreencopyState);
delegate_dispatch!(GenesisState: [ZwlrScreencopyManagerV1: ()] => ScreencopyState);
delegate_dispatch!(GenesisState: [ZwlrScreencopyFrameV1: u64] => ScreencopyState);
delegate_global_dispatch!(GenesisState: [ExtImageCopyCaptureManagerV1: ()] => ScreencopyState);
delegate_dispatch!(GenesisState: [ExtImageCopyCaptureManagerV1: ()] => ScreencopyState);
delegate_dispatch!(GenesisState: [ExtImageCopyCaptureSessionV1: u64] => ScreencopyState);
delegate_dispatch!(GenesisState: [ExtImageCopyCaptureFrameV1: u64] => ScreencopyState);
delegate_dispatch!(GenesisState: [ExtImageCopyCaptureCursorSessionV1: u64] => ScreencopyState);
delegate_global_dispatch!(GenesisState: [ExtOutputImageCaptureSourceManagerV1: ()] => ScreencopyState);
delegate_dispatch!(GenesisState: [ExtOutputImageCaptureSourceManagerV1: ()] => ScreencopyState);
delegate_dispatch!(GenesisState: [ExtImageCaptureSourceV1: Output] => ScreencopyState);
// Phase C16: remote desktop — the virtual pointer manager. The
// manager's data is `()`; each pointer's data is `()` (looked up
// by resource id).
delegate_global_dispatch!(GenesisState: [ZwlrVirtualPointerManagerV1: ()] => VirtualPointerState);
delegate_dispatch!(GenesisState: [ZwlrVirtualPointerManagerV1: ()] => VirtualPointerState);
delegate_dispatch!(GenesisState: [ZwlrVirtualPointerV1: ()] => VirtualPointerState);
// Phase C2: output management (`wlr-output-management`). The
// head's data is the output name it describes; the mode's data is
// the (output, mode) it advertises; the configuration's data is
// its id; the configuration-head's data is (config id, output).
delegate_global_dispatch!(GenesisState: [ZwlrOutputManagerV1: ()] => OutputManagementState);
delegate_dispatch!(GenesisState: [ZwlrOutputManagerV1: ()] => OutputManagementState);
delegate_dispatch!(GenesisState: [ZwlrOutputHeadV1: String] => OutputManagementState);
delegate_dispatch!(GenesisState: [ZwlrOutputModeV1: ModeKey] => OutputManagementState);
delegate_dispatch!(GenesisState: [ZwlrOutputConfigurationV1: u64] => OutputManagementState);
delegate_dispatch!(GenesisState: [ZwlrOutputConfigurationHeadV1: (u64, String)] => OutputManagementState);
delegate_fractional_scale!(GenesisState);
delegate_pointer_constraints!(GenesisState);
delegate_relative_pointer!(GenesisState);
delegate_keyboard_shortcuts_inhibit!(GenesisState);
delegate_text_input_manager!(GenesisState);
delegate_input_method_manager!(GenesisState);
delegate_virtual_keyboard_manager!(GenesisState);

delegate_compositor!(GenesisState);
delegate_shm!(GenesisState);
delegate_seat!(GenesisState);
delegate_pointer_gestures!(GenesisState);
delegate_output!(GenesisState);
delegate_xdg_shell!(GenesisState);
delegate_xdg_decoration!(GenesisState);
delegate_layer_shell!(GenesisState);
delegate_session_lock!(GenesisState);
delegate_presentation!(GenesisState);
delegate_viewporter!(GenesisState);
delegate_content_type!(GenesisState);
delegate_single_pixel_buffer!(GenesisState);
delegate_xdg_activation!(GenesisState);
delegate_idle_inhibit!(GenesisState);
delegate_idle_notify!(GenesisState);
delegate_cursor_shape!(GenesisState);

// Phase C17: the color protocols dispatch through the vendored `Dispatch2`
// bridge (see `color/dispatch2.rs`) — the forwarding `Dispatch` /
// `GlobalDispatch` impls live in `color/delegates.rs`. The blanket
// `delegate_dispatch2!` macro is NOT used: its blanket impl conflicts
// with Genesis's per-interface `delegate_*` impls (E0119) — unlike the
// fork's anvil, which dispatches everything through `Dispatch2`.

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Rectangle<i32, Logical> {
        // An 800x300 client at (1, 41): the first cascaded window's
        // frame is (0, 0, 802, 342).
        frame_rect_for_client(
            Rectangle::new(Point::from((1, 41)), Size::from((800, 300))),
            DecorationMode::ServerSide,
        )
    }

    #[test]
    fn frame_rect_expands_client_by_insets() {
        let rect = frame();
        assert_eq!(rect.loc, Point::from((0, 0)));
        assert_eq!(rect.size, Size::from((802, 342)));
        assert_eq!(
            frame_size_for_client(Size::from((800, 300)), DecorationMode::ServerSide),
            Size::from((802, 342))
        );
    }

    #[test]
    fn frame_zone_title_bar_edges_corners() {
        let rect = frame();
        let zone = |x: f64, y: f64| {
            frame_zone_for_rect(rect, Point::from((x, y)), DecorationMode::ServerSide)
        };
        // Title bar: the band below the top edge zone.
        assert_eq!(zone(401.0, 20.0), Some(FrameZone::TitleBar));
        assert_eq!(zone(401.0, 8.0), Some(FrameZone::TitleBar));
        assert_eq!(zone(401.0, 40.0), Some(FrameZone::TitleBar));
        // Edges: the outer 8px band.
        assert_eq!(zone(401.0, 4.0), Some(FrameZone::Top));
        assert_eq!(zone(401.0, 338.0), Some(FrameZone::Bottom));
        assert_eq!(zone(4.0, 200.0), Some(FrameZone::Left));
        assert_eq!(zone(798.0, 200.0), Some(FrameZone::Right));
        // Corners win over edges.
        assert_eq!(zone(4.0, 4.0), Some(FrameZone::TopLeft));
        assert_eq!(zone(798.0, 4.0), Some(FrameZone::TopRight));
        assert_eq!(zone(4.0, 338.0), Some(FrameZone::BottomLeft));
        assert_eq!(zone(798.0, 338.0), Some(FrameZone::BottomRight));
    }

    #[test]
    fn frame_zone_button_zone_is_right_end_of_title_bar() {
        let rect = frame();
        let zone = |x: f64, y: f64| {
            frame_zone_for_rect(rect, Point::from((x, y)), DecorationMode::ServerSide)
        };
        // The rightmost 100px of the title-bar band (below the top
        // edge zone, left of the right edge zone).
        assert_eq!(zone(750.0, 20.0), Some(FrameZone::Button));
        assert_eq!(zone(702.0, 20.0), Some(FrameZone::Button));
        assert_eq!(zone(701.0, 20.0), Some(FrameZone::TitleBar));
        // The button zone does not extend below the title bar, nor
        // into the top edge zone (the top edge wins there).
        assert_eq!(zone(750.0, 100.0), Some(FrameZone::Content));
        assert_eq!(zone(750.0, 4.0), Some(FrameZone::Top));
    }

    #[test]
    fn frame_zone_content_and_client_edge_band() {
        let rect = frame();
        let zone = |x: f64, y: f64| {
            frame_zone_for_rect(rect, Point::from((x, y)), DecorationMode::ServerSide)
        };
        // Content: the client area below the title bar.
        assert_eq!(zone(401.0, 200.0), Some(FrameZone::Content));
        assert_eq!(zone(401.0, 41.0), Some(FrameZone::Content));
        // The 8px hit zone extends 7px into the client area on the
        // sides and bottom (the visible ring is only 1px).
        assert_eq!(zone(7.0, 200.0), Some(FrameZone::Left));
        assert_eq!(zone(8.0, 200.0), Some(FrameZone::Content));
        assert_eq!(zone(401.0, 335.0), Some(FrameZone::Bottom));
        assert_eq!(zone(401.0, 333.0), Some(FrameZone::Content));
    }

    #[test]
    fn frame_zone_outside_rect_is_none() {
        let rect = frame();
        let zone = |x: f64, y: f64| {
            frame_zone_for_rect(rect, Point::from((x, y)), DecorationMode::ServerSide)
        };
        assert_eq!(zone(-1.0, 20.0), None);
        assert_eq!(zone(802.0, 20.0), None);
        assert_eq!(zone(401.0, -1.0), None);
        assert_eq!(zone(401.0, 342.0), None);
    }

    #[test]
    fn centered_location_centers_the_frame_in_the_work_area() {
        // Work area below a 32px top bar; an 802x542 frame (800x500
        // client) centers: frame x = (1280-802)/2 = 239, frame
        // y = 32 + (768-542)/2 = 145; client sits at +1/+41.
        let work = Rectangle::new(Point::from((0, 32)), Size::from((1280, 768)));
        let location = centered_location(work, Size::from((802, 542)), DecorationMode::ServerSide);
        assert_eq!(location, Point::from((240, 186)));
    }

    #[test]
    fn centered_location_pins_an_oversized_frame_to_the_origin() {
        let work = Rectangle::new(Point::from((0, 32)), Size::from((1280, 768)));
        let location =
            centered_location(work, Size::from((2000, 1000)), DecorationMode::ServerSide);
        assert_eq!(location, Point::from((1, 73)));
    }

    #[test]
    fn placement_policy_parses_its_names() {
        assert_eq!(
            PlacementPolicy::parse("cascade"),
            Some(PlacementPolicy::Cascade)
        );
        assert_eq!(
            PlacementPolicy::parse("center"),
            Some(PlacementPolicy::Center)
        );
        assert_eq!(PlacementPolicy::parse("tile"), None);
    }

    #[test]
    fn maximized_content_size_is_work_area_minus_insets() {
        // The nested check's output (no exclusive zone, so the work
        // area IS the output): 1280x800 -> 1278x758 content, the
        // frame visible around it.
        assert_eq!(
            maximized_content_size(Size::from((1280, 800)), DecorationMode::ServerSide),
            Size::from((1278, 758))
        );
        // With the shell's 48px exclusive zone the work area is
        // 1280x752 -> 1278x710.
        assert_eq!(
            maximized_content_size(Size::from((1280, 752)), DecorationMode::ServerSide),
            Size::from((1278, 710))
        );
        // The maximized content size is the inverse of the frame
        // size: expanding it by the insets recovers the work area.
        let content = maximized_content_size(Size::from((1280, 800)), DecorationMode::ServerSide);
        assert_eq!(
            frame_size_for_client(content, DecorationMode::ServerSide),
            Size::from((1280, 800))
        );
    }

    #[test]
    fn maximized_content_size_never_goes_below_one() {
        assert_eq!(
            maximized_content_size(Size::from((1, 1)), DecorationMode::ServerSide),
            Size::from((1, 1))
        );
        assert_eq!(
            maximized_content_size(Size::from((0, 0)), DecorationMode::ServerSide),
            Size::from((1, 1))
        );
    }

    #[test]
    fn surface_location_puts_frame_at_origin() {
        // Work-area origin (0, 0): the surface sits at (1, 41) so
        // the frame lands at (0, 0).
        assert_eq!(
            surface_location_for_frame_origin(Point::from((0, 0)), DecorationMode::ServerSide),
            Point::from((1, 41))
        );
        // A 48px exclusive zone: work-area origin (0, 48), surface
        // at (1, 89), frame top at the work-area origin.
        assert_eq!(
            surface_location_for_frame_origin(Point::from((0, 48)), DecorationMode::ServerSide),
            Point::from((1, 89))
        );
        // Round-trip: the frame rect of a client at the computed
        // location starts at the origin.
        let origin = Point::from((0, 0));
        let client_loc = surface_location_for_frame_origin(origin, DecorationMode::ServerSide);
        let rect = frame_rect_for_client(
            Rectangle::new(client_loc, Size::from((1278, 758))),
            DecorationMode::ServerSide,
        );
        assert_eq!(rect.loc, origin);
        assert_eq!(rect.size, Size::from((1280, 800)));
    }

    #[test]
    fn client_side_frame_is_border_only() {
        // The header opt-out: the frame is the client rect expanded
        // by the 1px ring on every side — no 40px title bar. An
        // 800x300 client at (1, 1) frames to (0, 0, 802, 302).
        let rect = frame_rect_for_client(
            Rectangle::new(Point::from((1, 1)), Size::from((800, 300))),
            DecorationMode::ClientSide,
        );
        assert_eq!(rect.loc, Point::from((0, 0)));
        assert_eq!(rect.size, Size::from((802, 302)));
        assert_eq!(
            frame_size_for_client(Size::from((800, 300)), DecorationMode::ClientSide),
            Size::from((802, 302))
        );
        assert_eq!(frame_top_inset(DecorationMode::ClientSide), 1);
        assert_eq!(frame_top_inset(DecorationMode::ServerSide), 41);
    }

    #[test]
    fn client_side_maximized_content_grows_by_the_title_bar() {
        // Maximized client-side content is the work area minus the
        // ring only: exactly the 40px title bar taller than
        // server-side, and the inverse of the client-side frame size.
        let content = maximized_content_size(Size::from((1280, 800)), DecorationMode::ClientSide);
        assert_eq!(content, Size::from((1278, 798)));
        assert_eq!(
            frame_size_for_client(content, DecorationMode::ClientSide),
            Size::from((1280, 800))
        );
        let server = maximized_content_size(Size::from((1280, 800)), DecorationMode::ServerSide);
        assert_eq!(content.h - server.h, FRAME_TITLE_BAR_HEIGHT);
        // The surface sits 1px inside the frame origin, and the
        // round-trip recovers the work area exactly.
        let loc =
            surface_location_for_frame_origin(Point::from((0, 48)), DecorationMode::ClientSide);
        assert_eq!(loc, Point::from((1, 49)));
        let rect = frame_rect_for_client(
            Rectangle::new(loc, Size::from((1278, 798))),
            DecorationMode::ClientSide,
        );
        assert_eq!(rect.loc, Point::from((0, 48)));
        assert_eq!(rect.size, Size::from((1280, 800)));
    }

    #[test]
    fn client_side_zone_has_no_title_bar_or_buttons() {
        // The client's own toolbar takes the clicks: where the
        // server-side title bar / button zone would claim the point
        // (y 8..41, including the rightmost 100px), client-side
        // reports Content. The 8px resize edges/corners still win
        // on every side, top included.
        let rect = frame_rect_for_client(
            Rectangle::new(Point::from((1, 1)), Size::from((800, 300))),
            DecorationMode::ClientSide,
        );
        let zone = |x: f64, y: f64| {
            frame_zone_for_rect(rect, Point::from((x, y)), DecorationMode::ClientSide)
        };
        assert_eq!(zone(401.0, 20.0), Some(FrameZone::Content));
        assert_eq!(zone(401.0, 8.0), Some(FrameZone::Content));
        assert_eq!(zone(750.0, 20.0), Some(FrameZone::Content));
        assert_eq!(zone(750.0, 40.0), Some(FrameZone::Content));
        // Resize zones unchanged.
        assert_eq!(zone(401.0, 4.0), Some(FrameZone::Top));
        assert_eq!(zone(401.0, 298.0), Some(FrameZone::Bottom));
        assert_eq!(zone(4.0, 150.0), Some(FrameZone::Left));
        assert_eq!(zone(798.0, 150.0), Some(FrameZone::Right));
        assert_eq!(zone(4.0, 4.0), Some(FrameZone::TopLeft));
        assert_eq!(zone(798.0, 4.0), Some(FrameZone::TopRight));
        assert_eq!(zone(4.0, 298.0), Some(FrameZone::BottomLeft));
        assert_eq!(zone(798.0, 298.0), Some(FrameZone::BottomRight));
        assert_eq!(zone(-1.0, 20.0), None);
        assert_eq!(zone(401.0, 302.0), None);
    }

    #[test]
    fn client_side_centered_location_uses_border_inset() {
        // An 802x502 client-side frame (800x500 client) centered in
        // the work area below a 32px top bar: frame y =
        // 32 + (768-502)/2 = 165; the client sits at +1/+1.
        let work = Rectangle::new(Point::from((0, 32)), Size::from((1280, 768)));
        let location = centered_location(work, Size::from((802, 502)), DecorationMode::ClientSide);
        assert_eq!(location, Point::from((240, 166)));
    }

    /// A live `GenesisState` for the display state-machine tests:
    /// a real in-process Wayland display (never listened on) + the
    /// 1280x800 primary the checks use — the menu tests' pattern
    /// (see `menu.rs`). The display is returned alongside the
    /// state so it stays alive for the whole test.
    fn test_display() -> (
        smithay::reexports::wayland_server::Display<GenesisState>,
        GenesisState,
    ) {
        let display = smithay::reexports::wayland_server::Display::<GenesisState>::new()
            .expect("wayland display");
        let state = GenesisState::new(display.handle(), Size::from((1280, 800)));
        (display, state)
    }

    /// A second output the way the standalone backend claims one
    /// (see `drm.rs` `claim_output`): 1920x1080, named SEVYN-2.
    fn second_output(
        display: &smithay::reexports::wayland_server::Display<GenesisState>,
    ) -> smithay::output::Output {
        crate::output::create_output_with(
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
        )
    }

    #[test]
    fn set_display_mode_mirror_to_extend_arms_the_pending_flag() {
        let (_display, mut state) = test_display();
        assert_eq!(state.display_mode, DisplayMode::Mirror);
        assert!(!state.display_mode_dirty);
        assert!(state.set_display_mode(DisplayMode::Extend {
            side: DisplaySide::Right
        }));
        assert_eq!(
            state.display_mode,
            DisplayMode::Extend {
                side: DisplaySide::Right
            }
        );
        // The backend applies the change from the flag on its next
        // round (see `drm.rs` `apply_display_mode_change`) — the
        // setter only arms it.
        assert!(state.display_mode_dirty);
        assert!(state.needs_redraw);
    }

    #[test]
    fn set_display_mode_same_mode_is_a_no_op() {
        let (_display, mut state) = test_display();
        // Mirror is already the mode: nothing changes, nothing arms.
        assert!(!state.set_display_mode(DisplayMode::Mirror));
        assert!(!state.display_mode_dirty);
        // Arm extend, then simulate the backend applying it by
        // clearing the flag (the apply owns the clear — see
        // `drm.rs`); re-arming the same mode is again a no-op.
        assert!(state.set_display_mode(DisplayMode::Extend {
            side: DisplaySide::Right
        }));
        state.display_mode_dirty = false;
        assert!(!state.set_display_mode(DisplayMode::Extend {
            side: DisplaySide::Right
        }));
        assert!(!state.display_mode_dirty);
    }

    #[test]
    fn set_display_mode_extend_side_change_is_a_change() {
        let (_display, mut state) = test_display();
        assert!(state.set_display_mode(DisplayMode::Extend {
            side: DisplaySide::Left
        }));
        // Left to right is a different arrangement, so it re-arms.
        state.display_mode_dirty = false;
        assert!(state.set_display_mode(DisplayMode::Extend {
            side: DisplaySide::Right
        }));
        assert!(state.display_mode_dirty);
        // And back to mirror.
        state.display_mode_dirty = false;
        assert!(state.set_display_mode(DisplayMode::Mirror));
        assert_eq!(state.display_mode.side(), None);
        assert!(state.display_mode_dirty);
    }

    #[test]
    fn remember_display_round_trips_and_overwrites() {
        let (_display, mut state) = test_display();
        state.remember_display("HDMI-A-1", DisplaySide::Left, (1920, 1080));
        assert_eq!(
            state.remembered_display("HDMI-A-1"),
            Some(RememberedDisplay {
                side: DisplaySide::Left,
                mode: (1920, 1080),
            })
        );
        // A later record for the same connector replaces the old
        // one — a re-plug restores the latest arrangement, not the
        // first.
        state.remember_display("HDMI-A-1", DisplaySide::Right, (1280, 720));
        assert_eq!(
            state.remembered_display("HDMI-A-1"),
            Some(RememberedDisplay {
                side: DisplaySide::Right,
                mode: (1280, 720),
            })
        );
        // A different connector has its own memory.
        state.remember_display("DP-1", DisplaySide::Right, (3840, 2160));
        assert_eq!(
            state.remembered_display("DP-1"),
            Some(RememberedDisplay {
                side: DisplaySide::Right,
                mode: (3840, 2160),
            })
        );
        assert_eq!(
            state.remembered_display("HDMI-A-1"),
            Some(RememberedDisplay {
                side: DisplaySide::Right,
                mode: (1280, 720),
            })
        );
    }

    #[test]
    fn remembered_display_is_none_for_an_unknown_connector() {
        let (_display, state) = test_display();
        assert_eq!(state.remembered_display("HDMI-A-1"), None);
    }

    #[test]
    fn hotplug_secondary_keeps_the_primary_first() {
        // The P6 proof line, state-side: the shell sizes itself to
        // the internal (primary) display even when HDMI is plugged
        // in — the primary never changes on a hotplug, and the
        // primary-sized fields still describe it.
        let (display, mut state) = test_display();
        assert_eq!(state.outputs[0].name(), "SEVYN-1");
        let second = second_output(&display);
        state.add_output(second, Point::from((0, 0)));
        assert_eq!(state.outputs.len(), 2);
        assert_eq!(state.outputs[0].name(), "SEVYN-1");
        assert_eq!(state.outputs[1].name(), "SEVYN-2");
        assert_eq!(state.output.name(), "SEVYN-1");
        assert_eq!(state.output_size, Size::from((1280, 800)));
    }

    #[test]
    fn remove_output_drops_a_secondary_and_keeps_the_primary() {
        let (display, mut state) = test_display();
        let second = second_output(&display);
        state.add_output(second.clone(), Point::from((1280, 0)));
        assert_eq!(state.outputs.len(), 2);
        assert_eq!(
            state.union_rect(),
            Rectangle::new(Point::from((0, 0)), Size::from((3200, 1080)))
        );
        assert!(state.remove_output(&second));
        assert_eq!(state.outputs.len(), 1);
        assert_eq!(state.outputs[0].name(), "SEVYN-1");
        assert_eq!(
            state.union_rect(),
            Rectangle::new(Point::from((0, 0)), Size::from((1280, 800)))
        );
    }

    #[test]
    fn remove_output_refuses_the_primary_and_an_unknown_output() {
        let (display, mut state) = test_display();
        let primary = state.output.clone();
        assert!(!state.remove_output(&primary));
        assert_eq!(state.outputs.len(), 1);
        // Never registered: nothing to remove.
        let stranger = second_output(&display);
        assert!(!state.remove_output(&stranger));
        assert_eq!(state.outputs.len(), 1);
    }

    #[test]
    fn union_rect_follows_hotplug_and_unplug() {
        let (display, mut state) = test_display();
        assert_eq!(
            state.union_rect(),
            Rectangle::new(Point::from((0, 0)), Size::from((1280, 800)))
        );
        // Extend right: the secondary beside the primary.
        let second = second_output(&display);
        state.add_output(second.clone(), Point::from((1280, 0)));
        assert_eq!(
            state.union_rect(),
            Rectangle::new(Point::from((0, 0)), Size::from((3200, 1080)))
        );
        // Unplug: the union is the primary's rect again.
        assert!(state.remove_output(&second));
        assert_eq!(
            state.union_rect(),
            Rectangle::new(Point::from((0, 0)), Size::from((1280, 800)))
        );
    }
}
