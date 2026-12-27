//! The compositor-side color pipeline (C17).
//!
//! Fresh code written for Genesis — this is the piece that turns the
//! wp-color-management-v1 image descriptions (`management.rs`) into pixels on the
//! screen and HDR signalling on the wire:
//!
//! * **Transform decision** ([`decide_transform`]): for one surface on one output,
//!   compare the surface's committed image description with the output's target
//!   (its primaries + EOTF + peak, from the EDID via [`OutputColorState`]) and
//!   decide whether the surface needs a shader conversion, a tone map, or nothing.
//! * **EOTF math**: PQ (ST 2084), HLG (BT.2100) and sRGB transfer functions, in
//!   absolute cd/m² linear light, plus the 3×3 primaries-conversion matrix.
//! * **GLSL** ([`COLOR_FRAG`]): the stock Smithay `texture.frag` plus a
//!   decode → 3×3 matrix → tone-map → encode conversion, parameterized by
//!   uniforms. [`rounded_color_frag`] injects the same conversion into the
//!   rounded-corner shader, so an HDR toplevel keeps both its corners and
//!   its tone mapping (the two shaders cannot compose at draw time: the
//!   rounded element passes its program explicitly, which wins over any
//!   frame override).
//! * **The element** ([`ColorElement`]): a GLES-only wrapper around a surface
//!   element, following the `RoundedCornersElement` pattern — it draws the
//!   texture with the color program instead of the default one, and
//!   deliberately does not delegate `underlying_storage`, so a DRM-plane
//!   fast path can never bypass the shader.
//! * **DRM signalling** ([`apply_connector_color_state`]): the `Colorspace`,
//!   `HDR_OUTPUT_METADATA` and `max bpc` connector properties, set with the
//!   `drm` crate following the DPMS pattern in `drm.rs`.
//!
//! Tone mapping is the BT.2390 EETF (Hermite-spline knee in the PQ
//! domain, applied to the max channel so hue is preserved), driven by
//! the source peak (mastering / max-CLL) and the output peak.
//!
//! What this does NOT do (documented limits): solid-color
//! (single-pixel) buffers (no texture to convert — the plain draw is already
//! correct); the Pixman fallback (GLES-only, like rounding); 10-bit
//! framebuffers. ICC-profiled content is handled in `icc.rs` /
//! `management.rs`; VRR and overlay-plane direct scanout live in
//! `drm.rs`.

