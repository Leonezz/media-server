use std::{
    fs::File,
    io::{BufReader, Read, Seek},
    path::Path,
};

use client_utils::sink::PlaybackTracks;
use media_core::MediaFrame;
use mp4_adapter::{
    Mp4FileKind,
    demux::{Mp4DecodeSpan, Mp4DemuxConfig, Mp4Demuxer, Mp4FileInfo, looks_like_mp4},
    fragment::FragmentTrackKind,
    stream::Fmp4StreamDemuxer,
};
use mp4_formats::fourcc::FourCC;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::stdin::{MediaStdin, was_stopped};
use crate::{
    cli::{Mp4TrackChoice, PaceMode},
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SingleTrack, sources::pacing::shift_frame_timestamp},
};

crate::cli::debug_options!(
    Mp4SourceConfig,
    loop_input,
    pace,
    video_track,
    audio_track,
    include_subtitles
);

#[derive(Clone)]
pub struct Mp4SourceConfig {
    pub input: String,
    pub loop_input: bool,
    pub pace: PaceMode,
    pub video_track: Option<Mp4TrackChoice>,
    pub audio_track: Option<Mp4TrackChoice>,
    pub cenc_keys: mp4_adapter::cenc::CencKeyRing,
    pub include_subtitles: bool,
}

/// Detect recordings and individual CMAF fragments by name or the first box.
pub fn is_mp4_file_path(path: &str) -> bool {
    let p = Path::new(path);
    p.extension()
        .and_then(|e| e.to_str())
        .and_then(Mp4FileKind::from_extension)
        .is_some()
        || File::open(p).is_ok_and(looks_like_mp4)
}

struct ReadSummary {
    info: Mp4FileInfo,
    bytes_received: u64,
}

#[derive(Default, Clone, Copy)]
struct TrackRequest {
    video: Option<Mp4TrackChoice>,
    audio: Option<Mp4TrackChoice>,
}

impl TrackRequest {
    /// An explicit exclusion holds across all initializations, even on stdin.
    /// A required ID alone does not rule out an auto-selected companion.
    fn apply(self, config: &mut Mp4DemuxConfig) -> ClientResult<Option<SingleTrack>> {
        let selection = |choice| match choice {
            Some(Mp4TrackChoice::Id(id)) => (true, Some(id.get())),
            Some(Mp4TrackChoice::Disabled) => (false, None),
            None => (true, None),
        };
        (config.include_video, config.video_track_id) = selection(self.video);
        (config.include_audio, config.audio_track_id) = selection(self.audio);
        match (config.include_video, config.include_audio) {
            (false, false) => Err(ClientError::InvalidArgument(
                "--video-track and --audio-track cannot both be none".into(),
            )),
            (true, false) => Ok(Some(SingleTrack::Video)),
            (false, true) => Ok(Some(SingleTrack::Audio)),
            (true, true) => Ok(None),
        }
    }

    fn report(self, info: &Mp4FileInfo) -> serde_json::Value {
        use serde_json::json;
        let requested = |choice| match choice {
            Some(Mp4TrackChoice::Id(id)) => json!(id),
            Some(Mp4TrackChoice::Disabled) => json!("none"),
            None => json!("auto"),
        };
        let partial = info.skipped_track_details.iter().any(|t| match t.kind {
            FragmentTrackKind::Video => info.video_track_id.is_none(),
            FragmentTrackKind::Audio => info.audio_track_id.is_none(),
            FragmentTrackKind::Subtitle => false,
        });
        let skipped: Vec<_> = info
            .skipped_track_details
            .iter()
            .map(|t| {
                let kind = match t.kind {
                    FragmentTrackKind::Video => "video",
                    FragmentTrackKind::Audio => "audio",
                    FragmentTrackKind::Subtitle => "subtitle",
                };
                json!({ "track_id": t.track_id, "kind": kind, "reason": t.reason })
            })
            .collect();
        json!({
            "status": if partial { "partial" } else { "complete" },
            "requested": { "video": requested(self.video), "audio": requested(self.audio) },
            "selected": { "video": info.video_track_id, "audio": info.audio_track_id },
            "skipped": skipped,
        })
    }
}

