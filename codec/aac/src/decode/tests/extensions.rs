use super::*;

// Consecutive raw data blocks from AudioToolbox HE-AAC at 48 kb/s,
// 44.1 kHz, 9 and 11.8 kHz on separate channels and a shared 17 kHz tone.
pub(super) const HE: [&[u8]; 4] = [
    &[
        0x21, 0x20, 0x03, 0x40, 0x68, 0x1b, 0x77, 0xdb, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00, 0x0d,
        0x18, 0x00, 0x0c, 0x00, 0x38,
    ],
    &[
        0x21, 0x4e, 0xc6, 0xff, 0xff, 0xff, 0xfe, 0x0f, 0x80, 0x00, 0x3b, 0x07, 0xe0, 0x3d, 0x25,
        0x7e, 0xd1, 0x52, 0x9e, 0x89, 0x02, 0x7c, 0xf3, 0xea, 0xdb, 0x9f, 0x46, 0x57, 0xe7, 0xf3,
        0xff, 0xe2, 0x0a, 0xac, 0xc6, 0x7f, 0x64, 0x70, 0xfe, 0xbf, 0x13, 0xcf, 0x10, 0x9e, 0x79,
        0xfe, 0x5f, 0x2f, 0x90, 0x04, 0x86, 0x32, 0x24, 0x1f, 0xe4, 0xbf, 0x23, 0x4d, 0x53, 0x39,
        0xab, 0x34, 0xe6, 0xac, 0xd3, 0x31, 0x4c, 0x36, 0x55, 0x93, 0xb4, 0xf8, 0xa3, 0x8a, 0xf8,
        0xa3, 0x89, 0xf1, 0x0e, 0x27, 0xc9, 0x1c, 0x97, 0xc9, 0x1d, 0x57, 0xd5, 0x1a, 0xdf, 0x5a,
        0x6b, 0x7d, 0x99, 0xb3, 0xf6, 0x66, 0x8f, 0xd1, 0x9a, 0x3f, 0x62, 0x6c, 0x7e, 0x34, 0x66,
        0xc1, 0x9b, 0xc3, 0xdb, 0xc3, 0xdd, 0x05, 0xd6, 0xbe, 0xd0, 0x06, 0x70, 0x90, 0x67, 0x09,
        0x06, 0x7a, 0x80, 0xd7, 0x44, 0x83, 0x0b, 0x4a, 0x0c, 0x2c, 0x24, 0x18, 0x5c, 0xc0, 0xc0,
        0xc0, 0x60, 0x61, 0x21, 0x20, 0xc0, 0xc0, 0x60, 0x73, 0x4c, 0x0c, 0x0c, 0x06, 0x07, 0x32,
        0x50, 0x6d, 0x2c, 0x0c, 0x06, 0x47, 0x59, 0x84, 0x84, 0x84, 0x83, 0x69, 0x6f, 0x93, 0x01,
        0xfd, 0x0f, 0xe8, 0x61, 0x21, 0x3f, 0x29, 0x15, 0x1a, 0xc5, 0xa0, 0x83, 0xf0, 0x1f, 0x8a,
        0x5f, 0x6b, 0x39, 0x15, 0xf4, 0x5a, 0x93, 0x6b, 0xd8, 0xa7, 0x84, 0x8e, 0xff, 0xdd, 0x95,
        0x4a, 0xc5, 0x73, 0xa1, 0x1c, 0x3f, 0xaf, 0xc3, 0xfa, 0xe1, 0x8a, 0xc4, 0xf1, 0xae, 0x33,
        0x6f, 0xb6, 0x5b, 0xed, 0x89, 0xd2, 0x27, 0x99, 0x36, 0x64, 0xd9, 0x97, 0xf7, 0xd7, 0xf7,
        0xd7, 0xf7, 0xda, 0x7d, 0x36, 0x9e, 0xa5, 0x81, 0xc1, 0x70, 0xfd, 0x73, 0xaf, 0xf5, 0xce,
        0xff, 0xdf, 0x3b, 0xff, 0x9e, 0x7e, 0x7f, 0xe6, 0x7e, 0x7f, 0xe6, 0x07, 0xf3, 0x3f, 0x99,
        0xfc, 0xff, 0x98, 0x7f, 0x3f, 0x40, 0x7f, 0x3f, 0xe6, 0x05, 0xfb, 0x10, 0x5f, 0x48, 0x56,
        0x0e, 0x8d, 0xd1, 0xba, 0x30, 0x1d, 0x1b, 0xa3, 0x74, 0x6e, 0x8c, 0x01, 0xff, 0xf1, 0xbf,
        0xfd, 0x30, 0x01, 0xa7, 0x48, 0x5c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x80,
    ],
    &[
        0x21, 0x6b, 0x0f, 0xff, 0xff, 0xfd, 0xff, 0x07, 0xbc, 0x84, 0x85, 0x20, 0x51, 0x08, 0x0c,
        0x44, 0x06, 0x00, 0x6f, 0xed, 0xb5, 0xb6, 0xbd, 0x72, 0x00, 0x03, 0x9e, 0x98, 0x04, 0x88,
        0x00, 0x19, 0xd2, 0x03, 0xee, 0x05, 0x59, 0x70, 0x80, 0x1e, 0xc2, 0x22, 0x50, 0x18, 0x88,
        0x0a, 0x21, 0x01, 0xc8, 0x80, 0xc0, 0x2a, 0xcb, 0x6c, 0xba, 0x24, 0x14, 0x40, 0x26, 0xf9,
        0x44, 0x50, 0x03, 0x49, 0x03, 0x00, 0x0e, 0x5e, 0xaf, 0x47, 0xfe, 0x9b, 0x47, 0x30, 0x04,
        0x0a, 0x1b, 0xc8, 0x74, 0xb7, 0x24, 0x93, 0x5d, 0x02, 0xd3, 0x3b, 0xee, 0xfc, 0xf4, 0xf7,
        0xfe, 0xff, 0xe7, 0xff, 0x7d, 0xff, 0xe5, 0xff, 0xfa, 0x5f, 0xff, 0xa7, 0xff, 0xf5, 0x25,
        0xdf, 0xdb, 0xba, 0x9f, 0xff, 0x81, 0x61, 0x0a, 0xac, 0xc3, 0xfd, 0xbf, 0x03, 0x81, 0x0a,
        0x03, 0x0d, 0x01, 0x41, 0x08, 0x38,
    ],
    &[
        0x21, 0x0b, 0x13, 0xe8, 0x7c, 0xd2, 0x10, 0x30, 0x7f, 0x1a, 0x00, 0x00, 0x1f, 0xc3, 0xe6,
        0x30, 0x81, 0x83, 0xf9, 0x40, 0x0d, 0xe0, 0x5a, 0x69, 0x8f, 0xbc, 0x00, 0x00, 0x00, 0x29,
        0xc1, 0x80, 0x04, 0x00, 0x1a, 0x02, 0x82, 0x10, 0x1c,
    ],
];

