use std::{sync::Arc, time::Duration};

use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use rtmp_formats::{
    chunk::{RtmpChunkMessageBody, reader::Reader, writer::Writer},
    commands::{
        ConnectCommandRequest, ConnectCommandRequestObject, CreateStreamCommandRequest,
        OnStatusCommand, PlayCommand, PublishCommand, RtmpS2CCommands, RtmpStatusCode,
    },
    handshake::{C0S0Packet, C1S1Packet, Version, consts::RTMP_HANDSHAKE_SIZE},
    message::RtmpUserMessageBody,
    protocol_control::{ChunkSize, ProtocolControlMessage, SetChunkSize},
    user_control::UserControlEvent,
};
use server_utils::auth::{
    AccessPolicy, Action, Approval, AuthCredential, AuthFuture, AuthProtocol, AuthRequest,
    Authenticator, Decision, Identity, PolicyInput,
};
use stream_center::{gop::MediaFrame, stream_center::StreamCenter};
use stream_types::{PublicAttributes, ReplayPolicy, StreamIdentifier};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireEncode};

use super::*;

fn read_status(reader: &mut Reader, bytes: &mut BytesMut) -> Option<OnStatusCommand> {
    loop {
        match reader.read_chunk(bytes, false) {
            Ok(Some(rtmp_formats::chunk::reader::InboundChunkStep {
                completed: Some((msg, _)),
                ..
            })) => match msg.chunk_message_body {
                RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(
                    SetChunkSize { chunk_size },
                )) => {
                    reader.set_chunk_size(chunk_size);
                }
                RtmpChunkMessageBody::RtmpUserMessage(body) => {
                    if let RtmpUserMessageBody::S2Command(RtmpS2CCommands::OnStatus(status)) = *body
                    {
                        return Some(status);
                    }
                }
                _ => {}
            },
            Ok(None) => return None,
            Ok(Some(rtmp_formats::chunk::reader::InboundChunkStep {
                completed: None, ..
            })) => continue,
            Err(err) => panic!("could not decode onStatus: {err:?}"),
        }
    }
}

async fn expect_status(
    socket: &mut TcpStream,
    reader: &mut Reader,
    bytes: &mut BytesMut,
    code: RtmpStatusCode,
) {
    loop {
        if let Some(status) = read_status(reader, bytes) {
            assert_eq!(status.code(), Some(code));
            return;
        }
        assert!(
            socket.read_buf(bytes).await.unwrap() > 0,
            "EOF before {code}"
        );
    }
}

#[test]
fn only_a_missing_stream_returns_play_stream_not_found() {
    use stream_center::errors::StreamCenterError;

    for (error, code, description) in [
        (
            StreamCenterError::StreamNotFound(
                StreamIdentifier::new("live".into(), "missing".into()).unwrap(),
            ),
            RtmpStatusCode::PlayStreamNotFound,
            "stream not found",
        ),
        (
            StreamCenterError::Busy,
            RtmpStatusCode::PlayBusy,
            "stream service is busy",
        ),
        (
            StreamCenterError::Closed,
            RtmpStatusCode::PlayBusy,
            "stream service is busy",
        ),
        (
            StreamCenterError::SourceFailed,
            RtmpStatusCode::PlayBusy,
            "stream service is busy",
        ),
        (
            StreamCenterError::InvalidLayer("private".into()),
            RtmpStatusCode::PlayFailed,
            "play rejected",
        ),
    ] {
        let now = Instant::now();
        let mut engine = RtmpSessionEngine::new(
            RtmpSessionConfig {
                chunk_size: ChunkSize::try_from(4096).unwrap(),
                write_timeout_ms: 5000,
                read_timeout_ms: 5000,
            },
            now,
        );
        binding::reject_subscription(&mut engine, error).unwrap();
        let status = read_status(&mut Reader::new(), &mut engine.take_outbound(now))
            .expect("missing onStatus");
        assert_eq!(status.code(), Some(code));
        assert_eq!(
            status.info_object["description"].try_as_str(),
            Some(description)
        );
    }
}

