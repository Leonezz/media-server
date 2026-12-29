//! Parameter-only PES are observable even when no media frame is delivered.
use std::time::Instant;

use analyzer_inputs::{
    AnalysisSession, DecoderParameters, FrameKind, ParameterKind, ParameterOutcome, formats,
};
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{MemoryTap, TapEvent, TapFrameSource, TapQosEvent, TapSequencer},
};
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
    vvc_fixture::{BASE, second_pes, transport},
};
use crate::accumulator::LiveSessionAccumulator;

fn annex_b(units: &[Bytes]) -> Vec<u8> {
    let mut buf = BytesMut::new();
    let mut writer = ByteWriter::new(&mut buf);
    for unit in units {
        write_annexb_start_code(&mut writer, true);
        writer.write_slice(unit);
    }
    buf.to_vec()
}

fn avc_with_replacement() -> (Vec<Bytes>, Bytes) {
    const AVC_LEVEL_2_0: u8 = 20;
    let units = split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../../decode/tests/avc_cavlc.h264"
    )));
    let mut updated = Sps::try_from(&NalUnit::decode_exact(units[0].clone()).unwrap()).unwrap();
    updated.level_idc = AVC_LEVEL_2_0;
    let replacement = updated.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    (units, replacement)
}

fn split_avc() -> (Vec<u8>, [Bytes; 3]) {
    let (units, replacement) = avc_with_replacement();
    let [sps, pps, idr, ..] = units.as_slice() else {
        unreachable!()
    };
    let packet = |nal: &Bytes| annex_b(std::slice::from_ref(nal));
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

/// The first picture of the second segment overlaps the previous segment.
/// Its SPS update may be in the same PES or immediately before that picture.
fn overlapping_avc(standalone: bool) -> (Vec<u8>, Bytes) {
    let (units, replacement) = avc_with_replacement();
    let first = annex_b(&units[..3]);
    let update = annex_b(std::slice::from_ref(&replacement));
    let idr = annex_b(&units[2..3]);
    let in_band = [update.as_slice(), &idr].concat();
    let mut parts = vec![(first.as_slice(), Some(BASE), None)];
    if standalone {
        parts.push((&update, None, None));
    }
    parts.push((if standalone { &idr } else { &in_band }, Some(BASE), None));
    parts.push((&idr, Some(BASE + 3_600), None));
    (transport(stream_type::AVC, &parts), replacement)
}

fn hevc_with_repeated_pps() -> Vec<u8> {
    let units = split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../../decode/tests/translation.h265"
    )));
    // VPS, SPS, PPS, IDR, P1, P2. Insert the same PPS in a separate PES
    // before P1. Neither its source nor a later packet belongs to P1's bytes.
    transport(
        stream_type::HEVC,
        &[
            (&annex_b(&units[..4]), Some(BASE), None),
            (&annex_b(&units[2..3]), None, None),
            (&annex_b(&units[4..5]), Some(BASE + 3_600), None),
            (&annex_b(&units[5..]), Some(BASE + 7_200), None),
        ],
    )
}

fn demux(raw: &[u8]) -> (Vec<(Instant, TapEvent)>, Vec<SequencedMediaFrame>) {
    demux_on(raw, &mut TapSequencer::new())
}

fn demux_on(
    raw: &[u8],
    seq: &mut TapSequencer,
) -> (Vec<(Instant, TapEvent)>, Vec<SequencedMediaFrame>) {
    let now = Instant::now();
    let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut frames = vec![];
    engine
        .push_bytes_with_sequencer(raw, now, seq, &mut tap, &mut frames)
        .unwrap();
    engine
        .finish_eof_with_sequencer(now, seq, &mut tap, &mut frames)
        .unwrap();
    (tap.snapshot(), frames)
}

