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

pub(super) const GROUP_BLOCK: u32 = 0xa1;
pub(super) const BLOCK_DURATION: u32 = 0x9b;
pub(super) const REFERENCE_BLOCK: u32 = 0xfb;
pub(super) const DISCARD_PADDING: u32 = 0x75a2;
pub(super) const CODEC_STATE: u32 = 0xa4;
pub(super) const BLOCK_ADDITIONS: u32 = 0x75a1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::RFC9559,syntax="5.1.3.1",name="matroska_cluster_timestamp")]
pub struct ClusterTimestamp {
    #[wire(
        domain = Numeric,
        rename = "timestamp",
        doc = "Cluster presentation timestamp in Segment Ticks."
    )]
    pub ticks: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Header(Document),
    Segment,
    Info(Info),
    Tracks,
    Track(Box<Track>),
    Cluster,
    Timestamp(ClusterTimestamp),
    Frames(Frames),
    Void,
    Crc32(u32),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.3.5")]
#[wire(name = "matroska_block_group")]
pub struct Frames {
    #[wire(
        domain = Structure,
        semantics = "5.1.3.5.1",
        doc = "Frame data and block header associated with this metadata."
    )]
    pub block: Block,
    #[wire(
        domain = Numeric,
        rename = "block_duration",
        semantics = "5.1.3.5.3",
        doc = "Duration of the block in Track Ticks."
    )]
    pub duration_ticks: Option<u64>,
    #[wire(
        domain = Numeric,
        rename = "reference_block",
        semantics = "5.1.3.5.5",
        doc = "Relative timestamp of a required block in Track Ticks. Zero denotes an unspecified dependency."
    )]
    pub references: Vec<i64>,
    #[wire(
        domain = Numeric,
        rename = "discard_padding",
        semantics = "5.1.3.5.7",
        doc = "Nanoseconds of padding to remove after decoding, positive at the end and negative at the beginning."
    )]
    pub discard_padding_ns: i64,
    #[wire(
        domain = Opaque,
        semantics = "5.1.3.5.6",
        doc = "New codec initialization state effective from this block."
    )]
    pub codec_state: Option<Range<usize>>,
    #[wire(
        domain = Structure,
        rename = "block_additions",
        semantics = "5.1.3.5.2",
        doc = "Collection of supplementary data items associated with the block."
    )]
    pub additions: Vec<crate::Addition>,
    /// Physical offset in the enclosing SimpleBlock or BlockGroup body.
    #[wire(skip)]
    pub block_offset: usize,
}

impl Frames {
    pub fn is_keyframe(&self) -> bool {
        self.block.keyframe.unwrap_or(self.references.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1")]
#[wire(name = "matroska_record")]
#[wire_scope(
    block,
    syntax = "5.1.3.4",
    syntax = "10.2",
    doc = "A SimpleBlock with its track, relative timestamp, flags and frame data."
)]
#[wire_transient(void, domain = Reserved, direct_only, spec = media_standards::RFC8794, syntax = "11.3.2", doc = "Padding bytes occupying space that readers can ignore.")]
pub struct Record {
    #[wire(domain = Structure, direct_only, spec = media_standards::RFC8794, syntax = "5", syntax = "6", doc = "EBML identifier and size of the Matroska element.")]
    pub header: ElementHeader,
    #[wire(skip)]
    pub header_len: usize,
    #[wire(
        domain = Structure,
        rename = "body",
        doc = "Element data following the identifier and size."
    )]
    pub value: Value,
    /// Supplemental children in wire order, with offsets relative to the record body.
    #[wire(skip)]
    pub extras: Vec<ExtraElement>,
}

impl WireInspectWith<SizeLimit> for Record {
    type Error = MatroskaError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, limit: SizeLimit) -> Result<Self> {
        let f = Self::F;
        let before = c.remaining();
        let header = c.scope(f.header, |c| ElementHeader::read(c, limit.0))?;
        let header_len = before - c.remaining();
        let mut extras = Vec::new();
        let mut context = Children::new(
            if header.id == EBML { 8 } else { limit.0 },
            header,
            &mut extras,
        );
        let value = match header.id {
            SEGMENT => Value::Segment,
            TRACKS => Value::Tracks,
            CLUSTER => Value::Cluster,
            id => c.sub_bytes(f.value, header.known_length()?, |v| -> Result<Value> {
                let data = match id {
                    EBML => Value::Header(document::document(v, &mut context)?),
                    INFO => Value::Info(document::info(v, &mut context)?),
                    TRACK => Value::Track(Box::new(track::track(v, &mut context)?)),
                    TIMESTAMP => Value::Timestamp(ClusterTimestamp {
                        ticks: unsigned(v, ClusterTimestamp::F.ticks, id)?,
                    }),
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
                    BLOCK_GROUP => Value::Frames(group(v, &mut context)?),
                    VOID_ID => {
                        v.advance(f.void, v.remaining())?;
                        Value::Void
                    }
                    CRC32_ID => Value::Crc32(v.u32_le(ExtraElement::F.crc32)?),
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
            extras,
        })
    }
}

impl WireDecodeWith<SizeLimit> for Record {
    type Error = MatroskaError;
    fn decode_with<B: Buf + Clone>(r: &mut ByteReader<B>, limit: SizeLimit) -> Result<Self> {
        Self::decode_wire_with(r, limit)
    }
}

fn group(c: &mut impl ByteCursor, context: &mut Children) -> Result<Frames> {
    let f = Frames::F;
    let (mut data, mut duration, mut padding, mut state, mut additions) =
        (None, None, None, None, None);
    let mut references = Vec::new();
    context.read(c, |id, range, v, child| {
        match id {
            GROUP_BLOCK => {
                let block = v.scope(f.block, |b| Block::decode_wire_with(b, BlockKind::Grouped))?;
                once(&mut data, id, (block, range.start))?;
            }
            BLOCK_DURATION => once(&mut duration, id, unsigned(v, f.duration_ticks, id)?)?,
            REFERENCE_BLOCK => references.push(signed(v, f.references, id)?),
            DISCARD_PADDING => once(&mut padding, id, signed(v, f.discard_padding_ns, id)?)?,
            CODEC_STATE => {
                v.advance(f.codec_state, range.len())?;
                once(&mut state, id, range)?;
            }
            BLOCK_ADDITIONS => {
                let items = v.scope(f.additions, |v| crate::wrappers::additions(v, child))?;
                once(&mut additions, id, items)?;
            }
            _ => child.extension(v)?,
        }
        Ok(())
    })?;
    let (block, block_offset) = required(data, GROUP_BLOCK)?;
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