pub(super) fn high_efficiency() -> Decoder {
    let asc = AudioSpecificConfig::parse(&[0x13, 0x90]).unwrap();
    Decoder::try_new(&asc)
        .unwrap()
        .with_initial_window_shape(WindowShape::Sine)
}

#[test]
fn sbr_uses_the_same_header_and_predictors_for_inspection_and_pcm() {
    let mut decoder = high_efficiency();
    let mut plain = high_efficiency();
    assert_eq!(decoder.sample_rate(), 22050);
    let first = Bytes::from_static(HE[0]);
    for len in 0..first.len() {
        let err = plain.decode_pcm(first.slice(..len)).unwrap_err();
        let report = decoder.inspect(first.slice(..len));
        assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
        assert!(!report.tree.diagnostics.is_empty());
    }
    assert!(matches!(
        plain.decode_pcm(Bytes::from_static(HE[1])),
        Err(DecodeError::MissingHeader { bit: 2314 })
    ));
    assert_eq!(plain.sample_rate(), 22050);
    for (n, &bytes) in HE.iter().enumerate() {
        let packet = Bytes::from_static(bytes);
        let report = decoder.inspect(packet.clone());
        report.parsed.unwrap();
        check_tree(&report.tree, bytes.len());
        let expected = plain.decode_pcm(packet.clone()).unwrap();
        let frame = decoder.decode_inspected(packet).unwrap();
        let tree = frame.tree.unwrap();
        assert_eq!(frame.pcm, expected);
        assert_eq!(decoder.config().sample_rate(), 22050);
        assert_eq!(decoder.sample_rate(), 44100);
        assert_eq!(decoder.samples_per_frame(), 2048);
        assert_eq!(frame.pcm.len(), 4096);
        assert_eq!(frame.sbr.len(), 2);
        for (i, sbr) in frame.sbr.iter().enumerate() {
            assert_eq!(sbr.channel, i as u8);
            assert!(sbr.coupled);
            assert_eq!(sbr.header, n == 0);
            assert_eq!(sbr.kx, 25);
            assert_eq!(sbr.noise_bands, [25, 36, 55]);
            assert_eq!(sbr.high_bands.len(), 13);
        }
        if n == 0 {
            assert_eq!(frame.sbr[0].bits, 50..154);
            let node = tree.find_by_path("sbr_header.bs_start_freq").unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(13));
            assert_eq!(
                node.desc.semantics.domain,
                Some(wire_codec::ValueDomain::Contextual)
            );
            assert!(node.value_info().is_none());
            for (path, label) in [
                ("extension_type", "EXT_SBR_DATA"),
                ("sbr_header.bs_amp_res", "3 dB"),
                ("sbr_grid[0].bs_frame_class", "FIXFIX"),
                ("sbr_grid[0].bs_freq_res", "High"),
                ("sbr_invf[0].band[0].bs_invf_mode", "Off"),
            ] {
                let field = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
                assert_eq!(field.value_info().unwrap().label, label, "{path}");
            }
            assert_eq!(node.span.start, BitPos::new(7, 0));
            assert_eq!(node.span.end, BitPos::new(7, 4));
            assert_eq!(tree.node_at_bit(BitPos::new(7, 2)), BitHit::Node(node.id));
            assert!(
                node.semantics()
                    .refs()
                    .any(|r| r.citation() == "ISO/IEC 14496-3 §4.6.18.3")
            );
            let sf = tree
                .find_by_path("sbr_envelope[0].envelope[0].band[0].scalefactor")
                .unwrap();
            assert_eq!(sf.role(), FieldRole::Computed);
            assert!(sf.desc.semantics.summary.is_some());
            assert!(
                sf.semantics()
                    .refs()
                    .any(|r| r.citation() == "ISO/IEC 14496-3 §4.6.18")
            );
        }
        // Independently decoded f32le reference. A peak over 1 is
        // intentional: synthesis does not clip or rescale frames.
        if n >= 2 {
            let (power, values) = if n == 2 {
                assert_eq!(frame.sbr[0].envelopes[3].slots, 24..36);
                (
                    165.916798,
                    [-0.22944118, -0.04078467, -0.23420186, 0.40899456],
                )
            } else {
                assert_eq!(frame.sbr[0].envelopes[0].slots, 4..16);
                (
                    292.169367,
                    [-0.403_028_8, -0.17582889, 0.515_840_7, 0.40974402],
                )
            };
            let total = frame.pcm.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
            assert!((total - power).abs() < 0.001, "{total}");
            for (index, value) in [3000, 3001, 3890, 3891].into_iter().zip(values) {
                assert!((frame.pcm[index] - value).abs() < 1e-5);
            }
        }
    }
    decoder.reset();
    assert_eq!(decoder.sample_rate(), 22050);
    assert!(matches!(
        decoder.inspect(Bytes::from_static(HE[1])).parsed,
        Err(DecodeError::MissingHeader { .. })
    ));
}