fn withhold_parameter(
    acc: &mut LiveSessionAccumulator,
    raw: &[u8],
    seq: &mut TapSequencer,
    standalone: usize,
) -> (Instant, TapEvent) {
    let (mut events, frames) = demux_on(raw, seq);
    let missing = events
        .iter()
        .find_map(|(_, event)| {
            let TapEvent::Qos(TapQosEvent::FrameLineage {
                source: Some(TapFrameSource::MpegTsVideo(video)),
                ..
            }) = event
            else {
                return None;
            };
            Some(video.pending.get(standalone)?.packets[0].1)
        })
        .unwrap();
    let pos = events
        .iter()
        .position(|(_, e)| matches!(e, TapEvent::TransportUnit { id, .. } if *id == missing))
        .unwrap();
    let late = events.remove(pos);
    for (at, event) in events {
        acc.push_tap_event(at, event);
    }
    for frame in frames {
        acc.push_media_frame(frame);
    }
    late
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
fn avc_slice_inspection_and_prediction_skip_intervening_ts_headers() {
    use analyzer_core::{ByteBacking, EntityAnchor, inspect_lineage_node};
    use analyzer_decode::{DecodeState, VideoDecoder};
    use mpegts_formats::Timestamp33;
    use wire_codec::InspectFocus;

    let (units, _) = avc_with_replacement();
    let idr = &units[2];
    let config = annex_b(&units[..2]);
    let mut reference = None;
    for cut in [1, idr.len() / 2] {
        // The first split leaves just the NAL header in this packet. Reading
        // the transport header as slice data would select a different PPS.
        let mut picture = annex_b(&units[2..3]);
        let pes = PesHeader::with_timestamps(
            stream_id::VIDEO_MIN,
            picture.len(),
            Some(Timestamp33::new_masked(BASE)),
            None,
            false,
        )
        .unwrap();
        let prefix = picture.len() - idr.len();
        let padding = TS_MAX_PAYLOAD_LEN - pes.encoded_len() - prefix - cut;
        picture.splice(..0, std::iter::repeat_n(0, padding));
        let wire = transport(
            stream_type::AVC,
            &[(&config, None, None), (&picture, Some(BASE), None)],
        );
        let (events, frames) = demux(&wire);
        let mut acc = LiveSessionAccumulator::new("slice.ts", formats::MPEG_TS);
        for (at, event) in events {
            acc.push_tap_event(at, event);
        }
        for frame in frames {
            acc.push_media_frame(frame);
        }
        let file = analyzer_inputs::Inputs::from_bytes("slice.ts", wire.into(), None).unwrap();
        let live = acc.snapshot_final().unwrap();
        for session in [&file, &live] {
            let frame = session
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::VideoKey)
                .unwrap();
            let playback = analyzer_decode::playback();
            let mut decoder = playback.video();
            assert!(decoder.supports_thumbnail(session, frame.id));
            let DecodeState::Ready(decoded) = decoder.decode_frame(session, frame.id) else {
                panic!("missing AVC picture at split {cut}");
            };
            assert_eq!(
                reference.get_or_insert_with(|| decoded.planes.clone()),
                &decoded.planes
            );
            let trace = decoder
                .trace_prediction(session, frame.id, &decoded, (0, 0), || false)
                .unwrap();
            let mut origin = trace.origin.unwrap();
            let unit = origin.resolve(session).unwrap();
            let [first, last] = session.unit_ranges(unit) else {
                panic!("expected two physical slice fragments");
            };
            assert_eq!(first.len(), cut);
            assert!(first.end < last.start);
            let chain = session.resolve_lineage(EntityAnchor::SubUnit(unit.id));
            let view = inspect_lineage_node(session, chain.active_node().unwrap()).unwrap();
            let region = view.region_for_unit(session, unit.id).unwrap();
            let inspect = playback.unit_inspector(session, unit.id).unwrap();
            let detail =
                inspect(session, unit, Some(InspectFocus::Byte(cut)), &mut || false).unwrap();
            assert_eq!(detail.error_message, None);
            assert_eq!(&detail.raw_bytes, idr);
            assert_eq!(detail.backing, view.backing);
            assert_eq!(detail.backing.local_byte(first.end), None);
            assert_eq!(detail.backing.local_byte(last.start), Some(cut));
            let mut unrelated = detail.clone();
            let ByteBacking::Reassembled { source_ranges, .. } = &mut unrelated.backing else {
                panic!("expected a reassembled slice");
            };
            source_ranges.reverse();
            let mut wrong_owner = view.clone();
            wrong_owner.backing = unrelated.backing.clone();
            assert!(wrong_owner.region_for_unit(session, unit.id).is_none());
            assert!(view.with_unit_page(session, region, unrelated).is_err());
            let enriched = view.with_unit_page(session, region, detail).unwrap();
            let node = enriched
                .tree
                .find_by_path("body.symbols.macroblock[0]")
                .unwrap();
            assert_eq!(
                node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
                origin.bits
            );
            assert!(
                inspect(
                    session,
                    unit,
                    Some(InspectFocus::Byte(idr.len())),
                    &mut || false
                )
                .is_err()
            );
            let end = idr.len() as u64 * 8;
            origin.bits = end - 1..end;
            assert!(origin.resolve(session).is_some());
            origin.bits = end..end + 1;
            assert!(origin.resolve(session).is_none());
        }
    }
}

