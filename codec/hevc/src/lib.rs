//! Normative Zero-I/O ITU-T H.265 / HEVC codec structures built on [`wire_codec`]:
//! - **ITU-T H.265 §7.3.1.2**: 2-byte NAL unit header ([`nalu::HevcNaluHeader`], [`nalu::HevcNaluType`], zero-copy [`nalu::HevcNalUnit`])
//! - **ITU-T H.265 §7.3.2 & §7.3.3**: [`ptl::HevcProfileTierLevel`], [`params::HevcVps`], [`params::HevcSps`] (with conformance-window cropping), and [`params::HevcPps`]
//! - **ITU-T H.265 §7.3.6**: Base-layer slice headers with [`slice::HevcParameterSets`] context
//! - **ITU-T H.265 §8.3**: Base-layer picture order, reference sets and slice lists with [`picture::PictureTracker`]
//! - **ITU-T H.265 Annexes D & E**: Prefix SEI recovery and timing with SPS VUI/HRD context
//! - [`hvcc::HevcDecoderConfigurationRecord`] (`hvcC`) follows ISO/IEC 14496-15:2024 §8.3.2.1.
//! - RFC 6381 `hvc1.*` / `hev1.*` suffix formatting and parsing use ISO/IEC 14496-15:2022 Annex E.3.

