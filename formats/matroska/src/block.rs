//! RFC 9559 §10. Pass exactly the payload of a SimpleBlock or Block.
//! The enclosing element bounds the last frame in every lacing mode.
use std::ops::Range;

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

use crate::{MatroskaError, Result, vint};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Simple,
    Grouped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "matroska.lacing", spec = media_standards::RFC9559, clause = "10.3")]
pub enum Lacing {
    /// The block carries one frame and has no lace header.
    #[inspect(value = 0)]
    None,
    /// Each explicit frame length is a sum of Xiph lacing octets.
    #[inspect(value = 1)]
    Xiph,
    /// All frames have the same byte length.
    #[inspect(value = 2)]
    Fixed,
    /// An unsigned first size precedes signed differences between frame sizes.
    #[inspect(value = 3, label = "EBML")]
    Ebml,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "10.1", syntax = "10.2")]
#[wire(name = "matroska_block")]
#[wire_scope(
    flags,
    doc = "Block control octet, with additional keyframe and discardable flags for SimpleBlock."
)]
#[wire_scope(
    lace,
    syntax = "10.3",
    doc = "Frame count and any lengths required to separate the frames of a lace."
)]
#[wire_scope(
    length,
    syntax = "10.3.3",
    doc = "Unsigned size in bytes of the first frame of an EBML lace."
)]
#[wire_scope(
    delta,
    syntax = "10.3.3",
    doc = "Signed difference in bytes between successive frame sizes in an EBML lace."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Unused high flag bits reserved as zero, excluding the keyframe bit in a SimpleBlock."
)]
#[wire_transient(
    reserved_low,
    domain = Reserved,
    doc = "Low bit reserved as zero in a Block carried by a BlockGroup."
)]
#[wire_transient(
    frame_count_minus_one,
    domain = Numeric,
    syntax = "10.3",
    doc = "Number of frames in the lace minus one."
)]
#[wire_transient(
    xiph_size,
    domain = Numeric,
    syntax = "10.3.2",
    doc = "One term of a Xiph frame length, with 255 indicating another term follows."
)]
#[wire_opaque(
    coded_frame,
    doc = "Encoded frame bytes delimited by the lace or by the end of the block."
)]
pub struct Block {
    #[wire(
        domain = Identifier,
        rename = "track",
        doc = "Variable-size integer selecting the TrackNumber of the enclosed frames."
    )]
    pub track_number: u64,
    /// Signed offset of the first frame from the Cluster timestamp in Track Ticks.
    #[wire(domain = Numeric, semantics = "11.2")]
    pub timestamp: i16,
    /// Set for a keyframe in a SimpleBlock. BlockGroup uses the absence of references instead.
    #[wire(domain = Flag)]
    pub keyframe: Option<bool>,
    /// Indicates that the decoded frames are to be hidden during presentation.
    #[wire(domain = Flag)]
    pub invisible: bool,
    /// Selects a single frame or Xiph, fixed-size or EBML lacing for multiple frames.
    #[wire(values = Lacing, semantics = "10.3")]
    pub lacing: Lacing,
    /// A SimpleBlock with this flag may be dropped without affecting the decoding of subsequent blocks.
    #[wire(domain = Flag, semantics = "10.2")]
    pub discardable: Option<bool>,
    /// Half-open ranges within the block payload, including its header.
    #[wire(domain = Structure, rename = "frame", doc = "One frame within the block, in stored order.")]
    pub frames: Vec<Range<usize>>,
}

fn reserved(value: u64) -> Result<u64> {
    if value == 0 {
        Ok(0)
    } else {
        Err(MatroskaError::ReservedFlags)
    }
}

