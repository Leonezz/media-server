//! Stream access point sample groups, ISO/IEC 14496-12:2026 §10.6.

#[cfg(feature = "av2")]
mod av2;
#[cfg(feature = "av2")]
pub use av2::{Av2LayerIdentifier, Av2OperatingPointIdentifier, Av2SapTarget};

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, FieldSpec, InspectLabel, MsbBitReader,
    StructSchema, WireDecode, WireEncode, WireInspect, WireSchema,
};

use super::{SampleGroupDescriptionEntry, SampleGroupMapping};
use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
};

const METHOD_BITS: u32 = 4;
const TARGET_BITS: u32 = u32::BITS - METHOD_BITS;
const SAP_BITS: u32 = 4;
const DEPENDENT: u8 = 0x80;

fn invalid(field: &'static str, reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::SGPD,
        field,
        reason: reason.into(),
    }
}

/// Grouping parameter for a stream access point. The derived media format
/// defines the interpretation of every nonzero identification method.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "sap_grouping_type_parameter", spec = media_standards::ISO_14496_12_2026, syntax = "10.6.1")]
pub struct SapGroupParameter {
    /// Target identifier, reserved when the method selects the entire track.
    #[wire(domain = Contextual)]
    target_layers: u32,
    /// Zero selects every layer represented by the track.
    #[wire(domain = Contextual)]
    layer_id_method_idc: u8,
}

impl SapGroupParameter {
    /// Check the sizes of the two fields without imposing codec-specific rules.
    pub fn try_new(target_layers: u32, layer_id_method_idc: u8) -> Mp4FormatResult<Self> {
        if target_layers >= 1 << TARGET_BITS || layer_id_method_idc >= 1 << METHOD_BITS {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SBGP,
                field: "grouping_type_parameter",
                reason: "SAP target and method must fit in 28 and 4 bits".into(),
            });
        }
        Ok(Self {
            target_layers,
            layer_id_method_idc,
        })
    }

    /// Raw value, without assigning meaning to reserved target bits.
    pub const fn target_layers(self) -> u32 {
        self.target_layers
    }

    /// The method as signalled, including methods defined by other formats.
    pub const fn layer_id_method_idc(self) -> u8 {
        self.layer_id_method_idc
    }

    fn read<B: BitCursor>(b: &mut B) -> Mp4FormatResult<Self> {
        let f = Self::F;
        Ok(Self {
            target_layers: b.u32_bits(f.target_layers, TARGET_BITS)?,
            layer_id_method_idc: b.u8_bits(f.layer_id_method_idc, METHOD_BITS)?,
        })
    }

    pub(super) fn decode<C: ByteCursor>(c: &mut C, field: FieldSpec) -> Mp4FormatResult<u32> {
        c.msb_fields::<4, _, _, _, _>(field, Self::read)
            .map(u32::from)
    }

    pub(super) fn canonical_word(self) -> u32 {
        if self.layer_id_method_idc == 0 {
            0
        } else {
            self.into()
        }
    }
}

impl From<u32> for SapGroupParameter {
    fn from(raw: u32) -> Self {
        Self::read(&mut MsbBitReader::new(&raw.to_be_bytes()))
            .expect("complete 32-bit SAP parameter")
    }
}

impl From<SapGroupParameter> for u32 {
    fn from(value: SapGroupParameter) -> Self {
        (value.target_layers << METHOD_BITS) | u32::from(value.layer_id_method_idc)
    }
}

impl SampleGroupMapping {
    /// Only an explicit parameter on a `sap ` mapping has this syntax.
    pub fn sap_parameter(&self) -> Option<SapGroupParameter> {
        if self.grouping_type() != FourCC::SAP {
            return None;
        }
        self.grouping_type_parameter().map(SapGroupParameter::from)
    }
}

/// One of the four-bit codes for which the sample group defines no SAP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnassignedSapType(u8);

impl From<UnassignedSapType> for u64 {
    fn from(code: UnassignedSapType) -> Self {
        code.0.into()
    }
}

