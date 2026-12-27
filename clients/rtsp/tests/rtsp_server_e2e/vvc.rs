use std::time::Duration;

use client_utils::{
    sink::frame_channel,
    tap::{MemoryTap, TapDir, TapEvent, TapQosEvent, TapSignalingEvent, TapTransportKind},
};
use codec_av2::{assembly::Av2TemporalAssembler, obu::Av2ObuStream};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_vvc::{VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcConfig};
use futures::StreamExt;
use media_core::MediaFrame;
use rtp_adapter::{
    media_frame_to_rtp_packetizer_item,
    sdp::{RtpMediaParameters, RtpTrackSpec},
};
use rtp_formats::{
    codec::vvc::{RtpVvcFmtp, VvcDonMode, VvcRtpPacket, VvcRtpPayload},
    errors::RtpError,
    packet::RtpTrivialPacket,
};
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::{RtspClientEngineConfig, RtspNegotiatedTransport, RtspTransportPreference},
    errors::RtspClientError,
    sdp::RtspPublishTracks,
};
use rtsp_formats::consts::status::RtspStatus;
use sdp_formats::session::Sdp;
use stream_center::{events::PublishRequest, stream_source::PublishProtocol};
use stream_types::StreamIdentifier;
use tokio::sync::mpsc;
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireDecodeWith, WireEncode};
use yams_diagnostics::find_source;

use super::{TestRtspEnv, finish, start_player, start_publisher, subscribed};

// The independent VTM 24 low-delay P sample shared with analyzer-inputs.
// FFprobe reports three packets (364, 98 and 93 bytes), the first one key.
const VTM: &[u8] = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");
const PUBLISH_MTU: usize = 48;

fn picture(au: &VvcAccessUnit, pts_ns: u64) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VVC,
            if au.is_random_access() {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(pts_ns),
        ),
        payload: VideoFrameUnit::Vvc {
            unit: Box::new(au.clone()),
        },
    }
}

fn check_wire(tap: &MemoryTap, dir: TapDir, cfg: &VvcConfig, expected_packets: u64) {
    let events = tap.snapshot();
    let sdp_kind = if dir == TapDir::Tx {
        "announce"
    } else {
        "describe"
    };
    let text = events
        .iter()
        .find_map(|(_, ev)| match ev {
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind,
                direction,
                sdp_text,
            }) if *kind == sdp_kind && *direction == dir => Some(sdp_text),
            _ => None,
        })
        .expect("missing RTSP session description");
    let sdp = Sdp::reader().read_from(text).unwrap();
    assert_eq!(sdp.media_description.len(), 1);
    let track = RtpTrackSpec::select(&sdp.media_description[0])
        .unwrap()
        .unwrap();
    assert_eq!(track.map.encoding_name, "H266");
    assert_eq!(track.map.clock_rate, 90_000);
    assert_eq!(track.map.payload_type, 108);
    let fmtp = track.fmtp.unwrap();
    assert_eq!(fmtp.fmt, track.map.payload_type);
    let params = fmtp.params.parse::<RtpVvcFmtp>().unwrap();
    assert_eq!(params.don_mode(), VvcDonMode::InOrder);
    assert_eq!(params.sprop_max_don_diff, Some(0));
    assert_eq!(params.sprop_depack_buf_bytes.unwrap_or_default(), 0);
    let signalled = params.to_video_config().unwrap().unwrap();
    assert_eq!(signalled.vps(), cfg.vps());
    assert_eq!(signalled.sps(), cfg.sps());
    assert_eq!(signalled.pps(), cfg.pps());

    let mut first_ts = None;
    let mut next_seq = None;
    let mut au = 0;
    let mut packets = 0;
    let mut key_units = Vec::new();
    let mut fragmented_slice = false;
    for (_, ev) in &events {
        let TapEvent::TransportUnit {
            id,
            direction,
            kind: TapTransportKind::Rtp { is_rtx: false, .. },
            payload,
        } = ev
        else {
            continue;
        };
        assert_eq!(*direction, dir);
        packets += 1;
        assert!(au < 3, "packet after the third marked picture");
        let packet = RtpTrivialPacket::decode_exact(payload.clone()).unwrap();
        let h = &packet.header;
        assert_eq!(h.payload_type(), track.map.payload_type);
        assert_eq!(
            h.sequence_number,
            *next_seq.get_or_insert(h.sequence_number)
        );
        next_seq = Some(h.sequence_number.wrapping_add(1));
        assert_eq!(
            h.timestamp
                .wrapping_sub(*first_ts.get_or_insert(h.timestamp)),
            au * 3_000
        );
        if au == 0 {
            key_units.push(*id);
        }
        if dir == TapDir::Tx {
            assert!(payload.len() <= PUBLISH_MTU);
            let item =
                VvcRtpPacket::decode_with_exact(packet.payload, VvcDonMode::InOrder).unwrap();
            fragmented_slice |= matches!(
                item.payload,
                VvcRtpPayload::Fragment(fu) if fu.fu_type.is_vcl() && !fu.start && !fu.end
            );
        }
        au += u32::from(h.marker);
    }
    assert_eq!(au, 3);
    assert_eq!(packets, expected_packets);
    if dir == TapDir::Tx {
        assert!(fragmented_slice);
    }
    assert!(events.iter().any(|(_, ev)| matches!(
        ev, TapEvent::Qos(TapQosEvent::FrameLineage {
            units, missing_fragments: 0, is_keyframe: true, ..
        }) if units.as_slice() == key_units.as_slice()
    )));
}

