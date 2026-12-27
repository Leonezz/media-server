use std::net::{IpAddr, Ipv4Addr};

use client_utils::{dial::DialStage, errors::ClientUtilsError, tap::NoopTap};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use rtsp_formats::{RtspMessage, RtspMessageFramed, consts::status::RtspStatus};
use tokio::io::{DuplexStream, duplex};
use tokio_util::{
    bytes::{Bytes, BytesMut},
    codec::Decoder,
};

use super::*;

struct ScriptedPublishMedia {
    tracks: RtspPublishTracks,
    frames: Vec<MediaFrame>,
}

impl ScriptedPublishMedia {
    fn vp8(frames: Vec<MediaFrame>) -> Self {
        Self {
            tracks: RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), None),
            frames,
        }
    }
}

impl Media for ScriptedPublishMedia {
    fn tracks(&self) -> Option<&RtspPublishTracks> {
        Some(&self.tracks)
    }

    async fn progress(&mut self) -> RtspClientResult<MediaProgress> {
        if self.frames.is_empty() {
            Ok(MediaProgress::End)
        } else {
            Ok(MediaProgress::Frame(Box::new(self.frames.remove(0))))
        }
    }
}

struct IdlePullMedia;

impl Media for IdlePullMedia {
    async fn progress(&mut self) -> RtspClientResult<MediaProgress> {
        std::future::pending().await
    }
}

fn sample_vp8_frame(ms: u64, size: usize) -> MediaFrame {
    let mut raw = vec![0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0];
    raw.resize(size, 0x5a);
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(raw),
        },
    }
}

fn build_duplex_session<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    config: &RtspClientConfig,
    tracks: Option<&RtspPublishTracks>,
) -> Session<S> {
    let now = now_std();
    let target = RtspTargetUrl::parse("rtsp://127.0.0.1:8554/live/test").unwrap();
    let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51000);
    let peer_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8554);
    let anchor = ClockAnchor::now();
    let engine = match tracks {
        Some(t) => RtspClientEngine::new_publish(
            target,
            peer_addr.ip(),
            t,
            config.engine.clone(),
            anchor,
            now,
        )
        .unwrap(),
        None => {
            RtspClientEngine::new_play(target, peer_addr.ip(), config.engine.clone(), anchor, now)
        }
    };
    let (reader, tcp) = tokio::io::split(stream);
    Session {
        engine,
        reader,
        tcp,
        udp: UdpTracks::default(),
        local_addr,
        peer_addr,
        negotiated: Vec::new(),
        video_setup: false,
        fell_back: false,
        pending: None,
        play_started: None,
        setup_deadline: now + config.connect_timeout,
        tcp_unclean: false,
        keepalive_failures: Default::default(),
        multicast_interface: std::net::Ipv4Addr::UNSPECIFIED,
    }
}

async fn read_next_rtsp_request(peer: &mut DuplexStream, buf: &mut BytesMut) -> String {
    let mut codec = RtspMessageFramed::default();
    let mut scratch = [0u8; 4096];
    loop {
        if let Some(msg) = codec.decode(buf).unwrap() {
            if let RtspMessage::Request(req) = msg {
                return req.method().to_string();
            }
            continue;
        }
        let n = peer.read(&mut scratch).await.unwrap();
        assert!(n > 0, "unexpected EOF while waiting for RTSP request");
        buf.extend_from_slice(&scratch[..n]);
    }
}