async fn client_simple_handshake(stream: &mut TcpStream) -> BytesMut {
    let mut c0c1 = BytesMut::new();
    C0S0Packet {
        version: Version::V3,
    }
    .encode(&mut ByteWriter::new(&mut c0c1))
    .unwrap();
    C1S1Packet {
        timestamp: Duration::from_millis(10),
        zeros: 0,
        random_bytes: [0x5A; 1528],
    }
    .encode(&mut ByteWriter::new(&mut c0c1))
    .unwrap();
    stream.write_all(&c0c1).await.unwrap();

    let mut rx = BytesMut::with_capacity(4096);
    while rx.len() < 1 + 2 * RTMP_HANDSHAKE_SIZE {
        let n = stream.read_buf(&mut rx).await.unwrap();
        assert!(n > 0);
    }
    let _s0s1s2 = rx.split_to(1 + 2 * RTMP_HANDSHAKE_SIZE);
    stream
        .write_all(&[0xA5; RTMP_HANDSHAKE_SIZE])
        .await
        .unwrap();
    rx
}

async fn idle_session() -> (RtmpSession, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (accepted, peer) = tokio::join!(
        listener.accept(),
        TcpStream::connect(listener.local_addr().unwrap())
    );
    let session = RtmpSession::new(
        accepted.unwrap().0,
        StreamCenter::default().handle(),
        RtmpSessionConfig {
            chunk_size: ChunkSize::try_from(4096).unwrap(),
            write_timeout_ms: 1000,
            read_timeout_ms: 60_000,
        },
        AdmissionService::new(Arc::new(LoopbackPolicy), Arc::new(LoopbackPolicy)),
    );
    (session, peer.unwrap())
}

async fn play_from_center(
    center: &StreamCenterHandle,
    target: &str,
) -> (
    TcpStream,
    BytesMut,
    tokio::task::JoinHandle<RtmpServerResult<()>>,
) {
    let (mut session, mut peer) = idle_session().await;
    session.center = center.clone();
    session.auth = AdmissionService::local_development();
    let task = tokio::spawn(async move {
        let result = session.run().await;
        session.clean_up().await.unwrap();
        result
    });
    let bytes = client_simple_handshake(&mut peer).await;
    let mut writer = Writer::new();
    writer
        .write_connect_request(ConnectCommandRequest::new(ConnectCommandRequestObject {
            app: "live".into(),
            ..Default::default()
        }))
        .unwrap();
    writer
        .write_create_stream_request(CreateStreamCommandRequest::new(2.0))
        .unwrap();
    writer
        .write_play_request(PlayCommand::new(target, -2, -1, false))
        .unwrap();
    peer.write_all(&writer.take_bytes()).await.unwrap();
    (peer, bytes, task)
}