use smithay::{
    backend::renderer::{
        element::{
            surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
            Element, Id, Kind, RenderElement,
        },
        gles::{
            GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType,
            UniformValue,
        },
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    reexports::{
        drm::control::{connector, property, Device as ControlDevice},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Buffer, Physical, Point, Rectangle, Scale, Transform},
    wayland::compositor::with_states,
};

use crate::color::{
    drm_color::{Colorspace, ConnectorColorState, HdrOutputMetadata},
    edid::{Edid, HdrSinkCaps},
    management::{get_surface_description, Chromaticities, ImageDescription},
    representation::{get_color_representation, AlphaMode},
};
use crate::{diag, marker, server::GenesisState};

// ---------------------------------------------------------------------------
// EOTF math (absolute linear light, cd/m²)
// ---------------------------------------------------------------------------

/// PQ (SMPTE ST 2084) constants, per BT.2100.
// The EOTF math below is the reference implementation for the GLSL in
// `COLOR_GLSL_SNIPPET` (the shader does the runtime conversion; these
// fns are the test oracle, verified against the known PQ/sRGB/HLG
// values in the tests). `dead_code` is allowed, not removed: deleting
// the reference would leave the shader's math unverifiable in Rust.
#[allow(dead_code)]
pub const PQ_M1: f64 = 0.1593017578125;
#[allow(dead_code)]
pub const PQ_M2: f64 = 78.84375;
#[allow(dead_code)]
pub const PQ_C1: f64 = 0.8359375;
#[allow(dead_code)]
pub const PQ_C2: f64 = 18.8515625;
#[allow(dead_code)]
pub const PQ_C3: f64 = 18.6875;
/// The PQ container's peak: code 1.0 is 10,000 cd/m².
pub const PQ_PEAK_CD_M2: f32 = 10_000.0;
/// The SDR reference white: sRGB code 1.0 is 100 cd/m².
pub const SDR_PEAK_CD_M2: f32 = 100.0;
/// The HLG display peak assumed by the v1 HLG EOTF (BT.2100, Lw = 1000).
pub const HLG_PEAK_CD_M2: f32 = 1000.0;

/// PQ EOTF: a PQ code value (0..1) to normalized linear light (0..1, 1 = 10,000 cd/m²).
#[allow(dead_code)]
pub fn pq_eotf(v: f32) -> f32 {
    let v = v as f64;
    let vp = v.powf(1.0 / PQ_M2);
    let y = ((vp - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * vp)).powf(1.0 / PQ_M1);
    y as f32
}

/// Inverse PQ EOTF: normalized linear light (0..1) to a PQ code value (0..1).
#[allow(dead_code)]
pub fn pq_inv_eotf(y: f32) -> f32 {
    let y = y as f64;
    let ym = y.powf(PQ_M1);
    let v = ((PQ_C1 + PQ_C2 * ym) / (1.0 + PQ_C3 * ym)).powf(PQ_M2);
    v as f32
}

/// sRGB EOTF: an sRGB code value (0..1) to relative linear light (0..1, 1 = 100 cd/m²).
#[allow(dead_code)]
pub fn srgb_eotf(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Inverse sRGB EOTF: relative linear light (0..1) to an sRGB code value (0..1).
#[allow(dead_code)]
pub fn srgb_inv_eotf(y: f32) -> f32 {
    if y <= 0.0031308 {
        y * 12.92
    } else {
        1.055 * y.powf(1.0 / 2.4) - 0.055
    }
}

/// HLG OETF (BT.2100): scene linear light (0..1, relative) to the HLG signal (0..1).
#[allow(dead_code)]
pub fn hlg_oetf(y: f32) -> f32 {
    const A: f32 = 0.17883277;
    const B: f32 = 0.28466892;
    const C: f32 = 0.5599107;
    if y <= 1.0 / 12.0 {
        (3.0 * y).sqrt()
    } else {
        A * (12.0 * y - B).ln() + C
    }
}

/// Inverse HLG OETF: the HLG signal (0..1) to scene linear light (0..1, relative).
#[allow(dead_code)]
pub fn hlg_inv_oetf(v: f32) -> f32 {
    const A: f32 = 0.17883277;
    const B: f32 = 0.28466892;
    const C: f32 = 0.5599107;
    if v <= 0.5 {
        v * v / 3.0
    } else {
        (((v - C) / A).exp() + B) / 12.0
    }
}

/// HLG EOTF (BT.2100): an HLG signal (0..1) to display linear light in cd/m²,
/// for a display peak of `peak_cd_m2` (default 1000). The system gamma is
/// `1.2 + 0.42 * log10(Lw / 1000)`.
#[allow(dead_code)]
pub fn hlg_eotf(v: f32, peak_cd_m2: f32) -> f32 {
    let gamma = 1.2 + 0.42 * (peak_cd_m2 / 1000.0).log10();
    peak_cd_m2 * hlg_inv_oetf(v).powf(gamma)
}

/// Inverse HLG EOTF: display linear light in cd/m² to the HLG signal (0..1).
#[allow(dead_code)]
pub fn hlg_inv_eotf(y_cd_m2: f32, peak_cd_m2: f32) -> f32 {
    let gamma = 1.2 + 0.42 * (peak_cd_m2 / 1000.0).log10();
    hlg_oetf((y_cd_m2 / peak_cd_m2).powf(1.0 / gamma))
}

/// BT.2390 EETF: map a luminance in cd/m² from a source mastered at
/// `src_peak_cd_m2` to a display peaking at `dst_peak_cd_m2`.
///
/// The Hermite-spline knee is computed in the PQ domain (BT.2390
/// §5.4): below the knee start `KS = 1.5·PQ(dst) − 0.5·PQ(src)` the
/// signal passes through unchanged (so diffuse white and shadows are
/// untouched), above it a cubic Hermite spline rolls the source peak
/// exactly onto the display peak with matching end slopes. Black
/// offset is zero (the mastering/display black levels are not
/// tracked). Identity when the source peak fits the display.
#[allow(dead_code)]
pub fn bt2390_eetf(l_cd_m2: f32, src_peak_cd_m2: f32, dst_peak_cd_m2: f32) -> f32 {
    if src_peak_cd_m2 <= dst_peak_cd_m2 || l_cd_m2 <= 0.0 {
        return l_cd_m2;
    }
    let src_pq = pq_inv_eotf(src_peak_cd_m2 / PQ_PEAK_CD_M2);
    let dst_pq = pq_inv_eotf(dst_peak_cd_m2 / PQ_PEAK_CD_M2);
    let ks = 1.5 * dst_pq - 0.5 * src_pq;
    let x = pq_inv_eotf((l_cd_m2 / PQ_PEAK_CD_M2).min(1.0));
    if x <= ks {
        return l_cd_m2;
    }
    let t = ((x - ks) / (src_pq - ks)).clamp(0.0, 1.0);
    // Cubic Hermite basis with end slopes m0 = 1 (identity below the
    // knee) and m1 = 0 (flat at the display peak), in normalized
    // knee coordinates, then rescaled to the PQ range [KS, PQ(dst)].
    let t2 = t * t;
    let t3 = t2 * t;
    let h = (2.0 * t3 - 3.0 * t2 + 1.0) * 0.0
        + (t3 - 2.0 * t2 + t) * ((src_pq - ks) / (dst_pq - ks))
        + (-2.0 * t3 + 3.0 * t2) * 1.0;
    let y_pq = ks + h * (dst_pq - ks);
    pq_eotf(y_pq) * PQ_PEAK_CD_M2
}

// ---------------------------------------------------------------------------
// Primaries matrices
// ---------------------------------------------------------------------------

/// The RGB→XYZ matrix for a set of primaries + white point, in row-major
/// order (m[row][col], rows X/Y/Z, columns R/G/B). Computed the standard way:
/// solve for the per-primary scale factors that reproduce the white point,
/// then scale the primaries' columns.
pub fn primaries_to_xyz_matrix(chrom: &Chromaticities) -> [[f32; 3]; 3] {
    let (rx, ry) = (chrom.red.0 as f64 / 1e6, chrom.red.1 as f64 / 1e6);
    let (gx, gy) = (chrom.green.0 as f64 / 1e6, chrom.green.1 as f64 / 1e6);
    let (bx, by) = (chrom.blue.0 as f64 / 1e6, chrom.blue.1 as f64 / 1e6);
    let (wx, wy) = (chrom.white.0 as f64 / 1e6, chrom.white.1 as f64 / 1e6);
    // P maps (R,G,B) gains to XYZ; W is the white point in XYZ (Y = 1).
    let p = [
        [rx, gx, bx],
        [ry, gy, by],
        [1.0 - rx - ry, 1.0 - gx - gy, 1.0 - bx - by],
    ];
    let w = [wx / wy, 1.0, (1.0 - wx - wy) / wy];
    let s = solve_3x3(p, w);
    let mut m = [[0.0f64; 3]; 3];
    for row in 0..3 {
        for col in 0..3 {
            m[row][col] = p[row][col] * s[col];
        }
    }
    let mut out = [[0.0f32; 3]; 3];
    for row in 0..3 {
        for col in 0..3 {
            out[row][col] = m[row][col] as f32;
        }
    }
    out
}

/// Solve a 3×3 linear system by Cramer's rule (the primaries matrix is always
/// well-conditioned for real primaries).
fn solve_3x3(a: [[f64; 3]; 3], b: [f64; 3]) -> [f64; 3] {
    let det = a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
        - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
        + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0]);
    let det_x = b[0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
        - a[0][1] * (b[1] * a[2][2] - a[1][2] * b[2])
        + a[0][2] * (b[1] * a[2][1] - a[1][1] * b[2]);
    let det_y = a[0][0] * (b[1] * a[2][2] - a[1][2] * b[2])
        - b[0] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
        + a[0][2] * (a[1][0] * b[2] - b[1] * a[2][0]);
    let det_z = a[0][0] * (a[1][1] * b[2] - b[1] * a[2][1])
        - a[0][1] * (a[1][0] * b[2] - b[1] * a[2][0])
        + b[0] * (a[1][0] * a[2][1] - a[1][1] * a[2][0]);
    [det_x / det, det_y / det, det_z / det]
}

/// Invert a 3×3 matrix (row-major) by the adjugate.
fn invert_3x3(m: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let (a, b, c) = (m[0][0], m[0][1], m[0][2]);
    let (d, e, f) = (m[1][0], m[1][1], m[1][2]);
    let (g, h, i) = (m[2][0], m[2][1], m[2][2]);
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    let inv_det = 1.0 / det;
    [
        [
            (e * i - f * h) * inv_det,
            (c * h - b * i) * inv_det,
            (b * f - c * e) * inv_det,
        ],
        [
            (f * g - d * i) * inv_det,
            (a * i - c * g) * inv_det,
            (c * d - a * f) * inv_det,
        ],
        [
            (d * h - e * g) * inv_det,
            (b * g - a * h) * inv_det,
            (a * e - b * d) * inv_det,
        ],
    ]
}

/// Multiply two 3×3 matrices (row-major).
fn multiply_3x3(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0f32; 3]; 3];
    for row in 0..3 {
        for col in 0..3 {
            out[row][col] = a[row][0] * b[0][col] + a[row][1] * b[1][col] + a[row][2] * b[2][col];
        }
    }
    out
}

/// The linear-RGB conversion matrix from `src` primaries to `dst` primaries,
/// in row-major order: `dst_linear = M * src_linear`.
pub fn conversion_matrix(src: &Chromaticities, dst: &Chromaticities) -> [[f32; 3]; 3] {
    let src_xyz = primaries_to_xyz_matrix(src);
    let dst_xyz = primaries_to_xyz_matrix(dst);
    multiply_3x3(invert_3x3(dst_xyz), src_xyz)
}

/// Flatten a row-major 3×3 matrix to column-major order, as a GLSL `mat3`
/// uniform expects (the array is [col0, col1, col2], each 3 elements).
pub fn matrix_to_column_major(m: [[f32; 3]; 3]) -> [f32; 9] {
    [
        m[0][0], m[1][0], m[2][0], m[0][1], m[1][1], m[2][1], m[0][2], m[1][2], m[2][2],
    ]
}

// ---------------------------------------------------------------------------
// The transform decision
// ---------------------------------------------------------------------------

/// The EOTF codes the color shader understands (`u_src_eotf` / `u_dst_eotf`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum EotfCode {
    /// sRGB (or any gamma ~2.2 curve — v1 treats BT.1886 / gamma 2.2 / 2.8 as sRGB).
    Srgb = 0,
    /// Linear light (extended-linear / Windows-scRGB stimulus).
    Linear = 1,
    /// PQ / SMPTE ST 2084.
    Pq = 2,
    /// HLG / BT.2100.
    Hlg = 3,
}

impl EotfCode {
    /// Map a protocol transfer function to the shader's EOTF code, or `None`
    /// when v1 cannot convert it (log / xvYCC / ST 428 and friends pass through
    /// unconverted — the compositor cannot invent their decoding).
    pub fn from_transfer_function(tf: crate::color::management::TransferFunction) -> Option<Self> {
        use crate::color::management::TransferFunction as Tf;
        match tf {
            Tf::Srgb
            | Tf::ExtSrgb
            | Tf::Bt1886
            | Tf::Gamma22
            | Tf::Gamma28
            | Tf::St240
            | Tf::CompoundPower24 => Some(EotfCode::Srgb),
            Tf::ExtLinear => Some(EotfCode::Linear),
            Tf::St2084Pq => Some(EotfCode::Pq),
            Tf::Hlg => Some(EotfCode::Hlg),
            // Log100 / Log316 / Xvycc / St428, and any future TF the
            // generated enum gains (`TransferFunction` is #[non_exhaustive]):
            // no v1 conversion, so the surface passes through unconverted.
            _ => None,
        }
    }
}

