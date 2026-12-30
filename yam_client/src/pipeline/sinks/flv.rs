use std::{io::Write, path::PathBuf};

use flv_adapter::{FlvMuxOptions, FlvOutput, errors::FlvAdapterError};
use flv_formats::header::FLVHeader;
use media_core::MediaFrame;
use tokio_util::sync::CancellationToken;
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{
    cli::FlvOutputMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSinkHandle, SinkReport},
};

use super::recording::{TrackSelection, recording_start, spawn_recording};

const MAX_PRE_MEDIA_FLV_BYTES: usize = 1024 * 1024;

pub fn spawn_flv_file_sink(
    path: PathBuf,
    mode: FlvOutputMode,
    cancel: CancellationToken,
) -> MediaSinkHandle {
    spawn_selected_flv(path, mode, cancel, None)
}

pub(super) fn spawn_selected_flv(
    path: PathBuf,
    mode: FlvOutputMode,
    cancel: CancellationToken,
    selection: TrackSelection,
) -> MediaSinkHandle {
    spawn_recording(path, cancel, move |stage, mut rx, stop| {
        let (mut first, tracks) = recording_start(&mut rx, selection);
        let mux = if tracks.is_some_and(|t| t.audio && t.video) {
            FlvOutput::for_audio_video()
        } else {
            FlvOutput::default()
        };
        let rt = tokio::runtime::Handle::current();
        write_flv_stream(
            stage.writer()?,
            mux,
            |deadline| match deadline {
                None if first.is_some() => Ok(first.take()),
                Some(at) if at <= tokio::time::Instant::now() => Err(CompanionTimeout),
                Some(at) => rt
                    .block_on(async { tokio::time::timeout_at(at, rx.recv()).await })
                    .map_err(|_| CompanionTimeout),
                None => Ok(rx.next()),
            },
            mode,
            &stop,
        )
    })
}

struct CompanionTimeout;

#[cfg(test)]
fn write_flv(
    writer: &mut impl Write,
    frames: impl IntoIterator<Item = MediaFrame>,
    mode: FlvOutputMode,
    stop: &CancellationToken,
) -> ClientResult<SinkReport> {
    let mut input = frames.into_iter().map(Ok);
    write_flv_stream(
        writer,
        FlvOutput::default(),
        |_| Ok(input.next()),
        mode,
        stop,
    )
}

