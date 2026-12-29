//! Keep the elementary stream and its selected parameter versions fixed while
//! moving boundaries between PES packets and between transport packets.
use analyzer_inputs::{
    AnalysisSession, DecoderParameters, EntityAnchor, FrameKind, Inputs, ParameterDeclaration,
    ParameterKind, ParameterOutcome, SubUnitId,
};
use codec_h264::{nalu::NalUnit, sps::Sps};
use codec_hevc::{params::HevcSps, ptl::HevcLevel};
use mpegts_formats::{
    M2TS_PACKET_LEN, TS_204_PACKET_LEN, TS_MAX_PAYLOAD_LEN, TS_PACKET_LEN, TsPacket, stream_type,
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteWriter, WireDecode, WireEncode, WireInspect,
    nalu::{split_annexb_nalus, write_annexb_start_code},
};

use super::{
    vvc_fixture::{BASE, second_pes, transport},
    with_stride,
};

// Both fixtures begin with [VPS,] SPS, PPS, a complete IDR and a P slice.
fn first_gop(kind: u8) -> (Vec<Bytes>, Bytes) {
    let (raw, count): (&'static [u8], usize) = match kind {
        stream_type::AVC => (include_bytes!("../../../decode/tests/avc_cavlc.h264"), 3),
        stream_type::HEVC => (include_bytes!("../../../decode/tests/translation.h265"), 4),
        _ => unreachable!(),
    };
    let mut units = split_annexb_nalus(Bytes::from_static(raw));
    let delta = units.remove(count);
    units.truncate(count);
    (units, delta)
}

fn first_picture(kind: u8) -> Vec<Bytes> {
    first_gop(kind).0
}

fn annex_b(nalus: &[Bytes]) -> Vec<u8> {
    let mut buf = BytesMut::new();
    let mut writer = ByteWriter::new(&mut buf);
    for nal in nalus {
        write_annexb_start_code(&mut writer, true);
        writer.write_slice(nal);
    }
    buf.to_vec()
}

fn change_level(kind: u8, original: &Bytes) -> Bytes {
    if kind == stream_type::AVC {
        let mut sps = Sps::try_from(&NalUnit::decode_exact(original.clone()).unwrap()).unwrap();
        const AVC_LEVEL_2_0: u8 = 20;
        sps.level_idc = AVC_LEVEL_2_0;
        return sps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    }
    // Re-encoding a minimal SPS would also change coding tools needed by the IDR.
    let report = HevcSps::inspect_slice(original);
    let level = report
        .tree
        .find_by_path("sps_rbsp.profile_tier_level.general_level_idc")
        .unwrap()
        .span
        .byte_range();
    let mut updated = original.to_vec();
    updated[level].copy_from_slice(&[HevcLevel::L2_0.get()]);
    Bytes::from(updated)
}

fn check_owner(
    session: &AnalysisSession,
    owner: ParameterDeclaration,
    nal: &Bytes,
    users: &[SubUnitId],
) {
    let unit = session.sub_unit(owner.unit.unwrap()).unwrap();
    assert_eq!(unit.frame_id, owner.frame);
    assert!(
        session
            .parameter_declarations(owner.frame)
            .unwrap()
            .iter()
            .any(|d| *d == owner)
    );
    assert_eq!(
        session
            .source
            .gather_bytes(session.unit_ranges(unit), nal.len())
            .unwrap(),
        *nal
    );
    let actual = session.parameter_users(owner).unwrap();
    assert!(
        actual.iter().eq(users),
        "{owner:?} expected {users:?}, got {actual:?}"
    );
}

#[test]
fn avc_same_id_sps_replacement_across_pes() {
    check_replacement(stream_type::AVC);
}

#[test]
fn hevc_same_id_sps_replacement_across_pes() {
    check_replacement(stream_type::HEVC);
}

