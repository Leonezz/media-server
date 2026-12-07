//! RFC 7845 §5.2 Opus Comment Header (`OpusTags`).

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireCodecError, WireDecode, WireEncode};

use crate::errors::OpusCodecError;

/// 8-byte magic signature at the start of an RFC 7845 §5.2 Comment Header.
pub const OPUS_TAGS_MAGIC: &[u8; 8] = b"OpusTags";

/// Maximum comment count accepted to prevent excessive allocation on malformed untrusted inputs.
const MAX_COMMENT_COUNT: usize = 4_096;

/// RFC 7845 §5.2 Comment Header (`OpusTags`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpusTags {
    pub vendor: String,
    /// `TAG=VALUE` UTF-8 metadata tags (e.g. `"ENCODER=yams"`).
    pub comments: Vec<String>,
}

impl OpusTags {
    pub fn new(vendor: impl Into<String>) -> Self {
        Self {
            vendor: vendor.into(),
            comments: Vec::new(),
        }
    }

    pub fn with_comment(mut self, key: &str, value: &str) -> Self {
        self.comments.push(format!("{key}={value}"));
        self
    }

    pub fn encoded_len(&self) -> usize {
        8 + 4 + self.vendor.len() + 4 + self.comments.iter().map(|c| 4 + c.len()).sum::<usize>()
    }
}

impl WireDecode for OpusTags {
    type Error = OpusCodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let magic = reader.read_array::<8>()?;
        if &magic != OPUS_TAGS_MAGIC {
            return Err(OpusCodecError::InvalidMagicSignature {
                expected: "OpusTags",
            });
        }
        let vendor_len = reader.read_u32_le()? as usize;
        let vendor = reader.read_utf8(vendor_len)?;

        let count = reader.read_u32_le()? as usize;
        if count > MAX_COMMENT_COUNT {
            return Err(OpusCodecError::Wire(WireCodecError::LengthOverflow {
                value: count,
                max: MAX_COMMENT_COUNT,
            }));
        }
        let mut comments = Vec::with_capacity(count);
        for _ in 0..count {
            let len = reader.read_u32_le()? as usize;
            comments.push(reader.read_utf8(len)?);
        }
        Ok(Self { vendor, comments })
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
            let c_len = u32::try_from(c.len()).map_err(|_| WireCodecError::LengthOverflow {
                value: c.len(),
                max: u32::MAX as usize,
            })?;
            writer.write_u32_le(c_len);
            writer.write_slice(c.as_bytes());
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
