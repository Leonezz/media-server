use super::*;
use codec_ac3::Eac3Config;

#[path = "eac3_packet.rs"]
mod packet;

#[cfg(feature = "decode")]
#[path = "eac3_decode.rs"]
mod native;

#[test]
fn dec3_covers_each_stream_and_preserves_unassigned_extension_bytes() {
    // EC3SpecificBox bodies from an FFmpeg 48 kHz mono movie and an
    // independently packed two-service record with extra speaker locations.
    static MONO_CONFIG: &[u8] = &[0x02, 0, 0x20, 0x02, 0];
    static MULTI: &[u8] = &[0x14, 1, 0x20, 0x0f, 0x03, 0x05, 0x20, 0x84, 0];
    for raw in [MONO_CONFIG, MULTI] {
        truncated::<Eac3Config>(raw);
        let bytes = Bytes::from_static(raw);
        let report = Eac3Config::inspect_bytes(bytes.clone());
        let cfg = report.parsed.unwrap();
        assert_eq!(cfg, Eac3Config::decode_exact(bytes.clone()).unwrap());
        assert_eq!(cfg.encode_to_bytes().unwrap(), bytes);
        coverage(&report.tree, raw.len());
        field(
            &report.tree,
            "fields.stream[0].bsid",
            18,
            5,
            SyntaxValue::UInt(16),
        );
        if raw == MONO_CONFIG {
            assert_eq!(cfg.data_rate_kbps(), 64);
            assert_eq!(cfg.streams().len(), 1);
            assert_eq!(cfg.streams()[0].channels(), 1);
            assert_eq!(cfg.streams()[0].sample_rate(), 48_000);
            assert_eq!(cfg.complexity_index(), None);
        } else {
            assert_eq!(cfg.data_rate_kbps(), 640);
            assert_eq!(cfg.streams().len(), 2);
            assert_eq!(cfg.streams()[0].dependent_substreams, 1);
            assert_eq!(cfg.streams()[0].channel_locations, Some(0x105));
            assert_eq!(cfg.streams()[0].channels(), 6);
            assert!(cfg.streams()[1].associated_service);
            assert_eq!(cfg.streams()[1].sample_rate(), 48_000);
            field(
                &report.tree,
                "fields.stream[0].chan_loc",
                39,
                9,
                SyntaxValue::UInt(0x105),
            );
            field(
                &report.tree,
                "fields.stream[1].fscod",
                48,
                2,
                SyntaxValue::UInt(0),
            );
        }
    }
    for suffix in [&[1, 16, 0xde, 0xad][..], &[0, 0xaa], &[0]] {
        let raw = Bytes::from([MULTI, suffix].concat());
        let report = Eac3Config::inspect_bytes(raw.clone());
        let cfg = report.parsed.unwrap();
        assert_eq!(cfg.complexity_index(), (suffix[0] == 1).then_some(16));
        assert_eq!(cfg.encode_to_bytes().unwrap(), raw);
        coverage(&report.tree, raw.len());
        field(
            &report.tree,
            "extension.flag_ec3_extension_type_a",
            79,
            1,
            SyntaxValue::Bool(suffix[0] == 1),
        );
    }
}

#[test]
fn dec3_service_modes_are_bound_to_their_own_substream() {
    // Same service code in three independent streams, acmod 0, 1 and 2.
    let raw = [0x14, 2, 0x20, 0x70, 0, 0x20, 0x72, 0, 0x20, 0x74, 0];
    let report = Eac3Config::inspect_slice(&raw);
    let cfg = report.parsed.unwrap();
    assert_eq!(cfg, Eac3Config::decode_exact(&raw[..]).unwrap());
    assert_eq!(cfg.encode_to_bytes().unwrap().as_ref(), raw);
    coverage(&report.tree, raw.len());
    for (i, label) in [None, Some("Voice-over"), Some("Karaoke")]
        .into_iter()
        .enumerate()
    {
        let path = format!("fields.stream[{i}].bsmod");
        field(&report.tree, &path, 25 + i * 24, 3, SyntaxValue::UInt(7));
        let service = report.tree.find_by_path(&path).unwrap();
        assert_eq!(service.desc.key, "codec-ac3/independent_substream@1.bsmod");
        assert_eq!(service.value_info().map(|info| info.label), label);
    }
}