fn check_replacement(kind: u8) {
    let units = first_picture(kind);
    let [vps @ .., sps, pps, idr] = units.as_slice() else {
        unreachable!()
    };
    let initial = annex_b(&units);
    let sets = annex_b(&units[..units.len() - 1]);
    let updated = change_level(kind, sps);
    assert_eq!(sps.len(), updated.len());
    assert_eq!(sps.iter().zip(&updated).filter(|(a, b)| a != b).count(), 1);
    let replacement = annex_b(std::slice::from_ref(&updated));
    let picture = annex_b(std::slice::from_ref(idr));
    let together = [replacement.as_slice(), &picture].concat();
    let pts = Some(BASE + 3_600);
    let first = (initial.as_slice(), Some(BASE), None);
    let second = (together.as_slice(), pts, None);
    let first_idr = (picture.as_slice(), Some(BASE), None);
    let second_idr = (picture.as_slice(), pts, None);
    for parts in [
        vec![first, second],
        vec![first, (&replacement, None, None), second_idr],
        vec![first, (&replacement, pts, None), second_idr],
        vec![(&sets, None, None), first_idr, second],
        vec![(&sets, Some(BASE), None), first_idr, second],
    ] {
        let wire = transport(kind, &parts);
        let session = Inputs::from_bytes("replace.ts", wire.into(), None).unwrap();
        let coverage = session.parameter_coverage();
        assert!(coverage.is_complete(), "{kind} {coverage:?}");
        let slices: Vec<_> = session
            .frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::VideoKey)
            .map(|frame| session.picture_references(frame.id).unwrap().slices[0].sub_unit_id)
            .collect();
        let &[a, b] = slices.as_slice() else {
            panic!("expected two IDRs")
        };
        let first = session.parameter_activation(a).unwrap();
        let second = session.parameter_activation(b).unwrap();
        let old = first.sps.unwrap();
        let new = second.sps.unwrap();
        assert_eq!(old.id, new.id);
        assert_ne!(
            old,
            new,
            "PES timestamps {:?}",
            parts.iter().map(|p| p.1).collect::<Vec<_>>()
        );
        check_owner(&session, old, sps, &[a]);
        check_owner(&session, new, &updated, &[b]);
        assert_eq!(first.pps, second.pps);
        check_owner(&session, first.pps.unwrap(), pps, &[a, b]);
        assert_eq!(first.vps, second.vps);
        if let [vps] = vps {
            check_owner(&session, first.vps.unwrap(), vps, &[a, b]);
        }
        // One installation per original parameter and just one replacement.
        let changes: Vec<_> = session
            .frames
            .iter()
            .flat_map(|f| session.parameter_changes(f.id))
            .collect();
        assert_eq!(changes.len(), units.len());
        assert!(
            changes
                .iter()
                .all(|c| c.outcome == ParameterOutcome::Installed)
        );
        assert_eq!(changes.last().unwrap().unit, new.unit);
        let graph = session.presentation();
        assert_eq!(graph.configurations().len(), 2);
        let previous = &graph.configurations()[0];
        let current = &graph.configurations()[1];
        assert_eq!(current.previous, Some(previous.id));
        assert_eq!(current.units, [new.unit.unwrap()]);
        assert_eq!(previous.units.len(), units.len() - 1);
        assert!(previous.units.contains(&old.unit.unwrap()));
        assert!(previous.units.contains(&first.pps.unwrap().unit.unwrap()));
        assert_eq!(
            graph.action_for_unit(old.unit.unwrap()).unwrap().record,
            previous.record
        );
        assert_eq!(
            graph.action_for_unit(new.unit.unwrap()).unwrap().record,
            current.record
        );
        assert_eq!(graph.samples().len(), 2);
        assert_eq!(graph.samples()[0].configuration, Some(previous.id));
        assert_eq!(graph.samples()[1].configuration, Some(current.id));
        assert!(
            session
                .frame(current.record)
                .unwrap()
                .payload_range
                .is_empty()
        );
    }
}

// High profile with explicit 8-bit 4:2:0. The IDR from avc_cavlc.h264
// decodes to the same pixels with either SPS.
const HIGH_8_BIT: Bytes = Bytes::from_static(&[
    0x67, 0x64, 0x00, 0x0a, 0xac, 0xb4, 0x21, 0x34, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00,
    0x06, 0x41, 0xe2, 0x44, 0xd4,
]);