impl WireInspectWith<BlockKind> for Block {
    type Error = MatroskaError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, kind: BlockKind) -> Result<Self> {
        let f = Self::F;
        let total = c.remaining();
        let track_number = vint::read(c, f.track_number, 8, |integer| {
            let v = integer.data;
            if v == 0 {
                Err(MatroskaError::TrackZero)
            } else {
                Ok(v)
            }
        })?;
        let timestamp = c.i16_be(f.timestamp)?;
        let simple = kind == BlockKind::Simple;
        let (keyframe, invisible, lacing, discardable) = c
            .msb_fields::<1, _, _, MatroskaError, _>(f.flags, |b| {
                let key = if simple {
                    Some(b.bit(f.keyframe)?)
                } else {
                    None
                };
                b.try_map_bits(f.reserved, if simple { 3 } else { 4 }, reserved)?;
                let invisible = b.bit(f.invisible)?;
                let lacing = match b.u8_bits(f.lacing, 2)? {
                    0 => Lacing::None,
                    1 => Lacing::Xiph,
                    2 => Lacing::Fixed,
                    _ => Lacing::Ebml,
                };
                let discardable = if simple {
                    Some(b.bit(f.discardable)?)
                } else {
                    b.try_map_bits(f.reserved_low, 1, reserved)?;
                    None
                };
                Ok((key, invisible, lacing, discardable))
            })?;

        let lengths = frame_lengths(c, lacing)?;
        let mut frames = Vec::with_capacity(lengths.len());
        for (index, len) in lengths.into_iter().enumerate() {
            let start = total - c.remaining();
            c.scope_indexed(f.frames, index as u32, |frame| {
                frame.advance(f.coded_frame, len)
            })?;
            frames.push(start..total - c.remaining());
        }
        Ok(Self {
            track_number,
            timestamp,
            keyframe,
            invisible,
            lacing,
            discardable,
            frames,
        })
    }
}

impl WireDecodeWith<BlockKind> for Block {
    type Error = MatroskaError;
    fn decode_with<B: Buf + Clone>(r: &mut ByteReader<B>, kind: BlockKind) -> Result<Self> {
        Self::decode_wire_with(r, kind)
    }
}

// The count is an octet, but each Xiph size uses unbounded continuation
// bytes. Charge those bytes across the whole block before processing them.
const XIPH_HEADER_LIMIT: usize = 1 << 20;

fn frame_lengths<C: ByteCursor>(c: &mut C, lacing: Lacing) -> Result<Vec<usize>> {
    if lacing == Lacing::None {
        return Ok(vec![c.remaining()]);
    }
    let f = Block::F;
    let bytes = c.remaining().saturating_sub(1);
    let count = usize::from(c.try_map_u8(f.frame_count_minus_one, |v| {
        if v == 0 {
            return Err(MatroskaError::SingleFrameLace);
        }
        let count = usize::from(v) + 1;
        if lacing == Lacing::Fixed && !bytes.is_multiple_of(count) {
            return Err(MatroskaError::UnevenLace { bytes, count });
        }
        Ok(v)
    })?) + 1;
    if lacing == Lacing::Fixed {
        return Ok(vec![bytes / count; count]);
    }
    let mut budget = XIPH_HEADER_LIMIT;
    let mut lengths = Vec::with_capacity(count);
    let mut declared = 0;
    for index in 0..count - 1 {
        let previous = lengths.last().copied().unwrap_or(0usize);
        let len = c.scope_indexed(f.lace, index as u32, |c| -> Result<usize> {
            let remaining = c.remaining();
            let checked = |v: u64, header: usize| {
                if v > remaining.saturating_sub(declared).saturating_sub(header) as u64 {
                    return Err(MatroskaError::LaceSize { index });
                }
                Ok(v)
            };
            let len = if lacing == Lacing::Xiph {
                let mut len = 0;
                for part in 0.. {
                    if budget == 0 {
                        return Err(MatroskaError::LaceBudget {
                            limit: XIPH_HEADER_LIMIT,
                        });
                    }
                    budget -= 1;
                    let byte = c.u8_indexed(f.xiph_size, part)?;
                    len += u64::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
                checked(len, remaining - c.remaining())?
            } else if index == 0 {
                vint::read(c, f.length, 8, |v| checked(v.data, v.octets()))?
            } else {
                vint::read(c, f.delta, 8, |v| {
                    // Signed VINT bias is determined by the encoded width.
                    let delta = v.data as i64 - ((1i64 << (v.data_bits() - 1)) - 1);
                    let next = (previous as u64)
                        .checked_add_signed(delta)
                        .ok_or(MatroskaError::LaceSize { index })?;
                    checked(next, v.octets())
                })?
            };
            Ok(len as usize)
        })?;
        declared += len;
        lengths.push(len);
    }
    lengths.push(
        c.remaining()
            .checked_sub(declared)
            .ok_or(MatroskaError::LaceSize { index: count - 1 })?,
    );
    Ok(lengths)
}
