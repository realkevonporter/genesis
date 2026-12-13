// SPDX-License-Identifier: GPL-3.0-or-later
//! Menus (M1: bridge protocol + menu model; M2: rendering;
//! M3: input + dispatch).
//!
//! Genesis owns the menus (Kevon, voice call 2026-11-30 ~02:35 EST):
//! the compositor draws the menu-bar dropdowns and popup menus, and the
//! shell/app only supplies the menu contents. This module is the M1+M2+M3
//! piece of that program (see `~/workspace/sevynos-genesis-menus/
//! DESIGN.md`): the menu data model, the bridge ops that carry it, the
//! state that keeps it, (M2) the CPU rasterizer that paints the
//! open menu into a [`MemoryRenderBuffer`], and (M3) the input routing
//! that makes the menu usable — hit-testing, the pointer/keyboard grab
//! (see `grabs.rs` `MenuGrab` / `MenuKeyboardGrab`), hover/pressed,
//! pick → `menu-picked`, dismiss → `menu-dismissed`, submenu
//! hover-open, and scrolling.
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
//! connection), `minimized-changed` (gap unit 36: the dock's
//! minimized-windows feed, also broadcast).
//!
//! How it is drawn (M2). The open menu is a [`MenuElement`] — a
//! [`MemoryRenderBuffer`] rasterized on the CPU once per menu state
//! and cached on the state (see [`CachedMenuBuffer`]), following the
//! [`FrameElement`] pattern in `frame.rs`: the raster is a full
//! rounded-rect fill of the dark surface over the placed menu rect,
//! with the 1px edge ring along its outline, the rows (label,
//! shortcut, checkmark, submenu arrow) and the separator rules. It
//! is inserted at the FRONT of the element list — first in the list
//! is topmost (see `frame.rs`'s doc on the frame insertion), so the
//! menu sits above every scene element (z 700; only dialogs 800 and
//! the lock 900 sit above it — those are separate paths, and the
//! lock suppresses the menu outright). The placed rect is computed
//! from the open menu's anchor (clamp + flip, `place_menu`); (M3)
//! the submenu chain renders as one element per level, each placed
//! by `place_submenu`, and a menu taller than its placed height
//! scrolls from the level's scroll offset instead of cutting at
//! the bottom edge.
//!
//! How it is used (M3). While a menu is open, Genesis holds a
//! pointer grab + a keyboard grab (see `grabs.rs`): pointer motion
//! tracks the hovered row, a press on a row picks it (or opens its
//! submenu), a press outside dismisses, the wheel scrolls a tall
//! menu, and Down/Up/Left/Right/Enter/Space/Esc/Tab navigate,
//! pick, or dismiss — the keys never reach the app behind the menu,
//! and `keyboard_focus_id` does not change while the menu is open.
//! The dispatch is the state machine in this module
//! (`menu_pointer_motion` / `menu_pointer_press` / `menu_key` /
//! `poll_menu_hover` on `GenesisState`); the grabs are thin adapters
//! over it, so the machine is unit-testable without a seat.
//!
//! Ownership: the bridge connection is the owner. Menus are keyed by
//! session (`runtime:<pid>`); when a connection drops, its menus are
//! discarded with it (see `BridgeServer::poll`).

use std::{collections::HashMap, time::Instant};

use serde::{Deserialize, Serialize};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                Element, Id, Kind, RenderElement,
            },
            gles::{GlesError, GlesFrame, GlesRenderer},
        },
    },
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    marker,
    runtime_bridge::SessionId,
    server::GenesisState,
    text::{MenuText, MENU_LABEL_PX, MENU_SHORTCUT_PX},
};

// --- Geometry (manifest §5, mirroring `tokens.menu`) ---------------------
//
// Genesis cannot read the SevynOS `tokens.js` — it is a Rust binary —
// so the menu geometry lives here as constants, mirroring
// `tokens.menu` (`v2/rn/renderer/tokens.js:222-233`, verified against
// SevynOS `06766f19`). Each value cites the manifest rule it mirrors.

/// Default menu width (manifest §5; `tokens.menu.width`).
pub const MENU_WIDTH: i32 = 220;
/// Minimum menu width (manifest §5; `tokens.menu.minWidth`).
pub const MENU_MIN_WIDTH: i32 = 200;
/// Maximum menu width (manifest §5; `tokens.menu.maxWidth`).
pub const MENU_MAX_WIDTH: i32 = 320;
/// Padding inside the menu surface (manifest §5; `tokens.menu.padding`).
pub const MENU_PADDING: i32 = 4;
/// Menu surface corner radius (manifest §5; `tokens.menu.radius`).
pub const MENU_RADIUS: i32 = 8;
/// Item row corner radius (manifest §5; `tokens.menu.rowRadius`).
pub const MENU_ROW_RADIUS: i32 = 6;
/// Separator row height: 1px rule + 4px margins (manifest §5;
/// `tokens.menu.separatorHeight`).
pub const MENU_SEPARATOR_HEIGHT: i32 = 9;
/// Icon slot width, left of the label (manifest §5;
/// `tokens.menu.iconSlot`).
pub const MENU_ICON_SLOT: i32 = 20;
/// Horizontal padding inside a row, either side of the label
/// (manifest §5; `tokens.menu.labelPadX`).
pub const MENU_LABEL_PAD_X: i32 = 10;
/// Item row height (manifest §5; `tokens.menu.rowHeight`).
pub const MENU_ROW_HEIGHT: i32 = 28;
/// Maximum menu height as a fraction of the screen, then scroll
/// (manifest §5; `tokens.menu.maxHeightFraction`).
pub const MENU_MAX_HEIGHT_FRACTION: f64 = 0.7;
/// The type sizes (manifest §5: `type.menuLabel` 14, `type.menuShortcut`
/// 13) live in `text.rs` as [`MENU_LABEL_PX`] / [`MENU_SHORTCUT_PX`]
/// (f32, the rasterizer's unit) — one source of truth, not a second
/// pair of constants here (the M1 `MENU_LABEL_SIZE` /
/// `MENU_SHORTCUT_SIZE` u32 pair was removed by M2).
/// Submenu hover-open delay, milliseconds. The manifest says submenus
/// "open on hover (HIG)" with no number; the (d) recon proposed 300 ms
/// (consistent with the 180 ms menu-open motion). Recorded as a
/// constant, not a magic number — read by `poll_menu_hover` (M3).
pub const MENU_SUBMENU_HOVER_MS: u64 = 300;

/// The synthetic menu id for an ad-hoc popup opened with inline items
/// (`menu-open` with `items` and no registered id). The pick event
/// still carries a `menu` field, and only one menu is open at a time,
/// so the fixed id is unambiguous. Not a registrable id: a `menu-set`
/// with this id is rejected as malformed (see `Menu::validate`).
pub const INLINE_MENU_ID: &str = "inline";

// --- Colors (M2 dark variant; light variant + accent, gap fill 3) --------
//
// The Shell owns appearance policy (light/dark + the user's accent)
// and sends it over the bridge (`menu-appearance`); Genesis owns the
// palettes. The default is the M2 dark variant with the violet
// accent, byte-identical to before. Every value cites the manifest
// §7 token it mirrors (`tokens.js` accent default is violet).

/// Menu surface (manifest §7: dark surface).
pub const MENU_SURFACE: [u8; 3] = [0x1F, 0x29, 0x37];
/// Menu label (manifest §7: dark textPrimary).
pub const MENU_TEXT_PRIMARY: [u8; 3] = [0xFA, 0xFA, 0xFA];
/// Shortcut / disabled text (manifest §7: dark textMuted — per the
/// `context-menu.js` comment; the renderer's disabled `#6b7280` is
/// the old value).
pub const MENU_TEXT_MUTED: [u8; 3] = [0x9C, 0xA3, 0xAF];
/// Separator rule (manifest §7: dark border).
pub const MENU_SEPARATOR: [u8; 3] = [0x4B, 0x55, 0x63];
/// Hover fill (manifest §7: violet dark fill; 5.06 contrast on
/// `#1F2937`).
pub const MENU_ACCENT_FILL: [u8; 3] = [0x8B, 0x8B, 0xFF];
/// Label on the hover fill (manifest §7: label on fill, dark).
pub const MENU_ACCENT_ON_FILL: [u8; 3] = [0x14, 0x14, 0x1A];
/// Checkmark (accent dark fill, readable on the dark surface).
pub const MENU_CHECKMARK: [u8; 3] = [0x8B, 0x8B, 0xFF];
/// Edge ring (borderHairline `#FFFFFF14`, the same value as the
/// frame's `RING_RGB` / `RING_ALPHA` in `frame.rs`).
pub const MENU_RING: [u8; 3] = [0xFF, 0xFF, 0xFF];
/// Edge ring alpha (0x14 = 20/255, as the frame's `RING_ALPHA`).
pub const MENU_RING_ALPHA: f32 = 0x14 as f32 / 255.0;
/// Light menu surface (manifest §7: light surface `#FFFFFF`, the
/// design §5.3 value).
pub const MENU_LIGHT_SURFACE: [u8; 3] = [0xFF, 0xFF, 0xFF];
/// Light menu label (manifest §7: light textPrimary).
pub const MENU_LIGHT_TEXT_PRIMARY: [u8; 3] = [0x11, 0x18, 0x27];
/// Light shortcut / disabled text (manifest §7: light textMuted).
pub const MENU_LIGHT_TEXT_MUTED: [u8; 3] = [0x6B, 0x72, 0x80];
/// Light separator rule (manifest §7: light border).
pub const MENU_LIGHT_SEPARATOR: [u8; 3] = [0xE5, 0xE7, 0xEB];
/// Light edge ring: black at the same hairline alpha as the dark
/// ring (a white ring on a white surface would be invisible).
pub const MENU_LIGHT_RING: [u8; 3] = [0x00, 0x00, 0x00];

/// The menu appearance the Shell last sent (bridge
/// `menu-appearance`): light or dark, plus the user's accent as an
/// RGB triple. Session-wide, not per-menu — appearance is a user
/// setting, every menu follows it. The default (dark, violet) is
/// the M2 rendering, so a Shell that never sends the op sees no
/// change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuAppearance {
    pub light: bool,
    pub accent: [u8; 3],
}

impl Default for MenuAppearance {
    fn default() -> Self {
        Self {
            light: false,
            accent: MENU_ACCENT_FILL,
        }
    }
}

impl MenuAppearance {
    /// Parse an accent from the bridge wire form `"#RRGGBB"`.
    /// Anything else is `None` — the op is refused as malformed
    /// rather than guessing a color.
    pub fn parse_accent(text: &str) -> Option<[u8; 3]> {
        let hex = text.strip_prefix('#')?;
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        Some([channel(0)?, channel(2)?, channel(4)?])
    }

    /// The resolved palette for one raster. High contrast (C14)
    /// wins over both variants — it is an accessibility override,
    /// not a theme. The accent is the hover fill and the
    /// checkmark; the on-fill label flips by the accent's
    /// luminance so a dark accent (violet `#5B5BD6`) gets a white
    /// label and a light one (the default `#8B8BFF`) keeps the
    /// dark label.
    fn palette(&self, high_contrast: bool) -> MenuPalette {
        use crate::accessibility::AccessibilityState;
        if high_contrast {
            return MenuPalette {
                surface: AccessibilityState::hc_menu_bg(),
                text_primary: MENU_TEXT_PRIMARY,
                muted: AccessibilityState::hc_menu_muted_text(),
                separator: AccessibilityState::hc_menu_separator(),
                accent_fill: AccessibilityState::hc_accent(),
                accent_on_fill: AccessibilityState::hc_accent_text(),
                checkmark: AccessibilityState::hc_accent(),
                ring: MENU_RING,
                ring_alpha: 1.0,
            };
        }
        let luminance = 0.299 * self.accent[0] as f32
            + 0.587 * self.accent[1] as f32
            + 0.114 * self.accent[2] as f32;
        let accent_on_fill = if luminance > 120.0 {
            MENU_ACCENT_ON_FILL
        } else {
            [0xFF, 0xFF, 0xFF]
        };
        if self.light {
            MenuPalette {
                surface: MENU_LIGHT_SURFACE,
                text_primary: MENU_LIGHT_TEXT_PRIMARY,
                muted: MENU_LIGHT_TEXT_MUTED,
                separator: MENU_LIGHT_SEPARATOR,
                accent_fill: self.accent,
                accent_on_fill,
                checkmark: self.accent,
                ring: MENU_LIGHT_RING,
                ring_alpha: MENU_RING_ALPHA,
            }
        } else {
            MenuPalette {
                surface: MENU_SURFACE,
                text_primary: MENU_TEXT_PRIMARY,
                muted: MENU_TEXT_MUTED,
                separator: MENU_SEPARATOR,
                accent_fill: self.accent,
                accent_on_fill,
                checkmark: self.accent,
                ring: MENU_RING,
                ring_alpha: MENU_RING_ALPHA,
            }
        }
    }
}

/// One resolved menu palette (see [`MenuAppearance::palette`]).
struct MenuPalette {
    surface: [u8; 3],
    text_primary: [u8; 3],
    muted: [u8; 3],
    separator: [u8; 3],
    accent_fill: [u8; 3],
    accent_on_fill: [u8; 3],
    checkmark: [u8; 3],
    ring: [u8; 3],
    ring_alpha: f32,
}

/// The registered menu id a right-click opens (gap fill 3): an app
/// or the Shell registers its context menu under this id with
/// `menu-set`, and Genesis opens it at the pointer on a frame /
/// desktop right-click. No registered context menu means Genesis
/// emits `context-menu-requested` instead and the owner answers
/// with an inline `menu-open`.
pub const CONTEXT_MENU_ID: &str = "context";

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
    /// Right-aligned, 13 muted (e.g. `"⌘S"`). Genesis dispatches
    /// it: pressing the chord while the owning app is focused
    /// queues the same `menu-picked` a click would (gap fill 3,
    /// see `shortcuts.rs`).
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
#[derive(Debug, Clone)]
pub struct OpenMenu {
    /// The id of the open menu (`INLINE_MENU_ID` for an ad-hoc popup).
    pub menu_id: String,
    /// The session that opened it.
    pub session: SessionId,
    /// The anchor in global space (menu-bar title position or
    /// pointer). `open_menu_by_id` / `open_menu_inline` translate
    /// the opener's surface-local anchor by its window origin
    /// before storing it; M2 computes the placed rect (clamp +
    /// flip) from this anchor, the rect is not M1 state.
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
    /// The open submenu chain (M3): the child of the hovered
    /// submenu row, once its hover delay has elapsed (see
    /// `poll_menu_hover`). Each level carries its own hover /
    /// pressed / scroll state.
    pub submenu: Option<Box<OpenMenu>>,
    /// Scroll offset in logical pixels (M3): 0 until the menu is
    /// taller than its placed height, then the wheel (and keyboard
    /// navigation keeping the hovered row visible) moves it, clamped
    /// to `content_height - placed_height`.
    pub scroll_offset: i32,
    /// The submenu row the pointer is hovering, and when the hover
    /// started (M3): the 300 ms hover-open timer. `None` when the
    /// hovered row has no submenu, or the submenu is already open
    /// for it. Read by `poll_menu_hover` and by the backends'
    /// per-round timer arming (see `drm.rs`).
    pub submenu_hover: Option<(usize, Instant)>,
}

