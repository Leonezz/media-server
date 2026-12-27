//! RFC 7845 §5.2 Opus Comment Header (`OpusTags`), Vorbis comment `FIELD=VALUE` entries,
//! and normative §5.2.1 `R128_TRACK_GAIN` / `R128_ALBUM_GAIN` Q7.8 tags.

use std::{fmt, str::FromStr};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect,
    WireDecode, WireEncode, WireInspect, WireSchema,
    vorbis::{self, CommentFields, CommentIssue, CommentLocation, NameAlphabet},
};
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame};

use crate::{
    errors::{OpusCodecError, OpusCodecResult},
    head::Q7_8Db,
};

/// 8-byte magic signature at the start of an RFC 7845 §5.2 Comment Header.
pub const OPUS_TAGS_MAGIC: &[u8; 8] = b"OpusTags";

/// Normative RFC 7845 §5.2.1 track replay-gain tag key.
pub const TAG_R128_TRACK_GAIN: &str = "R128_TRACK_GAIN";
/// Normative RFC 7845 §5.2.1 album replay-gain tag key.
pub const TAG_R128_ALBUM_GAIN: &str = "R128_ALBUM_GAIN";

/// Validated Vorbis/Opus `FIELD=VALUE` user comment tag.
///
/// Field names consist of printable ASCII `0x20..=0x7D` excluding `'='` (`0x3D`) and are
/// compared case-insensitively per Vorbis Comment / RFC 7845 §5.2 rules.
#[derive(Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "comment", spec = media_standards::RFC7845, syntax = "5.2")]
#[wire_transient(
    delimiter,
    doc = "Literal '=' separator byte dividing the ASCII field name from the UTF-8 comment value."
)]
pub struct OpusCommentTag {
    /// Case-insensitive tag key made of printable ASCII bytes (0x20..=0x7D) excluding '='.
    pub field: String,
    /// UTF-8 comment value following the first '=' delimiter.
    pub value: String,
}

impl fmt::Debug for OpusCommentTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpusCommentTag")
            .field("field_bytes", &self.field.len())
            .field("value_bytes", &self.value.len())
            .finish()
    }
}

impl OpusCommentTag {
    pub fn new(field: impl Into<String>, value: impl Into<String>) -> OpusCodecResult<Self> {
        let field = field.into();
        NameAlphabet::Vorbis
            .validate(&field)
            .map_err(|issue| invalid_comment(field.len(), issue))?;
        Ok(Self {
            field,
            value: value.into(),
        })
    }

    #[inline]
    pub fn encoded_str_len(&self) -> usize {
        self.field.len() + 1 + self.value.len()
    }
}

fn invalid_comment(bytes: usize, issue: CommentIssue) -> OpusCodecError {
    OpusCodecError::InvalidCommentTag { bytes, issue }
}

impl FromStr for OpusCommentTag {
    type Err = OpusCodecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl TextInspect for OpusCommentTag {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> OpusCodecResult<Self> {
        let f = &Self::F;
        let (field, value) =
            NameAlphabet::Vorbis.read_name(c, f.field, f.delimiter, invalid_comment)?;
        c.record_str(f.value, value);
        Ok(Self {
            field: field.to_owned(),
            value: value.to_owned(),
        })
    }
}

impl fmt::Display for OpusCommentTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.field, self.value)
    }
}

/// Comment Header (`OpusTags`).
#[derive(Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "opus_tags", spec = media_standards::RFC7845, syntax = "5.2")]
#[wire_transient(magic_signature, doc = "MUST be b\"OpusTags\"")]
#[wire_transient(
    vendor_length,
    unit = "bytes",
    doc = "Unsigned 32-bit little-endian byte length of the following UTF-8 vendor string."
)]
#[wire_transient(
    user_comment_list_length,
    doc = "Unsigned 32-bit little-endian count of length-prefixed user comment entries that follow."
)]
#[wire_transient(
    comment_length,
    unit = "bytes",
    doc = "Unsigned 32-bit little-endian byte length of the following UTF-8 FIELD=VALUE comment string."
)]
#[wire_scope(
    entries,
    rename = "comments",
    doc = "One length-prefixed user comment."
)]
pub struct OpusTags {
    /// UTF-8 encoder or muxer vendor string whose byte length is given by vendor_length.
    pub vendor: String,
    /// Length-bounded UTF-8 tag with the original spelling of the field and value.
    #[wire(rename = "comment_data")]
    pub comments: Vec<OpusCommentTag>,
}