async fn complete_publish_handshake(peer: &mut DuplexStream, buf: &mut BytesMut) {
    assert_eq!(read_next_rtsp_request(peer, buf).await, "ANNOUNCE");
    peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(read_next_rtsp_request(peer, buf).await, "SETUP");
    peer.write_all(
        b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: sess-1\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=RECORD\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(read_next_rtsp_request(peer, buf).await, "RECORD");
    peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: sess-1\r\n\r\n")
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn teardown_skipped_when_outbound_pending_or_transport_error() {
    let mut config = RtspClientConfig::default();
    config.engine.send_options = false;
    config.engine.transport = RtspTransportPreference::TcpInterleaved;
    config.engine.write_timeout = Duration::from_secs(1);

    let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 4096)]);
    // Small duplex buffer so the 4 KiB frame stalls mid-write after handshake.
    let (client_io, mut server_io) = duplex(512);
    let mut session = build_duplex_session(client_io, &config, media.tracks());

    assert!(
        !session.can_teardown_on_error(&RtspClientError::UnexpectedStatus {
            method: "SETUP",
            status: RtspStatus::BadRequest,
        }),
        "cannot teardown before a Session header is established"
    );

    let mut server_buf = BytesMut::new();
    let server = async {
        complete_publish_handshake(&mut server_io, &mut server_buf).await;
        // Stop reading so the client's 4 KiB interleaved RTP batch stalls.
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    let mut tap = NoopTap;
    let mut controls = None;
    let (drive_res, ()) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    let err = drive_res.err().expect("stalled write must fail");
    assert!(matches!(err, RtspClientError::WriteStallTimeout(_)));
    assert!(!session.can_teardown_on_error(&err));
    assert!(session.engine.has_pending_outbound());
    assert!(
        !std::str::from_utf8(session.engine.out_buf())
            .unwrap_or("")
            .contains("TEARDOWN"),
        "TEARDOWN must not be appended onto unsent outbound bytes"
    );

    for non_teardown_err in [
        RtspClientError::WriteStallTimeout(Duration::from_secs(1)),
        RtspClientError::ReadIdleTimeout(Duration::from_secs(1)),
        RtspClientError::UnexpectedEof("eof"),
        RtspClientError::Io(std::io::ErrorKind::BrokenPipe.into()),
        RtspClientError::ClientUtils(ClientUtilsError::Network(
            client_utils::errors::NetworkError::DialTimeout(DialStage::Protocol),
        )),
        RtspClientError::ClientUtils(ClientUtilsError::Cancelled),
    ] {
        session.tcp_unclean = false;
        let rem = session.engine.out_buf().len();
        if rem > 0 {
            session.engine.on_outbound_written(now_std(), rem);
        }
        assert!(!session.can_teardown_on_error(&non_teardown_err));
    }

    // Only a clean TCP transport with an established session_id and an application error allows teardown.
    assert!(
        session.can_teardown_on_error(&RtspClientError::UnexpectedStatus {
            method: "RECORD",
            status: RtspStatus::InternalServerError,
        })
    );
}

#[tokio::test(start_paused = true)]
async fn publish_eof_surfaces_flush_error_and_teardown_bounds_wait_honors_stop_and_allows_clean_eof()
 {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let config = RtspClientConfig {
        connect_timeout: Duration::from_secs(5),
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            write_timeout: Duration::from_millis(600),
            ..Default::default()
        },
        ..Default::default()
    };

    // 1. Peer drops TCP before queued media finishes flushing at source EOF -> surfaces Io error.
    {
        let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 2048)]);
        let (client_io, mut server_io) = duplex(512);
        let mut session = build_duplex_session(client_io, &config, media.tracks());
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_publish_handshake(&mut server_io, &mut server_buf).await;
            drop(server_io);
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (res, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(
            res.is_err(),
            "publish EOF must surface media flush failure when peer drops before drain"
        );
    }

    // 2. Peer closes TCP cleanly right after reading TEARDOWN -> succeeds cleanly.
    {
        let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 120)]);
        let (client_io, mut server_io) = duplex(8192);
        let mut session = build_duplex_session(client_io, &config, media.tracks());
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_publish_handshake(&mut server_io, &mut server_buf).await;
            assert_eq!(
                read_next_rtsp_request(&mut server_io, &mut server_buf).await,
                "TEARDOWN"
            );
            drop(server_io);
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (res, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(matches!(res, Ok(Exit::Complete)));
    }

    // 3. Peer never replies to TEARDOWN -> bounded by min(connect_timeout, write_timeout, 2s) = 600ms.
    {
        let mut media = ScriptedPublishMedia::vp8(Vec::new());
        let (client_io, mut server_io) = duplex(8192);
        let mut session = build_duplex_session(client_io, &config, media.tracks());
        let start = tokio::time::Instant::now();
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_publish_handshake(&mut server_io, &mut server_buf).await;
            assert_eq!(
                read_next_rtsp_request(&mut server_io, &mut server_buf).await,
                "TEARDOWN"
            );
            server_io
        };
        let mut controls = None;
        let ((res, elapsed), _held_server_io) = tokio::join!(
            async {
                let r = session
                    .drive(&config, &mut NoopTap, &mut media, &mut controls)
                    .await;
                (r, start.elapsed())
            },
            server
        );
        assert!(matches!(res, Ok(Exit::Complete)));
        assert_eq!(elapsed, Duration::from_millis(600));
        let output = logs.contents();
        assert!(output.contains("rtsp.teardown_timeout"), "{output}");
        assert!(output.contains("timeout_ms=600"), "{output}");
    }

    // 4. ClientControl::Stop during stalled TEARDOWN aborts wait immediately.
    {
        let mut media = ScriptedPublishMedia::vp8(Vec::new());
        let (client_io, mut server_io) = duplex(8192);
        let mut session = build_duplex_session(client_io, &config, media.tracks());
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
        let start = tokio::time::Instant::now();
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_publish_handshake(&mut server_io, &mut server_buf).await;
            assert_eq!(
                read_next_rtsp_request(&mut server_io, &mut server_buf).await,
                "TEARDOWN"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            ctrl_tx.send(ClientControl::Stop).await.unwrap();
        };
        let mut tap = NoopTap;
        let mut controls = Some(&mut ctrl_rx);
        let (res, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(matches!(res, Ok(Exit::Complete)));
        assert_eq!(start.elapsed(), Duration::from_millis(50));
    }
}

