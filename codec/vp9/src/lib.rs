//! Normative Zero-I/O VP9 codec structures built on [`wire_codec`]:
//! - **VP9 Bitstream Spec §6.2**: Uncompressed frame header parser & writer ([`header::Vp9FrameHeader`], [`header::Vp9Profile`], [`header::Vp9ColorConfig`])
//! - **VP9 Bitstream Spec Annex B**: Superframe index zero-copy splitter & packer ([`superframe::split_superframe`], [`superframe::pack_superframe`])
//! - **WebM / ISO-BMFF / WebCodecs**: `vpcC` bridge & `vp09.PP.LL.DD...` codec string parameters ([`config::Vp09CodecStringParams`])

pub mod config;
#[cfg(feature = "decode")]
pub mod decode;
pub mod errors;
pub mod header;
pub mod superframe;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use bytes::Bytes;

    use crate::{
        config::{Vp09CodecStringParams, VpBitDepth, vpcc_from_vp9_intra_info},
        errors::Vp9CodecError,
        header::{
            Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
            Vp9IntraFrameInfo, Vp9Profile,
        },
        superframe::{Vp9Superframe, pack_superframe, split_superframe},
    };

    #[test]
    fn vp09_v1_0_text_keeps_undefined_distinct_from_level_one() {
        use crate::config::{VpLevel, VpLevelPolicy};
        use wire_codec::{SyntaxValue, TextInspectWith};
        let policy = VpLevelPolicy::AllowV1_0Undefined;
        let source = "vp09.00.00.08.01.02.02.02.00";
        assert!(source.parse::<Vp09CodecStringParams>().is_err());
        let params = Vp09CodecStringParams::parse_text_with(source, policy).unwrap();
        assert_eq!(params.level, VpLevel::Undefined);
        assert_eq!(params.to_string(), &source[5..]);
        let report = Vp09CodecStringParams::inspect_text_with(source, policy);
        assert_eq!(report.parsed.unwrap(), params);
        let level = report.tree.find_by_path("level").unwrap();
        assert_eq!(level.value, SyntaxValue::UInt(0));
        assert_eq!(level.span.byte_range(), 8..10);
        for input in ["00.0.08", "00.000.08", "00.09.08", "00.99.08", "00.00.10"] {
            assert!(Vp09CodecStringParams::parse_text_with(input, policy).is_err());
            assert!(
                Vp09CodecStringParams::inspect_text_with(input, policy)
                    .parsed
                    .is_err()
            );
        }
    }

    #[test]
    fn vp09_levels_resolve_only_complete_numeric_pairs_even_when_rejected() {
        use crate::config::{
            VpLevel,
            VpLevelPolicy::{AllowV1_0Undefined, StrictV1_1},
        };
        use wire_codec::{
            BitHit, BitSpan, InspectValues, NodeStatus, SyntaxValue, TextInspectWith,
        };

        for policy in [StrictV1_1, AllowV1_0Undefined] {
            for prefix in ["", "vp09."] {
                for token in ["31", "00", "09", "0", "000", "031", "+0", ""] {
                    let text = format!("{prefix}00.{token}.08");
                    let plain = Vp09CodecStringParams::parse_text_with(&text, policy);
                    let report = Vp09CodecStringParams::inspect_text_with(&text, policy);
                    let node = report.tree.find_by_path("level").unwrap();
                    assert!(std::ptr::eq(
                        node.desc.semantics.values.unwrap(),
                        VpLevel::TABLE
                    ));
                    let start = prefix.len() + 3;
                    assert_eq!(
                        node.span,
                        BitSpan::from_byte_range(start, start + token.len())
                    );
                    assert_eq!(&text[node.span.byte_range()], token);
                    if !token.is_empty() {
                        assert_eq!(
                            report.tree.node_at_bit(node.span.start),
                            BitHit::Node(node.id)
                        );
                    }
                    let expected = match (token, policy) {
                        ("31", _) => Some(VpLevel::L3_1),
                        ("00", AllowV1_0Undefined) => Some(VpLevel::Undefined),
                        _ => None,
                    };
                    if let Some(level) = expected {
                        let params = report.parsed.unwrap();
                        assert_eq!(params, plain.unwrap());
                        assert_eq!(params.level, level);
                        let raw = u64::from(level.as_u8());
                        assert_eq!(node.value, SyntaxValue::UInt(raw));
                        assert_eq!(node.status, NodeStatus::Ok);
                        assert_eq!(node.meaning.as_deref(), Some(level.label()));
                        assert_eq!(node.value_info(), VpLevel::TABLE.lookup(raw));
                    } else {
                        assert_eq!(
                            report.parsed.unwrap_err().to_string(),
                            plain.unwrap_err().to_string()
                        );
                        assert_eq!(node.status, NodeStatus::Invalid);
                        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
                        if matches!(token, "00" | "09") {
                            let raw = if token == "00" { 0 } else { 9 };
                            assert_eq!(node.value, SyntaxValue::UInt(raw));
                            assert_eq!(node.value_info(), VpLevel::TABLE.lookup(raw));
                        } else {
                            assert_eq!(node.value, SyntaxValue::Text(token.into()));
                            assert!(node.value_info().is_none());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn vp09_reserved_decimal_matches_binary_only_for_complete_pairs() {
        use crate::config::{VpCodecConfigurationRecord, VpLevelPolicy};
        use wire_codec::{
            BitCoding, NodeStatus, SyntaxValue, TextInspect, ValueStatus, WireInspectWith,
        };

        let binary = VpCodecConfigurationRecord::inspect_bytes_with(
            Bytes::from_static(&[0, 31, 0x82, 3, 1, 1, 0, 0]),
            VpLevelPolicy::StrictV1_1,
        );
        assert!(binary.parsed.is_err());
        let reserved = binary.tree.find_by_path("colourPrimaries").unwrap();
        assert_eq!(reserved.status, NodeStatus::Invalid);
        assert_eq!(reserved.value_info().unwrap().status, ValueStatus::Reserved);

        for token in ["03", "3", "003", "+3", "3x", "256", ""] {
            let input = format!("vp09.00.31.08.01.{token}.01.01.00");
            let report = Vp09CodecStringParams::inspect_text(&input);
            let error = input.parse::<Vp09CodecStringParams>().unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            let node = report.tree.find_by_path("colour_primaries").unwrap();
            assert_eq!(node.coding, BitCoding::Text);
            assert_eq!(node.span.byte_range(), 17..17 + token.len());
            assert_eq!(&input[node.span.byte_range()], token);
            assert_eq!(node.status, NodeStatus::Invalid);
            let diagnostic = &report.tree.diagnostics[0];
            assert_eq!(diagnostic.node_id, node.id);
            assert_eq!(diagnostic.span, node.span);
            assert_eq!(diagnostic.message, error.to_string());
            if token == "03" {
                assert_eq!(node.value, SyntaxValue::UInt(3));
                assert!(std::ptr::eq(
                    node.value_info().unwrap(),
                    reserved.value_info().unwrap()
                ));
            } else {
                assert_eq!(node.value, SyntaxValue::Text(token.into()));
                assert!(node.value_info().is_none());
            }
        }
    }

    #[test]
    fn vp09_fields_preserve_declared_levels_and_distinguish_invalid_values() {
        use wire_codec::{BitHit, NodeStatus, SyntaxValue, TextInspect};
        use yams_diagnostics::{Diagnostic, find_source};
        let valid = "vp09.00.31.08.00.01.01.01.00";
        let report = Vp09CodecStringParams::inspect_text(valid);
        let params = report.parsed.unwrap();
        assert_eq!(params, valid.parse().unwrap());
        assert_eq!(params.level, crate::config::VpLevel::L3_1);
        assert_eq!(params.to_string(), &valid[5..]);
        let record = crate::config::VpCodecConfigurationRecord::from(params);
        assert_eq!(Vp09CodecStringParams::from(record), params);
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
        let level = report.tree.find_by_path("level").unwrap();
        assert_eq!(level.value, SyntaxValue::UInt(31));
        assert_eq!(level.span.byte_range(), 8..10);
        for (input, field, range, code) in [
            (
                "vp09.00.31.PRIVATE",
                "bit_depth",
                11..18,
                "wire.invalid_integer",
            ),
            ("vp09.00.00.08", "level", 8..10, "vpcc.level"),
            ("00.31", "bit_depth", 5..5, "wire.invalid_integer"),
            ("00.31.09", "bit_depth", 6..8, "vpcc.bit_depth"),
            (
                "00.31.08.04",
                "chroma_subsampling",
                9..11,
                "vpcc.chroma_subsampling",
            ),
            (
                "00.31.08.00.01.01.01.02",
                "video_full_range_flag",
                21..23,
                "wire.invalid_text",
            ),
        ] {
            let report = Vp09CodecStringParams::inspect_text(input);
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.status, NodeStatus::Invalid);
            for err in [
                report.parsed.unwrap_err(),
                input.parse::<Vp09CodecStringParams>().unwrap_err(),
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
    fn vp09_and_vpcc_refer_to_the_same_colour_assignments() {
        use crate::config::{
            VpCodecConfigurationRecord,
            VpLevelPolicy::{AllowV1_0Undefined, StrictV1_1},
            VpcCFullBox,
        };
        use wire_codec::{
            BitHit, InspectLabel, NodeStatus, RefRole, SyntaxValue, TextInspectWith, ValueStatus,
            WireDecodeWith, WireEncodeWith, WireInspectWith,
        };

        for (input, full, primaries) in [
            (
                "vp09.02.31.10.01.09.18.14.00",
                Bytes::from_static(&[1, 0, 0, 0, 2, 31, 0xa2, 9, 18, 14, 0, 0]),
                "BT.2020",
            ),
            (
                "vp09.00.31.08.01.22.18.15.00",
                Bytes::from_static(&[1, 0, 0, 0, 0, 31, 0x82, 22, 18, 15, 0, 0]),
                "D65, CICP 22",
            ),
            (
                "vp09.00.31.08.01.22.18.16.00",
                Bytes::from_static(&[1, 0, 0, 0, 0, 31, 0x82, 22, 18, 16, 0, 0]),
                "D65, CICP 22",
            ),
            (
                "vp09.00.31.08.01.22.18.17.00",
                Bytes::from_static(&[1, 0, 0, 0, 0, 31, 0x82, 22, 18, 17, 0, 0]),
                "D65, CICP 22",
            ),
        ] {
            let bare = full.slice(4..);
            let default = input.parse::<Vp09CodecStringParams>().unwrap();
            for policy in [StrictV1_1, AllowV1_0Undefined] {
                let text = Vp09CodecStringParams::inspect_text_with(input, policy);
                let bytes = VpCodecConfigurationRecord::inspect_bytes_with(bare.clone(), policy);
                let boxed = VpcCFullBox::inspect_bytes_with(full.clone(), policy);
                let params = Vp09CodecStringParams::parse_text_with(input, policy).unwrap();
                let suffix = input.strip_prefix("vp09.").unwrap();
                assert_eq!(
                    Vp09CodecStringParams::parse_text_with(suffix, policy).unwrap(),
                    params
                );
                let record =
                    VpCodecConfigurationRecord::decode_with_exact(bare.clone(), policy).unwrap();
                let wrapped = VpcCFullBox::decode_with_exact(full.clone(), policy).unwrap();
                assert_eq!(text.parsed.unwrap(), params);
                assert_eq!(params, default);
                assert_eq!(bytes.parsed.unwrap(), record);
                assert_eq!(boxed.parsed.unwrap(), wrapped);
                assert_eq!(wrapped.record, record);
                assert_eq!(VpCodecConfigurationRecord::from(params), record);
                assert_eq!(Vp09CodecStringParams::from(record), params);
                assert_eq!(params.to_string(), suffix);
                assert!(matches!(
                    params.matrix_coefficients,
                    crate::config::VpMatrixCoefficients::FutureReserved(v) if v.get() == bare[5]
                ));
                assert_eq!(record.encode_with_to_bytes(policy).unwrap(), bare);
                assert_eq!(wrapped.encode_with_to_bytes(policy).unwrap(), full);

                assert_eq!(
                    [
                        params.transfer_characteristics.inspect_label(),
                        params.matrix_coefficients.inspect_label()
                    ],
                    [Some("Reserved".into()), Some("Reserved".into())]
                );

                for (i, (field, wire, clause, status, label)) in [
                    (
                        "colour_primaries",
                        "colourPrimaries",
                        "7.1",
                        ValueStatus::Assigned,
                        primaries,
                    ),
                    (
                        "transfer_characteristics",
                        "transferCharacteristics",
                        "7.2",
                        ValueStatus::Reserved,
                        "Reserved",
                    ),
                    (
                        "matrix_coefficients",
                        "matrixCoefficients",
                        "7.3",
                        ValueStatus::Reserved,
                        "Reserved",
                    ),
                ]
                .into_iter()
                .enumerate()
                {
                    let code = u64::from(bare[3 + i]);
                    let token = 17 + 3 * i;
                    let text_node = text.tree.find_by_path(field).unwrap();
                    let row = text_node.value_info().unwrap();
                    assert_eq!((row.status, row.label), (status, label));
                    let table = text_node.desc.semantics.values.unwrap();
                    assert_eq!(
                        table.refs,
                        &[media_standards::ISO_23001_8_2016
                            .reference(RefRole::ValueTable, Some(clause))]
                    );
                    for (tree, node, range) in [
                        (&text.tree, text_node, token..token + 2),
                        (
                            &bytes.tree,
                            bytes.tree.find_by_path(wire).unwrap(),
                            3 + i..4 + i,
                        ),
                        (
                            &boxed.tree,
                            boxed.tree.find_by_path(&format!("record.{wire}")).unwrap(),
                            7 + i..8 + i,
                        ),
                    ] {
                        assert_eq!(node.span.byte_range(), range);
                        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
                        assert_eq!(node.status, NodeStatus::Ok);
                        assert_eq!(node.value, SyntaxValue::UInt(code));
                        assert_eq!(node.meaning.as_deref(), Some(label));
                        assert!(std::ptr::eq(node.desc.semantics.values.unwrap(), table));
                        assert!(std::ptr::eq(node.value_info().unwrap(), row));
                    }
                }
            }
        }
    }

    #[test]
    fn vp09_codec_parameters_are_two_digits_and_the_optional_group_is_atomic() {
        use wire_codec::{NodeStatus, TextInspect};
        for (text, field) in [
            ("vp09.0.10.08", "profile"),
            ("vp09.00.255.08", "level"),
            ("vp09.00.31.8", "bit_depth"),
            ("vp09.00.31.08.00", "colour_primaries"),
            ("vp09.00.31.08.00.01.01.01", "video_full_range_flag"),
            ("vp09.00.31.08.00.01.01.01.0", "video_full_range_flag"),
        ] {
            let report = Vp09CodecStringParams::inspect_text(text);
            assert!(report.parsed.is_err(), "{text}");
            assert!(text.parse::<Vp09CodecStringParams>().is_err());
            assert_eq!(
                report.tree.find_by_path(field).unwrap().status,
                NodeStatus::Invalid
            );
        }
        let short = "vp09.00.31.08".parse::<Vp09CodecStringParams>().unwrap();
        let explicit = "vp09.00.31.08.01.01.01.01.00"
            .parse::<Vp09CodecStringParams>()
            .unwrap();
        assert_eq!(short, explicit);
        assert_eq!(short.to_string(), "00.31.08.01.01.01.01.00");
    }

    #[test]
    fn test_vp9_keyframe_profile0_and_profile2_10bit_and_interframe_roundtrip() {
        // Profile 0 1920x1080 BT.709 keyframe
        let kf0 = Vp9FrameHeader {
            profile: Vp9Profile::Profile0,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: VpBitDepth::Bit8,
                        color_space: Vp9ColorSpace::Bt709,
                        color_range: Vp9ColorRange::StudioSwing,
                        subsampling_x: true,
                        subsampling_y: true,
                    },
                    width: NonZeroU32::new(1920).unwrap(),
                    height: NonZeroU32::new(1080).unwrap(),
                    render_width: NonZeroU32::new(1920).unwrap(),
                    render_height: NonZeroU32::new(1080).unwrap(),
                },
            },
        };
        let raw0 = kf0.encode_prefix_with_tail(&[0xAA, 0xBB]).unwrap();
        let parsed0 = Vp9FrameHeader::inspect(&raw0).unwrap();
        assert_eq!(parsed0, kf0);
        assert!(parsed0.is_keyframe());

        let vpcc =
            vpcc_from_vp9_intra_info(parsed0.profile, parsed0.intra_info().unwrap(), None).unwrap();
        let codec_params = Vp09CodecStringParams::from(&vpcc);
        assert_eq!(codec_params.to_string(), "00.40.08.00.01.01.01.00");
        let mut chroma440 = *parsed0.intra_info().unwrap();
        chroma440.color_config.subsampling_x = false;
        let header = Vp9FrameHeader {
            profile: Vp9Profile::Profile1,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: true,
                info: chroma440,
            },
        };
        let raw = header.encode_prefix_with_tail(&[]).unwrap();
        assert_eq!(Vp9FrameHeader::inspect(&raw).unwrap(), header);
        assert!(matches!(
            vpcc_from_vp9_intra_info(header.profile, &chroma440, None),
            Err(Vp9CodecError::UnrepresentableChroma440)
        ));
        assert_eq!(
            "00.40.08.00.01.01.01.00"
                .parse::<Vp09CodecStringParams>()
                .unwrap(),
            codec_params
        );
        assert_eq!(u8::from(Vp9ColorSpace::try_from(5u8).unwrap()), 5);
        assert!(matches!(
            Vp9ColorSpace::try_from(8u8),
            Err(Vp9CodecError::InvalidColorSpace(8))
        ));

        // Profile 2 3840x2160 10-bit BT.2020 keyframe with distinct render size
        let kf2 = Vp9FrameHeader {
            profile: Vp9Profile::Profile2,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: true,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: VpBitDepth::Bit10,
                        color_space: Vp9ColorSpace::Bt2020,
                        color_range: Vp9ColorRange::FullSwing,
                        subsampling_x: true,
                        subsampling_y: true,
                    },
                    width: NonZeroU32::new(3840).unwrap(),
                    height: NonZeroU32::new(2160).unwrap(),
                    render_width: NonZeroU32::new(4096).unwrap(),
                    render_height: NonZeroU32::new(2160).unwrap(),
                },
            },
        };
        let raw2 = kf2.encode_prefix_with_tail(&[0x55]).unwrap();
        assert_eq!(Vp9FrameHeader::inspect(&raw2).unwrap(), kf2);
        let trace = <Vp9FrameHeader as wire_codec::WireInspect>::inspect_slice(&raw2);
        let profile = trace.tree.find_by_path("header_bits.profile").unwrap();
        assert_eq!(profile.role(), wire_codec::FieldRole::Stored);
        assert_eq!(profile.coding, wire_codec::BitCoding::Computed);
        assert_eq!(profile.span.wire_bits(), 0);
        assert_eq!(
            profile.value_info().unwrap().key,
            wire_codec::ValueKey::Exact(2)
        );
        for (part, bit) in [("profile_low_bit", 2), ("profile_high_bit", 3)] {
            let child = trace
                .tree
                .find_by_path(&format!("header_bits.{part}"))
                .unwrap();
            let start = wire_codec::BitPos::new(0, bit);
            assert_eq!(child.span.start, start);
            assert_eq!(
                trace.tree.node_at_bit(start),
                wire_codec::BitHit::Node(child.id)
            );
        }
        let selector = trace
            .tree
            .find_by_path("header_bits.color_config.ten_or_twelve_bit")
            .unwrap();
        assert_eq!(selector.value_info().unwrap().label, "10-bit");
        let depths = selector.desc.semantics.values.unwrap();
        assert_eq!(depths.lookup(1).unwrap().label, "12-bit");
        assert!(depths.lookup(10).is_none());

        // Profile 0 + sRGB must be rejected per §6.2.2
        let invalid_srgb = Vp9FrameHeader {
            profile: Vp9Profile::Profile0,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: VpBitDepth::Bit8,
                        color_space: Vp9ColorSpace::Srgb,
                        color_range: Vp9ColorRange::FullSwing,
                        subsampling_x: false,
                        subsampling_y: false,
                    },
                    width: NonZeroU32::new(640).unwrap(),
                    height: NonZeroU32::new(360).unwrap(),
                    render_width: NonZeroU32::new(640).unwrap(),
                    render_height: NonZeroU32::new(360).unwrap(),
                },
            },
        };
        assert!(matches!(
            invalid_srgb.encode_prefix_with_tail(&[]),
            Err(Vp9CodecError::InvalidSrgbProfile(0))
        ));
    }

    #[test]
    fn color_sampling_and_depth_are_checked_before_writing_a_prefix_or_vpcc() {
        use Vp9Profile::*;
        use VpBitDepth::*;
        let dimension = NonZeroU32::new(16).unwrap();
        for profile in [Profile0, Profile1, Profile2, Profile3] {
            for bit_depth in [Bit8, Bit10, Bit12] {
                for (x, y) in [(true, true), (true, false), (false, true), (false, false)] {
                    for color_space in [Vp9ColorSpace::Bt709, Vp9ColorSpace::Srgb] {
                        let info = Vp9IntraFrameInfo {
                            color_config: Vp9ColorConfig {
                                bit_depth,
                                color_space,
                                color_range: Vp9ColorRange::FullSwing,
                                subsampling_x: x,
                                subsampling_y: y,
                            },
                            width: dimension,
                            height: dimension,
                            render_width: dimension,
                            render_height: dimension,
                        };
                        let header = Vp9FrameHeader {
                            profile,
                            kind: Vp9FrameHeaderKind::KeyFrame {
                                show_frame: true,
                                error_resilient_mode: false,
                                info,
                            },
                        };
                        let valid = match profile {
                            Profile0 => bit_depth == Bit8 && x && y,
                            Profile1 => bit_depth == Bit8 && !(x && y),
                            Profile2 => bit_depth != Bit8 && x && y,
                            Profile3 => bit_depth != Bit8 && !(x && y),
                        } && (color_space != Vp9ColorSpace::Srgb || (!x && !y));
                        let encoded = header.encode_prefix_with_tail(&[]);
                        let record = vpcc_from_vp9_intra_info(profile, &info, None);
                        assert_eq!(encoded.is_ok(), valid, "{header:?}");
                        assert_eq!(record.is_ok(), valid && (x || !y), "{header:?}");
                        if let Ok(bytes) = encoded {
                            assert_eq!(Vp9FrameHeader::inspect(&bytes).unwrap(), header);
                            use crate::config::VpChromaSubsampling::*;
                            for (sampling, expected) in [
                                (Yuv420Vertical, x && y),
                                (Yuv420Colocated, x && y),
                                (Yuv422, x && !y),
                                (Yuv444, !x && !y),
                            ] {
                                assert_eq!(
                                    info.color_config.matches_vpcc_sampling(sampling),
                                    expected
                                );
                                if let Ok(mut declaration) = record.as_ref().copied() {
                                    declaration.chroma_subsampling = sampling;
                                    assert_eq!(
                                        header.validate_vpcc(&declaration).is_ok(),
                                        expected
                                    );
                                }
                            }
                            if let Ok(mut declaration) = record
                                && bit_depth == Bit10
                            {
                                declaration.bit_depth = Bit12;
                                assert!(matches!(
                                    header.validate_vpcc(&declaration),
                                    Err(Vp9CodecError::ConfigurationMismatch {
                                        field: "bitDepth",
                                        actual: 10,
                                        expected: 12,
                                    })
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn forbidden_color_fields_fail_at_the_same_bit_in_prefix_and_frame_grammar() {
        use crate::header::Vp9Frame;
        use wire_codec::{BitHit, NodeStatus, WireDecode, WireInspect};

        for (raw, name, start, end) in [
            ([0xa2, 0x49, 0x83, 0x42, 0x4c], "subsampling_y", 37, 38),
            ([0xb1, 0x24, 0xc1, 0xa1, 0x13], "subsampling_y", 39, 40),
            ([0x82, 0x49, 0x83, 0x42, 0xe0], "color_space", 32, 35),
            ([0x92, 0x49, 0x83, 0x42, 0x70], "color_space", 33, 36),
            ([0xa2, 0x49, 0x83, 0x42, 0xc0], "color_space", 32, 35),
        ] {
            let mut bytes = raw.to_vec();
            bytes.extend_from_slice(&[0; 12]);
            let prefix = Vp9FrameHeader::inspect_slice(&bytes);
            let frame = Vp9Frame::inspect_slice(&bytes);
            assert!(
                prefix.parsed.is_err() && frame.parsed.is_err(),
                "{raw:02x?}"
            );
            assert!(Vp9FrameHeader::inspect(&bytes).is_err());
            assert!(Vp9Frame::decode_exact(&bytes[..]).is_err());
            for tree in [prefix.tree, frame.tree] {
                let diag = &tree.diagnostics[0];
                let node = &tree.nodes[diag.node_id.index()];
                assert_eq!(node.status, NodeStatus::Invalid);
                assert_eq!(node.name(), name);
                assert_eq!(node.span, diag.span);
                assert_eq!(node.span.start.to_wire_bits(), start);
                assert_eq!(node.span.end.to_wire_bits(), end);
                assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
            }
        }
    }

    #[test]
    fn frame_probe_preserves_the_coded_range_and_shared_prefix() {
        use crate::header::Vp9Frame;
        use std::collections::VecDeque;
        use wire_codec::{BitHit, SyntaxValue, WireDecode, WireInspect};

        let raw = Bytes::from_static(&[0x86, 0x00, 0x40, 0x55]);
        let report = Vp9Frame::inspect_bytes(raw.clone());
        let frame = report.parsed.unwrap();
        assert_eq!(frame.header, Vp9FrameHeader::inspect(&raw).unwrap());
        let mut segments = VecDeque::with_capacity(raw.len());
        segments.push_front(raw[0]);
        segments.extend(&raw[1..]);
        assert!(!segments.as_slices().1.is_empty());
        assert_eq!(frame, Vp9Frame::decode_exact(segments).unwrap());
        let tree = report.tree;
        let group = tree.find_by_path("coded_frame").unwrap();
        assert_eq!(group.span.byte_range(), 1..4);
        let refresh = tree
            .find_by_path("coded_frame.uncompressed_header.refresh_frame_flags")
            .unwrap();
        assert_eq!(refresh.value, SyntaxValue::UInt(1));
        assert_eq!(refresh.span.wire_bits(), 8);
        assert_eq!(
            tree.node_at_bit(refresh.span.start),
            BitHit::Node(refresh.id)
        );
        let tail = tree.find_by_path("coded_frame.frame_data").unwrap();
        assert_eq!(tail.span.byte_range(), 3..4);
        assert!(tail.is_opaque());
    }

    #[test]
    fn redisplay_requires_zero_alignment_and_only_zero_bytes_after_the_slot() {
        use crate::{config::inspect_vp9_sample, header::Vp9Frame};
        use wire_codec::{NodeStatus, WireDecode, WireInspect};

        for (sample, name) in [(&[0x88, 0, 1][..], "padding"), (&[0xb4, 1][..], "zero_bit")] {
            let report = Vp9Frame::inspect_slice(sample);
            assert!(matches!(
                report.parsed,
                Err(Vp9CodecError::NonZeroReservedBit { .. })
            ));
            assert!(matches!(
                Vp9Frame::decode_exact(sample),
                Err(Vp9CodecError::NonZeroReservedBit { .. })
            ));
            let bytes = Bytes::copy_from_slice(sample);
            assert!(matches!(
                inspect_vp9_sample(&bytes),
                Err(Vp9CodecError::NonZeroReservedBit { .. })
            ));
            let tree = report.tree;
            let diag = &tree.diagnostics[0];
            let node = &tree.nodes[diag.node_id.index()];
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.name(), name);
            assert_eq!(node.span, diag.span);
            assert!(
                tree.find_by_path("header_bits.frame_to_show_map_idx")
                    .is_some()
            );
        }
        let data = &[0xb4, 0, 0, 0][..];
        let report = Vp9Frame::inspect_slice(data);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, Vp9Frame::decode_exact(data).unwrap());
        assert_eq!(
            parsed.header.encode_prefix_with_tail(&[0, 0]).unwrap(),
            data
        );
        assert!(matches!(
            parsed.header.encode_prefix_with_tail(&[1]),
            Err(Vp9CodecError::NonZeroReservedBit { .. })
        ));
        assert_eq!(
            report
                .tree
                .find_by_path("padding")
                .unwrap()
                .span
                .byte_range(),
            2..4
        );
    }

    #[test]
    fn vp9_only_wraps_indexed_samples_and_keeps_valid_siblings_after_a_bad_header() {
        let plain = Vp9Superframe::inspect_sample(Bytes::from_static(&[0x88]));
        assert!(plain.parsed.is_ok());
        let plain = plain.tree;
        assert_eq!(plain.root().unwrap().name(), "vp9_frame");
        let single = Vp9Superframe::inspect_sample(Bytes::from_static(&[0x88, 0xc0, 1, 0xc0]));
        assert!(single.parsed.is_ok());
        let single = single.tree;
        assert!(single.find_by_path("superframe_index").is_some());
        let broken =
            Vp9Superframe::inspect_sample(Bytes::from_static(&[0, 0x8b, 0xc1, 1, 1, 0xc1]));
        assert!(broken.parsed.is_err());
        let broken = broken.tree;
        assert_eq!(
            broken
                .find_by_path("frame_to_show_map_idx")
                .unwrap()
                .span
                .start
                .byte,
            1
        );
        assert!(broken.find_by_path("superframe_index").is_some());
    }

    #[test]
    fn sample_validation_matches_inspection_for_late_and_indexed_errors() {
        use crate::config::{inspect_vp9_sample, visit_vp9_sample};
        use wire_codec::NodeStatus;
        let late = Bytes::from_static(&[0x8b, 0, 0xa8, 0xc2, 1, 1, 1, 0xc2]);
        let report = Vp9Superframe::inspect_sample(late.clone());
        let mut ranges = Vec::new();
        let visited = visit_vp9_sample(
            &late,
            |index, range| ranges.push((index, range)),
            |_, _| Ok(()),
        );
        assert_eq!(ranges, [(0, 0..1), (1, 1..2), (2, 2..3)]);
        assert_eq!(
            report
                .tree
                .find_by_path("frames[2].vp9_frame.header_bits.profile_low_bit")
                .unwrap()
                .span
                .byte_range(),
            2..3
        );
        assert_eq!(
            report
                .tree
                .find_by_path("superframe_index")
                .unwrap()
                .span
                .byte_range(),
            3..8
        );
        for error in [
            visited.unwrap_err(),
            report.parsed.unwrap_err(),
            inspect_vp9_sample(&late).unwrap_err(),
        ] {
            assert!(
                matches!(error, Vp9CodecError::FrameHeader { index: 1, source } if matches!(*source, Vp9CodecError::InvalidFrameMarker(0)))
            );
        }
        let marker = report
            .tree
            .find_by_path("frames[1].vp9_frame.header_bits.frame_marker")
            .unwrap();
        assert_eq!(marker.status, NodeStatus::Invalid);
        assert_eq!(marker.span.byte_range(), 1..2);
        assert_eq!(report.tree.diagnostics[0].node_id, marker.id);
        let valid = Bytes::from_static(&[0x8b, 0x88, 0xc1, 1, 1, 0xc1]);
        assert_eq!(
            inspect_vp9_sample(&valid).unwrap(),
            Vp9FrameHeader::inspect(&[0x8b]).unwrap()
        );
        let empty = Bytes::from_static(&[0x8b, 0xc1, 1, 0, 0xc1]);
        assert!(matches!(
            inspect_vp9_sample(&empty),
            Err(Vp9CodecError::EmptySubframe { index: 1 })
        ));
        let bad_size = Bytes::from_static(&[0x8b, 0xc1, 1, 1, 0xc1]);
        assert!(matches!(
            inspect_vp9_sample(&bad_size),
            Err(Vp9CodecError::SuperframeSize {
                count: 2,
                declared: 2,
                actual: 1
            })
        ));
    }

    #[test]
    fn hidden_inter_refresh_and_tail_index_have_local_coordinates() {
        use crate::superframe::Vp9SuperframeIndex;
        use wire_codec::{BitHit, BitPos, SyntaxValue, WireInspect};
        let raw = Bytes::from_static(&[0x84, 0, 0x80, 0x49, 0x7a, 0x18]);
        let (report, rest) = Vp9FrameHeader::inspect_prefix(raw.clone());
        let header = report.parsed.unwrap();
        assert_eq!(rest.as_ref(), &raw[3..]);
        assert!(matches!(
            header.kind,
            Vp9FrameHeaderKind::InterFrame {
                show_frame: false,
                refresh_frame_flags: 4,
                ..
            }
        ));
        let field = report
            .tree
            .find_by_path("header_bits.refresh_frame_flags")
            .unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(4));
        assert_eq!(field.span.start, BitPos::new(1, 3));
        assert_eq!(
            field.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Bitmask)
        );
        let reset = report
            .tree
            .find_by_path("header_bits.reset_frame_context")
            .unwrap();
        assert_eq!(reset.value_info().unwrap().label, "No reset");
        let contexts = reset.desc.semantics.values.unwrap();
        assert_eq!(contexts.lookup(1), reset.value_info());
        assert_eq!(contexts.lookup(2).unwrap().label, "Reset selected");
        assert_eq!(contexts.lookup(3).unwrap().label, "Reset all");
        assert!(contexts.lookup(4).is_none());
        assert_eq!(
            report.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
        let encoded = header.encode_prefix_with_tail(&[]).unwrap();
        assert_eq!(Vp9FrameHeader::inspect(&encoded).unwrap(), header);
        let index = Vp9SuperframeIndex::inspect_bytes(Bytes::from_static(&[
            0xc9, 0xf3, 0x0b, 0xa1, 2, 0xc9,
        ]));
        assert_eq!(index.parsed.unwrap().frame_sizes(), &[3059, 673]);
        let leading = index.tree.find_by_path("superframe_header").unwrap();
        let trailing = index.tree.find_by_path("superframe_footer").unwrap();
        let markers = leading.desc.semantics.values.unwrap();
        assert_eq!(markers.entries().len(), 32);
        assert_eq!(leading.value_info().unwrap().label, "2 × 2-byte sizes");
        assert_eq!(trailing.value_info(), leading.value_info());
        assert!(markers.lookup(0xbf).is_none());
        assert_eq!(markers.lookup(0xc0).unwrap().label, "1 × 1-byte sizes");
        assert_eq!(markers.lookup(0xdf).unwrap().label, "8 × 4-byte sizes");
        assert!(markers.lookup(0xe0).is_none());
        let short = Vp9SuperframeIndex::inspect_slice(&[0xc0, 5]);
        let footer = short.tree.find_by_path("superframe_footer").unwrap();
        assert_eq!(footer.status, wire_codec::NodeStatus::Truncated);
        assert!(footer.value_info().is_none());
        assert_eq!(
            index
                .tree
                .find_by_path("frame_size[1]")
                .unwrap()
                .span
                .byte_range(),
            3..5
        );
        let bad = Vp9SuperframeIndex::inspect_bytes(Bytes::from_static(&[0xc1, 5, 7, 0xc0]));
        assert!(matches!(
            bad.parsed,
            Err(crate::errors::Vp9CodecError::InvalidIndexMarker { actual: 0xc0 })
        ));
        assert_eq!(
            bad.tree.find_by_path("superframe_footer").unwrap().status,
            wire_codec::NodeStatus::Invalid
        );
    }

    #[test]
    fn test_vp9_annex_b_superframe_pack_and_zero_copy_split() {
        let altref = Bytes::from(vec![0x82; 300]); // > 255 bytes -> 2-byte size entries
        let visible = Bytes::from_static(&[0x86, 0x11, 0x22, 0x33]);
        let packed = pack_superframe(&[altref.clone(), visible.clone()]).unwrap();
        assert_eq!(packed.len(), 300 + 4 + (2 + 2 * 2));

        let split = split_superframe(packed.clone()).unwrap();
        assert_eq!(split.len(), 2);
        assert_eq!(split[0], altref);
        assert_eq!(split[1], visible);
        // Zero-copy slice check
        assert_eq!(split[0].as_ptr(), packed.as_ptr());

        // Inspecting 2-byte superframe frame_size emits numeric UInt (not BytesRange)
        let sf_rep =
            <crate::superframe::Vp9Superframe as wire_codec::WireInspect>::inspect_bytes(packed);
        assert!(sf_rep.is_ok());
        let fs0 = sf_rep
            .tree
            .find_by_path("superframe_index.frame_size[0]")
            .unwrap();
        assert_eq!(fs0.value, wire_codec::SyntaxValue::UInt(300));
    }

    #[test]
    fn failed_header_probe_keeps_the_prefix_and_field_diagnostic() {
        use wire_codec::{BitPos, ByteReader, NodeStatus, WireCodecError, WireInspect};

        for (raw, field, status, start, end) in [
            (
                &[0, 0x8b][..],
                "frame_marker",
                NodeStatus::Invalid,
                BitPos::new(0, 0),
                BitPos::new(0, 2),
            ),
            (
                &[0x82][..],
                "frame_sync_code",
                NodeStatus::Truncated,
                BitPos::new(1, 0),
                BitPos::new(1, 0),
            ),
        ] {
            let mut reader = ByteReader::from_slice(raw);
            let (report, tail) = Vp9FrameHeader::inspect_prefix(Bytes::copy_from_slice(raw));
            for error in [
                Vp9FrameHeader::decode_wire(&mut reader).unwrap_err(),
                report.parsed.unwrap_err(),
            ] {
                match status {
                    NodeStatus::Invalid => {
                        assert!(matches!(error, Vp9CodecError::InvalidFrameMarker(0)))
                    }
                    _ => assert!(matches!(
                        error,
                        Vp9CodecError::Wire(WireCodecError::UnexpectedEof { .. })
                    )),
                }
            }
            assert_eq!(reader.remaining(), raw.len());
            assert_eq!(tail.as_ref(), raw);
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(
                (node.status, node.span.start, node.span.end),
                (status, start, end)
            );
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            // The diagnostic extent may be longer than the committed input.
            assert_eq!(report.tree.nodes[0].span.end, end);
            assert_eq!(
                report.tree.nodes[0].span.effective_bits,
                end.to_wire_bits() as u32
            );
        }
    }

    #[test]
    fn test_vp9_frame_header_does_not_drain_payload_or_over_span() {
        use wire_codec::{ByteReader, WireInspect};

        let kf = Vp9FrameHeader {
            profile: Vp9Profile::Profile0,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: VpBitDepth::Bit8,
                        color_space: Vp9ColorSpace::Bt709,
                        color_range: Vp9ColorRange::StudioSwing,
                        subsampling_x: true,
                        subsampling_y: true,
                    },
                    width: NonZeroU32::new(1280).unwrap(),
                    height: NonZeroU32::new(720).unwrap(),
                    render_width: NonZeroU32::new(1280).unwrap(),
                    render_height: NonZeroU32::new(720).unwrap(),
                },
            },
        };
        let tail = vec![0xAB; 1024];
        let raw = kf.encode_prefix_with_tail(&tail).unwrap();
        let header_len = raw.len() - 1024;

        for cut in 0..=header_len {
            let (report, tail) =
                Vp9FrameHeader::inspect_prefix(Bytes::copy_from_slice(&raw[..cut]));
            for split in 0..=cut {
                let mut input = std::collections::VecDeque::with_capacity(cut);
                for &b in raw[..split].iter().rev() {
                    input.push_front(b);
                }
                input.extend(&raw[split..cut]);
                let mut segmented = ByteReader::new(input);
                let plain = Vp9FrameHeader::decode_wire(&mut segmented);
                assert_eq!(plain.as_ref().ok(), report.parsed.as_ref().ok());
                assert_eq!(plain.is_ok(), cut == header_len);
                assert_eq!(segmented.remaining(), tail.len(), "cut {cut} split {split}");
                assert_eq!(
                    tail.as_ref(),
                    if cut == header_len { &[] } else { &raw[..cut] }
                );
            }
        }

        let mut reader = ByteReader::from_slice(&raw);
        let decoded = Vp9FrameHeader::decode_wire(&mut reader).unwrap();
        assert_eq!(decoded, kf);
        assert_eq!(reader.remaining(), 1024);

        let frame = Bytes::from(raw);
        let (report, suffix) = Vp9FrameHeader::inspect_prefix(frame.clone());
        assert_eq!(&suffix[..], tail);
        assert!(report.is_ok());
        let hdr_bits = report.tree.find_by_path("header_bits").unwrap();
        assert_eq!(hdr_bits.span.byte_range(), 0..header_len);
        assert!(hdr_bits.span.byte_range().len() < 16);

        // Sample inspection reads only the header of each compressed frame.
        let packed = pack_superframe(&[frame.clone(), frame.clone()]).unwrap();
        for sample in [frame, packed] {
            let report = Vp9Superframe::inspect_sample(sample.clone());
            assert_eq!(
                report.parsed.unwrap().frames,
                split_superframe(sample).unwrap()
            );
            assert!(report.tree.diagnostics.is_empty());
        }
    }

    #[test]
    fn vp9_superframe_and_codec_string_reports_expose_semantics_sources_and_locations() {
        use wire_codec::{BitHit, BitPos, SyntaxValue, TextInspect};

        let kf = Vp9FrameHeader {
            profile: Vp9Profile::Profile0,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: VpBitDepth::Bit8,
                        color_space: Vp9ColorSpace::Bt709,
                        color_range: Vp9ColorRange::StudioSwing,
                        subsampling_x: true,
                        subsampling_y: true,
                    },
                    width: NonZeroU32::new(1280).unwrap(),
                    height: NonZeroU32::new(720).unwrap(),
                    render_width: NonZeroU32::new(1280).unwrap(),
                    render_height: NonZeroU32::new(720).unwrap(),
                },
            },
        };
        let frame = Bytes::from(kf.encode_prefix_with_tail(&[0xAB, 0xCD]).unwrap());
        let packed = pack_superframe(&[frame.clone(), frame.clone()]).unwrap();
        let report = Vp9Superframe::inspect_sample(packed.clone());
        assert_eq!(report.parsed.unwrap().frames.len(), 2);

        let sf_hdr = report
            .tree
            .find_by_path("superframe_index.superframe_header")
            .unwrap();
        assert_eq!(
            report.tree.node_at_bit(sf_hdr.span.start),
            BitHit::Node(sf_hdr.id)
        );
        let sf_hdr_refs: Vec<_> = sf_hdr.semantics().refs().map(|r| r.citation()).collect();
        assert!(sf_hdr_refs.iter().any(|c| c == "VP9 Annex B.2.2"));
        assert!(sf_hdr_refs.iter().any(|c| c == "VP9 Annex B.3"));

        let fs0 = report
            .tree
            .find_by_path("superframe_index.frame_size[0]")
            .unwrap();
        assert_eq!(fs0.value, SyntaxValue::UInt(frame.len() as u64));
        assert_eq!(fs0.unit(), Some("bytes"));
        assert_eq!(
            report.tree.node_at_bit(fs0.span.start),
            BitHit::Node(fs0.id)
        );
        assert!(
            fs0.semantics()
                .refs()
                .any(|r| r.citation() == "VP9 Annex B.2.1")
        );

        let cs = report
            .tree
            .find_by_path(
                "frames[0].vp9_frame.coded_frame.uncompressed_header.color_config.color_space",
            )
            .unwrap();
        assert_eq!(cs.value, SyntaxValue::UInt(2));
        assert_eq!(report.tree.node_at_bit(cs.span.start), BitHit::Node(cs.id));
        let cs_sem = report.tree.semantics(cs.id).unwrap();
        assert_eq!(cs_sem.value.unwrap().label, "Bt709");
        assert!(cs_sem.refs().any(|r| r.citation() == "VP9 §6.2.2"));
        assert!(cs_sem.refs().any(|r| r.citation() == "VP9 §7.2.2"));

        let codec_str = "vp09.00.40.08.00.01.01.01.00";
        let text_report = Vp09CodecStringParams::inspect_text(codec_str);
        assert!(text_report.parsed.is_ok());

        let depth = text_report.tree.find_by_path("bit_depth").unwrap();
        assert_eq!(depth.value, SyntaxValue::UInt(8));
        assert_eq!(depth.unit(), Some("bits"));
        assert_eq!(depth.span.byte_range(), 11..13);
        assert_eq!(
            text_report.tree.node_at_bit(BitPos::from_byte(11)),
            BitHit::Node(depth.id)
        );
        assert_eq!(depth.value_info().unwrap().label, "8-bit");
        assert!(
            depth
                .semantics()
                .refs()
                .any(|r| r.citation() == "VP-ISOBMFF")
        );

        let primaries = text_report.tree.find_by_path("colour_primaries").unwrap();
        assert_eq!(primaries.value, SyntaxValue::UInt(1));
        assert_eq!(primaries.span.byte_range(), 17..19);
        assert_eq!(
            text_report.tree.node_at_bit(BitPos::from_byte(17)),
            BitHit::Node(primaries.id)
        );
        let primaries_refs: Vec<_> = primaries.semantics().refs().map(|r| r.citation()).collect();
        assert!(primaries_refs.iter().any(|c| c == "ISO/IEC 23001-8 §7.1"));
        assert!(primaries_refs.iter().any(|c| c == "VP-ISOBMFF"));
    }
}
