// SPDX-License-Identifier: GPL-3.0-or-later
//! App-bindable global shortcuts (Wave 2 gap fill).
//!
//! The C10 table (`keybindings.rs`) is the compositor's own fixed
//! chords; until now an app had no way to claim a chord of its own
//! (a push-to-talk key, a capture hotkey) that fires while another
//! app is focused. This module is that surface, modelled on
//! `org.freedesktop.portal.GlobalShortcuts`: a session binds a list
//! of `{id, description, preferred_trigger}` shortcuts over the
//! bridge (`global-shortcuts-bind`), Genesis arbitrates conflicts,
//! and a press queues a `global-shortcut-activated` bridge event
//! (release queues `global-shortcut-deactivated`, so hold-to-talk
//! works). The Shell forwards the event to the owning app; Genesis
//! never runs app code itself — the same key-router shape as
//! `lock-requested` / `menu-picked`.
//!
//! Arbitration, in order:
//!
//! * **System chords are reserved.** A trigger that collides with
//!   any row of the C10 table (lock, launcher, screenshot, media,
//!   snap, overview, switcher, workspace) is refused per-shortcut
//!   with `"reserved by system shortcut <label>"` — an app can
//!   never shadow Super+L, so the lock bypass is structural, not
//!   an ordering accident. The rest of the bind list still binds
//!   (the portal returns the bound subset; so do we).
//! * **One owner per trigger.** A trigger another session already
//!   bound is refused (`"trigger already bound"`); first binder
//!   wins until it unbinds. Re-binding replaces the session's own
//!   set atomically, so an app re-registering its own chord is
//!   never in conflict with itself.
//! * **No typing theft.** A trigger needs a real modifier (Ctrl /
//!   Alt / Logo), except bare F1–F24 (the push-to-talk convention).
//!   A bare or Shift-only letter would steal typing from every
//!   focused app, so it is refused at bind time.
//!
//! Dispatch order lives in `input.rs::handle_global_key`: media and
//! lock keys first (lock bypasses everything), nothing fires while
//! locked, an open switcher/overview owns its keys, launcher and
//! screenshot bypass, the focused app's menu shortcut wins over
//! another app's global chord (C10 app-wins), and an active
//! keyboard-shortcuts inhibitor forwards the key raw instead of
//! firing a global chord. A deactivation is the one exception: it
//! fires on release even if the session locked or a modal opened
//! while the key was held, so an app never wedges in the held
//! state.
//!
//! Lifetime: bindings belong to the named session. The Shell
//! unbinds on app exit (`global-shortcuts-unbind`); if the bridge
//! itself drops (the Runtime is gone, nobody can receive events),
//! every binding is cleared so no stale chord keeps swallowing
//! keys — see `BridgeServer::poll`.

use serde::{Deserialize, Serialize};
use smithay::input::keyboard::{Keysym, ModifiersState};

use crate::keybindings::KEYBINDINGS;
use crate::marker;
use crate::server::GenesisState;
use crate::shortcuts::ShortcutMods;

/// Most shortcuts one bind call may claim. The bridge line cap is
/// 4 KB, so this is a sanity bound, not the binding constraint.
pub const MAX_SHORTCUTS_PER_BIND: usize = 32;

/// One shortcut as an app asks to bind it (portal shape).
/// `preferred_trigger` is the portal field name; `trigger` is
/// accepted as an alias, and wins when both are sent.
#[derive(Debug, Clone, Deserialize)]
pub struct ShortcutRequest {
    pub id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub preferred_trigger: Option<String>,
    #[serde(default)]
    pub trigger: Option<String>,
}

/// One shortcut as the bridge reports it: what was asked, the
/// canonical trigger Genesis bound (empty when refused), and the
/// refusal reason when `bound` is false.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ShortcutJson {
    pub session: String,
    pub id: String,
    pub description: String,
    pub trigger: String,
    pub bound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A live binding.
#[derive(Debug, Clone)]
struct BoundShortcut {
    session: String,
    id: String,
    description: String,
    /// Canonical trigger text (`"CTRL+ALT+t"`).
    trigger: String,
    mods: ShortcutMods,
    keysym: Keysym,
}

