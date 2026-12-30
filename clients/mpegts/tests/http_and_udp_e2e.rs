//! End-to-end integration tests for `HttpTsClient` (chunked HTTP/1.1 + WireTap)
//! and `UdpTsClient` (raw UDP TS and RFC 2250 `MP2T` RTP `PT=33`).

#[path = "../../../analyzer/inputs/tests/mpegts/vvc_fixture.rs"]
mod vvc_fixture;

use std::time::Duration;

use bytes::BytesMut;
use client_utils::{
    http::native::NativeHttp1Backend,
    sink::{SessionOptions, frame_channel},
    tap::{
        MemoryTap, NoopTap, TapEvent, TapFrameSource, TapQosEvent, TapTransportKind, TapUnitId,
        TapVideoSource,
    },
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
use mpegts_client::{
    HttpTsClient, HttpTsClientConfig, MpegTsTapDemuxEngine, UdpTsClient, UdpTsClientConfig,
    UdpTsMode,
};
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

fn video_lineage(tap: &MemoryTap) -> Vec<(Vec<TapUnitId>, Box<TapVideoSource>)> {
    tap.snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                source: Some(TapFrameSource::MpegTsVideo(source)),
                ..
            }) => Some((units.into_vec(), source)),
            _ => None,
        })
        .collect()
}

#[test]
fn independent_demuxers_share_the_recorders_ids() {
    let wire = mux_stream();
    let mut tap = MemoryTap::new();
    let mut out = Vec::new();
    let now = std::time::Instant::now();
    for _ in 0..2 {
        let mut engine = MpegTsTapDemuxEngine::new(Default::default());
        engine.push_bytes(&wire, now, &mut tap, &mut out).unwrap();
        engine.finish_eof(now, &mut tap, &mut out).unwrap();
    }
    assert!(!out.is_empty());
    assert!(out.iter().enumerate().all(|(i, f)| f.frame_seq == i as u64));
    let units = tap
        .snapshot()
        .into_iter()
        .filter_map(|(_, e)| match e {
            TapEvent::TransportUnit { id, .. } => Some(id.0),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(units.len(), wire.len() / TS_PACKET_LEN * 2);
    assert!(units.iter().copied().eq(0..units.len() as u64));
}

#[test]
fn standalone_parameter_pes_survive_config_and_are_consumed_once() {
    use mpegts_formats::stream_type;
    check_standalone(stream_type::AVC, &[SPS], PPS, IDR, NON_IDR);
    let hevc = wire_codec::nalu::split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../analyzer/decode/tests/translation.h265"
    )));
    let [vps, sps, pps, idr, ..] = hevc.as_slice() else {
        unreachable!()
    };
    check_standalone(stream_type::HEVC, &[vps, sps], pps, idr, idr);
}

