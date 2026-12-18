use std::{
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    time::Instant,
};

use media_core::MediaFrame;
use mp4_adapter::{
    demux::{Mp4DemuxConfig, Mp4Demuxer, Mp4FileInfo},
    stream::Fmp4StreamDemuxer,
};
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

/// Detect whether `path` refers to an MP4 / fMP4 / QuickTime ISOBMFF file by extension or `ftyp`/`styp` magic bytes.
pub fn is_mp4_file_path(path: &str) -> bool {
    let p = Path::new(path);
    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "mp4" | "m4v" | "m4a" | "m4s" | "mov" | "cmfv" | "cmfa"
        ) {
            return true;
        }
    }
    if let Ok(mut file) = File::open(p) {
        let mut head = [0u8; 8];
        if file.read_exact(&mut head).is_ok() && (&head[4..8] == b"ftyp" || &head[4..8] == b"styp")
        {
            return true;
        }
    }
    false
}

enum Mp4StreamEvent {
    Info(Mp4FileInfo),
    Frame(usize, MediaFrame),
    BytesRead(u64),
}

fn info_to_detail(info: Option<&Mp4FileInfo>) -> serde_json::Value {
    match info {
        Some(info) => serde_json::json!({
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
        }),
        None => serde_json::json!({}),
    }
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
    };

    let (initial_demux, initial_info, initial_bytes) = if !is_stdin {
        let path = PathBuf::from(&cfg.input);
        let file = File::open(&path)?;
        let bytes_received = file.metadata().map(|m| m.len()).unwrap_or(0);
        let demux = Mp4Demuxer::open(BufReader::new(file), demux_cfg.clone())?;
        let info = demux.file_info().clone();
        if info.has_b_frames {
            tracing::info!(
                target: "mp4_source",
                input = %cfg.input,
                "MP4 video track contains B-frames (PTS != DTS); RTMP/RTSP/MoQ support B-frames while WebRTC WHIP usually requires baseline no-B-frames"
            );
        }
        (Some(demux), Some(info), bytes_received)
    } else {
        (None, None, 0)
    };

    let (tx, rx) = mpsc::channel(64);
    let stop = cancel.child_token();
    let cancel = stop.clone();
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut total_emitted = 0u64;
        let mut pacer = LoopPacer::new();
        let mut info = initial_info;
        let mut bytes_received = initial_bytes;

        let (raw_tx, mut raw_rx) = mpsc::channel::<ClientResult<Mp4StreamEvent>>(32);
        let reader_cancel = cancel.clone();
        let loop_input = cfg.loop_input;
        let reader_handle = tokio::task::spawn_blocking(move || {
            if let Some(mut demux) = initial_demux {
                let mut loop_idx = 0usize;
                loop {
                    loop {
                        if reader_cancel.is_cancelled() {
                            return;
                        }
                        match demux.next_frame() {
                            Ok(Some(frame)) => {
                                if raw_tx
                                    .blocking_send(Ok(Mp4StreamEvent::Frame(loop_idx, frame)))
                                    .is_err()
                                {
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
                    if loop_idx == 0
                        && demux.file_info().is_fragmented
                        && raw_tx
                            .blocking_send(Ok(Mp4StreamEvent::Info(demux.file_info().clone())))
                            .is_err()
                    {
                        return;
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
            } else {
                let stdin = std::io::stdin();
                let locked = stdin.lock();
                let mut stream = match Fmp4StreamDemuxer::open(BufReader::new(locked), demux_cfg) {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = raw_tx.blocking_send(Err(err.into()));
                        return;
                    }
                };
                if raw_tx
                    .blocking_send(Ok(Mp4StreamEvent::Info(stream.file_info().clone())))
                    .is_err()
                {
                    return;
                }
                loop {
                    if reader_cancel.is_cancelled() {
                        break;
                    }
                    match stream.next_frame() {
                        Ok(Some(frame)) => {
                            if raw_tx
                                .blocking_send(Ok(Mp4StreamEvent::Frame(0, frame)))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let _ = raw_tx.blocking_send(Err(err.into()));
                            return;
                        }
                    }
                }
                let _ = raw_tx.blocking_send(Ok(Mp4StreamEvent::Info(stream.file_info().clone())));
                let _ = raw_tx.blocking_send(Ok(Mp4StreamEvent::BytesRead(stream.bytes_read())));
            }
        });

        let mut cur_loop_idx = 0usize;
        while let Some(item) = tokio::select! {
            _ = cancel.cancelled() => None,
            recv = raw_rx.recv() => recv,
        } {
            match item? {
                Mp4StreamEvent::Info(opened_info) => {
                    info = Some(opened_info);
                }
                Mp4StreamEvent::BytesRead(bytes) => {
                    bytes_received = bytes;
                }
                Mp4StreamEvent::Frame(loop_idx, mut frame) => {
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
            }
        }

        drop(raw_rx);
        let _ = reader_handle.await;
        Ok(SourceReport {
            kind: "mp4".into(),
            target: Some(cfg.input),
            frames_emitted: total_emitted,
            bytes_received,
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: Some(info_to_detail(info.as_ref())),
        })
    });

    Ok(MediaSourceHandle {
        stop,
        rx,
        task,
        keyframe_tx: None,
    })
}