impl BoundShortcut {
    fn json(&self) -> ShortcutJson {
        ShortcutJson {
            session: self.session.clone(),
            id: self.id.clone(),
            description: self.description.clone(),
            trigger: self.trigger.clone(),
            bound: true,
            error: None,
        }
    }
}

/// The chord currently held down, so the release can deactivate it
/// even if the modifiers came up first (or the session locked).
#[derive(Debug, Clone)]
struct ActiveShortcut {
    session: String,
    id: String,
    trigger: String,
    keysym: Keysym,
}

/// The registry: every session's bindings plus the held chord.
#[derive(Debug, Default)]
pub struct GlobalShortcuts {
    bindings: Vec<BoundShortcut>,
    /// Chords held right now — several can be held at once
    /// (push-to-talk plus a mute toggle), each deactivates on its
    /// own key's release.
    active: Vec<ActiveShortcut>,
}

impl GlobalShortcuts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind (replacing) `session`'s shortcut set. Returns one
    /// result per request, in request order; refused entries carry
    /// the reason and bind nothing, the rest bind. A held chord
    /// owned by this session is dropped with its set — the caller
    /// (`GenesisState::bind_global_shortcuts`) queues the matching
    /// deactivation first.
    pub fn bind(&mut self, session: &str, requests: &[ShortcutRequest]) -> Vec<ShortcutJson> {
        self.bindings.retain(|b| b.session != session);
        self.active.retain(|active| active.session != session);
        let mut results = Vec::with_capacity(requests.len());
        let mut seen_ids: Vec<&str> = Vec::new();
        for request in requests {
            let refused = |error: String| ShortcutJson {
                session: session.to_string(),
                id: request.id.clone(),
                description: request.description.clone(),
                trigger: String::new(),
                bound: false,
                error: Some(error),
            };
            if let Err(error) = validate_id(&request.id) {
                results.push(refused(error.to_string()));
                continue;
            }
            if request.description.is_empty() || request.description.chars().count() > 256 {
                results.push(refused("description must be 1-256 characters".to_string()));
                continue;
            }
            if seen_ids.contains(&request.id.as_str()) {
                results.push(refused("duplicate id".to_string()));
                continue;
            }
            seen_ids.push(request.id.as_str());
            let Some(trigger_text) = request
                .trigger
                .as_deref()
                .or(request.preferred_trigger.as_deref())
            else {
                results.push(refused("missing trigger".to_string()));
                continue;
            };
            let (mods, keysym, canonical) = match parse_trigger(trigger_text) {
                Ok(parsed) => parsed,
                Err(error) => {
                    results.push(refused(error.to_string()));
                    continue;
                }
            };
            if let Some(system) = KEYBINDINGS
                .iter()
                .find(|b| b.mods == mods && b.keysym == keysym)
            {
                results.push(refused(format!(
                    "reserved by system shortcut {}",
                    system.label
                )));
                continue;
            }
            if self
                .bindings
                .iter()
                .any(|b| b.mods == mods && b.keysym == keysym)
            {
                // The session's own old set was dropped above, so
                // any collision here is another session's (or an
                // earlier entry of this same bind call).
                results.push(refused("trigger already bound".to_string()));
                continue;
            }
            let bound = BoundShortcut {
                session: session.to_string(),
                id: request.id.clone(),
                description: request.description.clone(),
                trigger: canonical,
                mods,
                keysym,
            };
            results.push(bound.json());
            self.bindings.push(bound);
        }
        results
    }

    /// Every binding, or one session's when `session` is given.
    pub fn list(&self, session: Option<&str>) -> Vec<ShortcutJson> {
        self.bindings
            .iter()
            .filter(|b| session.is_none_or(|s| b.session == s))
            .map(BoundShortcut::json)
            .collect()
    }

    /// Remove a session's bindings (one `id`, or all of them).
    /// Returns how many were removed. A held chord that is removed
    /// is dropped; the caller queues its deactivation.
    pub fn unbind(&mut self, session: &str, id: Option<&str>) -> usize {
        let before = self.bindings.len();
        self.bindings
            .retain(|b| !(b.session == session && id.is_none_or(|i| b.id == i)));
        self.active
            .retain(|active| !(active.session == session && id.is_none_or(|i| active.id == i)));
        before - self.bindings.len()
    }

    /// Drop every binding (the bridge went away — nobody can
    /// receive activations, so no chord may keep swallowing keys).
    pub fn clear_all(&mut self) -> usize {
        let removed = self.bindings.len();
        self.bindings.clear();
        self.active.clear();
        removed
    }

    /// The held chord, when it belongs to `session` (and `id`,
    /// when given) — the caller queues its deactivation before a
    /// bind/unbind drops it.
    fn held_by(&self, session: &str, id: Option<&str>) -> Vec<ActiveShortcut> {
        self.active
            .iter()
            .filter(|active| active.session == session && id.is_none_or(|i| active.id == i))
            .cloned()
            .collect()
    }
}