#[test]
fn nested_extension_budget_does_not_consume_the_following_element() {
    let mut bad = HE[0].to_vec();
    // ID_FIL begins at bit 43. Reduce its four-bit count from 13 to 1.
    bad[5] &= 0xfc;
    bad[6] = (bad[6] & 0x3f) | 0x40;
    let packet = Bytes::from(bad);
    let mut decoder = high_efficiency();
    let report = decoder.inspect(packet.clone());
    assert!(matches!(
        report.parsed,
        Err(DecodeError::Invalid {
            field: "bs_amp_res",
            bit: 55,
            ..
        })
    ));
    assert!(matches!(
        decoder.decode_pcm(packet),
        Err(DecodeError::Invalid { bit: 55, .. })
    ));
    let extension = report.tree.find_by_path("sbr_extension_data").unwrap();
    assert_eq!(extension.span.end, BitPos::new(6, 7));
    assert_eq!(extension.status, NodeStatus::Invalid);
}
// Consecutive HE-AAC v2 access units. AudioToolbox, 32 kb/s, 48 kHz,
// independently generated 440 and 880 Hz tones on the left and right.
const PS: [&[u8]; 3] = [
    &[
        0x00, 0xd0, 0x40, 0x06, 0xed, 0xf6, 0xc1, 0x3c, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0xe0,
        0x95, 0x04, 0x00, 0x0e,
    ],
    &[
        0x00, 0xf2, 0x9d, 0x8d, 0xe0, 0x77, 0x6e, 0xa2, 0x20, 0xb7, 0xd4, 0x43, 0x2a, 0x69, 0x17,
        0x42, 0x97, 0x37, 0xba, 0xc7, 0xde, 0x51, 0xff, 0xec, 0x3a, 0x9e, 0x7e, 0x35, 0x23, 0x77,
        0xff, 0xf5, 0x4e, 0xbf, 0x1d, 0x71, 0xe7, 0x8e, 0x2f, 0x81, 0xe1, 0x71, 0xf1, 0xfa, 0xf1,
        0xe3, 0xf1, 0x78, 0xa1, 0xee, 0x2c, 0x0b, 0xe5, 0xfc, 0x6c, 0x3f, 0x87, 0xe3, 0x40, 0x81,
        0xe1, 0xe0, 0x6f, 0xd2, 0x0e, 0xa7, 0xff, 0x30, 0xee, 0xbb, 0x50, 0xd3, 0xc3, 0x9e, 0xf6,
        0xf9, 0x30, 0xc5, 0x27, 0x3a, 0x6d, 0x66, 0xef, 0x79, 0x7b, 0x7c, 0xb5, 0xeb, 0x90, 0xf5,
        0x82, 0xd4, 0x74, 0x44, 0x90, 0x41, 0x93, 0x80, 0x44, 0x2b, 0x27, 0x5a, 0x8d, 0x4e, 0x32,
        0x71, 0x24, 0x50, 0x45, 0xd5, 0x32, 0x16, 0xa9, 0xb2, 0xac, 0x99, 0x0b, 0x92, 0x76, 0x56,
        0x85, 0xbc, 0xaa, 0x9a, 0x4b, 0x38, 0xde, 0xd4, 0x8d, 0x5d, 0xe8, 0xf9, 0xdd, 0x1f, 0xc7,
        0xa3, 0xf8, 0xf4, 0x74, 0x7d, 0xed, 0x1f, 0x7a, 0xbe, 0xb2, 0xbe, 0xb2, 0xbd, 0xe2, 0xc8,
        0x2c, 0x82, 0xc8, 0x2f, 0xfe, 0x8c, 0x3c, 0x9b, 0x77, 0x66, 0x41, 0xf6, 0x50, 0x3a, 0x39,
        0xf1, 0xb2, 0xf7, 0x24, 0x27, 0xdc, 0x12, 0x8d, 0xca, 0x73, 0x7e, 0xe7, 0x1f, 0xbe, 0xa1,
        0xc8, 0x4e, 0x00, 0xe4, 0xc9, 0xc4, 0xea, 0xb9, 0x8a, 0x56, 0xc9, 0xf4, 0xb1, 0x8a, 0x50,
        0xd9, 0x3e, 0xc7, 0x34, 0xb7, 0x3c, 0x6a, 0xe3, 0xb3, 0x9b, 0x33, 0x31, 0x73, 0x4e, 0xff,
        0x6e, 0xfc, 0xc0, 0x3d, 0xa3, 0x78, 0x7e, 0xfb, 0x60, 0x9e, 0x08, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x70, 0x7c, 0x06, 0xcc, 0x8b, 0xd4, 0x67, 0xfb, 0xff, 0xb9, 0x90, 0x20, 0x02, 0xff,
        0x5b, 0xfe, 0xd8, 0x00, 0x00, 0x07,
    ],
    &[
        0x01, 0x20, 0xd5, 0x98, 0xd4, 0x54, 0x1d, 0x88, 0x22, 0x2a, 0x3b, 0xf0, 0xc7, 0xad, 0xee,
        0x1d, 0x6f, 0xc7, 0xff, 0xf0, 0x06, 0x41, 0x6e, 0x1e, 0x5f, 0xf1, 0xf1, 0xf0, 0x31, 0xe2,
        0xd8, 0xb3, 0x33, 0x01, 0x19, 0x62, 0x65, 0x8b, 0x1a, 0xef, 0x5c, 0xed, 0xca, 0x8d, 0x05,
        0x34, 0xee, 0x0b, 0xf3, 0x51, 0x52, 0xa5, 0xee, 0x53, 0xc0, 0x00, 0x7c, 0xa4, 0xbe, 0x36,
        0x28, 0x00, 0x69, 0x2e, 0x62, 0x82, 0xcd, 0x3c, 0x46, 0x92, 0xe6, 0x28, 0x36, 0x81, 0x5b,
        0xae, 0x52, 0x00, 0x1a, 0x4b, 0xe6, 0x8d, 0x39, 0xd8, 0x91, 0x55, 0x48, 0x14, 0x80, 0x69,
        0x02, 0x05, 0x20, 0x6f, 0x12, 0xdf, 0x6c, 0x13, 0xcb, 0xc9, 0x24, 0x4e, 0xa0, 0x00, 0x00,
        0x54, 0x90, 0x00, 0x00, 0x00, 0x40, 0x38, 0x7a, 0x17, 0xa4, 0xcf, 0x3f, 0xff, 0x13, 0xfa,
        0x41, 0x29, 0xa2, 0xbb, 0xbd, 0x00, 0x00, 0xe0,
    ],
];

