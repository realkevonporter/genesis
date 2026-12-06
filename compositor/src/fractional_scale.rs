// SPDX-License-Identifier: GPL-3.0-or-later
//! Fractional scaling (Phase C3): `wp-fractional-scale-v1`.
//!
//! A client that wants to render crisply at a fractional output
//! scale (1.25, 1.5, 1.75) binds the `wp_fractional_scale_manager_v1`
//! global and asks for a fractional-scale object for a surface; the
//! compositor sends `preferred_scale` (the scale × 120) for that
//! surface, and the client renders its buffer at
//! `ceil(preferred_scale)` and sets `wl_surface.set_buffer_scale`
//! to that ceiling — the compositor downsamples the buffer to the
//! fractional factor, so text and vector content stay crisp instead
//! of the blurry upscale an integer-only compositor forces.
//!
//! Smithay 0.7 ships the protocol (`FractionalScaleManagerState`,
//! `FractionalScaleHandler`, `delegate_fractional_scale!`), so
//! Genesis does not implement the wire protocol itself — this
//! module is the Genesis wiring around it: the state owned by
//! `GenesisState`, the handler that records a surface when it gets
//! an object, and the per-loop sync that keeps every surface's
//! preferred scale at its output's current fractional scale.
//!
//! ## Where the preferred scale comes from
//!
//! The per-output fractional scale lives in the runtime record
//! (`GenesisState::output_runtime`, see `display.rs`): the
//! `wlr-output-management` `set_scale` (C2) stores the factor as
//! given, and `--scale` at startup. The wl-output scale event
//! advertises the ceiling of that factor (Smithay's
//! `Scale::integer_scale`); the fractional-scale object advertises
//! the fraction itself.
//!
//! ## When a surface's preferred scale is (re-)sent
//!
//! `set_preferred_scale` sends the event only when the value
//! changes, so re-setting it every loop is cheap. Two paths set
//! it:
//!
//! * `new_fractional_scale` — the client just created the object
//!   for a surface: resolve the surface's output now (a mapped
//!   toplevel, a layer surface, or a popup through its root
//!   surface) and send the scale at once when it is known. A
//!   surface that is not mapped yet gets nothing here.
//! * `sync_preferred_scales` — called every loop iteration from
//!   `reconcile_surfaces` (the same hook as the C1 cursor sync):
//!   every surface that ever got an object is re-resolved to its
//!   current output and re-set. That covers the cases the handler
//!   cannot see: a surface mapped after it got its object, a
//!   window moved to an output with a different scale, and an
//!   output whose scale changed under a mapped surface. Dead
//!   surfaces (the client went away) are pruned from the list.
//!
//! A surface with no output yet (created but never mapped) keeps
//! no preferred scale until the sync sees it mapped — the object
//! then gets the scale on the next loop, within milliseconds of
//! the map. The protocol's `preferred_scale` is only ever sent
//! for a surface the compositor has placed on an output, so a
//! client never renders at a scale for an output it is not on.
//!
//! ## What this does NOT do
//!
//! The rendering itself needs no new code: the render path reads
//! the output's fractional scale from the wl output
//! (`Scale::Fractional`, see `display::scale_for_output`) and
//! Smithay scales the scene — space elements, frames, menus, and
//! the cursor — to it. Compositor-drawn buffers (frames, shadows,
//! menus) are rasterized at the ceiling of the fractional scale
//! (see `display::raster_scale`) and downsampled, the same shape
//! as a client's buffer. The real pixel proof — a fractional
//! scale rendering crisply on a real display, no blurry upscale,
//! no misplaced cursor — needs real hardware: the GF65 plus a
//! real display, owed after merge (see the fractional-scale
//! check's header for what CI proves instead).

use smithay::{
    desktop::{layer_map_for_output, WindowSurfaceType},
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource, Weak},
    wayland::{
        compositor::with_states,
        fractional_scale::{
            with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState,
        },
        seat::WaylandFocus,
    },
};

use crate::server::GenesisState;

/// The fractional-scale state, owned by `GenesisState`.
pub struct FractionalScaleState {
    /// The Smithay manager state (retained so the global stays
    /// advertised).
    #[allow(dead_code)]
    manager_state: FractionalScaleManagerState,
    /// Surfaces that bound a fractional-scale object, as weak
    /// references — pruned in the sync when the client went away.
    /// Tracked so the per-loop sync can re-resolve every surface
    /// whose preferred scale may have moved, including surfaces
    /// that got their object before they were mapped.
    surfaces: Vec<Weak<WlSurface>>,
}

