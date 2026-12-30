//! Normative Zero-I/O VP8 codec structures built on [`wire_codec`]:
//! - **RFC 6386 §7.3**: Boolean arithmetic entropy decoder ([`bool_decoder::Vp8BoolDecoder`])
//! - **RFC 6386 §9.1 & §9.2**: Uncompressed frame tag, keyframe sync start code (`0x9D 0x01 0x2A`),
//!   14-bit dimensions & upscaling factors, `color_space` / `clamping_type`, O(1) [`frame::Vp8FrameHeader::inspect`],
//!   and zero-copy [`frame::Vp8Frame`]
//! - **RFC 6386 §§5–19**: stateful picture reconstruction and sample evidence with the optional `decode` feature
//! - **WebM / ISO-BMFF / Enhanced FLV**: [`vpcc::VpCodecConfigurationRecord`] and [`vpcc::VpcCFullBox`] (`vpcC` v1)

pub mod bool_decoder;
#[cfg(feature = "decode")]
pub mod decode;
pub mod errors;
pub mod frame;
pub mod vpcc;

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use wire_codec::{WireDecode, WireEncode, cicp::CicpColorPrimaries};

    use crate::{
        errors::Vp8CodecError,
        frame::{
            Vp8Clamping, Vp8ColorSpace, Vp8Dimension, Vp8Frame, Vp8FrameHeader, Vp8FrameKind,
            Vp8KeyFrameHeader, Vp8Partition0Size, Vp8UpscaleFactor, Vp8Version,
        },
        vpcc::{
            VpBitDepth, VpChromaSubsampling, VpCodec, VpCodecConfigurationRecord, VpLevel,
            VpMatrixCoefficients, VpProfile, VpTransferCharacteristics, VpcCFullBox,
        },
    };

    #[test]
    fn test_rfc6386_vp8_keyframe_and_interframe_roundtrip_and_zero_copy() {
        // Keyframe: 1280x720, version=0, show_frame=true, partition0=4 bytes ([0x00, 0x00, 0x11, 0x22] -> cs=0, clamp=0)
        let kf_hdr = Vp8FrameHeader {
            version: Vp8Version::BicubicNormalLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(4).unwrap(),
            kind: Vp8FrameKind::Key(Vp8KeyFrameHeader {
                width: Vp8Dimension::try_new("width", 1280).unwrap(),
                horizontal_scale: Vp8UpscaleFactor::None,
                height: Vp8Dimension::try_new("height", 720).unwrap(),
                vertical_scale: Vp8UpscaleFactor::FiveFourths,
                color_space: Some(Vp8ColorSpace::YuvRec601),
                clamping: Some(Vp8Clamping::ClampRequired),
            }),
        };
        let kf_payload = Bytes::from_static(&[0x00, 0x00, 0x11, 0x22, 0xAA, 0xBB, 0xCC]);
        let kf = Vp8Frame::new(kf_hdr, kf_payload).unwrap();
        let raw = kf.encode_to_bytes().unwrap();
        assert_eq!(raw.len(), 10 + 7);
        assert_eq!(&raw[3..6], &[0x9D, 0x01, 0x2A]);

        let inspected = Vp8FrameHeader::inspect(&raw).unwrap();
        assert!(inspected.is_keyframe());
        assert_eq!(inspected, kf_hdr);
        assert_eq!(
            inspected.keyframe().unwrap().display_dimensions(),
            (1280, 900)
        );

        let decoded = Vp8Frame::decode_exact(raw.clone()).unwrap();
        assert_eq!(decoded, kf);
        assert_eq!(decoded.compressed_data.as_ptr(), unsafe {
            raw.as_ptr().add(10)
        });
        assert_eq!(
            &decoded.partition0().unwrap()[..],
            &[0x00, 0x00, 0x11, 0x22]
        );
        assert_eq!(
            &decoded.residual_partitions().unwrap()[..],
            &[0xAA, 0xBB, 0xCC]
        );

        // Interframe: version=2, show_frame=true, partition0=2 bytes
        let inter_hdr = Vp8FrameHeader {
            version: Vp8Version::BilinearNoLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(2).unwrap(),
            kind: Vp8FrameKind::Inter,
        };
        let inter = Vp8Frame::new(inter_hdr, Bytes::from_static(&[0x55, 0x66, 0x77])).unwrap();
        let inter_raw = inter.encode_to_bytes().unwrap();
        assert_eq!(inter_raw.len(), 6);
        assert!(!Vp8FrameHeader::inspect(&inter_raw).unwrap().is_keyframe());
        assert_eq!(Vp8Frame::decode_exact(inter_raw).unwrap(), inter);
    }

    #[test]
    fn partition_size_cannot_overflow_the_19_bit_frame_tag() {
        use wire_codec::{BitHit, BitPos, WireInspect};

        let header = Vp8FrameHeader {
            version: Vp8Version::BicubicNormalLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(524_287).unwrap(),
            kind: Vp8FrameKind::Inter,
        };
        let frame = Vp8Frame::new(header, Bytes::from(vec![0; 524_287])).unwrap();
        let bytes = frame.encode_to_bytes().unwrap();
        assert_eq!(&bytes[..3], &[0xf1, 0xff, 0xff]);
        assert_eq!(Vp8Frame::decode_exact(bytes.clone()).unwrap(), frame);
        let report = Vp8Frame::inspect_bytes(bytes);
        assert_eq!(report.parsed.unwrap(), frame);
        let field = report
            .tree
            .find_by_path("frame_tag.first_partition_size")
            .unwrap();
        assert_eq!(field.span.effective_bits, 19);
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(2, 7)),
            BitHit::Node(field.id)
        );
        assert!(matches!(
            Vp8Partition0Size::try_new(524_288),
            Err(Vp8CodecError::Partition0SizeOutOfRange(524_288))
        ));
    }

    #[test]
    fn partition_bounds_and_committed_prefix_agree_at_every_split_and_cut() {
        use std::collections::VecDeque;
        use wire_codec::{BitHit, BitPos, ByteReader, NodeStatus, WireInspect};
        use yams_diagnostics::Diagnostic;

        // The first four bytes following the 10-byte header are partition 0.
        let raw = [
            0x90, 0, 0, 0x9d, 1, 0x2a, 16, 0, 16, 0, 0, 0, 0x11, 0x22, 0x33,
        ];
        for cut in 0..=raw.len() {
            let (traced, rest) = Vp8Frame::inspect_prefix(Bytes::copy_from_slice(&raw[..cut]));
            assert_eq!(traced.parsed.is_ok(), cut >= 14, "cut {cut}");
            if (10..14).contains(&cut) {
                let field = traced.tree.find_by_path("compressed_partitions").unwrap();
                assert_eq!(field.status, NodeStatus::Truncated);
                assert_eq!(field.span.start, BitPos::new(10, 0));
                assert_eq!(field.span.end, BitPos::new(cut as u32, 0));
                assert_eq!(&rest[..], &raw[10..cut]);
                assert_eq!(traced.tree.diagnostics[0].node_id, field.id);
            }
            if cut >= 14 {
                assert!(rest.is_empty());
                let field = traced.tree.find_by_path("compressed_partitions").unwrap();
                assert_eq!(field.span.byte_range(), 10..cut);
                let control = traced
                    .tree
                    .find_by_path("compressed_partitions.control_partition")
                    .unwrap();
                assert_eq!(control.span.byte_range(), 10..14);
                let color = traced
                    .tree
                    .find_by_path("control_partition.symbols.color_space")
                    .unwrap();
                assert_eq!(color.value, wire_codec::SyntaxValue::Bool(false));
                assert_eq!(color.span.start, BitPos::from_byte(10));
                let clamp = traced
                    .tree
                    .find_by_path("control_partition.symbols.clamping")
                    .unwrap();
                assert_eq!(clamp.value, wire_codec::SyntaxValue::Bool(false));
                assert_eq!(clamp.span.start, color.span.end);
                assert_eq!(
                    traced.tree.node_at_bit(BitPos::from_byte(10)),
                    BitHit::Node(clamp.id)
                );
                let tail = traced
                    .tree
                    .find_by_path("control_partition.symbols.coder_tail")
                    .unwrap();
                assert_eq!(tail.span.start, clamp.span.end);
                assert_eq!(tail.span.end, BitPos::from_byte(14));
                assert_eq!(
                    traced.tree.node_at_bit(BitPos::new(13, 7)),
                    BitHit::Node(tail.id)
                );
                if cut > 14 {
                    let tokens = traced
                        .tree
                        .find_by_path("compressed_partitions.token_partitions")
                        .unwrap();
                    assert_eq!(tokens.span.byte_range(), 14..cut);
                    assert_eq!(
                        traced.tree.node_at_bit(BitPos::from_byte(14)),
                        BitHit::Node(tokens.id)
                    );
                }
                assert_eq!(
                    traced
                        .parsed
                        .as_ref()
                        .unwrap()
                        .partition0()
                        .unwrap()
                        .as_ref(),
                    &raw[10..14]
                );
            }
            for split in 0..=cut {
                let mut input = VecDeque::with_capacity(cut);
                for &byte in raw[..split].iter().rev() {
                    input.push_front(byte);
                }
                input.extend(&raw[split..cut]);
                let mut plain = ByteReader::new(input);
                let result = Vp8Frame::decode(&mut plain);
                assert_eq!(plain.read_remaining_bytes(), rest);
                match (result, &traced.parsed) {
                    (Ok(a), Ok(b)) => assert_eq!(&a, b),
                    (Err(a), Err(b)) => {
                        assert_eq!(
                            a.diagnostic().unwrap().code(),
                            b.diagnostic().unwrap().code()
                        );
                        assert_eq!(a.to_string(), b.to_string());
                    }
                    other => panic!("plain/trace divergence at {split}/{cut}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn test_rfc6386_rejects_invalid_version_start_code_and_zero_dimensions() {
        // Version 5 (`(5 << 1) | 1 = 0x0B`) must fail
        assert!(matches!(
            Vp8FrameHeader::inspect(&[0x0B, 0x00, 0x00]),
            Err(Vp8CodecError::InvalidVersion(5))
        ));
        // Wrong keyframe start code
        assert!(matches!(
            Vp8FrameHeader::inspect(&[0x10, 0x00, 0x00, 0x9D, 0x01, 0x2B, 0x80, 0x02, 0x60, 0x01]),
            Err(Vp8CodecError::InvalidStartCode(0x9D, 0x01, 0x2B))
        ));
        // Zero width
        assert!(matches!(
            Vp8FrameHeader::inspect(&[0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x00, 0x00, 0x60, 0x01]),
            Err(Vp8CodecError::InvalidDimension {
                axis: "width",
                value: 0
            })
        ));
    }

    #[test]
    fn test_vpcc_bare_and_fullbox_flexible_roundtrip() {
        use wire_codec::WireInspect;
        let rec = VpCodecConfigurationRecord {
            profile: VpProfile::Profile0,
            level: VpLevel::L1_0,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            video_full_range_flag: true,
            colour_primaries: CicpColorPrimaries::Bt709,
            transfer_characteristics: VpTransferCharacteristics::Bt709,
            matrix_coefficients: VpMatrixCoefficients::Bt709,
        };
        let bare = rec.encode_to_bytes().unwrap();
        assert_eq!(bare.len(), 8);
        assert_eq!(
            VpCodecConfigurationRecord::decode_vpcc_flexible(&bare, VpCodec::Vp8).unwrap(),
            rec
        );

        let full_box = VpcCFullBox::from(rec);
        assert_eq!(VpCodecConfigurationRecord::from(full_box), rec);
        let full = full_box.encode_to_bytes().unwrap();
        assert_eq!(full.len(), 12);
        assert_eq!(&full[..4], &[1, 0, 0, 0]);
        assert_eq!(VpcCFullBox::decode_exact(&full[..]).unwrap().record, rec);
        assert_eq!(
            VpCodecConfigurationRecord::decode_vpcc_flexible(&full, VpCodec::Vp8).unwrap(),
            rec
        );

        assert_eq!(u8::from(VpProfile::try_from(2u8).unwrap()), 2);
        assert!(VpProfile::try_from(4u8).is_err());
        assert_eq!(u8::from(VpLevel::try_from(31u8).unwrap()), 31);
        assert_eq!(VpLevel::estimate_for_picture(512, 72), VpLevel::L1_0);
        assert_eq!(VpLevel::estimate_for_picture(768, 48), VpLevel::L1_1);
        assert_eq!(VpLevel::estimate_for_picture(48, 768), VpLevel::L1_1);
        assert!(VpLevel::try_from(12u8).is_err());
        // The old v1.0 "undefined" code is absent from the v1.1 table.
        for code in [0, 255] {
            let mut invalid = bare.to_vec();
            invalid[1] = code;
            assert!(VpCodecConfigurationRecord::decode_exact(&invalid[..]).is_err());
            let report = VpCodecConfigurationRecord::inspect_slice(&invalid);
            assert!(report.parsed.is_err());
            let level = report.tree.find_by_path("level").unwrap();
            assert_eq!(level.status, wire_codec::NodeStatus::Invalid);
            assert_eq!(level.span.byte_range(), 1..2);
            assert_eq!(level.value, wire_codec::SyntaxValue::UInt(code.into()));
        }
        assert_eq!(u8::from(VpBitDepth::try_from(10u8).unwrap()), 10);
        assert!(VpBitDepth::try_from(9u8).is_err());
        assert_eq!(u8::from(VpChromaSubsampling::try_from(3u8).unwrap()), 3);
        assert!(VpChromaSubsampling::try_from(4u8).is_err());
    }

    #[test]
    fn vpcc_checked_interchange_preserves_every_reserved_matrix_in_the_iso_range() {
        use wire_codec::{BitHit, SyntaxValue, ValueStatus, WireInspect};

        for code in 12..=u8::MAX {
            let raw = [0, 31, 0x82, 1, 1, code, 0, 0];
            let parsed = VpCodecConfigurationRecord::decode_exact(&raw[..]).unwrap();
            assert!(matches!(
                parsed.matrix_coefficients,
                VpMatrixCoefficients::FutureReserved(v) if v.get() == code
            ));
            assert_eq!(parsed.encode_to_vec().unwrap(), raw);
            let report = VpCodecConfigurationRecord::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), parsed);
            let matrix = report.tree.find_by_path("matrixCoefficients").unwrap();
            assert_eq!(matrix.span.byte_range(), 5..6);
            assert_eq!(matrix.value, SyntaxValue::UInt(u64::from(code)));
            assert_eq!(
                report.tree.node_at_bit(matrix.span.start),
                BitHit::Node(matrix.id)
            );
            assert_eq!(matrix.value_info().unwrap().status, ValueStatus::Reserved);
            let full = parsed.into_full_box().encode_to_bytes().unwrap();
            for codec in [VpCodec::Vp8, VpCodec::Vp9] {
                assert_eq!(parsed.encode_vpcc(codec).unwrap(), full);
                for data in [full.clone(), full.slice(4..)] {
                    for result in [
                        VpCodecConfigurationRecord::decode_vpcc_flexible(&data, codec),
                        VpCodecConfigurationRecord::inspect_vpcc_flexible(data, codec).parsed,
                    ] {
                        assert_eq!(result.unwrap(), parsed);
                    }
                }
            }
        }
    }

    #[test]
    fn vpcc_keeps_declared_cicp_codes_through_fallback_rejection_and_truncation() {
        use wire_codec::{BitHit, NodeStatus, SyntaxValue, ValueStatus, WireInspect};
        let input = [0, 31, 0x82, 0, 0, 1, 0, 0];
        let plain = VpCodecConfigurationRecord::decode_exact(&input[..]).unwrap();
        let report = VpCodecConfigurationRecord::inspect_slice(&input);
        assert_eq!(report.parsed.unwrap(), plain);
        assert_eq!(plain.colour_primaries, CicpColorPrimaries::Unspecified);
        assert_eq!(
            plain.transfer_characteristics,
            VpTransferCharacteristics::Unspecified
        );
        for (i, name) in [
            "colourPrimaries",
            "transferCharacteristics",
            "matrixCoefficients",
        ]
        .into_iter()
        .enumerate()
        {
            let index = 3 + i;
            let node = report.tree.find_by_path(name).unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(input[index].into()));
            assert_eq!(
                node.meaning.as_deref(),
                Some(node.value_info().unwrap().label)
            );
            if i < 2 {
                assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);
            }

            let mut rejected = input;
            rejected[index] = 3;
            let plain_err = VpCodecConfigurationRecord::decode_exact(&rejected[..]).unwrap_err();
            let report = VpCodecConfigurationRecord::inspect_slice(&rejected);
            assert_eq!(
                report.parsed.unwrap_err().to_string(),
                plain_err.to_string()
            );
            let invalid = report.tree.find_by_path(name).unwrap();
            assert_eq!(invalid.span.byte_range(), index..index + 1);
            assert_eq!(invalid.status, NodeStatus::Invalid);
            assert_eq!(invalid.value, SyntaxValue::UInt(3));
            assert_eq!(invalid.value_info().unwrap().status, ValueStatus::Reserved);
            assert_eq!(report.tree.diagnostics[0].node_id, invalid.id);
            assert_eq!(
                report.tree.node_at_bit(invalid.span.start),
                BitHit::Node(invalid.id)
            );

            let report = VpCodecConfigurationRecord::inspect_slice(&rejected[..index]);
            assert!(report.parsed.is_err());
            let cut = report.tree.find_by_path(name).unwrap();
            assert_eq!(cut.status, NodeStatus::Truncated);
            assert!(cut.value_info().is_none());
        }
    }

    #[test]
    fn vp8_preserves_reserved_colour_codes_even_with_a_legacy_level() {
        use crate::vpcc::VpLevelPolicy::{AllowV1_0Undefined, StrictV1_1};
        use wire_codec::{
            InspectLabel, ValueStatus, WireDecodeWith, WireEncodeWith, WireInspectWith,
        };

        for (policy, level) in [(StrictV1_1, 31), (AllowV1_0Undefined, 0)] {
            for (tc, mc) in [(18, 12), (18, 13), (18, 14), (18, 15), (255, 255)] {
                let input = Bytes::from(vec![0, level, 0x82, 22, tc, mc, 0, 0]);
                let plain =
                    VpCodecConfigurationRecord::decode_with_exact(input.clone(), policy).unwrap();
                let report = VpCodecConfigurationRecord::inspect_bytes_with(input.clone(), policy);
                assert_eq!(report.parsed.unwrap(), plain);
                assert_eq!(plain.encode_with_to_bytes(policy).unwrap(), input);
                assert_eq!(plain.colour_primaries, CicpColorPrimaries::Ebu3213);
                let transfer = plain.transfer_characteristics;
                let matrix = plain.matrix_coefficients;
                assert!(
                    matches!(transfer, VpTransferCharacteristics::FutureReserved(v) if v.get() == tc)
                );
                assert!(matches!(matrix, VpMatrixCoefficients::FutureReserved(v) if v.get() == mc));
                for (name, value) in [
                    ("transferCharacteristics", transfer.value_info().unwrap()),
                    ("matrixCoefficients", matrix.value_info().unwrap()),
                ] {
                    let node = report.tree.find_by_path(name).unwrap();
                    assert!(std::ptr::eq(node.value_info().unwrap(), value));
                    assert_eq!(value.status, ValueStatus::Reserved);
                }
            }
        }
    }

    #[test]
    fn vp_levels_publish_only_assignments_common_to_both_editions() {
        use crate::vpcc::VpLevelPolicy::{AllowV1_0Undefined, StrictV1_1};
        use wire_codec::{InspectLabel, InspectValues, RefRole, ValueKey, ValueStatus};

        let codes = [10, 11, 20, 21, 30, 31, 40, 41, 50, 51, 52, 60, 61, 62];
        let table = VpLevel::TABLE;
        assert_eq!(table.entries().len(), codes.len());
        assert_eq!(VpLevel::default(), VpLevel::L1_0);
        assert_eq!(VpLevel::Undefined.label(), "Undefined (VP-ISOBMFF 1.0)");
        assert!(VpLevel::Undefined.value_info().is_none());
        for spec in [
            &media_standards::VP_ISOBMFF_1_0,
            &media_standards::VP_ISOBMFF_1_1,
        ] {
            assert!(
                table
                    .refs
                    .iter()
                    .any(|r| r.spec == spec && r.role == RefRole::ValueTable)
            );
        }
        for code in 0..=u8::MAX {
            let common = codes.contains(&code);
            let row = table.lookup(code.into());
            assert_eq!(row.is_some(), common);
            assert_eq!(VpLevel::try_from(code).is_ok(), common);
            assert_eq!(StrictV1_1.parse(code).is_ok(), common);
            assert_eq!(AllowV1_0Undefined.parse(code).is_ok(), common || code == 0);
            if let Some(row) = row {
                let level = VpLevel::try_from(code).unwrap();
                assert_eq!(u8::from(level), code);
                assert_eq!(row.key, ValueKey::Exact(code.into()));
                assert_eq!(row.status, ValueStatus::Assigned);
                assert_eq!(row.label, format!("{}.{}", code / 10, code % 10));
                assert_eq!(row.label, level.label());
                assert!(std::ptr::eq(row, level.value_info().unwrap()));
            }
        }
    }

    #[test]
    fn vpcc_level_uses_the_same_table_in_bare_records_and_full_boxes() {
        use crate::vpcc::VpLevelPolicy::{AllowV1_0Undefined, StrictV1_1};
        use wire_codec::{
            BitHit, BitSpan, InspectValues, NodeStatus, SyntaxValue, WireDecodeWith,
            WireInspectWith,
        };

        for policy in [StrictV1_1, AllowV1_0Undefined] {
            for code in [0, 9, 31, 255] {
                let full = Bytes::from(vec![1, 0, 0, 0, 0, code, 0x82, 1, 1, 1, 0, 0]);
                let bare = full.slice(4..);
                let record = VpCodecConfigurationRecord::inspect_bytes_with(bare.clone(), policy);
                let boxed = VpcCFullBox::inspect_bytes_with(full.clone(), policy);
                let expected = policy.parse(code).map_err(|e| e.to_string());
                let regular = VpCodecConfigurationRecord::decode_with_exact(bare, policy);
                let wrapped = VpcCFullBox::decode_with_exact(full, policy);
                for result in [
                    regular.map(|r| r.level),
                    wrapped.map(|b| b.record.level),
                    record.parsed.map(|r| r.level),
                    boxed.parsed.map(|b| b.record.level),
                ] {
                    assert_eq!(result.map_err(|e| e.to_string()), expected);
                }
                let expected = expected.ok();
                for (tree, path, start) in
                    [(&record.tree, "level", 1), (&boxed.tree, "record.level", 5)]
                {
                    let node = tree.find_by_path(path).unwrap();
                    assert_eq!(node.span, BitSpan::from_byte_range(start, start + 1));
                    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
                    assert_eq!(node.value, SyntaxValue::UInt(code.into()));
                    assert_eq!(node.meaning.as_deref(), expected.map(VpLevel::label));
                    assert!(std::ptr::eq(
                        node.desc.semantics.values.unwrap(),
                        VpLevel::TABLE
                    ));
                    assert_eq!(node.value_info(), VpLevel::TABLE.lookup(code.into()));
                    if expected.is_some() {
                        assert_eq!(node.status, NodeStatus::Ok);
                    } else {
                        assert_eq!(node.status, NodeStatus::Invalid);
                        assert_eq!(tree.diagnostics[0].node_id, node.id);
                    }
                }
            }
            let missing = Bytes::from_static(&[1, 0, 0, 0, 0]);
            let record = VpCodecConfigurationRecord::inspect_bytes_with(missing.slice(4..), policy);
            let boxed = VpcCFullBox::inspect_bytes_with(missing, policy);
            assert!(record.parsed.is_err() && boxed.parsed.is_err());
            for (tree, start) in [(&record.tree, 1), (&boxed.tree, 5)] {
                let node = tree.find_by_path("level").unwrap();
                assert_eq!(node.status, NodeStatus::Truncated);
                assert_eq!(node.span, BitSpan::from_byte_range(start, start));
                assert!(node.value_info().is_none());
            }
        }
    }

    #[test]
    fn undefined_level_is_lossless_only_with_the_v1_0_policy() {
        use crate::vpcc::VpLevelPolicy;
        use bytes::BytesMut;
        use wire_codec::{
            BitHit, ByteWriter, NodeStatus, SyntaxValue, WireDecodeWith, WireEncodeWith,
            WireInspect, WireInspectWith,
        };

        let policy = VpLevelPolicy::AllowV1_0Undefined;
        let full = Bytes::from_static(&[1, 0, 0, 0, 0, 0, 0x83, 9, 16, 9, 0, 0]);
        let bare = full.slice(4..);
        assert!(VpLevel::try_from(0).is_err());
        assert!(VpcCFullBox::decode_exact(full.clone()).is_err());
        let strict = VpcCFullBox::inspect_bytes(full.clone());
        assert!(strict.parsed.is_err());
        assert_eq!(
            strict.tree.find_by_path("record.level").unwrap().status,
            NodeStatus::Invalid
        );
        for raw in [full.clone(), bare.clone()] {
            let start = raw.len() - 7;
            for codec in [VpCodec::Vp8, VpCodec::Vp9] {
                let record = VpCodecConfigurationRecord::decode_vpcc_flexible(&raw, codec).unwrap();
                assert_eq!(record.level, VpLevel::Undefined);
                let report = VpCodecConfigurationRecord::inspect_vpcc_flexible(raw.clone(), codec);
                assert_eq!(report.parsed.unwrap(), record);
                let level = report.tree.find_by_path("level").unwrap();
                assert_eq!(level.span.byte_range(), start..start + 1);
                assert_eq!(level.value, SyntaxValue::UInt(0));
                assert_eq!(
                    report.tree.node_at_bit(level.span.start),
                    BitHit::Node(level.id)
                );
                assert_eq!(record.encode_vpcc(codec).unwrap(), full);
                assert_eq!(record.encode_with_to_bytes(policy).unwrap(), bare);
                assert!(record.encode_to_bytes().is_err());
                let mut dest = BytesMut::from(&b"prefix"[..]);
                assert!(
                    record
                        .into_full_box()
                        .encode(&mut ByteWriter::new(&mut dest))
                        .is_err()
                );
                assert_eq!(&dest[..], b"prefix");
                for invalid in [9, 255] {
                    let mut invalid_bytes = raw.to_vec();
                    invalid_bytes[start] = invalid;
                    assert!(
                        VpCodecConfigurationRecord::decode_vpcc_flexible(&invalid_bytes, codec)
                            .is_err()
                    );
                    let report = VpCodecConfigurationRecord::inspect_vpcc_flexible(
                        invalid_bytes.into(),
                        codec,
                    );
                    assert!(report.parsed.is_err());
                    assert_eq!(
                        report.tree.find_by_path("level").unwrap().status,
                        NodeStatus::Invalid
                    );
                }
            }
        }
        for split in 0..full.len() {
            let mut segmented = std::collections::VecDeque::with_capacity(full.len());
            segmented.resize(full.len() - split, 0);
            segmented.extend(&full[..split]);
            segmented.drain(..full.len() - split);
            segmented.extend(&full[split..]);
            assert_eq!(
                VpcCFullBox::decode_with_exact(segmented, policy)
                    .unwrap()
                    .record
                    .level,
                VpLevel::Undefined
            );
            let truncated = full.slice(..split);
            assert!(VpcCFullBox::decode_with_exact(truncated.clone(), policy).is_err());
            assert!(
                VpcCFullBox::inspect_bytes_with(truncated, policy)
                    .parsed
                    .is_err()
            );
        }
        let mut trailing = full.to_vec();
        trailing.push(0);
        assert!(VpcCFullBox::decode_with_exact(&trailing[..], policy).is_err());
        assert!(
            VpcCFullBox::inspect_bytes_with(trailing.into(), policy)
                .parsed
                .is_err()
        );
    }

    #[test]
    fn vp_config_profiles_require_matching_depth_chroma_and_framing() {
        for (profile, pixel, valid_vp9) in [
            (0, 0x80, true),
            (0, 0x82, true),
            (1, 0x84, true),
            (1, 0x86, true),
            (2, 0xa2, true),
            (3, 0xc6, true),
            (1, 0x82, false),
            (2, 0x80, false),
            (0, 0xa0, false),
            (3, 0xa2, false),
        ] {
            let data = Bytes::from(vec![1, 0, 0, 0, profile, 31, pixel, 1, 1, 1, 0, 0]);
            for (codec, valid) in [
                (VpCodec::Vp9, valid_vp9),
                (VpCodec::Vp8, profile == 0 && valid_vp9),
            ] {
                for raw in [data.clone(), data.slice(4..)] {
                    let plain = VpCodecConfigurationRecord::decode_vpcc_flexible(&raw, codec);
                    let traced =
                        VpCodecConfigurationRecord::inspect_vpcc_flexible(raw.clone(), codec);
                    assert_eq!(plain.is_ok(), valid);
                    assert_eq!(plain.ok(), traced.parsed.ok());
                    let field = traced.tree.find_by_path("bitDepth").unwrap();
                    assert_eq!(field.span.start.byte as usize, raw.len() - 6);
                    assert_eq!(field.span.effective_bits, 4);
                }
            }
        }
    }

    #[test]
    fn test_vp8_wire_inspect_lsb0_bit_spans_and_invalid_version_pinning() {
        use std::borrow::Cow;
        use wire_codec::{BitOrder, BitPos, NodeStatus, SyntaxValue, WireInspect};

        let kf_hdr = Vp8FrameHeader {
            version: Vp8Version::BicubicNormalLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(4).unwrap(),
            kind: Vp8FrameKind::Key(Vp8KeyFrameHeader {
                width: Vp8Dimension::try_new("width", 1280).unwrap(),
                horizontal_scale: Vp8UpscaleFactor::None,
                height: Vp8Dimension::try_new("height", 720).unwrap(),
                vertical_scale: Vp8UpscaleFactor::FiveFourths,
                color_space: Some(Vp8ColorSpace::YuvRec601),
                clamping: Some(Vp8Clamping::ClampRequired),
            }),
        };
        let kf = Vp8Frame::new(
            kf_hdr,
            Bytes::from_static(&[0x00, 0x00, 0x11, 0x22, 0xAA, 0xBB]),
        )
        .unwrap();
        let raw = kf.encode_to_bytes().unwrap();

        let report = Vp8Frame::inspect_bytes(raw);
        assert!(report.is_ok(), "tree:\n{}", report.tree);

        // 3-byte frame_tag uses Lsb0 bit ordering:
        // frame_type (1b): [0:0..0:1], version (3b): [0:1..0:4], show_frame (1b): [0:4..0:5], first_partition_size (19b): [0:5..3:0]
        let part0 = report
            .tree
            .find_by_path("frame_tag.first_partition_size")
            .unwrap();
        assert_eq!(part0.span.bit_order, BitOrder::Lsb0);
        assert_eq!(part0.span.start, BitPos::new(0, 5));
        assert_eq!(part0.span.end, BitPos::new(3, 0));
        assert_eq!(part0.span.effective_bits, 19);
        assert_eq!(part0.value, SyntaxValue::UInt(4));

        // Keyframe 2-byte LE vertical_size_code @ bytes 8..10: height (14b Lsb0) + vertical_scale (2b Lsb0 = 5:4)
        let h_node = report
            .tree
            .find_by_path("keyframe_header.vertical_size_code.height")
            .unwrap();
        assert_eq!(h_node.span.bit_order, BitOrder::Lsb0);
        assert_eq!(h_node.span.start, BitPos::new(8, 0));
        assert_eq!(h_node.span.end, BitPos::new(9, 6));
        assert_eq!(h_node.value, SyntaxValue::UInt(720));

        let vscale = report
            .tree
            .find_by_path("keyframe_header.vertical_size_code.vertical_scale")
            .unwrap();
        assert_eq!(vscale.span.start, BitPos::new(9, 6));
        assert_eq!(vscale.span.end, BitPos::new(10, 0));
        assert_eq!(vscale.meaning.as_deref(), Some("5:4"));

        let disp = report
            .tree
            .find_by_path("keyframe_header.display_dimensions")
            .unwrap();
        assert_eq!(disp.role(), wire_codec::FieldRole::Computed);
        assert_eq!(disp.value, SyntaxValue::Text(Cow::Borrowed("1280x900")));

        let sync = report
            .tree
            .find_by_path("keyframe_header.start_code")
            .unwrap();
        assert_eq!(sync.role(), wire_codec::FieldRole::Transient);
        assert_eq!(
            sync.doc(),
            Some("RFC 6386 3-byte keyframe sync code 0x9D 0x01 0x2A")
        );
        assert_eq!(Vp8Frame::SCHEMA.name(), "vp8_frame");

        // Corrupt VP8 version = 5 (`(5 << 1) | 1 = 0x0B`): pins InvalidVersion(5) to Lsb0 bits [0:1..0:4]!
        let bad = Vp8FrameHeader::inspect_slice(&[0x0B, 0x00, 0x00]);
        assert!(matches!(bad.parsed, Err(Vp8CodecError::InvalidVersion(5))));
        let bad_ver = bad.tree.find_by_path("frame_tag.version").unwrap();
        assert_eq!(bad_ver.status, NodeStatus::Invalid);
        assert_eq!(bad_ver.span.bit_order, BitOrder::Lsb0);
        assert_eq!(bad_ver.span.start, BitPos::new(0, 1));
        assert_eq!(bad_ver.span.end, BitPos::new(0, 4));
        assert_eq!(bad_ver.value, SyntaxValue::UInt(5));
        assert_eq!(bad.tree.diagnostics[0].node_id, bad_ver.id);
    }

    #[test]
    fn vp8_frame_and_vpcc_reports_expose_semantics_sources_and_locations() {
        use wire_codec::{BitHit, BitPos, SyntaxValue, WireInspect};

        let kf_hdr = Vp8FrameHeader {
            version: Vp8Version::BicubicNormalLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(4).unwrap(),
            kind: Vp8FrameKind::Key(Vp8KeyFrameHeader {
                width: Vp8Dimension::try_new("width", 1280).unwrap(),
                horizontal_scale: Vp8UpscaleFactor::None,
                height: Vp8Dimension::try_new("height", 720).unwrap(),
                vertical_scale: Vp8UpscaleFactor::FiveFourths,
                color_space: Some(Vp8ColorSpace::YuvRec601),
                clamping: Some(Vp8Clamping::ClampRequired),
            }),
        };
        let kf = Vp8Frame::new(
            kf_hdr,
            Bytes::from_static(&[0x00, 0x00, 0x11, 0x22, 0xAA, 0xBB]),
        )
        .unwrap();
        let report = Vp8Frame::inspect_bytes(kf.encode_to_bytes().unwrap());
        assert_eq!(report.parsed.unwrap(), kf);

        let version = report.tree.find_by_path("frame_tag.version").unwrap();
        assert_eq!(version.value, SyntaxValue::UInt(0));
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(0, 1)),
            BitHit::Node(version.id)
        );
        let version_sem = report.tree.semantics(version.id).unwrap();
        assert_eq!(
            version_sem.value.unwrap().label,
            "v0 (Bicubic, Normal Loop)"
        );
        assert!(version_sem.refs().any(|r| r.citation() == "RFC 6386 §9.1"));

        let color = report
            .tree
            .find_by_path("compressed_partitions.control_partition.symbols.color_space")
            .unwrap();
        assert_eq!(color.value, SyntaxValue::Bool(false));
        let color_sem = report.tree.semantics(color.id).unwrap();
        assert_eq!(color_sem.value.unwrap().label, "YuvRec601");
        assert!(color_sem.refs().any(|r| r.citation() == "RFC 6386 §9.2"));

        let tokens = report
            .tree
            .find_by_path("compressed_partitions.token_partitions")
            .unwrap();
        assert_eq!(tokens.span.byte_range(), 14..16);
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_byte(14)),
            BitHit::Node(tokens.id)
        );
        assert!(
            tokens
                .semantics()
                .refs()
                .any(|r| r.citation() == "RFC 6386 §9.5")
        );

        let full_box = VpcCFullBox::from(VpCodecConfigurationRecord {
            profile: VpProfile::Profile0,
            level: VpLevel::L1_0,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            video_full_range_flag: true,
            colour_primaries: CicpColorPrimaries::Bt709,
            transfer_characteristics: VpTransferCharacteristics::Bt709,
            matrix_coefficients: VpMatrixCoefficients::Bt709,
        });
        let vpcc_report = VpcCFullBox::inspect_bytes(full_box.encode_to_bytes().unwrap());
        assert_eq!(vpcc_report.parsed.unwrap(), full_box);

        let box_version = vpcc_report.tree.find_by_path("version").unwrap();
        assert_eq!(box_version.value, SyntaxValue::UInt(1));
        assert_eq!(
            vpcc_report.tree.node_at_bit(BitPos::from_byte(0)),
            BitHit::Node(box_version.id)
        );
        let box_refs: Vec<_> = box_version
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert!(box_refs.iter().any(|c| c == "ISO/IEC 14496-12 §4.2.2"));
        assert!(box_refs.iter().any(|c| c == "VP-ISOBMFF"));

        let depth = vpcc_report
            .tree
            .find_by_path("record.pixel_format.bitDepth")
            .unwrap();
        assert_eq!(depth.value, SyntaxValue::UInt(8));
        assert_eq!(depth.unit(), Some("bits"));
        assert_eq!(
            vpcc_report.tree.node_at_bit(BitPos::new(6, 0)),
            BitHit::Node(depth.id)
        );
        assert_eq!(depth.value_info().unwrap().label, "8-bit");
        assert!(
            depth
                .semantics()
                .refs()
                .any(|r| r.citation() == "VP-ISOBMFF")
        );

        let primaries = vpcc_report
            .tree
            .find_by_path("record.colourPrimaries")
            .unwrap();
        assert_eq!(primaries.value, SyntaxValue::UInt(1));
        assert_eq!(
            vpcc_report.tree.node_at_bit(BitPos::from_byte(7)),
            BitHit::Node(primaries.id)
        );
        let primaries_refs: Vec<_> = primaries.semantics().refs().map(|r| r.citation()).collect();
        assert!(primaries_refs.iter().any(|c| c == "ISO/IEC 23001-8 §7.1"));
        assert!(primaries_refs.iter().any(|c| c == "VP-ISOBMFF"));
    }
}
