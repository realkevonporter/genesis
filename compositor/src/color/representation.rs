//! Ported from the losnoco/smithay fork (`src/wayland/color/representation/{mod,dispatch}.rs`)
//! into Genesis's tree (C17), merged into one file. Adaptations for Smithay 0.7.0 are marked
//! `// C17:` below: the fork's Smithay-internal paths become public 0.7.0 paths, and the
//! fork's locally-generated protocol bindings (from `protocols/color-representation-v1.xml`)
//! are kept (the copy in wayland-protocols 0.32.13 is an older draft). The protocol logic
//! is unchanged.
//!
//! Clients use this protocol to describe how a buffer's YCbCr pixels convert to RGB
//! (alpha mode, H.273 coefficients, chroma location). It does not define colorimetry —
//! that is the color-management protocol's job; use both together when needed.

mod protocol {
    //! The current color-representation bindings, generated from the vendored XML
    //! (`protocols/color-representation-v1.xml`) — the copy in wayland-protocols
    //! 0.32.13 is an older draft (manager `get_surface` / `supported_*` events /
    //! `surface_exists`) than the fork's (`create` / `coefficients` /
    //! `already_constructed`). Kept verbatim from the fork; `wayland_server` +
    //! `wayland_backend` are direct deps of this crate (see Cargo.toml).
    // Re-export only the actual code, and then only use this re-export
    // The `generated` module below is just some boilerplate to properly isolate stuff
    // and avoid exposing internal details.
    //
    // You can use all the types from my_protocol as if they went from `wayland_client::protocol`.
    pub use generated::{wp_color_representation_manager_v1, wp_color_representation_v1};

    #[allow(non_upper_case_globals, non_snake_case, non_camel_case_types)]
    mod generated {
        use wayland_server::{self, protocol::*};

