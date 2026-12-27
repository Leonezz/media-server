//! RFC 9639 §8. Decode through the last-block flag. No stream marker
//! is present in an ISO FLAC configuration record. An enclosing reader
//! decides whether the suffix is audio or an error.
mod block;
use crate::{CueSheet, FlacError, Picture, PictureType, Speaker, StreamInfo, VorbisComment};
pub use block::{
    Application, BlockType, MetadataBlock, ReservedBlock, ReservedBlockType, SeekPoint,
};
use bytes::Buf;
use std::fmt;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, LengthPrefix, StructSchema, WireCodecError,
    WireDecode, WireEncode, WireInspect, WireSchema,
};
use yams_diagnostics::{ContextError, Diagnostic, frame};

const HEADER_BYTES: usize = 4;
const LAST_FLAG: u8 = 0x80;
pub(crate) const MAX_BLOCK_BYTES: usize = (1 << 24) - 1;
// The format limits each block but not their aggregate size or count.
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_BLOCKS: usize = 4096;

/// Native metadata without the four-byte stream marker. Decoding accepts at
/// most 4096 blocks and 64 MiB including the block headers. Use prefix mode
/// when audio follows, and exact mode for a bounded configuration record.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="flac_metadata",spec=media_standards::RFC9639,syntax="8",doc="A complete FLAC metadata sequence without the stream marker.")]
#[wire_scope(blocks, local, doc = "One metadata block in physical order.")]
#[wire_scope(
    header,
    syntax = "8.1",
    doc = "Final-block indicator and 7-bit selector."
)]
#[wire_transient(is_last, syntax = "8.1", doc = "Set only on the final block.")]
#[wire_transient(block_type,values=BlockType,syntax="8.1",doc="Metadata payload selector.")]
#[wire_transient(
    length,
    syntax = "8.1",
    unit = "bytes",
    doc = "Payload length excluding the four-byte header."
)]
#[wire_transient(padding, syntax = "8.3", doc = "Zero-valued padding bytes.")]
#[wire_opaque(
    reserved,
    rename = "data",
    syntax = "8.1",
    doc = "Payload of a reserved metadata block."
)]
pub struct Metadata {
    /// The mandatory first block supplies the stream-wide properties.
    stream_info: StreamInfo,
    /// Remaining blocks in original order, indexed from one on the wire.
    #[wire(rename = "payload")]
    additional_blocks: Vec<MetadataBlock>,
}
impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metadata")
            .field("blocks", &(self.additional_blocks.len() + 1))
            .field("channels", &self.stream_info.channels())
            .finish_non_exhaustive()
    }
}
impl Metadata {
    pub const fn stream_info(&self) -> &StreamInfo {
        &self.stream_info
    }
    pub fn additional_blocks(&self) -> &[MetadataBlock] {
        &self.additional_blocks
    }
    pub fn vorbis_comment(&self) -> Option<&VorbisComment> {
        self.additional_blocks.iter().find_map(|block| match block {
            MetadataBlock::VorbisComment(v) => Some(v),
            _ => None,
        })
    }
    /// Evaluate the layout only for audio use. An ambiguous mask never
    /// prevents structural inspection or byte-exact metadata extraction.
    pub fn channel_layout(&self) -> Result<Vec<Speaker>, FlacError> {
        let format = self.stream_info.audio_format()?;
        let mask = self
            .vorbis_comment()
            .map(VorbisComment::channel_mask)
            .transpose()?
            .flatten();
        format.channel_layout(mask)
    }
    fn read_block<C: ByteCursor, T>(
        c: &mut C,
        offset: usize,
        previous: Option<&[MetadataBlock]>,
        read: impl FnOnce(&mut C::Sub, BlockType) -> Result<T, FlacError>,
    ) -> Result<(bool, T), FlacError> {
        let f = Self::F;
        let index = previous.map_or(0, |blocks| blocks.len() + 1);
        c.scope_indexed(f.blocks, index as u32, |c| {
            let (last, kind) = c.msb_fields::<1, _, _, FlacError, _>(f.header, |b| {
                let last = b.try_map_bit(f.is_last, |last| {
                    if !last && index + 1 == MAX_BLOCKS {
                        return Err(FlacError::MetadataCount(MAX_BLOCKS));
                    }
                    Ok(last)
                })?;
                let kind = b.try_map_bits(f.block_type, 7, |code| {
                    let kind = BlockType::try_from(code as u8)?;
                    match previous {
                        None if kind != BlockType::StreamInfo => {
                            return Err(FlacError::MetadataFirst(kind));
                        }
                        Some(_) if kind == BlockType::StreamInfo => {
                            return Err(FlacError::MetadataDuplicate(kind));
                        }
                        Some(blocks)
                            if matches!(kind, BlockType::SeekTable | BlockType::VorbisComment)
                                && blocks.iter().any(|block| block.kind() == kind) =>
                        {
                            return Err(FlacError::MetadataDuplicate(kind));
                        }
                        _ => {}
                    }
                    Ok(kind)
                })?;
                Ok((last, kind))
            })?;
            let field = if previous.is_none() {
                f.stream_info
            } else {
                f.additional_blocks
            };
            let data = c.try_length_prefixed(
                f.length,
                LengthPrefix::U24Be,
                field,
                |len| {
                    // offset has already passed the aggregate limit check on the preceding block.
                    if offset + HEADER_BYTES + len > MAX_METADATA_BYTES {
                        return Err(FlacError::MetadataBytes(MAX_METADATA_BYTES));
                    }
                    let valid = match kind {
                        BlockType::StreamInfo => len == StreamInfo::LEN,
                        BlockType::Application => len >= Application::ID_LEN,
                        BlockType::SeekTable => len.is_multiple_of(SeekPoint::LEN),
                        _ => true,
                    };
                    if !valid {
                        return Err(FlacError::MetadataLength { kind, len });
                    }
                    Ok(())
                },
                |sub| {
                    let value = read(sub, kind)?;
                    if sub.has_remaining() {
                        return Err(WireCodecError::TrailingBytes(sub.remaining()).into());
                    }
                    Ok(value)
                },
            )?;
            Ok((last, data))
        })
        .map_err(|source: FlacError| {
            let reason = source.diagnostic();
            ContextError::with_frame(
                source,
                frame!("flac.read_metadata_block", index, offset).with_reason(reason),
            )
            .into_variant(FlacError::ReadMetadataBlock)
        })
    }