fn check_standalone(kind: u8, initial: &[&[u8]], pps_nal: &[u8], first: &[u8], next: &[u8]) {
    use vvc_fixture::{BASE, transport};
    let annex_b = |nals: &[&[u8]]| {
        let mut buf = BytesMut::new();
        let mut writer = wire_codec::ByteWriter::new(&mut buf);
        for nal in nals {
            wire_codec::nalu::write_annexb_start_code(&mut writer, true);
            writer.write_slice(nal);
        }
        buf
    };
    let wire = transport(
        kind,
        &[
            (&annex_b(initial), Some(BASE), None),
            (&annex_b(&[pps_nal]), None, None),
            (&annex_b(&[first]), Some(BASE), None),
            (&annex_b(&[next]), Some(BASE + 3600), None),
        ],
    );
    let mut engine = MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut frames = Vec::new();
    let now = std::time::Instant::now();
    for (index, packet) in wire.chunks(TS_PACKET_LEN).enumerate() {
        engine
            .push_bytes(packet, now, &mut tap, &mut frames)
            .unwrap();
        if index == 5 {
            // A clock reset after config publication discards staging, while
            // both the table and its earlier packet mappings survive.
            engine.reset_timeline();
        }
    }
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let mut plain = MpegTsTapDemuxEngine::new(Default::default());
    let mut expected = Vec::new();
    plain
        .push_bytes(&wire, now, &mut NoopTap, &mut expected)
        .unwrap();
    plain.finish_eof(now, &mut NoopTap, &mut expected).unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames.len(), expected.len());
    for (got, want) in frames.iter().zip(&expected) {
        assert_eq!(got.frame_seq, want.frame_seq);
        assert_eq!(
            got.frame.payload_bytes_len(),
            want.frame.payload_bytes_len()
        );
        assert_eq!(
            got.frame.is_sequence_header(),
            want.frame.is_sequence_header()
        );
    }

    let lineage = video_lineage(&tap);
    let [(_, config), (units, idr), (_, next)] = lineage.as_slice() else {
        panic!("{lineage:?}")
    };
    assert!(config.pending.is_empty() && config.sample.is_none());
    assert_eq!(config.packet_seq, 5);
    assert_eq!(config.table_unit, Some(TapUnitId(2)));
    assert_eq!(idr.table_unit, config.table_unit);
    assert_eq!(idr.first_packet, 2);
    assert_eq!(idr.packet_seq, 6);
    assert_eq!(idr.missing_packets + idr.omitted, 0);
    assert_eq!(units, &[TapUnitId(6)]);
    let [sps, pps] = idr.pending.as_slice() else {
        panic!("{idr:?}")
    };
    // The first PES header straddles packets 2 and 4, with a null PID in between.
    assert_eq!(sps.packets, [(2, TapUnitId(2)), (4, TapUnitId(4))]);
    assert_eq!(pps.packets, [(5, TapUnitId(5))]);
    assert!(!sps.configuration && pps.configuration);
    assert_eq!(pps.previous_update, Some(sps.packet_seq));
    for (pes, nals) in [(sps, initial), (pps, &[pps_nal][..])] {
        let payload = pes
            .payload_slices
            .iter()
            .flat_map(|slice| {
                let start = slice.packet_seq as usize * TS_PACKET_LEN;
                &wire[start..][slice.byte_range.clone()]
            })
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(pes.changes.len(), nals.len());
        for (change, &nal) in pes.changes.iter().zip(nals) {
            assert_eq!(&payload[change.range.clone()], nal);
        }
    }
    for frame in [idr, next] {
        let sample = frame.sample.as_ref().unwrap();
        assert_eq!(sample.previous_update, Some(pps.packet_seq));
        assert!(sample.changes.is_empty());
        assert!(sample.packets.is_empty() && sample.payload_slices.is_empty());
    }
    assert!(next.pending.is_empty());
}

#[test]
fn delivery_recovers_standalone_and_in_band_decisions_from_skipped_pictures_once() {
    use client_utils::tap::inherit_skipped_video_pes;
    use vvc_fixture::{BASE, transport};

    let annex_b = |nal: &[u8]| [&[0, 0, 0, 1][..], nal].concat();
    let sps = annex_b(SPS);
    let pps = annex_b(PPS);
    let idr = annex_b(IDR);
    let delta = annex_b(NON_IDR);
    let mut with_pps = [pps.as_slice(), &delta].concat();
    with_pps.extend([0x55; TS_PACKET_LEN * 10]);
    let raw = transport(
        mpegts_formats::stream_type::AVC,
        &[
            (&sps, None, None),
            (&with_pps, Some(BASE), None),
            (&delta, Some(BASE + 3600), None),
            (&idr, Some(BASE + 7200), None),
            (&idr, Some(BASE + 10800), None),
        ],
    );
    let now = std::time::Instant::now();
    let mut engine = MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut frames = Vec::new();
    engine.push_bytes(&raw, now, &mut tap, &mut frames).unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let mut pictures = tap
        .snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq,
                source: Some(TapFrameSource::MpegTsVideo(source)),
                ..
            }) if source.sample.is_some() => Some((frame_seq, source)),
            _ => None,
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(pictures.len(), 4);
    let (_, mut next) = pictures.pop_last().unwrap();
    let (_, mut delivered) = pictures.pop_last().unwrap();
    // An unretained prefix of a suppressed picture breaks attribution, even
    // when the preceding standalone SPS was itself fully observed.
    let mut missing = delivered.clone();
    let mut skipped = pictures.clone();
    skipped
        .first_entry()
        .unwrap()
        .get_mut()
        .sample
        .as_mut()
        .unwrap()
        .packets
        .clear();
    assert_eq!(
        inherit_skipped_video_pes(&mut missing, |seq| skipped.remove(&seq)),
        0
    );
    assert_eq!(missing.omitted, 2);
    let mut foreign = delivered.clone();
    foreign.table_unit = Some(TapUnitId(u64::MAX));
    assert_eq!(
        inherit_skipped_video_pes(&mut foreign, |seq| pictures.get(&seq).cloned()),
        0
    );
    assert_eq!(
        inherit_skipped_video_pes(&mut delivered, |seq| pictures.remove(&seq)),
        2
    );
    assert!(pictures.is_empty());
    let [a, b] = delivered.pending.as_slice() else {
        panic!("{delivered:?}")
    };
    assert_eq!(a.packet_seq, 2);
    assert_eq!(b.previous_update, Some(a.packet_seq));
    assert_eq!(b.packets.len(), 1, "do not copy the picture packet map");
    assert_eq!(
        delivered.sample.as_ref().unwrap().previous_update,
        Some(b.packet_seq)
    );
    for (pes, expected) in [(a, SPS), (b, PPS)] {
        let change = &pes.changes[0];
        let slices =
            mpegts_adapter::sub_slices_in_payload(&pes.payload_slices, change.range.clone());
        let [fragment] = slices.as_slice() else {
            panic!()
        };
        let at = fragment.packet_seq as usize * TS_PACKET_LEN;
        assert_eq!(&raw[at..][fragment.byte_range.clone()], expected);
    }
    assert_eq!(
        inherit_skipped_video_pes(&mut delivered, |_| panic!("retried")),
        0
    );
    assert_eq!(
        inherit_skipped_video_pes(&mut next, |seq| pictures.remove(&seq)),
        0
    );
    assert!(next.pending.is_empty());
}