#[test]
fn overlapping_hls_picture_preserves_its_parameter_sources_without_becoming_a_sample() {
    for standalone in [true, false] {
        let (wire, replacement) = overlapping_avc(standalone);
        let (head, tail) = wire.split_at(second_pes(&wire));
        let dir = tempfile::tempdir().unwrap();
        let playlist = dir.path().join("index.m3u8");
        let manifest = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-DISCONTINUITY-SEQUENCE:17\n#EXTINF:0.04,\nhead.ts\n#EXTINF:0.04,\ntail.ts\n#EXT-X-ENDLIST\n";
        std::fs::write(&playlist, manifest).unwrap();
        std::fs::write(dir.path().join("head.ts"), head).unwrap();
        std::fs::write(dir.path().join("tail.ts"), tail).unwrap();
        let session = super::open_recording(&playlist).unwrap();
        check_recovered_update(&session, &replacement);
    }
}

fn check_recovered_update(session: &AnalysisSession, replacement: &Bytes) {
    let coverage = session.parameter_coverage();
    assert!(coverage.is_complete(), "{coverage:?}");
    let [a, b] = pictures(session)
        .map(|frame| session.picture_references(frame.id).unwrap().slices[0].sub_unit_id);
    let old = session.parameter_activation(a).unwrap();
    let new = session.parameter_activation(b).unwrap();
    assert_eq!(old.pps, new.pps);
    assert_ne!(old.sps, new.sps);
    let owner = new.sps.unwrap();
    let updated = session.sub_unit(owner.unit.unwrap()).unwrap();
    assert_eq!(session.frame(owner.frame).unwrap().kind, FrameKind::Unit);
    assert_eq!(
        session
            .source
            .gather_bytes(session.unit_ranges(updated), replacement.len())
            .unwrap(),
        *replacement
    );
    assert!(session.parameter_users(owner).unwrap().iter().eq([&b]));
    assert!(
        session
            .parameter_users(old.sps.unwrap())
            .unwrap()
            .iter()
            .eq([&a])
    );
    let graph = session.presentation();
    assert_eq!(graph.samples().len(), 2);
    let config = graph
        .configuration(graph.samples()[1].configuration.unwrap())
        .unwrap();
    assert!(config.units.contains(&owner.unit.unwrap()));
    check_fragments(session, owner.unit.unwrap(), &["tail.ts"]);
}