#[test]
fn dec3_rejects_impossible_dependent_counts_and_mixed_clocks() {
    for (raw, path) in [
        (
            &[0x14, 0, 0x20, 0x0f, 0x12, 0][..],
            "fields.stream[0].num_dep_sub",
        ),
        (
            &[0x14, 1, 0x20, 0x0f, 0, 0x60, 0x84, 0][..],
            "fields.stream[1].fscod",
        ),
    ] {
        let report = Eac3Config::inspect_slice(raw);
        assert!(Eac3Config::decode_exact(raw).is_err() && report.parsed.is_err());
        let bad = report.tree.find_by_path(path).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
    }
}

#[test]
fn invalid_dec3_fields_have_the_same_failure_location_in_the_public_grammar() {
    for (offset, value, path) in [
        (2, 0xe0, "fields.stream[0].fscod"),
        (2, 0x10, "fields.stream[0].bsid"),
        (2, 0x21, "fields.stream[0].reserved"),
        (4, 0x20, "fields.stream[0].reserved_2"),
        (4, 1, "fields.stream[0].reserved_3"),
        (6, 17, "complexity_index_type_a"),
    ] {
        let mut raw = vec![0x02, 0, 0x20, 0x02, 0, 1, 16];
        raw[offset] = value;
        let input = Bytes::from(raw);
        let report = Eac3Config::inspect_bytes(input.clone());
        assert!(report.parsed.is_err() && Eac3Config::decode_exact(input).is_err());
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    }
    let short = Bytes::from_static(&[0x02, 0, 0x20, 2, 0, 1]);
    let report = Eac3Config::inspect_bytes(short.clone());
    assert!(Eac3Config::decode_exact(short).is_err());
    assert!(report.parsed.is_err());
    assert_eq!(
        report
            .tree
            .find_by_path("complexity_index_type_a")
            .unwrap()
            .status,
        NodeStatus::Truncated
    );
}

// First syncframe of the mono E-AC-3 track in the existing audio.mp4 fixture.
const ENHANCED: &[u8] = include_bytes!("../mono.eac3");

