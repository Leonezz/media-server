use super::{coverage, field, pos};
use crate::{
    errors::AACCodecError,
    mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig as Asc, HierarchicalExtension, SpecificConfig,
        audio_object_type::AudioObjectType, sampling_frequency_index::SamplingFrequency,
    },
    raw_data_block::{AacCoreConfig, AacCoreConfigError},
};
use wire_codec::{
    BitDecode, BitEncode, BitHit, BitWrite, MsbBitReader, MsbBitWriter, NodeStatus, SyntaxTree,
    WireCodecError, WireDecode, WireEncode, WireInspect,
};

// Full ASC from exhale (stereo and 5.1) and libxaac (4:1 SBR).
const STEREO: &[u8] = &[
    0xf9, 0x46, 0x43, 0x22, 0x1c, 0xc0, 0x58, 0x52, 0x00, 0x20, 0x00, 0xa4, 0x58, 0x44, 0x00, 0xb8,
    0x00,
];
const SURROUND: &[u8] = &[
    0xf9, 0x46, 0x03, 0x26, 0x4c, 0xc0, 0x15, 0x5a, 0x14, 0x80, 0x08, 0x00, 0x29, 0x16, 0x11, 0x00,
    0x2e, 0x00, 0x00,
];
const SBR: &[u8] = &[
    0xf9, 0x46, 0x43, 0x82, 0x2c, 0xc0, 0x40, 0x08, 0x18, 0x01, 0x5c, 0x81, 0x34, 0x8a, 0x00, 0x04,
    0x00, 0x14, 0x1c, 0x08, 0xce, 0x96, 0x00,
];

fn checked(raw: &[u8]) -> (Asc, SyntaxTree) {
    let report = Asc::inspect_slice(raw);
    let asc = report.parsed.unwrap();
    assert_eq!(asc.audio_object_type, AudioObjectType::USAC);
    assert!(!asc.audio_object_type.is_aac_core());
    assert!(matches!(
        AacCoreConfig::try_from(&asc),
        Err(AacCoreConfigError::Profile)
    ));
    assert_eq!(Asc::parse(raw).unwrap().to_bytes().unwrap().as_ref(), raw);
    assert_eq!(
        Asc::decode_exact(raw)
            .unwrap()
            .encode_to_bytes()
            .unwrap()
            .as_ref(),
        raw
    );
    assert_eq!(asc.to_bytes().unwrap().as_ref(), raw);
    coverage(&report.tree);
    assert_eq!(report.tree.nodes[0].span.end, pos(raw.len() * 8));
    (asc, report.tree)
}

#[test]
fn usac_uses_output_clock_and_layout_independently_of_aac_playback() {
    for (raw, outer, channels, ticks) in [
        (STEREO, 2, 2, 1024),
        (SURROUND, 0, 6, 1024),
        (SBR, 2, 2, 4096),
    ] {
        let (asc, tree) = checked(raw);
        let SpecificConfig::Usac(config) = &asc.specific_config else {
            panic!("USAC")
        };
        assert_eq!(asc.retained_heap_bytes(), config.retained_heap_bytes());
        assert!(asc.retained_heap_bytes() > 0);
        assert_eq!(asc.output_sample_rate(), Some(48000));
        assert_eq!(asc.core_samples_per_frame(), Some(1024));
        assert_eq!(asc.output_samples_per_frame(), Some(ticks));
        assert_eq!(
            (asc.core_channels(), asc.output_channels()),
            (Some(channels), Some(channels))
        );
        field(&tree, "audio_object_type_ext", 5, 11, 10);
        field(&tree, "channel_configuration", 15, 19, outer);
        field(&tree, "usac_sampling_frequency_index", 19, 24, 3);
        field(
            &tree,
            "channel_configuration_index",
            27,
            32,
            channels.into(),
        );
        for end in 0..raw.len() {
            let truncated = &raw[..end];
            let report = Asc::inspect_slice(truncated);
            assert_eq!(
                report.parsed.unwrap_err().to_string(),
                Asc::parse(truncated).unwrap_err().to_string()
            );
            assert!(!report.tree.diagnostics.is_empty());
        }
    }
    let (mps, _) = checked(&[0xf9, 0x46, 0x43, 0x62, 0x05, 0x49, 0x42, 0x8e, 0x80]);
    assert_eq!(
        (mps.core_channels(), mps.output_channels()),
        (Some(1), Some(2))
    );
    assert_eq!(mps.output_samples_per_frame(), Some(2048));
}