/// Annex I stream access point types. Unlike the three-bit segment-index
/// field, this sample group reserves zero and carries a fourth bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "mp4.sap.type", spec = media_standards::ISO_14496_12_2026, clause = "10.6.3")]
pub enum SapType {
    #[inspect(value = 0, status = reserved)]
    ReservedZero,
    #[inspect(value = 1)]
    Type1,
    #[inspect(value = 2)]
    Type2,
    #[inspect(value = 3)]
    Type3,
    #[inspect(value = 4)]
    Type4,
    #[inspect(value = 5)]
    Type5,
    #[inspect(value = 6)]
    Type6,
    #[inspect(value = 7, status = reserved)]
    ReservedSeven,
    #[inspect(range = 8..=15, status = unspecified)]
    Unassigned(UnassignedSapType),
}

impl TryFrom<u8> for SapType {
    type Error = Mp4FormatError;

    fn try_from(code: u8) -> Mp4FormatResult<Self> {
        Ok(match code {
            0 => Self::ReservedZero,
            1 => Self::Type1,
            2 => Self::Type2,
            3 => Self::Type3,
            4 => Self::Type4,
            5 => Self::Type5,
            6 => Self::Type6,
            7 => Self::ReservedSeven,
            8..=15 => Self::Unassigned(UnassignedSapType(code)),
            _ => return Err(invalid("SAP_type", "SAP type exceeds four bits")),
        })
    }
}

impl From<SapType> for u8 {
    fn from(code: SapType) -> Self {
        match code {
            SapType::ReservedZero => 0,
            SapType::Type1 => 1,
            SapType::Type2 => 2,
            SapType::Type3 => 3,
            SapType::Type4 => 4,
            SapType::Type5 => 5,
            SapType::Type6 => 6,
            SapType::ReservedSeven => 7,
            SapType::Unassigned(code) => code.0,
        }
    }
}

impl SapType {
    /// Only the six types in Annex I identify a usable stream access point.
    pub const fn is_defined(self) -> bool {
        !matches!(
            self,
            Self::ReservedZero | Self::ReservedSeven | Self::Unassigned(_)
        )
    }
}

/// A stream access point description for a `sap ` sample group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "SAPEntry", spec = media_standards::ISO_14496_12_2026, syntax = "10.6.2", semantics = "10.6.3")]
#[wire_scope(bits, doc = "Packed access point description.")]
#[wire_transient(reserved, domain = Reserved, doc = "Ignored when reading and set to zero when writing.")]
pub struct SapEntry {
    /// Whether accessing the targets can require decoding reference layers.
    /// The track binding must disallow this flag for non-layered media.
    #[wire(domain = Flag)]
    pub dependent_flag: bool,
    /// Type of stream access point for the indicated targets.
    #[wire(rename = "SAP_type", values = SapType)]
    pub sap_type: SapType,
}

impl SapEntry {
    pub(super) const LEN: usize = 1;

    pub(super) fn check_length(field: &'static str, length: usize) -> Mp4FormatResult<()> {
        if length == Self::LEN {
            Ok(())
        } else {
            Err(invalid(field, "SAPEntry occupies exactly one byte"))
        }
    }
}

impl WireInspect for SapEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let f = Self::F;
        c.msb_fields::<1, _, _, _, _>(f.bits, |b| {
            let dependent_flag = b.bit(f.dependent_flag)?;
            b.u8_bits(f.reserved, 3)?;
            let sap_type = b.try_map_bits(f.sap_type, SAP_BITS, |v| SapType::try_from(v as u8))?;
            Ok(Self {
                dependent_flag,
                sap_type,
            })
        })
    }
}

impl WireDecode for SapEntry {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SapEntry {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        if !self.sap_type.is_defined() {
            return Err(invalid("SAP_type", "only SAP types 1 to 6 are defined"));
        }
        let dependency = if self.dependent_flag { DEPENDENT } else { 0 };
        writer.write_u8(dependency | u8::from(self.sap_type));
        Ok(())
    }
}

