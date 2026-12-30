//! ISO/IEC 14496-12 §8.9.5. Keep the pattern table and the concatenated
//! indices separate. Repetitions never allocate per-sample storage.

use bytes::Buf;
use wire_codec::{
    BitCursor, BitWrite, ByteCursor, ByteReader, ByteWriter, InspectLabel, MsbBitWriter,
    StructSchema, WireDecode, WireEncode, WireInspect, WireSchema,
};

use super::{check_grouping_parameter, read_grouping_parameter};
use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
};

const VERSION: u8 = 0;
const WIDTH_BITS: u32 = 2;
const MAX_TABLE_BYTES: usize = 64 * 1024 * 1024;

fn invalid(field: &'static str, reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::CSGP,
        field,
        reason: reason.into(),
    }
}

/// Width of one element in a compact sample grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "mp4.csgp.field_size_code", spec = media_standards::ISO_14496_12_2026, clause = "8.9.5.3")]
#[repr(u8)]
pub enum CompactGroupWidth {
    #[inspect(value = 0)]
    Bits4 = 0,
    #[inspect(value = 1)]
    Bits8 = 1,
    #[inspect(value = 2)]
    Bits16 = 2,
    #[inspect(value = 3)]
    Bits32 = 3,
}

impl CompactGroupWidth {
    fn from_code(code: u64) -> Mp4FormatResult<Self> {
        Ok(match code {
            0 => Self::Bits4,
            1 => Self::Bits8,
            2 => Self::Bits16,
            3 => Self::Bits32,
            _ => return Err(invalid("field_size_code", "invalid compact field width")),
        })
    }

    fn bits(self) -> u32 {
        4 << self as u8
    }

    fn check_count(self, count: Self) -> Mp4FormatResult<Self> {
        if self == Self::Bits4 && count != Self::Bits4 {
            return Err(invalid(
                "count_size_code",
                "a four-bit pattern length requires a four-bit sample count",
            ));
        }
        Ok(count)
    }
}

/// One descriptor of a repeated pattern. The final cycle may be partial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "csgp_pattern", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.5.2", semantics = "8.9.5.3")]
pub struct CompactGroupPattern {
    /// Number of consecutive indices in the second table forming one cycle.
    #[wire(domain = Numeric)]
    pub pattern_length: u32,
    /// Number of successive samples using this pattern.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
}

impl CompactGroupPattern {
    fn length(value: u64) -> Mp4FormatResult<u32> {
        if value == 0 {
            return Err(invalid("pattern_length", "empty compact pattern"));
        }
        Ok(value as u32)
    }

    fn count(length: u32, value: u64) -> Mp4FormatResult<u32> {
        if value < u64::from(length) {
            return Err(invalid(
                "sample_count",
                "fewer samples than indices in the pattern",
            ));
        }
        Ok(value as u32)
    }
}

/// One sample group description index. The optional high bit selects the
/// description table and is never part of the numeric index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "csgp_index", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.5.2", semantics = "8.9.5.3")]
pub struct CompactGroupIndex {
    /// True for a description in this track fragment.
    #[wire(domain = Flag)]
    pub fragment_local: bool,
    /// One-based group description, or zero for explicit non-membership.
    #[wire(domain = Identifier)]
    pub sample_group_description_index: u32,
}

/// Compact sample-to-group mapping. Only the enclosing box selects whether
/// fragment-local indices are permitted.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "csgp", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.5.2", semantics = "8.9.5.3")]
#[wire_scope(
    flags,
    doc = "Packing widths and optional fields in the compact full-box flags."
)]
#[wire_scope(
    tables,
    doc = "Pattern descriptors followed by all packed indices in cycle order."
)]
#[wire_transient(version, domain = Fixed, doc = "Fixed compact mapping version zero.")]
#[wire_transient(reserved, domain = Reserved, doc = "Sixteen reserved flag bits, required to be zero.")]
#[wire_transient(
    grouping_type_parameter_present,
    domain = Flag,
    doc = "Whether a grouping subtype follows the grouping type."
)]
#[wire_transient(pattern_count, domain = Numeric, doc = "Number of compact pattern descriptors.")]
#[wire_transient(padding, domain = Reserved, doc = "Zero bits completing the last packed byte.")]
pub struct CompactSampleToGroupBox {
    /// Whether every index starts with a fragment-local selector bit.
    #[wire(domain = Flag)]
    pub index_msb_indicates_fragment_local_description: bool,
    /// Width code for the length of one pattern cycle.
    #[wire(values = CompactGroupWidth)]
    pub pattern_size_code: CompactGroupWidth,
    /// Width code for the number of mapped samples.
    #[wire(values = CompactGroupWidth)]
    pub count_size_code: CompactGroupWidth,
    /// Width code for a packed description index including any selector bit.
    #[wire(values = CompactGroupWidth)]
    pub index_size_code: CompactGroupWidth,
    /// Grouping criterion linking this mapping to its description table.
    #[wire(values = super::GroupingType, fourcc)]
    pub grouping_type: FourCC,
    /// Optional subtype of the grouping criterion.
    #[wire(domain = Contextual)]
    pub grouping_type_parameter: Option<u32>,
    /// Ordered descriptors of successive runs of samples.
    #[wire(domain = Structure)]
    pub patterns: Vec<CompactGroupPattern>,
    /// Concatenated cycles. Repeated samples do not duplicate these values.
    #[wire(domain = Structure)]
    pub indices: Vec<CompactGroupIndex>,
}

