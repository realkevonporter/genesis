// SPDX-License-Identifier: GPL-3.0-or-later
//! The global-keybinding registry (gap unit 19).
//!
//! Every chord the compositor claims, in one table: the lock keys
//! (C10 decision 1), the power / sleep keys (a short press
//! suspends — see `power.rs`), the launcher key (C10 follow-up),
//! the screenshot
//! key (Print, gap unit 24), the volume keys (XF86Audio*, gap
//! unit 25) and the brightness keys (XF86MonBrightness*, gap
//! unit 27), the snap keys
//! (C10 decision 2), the tiling-mode key (Super+T), the overview key and the switcher triggers
//! (Phase C6), and the workspace chords (C6, moved one modifier over
//! by C10). `input.rs::handle_global_key` consults the table instead
//! of a chain of ad-hoc predicates, so a later unit adds a binding by
//! adding a row — and the collision test below proves no two rows
//! claim the same chord.
//!
//! Chords are EXACT: a row matches only when the held modifiers are
//! exactly the row's (caps lock and num lock ignored — see
//! `ShortcutMods`). A chord with an extra modifier held is not the
//! chord, so it forwards to the focused client like any ordinary key.
//! That tightens two loose predicates the table replaces: the overview
//! used to fire on F3 with any modifiers, and the switcher trigger
//! ignored Ctrl/Shift (and let logo win over alt). No check, app, or
//! documented behavior relied on the loose chords; exactness is the
//! C10 lock-key precedent applied to the whole table.
//!
//! The table covers only the "cold" triggers — a key press while
//! nothing modal is open. The modal branches (an open switcher or
//! overview owns its keys) and the conflict rule (app wins when
//! focused) live in `handle_global_key`; the table says which chord
//! fired and whether it bypasses the conflict rule (lock and launcher
//! only — see the C10 design), and the dispatch there acts on it.

use smithay::input::keyboard::{Keysym, ModifiersState};

use crate::shortcuts::ShortcutMods;
use crate::switcher::SwitcherMode;
use crate::tiling::SnapZone;

/// What a claimed chord does. The dispatch in `handle_global_key`
/// acts on the action; the matching here never touches state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// Lock the session (bridge event `lock-requested` — the Shell
    /// acts on it; Genesis cannot lock, see `session_lock.rs`).
    Lock,
    /// Open the shell's launcher (bridge event
    /// `launcher-requested` — the Shell acts on it).
    Launcher,
    /// Suspend the machine (a short press of the power or sleep
    /// key — see `power.rs`). Consumed, never forwarded to
    /// clients, and it fires even while locked or modal: putting
    /// a locked machine to sleep is the point of the key.
    Suspend(SuspendKey),
    /// Take a screenshot (bridge event `screenshot-requested` —
    /// the Shell runs unit 23's `sevyn screenshot`; Genesis stays a
    /// key router, it does not write user files).
    Screenshot,
    /// A volume key (bridge event `volume-key` with the direction
    /// — the Shell commits it to the existing volume backend).
    Volume(VolumeKey),
    /// A brightness key (bridge event `brightness-key` with the
    /// direction — the Shell commits it to statusd's backlight,
    /// gap unit 26).
    Brightness(BrightnessKey),
    /// Snap the focused window to a zone. Ctrl+Down is "less":
    /// a snapped window un-snaps, a maximized window restores,
    /// anything else takes the bottom half — see the dispatch.
    Snap(SnapZone),
    /// Toggle persistent tiling mode on the current workspace
    /// (Super+T — the same toggle the bridge `tiling-mode` op
    /// drives; see `tiling.rs`).
    TilingToggle,
    /// Open the overview (Mission Control).
    Overview,
    /// Open the window switcher in a mode.
    Switcher(SwitcherMode),
    /// Switch to the adjacent workspace (`left`: previous / next).
    WorkspaceSwitch { left: bool },
    /// Move the focused window to the adjacent workspace.
    WorkspaceMove { left: bool },
}

/// Which suspend key fired. The suspend reason carries the name
/// (`"power-key"` / `"sleep-key"` — the `suspending` bridge event
/// and the `SUSPENDING` marker).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspendKey {
    Power,
    Sleep,
}