#[test]
fn enhanced_framing_is_distinct_from_ac3_and_complete_at_each_bit() {
    use codec_ac3::Eac3Frame;
    let raw = Bytes::from_static(ENHANCED);
    let report = Eac3Frame::inspect_bytes(raw.clone());
    let frame = report.parsed.unwrap();
    assert_eq!(frame, Eac3Frame::decode_exact(raw.clone()).unwrap());
    assert_eq!(frame.frame_size(), 256);
    assert_eq!(frame.substream_id(), 0);
    assert_eq!(frame.sample_rate(), 48_000);
    assert_eq!(frame.blocks(), 6);
    assert_eq!(frame.channels(), 1);
    assert_eq!(frame.samples_per_frame(), 1536);
    assert_eq!(frame.bsi().bsid, 16);
    assert_eq!(frame.bsi().dialnorm, 31);
    assert_eq!(frame.crc2(), 0x077d);
    frame.validate_crc().unwrap();
    coverage(&report.tree, raw.len());
    for (name, start, bits, value) in [
        ("header.codes.strmtyp", 16, 2, 0),
        ("header.codes.frmsiz", 21, 11, 127),
        ("body.bits.bsi.fscod", 32, 2, 0),
        ("body.bits.bsi.numblkscod", 34, 2, 3),
        ("body.bits.bsi.bsid", 40, 5, 16),
        ("body.bits.bsi.dialnorm", 45, 5, 31),
        ("crc2", 2032, 16, 0x077d),
    ] {
        field(&report.tree, name, start, bits, SyntaxValue::UInt(value));
    }
    for n in 0..raw.len() {
        let probe = Eac3Frame::peek_frame_len(&raw[..n]).unwrap();
        assert_eq!(probe, (n >= 6).then_some(256));
    }
    truncated::<Eac3Frame>(ENHANCED);
    let mut split = VecDeque::with_capacity(raw.len() + 1);
    split.extend(std::iter::repeat_n(0, raw.len() / 2));
    split.extend(raw[..128].iter().copied());
    split.drain(..raw.len() / 2);
    split.extend(raw[128..].iter().copied());
    assert!(!split.as_slices().1.is_empty());
    assert_eq!(Eac3Frame::decode_exact(split).unwrap(), frame);
    let extended = [ENHANCED, MONO].concat();
    assert_eq!(
        Eac3Frame::decode_prefix(extended.as_slice()).unwrap(),
        (frame, MONO.as_slice())
    );
    assert!(Eac3Frame::decode_exact(extended.as_slice()).is_err());
    assert!(Eac3Frame::inspect_bytes(extended.into()).parsed.is_err());
    assert!(Ac3Frame::decode_exact(ENHANCED).is_err());
    assert!(Eac3Frame::decode_exact(MONO.as_slice()).is_err());
    assert!(Eac3Frame::peek_frame_len(MONO).is_err());
    let mut damaged = ENHANCED.to_vec();
    damaged[71] ^= 1;
    let bad = Eac3Frame::inspect_bytes(damaged.into());
    assert!(matches!(
        bad.parsed.unwrap().validate_crc(),
        Err(Ac3Error::Crc { part: 2, .. })
    ));
    assert_eq!(
        bad.tree.find_by_path("crc2_valid").unwrap().value,
        SyntaxValue::Bool(false)
    );
}

fn metadata_frame(
    kind: u8,
    id: u8,
    blocks: u8,
    mode: u8,
    fill: impl FnOnce(&mut MsbBitWriter),
) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    for (bits, value) in [
        (2, 0),
        (2, blocks),
        (3, mode),
        (1, 0),
        (5, 16),
        (5, 31),
        (1, 0),
    ] {
        b.write_bits(bits, value.into()).unwrap();
    }
    fill(&mut b);
    let mut raw = vec![0x0b, 0x77, kind << 6 | id << 3, 31];
    raw.extend(b.into_vec());
    assert!(raw.len() <= 60);
    raw.resize(62, 0);
    let mut check = 0u16;
    for &v in &raw[2..] {
        check ^= u16::from(v) << 8;
        for _ in 0..8 {
            check = if check & 0x8000 == 0 {
                check << 1
            } else {
                (check << 1) ^ 0x8005
            };
        }
    }
    raw.extend(check.to_be_bytes());
    raw
}

fn checked_bsi(raw: &[u8]) -> SyntaxTree {
    use codec_ac3::Eac3Frame;

    let report = Eac3Frame::inspect_slice(raw);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed, Eac3Frame::decode_exact(raw).unwrap());
    parsed.validate_crc().unwrap();
    coverage(&report.tree, raw.len());
    report.tree
}

fn bsi_code(tree: &SyntaxTree, path: &str, label: &str) {
    let node = tree.find_by_path(&format!("body.bits.bsi.{path}")).unwrap();
    let schema = if path.starts_with("mixing.") {
        "mixing"
    } else {
        "enhanced_bit_stream_info"
    };
    let name = path.rsplit('.').next().unwrap();
    assert_eq!(node.desc.key, format!("codec-ac3/{schema}@1.{name}"));
    assert_eq!(node.value_info().unwrap().label, label, "{path}");
}

