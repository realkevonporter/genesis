//! Accessibility (Phase C14): keyboard aids, high contrast, the
//! magnifier, and the screen-reader bridge channel.
//!
//! Kevon's decisions (GATED-DECISIONS.md, all locked):
//! - the screen-reader channel is the BRIDGE: the reader is a Shell
//!   feature, and the compositor exposes the state + focus/window
//!   events over the existing bridge ops. No public protocol in v1 —
//!   a public interface for third-party readers is a future piece,
//!   built when a reader actually needs to plug in.
//! - v1 scope is the FULL SET: sticky keys, slow keys, bounce keys,
//!   high contrast, the magnifier, and the screen reader.
//! - the magnifier has ALL FOUR MODES, switchable at runtime:
//!   full-screen zoom, lens, split-screen (macOS), docked
//!   (Windows).
//!
//! How each piece works:
//!
//! Sticky keys: the state machine lives here (pure — see
//! [`AccessibilityState::sticky_press`] / `sticky_release`); the
//! xkb side lives in [`GenesisState::a11y_set_modifier_bit`]. A
//! latched/locked modifier is held as DEPRESSED in xkb
//! (`set_modifier_state` rewrites the masks, but `serialize_back`
//! always zeroes latched — see the Smithay 0.7.0 source — so latch
//! and lock differ only in Genesis bookkeeping). A tap latches, a
//! double-tap locks, a latched modifier is consumed by the next
//! non-modifier press (cleared after the forward, so the press sees
//! it), a locked modifier is never consumed, and pressing the
//! latched modifier again cancels the latch. The switcher's
//! held-modifier release never latches: the global-key path
//! (`handle_global_key`) consumes it first, and the filter clears
//! the sticky bookkeeping for it (see `input.rs`).
//!
//! Slow keys: a press is held in `slow_pending` until its delay
//! elapses, then forwarded with the ORIGINAL serial/time via
//! `input_forward` — Smithay's documented async-decision split
//! (`input_intercept` + `input_forward`). A release before the
//! deadline drops the press. The nested loop ticks every 2 ms, so
//! [`GenesisState::poll_slow_keys`] is the timer there; the DRM
//! backend arms a one-shot calloop `Timer` for the earliest
//! deadline instead (see `drm.rs` `arm_slow_keys_timer`).
//!
//! Bounce keys: a press within the delay of the previous press of
//! the same keycode is dropped, and its release is dropped too (the
//! client never saw the press, so it must never see the release).
//!
//! High contrast: compositor chrome only, never app content. The
//! frame and menu palettes read `state.accessibility.high_contrast`
//! (see `frame.rs` / `menu.rs`); the selectors live here so the
//! mapping is stated once.
//!
//! Magnifier: a render-time pass (`apply_magnifier`, in
//! `render.rs`) wraps the scene's wrappable leaves in
//! `Relocate<Rescale<...>>` — the same wrappers C9's animation
//! system proved — and crops the regional modes to their region
//! with `CropRenderElement`. The geometry (origin / scale / offset
//! / region) is pure math here ([`AccessibilityState::magnifier_transform`]).
//! The cursor is never magnified; the pass is a no-op while locked
//! or the overview is open. Chrome (menus, switcher, overview,
//! thumbnails, snap preview) is NOT magnified in v1 — it stays at
//! normal scale above the magnified scene, the same precedent as
//! the animation pass.
//!
//! Screen reader: events ride the existing `pending_bridge_events`
//! queue (`accessibility-focus`, `accessibility-window-opened`,
//! `accessibility-window-closed`), and the ops are
//! `accessibility-state` (full state + current focus, for a
//! mid-session sync) and `accessibility-set` (validated writes).
//! The reader itself is a Shell feature — Genesis only publishes.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use smithay::backend::input::KeyState;
use smithay::input::keyboard::{KeyboardTarget, Keycode, Keysym};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Physical, Point, Rectangle, Scale, Serial, Size};

use crate::server::GenesisState;

/// Slow keys: how long a key must be held before its press is
/// forwarded (default).
pub const SLOW_KEYS_DEFAULT_DELAY_MS: u64 = 500;
/// Bounce keys: presses of the same keycode closer together than
/// this are dropped (default).
pub const BOUNCE_KEYS_DEFAULT_DELAY_MS: u64 = 300;
/// Magnifier: the default zoom factor.
pub const MAGNIFIER_DEFAULT_ZOOM: f64 = 2.0;
/// Magnifier: the zoom range (`accessibility-set` rejects outside).
pub const MAGNIFIER_MIN_ZOOM: f64 = 1.25;
/// Magnifier: the zoom range (`accessibility-set` rejects outside).
pub const MAGNIFIER_MAX_ZOOM: f64 = 8.0;
/// Magnifier lens: the logical size of the lens rect.
pub const MAGNIFIER_LENS_WIDTH: i32 = 400;
/// Magnifier lens: the logical size of the lens rect.
pub const MAGNIFIER_LENS_HEIGHT: i32 = 300;
/// Magnifier docked: the logical height of the bottom strip.
pub const MAGNIFIER_DOCKED_HEIGHT: i32 = 200;
/// The violet the magnifier border uses (the SevynOS accent).
pub const MAGNIFIER_BORDER_RGB: (u8, u8, u8) = (0x5B, 0x5B, 0xD6);
/// Magnifier border/divider thickness, in physical pixels.
pub const MAGNIFIER_BORDER_THICKNESS: i32 = 2;

/// The magnifier's mode (all four switchable at runtime — Kevon,
/// "Can't let them 1 up us").
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MagnifierMode {
    Fullscreen,
    Lens,
    Split,
    Docked,
}