impl SuspendKey {
    pub fn reason(self) -> &'static str {
        match self {
            SuspendKey::Power => "power-key",
            SuspendKey::Sleep => "sleep-key",
        }
    }
}

/// Which volume key fired (gap unit 25). The bridge event carries
/// the direction as `"up"` / `"down"` / `"mute"` (`as_str`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKey {
    Up,
    Down,
    Mute,
}

impl VolumeKey {
    pub fn as_str(self) -> &'static str {
        match self {
            VolumeKey::Up => "up",
            VolumeKey::Down => "down",
            VolumeKey::Mute => "mute",
        }
    }
}

/// Which brightness key fired (gap unit 27). The bridge event
/// carries the direction as `"up"` / `"down"` (`as_str`). No mute
/// analogue — the floor (unit 26) is the bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrightnessKey {
    Up,
    Down,
}

impl BrightnessKey {
    pub fn as_str(self) -> &'static str {
        match self {
            BrightnessKey::Up => "up",
            BrightnessKey::Down => "down",
        }
    }
}

/// One claimed chord: the exact modifiers, the keysym, what it does,
/// whether it bypasses the conflict rule, and the marker label
/// (`"ctrl-super+q"`, `"super+space"` — the labels the dispatch
/// markers carry, so a log line names the chord that fired).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keybinding {
    pub mods: ShortcutMods,
    pub keysym: Keysym,
    pub action: KeyAction,
    pub bypass_conflict: bool,
    pub label: &'static str,
}

const fn m(ctrl: bool, alt: bool, shift: bool, logo: bool) -> ShortcutMods {
    ShortcutMods {
        ctrl,
        alt,
        shift,
        logo,
    }
}

