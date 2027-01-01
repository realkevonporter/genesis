// SPDX-License-Identifier: GPL-3.0-or-later
//! Animations / transitions (Phase C9).
//!
//! The compositor-side animation system: window open / close /
//! minimize / unminimize / maximize / unmaximize / fullscreen /
//! unfullscreen transitions with easing, frame-driven at vsync. The
//! Shell owns the curves (COMPOSITOR_PLAN.md: "the compositor
//! provides damage-driven redraw at vsync + presentation-time
//! feedback; the Shell owns the animation curves") — Genesis owns
//! the animation clock + interpolation, and the Shell drives the
//! curves through the `animation-config` bridge op (see
//! `runtime_bridge.rs`). Covers the minimize animation missing
//! today.
//!
//! There are two mechanisms, and the kind decides which one a
//! transition uses — they are not interchangeable:
//!
//! * **Transform animations** (open / close / minimize /
//!   unminimize): the window's space geometry never changes. The
//!   render pass re-renders the window's surface tree with an
//!   animated alpha (Pass A, `render.rs`) and wraps every element
//!   of the window in `Relocate<Rescale<...>>` around the animated
//!   center (Pass B). The frame raster is drawn at full size and
//!   rescaled by the same wrappers.
//! * **Geometry animations** (maximize / unmaximize / fullscreen /
//!   unfullscreen): the window's real geometry animates. The
//!   advance step sends an intermediate configure + `map_element`
//!   once per vsync interval, and the frame follows the committed
//!   geometry — exactly the interactive resize-drag mechanism, so
//!   the frame is always correct and never stretched. The client
//!   re-renders at each intermediate size, as it does during a drag.
//!
//! Snap / unsnap / tile / move / resize are geometry animations
//! too (the tiling gap fill): the same eased configure+move ticks
//! carry a window to its snap rect, tile cell, or programmatic
//! move/resize target instead of teleporting it. Pointer drags
//! stay pointer-following (no animation — the window is under the
//! user's hand); only the release snap eases.
//!
//! One animation per window at most. Starting a new one cancels any
//! in-flight animation for that window WITHOUT running its
//! completion (the latest user intent wins; the state flags were
//! already set at the original op's start, so nothing is left
//! half-applied). Any code path that directly sets a window's
//! location/size cancels that window's animation first (a grab, a
//! `window-move` / `window-resize` / snap / tile, a workspace
//! hide/show) — the direct op wins.
//!
//! The clock is wall time (`Instant`): `advance_animations` runs
//! once per loop round in both backends, before the `needs_redraw`
//! check, and completes finished animations + applies geometry
//! ticks + keeps `needs_redraw` set while any animation remains.
//! The scene pass computes the transform frame lazily at render
//! time, so the rendered frame is always the correct frame for the
//! present moment.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::element::Id,
    desktop::{layer_map_for_output, PopupManager, Window},
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as ToplevelState,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size},
    wayland::{compositor::get_children, seat::WaylandFocus, shell::wlr_layer::Layer as WlrLayer},
};

use crate::{
    marker,
    server::{maximized_content_size, surface_location_for_frame_origin, GenesisState},
};

/// The longest base duration the `animation-config` op accepts, in
/// ms. Above this is "malformed request".
pub const MAX_ANIMATION_DURATION_MS: u32 = 2000;

/// The default base duration, in ms.
pub const DEFAULT_ANIMATION_DURATION_MS: u32 = 200;

/// The fastest a geometry animation sends intermediate configures:
/// one per vsync interval. A 250 ms animation is ~15 configures,
/// not one per loop round — the nested loop rounds at ~2 ms and
/// would flood the client with hundreds.
pub const GEOMETRY_TICK_INTERVAL_MS: u64 = 16;

/// A minimize's end scale (the window shrinks to 6% of its size on
/// its way to the dock) and end alpha (it stays nearly opaque while
/// it shrinks — a genie, not a fade).
pub const MINIMIZE_END_SCALE: f32 = 0.06;
pub const MINIMIZE_END_ALPHA: f32 = 0.85;

/// An open's start scale (the window grows in from 96%).
pub const OPEN_START_SCALE: f32 = 0.96;

/// A close's end scale (the window shrinks to 96% as it fades).
pub const CLOSE_END_SCALE: f32 = 0.96;

/// The render-time transform Pass B applies to one animated element:
/// the rescale origin, the rescale factor, and the relocate offset.
/// A named type so the signatures that carry it stay under clippy's
/// `type_complexity` threshold.
pub type AnimatedTransform = (Point<i32, Physical>, Scale<f64>, Point<i32, Physical>);

/// What `expanded_geometry` peeks: the pending size the client will
/// be configured to, and the target rect the geometry animation will
/// run to. Either may be absent (no size change / no animation).
pub type ExpandedGeometry = (Option<Size<i32, Logical>>, Option<Rectangle<i32, Logical>>);

/// The animation kinds. The name is the marker + log spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnimationKind {
    Open,
    Close,
    Minimize,
    Unminimize,
    Maximize,
    Unmaximize,
    Fullscreen,
    Unfullscreen,
    Snap,
    Unsnap,
    Move,
    Resize,
    Tile,
}

impl AnimationKind {
    /// Whether the kind animates by a render-time transform (the
    /// space geometry never changes) rather than by real geometry.
    pub fn is_transform(self) -> bool {
        matches!(
            self,
            AnimationKind::Open
                | AnimationKind::Close
                | AnimationKind::Minimize
                | AnimationKind::Unminimize
        )
    }

    /// Whether the kind animates the window's real geometry.
    pub fn is_geometry(self) -> bool {
        !self.is_transform()
    }

    /// The duration factor over the configured base duration.
    pub fn duration_factor(self) -> f32 {
        match self {
            AnimationKind::Open
            | AnimationKind::Snap
            | AnimationKind::Unsnap
            | AnimationKind::Move
            | AnimationKind::Resize
            | AnimationKind::Tile => 1.0,
            AnimationKind::Close => 0.75,
            _ => 1.25,
        }
    }