impl MagnifierMode {
    /// Parse the `accessibility-set` mode string; unknown strings
    /// are an error, not a default (a typo must not silently pick a
    /// mode the user did not ask for).
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "fullscreen" => Some(Self::Fullscreen),
            "lens" => Some(Self::Lens),
            "split" => Some(Self::Split),
            "docked" => Some(Self::Docked),
            _ => None,
        }
    }

    /// Whether the mode shows a magnified region over the normal
    /// scene (lens / split / docked): the present pass needs a
    /// second, unmagnified collection for the scene outside the
    /// region. Full-screen replaces the whole scene, so it needs
    /// no second collection.
    pub fn is_regional(self) -> bool {
        !matches!(self, Self::Fullscreen)
    }
}

/// One of the four sticky-tracked modifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StickyModifier {
    Shift,
    Ctrl,
    Alt,
    Logo,
}

impl StickyModifier {
    fn index(self) -> usize {
        match self {
            Self::Shift => 0,
            Self::Ctrl => 1,
            Self::Alt => 2,
            Self::Logo => 3,
        }
    }
}

/// What a sticky press/release does. `Forward` sends the key to the
/// client as usual; `Intercept` swallows it; `InterceptAndSet`
/// swallows it AND sets the modifier's xkb depressed bit (a latch
/// re-applies the bit `key_input` just cleared; an unlock clears
/// the bit the press just set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StickyOutcome {
    Forward,
    Intercept,
    InterceptAndSet(bool),
}

/// A pending slow-keys press: everything `input_forward` needs to
/// deliver it later with the original serial/time.
#[derive(Clone, Copy, Debug)]
pub struct SlowPending {
    pub serial: Serial,
    pub time: u32,
    pub mods_changed: bool,
    pub deadline: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StickyMode {
    Off,
    Latched,
    Locked,
}

#[derive(Clone, Copy, Debug)]
struct StickySlot {
    mode: StickyMode,
    /// The modifier key is physically held down right now.
    phys_down: bool,
    /// A non-modifier key was pressed while this modifier was
    /// physically held (so the release is a plain release, not a
    /// tap — it must not latch).
    used: bool,
    /// The press unlocked this modifier (Locked → Off); the release
    /// forwards and clears the flag.
    unlocking: bool,
    /// The press locked this modifier (Latched → Locked); the
    /// release is swallowed and the xkb bit re-applied.
    just_locked: bool,
}

impl Default for StickySlot {
    fn default() -> Self {
        Self {
            mode: StickyMode::Off,
            phys_down: false,
            used: false,
            unlocking: false,
            just_locked: false,
        }
    }
}

/// The magnifier's per-frame geometry, in output physical space:
/// rescale about `origin` by `scale`, relocate by `offset`, and
/// (regional modes only) crop to `region`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MagnifierTransform {
    pub origin: Point<i32, Physical>,
    pub scale: Scale<f64>,
    pub offset: Point<i32, Physical>,
    pub region: Option<Rectangle<i32, Physical>>,
}

/// All of C14's state, owned by `GenesisState.accessibility`.
#[derive(Debug)]
pub struct AccessibilityState {
    pub sticky_enabled: bool,
    pub slow_enabled: bool,
    pub bounce_enabled: bool,
    pub slow_delay: Duration,
    pub bounce_delay: Duration,
    pub high_contrast: bool,
    pub magnifier_enabled: bool,
    pub magnifier_mode: MagnifierMode,
    pub magnifier_zoom: f64,
    sticky: [StickySlot; 4],
    slow_pending: HashMap<Keycode, SlowPending>,
    last_press: HashMap<Keycode, Instant>,
    bounced: HashSet<Keycode>,
    /// Set by the input filter when a non-modifier press was
    /// forwarded while a modifier was latched: the latch is consumed
    /// AFTER the forward (so the press sees the modifier) by
    /// `accessibility_after_forward`.
    pub consume_latched_after_forward: bool,
}

impl Default for AccessibilityState {
    fn default() -> Self {
        Self {
            sticky_enabled: false,
            slow_enabled: false,
            bounce_enabled: false,
            slow_delay: Duration::from_millis(SLOW_KEYS_DEFAULT_DELAY_MS),
            bounce_delay: Duration::from_millis(BOUNCE_KEYS_DEFAULT_DELAY_MS),
            high_contrast: false,
            magnifier_enabled: false,
            magnifier_mode: MagnifierMode::Fullscreen,
            magnifier_zoom: MAGNIFIER_DEFAULT_ZOOM,
            sticky: [StickySlot::default(); 4],
            slow_pending: HashMap::new(),
            last_press: HashMap::new(),
            bounced: HashSet::new(),
            consume_latched_after_forward: false,
        }
    }
}

impl AccessibilityState {
    /// The sticky-tracked modifier for a keysym, if any. Left and
    /// right are the same modifier (one slot each).
    pub fn modifier_for_keysym(keysym: Keysym) -> Option<StickyModifier> {
        match keysym {
            Keysym::Shift_L | Keysym::Shift_R => Some(StickyModifier::Shift),
            Keysym::Control_L | Keysym::Control_R => Some(StickyModifier::Ctrl),
            Keysym::Alt_L | Keysym::Alt_R => Some(StickyModifier::Alt),
            Keysym::Super_L | Keysym::Super_R => Some(StickyModifier::Logo),
            _ => None,
        }
    }

    /// Whether the keysym is a key whose press/release changes the
    /// xkb modifier state — the `mods_changed` value a slow-keys
    /// deferral records for its later `input_forward`. Exact for
    /// the keymaps Genesis uses (the default us layout, or any
    /// layout selected through C18's `xkb-layout`): only modifier
    /// keys change state components (a layout-switch key would be
    /// the exception, and none exists in the keymaps).
    pub fn keysym_is_modifier(keysym: Keysym) -> bool {
        Self::modifier_for_keysym(keysym).is_some()
            || matches!(
                keysym,
                Keysym::Caps_Lock
                    | Keysym::Num_Lock
                    | Keysym::ISO_Level3_Shift
                    | Keysym::ISO_Level5_Shift
            )
    }

