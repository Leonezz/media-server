use std::time::{Duration, Instant};

use analyzer_inputs::{
    EntityAnchor, FrameKind, export_doctor_json, export_doctor_markdown, inspect_lineage_node,
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use http_server::server::HttpServer;
use media_core::MediaFrame;
use observability::ObservabilityHub;
use server_utils::auth::AdmissionService;
use stream_center::{
    events::PublishRequest, stream_center::StreamCenter, stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio::{net::TcpListener, time::sleep};
use tokio_util::{bytes::Bytes, sync::CancellationToken};
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};
use wire_codec::WireDecode;

use crate::{CaptureOptions, LiveCaptureError, LiveCaptureHandle};

pub(super) fn h264_config_and_idr() -> (MediaFrame, MediaFrame) {
    let sps = NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let parsed_sps = Sps::try_from(&sps).unwrap();
    let parsed_pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&parsed_sps, &parsed_pps)).unwrap();

    let cfg = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        layer_id: None,
        config: Box::new(VideoConfig::from(avcc)),
    };
    let idr_nal = NalUnit::decode_exact(Bytes::from_static(&[
        0x65, 0x88, 0x84, 0x00, 0x10, 0x20, 0x30,
    ]))
    .unwrap();
    let idr = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(0),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![idr_nal],
        },
    };
    (cfg, idr)
}

