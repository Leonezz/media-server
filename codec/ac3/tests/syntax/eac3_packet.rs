use super::*;
use codec_ac3::{Eac3Aggregate, Eac3Packet};
use wire_codec::{WireDecodeWith, WireInspectWith};

fn unit(kind: u8, id: u8, code: u8) -> Vec<u8> {
    metadata_frame(kind, id, code, 1, |_| {})
}

#[test]
fn packets_index_synchronous_services_and_match_the_configuration() {
    let first = unit(0, 0, 2);
    let dep = unit(1, 0, 2);
    let second = unit(0, 1, 2);
    let input = Bytes::from(
        [&first, &dep, &second, &first, &dep, &second]
            .into_iter()
            .flatten()
            .copied()
            .collect::<Vec<_>>(),
    );
    let r = Eac3Packet::inspect_bytes(input.clone());
    let packet = r.parsed.unwrap();
    assert_eq!(packet, Eac3Packet::decode_exact(input.clone()).unwrap());
    assert_eq!(packet.independent_substreams(), 2);
    assert_eq!(packet.blocks(), 6);
    assert_eq!(packet.samples_per_channel(), 1536);
    assert_eq!(packet.sample_rate(), 48000);
    assert_eq!(packet.frames().len(), 6);
    assert_eq!(packet.frame_ranges().nth(3), Some(192..256));
    assert_eq!(packet.primary().channels(), 1);
    coverage(&r.tree, input.len());
    field(
        &r.tree,
        "substreams.frame[4].syncframe.header.codes.strmtyp",
        4 * 512 + 16,
        2,
        SyntaxValue::UInt(1),
    );
    field(
        &r.tree,
        "substreams.frame[5].syncframe.header.codes.substreamid",
        5 * 512 + 18,
        3,
        SyntaxValue::UInt(1),
    );
    let config = Eac3Config::decode_exact(&[0x14, 1, 0x20, 2, 2, 0, 0x20, 2, 0][..]).unwrap();
    packet.validate_config(&config).unwrap();
    packet.validate_iso_sample(&config).unwrap();
    let derived = Eac3Config::from_packet(&packet).unwrap();
    assert!(config.matches_inband(&derived));
    assert_eq!(derived.data_rate_kbps(), 96);
    assert_eq!(derived.streams(), config.streams());
    let short = Eac3Packet::decode_exact(input.slice(..192)).unwrap();
    short.validate_config(&config).unwrap();
    assert_eq!(short.blocks(), 3);
    assert!(short.validate_iso_sample(&config).is_err());
    for raw in [
        &[0x14, 0, 0x20, 2, 0][..],
        &[0x14, 1, 0x20, 2, 0, 0x20, 2, 0],
        &[0x14, 1, 0x20, 2, 2, 0, 0x20, 4, 0],
    ] {
        let cfg = Eac3Config::decode_exact(raw).unwrap();
        assert!(packet.validate_config(&cfg).is_err());
    }
}

#[test]
fn aggregate_stops_before_the_next_group_would_exceed_six_blocks() {
    let short = [unit(0, 0, 2), unit(1, 0, 2)].concat();
    let long = [unit(0, 0, 3), unit(1, 0, 3)].concat();
    for (first, next, blocks) in [(&short, &long, 3), (&long, &short, 6)] {
        let input = Bytes::from([first.as_slice(), next].concat());
        let (packet, tail) = Eac3Packet::decode_with_prefix(input.clone(), Eac3Aggregate).unwrap();
        let (report, suffix) = Eac3Packet::inspect_prefix_with(input.clone(), Eac3Aggregate);
        assert_eq!(report.parsed.unwrap(), packet);
        assert_eq!(packet.blocks(), blocks);
        assert_eq!(packet.frames().len(), 2);
        assert_eq!(tail, next.as_slice());
        assert_eq!(suffix, tail);
        assert_eq!(tail.as_ptr(), input[first.len()..].as_ptr());
        coverage(&report.tree, first.len());
        assert!(Eac3Packet::decode_exact(input).is_err());
    }
}

#[test]
fn dec3_peak_tracks_synchronous_groups_instead_of_averaging_the_packet() {
    // Same-sized groups span one, two and three blocks at 48 kHz.
    // The first has an independent and a dependent stream at 96 kb/s each.
    let input = (0..3)
        .flat_map(|code| [unit(0, 0, code), unit(1, 0, code)])
        .flatten()
        .collect::<Vec<_>>();
    let packet = Eac3Packet::decode_exact(input.as_slice()).unwrap();
    assert_eq!(packet.bit_rate(), 96_000);
    let cfg = Eac3Config::from_packet(&packet).unwrap();
    assert_eq!(cfg.data_rate_kbps(), 192);
    packet.validate_iso_sample(&cfg).unwrap();
}