/// Re-evaluate HDR signalling for every output (C17): an output is
/// HDR-signalled while any toplevel has an HDR image description and the
/// display is HDR-capable (its EDID reported HDR caps); otherwise SDR.
/// Called from the render paths (DRM + nested) once per round, so a
/// description change, a map/unmap, or a destroy is all picked up on
/// the next frame — the protocol path alone (`image_description_changed`)
/// would miss a window that is destroyed while HDR. v1 is global: any
/// HDR toplevel signals HDR on every HDR-capable output (in extend this
/// over-signals a secondary whose scene has no HDR content — harmless,
/// SDR content converts into PQ there). The connector state follows via
/// `drm.rs::apply_pending_color_states`.
pub fn reevaluate_hdr_signalling(state: &mut GenesisState) {
    use crate::color::management::ColorManagementHandler;
    let any_hdr = state.registry.records().iter().any(|record| {
        let (desc, _) = get_surface_description(record.wl_surface());
        desc.map(|desc| desc.is_hdr()).unwrap_or(false)
    });
    // Collect the outputs whose signalling flips first (dropping the
    // borrows) — the notification below takes `&mut state`.
    let mut flipped: Vec<smithay::output::Output> = Vec::new();
    for output in &state.outputs {
        let Some(color) = state.color_states.get_mut(&output.name()) else {
            continue;
        };
        let want = any_hdr && color.hdr_capable();
        if color.hdr_signalled != want {
            color.set_hdr_signalled(want);
            flipped.push(output.clone());
        }
    }
    for output in &flipped {
        // The output's signalled description changed (sRGB ↔
        // PQ/BT.2020): tell every bound output object, and every
        // surface's feedback that its preferred description moved.
        // The surfaces are collected first — `records()` borrows the
        // registry, and the notification borrows the state mutably.
        let desc = state.description_for_output(output);
        let surfaces: Vec<_> = state
            .registry
            .records()
            .iter()
            .map(|record| record.wl_surface().clone())
            .collect();
        for surface in &surfaces {
            state
                .color_management_state
                .preferred_changed(surface, desc);
        }
        state
            .color_management_state
            .output_description_changed(output);
        state.needs_redraw = true;
    }
}

/// The color state of one output — the target every surface on it is converted to.
#[derive(Debug, Clone)]
pub struct OutputColorState {
    /// The output's primaries (from its EDID, else BT.709/sRGB).
    pub primaries: Chromaticities,
    /// The EOTF the output is currently signalled with (PQ when HDR is signalled).
    pub eotf: EotfCode,
    /// The output's peak luminance in cd/m² (100 for SDR, the EDID value for HDR).
    pub peak_luminance: u16,
    /// Whether the output is currently signalled as HDR (PQ/BT.2020 on the wire).
    pub hdr_signalled: bool,
    /// The sink's HDR capability from its EDID, if it advertised one.
    pub hdr_caps: Option<HdrSinkCaps>,
}

impl Default for OutputColorState {
    fn default() -> Self {
        Self {
            primaries: Chromaticities::from_named(crate::color::management::Primaries::Srgb),
            eotf: EotfCode::Srgb,
            peak_luminance: SDR_PEAK_CD_M2 as u16,
            hdr_signalled: false,
            hdr_caps: None,
        }
    }
}

impl OutputColorState {
    /// Whether this output can actually take an HDR signal: its
    /// EDID advertised PQ or HLG with Type-1 static metadata.
    /// Caps that parse but advertise only SDR EOTFs do not count —
    /// signalling HDR at such a sink, or reporting it HDR-capable
    /// to a game deciding its tonemap target, would be a lie.
    pub fn hdr_capable(&self) -> bool {
        self.hdr_caps
            .map(|caps| caps.hdr_capable())
            .unwrap_or(false)
    }

    /// Build from a parsed EDID: primaries from the base block, the HDR caps
    /// from the CTA-861 extension. The output starts in SDR mode; HDR is
    /// signalled later (see `signal_hdr_for`) once HDR content is present.
    pub fn from_edid(edid: &Edid) -> Self {
        let to_1e6 = |v: f32| (v * 1e6).round() as i32;
        let primaries = Chromaticities {
            red: (to_1e6(edid.primaries[0].0), to_1e6(edid.primaries[0].1)),
            green: (to_1e6(edid.primaries[1].0), to_1e6(edid.primaries[1].1)),
            blue: (to_1e6(edid.primaries[2].0), to_1e6(edid.primaries[2].1)),
            white: (to_1e6(edid.white_point.0), to_1e6(edid.white_point.1)),
        };
        Self {
            primaries,
            hdr_caps: edid.hdr,
            ..Self::default()
        }
    }

    /// Set the HDR signalling for this output: PQ/BT.2020 at the
    /// display's peak (from its HDR caps, 1000 cd/m² when the EDID
    /// states no preference) while signalled, sRGB at 100 cd/m²
    /// otherwise. The connector state follows from these fields (see
    /// `connector_state`), and the DRM render path re-applies it (see
    /// `drm.rs::apply_pending_color_states`).
    pub fn set_hdr_signalled(&mut self, want: bool) {
        if want == self.hdr_signalled {
            return;
        }
        self.hdr_signalled = want;
        if want {
            self.eotf = EotfCode::Pq;
            self.primaries =
                Chromaticities::from_named(crate::color::management::Primaries::Bt2020);
            self.peak_luminance = self
                .hdr_caps
                .map(|caps| caps.default_metadata().max_display_mastering_luminance)
                .unwrap_or(1000);
        } else {
            self.eotf = EotfCode::Srgb;
            self.primaries = Chromaticities::from_named(crate::color::management::Primaries::Srgb);
            self.peak_luminance = SDR_PEAK_CD_M2 as u16;
        }
    }

    /// The connector color state to signal for the current mode: BT.2020 + PQ
    /// metadata when HDR is signalled, the default otherwise.
    pub fn connector_state(&self) -> ConnectorColorState {
        if self.hdr_signalled {
            let meta = self
                .hdr_caps
                .map(|caps| caps.default_metadata())
                .unwrap_or_else(|| {
                    HdrOutputMetadata::pq_bt2020(self.peak_luminance, 0, self.peak_luminance, 0)
                });
            ConnectorColorState {
                colorspace: Colorspace::Bt2020Rgb,
                hdr_metadata: Some(meta),
                max_bpc: Some(10),
            }
        } else {
            ConnectorColorState::default()
        }
    }
}

/// A decided color transform for one surface on one output: the shader program
/// kind plus the uniform values. `None` from [`decide_transform`] means the
/// surface needs no conversion (identity).
#[derive(Debug, Clone)]
pub struct ColorTransform {
    /// The 3×3 linear-RGB primaries matrix (column-major, for the `u_matrix` uniform).
    pub matrix: [f32; 9],
    /// The source transfer function.
    pub src_eotf: EotfCode,
    /// The target transfer function.
    pub dst_eotf: EotfCode,
    /// The tone-mapping target peak in cd/m² (0 = no tone mapping).
    pub tone_peak: f32,
    /// The source (mastering) peak in cd/m² for the BT.2390 EETF
    /// (0 = no tone mapping).
    pub src_peak: f32,
    /// Whether the buffer is premultiplied alpha (un-premultiply before decode).
    pub premultiplied: bool,
}