#[tokio::test]
async fn flv_play_rejects_required_video_and_preserves_the_compatible_audio() {
    use codec_common::video::{VideoConfig, reader::parse_to_nal_units};
    use flv_adapter::FlvDemuxState;
    use flv_formats::tag::flv_tag_header::FLVTagType;
    use stream_center::{events::PublishRequest, stream_source::PublishProtocol};

    let mut center = StreamCenter::default();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let vtm = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");
    let ivf = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
    for (codec, bytes) in [
        (VideoCodecCommon::VVC, &vtm[..364]),
        (VideoCodecCommon::AV2, &ivf[44..286]),
    ] {
        let config = match parse_to_nal_units(bytes, codec, None).unwrap() {
            VideoFrameUnit::Vvc { unit } => VideoConfig::from(unit.config().clone()),
            VideoFrameUnit::Av2 { unit } => VideoConfig::from(unit.config().unwrap().clone()),
            _ => unreachable!(),
        };
        let video = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            layer_id: None,
            config: Box::new(config),
        };
        let id = StreamIdentifier::new("live".into(), "mixed".into()).unwrap();
        let publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTSP, id.clone()))
            .await
            .unwrap();
        let playback = async {
            // A quiet source can start. Reject a late incompatible decoder
            // over the wire, then reject the known decoder before Play.Start.
            let mut viewers = Vec::new();
            for target in ["mixed?tracks=video", "mixed"] {
                let (mut peer, mut data, task) = play_from_center(&handle, target).await;
                let mut reader = Reader::new();
                expect_status(&mut peer, &mut reader, &mut data, RtmpStatusCode::PlayStart).await;
                viewers.push((peer, data, task, reader));
            }
            publisher.send(video.clone()).await.unwrap();
            publisher
                .observe_tracks()
                .wait_for(|s| s.codecs.video == Some(codec))
                .await
                .unwrap();
            let (peer, data, task) = play_from_center(&handle, "mixed").await;
            viewers.push((peer, data, task, Reader::new()));
            for (mut peer, mut data, task, mut reader) in viewers {
                expect_status(
                    &mut peer,
                    &mut reader,
                    &mut data,
                    RtmpStatusCode::PlayFailed,
                )
                .await;
                assert!(
                    matches!(task.await.unwrap(), Err(RtmpServerError::UnsupportedPlaybackVideo(actual)) if actual == codec)
                );
            }
            assert_eq!(handle.describe(&id).await.unwrap().subscriber_count, 0);
            publisher.close().await.unwrap();

            // Both an open Auto viewer and a new one waiting on this
            // publication's codec snapshot can use a slightly delayed AAC.
            let publisher = handle
                .publish(PublishRequest::new(PublishProtocol::RTSP, id.clone()))
                .await
                .unwrap();
            let (mut peer, mut data, task) = play_from_center(&handle, "mixed").await;
            let mut reader = Reader::new();
            expect_status(&mut peer, &mut reader, &mut data, RtmpStatusCode::PlayStart).await;
            publisher.send(video.clone()).await.unwrap();
            publisher
                .observe_tracks()
                .wait_for(|s| s.codecs.video == Some(codec))
                .await
                .unwrap();
            let (mut waiting_peer, mut waiting_data, waiting_task) =
                play_from_center(&handle, "mixed").await;
            let mut waiting_reader = Reader::new();
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut input = FlvDemuxState::default();
            let audio = [
                b"\xaf\x00\x12\x10".as_slice(),
                b"\xaf\x01\x21\x10".as_slice(),
            ];
            for bytes in audio {
                let frame = input
                    .demux_body(FLVTagType::Audio, 0, Bytes::from_static(bytes))
                    .unwrap()
                    .remove(0);
                publisher.send(frame).await.unwrap();
            }
            publisher
                .observe_tracks()
                .wait_for(|s| s.audio_sample.is_some())
                .await
                .unwrap();
            expect_status(
                &mut waiting_peer,
                &mut waiting_reader,
                &mut waiting_data,
                RtmpStatusCode::PlayStart,
            )
            .await;
            let mut viewers = vec![
                (peer, data, task, reader, false),
                (
                    waiting_peer,
                    waiting_data,
                    waiting_task,
                    waiting_reader,
                    false,
                ),
            ];
            for target in ["mixed?tracks=video", "mixed?tracks=audio", "mixed"] {
                let (mut peer, mut data, task) = play_from_center(&handle, target).await;
                let mut reader = Reader::new();
                if target == "mixed?tracks=video" {
                    expect_status(
                        &mut peer,
                        &mut reader,
                        &mut data,
                        RtmpStatusCode::PlayFailed,
                    )
                    .await;
                    assert!(
                        matches!(task.await.unwrap(), Err(RtmpServerError::UnsupportedPlaybackVideo(actual)) if actual == codec)
                    );
                    continue;
                }
                expect_status(&mut peer, &mut reader, &mut data, RtmpStatusCode::PlayStart).await;
                viewers.push((peer, data, task, reader, true));
            }
            publisher.close().await.unwrap();
            for (mut peer, mut data, task, mut reader, expect_script) in viewers {
                let mut audio_seen = 0;
                let mut script_seen = false;
                while audio_seen < audio.len() {
                    let Some(step) = reader.read_chunk(&mut data, false).unwrap() else {
                        assert!(peer.read_buf(&mut data).await.unwrap() > 0);
                        continue;
                    };
                    let Some((message, _)) = step.completed else {
                        continue;
                    };
                    let RtmpChunkMessageBody::RtmpUserMessage(body) = message.chunk_message_body
                    else {
                        continue;
                    };
                    match *body {
                        RtmpUserMessageBody::MetaData { payload } => {
                            let mut decoded = FlvDemuxState::default()
                                .demux_body(FLVTagType::Script, 0, payload)
                                .unwrap();
                            let MediaFrame::Metadata { metadata, .. } = decoded.remove(0) else {
                                panic!("missing script")
                            };
                            if expect_script {
                                assert_eq!(metadata.audio_codec, Some(AudioCodecCommon::AAC));
                                assert_eq!(metadata.audio_sample_rate, Some(44100));
                            }
                            assert_eq!(
                                (metadata.video_codec, metadata.width, metadata.height),
                                (None, None, None)
                            );
                            script_seen = true;
                        }
                        RtmpUserMessageBody::Audio { payload } => {
                            assert_eq!(payload.as_ref(), audio[audio_seen]);
                            audio_seen += 1;
                        }
                        other => panic!("unexpected RTMP media {other:?}"),
                    }
                }
                assert!(!expect_script || script_seen);
                drop(peer);
                task.await.unwrap().unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(5), playback)
            .await
            .unwrap_or_else(|_| panic!("RTMP playback stalled for {codec:?}"));
    }
    center_task.abort();
}

