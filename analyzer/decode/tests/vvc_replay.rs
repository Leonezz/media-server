//! Replay must respect the original assembler's loss boundaries and restore
//! parameter sets received before a seek, including inactive PPS slots.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use analyzer_core::{
    AnalysisSession, ByteSource, FrameId, MediaFrame, SessionOrigin, SubUnitId, TrackId,
};
use analyzer_decode::playback;
use analyzer_inputs::{
    DemuxedVideo, Inputs, SessionBuilder, VideoInput, formats,
    ingest::IngestDraft,
    ingest::elementary::{FrameSyntax, VvcRestartParameter, assemblies},
};
use analyzer_playback::{DecodeState, PlaneLayout, VideoCursor, VideoPlanes, VideoSelection};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcCodecResult, VvcConfig, VvcNalUnit,
    VvcNaluHeader, VvcNaluType, access::VvcOperatingPoint, decode::Decoder,
};
use media_core::MediaFrame as Received;
use rtp_adapter::{RtpIngestTrackEngine, sdp::RtpTrackSpec};
use rtp_formats::{
    codec::vvc::{RtpVvcFmtp, VvcRtpPacket, VvcRtpPayload},
    header::RtpHeaderBuilder,
    packet::RtpTrivialPacket,
};
use sdp_formats::session::{SDPMediaType, Sdp};
use sha2::{Digest, Sha256};
use wire_codec::{WireDecode, WireEncode};

#[allow(dead_code)]
#[path = "../../inputs/tests/mpegts/vvc_fixture.rs"]
mod vvc_fixture;

#[path = "../../../codec/vvc/tests/support/refresh.rs"]
mod refresh;

#[path = "../../../codec/vvc/tests/support/rpr/ciip.rs"]
mod ciip;

#[path = "vvc_replay/layered.rs"]
mod layered;

use vvc_fixture::{BASE, FIRST_END, SECOND_END, VTM, transport};

fn open(name: &str, data: Vec<u8>) -> AnalysisSession {
    Inputs::from_bytes(name, data.into(), Some(Path::new(name))).unwrap()
}

fn select(cursor: &mut VideoCursor, s: &AnalysisSession, index: usize) -> DecodeState {
    // Unresolved pictures have no display. Select the producer explicitly
    // so even the negative case exercises the replay path.
    let picture = &s.presentation().pictures()[index];
    let record = assemblies(s).unwrap().frames()[index].record;
    cursor.decode_selection(s, record, VideoSelection::Picture(picture.id), || false)
}

fn ready(cursor: &mut VideoCursor, s: &AnalysisSession, index: usize) -> VideoPlanes {
    match select(cursor, s, index) {
        DecodeState::Ready(frame) => frame.planes,
        state => panic!("picture {index} failed to decode: {state:?}"),
    }
}

// Controls for recordings that begin after the upstream assembler has
// seen some parameters. The caller supplies the declarations actually kept.
fn demuxed(units: &[VvcAccessUnit], declarations: &[(usize, &VvcConfig)]) -> AnalysisSession {
    let info = VideoFrameInfo::new(
        VideoCodecCommon::VVC,
        FrameType::CodedFrames,
        MediaFrameTimestamp::new(0, 0),
    );
    let mut events = Vec::new();
    for (i, unit) in units.iter().enumerate() {
        if let Some(&(_, config)) = declarations.iter().find(|(index, _)| *index == i) {
            events.push(Received::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config.clone().into()),
                layer_id: None,
            });
        }
        events.push(Received::Video {
            frame_info: info.clone(),
            payload: VideoFrameUnit::Vvc {
                unit: Box::new(unit.clone()),
            },
        });
    }
    record_video(&events)
}

// Follow the RTSP recorder's event order, input mapping and sample clocks.
fn record_video(events: &[Received]) -> AnalysisSession {
    let mut draft = IngestDraft::default();
    draft
        .tracks
        .push(open("control.vvc", VTM.to_vec()).tracks[0].clone());
    let mut reader = DemuxedVideo::default();
    let mut source = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let input = VideoInput::from_frame(event).unwrap();
        let dts_ms = event.get_decode_timestamp_ms() as i64;
        let pts_ms = event.get_presentation_timestamp_ms() as i64;
        let id = FrameId(index as u32);
        let record = reader.index(&mut draft, id, input, |bytes| {
            let start = source.len();
            source.extend_from_slice(bytes);
            start..source.len()
        });
        assert!(!record.damaged);
        draft.frames.push(MediaFrame {
            id,
            track_id: TrackId(0),
            index,
            kind: record.kind,
            codec: analyzer_inputs::codecs::VVC,
            dts_ms,
            pts_ms,
            cts_ms: pts_ms - dts_ms,
            duration_ms: None,
            byte_range: record.range.clone(),
            payload_range: record.range,
            gop_index: record.gop_index,
            sub_units: record.units,
            packet_ids: Vec::new(),
            is_corrupted: false,
            is_error_propagated: false,
            summary: String::new(),
        });
    }
    SessionBuilder::new(formats::RTSP, SessionOrigin::LiveTransport)
        .finish(ByteSource::from_bytes("rtsp", source.into()), draft)
        .unwrap()
}

fn assemble(
    mut parser: VvcAccessUnitAssembler,
    nals: impl IntoIterator<Item = VvcNalUnit>,
) -> VvcCodecResult<Vec<VvcAccessUnit>> {
    let mut units = Vec::new();
    for nal in nals {
        units.extend(parser.push(nal, ())?);
    }
    units.extend(parser.finish()?);
    Ok(units)
}

