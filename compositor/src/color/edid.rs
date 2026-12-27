//! EDID parsing for display color capabilities.
//!
//! Fresh code written for Genesis (C17) — Genesis previously had no EDID parsing at all
//! (its `drm.rs` never reads the connector's EDID). This module parses the base 128-byte
//! EDID block plus CTA-861 extension blocks, extracting what the color pipeline needs:
//!
//! * the display's chromaticity coordinates and gamma (base block), for the
//!   `color-state` bridge query;
//! * the CTA-861 HDR static metadata data block (EOTF support + desired light levels),
//!   for building the `HDR_OUTPUT_METADATA` Type-1 blob sent to the sink;
//! * the native resolution from the first detailed timing descriptor.
//!
//! Units follow CTA-861-G §7.5.13 (HDR static metadata data block): the EOTF byte's
//! bit 2 is PQ (ST 2084) and bit 3 is HLG; the desired max / max-frame-average
//! luminance bytes are exponential codes (`50 * 2^(code/32)` cd/m², 0 = no
//! preference) and the desired minimum is relative to the peak
//! (`peak * (code/255)^2 / 100`). The `HdrSinkCaps` -> `HdrOutputMetadata`
//! mapping decodes them into the kernel's `struct hdr_output_metadata`
//! units (see `drm_color.rs`).

use crate::color::drm_color::{Eotf, HdrOutputMetadata};

/// Errors from [`parse_edid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdidError {
    /// Fewer than 128 bytes (one base block).
    TooShort,
    /// The 8-byte magic header does not match.
    BadHeader,
    /// The base block's checksum (sum of all 128 bytes mod 256) is not zero.
    BadChecksum,
    /// An extension block's checksum is not zero (block index in the payload).
    BadExtensionChecksum(usize),
}

impl std::fmt::Display for EdidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EdidError::TooShort => write!(f, "EDID shorter than one 128-byte block"),
            EdidError::BadHeader => write!(f, "EDID magic header mismatch"),
            EdidError::BadChecksum => write!(f, "EDID base-block checksum failed"),
            EdidError::BadExtensionChecksum(n) => {
                write!(f, "EDID extension block {n} checksum failed")
            }
        }
    }
}

impl std::error::Error for EdidError {}

/// HDR capability of a sink, from the CTA-861 HDR static metadata data block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HdrSinkCaps {
    /// The sink accepts traditional-gamma SDR (EOTF bit 0).
    pub supports_sdr: bool,
    /// The sink accepts traditional-gamma HDR (EOTF bit 1).
    pub supports_traditional_hdr: bool,
    /// The sink accepts PQ / ST 2084 (EOTF bit 2). The one C17 signals.
    pub supports_pq: bool,
    /// The sink accepts HLG (EOTF bit 3).
    pub supports_hlg: bool,
    /// The sink accepts Static Metadata Type 1 (metadata descriptor bit 0).
    pub static_metadata_type1: bool,
    /// Desired content max luminance CTA code (0 = no preference);
    /// decode with `peak_luminance_cd_m2` — the byte is NOT cd/m².
    pub desired_max_luminance: u8,
    /// Desired content max frame-average luminance CTA code
    /// (0 = no preference); same encoding as the max.
    pub desired_max_frame_avg_luminance: u8,
    /// Desired content min luminance CTA code (0 = no preference);
    /// decode with `min_luminance_1e4_cd_m2`.
    pub desired_min_luminance: u8,
}

/// Decode a CTA-861 desired-max-luminance code to cd/m²
/// (`50 * 2^(code/32)`, rounded; 0 = no preference).
fn decode_max_luminance(code: u8) -> Option<u16> {
    if code == 0 {
        return None;
    }
    Some((50.0f32 * 2.0f32.powf(f32::from(code) / 32.0)).round() as u16)
}