impl ColorTransform {
    /// The `Uniform`s for this transform, in the order `COLOR_FRAG` declares them.
    pub fn uniforms(&self) -> Vec<Uniform<'static>> {
        vec![
            Uniform::new(
                "u_matrix",
                UniformValue::Matrix3x3 {
                    matrices: vec![self.matrix],
                    transpose: false,
                },
            ),
            Uniform::new("u_src_eotf", UniformValue::_1i(self.src_eotf as i32)),
            Uniform::new("u_dst_eotf", UniformValue::_1i(self.dst_eotf as i32)),
            Uniform::new("u_tone_peak", UniformValue::_1f(self.tone_peak)),
            Uniform::new("u_src_peak", UniformValue::_1f(self.src_peak)),
            Uniform::new(
                "u_premultiplied",
                UniformValue::_1i(i32::from(self.premultiplied)),
            ),
        ]
    }
}

/// Decide the transform for one surface on one output, or `None` when the
/// surface needs no conversion.
///
/// Rules (v1):
/// * No committed image description → the surface is sRGB by the protocol's
///   default → identity on an SDR output; on an HDR-signalled output it is
///   mapped into the PQ container (sRGB → PQ, BT.709 → BT.2020) so SDR and
///   HDR content can share the wire.
/// * Windows-scRGB / Windows-BT.2100 → pass through unmapped (the protocol
///   exempts display-referred content from tone mapping).
/// * Source TF or primaries the shader cannot convert → pass through
///   unconverted (the compositor must not invent a decoding).
/// * Source and target identical (same TF, same primaries) → identity.
/// * The tone map engages only when the source's peak exceeds the target's:
///   the source peak is the description's max luminance (luminances /
///   mastering / max_cll, else the PQ container's 10,000); the target peak
///   is the output's peak.
pub fn decide_transform(
    desc: Option<&ImageDescription>,
    repr: &crate::color::representation::ColorRepresentation,
    output: &OutputColorState,
) -> Option<ColorTransform> {
    let premultiplied = !matches!(repr.alpha_mode, AlphaMode::Straight);
    let Some(desc) = desc else {
        // No description: sRGB content. Identity on SDR; map into the PQ
        // container on an HDR-signalled output.
        if !output.hdr_signalled {
            return None;
        }
        return Some(ColorTransform {
            matrix: matrix_to_column_major(conversion_matrix(
                &Chromaticities::from_named(crate::color::management::Primaries::Srgb),
                &output.primaries,
            )),
            src_eotf: EotfCode::Srgb,
            dst_eotf: EotfCode::Pq,
            tone_peak: 0.0,
            src_peak: 0.0,
            premultiplied,
        });
    };
    if desc.windows_scrgb || desc.windows_bt2100 {
        return None;
    }
    let src_eotf = EotfCode::from_transfer_function(desc.transfer)?;
    let src_primaries = desc
        .primaries
        .values
        .or_else(|| desc.primaries.named.map(Chromaticities::from_named))
        .unwrap_or_else(|| Chromaticities::from_named(crate::color::management::Primaries::Srgb));
    let dst_eotf = output.eotf;
    if src_eotf == dst_eotf && src_primaries == output.primaries {
        return None;
    }
    // The source peak: the description's max luminance when it gives one,
    // else the container peak (PQ: 10,000; HLG: 1000; sRGB/linear: 100).
    let src_peak = desc
        .luminances
        .map(|(_, max, _)| max)
        .or(desc.mastering_luminance.map(|(_, max)| max))
        .or(desc.max_cll)
        .unwrap_or(match src_eotf {
            EotfCode::Pq => PQ_PEAK_CD_M2 as u32,
            EotfCode::Hlg => HLG_PEAK_CD_M2 as u32,
            _ => SDR_PEAK_CD_M2 as u32,
        }) as f32;
    let (tone_peak, src_peak) = if src_peak > output.peak_luminance as f32 {
        (output.peak_luminance as f32, src_peak)
    } else {
        (0.0, 0.0)
    };
    Some(ColorTransform {
        matrix: matrix_to_column_major(conversion_matrix(&src_primaries, &output.primaries)),
        src_eotf,
        dst_eotf,
        tone_peak,
        src_peak,
        premultiplied,
    })
}

/// The transform for one surface on one output, read from the surface's
/// committed state. Returns `None` when the surface needs no conversion.
pub fn transform_for_surface(
    surface: &WlSurface,
    output: &OutputColorState,
) -> Option<ColorTransform> {
    let (desc, _intent) = get_surface_description(surface);
    let repr = get_color_representation(surface);
    decide_transform(desc.as_ref(), &repr, output)
}

// ---------------------------------------------------------------------------
// GLSL
// ---------------------------------------------------------------------------

/// The shared color-conversion snippet: the `u_*` uniforms plus the EOTF
/// decode/encode functions and `color_convert`. Inserted into a host
/// fragment shader (the stock texture shader, or the rounded-corner shader)
/// after the `varying vec2 v_coords;` line; the host then calls
/// `color = color_convert(color);` at the point where the fetched color
/// should be converted.
///
/// Linear light is absolute cd/m² throughout: PQ decodes to 0..10,000,
/// HLG to 0..1000 (Lw = 1000), sRGB/linear to 0..100. The matrix is a
/// linear-RGB primaries conversion. The tone map is the BT.2390 EETF
/// from `u_src_peak` to `u_tone_peak` (0 = off), applied as a scale on
/// the max channel so hue is preserved — the GLSL mirror of
/// [`bt2390_eetf`]. Out-of-gamut negative linear values clamp
/// to black (a desaturating gamut map is a follow-up).
pub const COLOR_GLSL_SNIPPET: &str = r#"
uniform mat3 u_matrix;
uniform int u_src_eotf;
uniform int u_dst_eotf;
uniform float u_tone_peak;
uniform float u_src_peak;
uniform int u_premultiplied;

float pq_eotf_f(float v) {
    float vp = pow(v, 1.0 / 78.84375);
    return pow(max(vp - 0.8359375, 0.0) / (18.8515625 - 18.6875 * vp), 1.0 / 0.1593017578125);
}

float pq_inv_eotf_f(float y) {
    float ym = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * ym) / (1.0 + 18.6875 * ym), 78.84375);
}

float srgb_eotf_f(float v) {
    return v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4);
}

float srgb_inv_eotf_f(float y) {
    return y <= 0.0031308 ? y * 12.92 : 1.055 * pow(y, 1.0 / 2.4) - 0.055;
}

float hlg_inv_oetf_f(float v) {
    return v <= 0.5 ? v * v / 3.0 : (exp((v - 0.55991073) / 0.17883277) + 0.28466892) / 12.0;
}

float hlg_oetf_f(float y) {
    return y <= 1.0 / 12.0 ? sqrt(3.0 * y) : 0.17883277 * log(12.0 * y - 0.28466892) + 0.55991073;
}

float hlg_eotf_f(float v) {
    return 1000.0 * pow(hlg_inv_oetf_f(v), 1.2);
}

float hlg_inv_eotf_f(float y_cd) {
    return hlg_oetf_f(pow(y_cd / 1000.0, 1.0 / 1.2));
}

vec3 decode_eotf(vec3 c, int eotf) {
    if (eotf == 2) return vec3(pq_eotf_f(c.r), pq_eotf_f(c.g), pq_eotf_f(c.b)) * 10000.0;
    if (eotf == 3) return vec3(hlg_eotf_f(c.r), hlg_eotf_f(c.g), hlg_eotf_f(c.b));
    if (eotf == 1) return c * 100.0;
    return vec3(srgb_eotf_f(c.r), srgb_eotf_f(c.g), srgb_eotf_f(c.b)) * 100.0;
}

vec3 encode_eotf(vec3 c, int eotf) {
    if (eotf == 2) return vec3(pq_inv_eotf_f(c.r / 10000.0), pq_inv_eotf_f(c.g / 10000.0), pq_inv_eotf_f(c.b / 10000.0));
    if (eotf == 3) return vec3(hlg_inv_eotf_f(c.r), hlg_inv_eotf_f(c.g), hlg_inv_eotf_f(c.b));
    if (eotf == 1) return c / 100.0;
    return vec3(srgb_inv_eotf_f(c.r / 100.0), srgb_inv_eotf_f(c.g / 100.0), srgb_inv_eotf_f(c.b / 100.0));
}

