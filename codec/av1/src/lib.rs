//! Normative Zero-I/O AV1 codec structures built on [`wire_codec`]:
//! - **AV1 Bitstream Specification §5.3**: Open Bitstream Unit framing ([`obu::Av1ObuHeader`], [`obu::Av1ObuType`], [`obu::Av1Obu`], zero-copy [`obu::split_av1_obus`])
//! - **AV1 Bitstream Specification §5.5**: [`seq::Av1SequenceHeader`], [`seq::Av1ColorConfig`], and temporal-unit keyframe inspection ([`seq::inspect_av1_obus`])
//! - **AV1-ISOBMFF v1.3.0 §2.3 & §5**: [`av1c::Av1CodecConfigurationRecord`] (`av1C`) and [`av1c::Av01CodecStringParams`] (`av01.<profile>.<level><tier>.<bitDepth>...`)

pub mod av1c;
#[cfg(feature = "decode")]
pub mod decode;
pub mod errors;
pub mod frame;
pub mod headers;
pub mod metadata;
pub mod obu;
pub mod seq;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use bytes::Bytes;
    use wire_codec::{
        BitHit, BitPos, ByteReader, WireDecode, WireEncode, WireInspect,
        cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
    };

    use crate::{
        av1c::{Av1CodecConfigurationRecord, Av01CodecStringParams},
        errors::Av1CodecError,
        obu::{
            Av1Obu, Av1ObuExtensionHeader, Av1ObuHeader, Av1ObuStream, Av1ObuType, Av1SpatialId,
            Av1TemporalId, encode_av1_obus, split_av1_obus,
        },
        seq::{
            Av1BitDepth, Av1ChromaSamplePosition, Av1ColorConfig, Av1InitialDisplayDelay, Av1Level,
            Av1Profile, Av1SequenceHeader, Av1SequenceState, Av1Tier, inspect_av1_sample,
        },
    };

    #[test]
    fn obu_type_table_matches_every_header_code() {
        use wire_codec::{InspectLabel, InspectValues};

        for code in 0..16u8 {
            let raw = [code << 3];
            let plain = Av1ObuHeader::decode_exact(&raw[..]).unwrap();
            let report = Av1ObuHeader::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), plain);
            let node = report.tree.find_by_path("bits.obu_type").unwrap();
            assert_eq!(node.value, wire_codec::SyntaxValue::UInt(u64::from(code)));
            let entry = Av1ObuType::TABLE.lookup(u64::from(code)).unwrap();
            assert!(std::ptr::eq(plain.obu_type.value_info().unwrap(), entry));
            assert!(std::ptr::eq(node.value_info().unwrap(), entry));
            assert_eq!(plain.obu_type.inspect_label().as_deref(), Some(entry.label));
            assert_eq!(node.meaning.as_deref(), Some(entry.label));
            assert_eq!(
                node.semantics().refs().next().unwrap().citation(),
                "AV1 §6.2.2"
            );
        }
        assert!(Av1ObuType::TABLE.lookup(16).is_none());
        assert!(Av1ObuType::Reserved(1).value_info().is_none());
        assert_eq!(
            Av1ObuType::TABLE.lookup(0).unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
        assert_eq!(Av1ObuType::TABLE.lookup(15).unwrap().label, "OBU_PADDING");
    }

    #[test]
    fn av01_reserved_decimal_retains_its_code_and_original_token() {
        use wire_codec::{BitCoding, NodeStatus, SyntaxValue, TextInspect, ValueStatus};

        let input = " av01.0.13H.10.0.112.03.16.09.0 ";
        let report = Av01CodecStringParams::inspect_text(input);
        let error = input.parse::<Av01CodecStringParams>().unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        let node = report.tree.find_by_path("color_primaries").unwrap();
        assert_eq!(node.coding, BitCoding::Text);
        assert_eq!(node.span.byte_range(), 21..23);
        assert_eq!(&input[node.span.byte_range()], "03");
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.value, SyntaxValue::UInt(3));
        assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);
        let diagnostic = &report.tree.diagnostics[0];
        assert_eq!(diagnostic.node_id, node.id);
        assert_eq!(diagnostic.span, node.span);
        assert_eq!(diagnostic.message, error.to_string());
    }

    #[test]
    fn profile_and_level_keep_reserved_codes_distinct_from_incomplete_reads() {
        use wire_codec::{InspectValues, NodeStatus, SyntaxValue, ValueStatus};

        for code in 0..8u8 {
            let sampling = match code {
                1 => 0x00, // High, 4:4:4
                2 => 0x08, // Professional, 4:2:2
                _ => 0x0c, // Main, 4:2:0
            };
            let bytes = [0x81, code << 5, sampling, 0];
            let report = Av1CodecConfigurationRecord::inspect_slice(&bytes);
            let plain = Av1CodecConfigurationRecord::decode_exact(&bytes[..]);
            assert_eq!(plain.is_ok(), code < 3);
            assert_eq!(report.parsed.is_ok(), plain.is_ok());
            let profile = report
                .tree
                .find_by_path("profile_and_level.seq_profile")
                .unwrap();
            assert_eq!(profile.value, SyntaxValue::UInt(u64::from(code)));
            let row = profile.value_info().unwrap();
            if code < 3 {
                assert_eq!(
                    row.label,
                    ["Main", "High", "Professional"][usize::from(code)]
                );
                assert_eq!(row.status, ValueStatus::Assigned);
            } else {
                assert_eq!(profile.status, NodeStatus::Invalid);
                assert_eq!(row.status, ValueStatus::Reserved);
            }
        }
        assert!(Av1Profile::TABLE.lookup(8).is_none());

        for (index, label, status) in [
            (19, "6.3", ValueStatus::Assigned),
            (23, "7.3", ValueStatus::Unassigned),
            (24, "Reserved", ValueStatus::Reserved),
            (30, "Reserved", ValueStatus::Reserved),
            (31, "Max", ValueStatus::Assigned),
        ] {
            let report = Av1CodecConfigurationRecord::inspect_slice(&[0x81, index, 0x0c, 0]);
            let level = report
                .tree
                .find_by_path("profile_and_level.seq_level_idx_0")
                .unwrap();
            let row = level.value_info().unwrap();
            assert_eq!((row.label, row.status), (label, status));
            let level = report.parsed.unwrap().seq_level_idx_0;
            assert_eq!(level.get(), index);
            assert_eq!(
                level.label().as_deref(),
                (status != ValueStatus::Reserved).then_some(label)
            );
        }
        assert!(Av1Level::TABLE.lookup(32).is_none());

        // Reduced still header with only three bits left for the five-bit level.
        let short = Av1SequenceHeader::inspect_payload(&[0x18]);
        assert!(short.parsed.is_err());
        let level = short.tree.find_by_path("seq_level_idx_0").unwrap();
        assert_eq!(level.status, NodeStatus::Truncated);
        assert!(level.value_info().is_none());
    }

    #[test]
    fn av1c_delay_selects_either_a_numeric_field_or_padding() {
        use wire_codec::{SyntaxValue, ValueDomain};

        for (last, present) in [(0, false), (0x10, true), (0x1f, true)] {
            let report = Av1CodecConfigurationRecord::inspect_slice(&[0x81, 0, 0x0c, last]);
            assert_eq!(
                report
                    .parsed
                    .unwrap()
                    .initial_presentation_delay_minus_one
                    .is_some(),
                present
            );
            let delay = report
                .tree
                .find_by_path("delay_flags.initial_presentation_delay_minus_one");
            let reserved = report.tree.find_by_path("delay_flags.reserved_4bits");
            assert_eq!(delay.is_some(), present);
            assert_eq!(reserved.is_some(), !present);
            let field = delay.or(reserved).unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(u64::from(last & 15)));
            assert_eq!(
                field.desc.semantics.domain,
                Some(if present {
                    ValueDomain::Numeric
                } else {
                    ValueDomain::Reserved
                })
            );
            assert!(field.value_info().is_none());
        }
    }

    #[test]
    fn av01_omitted_tail_is_bt709_without_inventing_fields() {
        use wire_codec::{SyntaxValue, TextInspect};

        let short = "0.08M.08";
        let report = Av01CodecStringParams::inspect_text(short);
        let params = report.parsed.unwrap();
        assert_eq!(params, short.parse().unwrap());
        assert_eq!(params, "0.08M.08.0.110.01.01.01.0".parse().unwrap());
        assert_eq!(params.to_string(), short);
        assert_eq!(
            params,
            Av01CodecStringParams::try_from(&Av1CodecConfigurationRecord::default()).unwrap()
        );
        let explicit = "0.08M.08.0.110.02.02.02.0";
        let full = Av01CodecStringParams::inspect_text(explicit);
        let unspecified = full.parsed.unwrap();
        assert_eq!(unspecified, explicit.parse().unwrap());
        assert_eq!(unspecified.to_string(), explicit);
        for (name, range, code) in [
            ("mono_chrome", 9..10, 0),
            ("subsampling_x", 11..12, 1),
            ("subsampling_y", 12..13, 1),
            ("chroma_sample_position", 13..14, 0),
            ("color_primaries", 15..17, 2),
            ("transfer_characteristics", 18..20, 2),
            ("matrix_coefficients", 21..23, 2),
            ("full_range", 24..25, 0),
        ] {
            assert!(report.tree.find_by_path(name).is_none());
            let node = full.tree.find_by_path(name).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.value, SyntaxValue::UInt(code));
            assert_eq!(
                full.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
    }

    fn av1c_with_color(color: Av1ColorConfig) -> Av1CodecConfigurationRecord {
        let mut seq = Av1SequenceHeader::parse_payload(&[0x18, 0, 0, 0x11]).unwrap();
        seq.seq_level_idx_0 = Av1Level::LEVEL_4_0;
        seq.color_config = color;
        let record = Av1CodecConfigurationRecord::try_from(&seq).unwrap();
        let parsed = record.parse_sequence_header().unwrap().unwrap();
        assert_eq!(parsed.color_config, color);
        record
    }

    #[test]
    fn av01_sequence_color_defaults_apply_only_to_the_codec_string() {
        for (present, range, suffix) in [
            (false, false, "0.08M.08"),
            (false, true, "0.08M.08.0.110.01.01.01.1"),
            (true, false, "0.08M.08.0.110.02.02.02.0"),
        ] {
            let color = Av1ColorConfig {
                color_description_present: present,
                color_range: range,
                ..Default::default()
            };
            assert_eq!(color.color_primaries.as_u8(), 2);
            assert_eq!(color.transfer_characteristics.as_u8(), 2);
            assert_eq!(color.matrix_coefficients.as_u8(), 2);
            assert_eq!(
                av1c_with_color(color).rfc6381_codec_suffix().unwrap(),
                suffix
            );
        }
    }

    #[test]
    fn av01_nclx_overrides_sequence_before_checking_decimal_width() {
        let record = av1c_with_color(Av1ColorConfig {
            color_description_present: true,
            color_primaries: CicpColorPrimaries::try_from_u8(100).unwrap(),
            ..Default::default()
        });
        assert!(matches!(
            record.rfc6381_codec_suffix(),
            Err(Av1CodecError::InvalidCodecParameter {
                field: "colorPrimaries"
            })
        ));
        let report = Av1CodecConfigurationRecord::inspect_bytes(record.encode_to_bytes().unwrap());
        assert_eq!(report.parsed.unwrap(), record);
        assert_eq!(
            report.tree.find_by_path("rfc6381_codec").unwrap().value,
            wire_codec::SyntaxValue::Incomplete
        );
        let params = Av01CodecStringParams::from_record_with_color(
            &record,
            CicpColorPrimaries::Bt2020,
            CicpTransferCharacteristics::Pq,
            CicpMatrixCoefficients::Bt2020Ncl,
            true,
        )
        .unwrap();
        assert_eq!(params.to_string(), "0.08M.08.0.110.09.16.09.1");
    }

    #[test]
    fn av01_profile_checks_use_implicit_and_explicit_sampling() {
        use wire_codec::TextInspect;

        for (input, explicit) in [
            ("1.08M.08", false),
            ("0.08M.12", false),
            ("0.08M.08.0.000.01.01.01.0", true),
        ] {
            let report = Av01CodecStringParams::inspect_text(input);
            let plain = input.parse::<Av01CodecStringParams>().unwrap_err();
            let traced = report.parsed.unwrap_err();
            assert!(matches!(plain, Av1CodecError::InvalidCodecParameter { .. }));
            assert!(matches!(
                traced,
                Av1CodecError::InvalidCodecParameter { .. }
            ));
            assert_eq!(plain.to_string(), traced.to_string());
            assert!(report.tree.find_by_path("chroma").is_none());
            assert_eq!(report.tree.find_by_path("mono_chrome").is_some(), explicit);
            assert_eq!(
                report.tree.find_by_path("subsampling_x").is_some(),
                explicit
            );
        }
    }

    #[test]
    fn av01_field_widths_and_required_tail_follow_the_signaled_form() {
        use wire_codec::{NodeStatus, TextInspect};
        use yams_diagnostics::Diagnostic;

        for input in ["1.08M.08.0.000.01.01.01.0", "2.08M.10.0.100.01.01.01.0"] {
            let parsed = input.parse::<Av01CodecStringParams>().unwrap();
            assert_eq!(
                Av01CodecStringParams::inspect_text(input).parsed.unwrap(),
                parsed
            );
            assert_eq!(parsed.to_string(), input);
        }
        for (input, name, range) in [
            ("av01.0.08M.12", "bit_depth", 11..13),
            ("av01.1.08M.08.1.110.01.01.01.0", "mono_chrome", 14..15),
            ("av01.0.08M.08.0.000.01.01.01.0", "subsampling_x", 16..17),
            ("av01.0.08M.08.0.100.01.01.01.0", "subsampling_y", 17..18),
            ("av01.2.08M.12.0.010.01.01.01.0", "subsampling_y", 17..18),
            (
                "av01.0.08M.08.1.111.01.01.01.0",
                "chroma_sample_position",
                18..19,
            ),
            ("0.08M.08.0", "chroma", 10..10),
            ("0.08M.08.0.110", "color_primaries", 14..14),
            ("0.08M.08.0.110.01", "transfer_characteristics", 17..17),
            ("0.08M.08.0.110.01.01", "matrix_coefficients", 20..20),
            ("0.08M.08.0.110.01.01.01", "full_range", 23..23),
            ("00.08M.08", "profile", 0..2),
            ("0.08M.8", "bit_depth", 6..7),
            ("0.08M.008", "bit_depth", 6..9),
            ("0.08M.08.0.110.1.01.01.0", "color_primaries", 15..16),
            (
                "0.08M.08.0.110.01.1.01.0",
                "transfer_characteristics",
                18..19,
            ),
            ("0.08M.08.0.110.01.01.1.0", "matrix_coefficients", 21..22),
            ("0.08M.08.0.110.01.01.001.0", "matrix_coefficients", 21..24),
            (
                "1.08M.08.0.001.01.01.01.0",
                "chroma_sample_position",
                13..14,
            ),
            (
                "2.08M.10.0.102.01.01.01.0",
                "chroma_sample_position",
                13..14,
            ),
        ] {
            let report = Av01CodecStringParams::inspect_text(input);
            let plain = input.parse::<Av01CodecStringParams>().unwrap_err();
            let traced = report.parsed.unwrap_err();
            assert_eq!(plain.to_string(), traced.to_string());
            assert_eq!(
                plain.diagnostic().unwrap().code(),
                traced.diagnostic().unwrap().code()
            );
            for error in [plain, traced] {
                match error {
                    Av1CodecError::InvalidCodecString(e) => assert_eq!(
                        (e.field, e.byte_offset, e.bytes),
                        (name, Some(range.start), range.len())
                    ),
                    Av1CodecError::InvalidCodecParameter { field } => assert_eq!(field, name),
                    other => panic!("{input}: {other}"),
                }
            }
            let node = report.tree.find_by_path(name).unwrap();
            assert_eq!(node.span.byte_range(), range, "{input}");
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert_eq!(report.tree.diagnostics[0].span, node.span);
        }
    }

    #[test]
    fn av01_tier_accepts_only_the_registered_uppercase_letters() {
        use wire_codec::{NodeStatus, SyntaxValue, TextInspect, ValueKey};
        use yams_diagnostics::Diagnostic;

        for (input, offset, expected) in [
            (" av01.0.08M.08 ", 10, Some(Av1Tier::Main)),
            ("0.13H.10", 4, Some(Av1Tier::High)),
            (" av01.0.08m.08 ", 10, None),
            ("0.13h.10", 4, None),
            ("av01.0.05h.08", 9, None),
            ("av01.0.08X.08", 9, None),
        ] {
            let plain = input.parse::<Av01CodecStringParams>();
            let report = Av01CodecStringParams::inspect_text(input);
            let node = report.tree.find_by_path("tier").unwrap();
            let token = &input[offset..offset + 1];
            assert_eq!(node.span.byte_range(), offset..offset + 1);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert!(matches!(&node.value, SyntaxValue::Text(s) if s == token));
            if let Some(tier) = expected {
                let parsed = plain.unwrap();
                assert_eq!(report.parsed.unwrap(), parsed);
                assert_eq!(parsed.tier, tier);
                assert_eq!(node.status, NodeStatus::Ok);
                assert_eq!(node.value_info().unwrap().key, ValueKey::Text(token));
                assert!(report.tree.diagnostics.is_empty());
            } else {
                for err in [plain.unwrap_err(), report.parsed.unwrap_err()] {
                    assert_eq!(err.diagnostic().unwrap().code(), "wire.invalid_text");
                    let Av1CodecError::InvalidCodecString(field) = err else {
                        panic!("expected an invalid tier token");
                    };
                    assert_eq!(
                        (field.field, field.byte_offset, field.bytes),
                        ("tier", Some(offset), 1)
                    );
                }
                assert_eq!(node.status, NodeStatus::Invalid);
                assert!(node.value_info().is_none());
                assert!(report.tree.find_by_path("bit_depth").is_none());
                assert_eq!(report.tree.diagnostics.len(), 1);
                assert_eq!(report.tree.diagnostics[0].node_id, node.id);
                assert_eq!(report.tree.diagnostics[0].span, node.span);
            }
        }
    }

    #[test]
    fn av01_fields_have_source_offsets_without_echoing_the_codec_string() {
        use wire_codec::{NodeStatus, SyntaxValue, TextInspect};
        use yams_diagnostics::{Diagnostic, find_source};
        let valid = " av01.0.13H.10.0.112.09.16.09.0 ";
        let report = Av01CodecStringParams::inspect_text(valid);
        assert_eq!(report.parsed.unwrap(), valid.parse().unwrap());
        let mut end = 0;
        for node in &report.tree.nodes[1..] {
            let range = node.span.byte_range();
            assert_eq!(range.start, end);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            end = range.end;
        }
        assert_eq!(end, valid.len());
        assert!(report.tree.find_by_path("level_tier").is_none());
        assert!(report.tree.find_by_path("chroma").is_none());
        for (name, range, value) in [
            ("level", 8..10, 13),
            ("chroma_sample_position", 19..20, 2),
            ("color_primaries", 21..23, 9),
            ("matrix_coefficients", 27..29, 9),
        ] {
            let node = report.tree.find_by_path(name).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.value, SyntaxValue::UInt(value));
        }
        for (input, field, range, code) in [
            ("av01.0.05H.08", "tier", 9..10, "av1.high_tier"),
            (
                "av01.0.\u{2603}.08",
                "level_tier",
                7..10,
                "wire.invalid_text",
            ),
            ("0.08M.08.0.\u{2603}", "chroma", 11..14, "wire.invalid_text"),
            (
                "0.08M.08.0.1x2",
                "subsampling_y",
                12..13,
                "wire.invalid_text",
            ),
            (
                "0.08M.08.0.114",
                "chroma_sample_position",
                13..14,
                "av1.sequence_header",
            ),
            (
                "0.08M.08.0.110.PRIVATE",
                "color_primaries",
                15..22,
                "wire.invalid_integer",
            ),
            (
                "0.08M.08.0.110.01.01.01.2",
                "full_range",
                24..25,
                "wire.invalid_text",
            ),
            (
                "0.08M.08.0.110.01.01.01.0.0",
                "extra",
                26..27,
                "wire.invalid_text",
            ),
        ] {
            let report = Av01CodecStringParams::inspect_text(input);
            for err in [
                input.parse::<Av01CodecStringParams>().unwrap_err(),
                report.parsed.unwrap_err(),
            ] {
                let reason = err.diagnostic().unwrap();
                assert_eq!(reason.code(), code);
                if code == "wire.invalid_integer" {
                    assert!(find_source::<std::num::ParseIntError>(&err).is_some());
                    assert!(reason.origin().unwrap().file().ends_with("av1c.rs"));
                }
                assert!(!format!("{err:?} {err} {reason:?}").contains("PRIVATE"));
            }
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            if matches!(field, "level_tier" | "chroma") {
                assert_eq!(
                    node.desc.semantics.domain,
                    Some(wire_codec::ValueDomain::Text)
                );
                assert!(node.value_info().is_none());
            }
            if field == "tier" {
                // The complete letter has a meaning even at an ineligible level.
                assert_eq!(
                    node.value_info().unwrap().key,
                    wire_codec::ValueKey::Text("H")
                );
            }
        }
    }

    #[test]
    fn test_av1_obu_framing_extension_and_forbidden_bit_validation() {
        assert!(matches!(
            Av1ObuHeader::decode_exact(&[0x80][..]),
            Err(Av1CodecError::NonZeroObuForbiddenBit)
        ));
        assert!(Av1ObuExtensionHeader::try_from_ids(8, 0).is_err());
        assert!(Av1ObuExtensionHeader::try_from_ids(0, 4).is_err());

        let td = Av1Obu::new(Av1ObuType::TemporalDelimiter, Bytes::new());
        let mut frame_hdr = Av1ObuHeader::new(Av1ObuType::Frame);
        frame_hdr.extension = Some(Av1ObuExtensionHeader::try_from_ids(2, 1).unwrap());
        // Payload starting with 0x00 => show_existing_frame=0, frame_type=00 (KEY_FRAME)
        let frame_obu = Av1Obu::with_header(frame_hdr, Bytes::from_static(&[0x00, 0xAA, 0xBB]));

        let stream = encode_av1_obus(&[td.clone(), frame_obu.clone()]);
        let parsed = split_av1_obus(stream).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], td);
        assert_eq!(parsed[1], frame_obu);
        assert_eq!(
            parsed[1].header.extension,
            Some(Av1ObuExtensionHeader::new(
                Av1TemporalId::try_new(2).unwrap(),
                Av1SpatialId::try_new(1).unwrap()
            ))
        );
    }

    #[test]
    fn av1c_publishes_depth_only_after_both_flags_are_valid() {
        for (profile, flags, depth) in [(0, 0x0c, 8), (0, 0x4c, 10), (0x40, 0x6c, 12)] {
            let raw = [0x81, profile, flags, 0];
            let report = Av1CodecConfigurationRecord::inspect_slice(&raw);
            let record = report.parsed.unwrap();
            assert_eq!(
                record,
                Av1CodecConfigurationRecord::decode_exact(&raw[..]).unwrap()
            );
            assert_eq!(record.bit_depth.as_u8(), depth);
            let node = report.tree.find_by_path("color_flags.bit_depth").unwrap();
            assert_eq!(
                node.value_info().unwrap().key,
                wire_codec::ValueKey::Exact(depth.into())
            );
        }
        for raw in [&[0x81, 0][..], &[0x81, 0, 0x2c, 0]] {
            let report = Av1CodecConfigurationRecord::inspect_slice(raw);
            assert!(report.parsed.is_err());
            assert!(report.tree.find_by_path("color_flags.bit_depth").is_none());
        }
    }

    #[test]
    fn monochrome_has_no_chroma_sample_position() {
        use wire_codec::NodeStatus;

        let mono = "av01.0.08M.08.1.110.01.01.01.0"
            .parse::<Av01CodecStringParams>()
            .unwrap();
        let mut record = Av1CodecConfigurationRecord::from(mono);
        let mut bytes = [0x81, 0x08, 0x1c, 0x00];
        assert_eq!(record.encode_to_bytes().unwrap().as_ref(), bytes);
        assert_eq!(
            Av1CodecConfigurationRecord::decode_exact(&bytes[..]).unwrap(),
            record
        );
        assert_eq!(Av01CodecStringParams::try_from(&record).unwrap(), mono);

        bytes[2] |= 1;
        record.chroma_sample_position = Av1ChromaSamplePosition::Vertical;
        assert!(!record.has_valid_sampling());
        assert!(record.encode_to_bytes().is_err());
        assert!(record.parse_sequence_header().is_err());
        assert!(Av01CodecStringParams::try_from(&record).is_err());
        let plain = Av1CodecConfigurationRecord::decode_exact(&bytes[..]).unwrap_err();
        let report = Av1CodecConfigurationRecord::inspect_slice(&bytes);
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        let node = report
            .tree
            .find_by_path("color_flags.chroma_sample_position")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start, BitPos::new(2, 6));
        assert_eq!(node.span.end, BitPos::from_byte(3));
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);

        let mut seq = Av1SequenceHeader::parse_payload(&[0x18, 0, 0, 0x11]).unwrap();
        assert!(seq.color_config.mono_chrome);
        seq.color_config.chroma_sample_position = Av1ChromaSamplePosition::Vertical;
        assert!(Av1CodecConfigurationRecord::try_from(&seq).is_err());
    }

    #[test]
    fn av1c_sampling_matches_the_sequence_profile_without_config_obus() {
        use Av1BitDepth::*;
        use Av1Profile::*;
        for profile in [Main, High, Professional] {
            for depth in [Bit8, Bit10, Bit12] {
                for flags in 0u8..8 {
                    let record = Av1CodecConfigurationRecord {
                        seq_profile: profile,
                        bit_depth: depth,
                        mono_chrome: flags & 4 != 0,
                        chroma_subsampling_x: flags & 2 != 0,
                        chroma_subsampling_y: flags & 1 != 0,
                        ..Default::default()
                    };
                    // Bits are mono_chrome, subsampling_x, subsampling_y.
                    let allowed = matches!(
                        (profile, depth, flags),
                        (Main, Bit8 | Bit10, 0b111 | 0b011)
                            | (High, Bit8 | Bit10, 0b000)
                            | (Professional, _, 0b111 | 0b010)
                            | (Professional, Bit12, 0b011 | 0b000)
                    );
                    for position in 0..=3 {
                        let record = Av1CodecConfigurationRecord {
                            chroma_sample_position: Av1ChromaSamplePosition::from_2bits(position),
                            ..record.clone()
                        };
                        let valid = allowed && (flags == 0b011 || position == 0);
                        let raw = [
                            0x81,
                            profile.as_u8() << 5 | 8,
                            match depth {
                                Bit8 => 0,
                                Bit10 => 0x40,
                                Bit12 => 0x60,
                            } | (flags << 2)
                                | position,
                            0,
                        ];
                        let token = format!(
                            "av01.{}.08M.{:02}.{}.{:02b}{}.01.01.01.0",
                            profile.as_u8(),
                            depth.as_u8(),
                            flags >> 2,
                            flags & 3,
                            position,
                        );
                        let binary = Av1CodecConfigurationRecord::decode_exact(&raw[..]);
                        let text = token.parse::<Av01CodecStringParams>();
                        assert_eq!(record.has_valid_sampling(), valid, "{token}");
                        assert_eq!(record.encode_to_bytes().is_ok(), valid, "{token}");
                        assert_eq!(binary.is_ok(), valid, "{token}");
                        assert_eq!(text.is_ok(), valid, "{token}");
                        if valid {
                            assert_eq!(binary.unwrap(), record);
                            assert_eq!(Av1CodecConfigurationRecord::from(text.unwrap()), record);
                        } else {
                            assert_eq!(
                                binary.unwrap_err().to_string(),
                                text.unwrap_err().to_string()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn av1c_mounts_obus_under_the_raw_field_and_offsets_failed_obus_once() {
        // Temporal delimiter, then padding with a non-minimal two-byte size.
        let obus = Bytes::from_static(&[0x12, 0, 0x7a, 0x81, 0, 0xab]);
        let record = Av1CodecConfigurationRecord {
            config_obus: obus.clone(),
            ..Default::default()
        };
        let standalone = Av1ObuStream::inspect_bytes(obus);
        assert!(standalone.is_ok());
        let report = Av1CodecConfigurationRecord::inspect_bytes(record.encode_to_bytes().unwrap());
        assert_eq!(report.parsed.unwrap(), record);
        let tree = report.tree;
        let parent = tree.find_by_path("config_obus").unwrap();
        assert!(!parent.is_opaque());
        let stream = tree.find_by_path("config_obus.av1_obu_stream").unwrap();
        assert_eq!(stream.parent, Some(parent.id));
        assert_eq!(stream.span, parent.span);
        for path in ["obu[0]", "obu[1].obu_size", "obu[1].payload"] {
            let nested = tree.find_by_path(path).unwrap();
            assert_eq!(
                nested.span,
                standalone
                    .tree
                    .find_by_path(path)
                    .unwrap()
                    .span
                    .shifted_bytes(4)
            );
        }
        let payload = tree.find_by_path("obu[1].payload").unwrap();
        assert_eq!(payload.span.byte_range(), 9..10);
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(9)),
            BitHit::Node(payload.id)
        );

        // A malformed final OBU is inspectable while ordinary av1C decoding
        // continues to return the opaque configOBUs without validating them.
        let truncated = Av1CodecConfigurationRecord {
            config_obus: Bytes::from_static(&[0x12, 0, 0x7a, 3, 0xab]),
            ..Default::default()
        };
        let raw = truncated.encode_to_bytes().unwrap();
        assert_eq!(
            Av1CodecConfigurationRecord::decode_exact(raw.clone()).unwrap(),
            truncated
        );
        let child = Av1ObuStream::inspect_bytes(truncated.config_obus.clone());
        let opaque = Av1CodecConfigurationRecord::inspect_bytes(raw.clone());
        assert_eq!(opaque.parsed.unwrap(), truncated);
        assert!(!opaque.tree.diagnostics.is_empty());
        let bad = Av1CodecConfigurationRecord::inspect_checked(raw.clone());
        for err in [
            bad.parsed.unwrap_err(),
            Av1CodecConfigurationRecord::decode_checked(raw).unwrap_err(),
            child.parsed.unwrap_err(),
            truncated.parse_sequence_header().unwrap_err(),
            truncated.rfc6381_codec_suffix().unwrap_err(),
            inspect_av1_sample(truncated.config_obus.clone()).unwrap_err(),
        ] {
            assert!(matches!(err, Av1CodecError::StreamObu(_)));
            assert!(matches!(
                yams_diagnostics::typed_causes::<Av1CodecError>(&err).last(),
                Some(Av1CodecError::TruncatedObu {
                    declared_len: 3,
                    remaining: 1,
                    ..
                })
            ));
            let report = yams_diagnostics::DiagnosticReport::capture(&err);
            assert_eq!(report.code(), "av1.truncated_obu");
            assert_eq!(report.frames()[0].operation(), "av1.decode_obu");
            assert!(report.to_string().contains("index=1 offset=2"));
        }
        assert_eq!(
            bad.tree.find_by_path("rfc6381_codec").unwrap().value,
            wire_codec::SyntaxValue::Incomplete
        );
        let tail = bad
            .tree
            .find_by_path("config_obus.av1_obu_stream.unparsed")
            .unwrap();
        assert_eq!(tail.span.byte_range(), 8..9);
        assert!(tail.is_opaque());
        assert_eq!(
            bad.tree.diagnostics[0].span,
            child.tree.diagnostics[0].span.shifted_bytes(4)
        );
    }

    #[test]
    fn av1_retains_codes_beyond_the_matrix_table_in_obu_and_codec_string() {
        use wire_codec::TextInspect;

        let raw = [0x02, 0, 0, 5, 0x5d, 0xff, 0xe3, 0xc6, 0xaf, 0x98, 4];
        let mut sequence = Av1SequenceHeader::parse_payload(&raw).unwrap();
        sequence.color_config.color_description_present = true;
        for code in [15, 16, 17, 18] {
            let token = format!("av01.0.04M.10.0.112.09.16.{code}.0");
            let declaration = token.parse::<Av01CodecStringParams>().unwrap();
            let report = Av01CodecStringParams::inspect_text(&token);
            assert_eq!(report.parsed.unwrap(), declaration);
            let node = report.tree.find_by_path("matrix_coefficients").unwrap();
            assert_eq!(node.span.byte_range(), 26..28);
            assert_eq!(
                node.value_info().unwrap().status,
                wire_codec::ValueStatus::Reserved
            );
            assert!(
                node.semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::H273_V1)
            );
            let matrix = declaration.matrix_coefficients;
            assert!(matches!(matrix, CicpMatrixCoefficients::FutureReserved(v) if v.get() == code));
            assert_eq!(declaration.to_string(), &token[5..]);
            sequence.color_config.matrix_coefficients = matrix;
            let obu = sequence.to_obu().unwrap();
            let read = Av1SequenceHeader::from_obu(&obu).unwrap();
            assert_eq!(read.color_config.matrix_coefficients, matrix);
            assert_eq!(read.to_obu().unwrap(), obu);
        }
    }

    #[test]
    fn sequence_and_checked_config_match_at_every_cut_and_split() {
        use std::collections::VecDeque;
        use yams_diagnostics::Diagnostic;

        let raw = [0x02, 0, 0, 5, 0x5d, 0xff, 0xe3, 0xc6, 0xaf, 0x98, 4];
        let sequence = Av1SequenceHeader::parse_payload(&raw).unwrap();
        let config = Av1CodecConfigurationRecord::from_parsed_sequence_header(&sequence)
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        assert_eq!(&config[4..6], &[0x0a, 11]);
        assert_eq!(&config[6..], &raw);
        for cut in 0..=raw.len() {
            let (traced, rest) =
                Av1SequenceHeader::inspect_prefix(Bytes::copy_from_slice(&raw[..cut]));
            assert_eq!(traced.parsed.is_ok(), cut == raw.len());
            assert!(rest.is_empty());
            if cut == raw.len() {
                let trailing = traced.tree.find_by_path("trailing_one_bit").unwrap();
                assert_eq!(trailing.span.start, BitPos::new(10, 5));
                assert_eq!(
                    traced.tree.node_at_bit(trailing.span.start),
                    BitHit::Node(trailing.id)
                );
            } else {
                assert!(!traced.tree.diagnostics.is_empty());
            }
            for split in 0..=cut {
                let mut input = VecDeque::with_capacity(cut);
                for &b in raw[..split].iter().rev() {
                    input.push_front(b);
                }
                input.extend(&raw[split..cut]);
                let mut plain = ByteReader::new(input);
                let result = Av1SequenceHeader::decode_wire(&mut plain);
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
        for cut in 0..=config.len() {
            let raw = config.slice(..cut);
            let checked = Av1CodecConfigurationRecord::inspect_checked(raw.clone());
            let plain = Av1CodecConfigurationRecord::decode_checked(raw.clone());
            // The four-byte configuration with no embedded sequence is legal.
            assert_eq!(plain.is_ok(), cut == 4 || cut == config.len(), "cut {cut}");
            assert_eq!(plain.as_ref().ok(), checked.parsed.as_ref().ok());
            if let Err(err) = plain {
                assert_eq!(
                    err.diagnostic().unwrap().code(),
                    checked.parsed.unwrap_err().diagnostic().unwrap().code()
                );
                assert!(!checked.tree.diagnostics.is_empty(), "cut {cut}");
            }
            for split in 0..=cut {
                let mut input = VecDeque::with_capacity(cut);
                for &b in raw[..split].iter().rev() {
                    input.push_front(b);
                }
                input.extend(&raw[split..]);
                let value = Av1CodecConfigurationRecord::decode_exact(input);
                assert_eq!(value.is_ok(), cut >= 4);
                if let Ok(record) = value {
                    assert_eq!(record.config_obus, raw.slice(4..));
                    assert_eq!(
                        record.parse_sequence_header().is_ok(),
                        cut == 4 || cut == config.len()
                    );
                }
            }
        }
    }

    #[test]
    fn sequence_tools_trailing_bits_and_configuration_identity() {
        let parse = |last| Av1SequenceHeader::parse_payload(&[0x18, 0, 0, last]);
        let baseline = parse(0x11).unwrap();
        for last in [0x91, 0x51, 0x31] {
            let seq = parse(last).unwrap();
            assert_ne!(baseline, seq);
            assert_eq!(seq.to_obu().unwrap().payload.as_ref(), &[0x18, 0, 0, last]);
        }
        for last in [0x10, 0x90] {
            assert!(parse(last).is_err());
            let report = Av1SequenceHeader::inspect_payload(&[0x18, 0, 0, last]);
            assert!(report.parsed.is_err());
            let node = report.tree.find_by_path("trailing_one_bit").unwrap();
            assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
            assert_eq!(node.span.start, BitPos::new(3, 7));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        let mismatch = Av1CodecConfigurationRecord::decode_exact(
            &[0x81, 0, 0x0c, 0, 0x0a, 4, 0x18, 0, 0, 0x11][..],
        )
        .unwrap();
        assert!(!mismatch.mono_chrome);
        assert!(baseline.color_config.mono_chrome);
        assert!(mismatch.parse_sequence_header().is_err());
    }

    #[test]
    fn only_the_first_displayed_key_at_the_start_is_a_random_access_point() {
        let key = [0x32, 1, 0x10];
        let hidden = [0x32, 1, 0x08];
        let inter = [0x32, 1, 0x30];
        let existing = [0x1a, 1, 0xf8];
        for (first, rest, expected) in [
            (key, inter, true),
            (hidden, inter, false),
            (inter, key, false),
            (existing, key, false),
        ] {
            let data = Bytes::from([first, rest].concat());
            assert_eq!(
                inspect_av1_sample(data.clone()).unwrap().is_keyframe,
                expected
            );
            assert_eq!(
                Av1ObuStream::inspect_bytes(data)
                    .parsed
                    .unwrap()
                    .info
                    .is_keyframe,
                expected
            );
        }
    }

    #[test]
    fn missing_and_broken_sequence_headers_are_distinct() {
        use yams_diagnostics::{Diagnostic, typed_causes};
        for config_obus in [Bytes::new(), Bytes::from_static(&[0x7a, 1, 0])] {
            let record = Av1CodecConfigurationRecord {
                config_obus,
                ..Default::default()
            };
            assert_eq!(record.parse_sequence_header().unwrap(), None);
            assert!(record.rfc6381_codec_suffix().is_ok());
        }
        for bytes in [
            Bytes::from_static(&[0x0a, 1, 0xe0]),
            Bytes::from_static(&[0x0a, 0]),
        ] {
            let parsed = inspect_av1_sample(bytes.clone()).unwrap_err();
            let report = Av1ObuStream::inspect_bytes(bytes.clone());
            let traced = report.parsed.unwrap_err();
            assert_eq!(
                parsed.diagnostic().unwrap().code(),
                traced.diagnostic().unwrap().code()
            );
            for error in [parsed, traced] {
                let cause = typed_causes::<Av1CodecError>(&error).last().unwrap();
                if bytes.len() == 3 {
                    assert!(matches!(cause, Av1CodecError::InvalidProfile(7)));
                } else {
                    assert!(matches!(cause, Av1CodecError::Wire(_)));
                }
            }
            assert!(!report.tree.diagnostics.is_empty());
        }
    }

    #[test]
    fn obu_inspection_stops_at_the_unit_limit() {
        for count in [16_384, 16_385] {
            let bytes = Bytes::from([0x12, 0].repeat(count));
            let split = split_av1_obus(bytes.clone());
            let mut cursor = ByteReader::from_bytes(bytes);
            let result = Av1ObuStream::decode_wire(&mut cursor);
            if count == 16_384 {
                assert!(result.is_ok());
                assert_eq!(split.unwrap().len(), count);
            } else {
                assert!(matches!(
                    split,
                    Err(Av1CodecError::ObuLimit { max: 16_384 })
                ));
                assert!(matches!(
                    result,
                    Err(Av1CodecError::ObuLimit { max: 16_384 })
                ));
            }
            assert!(cursor.is_empty());
        }
    }

    #[test]
    fn av1_keyframe_detection_follows_sequence_changes_across_packets() {
        let mut state = Av1SequenceState::default();
        let frame = Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x20]));
        let header = Av1Obu::new(Av1ObuType::FrameHeader, Bytes::from_static(&[0x80]));
        assert!(!state.observe(&frame).unwrap());
        assert!(!state.observe(&header).unwrap());
        let reduced = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: true,
            reduced_still_picture_header: true,
            seq_level_idx_0: Av1Level::LEVEL_4_0,
            seq_tier_0: Av1Tier::Main,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(640).unwrap(),
            max_frame_height: NonZeroU32::new(360).unwrap(),
            color_config: Av1ColorConfig::default(),
            film_grain_params_present: false,
            tools: Default::default(),
        }
        .to_obu()
        .unwrap();
        assert!(!state.observe(&reduced).unwrap());
        assert!(
            !state
                .observe(&Av1Obu::new(Av1ObuType::TemporalDelimiter, Bytes::new()))
                .unwrap()
        );
        assert!(state.observe(&frame).unwrap());
        assert!(state.observe(&header).unwrap());
        assert!(
            !state
                .observe(&Av1Obu::new(Av1ObuType::Frame, Bytes::new()))
                .unwrap()
        );
        let damaged = Av1Obu::new(Av1ObuType::SequenceHeader, Bytes::new());
        assert!(state.observe(&damaged).is_err());
        assert!(state.needs_sequence());
        let units = [reduced, damaged, frame.clone()];
        for error in [
            crate::seq::inspect_av1_obus(&units).unwrap_err(),
            split_av1_obus(encode_av1_obus(&units)).unwrap_err(),
            inspect_av1_sample(encode_av1_obus(&units)).unwrap_err(),
        ] {
            assert!(matches!(error, Av1CodecError::StreamObu(_)));
            assert!(
                yams_diagnostics::DiagnosticReport::capture(&error)
                    .to_string()
                    .contains("index=1")
            );
        }
        assert!(!state.observe(&frame).unwrap());
        assert!(
            !state
                .observe(&Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x10])))
                .unwrap()
        );
        state.observe(&units[0]).unwrap();
        assert!(!state.needs_sequence());
        assert!(state.observe(&frame).unwrap());
    }

    #[test]
    fn av01_non_ascii_level_does_not_split_a_utf8_character() {
        assert!(matches!(
            "av01.0.\u{2603}.08".parse::<Av01CodecStringParams>(),
            Err(Av1CodecError::InvalidCodecString(_))
        ));
    }

    #[test]
    fn test_av1_sequence_header_av1c_and_rfc6381_codec_string_roundtrip() {
        // High tier is forbidden below Level 4.0 (`seq_level_idx < 8`)
        assert!(matches!(
            "av01.0.05H.08".parse::<Av01CodecStringParams>(),
            Err(Av1CodecError::InvalidHighTierForLowLevel(5))
        ));
        assert!(Av1InitialDisplayDelay::try_from_minus_1(16).is_err());

        let level_5_1 = Av1Level::try_new(13).unwrap();
        assert_eq!(level_5_1.label().as_deref(), Some("5.1"));

        let seq = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: false,
            seq_level_idx_0: level_5_1,
            seq_tier_0: Av1Tier::High,
            initial_display_delay_minus_1_0: Some(
                Av1InitialDisplayDelay::try_from_minus_1(3).unwrap(),
            ),
            max_frame_width: NonZeroU32::new(3840).unwrap(),
            max_frame_height: NonZeroU32::new(2160).unwrap(),
            color_config: Av1ColorConfig {
                bit_depth: Av1BitDepth::Bit10,
                mono_chrome: false,
                color_description_present: true,
                color_primaries: CicpColorPrimaries::Bt2020,
                transfer_characteristics: CicpTransferCharacteristics::Pq,
                matrix_coefficients: CicpMatrixCoefficients::Bt2020Ncl,
                color_range: false,
                subsampling_x: true,
                subsampling_y: true,
                chroma_sample_position: Av1ChromaSamplePosition::Colocated,
                separate_uv_delta_q: false,
            },
            film_grain_params_present: false,
            tools: Default::default(),
        };

        let seq_obu = Av1Obu::try_from(&seq).unwrap();
        let parsed_seq = Av1SequenceHeader::try_from(&seq_obu).unwrap();
        assert_eq!(parsed_seq, seq);
        assert!(matches!(
            Av1SequenceHeader::try_from(Av1Obu::new(Av1ObuType::TemporalDelimiter, Bytes::new())),
            Err(Av1CodecError::UnexpectedObuType {
                expected: Av1ObuType::SequenceHeader,
                actual: Av1ObuType::TemporalDelimiter,
            })
        ));

        // Cross-field normative checks explain why Av1SequenceHeader -> Av1Obu is TryFrom:
        let mut bad_reduced = seq.clone();
        bad_reduced.still_picture = false;
        bad_reduced.reduced_still_picture_header = true;
        assert!(Av1Obu::try_from(&bad_reduced).is_err());

        let mut bad_12bit_main = seq.clone();
        bad_12bit_main.color_config.bit_depth = Av1BitDepth::Bit12;
        assert!(Av1Obu::try_from(&bad_12bit_main).is_err());

        let av1c = Av1CodecConfigurationRecord::try_from(&seq).unwrap();
        let av1c_bytes = av1c.encode_to_bytes().unwrap();
        let report = Av1CodecConfigurationRecord::inspect_bytes(av1c_bytes.clone());
        assert!(report.is_ok(), "tree:\n{}", report.tree);
        let profile = report
            .tree
            .find_by_path(
                "config_obus.av1_obu_stream.obu[0].sequence_header_obu.seq_bits.seq_profile",
            )
            .unwrap();
        assert_eq!(profile.span.start, BitPos::from_byte(6));
        assert_eq!(
            report.tree.find_by_path("rfc6381_codec").unwrap().value,
            wire_codec::SyntaxValue::Text(std::borrow::Cow::Borrowed(
                "av01.0.13H.10.0.112.09.16.09.0"
            ))
        );
        // The sample entry embeds a sequence header, the codec string spells
        // the same codes in decimal. They must use the very same table rows.
        let text = <Av01CodecStringParams as wire_codec::TextInspect>::inspect_text(
            "av01.0.13H.10.0.112.09.16.09.0",
        );
        for (in_record, in_sequence, in_text, label) in [
            (
                "profile_and_level.seq_profile",
                "seq_profile",
                "profile",
                "Main",
            ),
            (
                "profile_and_level.seq_level_idx_0",
                "operating_point[0].seq_level_idx_0",
                "level",
                "5.1",
            ),
            (
                "color_flags.bit_depth",
                "color_config.bit_depth",
                "bit_depth",
                "10-bit",
            ),
            (
                "color_flags.chroma_sample_position",
                "color_config.chroma_sample_position",
                "chroma_sample_position",
                "Colocated",
            ),
        ] {
            let path = format!(
                "config_obus.av1_obu_stream.obu[0].sequence_header_obu.seq_bits.{in_sequence}"
            );
            let row = report
                .tree
                .find_by_path(in_record)
                .unwrap()
                .value_info()
                .unwrap();
            assert_eq!(row.label, label);
            assert!(std::ptr::eq(
                row,
                report
                    .tree
                    .find_by_path(&path)
                    .unwrap()
                    .value_info()
                    .unwrap()
            ));
            assert!(std::ptr::eq(
                row,
                text.tree
                    .find_by_path(in_text)
                    .unwrap()
                    .value_info()
                    .unwrap()
            ));
        }
        // The record spells both flags. Main profile omits twelve_bit in
        // the sequence header. The stored depth does not consume either bit.
        let config = "config_obus.av1_obu_stream.obu[0].sequence_header_obu.seq_bits.color_config";
        for (prefix, two_flags) in [("color_flags", true), (config, false)] {
            let field = |name| report.tree.find_by_path(&format!("{prefix}.{name}"));
            let derived = field("bit_depth").unwrap();
            assert_eq!(derived.role(), wire_codec::FieldRole::Stored);
            assert_eq!(derived.coding, wire_codec::BitCoding::Computed);
            assert_eq!(derived.span.wire_bits(), 0);
            let high = field("high_bitdepth").unwrap();
            assert_eq!(high.span.wire_bits(), 1);
            let twelve = field("twelve_bit");
            assert_eq!(twelve.is_some(), two_flags);
            assert_eq!(derived.span.start, twelve.unwrap_or(high).span.end);
        }
        let binary = report
            .tree
            .find_by_path("color_flags.seq_tier_0")
            .unwrap()
            .value_info()
            .unwrap();
        let letter = text
            .tree
            .find_by_path("tier")
            .unwrap()
            .value_info()
            .unwrap();
        assert_eq!(binary.key, wire_codec::ValueKey::Exact(1));
        assert_eq!(letter.key, wire_codec::ValueKey::Text("H"));
        assert_eq!((binary.label, letter.label), ("High", "High"));
        for (field, code, expected) in [
            ("color_primaries", 9, "BT.2020"),
            ("transfer_characteristics", 16, "PQ (SMPTE 2084)"),
            ("matrix_coefficients", 9, "BT.2020 NCL"),
        ] {
            let path = format!(
                "config_obus.av1_obu_stream.obu[0].sequence_header_obu.seq_bits.color_config.{field}"
            );
            let bits = report.tree.find_by_path(&path).unwrap();
            let decimal = text.tree.find_by_path(field).unwrap();
            assert_eq!(bits.value, wire_codec::SyntaxValue::UInt(code));
            assert_eq!(bits.value, decimal.value);
            assert_eq!(bits.span.effective_bits, 8);
            assert_eq!(
                report.tree.node_at_bit(bits.span.start),
                BitHit::Node(bits.id)
            );
            let row = bits.value_info().unwrap();
            assert_eq!(row.label, expected);
            assert!(std::ptr::eq(row, decimal.value_info().unwrap()));
            assert!(
                bits.semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::H273_V1)
            );
        }
        let decoded_av1c = Av1CodecConfigurationRecord::decode_exact(av1c_bytes).unwrap();
        assert_eq!(decoded_av1c, av1c);
        assert_eq!(
            decoded_av1c.parse_sequence_header().unwrap().as_ref(),
            Some(&seq)
        );

        let mut damaged = decoded_av1c.clone();
        damaged.config_obus = [damaged.config_obus.as_ref(), &[0x7a, 1]].concat().into();
        assert!(matches!(
            damaged.parse_sequence_header(),
            Err(Av1CodecError::StreamObu(_))
        ));
        let suffix = decoded_av1c.rfc6381_codec_suffix().unwrap();
        assert_eq!(suffix, "0.13H.10.0.112.09.16.09.0");
        let parsed_params: Av01CodecStringParams = format!("av01.{suffix}").parse().unwrap();
        assert_eq!(parsed_params.to_string(), suffix);

        // Build a keyframe temporal unit: TemporalDelimiter + SequenceHeader + Frame(KEY_FRAME)
        let kf_sample = encode_av1_obus(&[
            Av1Obu::new(Av1ObuType::TemporalDelimiter, Bytes::new()),
            seq_obu,
            Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x10, 0x11, 0x22])),
        ]);
        let info = inspect_av1_sample(kf_sample).unwrap();
        assert!(info.is_keyframe);
        assert_eq!(info.sequence_header.as_ref(), Some(&seq));

        // Inter frame: show_existing_frame=0 (bit7=0), frame_type=01 (INTER_FRAME -> bits 6..5 = 01 -> 0x20)
        let inter_sample = encode_av1_obus(&[Av1Obu::new(
            Av1ObuType::Frame,
            Bytes::from_static(&[0x20, 0x55]),
        )]);
        let inter_info = inspect_av1_sample(inter_sample).unwrap();
        assert!(!inter_info.is_keyframe);
    }
}
