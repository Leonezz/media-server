pub mod adts;
mod codebook;
#[cfg(feature = "decode")]
pub mod decode;
pub mod errors;
pub mod mpeg4_configuration;
pub mod raw_data_block;
mod sbr;
mod spatial;
mod transform;
pub mod usac_frame;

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
        for (index, expected) in [
            (1, Some(1)),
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
            assert_eq!(asc.core_channels(), expected);
            assert_eq!(&asc.to_bytes().unwrap()[..], &raw[..]);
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
        for code in 43..=46 {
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