fn info_to_detail(info: &Mp4FileInfo, request: TrackRequest) -> serde_json::Value {
    let detail = serde_json::json!({
            "track_selection": request.report(info),
            "major_brand": info.major_brand,
            "duration_ms": info.duration_ns / 1_000_000,
            "is_fragmented": info.is_fragmented,
            "video_track_id": info.video_track_id,
            "video_codec": info.video_codec.map(|c| c.get_codec_name()),
            "width": info.width,
            "height": info.height,
            "audio_track_id": info.audio_track_id,
            "audio_codec": info.audio_codec.map(|c| c.get_codec_name()),
            "sample_rate": info.sample_rate,
            "channels": info.channels,
            "has_b_frames": info.has_b_frames,
            "total_video_samples": info.total_video_samples,
            "total_audio_samples": info.total_audio_samples,
    });
    with_demux_diagnostics(detail, Some(info))
}

/// Add bounded, payload-free evidence only for recoverable demux failures.
pub(super) fn with_demux_diagnostics(
    mut detail: serde_json::Value,
    info: Option<&Mp4FileInfo>,
) -> serde_json::Value {
    let Some(info) = info else { return detail };
    if let Some(skipped) = &info.skipped_tracks {
        detail["skipped_tracks"] = serde_json::json!({
            "count": skipped.count,
            "first_failure": skipped.first_failure.code(),
            "truncated": skipped.first_failure.truncated(),
        });
    }
    if let Some((track_id, group)) = info.skipped_essential_groups.first() {
        detail["skipped_essential_groups"] = serde_json::json!({
            "count": info.skipped_essential_groups.len(),
            "first_track_id": track_id,
            "first_grouping_type": group.to_be_u32(),
        });
    }
    if let Some(correction) = info.last_ac3_correction {
        detail["last_ac3_correction"] = serde_json::json!({
            "track_id": correction.track_id,
            "declared_bps": correction.declared_bps,
            "actual_bps": correction.actual_bps,
        });
    }
    detail
}

pub fn spawn_mp4_source(
    cfg: Mp4SourceConfig,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    spawn_mp4_source_with_selection(cfg, cancel, None)
}

type Selection = watch::Sender<Option<PlaybackTracks>>;

/// An in-band audio description may need its first sample for validation.
/// Publish the opened track selection before any startup frame, independently
/// of that validation. A recording freezes the selection at its first frame.
fn announce_tracks(selection: Option<Selection>, info: &Mp4FileInfo) {
    if let Some(selection) = selection {
        selection.send_replace(Some(PlaybackTracks {
            audio: info.audio_track_id.is_some(),
            video: info.video_track_id.is_some(),
        }));
    }
}

pub(crate) fn spawn_mp4_source_with_selection(
    cfg: Mp4SourceConfig,
    cancel: CancellationToken,
    selection: Option<Selection>,
) -> ClientResult<MediaSourceHandle> {
    let is_stdin = cfg.input == "-";
    if is_stdin && cfg.loop_input {
        return Err(ClientError::InvalidArgument(
            "--loop cannot be used with stdin ('-') MP4 input".into(),
        ));
    }

    let request = TrackRequest {
        video: cfg.video_track,
        audio: cfg.audio_track,
    };
    let mut demux_cfg = Mp4DemuxConfig {
        cenc_keys: cfg.cenc_keys,
        include_subtitles: cfg.include_subtitles,
        ..Default::default()
    };
    let explicit_single = request.apply(&mut demux_cfg)?;

    let initial_demux = if is_stdin {
        None
    } else {
        let file = File::open(&cfg.input).ctx(ClientError::Mp4Input, |err| {
            frame!("mp4.open_input").with_reason(err.diagnostic())
        })?;
        let demux = Mp4Demuxer::open(BufReader::new(file), demux_cfg.clone())
            .ctx(ClientError::Mp4Input, |err| {
                frame!("mp4.open_demux", stdin = false).with_reason(err.diagnostic())
            })?;
        if demux.file_info().has_b_frames {
            tracing::info!(
                target: "mp4_source",
                video_track_id = demux.file_info().video_track_id,
                "MP4 contains B-frames (PTS != DTS). WHIP playback may require baseline video"
            );
        }
        Some(demux)
    };

    let single_track =
        explicit_single.or_else(|| initial_demux.as_ref().and_then(selected_single_track));
    let mut source = spawn_reader(cfg.input, cfg.pace, request, cancel, move |frames, stop| {
        if let Some(demux) = initial_demux {
            announce_tracks(selection, demux.file_info());
            read_file(demux, cfg.loop_input, frames, stop)
        } else {
            let stdin = MediaStdin::open(stop.clone()).ctx(ClientError::Mp4Input, |err| {
                frame!("mp4.open_input", stdin = true).with_reason(err.diagnostic())
            })?;
            read_stream(BufReader::new(stdin), demux_cfg, frames, stop, selection)
        }
    });
    source.capabilities.single_track = single_track;
    Ok(source)
}

