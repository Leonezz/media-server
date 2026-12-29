//! RFC 7845 §5.2 Opus Comment Header (`OpusTags`), Vorbis comment `FIELD=VALUE` entries,
//! and normative §5.2.1 `R128_TRACK_GAIN` / `R128_ALBUM_GAIN` Q7.8 tags.

use std::{fmt, str::FromStr};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect,
    WireCodecError, WireDecode, WireEncode, WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{CommentIssue, OpusCodecError, OpusCodecResult},
    head::Q7_8Db,
};

/// 8-byte magic signature at the start of an RFC 7845 §5.2 Comment Header.
pub const OPUS_TAGS_MAGIC: &[u8; 8] = b"OpusTags";

/// Normative RFC 7845 §5.2.1 track replay-gain tag key.
pub const TAG_R128_TRACK_GAIN: &str = "R128_TRACK_GAIN";
/// Normative RFC 7845 §5.2.1 album replay-gain tag key.
pub const TAG_R128_ALBUM_GAIN: &str = "R128_ALBUM_GAIN";

/// Maximum comment count accepted to prevent excessive allocation on malformed untrusted inputs.
const MAX_COMMENT_COUNT: usize = 4_096;

/// Validated Vorbis/Opus `FIELD=VALUE` user comment tag.
///
/// Field names consist of printable ASCII `0x20..=0x7D` excluding `'='` (`0x3D`) and are
/// compared case-insensitively per Vorbis Comment / RFC 7845 §5.2 rules.
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "comment", spec = media_standards::RFC7845, syntax = "5.2")]
#[wire_transient(
    delimiter,
    domain = Fixed,
    doc = "Literal '=' separator byte dividing the ASCII field name from the UTF-8 comment value."
)]
pub struct OpusCommentTag {
    /// Case-insensitive tag key made of printable ASCII bytes (0x20..=0x7D) excluding '='.
    #[wire(domain = Text)]
    pub field: String,
    /// UTF-8 comment value following the first '=' delimiter.
    #[wire(domain = Text)]
    pub value: String,
}