    /// The default easing curve for the kind (overridden by the
    /// `animation-config` curve, when set).
    pub fn default_curve(self) -> AnimationCurve {
        match self {
            AnimationKind::Open => AnimationCurve::EaseOut,
            AnimationKind::Close => AnimationCurve::EaseIn,
            _ => AnimationCurve::EaseInOut,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            AnimationKind::Open => "open",
            AnimationKind::Close => "close",
            AnimationKind::Minimize => "minimize",
            AnimationKind::Unminimize => "unminimize",
            AnimationKind::Maximize => "maximize",
            AnimationKind::Unmaximize => "unmaximize",
            AnimationKind::Fullscreen => "fullscreen",
            AnimationKind::Unfullscreen => "unfullscreen",
            AnimationKind::Snap => "snap",
            AnimationKind::Unsnap => "unsnap",
            AnimationKind::Move => "move",
            AnimationKind::Resize => "resize",
            AnimationKind::Tile => "tile",
        }
    }
}

/// An easing curve. Pure functions, unit-tested below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimationCurve {
    EaseOut,
    EaseIn,
    EaseInOut,
    Linear,
}

impl AnimationCurve {
    /// Parse a curve name from the `animation-config` op. `None`
    /// when the name is unknown (the op refuses it as "malformed
    /// request").
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "ease-out" => Some(AnimationCurve::EaseOut),
            "ease-in" => Some(AnimationCurve::EaseIn),
            "ease-in-out" => Some(AnimationCurve::EaseInOut),
            "linear" => Some(AnimationCurve::Linear),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            AnimationCurve::EaseOut => "ease-out",
            AnimationCurve::EaseIn => "ease-in",
            AnimationCurve::EaseInOut => "ease-in-out",
            AnimationCurve::Linear => "linear",
        }
    }

    /// The eased progress for a linear progress `t` in [0, 1].
    pub fn apply(self, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        match self {
            AnimationCurve::EaseOut => ease_out_cubic(t),
            AnimationCurve::EaseIn => ease_in_cubic(t),
            AnimationCurve::EaseInOut => ease_in_out_cubic(t),
            AnimationCurve::Linear => t,
        }
    }
}

/// Ease-out cubic: fast start, gentle landing (open).
pub fn ease_out_cubic(t: f64) -> f64 {
    1.0 - (1.0 - t).powi(3)
}

/// Ease-in cubic: gentle start, fast landing (close).
pub fn ease_in_cubic(t: f64) -> f64 {
    t.powi(3)
}

/// Ease-in-out cubic: gentle at both ends (minimize / maximize /
/// fullscreen and their reverses).
pub fn ease_in_out_cubic(t: f64) -> f64 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

fn lerp_f32(from: f32, to: f32, t: f64) -> f32 {
    from + (to - from) * t as f32
}

fn lerp_point(from: Point<i32, Logical>, to: Point<i32, Logical>, t: f64) -> Point<i32, Logical> {
    Point::from((
        (from.x as f64 + (to.x - from.x) as f64 * t).round() as i32,
        (from.y as f64 + (to.y - from.y) as f64 * t).round() as i32,
    ))
}

fn lerp_rect(
    from: Rectangle<i32, Logical>,
    to: Rectangle<i32, Logical>,
    t: f64,
) -> Rectangle<i32, Logical> {
    Rectangle::new(
        lerp_point(from.loc, to.loc, t),
        Size::from((
            (from.size.w as f64 + (to.size.w - from.size.w) as f64 * t).round() as i32,
            (from.size.h as f64 + (to.size.h - from.size.h) as f64 * t).round() as i32,
        )),
    )
}

fn rect_center(rect: Rectangle<i32, Logical>) -> Point<i32, Logical> {
    Point::from((rect.loc.x + rect.size.w / 2, rect.loc.y + rect.size.h / 2))
}

/// The animation configuration the Shell drives through the
/// `animation-config` bridge op. `curve: None` means the per-kind
/// default curve.
#[derive(Clone, Copy, Debug)]
pub struct AnimationConfig {
    pub enabled: bool,
    pub duration_ms: u32,
    pub curve: Option<AnimationCurve>,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_ms: DEFAULT_ANIMATION_DURATION_MS,
            curve: None,
        }
    }
}

impl AnimationConfig {
    /// The duration for a kind: the base × the kind's factor.
    pub fn duration_for(&self, kind: AnimationKind) -> Duration {
        Duration::from_millis((self.duration_ms as f32 * kind.duration_factor()) as u64)
    }

    /// The curve for a kind: the configured override, else the
    /// kind's default.
    pub fn curve_for(&self, kind: AnimationKind) -> AnimationCurve {
        self.curve.unwrap_or_else(|| kind.default_curve())
    }
}

/// One animation's render frame: the scale about the animated
/// center, the alpha, and the animated center (all in logical
/// compositor coordinates for the center). Transform animations
/// only — geometry animations render at scale 1.0 / alpha 1.0 at
/// the live location.
#[derive(Clone, Copy, Debug)]
pub struct AnimFrame {
    pub scale: f32,
    pub alpha: f32,
    pub center: Point<i32, Logical>,
}

/// One in-flight animation.
#[derive(Debug)]
pub struct Animation {
    pub kind: AnimationKind,
    pub surface_id: u64,
    pub started: Instant,
    pub duration: Duration,
    pub curve: AnimationCurve,
    /// The window rect at the start / end (surface location +
    /// committed size). Transform animations keep `from == to`;
    /// geometry animations lerp between them.
    pub from: Rectangle<i32, Logical>,
    pub to: Rectangle<i32, Logical>,
    pub from_scale: f32,
    pub to_scale: f32,
    pub from_alpha: f32,
    pub to_alpha: f32,
    /// The animated center's start / end (the window center for
    /// open/close, the window center → dock point for minimize,
    /// the reverse for unminimize).
    pub center_from: Point<i32, Logical>,
    pub center_to: Point<i32, Logical>,
    /// The last geometry tick applied (a geometry animation only):
    /// the time, so ticks stay at vsync pace, and the rect, so a
    /// tick that would not move anything is skipped.
    pub last_applied: Instant,
    pub last_applied_rect: Rectangle<i32, Logical>,
}