#[test]
fn rtp_loss_restores_sdp_and_current_aps_for_both_restart_and_dependent_replay() {
    let annex = VvcAnnexB::decode_exact(VTM).unwrap();
    let pictures = assemble(
        VvcAccessUnitAssembler::default(),
        annex.units().iter().map(|n| n.nal.clone()),
    )
    .unwrap();
    let config = pictures[0].config();
    let mut params = RtpVvcFmtp::try_from(config).unwrap();
    params.sprop_max_don_diff = Some(1);
    params.sprop_depack_buf_bytes = Some(1024);
    assert!(params.to_video_config().unwrap().unwrap().aps().is_empty());
    let sdp = Sdp::reader()
        .read_from(&format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
             m=video 9 RTP/AVP 117\r\na=rtpmap:117 H266/90000\r\na=fmtp:117 {params}\r\n"
        ))
        .unwrap();
    let spec = RtpTrackSpec::select(&sdp.media_description[0])
        .unwrap()
        .unwrap();
    let mut rx = RtpIngestTrackEngine::from_sdp(
        SDPMediaType::Video,
        &spec.map,
        spec.fmtp.as_ref(),
        64,
        Duration::from_millis(20),
    )
    .unwrap();
    let mut idr = pictures[0].clone().into_nals();
    idr.retain(|n| n != config.sps() && n != config.pps());
    let delta = pictures[1].clone().into_nals();
    // Sequence 3 was lost while the first P was still buffered for DON
    // reordering. Both IDRs have their own two APS and no SPS/PPS.
    let mut events = Vec::new();
    let now = Instant::now();
    for (seq, ts, don, nals) in [
        (1, 100, 0, &idr),
        (2, 200, 5, &delta),
        (4, 400, 15, &idr),
        (5, 500, 20, &delta),
    ] {
        let header = RtpHeaderBuilder::new(117.try_into().unwrap())
            .ssrc(7)
            .sequence_number(seq)
            .timestamp(ts)
            .marker(true)
            .build();
        let payload = VvcRtpPacket {
            donl: Some(don),
            payload: VvcRtpPayload::Aggregation(nals.clone()),
        }
        .encode_to_bytes()
        .unwrap();
        let packet = RtpTrivialPacket::new(header, payload);
        events.extend(rx.push_rtp(now, packet).unwrap().into_media_frames());
    }
    events.extend(rx.mark_abandoned(now, &[3]).unwrap().into_media_frames());
    let tail = rx.finish();
    assert!(!tail.more);
    events.extend(tail.into_media_frames());

    let units: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Received::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } => Some(unit),
            _ => None,
        })
        .collect();
    assert_eq!(units.len(), 3);
    assert!(!units[1].follows(&units[0].position()));
    assert!(units[2].follows(&units[1].position()));
    let expected = sequential(VTM);
    let session = record_video(&events);
    let index = assemblies(&session).unwrap();
    let mut cursor = playback().video();
    for i in [0usize, 1, 2, 0, 2] {
        let original = &expected[i.saturating_sub(1)];
        assert_eq!(&ready(&mut cursor, &session, i), original);
        assert_eq!(&ready(&mut playback().video(), &session, i), original);
    }
    let restart = &index.frames()[1];
    assert_eq!(restart.record, FrameId(3));
    for frame in index.frames() {
        assert_eq!(index.external_vvc_config(frame), Some(config));
    }
    let mut physical = Vec::new();
    let mut declared = Vec::new();
    for slot in index.vvc_active_parameters(restart) {
        match slot {
            VvcRestartParameter::Declared { record, nal } => declared.push((record, nal)),
            VvcRestartParameter::Unit(id) => physical.push(id),
        }
    }
    assert_eq!(
        declared,
        [(FrameId(2), config.sps()), (FrameId(2), config.pps())]
    );
    assert_eq!(physical.len(), 2);
    assert!(
        physical
            .iter()
            .all(|id| restart.group.contains(&(id.0 as usize)))
    );

    // If the renewed declaration was not captured, even a byte-identical
    // configuration from before the loss cannot be reused.
    assert!(matches!(events.remove(2), Received::VideoConfig { .. }));
    let lost = record_video(&events);
    let frames = assemblies(&lost).unwrap().frames();
    assert_eq!(
        lost.presentation().restart(frames[1].record),
        analyzer_core::presentation::Restart::MissingConfiguration
    );
    assert_eq!(ready(&mut cursor, &lost, 0), expected[0]);
    for i in [1, 2] {
        assert!(matches!(
            select(&mut cursor, &lost, i),
            DecodeState::Undecodable { .. }
        ));
    }
}

#[test]
fn a_newly_declared_pps_is_loaded_once_before_its_first_use_in_a_continuous_replay() {
    // The upstream assembler already had PPS 1 when the recording began.
    // Only POC 1 selects it. No sample in this recording contains its NAL.
    let mut raw = VTM.to_vec();
    raw[376..382].copy_from_slice(&[0x92, 0x01, 0x94, 0x52, 0x81, 0xbc]);
    let annex = VvcAnnexB::decode_exact(raw.as_slice()).unwrap();
    let original = &annex.units()[2].nal;
    let mut payload = original.payload().to_vec();
    payload[0] = 4;
    let pps = VvcNalUnit::try_new(original.header(), payload.into()).unwrap();
    let parser = VvcAccessUnitAssembler::try_with_parameter_sets([&pps]).unwrap();
    let units = assemble(parser, annex.units().iter().map(|n| n.nal.clone())).unwrap();
    assert_eq!(units.len(), 3);
    let expected = sequential(VTM);
    let s = demuxed(&units, &[(1, units[1].config()), (2, units[2].config())]);
    let index = assemblies(&s).unwrap();
    let record = s.frame(FrameId(1)).unwrap();
    assert!(record.sub_units.is_empty() && record.payload_range.is_empty());
    let declared: Vec<_> = index
        .vvc_active_parameters(&index.frames()[1])
        .filter_map(|p| match p {
            VvcRestartParameter::Declared { record, nal } => Some((record, nal)),
            _ => None,
        })
        .collect();
    assert_eq!(declared, [(FrameId(1), &pps)]);
    let graph = s.presentation();
    let action = graph
        .actions_for_record(index.frames()[1].record)
        .next()
        .unwrap();
    let config = graph.configuration(action.configuration.unwrap()).unwrap();
    assert_eq!(config.record, record.id);
    assert!(config.units.is_empty());
    let mut cursor = playback().video();
    for i in [0, 1, 2, 1] {
        assert_eq!(&ready(&mut cursor, &s, i), &expected[i]);
        assert_eq!(&ready(&mut playback().video(), &s, i), &expected[i]);
    }
    // The later PPS 0 announcement cannot stand in for the lost PPS 1.
    let missing = demuxed(&units, &[(2, units[2].config())]);
    assert_eq!(ready(&mut cursor, &missing, 0), expected[0]);
    for i in [1, 2] {
        assert!(matches!(
            select(&mut cursor, &missing, i),
            DecodeState::Undecodable { .. }
        ));
    }
}

