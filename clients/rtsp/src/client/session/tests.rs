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
        setup_tracks: PlaybackTracks::default(),
        rejected_udp: None,
        pending: None,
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
async fn a_failed_udp_send_preserves_the_unsent_datagram_and_counters() {
    let config = RtspClientConfig::default();
    let media = ScriptedPublishMedia::vp8(Vec::new());
    let (client_io, _peer) = duplex(512);
    let mut session = build_duplex_session(client_io, &config, media.tracks());
    let now = now_std();
    session.engine = crate::engine::recording_engine(now, true, None);
    session
        .engine
        .push_media_frame(now, sample_vp8_frame(0, 100), &mut NoopTap)
        .unwrap();
    let packet = session.engine.pending_udp().unwrap().payload.clone();

    // The engine negotiated a UDP track, but no driver socket was installed.
    let error = session
        .flush_media_outbound(&config, &mut None)
        .await
        .unwrap_err();
    assert!(matches!(error, RtspClientError::Datagram(_)));
    assert_eq!(
        yams_diagnostics::find_source::<std::io::Error>(&error)
            .unwrap()
            .kind(),
        std::io::ErrorKind::NotConnected
    );
    assert_eq!(session.engine.pending_udp().unwrap().payload, packet);
    assert_eq!(session.engine.total_tx_bytes(), 0);
    assert_eq!(session.engine.rtp_packets_sent(), 0);
    assert_eq!(session.engine.frames_published(), 0);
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
    assert_eq!(session.engine.rtp_packets_sent(), 0);
    assert_eq!(session.engine.frames_published(), 0);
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
        assert_eq!(session.engine.rtp_packets_sent(), 0);
        assert_eq!(session.engine.frames_published(), 0);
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
        assert_eq!(session.engine.rtp_packets_sent(), 0);
        assert_eq!(session.engine.frames_published(), 0);
        assert!(
            !String::from_utf8_lossy(session.engine.out_buf()).contains("TEARDOWN"),
            "TEARDOWN must never be appended behind a half-written TCP interleaved frame"
        );
    }
}

const VP8_PLAY_SDP: &str = "v=0\r\n\
o=- 0 0 IN IP4 0.0.0.0\r\n\
s=live/test\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=control:control=video\r\n";

async fn complete_play_handshake(peer: &mut DuplexStream, buf: &mut BytesMut) {
    play_handshake_with_sdp(peer, buf, VP8_PLAY_SDP).await;
}

async fn setup_first_play_track(
    peer: &mut DuplexStream,
    buf: &mut BytesMut,
    sdp: &str,
    ssrc: Option<u32>,
) {
    assert_eq!(read_next_rtsp_request(peer, buf).await, "DESCRIBE");
    let describe = format!(
        "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Base: rtsp://127.0.0.1:8554/live/test\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
        sdp.len(),
        sdp
    );
    peer.write_all(describe.as_bytes()).await.unwrap();
    assert_eq!(read_next_rtsp_request(peer, buf).await, "SETUP");
    let source = ssrc
        .map(|ssrc| format!(";ssrc={ssrc:08X}"))
        .unwrap_or_default();
    let reply = format!(
        "RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: sess-play;timeout=4\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1{source}\r\n\r\n"
    );
    peer.write_all(reply.as_bytes()).await.unwrap();
}

async fn play_handshake_with_sdp(peer: &mut DuplexStream, buf: &mut BytesMut, sdp: &str) {
    setup_first_play_track(peer, buf, sdp, None).await;
    assert_eq!(read_next_rtsp_request(peer, buf).await, "PLAY");
    peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: sess-play;timeout=4\r\n\r\n")
        .await
        .unwrap();
}

fn ordered_play_config() -> RtspClientConfig {
    RtspClientConfig {
        engine: RtspClientEngineConfig {
            send_options: false,
            transport: RtspTransportPreference::TcpInterleaved,
            ..Default::default()
        },
        session: client_utils::sink::SessionOptions::ordered(),
        ..Default::default()
    }
}

#[tokio::test]
async fn udp_play_eof_keeps_the_last_vvc_don_packet_before_reactor_readiness() {
    check_udp_play_eof(false).await;
}

#[tokio::test(start_paused = true)]
async fn udp_play_eof_settles_media_without_retrying_a_blocked_keepalive() {
    check_udp_play_eof(true).await;
}

