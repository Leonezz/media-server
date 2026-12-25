use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, FieldSpec, InspectLabel, StructSchema, WireDecode,
    WireDecodeWith, WireInspect, WireInspectWith,
};
use yams_diagnostics::SourceLocation;

use crate::{
    errors::{H264CodecError, H264CodecResult},
    nalu::NalUnit,
    nalu_header::NaluHeader,
    nalu_type::NALUType,
    pps::Pps,
    slice::{AvcParameterSets, SliceHeader},
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};

#[track_caller]
pub(crate) fn ue_u8(cursor: &mut impl BitCursor, field: FieldSpec) -> H264CodecResult<u8> {
    map_ue_u8(cursor, field, Ok)
}

#[track_caller]
pub(crate) fn map_ue_u8<T: InspectLabel>(
    cursor: &mut impl BitCursor,
    field: FieldSpec,
    map: impl FnOnce(u8) -> H264CodecResult<T>,
) -> H264CodecResult<T> {
    let origin = SourceLocation::caller();
    cursor.try_map_ue(field, |actual| {
        let byte = u8::try_from(actual).map_err(|source| H264CodecError::UnsignedByteRange {
            field: field.descriptor().name,
            actual,
            origin,
            source,
        })?;
        map(byte)
    })
}

#[track_caller]
pub(crate) fn se_i8(cursor: &mut impl BitCursor, field: FieldSpec) -> H264CodecResult<i8> {
    let origin = SourceLocation::caller();
    cursor.try_map_se(field, |actual| {
        i8::try_from(actual).map_err(|source| H264CodecError::SignedByteRange {
            field: field.descriptor().name,
            actual,
            origin,
            source,
        })
    })
}

impl WireInspect for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::read_nalu(cursor, None)
    }
}

impl WireInspectWith<&AvcParameterSets> for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        sets: &AvcParameterSets,
    ) -> Result<Self, Self::Error> {
        Self::read_nalu(cursor, Some(sets))
    }
}

impl NalUnit {
    pub(crate) fn read_nalu<C: ByteCursor>(
        cursor: &mut C,
        sets: Option<&AvcParameterSets>,
    ) -> Result<Self, H264CodecError> {
        Self::read_with_chroma(cursor, sets, |body| sets.and_then(|s| s.pps_chroma(body)))
    }

    pub(crate) fn read_with_chroma<C: ByteCursor>(
        cursor: &mut C,
        sets: Option<&AvcParameterSets>,
        chroma: impl FnOnce(&[u8]) -> Option<ChromaFormatIdc>,
    ) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let header = cursor.scope(f.header, NaluHeader::decode_wire)?;
        let body_start = cursor.current_byte_offset();
        let body = cursor.remaining_bytes(f.body);
        if C::TRACING {
            let tree = match header.nal_unit_type {
                NALUType::SPS => Sps::inspect_bytes(body.clone()).tree,
                NALUType::PPS => Pps::inspect_bytes_with(body.clone(), chroma(&body)).tree,
                NALUType::NonIDRSlice | NALUType::IDRSlice => {
                    SliceHeader::inspect_ebsp(header, &body, sets).tree
                }
                NALUType::SEI => crate::sei::inspect(&body, sets),
                NALUType::AccessUnitDelimiter => codec_h26x::inspect_aud(&body, false),
                _ => return Ok(Self { header, body }),
            };
            cursor.mount_subtree_here(body_start as u32, tree);
        }
        Ok(Self { header, body })
    }
}

impl WireDecode for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspectWith<NaluHeader> for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: NaluHeader,
    ) -> Result<Self, Self::Error> {
        let body = cursor.remaining_bytes(Self::F.body);
        Ok(Self { header, body })
    }
}

impl WireDecodeWith<NaluHeader> for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: NaluHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireInspectWith<(NaluHeader, usize)> for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (header, body_len): (NaluHeader, usize),
    ) -> Result<Self, Self::Error> {
        let body = cursor.bytes(Self::F.body, body_len)?;
        Ok(Self { header, body })
    }
}