    fn extra(
        c: &mut impl ByteCursor,
        kind: BlockType,
        previous: &[MetadataBlock],
    ) -> Result<MetadataBlock, FlacError> {
        Ok(match kind {
            BlockType::StreamInfo => return Err(FlacError::MetadataDuplicate(kind)),
            BlockType::Padding => MetadataBlock::Padding(c.try_map_bytes(
                Self::F.padding,
                c.remaining(),
                |bytes| {
                    if bytes.iter().any(|&b| b != 0) {
                        Err(FlacError::MetadataPadding)
                    } else {
                        Ok(bytes.len())
                    }
                },
            )?),
            BlockType::Application => {
                MetadataBlock::Application(c.scope(Application::SCHEMA.root, Application::read)?)
            }
            BlockType::SeekTable => MetadataBlock::SeekTable(SeekPoint::table(c)?),
            BlockType::VorbisComment => MetadataBlock::VorbisComment(
                c.scope(VorbisComment::SCHEMA.root, VorbisComment::decode_wire)?,
            ),
            BlockType::CueSheet => {
                MetadataBlock::CueSheet(c.scope(CueSheet::SCHEMA.root, CueSheet::decode_wire)?)
            }
            BlockType::Picture => MetadataBlock::Picture(c.scope(Picture::SCHEMA.root, |c| {
                Picture::read(c, |ty| {
                    if matches!(ty, PictureType::Icon | PictureType::PngIcon)
                        && previous
                            .iter()
                            .any(|b| matches!(b,MetadataBlock::Picture(p) if p.picture_type()==ty))
                    {
                        return Err(FlacError::DuplicateIcon(ty));
                    }
                    Ok(())
                })
            })?),
            BlockType::Reserved(code) => MetadataBlock::Reserved(ReservedBlock::new(
                code,
                c.remaining_bytes(Self::F.reserved),
            )),
        })
    }
}

impl WireInspect for Metadata {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, FlacError> {
        let start = c.remaining();
        let (mut last, stream_info) =
            Self::read_block(c, 0, None, |sub, _| StreamInfo::decode_wire(sub))?;
        let mut additional_blocks = Vec::new();
        while !last {
            let offset = start - c.remaining();
            let (end, block) =
                Self::read_block(c, offset, Some(&additional_blocks), |sub, kind| {
                    Self::extra(sub, kind, &additional_blocks)
                })?;
            additional_blocks.push(block);
            last = end;
        }
        Ok(Self {
            stream_info,
            additional_blocks,
        })
    }
}
impl WireDecode for Metadata {
    type Error = FlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, FlacError> {
        Self::decode_wire(c)
    }
}

