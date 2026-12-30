use std::time::Instant;

use analyzer_core::{
    AnalysisSession, RtpAdmission, RtpCodec, RtpDecision, RtpLookup, RtpNegotiationId,
    RtpTrackConfig, SignalingId, TransportId,
};
use client_utils::tap::{
    TapDir, TapEvent, TapQosEvent, TapRtpCodec, TapRtpMapSource, TapRtpPayload, TapRtpSource,
    TapRtpTrackConfig, TapSignalingEvent, TapUnitId,
};

/// Verify both directions against a capture with one remote description.
/// The independent media-order assertions live with each protocol fixture.
pub(super) fn bound_tracks(session: &AnalysisSession) -> Vec<(&RtpTrackConfig<RtpCodec>, usize)> {
    let q = session.queries();
    let mut descriptions = session
        .signaling
        .iter()
        .filter_map(|s| q.rtp_negotiation(s.id).map(|id| (s, id)));
    let (signal, negotiation) = descriptions.next().expect("remote SDP");
    assert!(descriptions.next().is_none());
    assert_eq!(signal.direction, "Rx");
    assert_eq!(signal.inspect_target, analyzer_inputs::targets::SDP_SESSION);
    assert_eq!(q.rtp_remote_sdp(negotiation), RtpLookup::Unique(signal.id));
    let mut expected = Vec::new();
    let mut tracks = Vec::new();
    for event in &session.transport {
        let key = match (q.rtp_track_config(event.id), q.rtp_evidence(event.id)) {
            (Some(config), None) => {
                assert_eq!(config.negotiation, negotiation);
                assert_eq!(
                    q.rtp_configuration(negotiation, config.track_key),
                    RtpLookup::Unique(event.id)
                );
                tracks.push((config, 0));
                config.track_key
            }
            (None, Some(input)) => {
                assert_eq!(input.negotiation, Some(negotiation));
                let (_, count) = tracks
                    .iter_mut()
                    .find(|(c, _)| c.track_key == input.track_key)
                    .expect("decision must refer to a committed receiver");
                if matches!(
                    input.decision,
                    RtpDecision::Admission {
                        outcome: RtpAdmission::Accepted,
                        ..
                    }
                ) {
                    *count += 1;
                    assert_eq!(q.related_packet(event.id), input.packet_id);
                    assert!(input.packet_id.and_then(|id| session.packet(id)).is_some());
                }
                input.track_key
            }
            (None, None) => continue,
            (Some(_), Some(_)) => panic!("one event cannot be both a commitment and a decision"),
        };
        expected.push((event.id, key));
    }
    for key in std::iter::once(None).chain(tracks.iter().map(|(c, _)| Some(c.track_key))) {
        let ids = q.rtp_track_events(negotiation, key).unwrap();
        assert!(
            ids.iter().eq(expected
                .iter()
                .filter_map(|(id, k)| key.is_none_or(|key| key == *k).then_some(id)))
        );
    }
    tracks.sort_by_key(|(config, _)| config.media_index);
    tracks
}

pub(crate) fn selected(id: RtpNegotiationId, media_index: usize) -> TapEvent {
    TapEvent::Qos(TapQosEvent::RtpTrackConfigured(TapRtpTrackConfig {
        negotiation: id,
        track_key: 0,
        media_index,
        primary: TapRtpPayload {
            payload_type: 0,
            format_index: 0,
            rtpmap: TapRtpMapSource::Static,
            fmtp_index: None,
        },
        codec: TapRtpCodec::Audio("PCMU"),
        clock_rate: 8_000,
        channels: Some(1),
        initial_config: true,
        rtx: None,
    }))
}

pub(crate) fn receive(negotiation: Option<RtpNegotiationId>, unit: u64) -> TapEvent {
    TapEvent::Qos(TapQosEvent::RtpAdmission {
        source: TapRtpSource {
            unit: TapUnitId(unit),
            negotiation,
            track_key: 0,
            media_ssrc: Some(77),
            generation: Some(TapUnitId(unit)),
        },
        seq: 42,
        decision: RtpAdmission::Accepted,
    })
}

pub(crate) fn description(negotiation: Option<RtpNegotiationId>, direction: TapDir) -> TapEvent {
    TapEvent::Signaling(TapSignalingEvent::Sdp {
        negotiation,
        direction,
        kind: "description",
        sdp_text: "v=0\r\ns=PRIVATE\r\n".into(),
    })
}