impl fmt::Debug for OpusTags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpusTags")
            .field("vendor_bytes", &self.vendor.len())
            .field("count", &self.comments.len())
            .finish()
    }
}

impl OpusTags {
    pub fn new(vendor: impl Into<String>) -> Self {
        Self {
            vendor: vendor.into(),
            comments: Vec::new(),
        }
    }

    pub fn try_with_comment(
        mut self,
        field: impl Into<String>,
        value: impl Into<String>,
    ) -> OpusCodecResult<Self> {
        self.comments.push(OpusCommentTag::new(field, value)?);
        Ok(self)
    }

    /// Look up the first comment matching `field` (ASCII case-insensitive).
    pub fn get(&self, field: &str) -> Option<&str> {
        self.lookup(field).map(|(_, value)| value)
    }

    fn lookup(&self, field: &str) -> Option<(usize, &str)> {
        self.comments
            .iter()
            .enumerate()
            .find(|(_, c)| c.field.eq_ignore_ascii_case(field))
            .map(|(i, c)| (i, c.value.as_str()))
    }

    /// Set or replace a single-valued tag (such as `R128_TRACK_GAIN`).
    pub fn set_single(&mut self, field: &str, value: impl Into<String>) -> OpusCodecResult<()> {
        let tag = OpusCommentTag::new(field, value)?;
        self.replace(tag);
        Ok(())
    }

    fn replace(&mut self, tag: OpusCommentTag) {
        self.comments
            .retain(|c| !c.field.eq_ignore_ascii_case(&tag.field));
        self.comments.push(tag);
    }

    /// Parse the normative RFC 7845 §5.2.1 `R128_TRACK_GAIN` tag (`[-32768..=32767]` base-10 Q7.8).
    pub fn r128_track_gain(&self) -> OpusCodecResult<Option<Q7_8Db>> {
        self.r128_gain(TAG_R128_TRACK_GAIN)
    }

    /// Parse the normative RFC 7845 §5.2.1 `R128_ALBUM_GAIN` tag (`[-32768..=32767]` base-10 Q7.8).
    pub fn r128_album_gain(&self) -> OpusCodecResult<Option<Q7_8Db>> {
        self.r128_gain(TAG_R128_ALBUM_GAIN)
    }

    fn r128_gain(&self, tag: &'static str) -> OpusCodecResult<Option<Q7_8Db>> {
        let Some((index, raw)) = self.lookup(tag) else {
            return Ok(None);
        };
        let value = raw
            .parse::<i16>()
            .map_err(|source| OpusCodecError::InvalidR128GainTag {
                tag,
                index,
                bytes: raw.len(),
                source,
            })?;
        Ok(Some(Q7_8Db::from_raw(value)))
    }

    pub fn with_r128_track_gain(mut self, gain: Q7_8Db) -> Self {
        self.replace(OpusCommentTag {
            field: TAG_R128_TRACK_GAIN.to_owned(),
            value: gain.raw().to_string(),
        });
        self
    }

    pub fn with_r128_album_gain(mut self, gain: Q7_8Db) -> Self {
        self.replace(OpusCommentTag {
            field: TAG_R128_ALBUM_GAIN.to_owned(),
            value: gain.raw().to_string(),
        });
        self
    }

    pub fn encoded_len(&self) -> usize {
        8 + 4
            + self.vendor.len()
            + 4
            + self
                .comments
                .iter()
                .map(|c| 4 + c.encoded_str_len())
                .sum::<usize>()
    }
}

impl WireInspect for OpusTags {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;