fn explicit(aot: u64, channels: u64, rate: u64, output: u64) -> AudioSpecificConfig {
    let mut w = MsbBitWriter::new();
    for (n, v) in [
        (5, aot),
        (4, rate),
        (4, channels),
        (4, output),
        (5, 2),
        (3, 0),
    ] {
        put(&mut w, n, v);
    }
    w.byte_align_zero();
    AudioSpecificConfig::parse(&w.into_bytes()).unwrap()
}

#[test]
fn declared_sbr_can_start_with_core_audio_until_a_header_arrives() {
    // Drop the entire FIL at bit 2303, append ID_END=7 and align.
    let core = Bytes::from([&HE[1][..288], &[0xc0]].concat());
    let packet = Bytes::from_static(HE[1]);
    for output in [4, 7] {
        let asc = explicit(5, 2, 7, output);
        let mut reference = Decoder::try_new(&asc).unwrap();
        let mut decoder = Decoder::try_new(&asc).unwrap();
        let mut seek = Decoder::try_new(&asc)
            .unwrap()
            .with_sbr_startup(SbrStartup::RequireHeader);
        assert!(matches!(
            seek.decode_pcm(packet.clone()),
            Err(DecodeError::MissingHeader { bit: 2314 })
        ));
        assert!(matches!(
            seek.inspect(packet.clone()).parsed,
            Err(DecodeError::MissingHeader { bit: 2314 })
        ));
        for _ in 0..2 {
            let frame = decoder.decode_inspected(packet.clone()).unwrap();
            let expected = reference.decode_pcm(core.clone()).unwrap();
            assert_eq!(frame.pcm, expected);
            assert_eq!(frame.pcm.len(), if output == 4 { 4096 } else { 2048 });
            assert!(frame.sbr.is_empty());
            assert_eq!(
                frame.pending_sbr,
                [PendingSbr {
                    channels: 0..2,
                    bits: 2310..2382
                }]
            );
            let tree = frame.tree.unwrap();
            check_tree(&tree, packet.len());
            let node = tree.find_by_path("unresolved_sbr_data").unwrap();
            assert_eq!(node.span.start.to_wire_bits(), 2315);
            assert_eq!(node.span.end.to_wire_bits(), 2382);
            assert!(tree.find_by_path("sbr_grid[0]").is_none());
        }
        for (index, data) in HE[..2].iter().enumerate() {
            let frame = decoder.decode(Bytes::from_static(data)).unwrap();
            assert_eq!(
                frame.pcm,
                reference.decode_pcm(Bytes::from_static(data)).unwrap()
            );
            assert_eq!(frame.sbr.len(), 2);
            assert!(frame.pending_sbr.is_empty());
            assert!(frame.sbr.iter().all(|ext| ext.header == (index == 0)));
        }
    }
}

