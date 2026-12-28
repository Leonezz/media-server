//! JFIF APP0, T.871 clause 10.1. Other APP0 identifiers retain their
//! own byte range and do not inherit JFIF colour interpretation.
use std::{num::NonZeroU16, ops::Range};

use wire_codec::{ByteCursor, InspectLabel, WireSchema};

use crate::error::{JpegError, JpegResult, invalid};

const IDENTIFIER: &[u8; 5] = b"JFIF\0";
const RGB_COMPONENTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "jpeg.jfif_units", spec = media_standards::T871_2011, clause = "10.1")]
pub enum DensityUnits {
    /// The two densities specify only the pixel aspect ratio.
    Aspect = 0,
    /// Dots per inch.
    Inch = 1,
    /// Dots per centimetre.
    Centimetre = 2,
}

impl TryFrom<u8> for DensityUnits {
    type Error = JpegError;

    fn try_from(raw: u8) -> JpegResult<Self> {
        match raw {
            v if v == Self::Aspect as u8 => Ok(Self::Aspect),
            v if v == Self::Inch as u8 => Ok(Self::Inch),
            v if v == Self::Centimetre as u8 => Ok(Self::Centimetre),
            _ => Err(invalid("density_units", raw)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T871_2011, syntax = "10.1", semantics = "10.1")]
#[wire_transient(identifier, doc = "NUL-terminated JFIF identifier.")]
pub struct Jfif {
    /// Major revision of the JFIF interchange format.
    pub major: u8,
    /// Minor revision of the JFIF interchange format.
    pub minor: u8,
    /// Units of the horizontal and vertical pixel densities.
    #[wire(values = DensityUnits)]
    pub units: DensityUnits,
    /// Horizontal pixel density in the declared units.
    pub horizontal_density: NonZeroU16,
    /// Vertical pixel density in the declared units.
    pub vertical_density: NonZeroU16,
    /// Number of pixels per thumbnail row.
    pub thumbnail_width: u8,
    /// Number of thumbnail rows.
    pub thumbnail_height: u8,
    /// Packed RGB thumbnail pixels in the original image byte domain.
    pub thumbnail: Range<usize>,
}

impl Jfif {
    pub(super) fn matches(c: &impl ByteCursor) -> bool {
        let mut prefix = [0; IDENTIFIER.len()];
        c.peek_up_to(&mut prefix) == prefix.len() && &prefix == IDENTIFIER
    }

    pub(super) fn read(c: &mut impl ByteCursor, start: usize) -> JpegResult<Self> {
        let f = Self::F;
        let remaining = c.remaining();
        c.array::<{ IDENTIFIER.len() }>(f.identifier)?;
        let major = c.u8(f.major)?;
        let minor = c.u8(f.minor)?;
        let units = c.try_map_u8(f.units, DensityUnits::try_from)?;
        let density = |n| NonZeroU16::new(n).ok_or_else(|| invalid("density", n));
        let horizontal_density = c.try_map_u16_be(f.horizontal_density, density)?;
        let vertical_density = c.try_map_u16_be(f.vertical_density, density)?;
        let thumbnail_width = c.u8(f.thumbnail_width)?;
        let thumbnail_height = c.u8(f.thumbnail_height)?;
        let offset = start + (remaining - c.remaining());
        let len = usize::from(thumbnail_width) * usize::from(thumbnail_height) * RGB_COMPONENTS;
        if len > 0 {
            c.advance(f.thumbnail, len)?;
        }
        Ok(Self {
            major,
            minor,
            units,
            horizontal_density,
            vertical_density,
            thumbnail_width,
            thumbnail_height,
            thumbnail: offset..offset + len,
        })
    }
}