// --- Bridge events (Genesis → host) --------------------------------------
//
// Unsolicited lines on the bridge connection, following the
// `chromium_died` pattern: serialised JSON, queued in
// `GenesisState::pending_bridge_events` and drained into every
// connected client by `BridgeServer::poll`.

/// The user picked an item. Sent on the connection that registered
/// the menu (or opened it inline). The `item` is the dispatch key.
// Called by M3 on a pick (`menu_pick`).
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
// Called by M3 on click-away / Esc / Tab (`menu_dismiss`); a
// `menu-close` op emits nothing (the requester already knows).
pub fn menu_dismissed_event(session: &SessionId, menu_id: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "menu-dismissed",
        "session": session.to_string(),
        "menu": menu_id,
    })
    .to_string()
}

/// The user right-clicked where Genesis owns the trigger (a window
/// frame, or bare desktop) and the owner has no registered
/// `"context"` menu to open (gap fill 3). Sent to every connected
/// bridge client; `session` / `app_id` name the window (empty on
/// bare desktop), `x` / `y` are the global pointer position. The
/// owner answers with an inline `menu-open` at that anchor, or
/// ignores it.
pub fn context_menu_requested_event(session: &str, app_id: &str, x: i32, y: i32) -> String {
    serde_json::json!({
        "v": 1,
        "event": "context-menu-requested",
        "session": session,
        "app_id": app_id,
        "x": x,
        "y": y,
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

/// A window's minimized state changed (gap unit 36: dock
/// minimized windows). `app_id` / `title` name the window, same
/// shape as `focus-changed`; `minimized` is the new state. Sent to
/// every connected bridge client (the shell needs it for the dock's
/// minimized section; an app can ignore it). `minimized: false`
/// covers both restore and close-while-minimized — either way the
/// dock tile goes away.
pub fn minimized_changed_event(
    session: &str,
    app_id: &str,
    title: &str,
    minimized: bool,
) -> String {
    serde_json::json!({
        "v": 1,
        "event": "minimized-changed",
        "session": session,
        "app_id": app_id,
        "title": title,
        "minimized": minimized,
    })
    .to_string()
}

/// The current workspace changed (Phase C6). Sent to every connected
/// bridge client (the shell needs it; an app can ignore it). `current`
/// is the settled current index, `count` the number of workspaces.
pub fn workspace_changed_event(current: usize, count: usize) -> String {
    serde_json::json!({
        "v": 1,
        "event": "workspace-changed",
        "current": current,
        "count": count,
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

    /// Apply a Shell-sent appearance (bridge `menu-appearance`).
    /// A change drops every cached raster — the open menu (if any)
    /// re-renders in the new variant on the next frame, the
    /// instant-apply rule the layout manifest locks for appearance.
    pub fn set_menu_appearance(&mut self, appearance: MenuAppearance) {
        if self.menu_appearance == appearance {
            return;
        }
        self.menu_appearance = appearance;
        self.menu_buffers.clear();
        self.needs_redraw = true;
        marker!(
            "MENU APPEARANCE mode={} accent=#{:02X}{:02X}{:02X}",
            if appearance.light { "light" } else { "dark" },
            appearance.accent[0],
            appearance.accent[1],
            appearance.accent[2]
        );
    }

    /// Open the session's registered context menu at a GLOBAL
    /// anchor (gap fill 3, the right-click trigger in `input.rs`).
    /// Unlike `open_menu_by_id` the anchor is not translated: the
    /// compositor read it off its own pointer. Returns false when
    /// the session registered no `"context"` menu — the caller
    /// emits `context-menu-requested` instead.
    pub fn open_context_menu(&mut self, session: &SessionId, x: i32, y: i32) -> bool {
        if !self
            .menus
            .get(session)
            .is_some_and(|menus| menus.contains_key(CONTEXT_MENU_ID))
        {
            return false;
        }
        self.switcher_cancel();
        self.overview_close();
        self.open_menu = Some(OpenMenu {
            menu_id: CONTEXT_MENU_ID.to_string(),
            session: session.clone(),
            x,
            y,
            inline_items: None,
            hover: None,
            pressed: None,
            submenu: None,
            scroll_offset: 0,
            submenu_hover: None,
        });
        self.needs_redraw = true;
        marker!("CONTEXT MENU OPEN session={session} x={x} y={y}");
        true
    }

    /// Queue a `context-menu-requested` event (gap fill 3).
    pub fn queue_context_menu_requested(&mut self, session: &str, app_id: &str, x: i32, y: i32) {
        marker!("CONTEXT MENU REQUESTED session={session} x={x} y={y}");
        self.pending_bridge_events
            .push(context_menu_requested_event(session, app_id, x, y));
    }

    /// Remove all menus registered by a session (bridge `menu-clear`,
    /// and a dropped bridge connection — see `BridgeServer::poll`). An
    /// open menu owned by the session closes with them, and its
    /// rasterized buffers are dropped with it (M3: the cache holds
    /// one buffer per open chain level — see `insert_menu_elements`).
    pub fn clear_session_menus(&mut self, session: &SessionId) {
        self.menus.remove(session);
        if self
            .open_menu
            .as_ref()
            .is_some_and(|open| &open.session == session)
        {
            if let Some(open) = self.open_menu.take() {
                Self::drop_menu_buffers(&mut self.menu_buffers, &open);
            }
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
        // The anchor the opener sends is surface-local (the pointer
        // position inside its own window); the menu levels read it
        // as global (see `menu_levels`). Translate by the opener
        // window's content origin — a session with no window (the
        // shell, whose fullscreen surface sits at (0, 0)) keeps its
        // anchor: it is already global.
        let (x, y) = self.menu_anchor_global(session, x, y);
        // Phase C6: opening a menu closes the switcher and the
        // overview — the menu grab owns input from here, and the
        // overlays are mutually exclusive with it (the reverse is
        // true too: opening either closes the menu).
        self.switcher_cancel();
        self.overview_close();
        self.open_menu = Some(OpenMenu {
            menu_id: menu_id.to_string(),
            session: session.clone(),
            x,
            y,
            inline_items: None,
            hover: None,
            pressed: None,
            submenu: None,
            scroll_offset: 0,
            submenu_hover: None,
        });
        Ok(())
    }

    /// Open an ad-hoc popup with inline items at the anchor (bridge
    /// `menu-open`). The items are not registered: they live on the
    /// open menu itself, under the synthetic [`INLINE_MENU_ID`].
    pub fn open_menu_inline(&mut self, session: &SessionId, items: Vec<MenuItem>, x: i32, y: i32) {
        // Surface-local anchor → global (see `open_menu_by_id`):
        // app context menus send the pointer position inside their
        // own window; a session with no window keeps its anchor.
        let (x, y) = self.menu_anchor_global(session, x, y);
        // Phase C6: opening a menu closes the switcher and the
        // overview (see `open_menu_by_id`).
        self.switcher_cancel();
        self.overview_close();
        self.open_menu = Some(OpenMenu {
            menu_id: INLINE_MENU_ID.to_string(),
            session: session.clone(),
            x,
            y,
            inline_items: Some(items),
            hover: None,
            pressed: None,
            submenu: None,
            scroll_offset: 0,
            submenu_hover: None,
        });
    }

    /// The global origin of the opening session's window content
    /// (its surface location in the space), if the session has a
    /// mapped toplevel. `None` for the shell — its fullscreen layer
    /// surface sits at (0, 0) — and for a session with no window
    /// yet: their anchors are already global.
    fn menu_anchor_origin(&self, session: &SessionId) -> Option<Point<i32, Logical>> {
        let record = self
            .registry
            .records()
            .iter()
            .find(|record| &record.session == session)?;
        self.space.element_location(&record.window)
    }

    /// Translate a surface-local menu anchor into global space by
    /// the opener window's content origin. Apps send the pointer
    /// position inside their own surface (`Sevyn.openMenu` passes
    /// the event's local x/y straight through); Genesis places the
    /// menu from a global anchor (`menu_levels`), so without this
    /// a right-click at local (200, 300) in a window at (643, 226)
    /// opened the menu at global (200, 300) — up-left of the
    /// cursor, over the desktop or another window. A session with
    /// no window (the shell — system menu, dock menus) keeps its
    /// anchor: its surface is fullscreen at (0, 0).
    fn menu_anchor_global(&self, session: &SessionId, x: i32, y: i32) -> (i32, i32) {
        match self.menu_anchor_origin(session) {
            Some(origin) => {
                let global = translate_menu_anchor(Point::from((x, y)), origin);
                (global.x, global.y)
            }
            None => (x, y),
        }
    }

    /// Close the open menu without a pick (bridge `menu-close`). Only
    /// the session that opened it may close it; a close for another
    /// session's menu is a no-op. No event is emitted: the requester
    /// already knows (the click-away/Esc paths of M3 emit
    /// `menu-dismissed` instead). The rasterized buffers are dropped
    /// with the menu (M3: one per open chain level).
    pub fn close_open_menu(&mut self, session: &SessionId) {
        if self
            .open_menu
            .as_ref()
            .is_some_and(|open| &open.session == session)
        {
            if let Some(open) = self.open_menu.take() {
                Self::drop_menu_buffers(&mut self.menu_buffers, &open);
            }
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
        // Phase C14: the screen reader hears the same focus change
        // under its own event name (same dedupe as `focus-changed`).
        self.queue_accessibility_focus_event(focused);
    }

    /// Queue a `minimized-changed` bridge event for one window (gap
    /// unit 36). Called from `manager_set_minimized` — the funnel
    /// every minimize/restore path goes through (frame button,
    /// manager request, bridge `window-minimize`, activate /
    /// maximize / fullscreen / move / resize restoring first,
    /// switcher, overview, tiling) — plus the retained-state
    /// restore that recreates a window minimized, and the registry
    /// reconciliation when a minimized window closes
    /// (`minimized: false`, so the dock tile disappears). No
    /// dedupe: each call is a real state change (the unchanged
    /// path in `manager_set_minimized` does not call this).
    pub fn queue_minimized_changed_event(&mut self, surface_id: u64, minimized: bool) {
        let Some(record) = self.registry.get(surface_id) else {
            return;
        };
        let (session, app_id, title) = (
            record.session.to_string(),
            record.app_id.clone(),
            record.title.clone(),
        );
        self.queue_minimized_changed_event_for(&session, &app_id, &title, minimized);
    }

    /// Queue a `minimized-changed` event with explicit identity —
    /// for the metadata-change path, where the OLD app id's tile
    /// must be retired before the new one is announced.
    pub fn queue_minimized_changed_event_for(
        &mut self,
        session: &str,
        app_id: &str,
        title: &str,
        minimized: bool,
    ) {
        self.pending_bridge_events
            .push(minimized_changed_event(session, app_id, title, minimized));
    }

    /// Queue a `workspace-changed` bridge event (Phase C6). Called
    /// from `workspace_switch` — the one place a workspace change
    /// happens. No dedupe: a switch is an explicit user action, and
    /// the shell reads `current` + `count` from every event.
    pub fn queue_workspace_changed_event(&mut self, current: usize) {
        let count = self.workspaces.workspaces.len();
        self.pending_bridge_events
            .push(workspace_changed_event(current, count));
    }
}

// --- M3: input + dispatch -----------------------------------------------
//
// The menu state machine. The grabs in `grabs.rs` are thin adapters:
// pointer motion → [`GenesisState::menu_pointer_motion`], press →
// [`GenesisState::menu_pointer_press`], release →
// [`GenesisState::menu_pointer_release`], wheel →
// [`GenesisState::menu_pointer_axis`], keys →
// [`GenesisState::menu_key`]. The backends call
// [`GenesisState::poll_menu_hover`] once per iteration for the
// 300 ms submenu hover-open timer. Every path that closes the menu
// funnels through `take_open_menu` (which drops the chain's raster
// buffers); pick/dismiss queue their bridge events first.
// `keyboard_focus_id` never changes here — the menu is a grab, not
// a focus change — and the previously focused app regains the keys
// when the grab unsets.

/// One level of the open menu chain: its items, placed rect, and
/// live hover / pressed / scroll state. Top-first; the submenu
/// levels inherit the top level's width (`rect.size.w`). The rect
/// is in global space (placed against the outputs' union — see
/// `menu_levels`); `insert_menu_elements` clones the level with
/// the rect translated into one output's local space.
#[derive(Clone)]
struct MenuLevel {
    items: Vec<MenuItem>,
    rect: Rectangle<i32, Logical>,
    hover: Option<usize>,
    pressed: Option<usize>,
    scroll_offset: i32,
    cache_key: String,
}

/// The open chain's levels, top-first. Empty when no menu is open
/// or the registered menu is gone (it was cleared after the open —
/// the menu renders nothing that frame, and input has nothing to
/// hit). Each submenu's rect is placed from its parent row
/// (`place_submenu`); a submenu whose owning row is no longer
/// hovered ends the chain (the machine keeps the invariant that
/// an open child always belongs to its parent's hovered row).
fn menu_levels(state: &GenesisState, open: &OpenMenu) -> Vec<MenuLevel> {
    let Some((items, width)) = resolved_menu(state, open) else {
        return Vec::new();
    };
    let content_height = menu_content_height(&items);
    // P3 (extend): the anchor is in global space, so the rect is
    // placed against the union of the outputs, not the single
    // (0, 0)-based primary output — a menu anchored on the second
    // display clamps to the union, never off-screen, never shoved
    // onto the wrong display. Hit-testing reads these same levels
    // (`open_menu_levels`), so it stays in global space too. The
    // stored anchor IS global: `open_menu_by_id` /
    // `open_menu_inline` translate the opener's surface-local
    // anchor by its window origin first (a session with no window
    // — the shell — anchors at (0, 0) already).
    let rect = place_menu_in(
        Point::from((open.x, open.y)),
        width,
        content_height,
        state.union_rect(),
    );
    let mut levels = vec![MenuLevel {
        items,
        rect,
        hover: open.hover,
        pressed: open.pressed,
        scroll_offset: open.scroll_offset,
        cache_key: menu_level_cache_key(&open.menu_id, 0),
    }];
    let mut parent = open;
    let mut depth = 0;
    while let Some(child) = parent.submenu.as_deref() {
        depth += 1;
        let Some(hover) = parent.hover else {
            break;
        };
        let (parent_items, parent_rect, parent_scroll) = {
            let parent_level = &levels[depth - 1];
            (
                parent_level.items.clone(),
                parent_level.rect,
                parent_level.scroll_offset,
            )
        };
        let Some(row_item) = parent_items.get(hover) else {
            break;
        };
        let Some(sub_items) = row_item.submenu.clone() else {
            break;
        };
        let Some(row_rect) = menu_row_rect(parent_rect, &parent_items, parent_scroll, hover) else {
            break;
        };
        let content_height = menu_content_height(&sub_items);
        // P3 (extend): placed against the union, like the top
        // level — a submenu on the second display flips and
        // clamps against the union, not the primary output.
        let rect = place_submenu_in(
            parent_rect,
            row_rect.loc.y,
            width,
            content_height,
            state.union_rect(),
        );
        levels.push(MenuLevel {
            items: sub_items,
            rect,
            hover: child.hover,
            pressed: child.pressed,
            scroll_offset: child.scroll_offset,
            cache_key: menu_level_cache_key(&open.menu_id, depth),
        });
        parent = child;
    }
    levels
}

/// The first enabled (non-separator, non-disabled) row at or after
/// `from`, wrapping once. `None` when the menu has no enabled row.
fn next_enabled(items: &[MenuItem], from: usize) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    for step in 0..items.len() {
        let i = (from + step) % items.len();
        if !items[i].separator && !items[i].disabled {
            return Some(i);
        }
    }
    None
}

/// The first enabled row at or before `from`, wrapping once.
/// `None` when the menu has no enabled row.
fn prev_enabled(items: &[MenuItem], from: usize) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    for step in 0..items.len() {
        let i = (from + items.len() - step) % items.len();
        if !items[i].separator && !items[i].disabled {
            return Some(i);
        }
    }
    None
}

impl GenesisState {
    /// Drop the raster buffers of an open chain (the top id plus one
    /// `"{id}~{depth}"` key per submenu level — see
    /// `menu_level_cache_key`).
    fn drop_menu_buffers(buffers: &mut HashMap<String, CachedMenuBuffer>, open: &OpenMenu) {
        buffers.remove(&menu_level_cache_key(&open.menu_id, 0));
        let mut depth = 0;
        let mut level = open.submenu.as_deref();
        while let Some(child) = level {
            depth += 1;
            buffers.remove(&menu_level_cache_key(&open.menu_id, depth));
            level = child.submenu.as_deref();
        }
    }

    /// Take the open menu (if any) and drop its buffers. The shared
    /// close path for pick / dismiss; op closes (`menu-close`,
    /// `menu-clear`, session drop) take it the same way through
    /// `close_open_menu` / `clear_session_menus`. Phase C6: the
    /// switcher / overview open through it too (the overlays are
    /// mutually exclusive with the menu).
    pub(crate) fn take_open_menu(&mut self) -> Option<OpenMenu> {
        let open = self.open_menu.take()?;
        Self::drop_menu_buffers(&mut self.menu_buffers, &open);
        Some(open)
    }

    /// The open chain's levels, top-first (see `menu_levels`).
    /// Empty when no menu is open.
    fn open_menu_levels(&self) -> Vec<MenuLevel> {
        let Some(open) = self.open_menu.clone() else {
            return Vec::new();
        };
        menu_levels(self, &open)
    }

    /// Whether a point is inside any level of the open menu chain
    /// (M3). The hit-test's menu arm (see `input.rs`): the menu is
    /// topmost, so a point inside it hits the menu before any layer
    /// or window.
    pub fn menu_contains_point(&self, location: Point<f64, Logical>) -> bool {
        let point = Point::from((location.x as i32, location.y as i32));
        self.open_menu_levels()
            .iter()
            .any(|level| level.rect.contains(point))
    }

    /// The open chain's level at `depth`, mutably. `None` when the
    /// chain is shorter.
    fn open_menu_level_mut(&mut self, depth: usize) -> Option<&mut OpenMenu> {
        let mut level = self.open_menu.as_mut()?;
        for _ in 0..depth {
            level = level.submenu.as_deref_mut()?;
        }
        Some(level)
    }

    /// Queue a `menu-picked` event and close the menu. The `item`
    /// is the dispatch key; Genesis never executes actions (design
    /// §6.2). No-op when no menu is open.
    fn menu_pick(&mut self, item_id: &str) {
        let Some(open) = self.take_open_menu() else {
            return;
        };
        marker!("MENU PICKED menu={} item={}", open.menu_id, item_id);
        self.pending_bridge_events
            .push(menu_picked_event(&open.session, &open.menu_id, item_id));
        self.needs_redraw = true;
    }

    /// Queue a `menu-dismissed` event and close the menu (click-away,
    /// Esc, Tab). No-op when no menu is open.
    fn menu_dismiss(&mut self) {
        let Some(open) = self.take_open_menu() else {
            return;
        };
        marker!("MENU DISMISSED menu={}", open.menu_id);
        self.pending_bridge_events
            .push(menu_dismissed_event(&open.session, &open.menu_id));
        self.needs_redraw = true;
    }

    /// Open the submenu of `level`'s `row` (replacing any child it
    /// already has): the child carries the row's items as inline
    /// items, at the row's anchor. The parent's hover stays on the
    /// row; the child's hover starts unset (keyboard navigation
    /// sets it — see `menu_key`). No-op when the row has no submenu.
    fn open_submenu_at(&mut self, depth: usize, row: usize) {
        // Resolve everything from immutable state first: the row's
        // submenu items, the level's session/id, and the anchor
        // (parent rect + row rect).
        let levels = self.open_menu_levels();
        let Some(level) = levels.get(depth) else {
            return;
        };
        let Some(sub_items) = level.items.get(row).and_then(|item| item.submenu.clone()) else {
            return;
        };
        let Some((session, menu_id)) = ({
            let mut node = self.open_menu.as_ref();
            for _ in 0..depth {
                node = node.and_then(|open| open.submenu.as_deref());
            }
            node.map(|open| (open.session.clone(), open.menu_id.clone()))
        }) else {
            return;
        };
        let anchor: Point<i32, Logical> = levels
            .get(depth)
            .and_then(|level| {
                menu_row_rect(level.rect, &level.items, level.scroll_offset, row).map(|row_rect| {
                    Point::from((level.rect.loc.x + level.rect.size.w, row_rect.loc.y))
                })
            })
            .unwrap_or(Point::from((
                levels[depth].rect.loc.x,
                levels[depth].rect.loc.y,
            )));
        let top_menu_id = self
            .open_menu
            .as_ref()
            .map(|open| open.menu_id.clone())
            .unwrap_or_default();
        if let Some(level) = self.open_menu_level_mut(depth) {
            level.hover = Some(row);
            level.submenu_hover = None;
            level.submenu = Some(Box::new(OpenMenu {
                menu_id,
                session,
                x: anchor.x,
                y: anchor.y,
                inline_items: Some(sub_items),
                hover: None,
                pressed: None,
                submenu: None,
                scroll_offset: 0,
                submenu_hover: None,
            }));
        }
        marker!("MENU SUBMENU menu={top_menu_id} row={row}");
        self.needs_redraw = true;
    }

    /// Close the submenu chain at `depth` and below (the level at
    /// `depth` keeps its own state). No-op when the chain is
    /// shorter.
    fn close_submenu_at(&mut self, depth: usize) {
        let had_submenu = match self.open_menu_level_mut(depth) {
            Some(level) => {
                let had = level.submenu.take().is_some();
                level.submenu_hover = None;
                had
            }
            None => false,
        };
        if had_submenu {
            self.needs_redraw = true;
        }
    }

    /// Route pointer motion over the open menu: update the hovered
    /// row on the level under the pointer (deepest first — the
    /// submenu is above its parent), arm the 300 ms hover-open
    /// timer on a submenu row, and close a submenu when the pointer
    /// moves to another row of its parent (or onto a separator /
    /// the padding strip). The pointer leaving the menu entirely
    /// clears the hover but keeps the menu open — only a press,
    /// Esc, or Tab dismisses.
    pub fn menu_pointer_motion(&mut self, location: Point<f64, Logical>) {
        let levels = self.open_menu_levels();
        if levels.is_empty() {
            return;
        }
        let point = Point::from((location.x as i32, location.y as i32));
        let mut hit: Option<(usize, MenuZone)> = None;
        for (depth, level) in levels.iter().enumerate().rev() {
            if let Some(zone) =
                menu_zone_for_rect(level.rect, &level.items, level.scroll_offset, point)
            {
                hit = Some((depth, zone));
                break;
            }
        }
        let mut changed = false;
        match hit {
            Some((depth, MenuZone::Row(row) | MenuZone::SubmenuArrow(row))) => {
                // The hover moves to this level: deeper levels keep
                // their state only when this row owns the child.
                let child_row = levels
                    .get(depth)
                    .and_then(|level| level.hover)
                    .filter(|_| depth + 1 < levels.len());
                if depth + 1 < levels.len() && child_row != Some(row) {
                    // Moved to a different row of the parent: the
                    // open submenu belongs to another row — close it.
                    self.close_submenu_at(depth);
                    changed = true;
                }
                // Clear the hover on levels deeper than the hit
                // (the pointer is back on an ancestor — its submenu
                // keeps rendering, but no row is highlighted there).
                // The ancestors' hover is NEVER cleared here: the
                // hovered row of a parent owns its open submenu,
                // and clearing it would drop the child from the
                // chain (see `menu_levels`).
                for d in depth + 1..levels.len() {
                    if let Some(level) = self.open_menu_level_mut(d) {
                        if level.hover.take().is_some() {
                            changed = true;
                        }
                    }
                }
                let has_submenu = levels[depth].items[row].submenu.is_some();
                let disabled = levels[depth].items[row].disabled;
                if let Some(level) = self.open_menu_level_mut(depth) {
                    if level.hover != Some(row) {
                        level.hover = Some(row);
                        changed = true;
                    }
                    // Arm the hover-open timer on an enabled submenu
                    // row with no child open for it; disarm it
                    // everywhere else (a disabled row never opens).
                    if has_submenu && !disabled && level.submenu.is_none() {
                        if level.submenu_hover.map(|(r, _)| r) != Some(row) {
                            level.submenu_hover = Some((row, Instant::now()));
                        }
                    } else if level.submenu_hover.take().is_some() {
                        changed = true;
                    }
                }
            }
            Some((depth, MenuZone::Separator | MenuZone::Outside)) => {
                // A divider / the padding strip: no row is hovered
                // here, and a submenu owned by this level closes
                // (the pointer moved off its row).
                if depth + 1 < levels.len() {
                    self.close_submenu_at(depth);
                    changed = true;
                }
                if let Some(level) = self.open_menu_level_mut(depth) {
                    if level.hover.take().is_some() {
                        changed = true;
                    }
                    if level.submenu_hover.take().is_some() {
                        changed = true;
                    }
                }
            }
            None => {
                // Outside every level: clear the hover everywhere
                // and disarm the timer, but keep the menu open.
                for d in 0..levels.len() {
                    if let Some(level) = self.open_menu_level_mut(d) {
                        if level.hover.take().is_some() {
                            changed = true;
                        }
                        if level.submenu_hover.take().is_some() {
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            self.needs_redraw = true;
        }
    }

    /// Route a pointer press over the open menu. Returns true when
    /// the menu closed (pick or click-away dismiss) — the grab
    /// unsets itself then. A press on a row picks it (press-to-fire,
    /// like the frame buttons: a press-drag-off still picks); a
    /// press on a submenu row opens it instead (no pick); a press
    /// on a disabled row, a divider, or the padding strip does
    /// nothing; a press outside every level dismisses without a pick.
    pub fn menu_pointer_press(&mut self, location: Point<f64, Logical>) -> bool {
        let levels = self.open_menu_levels();
        if levels.is_empty() {
            return false;
        }
        let point = Point::from((location.x as i32, location.y as i32));
        for (depth, level) in levels.iter().enumerate().rev() {
            let Some(zone) =
                menu_zone_for_rect(level.rect, &level.items, level.scroll_offset, point)
            else {
                continue;
            };
            match zone {
                MenuZone::Row(row) | MenuZone::SubmenuArrow(row) => {
                    let item = &level.items[row];
                    if item.disabled {
                        return false;
                    }
                    if item.submenu.is_some() {
                        self.open_submenu_at(depth, row);
                        if let Some(level) = self.open_menu_level_mut(depth) {
                            level.pressed = Some(row);
                        }
                        self.needs_redraw = true;
                        return false;
                    }
                    let item_id = item.id.clone();
                    self.menu_pick(&item_id);
                    return true;
                }
                MenuZone::Separator | MenuZone::Outside => return false,
            }
        }
        self.menu_dismiss();
        true
    }

    /// Clear the pressed fill on every level (the press fired on
    /// press — the release only clears the visual).
    pub fn menu_pointer_release(&mut self) {
        let mut changed = false;
        let mut level = self.open_menu.as_mut();
        while let Some(open) = level {
            if open.pressed.take().is_some() {
                changed = true;
            }
            level = open.submenu.as_deref_mut();
        }
        if changed {
            self.needs_redraw = true;
        }
    }

    /// Route a wheel event over the open menu: scroll the level
    /// under the pointer by one row per `vertical` line (1.0 = one
    /// wheel notch — see `input.rs` `axis_amounts`, which turns a
    /// discrete wheel click into lines). A level that fits needs
    /// no scroll; the offset clamps to `content - placed`.
    pub fn menu_pointer_axis(&mut self, location: Point<f64, Logical>, vertical: f64) {
        let levels = self.open_menu_levels();
        if levels.is_empty() {
            return;
        }
        let point = Point::from((location.x as i32, location.y as i32));
        for (depth, level) in levels.iter().enumerate().rev() {
            if !level.rect.contains(point) {
                continue;
            }
            let content = menu_content_height(&level.items);
            let max = (content - level.rect.size.h).max(0);
            if max == 0 {
                return;
            }
            let delta = (vertical * MENU_ROW_HEIGHT as f64).round() as i32;
            let new = (level.scroll_offset + delta).clamp(0, max);
            if new != level.scroll_offset {
                if let Some(target) = self.open_menu_level_mut(depth) {
                    target.scroll_offset = new;
                }
                self.needs_redraw = true;
            }
            return;
        }
    }

    /// The pending submenu hover-open deadline, if any: the deepest
    /// level's hovered submenu row, plus `MENU_SUBMENU_HOVER_MS`.
    /// The backends arm their wakeup on it (see `drm.rs`).
    pub fn menu_hover_deadline(&self) -> Option<Instant> {
        let mut level = self.open_menu.as_ref()?;
        loop {
            if let Some((_, since)) = level.submenu_hover {
                return Some(since + std::time::Duration::from_millis(MENU_SUBMENU_HOVER_MS));
            }
            level = level.submenu.as_deref()?;
        }
    }

    /// Open any submenu whose hover delay has elapsed (the 300 ms
    /// hover-open timer). Called once per backend iteration — the
    /// nested loop ticks every 2 ms, the DRM loop wakes on its
    /// one-shot timer (see `drm.rs`). Returns true when a submenu
    /// opened.
    pub fn poll_menu_hover(&mut self) -> bool {
        let now = Instant::now();
        let mut depth = 0;
        let mut level = self.open_menu.as_ref();
        let mut pending: Option<(usize, usize)> = None;
        while let Some(open) = level {
            if let Some((row, since)) = open.submenu_hover {
                if now.duration_since(since)
                    >= std::time::Duration::from_millis(MENU_SUBMENU_HOVER_MS)
                {
                    pending = Some((depth, row));
                }
            }
            level = open.submenu.as_deref();
            depth += 1;
        }
        if let Some((depth, row)) = pending {
            self.open_submenu_at(depth, row);
            return true;
        }
        false
    }

    /// Route a key over the open menu. Returns true when the key
    /// was handled (the grab swallows it — it never reaches the app
    /// behind the menu). Down/Right moves the highlight to the next
    /// enabled item (wrapping, skipping disabled/separator rows),
    /// Up/Left to the previous; Enter/Space picks the highlighted
    /// item (or opens its submenu); Left inside a submenu closes
    /// it; Esc/Tab dismisses. This is the exact keyboard map the
    /// renderer `ContextMenu` already implements — the behavior is
    /// preserved, the owner moves to Genesis (design §5.2). False
    /// when no menu is open.
    pub fn menu_key(&mut self, keysym: smithay::input::keyboard::Keysym) -> bool {
        use smithay::input::keyboard::Keysym;
        let levels = self.open_menu_levels();
        if levels.is_empty() {
            return false;
        }
        // Keyboard navigation acts on the deepest level (the
        // submenu, when one is open).
        let depth = levels.len() - 1;
        let items = levels[depth].items.clone();
        let hover = levels[depth].hover;
        let rect_height = levels[depth].rect.size.h;
        let scroll = levels[depth].scroll_offset;
        match keysym {
            Keysym::Down | Keysym::Right => {
                let next = match hover {
                    Some(row) if row + 1 < items.len() => {
                        next_enabled(&items, row + 1).or_else(|| next_enabled(&items, 0))
                    }
                    _ => next_enabled(&items, 0),
                };
                if let Some(row) = next {
                    self.set_menu_hover(depth, row, &items, rect_height, scroll);
                }
                true
            }
            Keysym::Up | Keysym::Left => {
                // Left inside a submenu closes it (back to the
                // parent); anywhere else Left is "previous".
                if keysym == Keysym::Left && depth > 0 {
                    self.close_submenu_at(depth - 1);
                    self.needs_redraw = true;
                    return true;
                }
                let prev = match hover {
                    Some(row) if row > 0 => prev_enabled(&items, row - 1)
                        .or_else(|| prev_enabled(&items, items.len().saturating_sub(1))),
                    _ => prev_enabled(&items, items.len().saturating_sub(1)),
                };
                if let Some(row) = prev {
                    self.set_menu_hover(depth, row, &items, rect_height, scroll);
                }
                true
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                let Some(row) = hover else {
                    return true;
                };
                let Some(item) = items.get(row) else {
                    return true;
                };
                if item.disabled || item.separator {
                    return true;
                }
                if item.submenu.is_some() {
                    self.open_submenu_at(depth, row);
                    // The submenu opens with its first enabled row
                    // highlighted, so a second Enter picks it.
                    let child_items = items[row].submenu.clone().unwrap_or_default();
                    if let Some(first) = next_enabled(&child_items, 0) {
                        let child_height = {
                            let levels = self.open_menu_levels();
                            levels
                                .get(depth + 1)
                                .map(|level| level.rect.size.h)
                                .unwrap_or(0)
                        };
                        self.set_menu_hover(depth + 1, first, &child_items, child_height, 0);
                    }
                    return true;
                }
                let item_id = item.id.clone();
                self.menu_pick(&item_id);
                true
            }
            Keysym::Escape | Keysym::Tab | Keysym::ISO_Left_Tab => {
                self.menu_dismiss();
                true
            }
            _ => true,
        }
    }

    /// Set a level's hovered row, scrolling the level when the row
    /// is outside the visible area. The submenu hover timer is
    /// disarmed — keyboard navigation never opens a submenu on a
    /// timer (Enter opens it explicitly). A hover move onto another
    /// row of a level closes its open submenu: the child belongs to
    /// the previously hovered row (the pointer rule, applied to
    /// keys).
    fn set_menu_hover(
        &mut self,
        depth: usize,
        row: usize,
        items: &[MenuItem],
        placed_height: i32,
        scroll_offset: i32,
    ) {
        let new_scroll = scroll_offset_for_row(items, scroll_offset, placed_height, row);
        let had_child = self.open_menu_levels().len() > depth + 1;
        let prev_hover = self
            .open_menu_levels()
            .get(depth)
            .and_then(|level| level.hover);
        if let Some(level) = self.open_menu_level_mut(depth) {
            level.hover = Some(row);
            level.scroll_offset = new_scroll;
            level.submenu_hover = None;
        }
        if had_child && prev_hover != Some(row) {
            self.close_submenu_at(depth);
        }
        self.needs_redraw = true;
    }
}

/// The live menus, keyed by menu id, per bridge connection (session).
/// Kept free so the state fields in `server.rs` read as one line each.
pub type MenuStore = HashMap<SessionId, HashMap<String, Menu>>;

// --- Rendering (M2) --------------------------------------------------------
//
// The open menu is a [`MenuElement`] — a [`MemoryRenderBuffer`]
// rasterized on the CPU once per menu state and cached on the state
// (see [`CachedMenuBuffer`]), following the [`FrameElement`] pattern
// in `frame.rs`. The raster is a full rounded-rect fill of the dark
// surface over the placed menu rect, with the 1px edge ring along its
// outline, the rows (label, shortcut, checkmark, submenu arrow) and
// the separator rules. It is inserted at the FRONT of the element
// list — first in the list is topmost (see `frame.rs`'s doc on the
// frame insertion) — so the menu sits above every scene element
// (z 700; only dialogs 800 and the lock 900 sit above it, and the
// lock suppresses the menu outright).

/// The content height of a menu: padding on both ends plus one row
/// per item (28px an item, 9px a separator).
pub fn menu_content_height(items: &[MenuItem]) -> i32 {
    let rows: i32 = items
        .iter()
        .map(|item| {
            if item.separator {
                MENU_SEPARATOR_HEIGHT
            } else {
                MENU_ROW_HEIGHT
            }
        })
        .sum();
    MENU_PADDING * 2 + rows
}

/// A surface-local menu anchor plus the opener window's global
/// content origin is the global anchor. Pure function, unit-tested
/// below (`menu_anchor_translates_by_opener_window_origin`).
fn translate_menu_anchor(
    local: Point<i32, Logical>,
    origin: Point<i32, Logical>,
) -> Point<i32, Logical> {
    Point::from((local.x + origin.x, local.y + origin.y))
}

/// The placed rect for a menu anchored at `anchor` (a menu-bar
/// title's bottom edge, or the pointer for a context menu): top-left
/// at the anchor by default, flipped above it when it would run
/// past the bottom edge, clamped to the output on both axes, and
/// capped at 70% of the output height (manifest §5). Pure — the
/// unit tests pin every branch.
// Kept beside the union-aware form: this clone predates M3 (merged
// on main after this clone's base), and M3's hit-testing may call
// this (0, 0)-based form — deleting it risks breaking the merge.
// The render path uses `place_menu_in`.
#[allow(dead_code)]
pub fn place_menu(
    anchor: Point<i32, Logical>,
    width: i32,
    content_height: i32,
    output_size: Size<i32, Logical>,
) -> Rectangle<i32, Logical> {
    place_menu_in(
        anchor,
        width,
        content_height,
        Rectangle::new(Point::from((0, 0)), output_size),
    )
}

/// The placed rect for a menu anchored at `anchor`, inside `area` —
/// the same flip + clamp + max-height rules as [`place_menu`], but
/// against an arbitrary area instead of a (0, 0)-based output. P3
/// (extend): `area` is the union of the outputs, so a menu anchored
/// on the second display clamps to the union — never off-screen,
/// never shoved onto the wrong display. (An extend-left union
/// starts left of the origin, which a size-only clamp cannot
/// express — hence the rect form.)
pub fn place_menu_in(
    anchor: Point<i32, Logical>,
    width: i32,
    content_height: i32,
    area: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let max_height = (area.size.h as f64 * MENU_MAX_HEIGHT_FRACTION).floor() as i32;
    let height = content_height.min(max_height).max(0);
    let mut top = anchor.y;
    if top + height > area.loc.y + area.size.h {
        top = anchor.y - height;
    }
    if top < area.loc.y {
        top = area.loc.y;
    }
    let mut left = anchor.x;
    if left + width > area.loc.x + area.size.w {
        left = area.loc.x + area.size.w - width;
    }
    if left < area.loc.x {
        left = area.loc.x;
    }
    Rectangle::new(Point::from((left, top)), Size::from((width, height)))
}

// --- M3: hit-testing, submenu placement, scrolling -----------------------
//
// Pure functions, unit-tested below. The state machine
// (`menu_pointer_motion` / `menu_pointer_press` / `menu_key` /
// `poll_menu_hover` on `GenesisState`) reads them; the grabs in
// `grabs.rs` are thin adapters over the machine.

/// What a point inside a menu rect hit (design §5.2, the shape of
/// `frame_zone_for_rect` in `server.rs`). `None` when the point is
/// outside the menu rect — the caller then falls through to the
/// normal hit-test (a press outside the menu dismisses it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuZone {
    /// An item row (index into the menu's items).
    Row(usize),
    /// A divider row — no action, no hover.
    Separator,
    /// The `›` affordance on a row with a submenu (the rightmost
    /// 24 logical px of the row). Hovering or pressing it behaves
    /// exactly like the row itself; the zone exists so the
    /// hit-test names what the pointer is over.
    SubmenuArrow(usize),
    /// Inside the menu rect but on no row — the padding strip.
    Outside,
}

/// The rect of one row inside a placed menu rect, in output
/// coordinates: padding plus the heights of the rows above it,
/// shifted by the scroll offset. `None` when the index is out of
/// range. Rows above the visible area have a negative top (their
/// pixels clip in the rasterizer); rows below the placed height are
/// still returned (the caller decides whether they are visible).
/// Pure — the unit tests pin the arithmetic, including scrolling.
pub fn menu_row_rect(
    rect: Rectangle<i32, Logical>,
    items: &[MenuItem],
    scroll_offset: i32,
    index: usize,
) -> Option<Rectangle<i32, Logical>> {
    if index >= items.len() {
        return None;
    }
    let mut y = MENU_PADDING - scroll_offset;
    for item in items.iter().take(index) {
        y += if item.separator {
            MENU_SEPARATOR_HEIGHT
        } else {
            MENU_ROW_HEIGHT
        };
    }
    let height = if items[index].separator {
        MENU_SEPARATOR_HEIGHT
    } else {
        MENU_ROW_HEIGHT
    };
    Some(Rectangle::new(
        Point::from((rect.loc.x + MENU_PADDING, rect.loc.y + y)),
        Size::from((rect.size.w - 2 * MENU_PADDING, height)),
    ))
}

/// The zone of a point inside a placed menu rect: which row (or
/// divider, or submenu arrow), or `Outside` for the padding strip.
/// `None` when the point is outside the rect entirely. The scroll
/// offset shifts the rows, so a scrolled menu hit-tests its visible
/// rows — a point over a row that has scrolled out of view hits the
/// row now under the pointer, not the one that used to be there.
/// Pure — the unit tests pin every branch.
pub fn menu_zone_for_rect(
    rect: Rectangle<i32, Logical>,
    items: &[MenuItem],
    scroll_offset: i32,
    location: Point<i32, Logical>,
) -> Option<MenuZone> {
    if !rect.contains(location) {
        return None;
    }
    let mut y = MENU_PADDING - scroll_offset;
    for (i, item) in items.iter().enumerate() {
        let height = if item.separator {
            MENU_SEPARATOR_HEIGHT
        } else {
            MENU_ROW_HEIGHT
        };
        let row_top = rect.loc.y + y;
        let row_bottom = row_top + height;
        if location.y >= row_top && location.y < row_bottom {
            if item.separator {
                return Some(MenuZone::Separator);
            }
            // The submenu arrow is the rightmost 24px of the row
            // (the glyph itself is right-aligned at W-14).
            if item.submenu.is_some() && location.x >= rect.loc.x + rect.size.w - MENU_PADDING - 24
            {
                return Some(MenuZone::SubmenuArrow(i));
            }
            return Some(MenuZone::Row(i));
        }
        y += height;
    }
    Some(MenuZone::Outside)
}

/// The placed rect for a submenu: to the right of its parent row
/// by default, flipped to the parent's left when it would run past
/// the right edge, clamped vertically to the output, and capped at
/// 70% of the output height (the same cap as `place_menu`).
/// `row_y` is the row's top in output coordinates (see
/// `menu_row_rect`). Pure — the unit tests pin every branch.
// Kept beside the union-aware form, like `place_menu` beside
// `place_menu_in`: the single-output form for the (0, 0)-based
// output. The render path uses `place_submenu_in`.
#[allow(dead_code)]
pub fn place_submenu(
    parent_rect: Rectangle<i32, Logical>,
    row_y: i32,
    width: i32,
    content_height: i32,
    output_size: Size<i32, Logical>,
) -> Rectangle<i32, Logical> {
    place_submenu_in(
        parent_rect,
        row_y,
        width,
        content_height,
        Rectangle::new(Point::from((0, 0)), output_size),
    )
}

/// The placed rect for a submenu inside `area` — the same flip +
/// clamp + max-height rules as [`place_submenu`], but against an
/// arbitrary area instead of a (0, 0)-based output. P3 (extend):
/// `area` is the union of the outputs, so a submenu anchored on
/// the second display flips and clamps against the union. (An
/// extend-left union starts left of the origin, which a size-only
/// clamp cannot express — hence the rect form.)
pub fn place_submenu_in(
    parent_rect: Rectangle<i32, Logical>,
    row_y: i32,
    width: i32,
    content_height: i32,
    area: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let max_height = (area.size.h as f64 * MENU_MAX_HEIGHT_FRACTION).floor() as i32;
    let height = content_height.min(max_height).max(0);
    let mut left = parent_rect.loc.x + parent_rect.size.w;
    if left + width > area.loc.x + area.size.w {
        left = parent_rect.loc.x - width;
    }
    if left < area.loc.x {
        left = area.loc.x;
    }
    let mut top = row_y;
    if top + height > area.loc.y + area.size.h {
        top = area.loc.y + area.size.h - height;
    }
    if top < area.loc.y {
        top = area.loc.y;
    }
    Rectangle::new(Point::from((left, top)), Size::from((width, height)))
}

/// The scroll offset that keeps `index` fully visible inside a
/// placed menu of `height`: unchanged when the row is already
/// visible, moved to the row's top when it is above the viewport,
/// or to the row's bottom when it is below it. Pure.
pub fn scroll_offset_for_row(
    items: &[MenuItem],
    scroll_offset: i32,
    placed_height: i32,
    index: usize,
) -> i32 {
    let Some(row) = menu_row_rect(
        // The width is a dummy: only the row's y is used, and the
        // width must be at least the padding so the rect builds
        // (width 0 would go negative: `w - 2 * MENU_PADDING`).
        Rectangle::new(
            Point::from((0, 0)),
            Size::from((2 * MENU_PADDING, placed_height)),
        ),
        items,
        scroll_offset,
        index,
    ) else {
        return scroll_offset;
    };
    let top = MENU_PADDING;
    let bottom = placed_height - MENU_PADDING;
    if row.loc.y < top {
        scroll_offset + (row.loc.y - top)
    } else if row.loc.y + row.size.h > bottom {
        scroll_offset + (row.loc.y + row.size.h - bottom)
    } else {
        scroll_offset
    }
    .max(0)
}

/// The raster-cache key for one level of the open menu chain: the
/// menu id itself for the top level, `"{menu_id}~{depth}"` for a
/// submenu at `depth` (1-based). One buffer per level — the levels
/// rasterize independently (each level's key covers its own items /
/// hover / pressed / scroll), so a hover move in one level never
/// re-rasterizes another.
pub fn menu_level_cache_key(menu_id: &str, depth: usize) -> String {
    if depth == 0 {
        menu_id.to_string()
    } else {
        format!("{menu_id}~{depth}")
    }
}

/// Everything the menu's pixels depend on (M2). The buffer is
/// re-rasterized only when the key changes — a hover move
/// re-rasterizes (the hover fill moves), the same cost profile as
/// the frame cache (re-rasterized on state change, not per frame).
/// Each open chain level has its OWN buffer and key (see
/// `menu_level_cache_key`): the chain is not in the key, because a
/// level's pixels never depend on another level's state. `pressed`
/// renders identically to hover in M2 (the same violet fill — no
/// distinct pressed visual in the manifest), but it is in the key so
/// a future pressed visual cannot go stale, at the cost of one
/// re-rasterization on press/release. `scroll_offset` is in the key
/// (M3): scrolling re-rasterizes the level from its new offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuKey {
    pub menu_id: String,
    pub items: Vec<MenuItem>,
    pub width: i32,
    pub height: i32,
    pub scale: i32,
    pub hover: Option<usize>,
    pub pressed: Option<usize>,
    pub scroll_offset: i32,
    /// Phase C14: high contrast changes the surface, the muted
    /// text, the separator, and the accent — a toggle must
    /// re-raster even when everything else matches.
    pub high_contrast: bool,
    /// Gap fill 3: the light/dark variant + accent — an appearance
    /// change must re-raster even when everything else matches.
    pub appearance: MenuAppearance,
}

/// One cached rasterized menu, keyed by [`MenuKey`], stored in
/// `GenesisState::menu_buffers` under the menu id.
pub struct CachedMenuBuffer {
    key: MenuKey,
    buffer: MemoryRenderBuffer,
}

/// One rendered menu: the cached [`MemoryRenderBuffer`] as a
/// [`RenderElement`], following the `FrameElement` pattern in
/// `frame.rs`.
pub struct MenuElement {
    inner: MemoryRenderBufferRenderElement<GlesRenderer>,
}

impl MenuElement {
    fn new(inner: MemoryRenderBufferRenderElement<GlesRenderer>) -> Self {
        Self { inner }
    }
}

impl Element for MenuElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> smithay::backend::renderer::utils::CommitCounter {
        self.inner.current_commit()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<smithay::backend::renderer::utils::CommitCounter>,
    ) -> smithay::backend::renderer::utils::DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(
        &self,
        _scale: Scale<f64>,
    ) -> smithay::backend::renderer::utils::OpaqueRegions<i32, Physical> {
        self.inner.opaque_regions(_scale)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for MenuElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        self.inner.draw(frame, src, dst, damage, opaque_regions)
    }
}

/// The opaque regions of a menu buffer: the rect minus the four
/// corner squares (the radius-8 arc passes through them, so they
/// are only partly opaque — claiming them would hide the wallpaper
/// underneath the rounded corners from the damage tracker). Three
/// rects: top band, middle band, bottom band — the same shape as
/// the frame's `opaque_regions` in `frame.rs`.
fn menu_opaque_regions(size: Size<i32, Logical>, scale: i32) -> Vec<Rectangle<i32, Buffer>> {
    let r = MENU_RADIUS * scale;
    let w = size.w * scale;
    let h = size.h * scale;
    [
        Rectangle::new(Point::from((r, 0)), Size::from((w - 2 * r, r))),
        Rectangle::new(Point::from((0, r)), Size::from((w, h - 2 * r))),
        Rectangle::new(Point::from((r, h - r)), Size::from((w - 2 * r, r))),
    ]
    .into_iter()
    .filter(|rect| rect.size.w > 0 && rect.size.h > 0)
    .collect()
}

/// Set the pixel at (x, y) to `color` (opaque). Out-of-bounds
/// pixels are skipped. Pixels are [B, G, R, A]; the color is [R, G, B].
fn set_pixel(pixels: &mut [u8], buf_w: i32, buf_h: i32, x: i32, y: i32, color: [u8; 3]) {
    if x < 0 || y < 0 || x >= buf_w || y >= buf_h {
        return;
    }
    let off = ((y * buf_w + x) * 4) as usize;
    pixels[off] = color[2];
    pixels[off + 1] = color[1];
    pixels[off + 2] = color[0];
    pixels[off + 3] = 255;
}

/// Blend `color` over the pixel at (x, y) at coverage `a` (0..1),
/// leaving the alpha channel untouched (the fill lands on the
/// opaque surface). Out-of-bounds pixels are skipped.
fn blend_pixel(pixels: &mut [u8], buf_w: i32, buf_h: i32, x: i32, y: i32, color: [u8; 3], a: f32) {
    if x < 0 || y < 0 || x >= buf_w || y >= buf_h || a <= 0.0 {
        return;
    }
    let off = ((y * buf_w + x) * 4) as usize;
    pixels[off] = crate::text::blend_channel(color[2], a, pixels[off]);
    pixels[off + 1] = crate::text::blend_channel(color[1], a, pixels[off + 1]);
    pixels[off + 2] = crate::text::blend_channel(color[0], a, pixels[off + 2]);
}

/// Fill an axis-aligned rect (buffer pixels) with `color` (opaque).
fn fill_rect(
    pixels: &mut [u8],
    buf_w: i32,
    buf_h: i32,
    rect: Rectangle<i32, Buffer>,
    color: [u8; 3],
) {
    for row in rect.loc.y..(rect.loc.y + rect.size.h) {
        for col in rect.loc.x..(rect.loc.x + rect.size.w) {
            set_pixel(pixels, buf_w, buf_h, col, row, color);
        }
    }
}

/// Fill a rounded rect (buffer pixels) with `color`, blended over
/// the existing pixels at the AA coverage (the alpha channel is
/// untouched — the fill lands on the opaque surface).
fn fill_rounded_rect(
    pixels: &mut [u8],
    buf_w: i32,
    buf_h: i32,
    rect: Rectangle<i32, Buffer>,
    radius: f32,
    color: [u8; 3],
) {
    let rect_f = Rectangle::<f32, Buffer>::new(
        Point::from((rect.loc.x as f32, rect.loc.y as f32)),
        Size::from((rect.size.w as f32, rect.size.h as f32)),
    );
    for row in rect.loc.y..(rect.loc.y + rect.size.h) {
        for col in rect.loc.x..(rect.loc.x + rect.size.w) {
            let cov =
                crate::frame::rounded_rect_cov(col as f32 + 0.5, row as f32 + 0.5, rect_f, radius);
            if cov > 0.0 {
                blend_pixel(pixels, buf_w, buf_h, col, row, color, cov);
            }
        }
    }
}

/// Rasterize one menu into `[B, G, R, A]` buffer pixels (the
/// `frame.rs` convention), at `scale`, in logical `size`. The
/// surface is a rounded-rect fill of the dark surface with the 1px
/// edge ring (the outer coverage minus the inner coverage, blended
/// white at 0x14 — the same hairline as the frame's ring, smoothed
/// over the AA edge); then the rows, top to bottom, from
/// `scroll_offset` (M3: a menu taller than its placed height
/// scrolls — rows above the offset are clipped by the pixel
/// bounds checks, rows below the placed height are cut).
/// The per-render menu state: which row is hovered/pressed, the
/// scroll offset, and whether high contrast is on (C14). Bundled
/// so `rasterize_menu` stays under clippy's argument limit.
struct MenuRenderOptions {
    hover: Option<usize>,
    pressed: Option<usize>,
    scroll_offset: i32,
    high_contrast: bool,
    appearance: MenuAppearance,
}

/// `hover` is the highlighted row (M3); `pressed` renders the same
/// violet fill as hover in M2.
fn rasterize_menu(
    items: &[MenuItem],
    size: Size<i32, Logical>,
    scale: i32,
    text: &MenuText,
    opts: &MenuRenderOptions,
) -> Vec<u8> {
    let MenuRenderOptions {
        hover,
        pressed,
        scroll_offset,
        high_contrast,
        appearance,
    } = *opts;
    let s = scale as f32;
    let buf_w = size.w * scale;
    let buf_h = size.h * scale;
    let mut pixels = vec![0u8; (buf_w * buf_h * 4).max(0) as usize];
    if buf_w <= 0 || buf_h <= 0 {
        return pixels;
    }

    // The palette resolves once, here: high contrast (C14) over
    // the Shell's light/dark + accent appearance (gap fill 3).
    let palette = appearance.palette(high_contrast);
    let surface = palette.surface;
    let text_primary = palette.text_primary;
    let muted = palette.muted;
    let separator = palette.separator;
    let accent_fill = palette.accent_fill;
    let accent_on_fill = palette.accent_on_fill;
    let checkmark = palette.checkmark;
    let ring_alpha = palette.ring_alpha;

    // --- The surface + edge ring ---
    // Fast path (as the frame's rasterizer): the fill is flat
    // everywhere except the perimeter band (the rounded corners' AA
    // fade and the ring along the outer edge). Interior pixels are
    // the surface color at full alpha, exactly as the SDF computes
    // them — the raster unit tests assert the exact pixels, so any
    // drift here fails them.
    let outer = Rectangle::<f32, Buffer>::new(
        Point::from((0.0, 0.0)),
        Size::from((buf_w as f32, buf_h as f32)),
    );
    let inner = Rectangle::<f32, Buffer>::new(
        Point::from((s, s)),
        Size::from(((buf_w as f32) - 2.0 * s, (buf_h as f32) - 2.0 * s)),
    );
    let r_outer = MENU_RADIUS as f32 * s;
    let r_inner = (MENU_RADIUS - 1).max(0) as f32 * s;
    let band = r_outer;
    for y in 0..buf_h {
        for x in 0..buf_w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let (rgb, alpha) =
                if px < band || px >= buf_w as f32 - band || py < band || py >= buf_h as f32 - band
                {
                    let cov = crate::frame::rounded_rect_cov(px, py, outer, r_outer);
                    if cov <= 0.0 {
                        continue;
                    }
                    let ring = (cov - crate::frame::rounded_rect_cov(px, py, inner, r_inner))
                        .clamp(0.0, 1.0)
                        * ring_alpha;
                    let mut rgb = surface;
                    if ring > 0.0 {
                        rgb = [
                            crate::text::blend_channel(palette.ring[0], ring, rgb[0]),
                            crate::text::blend_channel(palette.ring[1], ring, rgb[1]),
                            crate::text::blend_channel(palette.ring[2], ring, rgb[2]),
                        ];
                    }
                    (rgb, (cov * 255.0).round() as u8)
                } else {
                    (surface, 255)
                };
            let off = ((y * buf_w + x) * 4) as usize;
            pixels[off] = rgb[2];
            pixels[off + 1] = rgb[1];
            pixels[off + 2] = rgb[0];
            pixels[off + 3] = alpha;
        }
    }

    // --- The rows, top to bottom (from the scroll offset, M3) ---
    // Row layout (from `v2/rn/renderer/context-menu.js`, the wire
    // format's source): row height 28, radius 6, paddingLeft/Right
    // = labelPadX (10). The icon/checkmark lives in a 20px slot
    // left of the label (the label starts at 14, or 34 when the
    // slot is occupied); the shortcut is right-aligned at W-14, the
    // submenu arrow `›` right-aligned at W-14 (a shortcut ends
    // before the arrow: arrow width + 6 gap); the label is
    // truncated with "…" to fit. Slot precedence: checked wins
    // over icon.
    let mut row_y = MENU_PADDING - scroll_offset;
    for (i, item) in items.iter().enumerate() {
        if row_y >= size.h - MENU_PADDING {
            break; // no more rows fit in the content area (M3 scrolls)
        }
        if item.separator {
            // The rule spans the content width at the row's vertical
            // center (4px margin + 1px rule + 4px margin).
            fill_rect(
                &mut pixels,
                buf_w,
                buf_h,
                Rectangle::new(
                    Point::from((MENU_PADDING * scale, (row_y + 4) * scale)),
                    Size::from(((size.w - 2 * MENU_PADDING) * scale, scale)),
                ),
                separator,
            );
            row_y += MENU_SEPARATOR_HEIGHT;
            continue;
        }
        let hovered = hover == Some(i) || pressed == Some(i);
        if hovered && !item.disabled {
            fill_rounded_rect(
                &mut pixels,
                buf_w,
                buf_h,
                Rectangle::new(
                    Point::from((MENU_PADDING * scale, row_y * scale)),
                    Size::from(((size.w - 2 * MENU_PADDING) * scale, MENU_ROW_HEIGHT * scale)),
                ),
                MENU_ROW_RADIUS as f32 * s,
                accent_fill,
            );
        }
        let label_color = if hovered {
            accent_on_fill
        } else if item.disabled {
            muted
        } else {
            text_primary
        };
        let label_baseline =
            row_y as f32 + text.baseline_offset(MENU_LABEL_PX, MENU_ROW_HEIGHT as f32);
        let shortcut_baseline =
            row_y as f32 + text.baseline_offset(MENU_SHORTCUT_PX, MENU_ROW_HEIGHT as f32);
        // The slot glyph: checked wins over icon, centered in the
        // 20px slot.
        let slot_occupied = item.checked || item.icon.is_some();
        if item.checked {
            let glyph = "✓";
            let glyph_w = text.measure(glyph, MENU_LABEL_PX);
            let glyph_x =
                (MENU_PADDING + MENU_LABEL_PAD_X) as f32 + (MENU_ICON_SLOT as f32 - glyph_w) / 2.0;
            let color = if hovered {
                accent_on_fill
            } else if item.disabled {
                muted
            } else {
                checkmark
            };
            text.draw_line(
                &mut pixels,
                buf_w,
                buf_h,
                glyph,
                MENU_LABEL_PX * s,
                glyph_x * s,
                label_baseline * s,
                color,
            );
        } else if let Some(icon) = &item.icon {
            let glyph_w = text.measure(icon, MENU_LABEL_PX);
            let glyph_x =
                (MENU_PADDING + MENU_LABEL_PAD_X) as f32 + (MENU_ICON_SLOT as f32 - glyph_w) / 2.0;
            text.draw_line(
                &mut pixels,
                buf_w,
                buf_h,
                icon,
                MENU_LABEL_PX * s,
                glyph_x * s,
                label_baseline * s,
                label_color,
            );
        }
        // The right side: the submenu arrow is the rightmost,
        // right-aligned at W-14; a shortcut ends before it (arrow
        // width + 6 gap). The label is truncated to end 6px before
        // the right block.
        let mut right_edge = (size.w - MENU_PADDING - MENU_LABEL_PAD_X) as f32;
        if item.submenu.is_some() {
            let arrow_w = text.measure("›", MENU_LABEL_PX);
            let arrow_x = right_edge - arrow_w;
            text.draw_line(
                &mut pixels,
                buf_w,
                buf_h,
                "›",
                MENU_LABEL_PX * s,
                arrow_x * s,
                label_baseline * s,
                label_color,
            );
            right_edge = arrow_x - 6.0;
        }
        if let Some(shortcut) = &item.shortcut {
            let shortcut_w = text.measure(shortcut, MENU_SHORTCUT_PX);
            let shortcut_x = right_edge - shortcut_w;
            let color = if hovered { accent_on_fill } else { muted };
            text.draw_line(
                &mut pixels,
                buf_w,
                buf_h,
                shortcut,
                MENU_SHORTCUT_PX * s,
                shortcut_x * s,
                shortcut_baseline * s,
                color,
            );
            right_edge = shortcut_x - 6.0;
        }
        let label_x =
            MENU_PADDING + MENU_LABEL_PAD_X + if slot_occupied { MENU_ICON_SLOT } else { 0 };
        let label_max = right_edge - label_x as f32;
        let label = text.truncate(&item.label, label_max, MENU_LABEL_PX);
        text.draw_line(
            &mut pixels,
            buf_w,
            buf_h,
            &label,
            MENU_LABEL_PX * s,
            label_x as f32 * s,
            label_baseline * s,
            label_color,
        );
        row_y += MENU_ROW_HEIGHT;
    }
    pixels
}

/// The open menu's items and render width: inline items (with the
/// default width — an ad-hoc popup carries no registered menu to
/// hold a width override) or the registered menu from the store
/// (re-registering re-renders an open dropdown from the new tree).
/// `None` when the registered menu is gone (it was cleared after
/// the open — the menu renders nothing that frame).
fn resolved_menu(state: &GenesisState, open: &OpenMenu) -> Option<(Vec<MenuItem>, i32)> {
    if let Some(items) = &open.inline_items {
        return Some((items.clone(), MENU_WIDTH));
    }
    state
        .menus
        .get(&open.session)?
        .get(&open.menu_id)
        .map(|menu| (menu.items.clone(), menu.clamped_width()))
}

/// Build (or reuse from the cache) one chain level's element, or
/// `None` when the buffer import fails — the caller keeps rendering
/// without the menu that frame and retries next frame. Mirrors
/// `frame_element` in `frame.rs`. The level carries its cache key,
/// items, rect, and live hover / pressed / scroll state (see
/// `menu_level_cache_key`).
fn menu_element(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    level: &MenuLevel,
    menu_id: &str,
    scale: f64,
) -> Option<MenuElement> {
    let cache_key = level.cache_key.as_str();
    let items = level.items.as_slice();
    let rect = level.rect;
    let hover = level.hover;
    let pressed = level.pressed;
    let scroll_offset = level.scroll_offset;
    // C3: the buffer is rasterized at the ceiling of the
    // fractional scale (the cache key names that raster scale);
    // the element is placed at the fractional factor below.
    let raster = crate::display::raster_scale(scale);
    let key = MenuKey {
        menu_id: menu_id.to_string(),
        items: items.to_vec(),
        width: rect.size.w,
        height: rect.size.h,
        scale: raster,
        hover,
        pressed,
        scroll_offset,
        high_contrast: state.accessibility.high_contrast,
        appearance: state.menu_appearance,
    };
    let buffer = match state.menu_buffers.get(cache_key) {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            let pixels = rasterize_menu(
                items,
                rect.size,
                raster,
                &state.menu_text,
                &MenuRenderOptions {
                    hover,
                    pressed,
                    scroll_offset,
                    high_contrast: state.accessibility.high_contrast,
                    appearance: state.menu_appearance,
                },
            );
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                Size::from((rect.size.w * raster, rect.size.h * raster)),
                raster,
                Transform::Normal,
                Some(menu_opaque_regions(rect.size, raster)),
            );
            state.menu_buffers.insert(
                cache_key.to_string(),
                CachedMenuBuffer {
                    buffer: buffer.clone(),
                    key,
                },
            );
            buffer
        }
    };
    let location =
        Point::<f64, Physical>::from((rect.loc.x as f64 * scale, rect.loc.y as f64 * scale));
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        location,
        &buffer,
        None,
        None,
        Some(rect.size),
        Kind::Unspecified,
    )
    .ok()
    .map(MenuElement::new)
}

/// Insert the open menu chain's elements at the FRONT of the scene's
/// element list — first in the list is topmost (see `frame.rs`'s
/// doc on the frame insertion), so the menu sits above every scene
/// element, and each submenu sits above its parent. Called from both
/// backends' collect functions, after `insert_frame_elements` (the
/// menu is above the frames). No menu renders when locked (the lock
/// screen is topmost), when no menu is open, when the registered
/// menu is gone, or when the placed rect is degenerate. The cache is
/// pruned to the open chain's keys, so it holds at most one buffer
/// per open level. P3 (extend): the levels are placed in global
/// space, so each level is translated into this output's local
/// space and skipped when it does not overlap this output.
pub fn insert_menu_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    elements: Vec<E>,
    scale: f64,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<E>
where
    E: Element + From<MenuElement>,
{
    let Some(open) = state.open_menu.clone() else {
        return elements;
    };
    if state.is_locked() {
        return elements;
    }
    let levels = menu_levels(state, &open);
    if levels.is_empty() {
        return elements;
    }
    let keys: Vec<String> = levels.iter().map(|level| level.cache_key.clone()).collect();
    state
        .menu_buffers
        .retain(|id, _| keys.iter().any(|key| key == id));
    let mut menu_elements = Vec::with_capacity(levels.len());
    for level in &levels {
        if level.rect.size.w <= 0 || level.rect.size.h <= 0 {
            continue;
        }
        // P3: the levels are placed in global space (clamped to
        // the union of the outputs) — translate into this output's
        // local space. A level anchored on the other display does
        // not belong in this output's scene at all. The cache key
        // and the raster depend on size, not location, so the
        // translated clone reuses the same buffer.
        let local = Rectangle::new(level.rect.loc - output_geo.loc, level.rect.size);
        let local_area = Rectangle::new(Point::from((0, 0)), output_geo.size);
        if !local.overlaps(local_area) {
            continue;
        }
        let local_level = MenuLevel {
            rect: local,
            ..level.clone()
        };
        let Some(element) = menu_element(state, renderer, &local_level, &open.menu_id, scale)
        else {
            continue;
        };
        menu_elements.push(E::from(element));
    }
    // The list is front-to-back: the deepest submenu is drawn last
    // (topmost), so it goes first — the levels are top-first, the
    // elements go in reverse.
    let mut out = Vec::with_capacity(elements.len() + menu_elements.len());
    out.extend(menu_elements.into_iter().rev());
    out.extend(elements);
    out
}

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
        // Gap unit 36: minimized-changed carries the same identity
        // shape plus the new minimized state.
        let minimized: serde_json::Value = serde_json::from_str(&minimized_changed_event(
            "runtime:123",
            "files",
            "Files",
            true,
        ))
        .unwrap();
        assert_eq!(minimized["v"], 1);
        assert_eq!(minimized["event"], "minimized-changed");
        assert_eq!(minimized["session"], "runtime:123");
        assert_eq!(minimized["app_id"], "files");
        assert_eq!(minimized["title"], "Files");
        assert_eq!(minimized["minimized"], true);
        let restored: serde_json::Value = serde_json::from_str(&minimized_changed_event(
            "runtime:123",
            "files",
            "Files",
            false,
        ))
        .unwrap();
        assert_eq!(restored["minimized"], false);
    }

    // --- M2: placement + rasterizer ---

    /// The C6 capture-check menu: Open / Save / separator / Quit.
    fn test_menu_items() -> Vec<MenuItem> {
        vec![
            item("open"),
            item("save"),
            MenuItem {
                id: String::new(),
                label: String::new(),
                icon: None,
                shortcut: None,
                checked: false,
                disabled: false,
                separator: true,
                submenu: None,
            },
            item("quit"),
        ]
    }

    /// Rasterize items at scale 1 with the real bundled font, and
    /// return the buffer plus its logical size.
    fn menu_pixels(
        items: &[MenuItem],
        width: i32,
        height: i32,
        hover: Option<usize>,
    ) -> (Vec<u8>, i32, i32) {
        menu_pixels_scrolled(items, width, height, hover, 0)
    }

    /// The scrolled variant: `scroll_offset` shifts the rows (M3).
    fn menu_pixels_scrolled(
        items: &[MenuItem],
        width: i32,
        height: i32,
        hover: Option<usize>,
        scroll_offset: i32,
    ) -> (Vec<u8>, i32, i32) {
        let text = MenuText::load();
        assert!(text.available(), "bundled DejaVuSans failed to parse");
        let pixels = rasterize_menu(
            items,
            Size::from((width, height)),
            1,
            &text,
            &MenuRenderOptions {
                hover,
                pressed: None,
                scroll_offset,
                high_contrast: false,
                appearance: MenuAppearance::default(),
            },
        );
        (pixels, width, height)
    }

    /// The [B, G, R, A] pixel at (x, y) in a rasterized menu buffer.
    fn pixel(pixels: &[u8], buf_w: i32, x: i32, y: i32) -> [u8; 4] {
        let off = ((y * buf_w + x) * 4) as usize;
        [
            pixels[off],
            pixels[off + 1],
            pixels[off + 2],
            pixels[off + 3],
        ]
    }

    /// Count the pixels in a rect that differ from `color` (a
    /// text-presence probe: the label glyphs are the only thing
    /// that differs from the surface there).
    fn count_not(
        pixels: &[u8],
        buf_w: i32,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: [u8; 4],
    ) -> usize {
        let mut count = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                if pixel(pixels, buf_w, x, y) != color {
                    count += 1;
                }
            }
        }
        count
    }

    #[test]
    fn placement_opens_below_and_clamps() {
        let output = Size::from((1280, 800));
        // Default: top-left at the anchor (below it).
        let rect = place_menu(Point::from((900, 100)), 220, 101, output);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((900, 100)), Size::from((220, 101)))
        );
        // Flip: past the bottom edge, it opens above the anchor.
        let rect = place_menu(Point::from((900, 750)), 220, 101, output);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((900, 649)), Size::from((220, 101)))
        );
        // Horizontal clamp: past the right edge, it shifts left.
        let rect = place_menu(Point::from((1200, 100)), 220, 101, output);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((1060, 100)), Size::from((220, 101)))
        );
        // Max height: 70% of the output, rows from the top.
        let rect = place_menu(Point::from((10, 10)), 220, 700, output);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((10, 10)), Size::from((220, 560)))
        );
        // Flip then clamp: above the anchor would go negative.
        let small = Size::from((1280, 500));
        let rect = place_menu(Point::from((100, 200)), 220, 600, small);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((100, 0)), Size::from((220, 350)))
        );
        // Narrower than the menu: clamped to the left edge.
        let narrow = Size::from((100, 800));
        let rect = place_menu(Point::from((50, 100)), 220, 101, narrow);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((0, 100)), Size::from((220, 101)))
        );
    }

    #[test]
    fn placement_in_extend_union_clamps_to_the_union() {
        // Extend-right: the union spans both outputs, origin (0, 0).
        // A menu anchored on the second display stays there — the
        // old size-only clamp would have shoved it onto the primary.
        let union = Rectangle::new(Point::from((0, 0)), Size::from((3840, 1080)));
        let rect = place_menu_in(Point::from((3700, 100)), 220, 101, union);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((3620, 100)), Size::from((220, 101)))
        );
        // Extend-left: the union starts left of the origin. A menu
        // anchored on the second display stays there — the old
        // size-only clamp would have shoved it onto the primary.
        let union = Rectangle::new(Point::from((-1920, 0)), Size::from((3840, 1080)));
        let rect = place_menu_in(Point::from((-1800, 100)), 220, 101, union);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((-1800, 100)), Size::from((220, 101)))
        );
        // Anchored outside the union's left edge, the menu clamps
        // to that edge — not to x=0.
        let rect = place_menu_in(Point::from((-1950, 100)), 220, 101, union);
        assert_eq!(
            rect,
            Rectangle::new(Point::from((-1920, 100)), Size::from((220, 101)))
        );
    }

    #[test]
    fn content_height_sums_rows() {
        // Open 28 + Save 28 + separator 9 + Quit 28 + padding 4*2.
        assert_eq!(menu_content_height(&test_menu_items()), 101);
        assert_eq!(menu_content_height(&[item("open")]), 36);
        assert_eq!(menu_content_height(&[]), 8);
    }

    #[test]
    fn menu_raster_has_surface_separator_and_transparent_corners() {
        let (pixels, w, _) = menu_pixels(&test_menu_items(), 220, 101, None);
        assert_eq!(pixels.len(), 220 * 101 * 4);
        // The surface fill (RGB #1F2937 → [B, G, R, A]).
        let surface = [0x37, 0x29, 0x1F, 255];
        assert_eq!(pixel(&pixels, w, 10, 5), surface);
        assert_eq!(pixel(&pixels, w, 100, 18), surface);
        // The separator rule (RGB #4B5563), at the separator row's
        // center (row 2 starts at y=60, the rule at y=64), spanning
        // the content width — and not on the rows either side of it.
        let rule = [0x63, 0x55, 0x4B, 255];
        assert_eq!(pixel(&pixels, w, 100, 64), rule);
        assert_eq!(pixel(&pixels, w, 10, 64), rule);
        assert_eq!(pixel(&pixels, w, 100, 62), surface);
        assert_eq!(pixel(&pixels, w, 100, 66), surface);
        // The rounded corners are transparent (alpha 0).
        assert_eq!(pixel(&pixels, w, 0, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, w, 219, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, w, 0, 100), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, w, 219, 100), [0, 0, 0, 0]);
    }

    #[test]
    fn menu_raster_hover_fills_the_row() {
        let (pixels, w, _) = menu_pixels(&test_menu_items(), 220, 101, Some(0));
        // The first row's fill (RGB #8B8BFF → [B, G, R, A]), away
        // from the label text.
        assert_eq!(pixel(&pixels, w, 100, 18), [0xFF, 0x8B, 0x8B, 255]);
        // The other rows are not filled.
        let surface = [0x37, 0x29, 0x1F, 255];
        assert_eq!(pixel(&pixels, w, 100, 46), surface);
        // A disabled row never takes the hover fill.
        let mut items = test_menu_items();
        items[1].disabled = true;
        let (pixels, w, _) = menu_pixels(&items, 220, 101, Some(1));
        assert_eq!(pixel(&pixels, w, 100, 46), surface);
    }

    #[test]
    fn high_contrast_menu_is_black_white_and_yellow() {
        // Phase C14: the surface is black, the separator rule is
        // white, and the hover fill is yellow (not #8B8BFF).
        let text = MenuText::load();
        let pixels = rasterize_menu(
            &test_menu_items(),
            Size::from((220, 101)),
            1,
            &text,
            &MenuRenderOptions {
                hover: Some(0),
                pressed: None,
                scroll_offset: 0,
                high_contrast: true,
                appearance: MenuAppearance::default(),
            },
        );
        assert_eq!(pixel(&pixels, 220, 100, 46), [0, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 220, 100, 64), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 220, 100, 18), [0, 255, 255, 255]);
    }

    #[test]
    fn menu_raster_label_text_and_checkmark_present() {
        let (pixels, w, _) = menu_pixels(&test_menu_items(), 220, 101, None);
        let surface = [0x37, 0x29, 0x1F, 255];
        // The first row's label ("open", no slot) is drawn: its
        // glyphs are the only non-surface pixels in the label area.
        let label = count_not(&pixels, w, 14, 4, 60, 32, surface);
        assert!(label > 0, "no label pixels in row 0");
        // A checked row draws the checkmark in the 20px slot.
        let mut items = test_menu_items();
        items[0].checked = true;
        let (pixels, w, _) = menu_pixels(&items, 220, 101, None);
        let check = count_not(&pixels, w, 14, 4, 34, 32, surface);
        assert!(check > 0, "no checkmark pixels in the slot");
        // A submenu row draws the `›` arrow, right-aligned.
        let mut items = test_menu_items();
        items[0].submenu = Some(vec![item("child")]);
        let (pixels, w, _) = menu_pixels(&items, 220, 101, None);
        let arrow = count_not(&pixels, w, 190, 4, 216, 32, surface);
        assert!(arrow > 0, "no submenu-arrow pixels in row 0");
        // A shortcut is drawn right-aligned at 13px, muted.
        let mut items = test_menu_items();
        items[0].shortcut = Some("⌘O".to_string());
        let (pixels, w, _) = menu_pixels(&items, 220, 101, None);
        let shortcut = count_not(&pixels, w, 170, 4, 216, 32, surface);
        assert!(shortcut > 0, "no shortcut pixels in row 0");
    }

    #[test]
    fn menu_key_changes_on_hover_and_press() {
        let key = MenuKey {
            menu_id: "file".to_string(),
            items: test_menu_items(),
            width: 220,
            height: 101,
            scale: 1,
            hover: None,
            pressed: None,
            scroll_offset: 0,
            high_contrast: false,
            appearance: MenuAppearance::default(),
        };
        assert_eq!(key, key.clone());
        let mut hovered = key.clone();
        hovered.hover = Some(0);
        assert_ne!(key, hovered);
        let mut pressed = key.clone();
        pressed.pressed = Some(0);
        assert_ne!(key, pressed);
        let mut scrolled = key.clone();
        scrolled.scroll_offset = 28;
        assert_ne!(key, scrolled);
        let mut hc = key.clone();
        hc.high_contrast = true;
        assert_ne!(key, hc);
        let mut light = key.clone();
        light.appearance.light = true;
        assert_ne!(key, light);
    }

    #[test]
    fn light_menu_is_white_with_accent_hover() {
        // Gap fill 3: the light variant renders the white surface
        // and the Shell-sent accent as the hover fill.
        let text = MenuText::load();
        let pixels = rasterize_menu(
            &test_menu_items(),
            Size::from((220, 101)),
            1,
            &text,
            &MenuRenderOptions {
                hover: Some(0),
                pressed: None,
                scroll_offset: 0,
                high_contrast: false,
                appearance: MenuAppearance {
                    light: true,
                    accent: [0x5B, 0x5B, 0xD6],
                },
            },
        );
        // Hover fill is the accent (#5B5BD6 → [B, G, R, A]).
        assert_eq!(pixel(&pixels, 220, 100, 18), [0xD6, 0x5B, 0x5B, 255]);
        // Un-hovered rows sit on the white light surface.
        assert_eq!(pixel(&pixels, 220, 100, 46), [0xFF, 0xFF, 0xFF, 255]);
    }

    #[test]
    fn accent_parses_only_rrggbb() {
        assert_eq!(
            MenuAppearance::parse_accent("#5B5BD6"),
            Some([0x5B, 0x5B, 0xD6])
        );
        assert_eq!(MenuAppearance::parse_accent("5B5BD6"), None);
        assert_eq!(MenuAppearance::parse_accent("#5B5BD"), None);
        assert_eq!(MenuAppearance::parse_accent("#GGGGGG"), None);
        assert_eq!(MenuAppearance::parse_accent(""), None);
    }

    #[test]
    fn context_menu_opens_registered_or_reports_missing() {
        let mut state = test_state();
        let session = test_session();
        assert!(!state.open_context_menu(&session, 10, 20));
        assert!(state.open_menu.is_none());
        state.register_menu(
            &session,
            Menu {
                id: CONTEXT_MENU_ID.to_string(),
                title: String::new(),
                items: vec![item("copy")],
                width: None,
            },
        );
        assert!(state.open_context_menu(&session, 10, 20));
        let open = state.open_menu.as_ref().unwrap();
        assert_eq!(open.menu_id, CONTEXT_MENU_ID);
        assert_eq!((open.x, open.y), (10, 20));
    }

    #[test]
    fn menu_raster_cuts_rows_past_the_placed_height() {
        // Ten rows need 288px; the placed height is 101 — the
        // rasterizer must not panic, and the buffer is the placed
        // height (M3 scrolls; M2 cuts).
        let mut items = Vec::new();
        for i in 0..10 {
            items.push(item(&format!("item{i}")));
        }
        let (pixels, w, h) = menu_pixels(&items, 220, 101, None);
        assert_eq!((w, h), (220, 101));
        assert_eq!(pixels.len(), 220 * 101 * 4);
        // The first row still has its label.
        let surface = [0x37, 0x29, 0x1F, 255];
        assert!(count_not(&pixels, w, 14, 4, 60, 32, surface) > 0);
    }

    // --- M3: input + dispatch ---

    /// A divider row (no id, no label).
    fn separator() -> MenuItem {
        MenuItem {
            id: String::new(),
            label: String::new(),
            icon: None,
            shortcut: None,
            checked: false,
            disabled: false,
            separator: true,
            submenu: None,
        }
    }

    /// A live `GenesisState` for the state-machine tests: a real
    /// in-process Wayland display (never listened on) + the
    /// 1280x800 output the checks use. The grabs are NOT involved —
    /// the machine functions take `&mut GenesisState` only, so the
    /// tests prove the dispatch itself; the grab adapters are
    /// covered by the capture-check C8 end-to-end case.
    fn test_state() -> GenesisState {
        use smithay::reexports::wayland_server::Display;
        let display = Display::<GenesisState>::new().expect("wayland display");
        let dh = display.handle();
        GenesisState::new(dh, Size::from((1280, 800)))
    }

    fn test_session() -> SessionId {
        SessionId("runtime:123".to_string())
    }

    /// Register the C6 menu (Open / Save / separator / Export ▸ /
    /// Quit) and open it at (100, 100). Geometry: 220 wide, 129
    /// tall, rect (100,100)-(320,229); rows Open 104..132, Save
    /// 132..160, separator 160..169, Export 169..197, Quit
    /// 197..225.
    fn open_test_menu(state: &mut GenesisState) {
        let mut export = item("export");
        export.submenu = Some(vec![item("pdf"), item("png")]);
        let menu = Menu {
            id: "file".to_string(),
            title: "File".to_string(),
            items: vec![
                item("open"),
                item("save"),
                separator(),
                export,
                item("quit"),
            ],
            width: None,
        };
        state.register_menu(&test_session(), menu);
        state
            .open_menu_by_id(&test_session(), "file", 100, 100)
            .unwrap();
    }

    /// The `menu-picked` / `menu-dismissed` events queued so far,
    /// parsed as JSON values.
    fn queued_events(state: &GenesisState) -> Vec<serde_json::Value> {
        state
            .pending_bridge_events
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn picked_item(events: &[serde_json::Value]) -> Option<String> {
        events
            .iter()
            .find(|event| event["event"] == "menu-picked")
            .map(|event| event["item"].as_str().unwrap().to_string())
    }

    fn dismissed_menu(events: &[serde_json::Value]) -> Option<String> {
        events
            .iter()
            .find(|event| event["event"] == "menu-dismissed")
            .map(|event| event["menu"].as_str().unwrap().to_string())
    }

    #[test]
    fn menu_anchor_translates_by_opener_window_origin() {
        // The m9 example geometry from the drag/drop diagnosis: a
        // right-click at local (200, 300) in a Files window at
        // global origin (643, 226) must open the menu at global
        // (843, 526). Without the translate it opened at global
        // (200, 300) — up-left of the cursor, over the desktop or
        // another window.
        assert_eq!(
            translate_menu_anchor(Point::from((200, 300)), Point::from((643, 226))),
            Point::from((843, 526))
        );
        // The shell's fullscreen surface sits at (0, 0), so its
        // anchors are already global.
        assert_eq!(
            translate_menu_anchor(Point::from((100, 100)), Point::from((0, 0))),
            Point::from((100, 100))
        );
    }

    #[test]
    fn menu_anchor_origin_is_none_without_a_window() {
        // A session with no toplevel (the shell: fullscreen layer
        // surface, not a window) has no origin to translate by.
        let state = test_state();
        assert_eq!(state.menu_anchor_origin(&test_session()), None);
    }

    #[test]
    fn menu_open_without_window_keeps_anchor() {
        // The shell's anchors are already global — opening with no
        // window registered must store them unchanged, or the
        // system menu and the dock menus would shift by a phantom
        // origin. The placed rect is the anchor itself here (the
        // 220x129 menu at (100, 100) fits inside the 1280x800
        // output without clamping).
        let mut state = test_state();
        open_test_menu(&mut state);
        let levels = state.open_menu_levels();
        assert_eq!(levels.len(), 1);
        assert_eq!(levels[0].rect.loc, Point::from((100, 100)));
    }

    #[test]
    fn menu_open_inline_without_window_keeps_anchor() {
        // Same passthrough for the ad-hoc path every app context
        // menu takes (`menu-open` with inline items).
        let mut state = test_state();
        state.open_menu_inline(&test_session(), vec![item("copy")], 400, 300);
        let levels = state.open_menu_levels();
        assert_eq!(levels.len(), 1);
        assert_eq!(levels[0].rect.loc, Point::from((400, 300)));
    }

    #[test]
    fn menu_zone_maps_rows_separator_arrow_and_outside() {
        let rect = Rectangle::new(Point::from((100, 100)), Size::from((220, 129)));
        let items = vec![
            item("open"),
            item("save"),
            separator(),
            {
                let mut export = item("export");
                export.submenu = Some(vec![item("pdf")]);
                export
            },
            item("quit"),
        ];
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((200, 118))),
            Some(MenuZone::Row(0))
        );
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((200, 146))),
            Some(MenuZone::Row(1))
        );
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((200, 164))),
            Some(MenuZone::Separator)
        );
        // The submenu arrow is the rightmost 24px of the row.
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((300, 183))),
            Some(MenuZone::SubmenuArrow(3))
        );
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((200, 183))),
            Some(MenuZone::Row(3))
        );
        // The padding strip: inside the rect, on no row.
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((200, 102))),
            Some(MenuZone::Outside)
        );
        // Outside the rect entirely.
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((50, 118))),
            None
        );
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((200, 300))),
            None
        );
    }

    #[test]
    fn menu_zone_follows_the_scroll_offset() {
        let rect = Rectangle::new(Point::from((100, 100)), Size::from((220, 101)));
        let mut items = Vec::new();
        for i in 0..10 {
            items.push(item(&format!("item{i}")));
        }
        // No scroll: (200,118) is row 0 (104..132).
        assert_eq!(
            menu_zone_for_rect(rect, &items, 0, Point::from((200, 118))),
            Some(MenuZone::Row(0))
        );
        // Scrolled one row (28px): row 0 is 76..104, row 1 is
        // 104..132 — the same point now hits row 1.
        assert_eq!(
            menu_zone_for_rect(rect, &items, 28, Point::from((200, 118))),
            Some(MenuZone::Row(1))
        );
        // The partially visible row 0 still hits at its visible
        // part: scrolled to 76..104, the rect clips it to 100..104.
        assert_eq!(
            menu_zone_for_rect(rect, &items, 28, Point::from((200, 102))),
            Some(MenuZone::Row(0))
        );
    }

    #[test]
    fn place_submenu_opens_right_flips_left_and_clamps() {
        let output = Size::from((1280, 800));
        let parent = Rectangle::new(Point::from((100, 100)), Size::from((220, 129)));
        // Default: right of the parent, aligned to the row's top.
        assert_eq!(
            place_submenu(parent, 169, 220, 64, output),
            Rectangle::new(Point::from((320, 169)), Size::from((220, 64)))
        );
        // Past the right edge: flipped to the parent's left.
        let right = Rectangle::new(Point::from((1060, 100)), Size::from((220, 129)));
        assert_eq!(
            place_submenu(right, 169, 220, 64, output),
            Rectangle::new(Point::from((840, 169)), Size::from((220, 64)))
        );
        // Too tall for the row's position: clamped to the bottom.
        assert_eq!(
            place_submenu(parent, 750, 220, 200, output),
            Rectangle::new(Point::from((320, 600)), Size::from((220, 200)))
        );
        // Max height: 70% of the output.
        assert_eq!(
            place_submenu(parent, 100, 220, 700, output),
            Rectangle::new(Point::from((320, 100)), Size::from((220, 560)))
        );
    }

    #[test]
    fn scroll_offset_for_row_keeps_the_row_visible() {
        let mut items = Vec::new();
        for i in 0..10 {
            items.push(item(&format!("item{i}")));
        }
        // Row 0 is visible at offset 0.
        assert_eq!(scroll_offset_for_row(&items, 0, 101, 0), 0);
        // Row 9 (top 256, bottom 284) needs offset 187 to fit in
        // the 101px viewport (content area 4..97).
        assert_eq!(scroll_offset_for_row(&items, 0, 101, 9), 187);
        // Back to row 0 from 187: the offset returns to 0.
        assert_eq!(scroll_offset_for_row(&items, 187, 101, 0), 0);
        // A visible middle row does not move the offset.
        assert_eq!(scroll_offset_for_row(&items, 187, 101, 8), 187);
    }

    #[test]
    fn menu_pointer_pick_dispatches_the_right_item() {
        let mut state = test_state();
        open_test_menu(&mut state);
        state.menu_pointer_motion(Point::from((200.0, 146.0)));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(1));
        assert!(state.menu_pointer_press(Point::from((200.0, 146.0))));
        assert!(state.open_menu.is_none());
        let events = queued_events(&state);
        assert_eq!(picked_item(&events).as_deref(), Some("save"));
        assert_eq!(dismissed_menu(&events), None);
    }

    #[test]
    fn menu_click_away_dismisses_without_a_pick() {
        let mut state = test_state();
        open_test_menu(&mut state);
        state.menu_pointer_motion(Point::from((200.0, 146.0)));
        assert!(state.menu_pointer_press(Point::from((600.0, 600.0))));
        assert!(state.open_menu.is_none());
        let events = queued_events(&state);
        assert_eq!(picked_item(&events), None);
        assert_eq!(dismissed_menu(&events).as_deref(), Some("file"));
    }

    #[test]
    fn menu_press_on_a_divider_or_disabled_row_does_nothing() {
        let mut state = test_state();
        open_test_menu(&mut state);
        // The separator row: no pick, no dismiss, still open.
        assert!(!state.menu_pointer_press(Point::from((200.0, 164.0))));
        assert!(state.open_menu.is_some());
        assert!(queued_events(&state).is_empty());
        // A disabled row: same.
        let mut disabled = item("save");
        disabled.disabled = true;
        let menu = Menu {
            id: "edit".to_string(),
            title: "Edit".to_string(),
            items: vec![item("cut"), disabled],
            width: None,
        };
        state.register_menu(&test_session(), menu);
        state
            .open_menu_by_id(&test_session(), "edit", 100, 100)
            .unwrap();
        assert!(!state.menu_pointer_press(Point::from((200.0, 146.0))));
        assert!(state.open_menu.is_some());
        assert!(queued_events(&state).is_empty());
    }

    #[test]
    fn menu_keyboard_nav_picks_and_esc_dismisses() {
        use smithay::input::keyboard::Keysym;
        let mut state = test_state();
        open_test_menu(&mut state);
        assert!(state.menu_key(Keysym::Down));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(0));
        assert!(state.menu_key(Keysym::Down));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(1));
        assert!(state.menu_key(Keysym::Return));
        assert!(state.open_menu.is_none());
        assert_eq!(picked_item(&queued_events(&state)).as_deref(), Some("save"));
        // Reopen: Esc dismisses without a pick.
        open_test_menu(&mut state);
        assert!(state.menu_key(Keysym::Escape));
        assert!(state.open_menu.is_none());
        let events = queued_events(&state);
        assert_eq!(dismissed_menu(&events).as_deref(), Some("file"));
        // Only one pick in the whole run (the Esc path picked nothing).
        assert_eq!(
            events
                .iter()
                .filter(|event| event["event"] == "menu-picked")
                .count(),
            1
        );
    }

    #[test]
    fn menu_keyboard_skips_disabled_and_separator_rows() {
        use smithay::input::keyboard::Keysym;
        let mut state = test_state();
        let mut disabled = item("save");
        disabled.disabled = true;
        let menu = Menu {
            id: "edit".to_string(),
            title: "Edit".to_string(),
            items: vec![item("cut"), disabled, separator(), item("quit")],
            width: None,
        };
        state.register_menu(&test_session(), menu);
        state
            .open_menu_by_id(&test_session(), "edit", 100, 100)
            .unwrap();
        assert!(state.menu_key(Keysym::Down));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(0));
        // Down skips the disabled row and the separator: lands on Quit.
        assert!(state.menu_key(Keysym::Down));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(3));
        // Down wraps to the first enabled row.
        assert!(state.menu_key(Keysym::Down));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(0));
        // Up from the first row wraps to the last enabled row.
        assert!(state.menu_key(Keysym::Up));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(3));
        // Tab dismisses like Esc.
        assert!(state.menu_key(Keysym::Tab));
        assert!(state.open_menu.is_none());
        assert_eq!(
            dismissed_menu(&queued_events(&state)).as_deref(),
            Some("edit")
        );
    }

    #[test]
    fn menu_submenu_opens_on_hover_delay_and_picks() {
        use smithay::input::keyboard::Keysym;
        use std::time::Duration;
        let mut state = test_state();
        open_test_menu(&mut state);
        // Hover the Export row (arrow zone): the timer arms.
        state.menu_pointer_motion(Point::from((300.0, 183.0)));
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(3));
        assert!(
            state
                .open_menu
                .as_ref()
                .unwrap()
                .submenu_hover
                .map(|(row, _)| row)
                == Some(3)
        );
        // Before the delay: nothing opens.
        assert!(!state.poll_menu_hover());
        assert!(state.open_menu.as_ref().unwrap().submenu.is_none());
        // After the delay: the submenu opens, right of the parent.
        state.open_menu.as_mut().unwrap().submenu_hover =
            Some((3, Instant::now() - Duration::from_millis(500)));
        assert!(state.poll_menu_hover());
        let open = state.open_menu.as_ref().unwrap();
        assert!(open.submenu.is_some());
        let levels = state.open_menu_levels();
        assert_eq!(levels.len(), 2);
        assert_eq!(
            levels[1].rect,
            Rectangle::new(Point::from((320, 169)), Size::from((220, 64)))
        );
        // Hover + pick inside the submenu: PDF.
        state.menu_pointer_motion(Point::from((400.0, 187.0)));
        assert_eq!(
            state
                .open_menu
                .as_ref()
                .unwrap()
                .submenu
                .as_ref()
                .unwrap()
                .hover,
            Some(0)
        );
        assert!(state.menu_pointer_press(Point::from((400.0, 187.0))));
        assert_eq!(picked_item(&queued_events(&state)).as_deref(), Some("pdf"));
        // The keyboard path, from a fresh open: Down to Export,
        // Enter opens the submenu with PDF highlighted, Enter picks.
        open_test_menu(&mut state);
        for _ in 0..3 {
            assert!(state.menu_key(Keysym::Down));
        }
        assert_eq!(state.open_menu.as_ref().unwrap().hover, Some(3));
        assert!(state.menu_key(Keysym::Return));
        assert_eq!(state.open_menu_levels().len(), 2);
        assert_eq!(
            state
                .open_menu
                .as_ref()
                .unwrap()
                .submenu
                .as_ref()
                .unwrap()
                .hover,
            Some(0)
        );
        assert!(state.menu_key(Keysym::Return));
        assert_eq!(picked_item(&queued_events(&state)).as_deref(), Some("pdf"));
    }

    #[test]
    fn menu_submenu_press_opens_immediately_without_a_pick() {
        let mut state = test_state();
        open_test_menu(&mut state);
        state.menu_pointer_motion(Point::from((300.0, 183.0)));
        assert!(!state.menu_pointer_press(Point::from((300.0, 183.0))));
        assert!(state.open_menu.is_some());
        assert!(state.open_menu.as_ref().unwrap().submenu.is_some());
        assert!(queued_events(&state).is_empty());
    }

    #[test]
    fn menu_pointer_leaving_the_row_closes_the_submenu() {
        use std::time::Duration;
        let mut state = test_state();
        open_test_menu(&mut state);
        state.open_menu.as_mut().unwrap().submenu_hover =
            Some((3, Instant::now() - Duration::from_millis(500)));
        state.menu_pointer_motion(Point::from((300.0, 183.0)));
        assert!(state.poll_menu_hover());
        assert_eq!(state.open_menu_levels().len(), 2);
        // Move back to the parent, onto the Save row: the submenu
        // closes (it belongs to Export).
        state.menu_pointer_motion(Point::from((200.0, 146.0)));
        assert_eq!(state.open_menu_levels().len(), 1);
        assert!(state.open_menu.is_some());
    }

    #[test]
    fn menu_scroll_moves_rows_and_clamps() {
        let mut state = test_state();
        let mut items = Vec::new();
        for i in 0..30 {
            items.push(item(&format!("item{i}")));
        }
        let menu = Menu {
            id: "long".to_string(),
            title: "Long".to_string(),
            items,
            width: None,
        };
        state.register_menu(&test_session(), menu);
        state
            .open_menu_by_id(&test_session(), "long", 100, 100)
            .unwrap();
        // Content 848px, placed 560px (70% of 800): max scroll 288.
        assert_eq!(state.open_menu.as_ref().unwrap().scroll_offset, 0);
        state.menu_pointer_axis(Point::from((200.0, 150.0)), 1.0);
        assert_eq!(state.open_menu.as_ref().unwrap().scroll_offset, 28);
        state.menu_pointer_axis(Point::from((200.0, 150.0)), 1.0);
        assert_eq!(state.open_menu.as_ref().unwrap().scroll_offset, 56);
        // The same point now hits row 2 (rows shifted up two rows).
        let levels = state.open_menu_levels();
        assert_eq!(
            menu_zone_for_rect(
                levels[0].rect,
                &levels[0].items,
                levels[0].scroll_offset,
                Point::from((200, 118))
            ),
            Some(MenuZone::Row(2))
        );
        // Scrolling past the end clamps at 288.
        state.menu_pointer_axis(Point::from((200.0, 150.0)), 100.0);
        assert_eq!(state.open_menu.as_ref().unwrap().scroll_offset, 288);
        // Scrolling back past the top clamps at 0.
        state.menu_pointer_axis(Point::from((200.0, 150.0)), -100.0);
        assert_eq!(state.open_menu.as_ref().unwrap().scroll_offset, 0);
    }

    #[test]
    fn menu_raster_scrolls_rows() {
        let mut items = Vec::new();
        for i in 0..10 {
            items.push(item(&format!("item{i}")));
        }
        let surface = [0x37, 0x29, 0x1F, 255];
        // Unscrolled: labels in the content area.
        let (pixels, w, _) = menu_pixels(&items, 220, 101, None);
        assert!(count_not(&pixels, w, 14, 4, 200, 97, surface) > 0);
        // Scrolled past every row (288px): the content area is
        // pure surface — the rows scrolled out, nothing drew over it.
        let (pixels, w, _) = menu_pixels_scrolled(&items, 220, 101, None, 288);
        assert_eq!(count_not(&pixels, w, 14, 4, 200, 97, surface), 0);
        // Scrolled exactly one row (28px): the label that was in
        // row 1's band is now in row 0's band — same count, moved up.
        let (scrolled, w, _) = menu_pixels_scrolled(&items, 220, 101, None, 28);
        let top_band = count_not(&scrolled, w, 14, 4, 200, 32, surface);
        assert!(top_band > 0, "no label pixels in the top band after scroll");
    }
}