#[test]
fn pending_mono_sbr_reserves_stereo_without_claiming_ps_data() {
    let mut packet = PS[0].to_vec();
    packet[5] &= !0x80; // No header yet.
    let asc = AudioSpecificConfig::parse(&[0x14, 0x00, 0x06, 0x04, 0, 0, 0, 0, 0x56, 0xe5, 0xa8])
        .unwrap();
    let mut decoder = Decoder::try_new(&asc).unwrap();
    let first = decoder.decode(packet.clone().into()).unwrap();
    assert_eq!(decoder.channels(), 2);
    assert_eq!(first.profile, OutputProfile::He);
    assert_eq!(first.pcm.len(), 4096);
    assert!(first.pcm.as_chunks::<2>().0.iter().all(|p| p[0] == p[1]));
    assert_eq!(first.pending_sbr[0].channels, 0..1);
    assert!(first.sbr.is_empty());
    // The same PCE and SBR rate, followed by syncExtensionType 0x548 and psPresentFlag=0.
    let mono =
        AudioSpecificConfig::parse(&[0x14, 0, 0x06, 0x04, 0, 0, 0, 0, 0x56, 0xe5, 0xad, 0x48, 0])
            .unwrap();
    let mut mono = Decoder::try_new(&mono).unwrap();
    assert_eq!(mono.decode_pcm(packet.clone().into()).unwrap().len(), 2048);
    assert_eq!(mono.channels(), 1);
    let mut configured = Decoder::try_new(&explicit(29, 1, 6, 3)).unwrap();
    let mut implicit = Decoder::try_new(&explicit(5, 1, 6, 3)).unwrap();
    for data in [packet.as_slice(), PS[0], PS[1]] {
        let bytes = Bytes::copy_from_slice(data);
        assert_eq!(
            configured.decode_pcm(bytes.clone()).unwrap(),
            implicit.decode_pcm(bytes).unwrap()
        );
    }
    assert_eq!(implicit.channels(), 2);
}

