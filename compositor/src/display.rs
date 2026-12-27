// SPDX-License-Identifier: GPL-3.0-or-later
//! Display arrangement (HDMI P3 — extend mode).
//!
//! Mirror (P2) is one logical output: every claimed output sits at
//! (0, 0) and shows the same scene. Extend (P3) is a wide desktop:
//! the primary (internal panel, always) at (0, 0) and each secondary
//! output beside it — right by default, left when the remembered
//! arrangement says so — so windows live across the union of the
//! outputs and the pointer roams it.
//!
//! The arrangement is runtime state, switched over the bridge
//! (`display-mode`, see `runtime_bridge.rs`): mirror is the default
//! at every boot (P2's behaviour, unchanged), extend is armed by the
//! Shell/Settings and applied by the standalone backend, which
//! re-modesets secondary outputs and re-maps the space. The nested
//! backend has one output, so the mode is meaningless there — it
//! renders its single output either way.
//!
//! Per-display memory: when a secondary output is released (unplug),
//! its arrangement side and mode size are remembered keyed by
//! connector name (`HDMI-A-1`, …), so a re-plug restores both. The
//! key is the connector name, not the EDID — the DRM stack Genesis
//! uses (`drm-rs` via Smithay) does not surface EDID make/model/
//! serial, and the connector name is stable for the same physical
//! port. (HDMI scope §3(b) asks for EDID keying; this is the
//! practical key available. Two different displays on the same port
//! share the memory — the mode is re-validated against the new
//! display's reported modes before it is applied, so a stale entry
//! can only restore an arrangement side, never a bad mode.)
//!
//! This module holds the mode type, the memory record, and the pure
//! geometry helpers — all unit-testable without a DRM device (CI has
//! none). The state that owns them lives in `GenesisState`
//! (`server.rs`); the backend that applies them lives in `drm.rs`.

use smithay::utils::{Logical, Physical, Point, Rectangle, Size, Transform};

/// How many pixels of a dragged / migrated window must stay on
/// screen: the move grab clamps to this, and unplug migration
/// clamps to this, so a window can never be dragged or stranded
/// entirely off-screen.
pub const MIN_VISIBLE_PX: i32 = 100;

/// Which side of the primary a secondary output sits on in extend
/// mode. Right is the default: the external display extends the
/// desktop to the right of the laptop panel, the way macOS/Windows
/// arrange a second display by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplaySide {
    Left,
    Right,
    Above,
    Below,
}

impl DisplaySide {
    /// Parse the bridge `side` value (`"left"` / `"right"` /
    /// `"above"` / `"below"`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "left" => Some(DisplaySide::Left),
            "right" => Some(DisplaySide::Right),
            "above" => Some(DisplaySide::Above),
            "below" => Some(DisplaySide::Below),
            _ => None,
        }
    }

    /// The bridge spelling of this side.
    pub fn as_str(&self) -> &'static str {
        match self {
            DisplaySide::Left => "left",
            DisplaySide::Right => "right",
            DisplaySide::Above => "above",
            DisplaySide::Below => "below",
        }
    }
}

/// Mirror vs extend (HDMI P3). Mirror is the default: one logical
/// output, every claimed output at (0, 0), the same scene on all of
/// them (P2). Extend maps the outputs side by side in the space, so
/// each renders its own part of the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayMode {
    Mirror,
    Extend { side: DisplaySide },
}

impl DisplayMode {
    /// The default arrangement: mirror (P2's behaviour, unchanged).
    pub fn default() -> Self {
        DisplayMode::Mirror
    }

    /// True in extend mode (any side).
    pub fn is_extend(&self) -> bool {
        matches!(self, DisplayMode::Extend { .. })
    }

    /// The extend side, if any.
    pub fn side(&self) -> Option<DisplaySide> {
        match self {
            DisplayMode::Extend { side } => Some(*side),
            DisplayMode::Mirror => None,
        }
    }

    /// The bridge spelling of this mode (`"mirror"` / `"extend"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            DisplayMode::Mirror => "mirror",
            DisplayMode::Extend { .. } => "extend",
        }
    }
}

/// What P3 remembers per display (keyed by connector name): the
/// arrangement side it had and the mode size it was running, so a
/// re-plug restores both (the mode only when the display still
/// reports a mode at that size — see `drm.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RememberedDisplay {
    pub side: DisplaySide,
    pub mode: (u16, u16),
}

/// One mode an output reports (P5): the size, the refresh rate
/// in millihertz, and whether the display marks it preferred (its
/// native mode). The refresh is millihertz — the protocol's unit
/// and Smithay's `Mode` unit — computed from the DRM mode's pixel
/// clock and totals at creation (see `refresh_mhz` / `mode_info`,
/// `drm.rs`), so a 59.94 Hz mode reports 59940, not a rounded 60:
/// the exact refresh is part of the engine's benchmark-profile
/// identity, and rounding it would key two different displays to
/// one profile. The bridge `display-status` reply lists these per
/// output (hertz for compatibility, millihertz alongside), and
/// `display-output` validates a requested size against them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    pub w: u16,
    pub h: u16,
    pub refresh: u32,
    pub preferred: bool,
}

/// Exact refresh rate in millihertz from a DRM mode's timing:
/// `clock_khz * 1_000_000 / (htotal * vtotal * vscan)`, rounded to
/// the nearest millihertz. `vscan` is 0 or 1 for ordinary modes
/// (the kernel reports 0 when unset) and >1 only for modes that
/// scan each frame multiple times. Returns `None` when any input
/// is missing (a synthetic mode with no timing), so the caller can
/// fall back to the whole-hertz `vrefresh` instead of inventing a
/// rate. Interlaced modes are the caller's concern: their field
/// rate is double the frame rate this computes from `vtotal`.
pub fn refresh_mhz(clock_khz: u32, htotal: u16, vtotal: u16, vscan: u16) -> Option<u32> {
    if clock_khz == 0 || htotal == 0 || vtotal == 0 {
        return None;
    }
    let denom = u64::from(htotal) * u64::from(vtotal) * u64::from(vscan.max(1));
    let numer = u64::from(clock_khz) * 1_000_000;
    // Round to nearest: add half the denominator before dividing.
    u32::try_from((numer + denom / 2) / denom).ok()
}