#[test]
fn avc_unusable_repeat_preserves_suspended_pps_until_the_original_sps_returns() {
    // libx264 High 10, 64x64, QP 11, CAVLC. pic_init_qp_minus26=-27
    // is valid at 10 bits but not during the temporary 8-bit interval.
    let nals = [
        Bytes::from_static(&[
            0x67, 0x6e, 0x00, 0x0a, 0xa6, 0xcb, 0x42, 0x13, 0x60, 0x22, 0x00, 0x00, 0x03, 0x00,
            0x02, 0x00, 0x00, 0x03, 0x00, 0x04, 0x1e, 0x24, 0x4d, 0x40,
        ]),
        Bytes::from_static(&[0x68, 0xcf, 0x01, 0xbc, 0xb2, 0x2c]),
        Bytes::from_static(&[
            0x65, 0x88, 0x84, 0x3a, 0x11, 0x8a, 0x00, 0x02, 0x0d, 0x31, 0xc0, 0x00, 0x94, 0x70,
            0x00, 0x25, 0x27, 0x27, 0x27, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7,
            0x80,
        ]),
        Bytes::from_static(&[0x41, 0x9a, 0x26, 0x28, 0x23]),
        Bytes::from_static(&[
            0x65, 0x88, 0x82, 0x0e, 0x84, 0x62, 0x80, 0x00, 0x83, 0x4c, 0x70, 0x00, 0x25, 0x1c,
            0x00, 0x09, 0x49, 0xc9, 0xc9, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75,
            0xe0,
        ]),
    ];

    let first = annex_b(&nals[..3]);
    let delta = annex_b(&nals[3..4]);
    let temporary = annex_b(&[HIGH_8_BIT]);
    let repeated = annex_b(&nals[1..2]);
    let last = annex_b(&[nals[0].clone(), nals[4].clone()]);
    for repeat in [false, true] {
        let mut parts = vec![
            (first.as_slice(), Some(BASE), None),
            (delta.as_slice(), Some(BASE + 3600), None),
            (temporary.as_slice(), None, None),
        ];
        if repeat {
            parts.push((repeated.as_slice(), None, None));
        }
        parts.push((last.as_slice(), Some(BASE + 7200), None));
        let wire = transport(stream_type::AVC, &parts);
        let session = Inputs::from_bytes("suspended.ts", wire.into(), None).unwrap();

        let mut slices = Vec::new();
        for frame in session
            .frames
            .iter()
            .filter(|frame| matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        {
            let (_, body) = session
                .avc_decoder_parameters(frame.id)
                .unwrap()
                .decoder_ebsp(0)
                .unwrap();
            assert_eq!(body, &nals[1][NalUnit::HEADER_LEN..]);
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            slices.push(slice);
        }
        assert_eq!(slices.len(), 3);
        let pps = session
            .parameter_activation(slices[0])
            .unwrap()
            .pps
            .unwrap();
        check_owner(&session, pps, &nals[1], &slices);
        let repeated = session
            .frames
            .iter()
            .flat_map(|f| session.parameter_changes(f.id))
            .filter(|c| c.kind == ParameterKind::Pps && c.outcome == ParameterOutcome::Unchanged)
            .count();
        assert_eq!(repeated, usize::from(repeat));
        assert!(session.parameter_coverage().is_complete());
    }
}

#[test]
fn avc_repeated_pps_restores_slice_context_without_moving_its_declaration() {
    use codec_h264::sps::chroma_format_idc::ChromaFormatIdc;

    let units = first_picture(stream_type::AVC);
    let high = HIGH_8_BIT;
    let first = annex_b(&units);
    let update = annex_b(std::slice::from_ref(&high));
    let repeat = annex_b(&units[1..2]);
    let idr = annex_b(&units[2..]);
    // Also force a genuine change of sampling format before returning to
    // 4:2:0. The PPS must be revalidated even inside one PES.
    let mut other = Sps::from_complete_ebsp(&high[NalUnit::HEADER_LEN..]).unwrap();
    const HIGH_422: u8 = 122;
    other.profile_idc = HIGH_422;
    other
        .profile_idc_related
        .as_mut()
        .unwrap()
        .chroma_format_idc = ChromaFormatIdc::Chroma422;
    let together = annex_b(&[
        other.try_to_nalu().unwrap().encode_to_bytes().unwrap(),
        high.clone(),
        units[1].clone(),
        units[2].clone(),
    ]);
    let first = (first.as_slice(), Some(BASE), None);
    let pts = Some(BASE + 3600);
    for parts in [
        vec![
            first,
            (&update, None, None),
            (&repeat, None, None),
            (&idr, pts, None),
        ],
        vec![first, (&together, pts, None)],
    ] {
        let wire = transport(stream_type::AVC, &parts);
        let session = Inputs::from_bytes("profile.ts", wire.into(), None).unwrap();
        let coverage = session.parameter_coverage();
        assert!(coverage.is_complete(), "{coverage:?}");
        let pictures: Vec<_> = session
            .frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::VideoKey)
            .map(|frame| session.picture_references(frame.id).unwrap().slices[0].sub_unit_id)
            .collect();
        let &[a, b] = pictures.as_slice() else {
            panic!("expected two IDRs")
        };
        let before = session.parameter_activation(a).unwrap();
        let after = session.parameter_activation(b).unwrap();
        check_owner(&session, before.sps.unwrap(), &units[0], &[a]);
        check_owner(&session, after.sps.unwrap(), &high, &[b]);
        assert_eq!(before.pps, after.pps);
        check_owner(&session, after.pps.unwrap(), &units[1], &[a, b]);
        let change = session
            .frames
            .iter()
            .flat_map(|frame| session.parameter_changes(frame.id))
            .next_back()
            .unwrap();
        assert_eq!(change.outcome, ParameterOutcome::Unchanged);
        assert_ne!(change.unit, after.pps.unwrap().unit);
        assert_eq!(
            session.presentation().configurations()[1].units,
            [after.sps.unwrap().unit.unwrap()]
        );
    }
}