impl WireDecodeWith<(NaluHeader, usize)> for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: (NaluHeader, usize),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

#[cfg(test)]
mod tests {
    use std::{num::TryFromIntError, ops::Range};

    use wire_codec::{
        BitHit, BitPos, BitRead,
        NodeStatus::{self, Invalid, Truncated},
        RbspBitReader, SyntaxTree,
        SyntaxValue::{self, Incomplete, Int, UInt},
        WireCodecError::UnexpectedEof,
    };
    use yams_diagnostics::{Diagnostic, find_source, reason};

    use super::*;
    use crate::{
        errors::H264CodecError::{
            SignedByteRange, UnknownChromaFormatIdc, UnsignedByteRange, Wire,
        },
        sps_ext::SpsExt,
        vui::VuiParameters,
    };

    fn failed_field(
        tree: &SyntaxTree,
        field: &str,
        bits: Range<u64>,
        status: NodeStatus,
        value: SyntaxValue,
    ) {
        let node = tree.find_by_path(field).unwrap();
        assert_eq!(node.status, status);
        assert_eq!(node.value, value);
        assert_eq!(
            node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
            bits
        );
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
        assert_eq!(tree.diagnostics[0].span, node.span);
    }

    fn pps_failure(bytes: &[u8], remaining_bits: usize) -> (H264CodecError, SyntaxTree) {
        let mut reader = RbspBitReader::new(bytes);
        let plain = Pps::decode_rbsp(ChromaFormatIdc::Chroma420, &mut reader).unwrap_err();
        assert!(reader.has_bits(remaining_bits));
        assert!(!reader.has_bits(remaining_bits + 1));
        let report = Pps::inspect_slice_with(bytes, ChromaFormatIdc::Chroma420);
        let traced = report.parsed.unwrap_err();
        assert!(find_source::<TryFromIntError>(&plain).is_some());
        assert!(find_source::<TryFromIntError>(&traced).is_some());
        assert_eq!(plain.diagnostic(), traced.diagnostic());
        (traced, report.tree)
    }

    #[test]
    fn fmo_explicit_group_indices_are_checked_at_the_signalled_bit_position() {
        // JM 19: three groups and sixteen map units. Entry 2 spans
        // PPS payload bits [25,27) and is coded as 01.
        let mut bytes = [0xc6, 0x70, 0x80, 0x31, 0x54, 0x48, 0x32, 0x43, 0xc8];
        let path = "slice_group.map_unit[2].slice_group_id";
        let report = Pps::inspect_slice_with(&bytes, ChromaFormatIdc::Chroma420);
        let pps = report.parsed.unwrap();
        assert_eq!(pps.try_to_nalu().unwrap().body.as_ref(), bytes);
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(
            node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
            25..27
        );
        assert_eq!(node.value, UInt(1));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        for (i, expected) in [0, 0, 1, 2, 0, 2, 2, 2, 2, 0, 2, 1, 0, 0, 1, 2]
            .iter()
            .enumerate()
        {
            let id = report
                .tree
                .find_by_path(&format!("slice_group.map_unit[{i}].slice_group_id"))
                .unwrap();
            assert_eq!(id.span.start.to_wire_bits(), 21 + 2 * i as u64);
            assert_eq!(id.span.effective_bits, 2);
            assert_eq!(id.value, UInt(*expected));
        }
        bytes[3] |= 0x40;
        let mut reader = RbspBitReader::new(&bytes);
        let plain = Pps::decode_rbsp(ChromaFormatIdc::Chroma420, &mut reader).unwrap_err();
        assert!(reader.has_bits(45) && !reader.has_bits(46));
        let report = Pps::inspect_slice_with(&bytes, ChromaFormatIdc::Chroma420);
        let traced = report.parsed.unwrap_err();
        assert_eq!(plain.diagnostic(), traced.diagnostic());
        failed_field(&report.tree, path, 25..27, Invalid, UInt(3));
    }