vec4 color_convert(vec4 c) {
    vec3 rgb = c.rgb;
    float a = c.a;
    if (u_premultiplied == 1 && a > 0.0) rgb /= a;
    vec3 linear = decode_eotf(rgb, u_src_eotf);
    linear = u_matrix * linear;
    linear = max(linear, 0.0);
    if (u_tone_peak > 0.0 && u_src_peak > u_tone_peak) {
        float m = max(max(linear.r, linear.g), linear.b);
        if (m > 0.0) {
            float src_pq = pq_inv_eotf_f(u_src_peak / 10000.0);
            float dst_pq = pq_inv_eotf_f(u_tone_peak / 10000.0);
            float ks = 1.5 * dst_pq - 0.5 * src_pq;
            float x = pq_inv_eotf_f(min(m, 10000.0) / 10000.0);
            if (x > ks) {
                float t = clamp((x - ks) / (src_pq - ks), 0.0, 1.0);
                float t2 = t * t;
                float t3 = t2 * t;
                float h = (t3 - 2.0 * t2 + t) * ((src_pq - ks) / (dst_pq - ks))
                    + (-2.0 * t3 + 3.0 * t2);
                float y = pq_eotf_f(ks + h * (dst_pq - ks)) * 10000.0;
                linear *= y / m;
            }
        }
    }
    rgb = encode_eotf(linear, u_dst_eotf);
    if (u_premultiplied == 1 && a > 0.0) rgb *= a;
    return vec4(rgb, a);
}
"#;

/// The stock Smithay `texture.frag` (verbatim), into which [`color_frag`]
/// injects the conversion snippet and call. The `//_DEFINES_` marker line
/// MUST stay: Smithay substitutes `#define EXTERNAL` / `NO_ALPHA` /
/// `DEBUG_FLAGS` there when it compiles each program variant.
pub const COLOR_FRAG_BASE: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision mediump float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

void main() {
    vec4 color = texture2D(tex, v_coords);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

/// The color fragment shader: the stock texture shader plus the conversion
/// snippet and a `color_convert` call before `gl_FragColor`.
pub fn color_frag() -> String {
    let with_snippet = COLOR_FRAG_BASE.replacen(
        "varying vec2 v_coords;",
        &format!("varying vec2 v_coords;\n{COLOR_GLSL_SNIPPET}"),
        1,
    );
    with_snippet.replacen(
        "    gl_FragColor = color;",
        "    color = color_convert(color);\n\n    gl_FragColor = color;",
        1,
    )
}

/// The rounded-corner shader with the color conversion injected: the snippet
/// after `varying vec2 v_coords;` and the `color_convert` call before the
/// corner fade (the fade multiplies the whole premultiplied colour, and the
/// conversion un-premultiplies by alpha — converting after the fade would
/// over-brighten the corners).
/// Returns `None` when the rounded shader's markers have drifted, so the
/// caller can fall back to the plain rounded program instead of compiling a
/// shader that silently skips the conversion.
pub fn rounded_color_frag() -> Option<String> {
    let rounded = crate::rounded::ROUNDED_FRAG;
    if !rounded.contains("varying vec2 v_coords;")
        || !rounded.contains("    color *= 1.0 - smoothstep(-0.5, 0.5, d);")
    {
        return None;
    }
    let with_snippet = rounded.replacen(
        "varying vec2 v_coords;",
        &format!("varying vec2 v_coords;\n{COLOR_GLSL_SNIPPET}"),
        1,
    );
    Some(with_snippet.replacen(
        "    color *= 1.0 - smoothstep(-0.5, 0.5, d);",
        "    color = color_convert(color);\n    color *= 1.0 - smoothstep(-0.5, 0.5, d);",
        1,
    ))
}

/// The additional uniforms the color programs declare, in declaration order.
pub fn color_uniform_names() -> [UniformName<'static>; 6] {
    [
        UniformName::new("u_matrix", UniformType::Matrix3x3),
        UniformName::new("u_src_eotf", UniformType::_1i),
        UniformName::new("u_dst_eotf", UniformType::_1i),
        UniformName::new("u_tone_peak", UniformType::_1f),
        UniformName::new("u_src_peak", UniformType::_1f),
        UniformName::new("u_premultiplied", UniformType::_1i),
    ]
}

// ---------------------------------------------------------------------------
// The element
// ---------------------------------------------------------------------------

/// A surface element drawn with the color-conversion shader. GLES-only, like
/// `RoundedCornersElement`: the Pixman fallback never constructs one.
///
/// The conversion is src-independent (unlike the rounded-corner fade, which
/// needs the full buffer), so there is no full-buffer guard: a cropped src
/// is converted exactly like a full one.
pub struct ColorElement {
    inner: WaylandSurfaceRenderElement<GlesRenderer>,
    program: GlesTexProgram,
    uniforms: Vec<Uniform<'static>>,
}

impl ColorElement {
    /// Wrap a surface element with a decided transform and a compiled color
    /// program. Returns `None` when the element has no texture (solid color:
    /// nothing to convert — the plain draw is already correct).
    pub fn from_surface_element(
        inner: WaylandSurfaceRenderElement<GlesRenderer>,
        transform: &ColorTransform,
        program: GlesTexProgram,
    ) -> Option<Self> {
        let WaylandSurfaceTexture::Texture(_) = inner.texture() else {
            return None;
        };
        Some(Self {
            uniforms: transform.uniforms(),
            program,
            inner,
        })
    }
}

impl Element for ColorElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        // The conversion preserves alpha, so the inner element's opaque
        // regions stay valid (unlike rounding, which makes the corners
        // transparent).
        self.inner.opaque_regions(_scale)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for ColorElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        let WaylandSurfaceTexture::Texture(texture) = self.inner.texture() else {
            return self.inner.draw(frame, src, dst, damage, opaque_regions);
        };
        frame.render_texture_from_to(
            texture,
            src,
            dst,
            damage,
            opaque_regions,
            self.inner.transform(),
            self.inner.alpha(),
            Some(&self.program),
            &self.uniforms,
        )
    }

    // Deliberately NOT delegated: a DRM-plane fast path would bypass the
    // shader, so the color element always goes through the GPU composition
    // path (the default `None`) — the same reason as `RoundedCornersElement`.
}

