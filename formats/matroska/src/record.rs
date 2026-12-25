//! A record is either a structural boundary (Segment, Tracks, Cluster)
//! or one whole, sized child of those elements. This keeps large files
//! incremental without a second EBML scanner or a document-sized tree.
use std::ops::Range;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

use crate::{
    Block, BlockKind, Document, ElementHeader, Info, MatroskaError, Result, SizeLimit, Track,
    document,
    element::{CLUSTER, SEGMENT},
    fields::*,
    track,
};

pub(crate) const EBML: u32 = 0x1a45dfa3;
pub(crate) const INFO: u32 = 0x1549a966;
pub(crate) const TRACKS: u32 = 0x1654ae6b;
pub(crate) const TRACK: u32 = 0xae;
pub(crate) const TIMESTAMP: u32 = 0xe7;
pub(crate) const SIMPLE_BLOCK: u32 = 0xa3;
pub(crate) const BLOCK_GROUP: u32 = 0xa0;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Header(Document),
    Segment,
    Info(Info),
    Tracks,
    Track(Box<Track>),
    Cluster,
    Timestamp(u64),
    Frames(Frames),
    Void,
    Crc32(u32),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frames {
    pub block: Block,
    /// Relative to the enclosing SimpleBlock or BlockGroup body.
    pub block_offset: usize,
    pub duration_ticks: Option<u64>,
    pub references: Vec<i64>,
    pub discard_padding_ns: i64,
    /// Optional data relative to the same body as block_offset.
    pub codec_state: Option<Range<usize>>,
    pub additions: Vec<crate::Addition>,
}

impl Frames {
    pub fn is_keyframe(&self) -> bool {
        self.block.keyframe.unwrap_or(self.references.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1")]
#[wire(name = "matroska_record")]
#[wire_scope(header, direct_only, spec = media_standards::RFC8794, syntax = "5", syntax = "6", doc = "EBML identifier and size of the Matroska element.")]
#[wire_scope(body, doc = "Element data following the identifier and size.")]
#[wire_scope(
    block,
    syntax = "5.1.3.4",
    syntax = "10.2",
    doc = "A SimpleBlock with its track, relative timestamp, flags and frame data."
)]
#[wire_transient(
    timestamp,
    semantics = "5.1.3.1",
    doc = "Cluster presentation timestamp in Segment Ticks."
)]
#[wire_transient(void, direct_only, spec = media_standards::RFC8794, syntax = "11.3.2", doc = "Padding bytes occupying space that readers can ignore.")]
#[wire_transient(crc32, direct_only, spec = media_standards::RFC8794, syntax = "11.3.1", doc = "CRC-32 over the parent element data excluding the CRC-32 element itself.")]
pub struct Record {
    #[wire(skip)]
    pub header: ElementHeader,
    #[wire(skip)]
    pub header_len: usize,
    #[wire(skip)]
    pub value: Value,
}

impl WireInspectWith<SizeLimit> for Record {
    type Error = MatroskaError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, limit: SizeLimit) -> Result<Self> {
        let f = Self::F;
        let before = c.remaining();
        let header = c.scope(f.header, |c| ElementHeader::read(c, limit.0))?;
        let header_len = before - c.remaining();
        let value = match header.id {
            SEGMENT => Value::Segment,
            TRACKS => Value::Tracks,
            CLUSTER => Value::Cluster,
            id => c.sub_bytes(f.body, header.known_length()?, |v| -> Result<Value> {
                let data = match id {
                    EBML => Value::Header(document::document(v)?),
                    INFO => Value::Info(document::info(v, limit.0)?),
                    TRACK => Value::Track(Box::new(track::track(v, limit.0)?)),
                    TIMESTAMP => Value::Timestamp(unsigned(v, f.timestamp, id)?),
                    SIMPLE_BLOCK => Value::Frames(Frames {
                        block: v
                            .scope(f.block, |v| Block::decode_wire_with(v, BlockKind::Simple))?,
                        block_offset: 0,
                        duration_ticks: None,
                        references: Vec::new(),
                        discard_padding_ns: 0,
                        codec_state: None,
                        additions: Vec::new(),
                    }),
                    BLOCK_GROUP => Value::Frames(group(v, limit.0)?),
                    0xec => {
                        v.advance(f.void, v.remaining())?;
                        Value::Void
                    }
                    0xbf => Value::Crc32(v.u32_le(f.crc32)?),
                    _ => {
                        extension(v)?;
                        Value::Other
                    }
                };
                finish(v)?;
                Ok(data)
            })?,
        };
        Ok(Self {
            header,
            header_len,
            value,
        })
    }
}

impl WireDecodeWith<SizeLimit> for Record {
    type Error = MatroskaError;
    fn decode_with<B: Buf + Clone>(r: &mut ByteReader<B>, limit: SizeLimit) -> Result<Self> {
        Self::decode_wire_with(r, limit)
    }
}

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.3.5")]
#[wire(name = "matroska_block_group")]
#[wire_scope(
    block,
    semantics = "5.1.3.5.1",
    doc = "Frame data and block header associated with the metadata in this group."
)]
#[wire_transient(
    block_duration,
    semantics = "5.1.3.5.3",
    doc = "Duration of the block in Track Ticks."
)]
#[wire_transient(
    reference_block,
    semantics = "5.1.3.5.5",
    doc = "Relative timestamp of a required block in Track Ticks. Zero denotes an unspecified dependency."
)]
#[wire_transient(
    discard_padding,
    semantics = "5.1.3.5.7",
    doc = "Nanoseconds of padding to remove after decoding, positive at the end and negative at the beginning."
)]
#[wire_transient(
    codec_state,
    semantics = "5.1.3.5.6",
    doc = "New codec initialization state effective from this block."
)]
#[wire_scope(
    block_additions,
    semantics = "5.1.3.5.2",
    doc = "Collection of supplementary data items associated with the block."
)]
struct Group;

fn group(c: &mut impl ByteCursor, max: u8) -> Result<Frames> {
    let f = Group::F;
    let (mut data, mut duration, mut padding, mut state, mut additions) =
        (None, None, None, None, None);
    let mut references = Vec::new();
    children(c, max, |id, range, v| {
        match id {
            0xa1 => {
                let block = v.scope(f.block, |b| Block::decode_wire_with(b, BlockKind::Grouped))?;
                once(&mut data, id, (block, range.start))?;
            }
            0x9b => once(&mut duration, id, unsigned(v, f.block_duration, id)?)?,
            0xfb => references.push(signed(v, f.reference_block, id)?),
            0x75a2 => once(&mut padding, id, signed(v, f.discard_padding, id)?)?,
            0xa4 => {
                v.advance(f.codec_state, range.len())?;
                once(&mut state, id, range)?;
            }
            0x75a1 => {
                let items = v.scope(f.block_additions, |v| {
                    crate::wrappers::additions(v, max, range.start)
                })?;
                once(&mut additions, id, items)?;
            }
            _ => extension(v)?,
        }
        Ok(())
    })?;
    let (block, block_offset) = required(data, 0xa1)?;
    Ok(Frames {
        block,
        block_offset,
        duration_ticks: duration,
        references,
        discard_padding_ns: padding.unwrap_or(0),
        codec_state: state,
        additions: additions.unwrap_or_default(),
    })
}
