// SPDX-License-Identifier: GPL-3.0-or-later
//! Always-on-top (Phase C8).
//!
//! The bridge op the Shell uses to pin a window above normal
//! toplevels (`window-always-on-top`), and the layering mechanism
//! behind it: Smithay's per-window `z_index`.
//!
//! Smithay sorts the space by `z_index` on every map/raise
//! (`Space::insert_elem`), so one number is the whole mechanism —
//! no raise site, render pass, or hit-test needs to know about
//! always-on-top (see DESIGN.md). The bands
//! (`RenderZindex`):
//!
//! * Background 10, Bottom 20, Shell (normal windows) 30,
//!   Top 40, Overlay 60.
//!
//! An always-on-top window sits at 35: above normal windows, below
//! Top layer surfaces, so the shell chrome (top bar, dock) stays
//! above it — matching macOS floating windows below the menu bar
//! and Windows TOPMOST below topmost system UI.
//!
//! The flag itself lives on the manager entry
//! (`foreign_toplevel.rs`, the C5 urgency precedent) and is
//! retained across a surface's death, so a remapped always-on-top
//! window stays always-on-top. It is NOT in the manager `state`
//! array — the protocol's enum has no always-on-top value — the
//! Shell reads it through the bridge `window-status` op.
//!
//! Addressing: an op names its window by `surface_id` when given
//! (the exact window) or by `session` (the first registry record
//! for that session — the bridge convention, matching `close`).
//! Neither resolving is `"unknown window"`. Adopted surfaces
//! (Chromium inside a Browser window) are refused with `"adopted
//! surface"`: the Browser window is the window, and the adoption
//! track places the Chromium surface, not the window ops.

use smithay::desktop::space::RenderZindex;

use crate::{server::GenesisState, window_ops::WindowStatus};

/// The space `z_index` of an always-on-top window: above normal
/// windows (`RenderZindex::Shell`, 30), below Top layer surfaces
/// (`RenderZindex::Top`, 40).
pub const ALWAYS_ON_TOP_Z_INDEX: u8 = 35;

/// The `z_index` a window belongs at for its always-on-top flag.
pub fn z_index_for(always_on_top: bool) -> u8 {
    if always_on_top {
        ALWAYS_ON_TOP_Z_INDEX
    } else {
        RenderZindex::Shell as u8
    }
}

impl GenesisState {
    /// Set / clear always-on-top on a window (bridge op
    /// `window-always-on-top`, see `runtime_bridge.rs`).
    ///
    /// Setting the flag raises the window above normal windows at
    /// once, without stealing keyboard focus (a layer change, not
    /// an activation). A minimized window may be flagged — it
    /// returns to the top on restore.
    pub(crate) fn window_always_on_top(
        &mut self,
        surface_id: u64,
        always_on_top: bool,
    ) -> Result<WindowStatus, &'static str> {
        let _window = self.op_window(surface_id)?;
        self.manager_set_always_on_top(surface_id, always_on_top);
        self.needs_redraw = true;
        self.window_status(surface_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_on_top_band_sits_between_windows_and_top_layers() {
        assert!(ALWAYS_ON_TOP_Z_INDEX > RenderZindex::Shell as u8);
        assert!(ALWAYS_ON_TOP_Z_INDEX < RenderZindex::Top as u8);
        assert_eq!(z_index_for(true), ALWAYS_ON_TOP_Z_INDEX);
        assert_eq!(z_index_for(false), RenderZindex::Shell as u8);
    }
}
