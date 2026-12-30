use super::*;
use crate::toc::OpusToc;

// Locally encoded single-frame Opus packets (TOC included). NB10 and MB10
// use 177/237 Hz tones with a common 503 Hz component. WB20 is a 16 kb/s
// FFmpeg voip encode. MB40 is a tone with noise and in-band FEC. Reference
// PCM anchors and final ranges were measured using libopus 1.6.1.
const NB10_FIRST: &[u8] = &[
    0x00, 0x83, 0xca, 0xbc, 0xc3, 0xe9, 0x95, 0xda, 0xd5, 0xa3, 0xd8, 0x4d, 0x48,
];
const NB10_SECOND: &[u8] = &[
    0x00, 0xb1, 0x4c, 0x42, 0x18, 0x90, 0x0b, 0xfd, 0x7c, 0x14, 0x01, 0xf1, 0x34, 0xaf, 0x47, 0x15,
    0x63, 0x49, 0x45, 0x29, 0x58, 0x3e,
];
const MB10_STEREO: &[u8] = &[
    0x24, 0xa7, 0x8c, 0x58, 0x68, 0x2a, 0x85, 0xe1, 0xc5, 0xa6, 0x95, 0xe4, 0x8f, 0x9a, 0xb5, 0xfd,
    0xc9, 0xcd, 0x68, 0x68, 0xbd, 0x06, 0xbe, 0xcb, 0x4e, 0xfb, 0x7b, 0x3d, 0x35,
];
// Independent medium-band mono noise used to exercise channel switching.
const MB10_MONO: &[u8] = &[
    0x20, 0x85, 0x90, 0xb4, 0xcc, 0x52, 0x50, 0x9a, 0xba, 0xc7, 0xb1, 0xa2, 0xd6, 0x76, 0xda, 0xd9,
    0xfd, 0xc0, 0xcb, 0x62, 0xf2, 0x3c, 0x80,
];
const WB20: &[u8] = &[
    0x48, 0x82, 0xb6, 0xb6, 0xab, 0x8b, 0xdf, 0x05, 0x98, 0x53, 0xef, 0x39, 0xb5, 0x4b, 0x23, 0x80,
    0x90, 0xb5, 0x6d, 0x29, 0xca, 0xd9, 0x28, 0x63, 0x77, 0x36, 0x60, 0x5c, 0x0e, 0x5f, 0x1b, 0x3e,
    0x02, 0x8f, 0x18, 0x39, 0x1c, 0x78, 0x2b, 0xbb, 0x30, 0x05, 0x4d, 0x84, 0x9b, 0x87, 0x46, 0x76,
    0x3f, 0x01, 0x80,
];
const MB40_FEC: &[u8] = &[
    0x30, 0xff, 0xfd, 0x33, 0xdc, 0x08, 0x1b, 0x65, 0xa2, 0x3d, 0x9f, 0x0f, 0x07, 0x62, 0xb6, 0xa6,
    0x92, 0x5d, 0x88, 0xa3, 0x8c, 0x02, 0xa9, 0xc5, 0xcd, 0x9d, 0x3c, 0x5f, 0x14, 0xb9, 0x38, 0x3f,
    0x0f, 0xc1, 0xf7, 0xdb, 0x51, 0x1a, 0xd9, 0x64, 0xdd, 0x1a, 0x68, 0x1d, 0x67, 0x2d, 0x20, 0x2d,
    0xf1, 0x11, 0xd2, 0x8b, 0x86, 0x3c, 0xfc, 0x13, 0x7a, 0xba, 0x2a, 0xb6, 0xcf, 0x02, 0x8a, 0xed,
    0xa5, 0x24, 0xda, 0xb3, 0x61, 0x53, 0x55, 0xcf, 0xe5, 0x25, 0x8c, 0xbd, 0x63, 0x05, 0x05, 0x52,
    0x5e, 0x73, 0xf6, 0xfa, 0x2c, 0xb3, 0xa8, 0x30, 0x85, 0x9b, 0xd1, 0x80, 0x1c, 0xb4, 0xc3, 0x83,
    0x90, 0x27, 0xf5, 0xd4, 0x99, 0x76, 0xe1, 0x42, 0x1e, 0x3e, 0xb3, 0x23, 0x10, 0x98,
];

