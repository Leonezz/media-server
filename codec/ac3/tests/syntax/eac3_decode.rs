use bytes::Bytes;
use codec_ac3::{
    Ac3Error, Channel, Eac3Config, Eac3Frame, Eac3ProgramId,
    decode::{Decoder, Eac3Decoder, Eac3Selection},
};
use wire_codec::{BitWrite, SyntaxValue, WireDecode};

use super::{ENHANCED, coverage, field};

#[path = "eac3_program.rs"]
mod program;

#[test]
fn syncframe_produces_real_samples_and_every_block_is_traceable() {
    let decoded = Decoder::new().decode_eac3(ENHANCED).unwrap();
    let report = Decoder::new().inspect_eac3(Bytes::from_static(ENHANCED));
    assert_eq!(report.parsed.unwrap(), decoded);
    assert_eq!(decoded.frame, Eac3Frame::decode_exact(ENHANCED).unwrap());
    assert_eq!(decoded.channels, [Channel::FrontCenter]);
    assert_eq!(decoded.samples.len(), 1536);
    assert_eq!(decoded.blocks.len(), 6);
    coverage(&report.tree, ENHANCED.len());
    field(
        &report.tree,
        "body.bits.audfrm.snroffststr",
        56,
        2,
        SyntaxValue::UInt(0),
    );
    for (i, block) in decoded.blocks.iter().enumerate() {
        let node = report
            .tree
            .find_by_path(&format!("body.bits.audblk[{i}]"))
            .unwrap();
        assert_eq!(
            node.span.wire_bits() as usize,
            block.end_bit - block.start_bit
        );
        if i > 0 {
            assert_eq!(block.start_bit, decoded.blocks[i - 1].end_bit);
        }
    }
    // Channel samples from an independent PCM decode of the first syncframe
    // in the repository fixture. Dither is implementation dependent.
    for (i, r) in [
        (256, 0.0006689),
        (398, -0.1247239),
        (540, 0.016368),
        (682, 0.122625),
        (1392, -0.0625063),
    ] {
        assert!(
            (decoded.samples[i] - r).abs() < 0.0008,
            "{i}: {}",
            decoded.samples[i]
        );
    }
    let rms = (decoded.samples.iter().map(|v| v * v).sum::<f32>() / 1536.).sqrt();
    assert!((rms - 0.080241).abs() < 0.0002, "{rms}");
}

#[test]
fn rejected_eac3_does_not_advance_overlap_or_change_channel_mode() {
    let mut decoder = Decoder::new();
    decoder.decode_eac3(ENHANCED).unwrap();
    let next = decoder.clone().decode_eac3(ENHANCED).unwrap();
    let mut crc = ENHANCED.to_vec();
    crc[255] ^= 1;
    assert!(matches!(
        decoder.decode_eac3(&crc),
        Err(Ac3Error::Crc { part: 2, .. })
    ));
    assert!(decoder.inspect_eac3(Bytes::from(crc)).parsed.is_err());
    assert!(decoder.decode_eac3(&[ENHANCED, ENHANCED].concat()).is_err());
    for i in 0..ENHANCED.len() {
        let cut = &ENHANCED[..i];
        assert!(decoder.decode_eac3(cut).is_err(), "{i}");
        let report = decoder.inspect_eac3(Bytes::copy_from_slice(cut));
        assert!(report.parsed.is_err(), "{i}");
        assert!(!report.tree.diagnostics.is_empty(), "{i}");
    }
    assert_eq!(decoder.decode_eac3(ENHANCED).unwrap(), next);
}

// A zero-allocation mono frame with all optional block controls present.
// No mantissas or dither. Each exponent triplet is the centered code 62.
// This exercises the four frame lengths without a reference encoder.
fn silent_frame(kind: u8, code: u8, snr: u64) -> Vec<u8> {
    silent_stream(kind, 0, code, snr, None)
}