impl Animation {
    /// The linear progress in [0, 1]. A zero duration completes at
    /// once (the `animation-config` duration 0 means instant).
    pub fn progress(&self, now: Instant) -> f64 {
        if self.duration.is_zero() {
            return 1.0;
        }
        let elapsed = now.duration_since(self.started).as_secs_f64();
        (elapsed / self.duration.as_secs_f64()).clamp(0.0, 1.0)
    }

    /// The eased progress in [0, 1].
    pub fn eased_progress(&self, now: Instant) -> f64 {
        self.curve.apply(self.progress(now))
    }

    pub fn is_done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }

    /// The render frame for a transform animation.
    pub fn frame(&self, now: Instant) -> AnimFrame {
        let t = self.eased_progress(now);
        AnimFrame {
            scale: lerp_f32(self.from_scale, self.to_scale, t),
            alpha: lerp_f32(self.from_alpha, self.to_alpha, t),
            center: lerp_point(self.center_from, self.center_to, t),
        }
    }

    /// The geometry rect for a geometry animation at `now`.
    pub fn rect_at(&self, now: Instant) -> Rectangle<i32, Logical> {
        lerp_rect(self.from, self.to, self.eased_progress(now))
    }
}

/// The live animations + the Shell-driven config.
#[derive(Default)]
pub struct AnimationState {
    pub animations: HashMap<u64, Animation>,
    pub config: AnimationConfig,
}

impl AnimationState {
    /// Whether a window has any animation in flight.
    pub fn is_animating(&self, surface_id: u64) -> bool {
        self.animations.contains_key(&surface_id)
    }

    /// The render frame for a window's transform animation, if one
    /// is in flight (geometry animations have no transform frame).
    pub fn frame_for(&self, surface_id: u64, now: Instant) -> Option<AnimFrame> {
        let anim = self.animations.get(&surface_id)?;
        if !anim.kind.is_transform() {
            return None;
        }
        Some(anim.frame(now))
    }

    /// Start an animation, cancelling any in-flight animation for
    /// the window first (without running its completion).
    pub fn start(&mut self, anim: Animation) {
        let surface_id = anim.surface_id;
        if let Some(old) = self.animations.remove(&surface_id) {
            marker!("ANIMATION CANCEL kind={} id={surface_id}", old.kind.name());
        }
        self.animations.insert(surface_id, anim);
    }

    /// Cancel any animation for a window, without running its
    /// completion. No-op when none is in flight.
    pub fn cancel(&mut self, surface_id: u64) {
        if let Some(old) = self.animations.remove(&surface_id) {
            marker!("ANIMATION CANCEL kind={} id={surface_id}", old.kind.name());
        }
    }
}

impl GenesisState {
    /// Advance all animations one loop round: apply geometry ticks
    /// (at most one per vsync interval, only when the rect moved),
    /// run completions, and keep `needs_redraw` set while any
    /// animation remains. Called by both backends before the
    /// `needs_redraw` check. A no-op when nothing is animating.
    pub fn advance_animations(&mut self) {
        if self.animations.animations.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut ticks: Vec<(u64, Rectangle<i32, Logical>)> = Vec::new();
        let mut finished: Vec<u64> = Vec::new();
        for (id, anim) in self.animations.animations.iter() {
            if anim.is_done(now) {
                finished.push(*id);
                continue;
            }
            if anim.kind.is_geometry() {
                let rect = anim.rect_at(now);
                if now.duration_since(anim.last_applied)
                    >= Duration::from_millis(GEOMETRY_TICK_INTERVAL_MS)
                    && rect != anim.last_applied_rect
                {
                    ticks.push((*id, rect));
                }
            }
        }
        for (id, rect) in ticks {
            self.apply_geometry_tick(id, rect);
        }
        for id in finished {
            self.complete_animation(id);
        }
        if !self.animations.animations.is_empty() {
            self.needs_redraw = true;
        }
    }

    /// Apply one geometry tick: the intermediate configure + move.
    /// The client re-renders at the intermediate size, as during a
    /// drag-resize.
    fn apply_geometry_tick(&mut self, surface_id: u64, rect: Rectangle<i32, Logical>) {
        let Some(record) = self.registry.get(surface_id) else {
            return;
        };
        let window = record.window.clone();
        let toplevel = record.toplevel.clone();
        if let Some(anim) = self.animations.animations.get_mut(&surface_id) {
            anim.last_applied = Instant::now();
            anim.last_applied_rect = rect;
        }
        toplevel.with_pending_state(|pending| pending.size = Some(rect.size));
        toplevel.send_configure();
        self.space.map_element(window, rect.loc, false);
        self.needs_redraw = true;
    }