/// Every chord the compositor claims. Order is documentation, not
/// disambiguation: matching is exact, so at most one row can match
/// any (modifiers, keysym) — the collision test proves it.
pub static KEYBINDINGS: &[Keybinding] = &[
    // Lock keys (C10 decision 1): bypass the conflict rule, so the
    // user can always lock — a fullscreen app must never be able to
    // block locking. They fire before the modal branches.
    Keybinding {
        mods: m(true, false, false, true),
        keysym: Keysym::q,
        action: KeyAction::Lock,
        bypass_conflict: true,
        label: "ctrl-super+q",
    },
    Keybinding {
        mods: m(false, false, false, true),
        keysym: Keysym::l,
        action: KeyAction::Lock,
        bypass_conflict: true,
        label: "super+l",
    },
    // Power / sleep keys: XF86PowerOff (evdev KEY_POWER) and
    // XF86Sleep (evdev KEY_SLEEP), no modifiers, exact. A
    // lock-style bypass, and stronger: the dispatch fires them
    // before the locked and modal branches and swallows the
    // release too — a power key is never a client's key, and
    // holding it must not re-suspend after resume (the held-edge
    // tracking in `power.rs` ignores repeats). Short press =
    // sleep; there is no long-press action. `input.rs` also
    // matches the raw evdev codes, for keymaps that do not map
    // these keysyms.
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::XF86_PowerOff,
        action: KeyAction::Suspend(SuspendKey::Power),
        bypass_conflict: true,
        label: "xf86power-off",
    },
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::XF86_Sleep,
        action: KeyAction::Suspend(SuspendKey::Sleep),
        bypass_conflict: true,
        label: "xf86sleep",
    },
    // Launcher key (C10 follow-up, Kevon 2026-12-06): Cmd+Space
    // opens the shell's Spotlight. A lock-style bypass, not an
    // app-wins chord — no app can swallow it — but it sits after the
    // modal branches, so an open switcher / overview still owns its
    // keys. The keysym is the `modified_sym()` the filter resolves,
    // so `space` is the space key (it has no shifted variant).
    Keybinding {
        mods: m(false, false, false, true),
        keysym: Keysym::space,
        action: KeyAction::Launcher,
        bypass_conflict: true,
        label: "super+space",
    },
    // Screenshot key (gap unit 24): Print alone (the Windows/Linux
    // convention; the GF65 keyboard has the key). A lock-style
    // bypass like the launcher — no app may swallow it, a text field
    // must not eat Print — but after the modal branches, and never
    // while locked (the locked early-return in the dispatch; the
    // capture path would refuse a lock surface anyway).
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::Print,
        action: KeyAction::Screenshot,
        bypass_conflict: true,
        label: "print",
    },
    // Volume keys (gap unit 25): the XF86 media keys, no modifiers,
    // exact. A lock-style bypass — media keys are never the app's,
    // so they work while typing and in fullscreen — and, unlike the
    // screenshot key, they also fire while locked and while a modal
    // is open (macOS/Windows behavior; volume is not a security
    // surface). Key repeat arrives as repeated presses, so
    // hold-to-ramp is one step per press with no timer code.
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::XF86_AudioRaiseVolume,
        action: KeyAction::Volume(VolumeKey::Up),
        bypass_conflict: true,
        label: "xf86audio-raise-volume",
    },
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::XF86_AudioLowerVolume,
        action: KeyAction::Volume(VolumeKey::Down),
        bypass_conflict: true,
        label: "xf86audio-lower-volume",
    },
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::XF86_AudioMute,
        action: KeyAction::Volume(VolumeKey::Mute),
        bypass_conflict: true,
        label: "xf86audio-mute",
    },
    // Brightness keys (gap unit 27): the XF86 monitor-brightness
    // keys, no modifiers, exact — the volume keys' shape exactly.
    // A lock-style bypass, and they fire while locked and modal
    // like volume: brightness is not a security surface, and it is
    // also the recovery path if the panel is ever too dim to read
    // the lock screen. Key repeat is repeated presses.
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::XF86_MonBrightnessUp,
        action: KeyAction::Brightness(BrightnessKey::Up),
        bypass_conflict: true,
        label: "xf86mon-brightness-up",
    },
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::XF86_MonBrightnessDown,
        action: KeyAction::Brightness(BrightnessKey::Down),
        bypass_conflict: true,
        label: "xf86mon-brightness-down",
    },
    // Snap keys (C10 decision 2): Ctrl+arrows snap the focused
    // window through the C7 machinery. Up is the Top zone, which
    // maximizes through the manager (the C7 rule) — there is no
    // top-half snap.
    Keybinding {
        mods: m(true, false, false, false),
        keysym: Keysym::Left,
        action: KeyAction::Snap(SnapZone::Left),
        bypass_conflict: false,
        label: "ctrl+left",
    },
    Keybinding {
        mods: m(true, false, false, false),
        keysym: Keysym::Right,
        action: KeyAction::Snap(SnapZone::Right),
        bypass_conflict: false,
        label: "ctrl+right",
    },
    Keybinding {
        mods: m(true, false, false, false),
        keysym: Keysym::Up,
        action: KeyAction::Snap(SnapZone::Top),
        bypass_conflict: false,
        label: "ctrl+up",
    },
    Keybinding {
        mods: m(true, false, false, false),
        keysym: Keysym::Down,
        action: KeyAction::Snap(SnapZone::Bottom),
        bypass_conflict: false,
        label: "ctrl+down",
    },
    // Tiling-mode key: Super+T toggles persistent tiling on the
    // current workspace. Not a bypass — an app that registered
    // Super+T in its menus, or holds a shortcuts inhibitor, wins
    // (the conflict rule), like the snap keys.
    Keybinding {
        mods: m(false, false, false, true),
        keysym: Keysym::t,
        action: KeyAction::TilingToggle,
        bypass_conflict: false,
        label: "super+t",
    },
    // Overview key (Phase C6): F3, no modifiers — the C6 decision
    // is "F3 AND three-finger swipe up, NO hot corner".
    Keybinding {
        mods: m(false, false, false, false),
        keysym: Keysym::F3,
        action: KeyAction::Overview,
        bypass_conflict: false,
        label: "f3",
    },
    // Switcher triggers (Phase C6): Cmd-Tab opens the app switcher,
    // Alt-Tab the window switcher. Shift+Tab arrives as
    // ISO_Left_Tab (the shifted Tab keysym), so it has its own rows
    // with Shift held — while the switcher is open it steps
    // backwards (see the modal branch).
    Keybinding {
        mods: m(false, false, false, true),
        keysym: Keysym::Tab,
        action: KeyAction::Switcher(SwitcherMode::Apps),
        bypass_conflict: false,
        label: "super+tab",
    },
    Keybinding {
        mods: m(false, true, false, false),
        keysym: Keysym::Tab,
        action: KeyAction::Switcher(SwitcherMode::Windows),
        bypass_conflict: false,
        label: "alt+tab",
    },
    Keybinding {
        mods: m(false, false, true, true),
        keysym: Keysym::ISO_Left_Tab,
        action: KeyAction::Switcher(SwitcherMode::Apps),
        bypass_conflict: false,
        label: "super+shift+tab",
    },
    Keybinding {
        mods: m(false, true, true, false),
        keysym: Keysym::ISO_Left_Tab,
        action: KeyAction::Switcher(SwitcherMode::Windows),
        bypass_conflict: false,
        label: "alt+shift+tab",
    },
    // Workspace chords (Phase C6, moved one modifier over by C10 —
    // Ctrl+arrows became the snap keys): Ctrl+Cmd+Left/Right
    // switches workspaces; +Shift moves the focused window to the
    // adjacent workspace.
    Keybinding {
        mods: m(true, false, false, true),
        keysym: Keysym::Left,
        action: KeyAction::WorkspaceSwitch { left: true },
        bypass_conflict: false,
        label: "ctrl-super+left",
    },
    Keybinding {
        mods: m(true, false, false, true),
        keysym: Keysym::Right,
        action: KeyAction::WorkspaceSwitch { left: false },
        bypass_conflict: false,
        label: "ctrl-super+right",
    },
    Keybinding {
        mods: m(true, false, true, true),
        keysym: Keysym::Left,
        action: KeyAction::WorkspaceMove { left: true },
        bypass_conflict: false,
        label: "ctrl-super-shift+left",
    },
    Keybinding {
        mods: m(true, false, true, true),
        keysym: Keysym::Right,
        action: KeyAction::WorkspaceMove { left: false },
        bypass_conflict: false,
        label: "ctrl-super-shift+right",
    },
];