fn capture_failures() -> (
    yams_diagnostics::testing::LogBuffer,
    tracing::subscriber::DefaultGuard,
) {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    (logs, yams_diagnostics::testing::set_default!(subscriber))
}

fn stage_filtered_aggregate(session: &mut RtmpSession, at: Instant, preceding: u32) {
    let mut handshake = vec![0; 1 + 2 * RTMP_HANDSHAKE_SIZE];
    handshake[0] = 3;
    session.engine.feed_inbound(at, &handshake);
    assert!(matches!(
        session.engine.step(at, 0, &[0; 1528], &[0; 1528]).unwrap(),
        Some(crate::engine::RtmpEngineEvent::HandshakeCompleted { .. })
    ));
    session
        .engine
        .accept_publish(at, &crate::engine::RtmpPublishReply::PublishCommand)
        .unwrap();

    let mut sender = Writer::new();
    // Establish the VP8 dimensions before testing a one-frame aggregate
    // prefix. The configuration and keyframe must not enter the blocked batch.
    sender
        .write_video_on_stream(
            1,
            Bytes::from_static(b"\x91vp08\x10\x00\x00\x9d\x01\x2a\x40\x01\xf0\x00"),
            0,
        )
        .unwrap();
    session.engine.feed_inbound(at, &sender.take_bytes());
    let Some(crate::engine::RtmpEngineEvent::IngressMediaFrames(frames)) =
        session.engine.step(at, 0, &[0; 1528], &[0; 1528]).unwrap()
    else {
        panic!("expected the initial VP8 keyframe")
    };
    assert!(matches!(
        frames.as_slice(),
        [MediaFrame::VideoConfig { .. }, key] if key.is_video_key_frame()
    ));
    let video = Bytes::from_static(b"\xa1vp08\x31\x00\x00\x01");
    for timestamp in 0..preceding {
        sender
            .write_video_on_stream(1, video.clone(), timestamp)
            .unwrap();
    }
    let mut input = sender.take_bytes();
    // The first sub-tag is a complete VP8 frame. The second is filtered.
    // RTMP fmt=0, csid=6, message type=22, message stream id=1.
    input.extend_from_slice(&[6, 0, 0, 31, 0, 0, 46, 22, 1, 0, 0, 0]);
    input.extend_from_slice(&[9, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0]);
    input.extend_from_slice(&video);
    input.extend_from_slice(&20u32.to_be_bytes());
    input.extend_from_slice(&[0x29, 0, 0, 7, 0, 0, 1, 0, 0, 0, 0]);
    input.extend_from_slice(b"PRIVATE");
    input.extend_from_slice(&18u32.to_be_bytes());
    session.engine.feed_inbound(at, &input);
}

#[tokio::test]
async fn aggregate_failure_at_batch_end_precedes_eof_and_an_expired_write_deadline() {
    let (mut session, mut peer) = idle_session().await;
    stage_filtered_aggregate(&mut session, Instant::now() - Duration::from_secs(2), 31);
    peer.shutdown().await.unwrap();
    assert!(session.engine.poll_timeout().unwrap() < Instant::now());

    let (logs, _guard) = capture_failures();
    let result = session.run().await;
    assert!(matches!(result, Err(RtmpServerError::Aggregate(_))));
    assert!(!session.engine.has_pending_aggregate_error());
    assert!(logs.contents().is_empty());
    assert_eq!(
        crate::server::record_session_result("aggregate", result),
        "error"
    );
    let output = logs.contents();
    assert_eq!(output.lines().count(), 1);
    for fact in [
        "rtmp.session",
        "flv.filtered_aggregate_tag",
        "index=1",
        "prefix_frames=1",
    ] {
        assert!(output.contains(fact), "{output}");
    }
    assert!(!output.contains("PRIVATE"));
}

