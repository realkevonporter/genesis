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
}

impl DisplaySide {
    /// Parse the bridge `side` value (`"left"` / `"right"`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "left" => Some(DisplaySide::Left),
            "right" => Some(DisplaySide::Right),
            _ => None,
        }
    }

    /// The bridge spelling of this side.
    pub fn as_str(&self) -> &'static str {
        match self {
            DisplaySide::Left => "left",
            DisplaySide::Right => "right",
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

/// One mode an output reports (P5): the size, the refresh rate,
/// and whether the display marks it preferred (its native mode).
/// The bridge `display-status` reply lists these per output, and
/// `display-output` validates a requested size against them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    pub w: u16,
    pub h: u16,
    pub refresh: u32,
    pub preferred: bool,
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
/// output transform, divided by the integer scale — the same
/// derivation `run_standalone` uses for the primary output.
pub fn logical_size(
    physical: Size<i32, Physical>,
    scale: i32,
    rotate: Transform,
) -> Size<i32, Logical> {
    let transformed = rotate.transform_size(physical);
    Size::from((transformed.w / scale.max(1), transformed.h / scale.max(1)))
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
            logical_size(Size::from((1920, 1080)), 2, Transform::Normal),
            size(960, 540)
        );
        // A 90-degree rotation swaps the axes first.
        assert_eq!(
            logical_size(Size::from((1920, 1080)), 1, Transform::_90),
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
            logical_size(Size::from((1920, 1080)), 0, Transform::Normal),
            size(1920, 1080)
        );
        assert_eq!(
            logical_size(Size::from((1920, 1080)), -2, Transform::Normal),
            size(1920, 1080)
        );
    }
}