impl OpusCommentTag {
    pub fn new(field: impl Into<String>, value: impl Into<String>) -> OpusCodecResult<Self> {
        let field = field.into();
        validate_comment_field_name(&field)?;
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

fn validate_comment_field_name(field: &str) -> OpusCodecResult<()> {
    if field.is_empty() {
        return Err(OpusCodecError::InvalidCommentTag {
            bytes: field.len(),
            issue: CommentIssue::EmptyField,
        });
    }
    if !field
        .bytes()
        .all(|b| (0x20..=0x7D).contains(&b) && b != b'=')
    {
        return Err(OpusCodecError::InvalidCommentTag {
            bytes: field.len(),
            issue: CommentIssue::InvalidField,
        });
    }
    Ok(())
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
        let input = c.remaining_str();
        let (field, value) = input
            .split_once('=')
            .unwrap_or((input, &input[input.len()..]));
        c.try_map_str(f.field, field, validate_comment_field_name)?;
        let delimiter = &input[field.len()..input.len() - value.len()];
        c.try_map_str(f.delimiter, delimiter, |d| {
            if d.is_empty() {
                return Err(OpusCodecError::InvalidCommentTag {
                    bytes: input.len(),
                    issue: CommentIssue::MissingDelimiter,
                });
            }
            Ok(())
        })?;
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
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "opus_tags", spec = media_standards::RFC7845, syntax = "5.2")]
#[wire_transient(magic_signature, domain = Fixed, doc = "MUST be b\"OpusTags\"")]
#[wire_transient(
    vendor_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Unsigned 32-bit little-endian byte length of the following UTF-8 vendor string."
)]
#[wire_transient(
    user_comment_list_length,
    domain = Numeric,
    doc = "Unsigned 32-bit little-endian count of length-prefixed user comment entries that follow."
)]
#[wire_transient(
    comment_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Unsigned 32-bit little-endian byte length of the following UTF-8 FIELD=VALUE comment string."
)]
#[wire_transient(
    comment_data,
    domain = Structure,
    doc = "Length-bounded UTF-8 FIELD=VALUE text decoded into an individual OpusCommentTag."
)]
pub struct OpusTags {
    /// UTF-8 encoder or muxer vendor string whose byte length is given by vendor_length.
    #[wire(domain = Text)]
    pub vendor: String,
    /// User comment list entries indexed by position (0..user_comment_list_length), each scoping a comment_length and UTF-8 comment_data tag.
    #[wire(domain = Structure)]
    pub comments: Vec<OpusCommentTag>,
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

fn checked_count(count: usize) -> OpusCodecResult<usize> {
    if count > MAX_COMMENT_COUNT {
        return Err(WireCodecError::LengthOverflow {
            value: count,
            max: MAX_COMMENT_COUNT,
        }
        .into());
    }
    Ok(count)
}

impl WireInspect for OpusTags {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let record_len = c.remaining();
        let _magic =
            c.try_map_array::<8, [u8; 8], OpusCodecError, _>(f.magic_signature, |arr| {
                if &arr != OPUS_TAGS_MAGIC {
                    return Err(OpusCodecError::InvalidMagicSignature {
                        expected: "OpusTags",
                    });
                }
                Ok(arr)
            })?;
        let vendor_len = c.u32_le(f.vendor_length)? as usize;
        let vendor = c
            .try_map_bytes(f.vendor, vendor_len, |raw| {
                std::str::from_utf8(&raw)
                    .map(str::to_owned)
                    .map_err(WireCodecError::InvalidUtf8)
            })
            .ctx(OpusCodecError::ReadVendor, |e| {
                frame!("opus.read_vendor", bytes = vendor_len).with_reason(e.diagnostic())
            })?;
        let count = c.try_map_u32_le(f.user_comment_list_length, |n| checked_count(n as usize))?;
        let mut comments = Vec::with_capacity(count);
        for idx in 0..count {
            let length_offset = record_len - c.remaining();
            let comment = c
                .scope_indexed(f.comments, idx as u32, |cc| {
                    let len = cc.u32_le(f.comment_length)? as usize;
                    cc.text::<OpusCommentTag>(f.comment_data, len)
                })
                .ctx(OpusCodecError::ReadComment, |e| {
                    frame!("opus.read_comment", index = idx, length_offset)
                        .with_reason(e.diagnostic())
                })?;
            comments.push(comment);
        }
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
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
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
    domain = Opaque,
    doc = "Seven upper bits of the first extension octet, available for extension data."
)]
#[wire_transient(
    data,
    domain = Opaque,
    doc = "Remaining bytes of optional data following the preservation flag."
)]
pub struct OpusTagsPacket {
    #[wire(skip)]
    pub tags: OpusTags,
    #[wire(skip)]
    pub suffix: Bytes,
    /// A set low bit asks editors to preserve the trailing data when updating the comments.
    #[wire(domain = Flag)]
    pub preserve_suffix: bool,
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
        let count = checked_count(self.comments.len())?;
        writer.transaction(|writer| {
            writer.write_slice(OPUS_TAGS_MAGIC);
            let vendor_len =
                u32::try_from(self.vendor.len()).map_err(|_| WireCodecError::LengthOverflow {
                    value: self.vendor.len(),
                    max: u32::MAX as usize,
                })?;
            writer.write_u32_le(vendor_len);
            writer.write_slice(self.vendor.as_bytes());

            writer.write_u32_le(count as u32);
            for (index, c) in self.comments.iter().enumerate() {
                let total_len = c.encoded_str_len();
                let c_len = validate_comment_field_name(&c.field)
                    .and_then(|()| {
                        u32::try_from(total_len).map_err(|_| {
                            WireCodecError::LengthOverflow {
                                value: total_len,
                                max: u32::MAX as usize,
                            }
                            .into()
                        })
                    })
                    .ctx(OpusCodecError::WriteComment, |e| {
                        frame!("opus.write_comment", index).with_reason(e.diagnostic())
                    })?;
                writer.write_u32_le(c_len);
                writer.write_slice(c.field.as_bytes());
                writer.write_u8(b'=');
                writer.write_slice(c.value.as_bytes());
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