#[test]
fn standalone_pes_keep_their_own_segment_epoch_across_transport_resets() {
    use client_utils::tap::TapMpegTsPackets;
    use mpegts_adapter::{DemuxTraceEvent, MpegTsStreamDemuxEngine};
    use vvc_fixture::{BASE, transport};

    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    demux.set_parameter_tracing(true);
    let mut tap = TapMpegTsPackets::default();
    let mut frames = Vec::new();
    for (epoch, nal, pts) in [(21, SPS, None), (22, PPS, None), (23, IDR, Some(BASE))] {
        let packet = [&[0, 0, 0, 1][..], nal].concat();
        let bytes = transport(mpegts_formats::stream_type::AVC, &[(&packet, pts, None)]);
        demux.reset_timeline();
        tap.discard_in_flight();
        tap.discontinuity_sequence = Some(epoch);
        let mut emit = |event: DemuxTraceEvent<'_>| match event {
            DemuxTraceEvent::Packet(dp) => tap.insert(dp.packet_seq, TapUnitId(dp.packet_seq)),
            DemuxTraceEvent::VideoPes(pes) => tap.video_pes(pes),
            DemuxTraceEvent::Frame(mut df) => {
                frames.push(tap.lineage(frames.len() as u64, &mut df))
            }
            _ => {}
        };
        demux.push_bytes_traced(&bytes, &mut emit).unwrap();
        demux.finish_segment_traced(emit).unwrap();
    }
    let TapQosEvent::FrameLineage {
        source: Some(TapFrameSource::MpegTsVideo(source)),
        ..
    } = frames.pop().unwrap()
    else {
        panic!()
    };
    assert_eq!(source.discontinuity_sequence, Some(23));
    assert_eq!(
        source
            .pending
            .iter()
            .chain(&source.sample)
            .map(|p| p.discontinuity_sequence)
            .collect::<Vec<_>>(),
        [Some(21), Some(22), Some(23)]
    );
}