fn inspect(decoder: &mut SilkDecoder, input: &[u8], expected: u32) -> (Vec<f32>, SilkTrace) {
    let toc = OpusToc::from_byte(input[0]);
    let channels = usize::from(toc.channel_mode.channels().get());
    let mut traced = RangeDecoder::new(&input[1..]);
    traced.trace();
    let mut plain = RangeDecoder::new(&input[1..]);
    let (pcm, trace) = decoder
        .clone()
        .decode_to(&mut traced, toc.config, channels, channels, true)
        .unwrap();
    let (audio, none) = decoder
        .decode_to(&mut plain, toc.config, channels, channels, false)
        .unwrap();
    assert!(none.is_none());
    assert_eq!(audio, pcm);
    assert_eq!(
        pcm.len(),
        toc.frame_duration().samples_48k() as usize * channels
    );
    assert_eq!(traced.range(), expected);
    assert_eq!(plain.range(), expected);
    assert_eq!(traced.tell_frac(), plain.tell_frac());
    (pcm, trace.unwrap())
}

fn anchors(samples: &[f32], expected: &[(usize, i16)]) {
    // The interpolation filter is implementation-defined. Allow two
    // least-significant bits of rounding at the reference sample positions.
    for &(index, reference) in expected {
        let value = samples[index] * 32768.;
        assert!(
            (value - f32::from(reference)).abs() <= 2.,
            "sample {index} decoded as {value}, expected {reference}"
        );
    }
}

#[test]
fn consecutive_gain_pitch_and_spectral_history() {
    let mut decoder = SilkDecoder::default();
    let (first, trace) = inspect(&mut decoder, NB10_FIRST, 0x0544_0776);
    anchors(&first, &[(45, 189), (256, -130), (331, 6037), (479, -8690)]);
    assert_eq!(trace.rate_hz, 8000);
    assert_eq!(trace.vad, [vec![true]]);
    assert_eq!(trace.lbrr, [vec![false]]);
    let frame = &trace.frames[0];
    assert_eq!(frame.signal, SilkSignal::Unvoiced);
    assert_eq!(frame.nlsf_stage1, 6);
    assert_eq!(
        frame.nlsf_q15,
        [
            1716, 2731, 4578, 8198, 11571, 14808, 18331, 21772, 25872, 29694
        ]
    );
    assert_eq!(
        frame.subframes[0].lpc_q12,
        [7104, -3036, -481, 1031, -1108, 590, -312, -56, 208, -40]
    );
    assert_eq!(frame.coded_interpolation_q2, None);
    assert_eq!(frame.subframes[0].log_gain, 36);
    assert_eq!(frame.subframes[1].log_gain, 42);
    assert!(frame.pitch_base.is_none());
    assert_eq!(frame.bits_q3, 24..749);
    let mut invalid = RangeDecoder::new(&[0]);
    assert!(matches!(
        decoder.decode_to(&mut invalid, OpusTocConfig::CeltNb10Ms, 1, 1, true),
        Err(DecodeError::Invalid(_))
    ));
    assert_eq!(invalid.symbols(), 0);

    let (second, trace) = inspect(&mut decoder, NB10_SECOND, 0x5a0c_1c00);
    anchors(
        &second,
        &[(0, -8814), (128, 7574), (317, -11207), (479, 4444)],
    );
    let frame = &trace.frames[0];
    assert_eq!(frame.signal, SilkSignal::Voiced);
    assert_eq!(frame.pitch_base, Some(16));
    assert_eq!(frame.periodicity, Some(0));
    assert!(frame.subframes.iter().all(|s| s.ltp_q7.is_some()));
    assert_eq!(frame.rate_level, 6);
    assert_eq!(frame.shell_pulses.len(), 5);
    assert_eq!(frame.subframes[0].pulses.len(), 40);
    assert_eq!(frame.subframes[1].excitation_q23.len(), 40);
    // The encoded trailing zeros are implicit. An upper bound on the
    // entropy cost is allowed to exceed the physical frame length.
    assert_eq!(frame.bits_q3.end, 1357);
    assert!(frame.bits_q3.end as usize > (NB10_SECOND.len() - 1) * 64);
    let subframe = &frame.subframes[0];
    assert_eq!(subframe.pitch_lag, Some(16));
    assert_eq!(subframe.ltp_q7, Some([4, 6, 24, 7, 5]));
    assert_eq!(&subframe.pulses[..8], &[0, -1, 0, 0, -1, 0, 0, 0]);
    assert_eq!(
        &subframe.excitation_q23[..8],
        &[8, -228, 8, 8, -228, 8, 8, 8]
    );
}