async fn check_udp_play_eof(blocked_write: bool) {
    use client_utils::tap::{MemoryTap, TapEvent, TapQosEvent, TapTransportKind};
    use rtp_formats::{
        codec::vvc::{VvcRtpPacket, VvcRtpPayload},
        header::RtpHeaderBuilder,
        packet::RtpTrivialPacket,
    };
    use wire_codec::{WireDecode, WireEncode};

    let mut config = ordered_play_config();
    config.engine.transport = RtspTransportPreference::UdpUnicast;
    let (client, mut peer) = duplex(4096);
    let mut session = build_duplex_session(client, &config, None);
    let rtp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let rtcp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=video\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 108\r\na=rtpmap:108 H266/90000\r\n\
         a=fmtp:108 sprop-max-don-diff=9;sprop-depack-buf-bytes=1024;depack-buf-cap=1\r\n\
         a=control:track1\r\n";
    let mut tap = MemoryTap::new();
    let (sink, mut frames) = client_utils::sink::frame_channel(4);
    let mut media = DeliveryDriver::new(sink, config.session.delivery, true).unwrap();
    for response in [
        String::new(),
        format!(
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        ),
        format!(
            "RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: video;timeout=4\r\nTransport: RTP/AVP;unicast;server_port={}-{}\r\n\r\n",
            rtp.local_addr().unwrap().port(),
            rtcp.local_addr().unwrap().port()
        ),
        "RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: video;timeout=4\r\n\r\n".to_owned(),
    ] {
        session.engine.feed_inbound(now_std(), response.as_bytes());
        session
            .drain_events(&mut media, &mut tap, config.session.delivery)
            .await
            .unwrap();
        let written = session.engine.out_buf().len();
        if written > 0 {
            session.engine.on_outbound_written(now_std(), written);
        }
    }
    let RtspNegotiatedTransport::UdpUnicast { local_rtp, .. } =
        session.engine.track_reports()[0].transport
    else {
        panic!("missing UDP track")
    };
    let stream = codec_vvc::VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../../../analyzer/inputs/tests/vtm.vvc"
    )))
    .unwrap();
    // The VTM IDR spans two aggregation packets in reverse decoding order.
    // No async operation occurs between queuing the suffix and observing EOF.
    for (seq, marker, range) in [(1, false, 3..7), (2, true, 0..3)] {
        let header = RtpHeaderBuilder::new(108.try_into().unwrap())
            .ssrc(123)
            .sequence_number(seq)
            .timestamp(9000)
            .marker(marker)
            .build();
        let payload = VvcRtpPacket {
            donl: Some(range.start as u16),
            payload: VvcRtpPayload::Aggregation(
                stream.units()[range]
                    .iter()
                    .map(|r| r.nal.clone())
                    .collect(),
            ),
        }
        .encode_to_bytes()
        .unwrap();
        let packet = RtpTrivialPacket::new(header, payload)
            .encode_to_bytes()
            .unwrap();
        if marker {
            rtp.send_to(&packet, local_rtp).unwrap();
            session.udp.wait_for_queued_rtp(0);
        } else {
            session
                .engine
                .handle_udp_datagram(now_std(), 0, false, &packet, &mut tap)
                .unwrap();
        }
    }
    if blocked_write {
        // Leave a keepalive queued for a peer that has half-closed. The
        // read half stays open until PLAY stalls behind the first frame.
        session.tcp.write_all(&[0; 4096]).await.unwrap();
        peer.shutdown().await.unwrap();
        let due = now_std() + Duration::from_secs(3);
        assert!(
            session
                .engine
                .handle_timeout(due, 1.0, &mut tap)
                .unwrap()
                .is_none()
        );
        assert!(session.engine.has_pending_outbound());
        let mut slow = SlowDrainPullMedia {
            capacity: 1,
            buffered: 0,
            delivered: 0,
            step_delay: Duration::from_millis(100),
            finish_delay: Duration::ZERO,
        };
        let mut controls = None;
        {
            let drive = session.drive(&config, &mut tap, &mut slow, &mut controls);
            tokio::pin!(drive);
            tokio::select! {
                biased;
                _ = &mut drive => panic!("playback skipped the slow sink"),
                _ = ready(()) => {}
            }
            drop(peer);
            assert!(matches!(drive.await, Ok(Exit::Complete)));
        }
        assert_eq!(slow.delivered, 2);
        assert!(session.engine.has_pending_outbound());
    } else {
        drop(peer);
        session
            .drive(&config, &mut tap, &mut media, &mut None)
            .await
            .unwrap();
        assert!(frames.try_recv().unwrap().frame.is_sequence_header());
        assert!(!frames.try_recv().unwrap().frame.is_sequence_header());
        assert!(frames.try_recv().is_err());
    }
    assert_eq!(
        session.engine.track_reports()[0]
            .progress
            .rtp_packets_accepted,
        2
    );
    let mut sources = Vec::new();
    let mut lineages = Vec::new();
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::TransportUnit {
                id,
                kind: TapTransportKind::Rtp { .. },
                ..
            } => sources.push(id),
            TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) => lineages.push(units),
            _ => {}
        }
    }
    assert_eq!(sources.len(), 2);
    assert_eq!(lineages.len(), 2);
    assert!(
        lineages
            .iter()
            .all(|ids| ids.as_slice() == sources.as_slice())
    );
}