#[test]
fn vvc_ir_and_uv_ignore_only_the_effective_vui_and_keep_reconstruction_samples() {
    let source = include_bytes!("../../../codec/vvc/tests/vtm-atc-ccv.vvc");
    let reference = open("reference.vvc", source.to_vec());
    let decoded = |cursor: &mut VideoCursor, session: &AnalysisSession, picture| {
        let DecodeState::Ready(frame) = select(cursor, session, picture) else {
            panic!("VVC picture {picture} did not decode")
        };
        frame
    };
    let infrared = [218, 5, 0x45, 0x33, 0x0c, 0x60, 1];
    let ultraviolet = [218, 6, 7, 0, 0x26, 0x2f, 0x86, 0xc0];
    let cancel = [218, 1, 0xc0];
    for (message, replacement, affected) in [
        (&infrared[..], &[][..], [true, true, true]),
        (&ultraviolet[..], &[][..], [true, false, false]),
        // This low-delay stream cancels the persistent signal on POC 1.
        (&infrared[..], &cancel[..], [true, false, false]),
    ] {
        let prefix = |sei: &[u8]| {
            if sei.is_empty() {
                return vec![];
            }
            let payload = wire_codec::ebsp::rbsp_vec_to_ebsp_bytes([sei, &[0x80]].concat());
            [&[0, 0, 0, 1, 0, 0xb9][..], &payload].concat()
        };
        let bytes = [
            &source[..142],
            &prefix(message),
            &source[142..341],
            &prefix(replacement),
            &source[341..],
            &[0, 0, 0, 1, 0, 0xb1],
        ]
        .concat();
        let session = open("spectral.vvc", bytes);
        let mut warm = playback().video();
        for (i, ignore) in affected.into_iter().enumerate() {
            let expected = decoded(&mut playback().video(), &reference, i);
            assert_ne!(expected.color.coded(), Default::default());
            let record = assemblies(&session).unwrap().frames()[i].record;
            assert_eq!(
                analyzer_inputs::indexed_video_color(&session, record),
                (!ignore).then_some(expected.color.coded())
            );
            assert_eq!(
                session.picture_references(record).unwrap().color,
                Some(expected.color.coded())
            );
            for actual in [
                decoded(&mut playback().video(), &session, i),
                decoded(&mut warm, &session, i),
            ] {
                assert_eq!(actual.planes, expected.planes);
                assert_eq!(
                    actual.color.coded(),
                    if ignore {
                        Default::default()
                    } else {
                        expected.color.coded()
                    },
                    "picture {i}, update {message:?}, replacement {replacement:?}"
                );
            }
        }
    }
}

#[test]
fn a_cold_idr_combines_its_sdp_base_with_only_previously_delivered_aps() {
    let annex = VvcAnnexB::decode_exact(VTM).unwrap();
    let nals: Vec<_> = annex.units().iter().map(|n| n.nal.clone()).collect();
    let sdp = VvcConfig::try_new(None, nals[1].clone(), nals[2].clone()).unwrap();
    assert!(sdp.aps().is_empty());
    // The first AU has only AUD, two APS, IDR and SEI. The next IDR has
    // neither the SDP parameter sets nor the original physical APS.
    let stream = [&nals[..1], &nals[3..7], &nals[..1], &nals[5..]].concat();
    let units = assemble(VvcAccessUnitAssembler::with_config(sdp.clone()), stream).unwrap();
    assert_eq!(units.len(), 4);
    let session = demuxed(&units, &[(0, &sdp)]);
    let index = assemblies(&session).unwrap();
    let expected = sequential(VTM);
    for (i, frame) in index.frames().iter().enumerate() {
        assert_eq!(index.external_vvc_config(frame), Some(&sdp));
        let config = session
            .presentation()
            .actions_for_record(frame.record)
            .next()
            .unwrap()
            .configuration
            .unwrap();
        assert_eq!(
            session.presentation().configuration(config).unwrap().record,
            FrameId(0)
        );
        assert_eq!(
            ready(&mut playback().video(), &session, i),
            expected[i.saturating_sub(1)]
        );
    }
    // Starting capture at the second IDR cannot manufacture either APS
    // from the upstream assembler's already-complete configuration.
    let missing = demuxed(&units[1..], &[(0, &sdp)]);
    assert_eq!(
        missing.presentation().restart(FrameId(1)),
        analyzer_core::presentation::Restart::MissingConfiguration
    );
    assert_eq!(missing.nearest_restart_before(FrameId(1)), None);
    for (i, f) in assemblies(&missing).unwrap().frames().iter().enumerate() {
        assert!(!f.reconstruction_supported);
        assert!(matches!(
            select(&mut playback().video(), &missing, i),
            DecodeState::Undecodable { .. }
        ));
    }
}

#[test]
fn a_cold_seek_restores_the_selected_ols_even_if_no_opi_was_recorded() {
    // The upstream receiver selected independent OLS 1 (layer ID 3).
    // Its recording includes the VPS and layer's NALs, without an OPI.
    let input = include_bytes!("../../../codec/vvc/tests/vtm-ols.vvc");
    let nals: Vec<_> = VvcAnnexB::decode_exact(&input[..])
        .unwrap()
        .units()
        .iter()
        .filter(|n| {
            let h = n.nal.header();
            h.nuh_layer_id.get() == 3
                || matches!(h.nal_unit_type, VvcNaluType::AudNut | VvcNaluType::VpsNut)
        })
        .map(|n| n.nal.clone())
        .collect();
    assert!(assemble(VvcAccessUnitAssembler::default(), nals.clone()).is_err());
    let point = VvcOperatingPoint::try_new(1, 0).unwrap();
    let parser = VvcAccessUnitAssembler::default().with_operating_point(point);
    let units = assemble(parser, nals).unwrap();
    let session = demuxed(&units, &[]);
    let frames = assemblies(&session).unwrap().frames();
    assert_eq!(frames.len(), 3);
    let expected = sequential(VTM);
    for (i, frame) in frames.iter().enumerate() {
        assert!(
            matches!(frame.syntax, FrameSyntax::Vvc { operating_point, .. } if operating_point == point)
        );
        assert_eq!(ready(&mut playback().video(), &session, i), expected[i]);
    }
}