#[test]
fn video_loss_is_attached_to_the_next_observation_on_its_table_only() {
    use vvc_fixture::{BASE, second_pes, transport};

    let idr = [&[0, 0, 0, 1][..], IDR].concat();
    let mut spanning = vec![0; 3 * TS_PACKET_LEN];
    spanning.extend_from_slice(&idr);
    let aud = [0, 0, 0, 1, 0x09, 0x10];
    let raw = transport(
        mpegts_formats::stream_type::AVC,
        &[
            (&idr, Some(BASE), None),
            (&spanning, Some(BASE + 3600), None),
            (&aud, None, None),
            (&idr, Some(BASE + 7200), None),
            (&idr, Some(BASE + 10800), None),
        ],
    );
    let offset = second_pes(&raw) + TS_PACKET_LEN;
    for tei in [false, true] {
        let mut broken = raw.clone();
        if tei {
            let bytes = &mut broken[offset..offset + TS_PACKET_LEN];
            let mut packet = mpegts_formats::TsPacket::decode_exact(&bytes[..]).unwrap();
            packet.transport_error_indicator = true;
            bytes.copy_from_slice(&packet.encode_to_bytes().unwrap());
        } else {
            broken.drain(offset..offset + TS_PACKET_LEN);
        }
        let now = std::time::Instant::now();
        let mut engine = MpegTsTapDemuxEngine::new(Default::default());
        let mut tap = MemoryTap::new();
        let mut frames = Vec::new();
        engine
            .push_bytes(&broken, now, &mut tap, &mut frames)
            .unwrap();
        engine.finish_eof(now, &mut tap, &mut frames).unwrap();
        let events = video_lineage(&tap);
        assert_eq!(events.len(), 3);
        assert!(
            events
                .iter()
                .all(|(_, source)| source.table_unit == events[0].1.table_unit)
        );
        assert_eq!(
            events
                .iter()
                .map(|(_, source)| source.sample.as_ref().unwrap().after_discontinuity)
                .collect::<Vec<_>>(),
            [false, true, false]
        );
    }
}

#[test]
fn video_lineage_reports_a_missing_packet_and_bounds_pending_decisions() {
    use vvc_fixture::{BASE, transport};
    let idr = [&[0, 0, 0, 1][..], IDR].concat();
    let wire = transport(
        mpegts_formats::stream_type::AVC,
        &[(&idr, Some(BASE), None)],
    );
    // Start tapping mid-PES. A missing header must not shift the payload mapping.
    let (head, rest) = wire.split_at(4 * TS_PACKET_LEN);
    let mut engine = MpegTsTapDemuxEngine::new(Default::default());
    let now = std::time::Instant::now();
    let mut frames = Vec::new();
    let mut tap = MemoryTap::new();
    engine
        .push_bytes(head, now, &mut NoopTap, &mut frames)
        .unwrap();
    engine.push_bytes(rest, now, &mut tap, &mut frames).unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let lineage = video_lineage(&tap);
    let [(units, sample)] = lineage.as_slice() else {
        panic!("{lineage:?}")
    };
    assert_eq!(sample.missing_packets, 1);
    assert_eq!(sample.table_unit, None);
    assert_eq!(units.len(), 1);

    // Eight PES exceed the pending budget, each also exceeding the per-PES
    // limit by one decision. The following small PES starts a fresh suffix.
    let invalid = [0, 0, 0, 1, 0x67, 0xff].repeat(4097);
    let sps = [&[0, 0, 0, 1][..], SPS].concat();
    let mut parts = vec![(invalid.as_slice(), None, None); 8];
    parts.extend([(&sps[..], None, None), (&idr[..], Some(BASE), None)]);
    let wire = transport(mpegts_formats::stream_type::AVC, &parts);
    let mut engine = MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    frames.clear();
    engine
        .push_bytes(&wire, now, &mut tap, &mut frames)
        .unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let lineage = video_lineage(&tap);
    let [(_, sample)] = lineage.as_slice() else {
        panic!("{lineage:?}")
    };
    assert_eq!(sample.omitted, 8 * 4097);
    assert_eq!(sample.pending.len(), 1);
    assert_eq!(sample.pending[0].changes.len(), 1);

    let mut tail = [0, 0, 0, 1, 0x67, 0xff].repeat(4096);
    tail.extend(&idr);
    tail.extend(&sps);
    let wire = transport(
        mpegts_formats::stream_type::AVC,
        &[(&tail, Some(BASE), None)],
    );
    let mut engine = MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    engine
        .push_bytes(&wire, now, &mut tap, &mut frames)
        .unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let lineage = video_lineage(&tap);
    let pes = lineage.last().unwrap().1.sample.as_ref().unwrap();
    assert_eq!(pes.omitted.count(), 1);
    assert_eq!(
        pes.omitted.first_ordinal(),
        Some(4097),
        "the IDR precedes the gap"
    );
}

