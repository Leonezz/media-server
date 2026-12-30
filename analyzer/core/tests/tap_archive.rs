//! Exercise the public archive API with real serialized client records.
use std::{io::Cursor, num::NonZeroU64};

use analyzer_core::tap_archive::*;
use stream_types::{
    delivery::{LiveQueueDecision, QueueEffect, QueueFrameAction, QueueFrameRole, QueueTrigger},
    rtp::{MediaKind, RtpAdmission, RtpMapSource, RtpPayload, RtpRtx, RtpTrackConfig, RtxSkip},
    tap_archive::{
        Direction, MAX_LINE_BYTES, MoqDelivery, MoqDirection, MoqObject, PacketSummary, RtpSource,
    },
};

fn id(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

fn encode(rows: impl IntoIterator<Item = (u64, TapSummary)>) -> Vec<u8> {
    let mut data = Vec::new();
    for (i, (session, summary)) in rows.into_iter().enumerate() {
        serde_json::to_writer(
            &mut data,
            &TapRecord {
                tap_version: TAP_VERSION,
                event_seq: id(i as u64 + 1),
                session_id: id(session),
                session_role: SessionRole::Pull,
                unix_ms: u64::MAX,
                elapsed_ms: 0,
                summary,
            },
        )
        .unwrap();
        data.push(b'\n');
    }
    data
}

fn parse(data: &[u8]) -> Result<TapArchive, TapArchiveError> {
    TapArchive::read(data, TapLimits::default())
}

fn unit(id: u64) -> TapSummary {
    rtp(id, Direction::Rx, 96, 17)
}

fn rtp(id: u64, direction: Direction, payload_type: u8, seq: u16) -> TapSummary {
    TapSummary::TransportUnit {
        id,
        direction,
        bytes: 12,
        packet: PacketSummary::Rtp {
            ssrc: 11,
            payload_type,
            seq,
            timestamp: 0,
            marker: false,
            is_rtx: false,
        },
    }
}

fn lineage() -> TapSummary {
    TapSummary::FrameLineage {
        frame_seq: 0,
        units: 3,
        unit_ids: Box::new([0, u64::MAX, 0]),
        unit_status: UnitStatus::Recorded,
        missing_fragments: 0,
        is_keyframe: false,
    }
}

#[test]
fn indexes_typed_roles_without_crossing_sessions_or_collapsing_the_original_units() {
    let gap = |unit| {
        serde_json::from_value(serde_json::json!({
            "event":"SequenceGap", "unit":unit, "track_key":1, "media_ssrc":11,
            "generation":0, "expected_seq":1, "actual_seq":3
        }))
        .unwrap()
    };
    let queue = TapSummary::LiveQueue(LiveQueueDecision {
        trigger: QueueTrigger::Offer { frame_seq: 0 },
        effect: QueueEffect::Frame {
            frame: 0,
            action: QueueFrameAction::HeaderScheduled,
        },
    });
    let data = encode([
        (1, lineage()),
        (2, unit(u64::MAX)),
        (1, unit(0)),
        (1, gap(0)),
        (1, gap(99)),
        (1, queue),
        (2, lineage()),
    ]);
    let archive = parse(&data).unwrap();
    let query = |focus| archive.select(TapSelection::Session(id(1), focus));
    let units: Vec<_> = query(TapFocus::Unit(0)).collect();
    assert_eq!(units.len(), 4);
    assert_eq!(units[0].record.summary, lineage());
    assert_eq!(units[0].missing_unit_ids, [u64::MAX]);
    assert_eq!(units[3].missing_unit_ids, [99]);
    assert_eq!(
        units
            .iter()
            .map(|view| view.unit_role.unwrap())
            .collect::<Vec<_>>(),
        [
            UnitRole::Contribution,
            UnitRole::Transport,
            UnitRole::InputAndGeneration,
            UnitRole::Generation,
        ]
    );
    assert_eq!(
        query(TapFocus::Unit(99)).next().unwrap().unit_role,
        Some(UnitRole::Input)
    );
    let frame: Vec<_> = query(TapFocus::Frame(0)).collect();
    assert_eq!(frame.len(), 2);
    assert_eq!(
        frame[1].queue_frame_role,
        Some(QueueFrameRole::TriggerAndSubject)
    );
    assert_eq!(frame[1].frame_sources.len(), 1);
    assert_eq!(
        frame[1].frame_sources[0].origin,
        FrameOrigin::Observed {
            event_seq: id(1),
            unit_status: UnitStatus::Recorded,
            missing_unit_refs: 1,
        }
    );
    assert!(frame[1].missing_event());
    assert_eq!(query(TapFocus::Timeline).len(), 5);
    assert_eq!(query(TapFocus::Event(id(2))).len(), 0);
    assert_eq!(query(TapFocus::Event(id(u64::MAX))).len(), 0);
    assert_eq!(
        query(TapFocus::Event(id(6)))
            .next()
            .unwrap()
            .record
            .event_seq,
        id(6)
    );
}

#[test]
fn pairs_only_the_same_submission_and_rejects_conflicting_receipts() {
    use DeliveryStep::*;
    let delivery = |frame_seq, number, step| TapSummary::FrameDelivery {
        frame_seq,
        submission: Some(number),
        step,
    };
    let data = encode([
        (1, delivery(0, 1, Submitted)),
        (2, delivery(0, 1, FlushCancelled)),
        (1, delivery(0, 1, FlushFailed)),
        (1, delivery(0, 2, Submitted)),
    ]);
    let archive = parse(&data).unwrap();
    assert_eq!(
        archive
            .select(TapSelection::Archive)
            .map(|r| r.delivery_peer.unwrap())
            .collect::<Vec<_>>(),
        [
            DeliveryPeer::Recorded { event_seq: id(3) },
            DeliveryPeer::MissingSubmission,
            DeliveryPeer::Recorded { event_seq: id(1) },
            DeliveryPeer::MissingOutcome,
        ]
    );
    for row in [delivery(0, 1, Submitted), delivery(9, 1, Flushed)] {
        assert!(matches!(
            parse(&encode([(1, delivery(0, 1, Submitted)), (1, row)])),
            Err(TapArchiveError::Submission { line: 2 })
        ));
    }
    assert!(matches!(
        parse(&encode([
            (1, delivery(0, 1, Flushed)),
            (1, delivery(0, 1, FlushCancelled))
        ])),
        Err(TapArchiveError::Submission { line: 2 })
    ));
}

#[test]
fn neither_replay_nor_receipts_create_lineage_and_late_lineage_is_not_lost() {
    let delivery = |submission, step| {
        (
            1,
            TapSummary::FrameDelivery {
                frame_seq: 0,
                submission: Some(submission),
                step,
            },
        )
    };
    let rows = || {
        [
            delivery(1, DeliveryStep::Submitted),
            delivery(1, DeliveryStep::Flushed),
            (2, lineage()),
            delivery(2, DeliveryStep::Submitted),
            delivery(2, DeliveryStep::Flushed),
        ]
    };
    let frame = TapSelection::Session(id(1), TapFocus::Frame(0));
    let archive = parse(&encode(rows())).unwrap();
    assert_eq!(archive.select(frame).len(), 4);
    for (view, peer) in archive.select(frame).zip([2, 1, 5, 4]) {
        assert_eq!(
            view.delivery_peer,
            Some(DeliveryPeer::Recorded {
                event_seq: id(peer)
            })
        );
        assert_eq!(view.frame_sources[0].origin, FrameOrigin::Unknown);
        assert_eq!(view.unit_statuses().next(), Some(UnitStatus::Unknown));
        assert!(view.missing_event());
    }
    let archive = parse(&encode(rows().into_iter().chain([
        (1, lineage()),
        (1, unit(0)),
        (1, unit(u64::MAX)),
    ])))
    .unwrap();
    let view = archive.select(frame).next().unwrap();
    assert_eq!(
        view.frame_sources[0].origin,
        FrameOrigin::Observed {
            event_seq: id(6),
            unit_status: UnitStatus::Recorded,
            missing_unit_refs: 0,
        }
    );
    assert!(!view.missing_event());
    let archive = parse(&encode(
        rows().into_iter().chain([(1, lineage()), (1, lineage())]),
    ))
    .unwrap();
    assert_eq!(
        archive.select(frame).next().unwrap().frame_sources[0].origin,
        FrameOrigin::Ambiguous
    );
}

#[test]
fn conflicting_lineage_is_visible_on_each_candidate_even_without_delivery_events() {
    let claim = |unit| TapSummary::FrameLineage {
        frame_seq: 0,
        units: 1,
        unit_ids: Box::new([unit]),
        unit_status: UnitStatus::Recorded,
        missing_fragments: 0,
        is_keyframe: false,
    };
    let archive = parse(&encode([
        (1, claim(0)),
        (2, claim(0)),
        (1, unit(0)),
        (1, unit(1)),
        (1, claim(1)),
        (2, unit(0)),
    ]))
    .unwrap();
    let select = |session, focus| archive.select(TapSelection::Session(id(session), focus));
    let frame = select(1, TapFocus::Frame(0));
    assert_eq!(frame.len(), 2);
    for view in frame.chain(select(1, TapFocus::Event(id(1)))) {
        assert_eq!(view.frame_sources.len(), 1);
        assert_eq!(view.frame_sources[0].origin, FrameOrigin::Ambiguous);
        assert!(view.unit_statuses().any(|s| s == UnitStatus::Unknown));
        assert!(!view.missing_event());
    }
    let unique = select(2, TapFocus::Frame(0)).next().unwrap();
    assert!(unique.frame_sources.is_empty());
    assert_eq!(
        unique.unit_statuses().collect::<Vec<_>>(),
        [UnitStatus::Recorded]
    );
}

fn sdp(n: u64) -> TapSummary {
    TapSummary::Sdp {
        negotiation: Some(RtpNegotiationId(n)),
        direction: Direction::Rx,
        bytes: 144,
    }
}

fn config(n: u64, track_key: u64, media_index: usize) -> TapSummary {
    TapSummary::RtpTrackConfigured(track(n, track_key, media_index))
}

fn track(n: u64, track_key: u64, media_index: usize) -> RtpTrackConfig<MediaKind> {
    RtpTrackConfig {
        negotiation: RtpNegotiationId(n),
        track_key,
        media_index,
        primary: RtpPayload {
            payload_type: 96,
            format_index: 0,
            rtpmap: RtpMapSource::Attribute(1),
            fmtp_index: Some(2),
        },
        codec: MediaKind::Video,
        clock_rate: 90_000,
        channels: None,
        initial_config: true,
        rtx: None,
    }
}

fn decision(n: Option<u64>, track_key: u64, unit: u64) -> TapSummary {
    admission(n, track_key, unit, Some(unit), 17)
}

fn admission(
    n: Option<u64>,
    track_key: u64,
    unit: u64,
    generation: Option<u64>,
    seq: u16,
) -> TapSummary {
    TapSummary::RtpAdmission {
        source: RtpSource {
            unit,
            negotiation: n.map(RtpNegotiationId),
            track_key,
            media_ssrc: Some(11),
            generation,
        },
        seq,
        decision: RtpAdmission::Accepted,
    }
}

#[test]
fn receive_decisions_require_inbound_rtp_for_both_input_and_window_origin() {
    let tx = rtp(0, Direction::Tx, 96, 17);
    let rtcp = TapSummary::TransportUnit {
        id: 0,
        direction: Direction::Rx,
        bytes: 8,
        packet: PacketSummary::Rtcp,
    };
    for invalid in [tx, rtcp, moq_object()] {
        for input in [0, 1] {
            let event = admission(Some(1), 0, input, Some(0), 17);
            for [first, second] in [[event.clone(), invalid.clone()], [invalid.clone(), event]] {
                assert!(matches!(
                    parse(&encode([(1, first), (1, second)])),
                    Err(TapArchiveError::RtpTransport { line: 2 })
                ));
            }
        }
    }
}

#[test]
fn an_rtp_unit_cannot_belong_to_two_receivers_even_as_a_window_origin() {
    for (n, track) in [(1, 1), (2, 0)] {
        for input in [0, 1] {
            let conflicting = admission(Some(n), track, input, Some(0), 17);
            let data = encode([(1, unit(0)), (1, decision(Some(1), 0, 0)), (1, conflicting)]);
            assert!(matches!(
                parse(&data),
                Err(TapArchiveError::RtpReceiver { line: 3 })
            ));
        }
    }
}

#[test]
fn an_opus_red_unit_can_admit_multiple_sequences_without_binding_an_unknown_negotiation() {
    let mut audio = track(1, 0, 0);
    audio.codec = MediaKind::Audio;
    audio.clock_rate = 48_000;
    audio.channels = Some(2);
    let archive = parse(&encode([
        (1, sdp(1)),
        (1, TapSummary::RtpTrackConfigured(audio)),
        (1, admission(None, 0, 0, None, 15)),
        (1, admission(Some(1), 0, 0, Some(0), 16)),
        (1, admission(Some(1), 0, 0, Some(0), 17)),
        (1, rtp(0, Direction::Rx, 120, 17)),
    ]))
    .unwrap();
    let mut unit = archive.select(TapSelection::Session(id(1), TapFocus::Unit(0)));
    assert_eq!(unit.len(), 4);
    assert!(unit.next().unwrap().unknown_configuration());
    assert!(unit.all(|view| !view.unknown_configuration() && !view.missing_event()));
}

fn rtx_config() -> TapSummary {
    let mut video = track(1, 0, 0);
    video.rtx = Some(RtpRtx {
        payload: RtpPayload {
            payload_type: 97,
            format_index: 1,
            rtpmap: RtpMapSource::Attribute(3),
            fmtp_index: Some(4),
        },
        apt: video.primary.payload_type,
        rtx_time_ms: None,
    });
    TapSummary::RtpTrackConfigured(video)
}

fn repair(negotiation: Option<u64>, skipped: bool) -> TapSummary {
    let source = RtpSource {
        unit: 1,
        negotiation: negotiation.map(RtpNegotiationId),
        track_key: 0,
        media_ssrc: (!skipped).then_some(11),
        generation: (!skipped).then_some(0),
    };
    if skipped {
        TapSummary::RtxSkipped {
            source,
            rtx_ssrc: 77,
            rtx_seq: 44,
            reason: RtxSkip::Malformed,
        }
    } else {
        TapSummary::RtxRecovered {
            source,
            rtx_ssrc: 77,
            rtx_seq: 44,
            recovered_seq: 18,
            repaired_gap: true,
        }
    }
}

fn repair_packet(ssrc: u32, seq: u16, payload_type: u8, is_rtx: bool) -> TapSummary {
    TapSummary::TransportUnit {
        id: 1,
        direction: Direction::Rx,
        bytes: 16,
        packet: PacketSummary::Rtp {
            ssrc,
            payload_type,
            seq,
            timestamp: 0,
            marker: false,
            is_rtx,
        },
    }
}

#[test]
fn explicit_rtx_headers_must_agree_with_the_input_in_either_order_even_without_a_config() {
    for skipped in [true, false] {
        for packet in [
            unit(1),
            repair_packet(77, 44, 97, false),
            repair_packet(11, 44, 97, true),
            repair_packet(77, 18, 97, true),
        ] {
            let mut rows = [(1, repair(None, skipped)), (1, packet)];
            for _ in 0..2 {
                assert!(matches!(
                    parse(&encode(rows.clone())),
                    Err(TapArchiveError::RtpTransport { line: 2 })
                ));
                rows.reverse();
            }
        }
        let mut rows = [
            (1, repair(None, skipped)),
            (1, repair_packet(77, 44, 97, true)),
        ];
        for _ in 0..2 {
            let archive = parse(&encode(rows.clone())).unwrap();
            let view = archive
                .select(TapSelection::Session(id(1), TapFocus::Unit(1)))
                .find(|view| view.unit_role == Some(UnitRole::Input))
                .unwrap();
            assert!(view.unknown_configuration());
            assert_eq!(
                view.missing_unit_ids,
                if skipped { vec![] } else { vec![0] }
            );
            rows.reverse();
        }
    }
}

#[test]
fn pending_rtx_claims_cannot_disagree_about_the_same_missing_packet() {
    let mut other = repair(None, false);
    let TapSummary::RtxRecovered { rtx_seq, .. } = &mut other else {
        unreachable!()
    };
    *rtx_seq += 1;
    assert!(matches!(
        parse(&encode([(1, repair(None, false)), (1, other)])),
        Err(TapArchiveError::RtpTransport { line: 2 })
    ));
}

#[test]
fn rtx_input_has_one_disposition_and_one_original_sequence_in_any_order() {
    let mut recovered = repair(Some(1), false);
    let TapSummary::RtxRecovered { source, .. } = &mut recovered else {
        unreachable!()
    };
    source.generation = Some(source.unit);
    let gap = TapSummary::SequenceGap {
        source: *source,
        expected_seq: 18,
        actual_seq: 20,
    };
    let skipped = repair(Some(1), true);
    let mut different_osn = recovered.clone();
    let TapSummary::RtxRecovered { recovered_seq, .. } = &mut different_osn else {
        unreachable!()
    };
    *recovered_seq = 19;
    let accepted = |seq| admission(Some(1), 0, 1, Some(1), seq);
    let packet = repair_packet(77, 44, 97, true);
    for (first, second) in [
        (recovered.clone(), skipped.clone()),
        (recovered.clone(), different_osn),
        (recovered.clone(), accepted(44)),
        (recovered.clone(), gap),
        (skipped, accepted(18)),
        (accepted(18), accepted(19)),
    ] {
        let mut rows = [(1, first), (1, second), (1, packet.clone())];
        for _ in 0..2 {
            for _ in 0..3 {
                assert!(matches!(
                    parse(&encode(rows.clone())),
                    Err(TapArchiveError::RtpTransport { .. })
                ));
                rows.rotate_left(1);
            }
            rows.reverse();
        }
    }
    // A recovery can begin a new generation. Later references to that
    // generation describe the other packet's sequence, not this RTX input.
    let mut rows = [(1, recovered), (1, accepted(18)), (1, packet)];
    for _ in 0..2 {
        for _ in 0..3 {
            let events = rows
                .clone()
                .into_iter()
                .chain([(1, admission(Some(1), 0, 2, Some(1), 19))]);
            parse(&encode(events)).unwrap();
            rows.rotate_left(1);
        }
        rows.reverse();
    }
}

#[test]
fn an_rtx_datagram_cannot_bypass_the_mapping_when_only_its_admission_was_captured() {
    let packet = repair_packet(77, 44, 97, true);
    let admitted = admission(Some(1), 0, 1, Some(1), 18);
    for [first, second] in [
        [packet.clone(), admitted.clone()],
        [admitted.clone(), packet.clone()],
    ] {
        assert!(matches!(
            parse(&encode([(1, config(1, 0, 0)), (1, first), (1, second)])),
            Err(TapArchiveError::RtpReceiver { line: 3 })
        ));
    }
    let archive = parse(&encode([
        (1, admitted),
        (1, packet),
        (1, config(2, 0, 0)),
        (2, config(1, 0, 0)),
        (1, rtx_config()),
    ]))
    .unwrap();
    let input = archive.select(TapSelection::Archive).next().unwrap();
    assert_eq!(
        input.rtp_binding,
        Some(RtpBinding::Bound {
            remote_sdp_event_seq: None,
            config_event_seq: id(5)
        })
    );
    assert!(input.missing_unit_ids.is_empty());
}

#[test]
fn rtx_claims_and_payload_types_must_agree_with_the_selected_track_in_any_order() {
    for skipped in [true, false] {
        let claim = repair(Some(1), skipped);
        for [first, second] in [
            [config(1, 0, 0), claim.clone()],
            [claim.clone(), config(1, 0, 0)],
        ] {
            assert!(matches!(
                parse(&encode([(1, first), (1, second)])),
                Err(TapArchiveError::RtpReceiver { line: 2 })
            ));
        }
        for pt in [96, 97, 98] {
            let mut rows = [
                (1, rtx_config()),
                (1, claim.clone()),
                (1, repair_packet(77, 44, pt, true)),
            ];
            for _ in 0..2 {
                for _ in 0..3 {
                    let result = parse(&encode(rows.clone()));
                    if pt == 97 {
                        let archive = result.unwrap();
                        let mut events = archive.select(TapSelection::Archive);
                        assert!(events.any(|event| matches!(
                            event.rtp_binding,
                            Some(RtpBinding::Bound { .. })
                        )));
                    } else {
                        assert!(matches!(
                            result,
                            Err(TapArchiveError::RtpReceiver { line: 3 })
                        ));
                    }
                    rows.rotate_left(1);
                }
                rows.reverse();
            }
        }
    }
}

#[test]
fn late_rtx_and_fec_inputs_do_not_require_outer_header_equality_or_invent_contributions() {
    let accepted = |unit, seq| admission(Some(1), 0, unit, Some(0), seq);
    let rows = [
        (1, sdp(1)),
        (1, rtx_config()),
        (1, accepted(0, 17)),
        (1, accepted(2, 19)),
        (1, repair(Some(1), false)),
        (1, accepted(1, 18)),
        (2, decision(Some(2), 1, 0)),
        (1, unit(0)),
        (1, repair_packet(77, 44, 97, true)),
        (1, rtp(2, Direction::Rx, 96, 19)),
        // A parity input can trigger a reconstruction with no single
        // physical contributor. Only the producer can assert membership.
        (1, rtp(3, Direction::Rx, 119, 20)),
        (
            1,
            TapSummary::FrameLineage {
                frame_seq: 9,
                units: 0,
                unit_ids: Box::new([]),
                unit_status: UnitStatus::Unknown,
                missing_fragments: 0,
                is_keyframe: false,
            },
        ),
    ];
    let archive = parse(&encode(rows)).unwrap();
    let select = |session, focus| archive.select(TapSelection::Session(id(session), focus));
    let mut generation = select(1, TapFocus::Unit(0));
    assert_eq!(generation.len(), 5);
    assert!(generation.all(|row| !row.missing_event()));
    assert_eq!(select(1, TapFocus::Unit(3)).len(), 1);
    let frame = select(1, TapFocus::Frame(9)).next().unwrap();
    assert_eq!(frame.unit_statuses().next(), Some(UnitStatus::Unknown));
    let missing = select(2, TapFocus::Unit(0)).next().unwrap();
    assert_eq!(missing.missing_unit_ids, [0]);
}

#[test]
fn negotiation_track_and_session_are_required_even_for_identical_rtp_headers() {
    let data = encode([
        (1, sdp(1)),
        (2, sdp(1)),
        (1, config(1, 0, 0)),
        (2, config(1, 0, 1)),
        (1, unit(0)),
        (2, unit(0)),
        (1, decision(Some(1), 0, 0)),
        (2, decision(Some(1), 0, 0)),
        (1, unit(1)),
        (1, decision(Some(1), 0, 1)),
        (1, config(1, 1, 2)),
        (1, sdp(2)),
        (1, config(2, 0, 3)),
        (1, unit(2)),
        (1, decision(Some(2), 0, 2)),
    ]);
    let archive = parse(&data).unwrap();
    let select = |session, n, track_key| {
        archive.select(TapSelection::Session(
            id(session),
            TapFocus::Negotiation {
                id: RtpNegotiationId(n),
                track_key,
            },
        ))
    };
    assert_eq!(
        select(1, 1, None)
            .map(|r| r.record.event_seq.get())
            .collect::<Vec<_>>(),
        [1, 3, 7, 10, 11]
    );
    let track = select(1, 1, Some(0)).collect::<Vec<_>>();
    assert_eq!(track.len(), 3);
    assert_eq!(
        track[0].rtp_binding,
        Some(RtpBinding::Configured {
            remote_sdp_event_seq: Some(id(1)),
            recorded_decisions: 2,
        })
    );
    for view in &track[1..] {
        assert_eq!(
            view.rtp_binding,
            Some(RtpBinding::Bound {
                remote_sdp_event_seq: Some(id(1)),
                config_event_seq: id(3),
            })
        );
        assert!(!view.missing_event());
        assert!(view.frame_sources.is_empty());
    }
    for (session, n, remote, config) in [(2, 1, 2, 4), (1, 2, 12, 13)] {
        assert_eq!(
            select(session, n, Some(0)).last().unwrap().rtp_binding,
            Some(RtpBinding::Bound {
                remote_sdp_event_seq: Some(id(remote)),
                config_event_seq: id(config),
            })
        );
    }
}

#[test]
fn failed_negotiations_unbound_inputs_and_receivers_without_signaling_remain_distinct() {
    let data = encode([
        (1, sdp(1)),
        (1, config(1, 0, 0)),
        (1, sdp(2)),
        (1, unit(0)),
        (1, decision(Some(2), 0, 0)),
        (1, unit(1)),
        (1, decision(None, 0, 1)),
        (1, unit(2)),
        (1, decision(Some(1), 1, 2)),
        (1, config(3, 0, 2)),
        (1, unit(3)),
        (1, decision(Some(3), 0, 3)),
        (
            1,
            TapSummary::Sdp {
                direction: Direction::Tx,
                negotiation: None,
                bytes: 35,
            },
        ),
    ]);
    let archive = parse(&data).unwrap();
    let event = |seq| {
        archive
            .select(TapSelection::Session(id(1), TapFocus::Event(id(seq))))
            .next()
            .unwrap()
    };
    assert_eq!(
        event(3).rtp_binding,
        Some(RtpBinding::Description {
            recorded_configs: 0
        })
    );
    for (seq, remote) in [(5, Some(id(3))), (7, None), (9, Some(id(1)))] {
        assert_eq!(
            event(seq).rtp_binding,
            Some(RtpBinding::Unknown {
                remote_sdp_event_seq: remote
            })
        );
        assert!(event(seq).unknown_configuration());
    }
    assert!(event(3).unknown_configuration());
    assert_eq!(
        event(12).rtp_binding,
        Some(RtpBinding::Bound {
            remote_sdp_event_seq: None,
            config_event_seq: id(10),
        })
    );
    assert!(event(12).missing_event());
    assert!(!event(12).unknown_configuration());
    assert!(event(13).rtp_binding.is_none());
    assert_eq!(
        archive
            .select(TapSelection::Session(
                id(1),
                TapFocus::Negotiation {
                    id: RtpNegotiationId(1),
                    track_key: Some(0)
                }
            ))
            .len(),
        1
    );
}

#[test]
fn duplicate_or_contradictory_negotiation_owners_are_rejected_and_indexes_charge_links() {
    for duplicate in [config(1, 0, 0), config(1, 0, 1)] {
        assert!(matches!(
            parse(&encode([(1, config(1, 0, 0)), (1, duplicate)])),
            Err(TapArchiveError::DuplicateTrack { line: 2 })
        ));
    }
    let tx = TapSummary::Sdp {
        direction: Direction::Tx,
        negotiation: Some(RtpNegotiationId(1)),
        bytes: 144,
    };
    for duplicate in [sdp(1), tx] {
        assert!(matches!(
            parse(&encode([(1, sdp(1)), (1, duplicate)])),
            Err(TapArchiveError::RemoteDescription { line: 2 })
        ));
    }
    let data = encode([
        (1, sdp(0)),
        (1, config(0, 0, 0)),
        (1, decision(Some(0), 0, 0)),
    ]);
    // One description link, two configuration links, two decision links and one unit.
    let limits = TapLimits {
        max_links: 6,
        ..TapLimits::default()
    };
    TapArchive::read(data.as_slice(), limits).unwrap();
    assert!(matches!(
        TapArchive::read(
            data.as_slice(),
            TapLimits {
                max_links: 5,
                ..limits
            }
        ),
        Err(TapArchiveError::Limit {
            line: 3,
            limit: TapLimit::Links
        })
    ));
}

fn moq_object() -> TapSummary {
    TapSummary::MoqObject {
        moq: MoqObject {
            direction: MoqDirection::Rx,
            unit_id: 0,
            delivery: MoqDelivery::Datagram,
            subscription_id: None,
            request_id: 3,
            track_alias: Some(1),
            group_id: 2,
            subgroup_id: None,
            object_id: 11,
            status: 0,
            property_bytes: 0,
            payload_bytes: 111,
        },
    }
}

#[test]
fn moq_objects_define_units_in_the_same_namespace_as_transport_events() {
    let moq = moq_object();
    let data = encode([(1, moq.clone()), (1, lineage())]);
    let archive = parse(&data).unwrap();
    let rows: Vec<_> = archive
        .select(TapSelection::Session(id(1), TapFocus::Unit(0)))
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].missing_unit_ids, [u64::MAX]);
    assert!(matches!(
        parse(&encode([(1, moq), (1, unit(0))])),
        Err(TapArchiveError::DuplicateUnit { line: 2 })
    ));
}

