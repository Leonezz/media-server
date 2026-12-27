//! Time-domain correction on consecutive, independently packed access units.
//! Compare against the buffer-based algorithm from TS 102 366 E.2.7.2
//! and against an independent decoder in the middle of the copy interval.
use super::{
    Ac3Error, Bytes, Channel, Decoder, Eac3Decoder, Eac3ProgramId, Eac3Selection, coverage, field,
    hybrid::timed_vector, silent_frame,
};
use codec_ac3::{
    Eac3Feature, Eac3Packet,
    decode::{Eac3BlockScan, TransientPhase},
};
use wire_codec::{BitPos, BitWrite, NodeStatus, SyntaxValue, WireInspectWith};

fn decoder() -> Eac3Decoder {
    Eac3Decoder::new(Eac3Selection::default())
}

fn signal(location: u16, length: u8) -> Vec<u8> {
    timed_vector(Some((location, length)), None)
}

fn reference(input: &[f32], location: usize, length: usize) -> Vec<f64> {
    // One raw IMDCT block precedes the first complete programme sample.
    let transient = location + 256;
    let pre_noise = 256 + location % 256;
    let first = transient - 512 - 2 * pre_noise;
    let buffer = &input[first..first + 512 + pre_noise];
    let start = transient - (pre_noise + length + 256);
    let hann = |i: usize, n: usize| {
        0.5 - 0.5 * (((i + 1) as f64) * std::f64::consts::PI / (n + 1) as f64).cos()
    };
    let mut out: Vec<_> = input.iter().copied().map(f64::from).collect();
    for i in start..transient {
        let mix = if i < start + 256 {
            hann(i - start, 256)
        } else if i >= transient - 128 {
            1. - hann(i - (transient - 128), 128)
        } else {
            1.
        };
        out[i] = out[i] * (1. - mix) + f64::from(buffer[i - start]) * mix;
    }
    out
}

#[test]
fn every_block_and_both_fades_match_nonrecursive_synthesis() {
    let dry = timed_vector(None, None);
    let mut baseline = decoder();
    let input: Vec<_> = (0..3)
        .flat_map(|_| baseline.decode_pcm(&dry, None).unwrap().samples)
        .collect();
    for (loc, len) in [
        (768, 255),
        (1024, 0),
        (1028, 1),
        (1276, 0),
        (1276, 255),
        (1296, 32),
        (1536, 255),
        (2176, 104),
        (2556, 127),
        (4092, 255),
    ] {
        let frame = signal(loc, len);
        let mut d = decoder();
        let mut wet = Vec::new();
        let mut changed = 0;
        for (packet, bytes) in [&frame, &dry, &dry].into_iter().enumerate() {
            let mut plain = d.clone();
            let expected = plain.decode(bytes, None).unwrap();
            let report = d.inspect_with_options(bytes.clone().into(), None, Default::default());
            let data = report.parsed.unwrap();
            assert_eq!(data, expected);
            coverage(&report.tree, bytes.len());
            if packet == 0 {
                let root = "substreams.frame[0].syncframe.body.bits.audfrm.transient[0]";
                field(
                    &report.tree,
                    &format!("{root}.chintransproc"),
                    87,
                    1,
                    SyntaxValue::Bool(true),
                );
                field(
                    &report.tree,
                    &format!("{root}.transprocloc"),
                    88,
                    10,
                    SyntaxValue::UInt(u64::from(loc / 4)),
                );
                field(
                    &report.tree,
                    &format!("{root}.transproclen"),
                    98,
                    8,
                    SyntaxValue::UInt(u64::from(len)),
                );
            }
            for (k, block) in data.frames[0].blocks.iter().enumerate() {
                for segment in &block.channels[0].transient {
                    assert_eq!(segment.parameters.inputs_back, packet);
                    assert_eq!(segment.parameters.bits, 87..106);
                    assert_eq!(segment.location, usize::from(loc));
                    assert_eq!(segment.length, len);
                    assert_eq!(segment.samples.len(), segment.delayed.len());
                    assert_eq!(segment.samples.len(), segment.original.len());
                    assert!(!segment.sources.is_empty());
                    for (i, offset) in segment.samples.clone().enumerate() {
                        let emitted = data.samples[256 * k + offset];
                        assert_eq!(emitted, segment.original[i] + segment.delayed[i]);
                        if segment.phase == TransientPhase::Replace {
                            assert_eq!(segment.original[i].to_bits(), 0.0f32.to_bits());
                            assert_eq!(
                                emitted,
                                input[1536 * packet + 256 * k + offset - segment.delay]
                            );
                        }
                    }
                    changed += segment.samples.len();
                }
            }
            wet.extend(data.samples);
        }
        assert_eq!(changed, 512 + usize::from(loc % 256) + usize::from(len));
        let expected = reference(&input, usize::from(loc), usize::from(len));
        for (i, (value, target)) in wet.iter().zip(expected).enumerate() {
            assert!(
                (f64::from(*value) - target).abs() < 1e-8,
                "{loc} {len} {i} {value} {target}"
            );
        }
    }
}