#[test]
fn enhanced_service_mode_uses_the_already_decoded_channel_mode() {
    for (mode, service, label) in [
        (0, 7, None),
        (0, 5, Some("Commentary")),
        (1, 7, Some("Voice-over")),
        (2, 7, Some("Karaoke")),
        (7, 7, Some("Karaoke")),
    ] {
        let raw = metadata_frame(0, 0, 3, mode, |b| {
            if mode == 0 {
                b.write_bits(6, 62).unwrap(); // dialnorm2, compr2e
            }
            b.write_bit(false); // no mixing metadata
            b.write_bit(true); // informational metadata
            b.write_bits(3, service).unwrap();
            // Remaining optional metadata flags are zero in the padded frame.
        });
        let tree = checked_bsi(&raw);
        let node = tree.find_by_path("body.bits.bsi.bsmod").unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(service));
        assert_eq!(node.value_info().map(|info| info.label), label);
        assert_eq!(tree.find_by_path("dheadphonmod").is_some(), mode == 2);
        assert_eq!(tree.find_by_path("dsurexmod").is_some(), mode == 7);
    }
}

#[test]
fn multichannel_mixing_and_production_codes_keep_their_own_gain_tables() {
    let raw = metadata_frame(0, 0, 3, 7, |b| {
        b.write_bit(true); // mixing metadata
        b.write_bits(2, 1).unwrap(); // Lt/Rt
        for gain in [1, 2, 3, 4] {
            b.write_bits(3, gain).unwrap();
        }
        b.write_bit(true);
        b.write_bits(6, 51).unwrap(); // programme at unity
        b.write_bit(true);
        b.write_bits(6, 0).unwrap(); // external programme muted
        b.write_bits(2, 3).unwrap(); // variable controls
        b.write_bits(5, 5).unwrap(); // seven bytes, including three fill bits
        b.write_bit(true); // mixdata2e
        b.write_bits(5, 0).unwrap(); // compression
        for gain in 0..=8 {
            if gain == 7 {
                b.write_bit(true); // auxiliary channels
            }
            b.write_bit(true);
            b.write_bits(4, gain).unwrap();
        }
        b.write_bits(4, 0).unwrap(); // no mixdata3, then fill
        b.write_bit(false); // no block mixing
        b.write_bit(true); // informational metadata
        b.write_bits(5, 0).unwrap(); // bsmod, copyright, original
        b.write_bits(2, 2).unwrap(); // Surround EX
        b.write_bit(true); // production metadata
        b.write_bits(5, 5).unwrap();
        b.write_bits(2, 1).unwrap(); // large room
        b.write_bit(true); // HDCD
        b.write_bits(2, 0).unwrap(); // sourcefscod, addbsie
    });
    let tree = checked_bsi(&raw);
    for (path, label) in [
        ("mixing.dmixmod", "Lt/Rt"),
        ("mixing.ltrtcmixlev", "+1.5 dB"),
        ("mixing.lorocmixlev", "0 dB"),
        ("mixing.ltrtsurmixlev", "-1.5 dB"),
        ("mixing.lorosurmixlev", "-3 dB"),
        ("mixing.pgmscl", "Programme gain"),
        ("mixing.extpgmscl", "Mute"),
        ("mixing.extpgmlscl", "-1 dB"),
        ("mixing.extpgmcscl", "-2 dB"),
        ("mixing.extpgmrscl", "-3 dB"),
        ("mixing.extpgmlsscl", "-4 dB"),
        ("mixing.extpgmrsscl", "-5 dB"),
        ("mixing.extpgmlfescl", "-6 dB"),
        ("mixing.dmixscl", "-8 dB"),
        ("mixing.extpgmaux1scl", "-10 dB"),
        ("mixing.extpgmaux2scl", "-12 dB"),
        ("dsurexmod", "Surround EX or Pro Logic IIx"),
        ("production[0].roomtyp", "Large room"),
        ("production[0].adconvtyp", "HDCD"),
    ] {
        bsi_code(&tree, path, label);
    }
    assert!(tree.find_by_path("dsurmod").is_none());
    truncated::<codec_ac3::Eac3Frame>(&raw);
}