#[test]
fn stereo_mid_side_and_partial_shell_block() {
    let (pcm, trace) = inspect(&mut SilkDecoder::default(), MB10_STEREO, 0x009d_b8c8);
    anchors(
        &pcm,
        &[
            (90, 149),
            (91, 130),
            (634, 3350),
            (635, 3690),
            (958, -7715),
            (959, -8457),
        ],
    );
    assert_eq!(trace.rate_hz, 12000);
    assert_eq!(trace.vad, [vec![true], vec![true]]);
    assert_eq!(trace.frames.len(), 2);
    let mid = &trace.frames[0];
    let side = &trace.frames[1];
    assert_eq!((mid.channel, side.channel), (0, 1));
    assert!(mid.stereo_weights_q13.is_some());
    assert!(side.stereo_weights_q13.is_none());
    assert_eq!(mid.bits_q3.end, side.bits_q3.start);
    for frame in &trace.frames {
        assert_eq!(frame.shell_pulses.len(), 8);
        assert_eq!(frame.subframes.len(), 2);
        for subframe in &frame.subframes {
            assert_eq!(subframe.pulses.len(), 60);
        }
    }
}

#[test]
fn lbrr_precedes_regular_frames_without_contaminating_current_audio() {
    let (pcm, trace) = inspect(&mut SilkDecoder::default(), MB40_FEC, 0x07c2_43da);
    anchors(
        &pcm,
        &[
            (40, 367),
            (100, 1102),
            (200, -9467),
            (960, -2258),
            (1919, 6019),
        ],
    );
    assert_eq!(trace.lbrr, [vec![true, true]]);
    let identifiers: Vec<_> = trace
        .frames
        .iter()
        .map(|f| (f.lbrr, f.index, f.pitch_base))
        .collect();
    assert_eq!(
        identifiers,
        [
            (true, 0, Some(94)),
            (true, 1, Some(93)),
            (false, 0, Some(96)),
            (false, 1, None)
        ]
    );
    assert_eq!(trace.frames[2].interpolation_q2, 4);
    for pair in trace.frames.windows(2) {
        assert_eq!(pair[0].bits_q3.end, pair[1].bits_q3.start);
    }
}

#[test]
fn wideband_rate_change_resets_predictors_and_filter_delay() {
    let mut decoder = SilkDecoder::default();
    inspect(&mut decoder, MB10_STEREO, 0x009d_b8c8);
    let (pcm, trace) = inspect(&mut decoder, WB20, 0x780a_4200);
    let (cold, _) = inspect(&mut SilkDecoder::default(), WB20, 0x780a_4200);
    assert_eq!(cold, pcm);
    anchors(&pcm, &[(45, 39), (128, 67), (317, 2101), (479, -12566)]);
    assert_eq!(trace.rate_hz, 16000);
    let frame = &trace.frames[0];
    assert_eq!(frame.nlsf_q15.len(), 16);
    assert_eq!(frame.subframes.len(), 4);
    assert!(
        frame
            .subframes
            .iter()
            .all(|s| s.lpc_q12.len() == 16 && s.excitation_q23.len() == 80)
    );
}