#[test]
fn hevc_other_layers_cannot_replace_base_layer_parameter_owners() {
    use codec_hevc::nalu::{HevcLayerId, HevcNalUnit};

    let units = first_picture(stream_type::HEVC);
    let first = annex_b(&units);
    for (source, kind) in
        units
            .iter()
            .zip([ParameterKind::Vps, ParameterKind::Sps, ParameterKind::Pps])
    {
        let mut other = HevcNalUnit::decode_exact(source.clone()).unwrap();
        other.header.layer_id = HevcLayerId::try_new(1).unwrap();
        let bytes = other.encode_to_bytes().unwrap();
        let second = annex_b(&[bytes.clone(), units[3].clone()]);
        let wire = transport(
            stream_type::HEVC,
            &[
                (&first, Some(BASE), None),
                (&second, Some(BASE + 3600), None),
            ],
        );
        let session = Inputs::from_bytes("layers.ts", wire.into(), None).unwrap();
        let pictures: Vec<_> = session
            .frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::VideoKey)
            .collect();
        let &[a, b] = pictures.as_slice() else {
            panic!("expected both base-layer pictures");
        };
        let [change] = session.parameter_changes(b.id) else {
            panic!("expected one physical parameter NAL");
        };
        assert_eq!(
            (change.kind, change.id, change.outcome),
            (kind, None, ParameterOutcome::Ignored)
        );
        let unit = session.sub_unit(change.unit.unwrap()).unwrap();
        assert_eq!(
            session
                .source
                .gather_bytes(session.unit_ranges(unit), bytes.len())
                .unwrap(),
            bytes
        );
        let [first, second] = [a, b].map(|frame| {
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            session.parameter_activation(slice).unwrap()
        });
        assert_eq!(first, second);
        assert_eq!(session.presentation().configurations().len(), 1);
        assert!(session.parameter_coverage().is_complete());
    }
}