#[test]
fn vvc_projection_replays_original_noncontiguous_nals_and_only_the_selected_picture() {
    use analyzer_inputs::{InputOptions, ingest::elementary::VvcProjection};
    let input = include_bytes!("../../../codec/vvc/tests/vtm-ols.vvc");
    let expected = sequential(VTM);
    let upper = VvcOperatingPoint::try_new(1, 0).unwrap();
    let options = InputOptions::default().with_vvc_operating_point(upper);
    for (session, excluded) in [
        (open("two_layers.vvc", input.to_vec()), 13),
        (
            options
                .open_source(
                    ByteSource::from_bytes("upper.vvc", input.as_slice().into()),
                    formats::VVC_ANNEX_B,
                )
                .unwrap(),
            7,
        ),
    ] {
        let index = assemblies(&session).unwrap();
        assert_eq!(index.frames().len(), expected.len());
        assert!(matches!(
            index.vvc_projection(SubUnitId(1)),
            VvcProjection::Rewritten(_)
        ));
        assert_eq!(
            index.vvc_projection(SubUnitId(excluded)),
            VvcProjection::Excluded
        );
        let mut cursor = playback().video();
        for i in [2, 0, 1, 2, 1] {
            assert_eq!(ready(&mut cursor, &session, i), expected[i]);
        }
    }
}

#[test]
fn vvc_projection_switches_at_opi_and_restores_previously_excluded_parameter_sets() {
    // The first CVS carries both independent layers. The second CVS
    // signals OLS 1 and carries only layer 3 with no new parameter sets.
    let both = include_bytes!("../../../codec/vvc/tests/vtm-ols.vvc");
    let bytes = [
        both.as_slice(),
        &both[..13],
        &[0xd1, 0x40],
        &both[569..748],
        &both[748..755],
        &both[848..941],
        &both[941..948],
        &both[1036..],
    ]
    .concat();
    let session = open("new-ols.vvc", bytes);
    let index = assemblies(&session).unwrap();
    assert_eq!(index.requested_vvc_operating_point(), None);
    assert_eq!(index.frames().len(), 6);
    for (i, frame) in index.frames().iter().enumerate() {
        let expected = if i < 3 { (0, 0) } else { (1, 3) };
        assert!(
            matches!(frame.syntax, FrameSyntax::Vvc { operating_point, layer, .. }
            if (operating_point.ols_index(), layer.spatial) == expected)
        );
    }
    let mut restart = index
        .vvc_restart_parameters(&index.frames()[3])
        .map(|p| match p {
            VvcRestartParameter::Unit(id) => id.0,
            VvcRestartParameter::Declared { .. } => panic!("no declared parameters"),
        })
        .collect::<Vec<_>>();
    restart.sort_unstable();
    assert_eq!(restart, [2, 9, 10, 11, 12]);
    let expected = sequential(VTM);
    let mut cursor = playback().video();
    for i in [0, 1, 2, 3, 4, 5, 1, 5, 3] {
        assert_eq!(ready(&mut cursor, &session, i), expected[i % 3]);
    }
}

#[test]
fn vvc_replay_cannot_join_the_two_sides_of_an_unresolved_nal() {
    // The new embedded PH selects absent PPS 1. The next AU repeats all
    // active sets, but its POC 0 reference belongs to the lost timeline.
    let mut invalid = VTM[187..306].to_vec();
    invalid[5] = (invalid[5] & 0xf8) | 2;
    let bytes = [
        &VTM[..FIRST_END],
        &[0], // First NAL of a new AU requires zero_byte, even without AUD.
        &invalid,
        &VTM[7..187],
        &VTM[371..SECOND_END],
        &VTM[SECOND_END..],
        VTM,
    ]
    .concat();
    let session = open("gap.vvc", bytes);
    let frames = assemblies(&session).unwrap().frames();
    assert_eq!(frames.len(), 6);
    assert_eq!(session.presentation().pictures().len(), 6);
    let rejected = |cursor: &mut VideoCursor, i| {
        let DecodeState::Undecodable { missing_prereq, .. } = select(cursor, &session, i) else {
            panic!("decoded picture {i} across the lost history")
        };
        assert_eq!(missing_prereq.stage(), "picture.decode");
        assert_eq!(missing_prereq.frame_id(), frames[1].record);
        assert_eq!(
            missing_prereq.summary(),
            session
                .reference_error(frames[1].record)
                .unwrap()
                .to_string()
        );
    };
    for i in [1, 2] {
        let frame = &frames[i];
        assert!(matches!(
            frame.syntax,
            FrameSyntax::Vvc {
                poc: None,
                parameters: Some(_),
                ..
            }
        ));
        assert!(session.reference_error(frame.record).is_some());
        rejected(&mut playback().video(), i);
    }

    let mut cursor = playback().video();
    let first = ready(&mut cursor, &session, 0);
    rejected(&mut cursor, 1); // from an existing checkpoint
    assert_eq!(ready(&mut cursor, &session, 0), first);
    rejected(&mut cursor, 2); // skip over the first dependent picture
    assert_eq!(ready(&mut cursor, &session, 3), first);
    ready(&mut cursor, &session, 4);
    rejected(&mut cursor, 1); // backwards across the new IDR
    ready(&mut cursor, &session, 5);
}

fn sequential(data: &[u8]) -> Vec<VideoPlanes> {
    // Decode straight through the second IDR with one original assembler.
    // A playback cursor can independently seek even during a forward scan.
    let annex = VvcAnnexB::decode_exact(data).unwrap();
    let pictures = assemble(
        VvcAccessUnitAssembler::default(),
        annex.units().iter().map(|n| n.nal.clone()),
    )
    .unwrap();
    let mut decoder = Decoder::default();
    pictures
        .iter()
        .map(|unit| {
            let picture = decoder.decode(unit).unwrap().expect("coded picture");
            VideoPlanes::try_from_rows(
                picture.size(),
                PlaneLayout::Yuv420,
                picture.bit_depth(),
                |c| picture.rows(c as usize),
                || false,
            )
            .unwrap()
        })
        .collect()
}

