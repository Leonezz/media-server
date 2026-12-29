use std::num::NonZeroU8;

use super::*;
use crate::head::{AmbisonicsLayout, Q7_8Db};

// FFmpeg libopus, 10 ms VoIP at 24 kbit/s. The 440 Hz and 11 kHz
// input tones exercise both sides of the 8 kHz crossover.
pub(super) const HYBRID: &[u8] = &[
    112, 129, 167, 194, 83, 21, 95, 51, 17, 247, 220, 58, 114, 38, 32, 68, 217, 97, 130, 25, 90,
    212, 80, 83, 252, 244, 121, 130, 145, 28, 203, 152, 211, 211, 103, 252, 200, 250, 21,
];

// An independently encoded narrowband 10 ms SILK packet.
const NARROW: &[u8] = &[
    0, 0x83, 0xca, 0xbc, 0xc3, 0xe9, 0x95, 0xda, 0xd5, 0xa3, 0xd8, 0x4d, 0x48,
];

fn mono() -> Decoder {
    Decoder::new(&OpusHead::mono_48k(0)).unwrap()
}

#[test]
fn short_celt_bands_report_the_signed_unit_coefficients() {
    // First 2.5 ms of a 440 Hz tone at 48 kHz, encoded by FFmpeg libopus
    // with -application lowdelay -frame_duration 2.5 -b:a 64k -vbr off.
    let packet = Bytes::from_static(&[
        0xe0, 0x73, 0xf6, 0x70, 0x46, 0x04, 0xc8, 0x84, 0xa4, 0x74, 0x6d, 0x82, 0x10, 0x93, 0xea,
        0xb1, 0x61, 0x9e, 0x3a, 0x81,
    ]);
    let report = mono().inspect(packet.clone(), InspectOptions::default());
    assert_eq!(report.parsed.unwrap(), mono().decode(packet).unwrap());
    for (band, code, label) in [(0, 1, "Negative"), (1, 0, "Positive")] {
        let path = format!("raw_bits.spectral_shape[{band}].sign");
        let node = report.tree.find_by_path(&path).unwrap();
        assert_eq!(node.desc.key, "codec-opus/celt_symbols@1.sign");
        assert_eq!(node.value, wire_codec::SyntaxValue::UInt(code));
        assert_eq!(node.value_info().unwrap().label, label);
    }
}

#[test]
fn missing_and_present_frames_share_one_packet_clock() {
    for (bytes, missing, real) in [
        (&[0xfa, 0, 0xff, 0xfe][..], 0, 1),
        (&[0xfa, 2, 0xff, 0xfe], 1, 0),
        (&[0xfb, 0x83, 2, 0, 0xff, 0xfe, 0xff, 0xfe], 1, 2),
    ] {
        let bytes = Bytes::copy_from_slice(bytes);
        let inspected = mono().inspect(bytes.clone(), InspectOptions::default());
        let decoded = mono().decode(bytes.clone()).unwrap();
        assert_eq!(inspected.parsed.unwrap(), decoded);
        assert_eq!(decoded.missing.len(), 1);
        let gap = &decoded.missing[0];
        assert_eq!(gap.index, missing);
        assert!(gap.bytes.is_empty());
        assert_eq!(gap.samples, missing * 960..(missing + 1) * 960);
        assert_eq!(decoded.gaps(), std::slice::from_ref(&gap.samples));
        let frame = decoded.frames.iter().find(|f| f.index == real).unwrap();
        assert_eq!(frame.samples, real * 960..(real + 1) * 960);
        let node = inspected
            .tree
            .find_by_path(&format!("frames[{real}].symbols"))
            .unwrap();
        assert_eq!(node.span.byte_range(), frame.bytes);
        let pcm = mono().decode_pcm(bytes).unwrap();
        assert!(pcm.frames.is_empty());
        assert_eq!(pcm.final_range, decoded.final_range);
        assert_eq!(pcm.samples, decoded.samples);
        assert_eq!(pcm.missing, decoded.missing);
    }
}

