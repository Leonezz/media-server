//! Frame and scan component specifications, T.81 B.2.2 and B.2.3.
use std::num::NonZeroU16;

use wire_codec::{BitCursor, ByteCursor, InspectLabel, WireSchema};

use crate::{
    Marker, TableId,
    error::{JpegError, JpegResult, invalid},
    tables::BLOCK_LEN,
};

const MAX_SCAN_COMPONENTS: u8 = 4;
const MAX_INTERLEAVED_BLOCKS: u16 = 10;
const MAX_SUCCESSIVE_APPROXIMATION: u8 = 13;
const LAST_COEFFICIENT: u8 = (BLOCK_LEN - 1) as u8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "jpeg.sample_precision", spec = media_standards::T81_1992, clause = "Table B.2")]
pub enum Precision {
    /// Eight bits per sample.
    Eight = 8,
    /// Twelve bits per sample in a non-baseline DCT frame.
    Twelve = 12,
}

impl TryFrom<u8> for Precision {
    type Error = JpegError;

    fn try_from(raw: u8) -> JpegResult<Self> {
        match raw {
            v if v == Self::Eight as u8 => Ok(Self::Eight),
            v if v == Self::Twelve as u8 => Ok(Self::Twelve),
            _ => Err(invalid("sample_precision", raw)),
        }
    }
}

/// A horizontal or vertical component sampling factor from Table B.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sampling(u8);

impl InspectLabel for Sampling {}