#[test]
fn rpr_with_prof_replays_both_slots_after_an_unsupported_temporal_merge() {
    use analyzer_core::ReferenceSource;
    use analyzer_playback::model::SpatialMotion;
    use codec_vvc::decode::DecodeError;

    let bad = include_bytes!("../../../codec/vvc/tests/vtm-rpr-affine-temporal.vvc");
    let good = include_bytes!("../../../codec/vvc/tests/vtm-rpr-prof-p.vvc");
    let s = open("rpr-prof.vvc", [bad.as_slice(), good.as_slice()].concat());
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 8);
    let expected = sequential(good);
    let mut cursor = playback().video();
    for i in [2, 3] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &s, i) else {
            panic!("decoded the unsupported temporal merge");
        };
        assert_eq!(missing_prereq.stage(), "picture.decode");
        assert_eq!(missing_prereq.frame_id(), frames[2].record);
        assert!(matches!(
            yams_diagnostics::find_source::<DecodeError>(&missing_prereq),
            Some(DecodeError::Unsupported(
                "RPR P slice temporal subblock merge"
            ))
        ));
    }

    for i in [7, 4, 5, 6, 7, 6] {
        let DecodeState::Ready(image) = select(&mut cursor, &s, i) else {
            panic!("picture {i}");
        };
        assert_eq!(image.planes, expected[i - 4]);
        assert_eq!(image.planes, ready(&mut playback().video(), &s, i));
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        if i == 6 {
            let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
            for (x, slot, source) in [(0, 1, 4), (64, 0, 5)] {
                let block = units
                    .visible()
                    .find(|cu| (cu.coded_rect.x, cu.coded_rect.y) == (x, 0))
                    .unwrap();
                let SpatialMotion::Translational([Some(mv), None]) = block.motion else {
                    panic!("missing prediction at x={x}");
                };
                assert_eq!(mv.slot, slot);
                assert_eq!(mv.source, ReferenceSource::Coded(frames[source].record));
            }
        }
    }
}

#[test]
fn rpr_affine_replay_preserves_subblock_sources_across_size_switches() {
    use analyzer_core::ReferenceSource;
    use analyzer_playback::model::SpatialTranslation;

    let data = include_bytes!("../../../codec/vvc/tests/vtm-rpr-affine-mixed.vvc");
    let session = open("rpr-affine.vvc", data.to_vec());
    let frames = assemblies(&session).unwrap().frames();
    let expected = sequential(data);
    let mut cursor = playback().video();
    for i in [3, 1, 2, 3, 0, 2] {
        let DecodeState::Ready(image) = select(&mut cursor, &session, i) else {
            panic!("picture {i}");
        };
        assert_eq!(image.planes, expected[i]);
        assert_eq!(image.planes, ready(&mut playback().video(), &session, i));
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        if i == 2 {
            let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
            for (x, y, slot, poc, dx_16, dy_16) in [
                (0, 16, 1, 0, -28, -92),
                (0, 48, 1, 0, -60, -64),
                (64, 0, 0, 1, 48, -40),
                (104, 48, 0, 1, 40, 44),
            ] {
                assert_eq!(
                    units.subblock_at(x, y).unwrap().vectors,
                    [
                        Some(SpatialTranslation {
                            source: ReferenceSource::Coded(frames[poc as usize].record),
                            slot,
                            poc,
                            dx_16,
                            dy_16,
                        }),
                        None
                    ]
                );
            }
        }
    }
}

#[test]
fn rpr_with_ciip_replays_the_scaled_and_native_merge_sources() {
    let probes = [(80, 0, 0, 1, 768, 832), (72, 16, 1, 0, 0, 0)];
    for data in [
        include_bytes!("../../../codec/vvc/tests/vtm-rpr-ciip-p.vvc").as_slice(),
        &ciip::weighted(ciip::WeightSlots::Selected),
        &ciip::weighted(ciip::WeightSlots::Unused),
    ] {
        check_ciip_replay(data, probes);
    }
    check_ciip_replay(
        include_bytes!("../../../codec/vvc/tests/vtm-rpr-ciip-wpp.vvc"),
        [(32, 72, 0, 1, 0, 0), (48, 72, 1, 0, 0, 0)],
    );
    check_ciip_replay(
        include_bytes!("../../../codec/vvc/tests/vtm-rpr-ciip-wpp-weighted.vvc"),
        [(0, 64, 1, 0, 0, 0), (48, 64, 1, 0, 0, 0)],
    );
}

fn check_ciip_replay(data: &[u8], probes: [(u32, u32, u8, i32, i32, i32); 2]) {
    use analyzer_core::ReferenceSource;
    use analyzer_playback::model::SpatialMotion;

    let session = open("rpr-ciip.vvc", data.to_vec());
    let frames = assemblies(&session).unwrap().frames();
    let expected = sequential(data);
    let mut cursor = playback().video();
    for i in [3, 1, 2, 3, 0, 2] {
        let DecodeState::Ready(image) = select(&mut cursor, &session, i) else {
            panic!("picture {i}");
        };
        assert_eq!(image.planes, expected[i]);
        assert_eq!(image.planes, ready(&mut playback().video(), &session, i));
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        if i == 2 {
            let units = image.blocks.as_ref().unwrap().coding_units().unwrap();
            for (x, y, slot, poc, dx, dy) in probes {
                let block = units
                    .visible()
                    .find(|cu| (cu.coded_rect.x, cu.coded_rect.y) == (x, y))
                    .unwrap();
                let SpatialMotion::Translational([Some(mv), None]) = block.motion else {
                    panic!("missing prediction at ({x},{y})");
                };
                assert_eq!((mv.slot, mv.poc, mv.dx_16, mv.dy_16), (slot, poc, dx, dy));
                assert_eq!(
                    mv.source,
                    ReferenceSource::Coded(frames[poc as usize].record)
                );
            }
        }
    }
}

#[test]
fn rpr_with_ciip_replays_a_new_sequence_after_a_broken_wpp_row() {
    use codec_vvc::decode::DecodeError;

    let good = include_bytes!("../../../codec/vvc/tests/vtm-rpr-ciip-wpp.vvc");
    let mut damaged = good.to_vec();
    damaged[600] ^= 1; // POC 2, second CABAC subset, final alignment bit.
    let session = open(
        "broken-row.vvc",
        [damaged.as_slice(), good.as_slice()].concat(),
    );
    let frames = assemblies(&session).unwrap().frames();
    let mut cursor = playback().video();
    for i in [2, 3] {
        let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &session, i)
        else {
            panic!("decoded a picture depending on the damaged row");
        };
        assert_eq!(missing_prereq.stage(), "picture.decode");
        assert_eq!(missing_prereq.frame_id(), frames[2].record);
        let Some(DecodeError::Backend(error)) =
            yams_diagnostics::find_source::<DecodeError>(&missing_prereq)
        else {
            panic!("missing WPP row error");
        };
        assert_eq!(
            error.to_string(),
            "VVC CABAC subset 1 at slice data RBSP byte 119, local CTU row 1"
        );
    }
    let expected = sequential(good);
    for i in [7, 4, 5, 6, 7] {
        assert_eq!(ready(&mut cursor, &session, i), expected[i - 4]);
    }
}