#[tokio::test(flavor = "current_thread")]
async fn aggregate_failure_precedes_backpressured_prefix_eof_and_write_stall() {
    use flv_adapter::errors::FlvAdapterError;
    use stream_center::{
        events::{PublishError, PublishRequest},
        stream_source::PublishProtocol,
    };
    use tokio_util::sync::CancellationToken;

    enum Interrupt {
        HalfClose,
        WriteStall,
        Shutdown,
    }

    let mut center = StreamCenter::default();
    let handle = center.handle();
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    let task = tokio::spawn(async move { center.run_until(shutdown.cancelled()).await });
    for interrupt in [
        Interrupt::HalfClose,
        Interrupt::WriteStall,
        Interrupt::Shutdown,
    ] {
        let (mut session, mut peer) = idle_session().await;
        session.center = handle.clone();
        let publication = session
            .center
            .publish(PublishRequest::new(
                PublishProtocol::RTMP,
                StreamIdentifier::new("live".into(), "aggregate".into()).unwrap(),
            ))
            .await
            .unwrap();
        stage_filtered_aggregate(&mut session, Instant::now() - Duration::from_secs(2), 0);
        let session_stop = stop.child_token();
        let expected = match interrupt {
            Interrupt::HalfClose => {
                session.engine.discard_outbound();
                peer.shutdown().await.unwrap();
                // Wait for the FIN before filling the real publication queue.
                assert_eq!(session.reader.read(&mut [0]).await.unwrap(), 0);
                Some("io.unexpected_eof")
            }
            Interrupt::WriteStall => {
                assert!(session.engine.has_pending_outbound());
                assert!(session.engine.poll_timeout().unwrap() < Instant::now());
                Some("rtmp.write_stall")
            }
            Interrupt::Shutdown => {
                session.engine.discard_outbound();
                session_stop.cancel();
                None
            }
        };
        let pending = session.engine.pending_outbound_len();

        // The source runs on this same thread. It cannot release a slot
        // before the first poll of the session's backpressured send.
        let filler = MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::default(),
        };
        loop {
            match publication.try_send(filler.clone()) {
                Ok(()) => {}
                Err(PublishError::Full(_)) => break,
                Err(other) => panic!("unexpected publication failure: {other}"),
            }
        }
        session.role = ActiveStreamRole::Publishing(publication);
        let (logs, guard) = capture_failures();
        let result = tokio::select! {
            biased;
            result = tokio::task::unconstrained(session.run()) => Some(result),
            _ = session_stop.cancelled() => None,
        };
        let reason = if let Some(secondary) = expected {
            let result = result.expect("the FIN or expired writer must interrupt the blocked send");
            let Err(error @ RtmpServerError::Aggregate(_)) = &result else {
                panic!("the aggregate parse error must remain primary")
            };
            assert!(matches!(
                yams_diagnostics::find_source::<FlvAdapterError>(error),
                Some(FlvAdapterError::FilteredAggregateTag { offset: 24, .. })
            ));
            assert!(!session.engine.has_pending_aggregate_error());
            assert_eq!(session.engine.pending_outbound_len(), pending);
            let reason = crate::server::record_session_result(session.session_id(), result);
            assert_eq!(reason, "error");
            let output = logs.contents();
            assert_eq!(output.lines().count(), 2, "{output}");
            let mut lines = output.lines();
            let delivery = lines.next().unwrap();
            assert!(
                delivery.contains("WARN")
                    && delivery.contains("rtmp.aggregate_prefix")
                    && delivery.contains(secondary),
                "{output}"
            );
            let primary = lines.next().unwrap();
            assert!(
                primary.contains("ERROR")
                    && primary.contains("flv.filtered_aggregate_tag")
                    && primary.contains("prefix_frames=1"),
                "{output}"
            );
            assert!(
                output
                    .lines()
                    .all(|line| line.contains(session.session_id()))
            );
            assert!(!output.contains("PRIVATE"));
            reason
        } else {
            assert!(result.is_none());
            assert!(session.engine.has_pending_aggregate_error());
            assert!(logs.contents().is_empty());
            "server_shutdown"
        };
        drop(guard);
        session.clean_up_with_reason(reason).await.unwrap();
    }
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn partial_write_stall_is_logged_once_and_never_archived_as_graceful() {
    let (mut session, _peer) = idle_session().await;
    let past = Instant::now() - Duration::from_secs(2);
    let mut handshake = vec![0; 1 + RTMP_HANDSHAKE_SIZE];
    handshake[0] = 3;
    session.engine.feed_inbound(past, &handshake);
    session
        .engine
        .step(past, 0, &[0; 1528], &[0; 1528])
        .unwrap();
    let queued = session.engine.pending_outbound_len();
    assert!(queued > 42);
    session.engine.on_outbound_written(past, 42);

    let (logs, _guard) = capture_failures();
    let result = session.run().await;
    assert!(
        matches!(result, Err(RtmpServerError::Timeout(RtmpTimeoutKind::WriteStall {
        pending_bytes, timeout_ms: 1000
    })) if pending_bytes == queued - 42)
    );
    assert!(logs.contents().is_empty());
    assert_eq!(
        crate::server::record_session_result("stalled", result),
        "error"
    );
    let (mut idle, _other_peer) = idle_session().await;
    idle.engine
        .feed_inbound(Instant::now() - Duration::from_secs(61), &[3]);
    let result = idle.run().await;
    assert_eq!(
        crate::server::record_session_result("idle", result),
        "graceful"
    );
    let output = logs.contents();
    assert_eq!(output.lines().count(), 1);
    for fact in [
        "rtmp.session",
        "rtmp.write_stall",
        "stalled",
        "timeout_ms=1000",
        &format!("pending_bytes={}", queued - 42),
    ] {
        assert!(output.contains(fact), "{output}");
    }
}