        let _magic =
            c.try_map_array::<8, [u8; 8], OpusCodecError, _>(f.magic_signature, |arr| {
                if &arr != OPUS_TAGS_MAGIC {
                    return Err(OpusCodecError::InvalidMagicSignature {
                        expected: "OpusTags",
                    });
                }
                Ok(arr)
            })?;
        let layout = CommentFields {
            vendor_length: f.vendor_length,
            vendor: f.vendor,
            count: f.user_comment_list_length,
            entries: f.entries,
            length: f.comment_length,
            data: f.comments,
        };
        let (vendor, comments) = layout.read::<OpusCommentTag>(c, |location, source| {
            let reason = source.diagnostic();
            match location {
                CommentLocation::Vendor { bytes } => ContextError::with_frame(
                    source,
                    frame!("opus.read_vendor", bytes).with_reason(reason),
                )
                .into_variant(OpusCodecError::ReadVendor),
                CommentLocation::Entry {
                    index,
                    length_offset,
                } => {
                    let length_offset = OPUS_TAGS_MAGIC.len() + length_offset;
                    ContextError::with_frame(
                        source,
                        frame!("opus.read_comment", index, length_offset).with_reason(reason),
                    )
                    .into_variant(OpusCodecError::ReadComment)
                }
            }
        })?;
        Ok(Self { vendor, comments })
    }
}

impl WireDecode for OpusTags {
    type Error = OpusCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

/// An Opus comment packet contains a self-delimiting tag list followed
/// by optional extension data extending to the packet boundary.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC7845, syntax = "5.2")]
#[wire(name = "opus_tags_packet")]
#[wire_scope(
    header,
    doc = "OpusTags signature, vendor string and length-prefixed user comments."
)]
#[wire_scope(
    extension,
    doc = "Optional bytes following the last comment up to the end of the packet."
)]
#[wire_scope(
    first_byte,
    doc = "Leading extension octet containing the preservation flag in its least significant bit."
)]
#[wire_transient(
    data_bits,
    doc = "Seven upper bits of the first extension octet, available for extension data."
)]
#[wire_transient(
    data,
    doc = "Remaining bytes of optional data following the preservation flag."
)]
pub struct OpusTagsPacket {
    #[wire(skip)]
    pub tags: OpusTags,
    #[wire(skip)]
    pub suffix: Bytes,
    /// A set low bit asks editors to preserve the trailing data when updating the comments.
    pub preserve_suffix: bool,
}

impl fmt::Debug for OpusTagsPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpusTagsPacket")
            .field("tags", &self.tags)
            .field("suffix_bytes", &self.suffix.len())
            .field("preserve_suffix", &self.preserve_suffix)
            .finish()
    }
}

impl WireInspect for OpusTagsPacket {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> OpusCodecResult<Self> {
        let f = Self::F;
        let tags = c.scope(f.header, OpusTags::decode_wire)?;
        let (suffix, preserve_suffix) = if c.has_remaining() {
            c.sub_bytes_with_raw(f.extension, c.remaining(), |v| {
                let preserve = v.msb_fields::<1, _, _, OpusCodecError, _>(f.first_byte, |b| {
                    b.u8_bits(f.data_bits, 7)?;
                    Ok(b.bit(f.preserve_suffix)?)
                })?;
                if v.has_remaining() {
                    v.advance(f.data, v.remaining())?;
                }
                Ok::<_, OpusCodecError>(preserve)
            })?
        } else {
            (Bytes::new(), false)
        };
        Ok(Self {
            tags,
            suffix,
            preserve_suffix,
        })
    }
}