impl HdrSinkCaps {
    /// Whether the sink can take an HDR signal at all (PQ or HLG, with Type-1 metadata).
    /// A CTA block that advertises only SDR/traditional-gamma EOTFs
    /// parses into caps but is NOT HDR-capable — callers must use
    /// this, never `hdr_caps.is_some()`, before signalling HDR or
    /// reporting the output as HDR-capable to clients.
    pub fn hdr_capable(&self) -> bool {
        (self.supports_pq || self.supports_hlg) && self.static_metadata_type1
    }

    /// The `HDR_OUTPUT_METADATA` Type-1 blob to send for PQ/BT.2020 content, using the
    /// sink's desired light levels as the content defaults.
    ///
    /// A desired max of 0 (no preference) falls back to 1000 cd/m², the HDR10 mastering
    /// convention; a desired min / max-frame-average of 0 stays 0 (unknown). The
    /// mastering primaries are BT.2020 / D65 — the standard HDR10 signal.
    /// Decoded desired peak luminance in cd/m², when the sink
    /// stated one. CTA-861 encodes it exponentially:
    /// `50 * 2^(code/32)` (code 96 = 400, code 138 ≈ 993) — the
    /// raw byte is a code, and treating it as cd/m² understated
    /// every HDR sink's peak by ~7x.
    pub fn peak_luminance_cd_m2(&self) -> Option<u16> {
        decode_max_luminance(self.desired_max_luminance)
    }

    /// Decoded desired min luminance in 0.0001 cd/m² units (the
    /// `HDR_OUTPUT_METADATA` unit), when stated: CTA-861 defines
    /// it relative to the peak, `peak * (code/255)^2 / 100`.
    pub fn min_luminance_1e4_cd_m2(&self) -> Option<u16> {
        let peak = f32::from(self.peak_luminance_cd_m2()?);
        if self.desired_min_luminance == 0 {
            return None;
        }
        let ratio = f32::from(self.desired_min_luminance) / 255.0;
        Some((peak * ratio * ratio / 100.0 * 10_000.0).round() as u16)
    }

    pub fn default_metadata(&self) -> HdrOutputMetadata {
        let max = self.peak_luminance_cd_m2().unwrap_or(1000);
        let max_fall = decode_max_luminance(self.desired_max_frame_avg_luminance).unwrap_or(0);
        HdrOutputMetadata::pq_bt2020(
            max,
            self.min_luminance_1e4_cd_m2().unwrap_or(0),
            max,
            max_fall,
        )
    }

    /// The EOTF to signal for HDR content: PQ if the sink takes it, else HLG.
    #[allow(dead_code)]
    pub fn preferred_eotf(&self) -> Option<Eotf> {
        if self.supports_pq {
            Some(Eotf::SmpteSt2084)
        } else if self.supports_hlg {
            Some(Eotf::Hlg)
        } else {
            None
        }
    }
}

/// The parsed EDID of one display.
#[derive(Debug, Clone, PartialEq)]
pub struct Edid {
    /// Three-letter manufacturer code (e.g. `"SAM"`).
    pub manufacturer: String,
    /// Product code (little-endian u16 at bytes 10–11).
    pub product_code: u16,
    /// Serial number (little-endian u32 at bytes 12–15).
    pub serial: u32,
    /// Week of manufacture (0 = unspecified).
    pub week: u8,
    /// Year of manufacture (1990 + byte 17).
    pub year: u16,
    /// EDID version (byte 18) and revision (byte 19).
    pub version: (u8, u8),
    /// True when the video input is digital (byte 20 bit 7).
    pub digital: bool,
    /// Display size in centimetres (horizontal, vertical); 0 = unspecified.
    pub size_cm: (u8, u8),
    /// Display gamma, when byte 23 is not 0xFF.
    pub gamma: Option<f32>,
    /// Red, green, blue primaries and white point as (x, y) CIE 1931 coordinates.
    pub primaries: [(f32, f32); 3],
    /// White point as (x, y) CIE 1931 coordinates.
    pub white_point: (f32, f32),
    /// Native resolution from the first detailed timing descriptor, if any.
    pub native_resolution: Option<(u16, u16)>,
    /// HDR capability from the CTA-861 extension, if the sink advertises one.
    pub hdr: Option<HdrSinkCaps>,
    /// Vertical refresh range in hertz `(min, max)` from the base
    /// block's Display Range Limits descriptor (tag 0xFD), when
    /// present and sane. On adaptive-sync panels this is the VRR
    /// window (the kernel derives the DisplayPort VRR range from
    /// the same descriptor); on a fixed panel it is just the
    /// accepted range, so callers only present it as a VRR range
    /// when the connector advertises `vrr_capable`.
    pub vertical_range_hz: Option<(u16, u16)>,
    /// Number of extension blocks present.
    pub extensions: u8,
    /// Monitor name from the 0xFC descriptor, when present.
    pub monitor_name: Option<String>,
    /// Serial string from the 0xFF descriptor, when present.
    pub serial_string: Option<String>,
}