#[tokio::test]
async fn live_vvc_delivery_gates_only_the_disrupted_video_pid() {
    use client_utils::{sink::DeliveryDriver, tap::TapSequencer};
    use mpegts_client::DatagramTsDelivery;
    use vvc_fixture::*;

    for (stream, video_loss, audio_loss) in [
        (unrelated_audio_gap(), false, true),
        (unrelated_pmt_gap(), false, false),
        (recovered(), true, false),
    ] {
        let mut input = DatagramTsDelivery::new(Default::default());
        let (sink, rx) = frame_channel(16);
        let mut driver =
            DeliveryDriver::new(sink, SessionOptions::default().delivery, false).unwrap();
        let mut seq = TapSequencer::new();
        let mut tap = MemoryTap::new();
        let (packets, tail) = stream.as_chunks::<TS_PACKET_LEN>();
        assert!(tail.is_empty());
        for packet in packets {
            input.push(Bytes::copy_from_slice(packet));
        }
        input
            .finish(&mut driver, &mut seq, &mut tap, true)
            .await
            .unwrap();
        driver.drain(false).await.unwrap();
        drop(driver);
        let frames: Vec<_> = rx.collect().await;
        assert_eq!(input.demux().cc_discontinuities(), 1);
        let video: Vec<_> = frames
            .iter()
            .filter(|item| matches!(item.frame, MediaFrame::Video { .. }))
            .map(|item| item.frame.is_video_key_frame())
            .collect();
        assert_eq!(video, [true, false, false]);
        let audio: Vec<_> = frames
            .iter()
            .filter(|item| matches!(item.frame, MediaFrame::Audio { .. }))
            .map(|item| item.frame_seq)
            .collect();
        assert_eq!(audio.len(), if audio_loss { 2 } else { 0 });
        let mut boundaries = Vec::new();
        let mut missing = Vec::new();
        for (_, event) in tap.snapshot() {
            if let TapEvent::Qos(TapQosEvent::FrameLineage {
                source,
                frame_seq,
                missing_fragments,
                ..
            }) = event
            {
                if let Some(TapFrameSource::MpegTsVvc(au)) = source {
                    boundaries.push(au.after_discontinuity);
                }
                if missing_fragments > 0 {
                    missing.push(frame_seq);
                }
            }
        }
        assert_eq!(boundaries, [video_loss, false, false]);
        assert_eq!(missing.as_slice(), audio.last().copied().as_slice());
    }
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
    assert!(video_lineage(&tap).iter().any(|(_, source)| {
        source
            .sample
            .as_ref()
            .is_some_and(|pes| pes.configuration && pes.changes.len() >= 2)
    }));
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
    assert!(matches!(
        err_or_ok,
        Err(mpegts_client::MpegTsClientError::ReadIdleTimeout(_))
    ));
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
    let result = UdpTsClient::new(UdpTsClientConfig {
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
    assert!(matches!(
        result,
        Err(mpegts_client::MpegTsClientError::ReadIdleTimeout(_))
    ));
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
    assert!(video_lineage(&tap).iter().any(|(_, source)| {
        source
            .sample
            .as_ref()
            .is_some_and(|pes| pes.configuration && pes.changes.len() >= 2)
    }));
}

#[tokio::test]
async fn p1_2_p1_4_p2_4_rtp_lineage_timeout_strict_http_eof_and_config_validation() {
    // 1. Invalid UDP config rejected before binding.
    let (mut sink, _rx) = frame_channel(8);
    let cfg_err = UdpTsClient::new(UdpTsClientConfig {
        payload_type: 128,
        ..Default::default()
    })
    .pull(&Url::parse("rtp://127.0.0.1:0").unwrap(), &mut sink, None)
    .await;
    assert!(cfg_err.is_err());

    // 2. HttpTsClient in Ordered mode rejects truncated trailing bytes.
    let mut trunc = mux_stream();
    trunc.truncate(trunc.len() - 13);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = [0u8; 512];
        let _ = sock.read(&mut req).await.unwrap();
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\n\r\n",
            trunc.len()
        );
        sock.write_all(hdr.as_bytes()).await.unwrap();
        sock.write_all(&trunc).await.unwrap();
    });
    let (mut sink, _rx) = frame_channel(16);
    let eof_err = HttpTsClient::<NativeHttp1Backend>::new(HttpTsClientConfig {
        session: SessionOptions::ordered(),
        read_idle_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .pull(
        &Url::parse(&format!("http://{addr}/trunc.ts")).unwrap(),
        &mut sink,
        None,
    )
    .await;
    assert!(eof_err.is_err());

    // 3. UdpTsClient RTP mode emits MpegTsPacket + FrameLineage, reports true TS packet count,
    //    and fires rtp_bridge.next_timeout() when a packet is lost while ignoring RTCP & foreign SSRC.
    let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let rtp_addr = probe.local_addr().unwrap();
    drop(probe);
    let mut bridge =
        RtpMp2tMuxBridge::try_new(MpegTsMuxConfig::default(), MP2T_STATIC_PT, 0xAAAA, 1, 1)
            .unwrap();
    let mut pkts = Vec::new();
    for frame in sample_frames() {
        bridge.push_frame(&frame, &mut pkts).unwrap();
    }
    bridge.flush(0, &mut pkts).unwrap();
    assert!(pkts.len() >= 4);
    let total_ts_packets: usize = pkts.iter().map(|p| p.payload.len() / TS_PACKET_LEN).sum();
    // Drop packet 2 so the reorder buffer waits on gap_wait timeout and still delivers the rest.
    let wire_pkts: Vec<Vec<u8>> = pkts
        .into_iter()
        .enumerate()
        .filter_map(|(i, p)| (i != 2).then(|| p.encode_to_bytes().unwrap().to_vec()))
        .collect();
    let mut foreign = wire_pkts[0].clone();
    foreign[8..12].copy_from_slice(&0xBBBB_CCCCu32.to_be_bytes());
    let sender = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // Send RTCP packet (PT=200) and foreign SSRC — both must be ignored.
        let rtcp = [0x80u8, 200, 0x00, 0x01, 0, 0, 0, 0];
        sock.send_to(&rtcp, rtp_addr).await.unwrap();
        for (i, pkt) in wire_pkts.iter().enumerate() {
            sock.send_to(pkt, rtp_addr).await.unwrap();
            if i == 0 {
                sock.send_to(&foreign, rtp_addr).await.unwrap();
            }
        }
    });
    let tap = MemoryTap::default();
    let (mut sink, _rx) = frame_channel(64);
    let report = UdpTsClient::new(UdpTsClientConfig {
        session: SessionOptions::default(),
        mode: UdpTsMode::RtpMp2t,
        read_idle_timeout: Duration::from_millis(250),
        rtp_gap_wait: Duration::from_millis(30),
        ..Default::default()
    })
    .with_tap(tap.clone())
    .pull(
        &Url::parse(&format!("rtp://{rtp_addr}")).unwrap(),
        &mut sink,
        None,
    )
    .await;
    sender.await.unwrap();
    // Idle timeout returns Err after all packets arrived; verify tap saw MpegTsPacket & FrameLineage.
    assert!(report.is_err());
    let events = tap.snapshot();
    let ts_units = events
        .iter()
        .filter(|(_, e)| {
            matches!(
                e,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::MpegTsPacket { .. },
                    ..
                }
            )
        })
        .count();
    let lineages = events
        .iter()
        .filter(|(_, e)| {
            matches!(
                e,
                TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) if !units.is_empty()
            )
        })
        .count();
    assert_eq!(ts_units, total_ts_packets - 1);
    assert!(lineages >= 1);
}

