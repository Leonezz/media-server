use std::{
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    time::Instant,
};

use media_core::MediaFrame;
use mp4_adapter::demux::{Mp4DemuxConfig, Mp4Demuxer};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::PaceMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceReport, sources::pacing::LoopPacer},
};

#[derive(Debug, Clone)]
pub struct Mp4SourceConfig {
    pub input: String,
    pub loop_input: bool,
    pub pace: PaceMode,
    pub video_track_id: Option<u32>,
    pub audio_track_id: Option<u32>,
}

/// Detect whether `path` refers to an MP4 / QuickTime ISOBMFF file by extension or `ftyp` magic bytes.
pub fn is_mp4_file_path(path: &str) -> bool {
    let p = Path::new(path);
    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if matches!(lower.as_str(), "mp4" | "m4v" | "m4a" | "mov") {
            return true;
        }
    }
    if let Ok(mut file) = File::open(p) {
        let mut head = [0u8; 8];
        if file.read_exact(&mut head).is_ok() && &head[4..8] == b"ftyp" {
            return true;
        }
    }
    false
}

pub fn spawn_mp4_source(
    cfg: Mp4SourceConfig,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    if cfg.input == "-" {
        return Err(ClientError::InvalidArgument(
            "MP4 stdin ('-') input is not supported in Phase 1 (standard MP4 requires seekable files)"
                .into(),
        ));
    }

    let path = PathBuf::from(&cfg.input);
    let file = File::open(&path)?;
    let bytes_received = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut demux = Mp4Demuxer::open(
        BufReader::new(file),
        Mp4DemuxConfig {
            video_track_id: cfg.video_track_id,
            audio_track_id: cfg.audio_track_id,
            include_video: true,
            include_audio: true,
        },
    )?;
    let info = demux.file_info().clone();
    if info.has_b_frames {
        tracing::info!(
            target: "mp4_source",
            input = %cfg.input,
            "MP4 video track contains B-frames (PTS != DTS); RTMP/RTSP/MoQ support B-frames while WebRTC WHIP usually requires baseline no-B-frames"
        );
    }

    let (tx, rx) = mpsc::channel(64);
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut total_emitted = 0u64;
        let mut pacer = LoopPacer::new();

        let make_report = |total_emitted| SourceReport {
            kind: "mp4".into(),
            target: Some(cfg.input.clone()),
            frames_emitted: total_emitted,
            bytes_received,
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: Some(serde_json::json!({
                "major_brand": info.major_brand,
                "duration_ms": info.duration_ns / 1_000_000,
                "video_track_id": info.video_track_id,
                "video_codec": info.video_codec.map(|c| c.get_codec_name()),
                "width": info.width,
                "height": info.height,
                "audio_track_id": info.audio_track_id,
                "audio_codec": info.audio_codec.map(|c| c.get_codec_name()),
                "sample_rate": info.sample_rate,
                "channels": info.channels,
                "has_b_frames": info.has_b_frames,
            })),
        };

        let (raw_tx, mut raw_rx) = mpsc::channel::<ClientResult<(usize, MediaFrame)>>(32);
        let reader_cancel = cancel.clone();
        let loop_input = cfg.loop_input;
        let reader_handle = tokio::task::spawn_blocking(move || {
            let mut loop_idx = 0usize;
            loop {
                loop {
                    if reader_cancel.is_cancelled() {
                        return;
                    }
                    match demux.next_frame() {
                        Ok(Some(frame)) => {
                            if raw_tx.blocking_send(Ok((loop_idx, frame))).is_err() {
                                return;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let _ = raw_tx.blocking_send(Err(err.into()));
                            return;
                        }
                    }
                }
                if !loop_input || reader_cancel.is_cancelled() {
                    break;
                }
                if let Err(err) = demux.rewind() {
                    let _ = raw_tx.blocking_send(Err(err.into()));
                    return;
                }
                loop_idx += 1;
            }
        });

        let mut cur_loop_idx = 0usize;
        while let Some(item) = tokio::select! {
            _ = cancel.cancelled() => None,
            recv = raw_rx.recv() => recv,
        } {
            let (loop_idx, mut frame) = item?;
            if loop_idx > cur_loop_idx {
                pacer.start_next_loop(33_333_333);
                cur_loop_idx = loop_idx;
            }
            if !pacer.pace_and_shift(&mut frame, cfg.pace, &cancel).await {
                break;
            }
            if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                total_emitted += 1;
            }
            if tx.send(frame).await.is_err() {
                break;
            }
        }

        drop(raw_rx);
        let _ = reader_handle.await;
        Ok(make_report(total_emitted))
    });

    Ok(MediaSourceHandle {
        rx,
        task,
        keyframe_tx: None,
    })
}
