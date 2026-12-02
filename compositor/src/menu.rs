// SPDX-License-Identifier: GPL-3.0-or-later
//! Menus (M1: bridge protocol + menu model).
//!
//! Genesis owns the menus (Kevon, voice call 2026-11-30 ~02:35 EST):
//! the compositor draws the menu-bar dropdowns and popup menus, and the
//! shell/app only supplies the menu contents. This module is the M1
//! piece of that program (see `~/workspace/sevynos-genesis-menus/
//! DESIGN.md`): the menu data model, the bridge ops that carry it, and
//! the state that keeps it. No rendering (M2) and no input routing
//! (M3) live here — the wire format lands first and is testable on its
//! own.
//!
//! The protocol (option (b) in the design): menu data flows as JSON
//! documents over the existing runtime bridge socket (see
//! `runtime_bridge.rs`). Ops (host → Genesis, additive within bridge
//! v1): `menu-set` (one menu per op — the bridge's 4 KB incoming-line
//! cap forces one menu per line), `menu-clear`, `menu-open` (by
//! registered id, or with inline items for an ad-hoc popup),
//! `menu-close`. Events (Genesis → host, on the `chromium_died`
//! unsolicited-event pattern): `menu-picked`, `menu-dismissed`,
//! `focus-changed` (the active-app feed, broadcast to every
//! connection).
//!
//! Ownership: the bridge connection is the owner. Menus are keyed by
//! session (`runtime:<pid>`); when a connection drops, its menus are
//! discarded with it (see `BridgeServer::poll`).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use smithay::reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource};

use crate::{runtime_bridge::SessionId, server::GenesisState};

// --- Geometry (manifest §5, mirroring `tokens.menu`) ---------------------
//
// Genesis cannot read the SevynOS `tokens.js` — it is a Rust binary —
// so the menu geometry lives here as constants, mirroring
// `tokens.menu` (`v2/rn/renderer/tokens.js:222-233`, verified against
// SevynOS `06766f19`). Each value cites the manifest rule it mirrors.

/// Default menu width (manifest §5; `tokens.menu.width`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_WIDTH: i32 = 220;
/// Minimum menu width (manifest §5; `tokens.menu.minWidth`).
// M2 reads this (width clamping); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_MIN_WIDTH: i32 = 200;
/// Maximum menu width (manifest §5; `tokens.menu.maxWidth`).
// M2 reads this (width clamping); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_MAX_WIDTH: i32 = 320;
/// Padding inside the menu surface (manifest §5; `tokens.menu.padding`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_PADDING: i32 = 4;
/// Menu surface corner radius (manifest §5; `tokens.menu.radius`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_RADIUS: i32 = 8;
/// Item row corner radius (manifest §5; `tokens.menu.rowRadius`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_ROW_RADIUS: i32 = 6;
/// Separator row height: 1px rule + 4px margins (manifest §5;
/// `tokens.menu.separatorHeight`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_SEPARATOR_HEIGHT: i32 = 9;
/// Icon slot width, left of the label (manifest §5;
/// `tokens.menu.iconSlot`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_ICON_SLOT: i32 = 20;
/// Horizontal padding inside a row, either side of the label
/// (manifest §5; `tokens.menu.labelPadX`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_LABEL_PAD_X: i32 = 10;
/// Item row height (manifest §5; `tokens.menu.rowHeight`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_ROW_HEIGHT: i32 = 28;
/// Maximum menu height as a fraction of the screen, then scroll
/// (manifest §5; `tokens.menu.maxHeightFraction`).
// M2 reads this (placement + scroll); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_MAX_HEIGHT_FRACTION: f64 = 0.7;
/// Menu label type size (manifest §5; `type.menuLabel`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_LABEL_SIZE: u32 = 14;
/// Menu shortcut type size (manifest §5; `type.menuShortcut`).
// M2 reads this (the menu rasterizer); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_SHORTCUT_SIZE: u32 = 13;
/// Submenu hover-open delay, milliseconds. The manifest says submenus
/// "open on hover (HIG)" with no number; the (d) recon proposed 300 ms
/// (consistent with the 180 ms menu-open motion). Recorded as a
/// constant, not a magic number (M3 reads it).
// M3 reads this (submenu hover-open); M1 only carries the model.
#[allow(dead_code)]
pub const MENU_SUBMENU_HOVER_MS: u64 = 300;

/// The synthetic menu id for an ad-hoc popup opened with inline items
/// (`menu-open` with `items` and no registered id). The pick event
/// still carries a `menu` field, and only one menu is open at a time,
/// so the fixed id is unambiguous. Not a registrable id: a `menu-set`
/// with this id is rejected as malformed (see `Menu::validate`).
pub const INLINE_MENU_ID: &str = "inline";