/// The kernel graphics driver behind one output's DRM device, from
/// `DRM_IOCTL_VERSION` (`drm::Device::get_driver`) at claim time.
/// Exposed over the bridge `display-status` reply so the engine's
/// adaptive layer can key benchmark profiles by driver version —
/// a driver update changes frame costs, so it must change the
/// profile identity instead of reusing stale measurements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverInfo {
    /// Driver name (`i915`, `amdgpu`, `nouveau`, …).
    pub name: String,
    /// `(major, minor, patchlevel)` as the kernel reports it.
    pub version: (i32, i32, i32),
    /// Driver date string as the kernel reports it (may be empty).
    pub date: String,
}

impl DriverInfo {
    /// `major.minor.patchlevel`, the bridge/profile spelling.
    pub fn version_string(&self) -> String {
        format!("{}.{}.{}", self.version.0, self.version.1, self.version.2)
    }
}

/// The last frame the kernel reported presented on one output:
/// the page-flip sequence and its `CLOCK_MONOTONIC` timestamp,
/// recorded at VBlank (see `drm.rs`). This is the frame-pacing
/// ground truth the engine's dynamic-resolution controller reads
/// over the bridge when it is not itself the Wayland client
/// receiving `wp_presentation` feedback. `None` until the first
/// flip lands — never a fabricated zero timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PresentStats {
    /// Frames presented on this output since claim.
    pub frames: u64,
    /// Kernel page-flip sequence of the last presented frame.
    pub last_sequence: Option<u32>,
    /// `CLOCK_MONOTONIC` nanoseconds of the last presented frame,
    /// when the kernel timestamped the flip in that clock domain.
    pub last_monotonic_ns: Option<u64>,
}

impl PresentStats {
    /// Record one presented frame. A flip the kernel timestamped
    /// in the realtime domain still counts and sequences; only the
    /// monotonic timestamp stays absent (mixing clock domains
    /// would corrupt every interval derived from it).
    pub fn record(&mut self, sequence: u32, monotonic_ns: Option<u64>) {
        self.frames += 1;
        self.last_sequence = Some(sequence);
        if monotonic_ns.is_some() {
            self.last_monotonic_ns = monotonic_ns;
        }
    }
}

/// Per-output display info (P5): the connector name, the mode in
/// effect, and every mode the connector reports — the state-side
/// copy the bridge `display-output` / `display-status` ops read
/// (`GenesisState::output_display`, keyed by the wl output name).
/// Populated by the standalone backend at claim, pruned on release,
/// updated on re-modeset (see `drm.rs`). The nested backend claims
/// no DRM output, so it never populates this map — the status op
/// falls back to the space geometry there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDisplay {
    pub connector: String,
    pub mode: ModeInfo,
    pub modes: Vec<ModeInfo>,
    /// EDID identity (make / model / serial), when the connector
    /// reported a parseable EDID. `None` fields are simply not
    /// advertised (wlr-output-management head events, bridge
    /// `display-status`).
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    /// Whether the connector advertises adaptive sync
    /// (`vrr_capable`); the bridge `display-status` reply reports it
    /// and `display-vrr` refuses to force VRR on without it.
    pub vrr_capable: bool,
    /// Whether the CRTC exposes `VRR_ENABLED` at all. Capability is
    /// the conjunction: a `vrr_capable` connector on a CRTC without
    /// the property can never enable VRR, and the bridge reports
    /// that honestly instead of promising adaptive sync.
    pub vrr_crtc: bool,
    /// The VRR state last applied to the CRTC (`None` = never
    /// written; the desktop baseline). Updated by
    /// `drm.rs::apply_pending_vrr` so `display-status` reports the
    /// state in effect, not only the override that was requested.
    pub vrr_enabled: Option<bool>,
    /// The sink's vertical-refresh range in hertz from its EDID
    /// Display Range Limits descriptor, when reported. This is
    /// the adaptive-sync window on panels that encode it there
    /// (the kernel derives the DP VRR range from the same
    /// descriptor); absent means unknown, never guessed.
    pub vrr_range_hz: Option<(u16, u16)>,
    /// The kernel driver behind this output's device (see
    /// `DriverInfo`); `None` when the version query failed.
    pub driver: Option<DriverInfo>,
    /// Last-presented-frame pacing ground truth (see
    /// `PresentStats`), updated at VBlank.
    pub present: PresentStats,
}

impl OutputDisplay {
    /// Whether VRR can actually be enabled on this output: the
    /// connector advertises it AND the CRTC exposes the switch.
    pub fn vrr_supported(&self) -> bool {
        self.vrr_capable && self.vrr_crtc
    }
}