    /// Run an animation's completion side effects. The record may
    /// have died mid-animation (the client disconnected) — then
    /// there is nothing to complete into.
    fn complete_animation(&mut self, surface_id: u64) {
        let Some(anim) = self.animations.animations.remove(&surface_id) else {
            return;
        };
        marker!(
            "ANIMATION COMPLETE kind={} id={surface_id}",
            anim.kind.name()
        );
        let Some(record) = self.registry.get(surface_id) else {
            return;
        };
        match anim.kind {
            AnimationKind::Close => {
                // The close event was deferred until the window
                // finished fading.
                self.close_surface(surface_id);
            }
            AnimationKind::Minimize => {
                // The unmap was deferred until the window finished
                // shrinking to the dock.
                let window = record.window.clone();
                self.space.unmap_elem(&window);
            }
            AnimationKind::Open | AnimationKind::Unminimize => {
                // Nothing deferred: the window mapped at the op's
                // start and the animation only changed how it
                // renders.
            }
            AnimationKind::Maximize
            | AnimationKind::Unmaximize
            | AnimationKind::Fullscreen
            | AnimationKind::Unfullscreen
            | AnimationKind::Snap
            | AnimationKind::Unsnap
            | AnimationKind::Move
            | AnimationKind::Resize
            | AnimationKind::Tile => {
                // The final configure + move to the target rect —
                // exactly the instant apply.
                let window = record.window.clone();
                let toplevel = record.toplevel.clone();
                toplevel.with_pending_state(|pending| pending.size = Some(anim.to.size));
                toplevel.send_configure();
                self.space.map_element(window, anim.to.loc, false);
                // Leaving the last expanded state consumes the
                // restore values (the instant path takes them at
                // the op; the animated path defers the takes
                // here). When maximized remains, they stay put for
                // the later unmaximize restore.
                let (maximized, fullscreen) = toplevel.with_pending_state(|pending| {
                    (
                        pending.states.contains(ToplevelState::Maximized),
                        pending.states.contains(ToplevelState::Fullscreen),
                    )
                });
                // Only the expanded-state kinds consume the saved
                // restore point: a snap/move/resize/tile landing
                // while windowed must not eat a maximize restore
                // point saved for later.
                if matches!(
                    anim.kind,
                    AnimationKind::Maximize
                        | AnimationKind::Unmaximize
                        | AnimationKind::Fullscreen
                        | AnimationKind::Unfullscreen
                ) && !maximized
                    && !fullscreen
                {
                    self.manager_take_saved(surface_id);
                }
                // Leaving an expanded state into a tiling workspace
                // re-tiles: the window takes its cell (the animated
                // path deferred the re-tile to here so it could not
                // cancel this animation and strand the saved
                // restore point — see `manager_set_maximized`).
                if matches!(
                    anim.kind,
                    AnimationKind::Unmaximize | AnimationKind::Unfullscreen
                ) && !maximized
                    && !fullscreen
                {
                    self.retile_current_workspace();
                }
            }
        }
        self.needs_redraw = true;
    }

    /// Cancel any animation for a window, without running its
    /// completion. The direct op that follows wins.
    pub(crate) fn cancel_animation(&mut self, surface_id: u64) {
        if self.animations.animations.contains_key(&surface_id) {
            self.animations.cancel(surface_id);
            self.needs_redraw = true;
        }
    }

