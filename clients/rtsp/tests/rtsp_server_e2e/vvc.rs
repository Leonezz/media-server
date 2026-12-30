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
use codec_vvc::{VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcConfig, VvcNalUnit};
use futures::StreamExt;
use media_core::MediaFrame;
use rtp_adapter::{
    media_frame_to_rtp_packetizer_item,
    sdp::{RtpMediaParameters, RtpTrackSpec},
};
use rtp_formats::{
    codec::vvc::{RtpVvcFmtp, VvcDonMode, VvcRtpPacket, VvcRtpPayload, VvcSendMode},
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

fn check_wire(
    tap: &MemoryTap,
    dir: TapDir,
    cfg: &VvcConfig,
    expected_packets: u64,
    mode: VvcSendMode,
) {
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
                ..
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
    let interleaved = mode.depack_buf_bytes().is_some();
    assert_eq!(params.sprop_sublayer_id, mode.sublayer_id());
    assert_eq!(params.sprop_ols_id, mode.ols_id());
    assert_eq!(
        params.declarative_binding().unwrap().send_mode().unwrap(),
        mode
    );
    assert_eq!(params.sprop_max_don_diff, Some(u16::from(interleaved)));
    assert_eq!(
        params.sprop_depack_buf_bytes.map(|n| n as usize),
        mode.depack_buf_bytes()
    );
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
    let mut dons = Vec::new();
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
        let item = VvcRtpPacket::decode_with_exact(packet.payload, params.don_mode()).unwrap();
        if interleaved {
            let count = match &item.payload {
                VvcRtpPayload::Aggregation(nals) => nals.len(),
                VvcRtpPayload::Fragment(fu) if !fu.start => 0,
                _ => 1,
            };
            assert_eq!(item.donl.is_some(), count != 0);
            for i in 0..count {
                dons.push(item.donl.unwrap().wrapping_add(i as u16));
            }
        }
        if dir == TapDir::Tx {
            assert!(payload.len() <= PUBLISH_MTU);
            fragmented_slice |= matches!(
                item.payload,
                VvcRtpPayload::Fragment(fu) if fu.fu_type.is_vcl() && !fu.start && !fu.end
            );
        }
        au += u32::from(h.marker);
    }
    assert_eq!(au, 3);
    assert_eq!(packets, expected_packets);
    if interleaved {
        // The first slice crosses just the preceding APS (IDR) or AUD
        // (P). The selected layer has two extra NALs, an OPI and VPS.
        let expected: &[u16] = if mode.ols_id().is_some() {
            &[0, 1, 2, 3, 4, 5, 7, 6, 8, 10, 9, 11, 13, 12, 14]
        } else {
            &[0, 1, 2, 3, 5, 4, 6, 8, 7, 9, 11, 10, 12]
        };
        let origin = dons[0];
        assert_eq!(
            dons.iter()
                .map(|don| don.wrapping_sub(origin))
                .collect::<Vec<_>>(),
            expected
        );
    } else {
        assert_eq!(params.don_mode(), VvcDonMode::InOrder);
    }
    if dir == TapDir::Tx {
        assert!(fragmented_slice);
    }
    assert!(events.iter().any(|(_, ev)| matches!(
        ev, TapEvent::Qos(TapQosEvent::FrameLineage {
            units, missing_fragments: 0, is_keyframe: true, ..
        }) if units.as_slice() == key_units.as_slice()
    )));
}

fn vtm_pictures(ols: Option<u16>) -> (Vec<Bytes>, Vec<VvcAccessUnit>) {
    let bytes = if ols.is_some() {
        &include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc")[..]
    } else {
        VTM
    };
    let source = VvcAnnexB::decode_exact(Bytes::from_static(bytes)).unwrap();
    let original = |i: usize| Bytes::from_static(&bytes[source.units()[i].nal_range.clone()]);
    let records: Vec<_> = if let Some(ols) = ols {
        assert_eq!(ols, 1);
        // VTM 24, independent OLS 1 (layer ID 3). Keep physical NALs
        // by index and independently signal OLS 1, opi_htid_plus1 = 1.
        [0, 1, 2, 9, 10, 11, 12, 13, 14, 15, 18, 19, 20, 23, 24]
            .into_iter()
            .map(|i| {
                if i == 1 {
                    Bytes::from_static(&[0, 0x61, 0xd1, 0x40])
                } else {
                    original(i)
                }
            })
            .collect()
    } else {
        (0..source.units().len()).map(original).collect()
    };
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for record in &records {
        pictures.extend(
            assembler
                .push(VvcNalUnit::decode_exact(record.clone()).unwrap(), ())
                .unwrap(),
        );
    }
    pictures.extend(assembler.finish().unwrap());
    assert_eq!(
        pictures
            .iter()
            .map(|au| au.units().len())
            .collect::<Vec<_>>(),
        if ols.is_some() { [9, 3, 3] } else { [7, 3, 3] }
    );
    (records, pictures)
}

