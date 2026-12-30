pub mod adts;
#[cfg(feature = "decode")]
pub mod decode;
pub mod errors;
pub mod mpeg4_configuration;
pub mod raw_data_block;

#[cfg(test)]
mod tests {
    use crate::mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, HierarchicalExtension, audio_object_type::AudioObjectType,
        sampling_frequency_index::SamplingFrequencyIndex,
    };

    #[test]
    fn test_aac_lc_48khz_stereo_roundtrip() {
        // AAC-LC (2 = 00010), 48kHz (3 = 0011), stereo (2 = 0010), GASpecificConfig(000) -> 0x11 0x90
        let raw = [0x11u8, 0x90];
        let asc = AudioSpecificConfig::parse(&raw).unwrap();
        assert_eq!(asc.audio_object_type, AudioObjectType::AACLC);
        assert_eq!(
            asc.sampling_frequency.index(),
            SamplingFrequencyIndex::F48000
        );
        assert_eq!(asc.channel_configuration, 2);
        assert_eq!(&asc.to_bytes().unwrap()[..], &raw[..]);
    }

    #[test]
    fn core_channel_count_preserves_the_declared_configuration() {
        use wire_codec::{SyntaxValue, ValueStatus, WireInspect};

        for (index, expected) in [
            (1, Some(1)),
            (2, Some(2)),
            (3, Some(3)),
            (4, Some(4)),
            (5, Some(5)),
            (6, Some(6)),
            (7, Some(8)),
            (8, None),
            (9, None),
            (10, None),
            (11, Some(7)),
            (12, Some(8)),
            (13, Some(24)),
            (14, Some(8)),
            (15, None),
        ] {
            let raw = [0x11, 0x80 | (index << 3)];
            let asc = AudioSpecificConfig::parse(&raw).unwrap();
            assert_eq!(asc.channel_configuration, index);
            let report = AudioSpecificConfig::inspect_slice(&raw);
            assert!(report.parsed.is_ok());
            let field = report.tree.find_by_path("channel_configuration").unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(index.into()));
            assert_eq!(field.span.start.to_wire_bits(), 9);
            assert_eq!(field.span.wire_bits(), 4);
            let info = field.value_info().unwrap();
            let status = if expected.is_some() {
                ValueStatus::Assigned
            } else {
                ValueStatus::Reserved
            };
            assert_eq!(info.status, status, "{index}");
            match index {
                7 => assert_eq!(info.label, "7.1 Front"),
                12 => assert_eq!(info.label, "7.1 Back"),
                13 => assert_eq!(info.label, "22.2"),
                14 => assert_eq!(info.label, "7.1 Top"),
                _ => {}
            }
            assert!(field.desc.semantics.values.unwrap().lookup(16).is_none());
            assert_eq!(asc.core_channels(), expected);
            assert_eq!(&asc.to_bytes().unwrap()[..], &raw[..]);
        }
    }

    #[test]
    fn channel_configuration_uses_the_same_layout_table_for_both_bsac_extensions() {
        use wire_codec::{SyntaxValue, WireInspect};

        for (raw, path, bit) in [
            (
                &[0x2b, 0x11, 0xd8, 0x80][..],
                "extension_channel_configuration",
                22,
            ),
            (
                &[0x13, 0x10, 0x56, 0xf6, 0x10][..],
                "sync_extension_22.extension_channel_configuration",
                33,
            ),
        ] {
            let report = AudioSpecificConfig::inspect_slice(raw);
            assert!(report.parsed.is_ok());
            let core = report.tree.find_by_path("channel_configuration").unwrap();
            let extension = report.tree.find_by_path(path).unwrap();
            assert_eq!(extension.span.start.to_wire_bits(), bit);
            assert_eq!(extension.value, SyntaxValue::UInt(2));
            assert_eq!(extension.value_info().unwrap().label, "Stereo");
            assert!(std::ptr::eq(
                core.desc.semantics.values.unwrap(),
                extension.desc.semantics.values.unwrap()
            ));
        }
    }

    #[test]
    fn program_config_matrix_index_selects_the_surround_coefficient() {
        use wire_codec::{SyntaxValue, WireInspect};

        // Front SCE and CPE, rear CPE, matrix present, pseudo-surround enabled.
        for (index, coefficient) in [
            (0, "1/sqrt(2)"),
            (1, "1/2"),
            (2, "1/(2 sqrt(2))"),
            (3, "Zero"),
        ] {
            let raw = [
                0x11,
                0x80,
                4,
                0xc8,
                4,
                0,
                0x48 | (index << 4),
                0x21,
                0x10,
                0,
            ];
            let report = AudioSpecificConfig::inspect_slice(&raw);
            let asc = report.parsed.unwrap();
            assert_eq!(asc.core_channels(), Some(5));
            assert_eq!(&asc.to_bytes().unwrap()[..], raw);
            let field = report.tree.find_by_path("matrix_mixdown_idx").unwrap();
            assert_eq!(field.span.start.to_wire_bits(), 50);
            assert_eq!(field.value, SyntaxValue::UInt(index.into()));
            assert_eq!(field.value_info().unwrap().label, coefficient);
        }
    }

    #[test]
    fn sync_words_identify_only_the_matching_extension_at_each_level() {
        use wire_codec::WireInspect;

        for (last, expected) in [(0x48, Some("Parametric stereo")), (0x49, None)] {
            let raw = [0x13, 0x10, 0x56, 0xe5, 0x9d, last, 0];
            let report = AudioSpecificConfig::inspect_slice(&raw);
            let asc = report.parsed.unwrap();
            let outer = report
                .tree
                .find_by_path("bits.sync_extension_type")
                .unwrap();
            let nested = report
                .tree
                .find_by_path("sync_extension_5.sync_extension_type")
                .unwrap();
            assert_eq!(outer.value_info().unwrap().label, "Extension configuration");
            assert_eq!(nested.value_info().map(|v| v.label), expected);
            assert_eq!(
                asc.sync_extension_audio_object_type5
                    .unwrap()
                    .ps_present_flag,
                expected.map(|_| false)
            );
        }
    }

    #[test]
    fn error_protection_uses_the_class_codes_selected_by_the_ep_header() {
        use wire_codec::{NodeStatus, SyntaxValue, WireInspect};

        // ER AAC LC, 48 kHz stereo, epConfig 2. One 280-bit SRCPC class
        // with per-class interleaving, rate index 8 and a 24-bit CRC.
        let raw = [0x89, 0x90, 0x80, 0x62, 0x41, 0x05, 0x00, 0x8c, 0x22, 0x20];
        let report = AudioSpecificConfig::inspect_slice(&raw);
        for asc in [
            AudioSpecificConfig::parse(&raw).unwrap(),
            report.parsed.unwrap(),
        ] {
            assert_eq!(asc.to_bytes().unwrap().as_ref(), raw);
        }
        for (field, code, label) in [
            ("fec_type", 0, "SRCPC"),
            ("interleave_switch", 1, "Whole class"),
            ("class_rate_5bits", 8, "SRCPC rate"),
            ("class_crclen", 17, "24 bits"),
        ] {
            let path = format!("predefined_sets[0].class[0].{field}");
            let node = report.tree.find_by_path(&path).unwrap();
            assert_eq!(
                node.desc.key,
                format!("codec-aac/aac_ep_predefined_class@1.{field}")
            );
            assert_eq!(node.value, SyntaxValue::UInt(code));
            assert_eq!(node.value_info().unwrap().label, label);
        }
        assert!(report.tree.find_by_path("class_rate_7bits").is_none());

        let cut = &raw[..9];
        let short = AudioSpecificConfig::inspect_slice(cut);
        assert!(AudioSpecificConfig::parse(cut).is_err() && short.parsed.is_err());
        let crc = short.tree.find_by_path("class_crclen").unwrap();
        assert_eq!(crc.status, NodeStatus::Truncated);
        assert!(crc.value_info().is_none());
    }

    #[test]
    fn class_interleaving_depends_on_the_same_class_fec_type() {
        use wire_codec::{BitHit, NodeStatus, SyntaxValue, ValueStatus, WireDecode, WireInspect};

        // ER AAC LC, epConfig 2, one class. Only SRCPC has a termination bit.
        for (class, fec, code, expected) in [
            (0x0c, 1, 2, Some("Reserved")),
            (0x14, 2, 2, Some("Reserved")),
            (0x1c, 3, 2, None),
            (0x0a, 1, 1, Some("Whole class")),
            (0x16, 2, 3, Some("Concatenated")),
            (0x06, 0, 2, Some("Intraclass")),
        ] {
            let mut raw = [0x89, 0x90, 0x80, 0x62, 0x41, class, 0x01, 0x18, 0x11, 0x10];
            if fec == 0 {
                raw[6..].copy_from_slice(&[0, 0x8c, 0x22, 0x20]);
            }
            let report = AudioSpecificConfig::inspect_slice(&raw);
            for asc in [
                AudioSpecificConfig::decode_exact(&raw[..]).unwrap(),
                report.parsed.unwrap(),
            ] {
                assert_eq!(asc.to_bytes().unwrap().as_ref(), raw);
            }
            let node = report
                .tree
                .find_by_path("predefined_sets[0].class[0].interleave_switch")
                .unwrap();
            assert_eq!(
                node.desc.key,
                "codec-aac/aac_ep_predefined_class@1.interleave_switch"
            );
            assert_eq!(node.value, SyntaxValue::UInt(code));
            assert_eq!(
                node.span.start.to_wire_bits(),
                if fec == 0 { 46 } else { 45 }
            );
            assert_eq!(node.span.wire_bits(), 2);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert_eq!(
                node.value_info().map(|info| info.label),
                expected,
                "fec={fec}"
            );
            if matches!(fec, 1 | 2) && code == 2 {
                assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);
            }
        }
        // Two adjacent classes carry the same switch, first SRCPC and then Reed-Solomon.
        let mixed = [
            0x89, 0x90, 0x80, 0x62, 0x42, 0x06, 0x00, 0x8c, 0x22, 0x21, 0x80, 0x23, 0x02, 0x22, 0,
        ];
        let report = AudioSpecificConfig::inspect_slice(&mixed);
        assert_eq!(report.parsed.unwrap().to_bytes().unwrap().as_ref(), mixed);
        for (index, bit, status) in [
            (0, 46, ValueStatus::Assigned),
            (1, 80, ValueStatus::Reserved),
        ] {
            let node = report
                .tree
                .find_by_path(&format!("class[{index}].interleave_switch"))
                .unwrap();
            assert_eq!(node.span.start.to_wire_bits(), bit);
            assert_eq!(node.value, SyntaxValue::UInt(2));
            assert_eq!(node.value_info().unwrap().status, status);
        }

        // With two concatenated frames the extra flag pushes the low switch bit past EOF.
        let cut = [0x89, 0x90, 0x80, 0x62, 0x81, 0x03];
        let short = AudioSpecificConfig::inspect_slice(&cut);
        assert!(short.parsed.is_err() && AudioSpecificConfig::decode_exact(&cut[..]).is_err());
        let node = short.tree.find_by_path("interleave_switch").unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.span.start.to_wire_bits(), 47);
        assert_eq!(short.tree.diagnostics[0].node_id, node.id);
        assert!(node.value_info().is_none());
    }

    #[test]
    fn eld_configuration_round_trips_its_escaped_audio_object_type() {
        use wire_codec::{SyntaxValue, WireInspect};

        // AOT 31 + escape offset 7, 48 kHz stereo, no LD-SBR, no EP.
        let raw = [0xf8, 0xe6, 0x40, 0x00];
        let report = AudioSpecificConfig::inspect_slice(&raw);
        for asc in [
            AudioSpecificConfig::parse(&raw).unwrap(),
            report.parsed.unwrap(),
        ] {
            assert_eq!(asc.audio_object_type, AudioObjectType::ERAACELD);
            assert_eq!(asc.to_bytes().unwrap().as_ref(), raw);
        }
        let ext = report.tree.find_by_path("audio_object_type_ext").unwrap();
        assert_eq!(
            ext.desc.key,
            "codec-aac/aac_audio_specific_config@1.audio_object_type_ext"
        );
        assert_eq!(ext.value, SyntaxValue::UInt(7));
        assert_eq!(ext.value_info().unwrap().label, "ERAACELD");
    }

    #[test]
    fn error_protection_codes_keep_reserved_and_unknown_values_distinct() {
        use wire_codec::{NodeStatus, ValueStatus, WireInspect};

        // ER AAC LC, epConfig 2, no predefined sets, interleaving off,
        // one concatenated frame, then 5-bit header rate and CRC length.
        for (rate, crc, rate_label, crc_label) in [
            (0, 0, Some("8/8"), Some("No CRC")),
            (24, 17, Some("SRCPC rate"), Some("24 bits")),
            (25, 18, None, Some("32 bits")),
            (31, 19, None, None),
        ] {
            let raw = [0x89, 0x90, 0x80, 0, 0x60 | rate, crc << 3];
            let report = AudioSpecificConfig::inspect_slice(&raw);
            assert_eq!(&report.parsed.unwrap().to_bytes().unwrap()[..], raw);
            for (path, label) in [
                ("ep_config.ep_config_val", Some("Application mapping")),
                ("header_rate", rate_label),
                ("header_crclen", crc_label),
            ] {
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.value_info().map(|v| v.label), label, "{path}");
            }
        }
        for (flags, path) in [
            (0x30, "interleave_type"),
            (0, "number_of_concatenated_frame"),
        ] {
            let report = AudioSpecificConfig::inspect_slice(&[0x89, 0x90, 0x80, flags, 0]);
            assert!(report.parsed.is_err());
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.value_info().unwrap().status, ValueStatus::Reserved);
        }
    }

    #[test]
    fn program_elements_declare_the_coded_channels() {
        // AAC-LC 48 kHz, no channel index. Front SCE, front CPE,
        // front SCE + CPE and back CPE + LFE, or no output elements.
        for (raw, expected) in [
            (&[0x11, 0x80, 4, 0xc4, 0, 0, 0, 0][..], Some(1)),
            (&[0x11, 0x80, 4, 0xc4, 0, 0, 0x20, 0], Some(2)),
            (&[0x11, 0x80, 4, 0xc8, 5, 0, 1, 8, 0x80, 0], Some(6)),
            (&[0x11, 0x80, 4, 0xc0, 0, 0, 0, 0], None),
        ] {
            let asc = AudioSpecificConfig::parse(raw).unwrap();
            assert_eq!(asc.channel_configuration, 0);
            assert_eq!(asc.core_channels(), expected);
            assert_eq!(&asc.to_bytes().unwrap()[..], raw);
        }
        assert!(AudioSpecificConfig::parse(&[0x11, 0x80]).is_err());
    }

    #[test]
    fn test_he_aac_sbr_explicit_signaling_roundtrip() {
        // Explicit SBR (AOT=5 -> 00101), core sfi=24kHz (6 -> 0110), ch=2 (0010),
        // ext sfi=48kHz (3 -> 0011), inner AOT=AAC-LC (2 -> 00010), GA(000) + align(0) -> 24 bits (3 bytes)
        // Bits: 00101_011 | 0_0010_001 | 1_00010_000 | 0 -> 25 bits -> 4 bytes:
        // [0b0010_1011, 0b0001_0001, 0b1000_1000, 0b0000_0000] = [0x2B, 0x11, 0x88, 0x00]
        let raw = [0x2Bu8, 0x11, 0x88, 0x00];
        let asc = AudioSpecificConfig::parse(&raw).unwrap();
        assert!(matches!(
            asc.hierarchical_extension,
            Some(HierarchicalExtension::Sbr(_))
        ));
        assert_eq!(asc.audio_object_type, AudioObjectType::AACLC);
        assert_eq!(
            asc.hierarchical_extension
                .map(|ext| ext.frequency().index()),
            Some(SamplingFrequencyIndex::F48000)
        );
        assert_eq!(&asc.to_bytes().unwrap()[..], &raw[..]);
    }

    #[test]
    fn ep_config_accepts_direct_mapping_and_locates_the_reserved_code() {
        use wire_codec::{
            BitHit, BitPos, NodeStatus, RefRole, SyntaxValue, ValueStatus, WireDecode, WireInspect,
        };

        // ER AAC LC, 48 kHz stereo. One frame per protected frame, no
        // predefined sets or header protection. directMapping is bit 35.
        for (last, flag, status) in [
            (0x40, false, ValueStatus::Reserved),
            (0x50, true, ValueStatus::Assigned),
        ] {
            let bytes = [0x89, 0x90, 0xc0, 0, last];
            let report = AudioSpecificConfig::inspect_slice(&bytes);
            assert_eq!(report.parsed.is_ok(), flag);
            assert_eq!(AudioSpecificConfig::parse(&bytes).is_ok(), flag);
            assert_eq!(AudioSpecificConfig::decode_exact(&bytes[..]).is_ok(), flag);
            let mapping = report
                .tree
                .find_by_path("ep_config.direct_mapping")
                .unwrap();
            assert_eq!(mapping.span.start.to_wire_bits(), 35);
            assert_eq!(mapping.span.end.to_wire_bits(), 36);
            assert_eq!(mapping.value, SyntaxValue::Bool(flag));
            assert_eq!(mapping.value_info().unwrap().status, status);
            assert_eq!(
                report.tree.node_at_bit(BitPos::new(4, 3)),
                BitHit::Node(mapping.id)
            );
            assert_eq!(
                *mapping.semantics().refs().next().unwrap(),
                media_standards::ISO_14496_3_2019
                    .reference(RefRole::ValueTable, Some("Table 1.25"))
            );
            if flag {
                let asc = report.parsed.unwrap();
                assert_eq!(asc.ep_config.as_ref().unwrap().direct_mapping, Some(true));
                assert_eq!(&asc.to_bytes().unwrap()[..], bytes);
            } else {
                assert_eq!(mapping.status, NodeStatus::Invalid);
                assert!(
                    report
                        .tree
                        .diagnostics
                        .iter()
                        .any(|d| d.node_id == mapping.id && d.span == mapping.span)
                );
            }
            let ep = report
                .tree
                .find_by_path("ep_config.error_protection_specific_config")
                .unwrap();
            assert_eq!(
                (ep.span.start.to_wire_bits(), ep.span.end.to_wire_bits()),
                (18, 35)
            );
            for bit in 18..35 {
                let BitHit::Node(id) = report
                    .tree
                    .node_at_bit(BitPos::new(bit / 8, (bit % 8) as u8))
                else {
                    panic!()
                };
                assert_eq!(report.tree.get(id).unwrap().parent, Some(ep.id));
            }
        }
    }

    #[test]
    fn ep_config_writes_only_fields_selected_by_the_mode() {
        use wire_codec::{BitEncode, MsbBitWriter, WireInspect};

        let raw = [0x89, 0x90, 0x80, 0, 0x40];
        let report = AudioSpecificConfig::inspect_slice(&raw);
        assert!(
            report
                .tree
                .find_by_path("ep_config.direct_mapping")
                .is_none()
        );
        let mut asc = report.parsed.unwrap();
        assert_eq!(&asc.to_bytes().unwrap()[..], raw);
        for (mode, mapping, config) in [
            (3, None, true),
            (3, Some(false), true),
            (2, Some(true), true),
            (2, None, false),
            (3, Some(true), false),
            (0, None, true),
            (4, None, false),
        ] {
            let mut invalid = asc.clone();
            let ep = invalid.ep_config.as_mut().unwrap();
            ep.ep_config = mode;
            ep.direct_mapping = mapping;
            if !config {
                ep.error_protection_specific_config = None;
            }
            let mut writer = MsbBitWriter::new();
            assert!(invalid.encode_bits(&mut writer).is_err());
            assert_eq!(writer.bits_written(), 0);
        }
        let ep = asc.ep_config.take();
        assert!(asc.to_bytes().is_err());
        let mut lc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        lc.ep_config = ep;
        assert!(lc.to_bytes().is_err());
    }

    #[test]
    fn escaped_audio_object_types_use_the_six_bit_offset() {
        use wire_codec::{InspectLabel, InspectValues, SyntaxValue, ValueStatus, WireInspect};

        let table = AudioSpecificConfig::F
            .audio_object_type_ext
            .descriptor()
            .semantics
            .values
            .unwrap();
        for offset in 0..64 {
            let info = table.lookup(offset).unwrap();
            let aot = AudioObjectType::try_from(32 + offset as u8).unwrap();
            let modeled = aot.value_info().unwrap();
            assert_eq!((info.label, info.status), (modeled.label, modeled.status));
            assert_eq!(u8::from(aot), 32 + offset as u8);
        }
        assert!(table.lookup(64).is_none());
        for code in 42..=46 {
            let raw = [0xf9, 0x46 + ((code - 42) << 5), 0x40];
            let report = AudioSpecificConfig::inspect_slice(&raw);
            assert!(
                matches!(report.parsed, Err(crate::errors::AACCodecError::UnsupportedAudioObjectType(aot)) if aot == code)
            );
            let offset = report.tree.find_by_path("audio_object_type_ext").unwrap();
            let info = offset.value_info().unwrap();
            assert_eq!(info.status, ValueStatus::Assigned);
            assert_eq!(
                info.label,
                AudioObjectType::TABLE
                    .lookup(u64::from(code))
                    .unwrap()
                    .label
            );
        }
        // Escape (11111), USAC offset (001010), then a truncated configuration.
        let report = AudioSpecificConfig::inspect_slice(&[0xf9, 0x40]);
        assert!(report.parsed.is_err());
        let offset = report.tree.find_by_path("audio_object_type_ext").unwrap();
        assert_eq!(offset.value, SyntaxValue::UInt(10));
        assert_eq!(offset.span.effective_bits, 6);
        assert_eq!(offset.value_info().unwrap().label, "USAC");
    }

    #[test]
    fn asc_and_pce_semantics_resolve_value_tables_and_clause_citations() {
        use wire_codec::{InspectValues, ValueStatus, WireInspect};

        use crate::mpeg4_configuration::program_config_element::ObjectType;

        let report = AudioSpecificConfig::inspect_slice(&[0x11, 0x90]);
        assert!(report.parsed.is_ok());
        let aot = report.tree.find_by_path("audio_object_type").unwrap();
        assert_eq!(aot.value_info().unwrap().label, "AACLC");
        let aot_refs: Vec<_> = aot.semantics().refs().map(|r| r.citation()).collect();
        assert!(aot_refs.contains(&"ISO/IEC 14496-3 Table 1.21".to_owned()));
        assert!(aot_refs.contains(&"ISO/IEC 14496-3 §1.6.3.1".to_owned()));
        assert!(aot_refs.contains(&"ISO/IEC 14496-3 §1.6.2.1".to_owned()));
        assert!(aot_refs.contains(&"ISO/IEC 14496-3 §1.6.3".to_owned()));

        let sfi = report
            .tree
            .find_by_path("sampling_frequency_index")
            .unwrap();
        assert_eq!(sfi.value_info().unwrap().label, "48000 Hz");

        let ga_flag = report
            .tree
            .find_by_path("specific_config.frame_length_flag")
            .unwrap();
        let ga_refs: Vec<_> = ga_flag.semantics().refs().map(|r| r.citation()).collect();
        assert!(ga_refs.contains(&"ISO/IEC 14496-3 §4.4.1".to_owned()));
        assert!(ga_refs.contains(&"ISO/IEC 14496-3 §4.5.1".to_owned()));

        // Explicit HE-AAC SBR signalling carries §1.6.5 extension citations.
        let he = AudioSpecificConfig::inspect_slice(&[0x2B, 0x11, 0x88, 0x00]);
        assert!(he.parsed.is_ok());
        let ext_sfi = he
            .tree
            .find_by_path("extension_sampling_frequency_index")
            .unwrap();
        assert_eq!(ext_sfi.value_info().unwrap().label, "48000 Hz");
        assert!(
            ext_sfi
                .semantics()
                .refs()
                .any(|r| r.citation() == "ISO/IEC 14496-3 §1.6.5")
        );

        // PCE inside GASpecificConfig cites §4.4.1.1 and resolves ObjectType table.
        let pce_report = AudioSpecificConfig::inspect_slice(&[0x11, 0x80, 4, 0xc4, 0, 0, 0, 0]);
        assert!(pce_report.parsed.is_ok());
        assert_eq!(
            pce_report
                .tree
                .find_by_path("channel_configuration")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "SpecificConfig"
        );
        let pce_obj = pce_report
            .tree
            .find_by_path("program_config_element.object_type")
            .unwrap();
        assert_eq!(pce_obj.value_info().unwrap().label, "AACLC");
        assert!(
            pce_obj
                .semantics()
                .refs()
                .any(|r| r.citation() == "ISO/IEC 14496-3 §4.4.1.1")
        );

        assert_eq!(
            SamplingFrequencyIndex::TABLE.lookup(0xd).unwrap().status,
            ValueStatus::Reserved
        );
        assert_eq!(
            AudioObjectType::TABLE.lookup(10).unwrap().status,
            ValueStatus::Reserved
        );
        assert_eq!(ObjectType::TABLE.lookup(1).unwrap().label, "AACLC");
    }
}
