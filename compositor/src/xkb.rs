// SPDX-License-Identifier: GPL-3.0-or-later
//! xkb layout selection + runtime switching (Phase C18).
//!
//! Before C18 the keyboard was created once with the default config
//! (`add_keyboard(Default::default(), ...)` in `server.rs`) and
//! nothing ever changed it — the compositor ran a single-layout us
//! keymap, and the a11y code documented that. C18 adds the
//! mechanism (the policy — which layouts the user picks — is the
//! Settings UI's, a SevynOS follow-up):
//!
//! * **Startup selection:** the env vars `SEVYN_XKB_LAYOUT` /
//!   `SEVYN_XKB_VARIANT` / `SEVYN_XKB_MODEL` / `SEVYN_XKB_OPTIONS`
//!   (empty/unset = the xkb default, us/pc105 — the pre-C18
//!   behaviour). Read once in `GenesisState::new` and passed as
//!   the `XkbConfig` to `add_keyboard`.
//! * **Runtime switching:** the bridge op `xkb-layout`
//!   (`{"v":1,"op":"xkb-layout","layout":"de"}` — `variant` /
//!   `model` / `options` optional, omitted fields keep their
//!   current value). It calls
//!   `KeyboardHandle::set_xkb_config`, which rebuilds the keymap
//!   and re-broadcasts it to clients (a client that builds an xkb
//!   state from the keymap fd sees the new layout on its next key).
//!   On failure (unknown layout) the reply is an error and the old
//!   keymap is kept — the switch never leaves the keyboard without
//!   a keymap, and never silently keeps a stale one.
//! * **Query:** `xkb-state` replies with the current selection.

use serde::Serialize;

use smithay::input::keyboard::XkbConfig;

use crate::{marker, server::GenesisState};

/// Env var selecting the startup keyboard layout (e.g. `"de"`).
pub const XKB_LAYOUT_ENV: &str = "SEVYN_XKB_LAYOUT";
/// Env var selecting the startup keyboard variant (e.g. `"neo"`).
pub const XKB_VARIANT_ENV: &str = "SEVYN_XKB_VARIANT";
/// Env var selecting the startup keyboard model (e.g. `"pc105"`).
pub const XKB_MODEL_ENV: &str = "SEVYN_XKB_MODEL";
/// Env var selecting the startup keyboard options (e.g.
/// `"ctrl:nocaps"`).
pub const XKB_OPTIONS_ENV: &str = "SEVYN_XKB_OPTIONS";

/// The keyboard layout selection: the four xkb config fields.
/// Empty = the xkb default (us layout, pc105 model) — the same
/// selection the compositor ran with before C18.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct XkbLayout {
    pub layout: String,
    pub variant: String,
    pub model: String,
    pub options: String,
}

impl XkbLayout {
    /// Read the startup selection from the environment. Unset =
    /// empty = the xkb default.
    pub fn from_env() -> Self {
        Self {
            layout: std::env::var(XKB_LAYOUT_ENV).unwrap_or_default(),
            variant: std::env::var(XKB_VARIANT_ENV).unwrap_or_default(),
            model: std::env::var(XKB_MODEL_ENV).unwrap_or_default(),
            options: std::env::var(XKB_OPTIONS_ENV).unwrap_or_default(),
        }
    }

    /// The Smithay config for this selection. An empty options
    /// string becomes `None` so xkbcommon's default options
    /// apply (an empty `Some("")` is not the same as unset).
    pub fn to_config(&self) -> XkbConfig<'_> {
        XkbConfig {
            rules: "",
            model: &self.model,
            layout: &self.layout,
            variant: &self.variant,
            options: if self.options.is_empty() {
                None
            } else {
                Some(self.options.clone())
            },
        }
    }

    /// The bridge reply payload.
    pub fn json_with_repeat(&self, repeat: KeyRepeat) -> XkbStateJson {
        XkbStateJson {
            layout: self.layout.clone(),
            variant: self.variant.clone(),
            model: self.model.clone(),
            options: self.options.clone(),
            repeat_rate: repeat.rate,
            repeat_delay_ms: repeat.delay_ms,
        }
    }
}

/// One layout in a `xkb-state` / `xkb-layout` reply (C18), plus
/// the key-repeat configuration in effect.
#[derive(Debug, Serialize)]
pub struct XkbStateJson {
    pub layout: String,
    pub variant: String,
    pub model: String,
    pub options: String,
    pub repeat_rate: i32,
    pub repeat_delay_ms: i32,
}

