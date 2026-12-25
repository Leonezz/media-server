//! Integration tests for live HTTP-TS capture (`strip_transport` on/off),
//! live `.ts` HLS capture, and local `.m3u8` + `.ts` recordings.

use std::time::Duration;

use analyzer_inputs::{EntityAnchor, FrameKind, formats, protocols, targets};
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
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use mpegts_formats::TS_PACKET_LEN;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::WireDecode;

use crate::{CaptureOptions, LiveCaptureHandle, open_recording};

const SPS: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const AAC_RDB: &[u8] = &[0x21, 0x1A, 0x45, 0x67, 0x89, 0xAB];

fn mux_segment_with(mux: &mut MpegTsMuxer, start_ns: u64) -> Vec<u8> {
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps_nal).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap(),
    ))
    .unwrap();
    let asc = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
    let audio_fmt = AudioFormat::try_from(&asc).unwrap();

    let mut out = BytesMut::new();
    mux.push_frame(
        &MediaFrame::VideoConfig {
            timestamp_nano: start_ns,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::AudioConfig {
            timestamp_nano: start_ns,
            audio_format: audio_fmt,
            config: Box::new(AudioConfig::AAC(Box::new(asc))),
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(start_ns + 40_000_000, start_ns),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap()],
            },
        },
        &mut out,
    )
    .unwrap();
    mux.push_frame(
        &MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                audio_fmt.sample_rate,
                audio_fmt.sample_format,
                audio_fmt.channels,
                start_ns,
            ),
            payload: Bytes::from_static(AAC_RDB),
        },
        &mut out,
    )
    .unwrap();
    out.to_vec()
}

fn mux_segment(start_ns: u64) -> Vec<u8> {
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    mux_segment_with(&mut mux, start_ns)
}

fn spawn_http_server(routes: Vec<(String, &'static str, Vec<u8>, bool)>) -> String {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_listener.local_addr().unwrap();
    std_listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let listener = TcpListener::from_std(std_listener).unwrap();
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let path = std::str::from_utf8(&buf[..n])
                    .unwrap_or("")
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if let Some((_, ct, body, chunked)) = routes.iter().find(|(p, ..)| p == path) {
                    if *chunked {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        for part in body.chunks(131) {
                            let _ = sock
                                .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                                .await;
                            let _ = sock.write_all(part).await;
                            let _ = sock.write_all(b"\r\n").await;
                        }
                        let _ = sock.write_all(b"0\r\n\r\n").await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                } else {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
            }
        });
    });
    format!("http://{addr}")
}

fn wait_until_terminal(handle: &LiveCaptureHandle) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !handle.status().is_terminal() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.stop_and_wait(Duration::from_secs(3)).unwrap();
}

#[test]
fn http_ts_live_capture_maps_wire_and_strips_transport() {
    let ts_bytes = mux_segment(0);
    let base = spawn_http_server(vec![(
        "/live.ts".to_owned(),
        "video/mp2t",
        ts_bytes.clone(),
        true,
    )]);

    // Full capture with HTTP chunk -> TS packet wire mapping.
    let handle = LiveCaptureHandle::start_with_options(
        format!("{base}/live.ts"),
        CaptureOptions {
            protocol: Some(protocols::HTTP_TS),
            strip_transport: false,
            ..Default::default()
        },
    )
    .unwrap();
    wait_until_terminal(&handle);
    let session = handle.snapshot().unwrap();
    assert_eq!(session.format, formats::MPEG_TS);
    assert!(session.supports_wire_mapping());
    assert_eq!(session.packets.len(), ts_bytes.len() / TS_PACKET_LEN);
    assert!(
        session
            .signaling
            .iter()
            .any(|s| s.inspect_target == targets::MPEGTS_PAT)
    );
    assert!(
        session
            .signaling
            .iter()
            .any(|s| s.inspect_target == targets::MPEGTS_PMT)
    );
    assert!(
        session
            .transport
            .iter()
            .any(|t| t.inspect_target == analyzer_inputs::targets::HTTP_CHUNK)
    );
    let mapped = session.transport.iter().find_map(|t| {
        let w = t.wire.as_ref()?;
        (w.media.is_some()).then(|| session.transport_packet_at(t.id, w.media.as_ref()?.wire_start))
    });
    assert!(
        mapped.flatten().is_some(),
        "chunk media byte must resolve to a TS PacketRecord"
    );
    let key = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .expect("video keyframe");
    assert!(!key.packet_ids.is_empty());
    assert!(
        !session
            .resolve_lineage(EntityAnchor::Frame(key.id))
            .slots
            .is_empty()
    );

    // Stripped capture drops HTTP transport events while keeping TS packets and frames.
    let stripped = LiveCaptureHandle::start_with_options(
        format!("{base}/live.ts"),
        CaptureOptions {
            protocol: Some(protocols::HTTP_TS),
            strip_transport: true,
            ..Default::default()
        },
    )
    .unwrap();
    wait_until_terminal(&stripped);
    let s_session = stripped.snapshot().unwrap();
    assert_eq!(s_session.format, formats::MPEG_TS);
    assert!(s_session.transport.is_empty());
    assert_eq!(s_session.packets.len(), ts_bytes.len() / TS_PACKET_LEN);
    assert!(
        s_session
            .frames
            .iter()
            .any(|f| f.kind == FrameKind::VideoKey)
    );
}

