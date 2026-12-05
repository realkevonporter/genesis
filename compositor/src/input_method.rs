// SPDX-License-Identifier: GPL-3.0-or-later
//! Input method + virtual keyboard + on-screen keyboard (Phase C12).
//!
//! The compositor advertises three protocols (Smithay 0.7 ships all
//! three — the manager states, the delegates, and the routing
//! between them) and adds the compositor-side policy on top:
//!
//! * `zwp_text_input_v3` — the app side: a focused text field
//!   enables text input and Smithay routes `enter` / `leave` to it
//!   from keyboard focus (`KeyboardTarget for WlSurface` — Genesis
//!   adds no focus routing of its own; see the note below
//!   [`InputMethodState`]).
//! * `zwp_input_method_v2` — the IME side (the Shell's OSK, in a
//!   later SevynOS piece): the compositor activates it when the
//!   app enables, forwards its `commit_string` / preedit / delete
//!   to the active text input (Smithay-internal), and positions +
//!   renders its popup surface at the text field
//!   ([`InputMethodHandler::parent_geometry`],
//!   [`ime_popup_elements`]).
//! * `zwp_virtual_keyboard_manager_v1` — the OSK's key path: a
//!   virtual-keyboard client sends key events that Smithay injects
//!   into the seat's keyboard focus, so the OSK types into the
//!   focused app without ever taking keyboard focus itself.
//!
//! The OSK summon is a bridge state machine (`osk-show` /
//! `osk-hide` / `osk-state`, see `runtime_bridge.rs`): the
//! compositor records whether the OSK has been summoned and
//! markers it. Focusing a text field never summons — the visible
//! keyboard is a Shell layer surface, and the compositor cannot
//! (and does not try to) control when the Shell maps it. The
//! text-input channel is deliberately NOT gated on summon:
//! Smithay's text-input dispatch keys IME activation off
//! `TextInputHandle::focus()`, so withholding focus would make an
//! app that enables on its own text-field focus silently lose its
//! enable and never re-enable after summon — real IME interop
//! (Chromium, GTK, Qt) would break for a decision whose visible
//! half the compositor cannot gate anyway. The honest split is:
//! Genesis routes the channel, the Shell decides when the
//! keyboard appears, and the bridge op is the shared record both
//! sides can observe in the log.
//!
//! The OSK surface policy (Kevon's decisions 5 + 6 — compact
//! floating, overlays on top) is layer-shell behaviour already in
//! the tree: the OSK is an Overlay layer surface with
//! `exclusive_zone` 0 (so the work area never shrinks — a
//! maximized window keeps its geometry) and
//! `keyboard_interactivity` none (so taps reach it via pointer
//! focus while keyboard focus stays on the text field — see
//! `input.rs`, the layer that never wants keys). The check proves
//! those rules for the OSK namespace rather than adding new code.

use smithay::{
    backend::renderer::{
        element::{surface::WaylandSurfaceRenderElement, Kind},
        ImportAll, Renderer,
    },
    desktop::{layer_map_for_output, WindowSurfaceType},
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Physical, Point, Rectangle},
    wayland::{
        input_method::{InputMethodHandler, PopupSurface},
        seat::WaylandFocus,
    },
};

use crate::{marker, server::GenesisState};

/// The IME / OSK state on the compositor: whether the OSK has been
/// summoned (bridge `osk-show` / `osk-hide`) and the live IME popup
/// surface, if the IME requested one.
#[derive(Debug, Default)]
pub struct ImeState {
    /// The OSK was summoned (bridge `osk-show`) and not yet
    /// dismissed (`osk-hide`). The compositor never sets this on
    /// its own — focusing a text field leaves it false.
    pub osk_summoned: bool,
    /// The IME's popup surface (candidate / preedit window), if
    /// one is live. Set by `InputMethodHandler::new_popup`, cleared
    /// by `dismiss_popup`.
    pub popup: Option<PopupSurface>,
}

impl ImeState {
    /// Summon the OSK (bridge `osk-show`). Idempotent — a second
    /// summon while already summoned is still ok.
    pub fn show_osk(&mut self, field: Option<String>) {
        self.osk_summoned = true;
        marker!(
            "OSK SHOWN field={}",
            field.unwrap_or_else(|| "(none)".to_string())
        );
    }