fn selected_single_track<R: Read + Seek>(demux: &Mp4Demuxer<R>) -> Option<SingleTrack> {
    // A later initialization can select a different set of tracks. Never
    // disable one for the entire upload based on a single period.
    let info = demux.file_info();
    let track = match (info.video_track_id, info.audio_track_id) {
        (Some(_), None) => SingleTrack::Video,
        (None, Some(_)) => SingleTrack::Audio,
        _ => return None,
    };
    demux
        .boxes()
        .iter()
        .filter(|b| b.box_type == FourCC::MOOV)
        .nth(1)
        .is_none()
        .then_some(track)
}

type Frames = mpsc::Sender<MediaFrame>;

fn read_file(
    mut demux: Mp4Demuxer<BufReader<File>>,
    loop_input: bool,
    frames: Frames,
    stop: CancellationToken,
) -> ClientResult<ReadSummary> {
    let mut pass = 0u64;
    let mut offset_ns = 0u64;
    let mut span = Mp4DecodeSpan::default();
    let mut summary = ReadSummary {
        info: demux.file_info().clone(),
        bytes_received: demux.file_len(),
    };
    yams_diagnostics::log_samples!(demux.take_diagnostics());
    loop {
        while !stop.is_cancelled() {
            let next = demux.next_frame_with_source();
            let diagnostics = demux.take_diagnostics();
            if pass == 0 {
                yams_diagnostics::log_samples!(diagnostics);
            }
            let Some(mut sample) = next.ctx(ClientError::Mp4Input, |err| {
                frame!("mp4.read_frame", stdin = false, pass).with_reason(err.diagnostic())
            })?
            else {
                break;
            };
            if loop_input && pass == 0 {
                span.observe(&sample).ctx(ClientError::Mp4Input, |err| {
                    frame!("mp4.decode_span").with_reason(err.diagnostic())
                })?;
            } else if pass > 0 {
                let latest = sample
                    .frame
                    .get_decode_timestamp_ns()
                    .max(sample.frame.get_presentation_timestamp_ns());
                if latest.checked_add(offset_ns).is_none() {
                    return Err(ClientError::InvalidArgument(
                        "MP4 loop timestamp overflow".into(),
                    ));
                }
                shift_frame_timestamp(&mut sample.frame, offset_ns);
            }
            if frames.blocking_send(sample.frame).is_err() {
                // The first fragment may have resolved the MPEG audio layer
                // even if the consumer stopped during this sample.
                if pass == 0 {
                    summary.info = demux.file_info().clone();
                }
                return Ok(summary);
            }
        }
        // Track statistics and bitrate corrections can arrive during reads.
        // Do not replace a complete first pass with a partial replay.
        if pass == 0 {
            summary.info = demux.file_info().clone();
        }
        if !loop_input || stop.is_cancelled() {
            return Ok(summary);
        }
        pass = pass
            .checked_add(1)
            .ok_or_else(|| ClientError::InvalidArgument("MP4 loop counter overflow".into()))?;
        offset_ns = span
            .repeat_offset_ns(pass)
            .ctx(ClientError::Mp4Input, |err| {
                frame!("mp4.repeat_offset", pass).with_reason(err.diagnostic())
            })?;
        demux.rewind().ctx(ClientError::Mp4Input, |err| {
            frame!("mp4.rewind", pass).with_reason(err.diagnostic())
        })?;
    }
}