#[test]
fn a_one_byte_coded_frame_keeps_time_without_inventing_symbols() {
    for toc in [0x08, 0x70, 0xf8] {
        let report = mono().inspect(Bytes::from(vec![toc, 0]), InspectOptions::default());
        let packet = report.parsed.unwrap();
        assert!(packet.frames.is_empty());
        assert_eq!(packet.missing[0].bytes, 1..2);
        assert_eq!(packet.missing[0].samples, 0..packet.samples.len());
        assert_eq!(packet.final_range, 0);
        assert!(
            report
                .tree
                .find_by_path("frames.symbols.range_coded")
                .is_none()
        );
    }
}

#[test]
fn trailing_redundancy_keeps_the_celt_overlap_on_a_switch_to_hybrid() {
    // Two-byte trailing redundancy. Anchors are measured with libopus float.
    let mut decoder = mono();
    let mut low = vec![0x08];
    low.extend([0; 20]);
    let packet = decoder.decode(low.into()).unwrap();
    let transition = packet.frames[0].transition.as_ref().unwrap();
    assert_eq!(transition.position, TransitionPosition::End);
    assert_eq!(transition.entropy.bytes, 2);
    let hybrid = decoder.decode(Bytes::from_static(HYBRID)).unwrap();
    for (i, expected) in [
        (0, 0.0031715627),
        (43, -0.01557898),
        (59, -0.06732142),
        (62, -0.07855104),
    ] {
        assert!(
            (hybrid.samples[i] - expected).abs() < 2e-4,
            "sample {i}: {}",
            hybrid.samples[i]
        );
    }
}

fn mapped(mapping: OpusChannelMapping) -> OpusHead {
    OpusHead {
        output_channel_count: NonZeroU8::new(4).unwrap(),
        channel_mapping: mapping,
        output_gain: Q7_8Db(-6 * 256),
        ..OpusHead::mono_48k(0)
    }
}

fn pair(second: &[u8]) -> Bytes {
    // Appendix B length follows the first TOC, no delimiter on the last stream.
    let mut bytes = vec![NARROW[0], (NARROW.len() - 1) as u8];
    bytes.extend_from_slice(&NARROW[1..]);
    bytes.extend_from_slice(second);
    bytes.into()
}

#[test]
fn acn_projection_and_explicit_channel_maps_use_the_declared_gain_and_order() {
    use ChannelMapEntry::{DecodedChannel as Index, Silence};
    let layout = AmbisonicsLayout {
        order: 1,
        non_diegetic_stereo: false,
    };
    let stream_count = NonZeroU8::new(2).unwrap();
    let input = pair(HYBRID);
    let first = mono().decode(Bytes::from_static(NARROW)).unwrap();
    let second = mono().decode(Bytes::from_static(HYBRID)).unwrap();
    assert_eq!(first.final_range, 0x0544_0776);
    let map = vec![Index(1), Silence, Index(0), Index(1)];
    let projection = OpusChannelMapping::Family3ProjectionAmbisonics {
        layout,
        stream_count,
        coupled_count: 0,
        demixing_matrix_q15: vec![16384, 0, -16384, 8192, 0, 16384, 16384, 8192],
    };
    for mapping in [
        OpusChannelMapping::Family2Ambisonics {
            layout,
            stream_count,
            coupled_count: 0,
            mapping: map.clone(),
        },
        OpusChannelMapping::Family255Discrete {
            stream_count,
            coupled_count: 0,
            mapping: map,
        },
        projection,
    ] {
        let head = mapped(mapping);
        let mut decoder = Decoder::new(&head).unwrap();
        let report = decoder.inspect(input.clone(), InspectOptions::default());
        assert!(report.tree.diagnostics.is_empty());
        let packet = decoder.decode(input.clone()).unwrap();
        assert_eq!(report.parsed.unwrap(), packet);
        assert_eq!(packet.final_range, first.final_range ^ second.final_range);
        assert_eq!(packet.frames[1].toc_offset, NARROW.len() + 1);
        assert_eq!(packet.samples.len(), 4 * 480);
        for (i, row) in packet.samples.as_chunks::<4>().0.iter().enumerate() {
            let a = first.samples[i];
            let b = second.samples[i];
            let expected = if head.channel_mapping.family() == 3 {
                [a * 0.5, b * 0.5, (b - a) * 0.5, (a + b) * 0.25]
            } else {
                [b, 0., a, b]
            };
            for (&actual, sample) in row.iter().zip(expected) {
                assert!((actual - sample * 10_f32.powf(-6. / 20.)).abs() < 1e-7);
            }
        }
    }
}