impl FractionalScaleState {
    /// Advertise the manager global on the display.
    pub fn new(dh: &smithay::reexports::wayland_server::DisplayHandle) -> Self {
        Self {
            manager_state: FractionalScaleManagerState::new::<GenesisState>(dh),
            surfaces: Vec::new(),
        }
    }
}

/// The output a surface is on, if it is placed on one: a mapped
/// toplevel window's first output (the space's
/// `outputs_for_element` — a window straddling outputs takes the
/// first, the output it is primarily on), a layer surface's
/// output, or a popup's root surface's output. `None` for a
/// surface that is not placed anywhere yet (created but never
/// mapped) — the caller leaves its preferred scale unset and the
/// per-loop sync fills it in once it maps.
/// The output a surface is on (C18: also used by `input.rs` to
/// attribute keyboard activity to the focused surface's output).
pub(crate) fn output_for_surface(
    state: &GenesisState,
    surface: &WlSurface,
) -> Option<smithay::output::Output> {
    // A mapped toplevel window in the space.
    for window in state.space.elements() {
        let Some(window_surface) = window.wl_surface() else {
            continue;
        };
        if window_surface.id() == surface.id() {
            return state
                .space
                .outputs_for_element(window)
                .into_iter()
                .next()
                .or_else(|| state.outputs.first().cloned());
        }
    }
    // A layer surface (the Shell's top bar / dock, the lock
    // surface): its output is the layer map's.
    for output in &state.outputs {
        if layer_map_for_output(output)
            .layer_for_surface(surface, WindowSurfaceType::ALL)
            .is_some()
        {
            return Some(output.clone());
        }
    }
    // A popup: resolve through its root toplevel surface.
    if let Some(popup) = state.popup_manager.find_popup(surface) {
        if let Ok(root) = smithay::desktop::find_popup_root_surface(&popup) {
            if root.id() != surface.id() {
                return output_for_surface(state, &root);
            }
        }
    }
    None
}

/// Set one surface's preferred scale from its output, when it is
/// placed on one. A no-op (no event, no stored value) when the
/// surface has no output yet. `set_preferred_scale` sends the
/// event only when the value changes, so calling this every loop
/// is cheap.
fn set_preferred_scale(state: &GenesisState, surface: &WlSurface) {
    let Some(output) = output_for_surface(state, surface) else {
        return;
    };
    let scale = state.output_scale_for(&output);
    with_states(surface, |states| {
        with_fractional_scale(states, |fractional_scale| {
            fractional_scale.set_preferred_scale(scale);
        });
    });
}

impl FractionalScaleState {
    /// Re-resolve every tracked surface's preferred scale from
    /// its current output. Called every loop iteration from
    /// `reconcile_surfaces` (see `server.rs`): a surface mapped
    /// after it got its object, a window moved to another output,
    /// and an output whose scale changed are all picked up here.
    /// Dead surfaces are pruned.
    pub fn sync_preferred_scales(state: &mut GenesisState) {
        let mut live: Vec<Weak<WlSurface>> = Vec::new();
        let surfaces = std::mem::take(&mut state.fractional_scale_state.surfaces);
        for weak in surfaces {
            let Some(surface) = weak.upgrade().ok() else {
                continue;
            };
            set_preferred_scale(state, &surface);
            live.push(weak);
        }
        state.fractional_scale_state.surfaces = live;
    }
}

impl FractionalScaleHandler for GenesisState {
    /// A client created a fractional-scale object for a surface:
    /// track the surface for the per-loop sync, and send its
    /// preferred scale at once when the surface is already placed
    /// on an output (a mapped toplevel, a layer surface, or a
    /// popup). An unmapped surface gets nothing here — the sync
    /// fills it in once it maps. Smithay already sends a
    /// pre-filled preferred scale when the object is created (see
    /// its `GetFractionalScale` handler), so a surface the sync
    /// already set needs nothing more from this handler.
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        self.fractional_scale_state
            .surfaces
            .push(surface.downgrade());
        set_preferred_scale(self, &surface);
    }
}