#[test]
fn dual_mono_pan_and_stereo_matrix_codes_follow_the_channel_mode() {
    let mono = metadata_frame(0, 0, 3, 0, |b| {
        b.write_bits(5, 31).unwrap(); // second dialnorm
        b.write_bit(false); // no second compression
        b.write_bit(true); // mixing metadata
        b.write_bit(false); // no first programme scale
        b.write_bit(true);
        b.write_bits(6, 0).unwrap(); // mute the second programme
        b.write_bits(3, 0).unwrap(); // no external scale or extra controls
        for angle in [239, 240] {
            b.write_bit(true);
            b.write_bits(8, angle).unwrap();
            b.write_bits(6, 0).unwrap();
        }
        b.write_bits(3, 0).unwrap(); // no block, informational or additional metadata
    });
    let tree = checked_bsi(&mono);
    bsi_code(&tree, "mixing.pgmscl2", "Mute");
    bsi_code(&tree, "mixing.pan[0].panmean", "Clockwise angle");
    bsi_code(&tree, "mixing.pan[1].panmean", "Reserved");
    let reserved = tree.find_by_path("pan[1].panmean").unwrap();
    assert_eq!(reserved.value, SyntaxValue::UInt(240));
    assert_eq!(
        reserved.value_info().unwrap().status,
        wire_codec::ValueStatus::Reserved
    );
    assert!(tree.find_by_path("pgmscl").is_none());

    let stereo = metadata_frame(0, 0, 3, 2, |b| {
        b.write_bit(false); // no mixing metadata
        b.write_bit(true); // informational metadata
        b.write_bits(5, 0).unwrap();
        b.write_bits(2, 2).unwrap(); // Dolby Surround
        b.write_bits(2, 1).unwrap(); // no headphone processing
        b.write_bits(3, 0).unwrap(); // audprodie, sourcefscod, addbsie
    });
    let tree = checked_bsi(&stereo);
    bsi_code(&tree, "dsurmod", "Dolby Surround");
    bsi_code(&tree, "dheadphonmod", "Not encoded");
    assert!(tree.find_by_path("dsurexmod").is_none());
}

#[test]
fn premix_compression_preserves_the_gap_in_table_e_1_6() {
    for (code, label) in [(5, Some("83.3%")), (6, None), (7, Some("100%"))] {
        let raw = metadata_frame(0, 0, 3, 2, |b| {
            b.write_bit(true); // mixmdate
            b.write_bits(2, 0).unwrap(); // no programme scales
            b.write_bits(2, 1).unwrap(); // five premix control bits
            b.write_bits(2, 0).unwrap();
            b.write_bits(3, code).unwrap();
            b.write_bits(3, 0).unwrap(); // no block, informational or additional metadata
        });
        let report = codec_ac3::Eac3Frame::inspect_slice(&raw);
        report.parsed.unwrap().validate_crc().unwrap();
        let scale = report
            .tree
            .find_by_path("body.bits.bsi.mixing.premixcmpscl")
            .unwrap();
        assert_eq!(scale.value, SyntaxValue::UInt(code));
        assert_eq!(scale.value_info().map(|info| info.label), label);
    }
}