    /// Apply the Shell's `animation-config` op (bridge): each field
    /// is optional and an absent field keeps its current value.
    /// A duration above `MAX_ANIMATION_DURATION_MS` (2000 ms) or
    /// an unknown curve name is malformed (`Err`) — the config is
    /// left untouched. There is no way to reset the curve override
    /// to the per-kind defaults through the op (absent keeps the
    /// current override); the Shell never needs to in v1.
    pub(crate) fn set_animation_config(
        &mut self,
        enabled: Option<bool>,
        duration_ms: Option<u32>,
        curve: Option<&str>,
    ) -> Result<&AnimationConfig, &'static str> {
        if let Some(duration) = duration_ms {
            if duration > MAX_ANIMATION_DURATION_MS {
                return Err("malformed request");
            }
        }
        let curve = match curve {
            Some(name) => Some(AnimationCurve::parse(name).ok_or("malformed request")?),
            None => None,
        };
        if let Some(enabled) = enabled {
            self.animations.config.enabled = enabled;
        }
        if let Some(duration) = duration_ms {
            self.animations.config.duration_ms = duration;
        }
        if let Some(curve) = curve {
            self.animations.config.curve = Some(curve);
        }
        self.needs_redraw = true;
        let config = &self.animations.config;
        marker!(
            "ANIMATION CONFIG enabled={} duration_ms={} curve={}",
            config.enabled,
            config.duration_ms,
            config.curve.map(|curve| curve.name()).unwrap_or("default")
        );
        Ok(config)
    }

    /// Start an Open animation for a window that just committed its
    /// first buffer (see `reconcile_surfaces`). No-op when
    /// animations are off, while locked, or when the window has no
    /// buffer / is not mapped yet.
    pub(crate) fn start_open_animation(&mut self, surface_id: u64) {
        if !self.animations.config.enabled || self.is_locked() {
            return;
        }
        // A window whose first commit already started a geometry
        // animation (it opened into a tiling workspace and is
        // easing into its cell) keeps that animation: starting
        // the Open transform would cancel it mid-flight and
        // strand the window between rects.
        if self.geometry_target_for(surface_id).is_some() {
            return;
        }
        let Some(record) = self.registry.get(surface_id) else {
            return;
        };
        if !record.has_buffer {
            return;
        }
        let window = record.window.clone();
        let Some(location) = self.space.element_location(&window) else {
            return;
        };
        let rect = Rectangle::new(location, window.geometry().size);
        if rect.size.w <= 0 || rect.size.h <= 0 {
            return;
        }
        let center = rect_center(rect);
        let kind = AnimationKind::Open;
        let anim = Animation {
            kind,
            surface_id,
            started: Instant::now(),
            duration: self.animations.config.duration_for(kind),
            curve: self.animations.config.curve_for(kind),
            from: rect,
            to: rect,
            from_scale: OPEN_START_SCALE,
            to_scale: 1.0,
            from_alpha: 0.0,
            to_alpha: 1.0,
            center_from: center,
            center_to: center,
            last_applied: Instant::now(),
            last_applied_rect: rect,
        };
        self.animations.start(anim);
        marker!("ANIMATION START kind=open id={surface_id}");
        self.needs_redraw = true;
    }

    /// Ask a surface to close (the bridge `close` op + the manager
    /// `close` request, see `manager_close`): when the window is
    /// mapped with a buffer and animations are on, the close event
    /// is deferred to the Close animation's completion; otherwise
    /// the client is asked to close at once. A second close while
    /// a Close animation runs is a no-op (the close is already
    /// pending). Returns whether a record existed (the
    /// `close_surface` contract). Shutdown still calls
    /// `close_all_surfaces` directly — no animation at shutdown.
    pub(crate) fn close_window(&mut self, surface_id: u64) -> bool {
        if self.animations.config.enabled && !self.is_locked() {
            if let Some(record) = self.registry.get(surface_id) {
                if record.has_buffer {
                    let window = record.window.clone();
                    if self.space.element_location(&window).is_some() {
                        if self
                            .animations
                            .animations
                            .get(&surface_id)
                            .map(|anim| anim.kind)
                            == Some(AnimationKind::Close)
                        {
                            return true;
                        }
                        let location = self
                            .space
                            .element_location(&window)
                            .unwrap_or(Point::from((0, 0)));
                        let rect = Rectangle::new(location, window.geometry().size);
                        let center = rect_center(rect);
                        let kind = AnimationKind::Close;
                        let anim = Animation {
                            kind,
                            surface_id,
                            started: Instant::now(),
                            duration: self.animations.config.duration_for(kind),
                            curve: self.animations.config.curve_for(kind),
                            from: rect,
                            to: rect,
                            from_scale: 1.0,
                            to_scale: CLOSE_END_SCALE,
                            from_alpha: 1.0,
                            to_alpha: 0.0,
                            center_from: center,
                            center_to: center,
                            last_applied: Instant::now(),
                            last_applied_rect: rect,
                        };
                        self.animations.start(anim);
                        marker!("ANIMATION START kind=close id={surface_id}");
                        self.needs_redraw = true;
                        return true;
                    }
                }
            }
        }
        self.close_surface(surface_id)
    }

    /// Start a Minimize animation (called by
    /// `manager_set_minimized` after the flag + configure + state
    /// echo, before the deferred unmap). The window shrinks toward
    /// the dock point while staying nearly opaque. Returns false
    /// when no animation started (animations off, locked, no
    /// buffer, unmapped) — the caller then unmaps at once.
    pub(crate) fn start_minimize_animation(&mut self, surface_id: u64) -> bool {
        if !self.animations.config.enabled || self.is_locked() {
            return false;
        }
        let Some(record) = self.registry.get(surface_id) else {
            return false;
        };
        if !record.has_buffer {
            return false;
        }
        let window = record.window.clone();
        let Some(location) = self.space.element_location(&window) else {
            return false;
        };
        let rect = Rectangle::new(location, window.geometry().size);
        if rect.size.w <= 0 || rect.size.h <= 0 {
            return false;
        }
        let center = rect_center(rect);
        let dock = self.dock_target_for(&window);
        let kind = AnimationKind::Minimize;
        let anim = Animation {
            kind,
            surface_id,
            started: Instant::now(),
            duration: self.animations.config.duration_for(kind),
            curve: self.animations.config.curve_for(kind),
            from: rect,
            to: rect,
            from_scale: 1.0,
            to_scale: MINIMIZE_END_SCALE,
            from_alpha: 1.0,
            to_alpha: MINIMIZE_END_ALPHA,
            center_from: center,
            center_to: dock,
            last_applied: Instant::now(),
            last_applied_rect: rect,
        };
        self.animations.start(anim);
        marker!("ANIMATION START kind=minimize id={surface_id}");
        self.needs_redraw = true;
        true
    }

    /// Start an Unminimize animation (called by
    /// `manager_set_minimized` after re-mapping the window at its
    /// saved location). The window grows back up from the dock
    /// point. No-op when animations are off, while locked, or when
    /// the window is not mapped.
    pub(crate) fn start_unminimize_animation(&mut self, surface_id: u64) {
        if !self.animations.config.enabled || self.is_locked() {
            return;
        }
        let Some(record) = self.registry.get(surface_id) else {
            return;
        };
        let window = record.window.clone();
        let Some(location) = self.space.element_location(&window) else {
            return;
        };
        let rect = Rectangle::new(location, window.geometry().size);
        if rect.size.w <= 0 || rect.size.h <= 0 {
            return;
        }
        let center = rect_center(rect);
        let dock = self.dock_target_for(&window);
        let kind = AnimationKind::Unminimize;
        let anim = Animation {
            kind,
            surface_id,
            started: Instant::now(),
            duration: self.animations.config.duration_for(kind),
            curve: self.animations.config.curve_for(kind),
            from: rect,
            to: rect,
            from_scale: MINIMIZE_END_SCALE,
            to_scale: 1.0,
            from_alpha: MINIMIZE_END_ALPHA,
            to_alpha: 1.0,
            center_from: dock,
            center_to: center,
            last_applied: Instant::now(),
            last_applied_rect: rect,
        };
        self.animations.start(anim);
        marker!("ANIMATION START kind=unminimize id={surface_id}");
        self.needs_redraw = true;
    }

    /// Start a geometry animation (maximize/fullscreen, and the
    /// snap/unsnap/move/resize/tile ops in `tiling.rs` /
    /// `window_ops.rs`).
    /// Returns false when the instant path must run instead
    /// (animations off, locked, the window unmapped, or `from ==
    /// to` — arming maximized underneath fullscreen, and
    /// unmaximizing while fullscreen, have no visible change).
    /// The caller has already set the state bits + pending size
    /// and, for an entering op, saved the restore point (see
    /// `save_expanded_state`); the animation sends the
    /// intermediate configures and the completion sends the final
    /// one + the move.
    pub(crate) fn try_start_geometry_animation(
        &mut self,
        kind: AnimationKind,
        surface_id: u64,
        to: Rectangle<i32, Logical>,
    ) -> bool {
        debug_assert!(kind.is_geometry());
        if !self.animations.config.enabled || self.is_locked() {
            return false;
        }
        let Some(record) = self.registry.get(surface_id) else {
            return false;
        };
        let window = record.window.clone();
        let Some(location) = self.space.element_location(&window) else {
            return false;
        };
        // Chaining: a geometry op that arrives mid-animation
        // starts from where the pixels are now (the in-flight
        // animation's current rect), not from the committed
        // geometry — no visual jump back to the start or forward
        // to the old target. Otherwise the committed geometry:
        // the space location + the committed size (NOT the
        // pending size — a maximize caller has already set the
        // pending size to the target).
        let from = match self.animations.animations.get(&surface_id) {
            Some(old) if old.kind.is_geometry() => old.rect_at(Instant::now()),
            _ => Rectangle::new(location, window.geometry().size),
        };
        if from == to {
            return false;
        }
        let anim = Animation {
            kind,
            surface_id,
            started: Instant::now(),
            duration: self.animations.config.duration_for(kind),
            curve: self.animations.config.curve_for(kind),
            from,
            to,
            from_scale: 1.0,
            to_scale: 1.0,
            from_alpha: 1.0,
            to_alpha: 1.0,
            center_from: rect_center(from),
            center_to: rect_center(to),
            last_applied: Instant::now(),
            last_applied_rect: from,
        };
        self.animations.start(anim);
        marker!("ANIMATION START kind={} id={surface_id}", kind.name());
        self.needs_redraw = true;
        true
    }

    /// The configure size + animation target for a
    /// maximize/fullscreen op, from the op's direction
    /// (`entering`) and which op it is (`fullscreen_op`), with the
    /// OTHER bit read from the pending state (the bit being flipped
    /// is the caller's `entering`). The sizes are peeked, never
    /// taken: the saved values are consumed at the animation's
    /// completion, or by the instant path. The target is `None`
    /// when the op has no visible change (arming maximized
    /// underneath fullscreen, unmaximizing while fullscreen) or
    /// when there is no saved restore point.
    pub(crate) fn expanded_geometry(
        &self,
        surface_id: u64,
        entering: bool,
        fullscreen_op: bool,
        target: &smithay::output::Output,
    ) -> ExpandedGeometry {
        let work_area = self.work_area_for(target);
        // A client-side (headerless) window's maximized content is
        // the title bar taller — no Genesis header to reserve.
        let mode = self.decoration_for_id(surface_id);
        let max_size = maximized_content_size(work_area.size, mode);
        let max_rect = Rectangle::new(
            surface_location_for_frame_origin(work_area.loc, mode),
            max_size,
        );
        let output_size = self.output_logical_size(target);
        let output_origin = self
            .space
            .output_geometry(target)
            .map(|geo| geo.loc)
            .unwrap_or(Point::from((0, 0)));
        let fs_rect = Rectangle::new(output_origin, output_size);
        if fullscreen_op {
            if entering {
                (Some(output_size), Some(fs_rect))
            } else if self.manager_is_maximized(surface_id) {
                (Some(max_size), Some(max_rect))
            } else {
                match self.manager_saved_rect(surface_id) {
                    Some(rect) => (Some(rect.size), Some(rect)),
                    None => (None, None),
                }
            }
        } else if entering {
            if self.manager_is_fullscreen(surface_id) {
                (Some(output_size), None)
            } else {
                (Some(max_size), Some(max_rect))
            }
        } else if self.manager_is_fullscreen(surface_id) {
            (None, None)
        } else {
            match self.manager_saved_rect(surface_id) {
                Some(rect) => (Some(rect.size), Some(rect)),
                None => (None, None),
            }
        }
    }

    /// Save a window's location + content size before an
    /// expanded-state entry (the restore point for the later
    /// unmaximize / unfullscreen), and leave the snap rect (see
    /// `move_for_expanded_state`). Called by the animated
    /// maximize/fullscreen path at the op's start and by
    /// `move_for_expanded_state` for the instant path — the
    /// `is_none` guards make a second save a no-op.
    pub(crate) fn save_expanded_state(&mut self, surface_id: u64, window: &Window) {
        // C7: entering maximized / fullscreen leaves the snap rect
        // — the snap record goes (the window keeps its expanded
        // geometry; it is no longer snapped).
        self.clear_snap(surface_id);
        let location = self.space.element_location(window);
        // G4: the content size is saved alongside the location, so
        // the later unmaximize / unfullscreen can restore it as
        // `pending.size`. The committed geometry is the size on
        // screen — a configure the client has not acked yet must
        // not overwrite it.
        let size = window.geometry().size;
        self.manager_save_expanded(surface_id, location, size);
    }

    /// The minimize animation's target: the centre of the largest
    /// Bottom-layer surface on the window's output (the dock), else
    /// the point straight below the window centre on the output's
    /// bottom edge (the nested check has no dock layer surface, so
    /// it exercises the fallback).
    pub(crate) fn dock_target_for(&self, window: &Window) -> Point<i32, Logical> {
        let output = self.output_for_window(window);
        let output_geo = self
            .space
            .output_geometry(&output)
            .unwrap_or_else(|| Rectangle::new(Point::from((0, 0)), self.output_size));
        let map = layer_map_for_output(&output);
        let mut dock: Option<Rectangle<i32, Logical>> = None;
        for layer in map.layers_on(WlrLayer::Bottom) {
            let Some(geo) = map.layer_geometry(layer) else {
                continue;
            };
            let area = geo.size.w * geo.size.h;
            let dock_area = dock.map(|d| d.size.w * d.size.h).unwrap_or(0);
            if area > dock_area {
                dock = Some(geo);
            }
        }
        if let Some(geo) = dock {
            Point::from((geo.loc.x + geo.size.w / 2, geo.loc.y + geo.size.h / 2))
        } else {
            let location = self
                .space
                .element_location(window)
                .unwrap_or(Point::from((0, 0)));
            let size = window.geometry().size;
            Point::from((
                location.x + size.w / 2,
                output_geo.loc.y + output_geo.size.h,
            ))
        }
    }

    /// The Wayland-resource ids of every render element belonging
    /// to a window: its surface tree, its popups, and the adopted
    /// Chromium tree when the window is a Browser (the same sets
    /// the scene collectors draw for the window). Used by Pass B
    /// to find the window's elements in the scene list.
    pub(crate) fn animated_element_ids(&self, surface_id: u64) -> HashSet<Id> {
        let mut ids = HashSet::new();
        let Some(record) = self.registry.get(surface_id) else {
            return ids;
        };
        let window = record.window.clone();
        if let Some(surface) = window.wl_surface().map(|s| s.into_owned()) {
            collect_surface_tree_ids(&surface, &mut ids);
            // The window's popups (their own surface trees).
            for (popup, _) in PopupManager::popups_for_surface(&surface) {
                collect_surface_tree_ids(popup.wl_surface(), &mut ids);
            }
        }
        // The adopted Chromium tree, when this window is a Browser.
        for adoption in &self.adoptions {
            if adoption.browser_surface_id != surface_id {
                continue;
            }
            if let Some(chromium) = self
                .registry
                .get(adoption.chromium_surface_id)
                .and_then(|record| record.window.wl_surface())
            {
                collect_surface_tree_ids(&chromium, &mut ids);
            }
        }
        ids
    }

    /// The alpha for a window's elements this frame: the transform
    /// animation's current alpha, else 1.0 (geometry animations
    /// render at full alpha — the window is fully opaque while it
    /// moves).
    pub(crate) fn animated_alpha_for(&self, surface_id: u64) -> f32 {
        self.animations
            .frame_for(surface_id, Instant::now())
            .map(|frame| frame.alpha)
            .unwrap_or(1.0)
    }

    /// The frame + shadow alpha for a window this frame: the
    /// transform animation's alpha; for a geometry animation
    /// entering fullscreen the frame fades out (1→0) and leaving
    /// fullscreen it fades in (0→1) — the frame exists at the
    /// start of the enter and at the end of the leave; 1.0
    /// otherwise (maximize keeps its frame at full alpha).
    pub(crate) fn frame_alpha_for(&self, surface_id: u64) -> f32 {
        let now = Instant::now();
        if let Some(frame) = self.animations.frame_for(surface_id, now) {
            return frame.alpha;
        }
        let Some(anim) = self.animations.animations.get(&surface_id) else {
            return 1.0;
        };
        match anim.kind {
            AnimationKind::Fullscreen => 1.0 - anim.eased_progress(now) as f32,
            AnimationKind::Unfullscreen => anim.eased_progress(now) as f32,
            _ => 1.0,
        }
    }

    /// The animated transform for every element id belonging to a
    /// transform-animating window: (rescale origin, rescale factor,
    /// relocate offset) in physical output-local coordinates, keyed
    /// by element id. The origin is the animated center (the window
    /// scales about its moving center); the offset moves the
    /// rescaled center onto the animated center. Computed lazily
    /// at render time from the live window centre, so a window
    /// that moved mid-animation still wraps coherently. Empty
    /// while locked or while the overview is open — the lock
    /// scene and the overview replace the windows, they do not
    /// animate them.
    pub(crate) fn animated_transforms_for_output(
        &self,
        output_geo: Rectangle<i32, Logical>,
        scale: f64,
    ) -> HashMap<Id, AnimatedTransform> {
        let now = Instant::now();
        let mut out = HashMap::new();
        if self.is_locked() || self.overview.is_some() {
            return out;
        }
        for (surface_id, anim) in self.animations.animations.iter() {
            if !anim.kind.is_transform() {
                continue;
            }
            let Some(frame) = self.animations.frame_for(*surface_id, now) else {
                continue;
            };
            let Some(record) = self.registry.get(*surface_id) else {
                continue;
            };
            let Some(location) = self.space.element_location(&record.window) else {
                continue;
            };
            let size = record.window.geometry().size;
            let center =
                Point::<i32, Logical>::from((location.x + size.w / 2, location.y + size.h / 2));
            let to_physical = |p: Point<i32, Logical>| {
                Point::<i32, Physical>::from((
                    ((p.x - output_geo.loc.x) as f64 * scale) as i32,
                    ((p.y - output_geo.loc.y) as f64 * scale) as i32,
                ))
            };
            let origin = to_physical(frame.center);
            let offset = Point::<i32, Physical>::from((
                ((frame.center.x - center.x) as f64 * frame.scale as f64 * scale) as i32,
                ((frame.center.y - center.y) as f64 * frame.scale as f64 * scale) as i32,
            ));
            for id in self.animated_element_ids(*surface_id) {
                out.insert(id, (origin, Scale::from(frame.scale as f64), offset));
            }
        }
        out
    }

    /// The target rect of a window's in-flight GEOMETRY animation,
    /// if one is running. Transform animations have no geometry
    /// target (they never move the window), so this is `None` for
    /// them. The target is the window's committed geometry — the
    /// geometry the last op set, which the pixels are still moving
    /// toward. Status replies, snap restore points, grab starts,
    /// and the pre-minimize save all read it (see
    /// `window_committed_rect`): while the animation runs, the
    /// space location is a transient intermediate, and an op that
    /// arrives mid-animation must observe the committed geometry,
    /// not the spot the pixels happen to be passing through.
    pub(crate) fn geometry_target_for(&self, surface_id: u64) -> Option<Rectangle<i32, Logical>> {
        let anim = self.animations.animations.get(&surface_id)?;
        if anim.kind.is_geometry() {
            Some(anim.to)
        } else {
            None
        }
    }
}