#[test]
fn a_failed_second_stream_does_not_advance_the_first_one() {
    let head = mapped(OpusChannelMapping::Family255Discrete {
        stream_count: NonZeroU8::new(2).unwrap(),
        coupled_count: 0,
        mapping: vec![ChannelMapEntry::DecodedChannel(0); 4],
    });
    let mut decoder = Decoder::new(&head).unwrap();
    let mut reference = Decoder::new(&head).unwrap();
    for _ in 0..2 {
        // Different stream durations invalidate the entire access unit.
        assert!(decoder.decode(pair(&[0xf8, 0xff, 0xfe])).is_err());
        let sample = decoder.decode(pair(&[0x00])).unwrap();
        assert_eq!(sample, reference.decode(pair(&[0x00])).unwrap());
        assert_eq!(sample.missing.len(), 1);
        assert!(!sample.missing[0].affects_output);
        assert!(sample.gaps().is_empty());
    }
}

#[test]
fn syntax_and_history_omit_output_work_and_cancel_without_advancing_any_stream() {
    let mut decoder = mono();
    let input = Bytes::from_static(HYBRID);
    let full = decoder.inspect(input.clone(), InspectOptions::default());
    let syntax = decoder.inspect_syntax(input.clone(), InspectOptions::default(), &mut || false);
    syntax.parsed.unwrap();
    assert_eq!(syntax.tree.nodes.len(), full.tree.nodes.len());
    for (a, b) in syntax.tree.nodes.iter().zip(&full.tree.nodes) {
        assert_eq!((a.span, &a.value, a.status), (b.span, &b.value, b.status));
    }
    let mut checks = 0;
    let packet = Bytes::from_static(&[0xfb, 3, 0xff, 0xfe, 0xff, 0xfe, 0xff, 0xfe]);
    let cancelled = decoder.decode_with(packet.clone(), DecodeMode::Pcm, &mut || {
        checks += 1;
        checks == 3
    });
    assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
    let history = decoder
        .decode_with(input.clone(), DecodeMode::History, &mut || false)
        .unwrap();
    let mut reference = mono();
    let decoded = reference.decode(input.clone()).unwrap();
    assert_eq!(history.final_range, decoded.final_range);
    assert!(history.frames.is_empty() && history.samples.is_empty());
    assert_eq!(
        decoder.decode(input.clone()).unwrap(),
        reference.decode(input).unwrap()
    );
    let limited = decoder
        .decode_with(
            packet.clone(),
            DecodeMode::Analysis {
                frames_per_stream: 1,
            },
            &mut || false,
        )
        .unwrap();
    let all = reference.decode(packet).unwrap();
    assert_eq!(limited.frames, all.frames[..1]);
    assert_eq!(limited.omitted_frames, 2);
    assert_eq!(limited.samples, all.samples);
    assert_eq!(limited.final_range, all.final_range);
}

#[test]
fn a_redundancy_length_cannot_relabel_consumed_silk_as_a_transition() {
    use wire_codec::{BitHit, NodeStatus, SyntaxValue};

    // Synthetic Hybrid frame declaring a 70-byte redundant tail after
    // SILK has already advanced well beyond the implied split point.
    let mut bytes = vec![
        96, 70, 227, 142, 248, 252, 186, 10, 100, 124, 29, 68, 211, 23, 228, 161, 156, 103, 227,
        24, 109, 255, 158, 148, 2, 52, 247, 5, 196, 172, 23, 75, 214, 140, 48, 165, 54, 110, 240,
        60, 235, 138, 171, 245, 123, 163, 157, 183, 10, 185, 212, 170, 239, 128, 144, 68, 161, 37,
        60, 18, 49, 232, 59, 143, 205, 124, 64,
    ];
    bytes.resize(91, 0);
    let input = Bytes::from(bytes);
    let report = mono().inspect(input.clone(), InspectOptions::default());
    for result in [report.parsed, mono().decode(input)] {
        let DecodeError::Frame {
            stream: 0,
            frame: 0,
            source,
        } = result.unwrap_err()
        else {
            panic!("expected a frame error")
        };
        assert!(matches!(
            *source,
            DecodeError::Invalid("redundancy overlaps the main frame")
        ));
    }
    let field = report
        .tree
        .find_by_path("transition[0].redundancy_size_minus_2")
        .unwrap();
    assert_eq!(field.value, SyntaxValue::UInt(68));
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.byte_range(), 66..67);
    assert_eq!(
        report.tree.node_at_bit(field.span.start),
        BitHit::Node(field.id)
    );
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == field.id && d.span == field.span)
    );
    assert!(
        report
            .tree
            .find_by_path("termination_and_padding")
            .is_none()
    );
}