#[test]
fn equivalent_rates_and_speaker_positions_can_use_different_encodings() {
    let (explicit, tree) = checked(&[0xf9, 0x46, 0x5f, 0x00, 0xbb, 0x80, 0x20, 0x10, 0x02, 0x08]);
    field(&tree, "usac_sampling_frequency", 24, 48, 48000);
    assert_eq!(explicit.output_sample_rate(), Some(48000));
    let (extended, tree) = checked(&[0xf9, 0x5e, 0x01, 0xc2, 0x00, 0x4f, 0x20, 0x10, 0x02, 0x08]);
    field(&tree, "usac_sampling_frequency_index", 43, 48, 15);
    assert_eq!(extended.output_sample_rate(), Some(57600));
    let (stereo, _) = checked(&[0xf9, 0x46, 0x43, 0x20, 0x10, 0x02, 0x08]);
    assert_eq!(stereo.output_channels(), Some(2));
    let (top, _) = checked(&[
        0xf9, 0x47, 0xc3, 0x20, 0x40, 0x80, 0x12, 0x14, 0x71, 0x92, 0x02, 0x24, 0x80,
    ]);
    assert_eq!(top.output_channels(), Some(8));
    let (unmapped, _) = checked(&[0xf9, 0x46, 0x03, 0x20, 0x00, 0x00]);
    assert_eq!(
        (unmapped.core_channels(), unmapped.output_channels()),
        (Some(1), None)
    );
}

#[test]
fn usac_external_spatial_renderers_keep_the_downmix_separate() {
    // One SCE and a length-delimited extension. The USAC grammar can
    // bound those bytes but cannot interpret the external configuration.
    for (extension, output) in [(0xc4, None), (0xc8, None), (0xd0, Some(1))] {
        let (asc, _) = checked(&[0xf9, 0x46, 0x23, 0x21, 0x10, extension, 0x40, 0x00]);
        let SpecificConfig::Usac(config) = &asc.specific_config else {
            unreachable!()
        };
        assert_eq!(asc.core_channels(), Some(1));
        assert_eq!(
            (config.layout().channels(), config.element_channels()),
            (1, 1)
        );
        assert_eq!(asc.output_channels(), output);
        assert_eq!(asc.output_sample_rate(), Some(48_000));
        assert_eq!(asc.output_samples_per_frame(), Some(1024));
    }
}

#[test]
fn usac_partial_mapping_keeps_extra_elements_without_guessing_their_output() {
    // §6.1.4 leaves unassigned channels to the application. Either ASC
    // declares the same FL/FR output or delegates it to UsacChannelConfig.
    for third in [0x03, 0x43] {
        let (asc, _) = checked(&[0xf9, 0x46, third, 0x20, 0x10, 0x02, 0x28, 0x00]);
        let SpecificConfig::Usac(config) = &asc.specific_config else {
            unreachable!()
        };
        assert_eq!(config.layout().channels(), 2);
        assert_eq!(config.element_channels(), 3);
        assert_eq!(asc.core_channels(), Some(3));
        assert_eq!(asc.output_channels(), None);
        assert_eq!(asc.output_sample_rate(), Some(48_000));
    }
}