    #[test]
    fn oversized_ue_keeps_the_canonical_field_and_readable_prefix() {
        // IDs 0, two clear flags, one group, then ue(256) and two unread bits.
        let (error, tree) = pps_failure(&[0xc8, 0x04, 0x06], 2);
        let UnsignedByteRange {
            field,
            actual,
            origin,
            ..
        } = error
        else {
            panic!("expected unsigned range failure");
        };
        assert_eq!(field, "num_ref_idx_l0_default_active_minus1");
        assert_eq!(actual, 256);
        assert!(
            origin.file().replace('\\', "/").ends_with("pps/reader.rs")
                || origin.file() == "reader.rs"
        );
        assert!(origin.line() > 0);
        assert_eq!(
            error.diagnostic(),
            Some(
                reason!("h264.ue_u8_range", field, actual, min = 0u8, max = 255u8)
                    .with_origin(origin)
            )
        );
        failed_field(&tree, field, 5..22, Invalid, UInt(actual));
        let prefix = tree.find_by_path("num_slice_groups_minus1").unwrap();
        assert_eq!(prefix.status, NodeStatus::Ok);
        assert_eq!(prefix.span.end.to_wire_bits(), 5);
        assert!(
            tree.find_by_path("num_ref_idx_l1_default_active_minus1")
                .is_none()
        );
    }

    #[test]
    fn oversized_se_preserves_both_signs_and_stops_before_the_next_field() {
        for (byte, expected) in [(0x18, 128), (0x78, -129)] {
            let (error, tree) = pps_failure(&[0xce, 0, 0x20, byte, 0x80], 13);
            let SignedByteRange {
                field,
                actual,
                origin,
                ..
            } = error
            else {
                panic!("expected signed range failure");
            };
            assert_eq!(field, "pic_init_qp_minus26");
            assert_eq!(actual, expected);
            assert_eq!(
                error.diagnostic(),
                Some(
                    reason!("h264.se_i8_range", field, actual, min = -128i8, max = 127i8)
                        .with_origin(origin)
                )
            );
            failed_field(&tree, field, 10..27, Invalid, Int(actual));
            assert!(tree.find_by_path("pic_init_qs_minus26").is_none());
        }
    }

    #[test]
    fn short_golomb_suffix_stays_truncated_without_a_conversion_error() {
        for (bytes, field, start, available) in [
            (
                &[0xc8, 0x04][..],
                "num_ref_idx_l0_default_active_minus1",
                5,
                2,
            ),
            (&[0xce, 0, 0x20][..], "pic_init_qp_minus26", 10, 5),
        ] {
            let mut reader = RbspBitReader::new(bytes);
            let plain = Pps::decode_rbsp(ChromaFormatIdc::Chroma420, &mut reader).unwrap_err();
            assert!(!reader.has_bits(1));
            let report = Pps::inspect_slice_with(bytes, ChromaFormatIdc::Chroma420);
            for error in [plain, report.parsed.unwrap_err()] {
                let Wire(UnexpectedEof {
                    unit: "bits",
                    needed: 8,
                    remaining,
                    ..
                }) = error
                else {
                    panic!("expected a truncated eight-bit suffix");
                };
                assert_eq!(remaining, available);
                assert!(find_source::<TryFromIntError>(&error).is_none());
            }
            failed_field(
                &report.tree,
                field,
                start..bytes.len() as u64 * 8,
                Truncated,
                Incomplete,
            );
        }
    }