#[test]
fn long_term_reference_survives_a_matching_lsb_and_reverse_seek() {
    use analyzer_core::ReferenceSource;
    use analyzer_playback::model::SpatialMotion;

    let data = include_bytes!("../../../codec/vvc/tests/vtm-lt-wrap.vvc");
    let session = open("long-term.vvc", data.to_vec());
    let frames = assemblies(&session).unwrap().frames();
    let expected = sequential(data);
    assert_eq!(frames.len(), 18);
    let mut cursor = playback().video();
    for i in [17, 0, 15, 16, 17, 1, 17] {
        let DecodeState::Ready(image) = select(&mut cursor, &session, i) else {
            panic!("picture {i}");
        };
        assert_eq!(image.planes, expected[i]);
        assert_eq!(image.planes, ready(&mut playback().video(), &session, i));
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        if i == 17 {
            let block = image
                .blocks
                .as_ref()
                .unwrap()
                .coding_units()
                .unwrap()
                .visible()
                .find(|cu| (cu.coded_rect.x, cu.coded_rect.y) == (0, 0))
                .unwrap();
            let SpatialMotion::Translational([Some(mv), None]) = block.motion else {
                panic!("missing long-term prediction");
            };
            // POCs 0 and 16 both have LSB 0. The coded MSB cycle
            // selects the first picture even on a completely cold seek.
            assert_eq!(mv.source, ReferenceSource::Coded(frames[0].record));
        }
    }
}

#[test]
fn a_picture_limit_preserves_vvc_syntax_and_the_next_restart() {
    use codec_vvc::decode::DecodeError;

    for source in [
        &include_bytes!("../../../codec/vvc/tests/vtm-wpp-slices-joint128-closed-alf.vvc")[..],
        &include_bytes!("../../../codec/vvc/tests/vtm-wpp-slices-joint128-closed-sao.vvc")[..],
        &include_bytes!("../../../codec/vvc/tests/vtm-wpp-slices-joint128-only-sao.vvc")[..],
    ] {
        let s = open("limit.vvc", [source, VTM].concat());
        let frames = assemblies(&s).unwrap().frames();
        let first = frames[0].record;
        assert!(s.reference_lists(first).is_some());
        assert!(s.reference_error(first).is_none());
        assert!(!frames[0].reconstruction_supported);
        let mut cursor = playback().video();
        for _ in 0..2 {
            let DecodeState::Undecodable { missing_prereq, .. } = select(&mut cursor, &s, 0) else {
                panic!("decoded a picture over the filter budget")
            };
            assert_eq!(missing_prereq.frame_id(), first);
            assert_eq!(missing_prereq.stage(), "picture.preflight");
            assert_eq!(missing_prereq.summary(), DecodeError::Limit.to_string());
            assert_eq!(
                yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
                "vvc.limit"
            );
            assert!(matches!(
                yams_diagnostics::find_source::<DecodeError>(&missing_prereq),
                Some(DecodeError::Limit)
            ));
            assert_eq!(
                ready(&mut cursor, &s, 1),
                ready(&mut playback().video(), &open("idr.vvc", VTM.to_vec()), 0)
            );
        }
    }
}

#[test]
fn same_region_subblocks_survive_cold_replay_without_prerequisite_maps() {
    use analyzer_playback::model::SpatialMotion;

    let data = include_bytes!("../../../codec/vvc/tests/vtm-sbtmvp-a1.vvc");
    let session = open("subblocks.vvc", data.to_vec());
    let expected = sequential(data);
    let mut cursor = playback().video();
    // POCs 1 and 3 both use POC 2 as ColPic. Seek to the last one
    // first, then compare ordered and backwards seeks with a cold replay.
    for i in [4, 0, 1, 2, 3, 4, 2, 4] {
        let DecodeState::Ready(image) = select(&mut cursor, &session, i) else {
            panic!("picture {i}");
        };
        assert!(image.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
        assert_eq!(image.planes, expected[i]);
        assert_eq!(image.planes, ready(&mut playback().video(), &session, i));
        if i == 2 {
            let cu = image
                .blocks
                .as_ref()
                .unwrap()
                .coding_units()
                .unwrap()
                .visible()
                .find(|cu| (cu.coded_rect.x, cu.coded_rect.y) == (32, 32))
                .unwrap();
            assert_eq!((cu.coded_rect.width, cu.coded_rect.height), (16, 16));
            assert_eq!(
                (cu.motion, cu.merge, cu.skip),
                (SpatialMotion::Subblock, true, false)
            );
        }
    }
}

#[test]
fn cold_cra_replay_advances_through_skipped_rasl_without_returning_their_pixels() {
    let session = open("cra.vvc", refresh::VVENC[refresh::CRA_START..].to_vec());
    let frames = assemblies(&session).unwrap().frames();
    assert_eq!(frames.len(), 21);
    let mut cursor = playback().video();
    let first = ready(&mut cursor, &session, 0);
    let last = ready(&mut cursor, &session, 20);
    for i in [1, 8, 15] {
        assert!(matches!(
            select(&mut cursor, &session, i),
            DecodeState::Undecodable { .. }
        ));
        assert!(!cursor.supports_thumbnail(&session, frames[i].record));
    }
    assert_eq!(ready(&mut playback().video(), &session, 20), last);
    assert_eq!(ready(&mut cursor, &session, 0), first);
    // FFmpeg, yuv420p10le. Include every plane and visible sample in POC
    // order, forcing forward and backward seeks across the skipped prefix.
    let mut hash = Sha256::new();
    for i in [0, 18, 17, 19, 16, 20] {
        for plane in ready(&mut cursor, &session, i).as_u16().unwrap() {
            for sample in plane {
                hash.update(sample.to_le_bytes());
            }
        }
    }
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "e5778593f153e0629c4f5d8b9ef998da12a010009bbed32906671c5fc9a6e9ec"
    );
}

#[test]
fn gdr_replays_hidden_but_reconstructed_dependencies_before_the_first_output() {
    let expected = sequential(VTM);
    for count in [0, 1, 2] {
        let session = open("gdr.vvc", refresh::intra_gdr(count));
        let mut cursor = playback().video();
        for (i, plane) in expected.iter().enumerate() {
            if i < count.max(1) as usize {
                assert!(matches!(
                    select(&mut cursor, &session, i),
                    DecodeState::Undecodable { .. }
                ));
            } else {
                assert_eq!(&ready(&mut cursor, &session, i), plane);
                assert_eq!(&ready(&mut playback().video(), &session, i), plane);
            }
        }
    }
    let session = open("hidden-gdr.vvc", refresh::inter_gdr());
    assert!(matches!(
        select(&mut playback().video(), &session, 0),
        DecodeState::Undecodable { .. }
    ));
}