#[test]
fn skipped_picture_parameter_packet_wakes_the_next_delivery() {
    let (units, _) = avc_with_replacement();
    let wire = transport(
        stream_type::AVC,
        &[
            (&annex_b(&units[..3]), Some(BASE), None),
            (&annex_b(&units[1..3]), Some(BASE + 3600), None),
            (&annex_b(&units[2..3]), Some(BASE + 7200), None),
        ],
    );
    let (mut events, frames) = demux(&wire);
    let skipped = frames
        .iter()
        .filter(|f| f.frame.is_video() && !f.frame.is_sequence_header())
        .nth(1)
        .unwrap()
        .frame_seq;
    let missing = events
        .iter()
        .find_map(|(_, event)| {
            let TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq,
                source: Some(TapFrameSource::MpegTsVideo(video)),
                ..
            }) = event
            else {
                return None;
            };
            (*frame_seq == skipped).then(|| video.sample.as_ref().unwrap().packets[0].1)
        })
        .unwrap();
    let pos = events
        .iter()
        .position(|(_, event)| {
            matches!(event,
                TapEvent::TransportUnit { id, .. } if *id == missing
            )
        })
        .unwrap();
    let (at, late) = events.remove(pos);
    let mut acc = LiveSessionAccumulator::new("late-skip.ts", formats::MPEG_TS);
    for (at, event) in events {
        acc.push_tap_event(at, event);
    }
    for frame in frames {
        if frame.frame_seq != skipped {
            acc.push_media_frame(frame);
        }
    }
    let pending = acc.snapshot().unwrap();
    assert_eq!(pending.presentation().samples().len(), 1);
    assert_eq!(pending.parameter_coverage().unobserved_parameter_records, 1);
    acc.push_tap_event(at, late);
    // The new assignment must wake on the packet itself, without waiting for EOF.
    let resolved = acc.snapshot().unwrap();
    let [a, b] = pictures(&resolved)
        .map(|frame| resolved.picture_references(frame.id).unwrap().slices[0].sub_unit_id);
    let pps = resolved.parameter_activation(a).unwrap().pps.unwrap();
    assert!(resolved.parameter_users(pps).unwrap().iter().eq([&a, &b]));
    let repeat = resolved
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::Unit)
        .unwrap();
    assert_eq!(
        resolved.parameter_changes(repeat.id)[0].outcome,
        ParameterOutcome::Unchanged
    );
    assert!(resolved.parameter_coverage().is_complete());
    assert!(!pending.parameter_coverage().is_complete());
}

