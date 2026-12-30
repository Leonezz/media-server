//! AV2 §§5.17.5–6, 5.17.9, 6.16.5–6 and 6.16.9.

use std::ops::Range;

use wire_codec::{BitCursor, ByteCursor, WireSchema};

use crate::errors::{Av2CodecError, Av2CodecResult};

/// A zero value signals no upper bound for the corresponding light level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_hdr_cll", spec = media_standards::AV2, syntax = "5.17.5", semantics = "6.16.5")]
pub struct Av2HdrCll {
    /// Maximum individual content light level.
    #[wire(unit = "cd/m²", domain = Numeric)]
    pub max_cll: u16,
    /// Maximum frame-average light level.
    #[wire(unit = "cd/m²", domain = Numeric)]
    pub max_fall: u16,
}

impl Av2HdrCll {
    pub(super) fn parse(c: &mut impl ByteCursor) -> Av2CodecResult<Self> {
        Ok(Self {
            max_cll: c.u16_be(Self::F.max_cll)?,
            max_fall: c.u16_be(Self::F.max_fall)?,
        })
    }
}

/// Raw CIE 1931 coordinates. Out-of-range values indicate unspecified
/// coordinates and must survive a round trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_mastering_primary", spec = media_standards::AV2, syntax = "5.17.6", semantics = "6.16.6")]
pub struct Av2MasteringPrimary {
    /// Horizontal coordinate of one mastering display primary.
    #[wire(unit = "0.00002", domain = Numeric)]
    pub primary_chromaticity_x: u16,
    /// Vertical coordinate of one mastering display primary.
    #[wire(unit = "0.00002", domain = Numeric)]
    pub primary_chromaticity_y: u16,
}

fn chromaticity(x: u16, y: u16) -> (Option<u16>, Option<u16>) {
    (
        (5..=37_000).contains(&x).then_some(x),
        (5..=42_000).contains(&y).then_some(y),
    )
}

impl Av2MasteringPrimary {
    /// Known coordinates in their original integer units.
    pub fn coordinates(self) -> (Option<u16>, Option<u16>) {
        chromaticity(self.primary_chromaticity_x, self.primary_chromaticity_y)
    }
}

/// AV2 uses the ST 2086 units, which differ from the AV1 units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_hdr_mdcv", spec = media_standards::AV2, syntax = "5.17.6", semantics = "6.16.6")]
pub struct Av2HdrMdcv {
    /// Primaries in transmission order. Green, blue, red is suggested for RGB.
    #[wire(rename = "primary", domain = Structure)]
    pub primaries: [Av2MasteringPrimary; 3],
    /// Horizontal coordinate of the mastering display white point.
    #[wire(unit = "0.00002", domain = Numeric)]
    pub white_point_chromaticity_x: u16,
    /// Vertical coordinate of the mastering display white point.
    #[wire(unit = "0.00002", domain = Numeric)]
    pub white_point_chromaticity_y: u16,
    /// Nominal maximum luminance, including unspecified codes.
    #[wire(unit = "0.0001 cd/m²", domain = Numeric)]
    pub luminance_max: u32,
    /// Nominal minimum luminance, including unspecified codes.
    #[wire(unit = "0.0001 cd/m²", domain = Numeric)]
    pub luminance_min: u32,
}

impl Av2HdrMdcv {
    const SHARED_ENDPOINT: u32 = 50_000;

    pub fn white_point(self) -> (Option<u16>, Option<u16>) {
        chromaticity(
            self.white_point_chromaticity_x,
            self.white_point_chromaticity_y,
        )
    }

    /// Known minimum and maximum luminance in the original integer units.
    pub fn luminance(self) -> (Option<u32>, Option<u32>) {
        (
            (1..=Self::SHARED_ENDPOINT)
                .contains(&self.luminance_min)
                .then_some(self.luminance_min),
            (Self::SHARED_ENDPOINT..=100_000_000)
                .contains(&self.luminance_max)
                .then_some(self.luminance_max),
        )
    }