#[test]
fn fractional_word_padding_at_44100_hz_keeps_the_nominal_dec3_rate() {
    // FFmpeg's 64 kb/s, 44.1 kHz stream alternates 139 and 140 words
    // per six blocks. Its dec3 advertises 64 throughout.
    for words in [139_u16, 140] {
        let mut raw = ENHANCED[..ENHANCED.len() - 2].to_vec();
        raw[2..4].copy_from_slice(&(words - 1).to_be_bytes());
        raw[4] = 0x72; // fscod=1, six blocks, mono, no LFE
        raw.resize(usize::from(words) * 2 - 2, 0);
        raw.extend_from_slice(&wire_codec::crc::crc16_8005(0, &raw[2..]).to_be_bytes());
        let packet = Eac3Packet::decode_exact(raw.as_slice()).unwrap();
        packet.validate_crc().unwrap();
        let cfg = Eac3Config::from_packet(&packet).unwrap();
        assert_eq!(cfg.data_rate_kbps(), 64);
    }
}

#[test]
fn aggregate_boundary_includes_all_synchronous_substreams_and_preserves_the_next_primary() {
    let group = [unit(0, 0, 2), unit(1, 0, 2), unit(0, 1, 2)].concat();
    let input = Bytes::from(group.repeat(3));
    let (packet, tail) = Eac3Packet::decode_with_prefix(input.clone(), Eac3Aggregate).unwrap();
    let (report, suffix) = Eac3Packet::inspect_prefix_with(input.clone(), Eac3Aggregate);
    assert_eq!(report.parsed.unwrap(), packet);
    assert_eq!(packet.samples_per_channel(), Eac3Packet::ISO_SAMPLE_TICKS);
    assert_eq!(tail, group);
    assert_eq!(tail, suffix);
    coverage(&report.tree, input.len() - tail.len());
    field(
        &report.tree,
        "substreams.frame[5].syncframe.header.codes.substreamid",
        5 * 512 + 18,
        3,
        SyntaxValue::UInt(1),
    );
    assert!(Eac3Packet::decode_exact(input.clone()).is_err());
    let (short, empty) = Eac3Packet::decode_with_prefix(tail, Eac3Aggregate).unwrap();
    assert_eq!(short.samples_per_channel(), 768);
    assert!(empty.is_empty());
    for n in 0..group.len() {
        let truncated = input.slice(..n);
        let (report, tail) = Eac3Packet::inspect_prefix_with(truncated.clone(), Eac3Aggregate);
        let mut reader = ByteReader::from_bytes(truncated);
        let result = Eac3Packet::decode_with(&mut reader, Eac3Aggregate);
        assert_eq!(reader.into_inner(), tail);
        match result {
            Ok(packet) => assert_eq!(report.parsed.unwrap(), packet),
            Err(error) => {
                assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
                assert!(!report.tree.diagnostics.is_empty());
            }
        }
    }
}

#[test]
fn packet_order_and_block_boundaries_are_checked_before_returning_a_partial_program() {
    for frames in [
        vec![unit(1, 0, 3)],
        vec![unit(0, 1, 3)],
        vec![unit(0, 0, 3), unit(0, 2, 3)],
        vec![unit(0, 0, 3), unit(1, 1, 3)],
        vec![unit(2, 0, 3), unit(1, 0, 3)],
        vec![unit(0, 0, 3), unit(1, 0, 2)],
        vec![unit(0, 0, 2), unit(0, 1, 2), unit(0, 0, 2)],
        vec![unit(0, 0, 2), unit(0, 0, 2), unit(1, 0, 2)],
        vec![unit(0, 0, 2), unit(1, 0, 2), unit(0, 0, 2), unit(0, 1, 2)],
        vec![unit(0, 0, 3), unit(0, 0, 0)],
        vec![unit(0, 0, 0); 7],
        vec![unit(0, 0, 0), metadata_frame(0, 0, 0, 2, |_| {})],
    ] {
        let input = Bytes::from(frames.concat());
        let r = Eac3Packet::inspect_bytes(input.clone());
        assert!(
            matches!(r.parsed, Err(Ac3Error::Packet { .. })),
            "{:?}",
            r.parsed
        );
        assert!(!r.tree.diagnostics.is_empty());
        assert!(matches!(
            Eac3Packet::decode_exact(input),
            Err(Ac3Error::Packet { .. })
        ));
    }
    let mut raw = unit(0, 0, 0);
    raw.extend([0x0b, 0x77, 0]);
    let mut reader = ByteReader::from_bytes(Bytes::copy_from_slice(&raw));
    assert!(Eac3Packet::decode(&mut reader).is_err());
    let (r, tail) = Eac3Packet::inspect_prefix(Bytes::from(raw));
    assert_eq!(tail, reader.into_inner());
    assert!(r.parsed.is_err());
    field(
        &r.tree,
        "substreams.frame[0].syncframe.header.syncword",
        0,
        16,
        SyntaxValue::UInt(0x0b77),
    );
    assert!(
        r.tree
            .find_by_path("substreams.frame[1].syncframe.header")
            .is_some()
    );
}

