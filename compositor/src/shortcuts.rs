// SPDX-License-Identifier: GPL-3.0-or-later
//! Global-shortcut helpers (Phase C10).
//!
//! Small pure pieces the keyboard filter (`input.rs`) consults,
//! kept here so they are unit-testable without a compositor:
//!
//! * the menu-shortcut parser — the glyph strings the Shell puts in
//!   `menu-set` (`"⌘Q"`, `"⌃←"`, `"⇧⌘S"`) become (modifiers, keysym)
//!   pairs, so a registered shortcut can shadow a global key (the
//!   menu arm of the "app wins when focused" rule, decision 3);
//! * the launcher event — the `launcher-requested` bridge event the
//!   filter queues on Cmd+Space (C10 follow-up);
//! * the screenshot / volume / brightness events —
//!   `screenshot-requested` (Print, gap unit 24), `volume-key`
//!   (XF86Audio*, gap unit 25) and `brightness-key`
//!   (XF86MonBrightness*, gap unit 27), the same shape: Genesis
//!   routes the key, the Shell acts.
//!
//! The chord matching itself lives in `keybindings.rs` (gap unit 19):
//! the lock / launcher / snap / overview / switcher / workspace
//! chords are rows of one table there, not predicates here.
//!
//! Nothing here touches state except `focused_menu_shortcut_matches`
//! and `focused_text_input_active`, which read the focused window's
//! registry record (its session's registered menus, its text-input
//! flag).

use smithay::input::keyboard::{Keysym, ModifiersState};

use crate::server::GenesisState;

/// The four modifiers a menu shortcut (or a lock key) can name.
/// Compared exactly against a `ModifiersState` — caps lock and num
/// lock are ignored, so a shortcut works with either on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShortcutMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

impl ShortcutMods {
    fn matches(&self, modifiers: &ModifiersState) -> bool {
        self.ctrl == modifiers.ctrl
            && self.alt == modifiers.alt
            && self.shift == modifiers.shift
            && self.logo == modifiers.logo
    }
}

/// The user pressed the launcher key (C10 follow-up). Sent to every
/// connected bridge client (the Shell acts on it — it opens
/// Spotlight). No session field: the launcher is session-wide, not
/// per-window. Rides the unsolicited-event pattern
/// (`pending_bridge_events`, drained by `BridgeServer::poll`), the
/// same shape as `lock-requested` in `session_lock.rs`. The launcher
/// has no state module of its own, so its event lives here, in the
/// C10 shortcuts module.
pub fn launcher_requested_event() -> String {
    serde_json::json!({
        "v": 1,
        "event": "launcher-requested",
    })
    .to_string()
}

/// The user pressed the screenshot key (gap unit 24). Sent to every
/// connected bridge client (the Shell acts on it — it runs unit
/// 23's `sevyn screenshot`, the one screenshot implementation).
/// Genesis stays a key router here, like lock/launcher: no user
/// file is written by the compositor. Same unsolicited-event
/// pattern as `launcher_requested_event`.
pub fn screenshot_requested_event() -> String {
    serde_json::json!({
        "v": 1,
        "event": "screenshot-requested",
    })
    .to_string()
}

/// The user pressed a volume key (gap unit 25). Sent to every
/// connected bridge client (the Shell acts on it — it commits the
/// step to statusd + the hardware Master, the Control Center's
/// two-write shape). `key` is `"up"` / `"down"` / `"mute"`.
pub fn volume_key_event(key: crate::keybindings::VolumeKey) -> String {
    serde_json::json!({
        "v": 1,
        "event": "volume-key",
        "key": key.as_str(),
    })
    .to_string()
}

/// The user pressed a brightness key (gap unit 27). Sent to every
/// connected bridge client (the Shell acts on it — it commits the
/// step to statusd's backlight, gap unit 26). `key` is `"up"` /
/// `"down"`.
pub fn brightness_key_event(key: crate::keybindings::BrightnessKey) -> String {
    serde_json::json!({
        "v": 1,
        "event": "brightness-key",
        "key": key.as_str(),
    })
    .to_string()
}