#[test]
fn adjacent_and_out_of_order_announcements_use_only_unmodified_samples() {
    let dry = timed_vector(None, None);
    let mut baseline = decoder();
    let input: Vec<_> = (0..4)
        .flat_map(|_| baseline.decode_pcm(&dry, None).unwrap().samples)
        .collect();
    // In the first case the second delay line reads across the first
    // correction. In the second case a later announcement executes first.
    // In the last case the first correction ends at sample 2304.
    // Even with the next event already announced, no delay line is
    // needed for several blocks before its first source at sample 4356.
    for (first, second) in [(1792, 1024), (4092, 1024), (2048, 4092)] {
        let mut d = decoder();
        let mut output = d.decode_pcm(&signal(first, 255), None).unwrap().samples;
        output.extend(d.decode_pcm(&signal(second, 255), None).unwrap().samples);
        for _ in 0..2 {
            output.extend(d.decode_pcm(&dry, None).unwrap().samples);
        }
        let a = reference(&input, usize::from(first), 255);
        let b = reference(&input, 1536 + usize::from(second), 255);
        for (i, &actual) in output.iter().enumerate() {
            let expected = a[i] + b[i] - f64::from(input[i]);
            assert!((f64::from(actual) - expected).abs() < 1e-8, "{first} {i}");
        }
    }
}