impl WireDecode for OpusTagsPacket {
    type Error = OpusCodecError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> OpusCodecResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OpusTags {
    type Error = OpusCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            writer.write_slice(OPUS_TAGS_MAGIC);
            vorbis::write_header(writer, &self.vendor, self.comments.len())?;
            for (index, c) in self.comments.iter().enumerate() {
                NameAlphabet::Vorbis
                    .write_field(writer, &c.field, &c.value, invalid_comment)
                    .ctx(OpusCodecError::WriteComment, |e| {
                        frame!("opus.write_comment", index).with_reason(e.diagnostic())
                    })?;
            }
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[cfg(test)]
mod packet_tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    #[test]
    fn tag_profiles_do_not_share_alphabets_or_log_packet_text() {
        let tags = OpusTags::new("PRIVATE")
            .try_with_comment("PRIVATE", "PRIVATE")
            .unwrap();
        assert!(tags.clone().try_with_comment("~", "ok").is_err());
        let raw = Bytes::from([tags.encode_to_bytes().unwrap().as_ref(), b"PRIVATE"].concat());
        let packet = OpusTagsPacket::decode_exact(raw).unwrap();
        assert_eq!(packet.tags, tags);
        assert!(!format!("{packet:?} {:?}", tags.comments).contains("PRIVATE"));
        let report = OpusTags::inspect_slice(b"OpusTags\0\0\0\0\x01\0\0\0\x03\0\0\0~=x");
        assert!(report.parsed.is_err());
        let field = report
            .tree
            .find_by_path("comments[0].comment_data.comment.field")
            .unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.byte_range(), 20..21);
    }

    #[test]
    fn bounded_packet_preserves_the_header_boundary_and_extension_flag() {
        let header = b"OpusTags\x01\0\0\0v\x01\0\0\0\x03\0\0\0A=b";
        for (extra, preserve) in [
            (&[][..], false),
            (&[0][..], false),
            (&[0x80, 0xaa], false),
            (&[0x81, 0xff], true),
        ] {
            let raw = Bytes::from([header.as_slice(), extra].concat());
            let (declared, rest) = OpusTags::decode_prefix(raw.clone()).unwrap();
            assert_eq!(rest.as_ref(), extra);
            let parsed = OpusTagsPacket::decode_exact(raw.clone()).unwrap();
            let report = OpusTagsPacket::inspect_bytes(raw.clone());
            assert_eq!(report.parsed.unwrap(), parsed);
            assert_eq!(parsed.tags, declared);
            assert_eq!(parsed.suffix.as_ref(), extra);
            assert_eq!(parsed.preserve_suffix, preserve);
            let tree = &report.tree;
            assert!(tree.diagnostics.is_empty());
            assert_eq!(
                tree.find_by_path("header").unwrap().span.byte_range(),
                0..header.len()
            );
            if extra.is_empty() {
                assert!(tree.find_by_path("extension").is_none());
            } else {
                assert!(OpusTags::decode_exact(raw.clone()).is_err());
                let flag = tree
                    .find_by_path("extension.first_byte.preserve_suffix")
                    .unwrap();
                assert_eq!(flag.value, SyntaxValue::Bool(preserve));
                assert_eq!(flag.span.start, BitPos::new(header.len() as u32, 7));
                assert_eq!(tree.node_at_bit(flag.span.start), BitHit::Node(flag.id));
                let range = tree.find_by_path("extension").unwrap().span.byte_range();
                assert_eq!(&raw[range], extra);
            }
            for node in &tree.nodes {
                assert_eq!(node.status, NodeStatus::Ok);
                let mut children = tree
                    .nodes
                    .iter()
                    .filter(|n| n.parent == Some(node.id))
                    .peekable();
                if children.peek().is_none() {
                    continue;
                }
                let mut end = node.span.start;
                for child in children {
                    assert_eq!(child.span.start, end);
                    end = child.span.end;
                }
                assert_eq!(end, node.span.end);
            }
            for split in 0..raw.len() {
                let mut segments = std::collections::VecDeque::with_capacity(raw.len());
                for &b in raw[..split].iter().rev() {
                    segments.push_front(b);
                }
                segments.extend(&raw[split..]);
                assert_eq!(OpusTagsPacket::decode_exact(segments).unwrap(), parsed);
            }
        }
        for end in 0..header.len() {
            let input = Bytes::from_static(&header[..end]);
            let mut r = ByteReader::new(input.clone());
            let plain = OpusTagsPacket::decode(&mut r).unwrap_err();
            let (report, left) = OpusTagsPacket::inspect_prefix(input);
            assert_eq!(r.into_inner(), left);
            assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
            assert!(report.tree.nodes.iter().any(|n| n.status != NodeStatus::Ok));
        }
    }
}
