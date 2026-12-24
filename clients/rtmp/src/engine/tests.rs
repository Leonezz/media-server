use client_utils::tap::{MemoryTap, NoopTap, TapEvent, TapQosEvent};
use media_core::MediaFrame;
use rtmp_formats::message::RtmpUserMessageBody;
use tokio_util::bytes::Bytes;

use super::*;

#[test]
fn malformed_server_command_keeps_the_chunk_and_amf_causes_after_handshake() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/cam?token=PRIVATE_TOKEN").unwrap(),
        RtmpClientMode::play(),
        Default::default(),
        now,
    );
    let mut tap = NoopTap;
    engine
        .step(now, 0, &[0; 1528], &[0; 1528], &mut tap)
        .unwrap();
    engine.take_outbound();
    let mut input = vec![0; crate::handshake::RTMP_S0S1S2_LEN];
    input[0] = 3;
    input.extend_from_slice(&[3, 0, 0, 0, 0, 0, 10, 20, 1, 0, 0, 0]);
    input.extend_from_slice(b"\x02\x00\x07PRIVAT\xff");
    engine.feed_inbound(now, &input);
    assert!(matches!(
        engine
            .step(now, 0, &[0; 1528], &[0; 1528], &mut tap)
            .unwrap(),
        Some(RtmpClientEvent::HandshakeCompleted { .. })
    ));
    let err = engine
        .step(now, 0, &[0; 1528], &[0; 1528], &mut tap)
        .unwrap_err();
    assert!(matches!(err, RtmpClientError::ChunkMessage(_)));
    assert!(matches!(find_source::<amf_formats::errors::AmfError>(&err),
        Some(amf_formats::errors::AmfError::InvalidUtf8(e)) if e.valid_up_to() == 6));
    assert!(find_source::<std::str::Utf8Error>(&err).is_some());
    let report = DiagnosticReport::capture(&err);
    assert_eq!(report.code(), "amf.invalid_utf8");
    assert_eq!(err.diagnostic().as_ref(), report.reason());
    assert!(report.to_string().contains("valid_up_to=6"));
    assert!(!format!("{err} {err:?} {report}").contains("PRIVAT"));
}

#[test]
fn malformed_video_retains_the_adapter_error_and_safe_rtmp_position() {
    use yams_diagnostics::{DiagnosticReport, find_source};
    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/cam?token=PRIVATE_TOKEN").unwrap(),
        RtmpClientMode::play(),
        Default::default(),
        now,
    );
    engine.phase = RtmpClientPhase::Playing { stream_id: 1 };
    let error = engine
        .handle_inbound_media(
            now,
            123,
            RtmpUserMessageBody::Video {
                payload: Bytes::from_static(&[0x17]),
            },
            &ChunkUnits::new(),
            &mut NoopTap,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        crate::errors::RtmpClientError::FlvAdapter(_)
    ));
    assert!(find_source::<flv_adapter::errors::FlvAdapterError>(&error).is_some());
    let output = DiagnosticReport::capture(&error).to_string();
    for expected in [
        "rtmp.demux",
        "tag_type=9",
        "timestamp_ms=123",
        "payload_bytes=1",
        "media.rs",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    assert!(!output.contains("PRIVATE_"));
}

#[test]
fn peer_command_errors_never_echo_request_fields() {
    use crate::errors::RtmpClientError;
    use rtmp_formats::commands::{OnStatusCommand, RtmpS2CCommands};

    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/cam?token=PRIVATE").unwrap(),
        RtmpClientMode::play(),
        Default::default(),
        now,
    );
    engine.phase = RtmpClientPhase::WaitingPlayStart { stream_id: 1 };
    let status = OnStatusCommand {
        command_name: "onStatus".into(),
        transaction_id: 0,
        info_object: [
            ("level", "error"),
            ("code", "NetStream.Play.Failed?token=PRIVATE"),
            ("description", "rtmp://host/live/cam?token=PRIVATE"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), amf_formats::string(v, amf_formats::Version::Amf0)))
        .collect(),
    };
    let error = engine
        .handle_s2c_command(now, RtmpS2CCommands::OnStatus(status), &mut NoopTap)
        .unwrap_err();
    assert!(!format!("{error:?} {error}").contains("PRIVATE"));
    assert!(
        matches!(error, RtmpClientError::CommandRejected { code, .. } if code == "NetStream.Failed")
    );
}

