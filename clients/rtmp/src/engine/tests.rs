use client_utils::tap::{MemoryTap, NoopTap, TapEvent, TapQosEvent};
use media_core::MediaFrame;
use rtmp_formats::message::RtmpUserMessageBody;
use tokio_util::bytes::Bytes;

use super::*;
use crate::errors::RtmpCommandStage;

#[test]
fn play_and_publish_send_the_checked_chunk_size_before_connect() {
    use rtmp_formats::handshake::consts::RTMP_HANDSHAKE_SIZE;

    for raw in [1u32, 0xff_ffff, 0x100_0000, 0x7fff_ffff] {
        for mode in [RtmpClientMode::play(), RtmpClientMode::publish_live()] {
            let config = RtmpClientEngineConfig {
                out_chunk_size: ChunkSize::try_from(raw).unwrap(),
                handshake_policy: RtmpClientHandshakePolicy::SimpleOnly,
                ..Default::default()
            };
            let now = Instant::now();
            let mut engine = RtmpClientEngine::new(
                RtmpTargetUrl::parse("rtmp://localhost/live/stream").unwrap(),
                mode,
                config,
                now,
            );
            let mut tap = NoopTap;
            engine
                .step(now, 0, &[0; 1528], &[0; 1528], &mut tap)
                .unwrap();
            assert_eq!(
                engine.take_outbound().len(),
                crate::handshake::RTMP_C0C1_LEN
            );
            let mut handshake = vec![0; crate::handshake::RTMP_S0S1S2_LEN];
            handshake[0] = 3;
            engine.feed_inbound(now, &handshake);
            assert!(matches!(
                engine
                    .step(now, 0, &[0; 1528], &[0; 1528], &mut tap)
                    .unwrap(),
                Some(RtmpClientEvent::HandshakeCompleted { .. })
            ));
            let mut output = engine.take_outbound();
            output.advance(RTMP_HANDSHAKE_SIZE); // C2
            assert_eq!(&output[..12], &[2, 0, 0, 0, 0, 0, 4, 1, 0, 0, 0, 0]);
            assert_eq!(&output[12..16], &raw.to_be_bytes());
            assert_eq!(engine.flow_control.in_chunk_size, ChunkSize::INITIAL);
            assert_eq!(engine.flow_control.out_chunk_size.get(), raw);
        }
    }
}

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

fn peer_status(level: &str, code: &str) -> rtmp_formats::commands::RtmpS2CCommands {
    use rtmp_formats::commands::{OnStatusCommand, RtmpS2CCommands};

    RtmpS2CCommands::OnStatus(OnStatusCommand {
        command_name: "onStatus".into(),
        transaction_id: 0,
        info_object: [
            ("level", level),
            ("code", code),
            ("description", "rtmp://host/live/cam?token=PRIVATE"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), amf_formats::string(v, amf_formats::Version::Amf0)))
        .collect(),
    })
}

#[test]
fn peer_command_errors_never_echo_request_fields() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport};

    let now = Instant::now();
    for (mode, phase, level, code, expected_stage) in [
        (
            RtmpClientMode::play(),
            RtmpClientPhase::WaitingPlayStart { stream_id: 1 },
            "error",
            "NetStream.Play.Failed?token=PRIVATE",
            RtmpCommandStage::Play,
        ),
        (
            RtmpClientMode::publish_live(),
            RtmpClientPhase::WaitingPublishStart { stream_id: 1 },
            "warning",
            "NetStream.Publish.Start?token=PRIVATE",
            RtmpCommandStage::Publish,
        ),
    ] {
        let mut engine = RtmpClientEngine::new(
            RtmpTargetUrl::parse("rtmp://localhost/live/cam?token=PRIVATE").unwrap(),
            mode,
            Default::default(),
            now,
        );
        engine.phase = phase;
        let error = engine
            .handle_s2c_command(now, peer_status(level, code), &mut NoopTap)
            .unwrap_err();
        assert_eq!(engine.phase(), RtmpClientPhase::Closed);
        assert!(engine.events.is_empty());
        assert!(matches!(
            error,
            RtmpClientError::CommandRejected { stage, code: RtmpStatusCode::StreamFailed }
                if stage == expected_stage
        ));
        let report =
            DiagnosticReport::capture(&error).with_fallback(error.diagnostic_or("rtmp.command"));
        let text = format!("{error:?} {error} {report}");
        assert!(text.contains("status=NetStream.Failed"), "{text}");
        assert!(!text.contains("PRIVATE"));
    }
}

