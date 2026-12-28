//! Quantization and Huffman table definitions, T.81 B.2.4.1–2.
use wire_codec::{BitCursor, ByteCursor, InspectLabel, WireSchema};

use crate::error::{JpegError, JpegResult, invalid};

pub(crate) const BLOCK_LEN: usize = 64;
pub(crate) const DESTINATIONS: usize = 4;
const BASELINE_HUFFMAN_DESTINATIONS: u8 = 2;
const CODE_LENGTHS: usize = 16;
const MAX_SYMBOLS: usize = 256;

/// Destination in a set of quantization, DC or AC tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableId(u8);

impl InspectLabel for TableId {}

impl TableId {
    pub fn index(self) -> usize {
        usize::from(self.0)
    }

    pub(super) fn huffman(raw: u8, baseline: bool) -> JpegResult<Self> {
        if baseline && raw >= BASELINE_HUFFMAN_DESTINATIONS {
            return Err(invalid("baseline_huffman_destination", raw));
        }
        Self::try_from(raw)
    }
}

impl TryFrom<u8> for TableId {
    type Error = JpegError;
    fn try_from(raw: u8) -> JpegResult<Self> {
        if usize::from(raw) < DESTINATIONS {
            Ok(Self(raw))
        } else {
            Err(invalid("table_destination", raw))
        }
    }
}

impl From<TableId> for u8 {
    fn from(id: TableId) -> Self {
        id.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "jpeg.quantizer_precision", spec = media_standards::T81_1992, clause = "Table B.4")]
pub enum QuantizerPrecision {
    /// Eight-bit elements.
    Eight = 0,
    /// Sixteen-bit elements in big-endian order.
    Sixteen = 1,
}

impl TryFrom<u8> for QuantizerPrecision {
    type Error = JpegError;
    fn try_from(raw: u8) -> JpegResult<Self> {
        match raw {
            v if v == Self::Eight as u8 => Ok(Self::Eight),
            v if v == Self::Sixteen as u8 => Ok(Self::Sixteen),
            _ => Err(invalid("quantizer_precision", raw)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.4.1", semantics = "Table B.4")]
#[wire_scope(selector, doc = "Element precision and quantizer destination.")]
#[wire_scope(element, doc = "Quantization element at a zig-zag position.")]
pub struct QuantizationTable {
    /// Pq selects the width of each transmitted value.
    #[wire(values = QuantizerPrecision)]
    pub precision: QuantizerPrecision,
    /// Tq selects the destination for the entire table.
    pub destination: TableId,
    /// Qk in transmitted zig-zag order.
    pub values: [u16; BLOCK_LEN],
}

impl QuantizationTable {
    pub(super) fn read(c: &mut impl ByteCursor) -> JpegResult<Self> {
        let f = Self::F;
        let (precision, destination) = c.msb_fields::<1, _, _, JpegError, _>(f.selector, |b| {
            let precision =
                b.try_map_bits(f.precision, 4, |v| QuantizerPrecision::try_from(v as u8))?;
            let destination = b.try_map_bits(f.destination, 4, |v| TableId::try_from(v as u8))?;
            Ok((precision, destination))
        })?;
        let mut values = [0; BLOCK_LEN];
        for (k, value) in values.iter_mut().enumerate() {
            *value = c.scope_indexed(f.element, k as u32, |c| {
                let nonzero = |n: u16| {
                    if n == 0 {
                        Err(invalid("quantizer", n))
                    } else {
                        Ok(n)
                    }
                };
                match precision {
                    QuantizerPrecision::Eight => c.try_map_u8(f.values, |v| nonzero(v.into())),
                    QuantizerPrecision::Sixteen => c.try_map_u16_be(f.values, nonzero),
                }
            })?;
        }
        Ok(Self {
            precision,
            destination,
            values,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "jpeg.huffman_class", spec = media_standards::T81_1992, clause = "Table B.5")]
pub enum HuffmanClass {
    /// DC difference magnitude categories.
    Dc = 0,
    /// AC run and magnitude codes.
    Ac = 1,
}

impl TryFrom<u8> for HuffmanClass {
    type Error = JpegError;
    fn try_from(raw: u8) -> JpegResult<Self> {
        match raw {
            v if v == Self::Dc as u8 => Ok(Self::Dc),
            v if v == Self::Ac as u8 => Ok(Self::Ac),
            _ => Err(invalid("huffman_class", raw)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.4.2", semantics = "Table B.5")]
#[wire_scope(selector, doc = "Entropy table class and destination.")]
#[wire_scope(
    length,
    doc = "Histogram entry for a code length, starting at one bit."
)]
#[wire_scope(entry, doc = "One value in canonical order.")]
pub struct HuffmanTable {
    /// Tc selects DC or AC coding.
    #[wire(values = HuffmanClass)]
    pub class: HuffmanClass,
    /// Th selects a destination within that class.
    pub destination: TableId,
    /// Li counts the symbols of each code length from one to sixteen.
    pub counts: [u8; CODE_LENGTHS],
    /// Vi,j are the values in increasing code length and code order.
    pub symbols: Vec<u8>,
}

impl HuffmanTable {
    pub(super) fn read(c: &mut impl ByteCursor) -> JpegResult<Self> {
        let f = Self::F;
        let (class, destination) = c.msb_fields::<1, _, _, JpegError, _>(f.selector, |b| {
            let class = b.try_map_bits(f.class, 4, |v| HuffmanClass::try_from(v as u8))?;
            let destination = b.try_map_bits(f.destination, 4, |v| TableId::try_from(v as u8))?;
            Ok((class, destination))
        })?;
        let mut counts = [0; CODE_LENGTHS];
        let mut total = 0;
        let mut slots = 1u32;
        for (i, count) in counts.iter_mut().enumerate() {
            *count = c.scope_indexed(f.length, i as u32, |c| {
                c.try_map_u8(f.counts, |n| {
                    // C.1 reserves the all-ones code at every depth.
                    slots *= 2;
                    if u32::from(n) >= slots {
                        return Err(invalid("huffman_code_count", n));
                    }
                    slots -= u32::from(n);
                    total += usize::from(n);
                    if total > MAX_SYMBOLS || (i + 1 == CODE_LENGTHS && total == 0) {
                        return Err(invalid("huffman_symbol_count", total as u64));
                    }
                    Ok(n)
                })
            })?;
        }
        let mut symbols = Vec::with_capacity(total);
        for j in 0..total {
            symbols.push(c.scope_indexed(f.entry, j as u32, |c| c.u8(f.symbols))?);
        }
        Ok(Self {
            class,
            destination,
            counts,
            symbols,
        })
    }
}