/// Parse a menu `shortcut` string into (modifiers, keysym). Glyph
/// prefixes, any order or subset: `⌘` (U+2318) = logo, `⌃` (U+2303)
/// = ctrl, `⌥` (U+2325) = alt, `⇧` (U+21E7) = shift; then one key
/// token: a single letter/digit, an arrow glyph (`←→↑↓`), `⇥`
/// (U+21E5) = Tab, or a name (`F1`–`F12`, `Return`, `Escape`,
/// `Space`, `Delete`, `Home`, `End`, `Page_Up`, `Page_Down`).
///
/// A letter is lowercased unless Shift is present — the filter
/// compares against `modified_sym()`, so `⌘Q` is the keysym `q` and
/// `⇧⌘Q` is `Q`. An unparseable string parses to nothing:
/// fail-closed, a shortcut Genesis cannot read never shadows a
/// global key on a guess.
pub fn parse_menu_shortcut(text: &str) -> Option<(ShortcutMods, Keysym)> {
    let mut mods = ShortcutMods::default();
    let mut chars = text.chars().peekable();
    loop {
        match chars.peek() {
            Some('\u{2318}') => mods.logo = true,
            Some('\u{2303}') => mods.ctrl = true,
            Some('\u{2325}') => mods.alt = true,
            Some('\u{21E7}') => mods.shift = true,
            _ => break,
        }
        chars.next();
    }
    let rest: String = chars.collect();
    let keysym = parse_key_token(&rest, mods.shift)?;
    Some((mods, keysym))
}