fn silent_stream(kind: u8, id: u8, code: u8, snr: u64, map: Option<u16>) -> Vec<u8> {
    let n = [1, 2, 3, 6][usize::from(code)];
    super::metadata_frame(kind, id, code, 1, |b| {
        if kind == 1 {
            b.write_bit(map.is_some());
            if let Some(bits) = map {
                b.write_bits(16, bits.into()).unwrap();
            }
        }
        b.write_bits(2, 0).unwrap(); // no mixing or production metadata
        if kind == 0 && n < 6 {
            b.write_bit(true);
        } // convsync
        if kind == 2 {
            if n < 6 {
                b.write_bit(false);
            } else {
                b.write_bits(6, 0).unwrap();
            }
        }
        b.write_bit(false); // no additional BSI
        if n == 6 {
            b.write_bits(2, 0).unwrap();
        } // frame exponent table, no AHT
        b.write_bits(2, snr).unwrap();
        b.write_bits(8, 0x7e).unwrap();
        if n == 6 {
            b.write_bits(5, 0).unwrap(); // D15, then five reuses
        } else {
            b.write_bits(2, 3).unwrap(); // D45
            for _ in 1..n {
                b.write_bits(2, 0).unwrap();
            }
        }
        if kind == 0 {
            if n < 6 {
                b.write_bit(false);
            } else {
                b.write_bits(5, 0).unwrap();
            }
        }
        if snr == 0 {
            b.write_bits(10, 0).unwrap();
        }
        if n > 1 {
            b.write_bit(false);
        }
        for i in 0..n {
            b.write_bits(4, 0).unwrap(); // long, no dither, unity gain, no SPX
            if i == 0 {
                b.write_bits(6, 0).unwrap(); // 73 bins
                b.write_bits(4, 12).unwrap();
                for _ in 0..if n == 6 { 24 } else { 6 } {
                    b.write_bits(7, 62).unwrap();
                }
                b.write_bits(2, 0).unwrap();
            }
            b.write_bit(i == 0);
            if i == 0 {
                b.write_bits(11, 0b10_01_01_10_111).unwrap();
            }
            if snr != 0 {
                if i == 0 {
                    b.write_bits(10, 0).unwrap();
                } else {
                    b.write_bit(false);
                }
            }
            b.write_bit(true);
            b.write_bits(3, 3).unwrap();
            if kind == 0 {
                b.write_bit(false);
            }
            b.write_bits(2, 0).unwrap(); // no delta or skip
        }
    })
}

#[test]
fn independent_and_converted_use_actual_block_count_and_all_snr_modes() {
    let mut decoder = Decoder::new();
    let mut traced = Decoder::new();
    for kind in [0, 2] {
        for snr in 0..3 {
            for (code, n) in [(0, 1), (1, 2), (2, 3), (3, 6)] {
                let data = silent_frame(kind, code, snr);
                let raw = Bytes::from(data);
                let out = decoder.decode_eac3(&raw).unwrap();
                let r = traced.inspect_eac3(raw.clone());
                assert_eq!(r.parsed.unwrap(), out);
                coverage(&r.tree, raw.len());
                assert_eq!(out.blocks.len(), n);
                assert_eq!(out.samples, vec![0.; n * 256]);
                for (index, block) in out.blocks.iter().enumerate() {
                    let ch = &block.channels[0];
                    assert!(!ch.block_switch && !ch.dither);
                    assert_eq!(ch.spectrum.fast_gain_code, 3);
                    assert_eq!(ch.spectrum.exponents, vec![12; 73]);
                    let initial = if n == 6 { 1 } else { 3 };
                    assert_eq!(
                        ch.spectrum.exponent_strategy,
                        if index == 0 { initial } else { 0 }
                    );
                }
            }
        }
    }
}

fn aht_frame() -> Vec<u8> {
    super::metadata_frame(0, 0, 3, 1, |b| {
        b.write_bits(3, 0).unwrap();
        b.write_bits(2, 1).unwrap();
        b.write_bits(20, 0).unwrap();
        b.write_bit(true);
    })
}

