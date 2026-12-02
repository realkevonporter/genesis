// SPDX-License-Identifier: GPL-3.0-or-later
//! Menus (M1: bridge protocol + menu model; M2: rendering).
//!
//! Genesis owns the menus (Kevon, voice call 2026-11-30 ~02:35 EST):
//! the compositor draws the menu-bar dropdowns and popup menus, and the
//! shell/app only supplies the menu contents. This module is the M1+M2
//! piece of that program (see `~/workspace/sevynos-genesis-menus/
//! DESIGN.md`): the menu data model, the bridge ops that carry it, the
//! state that keeps it, and (M2) the CPU rasterizer that paints the
//! open menu into a [`MemoryRenderBuffer`]. No input routing (M3)
//! lives here — the pixels land first and are testable on their own.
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
//! from the open menu's anchor (clamp + flip, `place_menu`); the
//! submenu chain is never rendered in M2 (the chain is always `None`
//! — M3 extends the render to walk it), and the menu is capped at
//! 70% of the output height with rows rendered from the top (scroll
//! offset 0 — M3 adds the scroll offset).
//!
//! Ownership: the bridge connection is the owner. Menus are keyed by
//! session (`runtime:<pid>`); when a connection drops, its menus are
//! discarded with it (see `BridgeServer::poll`).

use std::collections::HashMap;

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