fn validate_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() || id.chars().count() > 64 {
        return Err("id must be 1-64 characters");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("id may only contain letters, digits, '.', '_' and '-'");
    }
    Ok(())
}

/// Parse a portal-style trigger into (modifiers, keysym, canonical
/// text). Accepted shapes: `"CTRL+ALT+t"`, `"LOGO+space"`,
/// `"<Ctrl><Alt>t"` (GTK style), and the menu glyphs (`"⌃⌥t"`).
/// Modifier names: CTRL/CONTROL, ALT, SHIFT, LOGO/SUPER/META/CMD.
/// The key is a single letter/digit (case-insensitive; Shift is a
/// modifier, so `"CTRL+T"` and `"CTRL+t"` are the same chord and
/// `"CTRL+SHIFT+t"` is the shifted one), an F1–F24 key, or a name:
/// space, return/enter, escape/esc, tab, delete, backspace, home,
/// end, page_up, page_down, left/right/up/down, print, minus,
/// equal, comma, period, slash, backslash, semicolon, apostrophe,
/// bracketleft, bracketright, grave.
///
/// A trigger needs Ctrl, Alt or Logo — except a bare F-key, the
/// push-to-talk convention. Anything unparseable is refused, never
/// guessed (the menu parser's fail-closed rule).
pub fn parse_trigger(text: &str) -> Result<(ShortcutMods, Keysym, String), &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty trigger");
    }
    // Glyph prefixes (the menu-shortcut spelling) reuse that parser.
    if text.starts_with(['\u{2318}', '\u{2303}', '\u{2325}', '\u{21e7}']) {
        let (mods, keysym) =
            crate::shortcuts::parse_menu_shortcut(text).ok_or("unparseable trigger")?;
        return finish_trigger(mods, keysym);
    }
    let (mod_names, key_name): (Vec<String>, String) = if text.contains('<') {
        // GTK style: <Ctrl><Alt>t
        let mut names = Vec::new();
        let mut rest = text;
        while let Some(stripped) = rest.strip_prefix('<') {
            let Some(end) = stripped.find('>') else {
                return Err("unparseable trigger");
            };
            names.push(stripped[..end].to_string());
            rest = &stripped[end + 1..];
        }
        if rest.is_empty() || rest.contains(['<', '>']) {
            return Err("unparseable trigger");
        }
        (names, rest.to_string())
    } else {
        let parts: Vec<&str> = text.split('+').collect();
        let Some((key, mods)) = parts.split_last() else {
            return Err("unparseable trigger");
        };
        if key.is_empty() || mods.iter().any(|m| m.is_empty()) {
            return Err("unparseable trigger");
        }
        (
            mods.iter().map(|m| m.to_string()).collect(),
            key.to_string(),
        )
    };
    let mut mods = ShortcutMods::default();
    for name in &mod_names {
        let slot = match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => &mut mods.ctrl,
            "alt" => &mut mods.alt,
            "shift" => &mut mods.shift,
            "logo" | "super" | "meta" | "cmd" | "command" | "win" => &mut mods.logo,
            _ => return Err("unknown modifier in trigger"),
        };
        if *slot {
            return Err("duplicate modifier in trigger");
        }
        *slot = true;
    }
    let keysym = parse_key_name(&key_name, mods.shift).ok_or("unknown key in trigger")?;
    finish_trigger(mods, keysym)
}

