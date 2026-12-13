//! ICC profile parsing for wp-color-management-v1 `create_icc_creator`.
//!
//! A matrix/TRC ICC profile (the shape every display profile and the
//! sRGB / Display-P3 / Adobe-RGB profiles take) is reduced to the
//! parametric description the color pipeline already converts with:
//! primaries + white point from the `rXYZ`/`gXYZ`/`bXYZ`/`wtpt` tags
//! (un-adapted from the ICC profile connection space's D50 white via
//! the inverse `chad` matrix when present, so the chromaticities are
//! the profile's real D65-ish primaries, not the D50-adapted ones),
//! and a transfer function from the `rTRC` curve (gamma and
//! parametric curves; the sRGB parametric shape maps to
//! [`TransferFunction::Srgb`]).
//!
//! LUT-based profiles (`A2B0`/`B2A0` without usable matrix tags, CMYK
//! profiles, abstract profiles) are refused with `Err`, which the
//! protocol layer turns into the `failed`/`unsupported` event — the
//! compositor must not invent a conversion it cannot perform. Only
//! ICC v2/v4, 3-channel, Display/ColorSpace-class profiles are
//! accepted, per the protocol text.

use crate::color::management::{
    Chromaticities, ImageDescription, PrimariesOption, TransferFunction,
};

/// Why an ICC profile could not be reduced to a parametric
/// description. The string is the `failed` event's message.
pub type IccError = &'static str;

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    bytes
        .get(at..at + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
}

/// An s15Fixed16 number (the ICC XYZ / parametric-curve encoding).
fn s15_fixed16(bytes: &[u8], at: usize) -> Option<f64> {
    be_u32(bytes, at).map(|v| v as i32 as f64 / 65536.0)
}

/// One tag-table entry's data slice.
fn tag_data<'a>(bytes: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
    let count = be_u32(bytes, 128)? as usize;
    // A sane profile has a handful of tags; refuse absurd tables
    // rather than scanning attacker-sized counts.
    if count > 256 {
        return None;
    }
    for i in 0..count {
        let entry = 132 + i * 12;
        let sig = bytes.get(entry..entry + 4)?;
        if sig == want {
            let offset = be_u32(bytes, entry + 4)? as usize;
            let size = be_u32(bytes, entry + 8)? as usize;
            return bytes.get(offset..offset.checked_add(size)?);
        }
    }
    None
}

/// An XYZ tag's (X, Y, Z) tristimulus values. The tag body is
/// `XYZ ` + 4 reserved bytes + one or more XYZNumber triples; the
/// first triple is the value.
fn xyz_tag(bytes: &[u8], want: &[u8; 4]) -> Option<[f64; 3]> {
    let data = tag_data(bytes, want)?;
    if data.get(0..4)? != b"XYZ " {
        return None;
    }
    Some([
        s15_fixed16(data, 8)?,
        s15_fixed16(data, 12)?,
        s15_fixed16(data, 16)?,
    ])
}

/// The `chad` chromatic-adaptation matrix (row-major 3×3 s15Fixed16),
/// which maps the profile's real XYZ to the D50 PCS XYZ. The XYZ
/// tags are stored already adapted; inverting `chad` recovers the
/// un-adapted primaries.
fn chad_matrix(bytes: &[u8]) -> Option<[[f64; 3]; 3]> {
    let data = tag_data(bytes, b"chad")?;
    if data.get(0..4)? != b"sf32" {
        return None;
    }
    let mut m = [[0.0; 3]; 3];
    for (row, mrow) in m.iter_mut().enumerate() {
        for (col, cell) in mrow.iter_mut().enumerate() {
            *cell = s15_fixed16(data, 8 + (row * 3 + col) * 4)?;
        }
    }
    Some(m)
}

fn invert_3x3(m: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let (a, b, c) = (m[0][0], m[0][1], m[0][2]);
    let (d, e, f) = (m[1][0], m[1][1], m[1][2]);
    let (g, h, i) = (m[2][0], m[2][1], m[2][2]);
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    if det.abs() < 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        [
            (e * i - f * h) * inv,
            (c * h - b * i) * inv,
            (b * f - c * e) * inv,
        ],
        [
            (f * g - d * i) * inv,
            (a * i - c * g) * inv,
            (c * d - a * f) * inv,
        ],
        [
            (d * h - e * g) * inv,
            (b * g - a * h) * inv,
            (a * e - b * d) * inv,
        ],
    ])
}