// --- Colors (M2, the dark menu) -------------------------------------------
//
// Genesis has NO light/dark mode concept and NO accent channel (the
// frame is dark-only), so M2 renders the dark variant; the light
// variant and the dynamic accent are M4/M5 follow-ups (the design
// §5.3). Every value cites the manifest §7 token it mirrors
// (`tokens.js` accent default is violet).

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
    /// The open submenu chain (M3). M2 never renders it — the chain
    /// is always `None` in M2, so the field is dead until M3 walks it.
    #[allow(dead_code)]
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
    /// open menu owned by the session closes with them, and its
    /// rasterized buffer is dropped with it (M2: the cache holds at
    /// most the open menu's buffer — see `insert_menu_elements`).
    pub fn clear_session_menus(&mut self, session: &SessionId) {
        self.menus.remove(session);
        if self
            .open_menu
            .as_ref()
            .is_some_and(|open| &open.session == session)
        {
            if let Some(open) = self.open_menu.take() {
                self.menu_buffers.remove(&open.menu_id);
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
    /// `menu-dismissed` instead). The rasterized buffer is dropped
    /// with the menu (M2).
    pub fn close_open_menu(&mut self, session: &SessionId) {
        if self
            .open_menu
            .as_ref()
            .is_some_and(|open| &open.session == session)
        {
            if let Some(open) = self.open_menu.take() {
                self.menu_buffers.remove(&open.menu_id);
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

/// The placed rect for a menu anchored at `anchor` (a menu-bar
/// title's bottom edge, or the pointer for a context menu): top-left
/// at the anchor by default, flipped above it when it would run
/// past the bottom edge, clamped to the output on both axes, and
/// capped at 70% of the output height (manifest §5). Pure — the
/// unit tests pin every branch.
pub fn place_menu(
    anchor: Point<i32, Logical>,
    width: i32,
    content_height: i32,
    output_size: Size<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let max_height = (output_size.h as f64 * MENU_MAX_HEIGHT_FRACTION).floor() as i32;
    let height = content_height.min(max_height).max(0);
    let mut top = anchor.y;
    if top + height > output_size.h {
        top = anchor.y - height;
    }
    if top < 0 {
        top = 0;
    }
    let mut left = anchor.x;
    if left + width > output_size.w {
        left = output_size.w - width;
    }
    if left < 0 {
        left = 0;
    }
    Rectangle::new(Point::from((left, top)), Size::from((width, height)))
}

/// Everything the menu's pixels depend on (M2). The buffer is
/// re-rasterized only when the key changes — a hover move
/// re-rasterizes (the hover fill moves), the same cost profile as
/// the frame cache (re-rasterized on state change, not per frame).
/// The submenu chain is NOT in the key: M2 never renders it (the
/// chain is always `None` — M3 extends the render to walk it, and
/// M3 must add it to the key then). `pressed` renders identically
/// to hover in M2 (the same violet fill — no distinct pressed
/// visual in the manifest), but it is in the key so a future
/// pressed visual cannot go stale, at the cost of one
/// re-rasterization on press/release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuKey {
    pub menu_id: String,
    pub items: Vec<MenuItem>,
    pub width: i32,
    pub height: i32,
    pub scale: i32,
    pub hover: Option<usize>,
    pub pressed: Option<usize>,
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
/// over the AA edge); then the rows, top to bottom, from scroll
/// offset 0 (M2 renders rows from the top — M3 adds the scroll
/// offset, so a menu taller than its placed height is cut at the
/// bottom edge). `hover` is the highlighted row (M3); `pressed`
/// renders the same violet fill as hover in M2.
fn rasterize_menu(
    items: &[MenuItem],
    size: Size<i32, Logical>,
    scale: i32,
    text: &MenuText,
    hover: Option<usize>,
    pressed: Option<usize>,
) -> Vec<u8> {
    let s = scale as f32;
    let buf_w = size.w * scale;
    let buf_h = size.h * scale;
    let mut pixels = vec![0u8; (buf_w * buf_h * 4).max(0) as usize];
    if buf_w <= 0 || buf_h <= 0 {
        return pixels;
    }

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
                        * MENU_RING_ALPHA;
                    let mut rgb = MENU_SURFACE;
                    if ring > 0.0 {
                        rgb = [
                            crate::text::blend_channel(MENU_RING[0], ring, rgb[0]),
                            crate::text::blend_channel(MENU_RING[1], ring, rgb[1]),
                            crate::text::blend_channel(MENU_RING[2], ring, rgb[2]),
                        ];
                    }
                    (rgb, (cov * 255.0).round() as u8)
                } else {
                    (MENU_SURFACE, 255)
                };
            let off = ((y * buf_w + x) * 4) as usize;
            pixels[off] = rgb[2];
            pixels[off + 1] = rgb[1];
            pixels[off + 2] = rgb[0];
            pixels[off + 3] = alpha;
        }
    }

    // --- The rows, top to bottom (scroll offset 0 in M2) ---
    // Row layout (from `v2/rn/renderer/context-menu.js`, the wire
    // format's source): row height 28, radius 6, paddingLeft/Right
    // = labelPadX (10). The icon/checkmark lives in a 20px slot
    // left of the label (the label starts at 14, or 34 when the
    // slot is occupied); the shortcut is right-aligned at W-14, the
    // submenu arrow `›` right-aligned at W-14 (a shortcut ends
    // before the arrow: arrow width + 6 gap); the label is
    // truncated with "…" to fit. Slot precedence: checked wins
    // over icon.
    let mut row_y = MENU_PADDING;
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
                MENU_SEPARATOR,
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
                MENU_ACCENT_FILL,
            );
        }
        let label_color = if hovered {
            MENU_ACCENT_ON_FILL
        } else if item.disabled {
            MENU_TEXT_MUTED
        } else {
            MENU_TEXT_PRIMARY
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
                MENU_ACCENT_ON_FILL
            } else if item.disabled {
                MENU_TEXT_MUTED
            } else {
                MENU_CHECKMARK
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
            let color = if hovered {
                MENU_ACCENT_ON_FILL
            } else {
                MENU_TEXT_MUTED
            };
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

/// Build (or reuse from the cache) the open menu's element, or
/// `None` when the buffer import fails — the caller keeps rendering
/// without the menu that frame and retries next frame. Mirrors
/// `frame_element` in `frame.rs`.
fn menu_element(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    open: &OpenMenu,
    items: &[MenuItem],
    rect: Rectangle<i32, Logical>,
    scale: i32,
) -> Option<MenuElement> {
    let key = MenuKey {
        menu_id: open.menu_id.clone(),
        items: items.to_vec(),
        width: rect.size.w,
        height: rect.size.h,
        scale,
        hover: open.hover,
        pressed: open.pressed,
    };
    let buffer = match state.menu_buffers.get(&open.menu_id) {
        Some(cached) if cached.key == key => cached.buffer.clone(),
        _ => {
            let pixels = rasterize_menu(
                items,
                rect.size,
                scale,
                &state.menu_text,
                open.hover,
                open.pressed,
            );
            let buffer = MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                Size::from((rect.size.w * scale, rect.size.h * scale)),
                scale,
                Transform::Normal,
                Some(menu_opaque_regions(rect.size, scale)),
            );
            state.menu_buffers.insert(
                open.menu_id.clone(),
                CachedMenuBuffer {
                    buffer: buffer.clone(),
                    key,
                },
            );
            buffer
        }
    };
    let location = Point::<f64, Physical>::from((
        rect.loc.x as f64 * scale as f64,
        rect.loc.y as f64 * scale as f64,
    ));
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

/// Insert the open menu's element at the FRONT of the scene's
/// element list — first in the list is topmost (see `frame.rs`'s
/// doc on the frame insertion), so the menu sits above every scene
/// element. Called from both backends' collect functions, after
/// `insert_frame_elements` (the menu is above the frames). No menu
/// renders when locked (the lock screen is topmost), when no menu
/// is open, when the registered menu is gone, or when the placed
/// rect is degenerate. The cache is pruned to the open menu's id,
/// so it holds at most one buffer.
pub fn insert_menu_elements<E>(
    state: &mut GenesisState,
    renderer: &mut GlesRenderer,
    elements: Vec<E>,
    scale: i32,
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
    let Some((items, width)) = resolved_menu(state, &open) else {
        return elements;
    };
    state.menu_buffers.retain(|id, _| id == &open.menu_id);
    let content_height = menu_content_height(&items);
    let rect = place_menu(
        Point::from((open.x, open.y)),
        width,
        content_height,
        state.output_size,
    );
    if rect.size.w <= 0 || rect.size.h <= 0 {
        return elements;
    }
    let Some(element) = menu_element(state, renderer, &open, &items, rect, scale) else {
        return elements;
    };
    let mut out = Vec::with_capacity(elements.len() + 1);
    out.push(E::from(element));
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
        let text = MenuText::load();
        assert!(text.available(), "bundled DejaVuSans failed to parse");
        let pixels = rasterize_menu(items, Size::from((width, height)), 1, &text, hover, None);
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
        };
        assert_eq!(key, key.clone());
        let mut hovered = key.clone();
        hovered.hover = Some(0);
        assert_ne!(key, hovered);
        let mut pressed = key.clone();
        pressed.pressed = Some(0);
        assert_ne!(key, pressed);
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
}