#[tokio::test(start_paused = true)]
async fn pull_enforces_setup_deadline_before_play_starts() {
    let config = RtspClientConfig {
        connect_timeout: Duration::from_millis(800),
        engine: RtspClientEngineConfig {
            read_timeout: Duration::from_secs(30),
            ..Default::default()
        },
        ..Default::default()
    };

    let (client_io, _server_io) = duplex(4096);
    let mut session = build_duplex_session(client_io, &config, None);
    let mut media = IdlePullMedia;
    let mut controls = None;
    let start = tokio::time::Instant::now();
    let err = session
        .drive(&config, &mut NoopTap, &mut media, &mut controls)
        .await
        .err()
        .expect("stalled RTSP pull setup must time out");
    assert!(matches!(
        err,
        RtspClientError::ClientUtils(ClientUtilsError::Network(
            client_utils::errors::NetworkError::DialTimeout(DialStage::Protocol)
        ))
    ));
    assert_eq!(start.elapsed(), Duration::from_millis(800));
}

#[tokio::test(start_paused = true)]
async fn cancellation_returns_err_cancelled_and_stop_skips_teardown_when_outbound_pending() {
    // 1. CancellationToken during active session returns Err(Cancelled)
    {
        let config = RtspClientConfig::default();
        let cancel = config.session.cancellation.clone();
        let (client_io, _server_io) = duplex(4096);
        let mut session = build_duplex_session(client_io, &config, None);
        let mut media = IdlePullMedia;
        let mut controls = None;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.cancel();
        });
        let err = session
            .drive(&config, &mut NoopTap, &mut media, &mut controls)
            .await
            .err()
            .expect("CancellationToken must fail with Cancelled");
        assert!(matches!(
            err,
            RtspClientError::ClientUtils(ClientUtilsError::Cancelled)
        ));
    }

    // 2. CancellationToken during publish EOF flush_media_outbound returns Err(Cancelled)
    {
        let mut config = RtspClientConfig::default();
        config.engine.send_options = false;
        config.engine.transport = RtspTransportPreference::TcpInterleaved;
        config.engine.write_timeout = Duration::from_secs(5);
        let cancel = config.session.cancellation.clone();

        let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 4096)]);
        let (client_io, mut server_io) = duplex(512);
        let mut session = build_duplex_session(client_io, &config, media.tracks());
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_publish_handshake(&mut server_io, &mut server_buf).await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel.cancel();
            server_io
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (res, _held) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(matches!(
            res,
            Err(RtspClientError::ClientUtils(ClientUtilsError::Cancelled))
        ));
    }

    // 3. ClientControl::Stop while TCP out_buf() has unsent interleaved RTP bytes skips TEARDOWN immediately
    {
        let mut config = RtspClientConfig::default();
        config.engine.send_options = false;
        config.engine.transport = RtspTransportPreference::TcpInterleaved;
        config.engine.write_timeout = Duration::from_secs(5);

        // Keep 2 frames so MediaEnd has not fired yet when Frame 0 stalls in out_buf()
        let mut media =
            ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 4096), sample_vp8_frame(33, 512)]);
        let (client_io, mut server_io) = duplex(512);
        let mut session = build_duplex_session(client_io, &config, media.tracks());
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
        let start = tokio::time::Instant::now();
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_publish_handshake(&mut server_io, &mut server_buf).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            ctrl_tx.send(ClientControl::Stop).await.unwrap();
            server_io
        };
        let mut controls = Some(&mut ctrl_rx);
        let ((res, elapsed), _held) = tokio::join!(
            async {
                let r = session
                    .drive(&config, &mut NoopTap, &mut media, &mut controls)
                    .await;
                (r, start.elapsed())
            },
            server
        );
        assert!(matches!(res, Ok(Exit::Complete)));
        assert_eq!(
            elapsed,
            Duration::from_millis(40),
            "Stop must not block for 2s when out_buf() has unsent bytes"
        );
        assert!(session.engine.has_pending_outbound());
        assert!(
            !String::from_utf8_lossy(session.engine.out_buf()).contains("TEARDOWN"),
            "TEARDOWN must never be appended behind a half-written TCP interleaved frame"
        );
    }
}

