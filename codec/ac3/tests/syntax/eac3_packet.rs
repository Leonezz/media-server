use super::*;
use codec_ac3::Eac3Packet;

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
    p.validate_iso_sample(&cfg).unwrap();
    p.validate_crc().unwrap();
    let mut shifted = ENHANCED.to_vec();
    shifted[4] ^= 0x40;
    let changed = Eac3Packet::decode_exact(&shifted[..]).unwrap();
    assert!(changed.validate_config(&cfg).is_err());
}

fn mapped(id: u8, code: u8, mode: u8, map: u16) -> Vec<u8> {
    metadata_frame(1, id, code, mode, |b| {
        b.write_bit(true);
        b.write_bits(16, map.into()).unwrap();
    })
}

#[test]
fn all_custom_locations_preserve_coded_order_and_dec3_projection() {
    use codec_ac3::Channel::*;
    use wire_codec::FieldRole;
    // Independent wire vectors for Tables E.1.4 and F.6.1. A channel
    // group consumes one map bit and one or two coded channels.
    let cases: &[(u16, u16, &[_], &str)] = &[
        (0x8000, 0, &[FrontLeft], "L"),
        (0x4000, 0, &[FrontCenter], "C"),
        (0x2000, 0, &[FrontRight], "R"),
        (0x1000, 0, &[SideLeft], "Ls"),
        (0x0800, 0, &[SideRight], "Rs"),
        (
            0x0400,
            1,
            &[FrontLeftOfCenter, FrontRightOfCenter],
            "Lc, Rc",
        ),
        (0x0200, 2, &[BackLeft, BackRight], "Lrs, Rrs"),
        (0x0100, 4, &[BackCenter], "Cs"),
        (0x0080, 8, &[TopCenter], "Ts"),
        (
            0x0040,
            16,
            &[SurroundDirectLeft, SurroundDirectRight],
            "Lsd, Rsd",
        ),
        (0x0020, 32, &[WideLeft, WideRight], "Lw, Rw"),
        (0x0010, 64, &[TopFrontLeft, TopFrontRight], "Vhl, Vhr"),
        (0x0008, 128, &[TopFrontCenter], "Vhc"),
        (0x0004, 0, &[TopSideLeft, TopSideRight], "Lts, Rts"),
        (0x0002, 256, &[LowFrequency2], "LFE2"),
        (0x0001, 0, &[LowFrequency], "LFE"),
    ];
    for &(bits, mask, expected, label) in cases {
        let bytes = Bytes::from([unit(0, 0, 3), mapped(0, 3, expected.len() as u8, bits)].concat());
        let report = Eac3Packet::inspect_bytes(bytes.clone());
        let packet = report.parsed.unwrap();
        assert_eq!(Eac3Packet::decode_exact(bytes.clone()).unwrap(), packet);
        packet.validate_crc().unwrap();
        let map = packet.frames()[1].bsi().chanmap.unwrap();
        assert_eq!(map.bits(), bits);
        assert!(map.channels().eq(expected.iter().copied()));
        let path = "substreams.frame[1].syncframe.body.bits.bsi.chanmap";
        field(&report.tree, path, 564, 16, SyntaxValue::UInt(bits.into()));
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.role(), FieldRole::Stored);
        assert_eq!(node.meaning.as_deref(), Some(label));
        coverage(&report.tree, bytes.len());

        let raw = Bytes::from(vec![0x14, 0, 0x20, 2, 2 | (mask >> 8) as u8, mask as u8]);
        let cfg_report = Eac3Config::inspect_bytes(raw.clone());
        let cfg = cfg_report.parsed.unwrap();
        assert_eq!(cfg, Eac3Config::decode_exact(raw.clone()).unwrap());
        assert_eq!(cfg.encode_to_bytes().unwrap(), raw);
        packet.validate_iso_sample(&cfg).unwrap();
        let locations = cfg.streams()[0].channel_locations.unwrap();
        assert_eq!(locations.bits(), mask);
        let additional = if mask == 0 { &[][..] } else { expected };
        assert!(locations.channels().eq(additional.iter().copied()));
        field(
            &cfg_report.tree,
            "fields.stream[0].chan_loc",
            39,
            9,
            SyntaxValue::UInt(mask.into()),
        );
        for path in [
            "fields.stream[0].asvc",
            "fields.stream[0].num_dep_sub",
            "fields.stream[0].chan_loc",
        ] {
            assert_eq!(
                cfg_report.tree.find_by_path(path).unwrap().role(),
                FieldRole::Stored
            );
        }
        coverage(&cfg_report.tree, raw.len());
    }
}

