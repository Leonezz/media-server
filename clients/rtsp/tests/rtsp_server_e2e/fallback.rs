use std::{net::Ipv4Addr, time::Duration};

use client_utils::sink::ClientControl;
use futures::{SinkExt, StreamExt};
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::{RtspClientEngineConfig, RtspNegotiatedTransport, RtspTransportPreference},
};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::{methods::RtspMethod, status::RtspStatus, version::RtspVersion},
    header::RtspHeader,
    interleaved::RtspInterleavedPacket,
    response::RtspResponse,
};
use stream_center::gop::MediaFrame;
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::codec::Framed;

use super::{finish, start_player};

const MIXED_SDP: &str = "\
v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=mixed\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1\r\n\
a=control:streamid=0\r\n\
m=audio 0 RTP/AVP 111\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=control:streamid=1\r\n";

async fn serve_mixed_tracks(listener: TcpListener, send_frames: bool) {
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_port = udp.local_addr().unwrap().port();
    let (tcp, _) = listener.accept().await.unwrap();
    let mut dialog = Framed::new(tcp, RtspMessageFramed::default());
    let mut video_port = None;
    let mut audio_channel = None;
    let mut rejected_udp = false;

    loop {
        let message = dialog.next().await.expect("EOF before TEARDOWN").unwrap();
        let req = match message {
            RtspMessage::Request(req) => req,
            RtspMessage::Interleaved(_) => continue,
            RtspMessage::Response(_) => panic!("unexpected client response"),
        };
        let response = |status| {
            RtspResponse::builder(status)
                .version(RtspVersion::V1)
                .header(RtspHeader::CSeq, req.headers().cseq().unwrap().to_string())
                .unwrap()
        };
        let ok = response(RtspStatus::OK);
        let response =
            match req.method() {
                RtspMethod::Options => ok
                    .header(RtspHeader::Public, "DESCRIBE, SETUP, PLAY, TEARDOWN")
                    .unwrap(),
                RtspMethod::Describe => ok.body(rtsp_formats::header::ContentType::Sdp, MIXED_SDP),
                RtspMethod::Setup if req.uri().unwrap().path().ends_with("streamid=0") => {
                    let (rtp, rtcp) = req.headers().transport().unwrap().client_port.unwrap();
                    assert!(
                        video_port.replace(rtp).is_none(),
                        "video track was renegotiated"
                    );
                    ok.header(RtspHeader::Session, "SESS42").unwrap().header(
                    RtspHeader::Transport,
                    format!(
                        "RTP/AVP;unicast;client_port={rtp}-{rtcp};server_port={udp_port}-{}",
                        udp_port + 1
                    ),
                ).unwrap()
                }
                RtspMethod::Setup if req.uri().unwrap().path().ends_with("streamid=1") => {
                    let transport = req.headers().transport().unwrap();
                    if let Some((rtp, rtcp)) = transport.interleaved {
                        assert!(rejected_udp, "expected UDP before TCP fallback");
                        audio_channel = Some(rtp);
                        ok.header(RtspHeader::Session, "SESS42")
                            .unwrap()
                            .header(
                                RtspHeader::Transport,
                                format!("RTP/AVP/TCP;unicast;interleaved={rtp}-{rtcp}"),
                            )
                            .unwrap()
                    } else {
                        assert!(video_port.is_some() && transport.client_port.is_some());
                        rejected_udp = true;
                        response(RtspStatus::UnsupportedTransport)
                    }
                }
                RtspMethod::Play | RtspMethod::TearDown => {
                    ok.header(RtspHeader::Session, "SESS42").unwrap()
                }
                other => panic!("unexpected {other} {}", req.uri().unwrap()),
            };
        dialog
            .send(RtspMessage::Response(response.build().unwrap()))
            .await
            .unwrap();
        match req.method() {
            RtspMethod::Play if send_frames => {
                send_media(
                    &mut dialog,
                    &udp,
                    video_port.unwrap(),
                    audio_channel.unwrap(),
                )
                .await
            }
            RtspMethod::TearDown => break,
            _ => {}
        }
    }
}