    // --- sticky keys (pure state machine) -------------------------

    /// A sticky-tracked modifier was pressed. The xkb bit itself is
    /// already set by `key_input` for this press; the outcome only
    /// says whether the press reaches the client and whether the bit
    /// must be cleared again (unlock).
    pub fn sticky_press(&mut self, m: StickyModifier) -> StickyOutcome {
        let slot = &mut self.sticky[m.index()];
        slot.phys_down = true;
        slot.used = false;
        match slot.mode {
            StickyMode::Latched => {
                // Tap-tap: latch → lock. The bit stays set.
                slot.mode = StickyMode::Locked;
                slot.just_locked = true;
                StickyOutcome::Intercept
            }
            StickyMode::Locked => {
                // Press while locked: unlock. The bit the press just
                // set must be cleared again, or the modifier stays
                // down in the client after the unlock.
                slot.mode = StickyMode::Off;
                slot.unlocking = true;
                StickyOutcome::InterceptAndSet(false)
            }
            StickyMode::Off => StickyOutcome::Forward,
        }
    }

    /// A sticky-tracked modifier was released. `key_input` already
    /// cleared the xkb bit for this release; a latch (or a fresh
    /// lock) re-applies it.
    pub fn sticky_release(&mut self, m: StickyModifier) -> StickyOutcome {
        let slot = &mut self.sticky[m.index()];
        slot.phys_down = false;
        if slot.unlocking {
            slot.unlocking = false;
            return StickyOutcome::Forward;
        }
        if slot.just_locked {
            // The release after a locking press: swallow it and
            // re-apply the bit `key_input` just cleared, or the
            // locked modifier would drop.
            slot.just_locked = false;
            return StickyOutcome::InterceptAndSet(true);
        }
        if slot.used {
            return StickyOutcome::Forward;
        }
        if slot.mode == StickyMode::Off {
            // A tap: latch. Re-apply the bit the release cleared.
            slot.mode = StickyMode::Latched;
            return StickyOutcome::InterceptAndSet(true);
        }
        StickyOutcome::Forward
    }

    /// A non-modifier key was pressed: every physically-held
    /// modifier was used as a modifier, so its release is a plain
    /// release, never a tap.
    pub fn sticky_mark_used(&mut self) {
        for slot in &mut self.sticky {
            if slot.phys_down {
                slot.used = true;
            }
        }
    }

    /// Whether any modifier is latched (to be consumed by the next
    /// forwarded non-modifier press).
    pub fn sticky_any_latched(&self) -> bool {
        self.sticky
            .iter()
            .any(|slot| slot.mode == StickyMode::Latched)
    }

    /// The modifiers currently latched.
    pub fn latched_modifiers(&self) -> Vec<StickyModifier> {
        [
            StickyModifier::Shift,
            StickyModifier::Ctrl,
            StickyModifier::Alt,
            StickyModifier::Logo,
        ]
        .into_iter()
        .filter(|m| self.sticky[m.index()].mode == StickyMode::Latched)
        .collect()
    }

    /// Clear one slot (used when a latch is consumed, or when sticky
    /// keys are disabled).
    pub fn sticky_clear(&mut self, m: StickyModifier) {
        self.sticky[m.index()] = StickySlot::default();
    }

    /// Clear every sticky slot (disabling sticky keys).
    pub fn sticky_clear_all(&mut self) {
        self.sticky = [StickySlot::default(); 4];
        self.consume_latched_after_forward = false;
    }

    /// A modifier release was forwarded by another path (the
    /// switcher's held-modifier commit-release): it must never
    /// latch, and the bookkeeping must forget the press.
    pub fn sticky_note_forwarded_release(&mut self, m: StickyModifier) {
        self.sticky[m.index()] = StickySlot::default();
    }

    // --- bounce keys (pure) ----------------------------------------

    /// A press arrived: true when it is a bounce (within the delay
    /// of the previous press of the same keycode) and must be
    /// dropped. A dropped press records its keycode, so its release
    /// is dropped too.
    pub fn bounce_drop(&mut self, keycode: Keycode) -> bool {
        let now = Instant::now();
        match self.last_press.get(&keycode) {
            Some(&last) if now.duration_since(last) < self.bounce_delay => {
                self.bounced.insert(keycode);
                true
            }
            _ => {
                self.last_press.insert(keycode, now);
                false
            }
        }
    }

    /// A release arrived: true when it belongs to a dropped press.
    pub fn bounce_release(&mut self, keycode: Keycode) -> bool {
        self.bounced.remove(&keycode)
    }

    /// Clear bounce bookkeeping (disabling bounce keys).
    pub fn bounce_clear(&mut self) {
        self.last_press.clear();
        self.bounced.clear();
    }

    // --- slow keys (pure) ------------------------------------------

    /// Hold a press until its delay elapses. The caller intercepts
    /// the press (the client never sees it yet).
    pub fn slow_defer(&mut self, keycode: Keycode, serial: Serial, time: u32, mods_changed: bool) {
        let deadline = Instant::now() + self.slow_delay;
        self.slow_pending.insert(
            keycode,
            SlowPending {
                serial,
                time,
                mods_changed,
                deadline,
            },
        );
    }

    /// A release arrived: true when it cancels a still-pending
    /// press (the press is dropped — the client never sees either).
    pub fn slow_cancel(&mut self, keycode: Keycode) -> bool {
        self.slow_pending.remove(&keycode).is_some()
    }