#[test]
fn short_syncframes_dual_mono_and_extension_have_independent_boundaries() {
    use codec_ac3::{Eac3Frame, Eac3StreamType};
    for (code, count) in [(0, 1), (1, 2), (2, 3), (3, 6)] {
        let raw = metadata_frame(0, 0, code, 0, |b| {
            b.write_bits(5, 21).unwrap();
            b.write_bit(true);
            b.write_bits(8, 0x7a).unwrap();
            b.write_bit(true); // mixing metadata
            b.write_bits(3, 0).unwrap(); // no programme scaling
            b.write_bits(2, 3).unwrap();
            b.write_bits(5, 0).unwrap(); // two bytes of controls
            b.write_bits(16, 0).unwrap();
            b.write_bits(2, 0).unwrap(); // no pan
            b.write_bit(true);
            for index in 0..count {
                if count > 1 {
                    b.write_bit(true);
                }
                b.write_bits(5, index.into()).unwrap();
            }
            b.write_bit(true); // informational metadata
            b.write_bits(3, 5).unwrap();
            b.write_bits(5, 0).unwrap();
            if code != 3 {
                b.write_bit(true);
            }
            b.write_bit(true); // three bytes of additional BSI
            b.write_bits(6, 2).unwrap();
            b.write_bytes(&[1, 12, 0xfe]).unwrap();
        });
        let report = Eac3Frame::inspect_slice(&raw);
        let frame = report.parsed.unwrap();
        frame.validate_crc().unwrap();
        coverage(&report.tree, 64);
        assert_eq!(frame.stream_type(), Eac3StreamType::Independent);
        assert_eq!(frame.blocks(), count);
        assert_eq!(frame.samples_per_frame(), u32::from(count) * 256);
        assert_eq!(frame.bsi().convsync, (code != 3).then_some(true));
        assert_eq!(frame.bsi().bsmod, Some(5));
        assert_eq!(frame.bsi().dialnorm2, Some(21));
        assert_eq!(frame.bsi().compr2, Some(0x7a));
        assert_eq!(frame.bsi().complexity_index_type_a, Some(12));
        assert!(
            report
                .tree
                .find_by_path("body.bits.bsi.addbsi.extra[2].addbsi_byte")
                .is_some()
        );
        truncated::<Eac3Frame>(&raw);
    }
}

#[test]
fn dependent_and_converted_frames_keep_their_own_conditional_metadata() {
    use codec_ac3::{Eac3Frame, Eac3StreamType};
    for kind in [1, 2] {
        let raw = metadata_frame(kind, 2, 3, 2, |b| {
            if kind == 1 {
                b.write_bit(true);
                b.write_bits(16, 0xa000).unwrap();
            }
            b.write_bit(false);
            b.write_bit(false);
            if kind == 2 {
                b.write_bits(6, 17).unwrap();
            }
            b.write_bit(false);
        });
        let report = Eac3Frame::inspect_slice(&raw);
        let frame = report.parsed.unwrap();
        frame.validate_crc().unwrap();
        coverage(&report.tree, 64);
        assert_eq!(
            frame.stream_type(),
            if kind == 1 {
                Eac3StreamType::Dependent
            } else {
                Eac3StreamType::Converted
            }
        );
        assert_eq!(frame.substream_id(), 2);
        assert_eq!(frame.bsi().chanmap, (kind == 1).then_some(0xa000));
        assert_eq!(
            report
                .tree
                .find_by_path("body.bits.bsi.frmsizecod")
                .is_some(),
            kind == 2
        );
    }
}

#[test]
fn illegal_sync_fields_and_auxiliary_overrun_point_at_the_offending_bits() {
    use codec_ac3::Eac3Frame;
    for (i, v, path) in [
        (2, 0xc0, "header.codes.strmtyp"),
        (3, 2, "header.codes.frmsiz"),
        (4, 0xf2, "body.bits.bsi.fscod"),
        (5, 0x50, "body.bits.bsi.bsid"),
        (252, 0xff, "body.bits.auxdata.auxdatal"),
    ] {
        let mut data = ENHANCED.to_vec();
        data[i] = v;
        if i == 252 {
            data[253] = 0xfe;
        }
        let report = Eac3Frame::inspect_slice(&data);
        assert!(report.parsed.is_err());
        assert!(Eac3Frame::decode_exact(data.as_slice()).is_err());
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.id, report.tree.diagnostics[0].node_id);
    }
}