#[tokio::test]
async fn http_ts_invalid_config_rejects_before_sending_request() {
    use mpegts_client::MpegTsClientError;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = accepts.clone();
    let server = tokio::spawn(async move {
        while let Ok((_sock, _)) = listener.accept().await {
            accepts_bg.fetch_add(1, Ordering::SeqCst);
        }
    });

    let url = Url::parse(&format!("http://{addr}/live.ts")).unwrap();
    let mut bad_configs = vec![
        HttpTsClientConfig {
            read_idle_timeout: Duration::ZERO,
            ..Default::default()
        },
        {
            let mut c = HttpTsClientConfig::default();
            c.demux.program_number = Some(0);
            c
        },
        {
            let mut c = HttpTsClientConfig::default();
            c.demux.max_pes_bytes = 0;
            c
        },
        {
            let mut c = HttpTsClientConfig::default();
            c.demux.max_pes_packets = 0;
            c
        },
        {
            let mut c = HttpTsClientConfig::default();
            c.demux.max_psi_section_bytes = 0;
            c
        },
        {
            let mut c = HttpTsClientConfig::default();
            c.demux.max_total_buffered_bytes = 0;
            c
        },
    ];
    for cfg in bad_configs.drain(..) {
        let (mut sink, _rx) = frame_channel(8);
        let err = HttpTsClient::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap_err();
        assert!(matches!(err, MpegTsClientError::InvalidConfig(_)));
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "invalid HttpTsClient config must reject before opening any HTTP connection"
    );
    server.abort();
}