#[test]
fn declared_sbr_still_requires_differential_history_and_complete_input() {
    let mut decoder = Decoder::try_new(&explicit(5, 2, 7, 4)).unwrap();
    let mut differential = HE[0].to_vec();
    differential[9] |= 2; // bs_df_env[0] at bit 78 needs a previous envelope.
    assert!(matches!(
        decoder.decode_pcm(differential.into()),
        Err(DecodeError::MissingHeader { bit: 86 })
    ));
    let packet = Bytes::from_static(HE[1]);
    for len in 0..packet.len() {
        let short = packet.slice(..len);
        let error = decoder.decode_pcm(short.clone()).unwrap_err();
        let traced = decoder.inspect(short).parsed.unwrap_err();
        assert_eq!(traced.to_string(), error.to_string(), "length {len}");
        assert_eq!(decoder.frame_index, 0);
    }
}

#[test]
fn parametric_stereo_requires_a_mono_core_in_indexed_and_program_layouts() {
    // AOT 29, 24 -> 48 kHz, channelConfiguration 0, AAC-LC PCE, front SCE tag 0.
    let raw = [0xeb, 0x01, 0x88, 0x02, 0xc2, 0, 0, 0, 0];
    let asc = AudioSpecificConfig::parse(&raw).unwrap();
    assert_eq!(asc.to_bytes().unwrap().as_ref(), raw);
    let mut program = Decoder::try_new(&asc).unwrap();
    let mut indexed = Decoder::try_new(&explicit(29, 1, 6, 3)).unwrap();
    assert_eq!(program.config().layout(), 0);
    assert_eq!(program.config().channels(), 1);
    assert_eq!(program.channels(), 2);
    for data in PS {
        let packet = Bytes::from_static(data);
        assert_eq!(
            program.decode_pcm(packet.clone()).unwrap(),
            indexed.decode_pcm(packet).unwrap()
        );
    }

    // A front CPE, a lone LFE, or indexed stereo cannot drive PS.
    for bytes in [
        [0xeb, 0x01, 0x88, 0x02, 0xc2, 0, 0, 0x10, 0],
        [0xeb, 0x01, 0x88, 0x02, 0xc0, 0, 0x80, 0, 0],
    ] {
        let config = AudioSpecificConfig::parse(&bytes).unwrap();
        assert!(LcConfig::try_from(&config).is_err());
    }
    assert!(LcConfig::try_from(&explicit(29, 2, 6, 3)).is_err());
}

