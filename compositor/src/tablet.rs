// SPDX-License-Identifier: GPL-3.0-or-later
//! Tablet support (Phase C13): `zwp_tablet_manager_v2` + tablet input
//! routing (pen/eraser, pressure, tilt).
//!
//! The split with Smithay (see DESIGN.md): Smithay owns the protocol
//! objects (`TabletManagerState`, `TabletSeatHandle`, `TabletHandle`,
//! `TabletToolHandle`) and the event framing (pending axis values
//! flushed with the next motion + frame, proximity transitions inside
//! `motion`). Genesis owns the policy: advertising the global,
//! registering tablets on device add/remove, routing the four libinput
//! tablet event kinds (proximity / axis / tip / button) through the
//! same `hit_test` the pointer and touch use, and the `tablet-state`
//! bridge op.
//!
//! Two rules shape this module:
//!
//! * **No pointer leak.** Nothing here touches pointer state: the
//!   tool position never moves the pointer, and no pointer event is
//!   synthesized from a tip. The pen's position is visible to the
//!   *client* (the app draws its own pen/brush feedback from the
//!   motion events). The compositor cursor does not follow the pen.
//! * **The state machine is the routing source of truth.** `TabletState`
//!   mirrors per tool what the Smithay tool handle tracks
//!   protocol-side (in proximity, tip down, last position / pressure /
//!   tilt). Every mutation goes through the routing functions in
//!   `input.rs`, so the two can never disagree observably — and the
//!   state machine itself is unit-tested here without a Wayland
//!   display, which matters because the nested backend cannot deliver
//!   tablet input at all (see DESIGN.md).

use std::collections::HashMap;

use serde::Serialize;
use smithay::{
    backend::input::{TabletToolDescriptor, TabletToolType},
    input::pointer::CursorImageStatus,
    utils::{Logical, Point},
    wayland::tablet_manager::{TabletDescriptor, TabletHandle, TabletToolHandle},
};

/// "pen" / "eraser" / ... for markers and the `tablet-state` reply.
/// The `Totem` and `Unknown` tool types map to their protocol names;
/// anything Smithay adds later falls back to `"pen"` in the marker,
/// never to a panic.
pub fn tool_type_label(tool_type: TabletToolType) -> &'static str {
    match tool_type {
        TabletToolType::Pen => "pen",
        TabletToolType::Eraser => "eraser",
        TabletToolType::Brush => "brush",
        TabletToolType::Pencil => "pencil",
        TabletToolType::Airbrush => "airbrush",
        TabletToolType::Mouse => "mouse",
        TabletToolType::Lens => "lens",
        TabletToolType::Totem => "totem",
        TabletToolType::Unknown => "unknown",
    }
}

/// The changed axes of one tablet-tool axis event: only the axes
/// libinput reports as changed are `Some` (Smithay queues them on
/// the tool handle and sends them with the next motion + frame).
/// Grouped so `tablet_axis` stays under clippy's argument limit.
#[derive(Debug, Default, Clone, Copy)]
pub struct TabletAxes {
    /// Changed pressure, normalized [0, 1].
    pub pressure: Option<f64>,
    /// Changed tilt, (x, y) degrees off the tablet's z axis.
    pub tilt: Option<(f64, f64)>,
    /// Changed distance from the tablet surface, normalized [0, 1].
    pub distance: Option<f64>,
    /// Changed z rotation, degrees clockwise from neutral.
    pub rotation: Option<f64>,
    /// Changed slider position, normalized [-1, 1].
    pub slider: Option<f64>,
    /// Changed wheel, (degrees, discrete clicks).
    pub wheel: Option<(f64, i32)>,
}