    /// The pending presses whose delay has elapsed (removed).
    pub fn slow_due(&mut self) -> Vec<(Keycode, SlowPending)> {
        let now = Instant::now();
        let due: Vec<Keycode> = self
            .slow_pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(keycode, _)| *keycode)
            .collect();
        due.into_iter()
            .filter_map(|keycode| {
                self.slow_pending
                    .remove(&keycode)
                    .map(|pending| (keycode, pending))
            })
            .collect()
    }

    /// All still-pending presses (removed) — used when slow keys
    /// are disabled: pending presses are forwarded, never dropped.
    pub fn slow_take_all(&mut self) -> Vec<(Keycode, SlowPending)> {
        self.slow_pending.drain().collect()
    }

    /// The earliest pending deadline, for the DRM one-shot timer.
    pub fn slow_earliest_deadline(&self) -> Option<Instant> {
        self.slow_pending
            .values()
            .map(|pending| pending.deadline)
            .min()
    }

    // --- magnifier geometry (pure) ---------------------------------

    /// The per-frame transform for the current mode: rescale about
    /// `origin` by the zoom, relocate by `offset`, and (regional
    /// modes) crop to `region`. `pointer` and `output` are in output
    /// physical space (the caller converts from logical).
    ///
    /// Full-screen and lens zoom about the pointer, so the content
    /// under the pointer stays under it. Split and docked move the
    /// pointer's content to the centre of their region, so the
    /// region shows the area around the pointer, not whatever the
    /// transform happens to land there.
    pub fn magnifier_transform(
        &self,
        pointer: Point<i32, Physical>,
        output: Size<i32, Physical>,
    ) -> MagnifierTransform {
        let scale = Scale::from((self.magnifier_zoom, self.magnifier_zoom));
        match self.magnifier_mode {
            MagnifierMode::Fullscreen => MagnifierTransform {
                origin: pointer,
                scale,
                offset: Point::from((0, 0)),
                region: None,
            },
            MagnifierMode::Lens => {
                let size = Size::from((MAGNIFIER_LENS_WIDTH, MAGNIFIER_LENS_HEIGHT));
                let mut loc = Point::from((pointer.x - size.w / 2, pointer.y - size.h / 2));
                loc.x = loc.x.clamp(0, (output.w - size.w).max(0));
                loc.y = loc.y.clamp(0, (output.h - size.h).max(0));
                MagnifierTransform {
                    origin: pointer,
                    scale,
                    offset: Point::from((0, 0)),
                    region: Some(Rectangle::new(loc, size)),
                }
            }
            MagnifierMode::Split => {
                let half = output.h / 2;
                let center = Point::from((output.w / 2, half / 2));
                MagnifierTransform {
                    origin: pointer,
                    scale,
                    offset: center - pointer,
                    region: Some(Rectangle::new(
                        Point::from((0, 0)),
                        Size::from((output.w, half)),
                    )),
                }
            }
            MagnifierMode::Docked => {
                let strip = MAGNIFIER_DOCKED_HEIGHT;
                let center = Point::from((output.w / 2, output.h - strip / 2));
                MagnifierTransform {
                    origin: pointer,
                    scale,
                    offset: center - pointer,
                    region: Some(Rectangle::new(
                        Point::from((0, output.h - strip)),
                        Size::from((output.w, strip)),
                    )),
                }
            }
        }
    }

    // --- high-contrast palettes ------------------------------------

    /// High contrast frame title-bar fill: black (the default
    /// #1F2937 is too close to the dark wallpaper to read).
    pub const fn hc_title_bg() -> [u8; 3] {
        [0x00, 0x00, 0x00]
    }
    /// High contrast frame ring: white (the default black ring
    /// vanishes on the black title bar).
    pub const fn hc_title_ring() -> [u8; 3] {
        [0xFF, 0xFF, 0xFF]
    }
    /// High contrast frame title text: white.
    pub const fn hc_title_text() -> [u8; 3] {
        [0xFF, 0xFF, 0xFF]
    }
    /// High contrast accent fill: yellow on black (the default
    /// #8B8BFF on black fails contrast; yellow is the platform
    /// convention for the high-contrast accent).
    pub const fn hc_accent() -> [u8; 3] {
        [0xFF, 0xFF, 0x00]
    }
    /// High contrast accent on-fill text: black.
    pub const fn hc_accent_text() -> [u8; 3] {
        [0x00, 0x00, 0x00]
    }
    /// High contrast menu surface: black.
    pub const fn hc_menu_bg() -> [u8; 3] {
        [0x00, 0x00, 0x00]
    }
    /// High contrast menu muted text: white (the default muted grey
    /// is unreadable on black).
    pub const fn hc_menu_muted_text() -> [u8; 3] {
        [0xFF, 0xFF, 0xFF]
    }
    /// High contrast menu separator: white.
    pub const fn hc_menu_separator() -> [u8; 3] {
        [0xFF, 0xFF, 0xFF]
    }
}

/// The `accessibility-state` reply (also the `accessibility-set`
/// reply): the full state plus the current focus, so a reader that
/// connects mid-session can sync without waiting for the next focus
/// change.
#[derive(Debug, serde::Serialize)]
pub struct AccessibilityStateJson {
    pub sticky_keys: bool,
    pub slow_keys: bool,
    pub bounce_keys: bool,
    pub slow_delay_ms: u64,
    pub bounce_delay_ms: u64,
    pub high_contrast: bool,
    pub magnifier: bool,
    pub magnifier_mode: MagnifierMode,
    pub magnifier_zoom: f64,
    pub focus: AccessibilityFocusJson,
}

/// The focused window in an `accessibility-state` reply.
#[derive(Debug, serde::Serialize)]
pub struct AccessibilityFocusJson {
    pub session: String,
    pub app_id: String,
    pub title: String,
}

// --- bridge events -------------------------------------------------

/// The `accessibility-focus` event: the focused window, for the
/// screen reader. Same shape as `focus-changed`, with the
/// accessibility event name.
pub fn accessibility_focus_event(session: &str, app_id: &str, title: &str) -> String {
    serde_json::json!({
        "v": 1,
        "event": "accessibility-focus",
        "session": session,
        "app_id": app_id,
        "title": title,
    })
    .to_string()
}