impl Edid {
    /// Make for output-management / bridge identity: the PNP code.
    pub fn make(&self) -> String {
        self.manufacturer.clone()
    }
    /// Model: monitor-name descriptor, else manufacturer + product code.
    pub fn model(&self) -> String {
        self.monitor_name
            .clone()
            .unwrap_or_else(|| format!("{} {:04X}", self.manufacturer, self.product_code))
    }
    /// Serial: serial-string descriptor, else numeric serial (omitted when 0).
    pub fn serial_text(&self) -> Option<String> {
        self.serial_string
            .clone()
            .or_else(|| (self.serial != 0).then(|| self.serial.to_string()))
    }
}

/// The EDID magic header.
const HEADER: [u8; 8] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];

/// Parse an EDID byte string (one base block plus its extension blocks).
///
/// Validates the header and the checksum of every block present. A truncated
/// extension (fewer bytes than the base block's extension count promises) is
/// tolerated — the base block still parses — because a kernel that hands us a
/// short EDID should not cost us the display.
pub fn parse_edid(bytes: &[u8]) -> Result<Edid, EdidError> {
    if bytes.len() < 128 {
        return Err(EdidError::TooShort);
    }
    let base = &bytes[..128];
    if base[..8] != HEADER {
        return Err(EdidError::BadHeader);
    }
    if base.iter().fold(0u16, |a, &b| a.wrapping_add(u16::from(b))) % 256 != 0 {
        return Err(EdidError::BadChecksum);
    }

    let manufacturer = {
        let id = u16::from_be_bytes([base[8], base[9]]);
        let letter = |v: u16| char::from(b'A' + (v as u8) - 1);
        format!(
            "{}{}{}",
            letter((id >> 10) & 0x1F),
            letter((id >> 5) & 0x1F),
            letter(id & 0x1F)
        )
    };
    let product_code = u16::from_le_bytes([base[10], base[11]]);
    let serial = u32::from_le_bytes([base[12], base[13], base[14], base[15]]);
    let week = base[16];
    let year = 1990 + u16::from(base[17]);
    let version = (base[18], base[19]);
    let digital = base[20] & 0x80 != 0;
    let size_cm = (base[21], base[22]);
    let gamma = if base[23] == 0xFF {
        None
    } else {
        Some((f32::from(base[23]) + 100.0) / 100.0)
    };

    // Chromaticity: 10-bit coordinates, high 8 bits in bytes 25–26 / 28–29 / 31–34 and
    // the low 2 bits packed into bytes 27 and 30.
    let coord = |hi: u8, lo: u8| (u16::from(hi) << 2 | u16::from(lo)) as f32 / 1024.0;
    let red = (
        coord(base[25], (base[27] >> 6) & 0x3),
        coord(base[26], (base[27] >> 4) & 0x3),
    );
    let green = (
        coord(base[31], (base[27] >> 2) & 0x3),
        coord(base[32], base[27] & 0x3),
    );
    let blue = (
        coord(base[28], (base[30] >> 6) & 0x3),
        coord(base[29], (base[30] >> 4) & 0x3),
    );
    let white_point = (
        coord(base[33], (base[30] >> 2) & 0x3),
        coord(base[34], base[30] & 0x3),
    );

    // First detailed timing descriptor with a non-zero pixel clock is the native mode.
    let mut native_resolution = None;
    for desc in base[54..126].as_chunks::<18>().0 {
        let clock = u16::from_le_bytes([desc[0], desc[1]]);
        if clock == 0 {
            continue;
        }
        let h_active = u16::from(desc[2]) | (u16::from(desc[4] >> 4) << 8);
        let v_active = u16::from(desc[5]) | (u16::from(desc[7] >> 4) << 8);
        native_resolution = Some((h_active, v_active));
        break;
    }

    // Non-timing descriptors: 0xFC monitor name, 0xFF serial string.
    // Text is bytes 5..18, terminated by 0x0A and space-padded.
    let descriptor_text = |desc: &[u8]| -> Option<String> {
        let text: String = desc[5..18]
            .iter()
            .take_while(|&&b| b != 0x0A)
            .map(|&b| b as char)
            .collect();
        let text = text.trim().to_string();
        (!text.is_empty()).then_some(text)
    };
    let mut monitor_name = None;
    let mut serial_string = None;
    let mut vertical_range_hz = None;
    for desc in base[54..126].as_chunks::<18>().0 {
        if desc[0] != 0 || desc[1] != 0 || desc[2] != 0 {
            continue;
        }
        match desc[3] {
            0xFC => monitor_name = descriptor_text(desc),
            0xFF => serial_string = descriptor_text(desc),
            // Display Range Limits: byte 4 carries the EDID 1.4
            // rate offsets (bits 1-0 vertical: 0b10 = min +255 Hz,
            // 0b11 = min and max +255 Hz), byte 5/6 are the min/max
            // vertical rates in hertz.
            0xFD => {
                let offset = desc[4] & 0x03;
                let min = u16::from(desc[5]) + if offset >= 2 { 255 } else { 0 };
                let max = u16::from(desc[6]) + if offset == 3 { 255 } else { 0 };
                if min > 0 && max >= min {
                    vertical_range_hz = Some((min, max));
                }
            }
            _ => {}
        }
    }
    let extensions = base[126];
    let mut hdr = None;
    for ext in 0..usize::from(extensions) {
        let start = 128 + ext * 128;
        let Some(block) = bytes.get(start..start + 128) else {
            break;
        };
        if block
            .iter()
            .fold(0u16, |a, &b| a.wrapping_add(u16::from(b)))
            % 256
            != 0
        {
            return Err(EdidError::BadExtensionChecksum(ext));
        }
        // CTA-861: tag 0x02, data blocks from byte 4 to the DTD offset (byte 2).
        if block[0] != 0x02 {
            continue;
        }
        let dtd_offset = usize::from(block[2]);
        let end = dtd_offset.min(128);
        let mut i = 4;
        while i < end {
            let header = block[i];
            let tag = header >> 5;
            let len = usize::from(header & 0x1F);
            let Some(payload) = block.get(i + 1..i + 1 + len) else {
                break;
            };
            // HDR static metadata data block: tag 6, payload >= 6 bytes.
            if tag == 6 && len >= 6 {
                hdr = Some(HdrSinkCaps {
                    supports_sdr: payload[0] & 0x01 != 0,
                    supports_traditional_hdr: payload[0] & 0x02 != 0,
                    supports_pq: payload[0] & 0x04 != 0,
                    supports_hlg: payload[0] & 0x08 != 0,
                    static_metadata_type1: payload[1] & 0x01 != 0,
                    desired_max_luminance: payload[2],
                    desired_max_frame_avg_luminance: payload[3],
                    desired_min_luminance: payload[4],
                });
            }
            i += 1 + len;
        }
    }

    Ok(Edid {
        manufacturer,
        product_code,
        serial,
        week,
        year,
        version,
        digital,
        size_cm,
        gamma,
        primaries: [red, green, blue],
        white_point,
        native_resolution,
        hdr,
        vertical_range_hz,
        extensions,
        monitor_name,
        serial_string,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic EDID: base block + optionally one CTA-861 extension.
    /// The caller fills in the interesting bytes; this fixes the header and checksums.
    fn synthetic_edid(base: &mut [u8; 128], extension: Option<&mut [u8; 128]>) -> Vec<u8> {
        base[..8].copy_from_slice(&HEADER);
        base[126] = if extension.is_some() { 1 } else { 0 };
        // Fix the base checksum.
        let sum: u16 = base[..127]
            .iter()
            .fold(0u16, |a, &b| a.wrapping_add(u16::from(b)));
        base[127] = (256 - (sum % 256) % 256) as u8;
        let mut out = base.to_vec();
        if let Some(ext) = extension {
            let sum: u16 = ext[..127]
                .iter()
                .fold(0u16, |a, &b| a.wrapping_add(u16::from(b)));
            ext[127] = (256 - (sum % 256) % 256) as u8;
            out.extend_from_slice(ext);
        }
        out
    }

    fn base_block() -> [u8; 128] {
        let mut b = [0u8; 128];
        // Manufacturer "SAM" (0x4C2D): S=19, A=1, M=13 -> (19<<10)|(1<<5)|13.
        b[8] = 0x4C;
        b[9] = 0x2D;
        b[10] = 0x34;
        b[11] = 0x12; // product code 0x1234
        b[12] = 0x78;
        b[13] = 0x56;
        b[14] = 0x34;
        b[15] = 0x12; // serial 0x12345678
        b[16] = 32; // week 32
        b[17] = 35; // 1990 + 35 = 2025
        b[18] = 1;
        b[19] = 4; // EDID 1.4
        b[20] = 0x80; // digital
        b[21] = 60;
        b[22] = 34; // 60x34 cm
        b[23] = 120; // gamma 2.2
                     // BT.2020-ish primaries: red (0.708, 0.292), green (0.170, 0.797), blue (0.131, 0.046),
                     // white D65 (0.3127, 0.3290) — 10-bit values.
        let coord = |v: f32| (v * 1024.0).round() as u16;
        let (rx, ry) = (coord(0.708), coord(0.292));
        let (gx, gy) = (coord(0.170), coord(0.797));
        let (bx, by) = (coord(0.131), coord(0.046));
        let (wx, wy) = (coord(0.3127), coord(0.3290));
        b[25] = (rx >> 2) as u8;
        b[26] = (ry >> 2) as u8;
        b[27] = (((rx & 3) << 6) | ((ry & 3) << 4) | ((gx & 3) << 2) | (gy & 3)) as u8;
        b[28] = (bx >> 2) as u8;
        b[29] = (by >> 2) as u8;
        b[30] = (((bx & 3) << 6) | ((by & 3) << 4) | ((wx & 3) << 2) | (wy & 3)) as u8;
        b[31] = (gx >> 2) as u8;
        b[32] = (gy >> 2) as u8;
        b[33] = (wx >> 2) as u8;
        b[34] = (wy >> 2) as u8;
        // First detailed timing descriptor: 3840x2160 @ 60 Hz (pixel clock 533250 kHz).
        b[54] = 0x1A;
        b[55] = 0x82; // 0x821A * 10 kHz = 533250 kHz
        b[56] = 0x00;
        b[57] = 0x0F; // h blank 3840? low byte of h active is 0x00, high nibble in byte 58
        b[58] = 0xF0; // h active high nibble 0xF -> 0xF00 | 0x00 = 3840
        b[59] = 0x70;
        b[60] = 0x08; // v blank
        b[61] = 0x80; // v active high nibble 0x8 -> 0x800 | 0x70 = 2160
        b
    }

    fn cta_extension_with_hdr() -> [u8; 128] {
        let mut e = [0u8; 128];
        e[0] = 0x02; // CTA tag
        e[1] = 3; // revision 3
        e[2] = 12; // DTD offset: data blocks end at byte 12
        e[3] = 0x00; // no underscan/audio/YCbCr flags
                     // Video data block (tag 1, len 1): one VIC.
        e[4] = 0x21;
        e[5] = 0x10;
        // HDR static metadata data block (tag 6, len 6): header 0xC6.
        e[6] = 0xC6;
        e[7] = 0x0C; // EOTF: PQ (bit 2) + HLG (bit 3)
        e[8] = 0x01; // static metadata Type 1 supported
        e[9] = 138; // desired max luminance code 138 (~993 cd/m2)
        e[10] = 96; // desired max frame-average code 96 (400 cd/m2)
        e[11] = 17; // desired min luminance code 17 (~0.044 cd/m2)
        e
    }

    #[test]
    fn parses_base_block() {
        let edid = parse_edid(&synthetic_edid(&mut base_block(), None)).unwrap();
        assert_eq!(edid.manufacturer, "SAM");
        assert_eq!(edid.product_code, 0x1234);
        assert_eq!(edid.serial, 0x12345678);
        assert_eq!(edid.week, 32);
        assert_eq!(edid.year, 2025);
        assert_eq!(edid.version, (1, 4));
        assert!(edid.digital);
        assert_eq!(edid.size_cm, (60, 34));
        assert!((edid.gamma.unwrap() - 2.2).abs() < 0.01);
        assert!((edid.primaries[0].0 - 0.708).abs() < 0.002);
        assert!((edid.primaries[1].1 - 0.797).abs() < 0.002);
        assert!((edid.white_point.0 - 0.3127).abs() < 0.002);
        assert_eq!(edid.native_resolution, Some((3840, 2160)));
        assert_eq!(edid.hdr, None);
        assert_eq!(edid.extensions, 0);
    }

    #[test]
    fn parses_name_and_serial_descriptors() {
        let mut b = base_block();
        // Descriptor 2 at 72: 0xFC "Odyssey G9"; descriptor 3 at 90: 0xFF "H4ZN300123".
        for (off, tag, text) in [(72usize, 0xFCu8, "Odyssey G9"), (90, 0xFF, "H4ZN300123")] {
            b[off + 3] = tag;
            for i in 0..13 {
                b[off + 5 + i] = b' ';
            }
            b[off + 5..off + 5 + text.len()].copy_from_slice(text.as_bytes());
            b[off + 5 + text.len()] = 0x0A;
        }
        let edid = parse_edid(&synthetic_edid(&mut b, None)).unwrap();
        assert_eq!(edid.monitor_name.as_deref(), Some("Odyssey G9"));
        assert_eq!(edid.serial_string.as_deref(), Some("H4ZN300123"));
        assert_eq!(edid.make(), "SAM");
        assert_eq!(edid.model(), "Odyssey G9");
        assert_eq!(edid.serial_text().as_deref(), Some("H4ZN300123"));
        let plain = parse_edid(&synthetic_edid(&mut base_block(), None)).unwrap();
        assert_eq!(plain.model(), "SAM 1234");
        assert_eq!(plain.serial_text().as_deref(), Some("305419896"));
    }

    #[test]
    fn parses_cta_hdr_block() {
        let edid = parse_edid(&synthetic_edid(
            &mut base_block(),
            Some(&mut cta_extension_with_hdr()),
        ))
        .unwrap();
        let hdr = edid.hdr.expect("HDR caps parsed");
        assert!(!hdr.supports_sdr);
        assert!(hdr.supports_pq);
        assert!(hdr.supports_hlg);
        assert!(hdr.static_metadata_type1);
        assert!(hdr.hdr_capable());
        assert_eq!(hdr.desired_max_luminance, 138);
        assert_eq!(hdr.desired_max_frame_avg_luminance, 96);
        assert_eq!(hdr.desired_min_luminance, 17);
        // Codes decode exponentially, never as raw cd/m².
        assert_eq!(hdr.peak_luminance_cd_m2(), Some(993));
        assert_eq!(hdr.min_luminance_1e4_cd_m2(), Some(441));
        assert_eq!(hdr.preferred_eotf(), Some(Eotf::SmpteSt2084));
        let meta = hdr.default_metadata();
        assert_eq!(meta.eotf, Eotf::SmpteSt2084);
        assert_eq!(meta.max_display_mastering_luminance, 993);
        assert_eq!(meta.min_display_mastering_luminance, 441);
        assert_eq!(meta.max_cll, 993);
        assert_eq!(meta.max_fall, 400);
    }

    #[test]
    fn hdr_defaults_when_sink_states_no_preference() {
        let mut caps = HdrSinkCaps {
            supports_pq: true,
            static_metadata_type1: true,
            ..HdrSinkCaps::default()
        };
        let meta = caps.default_metadata();
        assert_eq!(meta.max_display_mastering_luminance, 1000);
        assert_eq!(meta.max_cll, 1000);
        assert_eq!(meta.max_fall, 0);
        caps.supports_pq = false;
        caps.supports_hlg = true;
        assert_eq!(caps.preferred_eotf(), Some(Eotf::Hlg));
        caps.supports_hlg = false;
        assert_eq!(caps.preferred_eotf(), None);
        assert!(!caps.hdr_capable());
    }

    #[test]
    fn parses_display_range_limits_as_vertical_range() {
        // Second descriptor slot (72..90): tag 0xFD, 48-144 Hz —
        // the adaptive-sync window a FreeSync/G-Sync panel encodes.
        let mut b = base_block();
        b[72 + 3] = 0xFD;
        b[72 + 5] = 48;
        b[72 + 6] = 144;
        let edid = parse_edid(&synthetic_edid(&mut b, None)).unwrap();
        assert_eq!(edid.vertical_range_hz, Some((48, 144)));
        // No descriptor: unknown, not a guessed 60 Hz window.
        let edid = parse_edid(&synthetic_edid(&mut base_block(), None)).unwrap();
        assert_eq!(edid.vertical_range_hz, None);
        // EDID 1.4 offset: min carries +255 Hz (0b10).
        let mut b = base_block();
        b[72 + 3] = 0xFD;
        b[72 + 4] = 0b10;
        b[72 + 5] = 5;
        b[72 + 6] = 0;
        // max (0) < min (260) is insane and must be dropped.
        let edid = parse_edid(&synthetic_edid(&mut b, None)).unwrap();
        assert_eq!(edid.vertical_range_hz, None);
    }

    #[test]
    fn rejects_short_input() {
        assert_eq!(parse_edid(&[0u8; 127]), Err(EdidError::TooShort));
        assert_eq!(parse_edid(&[]), Err(EdidError::TooShort));
    }

    #[test]
    fn rejects_bad_header() {
        // `synthetic_edid` rewrites the header, so corrupt it afterwards —
        // and re-fix the checksum, so the header is the only defect.
        let mut bytes = synthetic_edid(&mut base_block(), None);
        bytes[0] = 0x01;
        let sum: u16 = bytes[..127]
            .iter()
            .fold(0u16, |a, &b| a.wrapping_add(u16::from(b)));
        bytes[127] = (256 - (sum % 256) % 256) as u8;
        assert_eq!(parse_edid(&bytes), Err(EdidError::BadHeader));
    }

    #[test]
    fn rejects_bad_checksum() {
        let mut b = base_block();
        // Fix the header, then corrupt a byte after the checksum was computed.
        let mut bytes = synthetic_edid(&mut b, None);
        bytes[40] ^= 0xFF;
        assert_eq!(parse_edid(&bytes), Err(EdidError::BadChecksum));
    }

    #[test]
    fn rejects_bad_extension_checksum() {
        let mut ext = cta_extension_with_hdr();
        let mut bytes = synthetic_edid(&mut base_block(), Some(&mut ext));
        bytes[128 + 40] ^= 0xFF;
        assert_eq!(parse_edid(&bytes), Err(EdidError::BadExtensionChecksum(0)));
    }

    #[test]
    fn cta_block_without_hdr_data_gives_no_caps() {
        let mut e = [0u8; 128];
        e[0] = 0x02;
        e[1] = 3;
        e[2] = 6;
        e[4] = 0x21;
        e[5] = 0x10;
        let edid = parse_edid(&synthetic_edid(&mut base_block(), Some(&mut e))).unwrap();
        assert_eq!(edid.hdr, None);
    }
}