#[test]
fn sbr_limiter_and_ps_extension_codes_stay_in_the_nested_fill_budget() {
    // PS[0] with bs_header_extra_2, three bytes of SBR extension data
    // and one PS extension byte. The FIL count now uses its escape byte.
    use wire_codec::ValueStatus;

    for (extension, label, status) in [
        (0, "IPD/OPD", ValueStatus::Assigned),
        (0xc0, "Reserved", ValueStatus::Reserved),
    ] {
        let packet = Bytes::from(vec![
            0x00, 0xd0, 0x40, 0x06, 0xf0, 0x1d, 0xf6, 0xc1, 0xbd, 0xb0, 0x40, 0x00, 0x00, 0x00,
            0x00, 0x03, 0x82, 0x74, 0x91, extension, 0x0e,
        ]);
        let asc = explicit(29, 1, 6, 3);
        let pcm = Decoder::try_new(&asc)
            .unwrap()
            .decode_pcm(packet.clone())
            .unwrap();
        let frame = Decoder::try_new(&asc)
            .unwrap()
            .decode_inspected(packet.clone())
            .unwrap();
        assert_eq!(frame.pcm, pcm);
        let tree = frame.tree.unwrap();
        check_tree(&tree, packet.len());
        for (field, schema, expected) in [
            ("bs_limiter_bands", "bs_header_extra2", "1.2 bands/octave"),
            ("bs_limiter_gains", "bs_header_extra2", "+3 dB"),
            ("ps_extension_id", "parametric_stereo", label),
        ] {
            let node = tree.find_by_path(field).unwrap();
            assert_eq!(node.desc.key, format!("codec-aac/{schema}@1.{field}"));
            assert_eq!(node.value_info().unwrap().label, expected);
        }
        let id = tree.find_by_path("ps_extension_id").unwrap();
        assert_eq!(id.value, SyntaxValue::UInt(u64::from(extension >> 6)));
        assert_eq!(id.value_info().unwrap().status, status);
        assert_eq!(tree.find_by_path("enable_ipdopd").is_some(), extension == 0);
    }
}

#[test]
fn explicit_and_implicit_parametric_stereo_have_the_same_pcm_and_source_ranges() {
    let mut configured = Decoder::try_new(&explicit(29, 1, 6, 3)).unwrap();
    let mut implicit =
        Decoder::try_new(&AudioSpecificConfig::parse(&[0x13, 0x08]).unwrap()).unwrap();
    assert_eq!(configured.config().channels(), 1);
    assert_eq!(configured.channels(), 2);
    assert_eq!(configured.sample_rate(), 48000);
    assert_eq!(configured.samples_per_frame(), 2048);
    assert_eq!(implicit.channels(), 1);
    assert_eq!(implicit.sample_rate(), 24000);
    for (n, &bytes) in PS.iter().enumerate() {
        let packet = Bytes::from_static(bytes);
        let reference = configured.decode_pcm(packet.clone()).unwrap();
        let frame = implicit.decode_inspected(packet).unwrap();
        let tree = frame.tree.unwrap();
        check_tree(&tree, bytes.len());
        assert_eq!(frame.pcm, reference);
        assert_eq!(frame.pcm.len(), 4096);
        assert_eq!(implicit.channels(), 2);
        assert_eq!(implicit.sample_rate(), 48000);
        assert_eq!(frame.channels.len(), 1);
        assert_eq!(frame.sbr.len(), 1);
        let sbr = &frame.sbr[0];
        assert_eq!(sbr.envelopes[0].noise.len(), sbr.noise_bands.len() - 1);
        let ps = sbr.ps.as_ref().unwrap();
        assert_eq!(ps.envelopes[0].slots, 0..32);
        if n == 0 {
            assert!(ps.header);
            assert_eq!(ps.bits, 127..134);
            let flag = tree.find_by_path("ps_data.enable_ps_header").unwrap();
            assert_eq!(flag.span.start, BitPos::new(15, 7));
            assert_eq!(flag.value, SyntaxValue::Bool(true));
        }
        if n == 1 {
            assert!(ps.header);
            let extension = tree.find_by_path("bs_extension_id").unwrap();
            assert_eq!(extension.value_info().unwrap().label, "EXTENSION_ID_PS");
            for (path, label) in [
                ("ps_data.iid_mode", "Coarse, 20 bands"),
                ("ps_data.icc_mode", "Mode A, 20 bands"),
            ] {
                let field = tree.find_by_path(path).unwrap();
                assert_eq!(field.value_info().unwrap().label, label);
                let table = field.desc.semantics.values.unwrap();
                assert_eq!(
                    table.lookup(6).unwrap().status,
                    wire_codec::ValueStatus::Reserved
                );
                assert!(table.lookup(8).is_none());
            }
        }
        if n == 2 {
            // The modes are inherited, so this frame has no new mode bits.
            assert!(!ps.header);
            assert!(tree.find_by_path("ps_data.iid_mode").is_none());
            assert!(tree.find_by_path("ps_data.icc_mode").is_none());
            assert_eq!(ps.bits, 904..1013);
            assert_eq!(ps.iid_mode, Some(1));
            assert_eq!(ps.icc_mode, Some(1));
            assert_eq!(ps.envelopes[0].iid_db[4..7], [25., 7., -25.]);
            assert_eq!(ps.envelopes[0].icc[4..7], [0.36764, -0.589, 0.36764]);
            // FFmpeg f32le: two different reconstructed channels.
            let power = frame.pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>();
            assert!((power - 59.266965).abs() < 0.001, "{power}");
            for (i, value) in [
                (3000, -0.29194289),
                (3001, -0.02730456),
                (3890, -0.25295404),
                (3891, -0.17857517),
            ] {
                assert!((f64::from(frame.pcm[i]) - value).abs() < 1e-5);
            }
        }
    }
    implicit.reset();
    assert_eq!(implicit.channels(), 1);
}

