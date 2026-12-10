//! RFC 7845 §5.2 Opus Comment Header (`OpusTags`), Vorbis comment `FIELD=VALUE` entries,
//! and normative §5.2.1 `R128_TRACK_GAIN` / `R128_ALBUM_GAIN` Q7.8 tags.

use std::{fmt, str::FromStr};

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireCodecError, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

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

/// Maximum comment count accepted to prevent excessive allocation on malformed untrusted inputs.
const MAX_COMMENT_COUNT: usize = 4_096;

/// Validated Vorbis/Opus `FIELD=VALUE` user comment tag (RFC 7845 §5.2).
///
/// Field names consist of printable ASCII `0x20..=0x7D` excluding `'='` (`0x3D`) and are
/// compared case-insensitively per Vorbis Comment / RFC 7845 §5.2 rules.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OpusCommentTag {
    pub field: String,
    pub value: String,
}

impl OpusCommentTag {
    pub fn new(field: impl Into<String>, value: impl Into<String>) -> OpusCodecResult<Self> {
        let field = field.into();
        let value = value.into();
        validate_comment_field_name(&field)?;
        Ok(Self { field, value })
    }

    #[inline]
    pub fn encoded_str_len(&self) -> usize {
        self.field.len() + 1 + self.value.len()
    }
}

fn validate_comment_field_name(field: &str) -> OpusCodecResult<()> {
    if field.is_empty() {
        return Err(OpusCodecError::InvalidCommentTag {
            comment: field.to_owned(),
            reason: "empty comment field name",
        });
    }
    if !field
        .bytes()
        .all(|b| (0x20..=0x7D).contains(&b) && b != b'=')
    {
        return Err(OpusCodecError::InvalidCommentTag {
            comment: field.to_owned(),
            reason: "field name must contain printable ASCII 0x20..=0x7D excluding '='",
        });
    }
    Ok(())
}

impl FromStr for OpusCommentTag {
    type Err = OpusCodecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((field, value)) = s.split_once('=') else {
            return Err(OpusCodecError::InvalidCommentTag {
                comment: s.to_owned(),
                reason: "missing '=' delimiter",
            });
        };
        Self::new(field, value)
    }
}

impl fmt::Display for OpusCommentTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.field, self.value)
    }
}

/// RFC 7845 §5.2 Comment Header (`OpusTags`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "opus_tags")]
#[wire_transient(magic_signature, doc = "MUST be b\"OpusTags\"")]
#[wire_transient(vendor_length, unit = "bytes")]
#[wire_transient(user_comment_list_length)]
#[wire_transient(comment_length, unit = "bytes")]
#[wire_transient(comment_data)]
pub struct OpusTags {
    pub vendor: String,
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
        self.comments
            .iter()
            .find(|c| c.field.eq_ignore_ascii_case(field))
            .map(|c| c.value.as_str())
    }

    /// Set or replace a single-valued tag (such as `R128_TRACK_GAIN`).
    pub fn set_single(&mut self, field: &str, value: impl Into<String>) -> OpusCodecResult<()> {
        let tag = OpusCommentTag::new(field, value)?;
        self.comments
            .retain(|c| !c.field.eq_ignore_ascii_case(field));
        self.comments.push(tag);
        Ok(())
    }

    /// Parse the normative RFC 7845 §5.2.1 `R128_TRACK_GAIN` tag (`[-32768..=32767]` base-10 Q7.8).
    pub fn r128_track_gain(&self) -> OpusCodecResult<Option<Q7_8Db>> {
        parse_r128_gain_tag(TAG_R128_TRACK_GAIN, self.get(TAG_R128_TRACK_GAIN))
    }

    /// Parse the normative RFC 7845 §5.2.1 `R128_ALBUM_GAIN` tag (`[-32768..=32767]` base-10 Q7.8).
    pub fn r128_album_gain(&self) -> OpusCodecResult<Option<Q7_8Db>> {
        parse_r128_gain_tag(TAG_R128_ALBUM_GAIN, self.get(TAG_R128_ALBUM_GAIN))
    }

    pub fn with_r128_track_gain(mut self, gain: Q7_8Db) -> Self {
        let _ = self.set_single(TAG_R128_TRACK_GAIN, gain.raw().to_string());
        self
    }

    pub fn with_r128_album_gain(mut self, gain: Q7_8Db) -> Self {
        let _ = self.set_single(TAG_R128_ALBUM_GAIN, gain.raw().to_string());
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

/// RFC 7845 §5.2.1 strict decimal Q7.8 integer parser (`optional '-'/'+'` followed only by ASCII digits, no whitespace).
fn parse_r128_gain_tag(
    tag_name: &'static str,
    raw_opt: Option<&str>,
) -> OpusCodecResult<Option<Q7_8Db>> {
    let Some(raw) = raw_opt else {
        return Ok(None);
    };
    let digits = raw.strip_prefix(['-', '+']).unwrap_or(raw);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(OpusCodecError::InvalidR128GainTag {
            tag: tag_name,
            value: raw.to_owned(),
        });
    }
    let val = raw
        .parse::<i16>()
        .map_err(|_| OpusCodecError::InvalidR128GainTag {
            tag: tag_name,
            value: raw.to_owned(),
        })?;
    Ok(Some(Q7_8Db::from_raw(val)))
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
        let vendor_len = c.u32_le(f.vendor_length)? as usize;
        let vendor_bytes = c.bytes(f.vendor, vendor_len)?;
        let vendor = String::from_utf8(vendor_bytes.to_vec())
            .map_err(|e| OpusCodecError::Wire(WireCodecError::InvalidUtf8(e)))?;

        let count = c.try_map_u32_le(f.user_comment_list_length, |cnt| {
            let count = cnt as usize;
            if count > MAX_COMMENT_COUNT {
                return Err(OpusCodecError::Wire(WireCodecError::LengthOverflow {
                    value: count,
                    max: MAX_COMMENT_COUNT,
                }));
            }
            Ok(count)
        })?;
        let mut comments = Vec::with_capacity(count);
        for idx in 0..count {
            let comment = c.scope_indexed(f.comments, idx as u32, |cc| {
                let len = cc.u32_le(f.comment_length)? as usize;
                let raw_bytes = cc.bytes(f.comment_data, len)?;
                let raw = String::from_utf8(raw_bytes.to_vec())
                    .map_err(|e| OpusCodecError::Wire(WireCodecError::InvalidUtf8(e)))?;
                raw.parse::<OpusCommentTag>()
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
        writer.write_slice(OPUS_TAGS_MAGIC);
        let vendor_len =
            u32::try_from(self.vendor.len()).map_err(|_| WireCodecError::LengthOverflow {
                value: self.vendor.len(),
                max: u32::MAX as usize,
            })?;
        writer.write_u32_le(vendor_len);
        writer.write_slice(self.vendor.as_bytes());

        let count =
            u32::try_from(self.comments.len()).map_err(|_| WireCodecError::LengthOverflow {
                value: self.comments.len(),
                max: u32::MAX as usize,
            })?;
        writer.write_u32_le(count);
        for c in &self.comments {
            validate_comment_field_name(&c.field)?;
            let total_len = c.encoded_str_len();
            let c_len = u32::try_from(total_len).map_err(|_| WireCodecError::LengthOverflow {
                value: total_len,
                max: u32::MAX as usize,
            })?;
            writer.write_u32_le(c_len);
            writer.write_slice(c.field.as_bytes());
            writer.write_u8(b'=');
            writer.write_slice(c.value.as_bytes());
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