#[test]
fn every_lp_layout_is_bounded_on_extreme_entropy_inputs() {
    for index in 0..16 {
        let config = OpusTocConfig::from_index_opt(index).unwrap();
        for channels in 1..=2 {
            let mut decoder = SilkDecoder::default();
            for bytes in [&[0u8; 2][..], &[255; 1275][..], &[0x55; 32][..]] {
                let mut rd = RangeDecoder::new(bytes);
                let (pcm, trace) = decoder
                    .decode_to(&mut rd, config, channels, channels, true)
                    .unwrap();
                assert!(pcm.iter().all(|sample| (-1.0..=1.0).contains(sample)));
                assert_eq!(
                    pcm.len(),
                    channels * config.frame_duration().samples_48k() as usize
                );
                let trace = trace.unwrap();
                assert!(trace.frames.len() <= 2 * channels * 3);
                for frame in &trace.frames {
                    assert!(frame.shell_extra_bits.iter().all(|&count| count <= 10));
                    assert!(frame.nlsf_q15.windows(2).all(|pair| pair[1] > pair[0]));
                }
            }
        }
    }
}

fn inspect_packet(
    head: crate::head::OpusHead,
    data: &'static [u8],
    range: u32,
) -> wire_codec::SyntaxTree {
    use crate::decode::Decoder;
    use bytes::Bytes;
    use wire_codec::InspectOptions;

    let bytes = Bytes::from_static(data);
    let mut decoder = Decoder::new(&head).unwrap();
    let report = decoder.inspect(bytes.clone(), InspectOptions::default());
    let packet = report.parsed.unwrap();
    assert_eq!(packet.final_range, range);
    assert_eq!(packet.frames[0].bytes, 1..data.len());
    assert_eq!(packet, decoder.decode(bytes).unwrap());
    assert_eq!(
        packet.samples,
        Decoder::new(&head)
            .unwrap()
            .decode_pcm(Bytes::from_static(data))
            .unwrap()
            .samples
    );
    let tree = report.tree;
    assert!(!tree.is_partial());
    assert!(tree.diagnostics.is_empty());
    // Arithmetic decisions may consume zero physical bits, but the
    // cumulative normalization boundaries must still cover each parent.
    let mut ends = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        if let Some(id) = node.parent {
            let end = &mut ends[id.index()];
            assert_eq!(
                node.span.start,
                end.unwrap_or(tree.get(id).unwrap().span.start)
            );
            *end = Some(node.span.end);
        }
    }
    for (node, end) in tree.nodes.iter().zip(ends) {
        if let Some(end) = end {
            assert_eq!(end, node.span.end);
        }
    }
    tree
}

#[test]
fn wire_decisions_preserve_channel_header_bits_and_predictor_indices() {
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    let tree = inspect_packet(
        crate::head::OpusHead::stereo_48k(0),
        MB10_STEREO,
        0x009d_b8c8,
    );
    let node = |path| tree.find_by_path(path).unwrap();
    let symbols = node("streams.stream[0].frames.symbols");
    assert_eq!(&MB10_STEREO[symbols.span.byte_range()], &MB10_STEREO[1..]);
    for (bit, path) in [
        "silk_channel_header[0].vad_flag",
        "silk_channel_header[0].lbrr_flag",
        "silk_channel_header[1].vad_flag",
        "silk_channel_header[1].lbrr_flag",
    ]
    .into_iter()
    .enumerate()
    {
        let flag = node(path);
        let start = BitPos::new(1, bit as u8);
        assert_eq!(flag.span.start, start);
        assert_eq!(flag.span.wire_bits(), 1);
        assert_eq!(
            flag.value,
            SyntaxValue::Bool(MB10_STEREO[1] & (128 >> bit) != 0)
        );
        assert_eq!(tree.node_at_bit(start), BitHit::Node(flag.id));
    }
    for (path, expected) in [
        ("silk_frame[0].stereo_weight_joint", 12),
        ("silk_frame[0].stereo_weight_offset[1]", 0),
        ("silk_frame[0].frame_type", 2),
        ("silk_frame[0].gain_msb", 4),
        ("silk_frame[0].gain_lsb", 3),
        ("silk_frame[0].delta_gain_index", 11),
        ("silk_frame[0].nlsf_stage1_index", 3),
        ("silk_frame[0].nlsf_stage2_index[4]", 3),
    ] {
        assert_eq!(node(path).value, SyntaxValue::UInt(expected));
    }
    assert_eq!(
        node("silk_frame[0].frame_type").value_info().unwrap().label,
        "Unvoiced, low offset"
    );
    let nlsf = node("silk_frame[0].nlsf_stage1_index");
    assert_eq!(
        nlsf.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Contextual)
    );
    assert!(nlsf.value_info().is_none());
    let mid = node("silk_frame[0]");
    let side = node("silk_frame[1]");
    assert_eq!(mid.span.end, side.span.start);
    assert_eq!(mid.span.end, BitPos::from_byte(15));
    assert!(
        tree.find_by_path("silk_frame[1].stereo_weight_joint")
            .is_none()
    );
    assert!(tree.find_by_path("silk_frame[1].pulse_count[7]").is_some());
}