fn finish_trigger(
    mods: ShortcutMods,
    keysym: Keysym,
) -> Result<(ShortcutMods, Keysym, String), &'static str> {
    let bare_f_key = is_f_key(keysym);
    if !mods.ctrl && !mods.alt && !mods.logo && !bare_f_key {
        return Err("trigger needs a Ctrl, Alt or Logo modifier");
    }
    Ok((mods, keysym, canonical_trigger(mods, keysym)))
}

fn is_f_key(keysym: Keysym) -> bool {
    matches!(
        keysym,
        Keysym::F1
            | Keysym::F2
            | Keysym::F3
            | Keysym::F4
            | Keysym::F5
            | Keysym::F6
            | Keysym::F7
            | Keysym::F8
            | Keysym::F9
            | Keysym::F10
            | Keysym::F11
            | Keysym::F12
            | Keysym::F13
            | Keysym::F14
            | Keysym::F15
            | Keysym::F16
            | Keysym::F17
            | Keysym::F18
            | Keysym::F19
            | Keysym::F20
            | Keysym::F21
            | Keysym::F22
            | Keysym::F23
            | Keysym::F24
    )
}

fn parse_key_name(name: &str, shift: bool) -> Option<Keysym> {
    let lower = name.to_ascii_lowercase();
    let named = match lower.as_str() {
        "space" => Some(Keysym::space),
        "return" | "enter" => Some(Keysym::Return),
        "escape" | "esc" => Some(Keysym::Escape),
        "tab" => Some(Keysym::Tab),
        "delete" | "del" => Some(Keysym::Delete),
        "backspace" => Some(Keysym::BackSpace),
        "home" => Some(Keysym::Home),
        "end" => Some(Keysym::End),
        "page_up" | "prior" => Some(Keysym::Page_Up),
        "page_down" | "next" => Some(Keysym::Page_Down),
        "left" => Some(Keysym::Left),
        "right" => Some(Keysym::Right),
        "up" => Some(Keysym::Up),
        "down" => Some(Keysym::Down),
        "print" => Some(Keysym::Print),
        "minus" => Some(Keysym::minus),
        "equal" => Some(Keysym::equal),
        "comma" => Some(Keysym::comma),
        "period" => Some(Keysym::period),
        "slash" => Some(Keysym::slash),
        "backslash" => Some(Keysym::backslash),
        "semicolon" => Some(Keysym::semicolon),
        "apostrophe" => Some(Keysym::apostrophe),
        "bracketleft" => Some(Keysym::bracketleft),
        "bracketright" => Some(Keysym::bracketright),
        "grave" => Some(Keysym::grave),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    if let Some(number) = lower.strip_prefix('f') {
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
                13 => Some(Keysym::F13),
                14 => Some(Keysym::F14),
                15 => Some(Keysym::F15),
                16 => Some(Keysym::F16),
                17 => Some(Keysym::F17),
                18 => Some(Keysym::F18),
                19 => Some(Keysym::F19),
                20 => Some(Keysym::F20),
                21 => Some(Keysym::F21),
                22 => Some(Keysym::F22),
                23 => Some(Keysym::F23),
                24 => Some(Keysym::F24),
                _ => None,
            };
        }
        return None;
    }
    let mut chars = name.chars();
    let c = chars.next()?;
    if chars.next().is_some() || !c.is_ascii_alphanumeric() {
        return None;
    }
    let c = if shift {
        c.to_ascii_uppercase()
    } else {
        c.to_ascii_lowercase()
    };
    Some(Keysym::from_char(c))
}

/// The canonical trigger text: modifiers in CTRL, ALT, SHIFT, LOGO
/// order, then the key name. This is what bind/list replies and
/// activation events carry, whatever spelling the app sent.
fn canonical_trigger(mods: ShortcutMods, keysym: Keysym) -> String {
    let mut parts: Vec<String> = Vec::new();
    if mods.ctrl {
        parts.push("CTRL".to_string());
    }
    if mods.alt {
        parts.push("ALT".to_string());
    }
    if mods.shift {
        parts.push("SHIFT".to_string());
    }
    if mods.logo {
        parts.push("LOGO".to_string());
    }
    parts.push(key_name(keysym));
    parts.join("+")
}