#[test]
fn all_budgets_accept_the_exact_boundary_and_stop_before_unbounded_input() {
    let data = encode([(1, lineage()), (2, unit(0))]);
    let limits = TapLimits {
        max_bytes: data.len(),
        max_records: 2,
        max_sessions: 2,
        max_links: 5,
    };
    TapArchive::read(data.as_slice(), limits).unwrap();
    for (limit, reduced) in [
        (
            TapLimit::Bytes,
            TapLimits {
                max_bytes: data.len() - 1,
                ..limits
            },
        ),
        (
            TapLimit::Records,
            TapLimits {
                max_records: 1,
                ..limits
            },
        ),
        (
            TapLimit::Sessions,
            TapLimits {
                max_sessions: 1,
                ..limits
            },
        ),
        (
            TapLimit::Links,
            TapLimits {
                max_links: 4,
                ..limits
            },
        ),
    ] {
        assert!(matches!(TapArchive::read(data.as_slice(), reduced),
            Err(TapArchiveError::Limit {line:2, limit:exceeded}) if exceeded == limit
        ));
    }
    let mut padded = encode([(1, unit(0))]);
    padded.pop();
    padded.resize(MAX_LINE_BYTES, b' ');
    padded.extend_from_slice(b"\r\n");
    parse(&padded).unwrap();
    let mut long = Cursor::new(vec![b' '; MAX_LINE_BYTES * 4]);
    assert!(matches!(
        TapArchive::read(&mut long, TapLimits::default()),
        Err(TapArchiveError::Limit {
            line: 1,
            limit: TapLimit::LineBytes
        })
    ));
    assert_eq!(long.position(), (MAX_LINE_BYTES + 2) as u64);
    long.set_position(0);
    assert!(matches!(
        TapArchive::read(
            &mut long,
            TapLimits {
                max_bytes: 31,
                ..limits
            }
        ),
        Err(TapArchiveError::Limit {
            line: 1,
            limit: TapLimit::Bytes
        })
    ));
    assert_eq!(long.position(), 32);
}