#[test]
fn hevc_unusable_pps_only_blocks_its_own_slot_until_replaced() {
    use codec_hevc::params::{HevcPps, HevcPpsId};

    let units = first_picture(stream_type::HEVC);
    let first = annex_b(&units);
    let restore = annex_b(&units[2..]);
    // The same unsupported POC reset extension with PPS ID 0 or 1.
    for (id, poc_reset) in [
        (
            0,
            Bytes::from_static(&[0x44, 1, 0xc5, 0xf5, 0x81, 0x15, 2, 0xa0]),
        ),
        (
            1,
            Bytes::from_static(&[0x44, 1, 0x51, 0x7d, 0x60, 0x45, 0x40, 0xa8]),
        ),
    ] {
        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(id).unwrap(),
            ..Default::default()
        }
        .to_nalu();
        let encoded = pps.encode_to_bytes().unwrap();
        // The demuxer reads the IDs and flags. The slice decoder needs the
        // rest of the PPS.
        let truncated = encoded.slice(..4);
        for unusable in [truncated, poc_reset] {
            let update = annex_b(&[unusable, units[3].clone()]);
            let wire = transport(
                stream_type::HEVC,
                &[
                    (&first, Some(BASE), None),
                    (&update, Some(BASE + 3600), None),
                    (&restore, Some(BASE + 7200), None),
                ],
            );
            let session = Inputs::from_bytes("slot.ts", wire.into(), None).unwrap();
            let pictures: Vec<_> = session
                .frames
                .iter()
                .filter(|frame| frame.kind == FrameKind::VideoKey)
                .collect();
            let &[a, b, c] = pictures.as_slice() else {
                panic!("expected three IDRs")
            };
            let [change] = session.parameter_changes(b.id) else {
                panic!("expected one PPS")
            };
            assert_eq!(
                (change.id, change.outcome),
                (Some(id), ParameterOutcome::Installed)
            );
            let first_slice = session.picture_references(a.id).unwrap().slices[0].sub_unit_id;
            let restored = session.picture_references(c.id).unwrap().slices[0].sub_unit_id;
            let before = session.parameter_activation(first_slice).unwrap();
            let after = session.parameter_activation(restored).unwrap();
            assert_eq!(before.sps, after.sps);
            assert_eq!(before.vps, after.vps);
            if id == 0 {
                assert!(session.picture_references(b.id).is_none());
                assert_eq!(session.parameter_coverage().failed_pictures, 1);
                check_owner(&session, before.pps.unwrap(), &units[2], &[first_slice]);
                check_owner(&session, after.pps.unwrap(), &units[2], &[restored]);
                assert_eq!(after.pps.unwrap().frame, c.id);
            } else {
                let middle = session.picture_references(b.id).unwrap().slices[0].sub_unit_id;
                assert_eq!(session.parameter_activation(middle), Some(before));
                assert_eq!(before, after);
                check_owner(
                    &session,
                    before.pps.unwrap(),
                    &units[2],
                    &[first_slice, middle, restored],
                );
                assert!(session.parameter_coverage().is_complete());
            }
        }
    }
}

#[test]
fn avc_individual_parameter_pes_and_identical_repeats() {
    check_individual_parameters(stream_type::AVC);
}

#[test]
fn hevc_individual_parameter_pes_and_identical_repeats() {
    check_individual_parameters(stream_type::HEVC);
}

fn check_individual_parameters(kind: u8) {
    let units = first_picture(kind);
    let sps = units.len() - 3;
    let idr = units.len() - 1;
    let mut packets: Vec<_> = units
        .iter()
        .map(|n| annex_b(std::slice::from_ref(n)))
        .collect();
    // Annex B leading_zero_8bits leave just three SPS bytes in the first packet.
    let header = mpegts_formats::PesHeader::with_timestamps(
        mpegts_formats::stream_id::VIDEO_MIN,
        packets[sps].len(),
        None,
        None,
        false,
    )
    .unwrap();
    let prefix = packets[sps].len() - units[sps].len();
    let padding = TS_MAX_PAYLOAD_LEN - header.encoded_len() - prefix - 3;
    packets[sps].splice(..0, std::iter::repeat_n(0, padding));
    // The repeated PPS has a physical origin but produces no media or config.
    packets.insert(idr, packets[idr - 1].clone());
    let parts: Vec<_> = packets
        .iter()
        .enumerate()
        .map(|(i, p)| (p.as_slice(), (i == idr + 1).then_some(BASE), None))
        .collect();
    let wire = transport(kind, &parts);
    for stride in [TS_PACKET_LEN, M2TS_PACKET_LEN, TS_204_PACKET_LEN] {
        let session = Inputs::from_bytes("split.ts", with_stride(&wire, stride), None).unwrap();
        let coverage = session.parameter_coverage();
        assert!(
            coverage.is_complete(),
            "{kind} stride {stride} {coverage:?}"
        );
        let frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        assert_eq!(session.indexed_samples(frame.track_id), 1);
        let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
        let active = session.parameter_activation(slice).unwrap();
        let sequence = active.sps.unwrap();
        let unit = session.sub_unit(sequence.unit.unwrap()).unwrap();
        assert_eq!(session.unit_ranges(unit).len(), 2);
        check_owner(&session, sequence, &units[sps], &[slice]);
        check_owner(&session, active.pps.unwrap(), &units[sps + 1], &[slice]);
        if kind == stream_type::HEVC {
            check_owner(&session, active.vps.unwrap(), &units[0], &[slice]);
        }
        let changes: Vec<_> = session
            .frames
            .iter()
            .flat_map(|f| session.parameter_changes(f.id))
            .collect();
        assert_eq!(changes.len(), idr + 1);
        assert!(
            changes[..idr]
                .iter()
                .all(|c| c.outcome == ParameterOutcome::Installed)
        );
        let repeat = changes[idr];
        assert_eq!(
            (repeat.kind, repeat.outcome),
            (ParameterKind::Pps, ParameterOutcome::Unchanged)
        );
        let repeated = session.sub_unit(repeat.unit.unwrap()).unwrap();
        assert_eq!(
            session.frame(repeated.frame_id).unwrap().kind,
            FrameKind::Unit
        );
        assert_ne!(active.pps.unwrap().unit, repeat.unit);
        let config = &session.presentation().configurations()[0];
        let track_stack = session.resolve_lineage(EntityAnchor::TrackConfig(frame.track_id));
        assert_eq!(
            track_stack.active_node().unwrap().sub_unit_id,
            Some(config.units[0])
        );
        assert!(!config.units.contains(&repeated.id));
        assert_eq!(session.frame_time(repeated.frame_id), None);
        assert_eq!(session.decode_time_us(repeated.frame_id), None);
        assert_eq!(
            session.nearest_decode_time_for(0, Some(FrameKind::Unit)),
            None
        );
        let spans: Vec<_> = session
            .configuration_spans(config.id)
            .map(|s| s.range)
            .collect();
        let expected: Vec<_> = config
            .units
            .iter()
            .flat_map(|&u| session.unit_ranges(session.sub_unit(u).unwrap()))
            .cloned()
            .collect();
        assert_eq!(spans, expected);
        assert_eq!(
            session
                .source
                .gather_bytes(session.unit_ranges(repeated), units[idr - 1].len())
                .unwrap(),
            units[idr - 1]
        );
    }
}