fn key_name(keysym: Keysym) -> String {
    let named = match keysym {
        Keysym::space => Some("space"),
        Keysym::Return => Some("Return"),
        Keysym::Escape => Some("Escape"),
        Keysym::Tab => Some("Tab"),
        Keysym::Delete => Some("Delete"),
        Keysym::BackSpace => Some("BackSpace"),
        Keysym::Home => Some("Home"),
        Keysym::End => Some("End"),
        Keysym::Page_Up => Some("Page_Up"),
        Keysym::Page_Down => Some("Page_Down"),
        Keysym::Left => Some("Left"),
        Keysym::Right => Some("Right"),
        Keysym::Up => Some("Up"),
        Keysym::Down => Some("Down"),
        Keysym::Print => Some("Print"),
        Keysym::minus => Some("minus"),
        Keysym::equal => Some("equal"),
        Keysym::comma => Some("comma"),
        Keysym::period => Some("period"),
        Keysym::slash => Some("slash"),
        Keysym::backslash => Some("backslash"),
        Keysym::semicolon => Some("semicolon"),
        Keysym::apostrophe => Some("apostrophe"),
        Keysym::bracketleft => Some("bracketleft"),
        Keysym::bracketright => Some("bracketright"),
        Keysym::grave => Some("grave"),
        _ => None,
    };
    if let Some(name) = named {
        return name.to_string();
    }
    // F-keys and single characters: the keysym's own name, with a
    // letter lowercased (Shift is already spelled out as a
    // modifier, so the letter itself stays lowercase).
    let raw = format!("{keysym:?}");
    let raw = raw.strip_prefix("XK_").unwrap_or(&raw).to_string();
    if raw.len() == 1 {
        raw.to_ascii_lowercase()
    } else if let Some(digit) = raw.strip_prefix('_') {
        digit.to_string()
    } else {
        raw
    }
}

fn shortcut_event(kind: &str, active: &ActiveShortcut, timestamp_ms: u64) -> String {
    serde_json::json!({
        "v": 1,
        "event": kind,
        "session": active.session,
        "id": active.id,
        "trigger": active.trigger,
        "timestamp_ms": timestamp_ms,
    })
    .to_string()
}

impl GenesisState {
    fn queue_shortcut_event(&mut self, kind: &str, active: &ActiveShortcut) {
        let timestamp_ms = self.start_time.elapsed().as_millis() as u64;
        self.pending_bridge_events
            .push(shortcut_event(kind, active, timestamp_ms));
    }

    /// Bridge `global-shortcuts-bind`: replace the session's set.
    /// A held chord of the session deactivates first, so the app
    /// never wedges held across a rebind.
    pub fn bind_global_shortcuts(
        &mut self,
        session: &str,
        requests: &[ShortcutRequest],
    ) -> Vec<ShortcutJson> {
        for held in self.global_shortcuts.held_by(session, None) {
            self.queue_shortcut_event("global-shortcut-deactivated", &held);
        }
        let results = self.global_shortcuts.bind(session, requests);
        for result in &results {
            if result.bound {
                marker!(
                    "GLOBAL SHORTCUT BOUND session={} id={} trigger={}",
                    result.session,
                    result.id,
                    result.trigger
                );
            } else {
                marker!(
                    "GLOBAL SHORTCUT REFUSED session={} id={} error={}",
                    result.session,
                    result.id,
                    result.error.as_deref().unwrap_or("")
                );
            }
        }
        results
    }

    /// Bridge `global-shortcuts-unbind`: remove one id or the
    /// session's whole set, deactivating a held chord it removes.
    pub fn unbind_global_shortcuts(&mut self, session: &str, id: Option<&str>) -> usize {
        for held in self.global_shortcuts.held_by(session, id) {
            self.queue_shortcut_event("global-shortcut-deactivated", &held);
        }
        let removed = self.global_shortcuts.unbind(session, id);
        if removed > 0 {
            marker!(
                "GLOBAL SHORTCUT UNBOUND session={session} id={} removed={removed}",
                id.unwrap_or("(all)")
            );
        }
        removed
    }