/// Key-repeat configuration: `rate` repeats per second once
/// repeating starts (0 disables repeat, per `wl_keyboard`), after
/// `delay_ms` of holding. Startup from `SEVYN_KEY_REPEAT_RATE` /
/// `SEVYN_KEY_REPEAT_DELAY_MS`; runtime via the bridge
/// `key-repeat-set` op. The pre-gap default passed rate=200
/// (200 repeats/sec — a bug, not a feel); 30/s after 200 ms is
/// the sane desktop default this replaces it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyRepeat {
    pub rate: i32,
    pub delay_ms: i32,
}

pub const MAX_REPEAT_RATE: i32 = 100;
pub const MAX_REPEAT_DELAY_MS: i32 = 2000;

impl Default for KeyRepeat {
    fn default() -> Self {
        Self {
            rate: 30,
            delay_ms: 200,
        }
    }
}

impl KeyRepeat {
    pub fn from_env() -> Self {
        let d = Self::default();
        let rate = std::env::var("SEVYN_KEY_REPEAT_RATE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d.rate);
        let delay_ms = std::env::var("SEVYN_KEY_REPEAT_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d.delay_ms);
        Self { rate, delay_ms }.validated().unwrap_or(d)
    }

    pub fn validated(self) -> Result<Self, String> {
        if !(0..=MAX_REPEAT_RATE).contains(&self.rate) {
            return Err(format!(
                "repeat rate {} out of range 0..={MAX_REPEAT_RATE}",
                self.rate
            ));
        }
        if !(0..=MAX_REPEAT_DELAY_MS).contains(&self.delay_ms) {
            return Err(format!(
                "repeat delay {}ms out of range 0..={MAX_REPEAT_DELAY_MS}",
                self.delay_ms
            ));
        }
        Ok(self)
    }
}

impl GenesisState {
    /// Switch the keyboard layout at runtime (bridge `xkb-layout`):
    /// rebuild the keymap from the new selection and broadcast it
    /// to clients. On failure (unknown layout) the old keymap is
    /// kept and the error is returned.
    pub fn set_xkb_layout(&mut self, layout: XkbLayout) -> Result<(), String> {
        let keyboard = self.keyboard.clone();
        keyboard
            .set_xkb_config(self, layout.to_config())
            .map_err(|err| format!("cannot load keymap for layout {:?}: {err:?}", layout.layout))?;
        marker!(
            "XKB LAYOUT layout={} variant={} model={} options={}",
            layout.layout,
            layout.variant,
            layout.model,
            layout.options
        );
        self.xkb_layout = layout;
        Ok(())
    }

    /// Apply a key-repeat configuration (bridge `key-repeat-set`):
    /// validates, pushes `wl_keyboard.repeat_info` to every bound
    /// keyboard (Smithay `change_repeat_info`), and records it.
    pub fn set_key_repeat(&mut self, repeat: KeyRepeat) -> Result<(), String> {
        let repeat = repeat.validated()?;
        self.keyboard
            .change_repeat_info(repeat.rate, repeat.delay_ms);
        marker!(
            "KEY REPEAT rate={} delay_ms={}",
            repeat.rate,
            repeat.delay_ms
        );
        self.key_repeat = repeat;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_config_maps_fields() {
        let layout = XkbLayout {
            layout: "de".to_string(),
            variant: "neo".to_string(),
            model: "pc105".to_string(),
            options: "ctrl:nocaps".to_string(),
        };
        let config = layout.to_config();
        assert_eq!(config.layout, "de");
        assert_eq!(config.variant, "neo");
        assert_eq!(config.model, "pc105");
        assert_eq!(config.options, Some("ctrl:nocaps".to_string()));
    }

    #[test]
    fn key_repeat_defaults_and_validation() {
        assert_eq!(
            KeyRepeat::default(),
            KeyRepeat {
                rate: 30,
                delay_ms: 200
            }
        );
        assert!(KeyRepeat {
            rate: 0,
            delay_ms: 0
        }
        .validated()
        .is_ok());
        assert!(KeyRepeat {
            rate: 100,
            delay_ms: 2000
        }
        .validated()
        .is_ok());
        assert!(KeyRepeat {
            rate: 101,
            delay_ms: 200
        }
        .validated()
        .is_err());
        assert!(KeyRepeat {
            rate: -1,
            delay_ms: 200
        }
        .validated()
        .is_err());
        assert!(KeyRepeat {
            rate: 30,
            delay_ms: 2001
        }
        .validated()
        .is_err());
        assert!(KeyRepeat {
            rate: 30,
            delay_ms: -1
        }
        .validated()
        .is_err());
    }

    #[test]
    fn default_is_empty_us() {
        // The default selection is all-empty, which xkbcommon
        // reads as its default (us layout) — the pre-C18 behaviour.
        let layout = XkbLayout::default();
        let config = layout.to_config();
        assert_eq!(config.layout, "");
        assert_eq!(config.variant, "");
        assert_eq!(config.model, "");
        assert_eq!(config.options, None);
    }
}