#[test]
fn grouped_syncframes_are_bounded_and_each_crc_is_reported_separately() {
    let mut round = Vec::new();
    for i in 0..8 {
        round.extend(unit(0, i, 0));
        for j in 0..8 {
            round.extend(unit(1, j, 0));
        }
    }
    let mut bytes = round.repeat(6);
    let packet = Eac3Packet::decode_exact(&bytes[..]).unwrap();
    assert_eq!(packet.frames().len(), 432);
    assert_eq!(packet.independent_substreams(), 8);
    packet.validate_crc().unwrap();
    bytes[127] ^= 1;
    let changed = Eac3Packet::decode_exact(&bytes[..]).unwrap();
    assert!(changed.frames()[0].validate_crc().is_ok());
    assert!(changed.frames()[1].validate_crc().is_err());
    assert!(changed.validate_crc().is_err());
    bytes.extend(round);
    assert!(Eac3Packet::decode_exact(&bytes[..]).is_err());
}

#[test]
fn one_frame_packet_keeps_the_original_truncation_and_checksum_boundaries() {
    truncated::<Eac3Packet>(ENHANCED);
    let cfg = Eac3Config::decode_exact(&[0x02, 0, 0x20, 2, 0][..]).unwrap();
    let p = Eac3Packet::decode_exact(ENHANCED).unwrap();
    assert_eq!(Eac3Config::from_packet(&p).unwrap(), cfg);
    p.validate_iso_sample(&cfg).unwrap();
    p.validate_crc().unwrap();
    let mut shifted = ENHANCED.to_vec();
    shifted[4] ^= 0x40;
    let changed = Eac3Packet::decode_exact(&shifted[..]).unwrap();
    assert!(changed.validate_config(&cfg).is_err());
}

#[test]
fn dependent_channel_pairs_and_second_lfe_match_dec3_bit_order() {
    let frame = |id, mode, map| {
        metadata_frame(1, id, 3, mode, |b| {
            b.write_bit(true);
            b.write_bits(16, map).unwrap();
        })
    };
    let bytes = [unit(0, 0, 3), frame(0, 2, 0x0400), frame(1, 1, 2)].concat();
    let p = Eac3Packet::decode_exact(&bytes[..]).unwrap();
    let config = Eac3Config::decode_exact(&[0x14, 0, 0x20, 2, 5, 1][..]).unwrap();
    p.validate_iso_sample(&config).unwrap();
    let other = Eac3Config::decode_exact(&[0x14, 0, 0x20, 2, 4, 1][..]).unwrap();
    assert!(matches!(
        p.validate_config(&other),
        Err(Ac3Error::Packet {
            field: "chan_loc",
            ..
        })
    ));
    for n in 0..bytes.len() {
        let mut split = VecDeque::with_capacity(bytes.len());
        split.resize(bytes.len() - n, 0);
        split.extend(&bytes[..n]);
        split.drain(..bytes.len() - n);
        split.extend(&bytes[n..]);
        assert_eq!(Eac3Packet::decode_exact(split).unwrap(), p);
    }
    let bad = [unit(0, 0, 3), frame(0, 1, 0x0400)].concat();
    let r = Eac3Packet::inspect_bytes(Bytes::from(bad.clone()));
    assert!(r.parsed.is_err());
    assert!(Eac3Packet::decode_exact(&bad[..]).is_err());
    let map = r
        .tree
        .find_by_path("substreams.frame[1].syncframe.body.bits.bsi.chanmap")
        .unwrap();
    assert_eq!(map.status, NodeStatus::Invalid);
    assert_eq!(map.span.wire_bits(), 16);
}

#[test]
fn elementary_boundaries_follow_the_next_primary_even_for_short_groups() {
    let first = unit(0, 0, 2);
    let dep = unit(1, 0, 2);
    let stereo = unit(0, 1, 2);
    let second = unit(0, 0, 3);
    let group = [&first[..], &dep, &stereo].concat();
    let tail = [&group[..], &second].concat();
    for n in 0..6 {
        assert_eq!(Eac3Packet::elementary_len(&first[..n]).unwrap(), None);
    }
    for n in 6..=first.len() {
        assert_eq!(
            Eac3Packet::elementary_len(&first[..n]).unwrap(),
            Some(first.len())
        );
    }
    assert_eq!(
        Eac3Packet::elementary_len(&tail).unwrap(),
        Some(group.len())
    );
    assert_eq!(
        Eac3Packet::elementary_len(&tail[..first.len() + 6]).unwrap(),
        Some(first.len() + dep.len())
    );
    assert_eq!(
        Eac3Packet::elementary_len(&group).unwrap(),
        Some(group.len())
    );
    let p = Eac3Packet::decode_exact(&tail[..group.len()]).unwrap();
    assert_eq!((p.frames().len(), p.blocks()), (3, 3));
    assert_eq!(
        Eac3Packet::elementary_len(&second).unwrap(),
        Some(second.len())
    );
    assert!(Eac3Packet::elementary_len(&dep).is_err());
    assert!(Eac3Packet::elementary_len(&stereo).is_err());
    let mut invalid = first.clone();
    invalid[5] = 8 << 3;
    assert!(Eac3Packet::elementary_len(&invalid).is_err());
    let many = [&first[..], &dep.repeat(72)].concat();
    assert!(Eac3Packet::elementary_len(&many).is_err());
}
