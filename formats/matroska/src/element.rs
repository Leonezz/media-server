use bytes::Buf;
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect, WireSchema};

use crate::{MatroskaError, Result, vint};

pub(crate) const SEGMENT: u32 = 0x18538067;
pub(crate) const CLUSTER: u32 = 0x1f43b675;

/// A prefix only. The payload starts at the first remaining byte. The
/// element ID includes its marker, and its data size does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC8794, syntax = "5", syntax = "6")]
#[wire(name = "matroska_element_header")]
#[wire_scope(element_id, reference(spec = media_standards::RFC9559, role = constraint, clause = "4.2"), doc = "Element type identifier, including its variable-size integer marker bit.")]
#[wire_scope(
    data_size,
    semantics = "6.2",
    doc = "Byte length of the element data, with all data bits set denoting an unknown length where permitted."
)]
pub struct ElementHeader {
    #[wire(skip)]
    pub id: u32,
    #[wire(skip)]
    pub size: Option<u64>,
}

impl ElementHeader {
    pub(crate) fn known_length(self) -> Result<usize> {
        let value = self
            .size
            .ok_or(MatroskaError::UnknownSize { id: self.id })?;
        usize::try_from(value).map_err(|_| MatroskaError::Invalid { id: self.id })
    }
}

impl WireInspect for ElementHeader {
    type Error = MatroskaError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self> {
        Self::read(c, 8)
    }
}

impl ElementHeader {
    pub(crate) fn read<C: ByteCursor>(c: &mut C, max_size_width: u8) -> Result<Self> {
        let f = Self::F;
        let id = vint::read(c, f.element_id, 4, |v, bits| {
            let marker = 1u64 << bits;
            let id = marker | v;
            // One-byte ID 0x80 is legal. All-ones data is reserved at
            // every width, so 0x407f is the shortest encoding of 127.
            if v == marker - 1 || (bits > 7 && v < (marker >> 7) - 1) {
                return Err(MatroskaError::ElementId { id: id as u32 });
            }
            Ok(id)
        })? as u32;
        let mut unknown = false;
        let size = vint::read(c, f.data_size, max_size_width, |v, bits| {
            unknown = v == (1u64 << bits) - 1;
            if unknown && !matches!(id, SEGMENT | CLUSTER) {
                return Err(MatroskaError::UnknownSize { id });
            }
            Ok(v)
        })?;
        Ok(Self {
            id,
            size: (!unknown).then_some(size),
        })
    }
}

impl WireDecode for ElementHeader {
    type Error = MatroskaError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> Result<Self> {
        Self::decode_wire(r)
    }
}