#[test]
fn extension_rate_is_checked_against_the_coded_core() {
    for (aot, layout, rate, output, expected) in [
        (5, 2, 7, 4, Ok((44100, 2048))),
        (5, 2, 7, 7, Ok((22050, 1024))),
        (5, 2, 7, 3, Err(LcConfigError::SampleRate)),
        (29, 2, 6, 3, Err(LcConfigError::Profile)),
    ] {
        let cfg = LcConfig::try_from(&explicit(aot, layout, rate, output));
        assert_eq!(
            cfg.map(|v| (v.output_sample_rate(), v.output_samples_per_frame())),
            expected
        );
    }
}
#[test]
fn sbr_crc_covers_header_through_fill_bits_and_no_other_payload() {
    // HE[0] with a type-14 extension and five alignment bits. The independent
    // polynomial remainder of the 98 bits at [64, 162) modulo 0x633 is 0x203.
    const PROTECTED: &[u8] = &[
        0x21, 0x20, 0x03, 0x40, 0x68, 0x1b, 0xba, 0x03, 0xf6, 0xc0, 0x21, 0x00, 0x00, 0x00, 0x00,
        0x03, 0x46, 0x00, 0x03, 0x00, 0x38,
    ];
    let out = high_efficiency()
        .decode_inspected(Bytes::from_static(PROTECTED))
        .unwrap();
    let tree = out.tree.unwrap();
    check_tree(&tree, PROTECTED.len());
    let node = tree.find_by_path("bs_sbr_crc_bits").unwrap();
    assert_eq!(node.span.start, BitPos::new(6, 6));
    assert_eq!(node.span.wire_bits(), 10);
    assert_eq!(node.value, SyntaxValue::UInt(0x203));
    let mut gold = high_efficiency();
    assert_eq!(out.pcm, gold.decode_pcm(Bytes::from_static(HE[0])).unwrap());
    let mut cold = PROTECTED.to_vec();
    cold[8] ^= 0x80; // Clear bs_header_flag without updating the CRC.
    let mut decoder = Decoder::try_new(&explicit(5, 2, 7, 4)).unwrap();
    assert!(matches!(
        decoder.decode_pcm(cold.clone().into()),
        Err(DecodeError::Checksum { bit: 54, .. })
    ));
    assert_eq!(decoder.frame_index, 0);
    cold[6..8].copy_from_slice(&[0xbb, 0xe8]); // CRC-10 over bits [64, 162).
    let frame = decoder.decode_inspected(cold.into()).unwrap();
    check_tree(&frame.tree.unwrap(), PROTECTED.len());
    assert!(frame.sbr.is_empty());
    for (offset, mask) in [(7, 1), (20, 0x40)] {
        let mut damaged = PROTECTED.to_vec();
        damaged[offset] ^= mask;
        let packet = Bytes::from(damaged);
        let mut decoder = high_efficiency();
        let plain = decoder.decode_pcm(packet.clone()).unwrap_err();
        assert!(matches!(plain, DecodeError::Checksum { bit: 54, .. }));
        let traced = decoder.inspect(packet);
        assert_eq!(plain.to_string(), traced.parsed.unwrap_err().to_string());
        let field = traced.tree.find_by_path("bs_sbr_crc_bits").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(traced.tree.diagnostics[0].span, node.span);
        assert_eq!(decoder.frame_index, 0);
    }
    // Increase the FIL length by one and insert an extra zero extension.
    let mut mixed = HE[0].to_vec();
    mixed[6] = (mixed[6] & 0x3f) | 0x80;
    mixed.insert(19, 0);
    let traced = high_efficiency().inspect(Bytes::from(mixed));
    assert!(matches!(
        traced.parsed,
        Err(DecodeError::Invalid {
            field: "extension_type",
            bit: 50,
            ..
        })
    ));
    assert_eq!(
        traced.tree.find_by_path("extension_type").unwrap().status,
        NodeStatus::Invalid
    );
}