#[test]
fn pps_before_sps_and_rejected_replacement_preserve_their_real_owners() {
    let units = first_picture(stream_type::AVC);
    let sps = annex_b(&units[0..1]);
    let pps = annex_b(&units[1..2]);
    let idr = annex_b(&units[2..]);
    let damaged = annex_b(&[units[0].slice(..2)]);
    let wire = transport(
        stream_type::AVC,
        &[
            (&pps, None, None),
            (&sps, None, None),
            (&idr, Some(BASE), None),
            (&damaged, None, None),
            (&idr, Some(BASE + 3600), None),
        ],
    );
    let session = Inputs::from_bytes("reverse.ts", wire.into(), None).unwrap();
    let changes: Vec<_> = session
        .frames
        .iter()
        .flat_map(|f| session.parameter_changes(f.id))
        .collect();
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0].kind, ParameterKind::Pps);
    assert_eq!(changes[1].kind, ParameterKind::Sps);
    assert_eq!(changes[2].outcome, ParameterOutcome::Rejected);
    let slices: Vec<_> = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .map(|f| session.picture_references(f.id).unwrap().slices[0].sub_unit_id)
        .collect();
    assert_eq!(slices.len(), 2);
    let selected = session.parameter_activation(slices[0]).unwrap();
    assert_eq!(session.parameter_activation(slices[1]), Some(selected));
    assert_eq!(selected.pps.unwrap().unit, changes[0].unit);
    assert_eq!(selected.sps.unwrap().unit, changes[1].unit);
    check_owner(&session, selected.pps.unwrap(), &units[1], &slices);
    assert!(session.parameter_coverage().is_complete());
}

#[test]
fn unrelated_pmt_gap_does_not_reset_video_references_or_parameter_owners() {
    for kind in [stream_type::AVC, stream_type::HEVC] {
        let (units, delta) = first_gop(kind);
        let first = annex_b(&units);
        let second = annex_b(&[delta]);
        let mut wire = transport(
            kind,
            &[
                (&first, Some(BASE), None),
                (&second, Some(BASE + 3600), None),
            ],
        );
        let at = second_pes(&wire);
        let mut pmt = TsPacket::decode_exact(&wire[TS_PACKET_LEN..2 * TS_PACKET_LEN]).unwrap();
        pmt.continuity_counter = 2;
        wire.splice(at..at, pmt.encode_to_bytes().unwrap());
        let session = Inputs::from_bytes("pmt-gap.ts", wire.into(), None).unwrap();
        let mut pictures = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
        let first = pictures.next().unwrap();
        let second = pictures.next().unwrap();
        assert_eq!(session.sample_binding(first).discontinuity, Some(0));
        assert_eq!(session.sample_binding(second).discontinuity, Some(0));
        assert!(
            session
                .picture_references(second.id)
                .unwrap()
                .slots()
                .flatten()
                .any(|id| *id == first.id)
        );
        let owners = [first, second].map(|f| {
            let slice = session.picture_references(f.id).unwrap().slices[0].sub_unit_id;
            session.parameter_activation(slice).unwrap()
        });
        assert_eq!(owners[0].sps, owners[1].sps);
        assert_eq!(owners[0].pps, owners[1].pps);
        assert!(session.parameter_coverage().is_complete());
    }
}