fn budget(patterns: usize, indices: usize) -> Mp4FormatResult<()> {
    if patterns
        .saturating_mul(size_of::<CompactGroupPattern>())
        .saturating_add(indices.saturating_mul(size_of::<CompactGroupIndex>()))
        > MAX_TABLE_BYTES
    {
        return Err(Mp4FormatError::SizeOverflow("expanded csgp tables"));
    }
    Ok(())
}

impl CompactSampleToGroupBox {
    pub(in crate::boxes) fn check_scope(&self, in_fragment: bool) -> Mp4FormatResult<()> {
        if self.index_msb_indicates_fragment_local_description && !in_fragment {
            return Err(invalid(
                "index_msb_indicates_fragment_local_description",
                "fragment-local indices in a sample table",
            ));
        }
        Ok(())
    }
}

impl WireInspect for CompactSampleToGroupBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        c.try_map_u8(f.version, |version| {
            if version != VERSION {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::CSGP,
                    version,
                });
            }
            Ok(version)
        })?;
        let (local, parameter, pattern_size_code, count_size_code, index_size_code) =
            c.msb_fields::<3, _, _, Mp4FormatError, _>(f.flags, |b| {
                b.try_map_bits(f.reserved, 16, |v| {
                    if v != 0 {
                        return Err(invalid("reserved", "nonzero reserved flags"));
                    }
                    Ok(v)
                })?;
                let local = b.bit(f.index_msb_indicates_fragment_local_description)?;
                let parameter = b.bit(f.grouping_type_parameter_present)?;
                let pattern = b.try_map_bits(
                    f.pattern_size_code,
                    WIDTH_BITS,
                    CompactGroupWidth::from_code,
                )?;
                let count = b.try_map_bits(f.count_size_code, WIDTH_BITS, |v| {
                    pattern.check_count(CompactGroupWidth::from_code(v)?)
                })?;
                let index =
                    b.try_map_bits(f.index_size_code, WIDTH_BITS, CompactGroupWidth::from_code)?;
                Ok((local, parameter, pattern, count, index))
            })?;
        let grouping_type = FourCC::from_be_u32(c.u32_be(f.grouping_type)?);
        let grouping_type_parameter = parameter
            .then(|| {
                read_grouping_parameter(c, f.grouping_type_parameter, FourCC::CSGP, grouping_type)
            })
            .transpose()?;
        let count = c.u32_be(f.pattern_count)? as usize;
        budget(count, 0)?;
        let descriptor_bits = pattern_size_code.bits() + count_size_code.bits();
        let available = c.remaining();
        let minimum =
            (count as u64 * u64::from(descriptor_bits + index_size_code.bits())).div_ceil(8);
        if minimum > available as u64 {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::CSGP,
                expected: minimum,
                actual: available as u64,
            });
        }
        let (patterns, indices) = c.msb_bits(f.tables, available, |b| {
            let mut patterns = Vec::with_capacity(count);
            let mut total = 0usize;
            for i in 0..count {
                let pattern = b.scope_indexed(f.patterns, i as u32, |b| {
                    let p = CompactGroupPattern::F;
                    let pattern_length = b.try_map_bits(
                        p.pattern_length,
                        pattern_size_code.bits(),
                        CompactGroupPattern::length,
                    )?;
                    let sample_count =
                        b.try_map_bits(p.sample_count, count_size_code.bits(), |v| {
                            CompactGroupPattern::count(pattern_length, v)
                        })?;
                    Ok::<_, Mp4FormatError>(CompactGroupPattern {
                        pattern_length,
                        sample_count,
                    })
                })?;
                total = total
                    .checked_add(pattern.pattern_length as usize)
                    .ok_or(Mp4FormatError::SizeOverflow("csgp indices"))?;
                budget(count, total)?;
                patterns.push(pattern);
            }
            let bits = count as u64 * u64::from(descriptor_bits)
                + total as u64 * u64::from(index_size_code.bits());
            let expected = bits.div_ceil(8);
            if expected > available as u64 {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::CSGP,
                    expected,
                    actual: available as u64,
                });
            }
            if expected < available as u64 {
                return Err(invalid("indices", "bytes after the compact index table"));
            }
            let mut indices = Vec::with_capacity(total);
            for i in 0..total {
                indices.push(b.scope_indexed(f.indices, i as u32, |b| {
                    let index = CompactGroupIndex::F;
                    Ok::<_, Mp4FormatError>(CompactGroupIndex {
                        fragment_local: local && b.bit(index.fragment_local)?,
                        sample_group_description_index: b.u32_bits(
                            index.sample_group_description_index,
                            index_size_code.bits() - u32::from(local),
                        )?,
                    })
                })?);
            }
            if !bits.is_multiple_of(8) {
                b.try_map_bits(f.padding, (8 - bits % 8) as u32, |v| {
                    if v != 0 {
                        return Err(invalid("padding", "nonzero compact index padding"));
                    }
                    Ok(v)
                })?;
            }
            Ok((patterns, indices))
        })?;
        Ok(Self {
            index_msb_indicates_fragment_local_description: local,
            pattern_size_code,
            count_size_code,
            index_size_code,
            grouping_type,
            grouping_type_parameter,
            patterns,
            indices,
        })
    }
}