#[tokio::test]
async fn queued_loss_discards_only_the_unbounded_tail_then_recovers_at_a_pes_start() {
    use client_utils::{sink::DeliveryDriver, tap::TapSequencer};
    use mpegts_client::{DatagramTsDelivery, MpegTsClientError};
    use mpegts_formats::TsPacket;

    let mut stream = mux_stream();
    let last = stream
        .windows(4)
        .rposition(|w| w == [0, 0, 1, 0xe0])
        .unwrap();
    stream[last + 4..last + 6].fill(0);
    let start = last / TS_PACKET_LEN * TS_PACKET_LEN;
    let resume = Bytes::copy_from_slice(&stream[start..]);
    let mut continuation = TsPacket::decode_exact(resume.slice(..TS_PACKET_LEN)).unwrap();
    continuation.payload_unit_start_indicator = false;
    // Model a continuation preceding the next complete PES without relying
    // on a second continuity-counter jump to tell the demuxer about the loss.
    continuation.continuity_counter = stream[..start]
        .rchunks_exact(TS_PACKET_LEN)
        .map(|raw| TsPacket::decode_exact(Bytes::copy_from_slice(raw)).unwrap())
        .find(|p| p.pid == continuation.pid && !p.payload.is_empty())
        .unwrap()
        .continuity_counter;
    let mut tail = BytesMut::new();
    continuation
        .encode(&mut wire_codec::ByteWriter::new(&mut tail))
        .unwrap();
    for recover in [false, true] {
        let mut input = DatagramTsDelivery::new(Default::default());
        let (sink, rx) = frame_channel(32);
        let mut driver =
            DeliveryDriver::new(sink, SessionOptions::ordered().delivery, false).unwrap();
        let mut seq = TapSequencer::new();
        let mut tap = MemoryTap::new();
        // One transport poll can release the whole prefix, skip and suffix
        // before the demuxer is allowed to decode any of them.
        input.push(Bytes::copy_from_slice(&stream));
        input.notify_discontinuity();
        input.push(Bytes::copy_from_slice(&tail));
        if recover {
            input.push(resume.clone());
        }
        let result = input.finish(&mut driver, &mut seq, &mut tap, true).await;
        if recover {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(MpegTsClientError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof)
            );
        }
        driver.drain(false).await.unwrap();
        drop(driver);
        let frames: Vec<_> = rx.collect().await;
        assert_eq!(
            frames
                .iter()
                .filter(|entry| matches!(entry.frame, MediaFrame::Video { .. }))
                .count(),
            if recover { 3 } else { 2 }
        );
    }
}

#[tokio::test]
async fn datagram_shutdown_flushes_only_a_clean_lengthless_pes_and_preserves_order() {
    use client_utils::{sink::DeliveryDriver, tap::TapSequencer};
    use mpegts_client::DatagramTsDelivery;

    let mut stream = mux_stream();
    // Independent fixture boundary: the final video PES has no declared end.
    let last = stream
        .windows(4)
        .rposition(|w| w == [0, 0, 1, 0xe0])
        .unwrap();
    stream[last + 4..last + 6].fill(0);
    for eof in [false, true] {
        let mut input = DatagramTsDelivery::new(Default::default());
        let mut seq = TapSequencer::new();
        let mut tap = MemoryTap::new();
        let (sink, rx) = frame_channel(32);
        let mut driver =
            DeliveryDriver::new(sink, SessionOptions::ordered().delivery, false).unwrap();
        let mut packets = stream.chunks(TS_PACKET_LEN);
        input.push(Bytes::copy_from_slice(packets.next().unwrap()));
        input.pump(&mut driver, &mut seq, &mut tap).await.unwrap();
        for remaining in packets {
            input.push(Bytes::copy_from_slice(remaining));
        }
        input
            .finish(&mut driver, &mut seq, &mut tap, eof)
            .await
            .unwrap();
        driver.drain(false).await.unwrap();
        let delivered = driver.delivered();
        drop(driver);
        let frames: Vec<_> = rx.collect().await;
        assert_eq!(frames.len() as u64, delivered);
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[0].frame_seq < pair[1].frame_seq)
        );
        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(frame.frame, MediaFrame::Video { .. }))
                .count(),
            if eof { 3 } else { 2 }
        );
        assert_eq!(input.demux().frames_emitted(), delivered);
    }
}
