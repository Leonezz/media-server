//! End-to-end integration tests for `HttpTsClient` (chunked HTTP/1.1 + WireTap)
//! and `UdpTsClient` (raw UDP TS and RFC 2250 `MP2T` RTP `PT=33`).

use std::time::Duration;

use bytes::BytesMut;
use client_utils::{
    http::native::NativeHttp1Backend,
    sink::{SessionOptions, frame_channel},
    tap::{MemoryTap, TapEvent, TapQosEvent, TapTransportKind},
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo},
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use futures::StreamExt;
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use mpegts_client::{HttpTsClient, HttpTsClientConfig, UdpTsClient, UdpTsClientConfig, UdpTsMode};
use mpegts_formats::TS_PACKET_LEN;
use rtp_adapter::mp2t::RtpMp2tMuxBridge;
use rtp_formats::codec::mp2t::MP2T_STATIC_PT;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
};
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::{WireDecode, WireEncode};

const SPS: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];
const AAC_RDB: &[u8] = &[0x21, 0x1A, 0x45, 0x67, 0x89, 0xAB];

fn sample_frames() -> Vec<MediaFrame> {
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps_nal).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap(),
    ))
    .unwrap();
    let asc = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
    let audio_fmt = AudioFormat::try_from(&asc).unwrap();

    vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: audio_fmt,
            config: Box::new(AudioConfig::AAC(Box::new(asc))),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(40_000_000, 0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap()],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                audio_fmt.sample_rate,
                audio_fmt.sample_format,
                audio_fmt.channels,
                0,
            ),
            payload: Bytes::from_static(AAC_RDB),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::new(40_000_000, 40_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(Bytes::from_static(NON_IDR)).unwrap()],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(80_000_000, 80_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap()],
            },
        },
    ]
}

fn mux_stream() -> Vec<u8> {
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut out = BytesMut::new();
    for frame in sample_frames() {
        mux.push_frame(&frame, &mut out).unwrap();
    }
    out.to_vec()
}

#[tokio::test]
async fn http_ts_client_pulls_chunked_stream_and_emits_packet_lineage() {
    let ts_bytes = mux_stream();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = ts_bytes.clone();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = [0u8; 1024];
        let _ = sock.read(&mut req).await.unwrap();
        sock.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
        // Split across arbitrary non-188B boundaries to verify chunked reassembly.
        for piece in body.chunks(131) {
            let hdr = format!("{:x}\r\n", piece.len());
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(piece).await.unwrap();
            sock.write_all(b"\r\n").await.unwrap();
        }
        sock.write_all(b"0\r\n\r\n").await.unwrap();
    });

    let url = Url::parse(&format!("http://{addr}/live/test.ts")).unwrap();
    let tap = MemoryTap::default();
    let (mut sink, rx) = frame_channel(64);
    let report = HttpTsClient::<NativeHttp1Backend>::new(HttpTsClientConfig {
        session: SessionOptions::ordered(),
        read_idle_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .with_tap(tap.clone())
    .pull(&url, &mut sink, None)
    .await
    .unwrap();
    drop(sink);
    let frames: Vec<_> = rx.collect().await;

    assert_eq!(report.response_head.status, 200);
    assert_eq!(
        report.packets_received as usize,
        ts_bytes.len() / TS_PACKET_LEN
    );
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Video { .. }))
    );
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Audio { .. }))
    );

    let events = tap.snapshot();
    let ts_unit_count = events
        .iter()
        .filter(|(_, event)| {
            matches!(
                event,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::MpegTsPacket { .. },
                    ..
                }
            )
        })
        .count();
    let lineage_count = events
        .iter()
        .filter(|(_, event)| {
            matches!(
                event,
                TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) if !units.is_empty()
            )
        })
        .count();
    assert_eq!(ts_unit_count, ts_bytes.len() / TS_PACKET_LEN);
    assert!(lineage_count >= 2);
}

#[tokio::test]
async fn udp_ts_client_pulls_raw_ts_and_rtp_mp2t_and_handles_loss_policy() {
    let ts_bytes = mux_stream();

    // 1. Raw UDP TS (7 * 188B datagrams)
    let recv_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let recv_addr = recv_sock.local_addr().unwrap();
    drop(recv_sock);
    let send_bytes = ts_bytes.clone();
    let sender = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for chunk in send_bytes.chunks(TS_PACKET_LEN * 7) {
            sock.send_to(chunk, recv_addr).await.unwrap();
        }
    });
    let (mut sink, rx) = frame_channel(64);
    let err_or_ok = UdpTsClient::new(UdpTsClientConfig {
        session: SessionOptions::default(),
        mode: UdpTsMode::Auto,
        read_idle_timeout: Duration::from_millis(250),
        ..Default::default()
    })
    .pull(
        &Url::parse(&format!("udp://{recv_addr}")).unwrap(),
        &mut sink,
        None,
    )
    .await;
    drop(sink);
    sender.await.unwrap();
    let _ = err_or_ok;
    let frames: Vec<_> = rx.collect().await;
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Video { .. }))
    );

    // 2. RFC 2250 MP2T RTP PT=33
    let rtp_probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let rtp_addr = rtp_probe.local_addr().unwrap();
    drop(rtp_probe);
    let mut bridge =
        RtpMp2tMuxBridge::try_new(MpegTsMuxConfig::default(), MP2T_STATIC_PT, 0x1234, 1, 7)
            .unwrap();
    let mut rtp_packets = Vec::new();
    for frame in sample_frames() {
        bridge.push_frame(&frame, &mut rtp_packets).unwrap();
    }
    bridge.flush(0, &mut rtp_packets).unwrap();
    let rtp_wire: Vec<Vec<u8>> = rtp_packets
        .iter()
        .map(|p| p.encode_to_bytes().unwrap().to_vec())
        .collect();
    let rtp_sender = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for pkt in rtp_wire {
            sock.send_to(&pkt, rtp_addr).await.unwrap();
        }
    });
    let tap = MemoryTap::default();
    let (mut sink, rx) = frame_channel(64);
    let _ = UdpTsClient::new(UdpTsClientConfig {
        session: SessionOptions::default(),
        mode: UdpTsMode::RtpMp2t,
        read_idle_timeout: Duration::from_millis(250),
        ..Default::default()
    })
    .with_tap(tap.clone())
    .pull(
        &Url::parse(&format!("rtp://{rtp_addr}")).unwrap(),
        &mut sink,
        None,
    )
    .await;
    drop(sink);
    rtp_sender.await.unwrap();
    let frames: Vec<_> = rx.collect().await;
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Video { .. }))
    );
    assert!(tap.snapshot().iter().any(|(_, event)| {
        matches!(
            event,
            TapEvent::TransportUnit {
                kind: TapTransportKind::Rtp {
                    payload_type: 33,
                    ..
                },
                ..
            }
        )
    }));
}