#[test]
fn rejects_uncommitted_rows_restarts_role_changes_and_unsupported_versions_without_echo() {
    assert!(matches!(parse(b""), Err(TapArchiveError::Empty)));
    let data = String::from_utf8(encode([(1, unit(0)), (1, unit(1))])).unwrap();
    assert!(matches!(
        parse(&data.as_bytes()[..data.len() - 1]),
        Err(TapArchiveError::Truncated { line: 2 })
    ));
    for seq in [1, 3] {
        let bad = data.replace("\"event_seq\":2", &format!("\"event_seq\":{seq}"));
        assert!(matches!(
            parse(bad.as_bytes()),
            Err(TapArchiveError::Sequence { line: 2 })
        ));
    }
    let role = data.replacen("\"pull\"", "\"push\"", 1);
    assert!(matches!(
        parse(role.as_bytes()),
        Err(TapArchiveError::Role { line: 2 })
    ));
    let unversioned = data.replace("\"tap_version\":1,", "");
    for raw in [
        unversioned,
        data.replace("\"tap_version\":1", "\"tap_version\":2"),
        data.replace("\"TransportUnit\"", "\"PRIVATE_SECRET\""),
        data.replace("\"pull\"", "\"PRIVATE_ROLE\""),
    ] {
        let err = parse(raw.as_bytes()).err().unwrap();
        assert!(matches!(err, TapArchiveError::Invalid { line: 1, .. }));
        assert!(!format!("{err:?} {err}").contains("PRIVATE"));
        assert!(std::error::Error::source(&err).is_none());
    }
}