// --- The wire model (design §2) -----------------------------------------
//
// Every field maps to a manifest §5 rule or an existing
// `ContextMenuItem` field (`v2/rn/renderer/context-menu.d.ts`,
// SevynOS `06766f19`). Nothing in the wire format is invented.

/// One menu row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct MenuItem {
    /// Stable id for the pick dispatch. Required unless `separator`.
    #[serde(default)]
    pub id: String,
    /// Display text, 14 primary (`type.menuLabel`).
    #[serde(default)]
    pub label: String,
    /// Glyph in the 20px icon slot, left of the label.
    #[serde(default)]
    pub icon: Option<String>,
    /// Right-aligned, 13 muted (e.g. `"⌘S"`). Display only — Genesis
    /// never dispatches shortcuts (design §6.2).
    #[serde(default)]
    pub shortcut: Option<String>,
    /// Checkmark in the 20px slot, accent text color.
    #[serde(default)]
    pub checked: bool,
    /// Muted text, never activates; keyboard skips it.
    #[serde(default)]
    pub disabled: bool,
    /// A divider row instead of an action; `label` ignored.
    #[serde(default)]
    pub separator: bool,
    /// Nested menu; rendered with a `›` arrow, opens on hover.
    #[serde(default)]
    pub submenu: Option<Vec<MenuItem>>,
}

impl MenuItem {
    /// A row is valid when it is a separator, or it carries a
    /// non-empty dispatch id. Submenu rows are validated recursively.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.separator {
            return Ok(());
        }
        if self.id.is_empty() {
            return Err("malformed request");
        }
        if let Some(submenu) = &self.submenu {
            for item in submenu {
                item.validate()?;
            }
        }
        Ok(())
    }
}

/// One top-level menu: a menu-bar menu (`"file"`, `"edit"`, …) or the
/// shell's `"system"` menu. Registered with `menu-set`, opened by id
/// with `menu-open`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Menu {
    /// Stable menu id. The open/pick reference.
    #[serde(default)]
    pub id: String,
    /// The menu-bar title (`"File"`). Empty for a context menu.
    #[serde(default)]
    pub title: String,
    /// The rows, in order. ≤3 groups, separators between (manifest §5).
    #[serde(default)]
    pub items: Vec<MenuItem>,
    /// Width override; default 220, clamped to 200–320 (`tokens.menu`).
    #[serde(default)]
    pub width: Option<i32>,
}

impl Menu {
    /// The width this menu renders at: the override, clamped to the
    /// manifest range, or the default.
    /// Read by M2's placement (the placed rect), not by M1.
    #[allow(dead_code)]
    pub fn clamped_width(&self) -> i32 {
        self.width
            .unwrap_or(MENU_WIDTH)
            .clamp(MENU_MIN_WIDTH, MENU_MAX_WIDTH)
    }

    /// A menu is valid when it has a non-empty id that is not the
    /// synthetic inline id, and at least one valid row.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.id.is_empty() || self.id == INLINE_MENU_ID {
            return Err("malformed request");
        }
        if self.items.is_empty() {
            return Err("malformed request");
        }
        for item in &self.items {
            item.validate()?;
        }
        Ok(())
    }
}

/// The currently open menu, if any: which menu and where it was
/// anchored, plus hover/pressed state (M3). At most one menu (plus its
/// submenu chain) is open at a time.
// The fields are read by M2 (placement/rendering) and M3 (input);
// M1 only opens/closes the menu.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct OpenMenu {
    /// The id of the open menu (`INLINE_MENU_ID` for an ad-hoc popup).
    pub menu_id: String,
    /// The session that opened it.
    pub session: SessionId,
    /// The anchor the opener requested (menu-bar title position or
    /// pointer). M2 computes the placed rect (clamp + flip) from this
    /// anchor; the rect is not M1 state.
    pub x: i32,
    pub y: i32,
    /// Items for an ad-hoc popup (`menu-open` with inline `items`).
    /// `None` for a registered menu — M2 resolves those from the
    /// store, so re-registering re-renders an open dropdown from the
    /// new tree.
    pub inline_items: Option<Vec<MenuItem>>,
    /// The hovered row index, if any (M3).
    pub hover: Option<usize>,
    /// The pressed row index, if any (M3).
    pub pressed: Option<usize>,
    /// The open submenu chain (M3).
    pub submenu: Option<Box<OpenMenu>>,
}

// --- Bridge events (Genesis → host) --------------------------------------
//
// Unsolicited lines on the bridge connection, following the
// `chromium_died` pattern: serialised JSON, queued in
// `GenesisState::pending_bridge_events` and drained into every
// connected client by `BridgeServer::poll`.