/// Per-tool routing state: Genesis's copy of what the Smithay tool
/// handle tracks protocol-side. `in_proximity` is about the tool and
/// the tablet (the pen is near the surface), not about any client
/// surface — a tool over empty space is still in proximity, its focus
/// is just `None` (Smithay's `motion` with no focus proximity-outs
/// the client side, while this flag stays true until a real
/// proximity-out event arrives).
#[derive(Debug, Clone)]
pub struct ToolRouting {
    /// Whether the tool is currently in proximity of its tablet.
    pub in_proximity: bool,
    /// Whether the tip is currently down (contact with the surface).
    pub tip_down: bool,
    /// The tablet this tool was last seen on.
    pub tablet: TabletDescriptor,
    /// Last routed tool position, logical compositor space.
    pub last_pos: Point<f64, Logical>,
    /// Last routed pressure, normalized [0, 1].
    pub last_pressure: f64,
    /// Last routed tilt, (x, y) degrees off the tablet's z axis.
    pub last_tilt: (f64, f64),
}

/// One tool's status, for the `tablet-state` bridge reply.
#[derive(Debug, Serialize)]
pub struct TabletToolStatusJson {
    /// The tool type (`"pen"`, `"eraser"`, ...).
    #[serde(rename = "type")]
    pub tool_type: String,
    /// Whether the tool is currently in proximity.
    pub in_proximity: bool,
    /// Whether the tip is currently down.
    pub tip_down: bool,
    /// Last routed pressure, normalized [0, 1].
    pub pressure: f64,
    /// Last routed tilt, x degrees off the tablet's z axis.
    pub tilt_x: f64,
    /// Last routed tilt, y degrees off the tablet's z axis.
    pub tilt_y: f64,
}

/// One tablet's status, for the `tablet-state` bridge reply.
#[derive(Debug, Serialize)]
pub struct TabletStatusJson {
    /// The tablet device name (from libinput).
    pub name: String,
    /// The tools last seen on this tablet (possibly empty).
    pub tools: Vec<TabletToolStatusJson>,
}

/// The tablet state: registered tablets + tools (Smithay handles),
/// the tool cursor images a client set via `set_cursor` (recorded,
/// not rendered in v1 — see DESIGN.md), and the per-tool routing
/// state the markers, the `tablet-state` reply, and the unit tests
/// read.
#[derive(Debug, Default)]
pub struct TabletState {
    /// Tablets by descriptor (mirrors the seat's tablet seat).
    pub tablets: HashMap<TabletDescriptor, TabletHandle>,
    /// Tools by descriptor (mirrors the seat's tablet seat).
    pub tools: HashMap<TabletToolDescriptor, TabletToolHandle>,
    /// The cursor image a client set for a tool via `set_cursor`
    /// (`tablet_tool_image`). Recorded only — v1 does not render it.
    pub tool_images: HashMap<TabletToolDescriptor, CursorImageStatus>,
    /// Per-tool routing state.
    pub active: HashMap<TabletToolDescriptor, ToolRouting>,
}

impl TabletState {
    /// Register a tablet (idempotent: re-registering the same
    /// descriptor keeps the existing handle).
    pub fn register_tablet(&mut self, desc: TabletDescriptor, handle: TabletHandle) {
        self.tablets.entry(desc).or_insert(handle);
    }

    /// Unregister a tablet. Every tool last seen on it is dropped
    /// too (dropping a Smithay tool handle sends `removed` to its
    /// clients); the tablet handle itself has no protocol removal
    /// event, so it simply stops being announced to new seats.
    /// Returns `true` when the tablet was registered.
    pub fn unregister_tablet(&mut self, desc: &TabletDescriptor) -> bool {
        let removed = self.tablets.remove(desc).is_some();
        if removed {
            // Drop the routing entries of tools last seen on this
            // tablet; every registered tool has a routing entry
            // (`register_tool` creates one), so dropping the tools
            // whose routing is gone drops exactly this tablet's
            // tools — a tool that moved to another tablet (its
            // routing entry names the other tablet) survives.
            self.active.retain(|_, routing| &routing.tablet != desc);
            self.tools.retain(|tool, _| self.active.contains_key(tool));
            self.tool_images
                .retain(|tool, _| self.active.contains_key(tool));
        }
        removed
    }

    /// Register a tool (idempotent) and create its routing entry
    /// (not in proximity, tip up, no position yet).
    pub fn register_tool(
        &mut self,
        desc: TabletToolDescriptor,
        tablet: TabletDescriptor,
        handle: TabletToolHandle,
    ) {
        self.tools.entry(desc.clone()).or_insert(handle);
        self.active.entry(desc).or_insert(ToolRouting {
            in_proximity: false,
            tip_down: false,
            tablet,
            last_pos: Point::from((0.0, 0.0)),
            last_pressure: 0.0,
            last_tilt: (0.0, 0.0),
        });
    }