    pub(super) fn parse(c: &mut impl ByteCursor) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut primary = |i| {
            c.scope_indexed(f.primaries, i, |c| -> Av2CodecResult<_> {
                let f = Av2MasteringPrimary::F;
                Ok(Av2MasteringPrimary {
                    primary_chromaticity_x: c.u16_be(f.primary_chromaticity_x)?,
                    primary_chromaticity_y: c.u16_be(f.primary_chromaticity_y)?,
                })
            })
        };
        let primaries = [primary(0)?, primary(1)?, primary(2)?];
        let white_point_chromaticity_x = c.u16_be(f.white_point_chromaticity_x)?;
        let white_point_chromaticity_y = c.u16_be(f.white_point_chromaticity_y)?;
        let luminance_max = c.u32_be(f.luminance_max)?;
        let luminance_min = c.try_map_u32_be(f.luminance_min, |min| {
            if luminance_max == Self::SHARED_ENDPOINT && min == Self::SHARED_ENDPOINT {
                return Err(Av2CodecError::invalid("luminance_min", min));
            }
            Ok(min)
        })?;
        Ok(Self {
            primaries,
            white_point_chromaticity_x,
            white_point_chromaticity_y,
            luminance_max,
            luminance_min,
        })
    }
}

/// The external specification selected by §6.16.9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2IccInterpretation {
    Iso15076Part1,
    Iso20677,
    Unspecified,
}

/// The complete ICC profile is retained in the OBU. Only the version
/// selector is interpreted by AV2. It is independent of the minor revision.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_icc_profile", spec = media_standards::AV2, syntax = "5.17.9", semantics = "6.16.9")]
#[wire_scope(version, doc = "Minor version and remaining version bits.")]
pub struct Av2IccProfile {
    /// Complete byte range in the OBU payload, including the version.
    #[wire(domain = Structure)]
    pub icc_profile_data_payload_bytes: Range<u32>,
    /// Externally defined ICC header fields before the major version.
    #[wire(domain = Opaque)]
    pub header_prefix: Range<u32>,
    /// Major version in byte eight.
    #[wire(rename = "ICCmajorVer", domain = Numeric)]
    pub major: u8,
    /// High four bits of byte nine.
    #[wire(rename = "ICCminorVer", domain = Numeric)]
    pub minor: u8,
    /// Low four bits of byte nine.
    #[wire(domain = Numeric)]
    pub revision: u8,
    /// Remaining externally defined profile data.
    #[wire(domain = Opaque)]
    pub profile_tail: Range<u32>,
}

impl Av2IccProfile {
    pub const fn interpretation(&self) -> Av2IccInterpretation {
        match (self.major, self.minor) {
            (4, 2..=4) => Av2IccInterpretation::Iso15076Part1,
            (5, 0) => Av2IccInterpretation::Iso20677,
            _ => Av2IccInterpretation::Unspecified,
        }
    }

    pub(super) fn parse(c: &mut impl ByteCursor, range: Range<u32>) -> Av2CodecResult<Self> {
        const VERSION_OFFSET: u32 = 8;
        let f = Self::F;
        c.scope(f.icc_profile_data_payload_bytes, |c| {
            c.bytes(f.header_prefix, VERSION_OFFSET as usize)?;
            let major = c.u8(f.major)?;
            let (minor, revision) = c.msb_fields::<1, _, _, Av2CodecError, _>(f.version, |b| {
                Ok((b.u8_bits(f.minor, 4)?, b.u8_bits(f.revision, 4)?))
            })?;
            let profile_tail = range.end - c.remaining() as u32..range.end;
            if c.has_remaining() {
                c.remaining_bytes(f.profile_tail);
            }
            Ok(Self {
                header_prefix: range.start..range.start + VERSION_OFFSET,
                icc_profile_data_payload_bytes: range,
                major,
                minor,
                revision,
                profile_tail,
            })
        })
    }
}