#[test]
fn live_ts_hls_capture_and_local_m3u8_ts_recording() {
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let seg0 = mux_segment_with(&mut mux, 0);
    let seg1 = mux_segment_with(&mut mux, 1_000_000_000);
    let seg2 = mux_segment_with(&mut mux, 2_000_000_000);
    let total_ts_packets = (seg0.len() + seg1.len() + seg2.len()) / TS_PACKET_LEN;
    let m3u8 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\nseg0.ts\n#EXTINF:1.0,\nseg1.ts\n#EXTINF:1.0,\nseg2.ts\n#EXT-X-ENDLIST\n";

    // 1. Live HLS capture over HTTP
    let base = spawn_http_server(vec![
        (
            "/index.m3u8".to_owned(),
            "application/vnd.apple.mpegurl",
            m3u8.as_bytes().to_vec(),
            false,
        ),
        ("/seg0.ts".to_owned(), "video/mp2t", seg0.clone(), false),
        ("/seg1.ts".to_owned(), "video/mp2t", seg1.clone(), false),
        ("/seg2.ts".to_owned(), "video/mp2t", seg2.clone(), false),
    ]);
    let handle = LiveCaptureHandle::start_with_options(
        format!("{base}/index.m3u8"),
        CaptureOptions {
            protocol: Some(protocols::HLS),
            strip_transport: false,
            ..Default::default()
        },
    )
    .unwrap();
    wait_until_terminal(&handle);
    let live = handle.snapshot().unwrap();
    assert_eq!(live.format, formats::MPEG_TS);
    assert_eq!(
        live.packets.len(),
        total_ts_packets,
        "all 3 TS-HLS segments must be indexed in live capture"
    );
    assert!(
        live.signaling
            .iter()
            .any(|s| s.inspect_target == targets::HLS_PLAYLIST)
    );
    assert!(
        live.signaling
            .iter()
            .any(|s| s.inspect_target == targets::MPEGTS_PAT)
    );
    let live_video_dts: Vec<i64> = live
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .map(|f| {
            assert!(
                !f.byte_range.is_empty() && !f.payload_range.is_empty(),
                "video frame must have valid wire byte ranges: {:?}",
                f
            );
            assert!(
                !live
                    .source
                    .slice_bytes(f.payload_range.clone())
                    .unwrap()
                    .is_empty()
            );
            f.dts_ms
        })
        .collect();
    assert!(
        live_video_dts.contains(&0)
            && live_video_dts
                .iter()
                .any(|&dts| (1000..2000).contains(&dts))
            && live_video_dts.iter().any(|&dts| dts >= 2000),
        "expected video keyframes across all 3 segments, got dts_ms={live_video_dts:?}"
    );
    let live_audio_dts: Vec<i64> = live
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .map(|f| {
            assert!(
                !f.byte_range.is_empty() && !f.payload_range.is_empty(),
                "audio frame must have valid wire byte ranges: {:?}",
                f
            );
            assert_eq!(live.sample_bytes(f, 4096).unwrap().as_ref(), AAC_RDB);
            f.dts_ms
        })
        .collect();
    assert!(
        live_audio_dts.contains(&0)
            && live_audio_dts
                .iter()
                .any(|&dts| (1000..2000).contains(&dts))
            && live_audio_dts.iter().any(|&dts| dts >= 2000),
        "expected audio frames across all 3 segments, got dts_ms={live_audio_dts:?}"
    );

    // 2. Local .m3u8 + .ts directory recording
    let dir = tempfile::tempdir().unwrap();
    let m3u8_path = dir.path().join("index.m3u8");
    std::fs::write(&m3u8_path, m3u8).unwrap();
    std::fs::write(dir.path().join("seg0.ts"), &seg0).unwrap();
    std::fs::write(dir.path().join("seg1.ts"), &seg1).unwrap();
    std::fs::write(dir.path().join("seg2.ts"), &seg2).unwrap();
    let rec = open_recording(&m3u8_path).unwrap();
    assert_eq!(rec.format, formats::MPEG_TS);
    assert_eq!(rec.source.input_files().count(), 4);
    assert!(
        rec.signaling
            .iter()
            .any(|s| s.inspect_target == targets::HLS_PLAYLIST)
    );
    assert!(
        rec.frames
            .iter()
            .any(|f| f.kind == FrameKind::VideoKey && f.dts_ms >= 1000)
    );
    assert!(
        rec.frames
            .iter()
            .any(|f| f.kind == FrameKind::VideoKey && f.dts_ms >= 2000)
    );
    let audio = rec
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::Audio)
        .expect("audio frame");
    assert_eq!(rec.sample_bytes(audio, 4096).unwrap().as_ref(), AAC_RDB);
}

