//! FLAC Vorbis comments and the technical channel-mask field (RFC 9639 §8.6).
use crate::{ChannelMask, FlacError};
use bytes::Buf;
use std::{fmt, str::FromStr};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect, WireDecode,
    WireEncode, WireInspect, WireSchema,
    vorbis::{self, CommentFields, CommentIssue, CommentLocation, NameAlphabet},
};
use yams_diagnostics::{ContextError, Diagnostic, frame};

const CHANNEL_MASK: &str = "WAVEFORMATEXTENSIBLE_CHANNEL_MASK";

fn invalid(bytes: usize, issue: CommentIssue) -> FlacError {
    FlacError::Comment { bytes, issue }
}

#[derive(Clone, PartialEq, Eq)]
enum Value {
    Text(String),
    // Keep padding and letter case so a read/write round trip is lossless.
    Mask { spelling: String, mask: ChannelMask },
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="comment",spec=media_standards::RFC9639,syntax="8.6",doc="One UTF-8 name and value.")]
#[wire_transient(delimiter, doc = "The first equals sign separates the name and value.")]
pub struct Comment {
    /// Case-insensitive field name in the original spelling.
    name: String,
    /// The entire value, which may include additional equals signs.
    #[wire(semantics = "8.6.2")]
    value: Value,
}

impl Comment {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn value(&self) -> &str {
        match &self.value {
            Value::Text(text) => text,
            Value::Mask { spelling, .. } => spelling,
        }
    }
    pub fn channel_mask(&self) -> Option<ChannelMask> {
        match self.value {
            Value::Text(_) => None,
            Value::Mask { mask, .. } => Some(mask),
        }
    }
}

impl fmt::Debug for Comment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Comment")
            .field("name_bytes", &self.name.len())
            .field("value_bytes", &self.value().len())
            .finish()
    }
}

impl FromStr for Comment {
    type Err = FlacError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl TextInspect for Comment {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, FlacError> {
        let f = Self::F;
        let (name, value) = NameAlphabet::Flac.read_name(c, f.name, f.delimiter, invalid)?;
        let value = if name.eq_ignore_ascii_case(CHANNEL_MASK) {
            let bits = c.try_map_uint_str(f.value, value, |text| {
                let digits = text
                    .strip_prefix("0x")
                    .or_else(|| text.strip_prefix("0X"))
                    .ok_or(FlacError::MaskSyntax)?;
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(FlacError::MaskSyntax);
                }
                let bits = u32::from_str_radix(digits, 16).map_err(FlacError::MaskRange)?;
                Ok((u64::from(bits), bits))
            })?;
            Value::Mask {
                spelling: value.to_owned(),
                mask: ChannelMask::from_bits(bits),
            }
        } else {
            Value::Text(c.record_str(f.value, value).to_owned())
        };
        Ok(Self {
            name: name.to_owned(),
            value,
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="vorbis_comment",spec=media_standards::RFC9639,syntax="8.6",doc="Encoder identification and ordered user comments.")]
#[wire_transient(vendor_length, unit = "bytes", doc = "Little-endian vendor length.")]
#[wire_transient(count, doc = "Number of following fields.")]
#[wire_scope(entries, doc = "One length-prefixed user comment.")]
#[wire_transient(
    length,
    unit = "bytes",
    doc = "Little-endian byte length of this field."
)]
pub struct VorbisComment {
    /// UTF-8 identification of the encoder or muxer.
    vendor: String,
    /// Ordered fields with duplicate names retained.
    #[wire(rename = "data")]
    comments: Vec<Comment>,
}

impl fmt::Debug for VorbisComment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VorbisComment")
            .field("vendor_bytes", &self.vendor.len())
            .field("count", &self.comments.len())
            .finish()
    }
}

impl VorbisComment {
    pub fn vendor(&self) -> &str {
        &self.vendor
    }
    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }

    /// Equal repeated declarations are unambiguous. Keep all original
    /// fields inspectable even when they disagree about playback.
    pub fn channel_mask(&self) -> Result<Option<ChannelMask>, FlacError> {
        let mut masks = self.comments.iter().filter_map(Comment::channel_mask);
        let Some(first) = masks.next() else {
            return Ok(None);
        };
        if masks.any(|mask| mask != first) {
            return Err(FlacError::MaskConflict);
        }
        Ok(Some(first))
    }
}

impl WireInspect for VorbisComment {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, FlacError> {
        let f = Self::F;
        let fields = CommentFields {
            vendor_length: f.vendor_length,
            vendor: f.vendor,
            count: f.count,
            entries: f.entries,
            length: f.length,
            data: f.comments,
        };
        let (vendor, comments) = fields.read::<Comment>(c, |location, source| {
            let reason = source.diagnostic();
            let frame = match location {
                CommentLocation::Vendor { bytes } => frame!("flac.read_vendor", bytes),
                CommentLocation::Entry {
                    index,
                    length_offset,
                } => frame!("flac.read_comment", index, length_offset),
            };
            ContextError::with_frame(source, frame.with_reason(reason))
                .into_variant(FlacError::ReadComment)
        })?;
        Ok(Self { vendor, comments })
    }
}

impl WireDecode for VorbisComment {
    type Error = FlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, FlacError> {
        Self::decode_wire(c)
    }
}

impl WireEncode for VorbisComment {
    type Error = FlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        w.transaction(|w| {
            vorbis::write_header(w, &self.vendor, self.comments.len())?;
            for entry in &self.comments {
                NameAlphabet::Flac.write_field(w, entry.name(), entry.value(), invalid)?;
            }
            Ok(())
        })
    }
}