/// The Wayland-resource ids of a surface tree (the surface +
/// every subsurface), for `animated_element_ids`.
fn collect_surface_tree_ids(surface: &WlSurface, ids: &mut HashSet<Id>) {
    ids.insert(Id::from_wayland_resource(surface));
    let mut stack = vec![surface.clone()];
    while let Some(parent) = stack.pop() {
        for child in get_children(&parent) {
            ids.insert(Id::from_wayland_resource(&child));
            stack.push(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    fn animation(kind: AnimationKind) -> Animation {
        Animation {
            kind,
            surface_id: 7,
            started: Instant::now(),
            duration: Duration::from_millis(200),
            curve: kind.default_curve(),
            from: rect(0, 0, 640, 480),
            to: rect(0, 0, 640, 480),
            from_scale: 1.0,
            to_scale: 1.0,
            from_alpha: 1.0,
            to_alpha: 1.0,
            center_from: Point::from((320, 240)),
            center_to: Point::from((320, 240)),
            last_applied: Instant::now(),
            last_applied_rect: rect(0, 0, 640, 480),
        }
    }

    #[test]
    fn easing_endpoints_and_monotonicity() {
        for curve in [
            AnimationCurve::EaseOut,
            AnimationCurve::EaseIn,
            AnimationCurve::EaseInOut,
            AnimationCurve::Linear,
        ] {
            assert_eq!(curve.apply(0.0), 0.0);
            assert_eq!(curve.apply(1.0), 1.0);
            let mut prev = 0.0;
            for i in 1..=10 {
                let v = curve.apply(i as f64 / 10.0);
                assert!(v >= prev, "{curve:?} not monotonic at {i}/10");
                prev = v;
            }
        }
        // Ease-out leads, ease-in trails, ease-in-out is slow at
        // both ends and linear is the diagonal.
        assert!(AnimationCurve::EaseOut.apply(0.25) > 0.25);
        assert!(AnimationCurve::EaseIn.apply(0.25) < 0.25);
        assert!(AnimationCurve::EaseInOut.apply(0.25) < 0.25);
        assert!(AnimationCurve::EaseInOut.apply(0.75) > 0.75);
        assert_eq!(AnimationCurve::Linear.apply(0.25), 0.25);
    }

    #[test]
    fn curve_parse_roundtrips_and_rejects_unknown() {
        for curve in [
            AnimationCurve::EaseOut,
            AnimationCurve::EaseIn,
            AnimationCurve::EaseInOut,
            AnimationCurve::Linear,
        ] {
            assert_eq!(AnimationCurve::parse(curve.name()), Some(curve));
        }
        assert_eq!(AnimationCurve::parse("bogus"), None);
        assert_eq!(AnimationCurve::parse(""), None);
    }

    #[test]
    fn kind_duration_factors_and_default_curves() {
        assert_eq!(AnimationKind::Open.duration_factor(), 1.0);
        assert_eq!(AnimationKind::Close.duration_factor(), 0.75);
        assert_eq!(AnimationKind::Minimize.duration_factor(), 1.25);
        assert_eq!(AnimationKind::Maximize.duration_factor(), 1.25);
        assert_eq!(AnimationKind::Open.default_curve(), AnimationCurve::EaseOut);
        assert_eq!(AnimationKind::Close.default_curve(), AnimationCurve::EaseIn);
        assert_eq!(
            AnimationKind::Minimize.default_curve(),
            AnimationCurve::EaseInOut
        );
        assert!(AnimationKind::Open.is_transform());
        assert!(AnimationKind::Close.is_transform());
        assert!(!AnimationKind::Maximize.is_transform());
        assert!(AnimationKind::Maximize.is_geometry());
        // Snap / move / resize / tile are geometry kinds at the
        // base duration on the ease-in-out default.
        for kind in [
            AnimationKind::Snap,
            AnimationKind::Unsnap,
            AnimationKind::Move,
            AnimationKind::Resize,
            AnimationKind::Tile,
        ] {
            assert!(kind.is_geometry(), "{kind:?}");
            assert_eq!(kind.duration_factor(), 1.0, "{kind:?}");
            assert_eq!(kind.default_curve(), AnimationCurve::EaseInOut, "{kind:?}");
        }
        assert_eq!(AnimationKind::Snap.name(), "snap");
        assert_eq!(AnimationKind::Tile.name(), "tile");
    }

    #[test]
    fn config_duration_scales_by_kind_factor() {
        let config = AnimationConfig::default();
        assert_eq!(
            config.duration_for(AnimationKind::Open),
            Duration::from_millis(200)
        );
        assert_eq!(
            config.duration_for(AnimationKind::Close),
            Duration::from_millis(150)
        );
        assert_eq!(
            config.duration_for(AnimationKind::Minimize),
            Duration::from_millis(250)
        );
        let long = AnimationConfig {
            duration_ms: 2000,
            ..AnimationConfig::default()
        };
        assert_eq!(
            long.duration_for(AnimationKind::Minimize),
            Duration::from_millis(2500)
        );
        assert_eq!(long.curve_for(AnimationKind::Open), AnimationCurve::EaseOut);
        let forced = AnimationConfig {
            curve: Some(AnimationCurve::Linear),
            ..AnimationConfig::default()
        };
        assert_eq!(
            forced.curve_for(AnimationKind::Open),
            AnimationCurve::Linear
        );
    }

    #[test]
    fn rect_lerp_midpoints() {
        let from = rect(0, 0, 640, 480);
        let to = rect(100, 100, 1280, 800);
        let mid = lerp_rect(from, to, 0.5);
        assert_eq!(mid, rect(50, 50, 960, 640));
        assert_eq!(lerp_rect(from, to, 0.0), from);
        assert_eq!(lerp_rect(from, to, 1.0), to);
    }

    #[test]
    fn animation_progress_completes_at_duration() {
        let mut anim = animation(AnimationKind::Open);
        anim.started = Instant::now() - Duration::from_millis(100);
        assert!(!anim.is_done(Instant::now()));
        assert!(anim.progress(Instant::now()) > 0.0);
        assert!(anim.progress(Instant::now()) < 1.0);
        anim.started = Instant::now() - Duration::from_millis(201);
        assert!(anim.is_done(Instant::now()));
        assert_eq!(anim.progress(Instant::now()), 1.0);
        // A zero duration completes at once.
        anim.duration = Duration::ZERO;
        assert!(anim.is_done(Instant::now()));
    }

    #[test]
    fn animation_start_cancels_the_previous_one() {
        let mut state = AnimationState::default();
        state.start(animation(AnimationKind::Open));
        assert!(state.is_animating(7));
        state.start(animation(AnimationKind::Close));
        assert_eq!(state.animations.len(), 1);
        assert_eq!(
            state.animations.get(&7).map(|anim| anim.kind),
            Some(AnimationKind::Close)
        );
        state.cancel(7);
        assert!(!state.is_animating(7));
        // Cancelling a window with no animation is a no-op.
        state.cancel(7);
    }

    #[test]
    fn frame_for_only_covers_transform_kinds() {
        let mut state = AnimationState::default();
        state.start(animation(AnimationKind::Maximize));
        assert!(state.frame_for(7, Instant::now()).is_none());
        let mut open = animation(AnimationKind::Open);
        open.from_alpha = 0.0;
        open.to_alpha = 1.0;
        open.from_scale = OPEN_START_SCALE;
        open.to_scale = 1.0;
        state.start(open);
        // Just started: the eased progress is ~0, so the frame is
        // nearly transparent at the open start scale.
        let frame = state.frame_for(7, Instant::now()).unwrap();
        assert!(frame.alpha < 0.1);
        assert!((frame.scale - OPEN_START_SCALE).abs() < 0.01);
    }
}