fn write_flv_stream(
    writer: &mut impl Write,
    mut mux_state: FlvOutput,
    mut receive: impl FnMut(
        Option<tokio::time::Instant>,
    ) -> Result<Option<ClientResult<MediaFrame>>, CompanionTimeout>,
    mode: FlvOutputMode,
    stop: &CancellationToken,
) -> ClientResult<SinkReport> {
    let mut header_flushed = false;
    let mut pre_media_buf = Vec::new();
    let mut frames_consumed = 0u64;
    let mut bytes_written = 0u64;
    let mut skipped = 0u64;
    let mut filtered = 0u64;
    let mut first_skip = None;
    let options = match mode {
        FlvOutputMode::Standard => FlvMuxOptions::STANDARD,
        FlvOutputMode::Enhanced => FlvMuxOptions::enhanced(false),
        FlvOutputMode::EnhancedModex => FlvMuxOptions::enhanced(true),
    };

    let mut deadline = None;
    loop {
        let next = receive(deadline);
        let eof = matches!(next, Ok(None));
        let (batch, dts_ns, codec) = match next {
            Ok(Some(frame)) => {
                let frame = frame?;
                // Standard mode filters enhanced-only video. Let the muxer reject
                // codecs that have no FLV representation, even after valid audio.
                if matches!(mode, FlvOutputMode::Standard)
                    && let Some(codec) = options.unsupported_video(&frame)
                    && FlvMuxOptions::enhanced(false).supports_video(codec)
                {
                    filtered += 1;
                    continue;
                }
                let codec = frame.get_codec_name();
                let dts_ns = frame.get_decode_timestamp_ns();
                (mux_state.push(frame, options), dts_ns, codec)
            }
            // Script-only input must not create a recording, even at EOF.
            Ok(None) | Err(CompanionTimeout) => (mux_state.flush_media(), 0, "pending"),
        };
        let tags = match batch {
            Err(err @ FlvAdapterError::NaluTooLarge(_)) => {
                skipped += 1;
                first_skip.get_or_insert(err);
                continue;
            }
            result => result.ctx(ClientError::FlvAdapter, |err| {
                frame!(
                    "recording.flv_mux",
                    codec,
                    dts_ns,
                    frames_consumed,
                    bytes_written,
                    skipped,
                    filtered
                )
                .with_reason(err.diagnostic())
            })?,
        };
        if mux_state.has_pending_media() {
            deadline.get_or_insert_with(|| tokio::time::Instant::now() + FlvOutput::COMPANION_WAIT);
        } else {
            deadline = None;
        }
        for (frame, tag) in tags {
            let tag_bytes = tag.encode_to_bytes().ctx(ClientError::FlvFormat, |err| {
                frame!(
                    "recording.flv_tag",
                    tag_type = u8::from(tag.tag_header.tag_type),
                    timestamp_ms = tag.tag_header.timestamp,
                    frames_consumed,
                    bytes_written
                )
                .with_reason(err.diagnostic())
            })?;
            let prev_tag_size = (tag_bytes.len() as u32).to_be_bytes();
            let is_media = matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });

            if !is_media && !header_flushed {
                let required_bytes = pre_media_buf
                    .len()
                    .saturating_add(tag_bytes.len())
                    .saturating_add(4);
                if required_bytes > MAX_PRE_MEDIA_FLV_BYTES {
                    return Err(ClientError::FlvPreMediaLimit {
                        required_bytes,
                        limit_bytes: MAX_PRE_MEDIA_FLV_BYTES,
                    });
                }
                pre_media_buf.extend_from_slice(&tag_bytes);
                pre_media_buf.extend_from_slice(&prev_tag_size);
                continue;
            }

            if !header_flushed {
                let header = FLVHeader::new(true, true);
                let hdr_bytes = header.encode_to_bytes()?;
                writer.write_all(&hdr_bytes)?;
                writer.write_all(&0u32.to_be_bytes())?;
                bytes_written += (FLVHeader::LEN + 4) as u64;
                if !pre_media_buf.is_empty() {
                    writer.write_all(&pre_media_buf)?;
                    bytes_written += pre_media_buf.len() as u64;
                    pre_media_buf.clear();
                    pre_media_buf.shrink_to_fit();
                }
                header_flushed = true;
            }

            writer.write_all(&tag_bytes)?;
            writer.write_all(&prev_tag_size)?;
            bytes_written += (tag_bytes.len() + 4) as u64;
            if is_media {
                frames_consumed += 1;
            }
        }
        if eof {
            break;
        }
    }

    if frames_consumed == 0 {
        if stop.is_cancelled() {
            return Ok(SinkReport {
                kind: "flv-file".into(),
                frames_consumed: 0,
                bytes_sent: 0,
                ..Default::default()
            });
        }
        if let Some(error) = first_skip {
            return Err(error).ctx(ClientError::FlvAdapter, |err| {
                frame!("recording.flv_no_media", skipped, filtered).with_reason(err.diagnostic())
            });
        }
        return Err(ClientError::NoFlvMedia { filtered });
    }

    // Report degradation once. A zero-media recording already fails above.
    if let Some(error) = first_skip {
        log_failure!(
            WARN,
            "recording.flv",
            &error,
            error.diagnostic_or("flv.nalu_too_large"),
            "Skipped FLV samples with oversized NAL units",
            skipped = skipped,
            frames_consumed = frames_consumed,
            bytes_written = bytes_written
        );
    }
    Ok(SinkReport {
        kind: "flv-file".into(),
        detail: (skipped > 0 || filtered > 0).then(|| {
            serde_json::json!({
                "skipped_frames": skipped, "filtered_frames": filtered
            })
        }),
        frames_consumed,
        bytes_sent: bytes_written,
        ..Default::default()
    })
}

#[cfg(test)]
mod audio_interop;

#[cfg(test)]
mod tests {
    use codec_common::video::VideoCodecCommon;
    use tokio_util::sync::CancellationToken;

    use crate::{
        cli::SyntheticArgs,
        pipeline::sources::{flv::spawn_flv_source, synthetic::spawn_synthetic_source},
    };