/// The `accessibility-window-opened` / `-closed` event: a toplevel
/// appeared or went away, for the screen reader.
pub fn accessibility_window_event(
    session: &str,
    id: u64,
    app_id: &str,
    title: &str,
    opened: bool,
) -> String {
    serde_json::json!({
        "v": 1,
        "event": if opened { "accessibility-window-opened" } else { "accessibility-window-closed" },
        "session": session,
        "id": id,
        "app_id": app_id,
        "title": title,
    })
    .to_string()
}

// --- GenesisState methods -------------------------------------------

impl GenesisState {
    /// Set one sticky modifier's xkb depressed bit and broadcast
    /// the changed modifiers to the focused client (when the mask
    /// actually changed). `set_modifier_state` returns the changed
    /// components mask, not a serial — the broadcast needs a fresh
    /// one.
    pub fn a11y_set_modifier_bit(&mut self, m: StickyModifier, set: bool) {
        let keyboard = self.keyboard.clone();
        let mut mods = keyboard.modifier_state();
        match m {
            StickyModifier::Shift => mods.shift = set,
            StickyModifier::Ctrl => mods.ctrl = set,
            StickyModifier::Alt => mods.alt = set,
            StickyModifier::Logo => mods.logo = set,
        }
        if keyboard.set_modifier_state(mods) != 0 {
            self.a11y_broadcast_modifiers();
        }
    }

    /// Broadcast the current modifier state to the keyboard-focused
    /// client (a latch/lock/unlock the client did not see as a key
    /// event must still reach it as a modifiers event).
    pub fn a11y_broadcast_modifiers(&mut self) {
        let keyboard = self.keyboard.clone();
        if let Some(focus) = keyboard.current_focus() {
            let seat = self.seat.clone();
            let mods = keyboard.modifier_state();
            let serial = self.next_serial();
            focus.modifiers(&seat, self, mods, serial);
        }
    }

    /// Forward every still-pending slow-keys press immediately (used
    /// when slow keys are disabled: a pending press is forwarded,
    /// never dropped).
    pub fn a11y_flush_slow_pending(&mut self) {
        let keyboard = self.keyboard.clone();
        for (keycode, pending) in self.accessibility.slow_take_all() {
            keyboard.input_forward(
                self,
                keycode,
                KeyState::Pressed,
                pending.serial,
                pending.time,
                pending.mods_changed,
            );
            crate::marker!("SLOW KEYS FLUSH key={keycode:?}");
        }
    }

    /// Forward every slow-keys press whose delay has elapsed. The
    /// nested loop ticks every 2 ms, so this poll is the timer; the
    /// DRM backend arms a one-shot timer for the earliest deadline
    /// instead (see `drm.rs`).
    pub fn poll_slow_keys(&mut self) {
        if !self.accessibility.slow_enabled {
            return;
        }
        let keyboard = self.keyboard.clone();
        for (keycode, pending) in self.accessibility.slow_due() {
            keyboard.input_forward(
                self,
                keycode,
                KeyState::Pressed,
                pending.serial,
                pending.time,
                pending.mods_changed,
            );
            crate::marker!("SLOW KEYS ACCEPT key={keycode:?}");
        }
    }

    /// The earliest pending slow-keys deadline, for the DRM one-shot
    /// timer. `None` when slow keys are off or nothing is pending.
    pub fn slow_keys_deadline(&self) -> Option<Instant> {
        if !self.accessibility.slow_enabled {
            return None;
        }
        self.accessibility.slow_earliest_deadline()
    }

    /// Run after a key is forwarded: consume latched sticky
    /// modifiers. The latch is cleared AFTER the forward, so the
    /// press itself sees the modifier; the clear is a fresh
    /// `set_modifier_state` + broadcast (the client learns the
    /// modifier went up after the press).
    pub fn accessibility_after_forward(&mut self, key_state: KeyState) {
        if !self.accessibility.consume_latched_after_forward {
            return;
        }
        self.accessibility.consume_latched_after_forward = false;
        if key_state != KeyState::Pressed {
            return;
        }
        for m in self.accessibility.latched_modifiers() {
            self.accessibility.sticky_clear(m);
            self.a11y_set_modifier_bit(m, false);
            crate::marker!("STICKY KEYS CONSUME modifier={m:?}");
        }
    }

    /// Queue an `accessibility-focus` event for the newly focused
    /// surface. Called from `queue_focus_changed_event` — the same
    /// dedupe as `focus-changed`, so the reader hears exactly what
    /// the top bar hears, under its own event name.
    pub fn queue_accessibility_focus_event(&mut self, focused: Option<&WlSurface>) {
        let (session, app_id, title) =
            match focused.and_then(|surface| self.registry.by_object_id(&surface.id())) {
                Some(record) => (
                    record.session.to_string(),
                    record.app_id.clone(),
                    record.title.clone(),
                ),
                None => (String::new(), String::new(), String::new()),
            };
        // The focus-changed dedupe already ran in the caller, but a
        // reader that connected mid-session needs the current focus
        // too — `accessibility-state` carries it (see below).
        self.pending_bridge_events
            .push(accessibility_focus_event(&session, &app_id, &title));
    }

    /// Queue an `accessibility-window-opened` / `-closed` event for
    /// a toplevel. The caller passes the record's data (on close the
    /// record is already gone from the registry by the time this is
    /// called, so it cannot be looked up here).
    pub fn queue_accessibility_window_event(
        &mut self,
        session: &str,
        id: u64,
        app_id: &str,
        title: &str,
        opened: bool,
    ) {
        self.pending_bridge_events.push(accessibility_window_event(
            session, id, app_id, title, opened,
        ));
    }