#[test]
fn decode_trace_nodes_expose_silk_celt_range_and_switch_semantics() {
    let hybrid_report = mono().inspect(Bytes::from_static(HYBRID), InspectOptions::default());
    assert!(hybrid_report.parsed.is_ok());

    for (path, expected_citation) in [
        ("silk_channel_header[0].vad_flag", "RFC 6716 §4.2.3"),
        ("silk_frame[0].frame_type", "RFC 6716 §4.2.7.3"),
        ("silk_frame[0].gain_msb", "RFC 6716 §4.2.7.4"),
        ("silk_frame[0].nlsf_stage1_index", "RFC 6716 §4.2.7.5.1"),
        ("silk_frame[0].rate_level", "RFC 6716 §4.2.7.8.1"),
        ("celt_header[0].transient", "RFC 6716 §4.3.1"),
        ("celt_header[0].intra", "RFC 6716 §4.3.2.1"),
        ("coarse_energy[17].energy_residual", "RFC 6716 §4.3.2.1"),
        ("celt_allocation[0].spread", "RFC 6716 §4.3.4.3"),
        (
            "symbols.spectral_shape[18].pvq_codeword[0]",
            "RFC 6716 §4.3.4.2",
        ),
        (
            "raw_bits.spectral_shape[18].pvq_codeword",
            "RFC 6716 §4.3.4.2",
        ),
        ("raw_bits", "RFC 6716 §4.1.4"),
    ] {
        let node = hybrid_report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in hybrid tree"));
        let sem = node.semantics();
        assert!(sem.field.semantics.summary.is_some(), "{path}");
        let mut refs = sem.refs();
        let table = match path {
            "silk_frame[0].frame_type" => Some("RFC 6716 Table 10"),
            "silk_frame[0].rate_level" => Some("RFC 6716 Table 46"),
            "celt_allocation[0].spread" => Some("RFC 6716 Table 59"),
            _ => None,
        };
        if let Some(table) = table {
            assert_eq!(refs.next().unwrap().citation(), table, "{path}");
            assert!(node.value_info().is_some(), "{path}");
        }
        assert_eq!(refs.next().unwrap().citation(), expected_citation, "{path}");
    }
    assert_eq!(
        hybrid_report
            .tree
            .find_by_path("coarse_energy[17].energy_residual")
            .unwrap()
            .desc
            .unit,
        Some("6 dB")
    );

    let silence_report = mono().inspect(
        Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        InspectOptions::default(),
    );
    assert!(silence_report.parsed.is_ok());
    let silence_node = silence_report
        .tree
        .find_by_path("celt_header[0].silence")
        .unwrap();
    assert_eq!(
        silence_node.semantics().refs().next().unwrap().citation(),
        "RFC 6716 §4.3"
    );

    let mut low = vec![0x08];
    low.extend([0; 20]);
    let switch_report = mono().inspect(Bytes::from(low), InspectOptions::default());
    assert!(switch_report.parsed.is_ok());
    let position = switch_report
        .tree
        .find_by_path("transition[0].redundancy_position")
        .unwrap();
    assert_eq!(position.value, wire_codec::SyntaxValue::Bool(false));
    assert_eq!(position.value_info().unwrap().label, "End");
    assert_eq!(
        position
            .desc
            .semantics
            .values
            .unwrap()
            .lookup(1)
            .unwrap()
            .label,
        "Beginning"
    );
    for path in ["transition[0].redundancy_position", "redundant_celt"] {
        let node = switch_report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in transition tree"));
        let sem = node.semantics();
        assert!(sem.field.semantics.summary.is_some(), "{path}");
        assert_eq!(
            sem.refs().next().unwrap().citation(),
            "RFC 6716 §4.5",
            "{path}"
        );
    }
}