async fn complete_play_handshake(peer: &mut DuplexStream, buf: &mut BytesMut) {
    let sdp = "v=0\r\n\
o=- 0 0 IN IP4 0.0.0.0\r\n\
s=live/test\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=control:control=video\r\n";
    play_handshake_with_sdp(peer, buf, sdp).await;
}

async fn play_handshake_with_sdp(peer: &mut DuplexStream, buf: &mut BytesMut, sdp: &str) {
    assert_eq!(read_next_rtsp_request(peer, buf).await, "DESCRIBE");
    let describe = format!(
        "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Base: rtsp://127.0.0.1:8554/live/test\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
        sdp.len(),
        sdp
    );
    peer.write_all(describe.as_bytes()).await.unwrap();
    assert_eq!(read_next_rtsp_request(peer, buf).await, "SETUP");
    peer.write_all(
        b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: sess-play;timeout=4\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(read_next_rtsp_request(peer, buf).await, "PLAY");
    peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: sess-play;timeout=4\r\n\r\n")
        .await
        .unwrap();
}

fn encode_interleaved_vp8_frame(
    egress: &mut rtp_adapter::engine::RtpEgressTrackEngine,
    ms: u64,
) -> Bytes {
    use rtsp_formats::interleaved::RtspInterleavedPacket;
    use tokio_util::codec::Encoder;
    use wire_codec::WireEncode;

    egress.begin_frame(sample_vp8_frame(ms, 180)).unwrap();
    let pkts = egress.take_transport_batch().unwrap();
    let mut codec = RtspMessageFramed::default();
    let mut dst = BytesMut::new();
    for pkt in pkts {
        codec
            .encode(
                RtspMessage::Interleaved(
                    RtspInterleavedPacket::try_new(0, pkt.encode_to_bytes().unwrap()).unwrap(),
                ),
                &mut dst,
            )
            .unwrap();
    }
    dst.freeze()
}

struct SlowDrainPullMedia {
    capacity: usize,
    buffered: usize,
    delivered: usize,
    step_delay: Duration,
    finish_delay: Duration,
}

impl Media for SlowDrainPullMedia {
    fn can_accept(&self, _item: &SequencedMediaFrame) -> bool {
        self.buffered < self.capacity
    }

    fn deliver(&mut self, _item: SequencedMediaFrame) -> RtspClientResult<()> {
        self.buffered += 1;
        Ok(())
    }

    async fn progress(&mut self) -> RtspClientResult<MediaProgress> {
        if self.buffered == 0 {
            std::future::pending().await
        } else {
            tokio::time::sleep(self.step_delay).await;
            self.buffered -= 1;
            self.delivered += 1;
            Ok(MediaProgress::Advanced)
        }
    }

    async fn finish(&mut self) -> ClientUtilsResult<()> {
        while self.buffered > 0 {
            tokio::time::sleep(self.step_delay).await;
            self.buffered -= 1;
            self.delivered += 1;
        }
        tokio::time::sleep(self.finish_delay).await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn teardown_exits_immediately_on_non_200_response_without_waiting_for_sleep() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let config = RtspClientConfig {
        connect_timeout: Duration::from_secs(5),
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            write_timeout: Duration::from_secs(5),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut media = ScriptedPublishMedia::vp8(Vec::new());
    let (client_io, mut server_io) = duplex(8192);
    let mut session = build_duplex_session(client_io, &config, media.tracks());
    let start = tokio::time::Instant::now();
    let mut server_buf = BytesMut::new();
    let server = async {
        complete_publish_handshake(&mut server_io, &mut server_buf).await;
        assert_eq!(
            read_next_rtsp_request(&mut server_io, &mut server_buf).await,
            "TEARDOWN"
        );
        // Reply 454 Session Not Found while keeping TCP socket open!
        server_io
            .write_all(b"RTSP/1.0 454 Session Not Found\r\nCSeq: 4\r\n\r\n")
            .await
            .unwrap();
        server_io
    };
    let mut controls = None;
    let ((res, elapsed), _held_server_io) = tokio::join!(
        async {
            let r = session
                .drive(&config, &mut NoopTap, &mut media, &mut controls)
                .await;
            (r, start.elapsed())
        },
        server
    );
    assert!(matches!(res, Ok(Exit::Complete)));
    assert_eq!(
        elapsed,
        Duration::ZERO,
        "non-200 TEARDOWN response must exit immediately instead of waiting 2s"
    );
    let output = logs.contents();
    assert_eq!(output.matches("status=454").count(), 1, "{output}");
    assert!(!output.contains("sess-1"), "{output}");
}

#[tokio::test(start_paused = true)]
async fn keepalive_rejections_are_sampled_without_ending_the_stream_or_logging_peer_fields() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let config = RtspClientConfig {
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            read_timeout: Duration::from_secs(10),
            ..Default::default()
        },
        ..Default::default()
    };
    let (client, mut peer) = duplex(16384);
    let mut session = build_duplex_session(client, &config, None);
    let server = async {
        let mut buf = BytesMut::new();
        complete_play_handshake(&mut peer, &mut buf).await;
        for seq in 4..=11 {
            assert_eq!(
                read_next_rtsp_request(&mut peer, &mut buf).await,
                "GET_PARAMETER"
            );
            let status = match seq {
                4 => "454 Session Not Found",
                5 => "401 Unauthorized",
                11 => "200 OK",
                _ => "500 Internal Server Error",
            };
            let reply = format!("RTSP/1.0 {status}\r\nCSeq: {seq}\r\nSession: PRIVATE\r\n\r\n");
            peer.write_all(reply.as_bytes()).await.unwrap();
            if seq == 4 {
                peer.write_all(reply.as_bytes()).await.unwrap(); // stale duplicate
            }
        }
        assert_eq!(
            read_next_rtsp_request(&mut peer, &mut buf).await,
            "GET_PARAMETER"
        );
        config.session.cancellation.cancel();
    };
    let mut tap = NoopTap;
    let mut controls = None;
    let mut media = IdlePullMedia;
    let (result, ()) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    assert!(matches!(
        result,
        Err(RtspClientError::ClientUtils(ClientUtilsError::Cancelled))
    ));
    let text = logs.contents();
    assert_eq!(
        text.matches("operation=\"rtsp.keepalive\"").count(),
        3,
        "{text}"
    );
    for part in [
        "method=GET_PARAMETER",
        "status=454",
        "cseq=4",
        "status=401",
        "cseq=5",
        "status=500",
        "cseq=7",
        "count=4",
        "rtsp.unmatched_response",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains("PRIVATE"));
}

#[tokio::test(start_paused = true)]
async fn a_backpressured_player_still_maintains_the_rtsp_session() {
    let config = RtspClientConfig {
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            read_timeout: Duration::from_millis(400),
            ..Default::default()
        },
        ..Default::default()
    };
    let (client, mut peer) = duplex(16384);
    let mut session = build_duplex_session(client, &config, None);
    let mut media = SlowDrainPullMedia {
        capacity: 1,
        buffered: 0,
        delivered: 0,
        step_delay: Duration::from_secs(6),
        finish_delay: Duration::ZERO,
    };
    let server = async {
        let mut buf = BytesMut::new();
        complete_play_handshake(&mut peer, &mut buf).await;
        let rtpmap = sdp_formats::attributes::rtpmap::RtpMap {
            payload_type: 96,
            encoding_name: "VP8".to_owned(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        let mut egress =
            rtp_adapter::engine::RtpEgressTrackEngine::from_sdp(0x1234, &rtpmap, None, 1200)
                .unwrap();
        for ms in [0, 33] {
            peer.write_all(&encode_interleaved_vp8_frame(&mut egress, ms))
                .await
                .unwrap();
        }
        // A four-second session needs a keepalive at two seconds. The socket is
        // open, but we deliberately cannot read while delivery is suspended.
        let request = timeout(
            Duration::from_millis(3500),
            read_next_rtsp_request(&mut peer, &mut buf),
        )
        .await;
        assert_eq!(request.as_deref().ok(), Some("GET_PARAMETER"));
        config.session.cancellation.cancel();
    };
    let mut tap = NoopTap;
    let mut controls = None;
    let (result, ()) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    assert!(matches!(
        result,
        Err(RtspClientError::ClientUtils(ClientUtilsError::Cancelled))
    ));
}

#[tokio::test(start_paused = true)]
async fn interleaved_aac_drains_through_a_slow_sink_only_at_clean_play_eof() {
    let sdp = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=live/test\r\nt=0 0\r\na=control:*\r\n\
        m=audio 0 RTP/AVP 98\r\na=rtpmap:98 MPEG4-GENERIC/48000/2\r\n\
        a=fmtp:98 streamtype=5;profile-level-id=1;mode=AAC-hbr;config=1194;sizeLength=13;indexLength=3;indexDeltaLength=3;constantDuration=960;maxDisplacement=6720;de-interleaveBufferSize=4\r\n\
        a=control:control=audio\r\n";
    for truncated in [false, true] {
        let config = RtspClientConfig {
            engine: RtspClientEngineConfig {
                send_options: false,
                transport: RtspTransportPreference::TcpInterleaved,
                ..Default::default()
            },
            ..Default::default()
        };
        let (client_io, mut server_io) = duplex(16384);
        let mut session = build_duplex_session(client_io, &config, None);
        let mut media = SlowDrainPullMedia {
            capacity: 1,
            buffered: 0,
            delivered: 0,
            step_delay: Duration::from_millis(10),
            finish_delay: Duration::ZERO,
        };
        let server = async {
            play_handshake_with_sdp(&mut server_io, &mut BytesMut::new(), sdp).await;
            // One column of five AUs. Only AU 0 can be released before EOF.
            server_io
                .write_all(&[
                    b'$', 0, 0, 29, 0x80, 0xe2, 0, 100, 0, 0, 0, 0, 0, 0, 0, 1, 0, 80, 0, 8, 0, 9,
                    0, 9, 0, 9, 0, 9, 0, 2, 4, 6, 8,
                ])
                .await
                .unwrap();
            if truncated {
                server_io.write_all(&[b'$', 0, 0]).await.unwrap();
            }
            drop(server_io);
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (result, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        if truncated {
            assert!(matches!(
                result,
                Err(RtspClientError::UnexpectedEof(
                    "partial_message_or_interleaved_frame"
                ))
            ));
            assert_eq!(media.delivered, 2); // configuration and AU 0
        } else {
            assert!(matches!(result, Ok(Exit::Complete)));
            assert_eq!(media.delivered, 6); // configuration and five complete AUs
        }
        assert_eq!(media.buffered, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn post_tcp_eof_slow_sink_drain_suppresses_read_idle_timeout_and_honors_stop() {
    use sdp_formats::attributes::rtpmap::RtpMap;

    let make_config = || RtspClientConfig {
        connect_timeout: Duration::from_secs(5),
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            read_timeout: Duration::from_millis(400),
            ..Default::default()
        },
        ..Default::default()
    };
    let rtpmap = RtpMap {
        payload_type: 96,
        encoding_name: "VP8".to_owned(),
        clock_rate: 90_000,
        encoding_params: None,
    };

    // 1. Slow Ordered drain exceeding 3x read_timeout after TCP EOF completes cleanly with 0 false ReadIdleTimeout!
    {
        let config = make_config();
        let (client_io, mut server_io) = duplex(16384);
        let mut session = build_duplex_session(client_io, &config, None);
        let mut media = SlowDrainPullMedia {
            capacity: 1,
            buffered: 0,
            delivered: 0,
            step_delay: Duration::from_millis(700),
            finish_delay: Duration::from_millis(700),
        };
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_play_handshake(&mut server_io, &mut server_buf).await;
            let mut egress =
                rtp_adapter::engine::RtpEgressTrackEngine::from_sdp(0x1234, &rtpmap, None, 1200)
                    .unwrap();
            for ms in [0, 33] {
                let wire = encode_interleaved_vp8_frame(&mut egress, ms);
                server_io.write_all(&wire).await.unwrap();
            }
            drop(server_io);
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let start = tokio::time::Instant::now();
        let (res, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(
            matches!(res, Ok(Exit::Complete)),
            "post-EOF sink drain must not fail with ReadIdleTimeout"
        );
        // VideoConfig + 2 video frames = 3 items * 700ms + 700ms finish_delay >= 2100ms (>> 400ms read_timeout)
        assert!(start.elapsed() >= Duration::from_millis(2100));
        assert!(media.delivered >= 2);
    }

    // A partial interleaved header cannot discard a previously accepted packet.
    {
        let config = make_config();
        let (client_io, mut server_io) = duplex(16384);
        let mut session = build_duplex_session(client_io, &config, None);
        let mut media = SlowDrainPullMedia {
            capacity: 8,
            buffered: 0,
            delivered: 0,
            step_delay: Duration::from_millis(700),
            finish_delay: Duration::from_millis(700),
        };
        let server = async {
            complete_play_handshake(&mut server_io, &mut BytesMut::new()).await;
            let mut egress =
                rtp_adapter::engine::RtpEgressTrackEngine::from_sdp(0x1234, &rtpmap, None, 1200)
                    .unwrap();
            server_io
                .write_all(&encode_interleaved_vp8_frame(&mut egress, 0))
                .await
                .unwrap();
            server_io.write_all(&[b'$', 0, 0]).await.unwrap();
            drop(server_io);
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (res, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(matches!(
            res,
            Err(RtspClientError::UnexpectedEof(
                "partial_message_or_interleaved_frame"
            ))
        ));
        assert_eq!(media.buffered, 0);
        assert_eq!(media.delivered, session.engine.frames_received() as usize);
        assert!(media.delivered > 0);
    }

    // 2. ClientControl::Stop during post-EOF media.finish() aborts immediately despite non-Stop commands!
    {
        let config = make_config();
        let (client_io, mut server_io) = duplex(16384);
        let mut session = build_duplex_session(client_io, &config, None);
        let mut media = SlowDrainPullMedia {
            capacity: 8,
            buffered: 0,
            delivered: 0,
            step_delay: Duration::ZERO,
            finish_delay: Duration::from_secs(10),
        };
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(16);
        let mut server_buf = BytesMut::new();
        let server = async {
            complete_play_handshake(&mut server_io, &mut server_buf).await;
            let mut egress =
                rtp_adapter::engine::RtpEgressTrackEngine::from_sdp(0x5678, &rtpmap, None, 1200)
                    .unwrap();
            server_io
                .write_all(&encode_interleaved_vp8_frame(&mut egress, 0))
                .await
                .unwrap();
            drop(server_io);
            tokio::time::sleep(Duration::from_millis(50)).await;
            ctrl_tx.send(ClientControl::RequestKeyFrame).await.unwrap();
            ctrl_tx.send(ClientControl::Stop).await.unwrap();
        };
        let mut tap = NoopTap;
        let mut controls = Some(&mut ctrl_rx);
        let start = tokio::time::Instant::now();
        let (res, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(matches!(res, Ok(Exit::Complete)));
        assert_eq!(start.elapsed(), Duration::from_millis(50));
    }
}

#[tokio::test(start_paused = true)]
async fn non_stop_control_flood_cannot_starve_outbound_drain_or_teardown() {
    let config = RtspClientConfig {
        connect_timeout: Duration::from_secs(5),
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            write_timeout: Duration::from_millis(500),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 2048)]);
    let (client_io, mut server_io) = duplex(512);
    let mut session = build_duplex_session(client_io, &config, media.tracks());
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(64);
    for _ in 0..64 {
        ctrl_tx.try_send(ClientControl::RequestKeyFrame).unwrap();
    }
    let spammer = tokio::spawn(async move {
        for _ in 0..128 {
            if ctrl_tx
                .send(ClientControl::SelectLayer("high".into()))
                .await
                .is_err()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    });

    let mut server_buf = BytesMut::new();
    let server = async {
        complete_publish_handshake(&mut server_io, &mut server_buf).await;
        // Read interleaved RTP + RTCP BYE + RTSP TEARDOWN and reply 200 OK
        assert_eq!(
            read_next_rtsp_request(&mut server_io, &mut server_buf).await,
            "TEARDOWN"
        );
        server_io
            .write_all(b"RTSP/1.0 200 OK\r\nCSeq: 4\r\n\r\n")
            .await
            .unwrap();
    };
    let mut tap = NoopTap;
    let mut controls = Some(&mut ctrl_rx);
    let (res, ()) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    spammer.abort();
    assert!(matches!(res, Ok(Exit::Complete)));
}

#[tokio::test(start_paused = true)]
async fn stop_between_large_frame_batches_sends_bye_and_teardown_cleanly() {
    use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};
    use tokio_util::io::InspectWriter;
    use wire_codec::WireDecode;

    let config = RtspClientConfig {
        connect_timeout: Duration::from_secs(5),
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            write_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        ..Default::default()
    };
    // 64 KiB VP8 frame splits into > 32 RTP packets (first batch = 32 packets, has_pending_sample() == true).
    let mut media = ScriptedPublishMedia::vp8(vec![
        sample_vp8_frame(0, 64 * 1024),
        sample_vp8_frame(33, 256),
    ]);
    // Large duplex buffer so the 32-packet batch flushes completely (`!has_pending_outbound()`).
    let (client_io, mut server_io) = duplex(128 * 1024);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    // WireTap observes packetization, which can precede even the first write.
    // Stop only after the transport has accepted the entire first RTP batch.
    let mut written = BytesMut::new();
    let mut codec = RtspMessageFramed::default();
    let mut packets = 0;
    let client_io = InspectWriter::new(client_io, move |bytes| {
        written.extend_from_slice(bytes);
        while let Some(message) = codec.decode(&mut written).unwrap() {
            if matches!(message, RtspMessage::Interleaved(packet) if packet.channel_id == 0) {
                packets += 1;
                if packets == 32 {
                    ctrl_tx.try_send(ClientControl::Stop).unwrap();
                }
            }
        }
    });
    let mut session = build_duplex_session(client_io, &config, media.tracks());
    let mut tap = NoopTap;

    let mut server_buf = BytesMut::new();
    let server = async {
        complete_publish_handshake(&mut server_io, &mut server_buf).await;
        // Must receive TEARDOWN (after RTCP BYE) even though frame 0 had remaining unpacketized batches!
        let mut codec = RtspMessageFramed::default();
        let mut scratch = [0u8; 8192];
        let mut saw_rtcp_bye = false;
        loop {
            while let Some(msg) = codec.decode(&mut server_buf).unwrap() {
                match msg {
                    RtspMessage::Interleaved(pkt) if pkt.channel_id == 1 => {
                        let rtcp =
                            RtcpCompoundPacket::decode_exact(pkt.payload().as_ref()).unwrap();
                        saw_rtcp_bye |= rtcp
                            .packets()
                            .iter()
                            .any(|p| matches!(p, RtcpPacket::Bye(_)));
                    }
                    RtspMessage::Request(req)
                        if req.method() == rtsp_formats::consts::methods::RtspMethod::TearDown =>
                    {
                        server_io
                            .write_all(b"RTSP/1.0 200 OK\r\nCSeq: 4\r\n\r\n")
                            .await
                            .unwrap();
                        return saw_rtcp_bye;
                    }
                    _ => {}
                }
            }
            let n = server_io.read(&mut scratch).await.unwrap();
            assert!(n > 0, "expected TEARDOWN before EOF");
            server_buf.extend_from_slice(&scratch[..n]);
        }
    };

    let mut controls = Some(&mut ctrl_rx);
    let (res, saw_rtcp_bye) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        )
    })
    .await
    .expect("timed out waiting for BYE and TEARDOWN");
    assert!(matches!(res, Ok(Exit::Complete)));
    assert!(
        saw_rtcp_bye,
        "expected RTCP BYE on channel 1 before TEARDOWN"
    );
    assert_eq!(session.engine.rtp_packets_sent(), 32);
    assert_eq!(session.engine.frames_published(), 0);
}