#[test]
fn avc_deferred_pps_belongs_only_to_the_first_configuration_that_includes_it() {
    let units = first_picture(stream_type::AVC);
    let mut sps = Sps::try_from(&NalUnit::decode_exact(units[0].clone()).unwrap()).unwrap();
    let mut pps = codec_h264::pps::Pps::try_from((
        sps.effective_chroma_format(),
        &NalUnit::decode_exact(units[1].clone()).unwrap(),
    ))
    .unwrap();
    sps.seq_parameter_set_id = 1;
    pps.pic_parameter_set_id = 1;
    pps.seq_parameter_set_id = sps.seq_parameter_set_id;
    let deferred = annex_b(&[pps.try_to_nalu().unwrap().encode_to_bytes().unwrap()]);
    let first = annex_b(&units);
    let supply = annex_b(&[sps.try_to_nalu().unwrap().encode_to_bytes().unwrap()]);
    let picture = annex_b(&units[2..]);
    let wire = transport(
        stream_type::AVC,
        &[
            (&deferred, None, None),
            (&first, Some(BASE), None),
            (&supply, None, None),
            (&picture, Some(BASE + 3600), None),
        ],
    );
    let session = Inputs::from_bytes("deferred.ts", wire.into(), None).unwrap();
    let declaration = session
        .frames
        .iter()
        .flat_map(|frame| session.parameter_changes(frame.id))
        .next()
        .unwrap();
    assert_eq!(declaration.kind, ParameterKind::Pps);
    assert_eq!(declaration.outcome, ParameterOutcome::Installed);
    let unit = declaration.unit.unwrap();
    let graph = session.presentation();
    let configs = graph.configurations();
    assert_eq!(configs[0].units.len(), 2);
    assert!(!configs[0].units.contains(&unit));
    assert!(configs[1].units.contains(&unit));
    assert_eq!(configs[1].previous, Some(configs[0].id));
    assert_eq!(
        graph.action_for_unit(unit).unwrap().record,
        configs[1].record
    );
    assert!(session.parameter_coverage().is_complete());
}

#[test]
fn hevc_pending_chain_is_attributed_when_its_vps_completes_the_record() {
    use codec_hevc::nalu::{HevcLayerId, HevcNalUnit};
    use codec_hevc::params::{HevcPps, HevcPpsId, HevcSpsId, HevcVps, HevcVpsId};

    let units = first_picture(stream_type::HEVC);
    let vps = HevcVps {
        vps_id: HevcVpsId::try_new(1).unwrap(),
        ..Default::default()
    };
    let sps = HevcSps {
        sps_id: HevcSpsId::try_new(1).unwrap(),
        vps_id: vps.vps_id,
        ..HevcSps::from_nalu(&HevcNalUnit::decode_exact(units[1].clone()).unwrap()).unwrap()
    };
    let pps = HevcPps {
        pps_id: HevcPpsId::try_new(1).unwrap(),
        sps_id: sps.sps_id,
        ..Default::default()
    };
    // A same-numbered declaration outside the base layer cannot supply
    // the missing VPS or take ownership of the subsequent publication.
    let mut other_layer = vps.to_nalu();
    other_layer.header.layer_id = HevcLayerId::try_new(1).unwrap();
    let deferred = annex_b(&[
        pps.to_nalu().encode_to_bytes().unwrap(),
        sps.to_nalu().encode_to_bytes().unwrap(),
        other_layer.encode_to_bytes().unwrap(),
    ]);
    let first = annex_b(&units);
    let supply = annex_b(&[vps.to_nalu().encode_to_bytes().unwrap()]);
    let picture = annex_b(&units[3..]);
    let wire = transport(
        stream_type::HEVC,
        &[
            (&deferred, None, None),
            (&first, Some(BASE), None),
            (&supply, None, None),
            (&picture, Some(BASE + 3600), None),
        ],
    );
    let session = Inputs::from_bytes("deferred.ts", wire.into(), None).unwrap();
    let pending: Vec<_> = session
        .frames
        .iter()
        .flat_map(|frame| session.parameter_changes(frame.id))
        .filter(|change| change.id == Some(1))
        .map(|change| change.unit.unwrap())
        .collect();
    let &[pps, sps, vps] = pending.as_slice() else {
        panic!("expected three base-layer declarations in transport order");
    };
    let graph = session.presentation();
    let configs = graph.configurations();
    assert_eq!(configs.len(), 2);
    assert_eq!(configs[0].units.len(), 3);
    assert_eq!(configs[1].units, [pps, sps, vps]);
    for unit in [pps, sps, vps] {
        assert_eq!(
            graph.action_for_unit(unit).unwrap().record,
            configs[1].record
        );
    }
    assert!(session.parameter_coverage().is_complete());
}