    /// Record a proximity-in: the tool is near its tablet, at this
    /// position. Creates the routing entry when the tool was never
    /// registered (a proximity event for an unregistered tool is
    /// still a proximity event — the caller registers the handle
    /// first; this only touches the routing copy).
    pub fn note_proximity_in(
        &mut self,
        desc: &TabletToolDescriptor,
        tablet: &TabletDescriptor,
        pos: Point<f64, Logical>,
    ) {
        let entry = self.active.entry(desc.clone()).or_insert(ToolRouting {
            in_proximity: false,
            tip_down: false,
            tablet: tablet.clone(),
            last_pos: pos,
            last_pressure: 0.0,
            last_tilt: (0.0, 0.0),
        });
        entry.in_proximity = true;
        entry.tablet = tablet.clone();
        entry.last_pos = pos;
    }

    /// Record a proximity-out: the tool left the tablet. The tip
    /// cannot stay down across it (Smithay sends `up` before
    /// `proximity_out` when the tip was down).
    pub fn note_proximity_out(&mut self, desc: &TabletToolDescriptor) {
        if let Some(entry) = self.active.get_mut(desc) {
            entry.in_proximity = false;
            entry.tip_down = false;
        }
    }

    /// Record a tip-down. Returns `false` when the tool is not in
    /// proximity — the caller drops the event instead of inventing
    /// a focus (Smithay's `tip_down` is likewise a no-op without
    /// a focus).
    pub fn note_tip_down(&mut self, desc: &TabletToolDescriptor) -> bool {
        match self.active.get_mut(desc) {
            Some(entry) if entry.in_proximity => {
                entry.tip_down = true;
                true
            }
            _ => false,
        }
    }

    /// Record a tip-up (a no-op when the tool was never down).
    pub fn note_tip_up(&mut self, desc: &TabletToolDescriptor) {
        if let Some(entry) = self.active.get_mut(desc) {
            entry.tip_down = false;
        }
    }

    /// Record axis values. Only while in proximity: an axis event
    /// for a tool that never came into proximity carries no
    /// position to attach to, so it is dropped, not stored.
    pub fn note_axis(
        &mut self,
        desc: &TabletToolDescriptor,
        pressure: Option<f64>,
        tilt: Option<(f64, f64)>,
    ) {
        if let Some(entry) = self.active.get_mut(desc) {
            if !entry.in_proximity {
                return;
            }
            if let Some(pressure) = pressure {
                entry.last_pressure = pressure;
            }
            if let Some(tilt) = tilt {
                entry.last_tilt = tilt;
            }
        }
    }

    /// Record the cursor image a client set for a tool via
    /// `set_cursor`. Recorded only — v1 does not render it (see
    /// DESIGN.md).
    pub fn note_tool_image(&mut self, desc: &TabletToolDescriptor, image: CursorImageStatus) {
        self.tool_images.insert(desc.clone(), image);
    }