#[tokio::test(start_paused = true)]
async fn grant_expiry_and_command_deadline_are_distinct_while_waiting_on_the_center() {
    let (mut session, _peer) = idle_session().await;
    let wait = std::future::pending::<()>();
    let error = session.external("publish", wait).await.unwrap_err();
    assert!(matches!(
        error,
        RtmpServerError::OperationTimeout { stage: "publish" }
    ));
    let expiry = tokio::time::Instant::now() + Duration::from_secs(1);
    let error = RtmpSession::<TcpStream>::drive_external(
        &mut session.reader,
        &mut session.writer,
        &mut session.engine,
        &mut session.obs,
        Some(expiry),
        "send_media",
        std::future::pending::<()>(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RtmpServerError::AuthDenied(server_utils::auth::AuthError::Forbidden { .. })
    ));
    assert!(matches!(
        yams_diagnostics::find_source::<server_utils::auth::AuthError>(&error),
        Some(server_utils::auth::AuthError::Forbidden { .. })
    ));
    assert_eq!(error.reason().code(), "auth.forbidden");
}

#[tokio::test]
async fn tcp_loopback_publish_and_full_duplex_play_with_live_ping() {
    tokio::time::timeout(Duration::from_secs(3), tcp_loopback_inner())
        .await
        .expect("tcp_loopback timed out");
}

#[derive(Debug)]
struct LoopbackPolicy;

impl Authenticator for LoopbackPolicy {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            assert_eq!(request.meta.protocol, AuthProtocol::Rtmp);
            assert!(request.meta.peer_addr.unwrap().ip().is_loopback());
            let AuthCredential::QueryToken(value) = request.credential else {
                panic!("missing query token")
            };
            let role = value.strip_prefix("PRIVATE-").unwrap().to_owned();
            Ok(Identity::authenticated("test", role))
        })
    }
}

