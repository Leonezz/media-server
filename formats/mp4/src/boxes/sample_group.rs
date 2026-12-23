use std::borrow::Cow;

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

/// Packed 8-bit sample dependency byte inside `sdtp` (ISO/IEC 14496-12 §8.6.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SampleDependencyFlags(pub u8);

impl SampleDependencyFlags {
    #[inline]
    pub const fn is_leading(self) -> u8 {
        (self.0 >> 6) & 0x03
    }

    #[inline]
    pub const fn sample_depends_on(self) -> u8 {
        (self.0 >> 4) & 0x03
    }

    #[inline]
    pub const fn sample_is_depended_on(self) -> u8 {
        (self.0 >> 2) & 0x03
    }

    #[inline]
    pub const fn sample_has_redundancy(self) -> u8 {
        self.0 & 0x03
    }
}

impl InspectLabel for SampleDependencyFlags {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("0x{:02x}", self.0)))
    }
}

/// `SampleDependencyTypeBox` (`sdtp` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sdtp", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.4")]
pub struct SampleDependencyTypeBox {
    pub full_header: FullBoxHeader,
    pub samples: Vec<SampleDependencyFlags>,
}

impl WireInspect for SampleDependencyTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SDTP,
                version: full_header.version,
            });
        }
        let count = c.remaining();
        let samples = c.table_entries(f.samples, count, |ec, idx| {
            Ok::<_, Mp4FormatError>(SampleDependencyFlags(ec.u8_indexed(f.samples, idx)?))
        })?;
        Ok(Self {
            full_header,
            samples,
        })
    }
}

impl WireDecode for SampleDependencyTypeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleDependencyTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        for s in &self.samples {
            writer.write_u8(s.0);
        }
        Ok(())
    }
}

/// Entry inside `SampleToGroupBox` (`sbgp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sbgp_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.9.2")]
pub struct SampleToGroupEntry {
    pub sample_count: u32,
    pub group_description_index: u32,
}

impl WireInspect for SampleToGroupEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            sample_count: c.u32_be(f.sample_count)?,
            group_description_index: c.u32_be(f.group_description_index)?,
        })
    }
}

/// `SampleToGroupBox` (`sbgp` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sbgp", spec = media_standards::ISO_14496_12_2022, syntax = "8.9.2")]
#[wire_transient(entry_count)]
pub struct SampleToGroupBox {
    pub full_header: FullBoxHeader,
    #[wire(fourcc)]
    pub grouping_type: FourCC,
    pub grouping_type_parameter: Option<u32>,
    pub entries: Vec<SampleToGroupEntry>,
}

impl WireInspect for SampleToGroupBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SBGP,
                version: full_header.version,
            });
        }
        let grouping_type = FourCC::from_be_u32(c.u32_be(f.grouping_type)?);
        let grouping_type_parameter = if full_header.version == 1 {
            Some(c.u32_be(f.grouping_type_parameter)?)
        } else {
            None
        };
        let entry_count = c.u32_be(f.entry_count)? as usize;
        let expected = entry_count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("sbgp entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SBGP,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let entries = c.table_entries(f.entries, entry_count, |ec, idx| {
            ec.scope_indexed(f.entries, idx, SampleToGroupEntry::decode_wire)
        })?;
        Ok(Self {
            full_header,
            grouping_type,
            grouping_type_parameter,
            entries,
        })
    }
}

impl WireDecode for SampleToGroupBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleToGroupBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("sbgp entry count"))?;
        let mut hdr = self.full_header;
        if self.grouping_type_parameter.is_some() && hdr.version == 0 {
            hdr.version = 1;
        }
        hdr.encode(writer)?;
        writer.write_slice(self.grouping_type.as_bytes());
        if hdr.version >= 1 {
            writer.write_u32_be(self.grouping_type_parameter.unwrap_or(0));
        }
        writer.write_u32_be(count);
        for e in &self.entries {
            writer.write_u32_be(e.sample_count);
            writer.write_u32_be(e.group_description_index);
        }
        Ok(())
    }
}

/// Entry payload inside `SampleGroupDescriptionBox` (`sgpd`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sgpd_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.9.3")]
pub struct SampleGroupDescriptionEntry {
    pub payload: Bytes,
}

impl SampleGroupDescriptionEntry {
    /// Parse `roll` audio pre-roll / roll recovery distance (`i16` big-endian) when 2 bytes.
    pub fn as_roll_recovery(&self) -> Option<i16> {
        if self.payload.len() == 2 {
            Some(i16::from_be_bytes([self.payload[0], self.payload[1]]))
        } else {
            None
        }
    }
}

/// `SampleGroupDescriptionBox` (`sgpd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sgpd", spec = media_standards::ISO_14496_12_2022, syntax = "8.9.3")]
#[wire_transient(entry_count)]
#[wire_transient(description_length)]
#[wire_transient(entry_payload)]
pub struct SampleGroupDescriptionBox {
    pub full_header: FullBoxHeader,
    #[wire(fourcc)]
    pub grouping_type: FourCC,
    pub default_length: Option<u32>,
    pub default_sample_description_index: Option<u32>,
    pub entries: Vec<SampleGroupDescriptionEntry>,
}

