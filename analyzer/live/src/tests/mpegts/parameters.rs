//! AVC parameter-only PES are observable even when no media frame is delivered.
use analyzer_inputs::{
    AnalysisSession, DecoderParameters, FrameKind, ParameterKind, ParameterOutcome, formats,
};
use client_utils::tap::{MemoryTap, TapEvent, TapFrameSource, TapQosEvent};
use codec_h264::{nalu::NalUnit, sps::Sps};
use mpegts_formats::{
    PesHeader, TS_MAX_PAYLOAD_LEN, TS_PACKET_LEN, TsPacket, stream_id, stream_type,
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteWriter, WireDecode, WireEncode,
    nalu::{split_annexb_nalus, write_annexb_start_code},
};

use super::{
    check_fragments, check_ts_sources,
    vvc_fixture::{BASE, transport},
};
use crate::accumulator::LiveSessionAccumulator;

fn split_avc() -> (Vec<u8>, [Bytes; 3]) {
    const AVC_LEVEL_2_0: u8 = 20;
    let units = split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../../decode/tests/avc_cavlc.h264"
    )));
    let [sps, pps, idr, ..] = units.as_slice() else {
        unreachable!()
    };
    let mut updated = Sps::try_from(&NalUnit::decode_exact(sps.clone()).unwrap()).unwrap();
    updated.level_idc = AVC_LEVEL_2_0;
    let replacement = updated.try_to_nalu().unwrap().encode_to_bytes().unwrap();

    let packet = |nal: &Bytes| {
        let mut buf = BytesMut::new();
        write_annexb_start_code(&mut ByteWriter::new(&mut buf), true);
        buf.extend_from_slice(nal);
        buf.to_vec()
    };
    let mut first = packet(sps);
    // Leave just three bytes of the original SPS in the first TS packet.
    let header =
        PesHeader::with_timestamps(stream_id::VIDEO_MIN, first.len(), None, None, false).unwrap();
    let prefix = first.len() - sps.len();
    let padding = TS_MAX_PAYLOAD_LEN - header.encoded_len() - prefix - 3;
    first.splice(..0, std::iter::repeat_n(0, padding));
    let pic = packet(idr);
    let repeated = packet(pps);
    let bytes = transport(
        stream_type::AVC,
        &[
            (&first, None, None),
            (&repeated, None, None),
            (&repeated, None, None),
            (&pic, Some(BASE), None),
            (&packet(&replacement), None, None),
            (&pic, Some(BASE + 3_600), None),
        ],
    );
    (bytes, [sps.clone(), pps.clone(), replacement])
}

fn pictures(session: &AnalysisSession) -> [&analyzer_inputs::MediaFrame; 2] {
    let mut keys = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey);
    let frames = [keys.next().unwrap(), keys.next().unwrap()];
    assert!(keys.next().is_none());
    assert_eq!(session.indexed_samples(frames[0].track_id), 2);
    frames
}

#[test]
fn http_ts_and_hls_keep_split_parameter_origins_across_config_and_repeat() {
    let (bytes, expected) = split_avc();
    // Each HLS segment delivers a picture. The new SPS ends the first segment,
    // while the only slice using it arrives in the second.
    let split = bytes
        .as_chunks::<TS_PACKET_LEN>()
        .0
        .iter()
        .rposition(|packet| {
            TsPacket::decode_exact(packet.as_slice())
                .unwrap()
                .payload_unit_start_indicator
        })
        .unwrap()
        * TS_PACKET_LEN;
    check_ts_sources(&bytes, split, |session, _| {
        let coverage = session.parameter_coverage();
        assert!(coverage.is_complete(), "{coverage:?}");
        let [a, b] = pictures(session)
            .map(|frame| session.picture_references(frame.id).unwrap().slices[0].sub_unit_id);
        let first = session.parameter_activation(a).unwrap();
        let second = session.parameter_activation(b).unwrap();
        let graph = session.presentation();
        assert_eq!(graph.samples().len(), 2);
        for sample in graph.samples() {
            let config = graph
                .configuration(sample.configuration.expect("sample configuration"))
                .unwrap();
            let frame = session.frame(sample.record).unwrap();
            assert_eq!(
                session.sample_binding(frame).configuration,
                Some(config.record)
            );
            assert!(!config.units.is_empty());
        }
        let old = first.sps.unwrap();
        let new = second.sps.unwrap();
        let shared = first.pps.unwrap();
        assert_eq!(first.pps, second.pps);
        assert_eq!(old.id, new.id);
        assert_ne!(old, new);
        for ((owner, users), nal) in [(old, &[a][..]), (shared, &[a, b][..]), (new, &[b][..])]
            .into_iter()
            .zip(&expected)
        {
            let unit = session.sub_unit(owner.unit.unwrap()).unwrap();
            let ranges = session.unit_ranges(unit);
            assert_eq!(
                session.source.gather_bytes(ranges, nal.len()).unwrap(),
                *nal
            );
            assert!(session.parameter_users(owner).unwrap().iter().eq(users));
        }
        let changes: Vec<_> = session
            .frames
            .iter()
            .flat_map(|f| session.parameter_changes(f.id))
            .collect();
        assert_eq!(changes.len(), 4);
        assert_eq!(changes[0].unit, old.unit);
        assert_eq!(changes[1].unit, shared.unit);
        assert_eq!(changes[3].unit, new.unit);
        let repeat = changes[2];
        assert_eq!(
            (repeat.kind, repeat.outcome),
            (ParameterKind::Pps, ParameterOutcome::Unchanged)
        );
        assert_ne!(repeat.unit.unwrap(), shared.unit.unwrap());
        check_fragments(session, old.unit.unwrap(), &["head.ts", "head.ts"]);
        check_fragments(session, new.unit.unwrap(), &["head.ts"]);
        check_fragments(session, b, &["tail.ts", "tail.ts"]);
    });
}