async fn vtm_round_trip(transport: RtspTransportPreference) {
    let source = VvcAnnexB::decode_exact(Bytes::from_static(VTM)).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for record in source.units() {
        pictures.extend(assembler.push(record.nal.clone(), ()).unwrap());
    }
    pictures.extend(assembler.finish().unwrap());
    assert_eq!(
        pictures
            .iter()
            .map(|au| au.units().len())
            .collect::<Vec<_>>(),
        [7, 3, 3]
    );
    let cfg = pictures[0].config();
    assert_eq!(cfg.aps().len(), 2);

    let env = TestRtspEnv::start().await;
    let id = StreamIdentifier::new("live".into(), "vtm".into()).unwrap();
    let url = format!("rtsp://{}/live/vtm", env.addr);
    let publishing = MemoryTap::new();
    let playing = MemoryTap::new();
    let publisher = RtspClient::new(RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport,
            rtp_mtu: PUBLISH_MTU,
            ..Default::default()
        },
        ..Default::default()
    })
    .with_tap(publishing.clone());
    let (tx, pub_task) = start_publisher(&url, publisher, None);
    // TCP probes the verified AU directly. UDP exercises an explicit sequence header.
    if transport == RtspTransportPreference::UdpUnicast {
        tx.send(MediaFrame::VideoConfig {
            config: Box::new(cfg.clone().into()),
            timestamp_nano: 0,
            layer_id: None,
        })
        .await
        .unwrap();
    }
    tx.send(picture(&pictures[0], 0)).await.unwrap();
    env.wait_for("vtm", |d| d.video_config.is_some()).await;
    let description = env.sc_tx.describe(&id).await.unwrap();
    // RTSP registers on the first SETUP, before any later tracks are known.
    // An unknown audio track has no codec or config and must not enter DESCRIBE.
    assert!(description.has_video);
    assert!(description.snapshot.audio.codec().is_none() && description.audio_config.is_none());
    assert_eq!(
        description.snapshot.video.codec(),
        Some(VideoCodecCommon::VVC)
    );
    assert!(matches!(description.video_config, Some(VideoConfig::Vvc(c)) if c.as_ref() == cfg));

    let player = RtspClient::new(RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport,
            ..Default::default()
        },
        ..Default::default()
    })
    .with_tap(playing.clone());
    let (mut rx, play_task) = start_player(&format!("{url}?replayGops=1"), player, None);
    env.wait_for("vtm", subscribed).await;
    tx.send(picture(&pictures[1], 33_333_333)).await.unwrap();
    tx.send(picture(&pictures[2], 66_666_667)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        let header = rx.next().await.expect("missing VVC configuration").frame;
        let MediaFrame::VideoConfig { config, .. } = header else {
            panic!("expected the complete configuration before the IDR");
        };
        assert!(matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == cfg));
        let mut records = source.units().iter();
        for (i, expected) in pictures.iter().enumerate() {
            let frame = rx.next().await.expect("missing VVC picture").frame;
            assert_eq!(frame.video_codec_id(), Some(VideoCodecCommon::VVC));
            assert_eq!(frame.is_video_key_frame(), i == 0);
            assert_eq!(
                frame.get_presentation_timestamp_ns(),
                [0, 33_333_333, 66_666_666][i]
            );
            let MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } = frame
            else {
                panic!("unexpected VVC playback item");
            };
            assert_eq!(usize::from(unit.picture_header().ph_pic_order_cnt_lsb), i);
            assert_eq!(unit.as_ref(), expected);
            assert_eq!(unit.config(), cfg);
            for (nal, _) in unit.units() {
                let range = records.next().unwrap().nal_range.clone();
                assert_eq!(nal.encode_to_bytes().unwrap().as_ref(), &VTM[range]);
            }
        }
        assert!(records.next().is_none());
    })
    .await
    .expect("timed out waiting for VTM replay and live pictures");
    drop(tx);
    let sent = finish(pub_task).await;
    let received = finish(play_task).await;
    assert_eq!(sent.frames_published, 3);
    assert_eq!(received.frames_received, 4);
    assert!(rx.next().await.is_none());
    for report in [&sent, &received] {
        assert!(report.session_established && !report.udp_fell_back_to_tcp);
        assert!(matches!(
            (transport, report.negotiated_transports.as_slice()),
            (
                RtspTransportPreference::TcpInterleaved,
                [RtspNegotiatedTransport::TcpInterleaved { .. }]
            ) | (
                RtspTransportPreference::UdpUnicast,
                [RtspNegotiatedTransport::UdpUnicast { .. }]
            )
        ));
    }
    check_wire(&publishing, TapDir::Tx, cfg, sent.rtp_packets_sent);
    check_wire(&playing, TapDir::Rx, cfg, received.rtp_packets_received);
}