async fn vtm_round_trip(
    transport: RtspTransportPreference,
    publish: VvcSendMode,
    play: VvcSendMode,
) {
    let (source, pictures) = vtm_pictures(publish.ols_id());
    let cfg = pictures[0].config();
    assert_eq!(cfg.aps().len(), 2);

    let env = TestRtspEnv::start_with_options(None, play).await;
    let id = StreamIdentifier::new("live".into(), "vtm".into()).unwrap();
    let url = format!("rtsp://{}/live/vtm", env.addr);
    let publishing = MemoryTap::new();
    let playing = MemoryTap::new();
    let publisher = RtspClient::new(RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport,
            rtp_mtu: PUBLISH_MTU,
            vvc_send_mode: publish,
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
    if publish.depack_buf_bytes().is_some() {
        // Section 6 keeps the greatest DON until the next NAL or BYE.
        tx.send(picture(&pictures[1], 33_333_333)).await.unwrap();
    }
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
    if publish.depack_buf_bytes().is_none() {
        tx.send(picture(&pictures[1], 33_333_333)).await.unwrap();
    }
    tx.send(picture(&pictures[2], 66_666_667)).await.unwrap();
    let mut tx = Some(tx);
    let delayed = usize::from(publish.depack_buf_bytes().is_some())
        + usize::from(play.depack_buf_bytes().is_some());
    tokio::time::timeout(Duration::from_secs(4), async {
        let header = rx.next().await.expect("missing VVC configuration").frame;
        let MediaFrame::VideoConfig { config, .. } = header else {
            panic!("expected the complete configuration before the IDR");
        };
        assert!(matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == cfg));
        let mut records = source.iter();
        for (i, expected) in pictures.iter().enumerate() {
            if pictures.len() - i == delayed {
                // Let the publisher send BYE and the server finish PLAY.
                drop(tx.take());
            }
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
                assert_eq!(&nal.encode_to_bytes().unwrap(), records.next().unwrap());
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
        assert!(report.session_established && report.udp_fallback.is_none());
        let [track] = report.tracks.as_slice() else {
            panic!("expected one VVC track");
        };
        assert!(matches!(
            (transport, &track.transport),
            (
                RtspTransportPreference::TcpInterleaved,
                RtspNegotiatedTransport::TcpInterleaved { .. }
            ) | (
                RtspTransportPreference::UdpUnicast,
                RtspNegotiatedTransport::UdpUnicast { .. }
            )
        ));
    }
    check_wire(&publishing, TapDir::Tx, cfg, sent.rtp_packets_sent, publish);
    check_wire(
        &playing,
        TapDir::Rx,
        cfg,
        received.rtp_packets_received,
        play,
    );
}

#[path = "../../../../codec/vvc/tests/support/hrd.rs"]
mod hrd;

#[tokio::test]
async fn selected_t2_replay_keeps_the_hrd_clock_and_rtp_display_times_across_two_periods() {
    const STREAM: &[u8] = &hrd::corrected_t2();
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(STREAM)).unwrap();
    let mut reader = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for record in stream.units() {
        units.extend(reader.push(record.nal.clone(), ()).unwrap());
    }
    units.extend(reader.finish().unwrap());
    // VTM T2. The second BP has different output delays despite the
    // same four-tick removal interval. The first IDR comes from replay.
    let display = [8, 24, 16, 12, 20, 40, 35, 31, 39, 47];
    assert_eq!(units.len(), display.len());
    let ns = |ticks: u64| ticks * 1_000_000_000 / 30;
    let frame = |i: usize| {
        let mut f = picture(&units[i], ns(display[i]));
        f.set_decode_timestamp_ns(ns(4 * i as u64));
        f
    };
    let ordered = VvcSendMode::IN_ORDER.with_sublayer_id(2).unwrap();
    let don = VvcSendMode::slice_first(8192)
        .unwrap()
        .with_sublayer_id(2)
        .unwrap();
    for (publish, play) in [(ordered, don), (don, ordered)] {
        let env = TestRtspEnv::start_with_options(None, play).await;
        let url = format!("rtsp://{}/live/timed", env.addr);
        let client = |mode| {
            RtspClient::new(RtspClientConfig {
                engine: RtspClientEngineConfig {
                    transport: RtspTransportPreference::TcpInterleaved,
                    vvc_send_mode: mode,
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        let (tx, publishing) = start_publisher(&url, client(publish), None);
        tx.send(frame(0)).await.unwrap();
        tx.send(frame(1)).await.unwrap();
        env.wait_for("timed", |d| d.video_config.is_some()).await;
        let (mut rx, playing) = start_player(&format!("{url}?replayGops=1"), client(ordered), None);
        env.wait_for("timed", subscribed).await;
        for i in 2..units.len() {
            tx.send(frame(i)).await.unwrap();
        }
        let mut tx = Some(tx);
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut i = 0;
            let mut clock = codec_vvc::access::VvcHrdClock::default();
            while let Some(item) = rx.next().await {
                let f = item.frame;
                if f.is_sequence_header() {
                    assert_eq!(f.get_decode_timestamp_ns(), ns(i as u64 * 4));
                    continue;
                }
                assert_eq!(
                    f.get_decode_timestamp_ns(),
                    ns(i as u64 * 4),
                    "decode AU {i}"
                );
                assert_eq!(
                    f.get_presentation_timestamp_ns(),
                    ns(display[i]),
                    "display AU {i}"
                );
                let MediaFrame::Video {
                    payload: VideoFrameUnit::Vvc { unit },
                    ..
                } = f
                else {
                    panic!("expected VVC")
                };
                assert_eq!(unit.operating_point().highest_tid(), 2);
                let time = clock.observe(&unit).unwrap().unwrap();
                assert_eq!((time.removal, time.output), (i as u64 * 4, display[i]));
                assert_eq!(unit.picture_header(), units[i].picture_header());
                i += 1;
                if i == units.len() - 1 {
                    drop(tx.take()); // release the last interleaved AU
                }
            }
            assert_eq!(i, units.len());
        })
        .await
        .expect("timed VVC replay");
        assert_eq!(
            finish(publishing).await.frames_published,
            units.len() as u64
        );
        assert!(finish(playing).await.session_established);
    }
}

#[tokio::test]
async fn vtm_publish_replay_and_live_over_interleaved_tcp() {
    vtm_round_trip(
        RtspTransportPreference::TcpInterleaved,
        VvcSendMode::IN_ORDER,
        VvcSendMode::IN_ORDER,
    )
    .await;
}

#[tokio::test]
async fn vtm_publish_replay_and_live_over_unicast_udp() {
    vtm_round_trip(
        RtspTransportPreference::UdpUnicast,
        VvcSendMode::IN_ORDER,
        VvcSendMode::IN_ORDER,
    )
    .await;
}

#[tokio::test]
async fn vtm_announce_and_describe_choose_interleaving_independently() {
    let mode = VvcSendMode::slice_first(171).unwrap();
    let tcp = RtspTransportPreference::TcpInterleaved;
    vtm_round_trip(tcp, mode, VvcSendMode::IN_ORDER).await;
    vtm_round_trip(tcp, VvcSendMode::IN_ORDER, mode).await;
    vtm_round_trip(tcp, mode, mode).await;
}

#[tokio::test]
async fn vtm_rtsp_binds_sublayer_and_ols_independently_of_don_order() {
    let tcp = RtspTransportPreference::TcpInterleaved;
    let capped = VvcSendMode::IN_ORDER.with_sublayer_id(0).unwrap();
    vtm_round_trip(tcp, capped, VvcSendMode::IN_ORDER).await;
    let publish = capped.with_ols_id(1).unwrap();
    let play = VvcSendMode::slice_first(1024)
        .unwrap()
        .with_ols_id(1)
        .unwrap();
    vtm_round_trip(tcp, publish, play).await;
}

#[tokio::test]
async fn vvc_ols_and_opi_conflicts_fail_before_dial() {
    let url = "rtsp://127.0.0.1:1/live/point";
    let (_, base) = vtm_pictures(None);
    let (_, layer) = vtm_pictures(Some(1));
    let stream =
        VvcAnnexB::decode_exact(&include_bytes!("../../../../codec/vvc/tests/vvenc-b.vvc")[..])
            .unwrap();
    let mut first = vec![VvcNalUnit::decode_exact(&[0, 0x61, 0x52][..]).unwrap()]; // Htid 1
    first.extend(stream.units()[..3].iter().map(|r| r.nal.clone()));
    let wider_opi = VvcAccessUnit::try_new(None, first).unwrap();
    for (unit, mode, needs_picture) in [
        (
            &base[0],
            VvcSendMode::IN_ORDER.with_ols_id(0).unwrap(),
            false,
        ), // missing VPS
        (
            &layer[0],
            VvcSendMode::IN_ORDER.with_ols_id(0).unwrap(),
            false,
        ), // wrong layer
        (
            &wider_opi,
            VvcSendMode::IN_ORDER.with_sublayer_id(0).unwrap(),
            true,
        ),
    ] {
        let tap = MemoryTap::new();
        let client = RtspClient::new(RtspClientConfig {
            engine: RtspClientEngineConfig {
                vvc_send_mode: mode,
                ..Default::default()
            },
            ..Default::default()
        })
        .with_tap(tap.clone());
        let tracks = RtspPublishTracks::new(Some(unit.config().clone().into()), None);
        let (tx, mut rx) = mpsc::channel(1);
        if needs_picture {
            tx.send(picture(unit, 0)).await.unwrap();
        }
        drop(tx);
        let error = client
            .push_with_tracks(url, tracks, &mut rx, None)
            .await
            .unwrap_err();
        let cause = find_source::<RtpError>(&error);
        if needs_picture || unit.config().vps().is_some() {
            assert!(matches!(cause, Some(RtpError::Vvc(_))), "{error:?}");
        } else {
            assert!(
                matches!(
                    cause,
                    Some(RtpError::VvcConfiguration(
                        "sprop-ols-id requires a known VPS"
                    ))
                ),
                "{error:?}"
            );
        }
        assert!(tap.snapshot().is_empty());
    }
}

#[tokio::test]
async fn slice_first_rejects_bad_config_or_first_picture_before_dial() {
    let (_, pictures) = vtm_pictures(None);
    let key = &pictures[0];
    let url = "rtsp://127.0.0.1:1/live/vtm";
    let tracks = RtspPublishTracks::new(Some(key.config().clone().into()), None);
    for (capacity, explicit, send_frame) in [
        (114, true, false), // Even the SPS and one NAL header cannot fit.
        (170, true, true),  // The last slice and suffix need 171 bytes.
        (170, false, true),
        (171, true, false), // No first AU, even though the config fits.
    ] {
        let tap = MemoryTap::new();
        let client = RtspClient::new(RtspClientConfig {
            engine: RtspClientEngineConfig {
                vvc_send_mode: VvcSendMode::slice_first(capacity).unwrap(),
                ..Default::default()
            },
            ..Default::default()
        })
        .with_tap(tap.clone());
        let (tx, mut rx) = mpsc::channel(1);
        if send_frame {
            tx.send(picture(key, 0)).await.unwrap();
        }
        drop(tx);
        let error = if explicit {
            client
                .push_with_tracks(url, tracks.clone(), &mut rx, None)
                .await
        } else {
            client.push(url, &mut rx, None).await
        }
        .unwrap_err();
        let cause = find_source::<RtpError>(&error);
        if capacity < 171 {
            let required = if send_frame { 171 } else { 115 };
            assert!(
                matches!(cause, Some(RtpError::VvcDepackBufferTooSmall { required: need, declared })
                    if *need == required && *declared == capacity as usize),
                "{error:?}"
            );
        } else {
            assert!(
                matches!(cause, Some(RtpError::VvcConfiguration(_))),
                "{error:?}"
            );
        }
        assert!(tap.snapshot().is_empty());
    }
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