async fn tcp_loopback_inner() {
    let mut center = StreamCenter::default();
    let center_tx = center.handle();
    let center_task = tokio::spawn(async move {
        let _ = center.run().await;
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_center_tx = center_tx.clone();

    let accept_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (sock, _) = listener.accept().await.unwrap();
            let tx = server_center_tx.clone();
            tokio::spawn(async move {
                let mut sess = RtmpSession::new(
                    sock,
                    tx,
                    RtmpSessionConfig {
                        chunk_size: ChunkSize::try_from(4096).unwrap(),
                        write_timeout_ms: 5_000,
                        read_timeout_ms: 5_000,
                    },
                    server_utils::auth::AdmissionService::new(
                        Arc::new(LoopbackPolicy),
                        Arc::new(LoopbackPolicy),
                    ),
                );
                let _ = sess.run().await;
                let _ = sess.clean_up().await;
            });
        }
    });

    // 1. Connect Publisher
    let mut pub_sock = TcpStream::connect(addr).await.unwrap();
    let mut pub_rx = client_simple_handshake(&mut pub_sock).await;
    let mut pub_reader = Reader::new();

    let mut pub_writer = Writer::new();
    pub_writer
        .write_set_chunk_size(ChunkSize::try_from(4096).unwrap())
        .unwrap();
    pub_writer
        .write_connect_request(ConnectCommandRequest::new(ConnectCommandRequestObject {
            app: "live?token=PRIVATE-publisher".to_owned(),
            tc_url: format!("rtmp://{addr}/live?token=PRIVATE-ignored"),
            ..Default::default()
        }))
        .unwrap();
    pub_writer
        .write_create_stream_request(CreateStreamCommandRequest::new(2.0))
        .unwrap();
    pub_writer
        .write_publish_request(PublishCommand::new("test_stream", "live"))
        .unwrap();
    pub_sock.write_all(&pub_writer.take_bytes()).await.unwrap();

    expect_status(
        &mut pub_sock,
        &mut pub_reader,
        &mut pub_rx,
        RtmpStatusCode::PublishStart,
    )
    .await;

    // 2. Connect Player
    let mut play_sock = TcpStream::connect(addr).await.unwrap();
    let mut play_rx = client_simple_handshake(&mut play_sock).await;
    let mut play_reader = Reader::new();

    let mut play_writer = Writer::new();
    play_writer
        .write_connect_request(ConnectCommandRequest::new(ConnectCommandRequestObject {
            app: "live?token=PRIVATE-connection".to_owned(),
            tc_url: format!("rtmp://{addr}/live"),
            ..Default::default()
        }))
        .unwrap();
    play_writer
        .write_create_stream_request(CreateStreamCommandRequest::new(2.0))
        .unwrap();
    play_writer
        .write_play_request(PlayCommand::new(
            "test_stream?replayGops=0&token=PRIVATE-player",
            -2,
            -1,
            false,
        ))
        .unwrap();
    play_sock
        .write_all(&play_writer.take_bytes())
        .await
        .unwrap();

    expect_status(
        &mut play_sock,
        &mut play_reader,
        &mut play_rx,
        RtmpStatusCode::PlayStart,
    )
    .await;

    let stream = StreamIdentifier::new("live".into(), "test_stream".into()).unwrap();
    let description = center_tx.describe(&stream).await.unwrap();
    assert!(!format!("{description:?}").contains("PRIVATE"));
    assert_eq!(description.publisher_attributes.label(), Some("publisher"));
    assert_eq!(
        description.publisher_endpoint.peer_addr,
        Some(pub_sock.local_addr().unwrap())
    );
    let player = description.subscribers.values().next().unwrap();
    assert_eq!(player.attributes.label(), Some("player"));
    assert_eq!(
        player.endpoint.peer_addr,
        Some(play_sock.local_addr().unwrap())
    );
    assert_eq!(player.options.replay(), ReplayPolicy::LiveOnly);

    // 3. Publisher sends Enhanced-RTMP VP8 video + Opus audio (so MixQueue has both A+V and pops immediately!),
    // AND Player simultaneously sends PingRequest(4242)!
    let vp8_frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(33),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[
                0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
            ]),
        },
    };
    let opus_frame = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            33_000_000,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
    };

    let expected_vp8_payload = flv_adapter::media_frame_to_flv_tag(&vp8_frame, 4)
        .unwrap()
        .body_with_filter
        .encode_to_bytes()
        .unwrap();
    let opus_payload = flv_adapter::media_frame_to_flv_tag(&opus_frame, 4)
        .unwrap()
        .body_with_filter
        .encode_to_bytes()
        .unwrap();

    pub_writer
        .write_video(expected_vp8_payload.clone(), 33)
        .unwrap();
    pub_writer.write_audio(opus_payload, 33).unwrap();
    // Send second video frame so subscriber gets both GOP-dump and live frame
    pub_writer
        .write_video(expected_vp8_payload.clone(), 66)
        .unwrap();
    pub_sock.write_all(&pub_writer.take_bytes()).await.unwrap();

    play_writer.write_ping_request(4242).unwrap();
    play_sock
        .write_all(&play_writer.take_bytes())
        .await
        .unwrap();

    let mut got_vp8_config = false;
    let mut got_video = false;
    let mut got_pong = false;
    while !(got_video && got_pong) {
        loop {
            match play_reader.read_chunk(&mut play_rx, false) {
                Ok(Some(rtmp_formats::chunk::reader::InboundChunkStep {
                    completed: Some((msg, _)),
                    ..
                })) => match msg.chunk_message_body {
                    RtmpChunkMessageBody::RtmpUserMessage(body) => {
                        if let RtmpUserMessageBody::Video { payload } = *body {
                            if got_vp8_config {
                                assert_eq!(payload, expected_vp8_payload);
                                got_video = true;
                            } else {
                                // SequenceStart with vpcC for the in-band 320x240 keyframe.
                                assert_eq!(
                                    payload.as_ref(),
                                    b"\x90vp08\x01\0\0\0\0\x14\x80\x02\x02\x02\0\0"
                                );
                                got_vp8_config = true;
                            }
                        }
                    }
                    RtmpChunkMessageBody::UserControl(UserControlEvent::PingResponse {
                        timestamp: 4242,
                    }) => {
                        got_pong = true;
                    }
                    _ => {}
                },
                Ok(None) => break,
                Ok(Some(rtmp_formats::chunk::reader::InboundChunkStep {
                    completed: None, ..
                })) => continue,
                Err(e) => panic!("play media decode error: {e:?}"),
            }
        }
        if !(got_video && got_pong) {
            play_sock.read_buf(&mut play_rx).await.unwrap();
        }
    }

    drop(play_sock);
    drop(pub_sock);
    let _ = accept_task.await;
    center_task.abort();
}

