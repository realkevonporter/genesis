// SPDX-License-Identifier: GPL-3.0-or-later
//! Global-shortcut helpers (Phase C10).
//!
//! Three small pure pieces the keyboard filter (`input.rs`) consults,
//! kept here so they are unit-testable without a compositor:
//!
//! * the lock-key predicate — Ctrl-Cmd-Q and Super+L (Kevon's
//!   decision 1), exact modifiers;
//! * the menu-shortcut parser — the glyph strings the Shell puts in
//!   `menu-set` (`"⌘Q"`, `"⌃←"`, `"⇧⌘S"`) become (modifiers, keysym)
//!   pairs, so a registered shortcut can shadow a global key (the
//!   menu arm of the "app wins when focused" rule, decision 3);
//! * the snap-zone mapping for the Ctrl+arrow keys (decision 2).
//!
//! Nothing here touches state except `focused_menu_shortcut_matches`
//! and `focused_text_input_active`, which read the focused window's
//! registry record (its session's registered menus, its text-input
//! flag).

use smithay::input::keyboard::{Keysym, ModifiersState};

use crate::{server::GenesisState, tiling::SnapZone};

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

    fn exact(&self, modifiers: &ModifiersState) -> bool {
        self.matches(modifiers)
    }
}

/// The lock key, when the pressed key is one (Kevon, decision 1):
/// Ctrl-Cmd-Q or Super+L. Returns the marker label. Exact modifiers
/// — Ctrl+Shift+Super+Q is not the lock key, and neither is
/// Ctrl+Super+L. The keysym is the `modified_sym()` the filter
/// resolves, so `q`/`l` are lowercase (no Shift is held for either
/// chord).
pub fn lock_key_label(keysym: Keysym, modifiers: &ModifiersState) -> Option<&'static str> {
    if keysym == Keysym::q
        && (ShortcutMods {
            ctrl: true,
            logo: true,
            ..Default::default()
        })
        .exact(modifiers)
    {
        Some("ctrl-super+q")
    } else if keysym == Keysym::l
        && (ShortcutMods {
            logo: true,
            ..Default::default()
        })
        .exact(modifiers)
    {
        Some("super+l")
    } else {
        None
    }
}

/// The launcher key, when the pressed key is one (C10 follow-up,
/// Kevon's decision 2026-12-06): Cmd+Space (Super+Space) opens the
/// shell's Spotlight / Launcher. Returns the marker label. Exact
/// modifiers, like the lock key — Cmd+Shift+Space is not the launcher
/// key, and neither is Ctrl+Super+Space. The keysym is the
/// `modified_sym()` the filter resolves, so `space` is the space key
/// (it has no shifted variant).
pub fn launcher_key_label(keysym: Keysym, modifiers: &ModifiersState) -> Option<&'static str> {
    if keysym == Keysym::space
        && (ShortcutMods {
            logo: true,
            ..Default::default()
        })
        .exact(modifiers)
    {
        Some("super+space")
    } else {
        None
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

/// The C7 snap zone a Ctrl+arrow key targets (Kevon, decision 2).
/// Up is the Top zone, which maximizes through the manager (the C7
/// rule) — there is no top-half snap.
pub fn snap_zone_for_key(keysym: Keysym) -> Option<SnapZone> {
    match keysym {
        Keysym::Left => Some(SnapZone::Left),
        Keysym::Right => Some(SnapZone::Right),
        Keysym::Up => Some(SnapZone::Top),
        Keysym::Down => Some(SnapZone::Bottom),
        _ => None,
    }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, alt: bool, shift: bool, logo: bool) -> ModifiersState {
        ModifiersState {
            ctrl,
            alt,
            shift,
            caps_lock: false,
            logo,
            num_lock: false,
            ..Default::default()
        }
    }

    #[test]
    fn lock_keys_are_exact() {
        assert_eq!(
            lock_key_label(Keysym::q, &mods(true, false, false, true)),
            Some("ctrl-super+q")
        );
        assert_eq!(
            lock_key_label(Keysym::l, &mods(false, false, false, true)),
            Some("super+l")
        );
        // Shift added, a modifier missing, or the wrong letter: not
        // the lock key.
        assert_eq!(
            lock_key_label(Keysym::q, &mods(true, false, true, true)),
            None
        );
        assert_eq!(
            lock_key_label(Keysym::q, &mods(false, false, false, true)),
            None
        );
        assert_eq!(
            lock_key_label(Keysym::q, &mods(true, false, false, false)),
            None
        );
        assert_eq!(
            lock_key_label(Keysym::l, &mods(true, false, false, true)),
            None
        );
        assert_eq!(
            lock_key_label(Keysym::x, &mods(true, false, false, true)),
            None
        );
        // The uppercase keysym (Shift held) is not the lock key.
        assert_eq!(
            lock_key_label(Keysym::Q, &mods(true, false, false, true)),
            None
        );
    }

    #[test]
    fn launcher_key_is_exact() {
        assert_eq!(
            launcher_key_label(Keysym::space, &mods(false, false, false, true)),
            Some("super+space")
        );
        // Shift added, a modifier missing, or the wrong key: not the
        // launcher key.
        assert_eq!(
            launcher_key_label(Keysym::space, &mods(false, false, true, true)),
            None
        );
        assert_eq!(
            launcher_key_label(Keysym::space, &mods(true, false, false, true)),
            None
        );
        assert_eq!(
            launcher_key_label(Keysym::space, &mods(false, false, false, false)),
            None
        );
        assert_eq!(
            launcher_key_label(Keysym::space, &mods(false, true, false, true)),
            None
        );
        assert_eq!(
            launcher_key_label(Keysym::q, &mods(false, false, false, true)),
            None
        );
        assert_eq!(
            launcher_key_label(Keysym::Return, &mods(false, false, false, true)),
            None
        );
    }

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
    fn menu_shortcut_garbage_parses_to_nothing() {
        assert_eq!(parse_menu_shortcut(""), None);
        assert_eq!(parse_menu_shortcut("⌘"), None);
        assert_eq!(parse_menu_shortcut("⌘QQ"), None);
        assert_eq!(parse_menu_shortcut("⌘F13"), None);
        assert_eq!(parse_menu_shortcut("⌘!"), None);
        assert_eq!(parse_menu_shortcut("Ctrl+Q"), None);
    }

    #[test]
    fn snap_zones_map_arrows() {
        assert_eq!(snap_zone_for_key(Keysym::Left), Some(SnapZone::Left));
        assert_eq!(snap_zone_for_key(Keysym::Right), Some(SnapZone::Right));
        assert_eq!(snap_zone_for_key(Keysym::Up), Some(SnapZone::Top));
        assert_eq!(snap_zone_for_key(Keysym::Down), Some(SnapZone::Bottom));
        assert_eq!(snap_zone_for_key(Keysym::q), None);
    }
}