#[test]
fn rtp_evidence_links_only_exact_units_and_survives_out_of_order_snapshots() {
    use analyzer_inputs::{FrameId, PacketId, RtpAdmission, RtpDecision, TransportId};
    use client_utils::tap::{
        RtpWireTransport, TapDir, TapEvent, TapQosEvent, TapRtpAdmission, TapRtpSource,
        TapTransportKind, TapUnitId,
    };

    let now = Instant::now();
    let mut acc = crate::accumulator::LiveSessionAccumulator::new(
        "rtp",
        analyzer_inputs::protocols::WHEP.input_format(),
    );
    let packet = |unit, seq, is_rtx| TapEvent::TransportUnit {
        id: TapUnitId(unit),
        direction: TapDir::Rx,
        kind: TapTransportKind::Rtp {
            transport: RtpWireTransport::TcpInterleaved { channel: 0 },
            ssrc: if is_rtx { 8 } else { 7 },
            payload_type: if is_rtx { 97 } else { 96 },
            seq,
            timestamp: 100,
            marker: false,
            is_rtx,
        },
        payload: Bytes::from_static(b"PRIVATE_MEDIA"),
    };
    let source = |unit| TapRtpSource {
        negotiation: None,
        unit: TapUnitId(unit),
        track_key: 1,
        media_ssrc: Some(7),
        generation: Some(TapUnitId(40)),
    };
    acc.push_tap_event(now, packet(40, 10, false));
    acc.push_tap_event(now, packet(41, 12, false));
    acc.push_tap_event(
        now,
        TapEvent::Qos(TapQosEvent::SequenceGap {
            source: source(41),
            expected_seq: 11,
            actual_seq: 12,
        }),
    );
    // Both decapsulations carry the same media OSN and header timestamp.
    // The admitted datagram arrives in the accumulator after the first snapshot.
    for (unit, rtx_seq, decision) in [
        (42, 50, TapRtpAdmission::Accepted),
        (43, 51, TapRtpAdmission::BehindWindow),
    ] {
        acc.push_tap_event(
            now,
            TapEvent::Qos(TapQosEvent::RtxRecovered {
                source: source(unit),
                rtx_ssrc: 8,
                rtx_seq,
                recovered_seq: 11,
                repaired_gap: unit == 42,
            }),
        );
        acc.push_tap_event(
            now,
            TapEvent::Qos(TapQosEvent::RtpAdmission {
                source: source(unit),
                seq: 11,
                decision,
            }),
        );
    }
    acc.push_tap_event(now, packet(43, 51, true));
    let before = acc.snapshot().unwrap();
    assert_eq!(
        before.queries().related_packet(TransportId(0)),
        Some(PacketId(1))
    );
    assert_eq!(before.queries().related_packet(TransportId(1)), None);
    assert_eq!(
        before.queries().related_packet(TransportId(3)),
        Some(PacketId(2))
    );
    assert!(before.frames.is_empty());
    assert!(
        before
            .transport
            .iter()
            .all(|event| event.wire_len().is_none() && !event.summary.contains("PRIVATE"))
    );
    acc.push_tap_event(now, packet(42, 50, true));
    let admitted = acc.snapshot().unwrap();
    assert_eq!(before.queries().related_packet(TransportId(1)), None);
    assert_eq!(admitted.append_base_revision(), None);
    assert!(admitted.packets.iter().all(|p| p.frame_id.is_none()));
    for id in [TransportId(1), TransportId(2)] {
        assert!(before.transport_packet_ranges(id).next().is_none());
        assert!(
            admitted
                .transport_packet_ranges(id)
                .eq(std::iter::once(3..4))
        );
    }
    let recovered = admitted.queries().rtp_evidence(TransportId(1)).unwrap();
    assert_eq!(
        (recovered.unit, recovered.track_key, recovered.generation),
        (42, 1, Some(40))
    );
    assert_eq!(
        recovered.decision,
        RtpDecision::RtxRecovered {
            rtx_ssrc: 8,
            rtx_seq: 50,
            recovered_seq: 11,
            repaired_gap: true,
        }
    );
    assert_eq!(
        admitted
            .queries()
            .rtp_evidence(TransportId(4))
            .unwrap()
            .decision,
        RtpDecision::Admission {
            seq: 11,
            outcome: RtpAdmission::BehindWindow
        }
    );
    // Reassembly can succeed and the sink still fail after accepting the
    // frame. The duplicate repair must have no path to that delivery.
    let delivery = |submission, step| {
        TapEvent::Qos(TapQosEvent::FrameDelivery {
            frame_seq: 9,
            submission,
            step,
        })
    };
    use client_utils::tap::TapDeliveryStep;
    acc.push_tap_event(now, super::lineage(9, &[40, 42, 41], 0));
    acc.push_tap_event(now, delivery(None, TapDeliveryStep::Offered));
    acc.push_media_frame(super::media(9));
    acc.push_tap_event(now, delivery(Some(1), TapDeliveryStep::Submitted));
    acc.push_tap_event(now, delivery(Some(1), TapDeliveryStep::FlushFailed));
    let after = acc.snapshot().unwrap();
    assert_eq!(
        after.frames[0].packet_ids,
        [PacketId(0), PacketId(3), PacketId(1)]
    );
    assert_eq!(after.packets[3].frame_id, Some(FrameId(0)));
    assert_eq!(after.packets[2].frame_id, None);
    assert!(!after.frames[0].is_corrupted);
    let repaired = after.queries().related_packet(TransportId(1)).unwrap();
    let frame = after.packet(repaired).unwrap().frame_id.unwrap();
    let events = after.queries().delivery_events(frame).unwrap();
    assert_eq!(events.len(), 2);
    let failure = after.queries().delivery_evidence(events[1]).unwrap();
    assert_eq!(failure.step, analyzer_inputs::DeliveryStep::FlushFailed);
    assert_eq!(failure.submission, Some(1));
    assert_eq!(failure.record, Some(frame));
    assert!(admitted.queries().delivery_events(frame).is_none());
}