#[test]
fn live_ts_unknown_video_codec_does_not_default_to_avc() {
    let mut acc = crate::accumulator::LiveSessionAccumulator::new("live.ts", formats::MPEG_TS);
    let now = std::time::Instant::now();
    let mut tap_seq = client_utils::tap::TapSequencer::new();
    let uid = tap_seq.next_unit_id();
    let fseq = tap_seq.next_frame_seq();
    let ts_pkt = Bytes::from(vec![0x47u8; TS_PACKET_LEN]);
    acc.push_tap_event(
        now,
        client_utils::tap::TapEvent::TransportUnit {
            id: uid,
            direction: client_utils::tap::TapDir::Rx,
            kind: client_utils::tap::TapTransportKind::MpegTsPacket {
                pid: 0x0100,
                continuity_counter: 0,
                payload_unit_start: true,
                has_adaptation: false,
                has_payload: true,
                discontinuity: false,
                stream_offset: 0,
            },
            payload: ts_pkt,
        },
    );
    acc.push_tap_event(
        now,
        client_utils::tap::TapEvent::Qos(client_utils::tap::TapQosEvent::FrameLineage {
            frame_seq: fseq,
            source: None,
            units: std::iter::once(uid).collect(),
            missing_fragments: 0,
            is_keyframe: true,
        }),
    );
    acc.push_media_frame(client_utils::sink::SequencedMediaFrame {
        frame_seq: fseq,
        received_at: now,
        frame: MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x10, 0x00, 0x00]),
            },
        },
    });
    let snap = acc.snapshot().unwrap();
    let video_track = snap
        .tracks
        .iter()
        .find(|t| t.kind == analyzer_inputs::TrackKind::Video)
        .expect("video track");
    assert!(
        matches!(video_track.codec, analyzer_inputs::CodecKind::Unknown(_)),
        "expected Unknown codec for VP8 in TS accumulator, got {:?}",
        video_track.codec
    );
}

#[test]
fn p1_6_live_ts_trims_psi_stuffing_and_tracks_duplicate_aac_ranges() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo},
    };
    use media_core::MediaFrame;
    use wire_codec::WireDecode;

    // Emit 3 identical silent AAC frames packed into the same PES/packets.
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut out = tokio_util::bytes::BytesMut::new();
    let asc = AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap();
    let fmt = AudioFormat::try_from(&asc).unwrap();
    mux.push_frame(
        &MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: fmt,
            config: Box::new(AudioConfig::AAC(Box::new(asc))),
        },
        &mut out,
    )
    .unwrap();
    let silence = tokio_util::bytes::Bytes::from_static(&[0x21, 0x1A, 0x00, 0x00, 0x00, 0x00]);
    for i in 0..3u64 {
        mux.push_frame(
            &MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    fmt.sample_rate,
                    fmt.sample_format,
                    fmt.channels,
                    i * 21_333_333,
                ),
                payload: silence.clone(),
            },
            &mut out,
        )
        .unwrap();
    }
    let ts_bytes = out.to_vec();
    let base = spawn_http_server(vec![("/dup.ts".to_owned(), "video/mp2t", ts_bytes, false)]);
    let handle = LiveCaptureHandle::start_with_options(
        format!("{base}/dup.ts"),
        CaptureOptions {
            protocol: Some(protocols::HTTP_TS),
            strip_transport: false,
            ..Default::default()
        },
    )
    .unwrap();
    wait_until_terminal(&handle);
    let session = handle.snapshot().unwrap();

    // Live PAT byte_range must NOT include trailing 0xFF stuffing.
    let pat_sig = session
        .signaling
        .iter()
        .find(|s| s.inspect_target == targets::MPEGTS_PAT)
        .expect("PAT signaling");
    assert!(
        pat_sig.byte_range.len() < 32,
        "PAT range leaked stuffing: {:?}",
        pat_sig.byte_range
    );
    let pat_bytes = session
        .source
        .slice_bytes(pat_sig.byte_range.clone())
        .unwrap();
    assert!(mpegts_formats::PatSection::decode_exact(pat_bytes).is_ok());

    // Duplicate AAC frames must advance progressively (distinct byte ranges).
    let audio_ranges: Vec<_> = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .map(|f| f.payload_range.clone())
        .collect();
    assert_eq!(audio_ranges.len(), 3);
    assert_ne!(audio_ranges[0], audio_ranges[1]);
    assert_ne!(audio_ranges[1], audio_ranges[2]);
}