/// Per-output runtime configuration (C2): what the
/// `wlr-output-management` protocol can change at runtime — the
/// mode size (and refresh), the fractional scale, the transform, and
/// whether the output is enabled — plus the space location the
/// output currently sits at. One record per wl output, keyed by
/// output name (`GenesisState::output_runtime`, like
/// `output_display`). Initialized at claim from the global startup
/// flags (`--scale`, `--rotate`) and the claimed mode, so a fresh
/// boot matches the pre-C2 state exactly; the protocol (see
/// `output_management.rs`) and the bridge ops mutate it, and the
/// backend applies it (see `drm.rs`). A disabled output keeps its
/// record so re-enabling restores the mode, scale, and transform.
///
/// C3: the scale is fractional. `PartialEq` (but not `Eq` — an
/// `f64` scale has no total equality) is what the tests and the
/// resolve path compare on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputRuntime {
    /// The mode size in effect (physical pixels).
    pub mode: (u16, u16),
    /// The refresh rate in effect, in millihertz (the protocol's
    /// unit). 0 when unknown.
    pub refresh: u32,
    /// The fractional scale (1.0 = no scaling). Clients that
    /// understand `wp-fractional-scale` render at this factor;
    /// the wl-output scale event advertises its ceiling (see
    /// `scale_for_output`).
    pub scale: f64,
    /// The output transform. Flipped transforms are refused by
    /// the protocol layer, so this is always one of the four
    /// rotations in practice.
    pub transform: Transform,
    /// Whether the output is enabled. A disabled output is powered
    /// off (DPMS) and unmapped from the space; its record stays.
    pub enabled: bool,
    /// The space location (logical). The primary is always (0, 0);
    /// a secondary's location is what the position-to-arrangement
    /// translation reads (see `arrangement_for_positions`).
    pub location: Point<i32, Logical>,
}

impl OutputRuntime {
    /// A fresh record: the claimed mode at the global startup
    /// scale/transform, enabled, at `location`. A non-finite or
    /// non-positive scale is clamped to 1.0 — the protocol layer
    /// validates before a record is ever written, so this only
    /// guards a bad constructor call.
    pub fn new(
        mode: (u16, u16),
        refresh: u32,
        scale: f64,
        transform: Transform,
        location: Point<i32, Logical>,
    ) -> Self {
        Self {
            mode,
            refresh,
            scale: if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            },
            transform,
            enabled: true,
            location,
        }
    }
}

/// Deduplicate a mode list by (size, refresh, preferred) and order
/// it largest-first (by area, ties by highest refresh) — the order
/// the Settings mode picker shows. A connector that reports the
/// same mode twice (two refresh entries for one size, or a
/// duplicated preferred flag) collapses to one entry.
pub fn dedup_modes(modes: &[ModeInfo]) -> Vec<ModeInfo> {
    let mut out: Vec<ModeInfo> = Vec::new();
    for mode in modes {
        if !out.contains(mode) {
            out.push(*mode);
        }
    }
    out.sort_by_key(|mode| {
        (
            std::cmp::Reverse(u32::from(mode.w) * u32::from(mode.h)),
            std::cmp::Reverse(mode.refresh),
            std::cmp::Reverse(mode.preferred),
        )
    });
    out
}

/// The mode at a size, from a mode list: the display's preferred
/// mode at that size, else the highest refresh at that size. `None`
/// when the list has no mode at that size — the caller keeps the
/// current mode (the `display-output` op refuses it instead).
pub fn mode_at_size(modes: &[ModeInfo], w: u16, h: u16) -> Option<ModeInfo> {
    modes
        .iter()
        .filter(|mode| mode.w == w && mode.h == h)
        .max_by_key(|mode| (mode.preferred, mode.refresh))
        .copied()
}

/// The logical size of a mode: the mode's physical size through the
/// output transform, divided by the fractional scale (C3) — the same
/// derivation `run_standalone` uses for the primary output. The
/// division rounds to the nearest logical pixel, minimum 1; a
/// non-finite or non-positive scale is treated as 1.0 (the protocol
/// layer validates before a record is ever written, so this only
/// guards a bad caller). Integer scales divide exactly, so the
/// pre-C3 results are unchanged.
pub fn logical_size(
    physical: Size<i32, Physical>,
    scale: f64,
    rotate: Transform,
) -> Size<i32, Logical> {
    let transformed = rotate.transform_size(physical);
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    Size::from((
        ((transformed.w as f64 / scale).round() as i32).max(1),
        ((transformed.h as f64 / scale).round() as i32).max(1),
    ))
}

/// Validate a fractional protocol scale (C3): `set_scale` carries
/// an `f64`, and Genesis renders at the factor as given — no
/// rounding (C2 rounded to the nearest integer because the
/// compositor was integer-only). `Some(scale)` for a finite,
/// positive scale; `None` for a non-positive scale, NaN, or
/// infinity — the caller protocol-errors with `InvalidScale`.
pub fn validate_scale(scale: f64) -> Option<f64> {
    if scale.is_finite() && scale > 0.0 {
        Some(scale)
    } else {
        None
    }
}

/// The Smithay output scale for a fractional Genesis scale: a whole
/// value stays the integer variant (the exact pre-C3 behaviour —
/// the wl-output scale event and the render path see an integer
/// scale), anything else becomes the fractional variant (the
/// wl-output scale event advertises its ceiling — Smithay's
/// `Scale::fractional_scale().ceil()` — while the render path uses
/// the fraction). Used wherever a runtime scale is applied to a wl
/// output (see `drm.rs`, `backend.rs`, `output.rs`).
pub fn scale_for_output(scale: f64) -> smithay::output::Scale {
    if scale.fract() == 0.0 {
        smithay::output::Scale::Integer(scale as i32)
    } else {
        smithay::output::Scale::Fractional(scale)
    }
}

/// The integer buffer scale a rasterized element (a compositor-drawn
/// frame, shadow, or menu) is drawn at for a fractional output
/// scale: the ceiling, minimum 1. The buffer is rasterized at that
/// integer factor and the renderer downsamples it to the fractional
/// output scale — the same shape as a Wayland client that renders
/// at `ceil(preferred_scale)` under `wp-fractional-scale`. A
/// non-finite or non-positive scale rasterizes at 1.
pub fn raster_scale(scale: f64) -> i32 {
    if scale.is_finite() && scale > 0.0 {
        (scale.ceil() as i32).max(1)
    } else {
        1
    }
}