#[test]
fn error_level_cannot_complete_playback_or_echo_the_peer_description() {
    use crate::errors::RtmpClientError;
    use rtmp_formats::commands::{OnStatusCommand, RtmpS2CCommands};
    use yams_diagnostics::Diagnostic;

    let now = Instant::now();
    for code in [
        "NetStream.Play.Stop",
        "NetStream.Play.Complete",
        "NetStream.Play.UnpublishNotify",
    ] {
        for level in ["error", "status"] {
            let mut engine = RtmpClientEngine::new(
                RtmpTargetUrl::parse("rtmp://localhost/live/cam?token=PRIVATE").unwrap(),
                RtmpClientMode::play(),
                Default::default(),
                now,
            );
            engine.phase = RtmpClientPhase::Playing { stream_id: 1 };
            let command = OnStatusCommand {
                command_name: "onStatus".into(),
                transaction_id: 0,
                info_object: [("level", level), ("code", code), ("description", "PRIVATE")]
                    .into_iter()
                    .map(|(k, v)| (k.into(), amf_formats::string(v, amf_formats::Version::Amf0)))
                    .collect(),
            };
            let result =
                engine.handle_s2c_command(now, RtmpS2CCommands::OnStatus(command), &mut NoopTap);
            if level == "error" {
                let error = result.unwrap_err();
                assert_eq!(engine.phase(), RtmpClientPhase::Closed);
                assert!(engine.events.is_empty());
                assert!(
                    matches!(&error, RtmpClientError::CommandRejected { stage: "playing", code: c } if *c == code)
                );
                let report = yams_diagnostics::DiagnosticReport::capture(&error)
                    .with_fallback(error.diagnostic_or("rtmp.command"));
                let text = format!("{error:?} {report}");
                assert!(text.contains("stage=playing"), "{text}");
                assert!(text.contains(&format!("status={code}")), "{text}");
                assert!(!text.contains("PRIVATE"));
            } else {
                result.unwrap();
                assert!(
                    matches!(engine.events.pop_front(), Some(RtmpClientEvent::StreamEnded { reason }) if reason == code)
                );
            }
        }
    }
}

#[test]
fn pull_keeps_enhanced_aac_format_across_tags() {
    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/aac").unwrap(),
        RtmpClientMode::play(),
        Default::default(),
        now,
    );
    engine.phase = RtmpClientPhase::Playing { stream_id: 1 };
    for (ts, body) in [
        (0, b"\x90mp4a\x12\x08".as_slice()),
        (20, b"\x97\x02\x07\xa1\x20\x01mp4a\x01\x02\x03"),
    ] {
        engine
            .handle_inbound_media(
                now,
                ts,
                RtmpUserMessageBody::Audio {
                    payload: Bytes::from_static(body),
                },
                &ChunkUnits::new(),
                &mut NoopTap,
            )
            .unwrap();
    }
    let Some(RtmpClientEvent::MediaFrame(item)) = engine.events.pop_back() else {
        panic!("expected media")
    };
    let MediaFrame::Audio {
        frame_info,
        payload,
    } = item.frame
    else {
        panic!("expected AAC")
    };
    assert_eq!(frame_info.format.sample_rate.as_hz(), 44_100);
    assert_eq!(frame_info.format.channels.count(), 1);
    assert_eq!(frame_info.timestamp_nano, 20_500_000);
    assert_eq!(payload.as_ref(), &[1, 2, 3]);
}

#[test]
fn aggregate_frames_retain_their_shared_chunk_lineage_and_relative_time() {
    use flv_formats::tag::flv_tag_header::{FLVTagHeader, FLVTagType};
    use wire_codec::{ByteWriter, WireEncode};

    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/aac").unwrap(),
        RtmpClientMode::play(),
        Default::default(),
        now,
    );
    engine.phase = RtmpClientPhase::Playing { stream_id: 7 };
    let mut aggregate = BytesMut::new();
    for (timestamp, tag) in [(400, b"\xaf\x00\x12\x08"), (420, b"\xaf\x01\x01\x02")] {
        FLVTagHeader {
            tag_type: FLVTagType::Audio,
            data_size: tag.len() as u32,
            timestamp,
            filter_enabled: false,
        }
        .encode(&mut ByteWriter::new(&mut aggregate))
        .unwrap();
        aggregate.extend_from_slice(tag);
        ByteWriter::new(&mut aggregate).write_u32_be(11 + tag.len() as u32);
    }
    let mut tap = MemoryTap::new();
    let units = ChunkUnits::from_slice(&[TapUnitId(1), TapUnitId(3)]);
    engine
        .handle_inbound_media(
            now,
            120,
            RtmpUserMessageBody::Aggregate {
                payload: aggregate.freeze(),
            },
            &units,
            &mut tap,
        )
        .unwrap();
    assert_eq!(engine.frames_received(), 2);
    let events = tap.snapshot();
    assert_eq!(events.len(), 2);
    for ((_, event), timestamp) in events.into_iter().zip([120, 140]) {
        let Some(RtmpClientEvent::MediaFrame(item)) = engine.events.pop_front() else {
            panic!("missing demuxed frame");
        };
        assert_eq!(
            item.frame.get_presentation_timestamp_ns(),
            timestamp * 1_000_000
        );
        assert!(
            matches!(event, TapEvent::Qos(TapQosEvent::FrameLineage {units: ids, frame_seq, ..})
            if ids == units && frame_seq == item.frame_seq)
        );
    }
}