    /// Dismiss the OSK (bridge `osk-hide`). Idempotent.
    pub fn hide_osk(&mut self) {
        self.osk_summoned = false;
        marker!("OSK HIDDEN");
    }
}

// NOTE — there is deliberately no text-input focus routing here.
// Smithay already does the whole dance inside `KeyboardTarget for
// WlSurface` (`wayland/seat/keyboard.rs`), and it runs BEFORE
// `SeatHandler::focus_changed`: on focus gain it deactivates the
// IME, sets the text-input focus to the surface, and sends `enter`
// (but only when an IME instance is bound); on focus loss it
// deactivates the IME, sends `leave`, and clears the focus. A
// second routing here would duplicate it — and worse, by the time
// `focus_changed` runs `text_input.focus()` is already the NEW
// surface, so a re-route would log a bogus leave for it and send
// the client a spurious leave/disable cycle (found by the C12
// check's manual run: the spurious cycle's `done` burned the IME's
// one commit while the text input was inactive). Genesis owns only
// the globals, the popup positioning, and the OSK summon state;
// focus routing is Smithay's.

/// The label a marker uses for a surface: the registry id, a layer
/// namespace, the lock surface, or `(none)`.
fn surface_label(state: &GenesisState, surface: &WlSurface) -> String {
    state
        .registry
        .by_object_id(&surface.id())
        .map(|record| record.id.to_string())
        .or_else(|| {
            state
                .layer_namespace_for_surface(surface)
                .map(|namespace| format!("layer={namespace}"))
        })
        .or_else(|| state.is_lock_surface(surface).then_some("lock".to_string()))
        .unwrap_or_else(|| "(none)".to_string())
}

impl GenesisState {
    /// The global rect of the surface the IME popup hangs off: a
    /// toplevel's root surface maps to its content origin
    /// (`space.element_location` IS the client origin — the same
    /// mapping `render::popup_elements` uses for xdg popups); an
    /// adopted Chromium surface maps to its adopted rect; a layer
    /// surface maps to its arranged geometry. A subsurface of a
    /// toplevel is not resolved (text fields are toplevel surfaces
    /// in SevynOS apps) — `None` falls back to the origin rect.
    pub fn ime_parent_rect(&self, parent: &WlSurface) -> Option<Rectangle<i32, Logical>> {
        for window in self.space.elements() {
            let Some(root) = window.wl_surface() else {
                continue;
            };
            if root.id() != parent.id() {
                continue;
            }
            if let Some(adoption) = self.adoption_for_chromium_window(window) {
                return self.adopted_global_rect(&adoption);
            }
            let location = self.space.element_location(window)?;
            return Some(Rectangle::new(location, window.geometry().size));
        }
        let layer_map = layer_map_for_output(&self.output);
        layer_map
            .layer_for_surface(parent, WindowSurfaceType::ALL)
            .and_then(|layer| layer_map.layer_geometry(layer))
    }
}

impl InputMethodHandler for GenesisState {
    /// The IME requested a popup surface: track it (rendered by
    /// [`ime_popup_elements`]) and marker it with its parent. The
    /// text-input rectangle the field set BEFORE the popup existed
    /// was stored by Smithay but never delivered (its
    /// `set_text_input_rectangle` only sends the event when a popup
    /// already exists), so the new popup gets the stored rect here
    /// — otherwise the IME never learns where the text is. A
    /// never-set rect is the zero default and is not sent.
    fn new_popup(&mut self, mut surface: PopupSurface) {
        let parent = surface
            .get_parent()
            .map(|parent| surface_label(self, &parent.surface))
            .unwrap_or_else(|| "(none)".to_string());
        marker!("IME POPUP new parent={parent}");
        let rect = surface.text_input_rectangle();
        if rect != Rectangle::default() {
            surface.set_text_input_rectangle(rect.loc.x, rect.loc.y, rect.size.w, rect.size.h);
            marker!(
                "IME POPUP RECT x={} y={} w={} h={}",
                rect.loc.x,
                rect.loc.y,
                rect.size.w,
                rect.size.h
            );
        }
        self.ime.popup = Some(surface);
        self.needs_redraw = true;
    }