    /// The `accessibility-state` reply: the full state plus the
    /// current focus, so a reader that connects mid-session can sync
    /// without waiting for the next focus change.
    pub fn accessibility_state_json(&self) -> AccessibilityStateJson {
        let (session, app_id, title) =
            match self.keyboard_focus_id.and_then(|id| self.registry.get(id)) {
                Some(record) => (
                    record.session.to_string(),
                    record.app_id.clone(),
                    record.title.clone(),
                ),
                None => (String::new(), String::new(), String::new()),
            };
        AccessibilityStateJson {
            sticky_keys: self.accessibility.sticky_enabled,
            slow_keys: self.accessibility.slow_enabled,
            bounce_keys: self.accessibility.bounce_enabled,
            slow_delay_ms: self.accessibility.slow_delay.as_millis() as u64,
            bounce_delay_ms: self.accessibility.bounce_delay.as_millis() as u64,
            high_contrast: self.accessibility.high_contrast,
            magnifier: self.accessibility.magnifier_enabled,
            magnifier_mode: self.accessibility.magnifier_mode,
            magnifier_zoom: self.accessibility.magnifier_zoom,
            focus: AccessibilityFocusJson {
                session,
                app_id,
                title,
            },
        }
    }

    /// Apply an `accessibility-set` object. Unknown keys are
    /// ignored (forward compatibility); a wrong type or an
    /// out-of-range value is an error and applies NOTHING (a partial
    /// apply would leave the state the caller did not ask for).
    /// Disabling a feature clears its bookkeeping: sticky latches
    /// are released (xkb bits cleared + broadcast), pending slow
    /// presses are forwarded, bounce history is dropped.
    pub fn apply_accessibility_set(&mut self, value: &serde_json::Value) -> Result<(), String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "accessibility-set expects an object".to_string())?;
        // Validate everything first: no partial applies.
        let mut sticky = None;
        let mut slow = None;
        let mut bounce = None;
        let mut slow_delay = None;
        let mut bounce_delay = None;
        let mut high_contrast = None;
        let mut magnifier = None;
        let mut magnifier_mode = None;
        let mut magnifier_zoom = None;
        for (key, val) in obj {
            match key.as_str() {
                "sticky_keys" => {
                    sticky = Some(
                        val.as_bool()
                            .ok_or_else(|| "sticky_keys must be a boolean".to_string())?,
                    );
                }
                "slow_keys" => {
                    slow = Some(
                        val.as_bool()
                            .ok_or_else(|| "slow_keys must be a boolean".to_string())?,
                    );
                }
                "bounce_keys" => {
                    bounce = Some(
                        val.as_bool()
                            .ok_or_else(|| "bounce_keys must be a boolean".to_string())?,
                    );
                }
                "slow_delay_ms" => {
                    let ms = val.as_u64().ok_or_else(|| {
                        "slow_delay_ms must be a non-negative integer".to_string()
                    })?;
                    if !(100..=5000).contains(&ms) {
                        return Err("slow_delay_ms out of range (100..=5000)".to_string());
                    }
                    slow_delay = Some(Duration::from_millis(ms));
                }
                "bounce_delay_ms" => {
                    let ms = val.as_u64().ok_or_else(|| {
                        "bounce_delay_ms must be a non-negative integer".to_string()
                    })?;
                    if !(100..=5000).contains(&ms) {
                        return Err("bounce_delay_ms out of range (100..=5000)".to_string());
                    }
                    bounce_delay = Some(Duration::from_millis(ms));
                }
                "high_contrast" => {
                    high_contrast = Some(
                        val.as_bool()
                            .ok_or_else(|| "high_contrast must be a boolean".to_string())?,
                    );
                }
                "magnifier" => {
                    magnifier = Some(
                        val.as_bool()
                            .ok_or_else(|| "magnifier must be a boolean".to_string())?,
                    );
                }
                "magnifier_mode" => {
                    let s = val
                        .as_str()
                        .ok_or_else(|| "magnifier_mode must be a string".to_string())?;
                    magnifier_mode = Some(
                        MagnifierMode::from_str(s)
                            .ok_or_else(|| format!("unknown magnifier_mode: {s}"))?,
                    );
                }
                "magnifier_zoom" => {
                    let z = val
                        .as_f64()
                        .ok_or_else(|| "magnifier_zoom must be a number".to_string())?;
                    if !(MAGNIFIER_MIN_ZOOM..=MAGNIFIER_MAX_ZOOM).contains(&z) {
                        return Err(format!(
                            "magnifier_zoom out of range ({MAGNIFIER_MIN_ZOOM}..={MAGNIFIER_MAX_ZOOM})"
                        ));
                    }
                    magnifier_zoom = Some(z);
                }
                _ => {
                    // Unknown keys are ignored (forward compatibility).
                }
            }
        }
        // All valid: apply, with the disable side effects.
        if let Some(sticky) = sticky {
            if !sticky && self.accessibility.sticky_enabled {
                let latched_or_locked: Vec<StickyModifier> = [
                    StickyModifier::Shift,
                    StickyModifier::Ctrl,
                    StickyModifier::Alt,
                    StickyModifier::Logo,
                ]
                .into_iter()
                .filter(|m| {
                    self.accessibility.sticky[m.index()].mode != StickyMode::Off
                        || self.accessibility.sticky[m.index()].phys_down
                })
                .collect();
                self.accessibility.sticky_clear_all();
                for m in latched_or_locked {
                    self.a11y_set_modifier_bit(m, false);
                }
            }
            self.accessibility.sticky_enabled = sticky;
        }
        if let Some(slow) = slow {
            if !slow && self.accessibility.slow_enabled {
                self.a11y_flush_slow_pending();
            }
            self.accessibility.slow_enabled = slow;
        }
        if let Some(bounce) = bounce {
            if !bounce {
                self.accessibility.bounce_clear();
            }
            self.accessibility.bounce_enabled = bounce;
        }
        if let Some(delay) = slow_delay {
            self.accessibility.slow_delay = delay;
        }
        if let Some(delay) = bounce_delay {
            self.accessibility.bounce_delay = delay;
        }
        if let Some(high_contrast) = high_contrast {
            if high_contrast != self.accessibility.high_contrast {
                self.accessibility.high_contrast = high_contrast;
                // The frame/menu palettes are read per frame, so the
                // change takes effect on the next present.
                self.needs_redraw = true;
            }
        }
        if let Some(magnifier) = magnifier {
            if magnifier != self.accessibility.magnifier_enabled {
                self.accessibility.magnifier_enabled = magnifier;
                self.needs_redraw = true;
            }
        }
        if let Some(mode) = magnifier_mode {
            if mode != self.accessibility.magnifier_mode {
                self.accessibility.magnifier_mode = mode;
                self.needs_redraw = true;
            }
        }
        if let Some(zoom) = magnifier_zoom {
            if zoom != self.accessibility.magnifier_zoom {
                self.accessibility.magnifier_zoom = zoom;
                self.needs_redraw = true;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::{Point, Size};

    fn sticky_state() -> AccessibilityState {
        let mut state = AccessibilityState::default();
        state.sticky_enabled = true;
        state
    }

    #[test]
    fn sticky_tap_latches_and_press_consumes() {
        let mut state = sticky_state();
        // Tap Shift: press forwards, release latches.
        assert_eq!(
            state.sticky_press(StickyModifier::Shift),
            StickyOutcome::Forward
        );
        assert_eq!(
            state.sticky_release(StickyModifier::Shift),
            StickyOutcome::InterceptAndSet(true)
        );
        assert!(state.sticky_any_latched());
        // A non-modifier press marks the latch for consume.
        state.sticky_mark_used();
        assert_eq!(state.latched_modifiers(), vec![StickyModifier::Shift]);
        // After the forward, the latch clears.
        state.sticky_clear(StickyModifier::Shift);
        assert!(!state.sticky_any_latched());
    }

    #[test]
    fn sticky_double_tap_locks_and_press_keeps_lock() {
        let mut state = sticky_state();
        assert_eq!(
            state.sticky_press(StickyModifier::Ctrl),
            StickyOutcome::Forward
        );
        assert_eq!(
            state.sticky_release(StickyModifier::Ctrl),
            StickyOutcome::InterceptAndSet(true)
        );
        // Second tap: press locks (swallowed), release re-applies.
        assert_eq!(
            state.sticky_press(StickyModifier::Ctrl),
            StickyOutcome::Intercept
        );
        assert_eq!(
            state.sticky_release(StickyModifier::Ctrl),
            StickyOutcome::InterceptAndSet(true)
        );
        // A non-modifier press must NOT consume a lock.
        state.sticky_mark_used();
        assert_eq!(state.latched_modifiers(), Vec::<StickyModifier>::new());
        // Press while locked unlocks.
        assert_eq!(
            state.sticky_press(StickyModifier::Ctrl),
            StickyOutcome::InterceptAndSet(false)
        );
        assert_eq!(
            state.sticky_release(StickyModifier::Ctrl),
            StickyOutcome::Forward
        );
    }

    #[test]
    fn sticky_used_modifier_does_not_latch() {
        let mut state = sticky_state();
        assert_eq!(
            state.sticky_press(StickyModifier::Shift),
            StickyOutcome::Forward
        );
        state.sticky_mark_used();
        assert_eq!(
            state.sticky_release(StickyModifier::Shift),
            StickyOutcome::Forward
        );
        assert!(!state.sticky_any_latched());
    }

    #[test]
    fn sticky_pressing_latched_modifier_cancels_latch() {
        let mut state = sticky_state();
        assert_eq!(
            state.sticky_press(StickyModifier::Alt),
            StickyOutcome::Forward
        );
        assert_eq!(
            state.sticky_release(StickyModifier::Alt),
            StickyOutcome::InterceptAndSet(true)
        );
        assert!(state.sticky_any_latched());
        // Pressing the latched modifier: it latches again on release
        // only if it was a tap — here the press locks it (tap-tap).
        assert_eq!(
            state.sticky_press(StickyModifier::Alt),
            StickyOutcome::Intercept
        );
        assert_eq!(
            state.sticky_release(StickyModifier::Alt),
            StickyOutcome::InterceptAndSet(true)
        );
    }

    #[test]
    fn sticky_forwarded_release_never_latches() {
        let mut state = sticky_state();
        assert_eq!(
            state.sticky_press(StickyModifier::Logo),
            StickyOutcome::Forward
        );
        state.sticky_note_forwarded_release(StickyModifier::Logo);
        assert!(!state.sticky_any_latched());
    }

    #[test]
    fn slow_defer_cancel_and_due() {
        let mut state = AccessibilityState::default();
        state.slow_enabled = true;
        state.slow_delay = Duration::from_millis(0);
        let serial = Serial::from(42);
        state.slow_defer(Keycode::new(30), serial, 1000, false);
        // A release before the deadline cancels the press.
        assert!(state.slow_cancel(Keycode::new(30)));
        assert!(state.slow_due().is_empty());
        // A held press becomes due.
        state.slow_defer(Keycode::new(30), serial, 1000, false);
        let due = state.slow_due();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, Keycode::new(30));
        assert_eq!(due[0].1.serial, serial);
        assert_eq!(due[0].1.time, 1000);
        // A release for a forwarded press cancels nothing.
        assert!(!state.slow_cancel(Keycode::new(30)));
    }

    #[test]
    fn slow_take_all_drains() {
        let mut state = AccessibilityState::default();
        state.slow_delay = Duration::from_millis(10_000);
        state.slow_defer(Keycode::new(30), Serial::from(1), 0, false);
        state.slow_defer(Keycode::new(31), Serial::from(2), 0, true);
        assert_eq!(state.slow_take_all().len(), 2);
        assert!(state.slow_take_all().is_empty());
        assert!(state.slow_earliest_deadline().is_none());
    }

    #[test]
    fn bounce_drops_fast_repeat_and_its_release() {
        let mut state = AccessibilityState::default();
        state.bounce_enabled = true;
        state.bounce_delay = Duration::from_millis(300);
        let key = Keycode::new(30);
        assert!(!state.bounce_drop(key));
        // Immediate second press is a bounce.
        assert!(state.bounce_drop(key));
        // Its release is dropped too.
        assert!(state.bounce_release(key));
        // The next release (for the first press) is not dropped.
        assert!(!state.bounce_release(key));
    }

    #[test]
    fn bounce_accepts_after_delay() {
        let mut state = AccessibilityState::default();
        state.bounce_enabled = true;
        state.bounce_delay = Duration::from_millis(0);
        let key = Keycode::new(30);
        assert!(!state.bounce_drop(key));
        assert!(!state.bounce_drop(key));
    }

    #[test]
    fn magnifier_fullscreen_zooms_about_pointer() {
        let mut state = AccessibilityState::default();
        state.magnifier_zoom = 2.0;
        let pointer = Point::<i32, Physical>::from((640, 400));
        let output = Size::<i32, Physical>::from((1280, 800));
        let t = state.magnifier_transform(pointer, output);
        assert_eq!(t.origin, pointer);
        assert_eq!(t.offset, Point::from((0, 0)));
        assert!(t.region.is_none());
        assert_eq!(t.scale, Scale::from((2.0, 2.0)));
    }

    #[test]
    fn magnifier_lens_region_centred_and_clamped() {
        let mut state = AccessibilityState::default();
        state.magnifier_mode = MagnifierMode::Lens;
        state.magnifier_zoom = 2.0;
        let output = Size::<i32, Physical>::from((1280, 800));
        let centre = Point::<i32, Physical>::from((640, 400));
        let t = state.magnifier_transform(centre, output);
        let region = t.region.expect("lens has a region");
        assert_eq!(region.loc, Point::from((440, 250)));
        assert_eq!(region.size, Size::from((400, 300)));
        // At the corner the region clamps to the output.
        let corner = Point::<i32, Physical>::from((10, 10));
        let t = state.magnifier_transform(corner, output);
        let region = t.region.expect("lens has a region");
        assert_eq!(region.loc, Point::from((0, 0)));
    }

    #[test]
    fn magnifier_split_shows_pointer_area_on_top() {
        let mut state = AccessibilityState::default();
        state.magnifier_mode = MagnifierMode::Split;
        state.magnifier_zoom = 2.0;
        let output = Size::<i32, Physical>::from((1280, 800));
        // The pointer is in the bottom half; its content must land
        // in the centre of the top half.
        let pointer = Point::<i32, Physical>::from((640, 600));
        let t = state.magnifier_transform(pointer, output);
        let region = t.region.expect("split has a region");
        assert_eq!(
            region,
            Rectangle::new(Point::from((0, 0)), Size::from((1280, 400)))
        );
        // pointer + offset == the top half's centre.
        assert_eq!(pointer + t.offset, Point::from((640, 200)));
    }

    #[test]
    fn magnifier_docked_shows_pointer_area_in_strip() {
        let mut state = AccessibilityState::default();
        state.magnifier_mode = MagnifierMode::Docked;
        state.magnifier_zoom = 2.0;
        let output = Size::<i32, Physical>::from((1280, 800));
        let pointer = Point::<i32, Physical>::from((100, 100));
        let t = state.magnifier_transform(pointer, output);
        let region = t.region.expect("docked has a region");
        assert_eq!(
            region,
            Rectangle::new(Point::from((0, 600)), Size::from((1280, 200)))
        );
        assert_eq!(pointer + t.offset, Point::from((640, 700)));
    }

    #[test]
    fn high_contrast_palettes_are_black_white_yellow() {
        assert_eq!(AccessibilityState::hc_title_bg(), [0x00, 0x00, 0x00]);
        assert_eq!(AccessibilityState::hc_title_ring(), [0xFF, 0xFF, 0xFF]);
        assert_eq!(AccessibilityState::hc_title_text(), [0xFF, 0xFF, 0xFF]);
        assert_eq!(AccessibilityState::hc_accent(), [0xFF, 0xFF, 0x00]);
        assert_eq!(AccessibilityState::hc_accent_text(), [0x00, 0x00, 0x00]);
        assert_eq!(AccessibilityState::hc_menu_bg(), [0x00, 0x00, 0x00]);
        assert_eq!(AccessibilityState::hc_menu_muted_text(), [0xFF, 0xFF, 0xFF]);
        assert_eq!(AccessibilityState::hc_menu_separator(), [0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn magnifier_mode_strings_round_trip() {
        for (mode, s) in [
            (MagnifierMode::Fullscreen, "fullscreen"),
            (MagnifierMode::Lens, "lens"),
            (MagnifierMode::Split, "split"),
            (MagnifierMode::Docked, "docked"),
        ] {
            assert_eq!(MagnifierMode::from_str(s), Some(mode));
            // The wire form is the serde kebab-case string.
            assert_eq!(
                serde_json::to_string(&mode).expect("mode serializes"),
                format!("\"{s}\"")
            );
        }
        assert_eq!(MagnifierMode::from_str("bogus"), None);
    }

    #[test]
    fn modifier_keysyms_map() {
        assert_eq!(
            AccessibilityState::modifier_for_keysym(Keysym::Shift_L),
            Some(StickyModifier::Shift)
        );
        assert_eq!(
            AccessibilityState::modifier_for_keysym(Keysym::Super_R),
            Some(StickyModifier::Logo)
        );
        assert_eq!(AccessibilityState::modifier_for_keysym(Keysym::A), None);
        assert!(AccessibilityState::keysym_is_modifier(Keysym::Caps_Lock));
        assert!(!AccessibilityState::keysym_is_modifier(Keysym::A));
    }
}
