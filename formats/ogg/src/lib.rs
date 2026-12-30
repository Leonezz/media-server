//! An Ogg page (RFC 3533 §§5–6). The page owns its lacing table and
//! the byte ranges it can prove locally. Packet assembly and the meaning
//! of the granule position depend on the logical stream.
use std::ops::Range;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, SyntaxValue, WireCodecError, WireDecode,
    WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use wire_codec::crc::Crc32Msb;
#[cfg(test)]
mod tests;

pub const HEADER_BYTES: usize = 27;
pub const CAPTURE_PATTERN: &[u8; 4] = b"OggS";

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("missing Ogg capture pattern")]
    Signature,
    #[error("unsupported Ogg version {0}")]
    Version(u8),
    #[error("nonzero reserved Ogg header bits {0}")]
    Reserved(u8),
    #[error("Ogg checksum mismatch: stored {stored:#010x}, calculated {calculated:#010x}")]
    Checksum { stored: u32, calculated: u32 },
    #[error("could not read Ogg page fields")]
    Wire(#[from] WireCodecError),
}

impl Diagnostic for PageError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Signature => reason!("ogg.signature", byte_offset = 0usize),
            Self::Version(v) => reason!("ogg.version", byte_offset = 4usize, actual = *v),
            Self::Reserved(v) => reason!("ogg.reserved_bits", byte_offset = 5usize, actual = *v),
            Self::Checksum { stored, calculated } => reason!(
                "ogg.checksum",
                byte_offset = 22usize,
                stored = *stored,
                calculated = *calculated
            ),
            Self::Wire(e) => return e.diagnostic(),
        })
    }
}

/// A contiguous part of exactly one packet within this page. A zero
/// length can terminate a packet whose length is a multiple of 255.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    pub range: Range<usize>,
    pub continued: bool,
    pub continues: bool,
    pub bytes: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC3533, syntax = "6")]
#[wire(name = "ogg_page")]
#[wire_transient(
    capture_pattern,
    domain = Fixed,
    doc = "The four ASCII bytes OggS mark a potential page boundary."
)]
#[wire_transient(
    version,
    domain = Fixed,
    doc = "The bitstream format version must be zero for this page layout."
)]
#[wire_scope(
    header_type,
    doc = "Flags for packet continuation and the beginning and end of a logical bitstream."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Five high bits of the header type with no assigned flags in version zero."
)]
#[wire_transient(
    page_segments,
    domain = Numeric,
    doc = "Number of lacing values in the segment table, one per segment on this page."
)]
#[wire_transient(
    lacing_value,
    domain = Numeric,
    unit = "bytes",
    semantics = "5",
    doc = "Segment length in bytes. A value below 255 terminates a packet, including a zero-length final segment."
)]
#[wire_transient(
    packet_fragment,
    domain = Opaque,
    semantics = "5",
    doc = "Contiguous bytes of one packet. The logical stream reassembles and interprets them across pages."
)]
#[wire_computed(
    checksum_valid,
    domain = Flag,
    doc = "Whether the stored checksum equals the CRC computed over the page."
)]
pub struct Page {
    /// The first packet fragment continues a packet from the preceding page of this logical stream.
    #[wire(domain = Flag)]
    pub continued: bool,
    /// Marks the first page of the logical bitstream.
    #[wire(domain = Flag)]
    pub beginning: bool,
    /// Marks the last page of the logical bitstream.
    #[wire(domain = Flag)]
    pub end: bool,
    /// Position interpreted by the logical stream's codec mapping. All ones means no packet completed on this page.
    #[wire(domain = Contextual)]
    pub granule_position: u64,
    /// Identifies the logical bitstream to which the page belongs.
    #[wire(domain = Identifier)]
    pub serial_number: u32,
    /// Consecutive page number within the logical bitstream, used to detect missing pages.
    #[wire(domain = Numeric)]
    pub sequence_number: u32,
    /// CRC of the entire page with the checksum field treated as zero.
    #[wire(domain = Bytes)]
    pub checksum: u32,
    #[wire(skip)]
    calculated_checksum: u32,
    #[wire(skip)]
    pub lacing: Vec<u8>,
    #[wire(skip)]
    pub fragments: Vec<Fragment>,
}

impl Page {
    /// Syntax remains inspectable when a page fails its integrity check.
    /// Readers must check the original page before admitting its packets.
    pub fn verify_checksum(&self) -> Result<(), PageError> {
        if self.checksum == self.calculated_checksum {
            Ok(())
        } else {
            Err(PageError::Checksum {
                stored: self.checksum,
                calculated: self.calculated_checksum,
            })
        }
    }
}

impl WireInspect for Page {
    type Error = PageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, PageError> {
        let f = Self::F;
        let mut crc = Crc32Msb::ogg();
        let signature = c.try_map_array(f.capture_pattern, |v| {
            if &v == CAPTURE_PATTERN {
                Ok(v)
            } else {
                Err(PageError::Signature)
            }
        })?;
        crc.update(&signature);
        let version = c.try_map_u8(f.version, |v| {
            if v == 0 {
                Ok(v)
            } else {
                Err(PageError::Version(v))
            }
        })?;
        let (end, beginning, continued) =
            c.msb_fields::<1, _, _, PageError, _>(f.header_type, |b| {
                b.try_map_bits(f.reserved, 5, |reserved| {
                    if reserved == 0 {
                        Ok(0u8)
                    } else {
                        Err(PageError::Reserved(reserved as u8))
                    }
                })?;
                Ok((b.bit(f.end)?, b.bit(f.beginning)?, b.bit(f.continued)?))
            })?;
        let flags = u8::from(continued) | (u8::from(beginning) << 1) | (u8::from(end) << 2);
        crc.update(&[version, flags]);
        let granule_position = c.u64_le(f.granule_position)?;
        let serial_number = c.u32_le(f.serial_number)?;
        let sequence_number = c.u32_le(f.sequence_number)?;
        let checksum = c.u32_le(f.checksum)?;
        crc.update(&granule_position.to_le_bytes());
        crc.update(&serial_number.to_le_bytes());
        crc.update(&sequence_number.to_le_bytes());
        // The checksum field contributes four zero bytes.
        let count = c.u8(f.page_segments)?;
        crc.update(&[0, 0, 0, 0, count]);
        let mut lacing = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            lacing.push(c.u8_indexed(f.lacing_value, u32::from(i))?);
        }
        crc.update(&lacing);

        // At most 255 lacing values, each accounting for up to 255 bytes.
        let mut start = HEADER_BYTES + lacing.len();
        let mut fragments = Vec::new();
        let mut size = 0usize;
        for (i, &value) in lacing.iter().enumerate() {
            size += usize::from(value);
            if value == 255 && i + 1 < lacing.len() {
                continue;
            }
            let bytes = c.bytes_indexed(f.packet_fragment, fragments.len() as u32, size)?;
            crc.update(&bytes);
            fragments.push(Fragment {
                range: start..start + size,
                continued: continued && fragments.is_empty(),
                continues: value == 255,
                bytes,
            });
            start += size;
            size = 0;
        }
        let calculated_checksum = crc.finish();
        c.computed(f.checksum_valid, || {
            (SyntaxValue::Bool(calculated_checksum == checksum), None)
        });
        Ok(Self {
            continued,
            beginning,
            end,
            granule_position,
            serial_number,
            sequence_number,
            checksum,
            calculated_checksum,
            lacing,
            fragments,
        })
    }
}

impl WireDecode for Page {
    type Error = PageError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, PageError> {
        Self::decode_wire(reader)
    }
}
