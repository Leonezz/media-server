//! Exercise the public archive API with real serialized client records.
use std::{io::Cursor, num::NonZeroU64};

use analyzer_core::tap_archive::*;
use stream_types::{
    delivery::{LiveQueueDecision, QueueEffect, QueueFrameAction, QueueFrameRole, QueueTrigger},
    tap_archive::{Direction, MAX_LINE_BYTES, MoqDelivery, MoqDirection, MoqObject, PacketSummary},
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
    TapSummary::TransportUnit {
        id,
        direction: Direction::Rx,
        bytes: 12,
        packet: PacketSummary::Rtp {
            ssrc: 11,
            payload_type: 96,
            seq: 17,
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
    let rows = || {
        [
            (
                1,
                TapSummary::FrameDelivery {
                    frame_seq: 0,
                    submission: Some(1),
                    step: DeliveryStep::Submitted,
                },
            ),
            (
                1,
                TapSummary::FrameDelivery {
                    frame_seq: 0,
                    submission: Some(1),
                    step: DeliveryStep::Flushed,
                },
            ),
            (2, lineage()),
        ]
    };
    let frame = TapSelection::Session(id(1), TapFocus::Frame(0));
    let archive = parse(&encode(rows())).unwrap();
    for view in archive.select(frame) {
        assert!(matches!(
            view.delivery_peer,
            Some(DeliveryPeer::Recorded { .. })
        ));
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
            event_seq: id(4),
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
fn moq_objects_define_units_in_the_same_namespace_as_transport_events() {
    let moq = TapSummary::MoqObject {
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
    };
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