    /// A key press against the app bindings (called from
    /// `handle_global_key` after every system/menu/conflict branch
    /// has had its say). True when a binding claimed the press —
    /// the caller swallows it. Key repeat of the held chord is
    /// swallowed without re-activating.
    pub fn global_shortcut_press(&mut self, keysym: Keysym, modifiers: &ModifiersState) -> bool {
        if self
            .global_shortcuts
            .active
            .iter()
            .any(|active| active.keysym == keysym)
        {
            // Repeat of a held chord: already activated.
            return true;
        }
        let Some(bound) = self
            .global_shortcuts
            .bindings
            .iter()
            .find(|b| b.keysym == keysym && b.mods.matches(modifiers))
            .cloned()
        else {
            return false;
        };
        let active = ActiveShortcut {
            session: bound.session,
            id: bound.id,
            trigger: bound.trigger,
            keysym,
        };
        marker!(
            "GLOBAL SHORTCUT ACTIVATED session={} id={} trigger={}",
            active.session,
            active.id,
            active.trigger
        );
        self.queue_shortcut_event("global-shortcut-activated", &active);
        self.global_shortcuts.active.push(active);
        true
    }

    /// A key release: deactivates the held chord when its key comes
    /// up, whatever the modifiers (or lock/modal state) are now.
    /// True when the release belonged to a held chord — the caller
    /// swallows it, since the press never reached a client.
    pub fn global_shortcut_release(&mut self, keysym: Keysym) -> bool {
        let Some(position) = self
            .global_shortcuts
            .active
            .iter()
            .position(|active| active.keysym == keysym)
        else {
            return false;
        };
        let active = self.global_shortcuts.active.remove(position);
        marker!(
            "GLOBAL SHORTCUT DEACTIVATED session={} id={} trigger={}",
            active.session,
            active.id,
            active.trigger
        );
        self.queue_shortcut_event("global-shortcut-deactivated", &active);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, trigger: &str) -> ShortcutRequest {
        ShortcutRequest {
            id: id.to_string(),
            description: format!("{id} action"),
            preferred_trigger: Some(trigger.to_string()),
            trigger: None,
        }
    }

    fn mods(ctrl: bool, alt: bool, shift: bool, logo: bool) -> ModifiersState {
        ModifiersState {
            ctrl,
            alt,
            shift,
            logo,
            ..Default::default()
        }
    }