#[test]
fn delivered_configuration_waits_for_its_own_pes_without_mutating_published_snapshots() {
    let (raw, _) = split_avc();
    let now = std::time::Instant::now();
    let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut frames = vec![];
    engine.push_bytes(&raw, now, &mut tap, &mut frames).unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let mut acc = LiveSessionAccumulator::new("late.ts", formats::MPEG_TS);
    for (at, event) in tap.snapshot() {
        acc.push_tap_event(at, event);
    }
    let mut frames = frames.into_iter();
    acc.push_media_frame(frames.next().unwrap());
    let waiting = acc.snapshot().unwrap();
    assert_eq!(waiting.frames.len(), 1);
    let config = &waiting.frames[0];
    assert_eq!(config.kind, FrameKind::Config);
    assert_eq!(
        waiting.parameter_coverage().first_unobserved_record,
        Some(config.id)
    );
    assert!(!waiting.parameter_coverage().changes_complete());
    assert!(waiting.presentation().configurations()[0].units.is_empty());

    acc.push_media_frame(frames.next().unwrap());
    let first = acc.snapshot().unwrap();
    assert!(first.parameter_coverage().is_complete());
    let initial = &first.presentation().configurations()[0];
    assert_eq!(initial.record, config.id);
    assert_eq!(initial.units.len(), 2);
    let first_sample = &first.presentation().samples()[0];
    assert_eq!(first_sample.configuration, Some(initial.id));
    for frame in frames {
        acc.push_media_frame(frame);
    }
    let last = acc.snapshot_final().unwrap();
    assert!(last.parameter_coverage().is_complete());
    assert_eq!(last.presentation().configurations().len(), 2);
    assert_eq!(last.presentation().configurations()[1].units.len(), 1);
    assert_eq!(first.presentation().configurations().len(), 1);
    assert_eq!(first.presentation().samples().len(), 1);
    assert_eq!(waiting.parameter_coverage().unobserved_parameter_records, 1);
    assert!(waiting.presentation().configurations()[0].units.is_empty());
}

#[test]
fn lost_standalone_sps_update_cannot_reuse_the_old_slice_owner() {
    let (raw, _) = split_avc();
    let now = std::time::Instant::now();
    let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut frames = vec![];
    engine.push_bytes(&raw, now, &mut tap, &mut frames).unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let mut acc = LiveSessionAccumulator::new("lost-update.ts", formats::MPEG_TS);
    let mut pictures_seen = 0;
    for (at, mut event) in tap.snapshot() {
        if let TapEvent::Qos(TapQosEvent::FrameLineage {
            source: Some(TapFrameSource::MpegTsVideo(video)),
            ..
        }) = &mut event
            && let Some(sample) = &video.sample
        {
            pictures_seen += 1;
            assert_eq!(video.omitted, 0);
            if pictures_seen == 2 {
                // Lose only the new SPS evidence. Keep both the packet and the
                // delivered configuration so neither can stand in for the update.
                assert_eq!(video.pending.len(), 1);
                let update = video.pending.pop().unwrap();
                assert_eq!(sample.previous_update, Some(update.packet_seq));
                assert_eq!(update.changes.len(), 1);
                video.omitted = update.changes.len();
            }
        }
        acc.push_tap_event(at, event);
    }
    assert_eq!(pictures_seen, 2);
    for frame in frames {
        acc.push_media_frame(frame);
    }
    let session = acc.snapshot_final().unwrap();
    let coverage = session.parameter_coverage();
    assert!(coverage.unobserved_parameter_records > 0, "{coverage:?}");
    assert!(!coverage.changes_complete() && !coverage.is_complete());
    let [first, second] = pictures(&session);
    let slice = session.picture_references(first.id).unwrap().slices[0].sub_unit_id;
    let old = session.parameter_activation(slice).unwrap().sps.unwrap();
    assert!(session.parameter_users(old).unwrap().iter().eq([&slice]));
    assert!(second.sub_units.iter().all(|&unit| {
        session
            .parameter_selection(unit)
            .is_none_or(|selection| selection.sps != Some(old))
    }));
}