impl WireInspect for SampleGroupDescriptionBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 2 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SGPD,
                version: full_header.version,
            });
        }
        let grouping_type = FourCC::from_be_u32(c.u32_be(f.grouping_type)?);
        let default_length = if full_header.version >= 1 {
            Some(c.u32_be(f.default_length)?)
        } else {
            None
        };
        let default_sample_description_index = if full_header.version >= 2 {
            Some(c.u32_be(f.default_sample_description_index)?)
        } else {
            None
        };
        let entry_count = c.u32_be(f.entry_count)? as usize;

        let fixed_v0_len = if full_header.version == 0 {
            if entry_count == 0 {
                Some(0usize)
            } else if grouping_type == FourCC::ROLL {
                let expected = entry_count
                    .checked_mul(2)
                    .ok_or(Mp4FormatError::SizeOverflow("sgpd roll entries"))?;
                if c.remaining() < expected {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::SGPD,
                        expected: expected as u64,
                        actual: c.remaining() as u64,
                    });
                }
                Some(2usize)
            } else if c.remaining() < entry_count {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SGPD,
                    expected: entry_count as u64,
                    actual: c.remaining() as u64,
                });
            } else if c.remaining().is_multiple_of(entry_count) {
                Some(c.remaining() / entry_count)
            } else {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SGPD,
                    field: "entries",
                    reason: format!(
                        "cannot frame {entry_count} v0 {grouping_type} entries from {} bytes",
                        c.remaining()
                    ),
                });
            }
        } else {
            if let Some(def_len) = default_length {
                let min_per_entry = if def_len == 0 {
                    4usize
                } else {
                    def_len as usize
                };
                let min_total = entry_count
                    .checked_mul(min_per_entry)
                    .ok_or(Mp4FormatError::SizeOverflow("sgpd entries"))?;
                if c.remaining() < min_total {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::SGPD,
                        expected: min_total as u64,
                        actual: c.remaining() as u64,
                    });
                }
            }
            None
        };

        let mut entries = Vec::with_capacity(entry_count.min(1024));
        for idx in 0..entry_count {
            let entry_len = if let Some(def_len) = default_length {
                if def_len == 0 {
                    c.u32_be_indexed(f.description_length, idx as u32)? as usize
                } else {
                    def_len as usize
                }
            } else {
                fixed_v0_len.unwrap_or(0)
            };
            if c.remaining() < entry_len {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SGPD,
                    expected: entry_len as u64,
                    actual: c.remaining() as u64,
                });
            }
            let payload = c.bytes_indexed(f.entry_payload, idx as u32, entry_len)?;
            entries.push(SampleGroupDescriptionEntry { payload });
        }

        Ok(Self {
            full_header,
            grouping_type,
            default_length,
            default_sample_description_index,
            entries,
        })
    }
}

impl WireDecode for SampleGroupDescriptionBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleGroupDescriptionBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.full_header.version > 2 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SGPD,
                version: self.full_header.version,
            });
        }
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("sgpd entry count"))?;
        let version = if self.default_sample_description_index.is_some() {
            self.full_header.version.max(2)
        } else if self.default_length.is_some() {
            self.full_header.version.max(1)
        } else {
            self.full_header.version
        };
        if version == 0 {
            if let Some(first) = self.entries.first() {
                let first_len = first.payload.len();
                if first_len == 0 {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        field: "entries",
                        reason: "sgpd v0 entries must have non-zero length".to_owned(),
                    });
                }
                if self.grouping_type == FourCC::ROLL && first_len != 2 {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        field: "entries",
                        reason: "sgpd v0 roll entries must be 2 bytes".to_owned(),
                    });
                }
                if self.entries.iter().any(|e| e.payload.len() != first_len) {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        field: "entries",
                        reason: "sgpd v0 entries must all have identical length".to_owned(),
                    });
                }
            }
        } else {
            let dl = self.default_length.unwrap_or(0);
            if dl > 0 && self.entries.iter().any(|e| e.payload.len() != dl as usize) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SGPD,
                    field: "entries",
                    reason: format!("sgpd entry payload length does not match default_length {dl}"),
                });
            }
        }
        let hdr = FullBoxHeader::new(version, self.full_header.flags);
        hdr.encode(writer)?;
        writer.write_slice(self.grouping_type.as_bytes());
        let def_len = if version >= 1 {
            let dl = self.default_length.unwrap_or(0);
            writer.write_u32_be(dl);
            Some(dl)
        } else {
            None
        };
        if version >= 2 {
            writer.write_u32_be(self.default_sample_description_index.unwrap_or(0));
        }
        writer.write_u32_be(count);
        for entry in &self.entries {
            if def_len == Some(0) {
                let len = u32::try_from(entry.payload.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("sgpd entry length"))?;
                writer.write_u32_be(len);
            }
            writer.write_slice(&entry.payload);
        }
        Ok(())
    }
}
