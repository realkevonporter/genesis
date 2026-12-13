//! HDR / color management (Phase C, C17).
//!
//! * `dispatch2` — the vendored `Dispatch2` / `GlobalDispatch2` bridge (the
//!   losnoco/smithay fork's `src/wayland/dispatch2.rs`), so the ported color
//!   modules keep the fork's impls verbatim on Smithay 0.7.0.
//! * `management` — the wp-color-management-v1 protocol (ported from the fork).
//! * `representation` — the wp-color-representation-v1 protocol (ported from
//!   the fork; the fork's generated bindings replaced by wayland-protocols).
//! * `drm_color` — the DRM connector color types (ported from the fork).
//! * `edid` — fresh EDID parsing (base block + CTA-861 HDR metadata block).
//! * `icc` — fresh ICC matrix/TRC profile parsing for `create_icc_creator`.
//! * `pipeline` — fresh: the transform decision, the EOTF math, the GLSL
//!   shader, the `ColorElement` wrapper, and the DRM connector color state.

pub mod delegates;
pub mod dispatch2;
pub mod drm_color;
pub mod edid;
pub mod icc;
pub mod management;
pub mod pipeline;
pub mod representation;
