// SPDX-License-Identifier: GPL-3.0-or-later
//! Pointer warp (Wave 2 gap fill).
//!
//! Until now the only warp in Genesis was internal: the
//! pointer-constraints unlock warp to the client's cursor hint.
//! Nothing could ask the compositor to move the pointer — not the
//! Shell (focus-follows-window, "bring the cursor to the dialog"),
//! not an accessibility tool, not a test. This module is that API,
//! over the bridge (`pointer-warp` / `pointer-state`, see
//! `runtime_bridge.rs`):
//!
//! * to a point: `{"op": "pointer-warp", "x": 640, "y": 400}`
//!   (global logical coordinates);
//! * to a window's centre: `{"op": "pointer-warp",
//!   "surface_id": 7}` or `"session": "runtime:123"`, or
//!   `"target": "focused-window"`;
//! * to an output's centre: `{"op": "pointer-warp",
//!   "output": "SEVYN-2"}` or `"target": "primary-output"`.
//!
//! Constraints, enforced before anything moves:
//!
//! * **Locked session refuses** (`"locked"`): a warp must never
//!   move the pointer on the lock screen — the lock surface owns
//!   the pointer while it is up.
//! * **An active pointer lock refuses** (`"pointer locked"`): a
//!   game holding the pointer keeps it; the warp does not fight
//!   the constraint. A *confined* constraint instead clamps the
//!   warp into its region, exactly as it clamps motion.
//! * **A grab refuses** (`"pointer grabbed"`): warping mid-drag or
//!   mid-menu-grab would tear the grab's geometry.
//! * The target is clamped to the union of the mapped outputs
//!   (the motion path's own clamp), and the reply reports where
//!   the pointer actually landed plus whether it was clamped, so
//!   a caller aiming off-screen learns the truth instead of
//!   assuming success.
//!
//! The move itself routes through the one pointer-motion router
//! (`input::pointer_warp_motion`) with a zero relative delta: hit
//! test, pointer focus, cursor shape and drag target all update as
//! if the pointer had arrived there, but no relative-motion event
//! is synthesized — a warp is not device movement, and a client
//! reading relative deltas (a game) must not see a phantom flick.
//! Warping counts as input activity for the idle/DPMS clock, like
//! any motion through the router.

use serde::Serialize;
use smithay::utils::{Logical, Point, Rectangle};

use crate::marker;
use crate::server::GenesisState;

/// Where the pointer is / landed, as the bridge reports it.
/// `requested_*` is the aim point before clamping; `clamped` says
/// the landing differs from the aim (output union or a confined
/// constraint's region). For `pointer-state`, requested equals the
/// current position and `clamped` is false.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PointerJson {
    pub x: f64,
    pub y: f64,
    pub requested_x: f64,
    pub requested_y: f64,
    pub clamped: bool,
    /// What was aimed at: `"point"`, `"window"`, `"focused-window"`,
    /// `"output"`, `"primary-output"`, or `"current"`.
    pub target: String,
}

/// The centre of a logical rect, as a float point (a window with
/// an odd size centres on the half pixel — the pointer is float).
pub fn rect_center(rect: Rectangle<i32, Logical>) -> Point<f64, Logical> {
    Point::from((
        rect.loc.x as f64 + rect.size.w as f64 / 2.0,
        rect.loc.y as f64 + rect.size.h as f64 / 2.0,
    ))
}

impl GenesisState {
    /// The current pointer position, for bridge `pointer-state`.
    pub fn pointer_state_json(&self) -> PointerJson {
        PointerJson {
            x: self.pointer_location.x,
            y: self.pointer_location.y,
            requested_x: self.pointer_location.x,
            requested_y: self.pointer_location.y,
            clamped: false,
            target: "current".to_string(),
        }
    }

    /// A mapped window's centre in global logical coordinates.
    /// `"unknown window"` when the id is not registered,
    /// `"window not mapped"` when it is not in the space
    /// (minimized / on no output) — warping to where a hidden
    /// window would be helps nobody.
    pub fn window_center_point(
        &self,
        surface_id: u64,
    ) -> Result<Point<f64, Logical>, &'static str> {
        let Some(record) = self.registry.get(surface_id) else {
            return Err("unknown window");
        };
        let Some(location) = self.space.element_location(&record.window) else {
            return Err("window not mapped");
        };
        Ok(rect_center(Rectangle::new(
            location,
            record.window.geometry().size,
        )))
    }

    /// An output's centre by name, or the primary's when `name` is
    /// `None`. `"unknown output"` for a name no mapped output has.
    pub fn output_center(&self, name: Option<&str>) -> Result<Point<f64, Logical>, &'static str> {
        let output = match name {
            None => self.output.clone(),
            Some(name) => self
                .outputs
                .iter()
                .find(|output| output.name() == name)
                .cloned()
                .ok_or("unknown output")?,
        };
        let geo = self
            .space
            .output_geometry(&output)
            .ok_or("unknown output")?;
        Ok(rect_center(geo))
    }

    /// Warp the pointer to `requested`, honouring the module
    /// constraints. On success the reply carries the actual
    /// landing point; on refusal nothing has moved.
    pub fn warp_pointer(
        &mut self,
        requested: Point<f64, Logical>,
        target: &str,
    ) -> Result<PointerJson, &'static str> {
        if !requested.x.is_finite() || !requested.y.is_finite() {
            return Err("malformed request");
        }
        if self.is_locked() {
            return Err("locked");
        }
        if self.pointer.is_grabbed() {
            return Err("pointer grabbed");
        }
        // An active locked constraint owns the pointer; a confined
        // one clamps in the motion router below, so only the lock
        // refuses here.
        let locked = self
            .pointer
            .current_focus()
            .as_ref()
            .and_then(|surface| {
                crate::pointer_constraints::active_constraint(surface, &self.pointer)
            })
            .is_some_and(|constraint| constraint.locked);
        if locked {
            return Err("pointer locked");
        }
        crate::input::pointer_warp_motion(self, requested);
        let landed = self.pointer_location;
        let clamped = landed != requested;
        marker!(
            "POINTER WARP target={target} x={} y={} requested_x={} requested_y={} clamped={clamped}",
            landed.x as i32,
            landed.y as i32,
            requested.x as i32,
            requested.y as i32
        );
        Ok(PointerJson {
            x: landed.x,
            y: landed.y,
            requested_x: requested.x,
            requested_y: requested.y,
            clamped,
            target: target.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Size;

    #[test]
    fn rect_center_is_the_middle() {
        let rect = Rectangle::new(Point::from((100, 50)), Size::from((640, 480)));
        assert_eq!(rect_center(rect), Point::from((420.0, 290.0)));
        // Odd sizes centre on the half pixel; negative origins
        // (an output left of the primary) work the same.
        let rect = Rectangle::new(Point::from((-1920, 0)), Size::from((1919, 1079)));
        assert_eq!(rect_center(rect), Point::from((-960.5, 539.5)));
    }
}
