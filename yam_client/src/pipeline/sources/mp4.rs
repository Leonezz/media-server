use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
    time::Instant,
};

use media_core::MediaFrame;
use mp4_adapter::{
    Mp4FileKind,
    demux::{Mp4DemuxConfig, Mp4Demuxer, Mp4FileInfo, looks_like_mp4},
    stream::Fmp4StreamDemuxer,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    cli::PaceMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceReport, join_result, sources::pacing::LoopPacer},
};

crate::cli::debug_options!(
    Mp4SourceConfig,
    loop_input,
    pace,
    video_track_id,
    audio_track_id,
    include_subtitles
);

#[derive(Clone)]
pub struct Mp4SourceConfig {
    pub input: String,
    pub loop_input: bool,
    pub pace: PaceMode,
    pub video_track_id: Option<u32>,
    pub audio_track_id: Option<u32>,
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

fn info_to_detail(info: &Mp4FileInfo) -> serde_json::Value {
    serde_json::json!({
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
    })
}

pub fn spawn_mp4_source(
    cfg: Mp4SourceConfig,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    let is_stdin = cfg.input == "-";
    if is_stdin && cfg.loop_input {
        return Err(ClientError::InvalidArgument(
            "--loop cannot be used with stdin ('-') MP4 input".into(),
        ));
    }

    let demux_cfg = Mp4DemuxConfig {
        video_track_id: cfg.video_track_id,
        audio_track_id: cfg.audio_track_id,
        include_video: true,
        include_audio: true,
        cenc_keys: cfg.cenc_keys,
        fallback_constant_iv: None,
        include_subtitles: cfg.include_subtitles,
    };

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

    Ok(spawn_reader(
        cfg.input,
        cfg.pace,
        cancel,
        move |frames, stop| {
            if let Some(demux) = initial_demux {
                read_file(demux, cfg.loop_input, frames, stop)
            } else {
                let stdin = std::io::stdin();
                read_stream(BufReader::new(stdin.lock()), demux_cfg, frames, stop)
            }
        },
    ))
}

type Frames = mpsc::Sender<(usize, MediaFrame)>;

fn read_file(
    mut demux: Mp4Demuxer<BufReader<File>>,
    loop_input: bool,
    frames: Frames,
    stop: CancellationToken,
) -> ClientResult<ReadSummary> {
    let mut pass = 0usize;
    let mut summary = ReadSummary {
        info: demux.file_info().clone(),
        bytes_received: demux.file_len(),
    };
    loop {
        while !stop.is_cancelled() {
            let Some(frame) = demux.next_frame().ctx(ClientError::Mp4Input, |err| {
                frame!("mp4.read_frame", stdin = false, pass).with_reason(err.diagnostic())
            })?
            else {
                break;
            };
            if frames.blocking_send((pass, frame)).is_err() {
                // The first fragment may have resolved the MPEG audio layer
                // even if the consumer stopped during this sample.
                if pass == 0 && summary.info.is_fragmented {
                    summary.info = demux.file_info().clone();
                }
                return Ok(summary);
            }
        }
        // A fragmented recording learns the final track statistics while
        // reading. Do not replace a complete first pass with a partial replay.
        if pass == 0 && summary.info.is_fragmented {
            summary.info = demux.file_info().clone();
        }
        if !loop_input || stop.is_cancelled() {
            return Ok(summary);
        }
        demux.rewind().ctx(ClientError::Mp4Input, |err| {
            frame!("mp4.rewind", pass).with_reason(err.diagnostic())
        })?;
        pass += 1;
    }
}

fn read_stream(
    reader: impl Read,
    config: Mp4DemuxConfig,
    frames: Frames,
    stop: CancellationToken,
) -> ClientResult<ReadSummary> {
    let mut stream = Fmp4StreamDemuxer::open(reader, config).ctx(ClientError::Mp4Input, |err| {
        frame!("mp4.open_demux", stdin = true).with_reason(err.diagnostic())
    })?;
    while !stop.is_cancelled() {
        let Some(frame) = stream.next_frame().ctx(ClientError::Mp4Input, |err| {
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
        if frames.blocking_send((0, frame)).is_err() {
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
    cancel: CancellationToken,
    read: impl FnOnce(Frames, CancellationToken) -> ClientResult<ReadSummary> + Send + 'static,
) -> MediaSourceHandle {
    let (tx, rx) = mpsc::channel(64);
    let stop = cancel.child_token();
    let cancel = stop.clone();
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut pacer = LoopPacer::new();
        let (raw_tx, mut raw_rx) = mpsc::channel(32);
        let reader_cancel = cancel.clone();
        let reader = tokio::task::spawn_blocking(move || read(raw_tx, reader_cancel));
        let mut pass = 0;
        while let Some((index, frame)) = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            recv = raw_rx.recv() => recv,
        } {
            if index > pass {
                pacer.start_next_loop(33_333_333);
                pass = index;
            }
            if !pacer.send(frame, pace, &cancel, &tx).await {
                break;
            }
        }
        // Closing the receiver releases a blocked producer. Only the join
        // tells us whether it reached EOF, failed to demux or panicked.
        drop(raw_rx);
        let summary = join_result(reader.await)?;
        Ok(SourceReport {
            kind: "mp4".into(),
            target: Some(input),
            frames_emitted: pacer.frames_emitted(),
            bytes_received: Some(summary.bytes_received),
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: Some(info_to_detail(&summary.info)),
        })
    });

    MediaSourceHandle {
        stop,
        rx,
        task,
        keyframe_tx: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mp4_adapter::errors::Mp4AdapterError;
    use yams_diagnostics::find_source;

    #[tokio::test]
    async fn mp4_reader_closing_the_channel_does_not_hide_a_worker_panic() {
        let mut source = spawn_reader(
            "PRIVATE_INPUT".into(),
            PaceMode::Asap,
            CancellationToken::new(),
            |frames, _| {
                frames
                    .blocking_send((
                        0,
                        MediaFrame::Metadata {
                            timestamp_nano: 0,
                            metadata: Default::default(),
                        },
                    ))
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
        assert!(message.contains("panic=true") && message.contains("sources/mp4.rs"));
        assert!(!format!("{message} {error:?}").contains("PRIVATE_"));
    }

    #[tokio::test]
    async fn mp4_reader_returns_typed_errors_even_if_the_consumer_has_stopped() {
        let source = spawn_reader(
            "-".into(),
            PaceMode::Asap,
            CancellationToken::new(),
            |frames, stop| read_stream(std::io::empty(), Mp4DemuxConfig::default(), frames, stop),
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