/// Build a color element for one surface, or `None` when the surface has no
/// buffer yet, is a solid color, or needs no conversion on this output.
/// `location` / `alpha` / `kind` come from the space element being replaced,
/// so placement is exactly the space's (the rounded swap's pattern).
pub fn color_element_for(
    renderer: &mut GlesRenderer,
    program: &GlesTexProgram,
    surface: &WlSurface,
    output: &OutputColorState,
    location: Point<i32, Physical>,
    alpha: f32,
    kind: Kind,
) -> Option<ColorElement> {
    let transform = transform_for_surface(surface, output)?;
    let inner = with_states(surface, |states| {
        WaylandSurfaceRenderElement::from_surface(
            renderer,
            surface,
            states,
            location.to_f64(),
            alpha,
            kind,
        )
    });
    match inner {
        Ok(Some(element)) => {
            ColorElement::from_surface_element(element, &transform, program.clone())
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Program compilation + caching
// ---------------------------------------------------------------------------

/// Compile the color program on this renderer, or `None` on failure (the
/// caller renders unconverted and remembers the failure so it never retries
/// every frame). A compiled program is a GL object in its renderer's context:
/// it must be compiled once per renderer and is not valid on any other
/// renderer — P2 (mirror) compiles one per DRM device, because a secondary
/// device has its own renderer (see `drm.rs`).
pub fn compile_color_program(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    match renderer.compile_custom_texture_shader(color_frag(), &color_uniform_names()) {
        Ok(program) => Some(program),
        Err(err) => {
            diag!("color program failed to compile ({err:?}); HDR content stays unconverted");
            None
        }
    }
}

/// Compile the rounded+color program on this renderer, or `None` on failure
/// (or when the rounded shader's markers drifted — see `rounded_color_frag`).
/// The program must declare every uniform the shader uses: the six color
/// uniforms AND the rounded shader's `u_size` / `u_radius` — the combined
/// shader declares both sets, and a draw that sets an undeclared uniform
/// fails with `UnknownUniform` (the capture path surfaces that as a failed
/// capture; the presented path swallows it per element).
pub fn compile_rounded_color_program(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    let Some(frag) = rounded_color_frag() else {
        diag!("rounded+color program skipped: the rounded shader's markers drifted");
        return None;
    };
    let uniforms = [
        UniformName::new("u_matrix", UniformType::Matrix3x3),
        UniformName::new("u_src_eotf", UniformType::_1i),
        UniformName::new("u_dst_eotf", UniformType::_1i),
        UniformName::new("u_tone_peak", UniformType::_1f),
        UniformName::new("u_src_peak", UniformType::_1f),
        UniformName::new("u_premultiplied", UniformType::_1i),
        UniformName::new("u_size", UniformType::_2f),
        UniformName::new("u_radius", UniformType::_1f),
    ];
    match renderer.compile_custom_texture_shader(frag, &uniforms) {
        Ok(program) => Some(program),
        Err(err) => {
            diag!(
                "rounded+color program failed to compile ({err:?}); HDR windows stay unconverted"
            );
            None
        }
    }
}

/// Compile the color programs once (lazily, on the first frame — the renderer
/// does not exist at `GenesisState::new`) and store them on the state. On
/// failure log once and remember it: the compositor keeps rendering
/// unconverted and never retries every frame.
pub fn ensure_color_programs(state: &mut GenesisState, renderer: &mut GlesRenderer) {
    if state.color_program.is_none() && !state.color_program_failed {
        match compile_color_program(renderer) {
            Some(program) => {
                state.color_program = Some(program);
                marker!("COLOR PROGRAM compiled");
            }
            None => {
                state.color_program_failed = true;
            }
        }
    }
    if state.rounded_color_program.is_none() && !state.rounded_color_program_failed {
        match compile_rounded_color_program(renderer) {
            Some(program) => {
                state.rounded_color_program = Some(program);
                marker!("COLOR ROUNDED PROGRAM compiled");
            }
            None => {
                state.rounded_color_program_failed = true;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// DRM connector color state
// ---------------------------------------------------------------------------

/// What a connector can do, queried once at claim time from its property set.
/// Every field is `None` when the property does not exist — the compositor
/// then leaves that aspect alone instead of failing the output.
#[derive(Debug, Clone, Default)]
pub struct ConnectorColorCaps {
    /// The `Colorspace` property's enum (name → value), when the property exists.
    pub colorspace_values: Option<Vec<(String, u64)>>,
    /// The `HDR_OUTPUT_METADATA` property's handle, when the property exists.
    pub hdr_metadata: Option<property::Handle>,
    /// The `max bpc` property's (min, max) range, when the property exists.
    pub max_bpc_range: Option<(u64, u64)>,
    /// The display's parsed EDID, when the connector exposes an EDID
    /// blob and it parses — the HDR capability source (see `edid.rs`).
    pub edid: Option<crate::color::edid::Edid>,
    /// Whether the connector advertises `vrr_capable` (adaptive
    /// sync). The CRTC side (`VRR_ENABLED`) is queried in `drm.rs`;
    /// both must hold before VRR is ever enabled.
    pub vrr_capable: bool,
}

/// Query a connector's color capabilities from its property set, following the
/// DPMS pattern in `drm.rs::set_dpms` (read the properties, resolve by name).
pub fn query_connector_color_caps(
    device: &impl ControlDevice,
    connector: connector::Handle,
) -> ConnectorColorCaps {
    let mut caps = ConnectorColorCaps::default();
    let Ok(properties) = device.get_properties(connector) else {
        return caps;
    };
    let Ok(map) = properties.as_hashmap(device) else {
        return caps;
    };
    if let Some(info) = map.get("Colorspace") {
        if let property::ValueType::Enum(values) = info.value_type() {
            let (raw_values, names) = values.values();
            caps.colorspace_values = Some(
                names
                    .iter()
                    .zip(raw_values.iter())
                    .map(|(name, value)| (name.name().to_string_lossy().into_owned(), *value))
                    .collect(),
            );
        }
    }
    if let Some(info) = map.get("HDR_OUTPUT_METADATA") {
        caps.hdr_metadata = Some(info.handle());
    }
    if map.contains_key("vrr_capable") {
        // The property's current value rides the parallel value set
        // (same pattern as the EDID blob id below).
        let handle = map["vrr_capable"].handle();
        let (handles, values) = properties.as_props_and_values();
        if let Some(pos) = handles.iter().position(|h| *h == handle) {
            caps.vrr_capable = values[pos] != 0;
        }
    }
    if let Some(info) = map.get("max bpc") {
        if let property::ValueType::UnsignedRange(min, max) = info.value_type() {
            caps.max_bpc_range = Some((min, max));
        }
    }
    // The EDID property's value is the blob id (a raw u64). The
    // `Info` has no value accessor — the value set carries the
    // (handle, value) pairs in parallel, so find the EDID handle's
    // position and read its value there. A missing/unparseable EDID
    // is not an error — the output stays SDR (see
    // `OutputColorState::from_edid`).
    if let Some(info) = map.get("EDID") {
        let handle = info.handle();
        let (handles, values) = properties.as_props_and_values();
        if let Some(pos) = handles.iter().position(|h| *h == handle) {
            let blob_id = values[pos];
            if blob_id != 0 {
                if let Ok(bytes) = device.get_property_blob(blob_id) {
                    if let Ok(edid) = crate::color::edid::parse_edid(&bytes) {
                        caps.edid = Some(edid);
                    }
                }
            }
        }
    }
    caps
}

/// Apply a connector color state with the `drm` crate, following the DPMS
/// pattern (`get_properties` → resolve by name → `set_property`).
///
/// * `Colorspace` is resolved by the kernel name (`Colorspace::kernel_name`)
///   and skipped when the connector has no such property or no such value.
/// * `HDR_OUTPUT_METADATA` is set to a fresh blob holding the Type-1 metadata
///   (see `drm_color::ffi::HdrOutputMetadata`); passing `None` clears the
///   property (value 0). Returns the new blob's id, so the caller can destroy
///   the previous blob after the set succeeds; `None` when no blob was made.
/// * `max bpc` is set to 10 when HDR is signalled and the range allows it,
///   and left alone otherwise.
///
/// Set at output claim (before the first modeset) and, on a later change,
/// alongside a mode re-apply: some drivers (notably nvidia) treat a
/// `Colorspace` change as a full modeset and misbehave when it is committed
/// on its own.
pub fn apply_connector_color_state(
    device: &impl ControlDevice,
    connector: connector::Handle,
    caps: &ConnectorColorCaps,
    state: &ConnectorColorState,
) -> Result<Option<u64>, String> {
    let Ok(properties) = device.get_properties(connector) else {
        return Ok(None);
    };
    let map = properties
        .as_hashmap(device)
        .map_err(|err| format!("COLOR: cannot resolve connector properties: {err}"))?;

    if let (Some(values), Some(name)) = (&caps.colorspace_values, state.colorspace.kernel_name()) {
        if let Some((_, value)) = values.iter().find(|(n, _)| n == name) {
            if let Some(info) = map.get("Colorspace") {
                device
                    .set_property(connector, info.handle(), *value)
                    .map_err(|err| format!("COLOR: cannot set Colorspace {name}: {err}"))?;
            }
        }
    }

    let mut new_blob = None;
    if let Some(handle) = caps.hdr_metadata {
        match &state.hdr_metadata {
            Some(meta) => {
                let ffi_meta = crate::color::drm_color::ffi::HdrOutputMetadata::from(*meta);
                let value = device
                    .create_property_blob(&ffi_meta)
                    .map_err(|err| format!("COLOR: cannot create HDR metadata blob: {err}"))?;
                let property::Value::Blob(blob_id) = value else {
                    return Err("COLOR: HDR metadata blob has an unexpected value type".into());
                };
                device
                    .set_property(connector, handle, blob_id)
                    .map_err(|err| format!("COLOR: cannot set HDR_OUTPUT_METADATA: {err}"))?;
                new_blob = Some(blob_id);
            }
            None => {
                device
                    .set_property(connector, handle, 0)
                    .map_err(|err| format!("COLOR: cannot clear HDR_OUTPUT_METADATA: {err}"))?;
            }
        }
    }

    if let (Some((min, max)), Some(bpc)) = (caps.max_bpc_range, state.max_bpc) {
        let bpc = u64::from(bpc);
        if bpc >= min && bpc <= max {
            if let Some(info) = map.get("max bpc") {
                device
                    .set_property(connector, info.handle(), bpc)
                    .map_err(|err| format!("COLOR: cannot set max bpc {bpc}: {err}"))?;
            }
        }
    }

    Ok(new_blob)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::drm_color::Eotf;
    use crate::color::management::{Primaries, TransferFunction};

    fn approx(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() < eps
    }

    #[test]
    fn pq_eotf_matches_reference_values() {
        // 100 cd/m² is the well-known PQ code 0.508078; 1.0 is 10,000 cd/m².
        assert!(approx(pq_eotf(0.0), 0.0, 1e-6));
        assert!(approx(pq_eotf(0.508078), 0.01, 1e-5));
        assert!(approx(pq_eotf(0.5), 0.009225, 1e-5));
        assert!(approx(pq_eotf(0.75), 0.098338, 1e-5));
        assert!(approx(pq_eotf(1.0), 1.0, 1e-6));
    }

    #[test]
    fn pq_round_trips() {
        for v in [0.0, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0] {
            assert!(approx(pq_inv_eotf(pq_eotf(v)), v, 1e-5), "V={v}");
        }
        for y in [0.0, 0.01, 0.1, 0.5, 1.0] {
            assert!(approx(pq_eotf(pq_inv_eotf(y)), y, 1e-5), "Y={y}");
        }
    }

    #[test]
    fn srgb_eotf_matches_reference_values() {
        assert!(approx(srgb_eotf(0.0), 0.0, 1e-6));
        assert!(approx(srgb_eotf(0.5), 0.21404114, 1e-5));
        assert!(approx(srgb_eotf(1.0), 1.0, 1e-6));
        for v in [0.0, 0.04, 0.25, 0.5, 0.9, 1.0] {
            assert!(approx(srgb_inv_eotf(srgb_eotf(v)), v, 1e-5), "V={v}");
        }
    }

    #[test]
    fn hlg_oetf_knee_and_round_trip() {
        // The HLG OETF knee: scene 1/12 maps to signal 0.5.
        assert!(approx(hlg_oetf(1.0 / 12.0), 0.5, 1e-5));
        assert!(approx(hlg_oetf(0.0), 0.0, 1e-6));
        assert!(approx(hlg_oetf(1.0), 1.0, 1e-5));
        for y in [0.0, 0.05, 1.0 / 12.0, 0.5, 1.0] {
            assert!(approx(hlg_inv_oetf(hlg_oetf(y)), y, 1e-5), "Y={y}");
        }
    }

    #[test]
    fn hlg_eotf_round_trips_at_1000_nits() {
        for v in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let y = hlg_eotf(v, 1000.0);
            assert!(approx(hlg_inv_eotf(y, 1000.0), v, 1e-4), "V={v}");
        }
        assert!(approx(hlg_eotf(1.0, 1000.0), 1000.0, 1.0));
    }

    fn srgb_chrom() -> Chromaticities {
        Chromaticities::from_named(Primaries::Srgb)
    }

    fn bt2020_chrom() -> Chromaticities {
        Chromaticities::from_named(Primaries::Bt2020)
    }

    #[test]
    fn bt2020_to_bt709_matrix_matches_reference() {
        // The well-known BT.2020 -> BT.709 matrix.
        let m = conversion_matrix(&bt2020_chrom(), &srgb_chrom());
        let expected = [
            [1.6605, -0.5876, -0.0728],
            [-0.1246, 1.1329, -0.0083],
            [-0.0182, -0.1006, 1.1187],
        ];
        for row in 0..3 {
            for col in 0..3 {
                assert!(
                    approx(m[row][col], expected[row][col], 1e-3),
                    "m[{row}][{col}] = {}",
                    m[row][col]
                );
            }
        }
    }

    #[test]
    fn identity_matrix_for_same_primaries() {
        let m = conversion_matrix(&srgb_chrom(), &srgb_chrom());
        for row in 0..3 {
            for col in 0..3 {
                let want = if row == col { 1.0 } else { 0.0 };
                assert!(approx(m[row][col], want, 1e-5));
            }
        }
    }

    #[test]
    fn matrix_to_column_major_orders_columns_first() {
        let m = [[1.0, 2.0, 3.0], [4.0, 5.0, 6.0], [7.0, 8.0, 9.0]];
        assert_eq!(
            matrix_to_column_major(m),
            [1.0, 4.0, 7.0, 2.0, 5.0, 8.0, 3.0, 6.0, 9.0]
        );
    }

    fn hdr_desc() -> ImageDescription {
        ImageDescription {
            transfer: TransferFunction::St2084Pq,
            primaries: crate::color::management::PrimariesOption {
                named: Some(Primaries::Bt2020),
                values: None,
            },
            max_cll: Some(1000),
            max_fall: Some(400),
            mastering_luminance: Some((5, 1000)),
            mastering_primaries: Some(bt2020_chrom()),
            luminances: Some((5, 1000, 100)),
            windows_scrgb: false,
            windows_bt2100: false,
            from_icc: false,
        }
    }

    fn sdr_output() -> OutputColorState {
        OutputColorState::default()
    }

    fn hdr_output() -> OutputColorState {
        OutputColorState {
            // An HDR output targets BT.2020 (the default is sRGB primaries).
            primaries: crate::color::management::Chromaticities::from_named(Primaries::Bt2020),
            eotf: EotfCode::Pq,
            hdr_signalled: true,
            peak_luminance: 1000,
            ..OutputColorState::default()
        }
    }

    fn srgb_repr() -> crate::color::representation::ColorRepresentation {
        crate::color::representation::ColorRepresentation {
            alpha_mode: AlphaMode::PremultipliedElectrical,
            coefficient: None,
            chroma_location: None,
        }
    }

    #[test]
    fn hdr_on_sdr_output_needs_tone_mapping() {
        let t = decide_transform(Some(&hdr_desc()), &srgb_repr(), &sdr_output())
            .expect("a transform is decided");
        assert_eq!(t.src_eotf, EotfCode::Pq);
        assert_eq!(t.dst_eotf, EotfCode::Srgb);
        assert_eq!(t.tone_peak, 100.0);
        assert_eq!(t.src_peak, 1000.0);
        assert!(t.premultiplied);
        // The matrix is the BT.2020 -> BT.709 one.
        assert!(approx(t.matrix[0], 1.6605, 1e-3));
    }

    #[test]
    fn bt2390_identity_below_knee_and_at_fit() {
        // Source fits the display: identity everywhere.
        assert_eq!(bt2390_eetf(500.0, 1000.0, 1000.0), 500.0);
        assert_eq!(bt2390_eetf(80.0, 100.0, 1000.0), 80.0);
        // 1000 -> 100: levels below the knee are untouched.
        // KS in PQ is 1.5*PQ(100)-0.5*PQ(1000) ~ 0.386, i.e. ~12 cd/m².
        assert!(approx(bt2390_eetf(5.0, 1000.0, 100.0), 5.0, 0.01));
        assert!(approx(bt2390_eetf(10.0, 1000.0, 100.0), 10.0, 0.01));
        // Above the knee the roll-off is gentle at first: 40 cd/m²
        // maps down but stays in the same neighbourhood.
        let y = bt2390_eetf(40.0, 1000.0, 100.0);
        assert!(y > 25.0 && y < 40.0, "y={y}");
    }

    #[test]
    fn bt2390_maps_source_peak_to_display_peak_monotonically() {
        assert!(approx(bt2390_eetf(1000.0, 1000.0, 100.0), 100.0, 0.5));
        assert!(approx(bt2390_eetf(4000.0, 4000.0, 1000.0), 1000.0, 2.0));
        let mut prev = 0.0;
        for l in [0.0, 1.0, 10.0, 50.0, 100.0, 200.0, 500.0, 1000.0] {
            let y = bt2390_eetf(l, 1000.0, 100.0);
            assert!(y >= prev && y <= 100.5, "l={l} y={y}");
            prev = y;
        }
        // Above the mastering peak clamps at the display peak.
        assert!(bt2390_eetf(10000.0, 1000.0, 100.0) <= 100.5);
    }

    #[test]
    fn hdr_on_hdr_output_is_identity() {
        assert!(decide_transform(Some(&hdr_desc()), &srgb_repr(), &hdr_output()).is_none());
    }

    #[test]
    fn srgb_on_sdr_output_is_identity() {
        assert!(decide_transform(None, &srgb_repr(), &sdr_output()).is_none());
    }

    #[test]
    fn srgb_on_hdr_output_maps_into_pq() {
        let t = decide_transform(None, &srgb_repr(), &hdr_output())
            .expect("SDR content maps into the PQ container");
        assert_eq!(t.src_eotf, EotfCode::Srgb);
        assert_eq!(t.dst_eotf, EotfCode::Pq);
        assert_eq!(t.tone_peak, 0.0);
    }

    #[test]
    fn windows_scrgb_passes_through_unmapped() {
        let mut desc = hdr_desc();
        desc.windows_scrgb = true;
        assert!(decide_transform(Some(&desc), &srgb_repr(), &sdr_output()).is_none());
    }

    #[test]
    fn unknown_transfer_function_passes_through() {
        let mut desc = hdr_desc();
        desc.transfer = TransferFunction::Log100;
        assert!(decide_transform(Some(&desc), &srgb_repr(), &sdr_output()).is_none());
    }

    #[test]
    fn straight_alpha_is_not_premultiplied() {
        let repr = crate::color::representation::ColorRepresentation {
            alpha_mode: AlphaMode::Straight,
            coefficient: None,
            chroma_location: None,
        };
        let t = decide_transform(Some(&hdr_desc()), &repr, &sdr_output())
            .expect("a transform is decided");
        assert!(!t.premultiplied);
    }

    #[test]
    fn color_frag_declares_its_uniforms_and_defines_marker() {
        let frag = color_frag();
        assert!(frag.contains("//_DEFINES_"));
        assert!(frag.contains("uniform mat3 u_matrix;"));
        assert!(frag.contains("uniform int u_src_eotf;"));
        assert!(frag.contains("uniform int u_dst_eotf;"));
        assert!(frag.contains("uniform float u_tone_peak;"));
        assert!(frag.contains("uniform int u_premultiplied;"));
        assert!(frag.contains("uniform float alpha;"));
        assert!(frag.contains("varying vec2 v_coords;"));
        assert!(frag.contains("color = color_convert(color);"));
        assert!(frag.contains("float pq_eotf_f(float v)"));
        assert!(frag.contains("float hlg_eotf_f(float v)"));
    }

    #[test]
    fn rounded_color_frag_injects_before_the_corner_fade() {
        let frag = rounded_color_frag().expect("the rounded shader's markers are present");
        assert!(frag.contains("//_DEFINES_"));
        assert!(frag.contains("uniform mat3 u_matrix;"));
        assert!(frag.contains("color = color_convert(color);"));
        // The conversion runs before the corner fade (the fade multiplies
        // the premultiplied colour, and the conversion un-premultiplies).
        let convert = frag.find("color = color_convert(color);").unwrap();
        let fade = frag
            .find("color *= 1.0 - smoothstep(-0.5, 0.5, d);")
            .unwrap();
        assert!(convert < fade);
        // The rounded fade is still there.
        assert!(frag.contains("uniform vec2 u_size;"));
        assert!(frag.contains("uniform float u_radius;"));
        // The combined program must declare every uniform the shader
        // uses: the five color uniforms plus the rounded pair — a draw
        // that sets an undeclared uniform fails with UnknownUniform
        // (it failed the capture path before this test existed).
        let declared: Vec<&str> = [
            "u_matrix",
            "u_src_eotf",
            "u_dst_eotf",
            "u_tone_peak",
            "u_premultiplied",
            "u_size",
            "u_radius",
        ]
        .into_iter()
        .collect();
        for name in declared {
            assert!(
                frag.contains(&format!("uniform {name};"))
                    || frag.contains(&format!("uniform mat3 {name};"))
                    || frag.contains(&format!("uniform vec2 {name};"))
                    || frag.contains(&format!("uniform int {name};"))
                    || frag.contains(&format!("uniform float {name};")),
                "combined shader must declare {name}"
            );
        }
    }

    #[test]
    fn transform_uniforms_match_the_declared_names() {
        let t = decide_transform(Some(&hdr_desc()), &srgb_repr(), &sdr_output())
            .expect("a transform is decided");
        let uniforms = t.uniforms();
        let declared = color_uniform_names();
        let names: Vec<&str> = declared.iter().map(|n| n.name.as_ref()).collect();
        assert_eq!(
            names,
            [
                "u_matrix",
                "u_src_eotf",
                "u_dst_eotf",
                "u_tone_peak",
                "u_src_peak",
                "u_premultiplied"
            ]
        );
        assert_eq!(uniforms.len(), 6);
        for (uniform, name) in uniforms.iter().zip(names.iter()) {
            assert_eq!(uniform.name.as_ref(), *name);
        }
        // The matrix uniform is a 3x3 of the BT.2020 -> BT.709 matrix, column-major.
        match &uniforms[0].value {
            UniformValue::Matrix3x3 {
                matrices,
                transpose,
            } => {
                assert!(!transpose);
                assert!(approx(matrices[0][0], 1.6605, 1e-3));
            }
            other => panic!("unexpected u_matrix value: {other:?}"),
        }
    }

    #[test]
    fn output_state_from_edid_takes_the_display_primaries() {
        let mut edid = crate::color::edid::Edid {
            manufacturer: "SAM".to_string(),
            product_code: 0x1234,
            serial: 0,
            week: 0,
            year: 2025,
            version: (1, 4),
            digital: true,
            size_cm: (60, 34),
            gamma: Some(2.2),
            primaries: [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046)],
            white_point: (0.3127, 0.3290),
            native_resolution: Some((3840, 2160)),
            hdr: Some(HdrSinkCaps {
                supports_pq: true,
                static_metadata_type1: true,
                desired_max_luminance: 138,
                ..HdrSinkCaps::default()
            }),
            vertical_range_hz: Some((48, 144)),
            extensions: 1,
            monitor_name: None,
            serial_string: None,
        };
        let state = OutputColorState::from_edid(&edid);
        assert_eq!(state.primaries.red, (708_000, 292_000));
        assert!(state.hdr_caps.is_some());
        assert!(!state.hdr_signalled);
        assert_eq!(state.peak_luminance, 100);
        // Signalling HDR switches the connector state to BT.2020 + PQ metadata.
        let mut hdr_state = state.clone();
        hdr_state.hdr_signalled = true;
        hdr_state.eotf = EotfCode::Pq;
        hdr_state.peak_luminance = 993;
        let conn = hdr_state.connector_state();
        assert_eq!(conn.colorspace, Colorspace::Bt2020Rgb);
        assert_eq!(conn.max_bpc, Some(10));
        let meta = conn.hdr_metadata.expect("HDR metadata");
        assert_eq!(meta.eotf, Eotf::SmpteSt2084);
        assert_eq!(meta.max_display_mastering_luminance, 993);
        // Clearing the signal returns to the default.
        edid.hdr = None;
        let sdr = OutputColorState::from_edid(&edid);
        assert_eq!(sdr.connector_state(), ConnectorColorState::default());
    }
}
