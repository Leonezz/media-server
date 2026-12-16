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

fn build_duplex_session(
    stream: DuplexStream,
    config: &RtspClientConfig,
    tracks: Option<&RtspPublishTracks>,
) -> Session<DuplexStream> {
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
        RtspClientError::ClientUtils(ClientUtilsError::DialTimeout(DialStage::Protocol)),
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
        RtspClientError::ClientUtils(ClientUtilsError::DialTimeout(DialStage::Protocol))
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