impl Sampling {
    pub fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Sampling {
    type Error = JpegError;

    fn try_from(raw: u8) -> JpegResult<Self> {
        match raw {
            1..=4 => Ok(Self(raw)),
            _ => Err(invalid("sampling_factor", raw)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.2", semantics = "Table B.2")]
#[wire_scope(sampling, doc = "Relative sampling factors in both directions.")]
pub struct FrameComponent {
    /// Ci uniquely labels a component within the frame.
    pub id: u8,
    /// Hi specifies horizontal sampling relative to the largest Hi.
    pub horizontal: Sampling,
    /// Vi specifies vertical sampling relative to the largest Vi.
    pub vertical: Sampling,
    /// Tqi selects the quantization table for this component.
    pub quantizer: TableId,
}

impl FrameComponent {
    fn read(c: &mut impl ByteCursor, previous: &[Self]) -> JpegResult<Self> {
        let f = Self::F;
        let id = c.try_map_u8(f.id, |id| {
            if previous.iter().any(|component| component.id == id) {
                Err(invalid("duplicate_component", id))
            } else {
                Ok(id)
            }
        })?;
        let (horizontal, vertical) = c.msb_fields::<1, _, _, JpegError, _>(f.sampling, |b| {
            Ok((
                b.try_map_bits(f.horizontal, 4, |n| Sampling::try_from(n as u8))?,
                b.try_map_bits(f.vertical, 4, |n| Sampling::try_from(n as u8))?,
            ))
        })?;
        let quantizer = c.try_map_u8(f.quantizer, TableId::try_from)?;
        Ok(Self {
            id,
            horizontal,
            vertical,
            quantizer,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.2", semantics = "Table B.2")]
#[wire_transient(count, doc = "Nf counts the frame component specifications.")]
#[wire_scope(component, doc = "One frame component specification.")]
pub struct FrameHeader {
    /// P specifies the number of bits in a reconstructed sample.
    #[wire(values = Precision)]
    pub precision: Precision,
    /// Y is zero when the first scan is followed by a DNL marker.
    pub height: Option<NonZeroU16>,
    /// X is the maximum number of samples per line.
    pub width: NonZeroU16,
    #[wire(skip)]
    pub components: Vec<FrameComponent>,
}

impl FrameHeader {
    pub(super) fn read(c: &mut impl ByteCursor, process: Marker) -> JpegResult<Self> {
        let f = Self::F;
        let precision = c.try_map_u8(f.precision, |v| {
            let precision = Precision::try_from(v)?;
            if process == Marker::Sof0 && precision != Precision::Eight {
                return Err(invalid("baseline_precision", v));
            }
            Ok(precision)
        })?;
        let height = NonZeroU16::new(c.u16_be(f.height)?);
        let width = c.try_map_u16_be(f.width, |v| {
            NonZeroU16::new(v).ok_or_else(|| invalid("width", v))
        })?;
        let count = c.try_map_u8(f.count, |n| {
            if n == 0 || (process == Marker::Sof2 && n > MAX_SCAN_COMPONENTS) {
                Err(invalid("frame_component_count", n))
            } else {
                Ok(n)
            }
        })?;
        let mut components = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            components.push(c.scope_indexed(f.component, i.into(), |c| {
                FrameComponent::read(c, &components)
            })?);
        }
        Ok(Self {
            precision,
            width,
            height,
            components,
        })
    }

    pub fn component(&self, id: u8) -> Option<&FrameComponent> {
        self.components.iter().find(|component| component.id == id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.3", semantics = "Table B.3")]
#[wire_scope(selectors, doc = "Huffman table destinations for this component.")]
pub struct ScanComponent {
    /// Csj names a component in the frame header.
    pub id: u8,
    /// Tdj selects the DC table.
    pub dc: TableId,
    /// Taj selects the AC table.
    pub ac: TableId,
}

impl ScanComponent {
    fn read(
        c: &mut impl ByteCursor,
        frame: &FrameHeader,
        previous: &[Self],
        blocks: &mut u16,
        baseline: bool,
        interleaved: bool,
    ) -> JpegResult<Self> {
        let f = Self::F;
        let id = c.try_map_u8(f.id, |id| {
            let component = frame
                .component(id)
                .ok_or_else(|| invalid("scan_component", id))?;
            if previous.iter().any(|v| v.id == id) {
                return Err(invalid("duplicate_scan_component", id));
            }
            if interleaved {
                *blocks +=
                    u16::from(component.horizontal.get()) * u16::from(component.vertical.get());
                if *blocks > MAX_INTERLEAVED_BLOCKS {
                    return Err(invalid("interleaved_blocks", *blocks));
                }
            }
            Ok(id)
        })?;
        let (dc, ac) = c.msb_fields::<1, _, _, JpegError, _>(f.selectors, |b| {
            Ok((
                b.try_map_bits(f.dc, 4, |v| TableId::huffman(v as u8, baseline))?,
                b.try_map_bits(f.ac, 4, |v| TableId::huffman(v as u8, baseline))?,
            ))
        })?;
        Ok(Self { id, dc, ac })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.3", semantics = "Table B.3")]
#[wire_transient(count, doc = "Ns counts the components in this scan.")]
#[wire_scope(component, doc = "One scan component selector and its entropy tables.")]
#[wire_scope(approximation, doc = "Successive approximation bit positions.")]
pub struct ScanHeader {
    #[wire(skip)]
    pub components: Vec<ScanComponent>,
    /// Ss is the first coefficient in zig-zag order.
    pub start: u8,
    /// Se is the inclusive last coefficient in zig-zag order.
    pub end: u8,
    /// Ah is the prior approximation bit position, zero on a first scan.
    pub high: u8,
    /// Al specifies the least significant coefficient bit sent by this scan.
    pub low: u8,
}

impl ScanHeader {
    pub(super) fn read(
        c: &mut impl ByteCursor,
        process: Marker,
        frame: &FrameHeader,
    ) -> JpegResult<Self> {
        let f = Self::F;
        let progressive = process == Marker::Sof2;
        let count = c.try_map_u8(f.count, |n| {
            if !(1..=MAX_SCAN_COMPONENTS).contains(&n) || n as usize > frame.components.len() {
                Err(invalid("scan_component_count", n))
            } else {
                Ok(n)
            }
        })?;
        let mut components = Vec::with_capacity(usize::from(count));
        let mut blocks = 0;
        for i in 0..count {
            components.push(c.scope_indexed(f.component, i.into(), |c| {
                ScanComponent::read(
                    c,
                    frame,
                    &components,
                    &mut blocks,
                    process == Marker::Sof0,
                    count > 1,
                )
            })?);
        }
        let start = c.try_map_u8(f.start, |v| {
            if v > LAST_COEFFICIENT || (v != 0 && (!progressive || count != 1)) {
                Err(invalid("spectral_start", v))
            } else {
                Ok(v)
            }
        })?;
        let end = c.try_map_u8(f.end, |v| {
            let valid = if !progressive {
                v == LAST_COEFFICIENT
            } else if start == 0 {
                v == 0
            } else {
                (start..=LAST_COEFFICIENT).contains(&v)
            };
            if valid {
                Ok(v)
            } else {
                Err(invalid("spectral_end", v))
            }
        })?;
        let (high, low) = c.msb_fields::<1, _, _, JpegError, _>(f.approximation, |b| {
            let limit = if progressive {
                MAX_SUCCESSIVE_APPROXIMATION
            } else {
                0
            };
            let high = b.try_map_bits(f.high, 4, |v| {
                if v as u8 <= limit {
                    Ok(v as u8)
                } else {
                    Err(invalid("approximation_high", v))
                }
            })?;
            let low = b.try_map_bits(f.low, 4, |v| {
                if v as u8 <= limit && (high == 0 || v as u8 + 1 == high) {
                    Ok(v as u8)
                } else {
                    Err(invalid("approximation_low", v))
                }
            })?;
            Ok((high, low))
        })?;
        Ok(Self {
            components,
            start,
            end,
            high,
            low,
        })
    }
}