    /// The `tablet-state` reply: one entry per registered tablet,
    /// each with the tools last seen on it.
    pub fn status_json(&self) -> Vec<TabletStatusJson> {
        let mut tablets: Vec<TabletStatusJson> = self
            .tablets
            .keys()
            .map(|tablet| TabletStatusJson {
                name: tablet.name.clone(),
                tools: Vec::new(),
            })
            .collect();
        tablets.sort_by(|a, b| a.name.cmp(&b.name));
        for (desc, routing) in &self.active {
            let tool = TabletToolStatusJson {
                tool_type: tool_type_label(desc.tool_type).to_string(),
                in_proximity: routing.in_proximity,
                tip_down: routing.tip_down,
                pressure: routing.last_pressure,
                tilt_x: routing.last_tilt.0,
                tilt_y: routing.last_tilt.1,
            };
            if let Some(tablet) = tablets
                .iter_mut()
                .find(|tablet| tablet.name == routing.tablet.name)
            {
                tablet.tools.push(tool);
            }
        }
        for tablet in &mut tablets {
            tablet.tools.sort_by(|a, b| a.tool_type.cmp(&b.tool_type));
        }
        tablets
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::input::TabletToolCapabilities;

    fn pen() -> TabletToolDescriptor {
        TabletToolDescriptor {
            tool_type: TabletToolType::Pen,
            hardware_serial: 0x1234,
            hardware_id_wacom: 0x802,
            capabilities: TabletToolCapabilities::PRESSURE | TabletToolCapabilities::TILT,
        }
    }

    fn eraser() -> TabletToolDescriptor {
        TabletToolDescriptor {
            tool_type: TabletToolType::Eraser,
            hardware_serial: 0x5678,
            hardware_id_wacom: 0x80a,
            capabilities: TabletToolCapabilities::PRESSURE | TabletToolCapabilities::TILT,
        }
    }

    fn tablet_a() -> TabletDescriptor {
        TabletDescriptor {
            name: "Wacom Intuos S".to_string(),
            usb_id: Some((0x56a, 0x37a)),
            syspath: None,
        }
    }

    fn tablet_b() -> TabletDescriptor {
        TabletDescriptor {
            name: "Wacom One".to_string(),
            usb_id: Some((0x56a, 0x3a6)),
            syspath: None,
        }
    }

    #[test]
    fn tool_type_labels_cover_every_variant() {
        assert_eq!(tool_type_label(TabletToolType::Pen), "pen");
        assert_eq!(tool_type_label(TabletToolType::Eraser), "eraser");
        assert_eq!(tool_type_label(TabletToolType::Brush), "brush");
        assert_eq!(tool_type_label(TabletToolType::Pencil), "pencil");
        assert_eq!(tool_type_label(TabletToolType::Airbrush), "airbrush");
        assert_eq!(tool_type_label(TabletToolType::Mouse), "mouse");
        assert_eq!(tool_type_label(TabletToolType::Lens), "lens");
        assert_eq!(tool_type_label(TabletToolType::Totem), "totem");
        assert_eq!(tool_type_label(TabletToolType::Unknown), "unknown");
    }

    #[test]
    fn proximity_in_then_out_clears_tip() {
        let mut state = TabletState::default();
        let desc = pen();
        let tablet = tablet_a();
        // Tip-down before any proximity is refused.
        assert!(!state.note_tip_down(&desc));
        state.note_proximity_in(&desc, &tablet, Point::from((100.0, 200.0)));
        let routing = state.active.get(&desc).unwrap();
        assert!(routing.in_proximity);
        assert!(!routing.tip_down);
        assert_eq!(
            (routing.last_pos.x as i32, routing.last_pos.y as i32),
            (100, 200)
        );
        assert!(state.note_tip_down(&desc));
        assert!(state.active.get(&desc).unwrap().tip_down);
        // Proximity-out clears both flags (Smithay sends `up` first).
        state.note_proximity_out(&desc);
        let routing = state.active.get(&desc).unwrap();
        assert!(!routing.in_proximity);
        assert!(!routing.tip_down);
    }

    #[test]
    fn tip_up_is_a_noop_when_never_down() {
        let mut state = TabletState::default();
        let desc = pen();
        state.note_proximity_in(&desc, &tablet_a(), Point::from((0.0, 0.0)));
        state.note_tip_up(&desc);
        assert!(!state.active.get(&desc).unwrap().tip_down);
    }

    #[test]
    fn axis_stored_only_while_in_proximity() {
        let mut state = TabletState::default();
        let desc = pen();
        // No proximity yet: the values are dropped, not stored.
        state.note_axis(&desc, Some(0.8), Some((10.0, -5.0)));
        assert!(state.active.get(&desc).is_none());
        state.note_proximity_in(&desc, &tablet_a(), Point::from((10.0, 10.0)));
        state.note_axis(&desc, Some(0.5), None);
        let routing = state.active.get(&desc).unwrap();
        assert_eq!(routing.last_pressure, 0.5);
        assert_eq!(routing.last_tilt, (0.0, 0.0));
        state.note_axis(&desc, None, Some((-12.0, 4.0)));
        let routing = state.active.get(&desc).unwrap();
        assert_eq!(routing.last_pressure, 0.5);
        assert_eq!(routing.last_tilt, (-12.0, 4.0));
        // Out of proximity: further axis values are dropped.
        state.note_proximity_out(&desc);
        state.note_axis(&desc, Some(0.9), Some((0.0, 0.0)));
        let routing = state.active.get(&desc).unwrap();
        assert_eq!(routing.last_pressure, 0.5);
        assert_eq!(routing.last_tilt, (-12.0, 4.0));
    }

    #[test]
    fn two_tools_are_independent() {
        let mut state = TabletState::default();
        let pen_desc = pen();
        let eraser_desc = eraser();
        let tablet = tablet_a();
        state.note_proximity_in(&pen_desc, &tablet, Point::from((100.0, 100.0)));
        state.note_proximity_in(&eraser_desc, &tablet, Point::from((200.0, 200.0)));
        assert!(state.note_tip_down(&pen_desc));
        // The eraser is in proximity but its tip is up; the pen's
        // tip-down does not touch it.
        assert!(!state.active.get(&eraser_desc).unwrap().tip_down);
        assert!(state.active.get(&pen_desc).unwrap().tip_down);
        // The eraser leaving proximity does not touch the pen.
        state.note_proximity_out(&eraser_desc);
        assert!(state.active.get(&pen_desc).unwrap().in_proximity);
        assert!(state.active.get(&pen_desc).unwrap().tip_down);
        assert!(!state.active.get(&eraser_desc).unwrap().in_proximity);
    }

    #[test]
    fn unregister_tablet_drops_its_tools() {
        let mut state = TabletState::default();
        let pen_desc = pen();
        let eraser_desc = eraser();
        let a = tablet_a();
        let b = tablet_b();
        state.register_tablet(a.clone(), TabletHandle::default());
        state.register_tablet(b.clone(), TabletHandle::default());
        state.register_tool(pen_desc.clone(), a.clone(), TabletToolHandle::default());
        state.register_tool(eraser_desc.clone(), b.clone(), TabletToolHandle::default());
        assert!(state.unregister_tablet(&a));
        assert!(!state.tablets.contains_key(&a));
        assert!(state.tablets.contains_key(&b));
        assert!(!state.tools.contains_key(&pen_desc));
        assert!(!state.active.contains_key(&pen_desc));
        assert!(state.tools.contains_key(&eraser_desc));
        assert!(state.active.contains_key(&eraser_desc));
        // Re-removing is a no-op that reports false.
        assert!(!state.unregister_tablet(&a));
    }

    #[test]
    fn status_json_groups_tools_by_tablet() {
        let mut state = TabletState::default();
        let a = tablet_a();
        let b = tablet_b();
        state.register_tablet(b.clone(), TabletHandle::default());
        state.register_tablet(a.clone(), TabletHandle::default());
        let pen_desc = pen();
        let eraser_desc = eraser();
        state.register_tool(pen_desc.clone(), a.clone(), TabletToolHandle::default());
        state.register_tool(eraser_desc.clone(), a.clone(), TabletToolHandle::default());
        state.note_proximity_in(&pen_desc, &a, Point::from((50.0, 60.0)));
        state.note_tip_down(&pen_desc);
        state.note_axis(&pen_desc, Some(0.75), Some((5.0, -3.0)));
        let json = serde_json::to_string(&state.status_json()).unwrap();
        // Tablets sort by name; tools sort by type.
        assert!(json.contains(r#""name":"Wacom Intuos S""#));
        assert!(json.contains(r#""name":"Wacom One""#));
        assert!(
            json.find(r#""name":"Wacom Intuos S""#).unwrap()
                < json.find(r#""name":"Wacom One""#).unwrap()
        );
        assert!(json.contains(r#""type":"pen""#));
        assert!(json.contains(r#""type":"eraser""#));
        assert!(json.contains(r#""in_proximity":true"#));
        assert!(json.contains(r#""tip_down":true"#));
        assert!(json.contains(r#""pressure":0.75"#));
        assert!(json.contains(r#""tilt_x":5.0"#));
        assert!(json.contains(r#""tilt_y":-3.0"#));
    }
}