        pub mod __interfaces {
            use wayland_backend;
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocols/color-representation-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("protocols/color-representation-v1.xml");
    }
}

pub use self::protocol::*;
// C17: re-exported so `pipeline.rs` can read the surface's alpha mode.
pub use self::wp_color_representation_v1::AlphaMode;
use smithay::reexports::wayland_server::{
    protocol::wl_surface::WlSurface, Dispatch, DisplayHandle, GlobalDispatch, Weak,
}; // C17: public 0.7.0 path

use smithay::wayland::compositor::{self, Cacheable}; // C17: public 0.7.0 path

use std::sync::Mutex;

#[derive(Debug)]
pub struct ColorRepresentationState {
    coefficients: Vec<u32>,
    chroma_locations: Vec<u32>,
    known_instances: Vec<wp_color_representation_manager_v1::WpColorRepresentationManagerV1>,
}

pub trait ColorRepresentationHandler {
    fn color_representation_state(&mut self) -> &mut ColorRepresentationState;
}

#[derive(Debug, Clone, Copy, Default)]
struct ColorRepresentationSurfaceCachedState {
    coefficient: Option<u32>,
    chroma_location: Option<u32>,
    alpha_mode: Option<AlphaMode>,
}

// C17: the fork implements `Cacheable` for `Option<ColorRepresentationSurfaceCachedState>`.
// That is legal inside Smithay (Cacheable is local there) but an orphan-rule violation
// in Genesis (Cacheable is foreign, Option is foreign). The local newtype below carries
// the same Option and the same commit/merge semantics.
#[derive(Debug, Clone, Copy, Default)]
struct ColorRepresentationCachedState(Option<ColorRepresentationSurfaceCachedState>);

impl Cacheable for ColorRepresentationCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        // Match through `&mut` (like the fork's `Option` impl) so the arms
        // mutate the pending state in place instead of a copy.
        match (self.0, &mut into.0) {
            (Some(this), Some(into)) => {
                into.coefficient = this.coefficient.or_else(|| into.coefficient.take());
                into.chroma_location = this.chroma_location.or_else(|| into.chroma_location.take());
                into.alpha_mode = this.alpha_mode.or_else(|| into.alpha_mode.take());
            }
            (this, into) => {
                *into = this;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColorRepresentation {
    pub alpha_mode: AlphaMode,
    pub coefficient: Option<u32>,
    pub chroma_location: Option<u32>,
}

pub fn get_color_representation(surface: &WlSurface) -> ColorRepresentation {
    compositor::with_states(surface, |states| {
        states
            .cached_state
            .get::<ColorRepresentationCachedState>()
            .current()
            .0
            .as_ref()
            .map(|state| ColorRepresentation {
                coefficient: state.coefficient,
                chroma_location: state.chroma_location,
                alpha_mode: state
                    .alpha_mode
                    .unwrap_or(AlphaMode::PremultipliedElectrical),
            })
            .unwrap_or_else(|| ColorRepresentation {
                alpha_mode: AlphaMode::PremultipliedElectrical,
                coefficient: None,
                chroma_location: None,
            })
    })
}

#[derive(Debug)]
struct ColorRepresentationSurfaceData {
    instance: Mutex<Option<wp_color_representation_v1::WpColorRepresentationV1>>,
}

impl ColorRepresentationSurfaceData {
    fn new() -> Self {
        Self {
            instance: Mutex::new(None),
        }
    }

    fn is_resource_attached(&self) -> bool {
        self.instance.lock().unwrap().is_some()
    }
}

impl ColorRepresentationState {
    pub fn new<D>(
        dh: &DisplayHandle,
        coefficients: impl Iterator<Item = u32>,
        chroma_locations: impl Iterator<Item = u32>,
    ) -> ColorRepresentationState
    where
        D: GlobalDispatch<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, ()>
            + Dispatch<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, ()>
            + Dispatch<wp_color_representation_v1::WpColorRepresentationV1, Weak<WlSurface>>
            + ColorRepresentationHandler
            + 'static,
    {
        dh.create_global::<D, wp_color_representation_manager_v1::WpColorRepresentationManagerV1, ()>(1, ());
        ColorRepresentationState {
            coefficients: coefficients.collect(),
            chroma_locations: chroma_locations.collect(),
            known_instances: Vec::new(),
        }
    }
}

// C17: merged into representation.rs; the imports above are the module's own scope.
// The `super::` names are the local types; `compositor`, `Dispatch`, `DisplayHandle`,
// `Weak` and `WlSurface` are already imported above, so only the new names are added.
use crate::color::dispatch2::{Dispatch2, GlobalDispatch2}; // C17: vendored in color/dispatch2.rs
use smithay::reexports::wayland_server::{Client, DataInit, New, Resource}; // C17: public 0.7.0 path

impl<D> GlobalDispatch2<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, D>
    for ()
where
    D: Dispatch<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, ()>
        + ColorRepresentationHandler
        + 'static,
{
    fn bind(
        &self,
        state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<wp_color_representation_manager_v1::WpColorRepresentationManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let state = state.color_representation_state();
        let instance = data_init.init(resource, ());

        for code_point in &state.coefficients {
            instance.coefficients(*code_point);
        }
        for code_point in &state.chroma_locations {
            instance.chroma_location(*code_point);
        }

        state.known_instances.push(instance);
    }
}

impl<D> Dispatch2<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, D> for ()
where
    D: Dispatch<wp_color_representation_v1::WpColorRepresentationV1, Weak<WlSurface>>
        + ColorRepresentationHandler
        + 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        resource: &wp_color_representation_manager_v1::WpColorRepresentationManagerV1,
        request: wp_color_representation_manager_v1::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        if let wp_color_representation_manager_v1::Request::Create {
            color_representation,
            surface,
        } = request
        {
            compositor::with_states(&surface, |states| {
                let data = states
                    .data_map
                    .get_or_insert_threadsafe(ColorRepresentationSurfaceData::new);

                if data.is_resource_attached() {
                    resource.post_error(
                        wp_color_representation_manager_v1::Error::AlreadyConstructed,
                        "Surface already has ColorRepresentation attached",
                    );
                    return;
                }

                // TODO: add pre_commit_hook to verify chroma_location / coefficient are valid for buffer pixel format

                let instance = data_init.init(color_representation, surface.downgrade());
                *data.instance.lock().unwrap() = Some(instance);
            });
        }
    }

    fn destroyed(
        &self,
        state: &mut D,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &wp_color_representation_manager_v1::WpColorRepresentationManagerV1,
    ) {
        let state = state.color_representation_state();
        state.known_instances.retain(|i| i != resource);
    }
}

impl<D> Dispatch2<wp_color_representation_v1::WpColorRepresentationV1, D> for Weak<WlSurface>
where
    D: ColorRepresentationHandler + 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &wp_color_representation_v1::WpColorRepresentationV1,
        request: wp_color_representation_v1::Request,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_representation_v1::Request::SetAlphaMode { alpha_mode } => {
                let smithay::reexports::wayland_server::WEnum::Value(alpha_mode) = alpha_mode
                else {
                    resource.post_error(
                        wp_color_representation_v1::Error::InvalidAlphaMode,
                        "Unknown alpha mode",
                    );
                    return;
                };

                let Ok(surface) = self.upgrade() else {
                    return;
                };

                compositor::with_states(&surface, |states| {
                    let mut guard = states.cached_state.get::<ColorRepresentationCachedState>();
                    let representation = guard.pending();
                    if representation.0.is_none() {
                        representation.0 = Some(ColorRepresentationSurfaceCachedState::default());
                    }

                    representation.0.as_mut().unwrap().alpha_mode = Some(alpha_mode);
                });
            }
            wp_color_representation_v1::Request::SetChromaLocation { code_point } => {
                let state = state.color_representation_state();
                if !state.chroma_locations.contains(&code_point) {
                    resource.post_error(
                        wp_color_representation_v1::Error::UnsupportedChromaLocation,
                        "client send chroma location not advertised",
                    );
                    return;
                }

                let Ok(surface) = self.upgrade() else {
                    return;
                };

                compositor::with_states(&surface, |states| {
                    let mut guard = states.cached_state.get::<ColorRepresentationCachedState>();
                    let representation = guard.pending();
                    if representation.0.is_none() {
                        representation.0 = Some(ColorRepresentationSurfaceCachedState::default());
                    }

                    representation.0.as_mut().unwrap().chroma_location = Some(code_point);
                });
            }
            wp_color_representation_v1::Request::SetCoefficients { code_point } => {
                let state = state.color_representation_state();
                if !state.coefficients.contains(&code_point) {
                    resource.post_error(
                        wp_color_representation_v1::Error::UnsupportedCoefficients,
                        "client send coefficient not advertised",
                    );
                    return;
                }

                let Ok(surface) = self.upgrade() else {
                    return;
                };

                compositor::with_states(&surface, |states| {
                    let mut guard = states.cached_state.get::<ColorRepresentationCachedState>();
                    let representation = guard.pending();
                    if representation.0.is_none() {
                        representation.0 = Some(ColorRepresentationSurfaceCachedState::default());
                    }

                    representation.0.as_mut().unwrap().coefficient = Some(code_point);
                });
            }
            _ => {}
        }
    }

    fn destroyed(
        &self,
        _state: &mut D,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &wp_color_representation_v1::WpColorRepresentationV1,
    ) {
        let Ok(surface) = self.upgrade() else {
            return;
        };

        compositor::with_states(&surface, |states| {
            if let Some(data) = states.data_map.get::<ColorRepresentationSurfaceData>() {
                data.instance.lock().unwrap().take();
            }

            states
                .cached_state
                .get::<ColorRepresentationCachedState>()
                .pending()
                .0 = None;
        });
    }
}
