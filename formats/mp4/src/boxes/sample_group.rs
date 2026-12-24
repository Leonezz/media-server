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
#[wire(name = "sdtp", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.4.2", semantics = "8.6.4.3")]
pub struct SampleDependencyTypeBox {
    /// Version 0 and the 24-bit FullBox flags.
    pub full_header: FullBoxHeader,
    /// Per-sample dependency bytes indexed from zero in sample order, each packing 2-bit leading, depends-on, depended-on, and redundancy flags.
    pub samples: Vec<SampleDependencyFlags>,
}

impl WireInspect for SampleDependencyTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::SDTP))?;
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
        self.full_header.encode_v0(writer, FourCC::SDTP)?;
        for s in &self.samples {
            writer.write_u8(s.0);
        }
        Ok(())
    }
}

/// Entry inside `SampleToGroupBox` (`sbgp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sbgp_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.2.2", semantics = "8.9.2.3")]
pub struct SampleToGroupEntry {
    /// Number of consecutive samples assigned to the same sample group description.
    pub sample_count: u32,
    /// One-based index into the matching `sgpd` description table, or 0 when the run belongs to no group (values from `0x10001` select fragment-local descriptions).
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
#[wire(name = "sbgp", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.2.2", semantics = "8.9.2.3")]
#[wire_transient(
    entry_count,
    doc = "Number of sample-to-group run entries following the header."
)]
pub struct SampleToGroupBox {
    /// FullBox version and flags header. Version 0 omits `grouping_type_parameter` and version 1 includes it.
    pub full_header: FullBoxHeader,
    /// Four-character code identifying the sample grouping criterion shared with the corresponding `sgpd` box.
    #[wire(fourcc)]
    pub grouping_type: FourCC,
    /// Sub-type parameter differentiating multiple groupings of the same `grouping_type`, present only in version 1.
    pub grouping_type_parameter: Option<u32>,
    /// Run-length entries indexed from zero mapping consecutive samples to `sgpd` group descriptions.
    pub entries: Vec<SampleToGroupEntry>,
}

impl WireInspect for SampleToGroupBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::SBGP)
        })?;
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
        FullBoxHeader::require_v0_v1(FourCC::SBGP, self.full_header.version)?;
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
#[wire(name = "sgpd_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.3.2", semantics = "8.9.3.3")]
pub struct SampleGroupDescriptionEntry {
    /// Raw sample group description entry bytes whose internal format is defined by the parent box's `grouping_type`.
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
#[wire(name = "sgpd", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.3.2", semantics = "8.9.3.3", constraint = "8.9.3.1")]
#[wire_transient(
    entry_count,
    doc = "Number of sample group description entries in the table."
)]
#[wire_transient(
    description_length,
    doc = "Byte length of the following entry payload, indexed from zero, present only when version is at least 1 and `default_length` is 0."
)]
#[wire_transient(
    entry_payload,
    doc = "Raw payload bytes for each sample group description entry, indexed from zero."
)]
pub struct SampleGroupDescriptionBox {
    /// Version 1 adds default_length and version 2 adds default_group_description_index. Flags are zero in a track fragment. In a sample table bits 0 and 1 signal static descriptions and static mapping.
    pub full_header: FullBoxHeader,
    /// Four-character code identifying the sample grouping criterion referenced by matching `sbgp` boxes.
    #[wire(fourcc)]
    pub grouping_type: FourCC,
    /// Common entry byte length for version 1 and 2, or 0 when each entry carries its own `description_length` prefix.
    pub default_length: Option<u32>,
    /// Default description for samples with no group mapping, introduced in version 2. Zero means none, track indices start at 1 and fragment-local indices at 0x10001.
    #[wire(rename = "default_group_description_index")]
    pub default_sample_description_index: Option<u32>,
    /// Descriptions in wire order, indexed from zero in the trace. References in sbgp start at 1 for the track and 0x10001 for the fragment.
    pub entries: Vec<SampleGroupDescriptionEntry>,
}

impl WireInspect for SampleGroupDescriptionBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_checked(c, |version| match version {
                0..=2 => Ok(version),
                _ => Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::SGPD,
                    version,
                }),
            })
        })?;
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
        writer.transaction(|writer| {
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
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{NodeStatus, SyntaxValue};

    #[test]
    fn sgpd_v2_default_group_index_and_sbgp_version_are_inspectable() {
        let raw = b"\x02\0\0\0roll\0\0\0\x02\0\0\0\x01\0\0\0\x01\xff\xff";
        let report = SampleGroupDescriptionBox::inspect_slice(raw);
        let group = report.parsed.unwrap();
        assert_eq!(
            group,
            SampleGroupDescriptionBox::decode_exact(&raw[..]).unwrap()
        );
        assert_eq!(group.default_sample_description_index, Some(1));
        assert_eq!(group.entries[0].as_roll_recovery(), Some(-1));
        let node = report
            .tree
            .find_by_path("default_group_description_index")
            .unwrap();
        assert_eq!(node.span.byte_range(), 12..16);
        assert_eq!(node.value, SyntaxValue::UInt(1));
        let report = SampleToGroupBox::inspect_slice(raw);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SBGP,
                version: 2
            })
        ));
        assert_eq!(
            report
                .tree
                .find_by_path("full_header.version")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
        let mapping = SampleToGroupBox {
            full_header: group.full_header,
            grouping_type: group.grouping_type,
            grouping_type_parameter: None,
            entries: vec![],
        };
        assert!(matches!(
            mapping.encode_to_bytes(),
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SBGP,
                version: 2
            })
        ));
    }
}