#[test]
fn delivery_distinguishes_replayed_submissions_and_does_not_guess_an_acknowledgement() {
    use analyzer_inputs::{DeliveryStep, FrameId, TransportId};
    use client_utils::tap::{TapDeliveryStep as Step, TapEvent, TapQosEvent};

    let mut acc = crate::accumulator::LiveSessionAccumulator::new(
        "rtp",
        analyzer_inputs::protocols::WHEP.input_format(),
    );
    let now = Instant::now();
    let delivery = |frame_seq, submission, step| {
        TapEvent::Qos(TapQosEvent::FrameDelivery {
            frame_seq,
            submission,
            step,
        })
    };
    acc.push_tap_event(now, super::lineage(7, &[40, 42], 0));
    acc.push_tap_event(now, delivery(7, None, Step::Offered));
    acc.push_media_frame(super::media(7));
    acc.push_tap_event(now, delivery(7, Some(1), Step::Submitted));
    let pending = acc.snapshot().unwrap();
    let offered = pending.queries().delivery_evidence(TransportId(0)).unwrap();
    assert!(offered.record.is_none());
    assert_eq!(offered.source.as_ref().unwrap().units, [40, 42]);
    assert_eq!(
        pending.queries().delivery_events(FrameId(0)).unwrap().len(),
        1
    );
    acc.push_tap_event(now, delivery(7, Some(1), Step::Flushed));
    acc.push_media_frame(super::media(7));
    acc.push_tap_event(now, delivery(7, Some(2), Step::Submitted));
    // A duplicate completion from the earlier submission cannot acknowledge
    // the replay. A failed submit for another sequence has no frame either.
    acc.push_tap_event(now, delivery(7, Some(1), Step::Flushed));
    acc.push_tap_event(now, delivery(7, Some(2), Step::FlushFailed));
    acc.push_tap_event(now, delivery(8, None, Step::SubmitFailed));
    let end = acc.snapshot().unwrap();
    let evidence = |id| end.queries().delivery_evidence(TransportId(id)).unwrap();
    assert_eq!(evidence(2).record, Some(FrameId(0)));
    assert_eq!(evidence(3).record, Some(FrameId(1)));
    assert_eq!(evidence(4).record, None);
    assert_eq!(evidence(5).record, Some(FrameId(1)));
    assert_eq!(evidence(5).step, DeliveryStep::FlushFailed);
    assert_eq!(evidence(6).record, None);
    assert_eq!(
        end.queries().delivery_events(FrameId(1)).unwrap()[1],
        TransportId(5)
    );
    assert_eq!(
        pending.queries().delivery_events(FrameId(0)).unwrap().len(),
        1
    );
    assert!(end.transport.iter().all(|event| event.wire_len().is_none()));
}

#[test]
fn ice_server_validation_rejects_unsupported_protocol_and_bad_entries_safely() {
    let err = LiveCaptureHandle::start_with_options(
        "http://127.0.0.1:8080/live.flv",
        CaptureOptions {
            protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
            ice_servers: vec!["stun:127.0.0.1:3478".to_owned()],
            ..Default::default()
        },
    )
    .err()
    .expect("should reject ice_servers on HTTP-FLV");
    assert!(matches!(err, LiveCaptureError::IceServersUnsupported));

    let bad_secret = "PRIVATE_TURN_SECRET";
    let err = LiveCaptureHandle::start_with_options(
        "http://127.0.0.1:8080/webrtc/v1/whep/live/demo",
        CaptureOptions {
            protocol: Some(analyzer_inputs::protocols::WHEP),
            ice_servers: vec![
                "stun:127.0.0.1:3478".to_owned(),
                format!("not-a-valid-uri:{bad_secret}"),
            ],
            ..Default::default()
        },
    )
    .err()
    .expect("should reject invalid ICE server URI");
    assert!(matches!(err, LiveCaptureError::InvalidIceServer(_)));
    assert!(yams_diagnostics::find_source::<webrtc_proto::types::IceServerError>(&err).is_some());
    let public = err.public_message();
    assert!(public.contains("index=2"), "{public}");
    assert!(public.contains("ice.scheme"), "{public}");
    assert!(!public.contains(bad_secret));
    assert!(!format!("{err:?}").contains(bad_secret));
}

#[test]
fn whep_live_capture_indexes_lineage_and_redacts_secrets() {
    for delivery in [
        crate::CaptureDelivery::Ordered,
        crate::CaptureDelivery::Live,
    ] {
        check_whep_capture(delivery);
    }
}

