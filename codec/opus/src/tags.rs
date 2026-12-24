//! RFC 7845 §5.2 Opus Comment Header (`OpusTags`), Vorbis comment `FIELD=VALUE` entries,
//! and normative §5.2.1 `R128_TRACK_GAIN` / `R128_ALBUM_GAIN` Q7.8 tags.

use std::{fmt, str::FromStr};

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect, WireCodecError,
    WireDecode, WireEncode, WireInspect, WireSchema,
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
    doc = "Literal '=' separator byte dividing the ASCII field name from the UTF-8 comment value."
)]
pub struct OpusCommentTag {
    /// Case-insensitive tag key made of printable ASCII bytes (0x20..=0x7D) excluding '='.
    pub field: String,
    /// UTF-8 comment value following the first '=' delimiter.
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
#[wire_transient(
    comment_data,
    doc = "Length-bounded UTF-8 FIELD=VALUE text decoded into an individual OpusCommentTag."
)]
pub struct OpusTags {
    /// UTF-8 encoder or muxer vendor string whose byte length is given by vendor_length.
    pub vendor: String,
    /// User comment list entries indexed by position (0..user_comment_list_length), each scoping a comment_length and UTF-8 comment_data tag.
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