fn write_block(
    w: &mut ByteWriter<'_>,
    kind: BlockType,
    last: bool,
    payload: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), FlacError>,
) -> Result<(), FlacError> {
    w.write_u8(u8::from(kind) | if last { LAST_FLAG } else { 0 });
    w.try_with_u24_be_len(payload)?;
    Ok(())
}
impl WireEncode for Metadata {
    type Error = FlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        w.transaction(|w| {
            let blocks = &self.additional_blocks;
            write_block(w, BlockType::StreamInfo, blocks.is_empty(), |w| {
                self.stream_info.encode(w)
            })?;
            for (i, block) in blocks.iter().enumerate() {
                write_block(w, block.kind(), i + 1 == blocks.len(), |w| block.write(w))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod limits {
    use super::*;
    use wire_codec::{NodeStatus, WireInspectWith};
    use yams_diagnostics::DiagnosticReport;

    // Exercise the real aggregate guard at its boundary without a 64 MiB fixture.
    struct Offset(usize);
    impl WireInspectWith<Offset> for MetadataBlock {
        type Error = FlacError;
        const SCHEMA: &'static StructSchema = &Metadata::SCHEMA;
        fn decode_wire_with<C: ByteCursor>(c: &mut C, offset: Offset) -> Result<Self, Self::Error> {
            Metadata::read_block(c, offset.0, Some(&[]), |sub, k| {
                Metadata::extra(sub, k, &[])
            })
            .map(|(_, value)| value)
        }
    }

    #[test]
    fn aggregate_check_includes_headers_before_requesting_payload() {
        let raw = b"\x81\0\0\x01\0";
        let read = |offset| {
            let mut c = ByteReader::new(&raw[..]);
            let result = MetadataBlock::decode_wire_with(&mut c, Offset(offset));
            (result, c.remaining())
        };
        let start = MAX_METADATA_BYTES - raw.len();
        assert_eq!(read(start).0.unwrap(), MetadataBlock::Padding(1));
        let (report, tail) =
            MetadataBlock::inspect_prefix_with(bytes::Bytes::from_static(raw), Offset(start));
        assert_eq!(report.parsed.unwrap(), MetadataBlock::Padding(1));
        assert!(tail.is_empty());
        let (result, remaining) = read(start + 1);
        assert_eq!(remaining, 1);
        let (report, tail) =
            MetadataBlock::inspect_prefix_with(bytes::Bytes::from_static(raw), Offset(start + 1));
        assert_eq!(tail.as_ref(), &raw[4..]);
        assert_eq!(
            DiagnosticReport::capture(&report.parsed.unwrap_err()).code(),
            "flac.metadata_bytes"
        );
        let node = report.tree.find_by_path("blocks[1].length").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert!(report.tree.length_bound(node.id).is_none());
        assert_eq!(
            DiagnosticReport::capture(&result.unwrap_err()).code(),
            "flac.metadata_bytes"
        );
    }

    #[test]
    fn the_last_permitted_block_must_terminate_the_sequence() {
        let mut data = crate::tests::EXAMPLE[4..42].to_vec();
        data[0] = 0;
        for _ in 1..MAX_BLOCKS {
            data.extend([1, 0, 0, 0]);
        }
        let last = data.len() - HEADER_BYTES;
        data[last] |= LAST_FLAG;
        let decoded = Metadata::decode_exact(&data[..]).unwrap();
        assert_eq!(decoded.additional_blocks().len(), MAX_BLOCKS - 1);
        data[last] &= !LAST_FLAG;
        let mut c = ByteReader::new(&data[..]);
        let err = Metadata::decode(&mut c).unwrap_err();
        assert_eq!(c.remaining(), HEADER_BYTES - 1);
        let (report, tail) = Metadata::inspect_prefix(bytes::Bytes::copy_from_slice(&data));
        assert_eq!(tail.as_ref(), c.into_inner());
        assert_eq!(
            DiagnosticReport::capture(&report.parsed.unwrap_err()).code(),
            "flac.metadata_count"
        );
        let path = format!("blocks[{}].header.is_last", MAX_BLOCKS - 1);
        let node = report.tree.find_by_path(&path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), last..last + 1);
        assert_eq!(
            DiagnosticReport::capture(&err).code(),
            "flac.metadata_count"
        );
    }
}