#[test]
fn lost_video_continuation_breaks_file_and_live_picture_references() {
    for (kind, raw, count) in [
        (
            stream_type::AVC,
            &include_bytes!("../../../../decode/tests/avc_cavlc.h264")[..],
            3,
        ),
        (
            stream_type::HEVC,
            &include_bytes!("../../../../decode/tests/translation.h265")[..],
            4,
        ),
    ] {
        let units = split_annexb_nalus(Bytes::from_static(raw));
        let mut middle = vec![0; TS_PACKET_LEN * 3];
        middle.extend(annex_b(&units[count - 1..count]));
        let mut wire = transport(
            kind,
            &[
                (&annex_b(&units[..count]), Some(BASE), None),
                (&middle, Some(BASE + 3600), None),
                (&annex_b(&units[count..=count]), Some(BASE + 7200), None),
            ],
        );
        let lost = second_pes(&wire) + TS_PACKET_LEN;
        wire.drain(lost..lost + TS_PACKET_LEN);
        let (events, frames) = demux(&wire);
        let mut acc = LiveSessionAccumulator::new("gap.ts", formats::MPEG_TS);
        for (at, event) in events {
            acc.push_tap_event(at, event);
        }
        for frame in frames {
            acc.push_media_frame(frame);
        }
        let file = analyzer_inputs::Inputs::from_bytes("gap.ts", wire.into(), None).unwrap();
        let live = acc.snapshot_final().unwrap();
        for session in [&file, &live] {
            let mut samples = session
                .frames
                .iter()
                .filter(|frame| matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
            let first = samples.next().unwrap();
            let delta = samples.next().unwrap();
            assert!(samples.next().is_none());
            assert_eq!(session.sample_binding(first).discontinuity, Some(0));
            assert_eq!(session.sample_binding(delta).discontinuity, Some(1));
            assert_eq!(
                session.sample_binding(first).configuration,
                session.sample_binding(delta).configuration
            );
            assert!(session.picture_references(first.id).is_some());
            assert!(session.picture_references(delta.id).is_none());
            assert!(!session.parameter_coverage().is_complete());
        }
    }
}

#[test]
fn hls_parameter_only_head_preserves_active_nals_and_their_original_files() {
    // The AVC SPS crosses two transport packets, with the PPS in the next
    // segment. HEVC completes the whole configuration before the first IDR.
    let (avc, [sps, pps, _]) = split_avc();
    let hevc = split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../../decode/tests/translation.h265"
    )));
    let bytes = transport(
        stream_type::HEVC,
        &[
            (&annex_b(&hevc[..3]), None, None),
            (&annex_b(&hevc[3..4]), Some(BASE), None),
        ],
    );
    for (wire, expected, samples) in [(avc, vec![sps, pps], 2), (bytes, hevc[..3].to_vec(), 1)] {
        check_ts_sources(&wire, second_pes(&wire), |session, epoch| {
            let coverage = session.parameter_coverage();
            assert!(coverage.is_complete(), "{coverage:?}");
            let graph = session.presentation();
            assert_eq!(graph.samples().len(), samples);
            let first = &graph.samples()[0];
            let frame = session.frame(first.record).unwrap();
            assert_eq!(frame.kind, FrameKind::VideoKey);
            assert_eq!(session.sample_binding(frame).discontinuity, Some(epoch));
            // The first timed picture establishes the AVC/HEVC clock origin.
            assert_eq!(session.frame_time(frame.id).unwrap().ticks, 0);
            let slice = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
            let active = session.parameter_activation(slice).unwrap();
            let owners = [active.vps, active.sps, active.pps];
            assert_eq!(owners.iter().flatten().count(), expected.len());
            for (owner, nal) in owners.into_iter().flatten().zip(&expected) {
                let id = owner.unit.unwrap();
                let unit = session.sub_unit(id).unwrap();
                let ranges = session.unit_ranges(unit);
                assert_eq!(
                    session.source.gather_bytes(ranges, nal.len()).unwrap(),
                    *nal
                );
                assert!(
                    session
                        .parameter_users(owner)
                        .unwrap()
                        .iter()
                        .any(|&user| user == slice)
                );
                let files: &[&str] = match (active.vps, owner.kind) {
                    (None, ParameterKind::Sps) => &["head.ts", "head.ts"],
                    (None, ParameterKind::Pps) => &["tail.ts"],
                    _ => &["head.ts"],
                };
                check_fragments(session, id, files);
            }
            let ranges = session.unit_ranges(session.sub_unit(slice).unwrap());
            check_fragments(session, slice, &vec!["tail.ts"; ranges.len()]);
            let config = graph.configuration(first.configuration.unwrap()).unwrap();
            assert_eq!(
                session.sample_binding(frame).configuration,
                Some(config.record)
            );
        });
    }
}

#[test]
fn hls_first_picture_uses_the_replacement_of_a_staged_configuration() {
    let (units, replacement) = avc_with_replacement();
    let wire = transport(
        stream_type::AVC,
        &[
            (&annex_b(&units[..2]), None, None),
            (&annex_b(std::slice::from_ref(&replacement)), None, None),
            (&annex_b(&units[2..3]), Some(BASE), None),
        ],
    );
    check_ts_sources(&wire, second_pes(&wire), |session, _| {
        assert!(session.parameter_coverage().is_complete());
        let graph = session.presentation();
        assert_eq!(graph.samples().len(), 1);
        let first = &graph.samples()[0];
        let slice = session.picture_references(first.record).unwrap().slices[0].sub_unit_id;
        let active = session.parameter_activation(slice).unwrap();
        let sps = active.sps.unwrap().unit.unwrap();
        check_fragments(session, active.pps.unwrap().unit.unwrap(), &["head.ts"]);
        check_fragments(session, sps, &["tail.ts"]);
        let ranges = session.unit_ranges(session.sub_unit(sps).unwrap());
        assert_eq!(
            session
                .source
                .gather_bytes(ranges, replacement.len())
                .unwrap(),
            replacement
        );
        assert!(
            graph
                .configuration(first.configuration.unwrap())
                .unwrap()
                .units
                .contains(&sps)
        );
    });
}