fn read_stream(
    reader: impl Read,
    config: Mp4DemuxConfig,
    frames: Frames,
    stop: CancellationToken,
    selection: Option<Selection>,
) -> ClientResult<ReadSummary> {
    let mut stream = match Fmp4StreamDemuxer::open(reader, config) {
        Err(err) if was_stopped(&err) => {
            return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
        }
        result => result.ctx(ClientError::Mp4Input, |err| {
            frame!("mp4.open_demux", stdin = true).with_reason(err.diagnostic())
        })?,
    };
    announce_tracks(selection, stream.file_info());
    yams_diagnostics::log_samples!(stream.take_diagnostics());
    while !stop.is_cancelled() {
        let next = stream.next_frame();
        yams_diagnostics::log_samples!(stream.take_diagnostics());
        if matches!(&next, Err(err) if was_stopped(err)) {
            break;
        }
        let Some(frame) = next.ctx(ClientError::Mp4Input, |err| {
            frame!(
                "mp4.read_frame",
                stdin = true,
                bytes_read = stream.bytes_read()
            )
            .with_reason(err.diagnostic())
        })?
        else {
            break;
        };
        if frames.blocking_send(frame).is_err() {
            break;
        }
    }
    Ok(ReadSummary {
        info: stream.file_info().clone(),
        bytes_received: stream.bytes_read(),
    })
}