    #[test]
    fn oversized_ue_keeps_physical_offsets_across_rbsp_escapes() {
        // ue(2^23) occupies 47 logical bits. Both 0x03 escape bytes are on the wire.
        let (error, tree) = pps_failure(&[0, 0, 3, 1, 0, 0, 3, 3], 1);
        assert!(matches!(
            error,
            UnsignedByteRange {
                actual: 8_388_608,
                ..
            }
        ));
        let field = "pic_parameter_set_id";
        failed_field(&tree, field, 0..63, Invalid, UInt(1 << 23));
        let node = tree.find_by_path(field).unwrap();
        assert_eq!(node.span.effective_bits, 47);
        assert_eq!(tree.ebsp_escapes, [2, 6]);
        for byte in [2, 6] {
            assert_eq!(
                tree.node_at_bit(BitPos::from_byte(byte)),
                BitHit::EmulationPreventionByte {
                    byte: byte as u32,
                    enclosing_node: Some(node.id),
                }
            );
        }
    }

    #[test]
    fn valid_pps_id_and_qp_boundaries_keep_the_original_encoding() {
        for (byte, qp) in [(0xae, -26), (0x96, 25)] {
            let bytes = [0x00, 0x80, 0x4e, 0x01, byte, 0x20];
            let mut reader = RbspBitReader::new(&bytes);
            let plain = Pps::decode_rbsp(ChromaFormatIdc::Chroma420, &mut reader).unwrap();
            let report = Pps::inspect_slice_with(&bytes, ChromaFormatIdc::Chroma420);
            for pps in [plain, report.parsed.unwrap()] {
                assert_eq!(pps.pic_parameter_set_id, 255);
                assert_eq!(pps.pic_init_qp_minus26, qp);
                assert_eq!(NalUnit::from(&pps).body.as_ref(), &bytes);
            }
            assert!(report.tree.diagnostics.is_empty());
            let id = report.tree.find_by_path("pic_parameter_set_id").unwrap();
            assert_eq!(id.value, UInt(255));
            assert_eq!(id.span.effective_bits, 17);
            let value = report.tree.find_by_path("pic_init_qp_minus26").unwrap();
            assert_eq!(value.value, Int(qp.into()));
            assert_eq!(value.span.start.to_wire_bits(), 26);
        }
    }

    #[test]
    fn nested_ue_conversions_keep_the_failed_field_and_enum_errors_stay_distinct() {
        let bytes = [0x18, 0x04, 0x05];
        let mut reader = RbspBitReader::new(&bytes);
        let plain = VuiParameters::decode_bits_cursor(&mut reader).unwrap_err();
        let vui = VuiParameters::inspect_slice(&bytes);
        assert_eq!(
            plain.diagnostic(),
            vui.parsed.as_ref().unwrap_err().diagnostic()
        );
        assert_eq!(reader.read_bits(2).unwrap(), 1);
        assert!(!reader.has_bits(1));
        let sps = Sps::inspect_slice(&[100, 0, 30, 0x80, 0x40, 0x50]);
        let ext = SpsExt::inspect_slice(&[0x80, 0x40, 0x50]);
        for (error, tree, name, bits) in [
            (
                vui.parsed.unwrap_err(),
                vui.tree,
                "chroma_sample_loc_type_bottom_field",
                5..22,
            ),
            (
                sps.parsed.unwrap_err(),
                sps.tree,
                "chroma_format_idc",
                25..42,
            ),
            (ext.parsed.unwrap_err(), ext.tree, "aux_format_idc", 1..18),
        ] {
            assert!(matches!(error, UnsignedByteRange { actual: 256, field, .. } if field == name));
            assert!(find_source::<TryFromIntError>(&error).is_some());
            failed_field(&tree, name, bits, Invalid, UInt(256));
        }
        let unknown = Sps::inspect_slice(&[100, 0, 30, 0x80, 0x40, 0x10]);
        assert!(matches!(unknown.parsed, Err(UnknownChromaFormatIdc(255))));
        failed_field(
            &unknown.tree,
            "chroma_format_idc",
            25..42,
            Invalid,
            UInt(255),
        );
    }
}