    #[test]
    fn trigger_spellings_canonicalise() {
        for (text, canonical) in [
            ("CTRL+ALT+t", "CTRL+ALT+t"),
            ("ctrl+alt+T", "CTRL+ALT+t"),
            ("<Ctrl><Alt>t", "CTRL+ALT+t"),
            ("⌃⌥t", "CTRL+ALT+t"),
            ("SUPER+SHIFT+s", "SHIFT+LOGO+s"),
            ("LOGO+space", "LOGO+space"),
            ("CTRL+SHIFT+1", "CTRL+SHIFT+1"),
            ("F9", "F9"),
            ("ALT+F4", "ALT+F4"),
            ("CTRL+Return", "CTRL+Return"),
        ] {
            let (_, _, got) = parse_trigger(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(got, canonical, "trigger {text}");
        }
        // Shift is a modifier: the shifted letter is a different chord.
        let (_, plain, _) = parse_trigger("CTRL+t").unwrap();
        let (_, shifted, _) = parse_trigger("CTRL+SHIFT+t").unwrap();
        assert_eq!(plain, Keysym::t);
        assert_eq!(shifted, Keysym::T);
    }

    #[test]
    fn trigger_garbage_and_typing_theft_are_refused() {
        for text in [
            "",
            "CTRL+",
            "CTRL++t",
            "HYPER+t",
            "CTRL+CTRL+t",
            "CTRL+banana",
            "CTRL+F25",
            "t",
            "SHIFT+t",
            "space",
        ] {
            assert!(parse_trigger(text).is_err(), "trigger {text:?} must refuse");
        }
    }

    #[test]
    fn bind_refuses_system_and_cross_session_conflicts() {
        let mut registry = GlobalShortcuts::new();
        let results = registry.bind(
            "runtime:1",
            &[
                request("talk", "F9"),
                request("lock-steal", "LOGO+l"),
                request("snap-steal", "CTRL+Left"),
                request("launcher-steal", "LOGO+space"),
            ],
        );
        assert!(results[0].bound);
        for refused in &results[1..] {
            assert!(!refused.bound);
            assert!(
                refused
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .starts_with("reserved by system shortcut"),
                "{refused:?}"
            );
        }
        // Another session cannot take the bound trigger, but can
        // bind its own; the refused entry does not block the rest.
        let results = registry.bind(
            "runtime:2",
            &[request("talk2", "F9"), request("shot", "CTRL+ALT+s")],
        );
        assert!(!results[0].bound);
        assert_eq!(results[0].error.as_deref(), Some("trigger already bound"));
        assert!(results[1].bound);
        assert_eq!(registry.list(None).len(), 2);
        assert_eq!(registry.list(Some("runtime:1")).len(), 1);
    }

    #[test]
    fn rebind_replaces_own_set_and_unbind_frees_the_trigger() {
        let mut registry = GlobalShortcuts::new();
        registry.bind("runtime:1", &[request("talk", "F9")]);
        // Rebinding the same chord is not a self-conflict.
        let results = registry.bind("runtime:1", &[request("talk", "F9")]);
        assert!(results[0].bound);
        // Rebinding to a new set drops the old trigger.
        registry.bind("runtime:1", &[request("mute", "F10")]);
        assert_eq!(registry.list(Some("runtime:1"))[0].trigger, "F10");
        let results = registry.bind("runtime:2", &[request("talk", "F9")]);
        assert!(results[0].bound);
        // Unbind by id, then the whole set.
        assert_eq!(registry.unbind("runtime:2", Some("talk")), 1);
        assert_eq!(registry.unbind("runtime:2", Some("talk")), 0);
        assert_eq!(registry.unbind("runtime:1", None), 1);
        assert!(registry.list(None).is_empty());
    }

    #[test]
    fn bind_validates_ids_descriptions_and_duplicates() {
        let mut registry = GlobalShortcuts::new();
        let mut no_description = request("ok", "F9");
        no_description.description = String::new();
        let results = registry.bind(
            "runtime:1",
            &[
                request("bad id!", "F9"),
                no_description,
                request("dup", "F10"),
                request("dup", "F11"),
                ShortcutRequest {
                    id: "notrigger".to_string(),
                    description: "x".to_string(),
                    preferred_trigger: None,
                    trigger: None,
                },
            ],
        );
        assert!(!results[0].bound);
        assert!(!results[1].bound);
        assert!(results[2].bound);
        assert_eq!(results[3].error.as_deref(), Some("duplicate id"));
        assert_eq!(results[4].error.as_deref(), Some("missing trigger"));
    }

    #[test]
    fn press_matching_is_exact() {
        let mut registry = GlobalShortcuts::new();
        registry.bind("runtime:1", &[request("term", "CTRL+ALT+t")]);
        let bound = &registry.bindings[0];
        assert!(bound.mods.matches(&mods(true, true, false, false)));
        assert!(!bound.mods.matches(&mods(true, true, true, false)));
        assert!(!bound.mods.matches(&mods(true, false, false, false)));
        // Caps lock does not break the chord.
        let mut with_caps = mods(true, true, false, false);
        with_caps.caps_lock = true;
        assert!(bound.mods.matches(&with_caps));
    }

    #[test]
    fn clear_all_drops_everything() {
        let mut registry = GlobalShortcuts::new();
        registry.bind("runtime:1", &[request("talk", "F9")]);
        registry.bind("runtime:2", &[request("shot", "CTRL+ALT+s")]);
        assert_eq!(registry.clear_all(), 2);
        assert!(registry.list(None).is_empty());
    }
}