#[test]
fn wire_trace_separates_the_redundant_and_main_intervals() {
    use wire_codec::{BitPos, SyntaxValue};

    let tree = inspect_packet(crate::head::OpusHead::mono_48k(0), MB40_FEC, 0x07c2_43da);
    let node = |path| tree.find_by_path(path).unwrap();
    assert_eq!(
        node("silk_channel_header[0].vad_flag[1]").span.start,
        BitPos::new(1, 1)
    );
    assert_eq!(
        node("silk_lbrr_flags[0].lbrr_mask").value,
        SyntaxValue::UInt(3)
    );
    assert_eq!(
        node("silk_lbrr_frame[0].frame_type").value,
        SyntaxValue::UInt(5)
    );
    assert_eq!(
        node("silk_lbrr_frame[0].frame_type")
            .value_info()
            .unwrap()
            .label,
        "Voiced, high offset"
    );
    assert_eq!(
        node("silk_lbrr_frame[0].gain_msb").value,
        SyntaxValue::UInt(6)
    );
    assert_eq!(
        node("silk_lbrr_frame[1]").span.end,
        node("silk_frame[0]").span.start
    );
    assert!(tree.find_by_path("silk_frame[1].gain_msb").is_none());
    assert!(
        tree.find_by_path("silk_frame[1].delta_gain_index[3]")
            .is_some()
    );
}

#[test]
fn silk_code_boundaries_distinguish_absolute_and_relative_lag_and_pulse_escapes() {
    let f = SilkSymbols::F;
    let lag = f.delta_lag_index.descriptor().semantics.values.unwrap();
    assert_eq!(lag.lookup(0).unwrap().label, "Absolute lag");
    for code in [1, 9, 20] {
        assert_eq!(lag.lookup(code).unwrap().label, "Relative lag");
    }
    assert!(lag.lookup(21).is_none());
    let counts = f.pulse_count.descriptor().semantics.values.unwrap();
    assert_eq!(counts.lookup(16).unwrap().label, "Pulse count");
    assert_eq!(counts.lookup(17).unwrap().label, "Escape");
    assert!(counts.lookup(18).is_none());
    let ltp = f.ltp_scale_index.descriptor().semantics.values.unwrap();
    assert_eq!(
        ltp.entries().iter().map(|v| v.label).collect::<Vec<_>>(),
        ["15565", "12288", "8192"]
    );
    assert_eq!(
        f.pulse_sign
            .descriptor()
            .semantics
            .values
            .unwrap()
            .lookup(0)
            .unwrap()
            .label,
        "Negative"
    );
}