#[test]
fn unsupported_tools_and_reserved_strategies_have_distinct_failures() {
    use codec_ac3::Eac3Feature;
    use wire_codec::{BitPos, NodeStatus};
    let reserved = silent_frame(0, 3, 3);
    let r = Decoder::new().inspect_eac3(Bytes::from(reserved));
    assert!(matches!(
        r.parsed,
        Err(Ac3Error::InvalidField {
            field: "snroffststr",
            value: 3,
            ..
        })
    ));
    let node = r.tree.find_by_path("body.bits.audfrm.snroffststr").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 56));

    for (kind, id, feature) in [
        (1, 0, Eac3Feature::DependentSubstream),
        (0, 1, Eac3Feature::AdditionalService),
    ] {
        let data = super::metadata_frame(kind, id, 3, 1, |b| b.write_bits(4, 0).unwrap());
        let header = Eac3Frame::decode_exact(&data[..]).unwrap();
        header.validate_crc().unwrap();
        let result = Decoder::new().decode_eac3(&data);
        assert!(matches!(result,Err(Ac3Error::UnsupportedEac3(v)) if v==feature));
    }

    // AHT is actually selected in the first (and only) full-band channel.
    let aht = aht_frame();
    let r = Decoder::new().inspect_eac3(Bytes::from(aht));
    assert!(matches!(
        r.parsed,
        Err(Ac3Error::UnsupportedEac3(
            Eac3Feature::AdaptiveHybridTransform
        ))
    ));
    assert_eq!(
        r.tree
            .find_by_path("body.bits.audfrm.aht[0].chahtinu")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

#[test]
fn first_block_reuse_is_rejected_at_the_strategy_not_the_mantissas() {
    use wire_codec::{BitPos, NodeStatus};
    let mut data = silent_frame(0, 0, 0);
    // numblkscod = 0: four BSI flags after compre, then ten audfrm bits.
    let bit = 32 + 19 + 4 + 10;
    data[bit / 8] &= !(0xc0 >> (bit % 8));
    let r = Decoder::new().inspect_eac3(Bytes::from(data));
    assert!(matches!(
        r.parsed,
        Err(Ac3Error::Block {
            block: 0,
            field: "chexpstr",
            value: 0
        })
    ));
    let node = r
        .tree
        .find_by_path("body.bits.audfrm.exponents[0].channel[0].chexpstr")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, bit));
}

#[test]
fn changing_codec_on_a_shared_decoder_resets_only_after_success() {
    let mut decoder = Decoder::new();
    decoder.decode_eac3(ENHANCED).unwrap();
    let mut bad = super::MONO.to_vec();
    bad[126] ^= 0x40;
    let mut uninterrupted = decoder.clone();
    assert!(decoder.decode(&bad).is_err());
    assert_eq!(
        decoder.decode_eac3(ENHANCED).unwrap(),
        uninterrupted.decode_eac3(ENHANCED).unwrap()
    );
    assert_eq!(
        decoder.decode(super::MONO).unwrap(),
        Decoder::new().decode(super::MONO).unwrap()
    );
    assert_eq!(
        decoder.decode_eac3(ENHANCED).unwrap(),
        Decoder::new().decode_eac3(ENHANCED).unwrap()
    );
}