/// The user picked an item. Sent on the connection that registered
/// the menu (or opened it inline). The `item` is the dispatch key.
// Called by M3 on a pick; M1 only carries the builder.
#[allow(dead_code)]
pub fn menu_picked_event(session: &SessionId, menu_id: &str, item_id: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "menu-picked",
        "session": session.to_string(),
        "menu": menu_id,
        "item": item_id,
    })
    .to_string()
}

/// The open menu closed without a pick (click-away, Esc, Tab). Lets
/// the host clear its "menu open" state.
// Called by M3 on click-away / Esc / pointer-leave; a `menu-close`
// op emits nothing (the requester already knows).
#[allow(dead_code)]
pub fn menu_dismissed_event(session: &SessionId, menu_id: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "menu-dismissed",
        "session": session.to_string(),
        "menu": menu_id,
    })
    .to_string()
}

/// The keyboard-focused surface changed. `app_id` is the focused
/// window's `xdg_toplevel` app id; `title` its title. Sent to every
/// connected bridge client (the shell needs it; an app can ignore
/// it). Empty `app_id`/`title` means no focused window. This is the
/// active-app feed the top bar needs (design §3.3).
pub fn focus_changed_event(session: &str, app_id: &str, title: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "focus-changed",
        "session": session,
        "app_id": app_id,
        "title": title,
    })
    .to_string()
}

// --- State ---------------------------------------------------------------

impl GenesisState {
    /// Register (or replace) one menu for a session (bridge
    /// `menu-set`). A `menu-set` from a session that has no surface is
    /// accepted: the shell registers the system menu before any app
    /// window exists.
    pub fn register_menu(&mut self, session: &SessionId, menu: Menu) {
        self.menus
            .entry(session.clone())
            .or_default()
            .insert(menu.id.clone(), menu);
    }

    /// Remove all menus registered by a session (bridge `menu-clear`,
    /// and a dropped bridge connection — see `BridgeServer::poll`). An
    /// open menu owned by the session closes with them.
    pub fn clear_session_menus(&mut self, session: &SessionId) {
        self.menus.remove(session);
        if self
            .open_menu
            .as_ref()
            .is_some_and(|open| &open.session == session)
        {
            self.open_menu = None;
        }
    }

    /// Open a registered menu by id at the anchor (bridge `menu-open`).
    /// At most one menu is open at a time; opening another closes the
    /// first. Unknown id for this session is `"unknown menu"`.
    pub fn open_menu_by_id(
        &mut self,
        session: &SessionId,
        menu_id: &str,
        x: i32,
        y: i32,
    ) -> Result<(), &'static str> {
        if !self
            .menus
            .get(session)
            .is_some_and(|menus| menus.contains_key(menu_id))
        {
            return Err("unknown menu");
        }
        self.open_menu = Some(OpenMenu {
            menu_id: menu_id.to_string(),
            session: session.clone(),
            x,
            y,
            inline_items: None,
            hover: None,
            pressed: None,
            submenu: None,
        });
        Ok(())
    }

    /// Open an ad-hoc popup with inline items at the anchor (bridge
    /// `menu-open`). The items are not registered: they live on the
    /// open menu itself, under the synthetic [`INLINE_MENU_ID`].
    pub fn open_menu_inline(&mut self, session: &SessionId, items: Vec<MenuItem>, x: i32, y: i32) {
        self.open_menu = Some(OpenMenu {
            menu_id: INLINE_MENU_ID.to_string(),
            session: session.clone(),
            x,
            y,
            inline_items: Some(items),
            hover: None,
            pressed: None,
            submenu: None,
        });
    }

    /// Close the open menu without a pick (bridge `menu-close`). Only
    /// the session that opened it may close it; a close for another
    /// session's menu is a no-op. No event is emitted: the requester
    /// already knows (the click-away/Esc paths of M3 emit
    /// `menu-dismissed` instead).
    pub fn close_open_menu(&mut self, session: &SessionId) {
        if self
            .open_menu
            .as_ref()
            .is_some_and(|open| &open.session == session)
        {
            self.open_menu = None;
        }
    }

    /// Queue a `focus-changed` bridge event for the newly focused
    /// surface. Called from `SeatHandler::focus_changed` — the one
    /// place every keyboard-focus change funnels through (every focus
    /// path calls `keyboard.set_focus`). Dedupes against the last
    /// emitted (session, app_id, title): a focus move that leaves the
    /// active app unchanged emits nothing.
    pub fn queue_focus_changed_event(&mut self, focused: Option<&WlSurface>) {
        let (session, app_id, title) =
            match focused.and_then(|surface| self.registry.by_object_id(&surface.id())) {
                Some(record) => (
                    record.session.to_string(),
                    record.app_id.clone(),
                    record.title.clone(),
                ),
                // A layer or lock focus has no registry record: no app.
                None => (String::new(), String::new(), String::new()),
            };
        let current = (session.clone(), app_id.clone(), title.clone());
        if self.last_focus_event.as_ref() == Some(&current) {
            return;
        }
        self.last_focus_event = Some(current);
        self.pending_bridge_events
            .push(focus_changed_event(&session, &app_id, &title));
    }
}