/// Validate a custom mode (C2): a `set_custom_mode` asks for a
/// mode the output does NOT report — that is the whole point of a
/// custom mode (a reported size goes through `set_mode` instead) —
/// so any non-zero size is accepted. A non-zero refresh is used
/// as-is (the apply path fails the configuration if the hardware
/// cannot do it); refresh 0 means "unspecified" — the refresh of a
/// reported mode at that size if one exists, else the preferred
/// mode's refresh, else the first reported mode's refresh, else
/// 60 Hz. Returns the `ModeInfo` to apply, or `None` when the
/// custom mode is invalid. A zero width or height is never valid.
pub fn custom_mode(modes: &[ModeInfo], w: u16, h: u16, refresh: u32) -> Option<ModeInfo> {
    if w == 0 || h == 0 {
        return None;
    }
    if refresh != 0 {
        return Some(ModeInfo {
            w,
            h,
            refresh,
            preferred: false,
        });
    }
    if let Some(mode) = mode_at_size(modes, w, h) {
        return Some(mode);
    }
    let fallback = modes
        .iter()
        .find(|mode| mode.preferred)
        .or_else(|| modes.first())
        .map(|mode| mode.refresh)
        .unwrap_or(60_000);
    Some(ModeInfo {
        w,
        h,
        refresh: fallback,
        preferred: false,
    })
}

/// One output's (name, location, logical size) — the input to
/// the position-to-arrangement translation (C2).
pub type OutputPosition = (String, Point<i32, Logical>, Size<i32, Logical>);

/// Translate a set of output positions into an arrangement (C2):
/// the `wlr-output-management` protocol lets a client place heads
/// at arbitrary (x, y); Genesis only implements mirror and extend,
/// so the positions must match one of those layouts, or the
/// configuration fails.
///
/// `positions` is the (name, location, logical size) of every
/// enabled output; `primary` is the primary output's name. All
/// heads at (0, 0) is mirror. The primary at (0, 0) with every
/// secondary at the primary's right edge is extend-right; at the
/// primary's left edge (each secondary one of its own widths left
/// of the origin) is extend-left. Anything else — the primary off
/// (0, 0), a secondary at a y other than 0, a secondary not exactly
/// abutting the primary, or a mix of mirror and extend — is `None`.
pub fn arrangement_for_positions(
    positions: &[OutputPosition],
    primary: &str,
) -> Option<DisplayMode> {
    let primary_entry = positions.iter().find(|(name, _, _)| name == primary)?;
    let (primary_loc, primary_size) = (primary_entry.1, primary_entry.2);
    if primary_loc != Point::from((0, 0)) {
        return None;
    }
    let secondaries: Vec<&OutputPosition> = positions
        .iter()
        .filter(|(name, _, _)| name != primary)
        .collect();
    if secondaries
        .iter()
        .all(|(_, loc, _)| *loc == Point::from((0, 0)))
    {
        return Some(DisplayMode::Mirror);
    }
    if secondaries
        .iter()
        .all(|(_, loc, _)| *loc == Point::from((primary_size.w, 0)))
    {
        return Some(DisplayMode::Extend {
            side: DisplaySide::Right,
        });
    }
    if secondaries
        .iter()
        .all(|(_, loc, size)| *loc == Point::from((-size.w, 0)))
    {
        return Some(DisplayMode::Extend {
            side: DisplaySide::Left,
        });
    }
    if secondaries
        .iter()
        .all(|(_, loc, _)| *loc == Point::from((0, primary_size.h)))
    {
        return Some(DisplayMode::Extend {
            side: DisplaySide::Below,
        });
    }
    if secondaries
        .iter()
        .all(|(_, loc, size)| *loc == Point::from((0, -size.h)))
    {
        return Some(DisplayMode::Extend {
            side: DisplaySide::Above,
        });
    }
    None
}

/// The location of a secondary output of `secondary_size` (logical)
/// beside a primary of `primary_size` (logical), in extend mode.
/// The primary is always at (0, 0); right puts the secondary's left
/// edge at the primary's right edge, left puts its right edge at the
/// primary's left edge (a negative x — the union then starts left of
/// the origin, which the union clamp and the render path both handle).
pub fn extend_location(
    primary_size: Size<i32, Logical>,
    secondary_size: Size<i32, Logical>,
    side: DisplaySide,
) -> Point<i32, Logical> {
    match side {
        DisplaySide::Right => Point::from((primary_size.w, 0)),
        DisplaySide::Left => Point::from((-secondary_size.w, 0)),
        DisplaySide::Below => Point::from((0, primary_size.h)),
        DisplaySide::Above => Point::from((0, -secondary_size.h)),
    }
}

/// The bounding rect of a set of output geometries — the union the
/// pointer roams and windows live in. In mirror every geometry is
/// (0, 0)-based, so the union is the primary's rect; in extend it
/// spans both outputs. `None` when there are no geometries (never
/// in a running compositor — `outputs` is never empty).
pub fn union_rect(rects: &[Rectangle<i32, Logical>]) -> Option<Rectangle<i32, Logical>> {
    let mut iter = rects.iter();
    let first = iter.next()?;
    let mut min_x = first.loc.x;
    let mut min_y = first.loc.y;
    let mut max_x = first.loc.x + first.size.w;
    let mut max_y = first.loc.y + first.size.h;
    for rect in iter {
        min_x = min_x.min(rect.loc.x);
        min_y = min_y.min(rect.loc.y);
        max_x = max_x.max(rect.loc.x + rect.size.w);
        max_y = max_y.max(rect.loc.y + rect.size.h);
    }
    Some(Rectangle::new(
        Point::from((min_x, min_y)),
        Size::from((max_x - min_x, max_y - min_y)),
    ))
}