#[test]
fn mismatches_are_attached_to_the_decisive_field() {
    let mut rate = STEREO.to_vec();
    rate[2] = 0x44;
    let mut channels = STEREO.to_vec();
    channels[2] = 0x23;
    for (raw, field_name, bit) in [
        (rate.as_slice(), "usac_sampling_frequency_index", 19),
        (&[0xf9, 0x5a, 0x43], "sampling_frequency_index", 11),
        (
            &[0xf9, 0x5e, 0x00, 0x00, 0x00, 0x43],
            "sampling_frequency",
            15,
        ),
        (&[0xf9, 0x47, 0x03], "channel_configuration", 15),
        (
            &[0xf9, 0x46, 0x5f, 0x00, 0xac, 0x44, 0x20, 0x10, 0x02, 0x08],
            "usac_sampling_frequency",
            24,
        ),
        (channels.as_slice(), "channel_configuration_index", 27),
        (
            &[0xf9, 0x46, 0x43, 0x20, 0x10, 0x40, 0x08],
            "channel_configuration_index",
            27,
        ),
        (
            &[
                0xf9, 0x47, 0x83, 0x20, 0x40, 0x80, 0x12, 0x14, 0x71, 0x92, 0x02, 0x24, 0x80,
            ],
            "channel_configuration_index",
            27,
        ),
        (
            &[0x2b, 0x11, 0xfc, 0xa1, 0x90, 0x08, 0x01, 0x04, 0x00],
            "audio_object_type_ext",
            22,
        ),
    ] {
        let plain = Asc::parse(raw).unwrap_err();
        assert!(matches!(plain, AACCodecError::InvalidSyntax(_)));
        let report = Asc::inspect_slice(raw);
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        let node = report
            .tree
            .nodes
            .iter()
            .find(|n| {
                n.span.start == pos(bit)
                    && n.status == NodeStatus::Invalid
                    && report.tree.node_path(n.id).ends_with(field_name)
            })
            .unwrap_or_else(|| panic!("missing {field_name} at {bit}: {plain}"));
        assert_eq!(report.tree.node_at_bit(pos(bit)), BitHit::Node(node.id));
    }
}

#[test]
fn usac_record_rejects_trailing_bytes_but_embedded_asc_stops_before_following_syntax() {
    let data = [STEREO, &[0x56, 0xe5, 0x00]].concat();
    let mut b = MsbBitReader::new(&data);
    assert_eq!(
        Asc::decode_bits(&mut b)
            .unwrap()
            .to_bytes()
            .unwrap()
            .as_ref(),
        STEREO
    );
    assert_eq!(b.position_bits(), 135);
    for e in [
        Asc::parse(&data).unwrap_err(),
        Asc::decode_exact(data.as_slice()).unwrap_err(),
        Asc::inspect_slice(&data).parsed.unwrap_err(),
    ] {
        assert!(matches!(
            e,
            AACCodecError::Wire(WireCodecError::TrailingBytes(3))
        ));
    }
}

#[test]
fn mutable_outer_fields_cannot_relabel_a_checked_config_or_partially_write_it() {
    fn reject(asc: Asc) {
        assert_eq!(asc.output_sample_rate(), None);
        assert_eq!(asc.output_channels(), None);
        assert_eq!(asc.core_channels(), None);
        assert_eq!(asc.output_samples_per_frame(), None);
        let mut out = MsbBitWriter::new();
        out.write_bits(3, 5).unwrap();
        assert!(asc.encode_bits(&mut out).is_err());
        assert_eq!(out.bits_written(), 3);
    }
    let original = Asc::parse(STEREO).unwrap();
    let lc = Asc::parse(&[0x11, 0x90]).unwrap();
    reject(Asc {
        sampling_frequency: SamplingFrequency::explicit(44100).unwrap(),
        ..original.clone()
    });
    reject(Asc {
        channel_configuration: 1,
        ..original.clone()
    });
    reject(Asc {
        channel_configuration: 8,
        ..original.clone()
    });
    reject(Asc {
        sync_extension_type: Some(1),
        ..original.clone()
    });
    reject(Asc {
        hierarchical_extension: Some(HierarchicalExtension::Sbr(original.sampling_frequency)),
        ..original.clone()
    });
    reject(Asc {
        audio_object_type: AudioObjectType::AACLC,
        ..original
    });
    reject(Asc {
        audio_object_type: AudioObjectType::USAC,
        ..lc
    });
}