impl AccessPolicy for LoopbackPolicy {
    fn evaluate(
        &self,
        request: PolicyInput<'_>,
    ) -> Result<Decision, server_utils::auth::AuthError> {
        let (stream, role) = match request.action {
            Action::Publish(intent) => (&intent.stream, "publisher"),
            Action::Play(intent) => {
                assert_eq!(intent.options.replay(), ReplayPolicy::LiveOnly);
                (&intent.stream, "player")
            }
            _ => panic!("unexpected RTMP action"),
        };
        assert_eq!(stream.to_string(), "live/test_stream");
        assert_eq!(
            request.subject,
            &server_utils::auth::Subject::Authenticated {
                issuer: "test".into(),
                id: role.into()
            }
        );
        Ok(Decision::Allow(Approval {
            attributes: PublicAttributes::new(role.into()).unwrap(),
            ..Default::default()
        }))
    }
}

#[tokio::test]
async fn repeated_publish_authorization_can_only_shorten_the_active_grant() {
    use server_utils::auth::{PublishIntent, RequestMeta, Subject, authorize};
    let service = AdmissionService::new(Arc::new(LoopbackPolicy), Arc::new(LoopbackPolicy));
    let request = authorize(
        &service,
        RequestMeta::new(
            AuthProtocol::Rtmp,
            Some("127.0.0.1:1234".parse().unwrap()),
            None,
        ),
        PublishIntent {
            stream: StreamIdentifier::new("live".into(), "test_stream".into()).unwrap(),
        },
        &AuthCredential::QueryToken("PRIVATE-publisher".into()),
    )
    .await
    .unwrap();
    let mut active = request.grant().clone();
    let expiry = tokio::time::Instant::now() + Duration::from_secs(60);
    active.expires_at = Some(expiry);
    let mut next = active.clone();
    next.expires_at = Some(expiry + Duration::from_millis(1));
    assert!(binding::confirm_publish_grant(&mut active, &next));
    assert_eq!(active.expires_at, Some(expiry));
    next.expires_at = Some(expiry - Duration::from_secs(1));
    assert!(binding::confirm_publish_grant(&mut active, &next));
    assert_eq!(active.expires_at, next.expires_at);
    next.attributes = PublicAttributes::default();
    assert!(!binding::confirm_publish_grant(&mut active, &next));
    active.subject = Subject::Anonymous;
    assert!(!binding::confirm_publish_grant(
        &mut active.clone(),
        &active
    ));
}