#[test]
fn omitted_update_invalidates_only_slices_at_or_after_its_nal() {
    let units = first_picture(stream_type::AVC);
    let first = annex_b(&units);
    let idr = annex_b(&units[2..]);
    let update = annex_b(&[change_level(stream_type::AVC, &units[0])]);
    for picture_first in [true, false] {
        let mut limited = annex_b(&units[1..2]).repeat(4096);
        for next in if picture_first {
            [&idr, &update]
        } else {
            [&update, &idr]
        } {
            limited.extend(next);
        }
        let wire = transport(
            stream_type::AVC,
            &[
                (&first, Some(BASE), None),
                (&limited, Some(BASE + 3600), None),
                (&idr, Some(BASE + 7200), None),
            ],
        );
        let session = Inputs::from_bytes("nal-cutoff.ts", wire.into(), None).unwrap();
        let pictures = session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoKey)
            .map(|f| f.id)
            .collect::<Vec<_>>();
        assert_eq!(pictures.len(), 3);
        let slice = |id| {
            session
                .picture_references(id)
                .map(|refs| refs.slices[0].sub_unit_id)
        };
        let a = slice(pictures[0]).unwrap();
        let owner = session.parameter_activation(a).unwrap().sps.unwrap();
        let mut users = vec![a];
        if picture_first {
            let b = slice(pictures[1]).unwrap();
            assert_eq!(session.parameter_activation(b).unwrap().sps, Some(owner));
            users.push(b);
        } else {
            assert!(slice(pictures[1]).is_none());
        }
        assert!(slice(pictures[2]).is_none());
        check_owner(&session, owner, &units[0], &users);
        let coverage = session.parameter_coverage();
        assert_eq!(coverage.omitted_changes, 1);
        assert_eq!(coverage.first_omitted_change, Some(pictures[1]));
        assert_eq!(coverage.failed_pictures, 3 - users.len());
    }
}

#[test]
fn exhausted_pes_history_does_not_assign_prior_parameters_to_a_later_picture() {
    let units = first_picture(stream_type::AVC);
    let first = annex_b(&units);
    // Saturate the auxiliary journal with unchanged declarations. The last
    // replacement is still accepted by the demuxer but cannot be attributed.
    let repeated = annex_b(&units[1..2]);
    let mut updates = repeated.repeat(4096);
    updates.extend(annex_b(&[change_level(stream_type::AVC, &units[0])]));
    let idr = annex_b(&units[2..]);
    let wire = transport(
        stream_type::AVC,
        &[
            (&first, Some(BASE), None),
            (&updates, None, None),
            (&idr, Some(BASE + 3600), None),
        ],
    );
    let session = Inputs::from_bytes("limited.ts", wire.into(), None).unwrap();
    let coverage = session.parameter_coverage();
    assert!(!coverage.changes_complete());
    assert_eq!(coverage.omitted_changes, 1);
    assert_eq!(coverage.unobserved_parameter_records, 0);
    let mut samples = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey);
    let first = samples.next().unwrap();
    let second = samples.next().unwrap();
    let slice = session.picture_references(first.id).unwrap().slices[0].sub_unit_id;
    let active = session.parameter_activation(slice).unwrap();
    check_owner(&session, active.sps.unwrap(), &units[0], &[slice]);
    assert!(session.picture_references(second.id).is_none());
}