async fn send_media(
    dialog: &mut Framed<TcpStream, RtspMessageFramed>,
    udp: &UdpSocket,
    video_port: u16,
    audio_channel: u8,
) {
    // The timestamp change flushes the first H.264 access unit.
    let dst = (Ipv4Addr::LOCALHOST, video_port);
    let mut h264_rtp_1 = vec![
        0x80, 0xE0, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44,
    ];
    h264_rtp_1.extend_from_slice(&[0x65, 0x88, 0x84, 0x00, 0x10]);
    udp.send_to(&h264_rtp_1, dst).await.unwrap();

    let mut h264_rtp_2 = vec![
        0x80, 0xE0, 0x00, 0x02, 0x00, 0x00, 0x0B, 0xB8, 0x11, 0x22, 0x33, 0x44,
    ];
    h264_rtp_2.extend_from_slice(&[0x41, 0x9A, 0x24, 0x6C]);
    udp.send_to(&h264_rtp_2, dst).await.unwrap();

    // Send Opus RTP over TCP interleaved on track 1
    let mut opus_rtp = vec![
        0x80, 0xEF, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x55, 0x66, 0x77, 0x88,
    ];
    opus_rtp.extend_from_slice(b"\xfcopus-tcp"); // One 20 ms stereo Opus packet.
    dialog
        .send(RtspMessage::Interleaved(
            RtspInterleavedPacket::try_new(audio_channel, opus_rtp.into()).unwrap(),
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_rtsp_single_track_tcp_fallback_preserves_earlier_udp_track() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("rtsp://{}/live/mixed", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve_mixed_tracks(listener, true));
    let cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpWithTcpFallback,
            ..Default::default()
        },
        ..Default::default()
    };
    let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
    let (mut rx, pull_task) = start_player(&url, RtspClient::new(cfg), Some(ctrl_rx));

    tokio::time::timeout(Duration::from_secs(3), async {
        let (mut video, mut audio) = (false, false);
        while let Some(item) = rx.next().await {
            video |= matches!(item.frame, MediaFrame::Video { .. });
            audio |= matches!(item.frame, MediaFrame::Audio { .. });
            if video && audio {
                return;
            }
        }
        panic!("mixed transport session ended early, video={video}, audio={audio}");
    })
    .await
    .expect("expected both UDP video and interleaved TCP audio");

    ctrl_tx.send(ClientControl::Stop).await.unwrap();
    let report = finish(pull_task).await;
    assert!(report.udp_fell_back_to_tcp);
    assert!(matches!(
        report.negotiated_transports.as_slice(),
        [
            RtspNegotiatedTransport::UdpUnicast { .. },
            RtspNegotiatedTransport::TcpInterleaved { .. }
        ]
    ));
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn silent_negotiated_video_times_out_and_tears_down_the_dialog() {
    use client_utils::errors::ClientUtilsError;
    use media_core::delivery::{DeliveryError, DeliveryPolicy};
    use rtsp_client::errors::RtspClientError;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("rtsp://{}/live/silent", listener.local_addr().unwrap());
    let server = tokio::spawn(serve_mixed_tracks(listener, false));
    let mut cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpWithTcpFallback,
            ..Default::default()
        },
        ..Default::default()
    };
    let DeliveryPolicy::Live {
        recovery_timeout, ..
    } = &mut cfg.session.delivery
    else {
        panic!("expected live playback");
    };
    *recovery_timeout = Duration::from_millis(50);
    let (_rx, player) = start_player(&url, RtspClient::new(cfg), None);
    tokio::time::timeout(Duration::from_secs(3), async {
        assert!(matches!(
            player.await.unwrap(),
            Err(RtspClientError::ClientUtils(ClientUtilsError::Delivery(
                DeliveryError::RecoveryTimeout
            )))
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}