#[test]
fn cold_gdr_seeks_match_vtm_after_four_hidden_recovery_pictures() {
    // VTM 24.0 DecoderApp output for POCs 9 through the final picture.
    for (bytes, last_index, expected) in [
        (
            include_bytes!("../../../codec/vvc/tests/vtm-gdr-p.vvc").as_slice(),
            6,
            "c4ce4a5d869dc13b804d33a361f2cc0597d69a6f68277e05b0eafc3fa0371e3a",
        ),
        (
            include_bytes!("../../../codec/vvc/tests/vtm-gdr-b.vvc").as_slice(),
            6,
            "a1c7da47d378c552daaeeb1086374c9d31b2e41db68051627980b7552de6c032",
        ),
        (
            include_bytes!("../../../codec/vvc/tests/vtm-lt-gdr-cold.vvc").as_slice(),
            5,
            "571b949b10abb3504de1261d271e547045e40738f87f11ff28525da08793e188",
        ),
    ] {
        let session = open("cold-gdr.vvc", bytes.to_vec());
        let frames = assemblies(&session).unwrap().frames();
        assert_eq!(frames.len(), last_index + 1);
        let mut cursor = playback().video();
        let last = ready(&mut cursor, &session, last_index);
        for (i, frame) in frames.iter().take(4).enumerate() {
            assert!(matches!(
                select(&mut cursor, &session, i),
                DecodeState::Undecodable { .. }
            ));
            assert!(!cursor.supports_thumbnail(&session, frame.record));
        }
        let mut hash = Sha256::new();
        for i in 4..=last_index {
            let planes = ready(&mut cursor, &session, i);
            assert_eq!(planes, ready(&mut playback().video(), &session, i));
            if i == last_index {
                assert_eq!(planes, last);
            }
            if let Some(planes) = planes.as_u8() {
                for plane in planes {
                    hash.update(plane);
                }
            } else {
                for plane in planes.as_u16().unwrap() {
                    for sample in plane {
                        hash.update(sample.to_le_bytes());
                    }
                }
            }
        }
        assert_eq!(format!("{:x}", hash.finalize()), expected);
    }
}

#[test]
fn vvc_cold_seek_keeps_an_early_pps_and_replays_only_logical_ts_nals() {
    // H.266 §7.4.3.5. Announce PPS 1 in the first IDR, leave it inactive
    // through a second IDR (PPS 0), then select it on the next P picture.
    let mut pps = VTM[124..144].to_vec();
    pps[6] = 4;
    let first = [&VTM[..144], &pps, &VTM[144..FIRST_END]].concat();
    let mut next = VTM.to_vec();
    next[376..382].copy_from_slice(&[0x92, 0x01, 0x94, 0x52, 0x81, 0xbc]);
    let raw = [first.as_slice(), &next].concat();
    let expected = sequential(&raw);
    assert_eq!(expected.len(), 4);
    let mut hash = Sha256::new();
    for picture in &expected {
        for plane in picture.as_u16().unwrap() {
            for sample in plane {
                hash.update(sample.to_le_bytes());
            }
        }
    }
    // FFmpeg yuv420p10le agrees with the four-picture PPS 0 control.
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "1203be2837b63c85d3bbaa16ddcc25a655b601c1c5b9f7b46f702ea25c9c091b"
    );

    let mut outer = VTM[..144].to_vec();
    outer[6] = 0xa8; // A redundant TS AUD followed by copies of SPS/PPS.
    let second = [outer.as_slice(), &next[..FIRST_END]].concat();
    let ts = transport(
        mpegts_formats::stream_type::VVC,
        &[
            (&first, Some(BASE), None),
            (&second[..60], Some(BASE + 3_000), None),
            (&second[60..], None, None),
            (&next[FIRST_END..SECOND_END], Some(BASE + 6_000), None),
            (&next[SECOND_END..], Some(BASE + 9_000), None),
        ],
    );
    for session in [open("pps.vvc", raw), open("pps.ts", ts)] {
        let index = assemblies(&session).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 4);
        let early = SubUnitId((frames[0].group.start + 3) as u32);
        assert_eq!(
            session.nearest_restart_before(frames[2].record),
            Some(frames[1].record)
        );
        let inherited: Vec<_> = index.vvc_restart_parameters(&frames[1]).collect();
        assert!(matches!(&inherited[..], [VvcRestartParameter::Unit(id)] if *id == early));
        for (i, active) in [(1, false), (2, true), (3, false)] {
            let FrameSyntax::Vvc {
                parameters: Some(sets),
                ..
            } = &frames[i].syntax
            else {
                panic!("missing physical parameter origins")
            };
            assert_eq!(sets.contains(&early), active);
        }
        let mut cursor = playback().video();
        for (i, picture) in expected.iter().enumerate() {
            assert_eq!(&ready(&mut cursor, &session, i), picture);
            assert_eq!(&ready(&mut playback().video(), &session, i), picture);
        }
        assert_eq!(ready(&mut cursor, &session, 2), expected[2]);
    }
}

#[test]
fn an_excluded_suffix_cannot_borrow_another_layers_replay_anchor() {
    let b = include_bytes!("../../../codec/vvc/tests/vtm-ols.vvc");
    // Both layers carry identical suffix LMCS models in slot one. Only
    // layer zero was submitted to the decoder before switching to layer 3.
    let mut lower = VTM[144..162].to_vec();
    lower[5] = 0x91;
    lower[6] |= 1;
    let mut upper = lower.clone();
    upper[4] = 3;
    let bytes = [
        &b[..389],
        &lower,
        &b[389..748],
        &upper,
        &b[..13],
        &[0xd1, 0x40],
        &b[569..755],
        &b[848..948],
        &b[1036..],
    ]
    .concat();
    let session = open("excluded.vvc", bytes);
    let frames = assemblies(&session).unwrap().frames();
    assert_eq!(frames.len(), 4, "{:?}", session.diagnostics);
    let mut cursor = playback().video();
    assert_eq!(ready(&mut cursor, &session, 0), sequential(VTM)[0]);
    for i in 1..4 {
        let id = frames[i].record;
        assert_eq!(
            session
                .reference_lists(id)
                .unwrap()
                .replay_start(&session, id),
            None
        );
        assert!(matches!(
            select(&mut cursor, &session, i),
            DecodeState::Undecodable { .. }
        ));
    }
}

