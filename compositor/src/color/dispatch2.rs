//! A simplified `Dispatch` / `GlobalDispatch` for the color protocols.
//!
//! Vendored from the losnoco/smithay fork (`src/wayland/dispatch2.rs`), adapted
//! to Genesis's crate paths (the fork is Smithay-internal; Genesis is a
//! downstream crate on Smithay 0.7.0, so the `wayland_server` types come from
//! `smithay::reexports`). A future version of `wayland-server` will replace
//! `Dispatch` with this shape; until then this is the bridge that lets the
//! ported color modules (`management.rs`, `representation.rs`) keep the fork's
//! `Dispatch2` impls verbatim.
//!
//! Usage: implement `Dispatch2<I, GenesisState>` / `GlobalDispatch2<I, GenesisState>`
//! for the protocol user-data types (as the fork does), then invoke
//! `delegate_dispatch2!(GenesisState)` once in `server.rs` — the macro
//! generates the 0.7.0 `Dispatch` / `GlobalDispatch` impls for every
//! `Dispatch2` / `GlobalDispatch2` implementation.

use smithay::reexports::wayland_server::{
    backend::ClientId, Client, DataInit, DisplayHandle, New, Resource,
};

/// A simplified version of [`wayland_server::Dispatch`](smithay::reexports::wayland_server::Dispatch)
///
/// A future version of `wayland-server` will replace `Dispatch` with this.
pub trait Dispatch2<I: Resource, State> {
    /// Called when a request from a client is processed.
    fn request(
        &self,
        state: &mut State,
        client: &Client,
        resource: &I,
        request: I::Request,
        dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    );

    /// Called when the object this user data is associated with has been destroyed.
    fn destroyed(&self, _state: &mut State, _client: ClientId, _resource: &I) {}
}

/// A simplified version of [`wayland_server::GlobalDispatch`](smithay::reexports::wayland_server::GlobalDispatch)
///
/// A future version of `wayland-server` will replace `GlobalDispatch` with this.
pub trait GlobalDispatch2<I: Resource, State> {
    /// Called when a client has bound this global.
    fn bind(
        &self,
        state: &mut State,
        handle: &DisplayHandle,
        client: &Client,
        resource: New<I>,
        data_init: &mut DataInit<'_, State>,
    );

    /// Checks if the global should be advertised to some client.
    fn can_view(&self, _client: &Client) -> bool {
        true
    }
}
// NOTE (C17): the fork ships a `delegate_dispatch2!` macro that generates one
// blanket `Dispatch` / `GlobalDispatch` impl for every `Dispatch2` /
// `GlobalDispatch2` implementation. Genesis does NOT use it: the blanket impl
// conflicts with the per-interface `delegate_*` impls this crate already has
// (E0119 — the fork's anvil dispatches everything through `Dispatch2`, so it
// never hits this). The forwarding impls for the color interfaces live in
// `color/delegates.rs` instead.