fn spawn_reader(
    input: String,
    pace: PaceMode,
    request: TrackRequest,
    cancel: CancellationToken,
    read: impl FnOnce(Frames, CancellationToken) -> ClientResult<ReadSummary> + Send + 'static,
) -> MediaSourceHandle {
    super::pacing::spawn_reader(input, pace, cancel, 32, move |frames, stop| {
        let summary = read(frames, stop)?;
        Ok(super::pacing::FileSummary {
            kind: "mp4",
            bytes_received: summary.bytes_received,
            detail: info_to_detail(&summary.info, request),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::pacing::LoopSpan;
    use super::*;
    use mp4_adapter::errors::Mp4AdapterError;
    use yams_diagnostics::find_source;

    fn av2_key(dts_ns: u64, pts_ns: u64, duration_ns: u64) -> MediaFrame {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoFrameInfo, reader::parse_to_nal_units},
        };
        let svt = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(pts_ns, dts_ns)
                    .with_decode_duration_ns(std::num::NonZeroU64::new(duration_ns)),
            ),
            payload: parse_to_nal_units(&svt[44..286], VideoCodecCommon::AV2, None).unwrap(),
        }
    }

    #[test]
    fn loop_interval_covers_decode_and_display_without_counting_the_origin_twice() {
        let mut span = LoopSpan::default();
        assert!(span.next_offset(0).is_err());
        for (dts, pts, duration) in [(200, 200, 40), (240, 280, 40), (280, 240, 10)] {
            span.observe(&av2_key(dts, pts, duration)).unwrap();
        }
        assert_eq!(span.next_offset(0).unwrap(), 120);
        assert_eq!(span.next_offset(120).unwrap(), 240);
        assert!(span.next_offset(u64::MAX - 120).is_err());
        assert!(span.observe(&av2_key(u64::MAX, 0, 1)).is_err());
    }

    #[tokio::test]
    async fn one_sample_mp4_loop_paces_the_tail_and_cancels_while_waiting_or_full() {
        use codec_common::video::{VideoConfig, VideoFrameUnit};
        use mp4_adapter::mux::Mp4Muxer;
        use tokio::time::{Duration, timeout};

        const PERIOD: u64 = 60_000_000_000;
        let key = av2_key(0, 0, PERIOD);
        let MediaFrame::Video {
            payload: VideoFrameUnit::Av2 { unit },
            ..
        } = &key
        else {
            unreachable!()
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut mux = Mp4Muxer::new(file.reopen().unwrap());
        mux.write_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
            layer_id: None,
        })
        .unwrap();
        mux.write_frame(&key).unwrap();
        mux.finish().unwrap();

        for pace in [PaceMode::Realtime, PaceMode::Asap] {
            let stop = CancellationToken::new();
            let mut src = spawn_mp4_source(
                Mp4SourceConfig {
                    input: file.path().display().to_string(),
                    loop_input: true,
                    pace,
                    video_track: None,
                    audio_track: None,
                    cenc_keys: Default::default(),
                    include_subtitles: false,
                },
                stop.clone(),
            )
            .unwrap();
            let mut accepted = 0;
            timeout(Duration::from_secs(3), async {
                while accepted < if pace == PaceMode::Asap { 3 } else { 1 } {
                    if let MediaFrame::Video { frame_info, .. } = src.rx.recv().await.unwrap() {
                        assert_eq!(frame_info.timestamp.dts(), accepted * PERIOD);
                        assert_eq!(
                            frame_info.timestamp.decode_duration_ns().unwrap().get(),
                            PERIOD
                        );
                        accepted += 1;
                    }
                }
                if pace == PaceMode::Realtime {
                    // The repeated configuration can be sent immediately.
                    // Its dependent sample is not due for another minute.
                    while !matches!(src.rx.recv().await.unwrap(), MediaFrame::VideoConfig { .. }) {}
                    assert!(
                        timeout(Duration::from_millis(20), src.rx.recv())
                            .await
                            .is_err()
                    );
                } else {
                    while src.rx.capacity() != 0 {
                        tokio::task::yield_now().await;
                    }
                }
            })
            .await
            .unwrap();
            stop.cancel();
            let report = timeout(Duration::from_secs(3), src.task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            while let Some(frame) = src.rx.recv().await {
                accepted += u64::from(matches!(frame, MediaFrame::Video { .. }));
            }
            assert_eq!(report.frames_emitted, accepted);
        }
    }

    fn stale_ac3_bitrate(fragmented: bool) -> Vec<u8> {
        use codec_common::{
            FrameType,
            audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
        };
        use mp4_adapter::mux::{Fmp4Muxer, Mp4Muxer};
        let payload =
            bytes::Bytes::from_static(include_bytes!("../../../../codec/ac3/tests/surround.ac3"));
        let codec = AudioCodecCommon::AC3;
        let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
        let format = config.audio_format().unwrap();
        let frames = [
            MediaFrame::audio_config(0, config).unwrap(),
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    codec,
                    FrameType::CodedFrames,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    0,
                ),
                payload,
            },
        ];
        let mut output = std::io::Cursor::new(Vec::new());
        if fragmented {
            let mut mux = Fmp4Muxer::new(&mut output, Default::default());
            for frame in &frames {
                mux.write_frame(frame).unwrap();
            }
            mux.finish().unwrap();
        } else {
            let mut mux = Mp4Muxer::new(&mut output);
            for frame in &frames {
                mux.write_frame(frame).unwrap();
            }
            mux.finish().unwrap();
        }
        let mut wire = output.into_inner();
        let dac3 = wire.windows(4).position(|w| w == b"dac3").unwrap() + 4;
        wire[dac3 + 2] = 0;
        wire
    }

    #[test]
    fn only_an_explicit_exclusion_rules_out_the_other_track_before_opening() {
        let disabled = Some(Mp4TrackChoice::Disabled);
        let required = Some(Mp4TrackChoice::Id(7u32.try_into().unwrap()));
        let mut config = Mp4DemuxConfig::default();
        let mut select = |video, audio| TrackRequest { video, audio }.apply(&mut config);
        assert_eq!(select(required, None).unwrap(), None);
        assert_eq!(select(disabled, None).unwrap(), Some(SingleTrack::Audio));
        assert!(select(disabled, disabled).is_err());
        assert_eq!(
            select(required, disabled).unwrap(),
            Some(SingleTrack::Video)
        );
        assert_eq!(config.video_track_id, Some(7));
        assert!(config.include_video && !config.include_audio);
    }

    #[test]
    fn only_a_single_initialization_can_rule_out_a_companion_track() {
        let selected = |bytes| {
            let file = Mp4Demuxer::open(std::io::Cursor::new(bytes), Default::default()).unwrap();
            selected_single_track(&file)
        };
        for fragmented in [false, true] {
            let audio = stale_ac3_bitrate(fragmented);
            assert_eq!(selected(audio), Some(SingleTrack::Audio));
        }
        let part = stale_ac3_bitrate(true);
        assert_eq!(selected([&part[..], &part[..]].concat()), None);
    }

    #[test]
    fn stdin_announces_the_selected_track_before_an_inband_sample_arrives() {
        let movie = stale_ac3_bitrate(true);
        let input = Fmp4StreamDemuxer::open(movie.as_slice(), Default::default()).unwrap();
        let init = &movie[..input.bytes_read() as usize];
        let audio_id = input.file_info().audio_track_id.unwrap();
        for requested in [audio_id, audio_id + 1] {
            let config = Mp4DemuxConfig {
                audio_track_id: Some(requested),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(4);
            let (selection, tracks) = watch::channel(None);
            let result = read_stream(init, config, tx, CancellationToken::new(), Some(selection));
            if requested == audio_id {
                assert_eq!(result.unwrap().info.audio_track_id, Some(audio_id));
                assert_eq!(
                    *tracks.borrow(),
                    Some(PlaybackTracks {
                        audio: true,
                        video: false
                    })
                );
                assert!(matches!(rx.try_recv(), Ok(MediaFrame::Metadata { .. })));
            } else {
                assert!(result.is_err());
                assert_eq!(*tracks.borrow(), None);
            }
            // The init contains dac3 but no validated syncframe.
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn file_and_stdin_report_committed_ac3_correction_once() {
        use std::io::Write;
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(logs.writer())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        for fragmented in [false, true] {
            let wire = stale_ac3_bitrate(fragmented);
            let (tx, _rx) = mpsc::channel(8);
            let stop = CancellationToken::new();
            let summary = if fragmented {
                read_stream(wire.as_slice(), Default::default(), tx, stop, None).unwrap()
            } else {
                let mut file = tempfile::tempfile().unwrap();
                file.write_all(&wire).unwrap();
                file.rewind().unwrap();
                let demux = Mp4Demuxer::open(BufReader::new(file), Default::default()).unwrap();
                read_file(demux, false, tx, stop).unwrap()
            };
            let detail = info_to_detail(&summary.info, TrackRequest::default());
            assert_eq!(detail["last_ac3_correction"]["actual_bps"], 96_000);
            assert_eq!(
                detail["last_ac3_correction"]["track_id"],
                detail["audio_track_id"]
            );
        }
        assert_eq!(
            logs.contents()
                .matches("operation=\"mp4.confirm_audio\"")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn mp4_reader_closing_the_channel_does_not_hide_a_worker_panic() {
        let mut source = spawn_reader(
            "PRIVATE_INPUT".into(),
            PaceMode::Asap,
            TrackRequest::default(),
            CancellationToken::new(),
            |frames, _| {
                frames
                    .blocking_send(MediaFrame::Metadata {
                        timestamp_nano: 0,
                        metadata: Default::default(),
                    })
                    .unwrap();
                drop(frames);
                panic!("PRIVATE_READER_PANIC");
            },
        );
        assert!(matches!(
            source.rx.recv().await,
            Some(MediaFrame::Metadata { .. })
        ));
        let error = source.task.await.unwrap().unwrap_err();
        assert!(matches!(error, ClientError::Task(_)));
        assert!(
            find_source::<tokio::task::JoinError>(&error)
                .unwrap()
                .is_panic()
        );
        let message = error.public_message();
        assert!(message.contains("panic=true") && message.contains("sources/pacing.rs"));
        assert!(!format!("{message} {error:?}").contains("PRIVATE_"));
    }

    #[tokio::test]
    async fn mp4_reader_returns_typed_errors_even_if_the_consumer_has_stopped() {
        let source = spawn_reader(
            "-".into(),
            PaceMode::Asap,
            TrackRequest::default(),
            CancellationToken::new(),
            |frames, stop| {
                read_stream(
                    std::io::empty(),
                    Mp4DemuxConfig::default(),
                    frames,
                    stop,
                    None,
                )
            },
        );
        drop(source.rx);
        let error = source.task.await.unwrap().unwrap_err();
        assert!(matches!(
            find_source::<Mp4AdapterError>(&error),
            Some(Mp4AdapterError::MissingMoov)
        ));
        let message = error.public_message();
        for fact in ["mp4.open_demux", "stdin=true", "mp4.missing_moov"] {
            assert!(message.contains(fact), "{message}");
        }
    }
}