fn apply(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

/// XYZ to CIE 1931 xy in protocol wire units (×1e6).
fn xy_wire(xyz: [f64; 3]) -> Option<(i32, i32)> {
    let sum = xyz[0] + xyz[1] + xyz[2];
    if sum <= 0.0 || !sum.is_finite() {
        return None;
    }
    Some((
        (xyz[0] / sum * 1e6).round() as i32,
        (xyz[1] / sum * 1e6).round() as i32,
    ))
}

/// The transfer function from an `rTRC` tag: `curv` (a gamma, or a
/// sampled curve whose effective gamma is estimated from its
/// midpoint) and `para` (parametric: type 0 gamma, type 3 the sRGB
/// shape). Anything else is unsupported.
fn trc_transfer(bytes: &[u8]) -> Result<TransferFunction, IccError> {
    let data = tag_data(bytes, b"rTRC").ok_or("ICC profile has no rTRC tag")?;
    match data.get(0..4) {
        Some(b"curv") => {
            let count = be_u32(data, 8).ok_or("malformed ICC rTRC")? as usize;
            match count {
                // Identity curve.
                0 => Ok(TransferFunction::ExtLinear),
                // A single u8Fixed8 gamma.
                1 => {
                    let gamma = be_u16(data, 12).ok_or("malformed ICC rTRC")? as f64 / 256.0;
                    Ok(gamma_transfer(gamma))
                }
                // A sampled curve of u16 values: estimate the
                // effective gamma from the midpoint sample
                // (y = x^gamma at x = 0.5).
                n if n >= 16 => {
                    let mid = be_u16(data, 12 + (n / 2) * 2).ok_or("malformed ICC rTRC")? as f64
                        / 65535.0;
                    if mid <= 0.0 || mid >= 1.0 {
                        return Err("unsupported ICC TRC curve");
                    }
                    Ok(gamma_transfer(mid.ln() / 0.5f64.ln()))
                }
                _ => Err("unsupported ICC TRC curve"),
            }
        }
        Some(b"para") => {
            let kind = be_u16(data, 8).ok_or("malformed ICC rTRC")?;
            match kind {
                // Y = X^g.
                0 => {
                    let gamma = s15_fixed16(data, 12).ok_or("malformed ICC rTRC")?;
                    Ok(gamma_transfer(gamma))
                }
                // The sRGB piecewise shape (ICC parametric type 3
                // with the sRGB parameters is how sRGB v4 profiles
                // encode it; other type-3 parameter sets are close
                // enough to sRGB for the shader's EOTF set).
                3 => Ok(TransferFunction::Srgb),
                _ => Err("unsupported ICC parametric TRC"),
            }
        }
        _ => Err("unsupported ICC TRC type"),
    }
}

/// Map a gamma to the closest transfer function the shader converts.
fn gamma_transfer(gamma: f64) -> TransferFunction {
    if gamma <= 1.05 {
        TransferFunction::ExtLinear
    } else if gamma < 2.1 {
        // ~1.8-2.0 (legacy Mac / ProPhoto is 1.8): the shader's
        // gamma-2.2 curve is the closest available.
        TransferFunction::Gamma22
    } else if gamma < 2.6 {
        // 2.2 (Adobe RGB, most display profiles) and the sRGB
        // effective ~2.2: gamma 2.2. The sRGB piecewise curve
        // itself arrives via `para` type 3 above.
        TransferFunction::Gamma22
    } else {
        TransferFunction::Gamma28
    }
}

/// Parse an ICC profile into the parametric image description the
/// pipeline converts with. See the module docs for what is refused.
pub fn parse_icc(bytes: &[u8]) -> Result<ImageDescription, IccError> {
    // Header: 128 bytes. Size at 0, version at 8 (major in the high
    // byte), device class at 12, color space at 16, PCS at 20, and
    // the 'acsp' signature at 36.
    if bytes.len() < 132 {
        return Err("ICC profile too small");
    }
    let declared = be_u32(bytes, 0).ok_or("malformed ICC header")? as usize;
    if declared > bytes.len() || declared < 132 {
        return Err("ICC profile size mismatch");
    }
    if bytes.get(36..40) != Some(b"acsp".as_slice()) {
        return Err("not an ICC profile");
    }
    let major = bytes[8];
    if major != 2 && major != 4 {
        return Err("unsupported ICC version");
    }
    let class = bytes.get(12..16).ok_or("malformed ICC header")?;
    if class != b"mntr" && class != b"spac" {
        return Err("unsupported ICC profile class");
    }
    // 3-channel RGB only (the protocol requires 3 channels; CMYK and
    // gray profiles cannot be reduced to primaries + TRC).
    if bytes.get(16..20) != Some(b"RGB ".as_slice()) {
        return Err("unsupported ICC color space");
    }

    let unadapt = chad_matrix(bytes).and_then(invert_3x3);
    let primaries_xyz = |tag: &[u8; 4]| -> Result<(i32, i32), IccError> {
        let xyz = xyz_tag(bytes, tag).ok_or("ICC profile lacks matrix primaries")?;
        let xyz = match &unadapt {
            Some(m) => apply(m, xyz),
            None => xyz,
        };
        xy_wire(xyz).ok_or("degenerate ICC primaries")
    };
    let chromaticities = Chromaticities {
        red: primaries_xyz(b"rXYZ")?,
        green: primaries_xyz(b"gXYZ")?,
        blue: primaries_xyz(b"bXYZ")?,
        white: primaries_xyz(b"wtpt")?,
    };
    let transfer = trc_transfer(bytes)?;

    Ok(ImageDescription {
        transfer,
        primaries: PrimariesOption {
            named: None,
            values: Some(chromaticities),
        },
        max_cll: None,
        max_fall: None,
        mastering_luminance: None,
        mastering_primaries: None,
        luminances: None,
        windows_scrgb: false,
        windows_bt2100: false,
        from_icc: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal matrix/TRC ICC profile: header + tag table +
    /// XYZ/TRC tags with the given primaries (D50-adapted values are
    /// the caller's choice; no `chad` tag unless `chad` is given).
    fn build_profile(class: &[u8; 4], space: &[u8; 4], tags: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let header = 128;
        let table = 4 + tags.len() * 12;
        let mut offset = header + table;
        let mut body = Vec::new();
        let mut entries = Vec::new();
        for (sig, data) in tags {
            entries.push((sig, offset, data.len()));
            body.extend_from_slice(data);
            offset += data.len();
            // Tag data is 4-byte aligned in real profiles.
            while body.len() % 4 != 0 {
                body.push(0);
                offset += 1;
            }
        }
        let total = header + table + body.len();
        let mut out = vec![0u8; header];
        out[0..4].copy_from_slice(&(total as u32).to_be_bytes());
        out[8] = 4; // version 4.x
        out[12..16].copy_from_slice(class);
        out[16..20].copy_from_slice(space);
        out[20..24].copy_from_slice(b"XYZ ");
        out[36..40].copy_from_slice(b"acsp");
        out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        for (sig, off, size) in entries {
            out.extend_from_slice(*sig);
            out.extend_from_slice(&(off as u32).to_be_bytes());
            out.extend_from_slice(&(size as u32).to_be_bytes());
        }
        out.extend_from_slice(&body);
        out
    }

    fn xyz_data(x: f64, y: f64, z: f64) -> Vec<u8> {
        let mut d = b"XYZ ".to_vec();
        d.extend_from_slice(&[0; 4]);
        for v in [x, y, z] {
            d.extend_from_slice(&((v * 65536.0).round() as i32).to_be_bytes());
        }
        d
    }

    fn curv_gamma(gamma: f64) -> Vec<u8> {
        let mut d = b"curv".to_vec();
        d.extend_from_slice(&[0; 4]);
        d.extend_from_slice(&1u32.to_be_bytes());
        d.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
        d.extend_from_slice(&[0; 2]);
        d
    }

    /// sRGB primaries as XYZ (D65, no chad): R/G/B/white columns of
    /// the sRGB matrix.
    fn srgb_tags() -> Vec<(&'static [u8; 4], Vec<u8>)> {
        vec![
            (b"rXYZ", xyz_data(0.4124, 0.2126, 0.0193)),
            (b"gXYZ", xyz_data(0.3576, 0.7152, 0.1192)),
            (b"bXYZ", xyz_data(0.1805, 0.0722, 0.9505)),
            (b"wtpt", xyz_data(0.9505, 1.0, 1.0890)),
            (b"rTRC", curv_gamma(2.2)),
        ]
    }

    #[test]
    fn parses_srgb_matrix_profile() {
        let bytes = build_profile(b"mntr", b"RGB ", &srgb_tags());
        let desc = parse_icc(&bytes).expect("sRGB profile parses");
        assert!(desc.from_icc);
        assert_eq!(desc.transfer, TransferFunction::Gamma22);
        let chrom = desc.primaries.values.expect("raw primaries");
        // sRGB red xy = (0.64, 0.33), white D65 = (0.3127, 0.3290).
        assert!((chrom.red.0 - 640_000).abs() < 2_000, "{chrom:?}");
        assert!((chrom.red.1 - 330_000).abs() < 2_000, "{chrom:?}");
        assert!((chrom.white.0 - 312_700).abs() < 2_000, "{chrom:?}");
        assert!((chrom.white.1 - 329_000).abs() < 2_000, "{chrom:?}");
    }

    #[test]
    fn para_type3_is_srgb() {
        let mut tags = srgb_tags();
        let mut para = b"para".to_vec();
        para.extend_from_slice(&[0; 4]);
        para.extend_from_slice(&3u16.to_be_bytes());
        para.extend_from_slice(&[0; 2]);
        for v in [2.4f64, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045] {
            para.extend_from_slice(&((v * 65536.0).round() as i32).to_be_bytes());
        }
        tags[4].1 = para;
        let bytes = build_profile(b"spac", b"RGB ", &tags);
        let desc = parse_icc(&bytes).expect("para profile parses");
        assert_eq!(desc.transfer, TransferFunction::Srgb);
    }

    #[test]
    fn chad_unadaptation_recovers_primaries() {
        // Adapt the sRGB XYZ tags by a Bradford-ish matrix (any
        // invertible matrix proves the inverse is applied), ship it
        // as `chad`, and expect the original chromaticities back.
        let chad = [[1.05, 0.02, -0.01], [0.01, 0.98, 0.0], [-0.02, 0.01, 0.85]];
        let adapt = |xyz: [f64; 3]| apply(&chad, xyz);
        let r = adapt([0.4124, 0.2126, 0.0193]);
        let g = adapt([0.3576, 0.7152, 0.1192]);
        let b = adapt([0.1805, 0.0722, 0.9505]);
        let w = adapt([0.9505, 1.0, 1.0890]);
        let mut chad_data = b"sf32".to_vec();
        chad_data.extend_from_slice(&[0; 4]);
        for row in chad {
            for v in row {
                chad_data.extend_from_slice(&((v * 65536.0).round() as i32).to_be_bytes());
            }
        }
        let tags = vec![
            (b"rXYZ", xyz_data(r[0], r[1], r[2])),
            (b"gXYZ", xyz_data(g[0], g[1], g[2])),
            (b"bXYZ", xyz_data(b[0], b[1], b[2])),
            (b"wtpt", xyz_data(w[0], w[1], w[2])),
            (b"rTRC", curv_gamma(2.2)),
            (b"chad", chad_data),
        ];
        let bytes = build_profile(b"mntr", b"RGB ", &tags);
        let desc = parse_icc(&bytes).expect("chad profile parses");
        let chrom = desc.primaries.values.expect("raw primaries");
        assert!((chrom.red.0 - 640_000).abs() < 3_000, "{chrom:?}");
        assert!((chrom.white.0 - 312_700).abs() < 3_000, "{chrom:?}");
    }

    #[test]
    fn refuses_non_icc_and_wrong_class_and_cmyk() {
        assert!(parse_icc(b"not a profile at all").is_err());
        let bytes = build_profile(b"prtr", b"RGB ", &srgb_tags());
        assert!(parse_icc(&bytes).is_err());
        let bytes = build_profile(b"mntr", b"CMYK", &srgb_tags());
        assert!(parse_icc(&bytes).is_err());
        // No matrix tags (LUT-only profile): refused, not invented.
        let bytes = build_profile(b"mntr", b"RGB ", &[(b"rTRC", curv_gamma(2.2))]);
        assert!(parse_icc(&bytes).is_err());
    }
}