/// The live menus, keyed by menu id, per bridge connection (session).
/// Kept free so the state fields in `server.rs` read as one line each.
pub type MenuStore = HashMap<SessionId, HashMap<String, Menu>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str) -> MenuItem {
        MenuItem {
            id: id.to_string(),
            label: id.to_string(),
            icon: None,
            shortcut: None,
            checked: false,
            disabled: false,
            separator: false,
            submenu: None,
        }
    }

    fn menu(id: &str) -> Menu {
        Menu {
            id: id.to_string(),
            title: id.to_string(),
            items: vec![item("open")],
            width: None,
        }
    }

    #[test]
    fn width_defaults_and_clamps() {
        assert_eq!(menu("file").clamped_width(), MENU_WIDTH);
        assert_eq!(menu("file").clamped_width(), 220);
        let mut narrow = menu("file");
        narrow.width = Some(100);
        assert_eq!(narrow.clamped_width(), MENU_MIN_WIDTH);
        let mut wide = menu("file");
        wide.width = Some(400);
        assert_eq!(wide.clamped_width(), MENU_MAX_WIDTH);
        let mut mid = menu("file");
        mid.width = Some(250);
        assert_eq!(mid.clamped_width(), 250);
    }

    #[test]
    fn menu_validation_rejects_empty_id_and_empty_items() {
        assert!(menu("file").validate().is_ok());
        let mut no_id = menu("file");
        no_id.id.clear();
        assert_eq!(no_id.validate(), Err("malformed request"));
        let mut no_items = menu("file");
        no_items.items.clear();
        assert_eq!(no_items.validate(), Err("malformed request"));
        let mut inline_id = menu("file");
        inline_id.id = INLINE_MENU_ID.to_string();
        assert_eq!(inline_id.validate(), Err("malformed request"));
    }

    #[test]
    fn item_validation_allows_separator_without_id() {
        let separator = MenuItem {
            id: String::new(),
            label: String::new(),
            icon: None,
            shortcut: None,
            checked: false,
            disabled: false,
            separator: true,
            submenu: None,
        };
        assert!(separator.validate().is_ok());
        assert!(item("").validate().is_err());
    }

    #[test]
    fn item_validation_recurses_into_submenus() {
        let mut parent = item("edit");
        parent.submenu = Some(vec![item("paste"), item("")]);
        assert!(parent.validate().is_err());
        parent.submenu = Some(vec![item("paste")]);
        assert!(parent.validate().is_ok());
    }

    #[test]
    fn wire_model_round_trips() {
        let mut m = menu("file");
        m.items[0].shortcut = Some("⌘O".to_string());
        m.items[0].checked = true;
        m.items.push(MenuItem {
            id: String::new(),
            label: String::new(),
            icon: None,
            shortcut: None,
            checked: false,
            disabled: false,
            separator: true,
            submenu: None,
        });
        let json = serde_json::to_string(&m).unwrap();
        let back: Menu = serde_json::from_str(&json).unwrap();
        assert_eq!(back, m);
        // Unknown fields are ignored: a newer host may send more.
        let extra = r#"{"id":"file","title":"File","items":[{"id":"open","label":"Open","future":true}],"width":220}"#;
        let parsed: Menu = serde_json::from_str(extra).unwrap();
        assert_eq!(parsed.id, "file");
        assert_eq!(parsed.items.len(), 1);
    }

    #[test]
    fn event_lines_carry_the_design_shape() {
        let session = SessionId("runtime:123".to_string());
        let picked: serde_json::Value =
            serde_json::from_str(&menu_picked_event(&session, "file", "open")).unwrap();
        assert_eq!(picked["v"], 1);
        assert_eq!(picked["event"], "menu-picked");
        assert_eq!(picked["session"], "runtime:123");
        assert_eq!(picked["menu"], "file");
        assert_eq!(picked["item"], "open");
        let dismissed: serde_json::Value =
            serde_json::from_str(&menu_dismissed_event(&session, "file")).unwrap();
        assert_eq!(dismissed["event"], "menu-dismissed");
        assert_eq!(dismissed["menu"], "file");
        let focus: serde_json::Value =
            serde_json::from_str(&focus_changed_event("runtime:123", "files", "Files")).unwrap();
        assert_eq!(focus["event"], "focus-changed");
        assert_eq!(focus["app_id"], "files");
        assert_eq!(focus["title"], "Files");
        let empty: serde_json::Value =
            serde_json::from_str(&focus_changed_event("", "", "")).unwrap();
        assert_eq!(empty["app_id"], "");
        assert_eq!(empty["title"], "");
    }
}