#[test]
fn transient_fields_preserve_truncation_and_the_earliest_source_boundary() {
    let mut d = Decoder::new();
    let frame = signal(768, 255);
    let prefix = "body.bits.audfrm.transient[0]";
    for (bytes, name, start) in [(12, "transprocloc", 88), (13, "transproclen", 98)] {
        let report = d.inspect_eac3(Bytes::copy_from_slice(&frame[..bytes]));
        let plain = d.decode_eac3(&frame[..bytes]).unwrap_err();
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        let node = report
            .tree
            .find_by_path(&format!("{prefix}.{name}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|item| item.node_id == node.id)
        );
    }
    for loc in [764, 772, 1020] {
        assert!(matches!(
            d.decode_eac3(&signal(loc, 0)),
            Err(Ac3Error::UnsupportedEac3(Eac3Feature::TransientLookbehind))
        ));
    }
    assert_eq!(
        d.decode_eac3(&frame).unwrap(),
        Decoder::new().decode_eac3(&frame).unwrap()
    );
}

#[test]
fn pcm_preroll_carries_the_announcement_and_raw_aht_block_origins() {
    let dry = timed_vector(None, None);
    let mut d = decoder();
    d.decode_pcm(&dry, None).unwrap();
    d.decode_pcm(&signal(2176, 104), None).unwrap();
    let packet = d.decode(&dry, None).unwrap();
    // AudioToolbox eac3_at after its 256-sample lead-in. The middle
    // consists entirely of earlier PCM. Fade shapes need not be identical.
    for (i, reference) in [(408, 647), (428, -147), (640, -67), (767, 126)] {
        assert!((packet.samples[i] - reference as f32 / 32768.).abs() < 2.1e-5);
    }
    let blocks = &packet.frames[0].blocks;
    let at = |i: usize| {
        blocks[i / 256].channels[0]
            .transient
            .iter()
            .find(|p| p.samples.contains(&(i % 256)))
    };
    assert!(at(151).is_none());
    assert_eq!(at(152).unwrap().phase, TransientPhase::FadeIn);
    assert_eq!(at(767).unwrap().phase, TransientPhase::Replace);
    assert_eq!(at(768).unwrap().phase, TransientPhase::FadeOut);
    assert!(at(896).is_none());
    let part = at(428).unwrap();
    assert_eq!(part.delay, 536);
    assert!(part.sources.iter().all(|s| s.inputs_back == 1));
    for bits in [76..77, 291..544, 556..560, 560..564] {
        assert!(part.sources.iter().any(|s| s.bits == bits));
    }
    let mixed = at(640).unwrap();
    assert!(
        mixed
            .sources
            .iter()
            .any(|s| s.inputs_back == 0 && s.bits == (88..525))
    );
    assert!(
        mixed
            .sources
            .iter()
            .any(|s| s.inputs_back == 1 && s.bits == (560..564))
    );
}

#[test]
fn announced_replacement_is_transactional_and_cleared_by_reset() {
    let dry = timed_vector(None, None);
    let frame = signal(2556, 255);
    let mut d = decoder();
    d.decode_pcm(&frame, None).unwrap();
    let uninterrupted = d.clone().decode(&dry, None).unwrap();
    let mut invalid = dry.clone();
    *invalid.last_mut().unwrap() ^= 1;
    assert!(matches!(
        d.decode_pcm(&invalid, None),
        Err(Ac3Error::Crc { .. })
    ));
    let overlap = signal(1024, 255);
    let report = d.inspect_with_options(overlap.clone().into(), None, Default::default());
    for result in [report.parsed, d.decode(&overlap, None)] {
        assert!(matches!(
            result,
            Err(Ac3Error::UnsupportedEac3(
                Eac3Feature::OverlappingTransients
            ))
        ));
    }
    let bad = report
        .tree
        .find_by_path("substreams.frame[0].syncframe.body.bits.audfrm.transient[0].transproclen")
        .unwrap();
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(bad.span.start, BitPos::from_total_bits(0, 98));
    for n in 0..dry.len() {
        assert!(d.decode_pcm(&dry[..n], None).is_err());
    }
    assert_eq!(d.decode(&dry, None).unwrap(), uninterrupted);
    d.decode_pcm(&frame, None).unwrap();
    d.reset();
    assert_eq!(
        d.decode(&dry, None).unwrap(),
        decoder().decode(&dry, None).unwrap()
    );
    let mut single = Decoder::new();
    let mut trailing = frame.clone();
    trailing.push(0);
    assert!(single.inspect_eac3(trailing.into()).parsed.is_err());
    assert_eq!(
        single.decode_eac3(&dry).unwrap(),
        Decoder::new().decode_eac3(&dry).unwrap()
    );
}

#[test]
fn a_dependent_transient_neither_modifies_nor_credits_the_primary() {
    let independent = timed_vector(None, None);
    let dependent = timed_vector(Some((1152, 64)), Some(0x0080));
    let packet = [independent.clone(), dependent].concat();
    let primary = decoder().decode(&packet, None).unwrap();
    let mut complete = Eac3Decoder::new(Eac3Selection::Complete(Eac3ProgramId::PRIMARY));
    let all = complete.decode(&packet, None).unwrap();
    assert_eq!(all.channels, [Channel::FrontCenter, Channel::TopCenter]);
    assert!(
        all.frames[0]
            .blocks
            .iter()
            .all(|b| b.channels[0].transient.is_empty())
    );
    let output = Decoder::new().decode_eac3(&signal(1152, 64)).unwrap();
    for (i, &[main, other]) in all.samples.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(main, primary.samples[i]);
        assert_eq!(other, output.samples[i]);
    }
    let parts: Vec<_> = all.frames[1]
        .blocks
        .iter()
        .flat_map(|b| &b.channels[0].transient)
        .collect();
    assert!(!parts.is_empty());
    for part in parts {
        assert_eq!(part.parameters.bits, 2060 + 87..2060 + 106);
        assert!(part.sources.iter().all(|s| s.bits.start >= 2048));
    }
    let mut calls = 0;
    let report = Eac3Packet::inspect_bytes_with(
        packet.into(),
        Eac3BlockScan {
            cancelled: &mut || {
                calls += 1;
                calls > 1
            },
        },
    );
    assert!(matches!(report.parsed, Err(Ac3Error::Cancelled)));
    assert_eq!(calls, 2);
}