#[tokio::test]
async fn vtm_publish_replay_and_live_over_interleaved_tcp() {
    vtm_round_trip(RtspTransportPreference::TcpInterleaved).await;
}

#[tokio::test]
async fn vtm_publish_replay_and_live_over_unicast_udp() {
    vtm_round_trip(RtspTransportPreference::UdpUnicast).await;
}

#[tokio::test]
async fn av2_fails_before_dial_and_a_non_rtp_publication_cannot_be_described_as_rtp() {
    // The first independently delimited IVF payload from SVT-AV2 v0.1.0.
    let ivf = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
    let mut assembler = Av2TemporalAssembler::default();
    let mut offset = 44;
    let stream = Av2ObuStream::decode_exact(Bytes::from_static(&ivf[offset..286])).unwrap();
    for obu in stream.obus {
        let len = obu.encoded_len();
        assert!(assembler.push(offset, obu).unwrap().is_none());
        offset += len;
    }
    let unit = assembler.finish().unwrap().unwrap();
    let video = VideoConfig::from(unit.config().unwrap().clone());
    let config = MediaFrame::VideoConfig {
        config: Box::new(video.clone()),
        timestamp_nano: 0,
        layer_id: None,
    };
    let frame = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AV2,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(0),
        ),
        payload: VideoFrameUnit::Av2 {
            unit: Box::new(unit),
        },
    };
    let unsupported = |error: &(dyn std::error::Error + 'static)| {
        assert!(
            matches!(
                find_source::<RtpError>(error),
                Some(RtpError::UnsupportedVideoCodec(VideoCodecCommon::AV2))
            ),
            "{error}"
        );
    };
    unsupported(&RtpMediaParameters::from_video_config(&video).unwrap_err());
    let mut mislabeled = frame.clone();
    if let MediaFrame::Video { frame_info, .. } = &mut mislabeled {
        frame_info.codec_id = VideoCodecCommon::AV1;
    }
    for input in [&config, &frame, &mislabeled] {
        unsupported(&media_frame_to_rtp_packetizer_item(input.clone()).unwrap_err());
    }
    let env = TestRtspEnv::start().await;
    let url = format!("rtsp://{}/live/av2", env.addr);
    let tap = MemoryTap::new();
    let client = || RtspClient::default().with_tap(tap.clone());
    let metadata = MediaFrame::Metadata {
        timestamp_nano: 0,
        metadata: Box::new(media_core::StreamMetadata {
            video_codec: Some(VideoCodecCommon::AV2),
            ..Default::default()
        }),
    };
    for input in [metadata, config.clone(), frame, mislabeled] {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(input).await.unwrap();
        drop(tx);
        unsupported(&client().push(&url, &mut rx, None).await.unwrap_err());
    }
    let (tx, mut rx) = mpsc::channel(1);
    drop(tx);
    let tracks = RtspPublishTracks::new(Some(video), None);
    unsupported(
        &client()
            .push_with_tracks(&url, tracks, &mut rx, None)
            .await
            .unwrap_err(),
    );
    assert!(tap.snapshot().is_empty());

    let id = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
    let publication = env
        .sc_tx
        .publish(PublishRequest::new(
            PublishProtocol::Custom("fixture".into()),
            id.clone(),
        ))
        .await
        .unwrap();
    publication.send(config).await.unwrap();
    env.wait_for("av2", |d| d.video_config.is_some()).await;
    let (mut sink, _rx) = frame_channel(4);
    let err = RtspClient::default()
        .pull_into_sink(&url, &mut sink)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            RtspClientError::UnexpectedStatus {
                method: "DESCRIBE",
                status: RtspStatus::NotAcceptable,
                ..
            }
        ),
        "{err}"
    );
    assert!(!subscribed(&env.sc_tx.describe(&id).await.unwrap()));
    publication.close().await.unwrap();
}