#[tokio::test(start_paused = true)]
async fn ordered_play_reports_setup_tracks_before_the_first_datagram() {
    let config = ordered_play_config();
    for video in [true, false] {
        let (client, mut peer) = duplex(16384);
        let mut session = build_duplex_session(client, &config, None);
        let (tx, mut selected) = tokio::sync::watch::channel(None);
        let (sink, _frames) = client_utils::sink::frame_channel(1);
        let mut media = DeliveryDriver::new(sink, config.session.delivery, true)
            .unwrap()
            .with_track_selection(Some(tx));
        let server = async {
            let mut buf = BytesMut::new();
            if video {
                complete_play_handshake(&mut peer, &mut buf).await;
            } else {
                let sdp = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=live/test\r\nt=0 0\r\na=control:*\r\n\
                    m=audio 0 RTP/AVP 0\r\na=control:control=audio\r\n";
                play_handshake_with_sdp(&mut peer, &mut buf, sdp).await;
            }
            timeout(Duration::from_secs(1), selected.changed())
                .await
                .expect("PLAY did not publish the selected tracks")
                .unwrap();
            assert_eq!(
                *selected.borrow(),
                Some(PlaybackTracks {
                    audio: !video,
                    video
                })
            );
            drop(peer);
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (result, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        assert!(matches!(result, Ok(Exit::Complete)));
        assert_eq!(media.delivered(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn both_setup_tracks_are_known_when_either_kind_arrives_before_play_response() {
    for video_first in [false, true] {
        check_early_play_frame(video_first).await;
    }
}

async fn setup_play_pair(peer: &mut DuplexStream, buf: &mut BytesMut) {
    let sdp = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=live/test\r\nt=0 0\r\na=control:*\r\n\
            m=video 0 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\na=control:control=video\r\n\
            m=audio 0 RTP/AVP 0\r\na=control:control=audio\r\n";
    setup_first_play_track(peer, buf, sdp, None).await;
    assert_eq!(read_next_rtsp_request(peer, buf).await, "SETUP");
    peer.write_all(
            b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: sess-play;timeout=4\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n\r\n",
        )
        .await
        .unwrap();
    assert_eq!(read_next_rtsp_request(peer, buf).await, "PLAY");
}

#[tokio::test(start_paused = true)]
async fn truncated_next_packet_keeps_the_complete_audio_waiting_for_video() {
    let config = ordered_play_config();
    let (client, mut peer) = duplex(16384);
    let mut session = build_duplex_session(client, &config, None);
    let (sink, mut frames) = client_utils::sink::frame_channel(4);
    let mut media = DeliveryDriver::new(sink, config.session.delivery, true).unwrap();
    let server = async {
        setup_play_pair(&mut peer, &mut BytesMut::new()).await;
        peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: sess-play;timeout=4\r\n\r\n")
            .await
            .unwrap();
        // One complete PCMU access unit, then a truncated interleaved packet
        // in the same read, before the A/V synchronization timer can expire.
        peer.write_all(&[
            b'$', 2, 0, 13, 0x80, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, b'$', 2, 0, 13, 0x80,
        ])
        .await
        .unwrap();
        drop(peer);
    };
    let mut tap = NoopTap;
    let mut controls = None;
    let (result, ()) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    assert!(matches!(
        result,
        Err(RtspClientError::UnexpectedEof(
            "partial_message_or_interleaved_frame"
        ))
    ));
    let mut audio = 0;
    while let Ok(item) = frames.try_recv() {
        if matches!(item.frame, MediaFrame::Audio { .. }) {
            audio += 1;
        }
    }
    assert_eq!(audio, 1);
}

async fn check_early_play_frame(video_first: bool) {
    let config = ordered_play_config();
    let (client, mut peer) = duplex(16384);
    let mut session = build_duplex_session(client, &config, None);
    let (tx, selected) = tokio::sync::watch::channel(None);
    let (sink, mut frames) = mpsc::channel(4);
    let mut media = DeliveryDriver::new(
        client_utils::sink::TokioMpscMediaSink::new(sink),
        config.session.delivery,
        true,
    )
    .unwrap()
    .with_track_selection(Some(tx));
    let server = async {
        let mut buf = BytesMut::new();
        setup_play_pair(&mut peer, &mut buf).await;
        // Send only one of the negotiated tracks before acknowledging PLAY.
        let packet = if video_first {
            encode_interleaved_vp8_frame(&mut vp8_egress(), 0)
        } else {
            Bytes::from_static(&[b'$', 2, 0, 13, 0x80, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xff])
        };
        peer.write_all(&packet).await.unwrap();
        let first = timeout(Duration::from_secs(1), frames.recv())
            .await
            .expect("early frame was not delivered")
            .unwrap();
        assert_eq!(first.is_video(), video_first);
        assert_eq!(first.is_audio(), !video_first);
        assert_eq!(
            *selected.borrow(),
            Some(PlaybackTracks {
                audio: true,
                video: true
            })
        );
        peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: sess-play;timeout=4\r\n\r\n")
            .await
            .unwrap();
        drop(peer);
    };
    let mut tap = NoopTap;
    let mut controls = None;
    let (result, ()) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    assert!(matches!(result, Ok(Exit::Complete)));
}

fn vp8_egress() -> rtp_adapter::engine::RtpEgressTrackEngine {
    let rtpmap = sdp_formats::attributes::rtpmap::RtpMap {
        payload_type: 96,
        encoding_name: "VP8".to_owned(),
        clock_rate: 90_000,
        encoding_params: None,
    };
    rtp_adapter::engine::RtpEgressTrackEngine::from_sdp(0x1234, &rtpmap, None, 1200).unwrap()
}

fn encode_interleaved_vp8_frame(
    egress: &mut rtp_adapter::engine::RtpEgressTrackEngine,
    ms: u64,
) -> Bytes {
    use rtsp_formats::interleaved::RtspInterleavedPacket;
    use tokio_util::codec::Encoder;
    use wire_codec::WireEncode;

    egress.begin_frame(sample_vp8_frame(ms, 180)).unwrap();
    let pkts = egress.take_transport_batch().unwrap().packets;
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

// Complete 16x16 libvpx key/inter samples from codec/vp8/src/decode/tests.rs.
const VP8_KEY: &[u8] = &[
    0xf0, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85, 0x88,
    0x85, 0x84, 0x88, 0x02, 0x02, 0x02, 0x75, 0xaa, 0x03, 0xf8, 0x03, 0xfa, 0x02, 0x0d, 0x4d, 0x18,
    0x00, 0xfe, 0xfd, 0x6e, 0xf3, 0xff, 0xe3, 0x99, 0x37, 0x30, 0xc4, 0xff, 0x8e, 0x6d, 0xff, 0xf1,
    0x61, 0x3c, 0x0e, 0x28, 0xc8, 0xff, 0xf1, 0x51, 0x00,
];
const VP8_INTER: &[u8] = &[
    0xb1, 0x01, 0x00, 0x05, 0x10, 0xac, 0x00, 0x18, 0x00, 0x18, 0x58, 0x2f, 0xf4, 0x00, 0x08, 0, 0,
];

fn vp8_packet(ssrc: u32, seq: u16, frame: &[u8]) -> Bytes {
    vp8_start(0, ssrc, seq, frame, true)
}

fn vp8_start(channel: u8, ssrc: u32, seq: u16, frame: &[u8], marker: bool) -> Bytes {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    use rtsp_formats::interleaved::RtspInterleavedPacket;
    use wire_codec::WireEncode;

    let header = RtpHeaderBuilder::new(96.try_into().unwrap())
        .ssrc(ssrc)
        .sequence_number(seq)
        .timestamp(u32::from(seq) * 9000)
        .marker(marker)
        .build();
    let rtp = RtpTrivialPacket::new(header, [&[0x10], frame].concat().into());
    let data = RtspInterleavedPacket::try_new(channel, rtp.encode_to_bytes().unwrap()).unwrap();
    RtspMessage::Interleaved(data).encode_to_bytes().unwrap()
}

async fn next_video(rx: &mut mpsc::Receiver<MediaFrame>) -> bool {
    while let Some(frame) = rx.recv().await {
        if matches!(frame, MediaFrame::Video { .. }) {
            return frame.is_video_key_frame();
        }
    }
    panic!("missing video sample");
}

async fn next_pli(peer: &mut DuplexStream, bytes: &mut BytesMut) -> u32 {
    use rtp_formats::rtcp::{
        RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket,
    };
    use wire_codec::WireDecode;

    let mut codec = RtspMessageFramed::default();
    loop {
        while let Some(message) = codec.decode(bytes).unwrap() {
            if let RtspMessage::Interleaved(packet) = message {
                let report = RtcpCompoundPacket::decode_exact(packet.into_payload()).unwrap();
                for feedback in report.packets() {
                    if let RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)) = feedback {
                        return pli.media_ssrc;
                    }
                }
            }
        }
        assert_ne!(peer.read_buf(bytes).await.unwrap(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn rtsp_handoff_825_live_rearms_pli_when_first_video_differs_from_setup() {
    for first in [VP8_KEY, VP8_INTER] {
        let mut config = ordered_play_config();
        config.session.delivery = DeliveryPolicy::live();
        let (client, mut peer) = duplex(16384);
        let mut session = build_duplex_session(client, &config, None);
        let (tx, mut rx) = mpsc::channel(4);
        let mut media = DeliveryDriver::new(
            client_utils::sink::TokioMpscMediaSink::new(tx),
            config.session.delivery,
            true,
        )
        .unwrap();
        let server = async move {
            let mut buf = BytesMut::new();
            setup_first_play_track(&mut peer, &mut buf, VP8_PLAY_SDP, Some(11)).await;
            assert_eq!(read_next_rtsp_request(&mut peer, &mut buf).await, "PLAY");
            peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: sess-play;timeout=4\r\n\r\n")
                .await
                .unwrap();
            // No packet from 11 has been received, but the original request
            // was already sent to the source advertised in SETUP.
            assert_eq!(next_pli(&mut peer, &mut buf).await, 11);
            peer.write_all(&vp8_packet(22, 90, first)).await.unwrap();
            if first == VP8_INTER {
                let target = timeout(Duration::from_millis(50), next_pli(&mut peer, &mut buf))
                    .await
                    .expect("missing PLI for the actual first video sender");
                assert_eq!(target, 22);
                peer.write_all(&vp8_packet(22, 91, VP8_KEY)).await.unwrap();
            }
            assert!(next_video(&mut rx).await);
            assert!(
                timeout(Duration::from_millis(20), next_pli(&mut peer, &mut buf))
                    .await
                    .is_err()
            );
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (result, peer) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            timeout(Duration::from_secs(1), server),
        );
        peer.expect("missing initial feedback or media");
        assert!(matches!(result, Ok(Exit::Complete)));
    }
}

#[tokio::test(start_paused = true)]
async fn rtsp_handoff_826_other_video_source_switch_keeps_the_active_layer_decodable() {
    let mut config = ordered_play_config();
    config.session.delivery = DeliveryPolicy::live();
    let (client, mut peer) = duplex(16384);
    let mut session = build_duplex_session(client, &config, None);
    let (tx, mut rx) = mpsc::channel(4);
    let mut media = DeliveryDriver::new(
        client_utils::sink::TokioMpscMediaSink::new(tx),
        config.session.delivery,
        true,
    )
    .unwrap();
    let server = async move {
        let mut buf = BytesMut::new();
        let sdp = format!(
            "{VP8_PLAY_SDP}m=video 0 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\na=control:control=other\r\n"
        );
        setup_first_play_track(&mut peer, &mut buf, &sdp, None).await;
        assert_eq!(read_next_rtsp_request(&mut peer, &mut buf).await, "SETUP");
        peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: sess-play;timeout=4\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n\r\n")
            .await.unwrap();
        assert_eq!(read_next_rtsp_request(&mut peer, &mut buf).await, "PLAY");
        peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: sess-play;timeout=4\r\n\r\n")
            .await
            .unwrap();
        peer.write_all(&vp8_packet(11, 1, VP8_KEY)).await.unwrap();
        assert!(next_video(&mut rx).await);
        // The second track switches source before completing a single AU.
        // It cannot have supplied a new decoder configuration or keyframe.
        for ssrc in [31, 32] {
            peer.write_all(&vp8_start(2, ssrc, 1, &VP8_KEY[..8], false))
                .await
                .unwrap();
        }
        peer.write_all(&vp8_packet(11, 2, VP8_INTER)).await.unwrap();
        let delta = timeout(Duration::from_millis(50), rx.recv())
            .await
            .expect("other track invalidated the active video layer")
            .unwrap();
        assert_eq!(delta.video_layer(), Some("rtsp-0"));
        assert!(matches!(delta, MediaFrame::Video { .. }) && !delta.is_video_key_frame());
    };
    let mut tap = NoopTap;
    let mut controls = None;
    let (result, peer) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        timeout(Duration::from_secs(1), server),
    );
    peer.expect("missing media");
    assert!(matches!(result, Ok(Exit::Complete)));
    let reports = session.engine.track_reports();
    assert_eq!(reports[1].progress.rtp_packets_accepted, 2);
    assert_eq!(reports[1].progress.media_samples, 0);
}

#[tokio::test(start_paused = true)]
async fn live_video_switch_rearms_feedback_while_the_first_sender_still_lacks_a_keyframe() {
    let mut config = ordered_play_config();
    config.session.delivery = DeliveryPolicy::Live {
        limits: DeliveryPolicy::live().limits(),
        recovery_timeout: Duration::from_millis(200),
    };
    for keyframe_first in [true, false] {
        let (client, mut peer) = duplex(16384);
        let mut session = build_duplex_session(client, &config, None);
        let (tx, mut rx) = mpsc::channel(4);
        let mut media = DeliveryDriver::new(
            client_utils::sink::TokioMpscMediaSink::new(tx),
            config.session.delivery,
            true,
        )
        .unwrap();
        let server = async move {
            let mut buf = BytesMut::new();
            complete_play_handshake(&mut peer, &mut buf).await;
            peer.write_all(&vp8_packet(11, 1, VP8_INTER)).await.unwrap();
            assert_eq!(next_pli(&mut peer, &mut buf).await, 11);
            tokio::time::sleep(Duration::from_millis(120)).await;
            if keyframe_first {
                peer.write_all(&vp8_packet(22, 90, VP8_KEY)).await.unwrap();
            } else {
                peer.write_all(&vp8_packet(22, 90, VP8_INTER))
                    .await
                    .unwrap();
                let feedback =
                    timeout(Duration::from_millis(50), next_pli(&mut peer, &mut buf)).await;
                assert_eq!(feedback.expect("missing feedback for replacement"), 22);
                peer.write_all(&vp8_packet(22, 91, VP8_KEY)).await.unwrap();
            }
            assert!(next_video(&mut rx).await);
            assert!(
                timeout(Duration::from_millis(20), next_pli(&mut peer, &mut buf))
                    .await
                    .is_err()
            );
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (result, server) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            timeout(Duration::from_secs(1), server)
        );
        assert!(matches!(result, Ok(Exit::Complete)));
        server.expect("missing media or feedback");
    }
}

#[tokio::test(start_paused = true)]
async fn live_video_switch_requires_the_new_senders_keyframe_but_ordered_keeps_the_delta() {
    for live in [false, true] {
        let mut config = ordered_play_config();
        if live {
            config.session.delivery = DeliveryPolicy::live();
        }
        let (client, mut peer) = duplex(16384);
        let mut session = build_duplex_session(client, &config, None);
        let (tx, mut rx) = mpsc::channel(4);
        let mut media = DeliveryDriver::new(
            client_utils::sink::TokioMpscMediaSink::new(tx),
            config.session.delivery,
            true,
        )
        .unwrap();
        let server = async move {
            complete_play_handshake(&mut peer, &mut BytesMut::new()).await;
            peer.write_all(&vp8_packet(11, 1, VP8_KEY)).await.unwrap();
            assert!(next_video(&mut rx).await);
            peer.write_all(&vp8_packet(11, 2, VP8_INTER)).await.unwrap();
            assert!(!next_video(&mut rx).await);
            // The independent encoder's reference picture has never arrived.
            peer.write_all(&vp8_packet(22, 90, VP8_INTER))
                .await
                .unwrap();
            if live {
                let mut buf = BytesMut::new();
                tokio::select! {
                    _ = next_video(&mut rx) => panic!("new source used the previous decoder references"),
                    ssrc = next_pli(&mut peer, &mut buf) => assert_eq!(ssrc, 22),
                }
            } else {
                assert!(!next_video(&mut rx).await);
            }
            peer.write_all(&vp8_packet(22, 91, VP8_KEY)).await.unwrap();
            assert!(next_video(&mut rx).await);
            peer.write_all(&vp8_packet(11, 3, VP8_KEY)).await.unwrap();
            peer.write_all(&vp8_packet(22, 92, VP8_INTER))
                .await
                .unwrap();
            assert!(!next_video(&mut rx).await);
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (result, server) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            timeout(Duration::from_secs(1), server)
        );
        server.expect("missing media or feedback");
        assert!(matches!(result, Ok(Exit::Complete)));
        assert_eq!(
            session.engine.track_reports()[0].progress.rtp_sequence_gaps,
            0
        );
    }
}

#[tokio::test(start_paused = true)]
async fn ordered_play_settles_only_the_prefix_before_a_confirmed_gap_at_eof() {
    let config = ordered_play_config();
    let (client, mut peer) = duplex(16384);
    let mut session = build_duplex_session(client, &config, None);
    let (sink, mut frames) = client_utils::sink::frame_channel(16);
    let mut media = DeliveryDriver::new(sink, config.session.delivery, true).unwrap();
    let server = async {
        complete_play_handshake(&mut peer, &mut BytesMut::new()).await;
        let mut egress = vp8_egress();
        for ms in [0, 40, 80, 120] {
            let packet = encode_interleaved_vp8_frame(&mut egress, ms);
            if ms != 40 {
                peer.write_all(&packet).await.unwrap();
            }
        }
        drop(peer);
    };
    let mut tap = NoopTap;
    let mut controls = None;
    let (result, ()) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    let Err(error) = result else {
        panic!("accepted an incomplete ordered recording")
    };
    assert_eq!(error.diagnostic().unwrap().code(), "rtp.sequence_gap");
    let mut samples = 0;
    while let Ok(item) = frames.try_recv() {
        if !item.frame.is_sequence_header() {
            samples += 1;
        }
    }
    assert_eq!(samples, 1);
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

    async fn finish(&mut self, prefix: VecDeque<SequencedMediaFrame>) -> ClientUtilsResult<()> {
        assert!(prefix.is_empty());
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
async fn teardown_flushes_server_control_replies_and_remains_bounded_when_write_timeout_is_disabled()
 {
    let config = RtspClientConfig {
        engine: RtspClientEngineConfig {
            send_options: false,
            write_timeout: Duration::ZERO,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut media = ScriptedPublishMedia::vp8(Vec::new());
    let (client_io, mut server_io) = duplex(8192);
    let mut session = build_duplex_session(client_io, &config, media.tracks());
    let server = async {
        let mut buf = BytesMut::new();
        complete_publish_handshake(&mut server_io, &mut buf).await;
        assert_eq!(
            read_next_rtsp_request(&mut server_io, &mut buf).await,
            "TEARDOWN"
        );
        server_io
            .write_all(b"OPTIONS rtsp://127.0.0.1:8554/live/test RTSP/1.0\r\nCSeq: 92\r\n\r\n")
            .await
            .unwrap();
        assert_ne!(server_io.read_buf(&mut buf).await.unwrap(), 0);
        let Some(RtspMessage::Response(reply)) =
            RtspMessageFramed::default().decode(&mut buf).unwrap()
        else {
            panic!("expected a control reply")
        };
        assert_eq!(reply.status(), RtspStatus::OK);
        assert_eq!(reply.headers().cseq(), Some(92));
        // Withhold the TEARDOWN response and keep the peer open.
        server_io
    };
    let start = tokio::time::Instant::now();
    let mut controls = None;
    let mut tap = NoopTap;
    let (result, _held) = tokio::join!(
        session.drive(&config, &mut tap, &mut media, &mut controls),
        server
    );
    assert!(matches!(result, Ok(Exit::Complete)));
    assert_eq!(start.elapsed(), Duration::from_secs(2));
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
        let mut egress = vp8_egress();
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
async fn ordered_aac_source_change_and_eof_follow_the_last_ready_batch() {
    check_ordered_aac_source_change(false).await;
}

#[tokio::test(start_paused = true)]
async fn rtsp_handoff_814_ordered_aac_source_change_survives_a_second_stall() {
    check_ordered_aac_source_change(true).await;
}

async fn check_ordered_aac_source_change(stall: bool) {
    use crate::engine::{AAC_PLAY_SDP, aggregate_aac};
    use futures::StreamExt;
    use rtsp_formats::interleaved::RtspInterleavedPacket;
    use tokio_util::codec::Encoder;

    let mut config = ordered_play_config();
    let delay = config.engine.max_gap_wait * 2;
    if stall {
        let limits = config.session.delivery.limits();
        config.session.delivery = DeliveryPolicy::Ordered {
            limits: media_core::delivery::QueueLimits::new(1, limits.max_bytes(), limits.max_age())
                .unwrap(),
            stall_timeout: limits.max_age(),
        };
    }
    let (client, mut server) = duplex(64 * 1024);
    let mut session = build_duplex_session(client, &config, None);
    let (sink, mut frames) = client_utils::sink::frame_channel(1);
    let run = async move {
        let mut media = DeliveryDriver::new(sink, config.session.delivery, false).unwrap();
        session
            .drive(&config, &mut NoopTap, &mut media, &mut None)
            .await
    };
    let send = async move {
        play_handshake_with_sdp(&mut server, &mut BytesMut::new(), AAC_PLAY_SDP).await;
        let mut codec = RtspMessageFramed::default();
        let mut bytes = BytesMut::new();
        // The source changes immediately after the repair, then TCP ends.
        for (ssrc, seq) in [0]
            .into_iter()
            .chain(2..=43)
            .chain([45, 1])
            .map(|seq| (123, seq))
            .chain([(456, 80)])
        {
            let packet = RtspInterleavedPacket::try_new(0, aggregate_aac(ssrc, seq)).unwrap();
            codec
                .encode(RtspMessage::Interleaved(packet), &mut bytes)
                .unwrap();
        }
        server.write_all(&bytes).await.unwrap();
    };
    let receive = async move {
        let mut expected = (0..=43)
            .chain([80])
            .flat_map(|seq| std::iter::repeat_n(seq, 200));
        let mut delivered = 0;
        while let Some(item) = frames.next().await {
            assert_eq!(item.frame_seq, delivered);
            if stall && item.frame_seq == 1 + 42 * 200 {
                // The first AU of the last expanded batch reached the sink.
                // Pin the rest behind it until the old gap would have fired.
                tokio::time::sleep(delay).await;
            }
            delivered += 1;
            if let MediaFrame::Audio { payload, .. } = item.frame {
                assert_eq!(Some(payload[0]), expected.next());
            }
        }
        assert_eq!(expected.next(), None);
        assert_eq!(delivered, 2 + 45 * 200);
    };
    let (result, (), ()) = tokio::join!(run, send, receive);
    assert!(matches!(result, Ok(Exit::Complete)));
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

#[test]
fn publication_checks_a_bounded_prefix_and_leaves_later_commands_in_order() {
    let (tx, mut rx) = mpsc::channel(PUBLISH_CONTROL_BURST + 3);
    for _ in 0..PUBLISH_CONTROL_BURST {
        tx.try_send(ClientControl::RequestKeyFrame).unwrap();
    }
    tx.try_send(ClientControl::SelectLayer("high".into()))
        .unwrap();
    tx.try_send(ClientControl::Stop).unwrap();
    tx.try_send(ClientControl::RequestKeyFrame).unwrap();
    assert!(!take_publish_stop(&mut rx));
    assert_eq!(rx.len(), 3, "preserve a turn for I/O");
    assert!(take_publish_stop(&mut rx));
    assert!(matches!(rx.try_recv(), Ok(ClientControl::RequestKeyFrame)));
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
                        // The first packet makes the initial SR due. Stop was
                        // already queued at commit, so the only report should
                        // be the final compound, with the committed count.
                        let Some(RtcpPacket::SenderReport(sr)) = rtcp.packets().first() else {
                            panic!("expected a final sender report");
                        };
                        assert_eq!(sr.sender_info.sender_packet_count, 32);
                        assert!(matches!(rtcp.packets().last(), Some(RtcpPacket::Bye(_))));
                        assert!(!saw_rtcp_bye, "duplicate BYE");
                        saw_rtcp_bye = true;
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
        let client = async {
            let result = session
                .drive(&config, &mut tap, &mut media, &mut controls)
                .await;
            assert!(
                !session.engine.has_pending_outbound(),
                "a timer queued output ahead of Stop after a complete RTP batch"
            );
            result
        };
        tokio::join!(client, server)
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