#[test]
fn tcp_eof_is_not_a_clean_end_in_a_partial_rtmp_message() {
    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/test").unwrap(),
        RtmpClientMode::play(),
        Default::default(),
        now,
    );
    engine.phase = RtmpClientPhase::Playing { stream_id: 1 };
    engine.finish_play_input().unwrap();
    engine.feed_inbound(now, &[3, 0]);
    assert!(matches!(
        engine.finish_play_input(),
        Err(RtmpClientError::UnexpectedEof(_))
    ));
    // Complete first chunk of a message whose last chunk has not arrived.
    engine.in_buf.clear();
    engine.feed_inbound(now, &[3, 0, 0, 0, 0, 0, 130, 9, 1, 0, 0, 0]);
    engine.feed_inbound(now, &[0; 128]);
    engine
        .chunk_reader
        .read_s2c_step(&mut engine.in_buf, &engine.pending_txs, false)
        .unwrap();
    assert!(engine.in_buf.is_empty());
    assert!(matches!(
        engine.finish_play_input(),
        Err(RtmpClientError::UnexpectedEof(_))
    ));
}

#[test]
fn unrepresentable_timeouts_do_not_panic_poll_or_handle_timeout() {
    let now = Instant::now();
    let cfg = RtmpClientEngineConfig {
        read_timeout: Duration::MAX,
        write_timeout: Duration::MAX,
        ..Default::default()
    };
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/test").unwrap(),
        RtmpClientMode::play(),
        cfg,
        now,
    );
    engine.out_buf.extend_from_slice(&[1, 2, 3]);
    engine.pending_write_since = Some(now);
    assert_eq!(engine.poll_timeout(), None);
    assert_eq!(engine.handle_timeout(now), None);
}

#[test]
fn only_publish_status_or_correlated_publish_calls_can_signal_temporary_occupancy() {
    use rtmp_formats::commands::{
        CallCommandResponse, OnStatusCommand, RtmpS2CCommands, consts::publish_status,
    };
    let now = Instant::now();
    for (code, temporary) in [
        (publish_status::NAME_IN_USE, true),
        (publish_status::BUSY, true),
        (publish_status::REJECTED, false),
        ("NetStream.Publish.BadName?token=PRIVATE", false),
    ] {
        for (rpc, pending) in [(true, true), (true, false), (false, false)] {
            let mut engine = RtmpClientEngine::new(
                RtmpTargetUrl::parse("rtmp://localhost/live/cam").unwrap(),
                RtmpClientMode::publish_live(),
                Default::default(),
                now,
            );
            engine.phase = RtmpClientPhase::WaitingPublishStart { stream_id: 1 };
            if pending {
                engine.pending_txs.insert(2, RtmpS2CCommandsType::Call);
            }
            let fields = [
                ("code", code),
                ("level", "error"),
                ("description", "PRIVATE"),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), amf_formats::string(v, amf_formats::Version::Amf0)))
            .collect();
            let command = if rpc {
                RtmpS2CCommands::Call(CallCommandResponse {
                    command_name: "_error".into(),
                    transaction_id: 2.0,
                    command_object: None,
                    response: Some(fields),
                })
            } else {
                RtmpS2CCommands::OnStatus(OnStatusCommand {
                    command_name: "onStatus".into(),
                    transaction_id: 0,
                    info_object: fields,
                })
            };
            let error = engine
                .handle_s2c_command(now, command, &mut NoopTap)
                .unwrap_err();
            assert_eq!(engine.phase(), RtmpClientPhase::Closed);
            assert_eq!(
                matches!(&error, RtmpClientError::PublishBusy { .. }),
                temporary && (!rpc || pending)
            );
            assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        }
    }
}