#[test]
fn error_level_cannot_complete_playback_or_echo_the_peer_description() {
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
            let result = engine.handle_s2c_command(now, peer_status(level, code), &mut NoopTap);
            if level == "error" {
                let error = result.unwrap_err();
                assert_eq!(engine.phase(), RtmpClientPhase::Closed);
                assert!(engine.events.is_empty());
                assert!(
                    matches!(&error, RtmpClientError::CommandRejected { stage: RtmpCommandStage::Playing, code: c } if c.as_str() == code)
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
                    matches!(engine.events.pop_front(), Some(RtmpClientEvent::StreamEnded { reason: RtmpStreamEnd::Status(c) }) if c.as_str() == code)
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
fn stream_eof_identifies_the_playing_stream_without_a_status_code() {
    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/test").unwrap(),
        RtmpClientMode::play(),
        Default::default(),
        now,
    );
    engine.phase = RtmpClientPhase::Playing { stream_id: 7 };
    let mut writer = chunk::writer::Writer::new();
    writer.write_stream_eof(6).unwrap();
    writer.write_stream_eof(7).unwrap();
    let mut wire = writer.take_bytes();
    while let Some(step) = engine
        .chunk_reader
        .read_s2c_step(&mut wire, &engine.pending_txs, false)
        .unwrap()
    {
        engine.process_chunk(now, step, &mut NoopTap).unwrap();
    }
    assert!(wire.is_empty());
    assert!(matches!(
        engine.events.pop_front(),
        Some(RtmpClientEvent::StreamEnded {
            reason: RtmpStreamEnd::StreamEof { stream_id: 7 }
        })
    ));
    assert!(engine.events.is_empty());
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
    assert!(matches!(
        engine.finish_play_input(),
        Err(RtmpClientError::UnexpectedEof(
            RtmpEofStage::PlayNegotiation
        ))
    ));
    engine.phase = RtmpClientPhase::Playing { stream_id: 1 };
    engine.finish_play_input().unwrap();
    engine.feed_inbound(now, &[3, 0]);
    assert!(matches!(
        engine.finish_play_input(),
        Err(RtmpClientError::UnexpectedEof(RtmpEofStage::PartialMessage))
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
        Err(RtmpClientError::UnexpectedEof(RtmpEofStage::PartialMessage))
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
fn unrelated_server_commands_cannot_consume_or_complete_pending_requests() {
    use rtmp_formats::commands::{
        CallCommandResponse, ConnectCommandResponse, CreateStreamCommandResponse, RtmpS2CCommands,
    };
    let now = Instant::now();
    let mut engine = RtmpClientEngine::new(
        RtmpTargetUrl::parse("rtmp://localhost/live/cam").unwrap(),
        RtmpClientMode::publish_live(),
        Default::default(),
        now,
    );
    let waiting = RtmpClientPhase::WaitingCreateStream { create_tx_id: 4 };
    engine.phase = waiting;
    engine.pending_txs.insert(2, RtmpS2CCommandsType::Call);
    engine
        .pending_txs
        .insert(4, RtmpS2CCommandsType::CreateStream);
    let original = engine.pending_txs.clone();
    let stream_response = |transaction_id| {
        RtmpS2CCommands::CreateStream(CreateStreamCommandResponse {
            success: true,
            transaction_id,
            command_object: None,
            stream_id: 7.0,
        })
    };
    for command in [
        RtmpS2CCommands::Connect(ConnectCommandResponse {
            success: true,
            transaction_id: 1,
            properties: None,
            information: None,
        }),
        RtmpS2CCommands::Call(CallCommandResponse {
            command_name: "onFCPublish".into(),
            transaction_id: 2.0,
            command_object: None,
            response: None,
        }),
        stream_response(2.0),
        stream_response(4.25),
    ] {
        engine
            .handle_s2c_command(now, command, &mut NoopTap)
            .unwrap();
        assert_eq!(engine.phase(), waiting);
        assert_eq!(engine.pending_txs, original);
        assert!(engine.events.is_empty());
    }
    engine
        .handle_s2c_command(now, stream_response(4.0), &mut NoopTap)
        .unwrap();
    assert_eq!(
        engine.phase(),
        RtmpClientPhase::WaitingPublishStart { stream_id: 7 }
    );
    assert!(!engine.pending_txs.contains_key(&4));
    assert!(engine.pending_txs.contains_key(&2));
}

#[test]
fn only_publish_status_or_correlated_publish_calls_can_signal_temporary_occupancy() {
    use rtmp_formats::commands::{CallCommandResponse, RtmpS2CCommands};
    use yams_diagnostics::{Diagnostic, DiagnosticReport};

    let now = Instant::now();
    for (code, temporary) in [
        ("NetStream.Publish.BadName", true),
        ("NetStream.Publish.Busy", true),
        ("NetStream.Publish.Rejected", false),
        ("NetStream.Play.Busy", false),
        ("NetStream.Play.StreamNotFound", false),
        ("NetStream.Publish.BadName?token=PRIVATE", false),
    ] {
        for (rpc, pending, transaction_id) in [
            (true, true, 2.0),
            (true, true, 2.25),
            (true, false, 2.0),
            (false, false, 0.0),
        ] {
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
            let command = if rpc {
                RtmpS2CCommands::Call(CallCommandResponse {
                    command_name: "_error".into(),
                    transaction_id,
                    command_object: None,
                    response: Some(
                        [(
                            "code".into(),
                            amf_formats::string(code, amf_formats::Version::Amf0),
                        )]
                        .into(),
                    ),
                })
            } else {
                peer_status("error", code)
            };
            let error = engine
                .handle_s2c_command(now, command, &mut NoopTap)
                .unwrap_err();
            assert_eq!(engine.phase(), RtmpClientPhase::Closed);
            let expected_stage = if rpc {
                RtmpCommandStage::RpcCall
            } else {
                RtmpCommandStage::Publish
            };
            let correlated = pending && transaction_id == 2.0;
            assert_eq!(engine.pending_txs.contains_key(&2), pending && !correlated);
            if temporary && (!rpc || correlated) {
                assert!(matches!(
                    &error, RtmpClientError::PublishBusy { stage, code: c }
                    if *stage == expected_stage && c.as_str() == code
                ));
            } else {
                assert!(matches!(
                    &error, RtmpClientError::CommandRejected { stage, .. } if *stage == expected_stage
                ));
            }
            let report = DiagnosticReport::capture(&error)
                .with_fallback(error.diagnostic_or("rtmp.command"));
            assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
        }
    }
}

#[test]
fn playback_only_classifies_exact_play_codes_as_temporary() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport};

    let now = Instant::now();
    for (code, expected) in [
        ("NetStream.Play.Busy", "rtmp.play_busy"),
        ("NetStream.Play.StreamNotFound", "rtmp.play_not_found"),
        (
            "NetStream.Play.StreamNotFound?token=PRIVATE",
            "rtmp.command_rejected",
        ),
        ("NetStream.Publish.Busy", "rtmp.command_rejected"),
        ("NetStream.Publish.BadName", "rtmp.command_rejected"),
    ] {
        let mut engine = RtmpClientEngine::new(
            RtmpTargetUrl::parse("rtmp://localhost/live/cam").unwrap(),
            RtmpClientMode::play(),
            Default::default(),
            now,
        );
        engine.phase = RtmpClientPhase::Playing { stream_id: 1 };
        let error = engine
            .handle_s2c_command(now, peer_status("error", code), &mut NoopTap)
            .unwrap_err();
        assert_eq!(engine.phase(), RtmpClientPhase::Closed);
        let report =
            DiagnosticReport::capture(&error).with_fallback(error.diagnostic_or("rtmp.command"));
        assert_eq!(report.code(), expected);
        assert!(report.to_string().contains("stage=playing"));
        assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
    }
}