#[test]
fn decoding_primary_keeps_each_crc_seed_and_skips_additional_programmes() {
    let dependent = super::metadata_frame(1, 0, 3, 1, |_| {});
    let additional = super::metadata_frame(0, 1, 3, 1, |_| {});
    let input = Bytes::from([ENHANCED, &dependent, &additional].concat());
    let reference = Decoder::new().decode_eac3(ENHANCED).unwrap();
    let mut decoder = Eac3Decoder::new(Eac3Selection::default());
    let output = decoder.decode(&input, None).unwrap();
    let mut pcm_decoder = Eac3Decoder::new(Eac3Selection::default());
    let pcm = pcm_decoder.decode_pcm(&input, None).unwrap();
    assert_eq!(pcm.header, output.packet);
    assert_eq!(pcm.channels, output.channels);
    assert_eq!(pcm.samples, output.samples);
    let mut damaged = input.to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(matches!(
        pcm_decoder.decode_pcm(&damaged, None),
        Err(Ac3Error::Crc { .. })
    ));
    assert_eq!(
        pcm_decoder.decode(ENHANCED, None).unwrap(),
        decoder.clone().decode(ENHANCED, None).unwrap()
    );
    assert_eq!(output.samples, reference.samples);
    assert_eq!(output.channels, reference.channels);
    assert_eq!(output.frames.len(), 1);
    assert_eq!(output.frames[0].blocks, reference.blocks);
    assert_eq!(output.packet.frames().len(), 3);
    let r = Eac3Decoder::new(Eac3Selection::default()).inspect_with_options(
        input.clone(),
        None,
        Default::default(),
    );
    assert_eq!(r.parsed.unwrap(), output);
    coverage(&r.tree, input.len());
    assert!(
        r.tree
            .find_by_path("substreams.frame[0].syncframe.body.bits.audblk[0]")
            .is_some()
    );
    assert!(
        r.tree
            .find_by_path("substreams.frame[1].syncframe.body.bits.audblk[0]")
            .is_none()
    );
    field(
        &r.tree,
        "substreams.frame[2].syncframe.header.codes.substreamid",
        (ENHANCED.len() + 64) * 8 + 18,
        3,
        SyntaxValue::UInt(1),
    );

    let expected = decoder.clone().decode(ENHANCED, None).unwrap();
    let mut bad = input.to_vec();
    *bad.last_mut().unwrap() ^= 1;
    assert!(matches!(
        decoder.decode(&bad, None),
        Err(Ac3Error::Crc { .. })
    ));
    assert!(
        decoder
            .inspect_with_options(Bytes::from(bad), None, Default::default())
            .parsed
            .is_err()
    );
    assert!(
        decoder
            .decode(&[ENHANCED, ENHANCED].concat(), None)
            .is_err()
    );
    assert_eq!(decoder.decode(ENHANCED, None).unwrap(), expected);
}

#[test]
fn decoding_multiple_short_syncframes_commits_only_the_complete_packet() {
    for (code, n) in [(0, 6), (1, 3), (2, 2), (3, 1)] {
        let single = silent_frame(0, code, 0);
        let input = Bytes::from(single.repeat(n));
        let mut decoder = Eac3Decoder::new(Eac3Selection::default());
        decoder.decode(ENHANCED, None).unwrap();
        let mut per_frame = Decoder::new();
        per_frame.decode_eac3(ENHANCED).unwrap();
        let mut traced = decoder.clone();
        let expected: Vec<f32> = (0..n)
            .flat_map(|_| per_frame.decode_eac3(&single).unwrap().samples)
            .collect();
        let mut bad = input.to_vec();
        *bad.last_mut().unwrap() ^= 1;
        assert!(decoder.decode(&bad, None).is_err());
        assert!(
            decoder
                .inspect_with_options(Bytes::from(bad), None, Default::default())
                .parsed
                .is_err()
        );
        let actual = decoder.decode(&input, None).unwrap();
        assert_eq!(actual.samples, expected);
        assert_eq!(actual.samples.len(), 1536);
        assert_eq!(actual.frames.len(), n);
        assert_eq!(actual.packet.blocks(), 6);
        let r = traced.inspect_with_options(input.clone(), None, Default::default());
        assert_eq!(r.parsed.unwrap(), actual);
        coverage(&r.tree, input.len());
        for (i, block) in actual.frames.iter().flat_map(|f| &f.blocks).enumerate() {
            let frame = i * n / 6;
            let local = i % (6 / n);
            let node = r
                .tree
                .find_by_path(&format!(
                    "substreams.frame[{frame}].syncframe.body.bits.audblk[{local}]"
                ))
                .unwrap();
            assert_eq!(
                node.span.start,
                wire_codec::BitPos::new((block.start_bit / 8) as u32, (block.start_bit % 8) as u8)
            );
            assert_eq!(
                node.span.wire_bits() as usize,
                block.end_bit - block.start_bit
            );
        }
        assert_eq!(
            decoder.decode(ENHANCED, None).unwrap().samples,
            per_frame.decode_eac3(ENHANCED).unwrap().samples
        );
    }
}
