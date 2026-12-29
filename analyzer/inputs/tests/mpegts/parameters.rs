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
        sps.get_chroma_format_idc()
            .unwrap_or(codec_h264::sps::chroma_format_idc::ChromaFormatIdc::Chroma420),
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