#[cfg(feature = "decode")]
pub mod decode;
pub mod errors;
pub mod hvcc;
pub mod nalu;
pub mod params;
pub mod picture;
pub mod picture_hash;
pub mod ptl;
pub mod sei;
pub mod slice;
pub mod vui;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_codec::{
        BitPos, NodeStatus, PayloadProgress, WireDecode, WireEncode, WireInspect, WireInspectWith,
    };

    use crate::{
        errors::HevcCodecError,
        hvcc::{HevcDecoderConfigurationRecord, HevcNaluLengthSize, HvccNaluStream},
        nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
        params::{HevcConformanceWindow, HevcMaxLayersMinus1, HevcPps, HevcSps, HevcVps},
        ptl::{HevcConstraintFlags, HevcProfileTierLevel},
    };

    #[test]
    fn nal_unit_type_table_matches_every_header_code() {
        use wire_codec::{BitHit, InspectLabel, InspectValues, ValueKey, ValueStatus};

        for code in 0..64u8 {
            let raw = [code << 1, 1];
            let plain = HevcNaluHeader::decode_exact(&raw[..]).unwrap();
            let report = HevcNaluHeader::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(plain.encode_to_bytes().unwrap().as_ref(), &raw);
            assert_eq!(HevcNaluType::from_header_byte(raw[0]), plain.nal_unit_type);
            let node = report
                .tree
                .find_by_path("nalu_header.nal_unit_type")
                .unwrap();
            assert_eq!(node.value, wire_codec::SyntaxValue::UInt(u64::from(code)));
            assert_eq!(node.span.start, BitPos::new(0, 1));
            assert_eq!(node.span.end, BitPos::new(0, 7));
            for bit in 1..=6 {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::new(0, bit)),
                    BitHit::Node(node.id)
                );
            }
            let entry = HevcNaluType::TABLE.lookup(u64::from(code)).unwrap();
            assert!(std::ptr::eq(
                plain.nal_unit_type.value_info().unwrap(),
                entry
            ));
            assert!(std::ptr::eq(node.value_info().unwrap(), entry));
            assert_eq!(
                plain.nal_unit_type.inspect_label().as_deref(),
                Some(entry.label)
            );
            assert_eq!(node.meaning.as_deref(), Some(entry.label));
            assert_eq!(
                node.semantics().refs().next().unwrap().citation(),
                "ITU-T H.265 Table 7-1"
            );
        }
        for (code, label) in [
            (10, "RSV_VCL_N10"),
            (11, "RSV_VCL_R11"),
            (12, "RSV_VCL_N12"),
            (13, "RSV_VCL_R13"),
            (14, "RSV_VCL_N14"),
            (15, "RSV_VCL_R15"),
        ] {
            let entry = HevcNaluType::TABLE.lookup(code).unwrap();
            assert_eq!(entry.key, ValueKey::Exact(code));
            assert_eq!(entry.label, label);
            assert_eq!(entry.status, ValueStatus::Reserved);
            assert_eq!(
                entry.summary.unwrap().contains("non-reference"),
                code % 2 == 0
            );
        }
        assert!(HevcNaluType::TABLE.lookup(64).is_none());
        assert!(HevcNaluType::ReservedVcl(33).value_info().is_none());
        assert_eq!(
            HevcNaluType::TABLE.lookup(22).unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
        assert_eq!(
            HevcNaluType::TABLE.lookup(63).unwrap().status,
            wire_codec::ValueStatus::Unspecified
        );
    }

    #[test]
    fn hevc_suffix_tracks_repeated_constraint_bytes_and_preserves_parse_errors() {
        use wire_codec::{BitHit, SyntaxValue, TextInspect};
        use yams_diagnostics::{Diagnostic, find_source};
        let valid = " hev1.A1.6.L120.B0.B0 ";
        let report = HevcProfileTierLevel::inspect_text(valid);
        let ptl = report.parsed.unwrap();
        assert_eq!(ptl, valid.parse().unwrap());
        assert_eq!(ptl.general_profile_compatibility_flags, 6u32.reverse_bits());
        let mut end = 0;
        for node in &report.tree.nodes[1..] {
            assert_eq!(node.span.byte_range().start, end);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            end = node.span.byte_range().end;
        }
        assert_eq!(end, valid.len());
        let first = report
            .tree
            .find_by_path("general_constraint_indicator_flags[0]")
            .unwrap();
        let second = report
            .tree
            .find_by_path("general_constraint_indicator_flags[1]")
            .unwrap();
        assert_eq!(first.span.byte_range(), 16..18);
        assert_eq!(second.span.byte_range(), 19..21);
        assert_eq!(second.value, SyntaxValue::UInt(0xB0));
        for (text, path, range, code) in [
            (
                "hvc1.1.6.L120.B0.PRIVATE",
                "general_constraint_indicator_flags[1]",
                17..24,
                "wire.invalid_integer",
            ),
            (
                "1.6.\u{2603}120",
                "general_tier_flag",
                4..7,
                "wire.invalid_text",
            ),
            ("1.6.L", "general_level_idc", 5..5, "wire.invalid_integer"),
            (
                "1.6.L120.0.0.0.0.0.0.0",
                "extra",
                21..22,
                "wire.invalid_text",
            ),
            (
                "32.6.H120",
                "general_profile_idc",
                0..2,
                "hevc.parameter_set",
            ),
        ] {
            let report = HevcProfileTierLevel::inspect_text(text);
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.status, NodeStatus::Invalid);
            for err in [
                report.parsed.unwrap_err(),
                text.parse::<HevcProfileTierLevel>().unwrap_err(),
            ] {
                assert_eq!(err.diagnostic().unwrap().code(), code);
                assert_eq!(
                    find_source::<std::num::ParseIntError>(&err).is_some(),
                    code == "wire.invalid_integer"
                );
                assert!(!format!("{err} {err:?}").contains("PRIVATE"));
            }
        }
    }

    #[test]
    fn dolby_rpu_requires_the_transport_and_prefix_and_preserves_escaped_tail_positions() {
        use wire_codec::{BitHit, SyntaxValue};
        for (ty, second, prefix, matched) in [
            (0x7c, 1, 0x19, true),
            (0x7c, 1, 0x18, false),
            (0x7c, 2, 0x19, false),
            (0x7c, 9, 0x19, false),
            (0x7e, 1, 0x19, false),
        ] {
            // Independent profile 8.1 mapping-only RPU, including two escapes.
            let data = [
                ty, second, prefix, 0x08, 0x09, 0x08, 0x40, 0x61, 0x36, 0x50, 0x4f, 0x00, 0x3f,
                0xf8, 0x01, 0xff, 0xc0, 0x0f, 0xff, 0xd0, 0x00, 0x00, 0x08, 0x00, 0x00, 0x06, 0x80,
                0x00, 0x00, 0x40, 0x00, 0x00, 0x34, 0x00, 0x00, 0x03, 0x02, 0x00, 0x00, 0x03, 0x00,
                0xa6, 0x20, 0x6a, 0x4a, 0x80,
            ];
            let report = HevcNalUnit::inspect_slice(&data);
            assert_eq!(
                report.parsed.unwrap(),
                HevcNalUnit::decode_exact(&data[..]).unwrap()
            );
            let tree = report.tree;
            assert!(tree.diagnostics.is_empty() && tree.coverage().root_ok);
            assert_eq!(tree.coverage().opaque_ranges, usize::from(!matched));
            let payload = tree.find_by_path("ebsp_payload").unwrap();
            let expected = if matched {
                HevcNalUnit::F.payload
            } else {
                HevcNalUnit::F.unspecified_payload
            };
            assert_eq!(payload.semantics().field.key, expected.descriptor().key);
            assert_eq!(payload.is_opaque(), !matched);
            let kind = tree.find_by_path("rpu_type");
            assert_eq!(kind.is_some(), matched);
            if let Some(kind) = kind {
                assert_eq!(kind.value, SyntaxValue::UInt(2));
                assert_eq!(kind.span.start, BitPos::from_byte(3));
                assert_eq!(tree.ebsp_escapes, vec![35, 39]);
                assert!(matches!(
                    tree.node_at_bit(BitPos::new(35, 0)),
                    BitHit::EmulationPreventionByte { byte: 35, .. }
                ));
                let crc = tree.find_by_path("rpu_data_crc32").unwrap();
                assert_eq!(crc.span.start, BitPos::new(41, 0));
                assert_eq!(crc.span.end, BitPos::from_byte(data.len() - 1));
                assert_eq!(crc.value, SyntaxValue::UInt(0xa6206a4a));
                assert_eq!(tree.node_at_bit(crc.span.start), BitHit::Node(crc.id));

                let padded = [&data[..], &[0, 0, 3]].concat();
                let report = HevcNalUnit::inspect_slice(&padded);
                assert_eq!(
                    report.parsed.unwrap(),
                    HevcNalUnit::decode_exact(&padded[..]).unwrap()
                );
                let outer = report.tree.find_by_path("ebsp_payload").unwrap();
                assert_eq!(outer.span.end, BitPos::from_byte(padded.len()));
                assert_eq!(outer.span.effective_bits, 352);
                assert_eq!(report.tree.ebsp_escapes, [35, 39, 48]);
                assert!(
                    matches!(report.tree.node_at_bit(BitPos::from_byte(48)), BitHit::EmulationPreventionByte { byte: found,.. } if found == 48)
                );
            }
        }
    }

    #[test]
    fn test_hevc_nalu_header_and_forbidden_zero_and_temporal_id_validation() {
        let hdr = HevcNaluHeader::try_from([0x40, 0x01]).unwrap();
        assert_eq!(hdr.nal_unit_type, HevcNaluType::VpsNut);
        assert_eq!(<[u8; 2]>::from(hdr), [0x40, 0x01]);
        assert!(HevcNaluType::try_from(64u8).is_err());
        assert_eq!(u8::from(HevcNaluType::try_from(33u8).unwrap()), 33);
        assert!(HevcMaxLayersMinus1::try_from(64u8).is_err());
        assert!(HevcConstraintFlags::try_from(1u64 << 48).is_err());

        assert!(HevcNaluType::IdrWRadl.is_vcl());
        assert!(HevcNaluType::IdrWRadl.is_irap());
        assert!(HevcNaluType::IdrWRadl.is_idr());
        for t in 0..=63 {
            let kind = HevcNaluType::try_from(t).unwrap();
            assert_eq!(kind.is_irap(), (16..=23).contains(&t));
            assert_eq!(kind.is_random_access(), (16..=21).contains(&t));
        }

        assert!(matches!(
            HevcNaluHeader::try_from([0xC0, 0x01]),
            Err(HevcCodecError::NonZeroForbiddenBit)
        ));
        assert!(matches!(
            HevcNaluHeader::try_from([0x40, 0x00]),
            Err(HevcCodecError::InvalidTemporalIdPlus1(0))
        ));
    }

    #[test]
    fn test_hevc_vps_sps_pps_conformance_crop_hvcc_and_rfc6381_roundtrip() {
        let ptl = HevcProfileTierLevel::default();
        assert_eq!(ptl.rfc6381_suffix(), "1.6.L120.B0");
        assert_eq!(
            "hvc1.1.6.L120.B0".parse::<HevcProfileTierLevel>().unwrap(),
            ptl
        );

        let vps = HevcVps {
            profile_tier_level: ptl.into(),
            ..Default::default()
        };
        let mut sps = HevcSps::minimal_main(
            NonZeroU32::new(1920).unwrap(),
            NonZeroU32::new(1088).unwrap(),
            ptl,
        );
        sps.conformance_window = Some(HevcConformanceWindow {
            left_offset: 0,
            right_offset: 0,
            top_offset: 0,
            bottom_offset: 4,
        });
        let pps = HevcPps::default();

        let vps_nalu = HevcNalUnit::from(&vps);
        let sps_nalu = HevcNalUnit::from(&sps);
        let pps_nalu = HevcNalUnit::from(&pps);

        let parsed_vps = HevcVps::try_from(&vps_nalu).unwrap();
        let parsed_sps = HevcSps::try_from(&sps_nalu).unwrap();
        let parsed_pps = HevcPps::try_from(&pps_nalu).unwrap();
        assert_eq!(parsed_vps, vps);
        assert_eq!(parsed_sps, sps);
        assert_eq!(parsed_pps, pps);
        assert!(matches!(
            HevcPps::try_from(&sps_nalu),
            Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::PpsNut,
                actual: HevcNaluType::SpsNut,
            })
        ));
        assert_eq!(parsed_sps.cropped_width(), 1920);
        assert_eq!(parsed_sps.cropped_height(), 1080);

        let hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![vps_nalu.encode_to_bytes().unwrap()],
            vec![sps_nalu.encode_to_bytes().unwrap()],
            vec![pps_nalu.encode_to_bytes().unwrap()],
            &parsed_sps,
        )
        .unwrap();
        assert_eq!(hvcc.length_size, HevcNaluLengthSize::FourBytes);
        let hvcc_bytes = hvcc.encode_to_bytes().unwrap();
        assert_eq!(hvcc_bytes.len(), hvcc.encoded_len());
        let decoded_hvcc = HevcDecoderConfigurationRecord::decode_exact(hvcc_bytes).unwrap();
        assert_eq!(decoded_hvcc, hvcc);
        assert_eq!(
            HevcSps::try_from(
                decoded_hvcc
                    .first_nalu_of_type(HevcNaluType::SpsNut)
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
            .cropped_height(),
            1080
        );
    }

    #[test]
    fn hvcc_rejects_unrepresentable_depth_without_truncating_the_sps() {
        use crate::params::HevcBitDepth;
        use yams_diagnostics::Diagnostic;

        let dim = NonZeroU32::new(64).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default());
        let mut record =
            HevcDecoderConfigurationRecord::try_from_parameter_sets(vec![], vec![], vec![], &sps)
                .unwrap();
        let max = HevcBitDepth::try_new(15).unwrap();
        record.bit_depth_luma = max;
        record.bit_depth_chroma = max;
        let raw = record.encode_to_bytes().unwrap();
        assert_eq!(
            HevcDecoderConfigurationRecord::decode_exact(raw.clone()).unwrap(),
            record
        );
        let report = HevcDecoderConfigurationRecord::inspect_bytes(raw);
        assert_eq!(report.parsed.unwrap(), record);
        for field in ["bit_depth_luma", "bit_depth_chroma"] {
            let path = format!("{field}_byte.{field}");
            let node = report.tree.find_by_path(&path).unwrap();
            assert_eq!(node.value, wire_codec::SyntaxValue::UInt(7));
            assert_eq!(node.span.wire_bits(), 3);
            let sixteen = HevcBitDepth::try_new(16).unwrap();
            let mut sps = sps.clone();
            let mut bad = record.clone();
            if field == "bit_depth_luma" {
                bad.bit_depth_luma = sixteen;
                sps.bit_depth_luma = sixteen;
            } else {
                bad.bit_depth_chroma = sixteen;
                sps.bit_depth_chroma = sixteen;
            }
            let decoded = HevcSps::try_from(sps.to_nalu()).unwrap();
            assert_eq!(decoded, sps);
            let error = HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vec![],
                vec![],
                vec![],
                &decoded,
            )
            .unwrap_err();
            assert!(
                matches!(error, HevcCodecError::HvccBitDepth {field: failed, bits:16,..} if failed == field)
            );
            let mut out = bytes::BytesMut::from(&b"keep"[..]);
            let error = bad
                .encode(&mut wire_codec::ByteWriter::new(&mut out))
                .unwrap_err();
            assert_eq!(error.diagnostic().unwrap().code(), "hevc.hvcc_bit_depth");
            assert!(
                matches!(error, HevcCodecError::HvccBitDepth {field: failed, bits:16,..} if failed == field)
            );
            assert_eq!(&out[..], b"keep");
        }
    }

    #[test]
    fn hvcc_late_length_overflow_keeps_the_callers_prefix() {
        use bytes::{Bytes, BytesMut};
        use yams_diagnostics::{DiagnosticReport, find_source};

        let dim = NonZeroU32::new(64).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default());
        let mut record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![],
            vec![sps.to_nalu().encode_to_bytes().unwrap()],
            vec![],
            &sps,
        )
        .unwrap();
        record.arrays[0].nalus.push(Bytes::from(vec![0; 65536]));
        let mut out = BytesMut::from(&b"keep"[..]);
        let error = record
            .encode(&mut wire_codec::ByteWriter::new(&mut out))
            .unwrap_err();
        assert_eq!(&out[..], b"keep");
        assert!(matches!(
            find_source::<wire_codec::WireCodecError>(&error),
            Some(wire_codec::WireCodecError::LengthOverflow {
                value: 65536,
                max: 65535
            })
        ));
        let text = DiagnosticReport::capture(&error).to_string();
        for part in [
            "wire.length_overflow",
            "field=nal_unit_length",
            "array=0",
            "index=1",
        ] {
            assert!(text.contains(part), "{text}");
        }
        record.arrays[0].nalus = vec![Bytes::new(); 65536];
        let error = record
            .encode(&mut wire_codec::ByteWriter::new(&mut out))
            .unwrap_err();
        assert!(
            DiagnosticReport::capture(&error)
                .to_string()
                .contains("field=num_nalus")
        );
        record.arrays[0].nalus.clear();
        record.arrays.resize(256, record.arrays[0].clone());
        let error = record
            .encode(&mut wire_codec::ByteWriter::new(&mut out))
            .unwrap_err();
        assert!(
            DiagnosticReport::capture(&error)
                .to_string()
                .contains("field=num_arrays")
        );
        assert_eq!(&out[..], b"keep");
    }

    #[test]
    fn hvcc_nested_parameter_sets_keep_wire_offsets_and_unparsed_bytes() {
        let sps = HevcSps::minimal_main(
            NonZeroU32::new(1920).unwrap(),
            NonZeroU32::new(1080).unwrap(),
            HevcProfileTierLevel::default(),
        );
        let vps = HevcVps::default().to_nalu().encode_to_bytes().unwrap();
        let sps_bytes = sps.to_nalu().encode_to_bytes().unwrap();
        let pps = HevcPps::default().to_nalu().encode_to_bytes().unwrap();
        let record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![vps],
            vec![sps_bytes.clone()],
            vec![pps.clone()],
            &sps,
        )
        .unwrap();
        let report =
            HevcDecoderConfigurationRecord::inspect_bytes(record.encode_to_bytes().unwrap());
        assert_eq!(report.parsed.unwrap(), record);
        assert!(report.tree.diagnostics.is_empty());
        for (i, name) in ["vps_rbsp", "sps_rbsp", "pps_rbsp"].iter().enumerate() {
            let path = format!("arrays[{i}].nalus[0].hevc_nalu");
            let header = report
                .tree
                .find_by_path(&format!("{path}.nalu_header"))
                .unwrap();
            let rbsp = report.tree.find_by_path(&format!("{path}.{name}")).unwrap();
            assert_eq!(header.span.end, rbsp.span.start);
        }
        let standalone = HevcNalUnit::inspect_bytes(sps_bytes);
        let field = "sps_rbsp.pic_width_in_luma_samples";
        let offset = report
            .tree
            .find_by_path("arrays[1].nalus[0].nal_unit")
            .unwrap()
            .span
            .start
            .byte;
        assert_eq!(
            report.tree.find_by_path(field).unwrap().span,
            standalone
                .tree
                .find_by_path(field)
                .unwrap()
                .span
                .shifted_bytes(offset)
        );
        assert!(!standalone.tree.ebsp_escapes.is_empty());
        for byte in standalone.tree.ebsp_escapes {
            assert!(report.tree.ebsp_escapes.contains(&(byte + offset)));
        }
        let standalone = HevcNalUnit::inspect_bytes(pps.clone());
        let syntax = standalone.tree.find_by_path("pps_rbsp").unwrap();
        assert_eq!(syntax.span.end, BitPos::from_byte(pps.len()));
        assert!(
            standalone
                .tree
                .find_by_path("pps_rbsp.init_qp_minus26")
                .is_some()
        );
        let raw = standalone.tree.find_by_path("ebsp_payload").unwrap();
        assert_eq!(raw.span.byte_range(), 2..pps.len());
        assert_eq!(standalone.parsed.unwrap().payload, pps.slice(2..));
    }

    #[test]
    fn hvcc_length_prefixes_bound_nalus_and_report_partial_entries() {
        let pps = HevcPps::default().to_nalu().encode_to_bytes().unwrap();
        for width in [1, 2, 4] {
            let mut bytes = Vec::new();
            for nalu in [&[0x26, 1, 0xaa][..], &pps[..]] {
                bytes.extend_from_slice(&(nalu.len() as u32).to_be_bytes()[4 - width..]);
                bytes.extend_from_slice(nalu);
            }
            let report = HvccNaluStream::inspect_slice_with(&bytes, width as u8);
            assert_eq!(report.parsed.unwrap().nalus.len(), 2);
            assert_eq!(report.tree.length_bounds.len(), 2);
            for (idx, expected) in [(0, 3), (1, pps.len())] {
                let prefix = report
                    .tree
                    .find_by_path(&format!("entry[{idx}].nalu_length"))
                    .unwrap();
                let nalu = report
                    .tree
                    .find_by_path(&format!("entry[{idx}].nalu"))
                    .unwrap();
                let bound = report.tree.length_bound(nalu.id).unwrap();
                assert_eq!(bound.prefix, prefix.id);
                assert_eq!(bound.progress, PayloadProgress::Consumed(expected as u32));
            }
            let first = report
                .tree
                .find_by_path("entry[0].nalu.ebsp_payload")
                .unwrap();
            assert_eq!(first.span.byte_range(), width + 2..width + 3);
            let second = report.tree.find_by_path("entry[1].nalu.pps_rbsp").unwrap();
            assert_eq!(second.span.start, BitPos::from_byte(2 * width + 5));
            for extra in 1..width {
                let mut tail = bytes.clone();
                tail.resize(bytes.len() + extra, 0);
                let broken = HvccNaluStream::inspect_bytes_with(tail.into(), width as u8);
                assert!(broken.parsed.is_err());
                let length = broken.tree.find_by_path("entry[2].nalu_length").unwrap();
                assert_eq!(length.status, NodeStatus::Truncated);
                assert!(broken.tree.length_bound(length.id).is_none());
                assert_eq!(length.span.byte_range(), bytes.len()..bytes.len() + extra);
                assert_eq!(broken.tree.diagnostics[0].node_id, length.id);
            }
            bytes.pop();
            let broken = HvccNaluStream::inspect_bytes_with(bytes.into(), width as u8);
            assert!(broken.parsed.is_err());
            let prefix = broken.tree.find_by_path("entry[1].nalu_length").unwrap();
            assert_eq!(
                broken.tree.length_bound(prefix.id).unwrap().progress,
                PayloadProgress::ShortBy(1)
            );
            assert_eq!(
                broken.tree.find_by_path("entry[1].nalu").unwrap().status,
                NodeStatus::Truncated
            );
        }
        for width in [0, 3, 5] {
            assert!(
                HvccNaluStream::inspect_slice_with(&[], width)
                    .parsed
                    .is_err()
            );
        }
    }

    #[test]
    fn test_hevc_sps_wire_inspect_ebsp_0x03_spans_and_invalid_field_pinning() {
        use std::borrow::Cow;
        use wire_codec::{BitCoding, BitHit, BitWrite, MsbBitWriter, SyntaxValue};

        let ptl = HevcProfileTierLevel::default();
        let mut sps = HevcSps::minimal_main(
            NonZeroU32::new(1920).unwrap(),
            NonZeroU32::new(1088).unwrap(),
            ptl,
        );
        sps.conformance_window = Some(HevcConformanceWindow {
            left_offset: 0,
            right_offset: 0,
            top_offset: 0,
            bottom_offset: 4,
        });

        let nalu_bytes = HevcNalUnit::from(&sps).encode_to_bytes().unwrap();
        let report = HevcSps::inspect_bytes(nalu_bytes);
        assert_eq!(report.parsed.as_ref().ok(), Some(&sps));

        // Default PTL compatibility (0x6000_0000) & constraint flags (0xB000_0000_0000) contain
        // consecutive 0x00 bytes that require ITU-T 0x03 emulation-prevention bytes on the wire!
        assert!(
            !report.tree.ebsp_escapes.is_empty(),
            "expected 0x03 escape bytes in EBSP SPS NALU"
        );

        let nalu_type_node = report
            .tree
            .find_by_path("nalu_header.nal_unit_type")
            .unwrap();
        assert_eq!(nalu_type_node.span.start, BitPos::new(0, 1));
        assert_eq!(nalu_type_node.span.end, BitPos::new(0, 7));
        assert_eq!(nalu_type_node.meaning.as_deref(), Some("SPS_NUT"));
        let semantic = report.tree.semantics(nalu_type_node.id).unwrap();
        assert_eq!(
            semantic.value.unwrap().summary,
            Some("Sequence parameter set.")
        );
        assert_eq!(semantic.field.owner.unwrap().name, "hevc_nalu_header");
        assert_eq!(
            semantic.refs().next().unwrap().citation(),
            "ITU-T H.265 Table 7-1"
        );

        let cflags = report
            .tree
            .find_by_path("sps_rbsp.profile_tier_level.general_constraint_indicator_flags")
            .unwrap();
        assert_eq!(cflags.span.effective_bits, 48);
        assert!(
            cflags.span.wire_bits() > 48,
            "48-bit constraint flags crossed 0x03 escapes so wire span ({}) must exceed 48",
            cflags.span.wire_bits()
        );

        // Clicking a 0x03 byte in Hex hits EmulationPreventionByte enclosed by PTL/SPS!
        let first_escape = report.tree.ebsp_escapes[0];
        assert!(matches!(
            report.tree.node_at_bit(BitPos::new(first_escape, 2)),
            BitHit::EmulationPreventionByte { byte, enclosing_node: Some(_) } if byte == first_escape
        ));

        let cropped = report
            .tree
            .find_by_path("sps_rbsp.cropped_resolution")
            .unwrap();
        assert_eq!(cropped.span.effective_bits, 0);
        assert_eq!(cropped.role(), wire_codec::FieldRole::Computed);
        assert_eq!(cropped.value, SyntaxValue::Text(Cow::Borrowed("1920x1080")));

        let cw_flag = report
            .tree
            .find_by_path("sps_rbsp.conformance_window_flag")
            .unwrap();
        assert_eq!(cw_flag.role(), wire_codec::FieldRole::Transient);
        assert_eq!(HevcSps::SCHEMA.name(), "hevc_sps_nalu");

        // Synthesize an invalid SPS where `sps_seq_parameter_set_id` = ue(20) (> 15 normative limit)
        let mut bw = MsbBitWriter::new();
        bw.write_bits(4, 0).unwrap(); // vps_id = 0
        bw.write_bits(3, 0).unwrap(); // max_sub_layers_minus1 = 0
        bw.write_bit(true); // nesting = 1
        crate::ptl::HevcRbspProfileTierLevel::from(ptl).write_rbsp(&mut bw);
        bw.write_ue(20).unwrap(); // INVALID sps_id = 20 (> 15)!
        bw.write_ue(1).unwrap();
        bw.write_rbsp_trailing_bits();
        let bad_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::SpsNut),
            bw.into_ebsp_bytes(),
        )
        .encode_to_bytes()
        .unwrap();

        let bad_report = HevcSps::inspect_bytes(bad_nalu.clone());
        assert!(bad_report.parsed.is_err());
        // Preceding PTL must still be completely intact!
        assert_eq!(
            bad_report
                .tree
                .find_by_path("sps_rbsp.profile_tier_level")
                .unwrap()
                .status,
            NodeStatus::Ok
        );
        // Failing `sps_seq_parameter_set_id` must be recorded with raw value 20, Ue coding, and Invalid status!
        let bad_sps_id = bad_report
            .tree
            .find_by_path("sps_rbsp.sps_seq_parameter_set_id")
            .unwrap();
        assert_eq!(bad_sps_id.status, NodeStatus::Invalid);
        assert_eq!(bad_sps_id.coding, BitCoding::Ue);
        assert_eq!(bad_sps_id.value, SyntaxValue::UInt(20));
        assert_eq!(bad_report.tree.diagnostics[0].node_id, bad_sps_id.id);

        // A bad inner field must keep its diagnostic without blocking later NALs.
        let record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![],
            vec![bad_nalu, sps.to_nalu().encode_to_bytes().unwrap()],
            vec![],
            &sps,
        )
        .unwrap();
        let raw = record.encode_to_bytes().unwrap();
        assert_eq!(
            HevcDecoderConfigurationRecord::decode_exact(raw.clone()).unwrap(),
            record
        );
        let nested = HevcDecoderConfigurationRecord::inspect_bytes(raw);
        assert_eq!(nested.parsed.unwrap(), record);
        let diagnostic = &nested.tree.diagnostics[0];
        let base = (HevcDecoderConfigurationRecord::FIXED_HEADER_LEN + 3 + 2) as u32;
        assert_eq!(diagnostic.span, bad_sps_id.span.shifted_bytes(base));
        assert_eq!(
            nested.tree.get(diagnostic.node_id).unwrap().name(),
            "sps_seq_parameter_set_id"
        );
        assert!(
            nested
                .tree
                .find_by_path("arrays[0].nalus[1].hevc_nalu.sps_rbsp.cropped_resolution")
                .is_some()
        );
    }
}