/// Move a window location from one output rect to another, keeping
/// its position relative to the source rect's origin, then clamp it
/// inside the destination so at least `min_visible` pixels of the
/// window stay on screen (the same guarantee as the move grab's
/// clamp — see `grabs.rs`, `MIN_VISIBLE_PX`). Used by unplug
/// migration: a window from the removed output lands at the same
/// relative spot on the primary, never stranded off-screen. A window
/// wider/taller than the destination clamps to the destination's
/// origin edge (the min clamp wins over the max, as in
/// `place_window`).
pub fn migrate_location(
    location: Point<i32, Logical>,
    from: Rectangle<i32, Logical>,
    to: Rectangle<i32, Logical>,
    min_visible: i32,
) -> Point<i32, Logical> {
    let relative = location - from.loc;
    let min_x = to.loc.x;
    let min_y = to.loc.y;
    let max_x = (to.loc.x + to.size.w - min_visible).max(min_x);
    let max_y = (to.loc.y + to.size.h - min_visible).max(min_y);
    Point::from((
        (to.loc.x + relative.x).clamp(min_x, max_x),
        (to.loc.y + relative.y).clamp(min_y, max_y),
    ))
}

/// Clamp a logical point inside a rect (the pointer union clamp).
/// Panic-proof (drag-to-TV hardening): a degenerate rect (zero
/// size — an output removed mid-drag) clamps to its
/// origin edge instead of panicking in `f64::clamp` (min > max),
/// and a non-finite coordinate (a bad absolute-device report, a
/// zero scale upstream) lands on the origin edge instead of
/// poisoning the pointer location with NaN forever.
pub fn clamp_point_to_rect(
    point: Point<f64, Logical>,
    rect: Rectangle<i32, Logical>,
) -> Point<f64, Logical> {
    let min_x = rect.loc.x as f64;
    let max_x = (rect.loc.x + rect.size.w.max(0)) as f64;
    let min_y = rect.loc.y as f64;
    let max_y = (rect.loc.y + rect.size.h.max(0)) as f64;
    let clamp_axis = |value: f64, min: f64, max: f64| {
        if value.is_finite() {
            value.clamp(min, max)
        } else {
            min
        }
    };
    Point::from((
        clamp_axis(point.x, min_x, max_x),
        clamp_axis(point.y, min_y, max_y),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(w: i32, h: i32) -> Size<i32, Logical> {
        Size::from((w, h))
    }

    fn point(x: i32, y: i32) -> Point<i32, Logical> {
        Point::from((x, y))
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new(point(x, y), size(w, h))
    }

    #[test]
    fn extend_right_puts_secondary_at_primary_right_edge() {
        assert_eq!(
            extend_location(size(1920, 1080), size(3840, 2160), DisplaySide::Right),
            point(1920, 0)
        );
    }

    #[test]
    fn extend_left_puts_secondary_left_of_origin() {
        assert_eq!(
            extend_location(size(1920, 1080), size(1920, 1080), DisplaySide::Left),
            point(-1920, 0)
        );
    }

    #[test]
    fn extend_above_below_put_secondary_on_vertical_edges() {
        assert_eq!(
            extend_location(size(1920, 1080), size(1920, 1080), DisplaySide::Below),
            point(0, 1080)
        );
        assert_eq!(
            extend_location(size(1920, 1080), size(1280, 720), DisplaySide::Above),
            point(0, -720)
        );
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (0, 1080), (1920, 1080)),
        ]);
        assert_eq!(
            arrangement_for_positions(&pos, "SEVYN-1"),
            Some(DisplayMode::Extend {
                side: DisplaySide::Below
            })
        );
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (0, -720), (1280, 720)),
        ]);
        assert_eq!(
            arrangement_for_positions(&pos, "SEVYN-1"),
            Some(DisplayMode::Extend {
                side: DisplaySide::Above
            })
        );
    }

    #[test]
    fn union_of_mirror_outputs_is_the_primary_rect() {
        let rects = [rect(0, 0, 1920, 1080), rect(0, 0, 1920, 1080)];
        assert_eq!(union_rect(&rects), Some(rect(0, 0, 1920, 1080)));
    }

    #[test]
    fn union_of_extend_right_spans_both_outputs() {
        let rects = [rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)];
        assert_eq!(union_rect(&rects), Some(rect(0, 0, 3840, 1080)));
    }

    #[test]
    fn union_of_extend_left_starts_left_of_origin() {
        let rects = [rect(0, 0, 1920, 1080), rect(-1920, 0, 1920, 1080)];
        assert_eq!(union_rect(&rects), Some(rect(-1920, 0, 3840, 1080)));
    }

    #[test]
    fn union_of_no_outputs_is_none() {
        let rects: [Rectangle<i32, Logical>; 0] = [];
        assert_eq!(union_rect(&rects), None);
    }

    #[test]
    fn migrate_keeps_relative_position_on_the_primary() {
        // A window at secondary-local (50, 100) lands at (50, 100)
        // on the primary.
        assert_eq!(
            migrate_location(
                point(1970, 100),
                rect(1920, 0, 1920, 1080),
                rect(0, 0, 1920, 1080),
                100
            ),
            point(50, 100)
        );
    }

    #[test]
    fn migrate_clamps_a_window_that_would_land_off_screen() {
        // Secondary-local (1800, 1000) would land at (1800, 1000)
        // on a 1920x1080 primary. The clamp keeps the origin
        // min_visible inside the far edge: x stays 1800 (inside
        // [0, 1820]), y stops at 1080-100. The function clamps the
        // origin only — it takes no window width — so the window's
        // grab handle stays reachable, not its whole rect on-screen.
        assert_eq!(
            migrate_location(
                point(3720, 1000),
                rect(1920, 0, 1920, 1080),
                rect(0, 0, 1920, 1080),
                100
            ),
            point(1800, 980)
        );
    }

    #[test]
    fn migrate_keeps_relative_position_when_origin_is_on_screen() {
        // The origin-preserving relative position (80, 0) is inside
        // the primary, so it is kept — even though the window itself
        // is wider than the primary (migrate_location takes no width,
        // so it cannot know). The window stays grabbable at its
        // origin; the move grab's width-aware clamp (see grabs.rs)
        // is what keeps a dragged window on-screen.
        assert_eq!(
            migrate_location(
                point(2000, 0),
                rect(1920, 0, 1920, 1080),
                rect(0, 0, 1920, 1080),
                100
            ),
            point(80, 0)
        );
    }

    #[test]
    fn display_side_parses_bridge_values() {
        assert_eq!(DisplaySide::parse("left"), Some(DisplaySide::Left));
        assert_eq!(DisplaySide::parse("right"), Some(DisplaySide::Right));
        assert_eq!(DisplaySide::parse("above"), Some(DisplaySide::Above));
        assert_eq!(DisplaySide::parse("below"), Some(DisplaySide::Below));
        assert_eq!(DisplaySide::parse("up"), None);
        assert_eq!(DisplaySide::parse(""), None);
        assert_eq!(DisplaySide::Left.as_str(), "left");
        assert_eq!(DisplaySide::Right.as_str(), "right");
    }

    #[test]
    fn display_mode_default_is_mirror() {
        assert_eq!(DisplayMode::default(), DisplayMode::Mirror);
        assert!(!DisplayMode::Mirror.is_extend());
        assert!(DisplayMode::Extend {
            side: DisplaySide::Right
        }
        .is_extend());
        assert_eq!(DisplayMode::Mirror.as_str(), "mirror");
        assert_eq!(
            DisplayMode::Extend {
                side: DisplaySide::Left
            }
            .as_str(),
            "extend"
        );
    }

    #[test]
    fn logical_size_divides_by_scale_after_transform() {
        // 1920x1080 at scale 2, no rotation: 960x540 logical.
        assert_eq!(
            logical_size(Size::from((1920, 1080)), 2.0, Transform::Normal),
            size(960, 540)
        );
        // A 90-degree rotation swaps the axes first.
        assert_eq!(
            logical_size(Size::from((1920, 1080)), 1.0, Transform::_90),
            size(1080, 1920)
        );
    }

    fn mode(w: u16, h: u16, refresh: u32, preferred: bool) -> ModeInfo {
        ModeInfo {
            w,
            h,
            refresh,
            preferred,
        }
    }

    #[test]
    fn dedup_modes_collapses_duplicates_and_orders_largest_first() {
        let modes = [
            mode(1920, 1080, 60, false),
            mode(3840, 2160, 60, true),
            mode(1920, 1080, 60, false),
            mode(1920, 1080, 144, false),
            mode(1280, 720, 60, false),
        ];
        let deduped = dedup_modes(&modes);
        assert_eq!(
            deduped,
            vec![
                mode(3840, 2160, 60, true),
                mode(1920, 1080, 144, false),
                mode(1920, 1080, 60, false),
                mode(1280, 720, 60, false),
            ]
        );
    }

    #[test]
    fn dedup_modes_of_an_empty_list_is_empty() {
        assert!(dedup_modes(&[]).is_empty());
    }

    #[test]
    fn mode_at_size_prefers_preferred_then_highest_refresh() {
        let modes = [
            mode(1920, 1080, 144, false),
            mode(1920, 1080, 60, true),
            mode(3840, 2160, 60, true),
        ];
        // Preferred wins over a higher refresh at the same size.
        assert_eq!(
            mode_at_size(&modes, 1920, 1080),
            Some(mode(1920, 1080, 60, true))
        );
        // Without a preferred entry, the highest refresh wins.
        let no_preferred = [mode(1920, 1080, 60, false), mode(1920, 1080, 120, false)];
        assert_eq!(
            mode_at_size(&no_preferred, 1920, 1080),
            Some(mode(1920, 1080, 120, false))
        );
        // No mode at the size.
        assert_eq!(mode_at_size(&modes, 800, 600), None);
    }

    #[test]
    fn dedup_modes_keeps_preferred_and_plain_at_the_same_size_and_refresh() {
        // The dedup key is (size, refresh, preferred): a preferred
        // entry and a plain entry at the same size and refresh are
        // two different modes, not a duplicate — and the preferred
        // one sorts first (the picker shows the native mode on top).
        let modes = [mode(1920, 1080, 60, false), mode(1920, 1080, 60, true)];
        assert_eq!(
            dedup_modes(&modes),
            vec![mode(1920, 1080, 60, true), mode(1920, 1080, 60, false)]
        );
    }

    #[test]
    fn mode_at_size_returns_none_for_an_empty_list() {
        assert_eq!(mode_at_size(&[], 1920, 1080), None);
    }

    #[test]
    fn mode_at_size_ignores_modes_at_other_sizes() {
        let modes = [mode(3840, 2160, 60, true), mode(1280, 720, 60, false)];
        assert_eq!(mode_at_size(&modes, 1920, 1080), None);
        assert_eq!(
            mode_at_size(&modes, 3840, 2160),
            Some(mode(3840, 2160, 60, true))
        );
    }

    #[test]
    fn display_mode_side_is_none_in_mirror() {
        assert_eq!(DisplayMode::Mirror.side(), None);
        assert_eq!(
            DisplayMode::Extend {
                side: DisplaySide::Left
            }
            .side(),
            Some(DisplaySide::Left)
        );
        assert_eq!(
            DisplayMode::Extend {
                side: DisplaySide::Right
            }
            .side(),
            Some(DisplaySide::Right)
        );
    }

    #[test]
    fn display_side_parse_rejects_case_and_whitespace() {
        // The bridge spelling is exact: only "left" / "right".
        assert_eq!(DisplaySide::parse("Left"), None);
        assert_eq!(DisplaySide::parse("LEFT"), None);
        assert_eq!(DisplaySide::parse(" left"), None);
        assert_eq!(DisplaySide::parse("right "), None);
    }

    #[test]
    fn logical_size_clamps_a_non_positive_scale_to_one() {
        // A scale of 0 (or negative) never divides by zero: the
        // derivation clamps to 1, so the logical size is the
        // physical size.
        assert_eq!(
            logical_size(Size::from((1920, 1080)), 0.0, Transform::Normal),
            size(1920, 1080)
        );
        assert_eq!(
            logical_size(Size::from((1920, 1080)), -2.0, Transform::Normal),
            size(1920, 1080)
        );
    }

    #[test]
    fn logical_size_divides_by_a_fractional_scale() {
        // 1280x800 at 1.5 is 853x533 (rounded to the nearest
        // logical pixel); at 1.25 it is 1024x640; integer scales
        // divide exactly, as before.
        assert_eq!(
            logical_size(Size::from((1280, 800)), 1.5, Transform::Normal),
            size(853, 533)
        );
        assert_eq!(
            logical_size(Size::from((1280, 800)), 1.25, Transform::Normal),
            size(1024, 640)
        );
        assert_eq!(
            logical_size(Size::from((1920, 1080)), 2.0, Transform::Normal),
            size(960, 540)
        );
    }

    #[test]
    fn validate_scale_accepts_any_finite_positive_scale() {
        assert_eq!(validate_scale(1.0), Some(1.0));
        assert_eq!(validate_scale(1.5), Some(1.5));
        assert_eq!(validate_scale(1.25), Some(1.25));
        assert_eq!(validate_scale(0.5), Some(0.5));
        assert_eq!(validate_scale(2.0), Some(2.0));
    }

    #[test]
    fn validate_scale_rejects_non_positive_non_finite() {
        assert_eq!(validate_scale(0.0), None);
        assert_eq!(validate_scale(-1.0), None);
        assert_eq!(validate_scale(f64::NAN), None);
        assert_eq!(validate_scale(f64::INFINITY), None);
    }

    #[test]
    fn scale_for_output_keeps_whole_scales_integer() {
        // Whole scales stay the integer variant (the exact pre-C3
        // behaviour); fractional scales become the fractional
        // variant, whose wl-output scale event is the ceiling.
        // (`Scale` has no `PartialEq`, so the assertions read
        // through its accessors.)
        assert!(matches!(
            scale_for_output(1.0),
            smithay::output::Scale::Integer(1)
        ));
        assert!(matches!(
            scale_for_output(2.0),
            smithay::output::Scale::Integer(2)
        ));
        assert!(matches!(
            scale_for_output(1.5),
            smithay::output::Scale::Fractional(_)
        ));
        assert_eq!(scale_for_output(1.0).fractional_scale(), 1.0);
        assert_eq!(scale_for_output(2.0).fractional_scale(), 2.0);
        assert_eq!(scale_for_output(1.5).fractional_scale(), 1.5);
        assert_eq!(
            scale_for_output(1.5).integer_scale(),
            2,
            "the wl-output scale event for 1.5 is 2"
        );
        assert_eq!(scale_for_output(1.25).fractional_scale(), 1.25);
    }

    #[test]
    fn raster_scale_is_the_ceiling() {
        assert_eq!(raster_scale(1.0), 1);
        assert_eq!(raster_scale(1.25), 2);
        assert_eq!(raster_scale(1.5), 2);
        assert_eq!(raster_scale(2.0), 2);
        assert_eq!(raster_scale(0.0), 1);
    }

    fn mode_info(w: u16, h: u16, refresh: u32, preferred: bool) -> ModeInfo {
        ModeInfo {
            w,
            h,
            refresh,
            preferred,
        }
    }

    #[test]
    fn custom_mode_accepts_any_size_and_uses_the_requested_refresh() {
        let modes = [
            mode_info(1920, 1080, 60_000, true),
            mode_info(1920, 1080, 120_000, false),
            mode_info(1280, 720, 60_000, false),
        ];
        // Refresh 0 is unspecified: the preferred mode at the size.
        assert_eq!(
            custom_mode(&modes, 1920, 1080, 0),
            Some(mode_info(1920, 1080, 60_000, true))
        );
        // A non-zero refresh is used as-is, even when no reported
        // mode has it.
        assert_eq!(
            custom_mode(&modes, 1920, 1080, 75_000),
            Some(mode_info(1920, 1080, 75_000, false))
        );
        // A size no mode reports is still a valid custom mode —
        // that is what a custom mode is for.
        assert_eq!(
            custom_mode(&modes, 640, 400, 0),
            Some(mode_info(640, 400, 60_000, false))
        );
        assert_eq!(
            custom_mode(&modes, 640, 400, 50_000),
            Some(mode_info(640, 400, 50_000, false))
        );
    }

    #[test]
    fn custom_mode_rejects_only_zero_sizes() {
        let modes = [mode_info(1920, 1080, 60_000, true)];
        assert_eq!(custom_mode(&modes, 0, 1080, 0), None);
        assert_eq!(custom_mode(&modes, 1920, 0, 0), None);
        assert_eq!(custom_mode(&modes, 0, 0, 60_000), None);
    }

    fn positions(
        entries: &[(&str, (i32, i32), (i32, i32))],
    ) -> Vec<(String, Point<i32, Logical>, Size<i32, Logical>)> {
        entries
            .iter()
            .map(|(name, (x, y), (w, h))| (name.to_string(), point(*x, *y), size(*w, *h)))
            .collect()
    }

    #[test]
    fn arrangement_all_at_origin_is_mirror() {
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (0, 0), (1920, 1080)),
        ]);
        assert_eq!(
            arrangement_for_positions(&pos, "SEVYN-1"),
            Some(DisplayMode::Mirror)
        );
    }

    #[test]
    fn arrangement_secondary_at_right_edge_is_extend_right() {
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (1920, 0), (3840, 2160)),
        ]);
        assert_eq!(
            arrangement_for_positions(&pos, "SEVYN-1"),
            Some(DisplayMode::Extend {
                side: DisplaySide::Right
            })
        );
    }

    #[test]
    fn arrangement_secondary_left_of_origin_is_extend_left() {
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (-1920, 0), (1920, 1080)),
        ]);
        assert_eq!(
            arrangement_for_positions(&pos, "SEVYN-1"),
            Some(DisplayMode::Extend {
                side: DisplaySide::Left
            })
        );
    }

    #[test]
    fn arrangement_rejects_mixed_and_off_origin_layouts() {
        // Primary off (0, 0).
        let pos = positions(&[
            ("SEVYN-1", (100, 0), (1920, 1080)),
            ("SEVYN-2", (0, 0), (1920, 1080)),
        ]);
        assert_eq!(arrangement_for_positions(&pos, "SEVYN-1"), None);
        // One secondary mirrored, one extended.
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (0, 0), (1920, 1080)),
            ("SEVYN-3", (1920, 0), (1920, 1080)),
        ]);
        assert_eq!(arrangement_for_positions(&pos, "SEVYN-1"), None);
        // Secondary not abutting the primary.
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (2000, 0), (1920, 1080)),
        ]);
        assert_eq!(arrangement_for_positions(&pos, "SEVYN-1"), None);
        // Secondary at a non-zero y.
        let pos = positions(&[
            ("SEVYN-1", (0, 0), (1920, 1080)),
            ("SEVYN-2", (1920, 100), (1920, 1080)),
        ]);
        assert_eq!(arrangement_for_positions(&pos, "SEVYN-1"), None);
        // Unknown primary.
        let pos = positions(&[("SEVYN-1", (0, 0), (1920, 1080))]);
        assert_eq!(arrangement_for_positions(&pos, "SEVYN-9"), None);
    }

    #[test]
    fn clamp_point_crosses_onto_the_secondary() {
        // Extend union: primary + 4K TV. A point on the TV is
        // inside; a point past it clamps to the TV's far edge.
        let union = rect(0, 0, 1920 + 3840, 2160);
        assert_eq!(
            clamp_point_to_rect(Point::from((3000.0, 500.0)), union),
            Point::from((3000.0, 500.0))
        );
        assert_eq!(
            clamp_point_to_rect(Point::from((9000.0, 500.0)), union),
            Point::from(((1920 + 3840) as f64, 500.0))
        );
    }

    #[test]
    fn refresh_mhz_is_exact_not_rounded_to_hertz() {
        // 1080p60 CEA timing: 148.5 MHz over 2200x1125.
        assert_eq!(refresh_mhz(148_500, 2200, 1125, 0), Some(60_000));
        // The 59.94 Hz variant of the same mode (148.352 MHz):
        // whole-hertz vrefresh would call both 60 and collide
        // their benchmark profiles.
        assert_eq!(refresh_mhz(148_352, 2200, 1125, 0), Some(59_940));
        // 144 Hz gaming panel timing stays 144000, not 144.
        assert_eq!(refresh_mhz(325_080, 2000, 1129, 1), Some(143_968));
        // Missing timing is unknown, never invented.
        assert_eq!(refresh_mhz(0, 2200, 1125, 0), None);
        assert_eq!(refresh_mhz(148_500, 0, 1125, 0), None);
        assert_eq!(refresh_mhz(148_500, 2200, 0, 0), None);
    }

    #[test]
    fn present_stats_never_mixes_clock_domains() {
        let mut stats = PresentStats::default();
        assert_eq!(stats.frames, 0);
        assert_eq!(stats.last_monotonic_ns, None);
        stats.record(41, Some(1_000_000));
        stats.record(42, None);
        assert_eq!(stats.frames, 2);
        assert_eq!(stats.last_sequence, Some(42));
        // The realtime-domain flip did not overwrite the last
        // monotonic timestamp with a foreign-domain value.
        assert_eq!(stats.last_monotonic_ns, Some(1_000_000));
    }

    #[test]
    fn driver_version_string_is_the_profile_spelling() {
        let driver = DriverInfo {
            name: "i915".to_string(),
            version: (1, 6, 0),
            date: "20240101".to_string(),
        };
        assert_eq!(driver.version_string(), "1.6.0");
    }

    #[test]
    fn clamp_point_survives_degenerate_rect_and_nan() {
        // Output removed mid-drag: zero-size union clamps to its
        // origin, never panics.
        assert_eq!(
            clamp_point_to_rect(Point::from((3000.0, 500.0)), rect(0, 0, 0, 0)),
            Point::from((0.0, 0.0))
        );
        // A NaN/inf coordinate lands on the origin edge.
        assert_eq!(
            clamp_point_to_rect(
                Point::from((f64::NAN, f64::INFINITY)),
                rect(0, 0, 1920, 1080)
            ),
            Point::from((0.0, 0.0))
        );
    }
}