#[test]
fn parameter_only_recording_without_a_picture_is_still_empty_at_eof() {
    let (units, _) = avc_with_replacement();
    let bytes = transport(stream_type::AVC, &[(&annex_b(&units[..2]), None, None)]);
    let dir = tempfile::tempdir().unwrap();
    let playlist = dir.path().join("index.m3u8");
    std::fs::write(
        &playlist,
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:0.04,\nhead.ts\n#EXT-X-ENDLIST\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("head.ts"), bytes).unwrap();
    assert!(matches!(
        super::open_recording(&playlist),
        Err(analyzer_core::AnalyzerError::UnsupportedFormat(message)) if message.contains("no MPEG-TS media samples")
    ));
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
    let (events, frames) = demux(&raw);
    let mut acc = LiveSessionAccumulator::new("late.ts", formats::MPEG_TS);
    for (at, event) in events {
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
    let (events, frames) = demux(&raw);
    let mut acc = LiveSessionAccumulator::new("lost-update.ts", formats::MPEG_TS);
    let mut pictures_seen = 0;
    for (at, mut event) in events {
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

#[test]
fn live_video_does_not_advance_to_a_future_configuration_while_waiting_for_a_pps() {
    let (raw, _) = split_avc();
    let mut acc = LiveSessionAccumulator::new("late.ts", formats::MPEG_TS);
    let (at, repeat) = withhold_parameter(&mut acc, &raw, &mut TapSequencer::new(), 2);
    let pending = acc.snapshot().unwrap();
    assert_eq!(pending.frames.len(), 1);
    assert_eq!(pending.presentation().configurations().len(), 1);
    assert!(!pending.parameter_coverage().is_complete());
    acc.push_tap_event(at, repeat);
    let resolved = acc.snapshot_final().unwrap();
    let graph = resolved.presentation();
    for (i, frame) in pictures(&resolved).into_iter().enumerate() {
        let config = &graph.configurations()[i];
        assert_eq!(
            resolved.sample_binding(frame).configuration,
            Some(config.record)
        );
        assert_eq!(graph.samples()[i].configuration, Some(config.id));
    }
    assert!(resolved.parameter_coverage().is_complete());
    assert_eq!(pending.frames.len(), 1);
    assert!(pending.presentation().configurations()[0].units.is_empty());
}

#[test]
fn live_video_commits_in_delivery_order_when_a_standalone_pps_arrives_late() {
    let mut acc = LiveSessionAccumulator::new("late.ts", formats::MPEG_TS);
    let (at, repeat) = withhold_parameter(
        &mut acc,
        &hevc_with_repeated_pps(),
        &mut TapSequencer::new(),
        0,
    );
    let pending = acc.snapshot().unwrap();
    assert_eq!(pending.presentation().samples().len(), 1);
    assert_eq!(pending.parameter_coverage().unobserved_parameter_records, 2);
    acc.push_tap_event(at, repeat);
    let resolved = acc.snapshot_final().unwrap();
    let samples = resolved.presentation().samples();
    assert_eq!(samples.len(), 3);
    for (i, sample) in samples.iter().enumerate() {
        let frame = resolved.frame(sample.record).unwrap();
        assert_eq!(frame.pts_ms, i as i64 * 40);
        assert_eq!(sample.configuration, samples[0].configuration);
        let refs = resolved.picture_references(frame.id).unwrap();
        if i > 0 {
            assert!(
                refs.slots()
                    .flatten()
                    .any(|&id| id == samples[i - 1].record)
            );
        }
    }
    assert!(resolved.parameter_coverage().is_complete());
    assert_eq!(pending.presentation().samples().len(), 1);
    assert_eq!(pending.parameter_coverage().unobserved_parameter_records, 2);
}

#[test]
fn a_delivered_picture_waiting_for_lineage_or_its_own_packet_counts_without_a_frame_id() {
    let (events, mut frames) = demux(&hevc_with_repeated_pps());
    let last = frames.pop().unwrap();
    let lineage = events.iter().position(|(_, event)| matches!(
        event,
        TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) if *frame_seq == last.frame_seq
    )).unwrap();
    let TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) = &events[lineage].1 else {
        unreachable!()
    };
    let packet = events
        .iter()
        .position(|(_, event)| {
            matches!(
                event,
                TapEvent::TransportUnit { id, .. } if *id == units[0]
            )
        })
        .unwrap();
    for missing in [lineage, packet] {
        for recover in [true, false] {
            let mut acc = LiveSessionAccumulator::new("late.ts", formats::MPEG_TS);
            for (index, (at, event)) in events.iter().cloned().enumerate() {
                if index != missing {
                    acc.push_tap_event(at, event);
                }
            }
            for frame in frames.iter().cloned() {
                acc.push_media_frame(frame);
            }
            let before = acc.snapshot().unwrap();
            assert!(before.parameter_coverage().is_complete());
            acc.push_media_frame(last.clone());
            let pending = acc.snapshot().unwrap();
            assert_eq!(pending.frames.len(), before.frames.len());
            assert_eq!(pending.parameter_coverage().unobserved_parameter_records, 1);
            assert_eq!(pending.parameter_coverage().first_unobserved_record, None);
            if recover {
                let (at, event) = events[missing].clone();
                acc.push_tap_event(at, event);
            }
            let end = acc.snapshot_final().unwrap();
            assert_eq!(end.presentation().samples().len(), 2 + usize::from(recover));
            assert_eq!(end.parameter_coverage().is_complete(), recover);
            assert!(before.parameter_coverage().is_complete());
            assert!(!pending.parameter_coverage().is_complete());
        }
    }
}

#[test]
fn final_live_snapshot_keeps_delivered_pictures_and_reports_a_missing_parameter_packet() {
    let mut acc = LiveSessionAccumulator::new("lost.ts", formats::MPEG_TS);
    withhold_parameter(
        &mut acc,
        &hevc_with_repeated_pps(),
        &mut TapSequencer::new(),
        0,
    );
    let final_session = acc.snapshot_final().unwrap();
    let samples = final_session.presentation().samples();
    assert_eq!(samples.len(), 3);
    let coverage = final_session.parameter_coverage();
    assert_eq!(coverage.omitted_changes, 1, "{coverage:?}");
    assert!(!coverage.is_complete());
    let first = final_session
        .picture_references(samples[0].record)
        .unwrap()
        .slices[0]
        .sub_unit_id;
    let old = final_session
        .parameter_activation(first)
        .unwrap()
        .pps
        .unwrap();
    assert!(
        final_session
            .parameter_users(old)
            .unwrap()
            .iter()
            .eq([&first])
    );
    for (i, sample) in samples.iter().enumerate().skip(1) {
        let frame = final_session.frame(sample.record).unwrap();
        assert_eq!(frame.pts_ms, i as i64 * 40);
        assert!(!frame.is_corrupted);
        assert!(!frame.packet_ids.is_empty());
    }
}

#[test]
fn missing_configuration_pes_is_a_live_evidence_gap_and_a_recording_error() {
    let (raw, _) = split_avc();
    // The first PPS produces a synthesized configuration. Its packet is
    // referenced by both the configuration and the later picture's history.
    let mut live = LiveSessionAccumulator::new("missing-config.ts", formats::MPEG_TS);
    withhold_parameter(&mut live, &raw, &mut TapSequencer::new(), 1);
    let partial = live.snapshot_final().unwrap();
    assert_eq!(pictures(&partial).map(|frame| frame.pts_ms), [0, 40]);
    assert_eq!(partial.parameter_coverage().omitted_changes, 1);
    assert!(!partial.parameter_coverage().is_complete());

    let mut recording = LiveSessionAccumulator::recording("missing-config.ts");
    withhold_parameter(&mut recording, &raw, &mut TapSequencer::new(), 1);
    let error = recording.finish_recording(vec![], 4, &mut ()).unwrap_err();
    assert!(matches!(
        error,
        analyzer_inputs::AnalyzerError::InvalidRange(_)
    ));
}

#[test]
fn retained_configuration_replay_and_late_lineage_do_not_create_a_second_declaration() {
    let (events, frames) = demux(&hevc_with_repeated_pps());
    let (packets, lineage): (Vec<_>, Vec<_>) = events
        .into_iter()
        .partition(|(_, event)| matches!(event, TapEvent::TransportUnit { .. }));
    assert_eq!(frames.len(), 4);
    assert!(frames[0].frame.is_sequence_header());
    for sink_first in [false, true] {
        let mut acc = LiveSessionAccumulator::new("replay.ts", formats::MPEG_TS);
        for (at, event) in packets.iter().cloned() {
            acc.push_tap_event(at, event);
        }
        if !sink_first {
            for (at, event) in lineage.iter().cloned() {
                acc.push_tap_event(at, event);
            }
        }
        // A retained header has a second delivery, not a second lineage.
        for i in [0, 1, 0, 2, 3] {
            acc.push_media_frame(frames[i].clone());
        }
        if sink_first {
            for (at, event) in lineage.iter().rev().cloned() {
                acc.push_tap_event(at, event);
            }
        }
        let session = acc.snapshot_final().unwrap();
        let graph = session.presentation();
        assert_eq!(graph.configurations().len(), 1);
        assert_eq!(graph.samples().len(), 3);
        assert_eq!(graph.configurations()[0].units.len(), 3);
        for (i, sample) in graph.samples().iter().enumerate() {
            assert_eq!(sample.configuration, Some(graph.configurations()[0].id));
            assert_eq!(session.frame(sample.record).unwrap().pts_ms, i as i64 * 40);
        }
        assert!(session.parameter_coverage().is_complete());
    }
}

#[test]
fn a_pending_picture_does_not_hold_a_different_video_pid_or_audio() {
    use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
    use mpegts_formats::Pid;
    let mut seq = TapSequencer::new();
    let mut acc = LiveSessionAccumulator::new("pid.ts", formats::MPEG_TS);
    let (at, repeat) = withhold_parameter(&mut acc, &hevc_with_repeated_pps(), &mut seq, 0);
    let second = Pid::new(0x120).unwrap();
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
        video_pid: second,
        ..Default::default()
    })
    .unwrap();
    let (events, frames) = demux_on(&super::mux_segment_with(&mut mux, 0), &mut seq);
    for (at, event) in events {
        acc.push_tap_event(at, event);
    }
    for frame in frames {
        acc.push_media_frame(frame);
    }
    let waiting = acc.snapshot().unwrap();
    assert!(waiting.frames.iter().any(|f| f.kind == FrameKind::Audio));
    assert!(waiting.frames.iter().any(|f| {
        f.kind == FrameKind::VideoKey
            && waiting.tracks[f.track_id.0 as usize].source_track_id == Some(second.get().into())
    }));
    assert!(
        !waiting
            .frames
            .iter()
            .any(|f| f.kind == FrameKind::VideoDelta)
    );
    acc.push_tap_event(at, repeat);
    let resolved = acc.snapshot_final().unwrap();
    assert_eq!(
        resolved
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoDelta)
            .count(),
        2
    );
}