// Explicit D45, zero SNR, no dither. A short frame has no converter
// exponent table and carries no following block-start hints.
fn one_block(timing: Option<(u16, u8)>) -> Vec<u8> {
    super::super::sized_frame(64, 0, 0, 0, 1, |b| {
        b.write_bits(4, 0b0010).unwrap();
        b.write_bits(2, 0).unwrap();
        b.write_bits(8, 0xfe).unwrap();
        b.write_bits(2, 3).unwrap();
        b.write_bit(false);
        b.write_bits(10, 0).unwrap();
        b.write_bit(timing.is_some());
        if let Some((location, length)) = timing {
            b.write_bits(10, u64::from(location / 4)).unwrap();
            b.write_bits(8, u64::from(length)).unwrap();
        }
        b.write_bits(10, 0).unwrap();
        b.write_bits(4, 12).unwrap();
        for _ in 0..6 {
            b.write_bits(7, 62).unwrap();
        }
        b.write_bits(2, 0).unwrap();
        b.write_bit(true);
        b.write_bits(11, 0b10_01_01_10_111).unwrap();
        b.write_bits(7, 0b1011000).unwrap();
    })
}

#[test]
fn a_conflict_in_the_second_group_rolls_back_the_whole_packet() {
    let event = one_block(Some((1024, 255)));
    let packet = event.repeat(2);
    let mut d = decoder();
    let report = d.inspect_with_options(packet.clone().into(), None, Default::default());
    for result in [report.parsed, d.decode(&packet, None)] {
        assert!(matches!(
            result,
            Err(Ac3Error::UnsupportedEac3(
                Eac3Feature::OverlappingTransients
            ))
        ));
    }
    let bad = report
        .tree
        .find_by_path("substreams.frame[1].syncframe.body.bits.audfrm.transient[0].transproclen")
        .unwrap();
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(bad.span.start, BitPos::from_total_bits(0, 512 + 89));
    // Even the successfully parsed first group must have been discarded.
    assert_eq!(
        d.decode(&event, None).unwrap(),
        decoder().decode(&event, None).unwrap()
    );
}

#[test]
fn short_groups_use_one_packet_domain_and_count_only_physical_predecessors() {
    let empty = one_block(None);
    let event = one_block(Some((1024, 255)));
    let packet = [empty.clone(), event.clone(), empty.repeat(4)].concat();
    let mut d = decoder();
    let report = d.inspect_with_options(Bytes::from(packet.clone()), None, Default::default());
    let out = report.parsed.unwrap();
    coverage(&report.tree, packet.len());
    let part = &out.frames[3].blocks[0].channels[0].transient[0];
    assert_eq!(part.samples, 1..256);
    assert_eq!(part.parameters.inputs_back, 0);
    assert_eq!(part.parameters.bits, 590..609);
    assert!(
        part.sources
            .iter()
            .all(|s| s.inputs_back == 0 && s.bits.end <= 3 * 512)
    );
    let mut separate = decoder();
    separate.decode_pcm(&empty, None).unwrap();
    separate.decode_pcm(&event, None).unwrap();
    separate.decode_pcm(&empty, None).unwrap();
    let part = &separate.decode(&empty, None).unwrap().frames[0].blocks[0].channels[0].transient[0];
    assert_eq!(part.parameters.inputs_back, 2);
    assert_eq!(part.parameters.bits, 78..97);
    assert!(part.sources.iter().any(|s| s.inputs_back == 1));
    assert!(part.sources.iter().any(|s| s.inputs_back == 2));
    let mono = silent_frame(0, 0, 0);
    assert_eq!(
        decoder().decode(&empty, None).unwrap().samples,
        decoder().decode(&mono, None).unwrap().samples
    );
}