/// The binding a (keysym, modifiers) press claims, if any. Exact
/// modifiers — caps lock and num lock are ignored, so a shortcut
/// works with either on (see `ShortcutMods::matches`).
pub fn match_keybinding(keysym: Keysym, modifiers: &ModifiersState) -> Option<&'static Keybinding> {
    let mods = ShortcutMods {
        ctrl: modifiers.ctrl,
        alt: modifiers.alt,
        shift: modifiers.shift,
        logo: modifiers.logo,
    };
    KEYBINDINGS
        .iter()
        .find(|b| b.mods == mods && b.keysym == keysym)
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

    fn action(keysym: Keysym, ctrl: bool, alt: bool, shift: bool, logo: bool) -> Option<KeyAction> {
        match_keybinding(keysym, &mods(ctrl, alt, shift, logo)).map(|b| b.action)
    }

    #[test]
    fn lock_keys_are_exact() {
        assert_eq!(
            action(Keysym::q, true, false, false, true),
            Some(KeyAction::Lock)
        );
        assert_eq!(
            action(Keysym::l, false, false, false, true),
            Some(KeyAction::Lock)
        );
        // Shift added, a modifier missing, or the wrong letter: not
        // the lock key.
        assert_eq!(action(Keysym::q, true, false, true, true), None);
        assert_eq!(action(Keysym::q, false, false, false, true), None);
        assert_eq!(action(Keysym::q, true, false, false, false), None);
        assert_eq!(action(Keysym::l, true, false, false, true), None);
        assert_eq!(action(Keysym::x, true, false, false, true), None);
        // The uppercase keysym (Shift held) is not the lock key.
        assert_eq!(action(Keysym::Q, true, false, false, true), None);
        // The labels are the markers the dispatch carries.
        assert_eq!(
            match_keybinding(Keysym::q, &mods(true, false, false, true)).map(|b| b.label),
            Some("ctrl-super+q")
        );
        assert_eq!(
            match_keybinding(Keysym::l, &mods(false, false, false, true)).map(|b| b.label),
            Some("super+l")
        );
        // Lock bypasses the conflict rule; nothing else does.
        assert!(match_keybinding(Keysym::q, &mods(true, false, false, true))
            .map(|b| b.bypass_conflict)
            .unwrap_or(false));
    }

    #[test]
    fn suspend_keys_are_exact() {
        assert_eq!(
            action(Keysym::XF86_PowerOff, false, false, false, false),
            Some(KeyAction::Suspend(SuspendKey::Power))
        );
        assert_eq!(
            action(Keysym::XF86_Sleep, false, false, false, false),
            Some(KeyAction::Suspend(SuspendKey::Sleep))
        );
        // Any modifier held: not the power / sleep key.
        assert_eq!(
            action(Keysym::XF86_PowerOff, true, false, false, false),
            None
        );
        assert_eq!(action(Keysym::XF86_Sleep, false, false, true, false), None);
        assert_eq!(
            action(Keysym::XF86_PowerOff, false, false, false, true),
            None
        );
        for keysym in [Keysym::XF86_PowerOff, Keysym::XF86_Sleep] {
            assert!(match_keybinding(keysym, &mods(false, false, false, false))
                .map(|b| b.bypass_conflict)
                .unwrap_or(false));
        }
        assert_eq!(SuspendKey::Power.reason(), "power-key");
        assert_eq!(SuspendKey::Sleep.reason(), "sleep-key");
    }

    #[test]
    fn launcher_key_is_exact() {
        assert_eq!(
            action(Keysym::space, false, false, false, true),
            Some(KeyAction::Launcher)
        );
        // Shift added, a modifier missing, or the wrong key: not the
        // launcher key.
        assert_eq!(action(Keysym::space, false, false, true, true), None);
        assert_eq!(action(Keysym::space, true, false, false, true), None);
        assert_eq!(action(Keysym::space, false, false, false, false), None);
        assert_eq!(action(Keysym::space, false, true, false, true), None);
        assert_eq!(action(Keysym::q, false, false, false, true), None);
        assert_eq!(action(Keysym::Return, false, false, false, true), None);
        assert_eq!(
            match_keybinding(Keysym::space, &mods(false, false, false, true)).map(|b| b.label),
            Some("super+space")
        );
        assert!(
            match_keybinding(Keysym::space, &mods(false, false, false, true))
                .map(|b| b.bypass_conflict)
                .unwrap_or(false)
        );
    }

    #[test]
    fn screenshot_key_is_exact() {
        assert_eq!(
            action(Keysym::Print, false, false, false, false),
            Some(KeyAction::Screenshot)
        );
        // Any modifier held: not the screenshot key (Shift+Print is
        // Sys_Req on most layouts — a different keysym entirely).
        assert_eq!(action(Keysym::Print, true, false, false, false), None);
        assert_eq!(action(Keysym::Print, false, false, true, false), None);
        assert_eq!(action(Keysym::Print, false, false, false, true), None);
        assert_eq!(
            match_keybinding(Keysym::Print, &mods(false, false, false, false)).map(|b| b.label),
            Some("print")
        );
        assert!(
            match_keybinding(Keysym::Print, &mods(false, false, false, false))
                .map(|b| b.bypass_conflict)
                .unwrap_or(false)
        );
    }

    #[test]
    fn volume_keys_are_exact() {
        assert_eq!(
            action(Keysym::XF86_AudioRaiseVolume, false, false, false, false),
            Some(KeyAction::Volume(VolumeKey::Up))
        );
        assert_eq!(
            action(Keysym::XF86_AudioLowerVolume, false, false, false, false),
            Some(KeyAction::Volume(VolumeKey::Down))
        );
        assert_eq!(
            action(Keysym::XF86_AudioMute, false, false, false, false),
            Some(KeyAction::Volume(VolumeKey::Mute))
        );
        // Shift/Ctrl/Super held: not the media key.
        assert_eq!(
            action(Keysym::XF86_AudioRaiseVolume, false, false, true, false),
            None
        );
        assert_eq!(
            action(Keysym::XF86_AudioLowerVolume, true, false, false, false),
            None
        );
        assert_eq!(
            action(Keysym::XF86_AudioMute, false, false, false, true),
            None
        );
        for keysym in [
            Keysym::XF86_AudioRaiseVolume,
            Keysym::XF86_AudioLowerVolume,
            Keysym::XF86_AudioMute,
        ] {
            assert!(match_keybinding(keysym, &mods(false, false, false, false))
                .map(|b| b.bypass_conflict)
                .unwrap_or(false));
        }
        assert_eq!(VolumeKey::Up.as_str(), "up");
        assert_eq!(VolumeKey::Down.as_str(), "down");
        assert_eq!(VolumeKey::Mute.as_str(), "mute");
    }

    #[test]
    fn brightness_keys_are_exact() {
        assert_eq!(
            action(Keysym::XF86_MonBrightnessUp, false, false, false, false),
            Some(KeyAction::Brightness(BrightnessKey::Up))
        );
        assert_eq!(
            action(Keysym::XF86_MonBrightnessDown, false, false, false, false),
            Some(KeyAction::Brightness(BrightnessKey::Down))
        );
        // Shift/Ctrl/Super held: not the brightness key.
        assert_eq!(
            action(Keysym::XF86_MonBrightnessUp, false, false, true, false),
            None
        );
        assert_eq!(
            action(Keysym::XF86_MonBrightnessDown, true, false, false, false),
            None
        );
        assert_eq!(
            action(Keysym::XF86_MonBrightnessUp, false, false, false, true),
            None
        );
        for keysym in [Keysym::XF86_MonBrightnessUp, Keysym::XF86_MonBrightnessDown] {
            assert!(match_keybinding(keysym, &mods(false, false, false, false))
                .map(|b| b.bypass_conflict)
                .unwrap_or(false));
        }
        assert_eq!(BrightnessKey::Up.as_str(), "up");
        assert_eq!(BrightnessKey::Down.as_str(), "down");
    }

    #[test]
    fn snap_keys_map_arrows() {
        assert_eq!(
            action(Keysym::Left, true, false, false, false),
            Some(KeyAction::Snap(SnapZone::Left))
        );
        assert_eq!(
            action(Keysym::Right, true, false, false, false),
            Some(KeyAction::Snap(SnapZone::Right))
        );
        assert_eq!(
            action(Keysym::Up, true, false, false, false),
            Some(KeyAction::Snap(SnapZone::Top))
        );
        assert_eq!(
            action(Keysym::Down, true, false, false, false),
            Some(KeyAction::Snap(SnapZone::Bottom))
        );
        // A plain arrow, a shifted one (word-select in a text field,
        // unit 3), or the wrong key: not a snap chord.
        assert_eq!(action(Keysym::q, true, false, false, false), None);
        assert_eq!(action(Keysym::Left, false, false, false, false), None);
        assert_eq!(action(Keysym::Left, true, false, true, false), None);
        // Ctrl+Super+Left is not a snap either — it is the
        // workspace-switch chord (see the workspace test).
        assert_eq!(
            action(Keysym::Left, true, false, false, true),
            Some(KeyAction::WorkspaceSwitch { left: true })
        );
    }

    #[test]
    fn tiling_toggle_key_is_exact() {
        assert_eq!(
            action(Keysym::t, false, false, false, true),
            Some(KeyAction::TilingToggle)
        );
        // Shift (Super+Shift+T), Ctrl, Alt, or no modifier: not
        // the tiling key. The uppercase keysym is not either.
        assert_eq!(action(Keysym::t, false, false, true, true), None);
        assert_eq!(action(Keysym::t, true, false, false, true), None);
        assert_eq!(action(Keysym::t, false, true, false, true), None);
        assert_eq!(action(Keysym::t, false, false, false, false), None);
        assert_eq!(action(Keysym::T, false, false, false, true), None);
        assert_eq!(
            match_keybinding(Keysym::t, &mods(false, false, false, true)).map(|b| b.label),
            Some("super+t")
        );
        assert!(
            !match_keybinding(Keysym::t, &mods(false, false, false, true))
                .map(|b| b.bypass_conflict)
                .unwrap_or(true)
        );
    }

    #[test]
    fn overview_key_is_exact() {
        assert_eq!(
            action(Keysym::F3, false, false, false, false),
            Some(KeyAction::Overview)
        );
        // Tightening (unit 19): the overview used to fire on F3
        // with any modifiers held. An F3 with a modifier is an app's
        // key now, not the overview's.
        assert_eq!(action(Keysym::F3, true, false, false, false), None);
        assert_eq!(action(Keysym::F3, false, false, false, true), None);
        assert_eq!(action(Keysym::F3, false, false, true, false), None);
        assert_eq!(action(Keysym::F3, false, true, false, false), None);
    }

    #[test]
    fn switcher_triggers_are_exact() {
        assert_eq!(
            action(Keysym::Tab, false, false, false, true),
            Some(KeyAction::Switcher(SwitcherMode::Apps))
        );
        assert_eq!(
            action(Keysym::Tab, false, true, false, false),
            Some(KeyAction::Switcher(SwitcherMode::Windows))
        );
        assert_eq!(
            action(Keysym::ISO_Left_Tab, false, false, true, true),
            Some(KeyAction::Switcher(SwitcherMode::Apps))
        );
        assert_eq!(
            action(Keysym::ISO_Left_Tab, false, true, true, false),
            Some(KeyAction::Switcher(SwitcherMode::Windows))
        );
        // Tab alone, or any other key: not a trigger.
        assert_eq!(action(Keysym::Tab, false, false, false, false), None);
        assert_eq!(action(Keysym::Return, false, false, false, true), None);
        assert_eq!(
            action(Keysym::F3, false, false, false, false),
            Some(KeyAction::Overview)
        );
        // Tightening (unit 19): the trigger used to ignore
        // Ctrl/Shift and let logo win over alt. Extra modifiers now
        // mean no trigger — Cmd+Tab is Cmd+Tab.
        assert_eq!(action(Keysym::Tab, true, false, false, true), None);
        assert_eq!(action(Keysym::Tab, false, true, false, true), None);
        assert_eq!(action(Keysym::Tab, true, true, false, false), None);
        assert_eq!(action(Keysym::ISO_Left_Tab, true, false, true, true), None);
    }

    #[test]
    fn workspace_chords_are_exact() {
        assert_eq!(
            action(Keysym::Left, true, false, false, true),
            Some(KeyAction::WorkspaceSwitch { left: true })
        );
        assert_eq!(
            action(Keysym::Right, true, false, false, true),
            Some(KeyAction::WorkspaceSwitch { left: false })
        );
        assert_eq!(
            action(Keysym::Left, true, false, true, true),
            Some(KeyAction::WorkspaceMove { left: true })
        );
        assert_eq!(
            action(Keysym::Right, true, false, true, true),
            Some(KeyAction::WorkspaceMove { left: false })
        );
        // Ctrl+Left is a snap, not a workspace switch; Super+Left
        // alone is nothing; Alt breaks the chord.
        assert_eq!(
            action(Keysym::Left, true, false, false, false),
            Some(KeyAction::Snap(SnapZone::Left))
        );
        assert_eq!(action(Keysym::Left, false, false, false, true), None);
        assert_eq!(action(Keysym::Left, true, true, false, true), None);
        assert_eq!(action(Keysym::Up, true, false, false, true), None);
    }

    #[test]
    fn no_two_rows_claim_one_chord() {
        for (i, a) in KEYBINDINGS.iter().enumerate() {
            for b in &KEYBINDINGS[i + 1..] {
                assert!(
                    !(a.mods == b.mods && a.keysym == b.keysym),
                    "rows {:?} and {:?} claim the same chord",
                    a.label,
                    b.label
                );
            }
        }
        // The table claims exactly the chords it documents.
        assert_eq!(KEYBINDINGS.len(), 25);
    }

    #[test]
    fn ordinary_keys_match_nothing() {
        assert_eq!(action(Keysym::a, false, false, false, false), None);
        assert_eq!(action(Keysym::q, false, false, false, false), None);
        assert_eq!(action(Keysym::Return, false, false, false, false), None);
        assert_eq!(action(Keysym::Escape, false, false, false, false), None);
        assert_eq!(action(Keysym::space, false, false, false, false), None);
    }
}