#[test]
fn entropy_codebooks_are_normalized_and_match_their_lookups() {
    use tables::*;

    fn normalized(row: &[u16]) {
        assert_eq!(row.iter().sum::<u16>(), 256);
    }
    for row in LBRR
        .into_iter()
        .chain(STEREO)
        .chain(PITCH_LOW)
        .chain(CONTOUR)
        .chain(LTP_FILTER)
    {
        normalized(row);
    }
    for row in [
        DELTA_GAIN.as_slice(),
        &NLSF_EXT,
        &INTERPOLATION,
        &PITCH_HIGH,
        &PITCH_DELTA,
        &PERIODICITY,
        &LTP_SCALE,
    ] {
        normalized(row);
    }
    GAIN_MSB.iter().for_each(|row| normalized(row));
    NLSF_STAGE1.iter().for_each(|row| normalized(row));
    NLSF_RESIDUAL.iter().for_each(|row| normalized(row));
    PULSE_COUNT.iter().for_each(|row| normalized(row));
    RATE.iter().for_each(|row| normalized(row));
    assert!(ORDER10_MAP.iter().flatten().all(|&v| v < 8));
    assert!(ORDER16_MAP.iter().flatten().all(|&v| (8..16).contains(&v)));
    assert!(NEGATIVE_SIGN.iter().flatten().all(|&v| v <= 256));
    assert_eq!(PULSE_COUNT[10][17], 0);
    assert_eq!(
        CONTOUR.map(<[u16]>::len),
        [
            CONTOUR_NB_10.len(),
            CONTOUR_NB_20.len(),
            CONTOUR_MB_WB_10.len(),
            CONTOUR_MB_WB_20.len()
        ]
    );
    assert_eq!(
        LTP_FILTER.map(<[u16]>::len),
        [LTP_0_Q7.len(), LTP_1_Q7.len(), LTP_2_Q7.len()]
    );
}

#[test]
fn channel_changes_drain_both_resamplers_before_duplicating_mono() {
    fn next(decoder: &mut SilkDecoder, packet: &[u8], output: usize) -> Vec<f32> {
        let toc = OpusToc::from_byte(packet[0]);
        let coded = usize::from(toc.channels().get());
        let mut rd = RangeDecoder::new(&packet[1..]);
        let (pcm, _) = decoder
            .decode_to(&mut rd, toc.config, coded, output, false)
            .unwrap();
        assert_eq!(pcm.len(), 480 * output);
        pcm
    }
    let mut stereo = SilkDecoder::default();
    next(&mut stereo, MB10_STEREO, 2);
    let to_mono = next(&mut stereo, MB10_MONO, 2);
    anchors(
        &to_mono,
        &[
            (0, -7739),
            (1, -8276),
            (20, -7648),
            (21, -6395),
            (958, -11804),
            (959, -11804),
        ],
    );
    let to_stereo = next(&mut stereo, MB10_STEREO, 2);
    anchors(
        &to_stereo,
        &[
            (0, -14758),
            (1, -14758),
            (80, -10439),
            (81, -10469),
            (958, -16325),
            (959, -17788),
        ],
    );

    let mut mono = SilkDecoder::default();
    let first = next(&mut mono, MB10_STEREO, 1);
    anchors(&first, &[(40, 66), (90, 202), (479, -8086)]);
    let second = next(&mut mono, MB10_MONO, 1);
    anchors(
        &second,
        &[(0, -8008), (10, -7021), (40, 1663), (479, -11804)],
    );
}

#[test]
fn stereo_mid_only_omits_side_syntax_and_resets_its_prediction() {
    // A duplicated 217 Hz tone encoded at 7 kb/s with stereo forced.
    let mid_only = &[0x24, 0x88, 0x03, 0x17, 0x47, 0xe1, 0x05, 0x6b, 0xbc];
    let mut decoder = SilkDecoder::default();
    inspect(&mut decoder, MB10_STEREO, 0x009d_b8c8);
    let (pcm, trace) = inspect(&mut decoder, mid_only, 0x08b5_87a2);
    assert_eq!(trace.vad, [vec![true], vec![false]]);
    assert_eq!(trace.frames.len(), 1);
    assert!(trace.frames[0].mid_only);
    anchors(
        &pcm,
        &[(100, -2634), (101, -3751), (958, -4086), (959, -4087)],
    );
    let (resumed, trace) = inspect(&mut decoder, MB10_STEREO, 0x009d_b8c8);
    assert_eq!(trace.frames.len(), 2);
    anchors(
        &resumed,
        &[
            (0, -3967),
            (1, -3969),
            (500, 2802),
            (501, 2964),
            (958, -6363),
            (959, -6993),
        ],
    );
}