#[test]
fn programme_ids_scope_dependent_sources_and_short_group_offsets() {
    use codec_ac3::{Channel::*, Eac3ProgramId};
    let group = [
        unit(0, 0, 2),
        mapped(0, 2, 2, 0x0200),
        metadata_frame(0, 1, 2, 3, |_| {}),
        mapped(0, 2, 1, 0x8000),
        mapped(1, 2, 1, 0x0002),
    ]
    .concat();
    let packet = Eac3Packet::decode_exact(Bytes::from(group.repeat(2))).unwrap();
    assert_eq!(packet.samples_per_channel(), 1536);
    assert!(packet.programs().map(|s| s.id().get()).eq([0, 1]));
    let primary = packet.program(Eac3ProgramId::PRIMARY).unwrap();
    assert_eq!(primary.first_frame(), 0);
    assert_eq!(primary.dependents().len(), 1);
    assert!(
        primary
            .groups()
            .map(|(start, s)| (start, s.len()))
            .eq([(0, 2), (5, 2)])
    );
    assert!(primary.routes().unwrap().iter().map(|r| r.channel).eq([
        FrontCenter,
        BackLeft,
        BackRight
    ]));
    let other = packet.program(1.try_into().unwrap()).unwrap();
    assert_eq!(other.first_frame(), 2);
    assert_eq!(other.independent().substream_id(), 1);
    assert!(
        other
            .dependents()
            .iter()
            .map(|d| d.substream_id())
            .eq([0, 1])
    );
    assert!(
        other
            .groups()
            .map(|(start, s)| (start, s.len()))
            .eq([(2, 3), (7, 3)])
    );
    assert!(
        other
            .routes()
            .unwrap()
            .iter()
            .map(|r| (r.channel, r.frame, r.coded_channel))
            .eq([
                (FrontLeft, 1, 0),
                (FrontRight, 0, 2),
                (FrontCenter, 0, 1),
                (LowFrequency2, 2, 0)
            ])
    );
    assert!(matches!(
        packet.program(2.try_into().unwrap()),
        Err(Ac3Error::MissingProgram {
            id,
            available: 2
        }) if id.get() == 2
    ));
    assert_eq!(u8::from(Eac3ProgramId::try_from(7).unwrap()), 7);
    assert!(Eac3ProgramId::try_from(8).is_err());
    let mut changed = group;
    changed.extend([unit(0, 0, 2), mapped(0, 2, 2, 0x0400)].concat());
    assert!(matches!(
        Eac3Packet::decode_exact(&changed[..]),
        Err(Ac3Error::Packet {
            frame: 6,
            field: "chanmap",
            ..
        })
    ));
}

#[test]
fn rendering_rejects_conflicting_dependents_and_excess_speakers_without_losing_inventory() {
    use codec_ac3::{Channel, Eac3ProgramId};
    let input = [
        unit(0, 0, 3),
        unit(1, 0, 3),
        unit(0, 1, 3),
        unit(1, 0, 3),
        mapped(1, 3, 1, 0x4000),
    ]
    .concat();
    let packet = Eac3Packet::decode_exact(&input[..]).unwrap();
    packet.validate_crc().unwrap();
    let default = packet
        .program(Eac3ProgramId::PRIMARY)
        .unwrap()
        .routes()
        .unwrap();
    assert_eq!(default.len(), 1);
    assert_eq!(default[0].frame, 1);
    assert_eq!(default[0].channel, Channel::FrontCenter);
    let conflict = packet
        .program(1.try_into().unwrap())
        .unwrap()
        .routes()
        .unwrap_err();
    assert!(matches!(
        conflict,
        Ac3Error::ConflictingChannel {
            first: 3,
            second: 4,
            channel: Channel::FrontCenter
        }
    ));
    assert!(conflict.to_string().ends_with("both supply C"));

    let mut wide = metadata_frame(0, 0, 3, 7, |_| {});
    for (i, bits) in [0x0400, 0x0200, 0x0040, 0x0020, 0x0010]
        .into_iter()
        .enumerate()
    {
        wide.extend(mapped(i as u8, 3, 2, bits));
    }
    wide.extend(mapped(5, 3, 1, 0x0080));
    let packet = Eac3Packet::decode_exact(&wide[..]).unwrap();
    assert_eq!(
        packet
            .program(Eac3ProgramId::PRIMARY)
            .unwrap()
            .routes()
            .unwrap()
            .len(),
        16
    );
    wide.extend(mapped(6, 3, 1, 0x0008));
    let packet = Eac3Packet::decode_exact(&wide[..]).unwrap();
    packet.validate_crc().unwrap();
    assert!(matches!(
        packet.program(Eac3ProgramId::PRIMARY).unwrap().routes(),
        Err(Ac3Error::ProgramChannels {
            id: Eac3ProgramId::PRIMARY,
            max: 16
        })
    ));
}

#[test]
fn dependent_channel_pairs_and_second_lfe_match_dec3_bit_order() {
    let bytes = [unit(0, 0, 3), mapped(0, 3, 2, 0x0400), mapped(1, 3, 1, 2)].concat();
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
        let split = crate::split_buffer(&bytes, n);
        assert_eq!(Eac3Packet::decode_exact(split).unwrap(), p);
    }
    let bad = [unit(0, 0, 3), mapped(0, 3, 1, 0x0400)].concat();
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