    /// The IME dismissed its popup surface: drop the tracking so
    /// it stops rendering.
    fn dismiss_popup(&mut self, surface: PopupSurface) {
        if self
            .ime
            .popup
            .as_ref()
            .is_some_and(|tracked| tracked == &surface)
        {
            self.ime.popup = None;
        }
        marker!("IME POPUP dismissed");
        self.needs_redraw = true;
    }

    /// The popup moved (the app committed a new cursor rectangle):
    /// the position is read live from the popup at render time, so
    /// this only markers + redraws.
    fn popup_repositioned(&mut self, _surface: PopupSurface) {
        marker!("IME POPUP repositioned");
        self.needs_redraw = true;
    }

    /// The parent surface's global rect, so the popup lands at the
    /// text field: the popup's own `location()` is the cursor
    /// rectangle's origin relative to the parent surface, and
    /// [`ime_popup_elements`] adds the two.
    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.ime_parent_rect(parent).unwrap_or_default()
    }
}

/// The IME popup's render elements, if one is live: its surface
/// tree at the absolute popup origin (the parent's global origin +
/// the cursor rectangle's origin, which Smithay keeps in the
/// popup's `location()`), translated into the output's local space
/// and skipped when it does not overlap the output (P3). Follows
/// `render::popup_elements` (same list, same suppression rules):
/// no popup while locked, none while the overview is open. The
/// Pixman fallback never calls this (GLES-only, like the menu /
/// switcher / overview / snap preview / drag overlays).
pub fn ime_popup_elements<R: Renderer + ImportAll>(
    state: &GenesisState,
    renderer: &mut R,
    scale: f64,
    output: &smithay::output::Output,
) -> Vec<WaylandSurfaceRenderElement<R>>
where
    R::TextureId: Clone + 'static,
{
    if state.is_locked() || state.overview.is_some() {
        return Vec::new();
    }
    let Some(popup) = &state.ime.popup else {
        return Vec::new();
    };
    if !popup.alive() {
        return Vec::new();
    }
    let Some(parent) = popup.get_parent() else {
        return Vec::new();
    };
    let output_geo = state
        .space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), state.output_size));
    // The popup's absolute origin: the parent's CURRENT global
    // origin + the cursor rect's origin (relative to the parent
    // surface). The parent rect is recomputed live every frame —
    // the snapshot Smithay took at popup creation goes stale the
    // moment the parent window moves, and the popup must follow
    // it (a move after creation left the popup at the old origin
    // in the C12 check's first run).
    let parent_origin = state
        .ime_parent_rect(&parent.surface)
        .map(|rect| rect.loc)
        .unwrap_or(parent.location.loc);
    let origin = parent_origin + popup.location();
    let local = origin - output_geo.loc;
    let local_area = Rectangle::new(Point::from((0, 0)), output_geo.size);
    // A popup just off the edge still renders (clipped), exactly
    // like the drag icon's margin — skip only when it is entirely
    // off-output.
    const MARGIN: i32 = 256;
    if local.x < -MARGIN
        || local.x > local_area.size.w + MARGIN
        || local.y < -MARGIN
        || local.y > local_area.size.h + MARGIN
    {
        return Vec::new();
    }
    let location = Point::<i32, Physical>::from((
        (local.x as f64 * scale) as i32,
        (local.y as f64 * scale) as i32,
    ));
    smithay::backend::renderer::element::surface::render_elements_from_surface_tree(
        renderer,
        popup.wl_surface(),
        location,
        scale,
        1.0,
        Kind::Unspecified,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osk_show_hide_is_idempotent() {
        let mut ime = ImeState::default();
        assert!(!ime.osk_summoned);
        ime.show_osk(None);
        assert!(ime.osk_summoned);
        ime.show_osk(Some("7".to_string()));
        assert!(ime.osk_summoned);
        ime.hide_osk();
        assert!(!ime.osk_summoned);
        ime.hide_osk();
        assert!(!ime.osk_summoned);
    }

    #[test]
    fn popup_absolute_origin_is_parent_plus_cursor_rect() {
        // The render origin: parent global origin + the popup's
        // location (the cursor rectangle's origin, relative to the
        // parent surface). The field at content (100,100) with a
        // cursor rect at (10,10) puts the popup at (110,110).
        let parent_loc = Point::<i32, Logical>::from((100, 100));
        let cursor_loc = Point::<i32, Logical>::from((10, 10));
        assert_eq!(parent_loc + cursor_loc, Point::from((110, 110)));
    }
}