fn check_whep_capture(delivery: crate::CaptureDelivery) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);

    let (url, stop, center_stop, pub_task, http_task, rtc_task, center_task) = rt.block_on(async {
        let hub = ObservabilityHub::noop();
        let mut center = StreamCenter::with_observability(hub.clone());
        let handle = center.handle();
        let stop = CancellationToken::new();
        let center_stop = CancellationToken::new();
        let center_cancel = center_stop.clone();
        let center_task =
            tokio::spawn(async move { center.run_until(center_cancel.cancelled()).await });

        let webrtc = WebRtcServer::new(
            WebRtcServerConfig {
                address: "127.0.0.1".parse().unwrap(),
                port: 0,
                candidate_ips: "127.0.0.1".parse().unwrap(),
                ice_timeout_ms: 10_000,
                ..Default::default()
            },
            handle.clone(),
        )
        .with_observability(hub.clone())
        .prepare()
        .await
        .unwrap();
        let bus = webrtc.signaling();
        let rtc_stop = stop.clone();
        let rtc_task = tokio::spawn(async move { webrtc.run_until(rtc_stop).await });

        let stream = StreamIdentifier::new("live".to_owned(), "whep_test".to_owned()).unwrap();
        let auth = AdmissionService::local_development();

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let http = HttpServer::try_new(listener, handle.clone(), Some(bus), auth)
            .unwrap()
            .with_observability(hub);
        let http_stop = stop.clone();
        let http_task = tokio::spawn(async move { http.run_until(http_stop).await });

        let mut req = PublishRequest::new(PublishProtocol::WebRTC, stream);
        req.track_ids.announced_audio_codec = Some(AudioCodecCommon::OPUS);
        req.track_ids.announced_video_codec = Some(VideoCodecCommon::AVC);
        req.track_ids.complete = true;
        let publisher = handle.publish(req).await.unwrap();
        let pub_stop = stop.clone();
        let pub_task = tokio::spawn(async move {
            let (v_cfg, v_idr) = h264_config_and_idr();
            let opus_cfg = MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            };
            let _ = publisher.send(v_cfg).await;
            let _ = publisher.send(opus_cfg).await;
            let mut ts_ms = 0u64;
            while !pub_stop.is_cancelled() {
                let mut key = v_idr.clone();
                if let MediaFrame::Video { frame_info, .. } = &mut key {
                    frame_info.timestamp =
                        MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000);
                }
                let _ = publisher.send(key).await;
                let audio = MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ms,
                    ),
                    payload: Bytes::from_static(&[0xFC, 0xFF, 0xFE]),
                };
                let _ = publisher.send(audio).await;
                ts_ms += 20;
                sleep(Duration::from_millis(20)).await;
            }
            let _ = publisher.close().await;
        });

        let url = format!("http://127.0.0.1:{port}/webrtc/v1/whep/live/whep_test");
        (
            url,
            stop,
            center_stop,
            pub_task,
            http_task,
            rtc_task,
            center_task,
        )
    });

    let capture = LiveCaptureHandle::start_with_options(
        url,
        CaptureOptions {
            protocol: Some(analyzer_inputs::protocols::WHEP),
            delivery,
            ..Default::default()
        },
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut rev = 0u64;
    let mut session = None;
    while Instant::now() < deadline {
        if let Some((next_rev, snap)) = capture.snapshot_if_changed(rev).unwrap() {
            rev = next_rev;
            let has_video = snap.frames.iter().any(|f| f.kind == FrameKind::VideoKey);
            let has_audio = snap.frames.iter().any(|f| f.kind == FrameKind::Audio);
            session = Some(snap);
            if has_video && has_audio {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let status = capture.status();
    let _ = capture.stop_and_wait(Duration::from_secs(3));
    if let Some((_, final_snap)) = capture.snapshot_if_changed(rev).unwrap() {
        session = Some(final_snap);
    }

    stop.cancel();
    rt.block_on(async {
        let _ = pub_task.await;
        let _ = http_task.await;
        let _ = rtc_task.await;
        // Stop StreamCenter only after protocol tasks have released their publications/subscriptions.
        center_stop.cancel();
        let _ = center_task.await;
    });

    let session =
        session.unwrap_or_else(|| panic!("WHEP session snapshot missing; status={status:?}"));
    assert_eq!(session.summary.live_source.unwrap().delivery, delivery);
    let tracks = super::rtp_negotiation::bound_tracks(&session);
    assert_eq!(tracks.len(), 2);
    assert_ne!(tracks[0].0.codec.media, tracks[1].0.codec.media);
    for (config, admitted) in tracks {
        assert!(admitted > 0);
        match config.codec.media {
            analyzer_core::RtpMediaKind::Audio => {
                assert_eq!((config.clock_rate, config.channels), (48_000, Some(2)));
                assert!(config.initial_config && config.rtx.is_none());
            }
            analyzer_core::RtpMediaKind::Video => {
                assert_eq!((config.clock_rate, config.codec.name), (90_000, "H264"));
                let repair = config.rtx.expect("negotiated video RTX");
                assert_eq!(repair.apt, config.primary.payload_type);
                assert_ne!(repair.payload.payload_type, repair.apt);
                assert!(repair.payload.fmtp_index.is_some());
            }
        }
    }
    assert_eq!(
        session
            .transport
            .iter()
            .any(|event| session.queries().live_queue_decision(event.id).is_some()),
        delivery == crate::CaptureDelivery::Live,
    );
    assert!(
        session.frames.iter().any(|f| f.kind == FrameKind::VideoKey),
        "expected video keyframe; frames={}, status={status:?}, logs={}",
        session.frames.len(),
        logs.contents()
    );
    assert!(
        session.frames.iter().any(|f| f.kind == FrameKind::Audio),
        "expected audio frame; frames={}",
        session.frames.len()
    );
    assert!(
        session
            .packets
            .iter()
            .any(|p| p.protocol.starts_with("RTP(")),
        "expected decrypted RTP packets"
    );
    assert!(
        session.transport.iter().any(|record| {
            let Some(evidence) = session.queries().rtp_evidence(record.id) else {
                return false;
            };
            matches!(
                evidence.decision,
                analyzer_inputs::RtpDecision::Admission {
                    outcome: analyzer_inputs::RtpAdmission::Accepted,
                    ..
                }
            ) && evidence
                .packet_id
                .and_then(|id| session.packet(id))
                .and_then(|p| p.frame_id)
                .and_then(|frame| session.queries().delivery_events(frame))
                .is_some_and(|events| {
                    events.iter().any(|&event| {
                        session
                            .queries()
                            .delivery_evidence(event)
                            .is_some_and(|delivery| {
                                delivery.step == analyzer_inputs::DeliveryStep::Flushed
                            })
                    })
                })
        }),
        "expected an admitted RTP packet used in a frame whose sink confirmed flush"
    );
    assert!(
        session
            .signaling
            .iter()
            .any(|s| s.protocol == "SDP" && s.summary.contains("whep-offer")),
        "expected whep-offer SDP"
    );
    assert!(
        session
            .signaling
            .iter()
            .any(|s| s.protocol == "SDP" && s.summary.contains("whep-answer")),
        "expected whep-answer SDP"
    );
    assert!(
        session
            .transport
            .iter()
            .any(|t| t.protocol == "DTLS" && t.summary.contains("DTLS 1.2")),
        "expected DTLS 1.2 fingerprint event; transport={:?}",
        session
            .transport
            .iter()
            .map(|t| &t.summary)
            .collect::<Vec<_>>()
    );

    // Every SDP signaling event must parse cleanly with redacted ice-pwd.
    for sig in &session.signaling {
        if sig.protocol == "SDP" {
            let stack = session.resolve_lineage(EntityAnchor::Signaling(sig.id));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_none(), "{:?}", view.error_message);
            assert!(
                std::str::from_utf8(&view.raw_bytes)
                    .unwrap()
                    .contains("REDACTEDICEPASSWORD00000")
            );
        }
    }

    // Check exports render cleanly and any WHEP-Resource-Token or Authorization header is redacted.
    let _ = format!("{session:?}");
    let doctor_json = export_doctor_json(&session).unwrap();
    let doctor_md = export_doctor_markdown(&session);
    assert!(!doctor_json.is_empty() && !doctor_md.is_empty());
    for event in &session.transport {
        if let Some(wire) = &event.wire {
            let text = String::from_utf8_lossy(&wire.bytes);
            for line in text.lines() {
                if let Some((name, value)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("whep-resource-token")
                {
                    assert_eq!(value.trim(), "REDACTED", "unredacted header: {line}");
                }
            }
        }
    }
}