fn parse_key_token(token: &str, shift: bool) -> Option<Keysym> {
    match token {
        "←" => Some(Keysym::Left),
        "→" => Some(Keysym::Right),
        "↑" => Some(Keysym::Up),
        "↓" => Some(Keysym::Down),
        "⇥" => Some(Keysym::Tab),
        "Return" => Some(Keysym::Return),
        "Escape" => Some(Keysym::Escape),
        "Space" => Some(Keysym::space),
        "Delete" => Some(Keysym::Delete),
        "Home" => Some(Keysym::Home),
        "End" => Some(Keysym::End),
        "Page_Up" => Some(Keysym::Page_Up),
        "Page_Down" => Some(Keysym::Page_Down),
        _ => {
            if let Some(number) = token.strip_prefix('F') {
                if let Ok(n) = number.parse::<u32>() {
                    return match n {
                        1 => Some(Keysym::F1),
                        2 => Some(Keysym::F2),
                        3 => Some(Keysym::F3),
                        4 => Some(Keysym::F4),
                        5 => Some(Keysym::F5),
                        6 => Some(Keysym::F6),
                        7 => Some(Keysym::F7),
                        8 => Some(Keysym::F8),
                        9 => Some(Keysym::F9),
                        10 => Some(Keysym::F10),
                        11 => Some(Keysym::F11),
                        12 => Some(Keysym::F12),
                        _ => None,
                    };
                }
                return None;
            }
            let mut chars = token.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            if !c.is_ascii_alphanumeric() {
                return None;
            }
            let c = if shift {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            Some(Keysym::from_char(c))
        }
    }
}

/// The menu arm of the "app wins when focused" rule (Kevon,
/// decision 3): does the focused window's session have a menu
/// shortcut for this exact key? The chain is the focused surface's
/// registry record → its session → that session's registered menus,
/// searched recursively through submenus. Disabled items and
/// separators are skipped — a disabled item's shortcut cannot act,
/// so it cannot shadow. No focused window, no registry record, or
/// no menus for the session means no match.
pub fn focused_menu_shortcut_matches(
    state: &GenesisState,
    keysym: Keysym,
    modifiers: &ModifiersState,
) -> bool {
    let Some(id) = state.keyboard_focus_id else {
        return false;
    };
    let Some(record) = state.registry.get(id) else {
        return false;
    };
    let Some(menus) = state.menus.get(&record.session) else {
        return false;
    };
    menus.values().any(|menu| {
        menu.items
            .iter()
            .any(|item| item_matches(item, keysym, modifiers))
    })
}

/// The text-input arm of the "app wins when focused" rule (gap
/// unit 18): is the focused window's text input active? The host
/// reports it over the bridge (`text-input-active`) when a text
/// field gains / loses focus. No focused window or no registry
/// record means inactive.
pub fn focused_text_input_active(state: &GenesisState) -> bool {
    let Some(id) = state.keyboard_focus_id else {
        return false;
    };
    let Some(record) = state.registry.get(id) else {
        return false;
    };
    record.text_input_active
}

fn item_matches(item: &crate::menu::MenuItem, keysym: Keysym, modifiers: &ModifiersState) -> bool {
    if item.separator || item.disabled {
        return false;
    }
    if let Some(shortcut) = &item.shortcut {
        if let Some((mods, sym)) = parse_menu_shortcut(shortcut) {
            if sym == keysym && mods.matches(modifiers) {
                return true;
            }
        }
    }
    if let Some(submenu) = &item.submenu {
        if submenu
            .iter()
            .any(|sub| item_matches(sub, keysym, modifiers))
        {
            return true;
        }
    }
    false
}

impl GenesisState {
    /// Queue a `launcher-requested` bridge event (C10 follow-up): the
    /// user pressed Cmd+Space. Genesis cannot open Spotlight itself
    /// — the launcher UI lives in the shell — so the event is the
    /// mechanism: the Shell acts on it (it opens Spotlight). No
    /// dedupe: a Cmd+Space press is an explicit user action, and
    /// every press is a fresh request.
    pub fn queue_launcher_requested_event(&mut self) {
        self.pending_bridge_events.push(launcher_requested_event());
    }

    /// Queue a `screenshot-requested` bridge event (gap unit 24):
    /// the user pressed Print. No dedupe — every press is a fresh
    /// request, like the launcher.
    pub fn queue_screenshot_requested_event(&mut self) {
        self.pending_bridge_events
            .push(screenshot_requested_event());
    }

    /// Queue a `volume-key` bridge event (gap unit 25): the user
    /// pressed an XF86 volume key. No dedupe — key repeat is
    /// repeated presses, and each press is one volume step, so
    /// hold-to-ramp needs no timer.
    pub fn queue_volume_key_event(&mut self, key: crate::keybindings::VolumeKey) {
        self.pending_bridge_events.push(volume_key_event(key));
    }

    /// Queue a `brightness-key` bridge event (gap unit 27): the
    /// user pressed an XF86 brightness key. No dedupe — key
    /// repeat is repeated presses, one step per press.
    pub fn queue_brightness_key_event(&mut self, key: crate::keybindings::BrightnessKey) {
        self.pending_bridge_events.push(brightness_key_event(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_shortcut_glyphs_parse() {
        assert_eq!(
            parse_menu_shortcut("⌘Q"),
            Some((
                ShortcutMods {
                    logo: true,
                    ..Default::default()
                },
                Keysym::q
            ))
        );
        assert_eq!(
            parse_menu_shortcut("⌃←"),
            Some((
                ShortcutMods {
                    ctrl: true,
                    ..Default::default()
                },
                Keysym::Left
            ))
        );
        assert_eq!(
            parse_menu_shortcut("⇧⌘S"),
            Some((
                ShortcutMods {
                    shift: true,
                    logo: true,
                    ..Default::default()
                },
                Keysym::S
            ))
        );
        // Modifier order does not matter; all four combine.
        assert_eq!(
            parse_menu_shortcut("⌃⌥⇧⌘A"),
            Some((
                ShortcutMods {
                    ctrl: true,
                    alt: true,
                    shift: true,
                    logo: true
                },
                Keysym::A
            ))
        );
        assert_eq!(
            parse_menu_shortcut("⌥F3"),
            Some((
                ShortcutMods {
                    alt: true,
                    ..Default::default()
                },
                Keysym::F3
            ))
        );
        assert_eq!(
            parse_menu_shortcut("⇥"),
            Some((ShortcutMods::default(), Keysym::Tab))
        );
        assert_eq!(
            parse_menu_shortcut("⌘1"),
            Some((
                ShortcutMods {
                    logo: true,
                    ..Default::default()
                },
                Keysym::_1
            ))
        );
    }

    #[test]
    fn screenshot_and_volume_events_carry_their_names() {
        let shot: serde_json::Value = serde_json::from_str(&screenshot_requested_event()).unwrap();
        assert_eq!(shot["event"], "screenshot-requested");
        for (key, name) in [
            (crate::keybindings::VolumeKey::Up, "up"),
            (crate::keybindings::VolumeKey::Down, "down"),
            (crate::keybindings::VolumeKey::Mute, "mute"),
        ] {
            let ev: serde_json::Value = serde_json::from_str(&volume_key_event(key)).unwrap();
            assert_eq!(ev["event"], "volume-key");
            assert_eq!(ev["key"], name);
        }
    }

    #[test]
    fn brightness_event_carries_its_name() {
        for (key, name) in [
            (crate::keybindings::BrightnessKey::Up, "up"),
            (crate::keybindings::BrightnessKey::Down, "down"),
        ] {
            let ev: serde_json::Value = serde_json::from_str(&brightness_key_event(key)).unwrap();
            assert_eq!(ev["event"], "brightness-key");
            assert_eq!(ev["key"], name);
        }
    }

    #[test]
    fn menu_shortcut_garbage_parses_to_nothing() {
        assert_eq!(parse_menu_shortcut(""), None);
        assert_eq!(parse_menu_shortcut("⌘"), None);
        assert_eq!(parse_menu_shortcut("⌘QQ"), None);
        assert_eq!(parse_menu_shortcut("⌘F13"), None);
        assert_eq!(parse_menu_shortcut("⌘!"), None);
        assert_eq!(parse_menu_shortcut("Ctrl+Q"), None);
    }
}