impl WireDecode for CompactSampleToGroupBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for CompactSampleToGroupBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        budget(self.patterns.len(), self.indices.len())?;
        self.pattern_size_code.check_count(self.count_size_code)?;
        let local = self.index_msb_indicates_fragment_local_description;
        writer.transaction(|w| {
            w.write_u8(VERSION);
            w.write_u16_be(0);
            let mut flags = MsbBitWriter::new();
            flags.write_bit(local);
            flags.write_bit(self.grouping_type_parameter.is_some());
            for code in [
                self.pattern_size_code,
                self.count_size_code,
                self.index_size_code,
            ] {
                flags.write_bits(WIDTH_BITS, code as u64)?;
            }
            w.write_slice(&flags.into_vec());
            w.write_slice(self.grouping_type.as_bytes());
            if let Some(parameter) = self.grouping_type_parameter {
                w.write_u32_be(check_grouping_parameter(
                    FourCC::CSGP,
                    self.grouping_type,
                    parameter,
                )?);
            }
            w.write_u32_be(self.patterns.len() as u32);
            let mut bits = MsbBitWriter::new();
            let mut total = 0u64;
            for pattern in &self.patterns {
                let length = u64::from(pattern.pattern_length);
                let count = u64::from(pattern.sample_count);
                CompactGroupPattern::length(length)?;
                CompactGroupPattern::count(pattern.pattern_length, count)?;
                bits.write_bits(self.pattern_size_code.bits(), length)?;
                bits.write_bits(self.count_size_code.bits(), count)?;
                total += length;
            }
            if total != self.indices.len() as u64 {
                return Err(invalid(
                    "indices",
                    "pattern lengths do not match the index table",
                ));
            }
            for index in &self.indices {
                if local {
                    bits.write_bit(index.fragment_local);
                } else if index.fragment_local {
                    return Err(invalid(
                        "fragment_local",
                        "no fragment-local selector in this index",
                    ));
                }
                bits.write_bits(
                    self.index_size_code.bits() - u32::from(local),
                    u64::from(index.sample_group_description_index),
                )?;
            }
            w.write_slice(&bits.into_vec());
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::{Bytes, BytesMut};
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    // Two patterns. The first covers five samples with a two-index cycle,
    // the second one sample. Index 9 means local entry one, not track nine.
    const FRAGMENT: &[u8] = b"\0\0\0\xc0pasr\0\0\0\x02\0\0\0\x02\x25\x11\x19\0";

    #[test]
    fn packed_patterns_and_separate_local_selector_are_physically_traceable() {
        let report = CompactSampleToGroupBox::inspect_slice(FRAGMENT);
        let plain = CompactSampleToGroupBox::decode_exact(FRAGMENT).unwrap();
        assert_eq!(report.parsed.unwrap(), plain);
        assert_eq!(plain.encode_to_bytes().unwrap().as_ref(), FRAGMENT);
        assert_eq!(plain.grouping_type_parameter, Some(2));
        assert_eq!(
            plain.patterns[0],
            CompactGroupPattern {
                pattern_length: 2,
                sample_count: 5
            }
        );
        assert_eq!(
            plain.indices[0],
            CompactGroupIndex {
                fragment_local: false,
                sample_group_description_index: 1
            }
        );
        assert_eq!(
            plain.indices[1],
            CompactGroupIndex {
                fragment_local: true,
                sample_group_description_index: 1
            }
        );
        for (path, lo, hi) in [
            (
                "flags.index_msb_indicates_fragment_local_description",
                24,
                25,
            ),
            ("flags.grouping_type_parameter_present", 25, 26),
            ("flags.index_size_code", 30, 32),
            ("grouping_type_parameter", 64, 96),
            ("pattern_count", 96, 128),
            ("tables.patterns[0].pattern_length", 128, 132),
            ("tables.patterns[0].sample_count", 132, 136),
            ("tables.patterns[1].pattern_length", 136, 140),
            ("tables.indices[1].fragment_local", 148, 149),
            ("tables.indices[1].sample_group_description_index", 149, 152),
            ("tables.padding", 156, 160),
        ] {
            let node = report
                .tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("untraced field {path}"));
            assert_eq!(node.span.start, BitPos::from_total_bits(0, lo));
            assert_eq!(node.span.end, BitPos::from_total_bits(0, hi));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        assert_eq!(
            report
                .tree
                .find_by_path("tables.patterns[0].sample_count")
                .unwrap()
                .value,
            SyntaxValue::UInt(5)
        );
        for node in &report.tree.nodes {
            let mut pos = node.span.start;
            let mut leaf = true;
            for child in report
                .tree
                .nodes
                .iter()
                .filter(|n| n.parent == Some(node.id))
            {
                assert_eq!(child.span.start, pos, "{}", node.name());
                assert!(child.span.end <= node.span.end);
                pos = child.span.end;
                leaf = false;
            }
            if !leaf {
                assert_eq!(node.span.end, pos, "{}", node.name());
            }
        }
        assert_eq!(
            report.tree.root().unwrap().span.byte_range(),
            0..FRAGMENT.len()
        );
    }

    #[test]
    fn reject_truncation_invalid_widths_counts_and_padding_without_partial_writes() {
        let check_error = |raw: &[u8]| {
            let mut input = ByteReader::from_slice(raw);
            let plain = CompactSampleToGroupBox::decode(&mut input).unwrap_err();
            let (report, tail) =
                CompactSampleToGroupBox::inspect_prefix(Bytes::copy_from_slice(raw));
            assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
            assert_eq!(tail.len(), input.remaining());
        };
        for end in 0..FRAGMENT.len() {
            check_error(&FRAGMENT[..end]);
        }
        for (i, byte) in [(0, 1), (1, 1), (3, 0xc4), (16, 5), (16, 0x52), (19, 1)] {
            let mut raw = FRAGMENT.to_vec();
            raw[i] = byte;
            check_error(&raw);
        }
        check_error(b"\0\0\0\0pasr\xff\xff\xff\xff");
        check_error(b"\0\0\0\x3cpasr\0\0\0\x01\xff\xff\xff\xff\xff\xff\xff\xff\0");
        let mut wire = BytesMut::from(&b"prefix"[..]);
        let original = CompactSampleToGroupBox::decode_exact(FRAGMENT).unwrap();
        assert!(original.check_scope(false).is_err());
        for change in 0..5 {
            let mut table = original.clone();
            match change {
                0 => table.patterns[0].pattern_length = 0,
                1 => table.patterns[0].sample_count = 1,
                2 => table.indices.clear(),
                3 => table.indices[0].sample_group_description_index = 8,
                _ => table.index_msb_indicates_fragment_local_description = false,
            }
            assert!(table.encode(&mut ByteWriter::new(&mut wire)).is_err());
            assert_eq!(&wire[..], b"prefix");
        }
    }

    #[test]
    fn large_repeats_do_not_expand_the_index_table_and_unrelated_groupings_round_trip() {
        for raw in [
            &b"\0\0\0\x55roll\0\0\0\x09\0\0\0\x01\x01\xff\x80"[..],
            b"\0\0\0\x2aroll\0\0\0\x01\0\x01\0\x04\xab\xcd",
            b"\0\0\0\x3froll\0\0\0\x01\0\0\0\x01\xff\xff\xff\xff\0\0\0\x01",
        ] {
            let parsed = CompactSampleToGroupBox::decode_exact(raw).unwrap();
            assert_eq!(parsed.indices.len(), 1);
            assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), raw);
            assert_eq!(
                CompactSampleToGroupBox::inspect_slice(raw).parsed.unwrap(),
                parsed
            );
        }
    }
}
