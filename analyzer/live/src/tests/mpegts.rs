//! Integration tests for live HTTP-TS capture (`strip_transport` on/off),
//! live `.ts` HLS capture, and local `.m3u8` + `.ts` recordings.

mod parameters;
#[path = "../../../inputs/tests/mpegts/vvc_fixture.rs"]
mod vvc_fixture;
#[path = "../../../inputs/tests/mpegts/vvc_temporal.rs"]
mod vvc_temporal;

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
        session.transport_packet_at(t.id, w.media.first()?.wire_start)
    });
    assert!(
        mapped.is_some(),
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

fn assert_vvc_capture(session: &analyzer_inputs::AnalysisSession) {
    use analyzer_inputs::{
        codecs,
        ingest::{elementary::assemblies, mpegts::vvc_source},
        inspect_lineage_node,
    };
    use vvc_fixture::*;
    assert_eq!(session.format, formats::MPEG_TS);
    let track = &session.tracks[0];
    assert_eq!(track.codec, codecs::VVC);
    assert_eq!(
        track.source_track_id,
        Some(mpegts_adapter::DEFAULT_VIDEO_PID.into())
    );
    assert_eq!(track.timescale, 90_000);
    let caps = session.track_capabilities(track.id).unwrap();
    assert!(caps.indexed && caps.syntax_inspectable && caps.preview_compatible);
    assert_eq!(assemblies(session).unwrap().frames().len(), 3);
    let mut videos = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
    for (i, body) in [
        &VTM[..FIRST_END],
        &VTM[FIRST_END..SECOND_END],
        &VTM[SECOND_END..],
    ]
    .into_iter()
    .enumerate()
    {
        let frame = videos.next().unwrap();
        assert_eq!(
            session.sample_bytes(frame, body.len()).unwrap().as_ref(),
            body
        );
        assert_eq!(
            session.frame_time(frame.id).unwrap().ticks,
            BASE + i as u64 * 3000
        );
        let au = vvc_source(session, frame.id).unwrap();
        if i == 0 {
            assert_eq!(au.pes[0].header.ranges.len(), 2);
            assert_eq!(au.pes[1].pes_range, 0..FIRST_END - CUT);
            assert_eq!(au.pes[0].dts, Some(BASE - 900));
            assert_eq!(au.pes[1].dts, Some(BASE + 3450));
            let stack = session.resolve_lineage(EntityAnchor::Frame(frame.id));
            let idr = stack.active_node().unwrap();
            let view = inspect_lineage_node(session, idr).unwrap();
            assert_eq!(view.target, targets::VVC_NALU);
            assert_eq!(view.raw_bytes.as_ref(), &VTM[190..306]);
            assert!(view.error_message.is_none());
            assert_eq!(
                session
                    .unit_ranges(session.sub_unit(idr.sub_unit_id.unwrap()).unwrap())
                    .len(),
                2
            );
        }
    }
    assert!(videos.next().is_none());
}

fn check_ts_sources(
    bytes: &[u8],
    split: usize,
    check: impl Fn(&analyzer_inputs::AnalysisSession, u64),
) {
    let (head, tail) = bytes.split_at(split);
    let manifest = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-DISCONTINUITY-SEQUENCE:17\n#EXTINF:0.05,\nhead.ts\n#EXTINF:0.05,\ntail.ts\n#EXT-X-ENDLIST\n";
    let base = spawn_http_server(vec![
        ("/video.ts".to_owned(), "video/mp2t", bytes.to_vec(), true),
        ("/head.ts".to_owned(), "video/mp2t", head.to_vec(), true),
        ("/tail.ts".to_owned(), "video/mp2t", tail.to_vec(), true),
        (
            "/index.m3u8".to_owned(),
            "application/vnd.apple.mpegurl",
            manifest.as_bytes().to_vec(),
            false,
        ),
    ]);
    for (name, protocol, strip_transport) in [
        ("video.ts", protocols::HTTP_TS, false),
        ("video.ts", protocols::HTTP_TS, true),
        ("index.m3u8", protocols::HLS, false),
    ] {
        let handle = LiveCaptureHandle::start_with_options(
            format!("{base}/{name}"),
            CaptureOptions {
                protocol: Some(protocol),
                strip_transport,
                ..Default::default()
            },
        )
        .unwrap();
        wait_until_terminal(&handle);
        let session = handle.snapshot().unwrap();
        check(&session, if protocol == protocols::HLS { 17 } else { 0 });
        assert_eq!(session.packets.len(), bytes.len() / TS_PACKET_LEN);
        assert_eq!(session.transport.is_empty(), strip_transport);
    }
    let dir = tempfile::tempdir().unwrap();
    let playlist = dir.path().join("index.m3u8");
    std::fs::write(&playlist, manifest).unwrap();
    std::fs::write(dir.path().join("head.ts"), head).unwrap();
    std::fs::write(dir.path().join("tail.ts"), tail).unwrap();
    let session = open_recording(&playlist).unwrap();
    assert_eq!(session.source.input_files().count(), 3);
    check(&session, 17);
}

fn check_fragments(
    session: &analyzer_inputs::AnalysisSession,
    unit: analyzer_inputs::SubUnitId,
    expected: &[&str],
) {
    let ranges = session.unit_ranges(session.sub_unit(unit).unwrap());
    assert_eq!(ranges.len(), expected.len());
    if session.source.input_files().next().is_none() {
        return;
    }
    let files = ranges
        .iter()
        .map(|range| {
            let (path, offset) = session.source.file_position(range.start).unwrap();
            let original = std::fs::read(path).unwrap();
            let start = offset as usize;
            assert_eq!(
                &original[start..start + range.len()],
                &session.source.as_slice()[range.clone()]
            );
            path.file_name().unwrap().to_str().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(files, expected);
}

#[test]
fn vvc_http_ts_and_hls_recording_share_the_exact_pes_and_nal_sources() {
    let bytes = vvc_fixture::crossing();
    check_ts_sources(&bytes, vvc_fixture::second_pes(&bytes), |session, epoch| {
        assert_vvc_capture(session);
        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        assert_eq!(session.sample_binding(key).discontinuity, Some(epoch));
        let stack = session.resolve_lineage(EntityAnchor::Frame(key.id));
        let idr = stack.active_node().unwrap().sub_unit_id.unwrap();
        check_fragments(session, idr, &["head.ts", "tail.ts"]);
    });
}

#[test]
fn vvc_temporal_http_and_split_hls_retain_the_same_packets_and_base_parameter_sets() {
    use analyzer_inputs::ingest::elementary::assemblies;

    let (raw, split) = vvc_temporal::transport();
    let (head, tail) = raw.split_at(split);
    let manifest = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-DISCONTINUITY-SEQUENCE:17\n#EXTINF:0.05,\nhead.ts\n#EXTINF:0.35,\ntail.ts\n#EXT-X-ENDLIST\n";
    let base = spawn_http_server(vec![
        ("/video.ts".into(), "video/mp2t", raw.clone(), true),
        ("/head.ts".into(), "video/mp2t", head.to_vec(), true),
        ("/tail.ts".into(), "video/mp2t", tail.to_vec(), true),
        (
            "/index.m3u8".into(),
            "application/vnd.apple.mpegurl",
            manifest.as_bytes().to_vec(),
            false,
        ),
    ]);
    for (name, protocol, sequence) in [
        ("video.ts", protocols::HTTP_TS, None),
        ("index.m3u8", protocols::HLS, Some(17)),
    ] {
        let handle = LiveCaptureHandle::start_with_options(
            format!("{base}/{name}"),
            CaptureOptions {
                protocol: Some(protocol),
                ..Default::default()
            },
        )
        .unwrap();
        wait_until_terminal(&handle);
        let session = handle.snapshot().unwrap();
        vvc_temporal::check(&session, sequence);
        assert_eq!(session.packets.len(), raw.len() / TS_PACKET_LEN);
    }

    let dir = tempfile::tempdir().unwrap();
    let playlist = dir.path().join("index.m3u8");
    std::fs::write(&playlist, manifest).unwrap();
    std::fs::write(dir.path().join("head.ts"), head).unwrap();
    std::fs::write(dir.path().join("tail.ts"), tail).unwrap();
    let session = open_recording(&playlist).unwrap();
    vvc_temporal::check(&session, Some(17));
    let first_upper = &assemblies(&session).unwrap().frames()[2];
    let slice = &session.sub_units[first_upper.coded.start];
    let files = session
        .unit_ranges(slice)
        .iter()
        .map(|r| {
            let (path, offset) = session.source.file_position(r.start).unwrap();
            let original = std::fs::read(path).unwrap();
            let start = offset as usize;
            assert_eq!(
                &original[start..start + r.len()],
                &session.source.as_slice()[r.clone()]
            );
            path.file_name().unwrap().to_str().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(files, ["head.ts", "tail.ts"]);
}

#[test]
fn vvc_temporal_hls_recovery_cannot_reuse_the_previous_parameter_generation() {
    use vvc_fixture::*;
    // Close the old single-PID presentation with EOS and EOB, then reuse
    // its base PID for an independent presentation with temporal subsets.
    let closed = [&VTM[..FIRST_END], &[0, 0, 1, 0, 0xa9, 0, 0, 1, 0, 0xb1]].concat();
    let old = transport(
        mpegts_formats::stream_type::VVC,
        &[(&closed, Some(BASE), None)],
    );
    let (new, _) = vvc_temporal::transport();
    let dir = tempfile::tempdir().unwrap();
    let playlist = dir.path().join("index.m3u8");
    std::fs::write(&playlist, "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-DISCONTINUITY-SEQUENCE:17\n#EXTINF:0.1,\nold.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:0.4,\nnew.ts\n#EXT-X-ENDLIST\n").unwrap();
    std::fs::write(dir.path().join("old.ts"), old).unwrap();
    std::fs::write(dir.path().join("new.ts"), new).unwrap();
    let session = open_recording(&playlist).unwrap();
    vvc_temporal::check_recovery(&session, Some(17));
}

#[test]
fn vvc_temporal_hls_eob_drains_the_earlier_subset_before_discontinuity() {
    use analyzer_inputs::ingest::{elementary::assemblies, mpegts::vvc_source};
    use mpegts_adapter::DEFAULT_VIDEO_PID;
    use mpegts_formats::{Pid, TsPacket, packetize_bytes};
    use vvc_fixture::BASE;

    let (new, _) = vvc_temporal::transport();
    let mut old = new.clone();
    let root = Pid::new(DEFAULT_VIDEO_PID).unwrap();
    let last = old
        .rchunks_exact(TS_PACKET_LEN)
        .map(|raw| TsPacket::decode_exact(raw).unwrap())
        .find(|ts| ts.pid == root)
        .unwrap();
    let mut cc = last.continuity_counter + 1;
    let mut closed = vvc_temporal::picture(0);
    closed.extend([0, 0, 1, 0, 0xa9, 0, 0, 1, 0, 0xb1]); // EOS, EOB
    let last_pts = BASE + 24_123 + 3_003 * 12;
    let pes = vvc_temporal::video_pes(&closed, last_pts, BASE + 36_000);
    for ts in packetize_bytes(root, &mut cc, true, None, &pes).unwrap() {
        old.extend_from_slice(&ts);
    }

    let dir = tempfile::tempdir().unwrap();
    let playlist = dir.path().join("index.m3u8");
    std::fs::write(dir.path().join("old.ts"), &old).unwrap();
    std::fs::write(dir.path().join("new.ts"), &new).unwrap();
    for next in ["", "#EXT-X-DISCONTINUITY\n#EXTINF:0.4,\nnew.ts\n"] {
        std::fs::write(&playlist, format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-DISCONTINUITY-SEQUENCE:17\n#EXTINF:0.44,\nold.ts\n{next}#EXT-X-ENDLIST\n")).unwrap();
        let session = open_recording(&playlist).unwrap();
        let pictures = assemblies(&session).unwrap().frames();
        let count = pictures
            .iter()
            .take_while(|p| {
                vvc_source(&session, p.record)
                    .unwrap()
                    .discontinuity_sequence
                    == Some(17)
            })
            .count();
        assert_eq!(count, 13, "old timeline before {next:?}");
        assert_eq!(pictures.len() - count, if next.is_empty() { 0 } else { 12 });
        for (i, picture) in pictures.iter().enumerate() {
            let frame = session.frame(picture.record).unwrap();
            let au = vvc_source(&session, frame.id).unwrap();
            let (epoch, file, n) = if i < count {
                (17, "old.ts", i)
            } else {
                (18, "new.ts", i - count)
            };
            assert_eq!(au.discontinuity_sequence, Some(epoch));
            assert_eq!(session.sample_binding(frame).discontinuity, Some(epoch));
            assert_eq!(au.pes[0].dts, Some(BASE + 3_000 * n as u64));
            for &id in &frame.packet_ids {
                let packet = session.packet(id).unwrap();
                let (path, _) = session
                    .source
                    .file_position(packet.byte_range.start)
                    .unwrap();
                assert_eq!(path.file_name().unwrap(), file);
            }
            if n == 11 {
                assert_eq!(au.physical_pid, vvc_temporal::SUBSET);
                let high = vvc_temporal::picture(n);
                assert_eq!(
                    session.sample_bytes(frame, high.len()).unwrap().as_ref(),
                    high
                );
            } else if n == 12 {
                assert_eq!(au.physical_pid, DEFAULT_VIDEO_PID);
                assert_eq!(au.pes[0].pts, Some(last_pts));
                assert_eq!(
                    session.sample_bytes(frame, closed.len()).unwrap().as_ref(),
                    closed
                );
            }
        }
    }
}

#[test]
fn delayed_vvc_modality_invalidates_only_a_changed_live_preview() {
    use crate::accumulator::LiveSessionAccumulator;
    use analyzer_inputs::{indexed_video_color, ingest::elementary::assemblies};
    use client_utils::tap::MemoryTap;
    use vvc_fixture::{BASE, transport};
    // VVenC HDR in decode order 3, 1, 0, 2, 4. A persistent modality
    // preceding POC 1 also governs the still-pending POC 3.
    let hdr = include_bytes!("../../../../codec/vvc/tests/vvenc-hdr.vvc");
    let infrared = [0, 0, 0, 1, 0, 0xbd, 218, 5, 0x45, 0x33, 0x0c, 0x60, 1, 0x80];
    for (signal, changes_colour) in [(&infrared[..], true), (&[][..], false)] {
        let second = [&hdr[810..817], signal, &hdr[817..1110]].concat();
        let input = transport(
            mpegts_formats::stream_type::VVC,
            &[
                (&hdr[..810], Some(BASE + 15_000), Some(BASE)),
                (&second, Some(BASE + 9_000), Some(BASE + 3_000)),
                (&hdr[1110..1402], Some(BASE + 6_000), Some(BASE + 6_000)),
            ],
        );
        let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
        let now = std::time::Instant::now();
        let mut frames = vec![];
        let mut tap = MemoryTap::new();
        engine
            .push_bytes(&input, now, &mut tap, &mut frames)
            .unwrap();
        engine.finish_eof(now, &mut tap, &mut frames).unwrap();
        // Replay demuxed frames without transport links. A packet gaining
        // a late link would invalidate the preview for a different reason.
        let mut live = LiveSessionAccumulator::new("reordered", formats::RTSP);
        let third = frames.pop().unwrap();
        let last = frames.pop().unwrap();
        for item in frames {
            live.push_media_frame(item);
        }
        let before = live.snapshot().unwrap();
        let prior = assemblies(&before).unwrap().frames();
        assert_eq!(prior.len(), 1);
        let id = prior[0].record;
        let colour = indexed_video_color(&before, id).unwrap();
        live.push_media_frame(last);
        let after = live.snapshot().unwrap();
        assert_eq!(assemblies(&after).unwrap().frames().len(), 2);
        assert!(after.presentation().displays().is_empty());
        assert_eq!(
            indexed_video_color(&after, id),
            (!changes_colour).then_some(colour)
        );
        assert_eq!(indexed_video_color(&before, id), Some(colour));
        assert_eq!(after.extends_revision(before.revision), !changes_colour);
        // The invalidation is consumed once. POC 0 does not alter POC 3 again.
        live.push_media_frame(third);
        let stable = live.snapshot().unwrap();
        assert!(stable.extends_revision(after.revision));
        assert_eq!(stable.extends_revision(before.revision), !changes_colour);
        assert_eq!(
            indexed_video_color(&stable, id),
            indexed_video_color(&after, id)
        );
    }
}

fn replay_vvc_ts(
    raw: &[u8],
    mut edit: impl FnMut(&mut client_utils::tap::TapEvent),
) -> analyzer_inputs::AnalysisSession {
    use client_utils::tap::MemoryTap;
    let now = std::time::Instant::now();
    let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut frames = vec![];
    engine.push_bytes(raw, now, &mut tap, &mut frames).unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    let mut acc = crate::accumulator::LiveSessionAccumulator::new("replay.ts", formats::MPEG_TS);
    for (at, mut event) in tap.snapshot() {
        edit(&mut event);
        acc.push_tap_event(at, event);
    }
    for frame in frames {
        acc.push_media_frame(frame);
    }
    acc.snapshot_final().unwrap()
}

#[test]
fn vvc_temporal_replay_rejects_a_foreign_pid_on_a_continuation_packet() {
    use analyzer_inputs::ingest::{elementary::assemblies, mpegts::vvc_source};
    use client_utils::tap::{TapEvent, TapTransportKind};
    use mpegts_adapter::DEFAULT_VIDEO_PID;
    use mpegts_formats::{Pid, TsPacket};
    use wire_codec::WireEncode;

    let (raw, _) = vvc_temporal::transport();
    let control = replay_vvc_ts(&raw, |_| {});
    vvc_temporal::check(&control, None);
    let upper = &control.frames[3];
    let source = vvc_source(&control, upper.id).unwrap();
    assert_eq!(source.physical_pid, vvc_temporal::SUBSET);
    assert_eq!(upper.packet_ids.len(), 3);
    // The last packet is pure payload. The preceding one also carries
    // the end of the PES header. Neither has a payload-unit start flag.
    for &victim in upper.packet_ids[1..].iter().rev() {
        let offset = control.packet(victim).unwrap().byte_range.start as u64;
        let mut changed = 0;
        let session = replay_vvc_ts(&raw, |event| {
            if let TapEvent::TransportUnit {
                kind:
                    TapTransportKind::MpegTsPacket {
                        pid, stream_offset, ..
                    },
                payload,
                ..
            } = event
                && *stream_offset == offset
            {
                let mut ts = TsPacket::decode_exact(payload.clone()).unwrap();
                assert!(!ts.payload_unit_start_indicator);
                assert_eq!(ts.pid.get(), vvc_temporal::SUBSET);
                ts.pid = Pid::new(DEFAULT_VIDEO_PID).unwrap();
                *pid = ts.pid.get();
                *payload = ts.encode_to_bytes().unwrap();
                changed += 1;
            }
        });
        assert_eq!(changed, 1);
        assert_eq!(session.frames.len(), control.frames.len() - 1);
        assert_eq!(assemblies(&session).unwrap().frames().len(), 11);
        assert!(
            session
                .frames
                .iter()
                .filter_map(|frame| vvc_source(&session, frame.id))
                .all(|au| au.dts_ticks_rel != source.dts_ticks_rel)
        );
        for &id in &upper.packet_ids {
            assert!(session.packet(id).unwrap().all_frame_ids().next().is_none());
        }
    }
}

#[test]
fn vvc_temporal_replay_rejects_a_configuration_with_the_wrong_physical_pid() {
    use analyzer_inputs::ingest::mpegts::{vvc_config_source, vvc_source};
    use client_utils::tap::{TapEvent, TapFrameSource, TapQosEvent};

    let (raw, _) = vvc_temporal::transport();
    let session = replay_vvc_ts(&raw, |event| {
        if let TapEvent::Qos(TapQosEvent::FrameLineage {
            source: Some(TapFrameSource::MpegTsVvcConfig { physical_pid, .. }),
            ..
        }) = event
        {
            assert_eq!(*physical_pid, mpegts_adapter::DEFAULT_VIDEO_PID);
            *physical_pid = vvc_temporal::SUBSET;
        }
    });
    assert_eq!(session.frames.len(), 12);
    for frame in session.frames.iter() {
        assert!(vvc_config_source(&session, frame.id).is_none());
        assert_eq!(vvc_source(&session, frame.id).unwrap().config_generation, 1);
        assert_eq!(session.sample_binding(frame).configuration, None);
    }
    assert!(session.packets.iter().all(|p| p.extra_frame_ids.is_empty()));
}

#[test]
fn vvc_temporal_replay_does_not_bind_a_stale_configuration_on_the_same_pid() {
    use analyzer_inputs::ingest::mpegts::{vvc_config_source, vvc_source};
    use client_utils::tap::{TapEvent, TapFrameSource, TapQosEvent};

    let session = replay_vvc_ts(&vvc_temporal::after_subset_loss(), |event| {
        if let TapEvent::Qos(TapQosEvent::FrameLineage {
            source:
                Some(TapFrameSource::MpegTsVvcConfig {
                    config_generation, ..
                }),
            ..
        }) = event
            && *config_generation == 2
        {
            // A stale declaration with otherwise correct packet links,
            // timestamp, logical PID and recovery epoch.
            *config_generation = 1;
        }
    });
    assert_eq!(session.frames.len(), 15);
    assert_eq!(
        session.sample_binding(&session.frames[1]).configuration,
        Some(session.frames[0].id)
    );
    let stale = vvc_config_source(&session, session.frames[2].id).unwrap();
    assert_eq!(stale.config_generation, 1);
    for frame in session.frames.iter().skip(3) {
        let au = vvc_source(&session, frame.id).unwrap();
        assert_eq!((au.pid, au.config_generation), (stale.pid, 2));
        assert_eq!(session.sample_binding(frame).configuration, None);
    }
}

#[test]
fn vvc_ts_wire_recovery_is_pid_local_and_never_claims_missing_bytes_in_an_intact_picture() {
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
    use client_utils::tap::{MemoryTap, TapEvent, TapFrameSource, TapQosEvent, TapSequencer};
    use vvc_fixture::*;
    let now = std::time::Instant::now();
    for (raw, epoch, audio_loss) in [
        (unrelated_pmt_gap(), 0, false),
        (unrelated_audio_gap(), 0, true),
        (recovered(), 1, false),
    ] {
        let mut tap = MemoryTap::new();
        let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
        let mut seq = TapSequencer::new();
        let mut frames = vec![];
        engine
            .push_bytes_with_sequencer(&raw, now, &mut seq, &mut tap, &mut frames)
            .unwrap();
        engine
            .finish_eof_with_sequencer(now, &mut seq, &mut tap, &mut frames)
            .unwrap();
        assert_eq!(
            frames.iter().filter(|item| item.frame.is_video()).count(),
            4
        );
        assert_eq!(frames.len(), if audio_loss { 7 } else { 4 });
        let recovered_audio = frames
            .iter()
            .rev()
            .find(|item| item.frame.is_audio())
            .map(|item| item.frame_seq);
        assert_eq!(recovered_audio.is_some(), audio_loss);
        let mut acc =
            crate::accumulator::LiveSessionAccumulator::new("recovery.ts", formats::MPEG_TS);
        let mut boundaries = 0;
        let mut gaps = Vec::new();
        for (at, event) in tap.snapshot() {
            if let TapEvent::Qos(TapQosEvent::FrameLineage {
                missing_fragments,
                source,
                frame_seq,
                ..
            }) = &event
            {
                if *missing_fragments != 0 {
                    assert_eq!(*missing_fragments, 1);
                    gaps.push(*frame_seq);
                }
                if let Some(TapFrameSource::MpegTsVvc(au)) = source {
                    boundaries += u64::from(au.after_discontinuity);
                }
            }
            acc.push_tap_event(at, event);
        }
        assert_eq!(boundaries, epoch);
        assert_eq!(gaps.as_slice(), recovered_audio.as_slice());
        for item in frames {
            acc.push_media_frame(item);
        }
        let session = acc.snapshot_final().unwrap();
        let pictures = assemblies(&session).unwrap().frames();
        assert_eq!(pictures.len(), 3);
        for picture in pictures.iter() {
            assert!(matches!(
                picture.syntax,
                FrameSyntax::Vvc {
                    parameters: Some(_),
                    ..
                }
            ));
            let frame = session.frame(picture.record).unwrap();
            assert_eq!(session.sample_binding(frame).discontinuity, Some(epoch));
            assert!(!frame.is_corrupted && !frame.is_error_propagated);
        }
        let key = session.frame(pictures[0].record).unwrap();
        assert_eq!(
            session.sample_bytes(key, FIRST_END).unwrap().as_ref(),
            &VTM[..FIRST_END]
        );
    }
}

#[test]
fn vvc_ts_late_source_replay_updates_packet_links_without_changing_earlier_snapshots() {
    use crate::accumulator::LiveSessionAccumulator;
    use client_utils::tap::{MemoryTap, TapEvent, TapSequencer};
    let now = std::time::Instant::now();
    let raw = vvc_fixture::crossing();
    let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut seq = TapSequencer::new();
    let mut frames = vec![];
    for chunk in raw.chunks(91) {
        engine
            .push_bytes_with_sequencer(chunk, now, &mut seq, &mut tap, &mut frames)
            .unwrap();
    }
    engine
        .finish_eof_with_sequencer(now, &mut seq, &mut tap, &mut frames)
        .unwrap();
    let mut acc = LiveSessionAccumulator::new("capture.ts", formats::MPEG_TS);
    let (packets, lineage): (Vec<_>, Vec<_>) = tap
        .snapshot()
        .into_iter()
        .partition(|(_, event)| matches!(event, TapEvent::TransportUnit { .. }));
    for (at, event) in packets {
        acc.push_tap_event(at, event);
    }
    let before = acc.snapshot().unwrap();
    assert!(before.frames.is_empty());
    for item in frames {
        acc.push_media_frame(item);
    }
    for (at, event) in lineage {
        acc.push_tap_event(at, event);
    }
    let after = acc.snapshot_final().unwrap();
    assert_vvc_capture(&after);
    assert!(before.packets[2].all_frame_ids().next().is_none());
    assert!(after.packets[2].all_frame_ids().count() >= 2);
    assert_eq!(before.source.as_slice(), after.source.as_slice());
    assert_eq!(after.source.as_slice(), raw);
}

#[test]
fn vvc_ts_large_inflight_au_keeps_early_transport_ids_and_charges_lineage_memory() {
    use client_utils::tap::{
        BoundedTap, MemoryTap, TapEvent, TapFrameSource, TapQosEvent, TapSequencer, TapUnitId,
        WireTap,
    };
    use vvc_fixture::*;
    let mut payload = VTM[..FIRST_END].to_vec();
    payload.resize(3 * 1024 * 1024, 0); // legal trailing_zero_8bits beyond the history window
    let raw = transport(
        mpegts_formats::stream_type::VVC,
        &[(&payload, Some(BASE), None)],
    );
    let now = std::time::Instant::now();
    let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut seq = TapSequencer::new();
    let mut frames = vec![];
    for chunk in raw.chunks(64 * TS_PACKET_LEN) {
        engine
            .push_bytes_with_sequencer(chunk, now, &mut seq, &mut tap, &mut frames)
            .unwrap();
    }
    assert!(frames.is_empty());
    engine
        .finish_eof_with_sequencer(now, &mut seq, &mut tap, &mut frames)
        .unwrap();
    let events = tap.snapshot();
    let (at, event) = events.last().unwrap();
    let TapEvent::Qos(TapQosEvent::FrameLineage {
        units,
        source: Some(TapFrameSource::MpegTsVvc(vvc)),
        ..
    }) = event
    else {
        panic!("missing VVC source")
    };
    assert_eq!(vvc.packet_seqs.len(), units.len());
    assert!(units.len() > 16_384);
    assert_eq!(vvc.packet_seqs[0], 2);
    assert_eq!(
        vvc.framed_slices
            .iter()
            .map(|s| s.byte_range.len())
            .sum::<usize>(),
        payload.len()
    );
    let TapEvent::TransportUnit { id, .. } = &events[2].1 else {
        panic!()
    };
    assert_eq!(*id, units[0]);
    let summary = format!("{vvc:?}");
    assert!(!summary.contains("PesHeader") && !summary.contains("PacketSliceRef"));
    let bytes = size_of::<(std::time::Instant, TapEvent)>()
        + units.capacity() * size_of::<TapUnitId>()
        + vvc.retained_bytes();
    for (limit, truncated) in [(bytes - 1, true), (bytes, false)] {
        let (mut bounded, receiver) = BoundedTap::capture(std::num::NonZeroUsize::MIN, limit);
        bounded.on_event(*at, event.clone());
        assert_eq!(receiver.truncated(), truncated);
    }
}

#[test]
fn vvc_ts_bad_or_missing_source_never_commits_a_partial_au_or_uses_avc_framing() {
    use crate::accumulator::LiveSessionAccumulator;
    use client_utils::tap::{MemoryTap, TapEvent, TapFrameSource, TapQosEvent};
    use vvc_fixture::*;
    let now = std::time::Instant::now();
    let raw = transport(
        mpegts_formats::stream_type::VVC,
        &[(&VTM[..FIRST_END], Some(BASE), None)],
    );
    let mut engine = mpegts_client::MpegTsTapDemuxEngine::new(Default::default());
    let mut tap = MemoryTap::new();
    let mut frames = vec![];
    engine.push_bytes(&raw, now, &mut tap, &mut frames).unwrap();
    engine.finish_eof(now, &mut tap, &mut frames).unwrap();
    assert_eq!(frames.len(), 2);
    enum Defect {
        Missing,
        WrongPid,
        InvalidNal,
    }
    for defect in [Defect::Missing, Defect::WrongPid, Defect::InvalidNal] {
        let mut acc = LiveSessionAccumulator::new("bad.ts", formats::MPEG_TS);
        for (at, mut event) in tap.snapshot() {
            if let TapEvent::Qos(TapQosEvent::FrameLineage { source, .. }) = &mut event
                && let Some(TapFrameSource::MpegTsVvc(vvc)) = source
            {
                match defect {
                    Defect::Missing => *source = None,
                    Defect::WrongPid => vvc.physical_pid = vvc_temporal::SUBSET,
                    Defect::InvalidNal => {
                        // Fail on the last NAL, after indexing both PES and earlier NALs.
                        vvc.source.nals.last_mut().unwrap().unit_index = Some(usize::MAX);
                    }
                }
            }
            acc.push_tap_event(at, event);
        }
        for item in frames.iter().cloned() {
            acc.push_media_frame(item);
        }
        let snapshot = acc.snapshot_final().unwrap();
        assert_eq!(snapshot.frames.len(), 1);
        assert_eq!(snapshot.frames[0].kind, FrameKind::Config);
        assert!(snapshot.sub_units.is_empty());
        assert_eq!(snapshot.indexed_samples(snapshot.tracks[0].id), 0);
        assert!(
            !snapshot
                .track_capabilities(snapshot.tracks[0].id)
                .unwrap()
                .indexed
        );
        assert!(snapshot.packets.iter().all(|p| p.frame_id.is_none()));
    }
}
