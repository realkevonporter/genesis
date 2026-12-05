// SPDX-License-Identifier: GPL-3.0-or-later
//! The outputs (P1: one per claimed connector; mirror puts them all at
//! (0, 0), extend will place them side by side).
//!
//! The nested compositor's output is the winit window it runs in. The
//! output is advertised to clients as `wl_output` (plus `xdg-output`,
//! via [`OutputManagerState::new_with_xdg_output`]) so clients can learn
//! the size they are rendering into. The standalone backend (Stage 3)
//! uses [`create_output_with`]: the same one output, but at the panel's
//! native mode with a fractional scale and a static rotation set at
//! startup. Additional outputs (HDMI, P1) use it too, with their own
//! name (`SEVYN-2`, …) and logical location.

use smithay::{
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::wayland_server::DisplayHandle,
    utils::{Logical, Physical, Point, Size, Transform},
};

use crate::server::GenesisState;

/// Create the single output and advertise it as a `wl_output` global.
pub fn create_output(dh: &DisplayHandle, size: Size<i32, Logical>) -> Output {
    create_output_with(
        dh,
        OutputSpec {
            physical_size: Size::from((size.w, size.h)),
            scale: 1.0,
            transform: Transform::Normal,
            physical_mm: None,
            refresh: 60000,
            model: "Genesis nested output",
            name: "SEVYN-1",
            location: Point::from((0, 0)),
        },
    )
}

/// What a new wl output needs: its name, geometry, and logical
/// position. Bundled so `create_output_with` stays under clippy's
/// argument limit (and so callers pass one coherent description).
///
/// * `physical_size` — the mode size in physical pixels (the native mode).
/// * `scale` — fractional output scale (C3: 1.0 is no scaling;
///   whole values stay the integer Smithay variant — see
///   `display::scale_for_output`).
/// * `transform` — static output rotation (Stage 3: set at startup).
/// * `physical_mm` — the panel's physical size in millimetres, when the
///   connector reports one; `None` falls back to the ~96 dpi estimate.
/// * `refresh` — the mode's refresh rate in millihertz.
/// * `model` — the model string advertised to clients.
/// * `name` — the output name advertised to clients (`SEVYN-1` for the
///   primary, `SEVYN-2`, … for additional outputs).
/// * `location` — the output's logical position in the space (P1 mirror:
///   (0, 0) for every output; P3 extend will place them side by side).
pub struct OutputSpec<'a> {
    pub physical_size: Size<i32, Physical>,
    pub scale: f64,
    pub transform: Transform,
    pub physical_mm: Option<(u32, u32)>,
    pub refresh: i32,
    pub model: &'a str,
    pub name: &'a str,
    pub location: Point<i32, Logical>,
}

/// Create an output with an explicit physical mode size, fractional
/// scale, and static transform — the standalone backend's output. The
/// logical size clients see is the physical mode size, transformed by
/// `transform`, divided by `scale` (derived by the output itself from
/// the mode, scale, and transform — it is not passed in).
pub fn create_output_with(dh: &DisplayHandle, spec: OutputSpec<'_>) -> Output {
    let mm = spec.physical_mm.unwrap_or((
        (spec.physical_size.w * 254 / 960).max(1) as u32,
        (spec.physical_size.h * 254 / 960).max(1) as u32,
    ));
    let physical = PhysicalProperties {
        size: Size::from((mm.0 as i32, mm.1 as i32)),
        subpixel: Subpixel::Unknown,
        make: "SevynOS".to_string(),
        model: spec.model.to_string(),
    };
    let output = Output::new(spec.name.to_string(), physical);
    let mode = Mode {
        size: spec.physical_size,
        refresh: spec.refresh,
    };
    output.change_current_state(
        Some(mode),
        Some(spec.transform),
        Some(crate::display::scale_for_output(spec.scale)),
        Some(spec.location),
    );
    output.create_global::<GenesisState>(dh);
    output
}