#[test]
fn late_and_conflicting_definitions_do_not_reassign_other_negotiations_or_snapshots() {
    use RtpLookup::{Conflict, Missing, Unique};
    let now = Instant::now();
    let mut live =
        crate::accumulator::LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
    let (a, b) = (RtpNegotiationId(7), RtpNegotiationId(8));
    // Same track key, SSRC, sequence, payload and instant. Only the producer
    // can distinguish the receiver installations. The third input is unbound.
    for event in [
        description(Some(a), TapDir::Tx),
        description(None, TapDir::Rx),
        receive(Some(a), 10),
        description(Some(b), TapDir::Rx),
        selected(b, 1),
        receive(Some(b), 11),
        receive(None, 12),
    ] {
        live.push_tap_event(now, event);
    }
    let first = live.snapshot().unwrap();
    let q = first.queries();
    assert_eq!(q.rtp_negotiation(SignalingId(0)), None);
    assert_eq!(q.rtp_negotiation(SignalingId(1)), None);
    assert_eq!(q.rtp_remote_sdp(a), Missing);
    assert_eq!(q.rtp_configuration(a, 0), Missing);
    assert_eq!(q.rtp_evidence(TransportId(0)).unwrap().negotiation, Some(a));
    assert_eq!(q.rtp_evidence(TransportId(3)).unwrap().negotiation, None);
    assert!(
        q.rtp_track_events(a, Some(0))
            .unwrap()
            .iter()
            .eq(&[TransportId(0)])
    );
    assert!(q.rtp_track_events(a, Some(1)).is_none());

    live.push_tap_event(now, selected(a, 2));
    let bound = live.snapshot().unwrap();
    assert_eq!(bound.append_base_revision(), None);
    assert_eq!(bound.queries().rtp_remote_sdp(a), Missing);
    assert_eq!(
        bound.queries().rtp_configuration(a, 0),
        Unique(TransportId(4))
    );
    live.push_tap_event(now, description(Some(a), TapDir::Rx));
    let linked = live.snapshot().unwrap();
    assert_eq!(linked.append_base_revision(), None);

    live.push_tap_event(now, selected(a, 3));
    live.push_tap_event(now, description(Some(a), TapDir::Rx));
    let ambiguous = live.snapshot().unwrap();
    assert_eq!(ambiguous.append_base_revision(), None);
    let q = ambiguous.queries();
    assert_eq!(q.rtp_remote_sdp(a), Conflict);
    assert_eq!(q.rtp_configuration(a, 0), Conflict);
    assert!(q.rtp_track_events(a, None).unwrap().iter().eq(&[
        TransportId(0),
        TransportId(4),
        TransportId(5)
    ]));
    for (event, position) in [(4, 2), (5, 3)] {
        let config = q.rtp_track_config(TransportId(event)).unwrap();
        assert_eq!(config.media_index, position);
        assert_eq!(config.primary.rtpmap, TapRtpMapSource::Static);
        assert_eq!(q.rtp_negotiation(SignalingId(event - 1)), Some(a));
    }
    assert_eq!(first.queries().rtp_configuration(a, 0), Missing);
    assert_eq!(bound.queries().rtp_remote_sdp(a), Missing);
    assert_eq!(linked.queries().rtp_remote_sdp(a), Unique(SignalingId(3)));
    assert_eq!(
        linked.queries().rtp_configuration(a, 0),
        Unique(TransportId(4))
    );
    for snapshot in [&first, &bound, &linked, &ambiguous] {
        let q = snapshot.queries();
        assert_eq!(q.rtp_remote_sdp(b), Unique(SignalingId(2)));
        assert_eq!(q.rtp_configuration(b, 0), Unique(TransportId(1)));
        assert!(
            q.rtp_track_events(b, Some(0))
                .unwrap()
                .iter()
                .eq(&[TransportId(1), TransportId(2)])
        );
        let export = serde_json::json!({
            "signal": snapshot.signaling_event(SignalingId(2)),
            "remote": q.rtp_remote_sdp(b),
            "commit": q.rtp_track_config(TransportId(1)),
            "decision": q.rtp_evidence(TransportId(2)),
        });
        assert_eq!(
            export["remote"],
            serde_json::json!({"state":"unique","id":2})
        );
        assert_eq!(
            export["commit"]["codec"],
            serde_json::json!({"media":"audio","name":"PCMU"})
        );
        assert_eq!(export["decision"]["negotiation"], 8);
        assert!(!export.to_string().contains("PRIVATE"));
    }
}
