//! Forwarding `Dispatch` / `GlobalDispatch` impls for the color protocols (C17).
//!
//! The ported color modules (`management.rs`, `representation.rs`) implement the
//! fork's `Dispatch2` / `GlobalDispatch2` traits (see `dispatch2.rs`) for their
//! protocol objects. Smithay 0.7.0 only knows the regular `Dispatch` /
//! `GlobalDispatch`, so each color interface needs a forwarding impl that
//! calls through to the `Dispatch2` implementation on its user data.
//!
//! Why not the fork's `delegate_dispatch2!` macro (a single blanket impl for
//! every `Dispatch2` implementation)? Its blanket `Dispatch<I, UserData>`
//! impl conflicts with the per-interface `delegate_*` impls this crate
//! already has (E0119 — the fork's anvil dispatches *everything* through
//! `Dispatch2`, so it never hits this). These per-interface impls are the
//! same forwarding, spelled out once per color interface.

use std::sync::Mutex;

use smithay::reexports::wayland_server::{
    backend::ClientId,
    protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
};
use wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::WpColorManagementOutputV1,
    wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::WpColorManagerV1,
    wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1,
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_info_v1::WpImageDescriptionInfoV1,
    wp_image_description_v1::WpImageDescriptionV1,
};

use crate::color::{
    dispatch2::{Dispatch2, GlobalDispatch2},
    management::{
        ColorManagementGlobalData, IccCreatorState, ImageDescriptionBuilder, ImageDescriptionData,
    },
    representation::{
        wp_color_representation_manager_v1::WpColorRepresentationManagerV1,
        wp_color_representation_v1::WpColorRepresentationV1,
    },
};
use crate::server::GenesisState;

/// Forward `Dispatch<I, U>` for one color interface to the `Dispatch2`
/// implementation on its user data.
macro_rules! forward_dispatch {
    ($iface:ty, $data:ty) => {
        impl Dispatch<$iface, $data> for GenesisState {
            fn request(
                state: &mut Self,
                client: &Client,
                resource: &$iface,
                request: <$iface as Resource>::Request,
                data: &$data,
                dhandle: &DisplayHandle,
                data_init: &mut DataInit<'_, Self>,
            ) {
                data.request(state, client, resource, request, dhandle, data_init);
            }

            fn destroyed(state: &mut Self, client: ClientId, resource: &$iface, data: &$data) {
                data.destroyed(state, client, resource);
            }
        }
    };
}

/// Forward `GlobalDispatch<I, U>` for one color global to the
/// `GlobalDispatch2` implementation on its global data.
macro_rules! forward_global_dispatch {
    ($iface:ty, $data:ty) => {
        impl GlobalDispatch<$iface, $data> for GenesisState {
            fn bind(
                state: &mut Self,
                dhandle: &DisplayHandle,
                client: &Client,
                resource: New<$iface>,
                data: &$data,
                data_init: &mut DataInit<'_, Self>,
            ) {
                data.bind(state, dhandle, client, resource, data_init);
            }

            fn can_view(client: Client, data: &$data) -> bool {
                // Fully qualified: `can_view` lives on `GlobalDispatch2<I, State>`
                // and the interface/state must be named for it to resolve.
                <$data as GlobalDispatch2<$iface, Self>>::can_view(data, &client)
            }
        }
    };
}

forward_global_dispatch!(WpColorManagerV1, ColorManagementGlobalData);
forward_dispatch!(WpColorManagerV1, ());
forward_dispatch!(WpColorManagementSurfaceV1, Weak<WlSurface>);
forward_dispatch!(WpColorManagementSurfaceFeedbackV1, Weak<WlSurface>);
forward_dispatch!(WpColorManagementOutputV1, WlOutput);
forward_dispatch!(
    WpImageDescriptionCreatorParamsV1,
    Mutex<ImageDescriptionBuilder>
);
forward_dispatch!(WpImageDescriptionCreatorIccV1, Mutex<IccCreatorState>);
forward_dispatch!(WpImageDescriptionV1, ImageDescriptionData);
forward_dispatch!(WpImageDescriptionInfoV1, ());

forward_global_dispatch!(WpColorRepresentationManagerV1, ());
forward_dispatch!(WpColorRepresentationManagerV1, ());
forward_dispatch!(WpColorRepresentationV1, Weak<WlSurface>);
