pub mod accumulator;
pub mod capture;
pub mod errors;

pub use capture::{CaptureLimits, LiveCaptureHandle, LiveProtocol, LiveStatus, redact_url};
pub use errors::{LiveCaptureError, LiveCaptureResult};

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use analyzer_core::{
        AnalysisSession, ExportCapability, ExportRange, FrameId, InputFormat, PacketId,
        SessionOrigin, demo, export_doctor_json, export_doctor_markdown, export_sample_bytes,
    };
    use client_utils::{
        sink::SequencedMediaFrame,
        tap::{TapDir, TapEvent, TapQosEvent, TapSignalingEvent, TapTransportKind, TapUnitId},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::bytes::Bytes;

    use super::*;

    fn sample_flv() -> Bytes {
        let demo_sess =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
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

    fn serve_flv(flv_bytes: Bytes) -> String {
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
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        flv_bytes.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&flv_bytes).await;
                    let _ = sock.shutdown().await;
                }
            });
        });

        format!("http://127.0.0.1:{port}/secret-stream.flv?key=signed-secret")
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
    fn live_httpflv_export_round_trips_and_redacts_credentials() {
        let bytes = sample_flv();
        let handle = LiveCaptureHandle::start(serve_flv(bytes.clone())).unwrap();
        wait_for_eof(&handle);
        handle.stop_and_wait(Duration::from_secs(1)).unwrap();
        let status = handle.status();
        let (rev, session) = handle.snapshot_if_changed(0).unwrap();
        assert_eq!(session.revision, rev);
        assert!(handle.snapshot_if_changed(rev).is_none());
        assert!(Arc::ptr_eq(
            &session,
            &handle.snapshot_if_changed(0).unwrap().1
        ));
        assert_eq!(session.origin, SessionOrigin::ReconstructedFlv);
        assert_eq!(
            session.export_capability(),
            ExportCapability::ReconstructedFlv
        );
        assert_eq!(session.source.as_slice(), bytes.as_ref());
        assert_eq!(session.name, handle.display_name());
        for public in [
            export_doctor_json(&session).unwrap(),
            export_doctor_markdown(&session),
            format!("{:?}", session.signaling),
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
        let parsed = AnalysisSession::from_bytes("slice.flv", exported, None).unwrap();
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
            "expected live capture frames >= 5, got {} (status={:?}, packets={}, signaling={})",
            session.summary.frame_count,
            status,
            session.packets.len(),
            session.signaling.len(),
        );
        assert!(
            !session.packets.is_empty(),
            "expected WireTap FLV tag packets captured"
        );
        assert!(
            !session.signaling.is_empty(),
            "expected HTTP/TCP signaling events captured"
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
            let handle =
                LiveCaptureHandle::start_with_limits(serve_flv(sample_flv()), limits).unwrap();
            wait_for_eof(&handle);
            assert!(
                matches!(handle.status(), LiveStatus::Failed(e) if e.contains("Capture limit"))
            );
            assert!(handle.stop_and_wait(Duration::from_secs(1)).is_err());
            let session = handle.snapshot();
            assert!(session.frames.is_empty());
            assert_eq!(session.source.len(), 13);
        }
        // Stop mid-stream and re-index the retained prefix. A limit must not
        // truncate a tag or discard a complete tag already in the pending batch.
        let bytes = sample_flv();
        let handle = LiveCaptureHandle::start_with_limits(
            serve_flv(bytes.clone()),
            CaptureLimits {
                max_records: 8,
                ..Default::default()
            },
        )
        .unwrap();
        wait_for_eof(&handle);
        assert!(matches!(handle.status(), LiveStatus::Failed(e) if e.contains("Capture limit")));
        let prefix = handle.snapshot();
        assert!(!prefix.frames.is_empty());
        assert!(prefix.source.len() < bytes.len());
        let retained = prefix.source.slice_bytes(0..prefix.source.len()).unwrap();
        let reparsed = AnalysisSession::from_bytes("retained.flv", retained, None).unwrap();
        assert_eq!(prefix.frames, reparsed.frames);
        assert_eq!(
            prefix.frames.last().unwrap().byte_range.end + 4,
            prefix.source.len()
        );
    }

    #[test]
    fn published_flv_chunks_are_shared_without_mutating_old_headers_or_offsets() {
        let bytes = sample_flv();
        let parsed = AnalysisSession::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let mut acc = accumulator::LiveSessionAccumulator::new("live", InputFormat::Flv);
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
        let old = acc.snapshot();
        let video = old.frames[1].byte_range.clone();
        let old_video = old.source.slice_bytes(video.clone()).unwrap();
        for i in 2..parsed.packets.len() {
            push_tag(&mut acc, i);
        }
        let new = acc.snapshot();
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
        let err = LiveProtocol::from_url("bad secret").unwrap_err();
        assert!(!err.to_string().contains("secret"));
        assert!(!redact_url("bad secret").contains("secret"));
    }

    #[test]
    fn control_requests_do_not_retain_stream_keys_or_authorization() {
        let mut acc = accumulator::LiveSessionAccumulator::new(
            "rtsp://viewer:secret@example.com/signed-secret",
            InputFormat::Rtsp,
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
        let session = acc.snapshot();
        assert_eq!(session.signaling[0].summary, "DESCRIBE (CSeq=28)");
        assert!(!format!("{:?}", session.signaling).contains("secret"));
        assert_eq!(session.source.as_slice(), &[0xc6]);
        assert_eq!(session.name, "rtsp://example.com");
    }

    #[test]
    fn interrupted_connection_stops_without_waiting_for_a_response() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let handle = LiveCaptureHandle::start(format!(
            "http://{}/held.flv",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        handle.set_paused(true);
        assert!(handle.snapshot_if_changed(0).is_none());
        handle.set_paused(false);
        assert!(handle.snapshot_if_changed(0).is_some());
        handle.stop_and_wait(Duration::from_secs(2)).unwrap();
        assert!(matches!(handle.status(), LiveStatus::Stopped { .. }));
    }

    fn media(seq: u64) -> SequencedMediaFrame {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
        };
        SequencedMediaFrame {
            frame_seq: seq,
            received_at: Instant::now(),
            frame: stream_center::gop::MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(seq * 1_500_000),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[1, 2, 3]),
                },
            },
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
            units: units.iter().copied().map(TapUnitId).collect(),
            missing_fragments: missing,
            is_keyframe: true,
        })
    }

    #[test]
    fn only_pure_appends_reuse_a_previously_published_index() {
        let mut acc = accumulator::LiveSessionAccumulator::new("live", InputFormat::Unknown);
        let now = Instant::now();
        acc.push_tap_event(now, chunk(10));
        let initial = acc.snapshot();

        // A complete new frame and packet can be indexed incrementally.
        acc.push_tap_event(now, chunk(11));
        acc.push_media_frame(media(11));
        acc.push_tap_event(now, lineage(11, &[11], 0));
        let appended = acc.snapshot();
        assert_eq!(appended.append_base_revision(), Some(initial.revision));
        assert_eq!(appended.packets[1].frame_id, Some(FrameId(0)));

        // The next frame is new, but one of its packets is already published.
        acc.push_media_frame(media(12));
        acc.push_tap_event(now, lineage(12, &[10], 0));
        let updated_packet = acc.snapshot();
        assert_eq!(updated_packet.append_base_revision(), None);
        assert_eq!(updated_packet.packets[0].frame_id, Some(FrameId(1)));
        assert_eq!(appended.packets[0].frame_id, None);

        // An additional frame linked to an already associated packet changes its
        // extra_frame_ids, even though the original frame_id stays the same.
        acc.push_tap_event(now, lineage(13, &[10], 0));
        acc.push_media_frame(media(13));
        let shared = acc.snapshot();
        assert_eq!(shared.append_base_revision(), None);
        assert_eq!(shared.packets[0].extra_frame_ids, [FrameId(2)]);
        assert!(updated_packet.packets[0].extra_frame_ids.is_empty());

        // A frame arrives first, and a later batch supplies only the missing packet.
        acc.push_media_frame(media(14));
        acc.push_tap_event(now, lineage(14, &[14], 0));
        let awaiting_packet = acc.snapshot();
        assert_eq!(
            awaiting_packet.append_base_revision(),
            Some(shared.revision)
        );
        acc.push_tap_event(now, chunk(14));
        let updated_frame = acc.snapshot();
        assert_eq!(updated_frame.append_base_revision(), None);
        assert_eq!(updated_frame.frames[3].packet_ids, [PacketId(2)]);
        assert!(awaiting_packet.frames[3].packet_ids.is_empty());
    }

    #[test]
    fn independent_captures_reuse_indexes_through_many_small_batches() {
        let mut a = accumulator::LiveSessionAccumulator::new("a", InputFormat::Unknown);
        let mut b = accumulator::LiveSessionAccumulator::new("b", InputFormat::Unknown);
        let first_a = a.snapshot();
        let first_b = b.snapshot();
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
            let next_a = a.snapshot();
            let next_b = b.snapshot();
            assert_eq!(next_a.append_base_revision(), Some(old_a.revision));
            assert_eq!(next_b.append_base_revision(), Some(old_b.revision));
            assert_eq!(next_a.source_id, old_a.source_id);
            assert_eq!(next_b.source_id, old_b.source_id);
            assert_eq!(old_a.source.len(), i as usize * 7);
            assert_eq!(old_b.source.len(), i as usize * 3);
            assert_eq!(next_a.frames[i as usize].packet_ids, [PacketId(i as u32)]);
            assert!(next_b.frames[i as usize].packet_ids.is_empty());
            assert_eq!(
                next_a
                    .source
                    .slice_bytes(old_a.source.len()..next_a.source.len())
                    .unwrap()
                    .as_ref(),
                &[0xc6, 1, 2, 3, 1, 2, 3]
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
        let mut acc = accumulator::LiveSessionAccumulator::new("live", InputFormat::Rtsp);
        let now = Instant::now();
        acc.push_media_frame(media(31));
        acc.push_tap_event(now, rtp(10));
        acc.push_tap_event(now, rtp(12));
        let first = acc.snapshot();
        assert_eq!(first.diagnostics[0].code, "RTP_SEQ_GAP");
        assert_eq!(first.diagnostics[0].frame_id, None);

        // A replay adds a frame issue before the packet rule is visited again.
        acc.push_tap_event(now, lineage(31, &[11, 12], 1));
        let second = acc.snapshot();
        assert_eq!(second.append_base_revision(), None);
        assert_eq!(second.diagnostics[0].code, "RTP_SEQ_GAP");
        assert_eq!(second.diagnostics[0].frame_id, Some(FrameId(0)));
        assert_eq!(second.diagnostics[1].code, "CORRUPTED_FRAME");
        assert_eq!(second.diagnostics[1].packet_id, Some(PacketId(1)));

        // Fragment 11 is first in frame order but last in arrival order.
        acc.push_tap_event(now, rtp(11));
        let third = acc.snapshot();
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
        let (_, format) = LiveProtocol::from_url("rtmp://localhost/test").unwrap();
        assert_eq!(format, InputFormat::Unknown);
        let mut acc = accumulator::LiveSessionAccumulator::new("live", format);
        let now = Instant::now();
        acc.push_media_frame(media(31));
        acc.push_tap_event(now, chunk(11));
        let first = acc.snapshot();
        assert!(first.frames[0].packet_ids.is_empty());

        acc.push_tap_event(now, lineage(31, &[5, 11], 1));
        acc.push_tap_event(now, lineage(61, &[11], 0));
        acc.push_media_frame(media(61));
        acc.push_tap_event(now, chunk(5));
        let second = acc.snapshot();
        assert_eq!(first.source_id, second.source_id);
        assert!(second.revision > first.revision);
        assert_eq!(second.frame_time(FrameId(0)).unwrap().micros(), 46_500);
        assert_eq!(first.source.len(), 7);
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