impl TryFrom<SapEntry> for SampleGroupDescriptionEntry {
    type Error = Mp4FormatError;

    fn try_from(value: SapEntry) -> Mp4FormatResult<Self> {
        Ok(Self {
            payload: value.encode_to_bytes()?,
        })
    }
}

impl SampleGroupDescriptionEntry {
    /// Interpret a description from a `sap ` table using the same entry grammar.
    pub fn as_sap(&self) -> Mp4FormatResult<SapEntry> {
        SapEntry::check_length("entries", self.payload.len())?;
        SapEntry::decode_exact(self.payload.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boxes::{
        CompactSampleToGroupBox as Compact, SampleGroupDescriptionBox as Table,
        SampleToGroupBox as Runs,
    };
    use bytes::{Bytes, BytesMut};
    use wire_codec::{BitHit, BitPos, InspectOptions, NodeStatus, SyntaxTree, SyntaxValue};

    const RUNS: &[u8] = b"\x01\0\0\0sap \x12\x34\x56\x7e\0\0\0\x01\0\0\0\x02\0\0\0\x01";
    const COMPACT: &[u8] = b"\0\0\0\x40sap \x12\x34\x56\x7e\0\0\0\x01\x11\x10";
    const FIXED: &[u8] = b"\x01\0\0\0sap \0\0\0\x01\0\0\0\x02\xf1\x06";
    const VARIABLE: &[u8] = b"\x01\0\0\0sap \0\0\0\0\0\0\0\x02\0\0\0\x01\x03\0\0\0\x01\x82";

    fn field(
        tree: &SyntaxTree,
        path: &str,
        start: usize,
        end: usize,
        value: SyntaxValue,
        clause: &str,
    ) {
        let node = tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in {tree}"));
        assert_eq!(node.value, value);
        assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
        assert_eq!(node.span.end, BitPos::from_total_bits(0, end));
        assert_eq!(node.status, NodeStatus::Ok);
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::ISO_14496_12_2026 && r.clause == Some(clause))
        );
        for bit in start..end {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(node.id)
            );
        }
    }

    #[test]
    fn both_mappings_use_the_same_parameter_bits_and_preserve_derived_methods() {
        let runs = Runs::inspect_slice(RUNS);
        let compact = Compact::inspect_slice(COMPACT);
        let a = Runs::decode_exact(RUNS).unwrap();
        let b = Compact::decode_exact(COMPACT).unwrap();
        assert_eq!(runs.parsed.unwrap(), a);
        assert_eq!(compact.parsed.unwrap(), b);
        assert_eq!(a.encode_to_bytes().unwrap().as_ref(), RUNS);
        assert_eq!(b.encode_to_bytes().unwrap().as_ref(), COMPACT);
        for tree in [&runs.tree, &compact.tree] {
            field(
                tree,
                "grouping_type_parameter.target_layers",
                64,
                92,
                SyntaxValue::UInt(0x1234567),
                "10.6.1",
            );
            field(
                tree,
                "grouping_type_parameter.layer_id_method_idc",
                92,
                96,
                SyntaxValue::UInt(14),
                "10.6.1",
            );
        }
        for end in 8..12 {
            let a = &RUNS[..end];
            let b = &COMPACT[..end];
            let runs = Runs::inspect_slice(a);
            let compact = Compact::inspect_slice(b);
            assert_eq!(
                runs.parsed.unwrap_err().to_string(),
                Runs::decode_exact(a).unwrap_err().to_string()
            );
            assert_eq!(
                compact.parsed.unwrap_err().to_string(),
                Compact::decode_exact(b).unwrap_err().to_string()
            );
            for tree in [&runs.tree, &compact.tree] {
                let field = tree.find_by_path("grouping_type_parameter").unwrap();
                assert_eq!(field.status, NodeStatus::Truncated);
                assert_eq!(field.span.byte_range(), 8..end);
            }
        }
        for mapping in [SampleGroupMapping::Runs(a), SampleGroupMapping::Compact(b)] {
            let value = mapping.sap_parameter().unwrap();
            assert_eq!(value.target_layers(), 0x1234567);
            assert_eq!(value.layer_id_method_idc(), 14);
            assert_eq!(value, SapGroupParameter::try_new(0x1234567, 14).unwrap());
            assert_eq!(Some(u32::from(value)), mapping.grouping_type_parameter());
        }
        assert!(SapGroupParameter::try_new(1 << 28, 0).is_err());
        assert!(SapGroupParameter::try_new(0, 16).is_err());
        assert_eq!(
            u32::from(SapGroupParameter::try_new((1 << 28) - 1, 15).unwrap()),
            u32::MAX
        );
    }

    #[test]
    fn only_explicit_sap_parameters_select_targets_and_reserved_target_bits_write_zero() {
        let absent = &b"\0\0\0\0sap \0\0\0\0"[..];
        assert!(
            SampleGroupMapping::Runs(Runs::decode_exact(absent).unwrap())
                .sap_parameter()
                .is_none()
        );
        let mut absent = COMPACT.to_vec();
        absent[3] = 0;
        absent.drain(8..12);
        let compact = Compact::decode_exact(&absent[..]).unwrap();
        assert_eq!(compact.encode_to_vec().unwrap(), absent);
        assert!(
            SampleGroupMapping::Compact(compact)
                .sap_parameter()
                .is_none()
        );
        for bytes in [RUNS, COMPACT] {
            let mut raw = bytes.to_vec();
            raw[11] = 0x70;
            let parse = |raw: &[u8]| {
                if bytes == RUNS {
                    SampleGroupMapping::Runs(Runs::decode_exact(raw).unwrap())
                } else {
                    SampleGroupMapping::Compact(Compact::decode_exact(raw).unwrap())
                }
            };
            let mapping = parse(&raw);
            let param = mapping.sap_parameter().unwrap();
            assert_eq!(param.layer_id_method_idc(), 0);
            assert_eq!(param.target_layers(), 0x1234567);
            assert_eq!(&mapping.encode_box(false).unwrap()[16..20], &[0; 4]);
            raw[4..8].copy_from_slice(b"extn");
            let other = parse(&raw);
            assert!(other.sap_parameter().is_none());
            assert_eq!(&other.encode_box(false).unwrap()[8..], raw);
        }
    }

    #[test]
    fn one_byte_entries_keep_wire_evidence_but_clear_reserved_bits_on_encode() {
        use SyntaxValue::{Bool, UInt};
        let raw = Bytes::from_static(FIXED);
        let group = Table::decode_exact(raw.clone()).unwrap();
        let report = Table::inspect_bytes(raw.clone());
        assert_eq!(report.parsed.unwrap(), group);
        assert_eq!(group.entries[0].payload.as_ptr(), raw[16..].as_ptr());
        let entry = group.entries[0].as_sap().unwrap();
        assert_eq!(
            entry,
            SapEntry {
                dependent_flag: true,
                sap_type: SapType::Type1
            }
        );
        let clean = SampleGroupDescriptionEntry::try_from(entry).unwrap();
        assert_eq!(clean.payload.as_ref(), &[0x81]);
        let mut canonical = FIXED.to_vec();
        canonical[16] = 0x81;
        assert_eq!(group.encode_to_vec().unwrap(), canonical);
        for (field_name, start, end, value) in [
            ("entries[0].sap.bits.dependent_flag", 128, 129, Bool(true)),
            ("entries[0].sap.bits.reserved", 129, 132, UInt(7)),
            ("entries[0].sap.bits.SAP_type", 132, 136, UInt(1)),
            ("entries[1].sap.bits.SAP_type", 140, 144, UInt(6)),
        ] {
            field(&report.tree, field_name, start, end, value, "10.6.2");
        }
        for code in 0..=15u8 {
            let mut raw = canonical.clone();
            raw[17] = code;
            let table = Table::decode_exact(&raw[..]).unwrap();
            let sap = table.entries[1].as_sap().unwrap();
            assert_eq!(u8::from(sap.sap_type), code);
            let mut buf = BytesMut::from(&b"prefix"[..]);
            let result = table.encode(&mut ByteWriter::new(&mut buf));
            if (1..=6).contains(&code) {
                result.unwrap();
                assert_eq!(&buf[6..], raw);
            } else {
                assert!(matches!(
                    result,
                    Err(Mp4FormatError::InvalidField {
                        field: "SAP_type",
                        ..
                    })
                ));
                assert_eq!(&buf[..], b"prefix");
            }
        }
    }

    #[test]
    fn versioned_lengths_and_truncation_report_the_original_field() {
        for input in [
            &b"\0\0\0\0sap \0\0\0\x02\x01\x02"[..],
            VARIABLE,
            b"\x02\0\0\0sap \0\0\0\x01\0\0\0\x01\0\0\0\x01\x05",
            b"\x03\0\0\0sap \0\0\0\x01\0\x01\0\x01\0\0\0\x01\x06",
        ] {
            let plain = Table::decode_exact(input).unwrap();
            assert_eq!(Table::inspect_slice(input).parsed.unwrap(), plain);
            assert_eq!(plain.encode_to_bytes().unwrap().as_ref(), input);
            let mut extra = input.to_vec();
            extra.extend_from_slice(b"next");
            let (parsed, rest) = Table::decode_prefix(&extra[..]).unwrap();
            assert_eq!(parsed, plain);
            assert_eq!(rest, b"next");
            for end in 0..input.len() {
                let prefix = &input[..end];
                let report = Table::inspect_slice(prefix);
                assert_eq!(
                    report.parsed.unwrap_err().to_string(),
                    Table::decode_exact(prefix).unwrap_err().to_string()
                );
                if end + 1 == input.len() {
                    let path = format!("entries[{}].sap", plain.entries.len() - 1);
                    let node = report.tree.find_by_path(&path).unwrap();
                    assert_eq!(node.status, NodeStatus::Truncated);
                    assert_eq!(node.span.byte_range(), end..end);
                }
            }
        }
        for (bytes, at, path) in [
            (FIXED, 8, "default_length"),
            (VARIABLE, 21, "description_length[1]"),
        ] {
            let mut bad = bytes.to_vec();
            bad[at + 3] = 2;
            let report = Table::inspect_slice(&bad);
            assert_eq!(
                report.parsed.unwrap_err().to_string(),
                Table::decode_exact(&bad[..]).unwrap_err().to_string()
            );
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.span.byte_range(), at..at + 4);
            assert_eq!(field.value, SyntaxValue::UInt(2));
        }
    }

    #[test]
    fn omitted_sap_descriptions_still_validate_and_locate_the_failing_entry() {
        let mut raw = VARIABLE[..16].to_vec();
        let count = 64u32;
        raw[12..16].copy_from_slice(&count.to_be_bytes());
        for _ in 0..count {
            raw.extend_from_slice(b"\0\0\0\x01\x03");
        }
        let inspect = |bytes: &[u8]| {
            Table::inspect_bytes_with_options(
                Bytes::copy_from_slice(bytes),
                InspectOptions::new().with_table_inline_limit(1),
            )
        };
        let report = inspect(&raw);
        assert_eq!(
            report.parsed.unwrap(),
            Table::decode_exact(&raw[..]).unwrap()
        );
        assert_eq!(report.tree.omitted_entry_count(), u64::from(count) - 1);
        assert!(!report.tree.output_budget_exhausted);

        let at = 16 + 43 * 5;
        raw[at + 3] = 2;
        let report = inspect(&raw);
        assert_eq!(
            report.parsed.unwrap_err().to_string(),
            Table::decode_exact(&raw[..]).unwrap_err().to_string()
        );
        let field = report.tree.find_by_path("description_length[43]").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.byte_range(), at..at + 4);

        raw[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(
            inspect(&raw).parsed,
            Err(Mp4FormatError::SizeOverflow("expanded sgpd entries"))
        ));
    }
}