    use super::*;

    #[tokio::test]
    async fn av2_after_aac_cannot_replace_a_recording_with_audio_only() {
        use bytes::Bytes;
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoConfig, VideoFrameInfo, VideoFrameUnit, reader::parse_to_nal_units},
        };
        use flv_adapter::FlvDemuxState;
        use flv_formats::{errors::FLVError, tag::flv_tag_header::FLVTagType};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.flv");
        std::fs::write(&path, b"original").unwrap();
        let ivf = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
        let key = parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap();
        let VideoFrameUnit::Av2 { unit } = &key else {
            unreachable!()
        };
        let config = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
            layer_id: None,
        };
        let sample = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: key,
        };
        for mode in [
            FlvOutputMode::Standard,
            FlvOutputMode::Enhanced,
            FlvOutputMode::EnhancedModex,
        ] {
            for video in [&config, &sample] {
                let mut audio = FlvDemuxState::default();
                let sink = spawn_flv_file_sink(path.clone(), mode, CancellationToken::new());
                for body in [b"\xaf\0\x11\x90", b"\xaf\x01\x01\x02"] {
                    for frame in audio
                        .demux_body(FLVTagType::Audio, 0, Bytes::from_static(body))
                        .unwrap()
                    {
                        sink.tx.send(frame).await.unwrap();
                    }
                }
                sink.tx.send(video.clone()).await.unwrap();
                drop(sink.tx);
                let Err(error) = sink.task.await.unwrap() else {
                    panic!("AV2 cannot be recorded in FLV");
                };
                assert!(matches!(
                    yams_diagnostics::find_source::<FLVError>(&error),
                    Some(FLVError::UnknownFourCC(_))
                ));
                assert!(error.public_message().contains("AV2"));
                assert_eq!(std::fs::read(&path).unwrap(), b"original");
                assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
            }
        }
    }

    fn decode(wire: &[u8]) -> Vec<MediaFrame> {
        use client_utils::tap::NoopTap;
        use httpflv_client::engine::FlvStreamDemuxEngine;
        let mut demux = FlvStreamDemuxEngine::default();
        let mut out = Vec::new();
        demux
            .push_bytes(wire, std::time::Instant::now(), &mut NoopTap, &mut out)
            .unwrap();
        demux.finish_eof().unwrap();
        out.into_iter().map(|item| item.frame).collect()
    }

    #[test]
    fn recording_a_wrapping_rtmp_epoch_keeps_bootstrap_headers_and_modex() {
        use flv_adapter::FlvDemuxState;
        use flv_formats::tag::flv_tag_header::FLVTagType;
        use tokio_util::bytes::Bytes;
        let mut source = FlvDemuxState::default();
        let mut frames = vec![MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::default(),
        }];
        for (ms, data) in [
            (0, b"\xaf\0\x11\x90".as_slice()),
            (0xffff_fffe, b"\x97\x02\x07\xa1\x20\x01mp4a\x01"),
            (1, b"\xaf\x01\x02"),
        ] {
            frames.extend(
                source
                    .demux_body(FLVTagType::Audio, ms, Bytes::from_static(data))
                    .unwrap(),
            );
        }
        let mut bytes = Vec::new();
        let report = write_flv(
            &mut bytes,
            frames,
            FlvOutputMode::EnhancedModex,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(report.frames_consumed, 2);
        let replay = decode(&bytes);
        let [
            MediaFrame::Metadata { .. },
            MediaFrame::AudioConfig { .. },
            first,
            second,
        ] = replay.as_slice()
        else {
            panic!("missing bootstrap or media")
        };
        assert_eq!(first.get_decode_timestamp_ns(), 500_000);
        assert_eq!(second.get_decode_timestamp_ns(), 3_000_000);
    }

    #[test]
    fn recording_and_replay_preserve_each_au_from_a_negative_start() {
        let mut file = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
        // Two 1152-sample, 48 kHz MP3 frames in a single tag at -2 ms.
        file.extend_from_slice(b"\x08\0\x03\xc1\xff\xff\xfe\xff\0\0\0\x2f");
        for _ in 0..2 {
            file.extend_from_slice(b"\xff\xfb\xa4\x44");
            file.resize(file.len() + 476, 0);
        }
        file.extend_from_slice(&972u32.to_be_bytes());
        let frames = decode(&file);
        let mut recording = Vec::new();
        let report = write_flv(
            &mut recording,
            frames,
            FlvOutputMode::Standard,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(report.frames_consumed, 2);
        let replay = decode(&recording);
        let [MediaFrame::AudioConfig { .. }, a, b] = replay.as_slice() else {
            panic!("expected the config and both samples");
        };
        assert_eq!(a.get_decode_timestamp_ns(), 0);
        assert_eq!(b.get_decode_timestamp_ns(), 24_000_000);
    }

    #[tokio::test]
    async fn flv_file_sink_and_source_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roundtrip.flv");

        let cancel = CancellationToken::new();
        let src = spawn_synthetic_source(SyntheticArgs::default(), cancel.clone()).unwrap();
        let sink = spawn_flv_file_sink(path.clone(), FlvOutputMode::Enhanced, cancel.clone());

        let report = crate::pipeline::run_fanout_pump(
            src,
            vec![sink],
            Some(std::time::Duration::from_millis(350)),
            None,
            cancel,
        )
        .await
        .unwrap();
        assert!(report.sinks[0].frames_consumed > 0);
        assert!(report.sinks[0].bytes_sent > 13);

        let cancel2 = CancellationToken::new();
        let src2 = spawn_flv_source(
            path.display().to_string(),
            false,
            crate::cli::PaceMode::Asap,
            cancel2.clone(),
        )
        .unwrap();
        let stats = crate::pipeline::sinks::stats::spawn_stats_sink("stats");
        let report2 = crate::pipeline::run_fanout_pump(src2, vec![stats], None, None, cancel2)
            .await
            .unwrap();
        let snap = report2.sinks[0].stats.as_ref().unwrap();
        assert_eq!(snap.video_codec.as_deref(), Some("H264"));
        assert_eq!(snap.audio_codec.as_deref(), Some("OPUS"));
        assert!(snap.video_frames > 0);
        assert!(snap.audio_frames > 0);
    }

    fn avc_recording_frames() -> [MediaFrame; 3] {
        use flv_adapter::FlvDemuxState;
        use flv_formats::tag::flv_tag_header::FLVTagType;

        let mut demux = FlvDemuxState::default();
        let mut decode = |payload: Vec<u8>| {
            demux
                .demux_body(FLVTagType::Video, 100, payload.into())
                .unwrap()
                .pop()
                .unwrap()
        };
        let config = |width| {
            vec![
                0x17,
                0,
                0,
                0,
                0,
                1,
                0x42,
                0,
                0x1e,
                0xfc | (width - 1),
                0xe0,
                0,
            ]
        };
        let narrow = decode(config(1u8));
        // Input uses two-byte sizes, but the output declared one byte.
        decode(config(2));
        let mut oversize = vec![0x17, 1, 0, 0, 0, 1, 0, 0x65];
        oversize.resize(7 + 256, 0x88);
        oversize[8..15].copy_from_slice(b"PRIVATE");
        let oversize = decode(oversize);
        let valid = decode(vec![0x17, 1, 0, 0, 0, 0, 2, 0x65, 0x88]);
        [narrow, oversize, valid]
    }

    #[tokio::test]
    async fn flv_recording_freezes_negotiated_tracks_after_fallback_before_the_first_frame() {
        use crate::pipeline::{
            SinkCompletion,
            sinks::recording::{FileOutput, publish_recordings},
        };
        use client_utils::sink::PlaybackTracks;
        use flv_adapter::FlvDemuxState;
        use flv_formats::tag::flv_tag_header::FLVTagType;
        use tokio_util::bytes::Bytes;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known.flv");
        let (tx, rx) = tokio::sync::watch::channel(None);
        let stop = CancellationToken::new();
        let file = FileOutput::plan(&path, None).unwrap();
        assert!(file.needs_track_selection());
        let sink = file.spawn(FlvOutputMode::Standard, stop.clone(), Some(rx));
        tx.send_replace(Some(PlaybackTracks {
            audio: true,
            video: true,
        }));
        let [avc, _, video] = avc_recording_frames();
        let mut input = FlvDemuxState::default();
        let mut frames = vec![avc, video];
        for (time, data) in [(0, b"\xaf\0\x11\x90".as_slice()), (61, b"\xaf\x01\x01")] {
            frames.extend(
                input
                    .demux_body(FLVTagType::Audio, time, Bytes::from_static(data))
                    .unwrap(),
            );
        }
        for frame in frames {
            sink.tx.send(frame).await.unwrap();
        }
        drop(sink.tx);
        let SinkCompletion::Prepared(staged, report) = sink.task.await.unwrap().unwrap() else {
            panic!("expected recording")
        };
        assert_eq!(report.frames_consumed, 2);
        publish_recordings(vec![staged], &stop).unwrap();
        let replay = decode(&std::fs::read(path).unwrap());
        let times: Vec<_> = replay
            .iter()
            .filter(|frame| !frame.is_sequence_header())
            .map(|frame| (frame.is_video(), frame.get_decode_timestamp_ms()))
            .collect();
        assert_eq!(times, [(true, 39), (false, 0)]);
    }

    #[test]
    fn recording_preserves_late_audio_and_drains_the_first_track_on_eof_or_timeout() {
        use flv_adapter::FlvDemuxState;
        use flv_formats::tag::flv_tag_header::FLVTagType;
        use tokio_util::bytes::Bytes;
        let audio = |ms, bytes: &'static [u8]| {
            FlvDemuxState::default()
                .demux_body(FLVTagType::Audio, ms, Bytes::from_static(bytes))
                .unwrap()
                .pop()
                .unwrap()
        };

        for action in ["audio", "eof", "timeout"] {
            let [avc, _, video] = avc_recording_frames();
            let aac = audio(0, b"\xaf\0\x11\x90");
            let mut input = [avc, aac, video].into_iter();
            let mut bytes = Vec::new();
            let mut end = false;
            let report = write_flv_stream(
                &mut bytes,
                FlvOutput::default(),
                |deadline| {
                    if let Some(frame) = input.next() {
                        assert!(deadline.is_none());
                        return Ok(Some(Ok(frame)));
                    }
                    if end {
                        assert!(deadline.is_none(), "stale deadline after {action}");
                        return Ok(None);
                    }
                    assert!(deadline.is_some());
                    end = true;
                    match action {
                        "audio" => Ok(Some(Ok(audio(61, b"\xaf\x01\x01")))),
                        "timeout" => Err(CompanionTimeout),
                        _ => Ok(None),
                    }
                },
                FlvOutputMode::Standard,
                &CancellationToken::new(),
            )
            .unwrap();
            let frames = decode(&bytes);
            let samples: Vec<_> = frames
                .iter()
                .filter(|f| !f.is_sequence_header())
                .map(|f| (f.is_video(), f.get_decode_timestamp_ms()))
                .collect();
            if action == "audio" {
                assert_eq!(samples, [(true, 39), (false, 0)]);
            } else {
                assert_eq!(samples, [(true, 0)]);
            }
            assert_eq!(report.frames_consumed, samples.len() as u64);
            assert_eq!(report.bytes_sent, bytes.len() as u64);
        }
    }

    #[test]
    fn recording_buffers_early_scripts_through_a_skipped_sample() {
        let [config, oversize, first] = avc_recording_frames();
        let script = |time: u64| MediaFrame::Metadata {
            timestamp_nano: time * 1_000_000,
            metadata: Box::default(),
        };
        let mut bytes = Vec::new();
        let report = write_flv(
            &mut bytes,
            [script(90), config, script(120), oversize, first],
            FlvOutputMode::Standard,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(report.frames_consumed, 1);
        let replay = decode(&bytes);
        assert!(matches!(
            replay.as_slice(),
            [
                MediaFrame::Metadata { .. },
                MediaFrame::VideoConfig { .. },
                MediaFrame::Video { .. },
                MediaFrame::Metadata { .. },
            ]
        ));
        assert_eq!(
            replay
                .iter()
                .map(MediaFrame::get_decode_timestamp_ms)
                .collect::<Vec<_>>(),
            [0, 10, 10, 30]
        );
    }

    #[test]
    fn recording_keeps_first_negative_cts_with_a_nonzero_configuration() {
        let [config, _, mut first] = avc_recording_frames();
        first.set_presentation_timestamp_ms(80);
        let mut bytes = Vec::new();
        let report = write_flv(
            &mut bytes,
            [config, first],
            FlvOutputMode::Standard,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(report.frames_consumed, 1);
        let replay = decode(&bytes);
        let [
            MediaFrame::VideoConfig {
                timestamp_nano: 0, ..
            },
            first,
        ] = replay.as_slice()
        else {
            panic!("expected bootstrap followed by IDR");
        };
        assert_eq!(first.get_decode_timestamp_ms(), 20);
        assert_eq!(first.get_presentation_timestamp_ms(), 0);
    }

    #[test]
    fn only_recovered_nal_overflows_produce_a_single_warning() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let [narrow, oversize, valid] = avc_recording_frames();
        let write = |frames: Vec<MediaFrame>| {
            write_flv(
                &mut Vec::new(),
                frames,
                FlvOutputMode::Enhanced,
                &CancellationToken::new(),
            )
        };

        let mut later = oversize.clone();
        later.set_decode_timestamp_ns(200_000_000);
        let error = write(vec![narrow.clone(), oversize.clone(), later.clone()]).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<wire_codec::WireCodecError>(&error),
            Some(wire_codec::WireCodecError::LengthOverflow {
                value: 256,
                max: 255
            })
        ));
        let report = error.public_message();
        for fact in [
            "recording.flv_no_media",
            "skipped=2",
            "wire.length_overflow",
            "len_bytes=1",
            "dts_ns=100000000",
        ] {
            assert!(report.contains(fact), "{report}");
        }
        let mut invalid = valid.clone();
        invalid.set_decode_timestamp_ns(
            valid.get_decode_timestamp_ns() + (i32::MAX as u64 + 1) * 1_000_000,
        );
        let error = write(vec![
            narrow.clone(),
            oversize.clone(),
            valid.clone(),
            invalid,
        ])
        .unwrap_err();
        assert!(matches!(error, ClientError::FlvAdapter(_)));
        assert!(matches!(
            yams_diagnostics::find_source::<FlvAdapterError>(&error),
            Some(FlvAdapterError::TimestampOutOfRange { .. })
        ));
        assert_eq!(error.reason().code(), "flv.timestamp");
        assert!(error.public_message().contains("frames_consumed=1"));
        assert!(logs.contents().is_empty());

        let report = write(vec![narrow, oversize, later, valid]).unwrap();
        assert_eq!(report.frames_consumed, 1);
        assert_eq!(report.detail.unwrap()["skipped_frames"], 2);
        let output = logs.contents();
        assert_eq!(output.lines().count(), 1);
        assert!(!output.contains("PRIVATE"));
        for fact in [
            "recording.flv",
            "wire.length_overflow",
            "skipped=2",
            "value=256",
            "max=255",
            "dts_ns=100000000",
        ] {
            assert!(output.contains(fact), "{output}");
        }
    }

    #[tokio::test]
    async fn failed_flv_recordings_discard_staged_bytes_and_preserve_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PRIVATE_TARGET.flv");
        std::fs::write(&path, b"original").unwrap();
        let [narrow, oversize, valid] = avc_recording_frames();
        let mut invalid = valid.clone();
        invalid.set_decode_timestamp_ns(
            valid.get_decode_timestamp_ns() + (i32::MAX as u64 + 1) * 1_000_000,
        );
        for frames in [vec![narrow.clone(), oversize], vec![narrow, valid, invalid]] {
            let sink = spawn_flv_file_sink(
                path.clone(),
                FlvOutputMode::Enhanced,
                CancellationToken::new(),
            );
            for frame in frames {
                sink.tx.send(frame).await.unwrap();
            }
            drop(sink.tx);
            let Err(error) = sink.task.await.unwrap() else {
                panic!("failed recording must not be prepared");
            };
            assert!(matches!(error, ClientError::FlvAdapter(_)));
            assert!(!error.public_message().contains("PRIVATE_TARGET"));
            assert_eq!(std::fs::read(&path).unwrap(), b"original");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn recording_skips_oversize_nalus_and_keeps_compatible_media() {
        use crate::pipeline::SinkCompletion;

        let [narrow, oversize, valid] = avc_recording_frames();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recover.flv");
        let sink = spawn_flv_file_sink(
            path.clone(),
            FlvOutputMode::Enhanced,
            CancellationToken::new(),
        );
        for frame in [narrow, oversize.clone(), oversize, valid] {
            sink.tx.send(frame).await.unwrap();
        }
        drop(sink.tx);
        let SinkCompletion::Prepared(_, report) = sink.task.await.unwrap().unwrap() else {
            panic!("compatible media should prepare a recording")
        };
        assert_eq!(report.frames_consumed, 1);
        assert_eq!(report.detail.unwrap()["skipped_frames"], 2);
        assert!(!path.exists(), "only the pump may publish the recording");
    }

    #[tokio::test]
    async fn flv_file_sink_defers_header_and_preserves_existing_file_on_zero_media_frames() {
        use std::fs;

        use codec_common::video::{VideoConfig, Vp8VideoConfig};
        use media_core::StreamMetadata;

        use crate::pipeline::SinkCompletion;

        let dir = tempfile::tempdir().unwrap();
        let existing_flv = dir.path().join("existing.flv");
        let fresh_flv = dir.path().join("fresh.flv");
        let sentinel = b"EXISTING_FLV_RECORDING_MUST_NOT_BE_CLOBBERED";
        fs::write(&existing_flv, sentinel).unwrap();

        // 1. Metadata + VideoConfig only (0 Video/Audio media frames), uncancelled -> returns Err and leaves pre-existing file untouched!
        {
            let sink = spawn_flv_file_sink(
                existing_flv.clone(),
                FlvOutputMode::Enhanced,
                CancellationToken::new(),
            );
            sink.tx
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(StreamMetadata::default()),
                })
                .await
                .unwrap();
            sink.tx
                .send(MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                        width: Some(640),
                        height: Some(360),
                        ..Default::default()
                    })),
                    layer_id: None,
                })
                .await
                .unwrap();
            drop(sink.tx);
            assert!(matches!(
                sink.task.await.unwrap(),
                Err(ClientError::NoFlvMedia { filtered: 0 })
            ));
            assert_eq!(fs::read(&existing_flv).unwrap(), sentinel);
        }

        // 2. Incompatible VP8 frames into Standard FLV mode -> 0 compatible media frames -> returns Err and creates no file on fresh target!
        {
            let sink = spawn_flv_file_sink(
                fresh_flv.clone(),
                FlvOutputMode::Standard,
                CancellationToken::new(),
            );
            sink.tx
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(StreamMetadata::default()),
                })
                .await
                .unwrap();
            sink.tx
                .send(MediaFrame::Video {
                    frame_info: codec_common::video::VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        codec_common::FrameType::KeyFrame,
                        codec_common::MediaFrameTimestamp::with_timestamp_ms(0),
                    ),
                    payload: codec_common::video::VideoFrameUnit::Vp8 {
                        frame: tokio_util::bytes::Bytes::from_static(&[
                            0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 0, 0x40, 0,
                        ]),
                    },
                })
                .await
                .unwrap();
            drop(sink.tx);
            assert!(matches!(
                sink.task.await.unwrap(),
                Err(ClientError::NoFlvMedia { filtered: 1 })
            ));
            assert!(!fresh_flv.exists());
        }

        // 3. Intentional stop/cancellation with Metadata + 0 media frames -> returns Ok(Complete(0 bytes)) and preserves pre-existing file!
        {
            let cancel = CancellationToken::new();
            let sink = spawn_flv_file_sink(
                existing_flv.clone(),
                FlvOutputMode::Enhanced,
                cancel.clone(),
            );
            sink.tx
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(StreamMetadata::default()),
                })
                .await
                .unwrap();
            cancel.cancel();
            drop(sink.tx);
            let completion = sink.task.await.unwrap().unwrap();
            let SinkCompletion::Complete(rep) = completion else {
                panic!("0-frame stopped FLV sink must not prepare a file replacement");
            };
            assert_eq!(rep.frames_consumed, 0);
            assert_eq!(rep.bytes_sent, 0);
            assert_eq!(fs::read(&existing_flv).unwrap(), sentinel);
        }

        for entry in fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".yams-tmp-"), "leaked temp file: {name}");
        }
    }
}
