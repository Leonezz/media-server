pub mod accumulator;
pub mod capture;
pub mod errors;

pub use capture::{
    CaptureLimits, CaptureOptions, CaptureUsage, LiveCaptureHandle, LiveProtocol, LiveStatus,
    LiveUrlResolution, available_protocols, choices_for_scheme, open_recording,
    open_recording_observed, redact_url, resolve_protocol, resolve_url_for_ui,
};
pub use errors::{CaptureFailure, CaptureIssue, LiveCaptureError, LiveCaptureResult};

/// Extends the file readers with manifests and recordings captured by clients.
pub struct Recordings;

impl Recordings {
    /// A codec-specific request must go through the validating file reader.
    /// Ordinary opens still support manifests and captured recordings.
    pub fn with_options(
        options: &analyzer_inputs::InputOptions,
    ) -> &dyn analyzer_core::RecordingReader {
        if *options != analyzer_inputs::InputOptions::default() {
            options
        } else {
            &Self
        }
    }
}

impl analyzer_core::RecordingReader for Recordings {
    fn open(
        &self,
        path: &std::path::Path,
        observer: &mut dyn analyzer_core::IndexObserver,
    ) -> analyzer_core::AnalyzerResult<analyzer_core::AnalysisSession> {
        open_recording_observed(path, observer)
    }
    fn pair<'a>(
        &self,
        first: &'a std::path::Path,
        second: &'a std::path::Path,
        observer: &mut dyn analyzer_core::IndexObserver,
    ) -> analyzer_core::AnalyzerResult<Option<(&'a std::path::Path, analyzer_core::AnalysisSession)>>
    {
        analyzer_inputs::Inputs.pair(first, second, observer)
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::RecordingReader;
    use analyzer_inputs::{DecoderParameters, Movie, MovieInventory};
    mod audio;
    #[path = "../../../../codec/vvc/tests/support/du.rs"]
    mod du;
    mod mp4_http;
    mod mp4_inventory;
    mod mpegts;
    mod rtp_parameters;
    mod whep;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use analyzer_inputs::{
        AnalysisSession, ByteBacking, EntityAnchor, ExportCapability, ExportRange, FrameId,
        HttpPartKind, InputFormat, PacketId, PayloadKind, SessionOrigin, demo, export_doctor_json,
        export_doctor_markdown, export_sample_bytes, inspect_lineage_node,
    };
    use client_utils::{
        sink::SequencedMediaFrame,
        tap::{
            HttpBodyKind, TapDir, TapEvent, TapHandshakeEvent, TapMoqDelivery, TapQosEvent,
            TapSignalingEvent, TapTransportKind, TapUnitId,
        },
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::bytes::Bytes;

    use super::*;

    #[test]
    fn explicit_av2_end_is_forwarded_only_to_recording_readers() {
        let options = analyzer_inputs::InputOptions::default().with_av2_complete_stream();
        let reader = Recordings::with_options(&options);
        let path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../inputs/tests/svt-av2.ivf"
        ));
        let session = reader.open(path, &mut ()).unwrap();
        let assembly = analyzer_inputs::ingest::elementary::assemblies(&session).unwrap();
        assert!(assembly.av2_complete_stream());
        assert!(reader.pair(path, path, &mut ()).unwrap().is_none());
    }

    fn sample_flv() -> Bytes {
        let demo_sess =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        // Extract clean frames 0..=9 (prior to intentional corrupted tag #11) for live pull verification.
        export_sample_bytes(
            &demo_sess,
            ExportRange {
                start_frame: 0,
                end_frame: 9,
                snap_to_gop_idr: false,
            },
        )
        .unwrap()
    }

    fn sample_frames() -> Vec<SequencedMediaFrame> {
        use httpflv_client::engine::FlvStreamDemuxEngine;

        let mut frames = Vec::new();
        FlvStreamDemuxEngine::default()
            .push_bytes(
                &sample_flv(),
                Instant::now(),
                &mut client_utils::tap::NoopTap,
                &mut frames,
            )
            .unwrap();
        frames
    }

    fn sample_fmp4() -> Bytes {
        mux_fmp4(sample_frames())
    }

    fn mux_fmp4(frames: Vec<SequencedMediaFrame>) -> Bytes {
        use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};

        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_audio: frames.iter().any(|item| item.frame.is_audio()),
            ..Default::default()
        })
        .unwrap();
        let mut bytes = Vec::new();
        for frame in frames {
            if let Some(data) = mux.push_frame(&frame.frame).unwrap() {
                bytes.extend_from_slice(&data);
            }
        }
        if let Some(data) = mux.finish_eof().unwrap() {
            bytes.extend_from_slice(&data);
        }
        bytes.into()
    }

    #[test]
    fn av2_live_config_and_samples_join_their_physical_mp4_sources() {
        use analyzer_inputs::demo::{Av2SampleEntryKind::*, build_av2_mp4};
        use client_utils::tap::MemoryTap;
        use httpfmp4_client::engine::HttpFmp4DemuxEngine;
        use media_core::sample::SamplePayload;

        for entry in [Av02, Au02] {
            let bytes = build_av2_mp4(entry, true);
            let mut demux = HttpFmp4DemuxEngine::new(Default::default());
            let mut tap = MemoryTap::new();
            let mut frames = Vec::new();
            let now = Instant::now();
            for chunk in bytes.chunks(7) {
                demux.push_bytes(chunk, now, &mut tap, &mut frames).unwrap();
            }
            demux.finish_eof().unwrap();
            assert_eq!(frames.iter().filter(|i| !i.frame.is_metadata()).count(), 4);
            for tap_first in [true, false] {
                let mut acc =
                    accumulator::LiveSessionAccumulator::new("live", analyzer_inputs::formats::MP4);
                for source in [tap_first, !tap_first] {
                    if source {
                        for (at, event) in tap.snapshot() {
                            acc.push_tap_event(at, event);
                        }
                    } else {
                        for item in &frames {
                            acc.push_media_frame(item.clone());
                        }
                    }
                }
                let session = acc.snapshot().unwrap();
                assert_eq!(session.source.as_slice(), bytes.as_ref());
                let delivered = session
                    .frames
                    .iter()
                    .filter(|f| session.mp4_record(f.id).unwrap().delivered)
                    .collect::<Vec<_>>();
                assert_eq!(delivered.len(), 4, "{entry:?}, tap first {tap_first}");
                let config = delivered[0];
                let meta = session.mp4_record(config.id).unwrap();
                assert_eq!(config.kind, analyzer_core::FrameKind::Config);
                assert_eq!(
                    matches!(meta.source.payload, SamplePayload::InBand),
                    entry == Au02
                );
                assert_eq!(config.byte_range.is_empty(), entry == Au02);
                for sample in &delivered[1..] {
                    let record = session.mp4_record(sample.id).unwrap();
                    assert_eq!(record.config, Some(config.id));
                    assert_eq!(record.source.generation, meta.source.generation);
                }
                let times = session
                    .presentation()
                    .displays()
                    .iter()
                    .map(|d| {
                        session
                            .display_time(d.id)
                            .unwrap()
                            .checked_micros()
                            .unwrap()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(times, [0, 40_000, 80_000]);
            }
        }
    }

    #[test]
    fn mp4_samples_keep_their_own_clocks_config_and_exact_source_boxes() {
        use analyzer_core::FrameKind;
        use analyzer_decode::AudioDecoder;
        use client_utils::tap::MemoryTap;
        use httpfmp4_client::engine::HttpFmp4DemuxEngine;

        let bytes = sample_fmp4();
        let mut demux = HttpFmp4DemuxEngine::new(Default::default());
        let mut tap = MemoryTap::new();
        let mut frames = Vec::new();
        let now = Instant::now();
        for chunk in bytes.chunks(7) {
            demux.push_bytes(chunk, now, &mut tap, &mut frames).unwrap();
        }
        demux.finish_eof().unwrap();
        for tap_first in [true, false] {
            let mut acc =
                accumulator::LiveSessionAccumulator::new("live", analyzer_inputs::formats::MP4);
            let apply_tap = |acc: &mut accumulator::LiveSessionAccumulator| {
                for (at, event) in tap.snapshot() {
                    acc.push_tap_event(at, event);
                }
            };
            if tap_first {
                apply_tap(&mut acc);
            }
            let prefix = acc.snapshot().unwrap();
            for item in &frames {
                acc.push_media_frame(item.clone());
            }
            if !tap_first {
                apply_tap(&mut acc);
            }
            let session = acc.snapshot().unwrap();
            if tap_first {
                assert_eq!(prefix.frames.len(), session.frames.len());
                assert!(
                    prefix
                        .frames
                        .iter()
                        .all(|f| !prefix.mp4_record(f.id).unwrap().delivered)
                );
            } else {
                assert!(prefix.frames.is_empty());
            }
            assert!(
                session
                    .frames
                    .iter()
                    .all(|f| session.mp4_record(f.id).unwrap().delivered)
            );
            assert_eq!(session.source.as_slice(), bytes.as_ref());
            assert_eq!(
                session.frames.len(),
                frames
                    .iter()
                    .filter(|item| !item.frame.is_metadata())
                    .count()
            );
            assert_eq!(session.tracks.len(), 2);
            assert!(session.has_decode_clock());
            let mut decoder = analyzer_decode::playback().audio();
            let mut decoded = 0;
            for f in &session.frames {
                let meta = session.mp4_record(f.id).unwrap();
                let packet = session.packet(*f.packet_ids.last().unwrap()).unwrap();
                assert!(packet.all_frame_ids().any(|id| id == f.id));
                assert!(
                    packet.byte_range.start <= f.payload_range.start
                        && f.payload_range.end <= packet.byte_range.end
                );
                assert!(session.mp4_config(f.id).is_some());
                let tag = &bytes[packet.byte_range.start + 4..packet.byte_range.start + 8];
                if f.kind == FrameKind::Config {
                    assert_eq!(tag, b"moov");
                    assert_eq!(meta.init, packet.id);
                } else {
                    assert_eq!(tag, b"mdat");
                    assert!(meta.clock().is_some());
                    assert_eq!(
                        session.decode_time_us(f.id),
                        Some((meta.dts_ns / 1_000) as i64)
                    );
                }
                if f.kind == FrameKind::Audio {
                    decoder.decode_audio(&session, f.id).unwrap();
                    decoded += 1;
                }
            }
            assert!(decoded > 1);
        }
    }

    #[test]
    fn seekable_mp4_roundtrips_media_and_clips_with_its_own_description() {
        use analyzer_inputs::{FrameKind, detect_format};
        let input = sample_fmp4();
        assert_eq!(detect_format(&input, None), analyzer_inputs::formats::MP4);
        let recording = analyzer_inputs::Inputs::from_bytes("movie", input.clone(), None).unwrap();
        assert_eq!(recording.origin, SessionOrigin::Recording);
        assert!(!recording.has_packet_arrivals);
        assert_eq!(recording.export_capability(), ExportCapability::Remux);
        let samples = |s: &AnalysisSession| {
            s.frames
                .iter()
                .filter(|f| f.kind != FrameKind::Config)
                .map(|f| {
                    let rec = s.mp4_record(f.id).unwrap();
                    (
                        f.kind,
                        f.codec.clone(),
                        s.source.slice_bytes(f.payload_range.clone()).unwrap(),
                        rec.dts_ns,
                        rec.pts_ns,
                    )
                })
                .collect::<Vec<_>>()
        };
        let whole = ExportRange {
            start_frame: 0,
            end_frame: recording.frames.len() - 1,
            snap_to_gop_idr: false,
        };
        let out = export_sample_bytes(&recording, whole).unwrap();
        let standard = analyzer_inputs::Inputs::from_bytes("clip.mp4", out, None).unwrap();
        let moov = standard
            .packets
            .iter()
            .find(|p| standard.mp4_box_type(p.id) == Some(*b"moov"))
            .unwrap();
        for packet in &standard.packets {
            let pos = standard.mp4_box_position(packet.id).unwrap();
            assert_eq!(pos.offset, packet.byte_range.start as u64);
            assert_eq!(pos.stream, PacketId(0));
            match standard.mp4_box_type(packet.id).unwrap() {
                kind if kind == *b"ftyp" => assert_eq!(pos.init, None),
                kind if kind == *b"mdat" || kind == *b"moov" => assert_eq!(pos.init, Some(moov.id)),
                _ => {}
            }
        }
        assert!(
            moov.byte_range.start
                > standard
                    .frames
                    .iter()
                    .find(|f| f.kind != FrameKind::Config)
                    .unwrap()
                    .byte_range
                    .start
        );
        let before = samples(&recording);
        let after = samples(&standard);
        assert_eq!(before.len(), after.len());
        for (a, b) in before.iter().zip(&after) {
            assert_eq!((&a.0, &a.1, &a.2), (&b.0, &b.1, &b.2));
            assert!(
                (i128::from(a.4) - i128::from(a.3)).abs_diff(i128::from(b.4) - i128::from(b.3))
                    < 12_000
            );
        }
        let audio = standard
            .frames
            .iter()
            .rfind(|f| f.kind == FrameKind::Audio)
            .unwrap();
        let range = ExportRange {
            start_frame: audio.index,
            end_frame: audio.index,
            snap_to_gop_idr: false,
        };
        let plan = standard.export_plan(range).unwrap();
        assert!(plan.is_remux());
        assert_eq!(plan.config_count, 1);
        assert_eq!(plan.total_bytes, audio.payload_range.len());
        let clip = analyzer_inputs::Inputs::from_bytes(
            "one.m4a",
            export_sample_bytes(&standard, range).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(clip.tracks.len(), 1);
        assert_eq!(clip.frames.len(), 2);
        assert_eq!(
            samples(&clip)[0].2,
            standard
                .source
                .slice_bytes(audio.payload_range.clone())
                .unwrap()
        );
        assert_eq!(clip.frames[0].kind, FrameKind::Config);
        assert!(
            export_sample_bytes(
                &standard,
                ExportRange {
                    end_frame: 0,
                    ..whole
                }
            )
            .is_err()
        );
    }

    #[test]
    fn media_only_fragments_still_expose_the_wire_boxes_and_explain_the_missing_init() {
        let bytes = sample_fmp4();
        let complete = analyzer_inputs::Inputs::from_bytes("full", bytes.clone(), None).unwrap();
        let start = complete
            .packets
            .iter()
            .find(|p| complete.mp4_box_type(p.id) == Some(*b"moof"))
            .unwrap()
            .byte_range
            .start;
        let media =
            analyzer_inputs::Inputs::from_bytes("segment", bytes.slice(start..), None).unwrap();
        assert_eq!(media.format, analyzer_inputs::formats::MP4);
        assert!(media.frames.is_empty());
        assert_eq!(media.export_capability(), ExportCapability::Unavailable);
        assert_eq!(media.diagnostics[0].code, "MP4_MISSING_INIT");
        assert_eq!(media.diagnostics[0].packet_id, Some(PacketId(0)));
        for packet in &media.packets {
            let pos = media.mp4_box_position(packet.id).unwrap();
            assert_eq!(pos.stream, PacketId(0));
            assert_eq!(pos.offset, packet.byte_range.start as u64);
            assert_eq!(pos.init, None);
        }
        let lineage = media.resolve_lineage(EntityAnchor::Packet(PacketId(0)));
        let view = inspect_lineage_node(&media, lineage.active_node().unwrap()).unwrap();
        assert!(view.error_message.is_none());
        assert!(
            analyzer_inputs::Inputs::from_bytes("truncated", bytes.slice(..bytes.len() - 1), None)
                .is_err()
        );
        let mut twice = bytes.to_vec();
        twice.extend_from_slice(&bytes);
        let repeated = analyzer_inputs::Inputs::from_bytes("reinit", twice.into(), None).unwrap();
        assert_eq!(repeated.tracks.len(), complete.tracks.len() * 2);
        assert_eq!(repeated.frames.len(), complete.frames.len() * 2);
        assert!(
            repeated
                .export_plan(ExportRange {
                    start_frame: 0,
                    end_frame: repeated.frames.len() - 1,
                    snap_to_gop_idr: false
                })
                .is_err()
        );
    }

    #[test]
    fn explicitly_paired_init_and_media_use_both_sources_in_either_order() {
        let bytes = sample_fmp4();
        let full = analyzer_inputs::Inputs::from_bytes("full", bytes.clone(), None).unwrap();
        let start = full
            .packets
            .iter()
            .find(|p| full.mp4_box_type(p.id) == Some(*b"moof"))
            .unwrap()
            .byte_range
            .start;
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.mp4");
        let segment = dir.path().join("part.m4s");
        let movie = dir.path().join("full.mp4");
        std::fs::write(&init, &bytes[..start]).unwrap();
        std::fs::write(&segment, &bytes[start..]).unwrap();
        std::fs::write(&movie, &bytes).unwrap();
        for (first, second) in [(&init, &segment), (&segment, &init)] {
            let (media, combined) = analyzer_inputs::Inputs
                .pair(first, second, &mut ())
                .unwrap()
                .unwrap();
            assert_eq!(media, segment);
            assert_eq!(combined.source.file_position(0), Some((init.as_path(), 0)));
            assert_eq!(combined.source.file_position(start), Some((media, 0)));
            assert_eq!(combined.frames, full.frames);
            assert_eq!(combined.packets, full.packets);
            assert_eq!(combined.source.as_slice(), bytes.as_ref());
        }
        assert!(
            analyzer_inputs::Inputs
                .pair(&init, &movie, &mut ())
                .unwrap()
                .is_none()
        );
        assert!(
            analyzer_inputs::Inputs
                .pair(&segment, &movie, &mut ())
                .unwrap()
                .is_none()
        );
    }

    fn serve_flv(flv_bytes: Bytes) -> String {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            flv_bytes.len()
        );
        serve_http([header.as_bytes(), &flv_bytes].concat().into())
    }

    fn serve_http(response: Bytes) -> String {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = std_listener.local_addr().unwrap().port();
        std_listener.set_nonblocking(true).unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        std::thread::spawn(move || {
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut req_buf = [0u8; 512];
                    let _ = sock.read(&mut req_buf).await;
                    let _ = sock.write_all(&response).await;
                    let _ = sock.shutdown().await;
                }
            });
        });

        format!("http://127.0.0.1:{port}/secret-stream.flv?key=signed-secret")
    }

    #[test]
    fn rejected_captures_share_a_typed_cause_without_copying_or_rewriting_peer_text() {
        for (protocol, ext, variant) in [
            (analyzer_inputs::protocols::HTTP_FLV, "flv", "HttpFlv"),
            (analyzer_inputs::protocols::HTTP_FMP4, "m4s", "HttpFmp4"),
            (analyzer_inputs::protocols::HLS, "m3u8", "Hls"),
            (analyzer_inputs::protocols::DASH, "mpd", "Dash"),
        ] {
            let response = Bytes::from_static(
                b"HTTP/1.1 403 PRIVATE_RESPONSE\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            // Substituting query values in the formatted error used to recursively
            // expand the redaction marker when a value also appeared in it.
            let url =
                serve_http(response).replace(".flv?", &format!(".{ext}?")) + &"&k=e".repeat(32);
            let handle = LiveCaptureHandle::start_with_options(
                url,
                CaptureOptions {
                    protocol: Some(protocol),
                    ..Default::default()
                },
            )
            .unwrap();
            wait_for_eof(&handle);
            assert_eq!(
                handle.status(),
                LiveStatus::Failed(CaptureIssue::HttpStatus(403))
            );
            let original = handle.failure().unwrap();
            for _ in 0..2 {
                let error = handle.stop_and_wait(Duration::ZERO).unwrap_err();
                let LiveCaptureError::Session(source) = &error else {
                    panic!("{error:?}")
                };
                assert!(Arc::ptr_eq(source, &original));
                let message = error.public_message();
                assert!(
                    message.contains(&format!("CaptureFailure::{variant}")),
                    "{message}"
                );
                for field in ["http.status", "status=403", "capture.pull", "drivers.rs:"] {
                    assert!(message.contains(field), "{message}");
                }
                assert!(message.len() < 1024);
                let rendered = format!("{message} {error:?}");
                for private in ["PRIVATE_", "secret", "[redacted]", "http://"] {
                    assert!(!rendered.contains(private), "{rendered}");
                }
            }
        }
    }

    fn wait_for_eof(handle: &LiveCaptureHandle) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if handle.status().is_terminal() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(handle.status().is_terminal(), "capture failed to terminate");
    }

    #[test]
    fn prepared_targets_are_admitted_before_asynchronous_network_results() {
        for scheme in ["rtsp", "rtsps"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = listener.local_addr().unwrap();
            let handle = LiveCaptureHandle::start(format!(
                "{scheme}://viewer:PRIVATE@{peer}/live/PRIVATE?sig=PRIVATE"
            ))
            .unwrap();
            assert_eq!(handle.display_name(), format!("{scheme}://{peer}"));
            drop(listener);
            wait_for_eof(&handle);
            assert!(matches!(
                handle.failure().as_deref(),
                Some(CaptureFailure::Rtsp(_))
            ));
            let error = handle.stop_and_wait(Duration::ZERO).unwrap_err();
            assert!(!error.public_message().contains("PRIVATE"));
        }

        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = peer.local_addr().unwrap();
        for scheme in ["moqt", "wt", "https"] {
            let handle = LiveCaptureHandle::start_with_options(
                format!("{scheme}://{address}/moq/live/PRIVATE"),
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::MOQ),
                    // This UDP socket has no TLS peer. Keep admission and immediate
                    // cancellation independent of the host's certificate store.
                    moq_cert_sha256: vec!["01".repeat(32)],
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(handle.display_name(), format!("{scheme}://{address}"));
            handle.stop_and_wait(Duration::from_secs(3)).unwrap();
        }
    }

    fn interleaved_peer(
        sdp: &'static str,
        tracks: u8,
        send: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("rtsp://{}/tracks", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.set_nodelay(true).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut rtsp = BufReader::new(socket);
            for seq in 1..=3 + tracks {
                let mut line = String::new();
                loop {
                    line.clear();
                    assert_ne!(rtsp.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let socket = rtsp.get_mut();
                write!(socket, "RTSP/1.0 200 OK\r\nCSeq: {seq}\r\n").unwrap();
                match seq {
                    1 => write!(socket, "\r\n"),
                    2 => write!(
                        socket,
                        "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                        sdp.len()
                    ),
                    seq if seq <= tracks + 2 => {
                        let ch = (seq - 3) * 2;
                        write!(
                            socket,
                            "Session: live\r\nTransport: RTP/AVP/TCP;unicast;interleaved={ch}-{}\r\n\r\n",
                            ch + 1
                        )
                    }
                    _ => write!(socket, "Session: live\r\n\r\n"),
                }
                .unwrap();
            }
            send(rtsp.get_mut());
        });
        (url, server)
    }

    fn capture_interleaved(
        sdp: &'static str,
        tracks: u8,
        send: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
    ) -> AnalysisSession {
        let (url, server) = interleaved_peer(sdp, tracks, send);
        let handle = LiveCaptureHandle::start(url).unwrap();
        wait_for_eof(&handle);
        server.join().unwrap();
        let session = handle.snapshot().unwrap();
        assert!(!session.tracks.is_empty(), "{:?}", handle.status());
        session
    }

    #[test]
    fn rtsp_vvc_links_coded_pictures_to_complete_interleaved_packet_groups() {
        use analyzer_core::{
            FrameKind,
            presentation::{ConfigurationCause, PictureId},
        };
        use analyzer_inputs::{
            codecs,
            ingest::elementary::{FrameSyntax, assemblies},
        };
        use std::io::Write;

        const VTM: &[u8] = include_bytes!("../../inputs/tests/vtm.vvc");
        // Independent VTM Annex B payload boundaries. One NAL per RTP packet,
        // one marker per AU, including the trailing decoded-picture hash SEI.
        const NALS: [(usize, usize); 13] = [
            (4, 7),
            (11, 124),
            (128, 144),
            (148, 162),
            (166, 187),
            (190, 306),
            (309, 364),
            (368, 371),
            (374, 404),
            (407, 462),
            (466, 469),
            (472, 497),
            (500, VTM.len()),
        ];
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=vtm\r\nt=0 0\r\na=control:*\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 H266/90000\r\na=control:video\r\n";
        // Follow the original stream with a new IDR and a same-ID PPS
        // update. Neither the SPS nor the two APS are retransmitted.
        let mut replacement = VTM[128..144].to_vec();
        replacement[7] ^= 0x08;
        let packets = NALS.map(|(start, end)| &VTM[start..end]);
        let session = capture_interleaved(sdp, 1, move |socket| {
            for (seq, nal) in packets
                .into_iter()
                .chain([replacement.as_slice(), &VTM[190..306]])
                .enumerate()
            {
                let marked = matches!(seq, 6 | 9 | 12 | 14);
                let timestamp: u32 = match seq {
                    0..=6 => 90_000,
                    7..=9 => 93_000,
                    10..=12 => 96_000,
                    _ => 99_000,
                };
                let len = u16::try_from(12 + nal.len()).unwrap();
                socket.write_all(&[b'$', 0]).unwrap();
                socket.write_all(&len.to_be_bytes()).unwrap();
                socket
                    .write_all(&[0x80, if marked { 0xe0 } else { 0x60 }, 0, seq as u8 + 1])
                    .unwrap();
                socket.write_all(&timestamp.to_be_bytes()).unwrap();
                socket.write_all(&1_u32.to_be_bytes()).unwrap();
                socket.write_all(nal).unwrap();
            }
        });
        assert_eq!(session.tracks.len(), 1);
        let track = &session.tracks[0];
        assert_eq!(track.codec, codecs::VVC);
        assert_eq!(track.width.zip(track.height), Some((128, 96)));
        assert_eq!(session.sub_units.len(), NALS.len() + 2);
        for (unit, (start, end)) in session.sub_units.iter().zip(NALS) {
            assert_eq!(
                session
                    .source
                    .slice_bytes(unit.byte_range.clone())
                    .unwrap()
                    .as_ref(),
                &VTM[start..end]
            );
        }
        let index = assemblies(&session).unwrap();
        let graph = session.presentation();
        assert_eq!(index.frames().len(), 4);
        assert_eq!(graph.pictures().len(), 4);
        // The adapter first announces a typed config without media bytes.
        // Only the in-band generation has physical parameter-set origins.
        assert_eq!(graph.configurations().len(), 4);
        let announced = &graph.configurations()[0];
        assert_eq!(announced.cause, ConfigurationCause::SequenceHeader);
        assert!(announced.units.is_empty());
        assert!(
            session
                .frame(announced.record)
                .unwrap()
                .byte_range
                .is_empty()
        );
        let config = &graph.configurations()[1];
        assert_eq!(config.cause, ConfigurationCause::InBand);
        assert_eq!(config.record, index.frames()[0].record);
        assert!(config.units.iter().map(|u| u.0).eq([1, 2, 4, 3]));
        let update = &graph.configurations()[3];
        assert!(graph.configurations()[2].units.is_empty());
        assert_eq!(update.cause, ConfigurationCause::InBand);
        assert!(update.units.iter().map(|u| u.0).eq([1, 13, 4, 3]));
        let stack = session.resolve_lineage(EntityAnchor::TrackConfig(track.id));
        let selected = stack.active_node().expect("active in-band SPS");
        assert_eq!(selected.sub_unit_id, Some(config.units[0]));
        let sps = inspect_lineage_node(&session, selected).unwrap();
        assert_eq!(sps.raw_bytes.as_ref(), &VTM[11..124]);
        assert!(sps.error_message.is_none(), "{:?}", sps.error_message);
        for (i, group) in [0..7, 7..10, 10..13, 13..15].into_iter().enumerate() {
            let frame = &index.frames()[i];
            assert_eq!(frame.group, group);
            let FrameSyntax::Vvc { poc_lsb, poc, .. } = frame.syntax else {
                panic!()
            };
            assert_eq!(usize::from(poc_lsb), [0, 1, 2, 0][i]);
            assert_eq!(poc, Some(i32::from(poc_lsb)));
            let refs = session.picture_references(frame.record).unwrap();
            assert_eq!(refs.poc, i64::from(poc_lsb));
            assert_eq!(refs.dpb.marking.is_random_access_reset(), i == 0 || i == 3);
            assert!(
                refs.slots().copied().eq((0..usize::from(poc_lsb))
                    .rev()
                    .map(|j| Some(index.frames()[j].record)))
            );
            let picture = graph.picture(PictureId(i as u32)).unwrap();
            let event = graph.first_display_for_picture(picture.id).unwrap();
            assert_eq!(event.trigger, picture.producer);
            assert_eq!(session.display_clock_record(event.id), Some(frame.record));
            assert_eq!(
                session.display_time(event.id),
                session.frame_time(frame.record)
            );
            let action = graph.action(picture.producer).unwrap();
            assert_eq!(
                action.configuration,
                Some(if i == 3 { update.id } else { config.id })
            );
            assert_eq!(action.record, frame.record);
            let record = session.frame(frame.record).unwrap();
            assert!(!record.is_corrupted);
            assert_eq!(record.kind == FrameKind::VideoKey, i == 0 || i == 3);
            let lineage = session.resolve_lineage(EntityAnchor::Frame(frame.record));
            let selected = lineage.active_node().expect("coded NAL, skipping AUD");
            assert_eq!(
                selected.sub_unit_id,
                Some(session.sub_units[[5, 8, 11, 14][i]].id)
            );
            assert_eq!(
                session.frame_time(frame.record).unwrap().ticks,
                [0, 33_333_333, 66_666_666, 100_000_000][i]
            );
            let packets = session.packets_of(frame.record);
            assert_eq!(packets.len(), frame.group.len());
            assert!(packets.iter().all(|p| p.protocol == "RTP(00000001)"));
            assert!(index.external_vvc_config(frame).is_none());
        }
    }

    fn capture_vvc_aggregations(sdp: &'static str, groups: &[&[&[u8]]]) -> AnalysisSession {
        use rtp_formats::codec::vvc::{VvcDonMode, VvcRtpPacket, VvcRtpPayload};
        use std::io::Write;
        use wire_codec::{WireDecodeWith, WireEncode};

        let payloads = groups
            .iter()
            .map(|group| {
                let units = group
                    .iter()
                    .map(|&raw| {
                        let single =
                            VvcRtpPacket::decode_with_exact(raw, VvcDonMode::InOrder).unwrap();
                        let VvcRtpPayload::Single(nal) = single.payload else {
                            panic!()
                        };
                        nal
                    })
                    .collect();
                VvcRtpPacket {
                    donl: None,
                    payload: VvcRtpPayload::Aggregation(units),
                }
                .encode_to_bytes()
                .unwrap()
            })
            .collect::<Vec<_>>();
        capture_interleaved(sdp, 1, move |socket| {
            for (i, payload) in payloads.iter().enumerate() {
                let len = u16::try_from(12 + payload.len()).unwrap();
                socket.write_all(&[b'$', 0]).unwrap();
                socket.write_all(&len.to_be_bytes()).unwrap();
                socket.write_all(&[0x80, 0xe0, 0, i as u8 + 1]).unwrap();
                socket
                    .write_all(&(90_000 + i as u32 * 3_000).to_be_bytes())
                    .unwrap();
                socket.write_all(&1u32.to_be_bytes()).unwrap();
                socket.write_all(payload).unwrap();
            }
        })
    }

    #[test]
    fn rtsp_vvc_picture_timing_keeps_the_original_nal_layout_across_aggregations() {
        use analyzer_inputs::{EntityAnchor, ingest::elementary::assemblies, inspect_lineage_node};

        const DU: &[u8] = &du::compliant_du();
        let units = wire_codec::nalu::find_annexb_nalu_ranges(DU)
            .map(|(_, payload)| &DU[payload])
            .collect::<Vec<_>>();
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=vtm\r\nt=0 0\r\na=control:*\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 H266/90000\r\n\
                   a=fmtp:96 level-id=255;sprop-sps=AHkACwL/gABAIECCNQBfRG6IRohCZGYTZWMECCeANFxERES+IiJdRERLuIiJckRES5YiIlzRERLniIit+T8v+X9S/uX8kv5ZfzS/nl/ES+oiX3ES+SIl8sRL5oiXzxENf9a1rWta1rWta1rcf2uxiQANu6ABm/zA9iE24AMNQAYagAw1ABhqABhqADDUAGGoAMNQgA==;sprop-pps=AIEAACBAggfy5CAb7IWWWAg=\r\n\
                   a=control:video\r\n";
        let s = capture_vvc_aggregations(sdp, &[&units[2..10], &units[10..]]);
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 2);
        for (picture, offset) in index.frames().iter().zip([1, 0]) {
            let frame = s.frame(picture.record).unwrap();
            assert_eq!(s.packets_of(frame.id).len(), 1);
            let id = frame.sub_units[offset];
            let stack = s.resolve_lineage(EntityAnchor::SubUnit(id));
            let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
            assert_eq!(view.raw_bytes.as_ref(), &DU[208..218]);
            let node = view
                .tree
                .find_by_path("pic_timing.pt_dpb_output_delay")
                .unwrap();
            assert_eq!(node.span.byte_range(), 5..8);
            assert_eq!(node.span.effective_bits, 9);
            assert_eq!(view.tree.ebsp_escapes, [6]);
            for (delta, bytes) in [(1, 222..231), (4, 257..264)] {
                let id = frame.sub_units[offset + delta];
                let lineage = s.resolve_lineage(EntityAnchor::SubUnit(id));
                let dui = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
                assert_eq!(dui.raw_bytes.as_ref(), &DU[bytes]);
                let delay = dui
                    .tree
                    .find_by_path("dui_du_cpb_removal_delay_increment")
                    .unwrap();
                assert_eq!(delay.span.effective_bits, 7);
                assert_eq!(
                    delay.span.start,
                    wire_codec::BitPos::new(4, if delta == 1 { 1 } else { 3 })
                );
            }
        }
    }

    #[test]
    fn rtsp_vvc_sdp_and_aggregation_keep_declared_sets_separate_from_coded_nals() {
        use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
        use wire_codec::WireEncode;

        const VTM: &[u8] = include_bytes!("../../inputs/tests/vtm.vvc");
        // Only the DESCRIBE SDP carries the VTM SPS and PPS. One aggregation
        // packet contains an entire picture, including the AUD and suffix SEI.
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=vtm\r\nt=0 0\r\na=control:*\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 H266/90000\r\n\
                   a=fmtp:96 sprop-sps=AHkADQIzgABAIEDCNQBfRG6IRohSZGYTZWMECCeANFxERES+IiJdRERLuIiJckRES5YiIlzRERLniIit+T8v+X9S/uX8kv5ZfzS/nl/ES+oiX3ES+SIl8sRL5oiXzxENf9a1rWta1rWta1rcf2uxiBA=;sprop-pps=AIEAACBAwikIAIHshZZYgA==\r\n\
                   a=control:video\r\n";
        let nals = [
            &VTM[4..7],
            &VTM[148..162],
            &VTM[166..187],
            &VTM[190..306],
            &VTM[309..364],
            &VTM[368..371],
            &VTM[374..404],
            &VTM[407..462],
        ];
        let session = capture_vvc_aggregations(sdp, &[&nals[..5], &nals[5..]]);
        let index = assemblies(&session).unwrap();
        assert_eq!(index.frames().len(), 2);
        assert_eq!(session.sub_units.len(), nals.len());
        let first = index.external_vvc_config(&index.frames()[0]).unwrap();
        assert_eq!(first.sps().encode_to_vec().unwrap(), &VTM[11..124]);
        assert_eq!(first.pps().encode_to_vec().unwrap(), &VTM[128..144]);
        for (i, group) in [0..5, 5..8].into_iter().enumerate() {
            let frame = &index.frames()[i];
            assert_eq!(frame.group, group);
            assert!(matches!(
                frame.syntax,
                FrameSyntax::Vvc {
                    parameters: None,
                    ..
                }
            ));
            assert!(std::ptr::eq(
                index.external_vvc_config(frame).unwrap(),
                first
            ));
            assert_eq!(session.packets_of(frame.record).len(), 1);
            let sample = session.frame(frame.record).unwrap();
            let expected = nals[group.clone()].concat();
            assert_eq!(
                session
                    .sample_bytes(sample, expected.len())
                    .unwrap()
                    .as_ref(),
                expected
            );
            for (unit, &raw) in session.sub_units.range(group.clone()).zip(&nals[group]) {
                assert_eq!(
                    session
                        .source
                        .slice_bytes(unit.byte_range.clone())
                        .unwrap()
                        .as_ref(),
                    raw
                );
            }
            let refs = session.picture_references(frame.record).unwrap();
            assert_eq!(refs.poc, i as i64);
            assert_eq!(refs.slices[0].sub_unit_id.0, [3, 6][i]);
        }
    }

    #[test]
    fn rtsp_vvc_aggregation_preserves_a_standalone_picture_header_and_both_slices() {
        use analyzer_core::SubUnitId;
        use analyzer_inputs::ingest::elementary::assemblies;

        // Same two-slice IDR framing vector as the raw elementary test.
        // The entropy bytes delimit the two slices, not a reconstruction.
        const VTM: &[u8] = include_bytes!("../../inputs/tests/vtm.vvc");
        let mut sps = VTM[11..124].to_vec();
        sps[3] = 0x0b;
        sps[8] |= 0x80;
        sps[20] &= 0xef;
        let nals: [&[u8]; 6] = [
            &VTM[4..7],
            &sps,
            &[
                0, 0x81, 0, 0, 0x20, 0x40, 0xc2, 0x07, 0xd2, 0x53, 0x08, 0x01,
            ],
            &[0, 0x99, 0x88, 0x01, 0x80],
            &[0, 0x41, 0x09, 0xe0, 0xab, 0xcd, 0xef, 0x80],
            &[0, 0x41, 0x49, 0xe0, 0xef, 0xab, 0xcd, 0x80],
        ];
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=vtm\r\nt=0 0\r\na=control:*\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 H266/90000\r\na=control:video\r\n";
        let session = capture_vvc_aggregations(sdp, &[&nals]);
        let index = assemblies(&session).unwrap();
        assert_eq!(index.frames().len(), 1);
        let frame = &index.frames()[0];
        assert_eq!(frame.group, 0..6);
        assert_eq!(frame.coded, 3..6);
        assert!(index.external_vvc_config(frame).is_none());
        assert_eq!(session.packets_of(frame.record).len(), 1);
        let expected = nals.concat();
        let record = session.frame(frame.record).unwrap();
        assert_eq!(
            session
                .sample_bytes(record, expected.len())
                .unwrap()
                .as_ref(),
            expected
        );
        let action = session
            .presentation()
            .action_for_unit(SubUnitId(3))
            .unwrap();
        assert_eq!(action.units, [SubUnitId(3), SubUnitId(4), SubUnitId(5)]);
        let refs = session.picture_references(frame.record).unwrap();
        assert!(
            refs.slices
                .iter()
                .map(|s| s.sub_unit_id)
                .eq([SubUnitId(4), SubUnitId(5)])
        );
    }

    #[test]
    fn rtsp_interleaved_video_tracks_keep_their_own_parameter_sets_and_gops() {
        use std::io::Write;

        use analyzer_core::FrameKind;
        use wire_codec::SyntaxValue;

        // The audio m-line shifts both video SETUP indices. Each H.264 track
        // uses SPS/PPS 0, PT 96 and the same RTP timestamps and sequence numbers,
        // but frame_num widths are 4/8 bits and initial QPs are 26/29.
        const PPS_1: &[u8] = &[0x68, 0x53, 0x8f, 0x20];
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=tracks\r\nt=0 0\r\na=control:*\r\n\
                   m=audio 0 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\na=control:audio\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
                   a=fmtp:96 profile-level-id=42001e;packetization-mode=1;sprop-parameter-sets=Z0IAHtoFB+Q=,aM48gA==\r\na=control:a\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
                   a=fmtp:96 profile-level-id=42001e;sprop-parameter-sets=Z0IAHpWgUH5A,aM4NyA==\r\na=control:b\r\n";
        let session = capture_interleaved(sdp, 3, |socket| {
            // B arrives first. A starts another GOP while B sends a P slice.
            // A later timestamp lets the depacketizer release the last slices.
            let a: &[u8] = &[0x65, 0xb8, 0x4a, 0x80];
            let b: &[u8] = &[0x65, 0xb8, 0x04, 0xa8];
            let p: &[u8] = &[0x41, 0xe0, 0x22, 0xa0];
            // A's second IDR still selects PPS 0 from the SDP. Its STAP-A
            // announces PPS 1, so the RTP adapter emits an avcC with only PPS 1.
            let refresh = [&[0x78, 0, 4][..], PPS_1, &[0, 4], a].concat();
            for (seq, pair) in [[b, a], [p, &refresh], [b, a], [p, a]]
                .into_iter()
                .enumerate()
            {
                for (track, nal) in [2u8, 1].into_iter().zip(pair) {
                    let size = (12 + nal.len()) as u8;
                    socket
                        .write_all(&[b'$', track * 2, 0, size, 0x80, 0xe0, 0, seq as u8 + 1])
                        .unwrap();
                    socket
                        .write_all(&(90_000 + seq as u32 * 3_000).to_be_bytes())
                        .unwrap();
                    socket.write_all(&[0, 0, 0, track]).unwrap();
                    socket.write_all(nal).unwrap();
                }
            }
        });
        assert_eq!(session.tracks.len(), 2);
        let mut gops = Vec::new();
        let mut updated = None;
        for frame in &session.frames {
            let track = session.track(frame.track_id).unwrap();
            if frame.kind == FrameKind::Config {
                let raw = session
                    .source
                    .slice_bytes(frame.byte_range.clone())
                    .unwrap();
                if session.track_configs(track.id).last() == Some(&frame.id) {
                    assert_eq!(track.decoder_config.as_ref(), Some(&raw));
                }
                if raw.ends_with(PPS_1) {
                    assert_eq!(frame.gop_index, 1);
                    updated = Some(track.id);
                } else {
                    assert_eq!(frame.gop_index, 0);
                }
                continue;
            }
            let packets = session.packets_of(frame.id);
            assert_eq!(packets.len(), 1);
            let (width, qp) = match packets[0].protocol.as_str() {
                "RTP(00000001)" => (4, 26),
                "RTP(00000002)" => (8, 29),
                other => panic!("unexpected packet {other}"),
            };
            assert!(
                session.picture_references(frame.id).is_some(),
                "{:?}",
                session.reference_error(frame.id)
            );
            let sets = session.avc_decoder_parameters(frame.id).unwrap();
            assert!(sets.decoder_ebsp(0).is_some());
            assert_eq!(
                sets.decoder_ebsp(1).is_some(),
                updated == Some(frame.track_id)
            );
            // The depacketizer can prepend the active SPS/PPS to an IDR.
            let slice = *frame.sub_units.last().unwrap();
            let stack = session.resolve_lineage(EntityAnchor::SubUnit(slice));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_none(), "{:?}", view.error_message);
            let field = |name| view.tree.find_by_path(name).unwrap();
            assert_eq!(field("frame_num").span.effective_bits, width);
            assert_eq!(field("slice_qp_y").value, SyntaxValue::Int(qp));
            gops.push((frame.track_id, frame.gop_index));
        }
        let (b, a) = (session.tracks[0].id, session.tracks[1].id);
        assert_eq!(updated, Some(a));
        assert!(
            gops.starts_with(&[(b, 1), (a, 1), (b, 1), (a, 2), (b, 2), (a, 3)]),
            "{gops:?}"
        );
    }

    #[test]
    fn live_httpflv_keeps_headers_and_body_separate_from_reports_and_export() {
        let bytes = sample_flv();
        let handle = LiveCaptureHandle::start_with_options(
            serve_flv(bytes.clone()),
            CaptureOptions {
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                ..Default::default()
            },
        )
        .unwrap();
        wait_for_eof(&handle);
        handle.stop_and_wait(Duration::from_secs(1)).unwrap();
        let status = handle.status();
        let (rev, session) = handle.snapshot_if_changed(0).unwrap().unwrap();
        assert_eq!(session.revision, rev);
        assert!(handle.snapshot_if_changed(rev).unwrap().is_none());
        assert!(Arc::ptr_eq(
            &session,
            &handle.snapshot_if_changed(0).unwrap().unwrap().1
        ));
        assert_eq!(session.origin, SessionOrigin::Reconstructed);
        assert_eq!(session.export_capability(), ExportCapability::Reconstructed);
        assert_eq!(session.source.as_slice(), bytes.as_ref());
        assert_eq!(session.name, handle.display_name());
        assert!(session.signaling.is_empty());
        let mut http = session.transport.iter().filter_map(|sig| sig.wire.as_ref());
        let request = http.next().unwrap();
        assert_eq!(request.kind, HttpPartKind::Request.wire());
        assert!(
            request
                .bytes
                .starts_with(b"GET /secret-stream.flv?key=signed-secret HTTP/1.1\r\n")
        );
        assert_eq!(http.next().unwrap().kind, HttpPartKind::Response.wire());
        let mut body = Vec::new();
        for record in http {
            assert_eq!(record.kind, HttpPartKind::Body.wire());
            body.extend_from_slice(&record.bytes);
        }
        assert_eq!(body, bytes.as_ref());
        for public in [
            export_doctor_json(&session).unwrap(),
            export_doctor_markdown(&session),
            format!("{:?}", session.transport),
        ] {
            assert!(!public.contains("secret-stream"));
            assert!(!public.contains("signed-secret"));
        }
        let exported = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: 0,
                end_frame: session.frames.len() - 1,
                snap_to_gop_idr: false,
            },
        )
        .unwrap();
        assert_eq!(exported, bytes);
        let parsed = analyzer_inputs::Inputs::from_bytes("slice.flv", exported, None).unwrap();
        assert_eq!(session.frames, parsed.frames);
        assert_eq!(session.sub_units, parsed.sub_units);
        for frame in &session.frames {
            let packets = session.packets_of(frame.id);
            assert_eq!(packets.len(), 1);
            assert_eq!(packets[0].frame_id, Some(frame.id));
            assert_eq!(packets[0].byte_range, frame.byte_range);
        }
        assert!(
            session.summary.frame_count >= 5,
            "expected live capture frames >= 5, got {} (status={:?}, packets={}, transport={})",
            session.summary.frame_count,
            status,
            session.packets.len(),
            session.transport.len(),
        );
        assert!(
            !session.packets.is_empty(),
            "expected WireTap FLV tag packets captured"
        );
        assert!(
            !session.transport.is_empty(),
            "expected HTTP/TCP transport events captured"
        );
        assert!(
            matches!(status, LiveStatus::Stopped { .. }),
            "expected clean EOF termination, got {status:?}"
        );
    }

    #[test]
    fn hard_limits_keep_the_last_complete_prefix() {
        for limits in [
            CaptureLimits {
                max_bytes: 13,
                ..Default::default()
            },
            CaptureLimits {
                max_records: 0,
                ..Default::default()
            },
        ] {
            let handle = LiveCaptureHandle::start_with_options(
                serve_flv(sample_flv()),
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    limits,
                    ..Default::default()
                },
            )
            .unwrap();
            wait_for_eof(&handle);
            assert!(matches!(
                handle.status(),
                LiveStatus::Failed(CaptureIssue::Limit { .. })
            ));
            assert!(handle.stop_and_wait(Duration::from_secs(1)).is_err());
            let session = handle.snapshot().unwrap();
            assert!(session.frames.is_empty());
            assert_eq!(session.source.len(), 13);
        }
        // Stop mid-stream and re-index the retained prefix. A limit must not
        // truncate a tag or discard a complete tag already in the pending batch.
        let bytes = sample_flv();
        let handle = LiveCaptureHandle::start_with_options(
            serve_flv(bytes.clone()),
            CaptureOptions {
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                limits: CaptureLimits {
                    max_records: 8,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        wait_for_eof(&handle);
        assert!(matches!(
            handle.status(),
            LiveStatus::Failed(CaptureIssue::Limit { .. })
        ));
        let prefix = handle.snapshot().unwrap();
        assert!(!prefix.frames.is_empty());
        assert!(prefix.source.len() < bytes.len());
        let retained = prefix.source.slice_bytes(0..prefix.source.len()).unwrap();
        let reparsed = analyzer_inputs::Inputs::from_bytes("retained.flv", retained, None).unwrap();
        assert_eq!(prefix.frames, reparsed.frames);
        assert_eq!(
            prefix.frames.last().unwrap().byte_range.end + 4,
            prefix.source.len()
        );
    }

    #[test]
    fn published_flv_chunks_are_shared_without_mutating_old_headers_or_offsets() {
        let bytes = sample_flv();
        let parsed = analyzer_inputs::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let mut acc =
            accumulator::LiveSessionAccumulator::new("live", analyzer_inputs::formats::FLV);
        let push_tag = |acc: &mut accumulator::LiveSessionAccumulator, index: usize| {
            let packet = &parsed.packets[index];
            let payload = bytes.slice(packet.byte_range.clone());
            acc.push_tap_event(
                Instant::now(),
                TapEvent::TransportUnit {
                    id: TapUnitId(index as u64),
                    direction: TapDir::Rx,
                    kind: TapTransportKind::FlvTag {
                        tag_type: payload[0],
                        timestamp_ms: 0,
                        stream_id: 0,
                    },
                    payload,
                },
            );
        };
        push_tag(&mut acc, 0); // script
        push_tag(&mut acc, 1); // video
        let old = acc.snapshot().unwrap();
        let video = old.frames[1].byte_range.clone();
        let old_video = old.source.slice_bytes(video.clone()).unwrap();
        for i in 2..parsed.packets.len() {
            push_tag(&mut acc, i);
        }
        let new = acc.snapshot().unwrap();
        assert_eq!(new.append_base_revision(), Some(old.revision));
        assert_eq!(old.source.len(), video.end + 4);
        assert_eq!(old.source.as_slice()[4], 1);
        assert_eq!(
            new.source.slice_bytes(video).unwrap().as_ptr(),
            old_video.as_ptr()
        );
        assert_eq!(new.source.as_slice(), bytes.as_ref());
        assert_eq!(new.frames, parsed.frames);
        assert!(old.frames.iter().eq(new.frames.iter().take(2)));
    }

    #[test]
    fn credentials_are_not_displayed_even_with_ipv6_or_an_invalid_url() {
        assert_eq!(
            redact_url(
                "rtsp://viewer:auth-secret@[::1]:8554/path-secret?token=query-secret#fragment"
            ),
            "rtsp://[::1]:8554"
        );
        let err = resolve_protocol("bad secret", None).unwrap_err();
        assert!(!err.to_string().contains("secret"));
        assert!(yams_diagnostics::find_source::<url::ParseError>(&err).is_some());
        let err = resolve_protocol("secret://example.org/private", None).unwrap_err();
        assert!(matches!(err, LiveCaptureError::UnsupportedScheme));
        assert!(!format!("{err:?} {}", err.public_message()).contains("secret"));
        let err = resolve_protocol("https://user:secret@example.org/private", None).unwrap_err();
        assert!(matches!(err, LiveCaptureError::ProtocolRequired));
        assert!(!format!("{err:?} {}", err.public_message()).contains("secret"));
        let err = resolve_protocol(
            "secret://user:secret@example.org/private",
            Some(analyzer_inputs::protocols::HTTP_FLV),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            LiveCaptureError::ProtocolSchemeMismatch {
                protocol: analyzer_inputs::protocols::HTTP_FLV
            }
        ));
        assert!(!format!("{err:?} {}", err.public_message()).contains("secret"));
        assert!(!redact_url("bad secret").contains("secret"));
    }

    #[test]
    fn http_heads_keep_exact_bytes_only_in_the_local_inspector() {
        let mut acc =
            accumulator::LiveSessionAccumulator::new("stream", analyzer_inputs::formats::FLV);
        let now = Instant::now();
        let heads = [
            (
                TapDir::Tx,
                None,
                HttpPartKind::Request,
                "GET /stream?sig=secret HTTP/1.1\r\nCookie: secret\r\nAuthorization: Bearer secret\r\n\r\n",
            ),
            (
                TapDir::Rx,
                Some(200),
                HttpPartKind::Response,
                "HTTP/1.1 200 secret\r\nSet-Cookie: secret\r\nX-Custom:   secret  \r\nContent-Type: video/x-flv; boundary=secret\r\nContent-Length: 17\r\n\r\n",
            ),
        ];
        for (direction, status_code, _, head) in heads {
            acc.push_tap_event(
                now,
                TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction,
                    status_code,
                    raw_head: Bytes::from_static(head.as_bytes()),
                }),
            );
        }
        let session = acc.snapshot().unwrap();
        assert_eq!(session.source.len(), 13);
        assert!(session.transport[0].summary.contains("GET"));
        assert!(session.transport[1].summary.contains("200"));
        assert!(!format!("{:?}", session.transport).contains("secret"));
        for (event, (_, _, kind, expected)) in session.transport.iter().zip(heads) {
            assert!(event.wire.as_ref().unwrap().media_range().is_none());
            assert!(event.no_bytes_reason().is_none());
            assert!(event.byte_range.is_empty());
            assert!(session.transport_packets(event.id).next().is_none());
            let stack = session.resolve_lineage(EntityAnchor::Transport(event.id));
            let node = stack.active_node().unwrap();
            assert_eq!(node.byte_range, 0..expected.len());
            assert!(!format!("{:?}", node.backing).contains("secret"));
            let view = inspect_lineage_node(&session, node).unwrap();
            assert!(
                matches!(view.backing, ByteBacking::Transport { kind: actual, .. } if actual == kind.wire())
            );
            assert_eq!(view.payload_kind, PayloadKind::TextUtf8);
            assert_eq!(view.raw_bytes.as_ref(), expected.as_bytes());
            assert_eq!(
                view.tree.root().unwrap().span.byte_range(),
                0..expected.len()
            );
        }
    }

    fn chunked_response(flv: &[u8]) -> Vec<u8> {
        let header = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: video/x-flv\r\nSet-Cookie: secret\r\n\r\n";
        let mut wire = header.to_vec();
        // Split four bytes into the first tag, after the 13-byte FLV preamble.
        wire.extend_from_slice(b"11;part=first\r\n");
        wire.extend_from_slice(&flv[..17]);
        wire.extend_from_slice(format!("\r\n{:X}\r\n", flv.len() - 17).as_bytes());
        wire.extend_from_slice(&flv[17..]);
        wire.extend_from_slice(b"\r\n0;done=true\r\nX-Trailer: secret\r\n\r\n");
        wire
    }

    #[test]
    fn strip_transport_spends_the_budget_only_on_complete_flv_tags() {
        let flv = sample_flv();
        let parsed = analyzer_inputs::Inputs::from_bytes("sample.flv", flv.clone(), None).unwrap();
        let exact = CaptureLimits {
            max_bytes: flv.len(),
            max_records: parsed.packets.len(),
        };
        for chunked in [false, true] {
            let serve = || {
                if chunked {
                    serve_http(chunked_response(&flv).into())
                } else {
                    serve_flv(flv.clone())
                }
            };
            let full = LiveCaptureHandle::start_with_options(
                serve(),
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    ..Default::default()
                },
            )
            .unwrap();
            wait_for_eof(&full);
            assert!(matches!(full.status(), LiveStatus::Stopped { .. }));
            let full = full.snapshot().unwrap();
            assert!(!full.transport.is_empty());

            let stripped = LiveCaptureHandle::start_with_options(
                serve(),
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    limits: exact,
                    strip_transport: true,
                    ..Default::default()
                },
            )
            .unwrap();
            wait_for_eof(&stripped);
            assert!(
                matches!(stripped.status(), LiveStatus::Stopped { bytes, packets, .. }
                if bytes == flv.len() && packets == parsed.packets.len())
            );
            let stripped = stripped.snapshot().unwrap();
            assert!(stripped.transport.is_empty());
            assert!(stripped.signaling.is_empty());
            assert_eq!(stripped.source.as_slice(), flv.as_ref());
            assert_eq!(stripped.source.as_slice(), full.source.as_slice());
            assert_eq!(stripped.frames, full.frames);
            assert_eq!(stripped.sub_units, full.sub_units);
            assert_eq!(stripped.packets.len(), full.packets.len());
            for (packet, original) in stripped.packets.iter().zip(full.packets.iter()) {
                let mut expected = original.clone();
                // Two separate connections have independent capture clocks.
                expected.arrival_us = packet.arrival_us;
                assert_eq!(packet, &expected);
            }

            let bounded = LiveCaptureHandle::start_with_options(
                serve(),
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    limits: exact,
                    ..Default::default()
                },
            )
            .unwrap();
            wait_for_eof(&bounded);
            assert!(matches!(
                bounded.status(),
                LiveStatus::Failed(CaptureIssue::Limit { .. })
            ));
            assert!(bounded.snapshot().unwrap().source.len() < flv.len());

            let short = LiveCaptureHandle::start_with_options(
                serve(),
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    limits: CaptureLimits {
                        max_bytes: flv.len() - 1,
                        ..exact
                    },
                    strip_transport: true,
                    ..Default::default()
                },
            )
            .unwrap();
            wait_for_eof(&short);
            assert!(matches!(
                short.status(),
                LiveStatus::Failed(CaptureIssue::Limit { .. })
            ));
            let prefix = short.snapshot().unwrap();
            assert_eq!(prefix.packets.len() + 1, parsed.packets.len());
            assert_eq!(
                prefix.source.len(),
                prefix.packets.last().unwrap().byte_range.end + 4
            );
            assert_eq!(prefix.source.as_slice(), &flv[..prefix.source.len()]);
        }
    }

    #[test]
    fn http_flv_keeps_empty_aac_tag_and_uses_the_following_config() {
        // FFmpeg remuxing ADTS can send a placeholder before the real ASC.
        let mut flv = sample_flv().to_vec();
        let empty_tag = [8, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0xaf, 0, 0, 0, 0, 13];
        flv.splice(13..13, empty_tag);
        let handle = LiveCaptureHandle::start_with_options(
            serve_http(chunked_response(&flv).into()),
            CaptureOptions {
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                ..Default::default()
            },
        )
        .unwrap();
        wait_for_eof(&handle);
        handle.stop_and_wait(Duration::from_secs(1)).unwrap();
        let live = handle.snapshot().unwrap();
        assert_eq!(live.source.as_slice(), flv);
        let placeholder = &live.frames[0];
        assert_eq!(placeholder.kind, analyzer_core::FrameKind::Config);
        assert_eq!(placeholder.payload_range, 26..26);
        let track = placeholder.track_id;
        let configs = live.track_configs(track);
        assert_eq!(configs.len(), 1);
        let asc = live.frame(configs[0]).unwrap();
        assert_eq!(&flv[asc.payload_range.clone()], &[0x11, 0x90]);
        assert_eq!(live.track(track).unwrap().sample_rate, Some(48_000));
        assert!(live.frames.iter().any(|f| {
            f.track_id == track && f.kind == analyzer_core::FrameKind::Audio && f.id > asc.id
        }));
    }

    #[test]
    fn chunked_http_is_lossless_in_wire_order_even_across_flv_tag_boundaries() {
        let flv = sample_flv();
        let wire = chunked_response(&flv);
        let handle = LiveCaptureHandle::start_with_options(
            serve_http(wire.clone().into()),
            CaptureOptions {
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                ..Default::default()
            },
        )
        .unwrap();
        wait_for_eof(&handle);
        handle.stop_and_wait(Duration::from_secs(1)).unwrap();
        let session = handle.snapshot().unwrap();
        assert_eq!(session.source.as_slice(), flv.as_ref());
        let mut captured = Vec::new();
        let mut chunks = Vec::new();
        for event in &session.transport {
            let Some(http) = &event.wire else {
                continue;
            };
            if http.kind != HttpPartKind::Request.wire() {
                captured.extend_from_slice(&http.bytes);
            }
            if http.kind == HttpPartKind::Chunk.wire() {
                chunks.push((event.id, http));
            }
        }
        assert_eq!(captured, wire);
        assert_eq!(chunks.len(), 3);
        let (first, http) = chunks[0];
        assert_eq!(&http.bytes[http.data_range.clone()], &flv[..17]);
        assert_eq!(http.media_range(), Some(13..17));
        assert!(
            session
                .transport_packet_ranges(first)
                .eq(std::iter::once(0..1))
        );
        let packet = session.transport_packets(first).next().unwrap();
        let first_part = http.packet_overlap(packet).unwrap();
        assert_eq!(http.media_offset(first_part.start), Some(13));
        assert_eq!(http.media_offset(first_part.end), None);
        let (second, http2) = chunks[1];
        assert!(
            session
                .transport_packet_ranges(second)
                .eq(std::iter::once(0..session.packets.len()))
        );
        let second_part = http2.packet_overlap(packet).unwrap();
        assert_eq!(http2.media_offset(second_part.start), Some(17));
        assert_eq!(
            [&http.bytes[first_part], &http2.bytes[second_part]].concat(),
            &flv[packet.byte_range.clone()]
        );
        assert_eq!(
            chunks[2].1.bytes.as_ref(),
            b"0;done=true\r\nX-Trailer: secret\r\n\r\n"
        );
        assert!(chunks[2].1.data_range.is_empty());
        assert!(chunks[2].1.media_range().is_none());
        assert!(!format!("{:?}", session.transport).contains("secret"));
    }

    #[test]
    fn chunk_fragments_are_published_once_after_the_delimiter() {
        let mut acc =
            accumulator::LiveSessionAccumulator::new("stream", analyzer_inputs::formats::FLV);
        let now = Instant::now();
        acc.push_http_body(
            now,
            HttpBodyKind::ChunkSize { size: 5 },
            Bytes::from_static(b"5\r\n"),
        );
        acc.push_http_body(now, HttpBodyKind::ChunkData, Bytes::from_static(b"ab"));
        let prefix = acc.snapshot().unwrap();
        acc.push_http_body(now, HttpBodyKind::ChunkData, Bytes::from_static(b"cde"));
        assert!(acc.snapshot().unwrap().transport.is_empty());
        acc.push_http_body(
            now,
            HttpBodyKind::ChunkDelimiter,
            Bytes::from_static(b"\r\n"),
        );
        let complete = acc.snapshot().unwrap();
        acc.push_http_body(
            now,
            HttpBodyKind::ChunkSize { size: 0 },
            Bytes::from_static(b"0\r\n"),
        );
        acc.push_http_body(now, HttpBodyKind::Trailers, Bytes::from_static(b"\r\n"));
        let session = acc.snapshot().unwrap();
        assert!(prefix.transport.is_empty());
        assert_eq!(complete.transport.len(), 1);
        assert_eq!(session.transport.len(), 2);
        assert_eq!(session.transport[0], complete.transport[0]);
        assert_eq!(session.transport[0].summary, "Chunk #1 · 5 B");
        assert_eq!(
            session.transport[0].wire.as_ref().unwrap().chunk_number,
            Some(1)
        );
        assert_eq!(session.transport[1].summary, "Last chunk #2 · 0 B");
        let event = &session.transport[0];
        let lineage = session.resolve_lineage(EntityAnchor::Transport(event.id));
        let view = inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
        assert_eq!(view.payload_kind, PayloadKind::Binary);
        assert_eq!(view.raw_bytes.as_ref(), b"5\r\nabcde\r\n");
        assert_eq!(
            view.tree
                .find_by_path("chunk_data")
                .unwrap()
                .span
                .byte_range(),
            3..8
        );
        assert_eq!(
            view.tree
                .find_by_path("chunk_delimiter")
                .unwrap()
                .span
                .byte_range(),
            8..10
        );
    }

    #[test]
    fn extended_preamble_split_across_chunks_maps_only_the_final_response() {
        let flv = sample_flv();
        let mut acc =
            accumulator::LiveSessionAccumulator::new("stream", analyzer_inputs::formats::FLV);
        let now = Instant::now();
        let response = |status| {
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(status),
                raw_head: Bytes::from(format!("HTTP/1.1 {status} Response\r\n\r\n")),
            })
        };
        acc.push_tap_event(now, response(302));
        acc.push_http_body(now, HttpBodyKind::Body, flv.clone());
        acc.push_tap_event(now, response(200));
        let mut wire = flv[..5].to_vec();
        wire.extend_from_slice(&14u32.to_be_bytes());
        wire.extend_from_slice(b"extra");
        wire.extend_from_slice(&flv[9..]);
        for slice in [&wire[..7], &wire[7..20], &wire[20..]] {
            acc.push_http_body(
                now,
                HttpBodyKind::ChunkSize { size: slice.len() },
                Bytes::from(format!("{:x}\r\n", slice.len())),
            );
            acc.push_http_body(now, HttpBodyKind::ChunkData, Bytes::copy_from_slice(slice));
            acc.push_http_body(
                now,
                HttpBodyKind::ChunkDelimiter,
                Bytes::from_static(b"\r\n"),
            );
        }
        let before = acc.snapshot().unwrap();
        let crossing = &before.transport[4];
        let http = crossing.wire.as_ref().unwrap();
        assert!(
            before.transport[1]
                .wire
                .as_ref()
                .unwrap()
                .media_range()
                .is_none()
        );
        assert!(
            before.transport[3]
                .wire
                .as_ref()
                .unwrap()
                .media_range()
                .is_none()
        );
        assert_eq!(http.media_range(), Some(13..15));
        assert_eq!(http.media_offset(http.data_range.end - 3), None);
        assert_eq!(http.media_offset(http.data_range.end - 2), Some(13));
        assert_eq!(
            before.transport[5].wire.as_ref().unwrap().media_range(),
            Some(15..flv.len())
        );
        assert!(before.transport_packets(crossing.id).next().is_none());
        let parsed = analyzer_inputs::Inputs::from_bytes("demo.flv", flv.clone(), None).unwrap();
        let tag = flv.slice(parsed.packets[0].byte_range.clone());
        acc.push_tap_event(
            now,
            TapEvent::TransportUnit {
                id: TapUnitId(0),
                direction: TapDir::Rx,
                kind: TapTransportKind::FlvTag {
                    tag_type: tag[0],
                    timestamp_ms: 0,
                    stream_id: 0,
                },
                payload: tag,
            },
        );
        let after = acc.snapshot().unwrap();
        assert!(before.transport_packets(crossing.id).next().is_none());
        assert_eq!(
            after.transport_packets(crossing.id).next().unwrap().id,
            PacketId(0)
        );
        assert_eq!(
            after
                .transport_packets(before.transport[5].id)
                .next()
                .unwrap()
                .id,
            PacketId(0)
        );
        assert!(
            after
                .transport_packets(before.transport[1].id)
                .next()
                .is_none()
        );
    }

    #[test]
    fn failed_http_response_heads_keep_only_received_headers_in_full_capture() {
        const INTERIM: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
        let cases: &[(&[u8], &[u8])] = &[
            (b"HTTP/1.1 200 OK\r\nSet-Cookie: secret\r", b""),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: secret\r\n\r\n",
                b"BODY",
            ),
            (b"HTTP/1.1 200 OK\nX: secret\n\n", b"BODY"),
            (b"HTTP/1.1 200 OK\r\nsecret\r\n\r\n", b"BODY"),
            (b"", b""),
        ];
        for &(failed, extra) in cases {
            let response = Bytes::from([INTERIM, failed, extra].concat());
            for strip_transport in [false, true] {
                let handle = LiveCaptureHandle::start_with_options(
                    serve_http(response.clone()),
                    CaptureOptions {
                        protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                        strip_transport,
                        ..Default::default()
                    },
                )
                .unwrap();
                wait_for_eof(&handle);
                assert!(matches!(handle.status(), LiveStatus::Failed(_)));
                let error = handle.stop_and_wait(Duration::from_secs(1)).unwrap_err();
                let message = format!("{error:?} {}", error.public_message());
                assert!(message.contains("CaptureFailure::HttpFlv"), "{message}");
                assert!(!message.contains("secret"), "{message}");
                let session = handle.snapshot().unwrap();
                assert!(session.packets.is_empty());
                if strip_transport {
                    assert!(session.transport.is_empty());
                    continue;
                }
                let mut records = session
                    .transport
                    .iter()
                    .filter_map(|event| event.wire.as_ref());
                assert_eq!(records.next().unwrap().kind, HttpPartKind::Request.wire());
                assert_eq!(records.next().unwrap().bytes.as_ref(), INTERIM);
                if !failed.is_empty() {
                    let record = records.next().unwrap();
                    assert_eq!(record.kind, HttpPartKind::Response.wire());
                    assert_eq!(record.bytes.as_ref(), failed);
                    assert!(record.media_range().is_none());
                }
                assert!(records.next().is_none());
                assert!(!format!("{:?}", session.transport).contains("secret"));
                assert!(!export_doctor_json(&session).unwrap().contains("secret"));
            }
        }
    }

    #[test]
    fn terminal_chunk_retains_only_observed_bytes_and_reports_truncation() {
        for partial in ["4;ext", "4\r\nFL", "4\r\nFLV\x01\r", "0\r\nX-Key: value\r"] {
            let response =
                format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{partial}");
            let handle = LiveCaptureHandle::start_with_options(
                serve_http(response.into()),
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    ..Default::default()
                },
            )
            .unwrap();
            wait_for_eof(&handle);
            assert!(matches!(handle.status(), LiveStatus::Failed(_)));
            let session = handle.snapshot().unwrap();
            let event = session.transport.last().unwrap();
            let http = event.wire.as_ref().unwrap();
            assert_eq!(http.kind, HttpPartKind::Chunk.wire());
            assert_eq!(http.bytes.as_ref(), partial.as_bytes());
            assert!(event.summary.contains("truncated") || event.summary.contains("incomplete"));
            let lineage = session.resolve_lineage(EntityAnchor::Transport(event.id));
            let view = inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_some());
            assert!(
                handle
                    .snapshot_if_changed(session.revision)
                    .unwrap()
                    .is_none()
            );
        }

        let mut acc =
            accumulator::LiveSessionAccumulator::new("stream", analyzer_inputs::formats::FLV);
        let now = Instant::now();
        let size_line = format!("{:X}\r\n", usize::MAX);
        acc.push_http_body(
            now,
            HttpBodyKind::ChunkSize { size: usize::MAX },
            Bytes::from(size_line.clone()),
        );
        acc.push_http_body(now, HttpBodyKind::ChunkData, Bytes::from_static(b"ab"));
        assert!(acc.snapshot().unwrap().transport.is_empty());
        assert!(acc.finish_http());
        assert!(!acc.finish_http());
        let session = acc.snapshot().unwrap();
        let record = session.transport[0].wire.as_ref().unwrap();
        assert_eq!(record.data_range, size_line.len()..size_line.len() + 2);
        assert_eq!(&record.bytes[record.data_range.clone()], b"ab");
    }

    #[test]
    fn connection_state_is_transport_but_rtmp_and_stun_messages_are_signaling() {
        let mut acc = accumulator::LiveSessionAccumulator::new("stream", InputFormat::UNKNOWN);
        let now = Instant::now();
        acc.push_tap_event(
            now,
            TapEvent::Handshake(TapHandshakeEvent::TcpConnected {
                local_addr: "127.0.0.1:1234".parse().unwrap(),
                peer_addr: "127.0.0.1:1935".parse().unwrap(),
                duration: Duration::from_millis(1),
            }),
        );
        let raw = Bytes::from_static(b"\x03");
        acc.push_tap_event(
            now,
            TapEvent::Handshake(TapHandshakeEvent::RtmpHandshake {
                step: "S0",
                direction: TapDir::Rx,
                raw: raw.clone(),
            }),
        );
        acc.push_tap_event(
            now,
            TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
                protocol_version: "1.3",
                cipher_suite: "TLS_AES_128_GCM_SHA256",
                alpn: None,
                peer_certs_der: Vec::new(),
            }),
        );
        let stun = Bytes::from_static(b"\x00\x01\x00\x00\x21\x12\xa4\x42abcdefghijkl");
        acc.push_tap_event(
            now,
            TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                tx_id: *b"abcdefghijkl",
                direction: TapDir::Tx,
                peer_addr: "127.0.0.1:3478".parse().unwrap(),
                is_retransmit: false,
                rtt: None,
                raw: stun.clone(),
            }),
        );
        let session = acc.snapshot().unwrap();
        assert_eq!(session.transport.len(), 2);
        assert_eq!(session.signaling.len(), 2);
        for (event, protocol) in session.transport.iter().zip(["TCP", "TLS"]) {
            assert_eq!(event.protocol, protocol);
            assert!(
                event
                    .no_bytes_reason()
                    .unwrap()
                    .contains("Connection metadata")
            );
            assert!(
                session
                    .resolve_lineage(EntityAnchor::Transport(event.id))
                    .active_node()
                    .is_none()
            );
        }
        for (event, (protocol, bytes)) in session
            .signaling
            .iter()
            .zip([("RTMP", raw), ("STUN", stun)])
        {
            assert_eq!(event.protocol, protocol);
            assert!(event.no_bytes_reason().is_none());
            let stack = session.resolve_lineage(EntityAnchor::Signaling(event.id));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert!(matches!(view.backing, ByteBacking::StreamSlice { .. }));
            assert_eq!(view.raw_bytes, bytes);
        }
    }

    #[test]
    fn moqt_control_and_catalog_have_only_local_inspection_bytes() {
        let mut acc = accumulator::LiveSessionAccumulator::new("live", InputFormat::UNKNOWN);
        let now = Instant::now();
        for (stream_id, direction, raw) in [
            (2, TapDir::Tx, &b"\xaf\x00\x0a\x01\x08/PRIVATE"[..]),
            (0, TapDir::Rx, &b"\x04\x02\x02\x00"[..]),
            (0, TapDir::Tx, &b"\x1e\x07PRIVATE"[..]),
        ] {
            acc.push_tap_event(
                now,
                TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                    stream_id,
                    direction,
                    msg_kind: "PRIVATE",
                    raw_bytes: Bytes::from_static(raw),
                }),
            );
        }
        let catalog = r#"{"version":"draft-02","tracks":[{"name":"PRIVATE","packaging":"loc","isLive":true}]}"#;
        acc.push_tap_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                direction: TapDir::Tx,
                namespace: "PRIVATE".into(),
                raw_json: Bytes::from_static(catalog.as_bytes()),
            }),
        );
        let session = acc.snapshot().unwrap();
        assert_eq!(session.source.len(), 0);
        assert_eq!(session.signaling.len(), 4);
        assert_eq!(session.signaling[3].direction, "Tx");
        assert!(!format!("{:?}", session.signaling).contains("PRIVATE"));
        assert!(matches!(
            analyzer_app::project_stage_data(
                Default::default(),
                &session,
                EntityAnchor::Signaling(session.signaling[0].id)
            ),
            analyzer_app::StageDataKind::Signaling {
                direction: analyzer_app::SignalingDirection::ClientToServer,
                preview: None,
                ..
            }
        ));
        for (index, name, expected, kind) in [
            (
                0,
                "SETUP",
                &b"\xaf\x00\x0a\x01\x08/xxxxxxx"[..],
                PayloadKind::Binary,
            ),
            (
                1,
                "SUBSCRIBE_OK",
                &b"\x04\x02\x02\x00"[..],
                PayloadKind::Binary,
            ),
            (3, "MSF", catalog.as_bytes(), PayloadKind::TextUtf8),
        ] {
            let event = &session.signaling[index];
            assert!(event.summary.contains(name), "{}", event.summary);
            assert!(event.byte_range.is_empty());
            assert!(event.no_bytes_reason().is_none());
            let stack = session.resolve_lineage(EntityAnchor::Signaling(event.id));
            let node = stack.active_node().unwrap();
            assert_eq!(node.byte_range, 0..expected.len());
            let view = inspect_lineage_node(&session, node).unwrap();
            assert!(matches!(view.backing, ByteBacking::Redacted { .. }));
            assert_eq!(view.error_message, None);
            assert_eq!(view.payload_kind, kind);
            assert_eq!(view.raw_bytes.as_ref(), expected);
            if index == 3 {
                assert_eq!(view.target, analyzer_inputs::targets::MSF_CATALOG);
                let name = view.tree.find_by_path("tracks.item[0].name").unwrap();
                assert_eq!(&view.raw_bytes[name.span.byte_range()], br#""PRIVATE""#);
                assert!(!format!("{:?}", view.tree).contains("PRIVATE"));
            }
            assert!(
                view.tree
                    .find_by_path(if index == 3 {
                        "version"
                    } else {
                        "message_length"
                    })
                    .is_some()
            );
        }
        let withheld = &session.signaling[2];
        assert!(withheld.no_bytes_reason().is_some());
        assert!(
            session
                .resolve_lineage(EntityAnchor::Signaling(withheld.id))
                .active_node()
                .is_none()
        );
        assert_eq!(session.signaling_text(session.signaling[0].id), None);
        assert_eq!(
            session.signaling_text(session.signaling[3].id),
            Some(catalog)
        );
    }

    #[test]
    fn signaling_metadata_omits_sdp_catalog_and_unrecognized_command_text() {
        let mut acc = accumulator::LiveSessionAccumulator::new("capture", InputFormat::UNKNOWN);
        let sdp = "v=0\r\ns=PRIVATE\r\n";
        let catalog = r#"{"name":"PRIVATE"}"#;
        for event in [
            TapSignalingEvent::Sdp {
                kind: "answer",
                direction: TapDir::Rx,
                sdp_text: sdp.into(),
            },
            TapSignalingEvent::MsfCatalog {
                direction: TapDir::Rx,
                namespace: "PRIVATE".into(),
                raw_json: Bytes::from_static(catalog.as_bytes()),
            },
            TapSignalingEvent::RtmpAmfCommand {
                direction: TapDir::Rx,
                csid: 6,
                msid: 1,
                amf_version: 0,
                name: "PRIVATE".into(),
                transaction_id: 7.0,
                raw_payload: Bytes::from_static(b"PRIVATE"),
            },
        ] {
            acc.push_tap_event(Instant::now(), TapEvent::Signaling(event));
        }
        let session = acc.snapshot().unwrap();
        assert_eq!(session.signaling_text(session.signaling[0].id), Some(sdp));
        // Invalid input cannot be mistaken for an inspected MSF-02 snapshot.
        assert_eq!(session.signaling_text(session.signaling[1].id), None);
        assert!(session.signaling[1].no_bytes_reason().is_some());
        assert_eq!(session.signaling_text(session.signaling[2].id), None);
        assert!(!format!("{:?}", session.signaling).contains("PRIVATE"));
    }

    #[test]
    fn control_requests_do_not_retain_stream_keys_or_authorization() {
        let mut acc = accumulator::LiveSessionAccumulator::new(
            "rtsp://viewer:secret@example.com/signed-secret",
            analyzer_inputs::formats::RTSP,
        );
        let now = Instant::now();
        acc.push_tap_event(now, TapEvent::Signaling(TapSignalingEvent::RtspControl {
            direction: TapDir::Tx,
            summary: "DESCRIBE rtsp://example.com/secret".into(),
            raw_bytes: Bytes::from_static(b"DESCRIBE rtsp://example.com/secret RTSP/1.0\r\nCSeq: 28\r\nAuthorization: Basic secret\r\n\r\n"),
        }));
        let mut command = chunk(2);
        if let TapEvent::TransportUnit {
            direction,
            kind: TapTransportKind::RtmpChunk { msg_type_id, .. },
            payload,
            ..
        } = &mut command
        {
            *direction = TapDir::Tx;
            *msg_type_id = 20;
            *payload = Bytes::from_static(b"secret");
        }
        acc.push_tap_event(now, command);
        acc.push_tap_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::RtmpAmfCommand {
                direction: TapDir::Tx,
                csid: 6,
                msid: 1,
                amf_version: 0,
                name: "play".into(),
                transaction_id: 1.0,
                raw_payload: Bytes::from_static(b"secret"),
            }),
        );
        let session = acc.snapshot().unwrap();
        assert_eq!(session.signaling[0].summary, "DESCRIBE (CSeq=28)");
        assert_eq!(
            session.signaling[0].redacted_transcript(),
            Some("DESCRIBE [redacted] RTSP/1.0\nCSeq: 28")
        );
        assert_eq!(
            session.signaling[1].evidence,
            analyzer_core::SignalingEvidence::Withheld
        );
        let mut event = session.signaling[0].clone();
        event.protocol = "custom-control".into();
        assert_eq!(
            event.redacted_transcript(),
            session.signaling[0].redacted_transcript()
        );
        assert!(!format!("{event:?}").contains("CSeq: 28"));
        event.byte_range = 0..1;
        assert!(event.redacted_transcript().is_none());
        assert!(event.no_bytes_reason().is_none());
        assert!(
            session.signaling[1]
                .no_bytes_reason()
                .unwrap()
                .contains("omitted")
        );
        assert!(!format!("{:?}", session.signaling).contains("secret"));
        assert_eq!(session.source.as_slice(), &[0xc6]);
        assert_eq!(session.name, "rtsp://example.com");
    }

    #[test]
    fn freezing_publication_keeps_receiving_and_a_frozen_stop_drains_the_tail() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let bytes = sample_flv();
        let expected =
            analyzer_inputs::Inputs::from_bytes("expected.flv", bytes.clone(), None).unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stream.flv", server.local_addr().unwrap());
        let handle = LiveCaptureHandle::start_with_options(
            url,
            CaptureOptions {
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                ..Default::default()
            },
        )
        .unwrap();
        server.set_nonblocking(true).unwrap();
        let timeout = Duration::from_secs(5);
        let start = Instant::now();
        let mut socket = loop {
            match server.accept() {
                Ok((socket, _)) => break socket,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && start.elapsed() < timeout =>
                {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("Cannot accept the local HTTP request: {e}"),
            }
        };
        // Only accept() is polled. On macOS the accepted stream can inherit
        // O_NONBLOCK and reject read() before the client sends the request.
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(timeout)).unwrap();
        socket.set_write_timeout(Some(timeout)).unwrap();
        let mut request = [0; 1024];
        assert!(socket.read(&mut request).unwrap() > 0);
        // Keep the connection open while testing an explicit stop.
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nConnection: close\r\n\r\n")
            .unwrap();
        let received = |count: usize| {
            let start = Instant::now();
            loop {
                let status = handle.status();
                if matches!(status,LiveStatus::Streaming{frames,..}|LiveStatus::Paused{frames,..} if frames>=count)
                {
                    break;
                }
                assert!(
                    !status.is_terminal() && start.elapsed() < timeout,
                    "waiting for {count}: {status:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let part1 = expected.frames[3].byte_range.end + 4;
        let part2 = expected.frames[6].byte_range.end + 4;
        socket.write_all(&bytes[..part1]).unwrap();
        received(4);
        let (at, prefix) = handle.snapshot_if_changed(0).unwrap().unwrap();
        let usage = handle.usage();
        assert_eq!(prefix.frames.len(), 4);
        handle.set_paused(true);
        socket.write_all(&bytes[part1..part2]).unwrap();
        received(7);
        assert!(handle.usage().bytes > usage.bytes);
        assert!(handle.usage().records > usage.records);
        assert!(handle.snapshot_if_changed(at).unwrap().is_none());
        handle.set_paused(false);
        let (at, next) = handle.snapshot_if_changed(at).unwrap().unwrap();
        assert_eq!(next.frames.len(), 7);
        handle.set_paused(true);
        socket.write_all(&bytes[part2..]).unwrap();
        received(expected.frames.len());
        assert!(handle.snapshot_if_changed(at).unwrap().is_none());
        handle.stop_and_wait(timeout).unwrap();
        let (_, final_snapshot) = handle.snapshot_if_changed(at).unwrap().unwrap();
        assert_eq!(final_snapshot.frames.len(), expected.frames.len());
        assert_eq!(final_snapshot.source.as_slice(), &bytes[..]);
        assert_eq!(prefix.frames.len(), 4);
        assert_eq!(prefix.source.len(), part1);
    }

    #[test]
    fn interrupted_connection_stops_without_waiting_for_a_response() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let handle = LiveCaptureHandle::start_with_options(
            format!("http://{}/held.flv", listener.local_addr().unwrap()),
            CaptureOptions {
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                ..Default::default()
            },
        )
        .unwrap();
        handle.set_paused(true);
        assert!(handle.snapshot_if_changed(0).unwrap().is_none());
        handle.set_paused(false);
        assert!(handle.snapshot_if_changed(0).unwrap().is_some());
        handle.stop_and_wait(Duration::from_secs(2)).unwrap();
        assert!(matches!(handle.status(), LiveStatus::Stopped { .. }));
    }

    // One libvpx black 16x16 keyframe. The lineage tests need a clean
    // independently decodable sample before injecting transport loss.
    const VP8_KEY: &[u8] = &[
        0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85,
        0x88, 0x85, 0x84, 0x88, 0x02, 0x02, 0x00, 0x0c, 0x0d, 0x60, 0x00, 0xfe, 0xff, 0xab, 0x50,
        0x80,
    ];

    pub(super) fn media(seq: u64) -> SequencedMediaFrame {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
        };
        SequencedMediaFrame {
            frame_seq: seq,
            received_at: Instant::now(),
            frame: media_core::MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(seq * 1_500_000),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(VP8_KEY),
                },
            },
        }
    }

    #[test]
    fn only_multivideo_rtsp_layers_split_the_live_video_track() {
        for (format, layers) in [
            (analyzer_inputs::formats::RTSP, [None, None]),
            (InputFormat::UNKNOWN, [Some("low"), Some("high")]),
        ] {
            let mut acc = accumulator::LiveSessionAccumulator::new("live", format);
            for (seq, layer) in layers.into_iter().enumerate() {
                let mut item = media(seq as u64);
                item.frame = item.frame.with_video_layer(layer.map(str::to_owned));
                acc.push_media_frame(item);
            }
            let session = acc.snapshot().unwrap();
            assert_eq!(session.tracks.len(), 1);
            assert_eq!(session.frames[0].gop_index, 1);
            assert_eq!(session.frames[1].gop_index, 2);
        }
    }

    fn chunk(id: u64) -> TapEvent {
        TapEvent::TransportUnit {
            id: TapUnitId(id),
            direction: TapDir::Rx,
            kind: TapTransportKind::RtmpChunk {
                csid: 6,
                msid: 1,
                msg_type_id: 9,
                timestamp: 0,
                fmt: 3,
                raw_header: Bytes::from_static(&[0xc6]),
            },
            payload: Bytes::from_static(&[1, 2, 3]),
        }
    }

    fn lineage(seq: u64, units: &[u64], missing: u16) -> TapEvent {
        TapEvent::Qos(TapQosEvent::FrameLineage {
            frame_seq: seq,
            source: None,
            units: units.iter().copied().map(TapUnitId).collect(),
            missing_fragments: missing,
            is_keyframe: true,
        })
    }

    #[test]
    fn moq_object_preserves_delivery_identity_and_exact_loc_bytes() {
        let mut acc = accumulator::LiveSessionAccumulator::new("live", InputFormat::UNKNOWN);
        let now = Instant::now();
        let loc = Bytes::from_static(&[8, 0xcf, 0x42, 0x40, 8, 0x80, 1]);
        for (id, delivery, object_id, loc_header) in [
            (
                10,
                TapMoqDelivery::Fetch {
                    subgroup_id: Some(0),
                },
                u64::MAX,
                loc.clone(),
            ),
            (
                11,
                TapMoqDelivery::Datagram {
                    track_alias: u64::MAX,
                },
                5,
                Bytes::new(),
            ),
            (
                12,
                TapMoqDelivery::Fetch { subgroup_id: None },
                6,
                Bytes::new(),
            ),
            (
                13,
                TapMoqDelivery::Fill {
                    subscription_id: 2,
                    subgroup_id: None,
                },
                7,
                Bytes::new(),
            ),
            (
                14,
                TapMoqDelivery::Fill {
                    subscription_id: 2,
                    subgroup_id: Some(1),
                },
                8,
                Bytes::new(),
            ),
            (
                15,
                TapMoqDelivery::Subgroup {
                    track_alias: 4,
                    subgroup_id: 2,
                },
                9,
                Bytes::new(),
            ),
        ] {
            acc.push_tap_event(
                now,
                TapEvent::TransportUnit {
                    id: TapUnitId(id),
                    direction: TapDir::Rx,
                    kind: TapTransportKind::MoqObject {
                        request_id: u64::MAX - 1,
                        delivery,
                        group_id: 6,
                        object_id,
                        status: 0,
                        loc_header,
                    },
                    payload: Bytes::from_static(&[1, 2, 3]),
                },
            );
        }
        acc.push_media_frame(media(11));
        acc.push_tap_event(now, lineage(11, &[10], 0));
        let session = acc.snapshot().unwrap();
        assert_eq!(session.packets.len(), 6);
        assert_eq!(session.packets[0].frame_id, Some(FrameId(0)));
        assert_eq!(session.frames[0].packet_ids, [PacketId(0)]);
        assert_eq!(session.packets[0].seq, None);
        assert_eq!(session.packets[1].seq, Some(5));
        assert_eq!(session.packets[0].byte_range, 0..3);
        assert_eq!(session.packets[1].byte_range, 3..6);
        assert!(session.packets[0].summary.contains(
            "request=18446744073709551614 FETCH group=6 subgroup=0 object=18446744073709551615"
        ));
        assert!(
            session.packets[1]
                .summary
                .contains("alias=18446744073709551615 group=6 datagram object=5")
        );
        for (packet, expected) in session.packets.iter().skip(2).zip([
            "FETCH group=6 subgroup=none object=6",
            "request=18446744073709551614 Fill subscription=2 group=6 subgroup=none object=7",
            "Fill subscription=2 group=6 subgroup=1 object=8",
            "alias=4 group=6 subgroup=2 object=9",
        ]) {
            assert!(packet.summary.contains(expected), "{}", packet.summary);
            assert!(!packet.summary.contains("datagram"));
        }
        assert_eq!(session.transport.len(), 1);
        let event = &session.transport[0];
        assert!(event.byte_range.is_empty());
        assert_eq!(event.wire.as_ref().unwrap().media_range(), None);
        assert!(
            session
                .transport_packet_ranges(event.id)
                .eq(std::iter::once(0..1))
        );
        assert!(session.transport_packet_at(event.id, 0).is_none());
        let stack = session.resolve_lineage(EntityAnchor::Transport(event.id));
        assert_eq!(stack.active_node().unwrap().packet_id, Some(PacketId(0)));
        assert_eq!(stack.active_node().unwrap().frame_id, Some(FrameId(0)));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert!(matches!(view.backing, ByteBacking::Transport { .. }));
        assert_eq!(view.raw_bytes, loc);
        assert_eq!(view.payload_kind, PayloadKind::Binary);
        assert_eq!(view.error_message, None);
        assert_eq!(
            view.tree
                .find_by_path("properties.entry[1].value")
                .unwrap()
                .span
                .byte_range(),
            5..7,
        );
        // The byte cursor remains in LOC coordinates even when the packet
        // and the reconstructed media frame are both selected.
        let anchor = EntityAnchor::Transport(event.id);
        let (mut tab, _) = analyzer_app::SessionState::new(
            analyzer_app::SessionId(1),
            "live".into(),
            None,
            true,
            session,
        );
        tab.select_anchor(anchor, true);
        tab.select_byte_offset(5);
        assert_eq!(tab.selection.anchor, anchor);
        assert_eq!(tab.selection.selected_packet, Some(PacketId(0)));
        assert_eq!(tab.selection.selected_frame, Some(FrameId(0)));
        assert_eq!(tab.selection.selected_byte_offset, Some(5));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.raw_bytes, loc);
        assert_eq!(
            view.tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap()
                .name(),
            "value",
        );
    }

    #[test]
    fn only_pure_appends_reuse_a_previously_published_index() {
        let mut acc = accumulator::LiveSessionAccumulator::new("live", InputFormat::UNKNOWN);
        let now = Instant::now();
        acc.push_tap_event(now, chunk(10));
        let initial = acc.snapshot().unwrap();

        // A complete new frame and packet can be indexed incrementally.
        acc.push_tap_event(now, chunk(11));
        acc.push_media_frame(media(11));
        acc.push_tap_event(now, lineage(11, &[11], 0));
        let appended = acc.snapshot().unwrap();
        assert_eq!(appended.append_base_revision(), Some(initial.revision));
        assert_eq!(appended.packets[1].frame_id, Some(FrameId(0)));

        // The next frame is new, but one of its packets is already published.
        acc.push_media_frame(media(12));
        acc.push_tap_event(now, lineage(12, &[10], 0));
        let updated_packet = acc.snapshot().unwrap();
        assert_eq!(updated_packet.append_base_revision(), None);
        assert_eq!(updated_packet.packets[0].frame_id, Some(FrameId(1)));
        assert_eq!(appended.packets[0].frame_id, None);

        // An additional frame linked to an already associated packet changes its
        // extra_frame_ids, even though the original frame_id stays the same.
        acc.push_tap_event(now, lineage(13, &[10], 0));
        acc.push_media_frame(media(13));
        let shared = acc.snapshot().unwrap();
        assert_eq!(shared.append_base_revision(), None);
        assert_eq!(shared.packets[0].extra_frame_ids, [FrameId(2)]);
        assert!(updated_packet.packets[0].extra_frame_ids.is_empty());

        // A frame arrives first, and a later batch supplies only the missing packet.
        acc.push_media_frame(media(14));
        acc.push_tap_event(now, lineage(14, &[14], 0));
        let awaiting_packet = acc.snapshot().unwrap();
        assert_eq!(
            awaiting_packet.append_base_revision(),
            Some(shared.revision)
        );
        acc.push_tap_event(now, chunk(14));
        let updated_frame = acc.snapshot().unwrap();
        assert_eq!(updated_frame.append_base_revision(), None);
        assert_eq!(updated_frame.frames[3].packet_ids, [PacketId(2)]);
        assert!(awaiting_packet.frames[3].packet_ids.is_empty());
    }

    #[test]
    fn independent_captures_reuse_indexes_through_many_small_batches() {
        let mut a = accumulator::LiveSessionAccumulator::new("a", InputFormat::UNKNOWN);
        let mut b = accumulator::LiveSessionAccumulator::new("b", InputFormat::UNKNOWN);
        let first_a = a.snapshot().unwrap();
        let first_b = b.snapshot().unwrap();
        assert_ne!(first_a.source_id, first_b.source_id);
        let mut old_a = first_a;
        let mut old_b = first_b;
        let now = Instant::now();
        for i in 0..256 {
            a.push_tap_event(now, chunk(i));
            a.push_media_frame(media(i));
            a.push_tap_event(now, lineage(i, &[i], 0));
            // The other capture uses identical IDs but retains only the frame data.
            b.push_media_frame(media(i));
            let next_a = a.snapshot().unwrap();
            let next_b = b.snapshot().unwrap();
            assert_eq!(next_a.append_base_revision(), Some(old_a.revision));
            assert_eq!(next_b.append_base_revision(), Some(old_b.revision));
            assert_eq!(next_a.source_id, old_a.source_id);
            assert_eq!(next_b.source_id, old_b.source_id);
            assert_eq!(old_a.source.len(), i as usize * (4 + VP8_KEY.len()));
            assert_eq!(old_b.source.len(), i as usize * VP8_KEY.len());
            assert_eq!(next_a.frames[i as usize].packet_ids, [PacketId(i as u32)]);
            assert!(next_b.frames[i as usize].packet_ids.is_empty());
            assert_eq!(
                next_a
                    .source
                    .slice_bytes(old_a.source.len()..next_a.source.len())
                    .unwrap()
                    .as_ref(),
                [&[0xc6, 1, 2, 3][..], VP8_KEY].concat()
            );
            old_a = next_a;
            old_b = next_b;
        }
    }

    #[test]
    fn late_loss_keeps_issue_ids_and_refreshes_only_the_derived_link() {
        let rtp = |seq: u16| TapEvent::TransportUnit {
            id: TapUnitId(seq.into()),
            direction: TapDir::Rx,
            kind: TapTransportKind::Rtp {
                transport: client_utils::tap::RtpWireTransport::TcpInterleaved { channel: 0 },
                ssrc: 7,
                payload_type: 96,
                seq,
                timestamp: 90_000,
                marker: false,
                is_rtx: false,
            },
            payload: Bytes::from_static(&[1, 2, 3]),
        };
        let mut acc =
            accumulator::LiveSessionAccumulator::new("live", analyzer_inputs::formats::RTSP);
        let now = Instant::now();
        acc.push_media_frame(media(31));
        acc.push_tap_event(now, rtp(10));
        acc.push_tap_event(now, rtp(12));
        let first = acc.snapshot().unwrap();
        assert_eq!(first.diagnostics[0].code, "RTP_SEQ_GAP");
        assert_eq!(first.diagnostics[0].frame_id, None);

        // A replay adds a frame issue before the packet rule is visited again.
        acc.push_tap_event(now, lineage(31, &[11, 12], 1));
        let second = acc.snapshot().unwrap();
        assert_eq!(second.append_base_revision(), None);
        assert_eq!(second.diagnostics[0].code, "RTP_SEQ_GAP");
        assert_eq!(second.diagnostics[0].frame_id, Some(FrameId(0)));
        assert_eq!(second.diagnostics[1].code, "CORRUPTED_FRAME");
        assert_eq!(second.diagnostics[1].packet_id, Some(PacketId(1)));

        // Fragment 11 is first in frame order but last in arrival order.
        acc.push_tap_event(now, rtp(11));
        let third = acc.snapshot().unwrap();
        assert_eq!(third.append_base_revision(), None);
        assert_eq!(third.diagnostics[0].packet_id, Some(PacketId(1)));
        assert_eq!(third.diagnostics[1].packet_id, Some(PacketId(2)));
        assert_eq!(third.diagnostics[2].code, "RTP_OUT_OF_ORDER");
        for (i, issue) in third.diagnostics.iter().enumerate() {
            assert_eq!(issue.id.0 as usize, i);
        }
        assert_eq!(third.issues_for_frame(FrameId(0)).len(), 3);
        assert_eq!(second.diagnostics[1].packet_id, Some(PacketId(1)));
    }

    #[test]
    fn out_of_order_lineage_links_many_to_many_across_snapshots() {
        let (_, format) = resolve_protocol("rtmp://localhost/test", None).unwrap();
        assert_eq!(format, InputFormat::UNKNOWN);
        let mut acc = accumulator::LiveSessionAccumulator::new("live", format);
        let now = Instant::now();
        acc.push_media_frame(media(31));
        acc.push_tap_event(now, chunk(11));
        let first = acc.snapshot().unwrap();
        assert!(first.frames[0].packet_ids.is_empty());

        acc.push_tap_event(now, lineage(31, &[5, 11], 1));
        acc.push_tap_event(now, lineage(61, &[11], 0));
        acc.push_media_frame(media(61));
        acc.push_tap_event(now, chunk(5));
        let second = acc.snapshot().unwrap();
        assert_eq!(first.source_id, second.source_id);
        assert!(second.revision > first.revision);
        assert_eq!(second.frame_time(FrameId(0)).unwrap().micros(), 46_500);
        assert_eq!(first.source.len(), 4 + VP8_KEY.len());
        assert!(first.frames[0].packet_ids.is_empty());
        assert_eq!(first.packets[0].frame_id, None);
        assert_eq!(second.frames[0].packet_ids, [PacketId(1), PacketId(0)]);
        assert_eq!(second.frames[1].packet_ids, [PacketId(0)]);
        assert!(second.frames[0].is_corrupted);
        assert!(second.has_frame_issue(FrameId(0)));
        assert_eq!(
            second.packets[0].all_frame_ids().collect::<Vec<_>>(),
            [FrameId(0), FrameId(1)]
        );
        assert_eq!(second.packets[1].frame_id, Some(FrameId(0)));
        assert_eq!(
            second
                .source
                .slice(second.packets[0].byte_range.clone())
                .unwrap(),
            &[0xc6, 1, 2, 3]
        );
        assert_eq!(second.export_capability(), ExportCapability::Unavailable);
        assert!(
            export_sample_bytes(
                &second,
                ExportRange {
                    start_frame: 0,
                    end_frame: 1,
                    snap_to_gop_idr: false
                }
            )
            .is_err()
        );
        assert!(first.frames[0].packet_ids.is_empty());
        assert!(!first.frames[0].is_corrupted);
    }
}