#[test]
fn vvc_projection_keeps_only_delivered_suffix_aps_across_a_vps_change() {
    use analyzer_inputs::InputOptions;

    let first = include_bytes!("../../../codec/vvc/tests/vtm-ols.vvc");
    let point = VvcOperatingPoint::try_new(0, 0).unwrap();
    let expected = sequential(VTM);
    // The same LMCS model is used immediately, used first by the next P
    // picture, or replaced by the next IDR's prefix before it can be used.
    for (delayed, replaced) in [(false, false), (true, false), (false, true)] {
        let mut suffix = VTM[144..162].to_vec();
        suffix[5] = 0x91; // SUFFIX_APS_NUT
        suffix[6] |= u8::from(delayed);
        let mut next = VTM.to_vec();
        if delayed {
            next[378] |= 0x80; // ph_lmcs_aps_id = 1 at POC 1
        } else if !replaced {
            next.drain(144..162);
        }
        for upper in [false, true] {
            // Explicit VPS to inferred VPS, both selecting layer zero.
            // An additional physical layer also exercises auto-selection.
            let other = if upper { &first[389..748] } else { &[] };
            let bytes = [&first[..389], &suffix, other, &next].concat();
            let mut options = InputOptions::default();
            if !upper {
                options = options.with_vvc_operating_point(point);
            }
            let session = options
                .open_source(
                    ByteSource::from_bytes("suffix.vvc", bytes.into()),
                    formats::VVC_ANNEX_B,
                )
                .unwrap();
            let frames = assemblies(&session).unwrap().frames();
            assert_eq!(frames.len(), 4, "{:?}", session.diagnostics);
            let mut cursor = playback().video();
            for i in [1, 2, 3, 2] {
                let id = frames[i].record;
                let anchor = usize::from(replaced || delayed && i == 1);
                assert_eq!(
                    session
                        .reference_lists(id)
                        .unwrap()
                        .replay_start(&session, id),
                    Some(frames[anchor].record)
                );
                assert_eq!(ready(&mut cursor, &session, i), expected[i - 1]);
                assert_eq!(ready(&mut playback().video(), &session, i), expected[i - 1]);
            }
        }
    }
}

#[test]
fn vvc_replay_reaches_the_original_suffix_aps_even_when_an_idr_skips_it() {
    let expected = sequential(VTM);
    for delayed in [false, true] {
        // Keep the same LMCS model. Use slot 0 on the second IDR, or slot 1
        // only on its next P picture. Both streams match the FFmpeg control.
        let mut payload = VTM[150..162].to_vec();
        payload[0] |= u8::from(delayed);
        let suffix = VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
            payload.into(),
        )
        .unwrap()
        .encode_to_vec()
        .unwrap();
        let mut next = VTM.to_vec();
        if delayed {
            next[378] |= 0x80; // ph_lmcs_aps_id = 1 at POC 1
        } else {
            next.drain(144..162); // use the earlier suffix for POC 0
        }
        // The suffix forces replay across a CVS boundary. The first CVS
        // declares IRAP-only, the second permits ordinary TemporalId 0
        // pictures, and the third inherits that choice without an OPI.
        let bytes = [
            &VTM[..7],
            &[0, 0, 0, 1, 0, 0x61, 0x42],
            &VTM[7..FIRST_END],
            &[0, 0, 0, 1],
            &suffix,
            &next[..7],
            &[0, 0, 0, 1, 0, 0x61, 0x4a],
            &next[7..],
            VTM,
        ]
        .concat();
        let session = open("suffix.vvc", bytes);
        let frames = assemblies(&session).unwrap().frames();
        assert_eq!(frames.len(), 7);
        for (i, frame) in frames.iter().enumerate() {
            let FrameSyntax::Vvc {
                operating_point, ..
            } = frame.syntax
            else {
                panic!("missing operating point")
            };
            assert_eq!(operating_point.htid_plus1(), u8::from(i > 0));
        }
        let start = |i: usize| {
            let id = frames[i].record;
            session
                .reference_lists(id)
                .unwrap()
                .replay_start(&session, id)
        };
        assert_eq!(start(1), Some(frames[usize::from(delayed)].record));
        assert_eq!(session.nearest_restart_before(frames[2].record), start(1));
        assert_eq!(start(2), Some(frames[0].record));
        assert_eq!(start(3), start(2));
        assert_eq!(start(4), Some(frames[4].record));
        let mut cursor = playback().video();
        for i in [1, 2, 3, 4, 5, 6, 2] {
            let picture = &expected[(i - 1) % 3];
            assert_eq!(&ready(&mut cursor, &session, i), picture);
            assert_eq!(&ready(&mut playback().video(), &session, i), picture);
        }
    }
}

#[test]
fn cancelling_filtered_vvc_tile_replay_preserves_a_cold_retry_and_its_next_picture() {
    for stream in [
        &include_bytes!("../../../codec/vvc/tests/vtm-rpr-sao-across.vvc")[..],
        &include_bytes!("../../../codec/vvc/tests/vtm-rpr-dbf-sao.vvc")[..],
    ] {
        let session = open("crossing.vvc", stream.to_vec());
        let expected = sequential(stream);
        let frames = assemblies(&session).unwrap().frames();
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|f| f.reconstruction_supported));
        let target = frames[1].record;
        let selection = VideoSelection::Picture(session.presentation().pictures()[1].id);

        // Measure an identical cold replay. Cancel at its final poll,
        // after reconstructing the filtered target, before committing
        // the cursor. This avoids tying the test to NAL or plane counts.
        let mut total = 0;
        let reference = playback()
            .video()
            .decode_selection(&session, target, selection, || {
                total += 1;
                false
            });
        assert!(matches!(reference, DecodeState::Ready(_)));
        assert!(total > 1);
        let mut cursor = playback().video();
        let mut polls = 0;
        let interrupted = cursor.decode_selection(&session, target, selection, || {
            polls += 1;
            polls >= total
        });
        assert!(matches!(interrupted, DecodeState::Undecodable { .. }));
        assert!(polls >= total);
        for i in [1, 2, 1] {
            let DecodeState::Ready(frame) = select(&mut cursor, &session, i) else {
                panic!("filtered picture {i} unavailable on retry")
            };
            assert_eq!(frame.planes, expected[i]);
            assert!(frame.picture_hash.as_ref().is_some_and(|h| h.is_verified()));
            assert!(frame.blocks.as_ref().unwrap().coding_units().is_some());
        }
    }
}
