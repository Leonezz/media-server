use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use client_utils::{sink::SequencedMediaFrame, tap::NoopTap};
use httpflv_client::engine::{FlvStreamDemuxConfig, FlvStreamDemuxEngine};
use media_core::MediaFrame;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use crate::{
    cli::PaceMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceReport},
};

pub fn spawn_flv_source(
    input: String,
    loop_input: bool,
    pace: PaceMode,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    let is_stdin = input == "-";
    if is_stdin && loop_input {
        return Err(ClientError::InvalidArgument(
            "--loop cannot be used with stdin ('-') FLV input".into(),
        ));
    }

    let (tx, rx) = mpsc::channel(64);
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut total_bytes = 0u64;
        let mut total_emitted = 0u64;
        let mut base_offset_ns = 0u64;

        loop {
            let mut reader: Box<dyn AsyncRead + Unpin + Send> = if is_stdin {
                Box::new(tokio::io::stdin())
            } else {
                let path = PathBuf::from(&input);
                Box::new(File::open(&path).await?)
            };

            let mut demux = FlvStreamDemuxEngine::new(FlvStreamDemuxConfig::default());
            let mut tap = NoopTap;
            let mut buf = vec![0u8; 16 * 1024];
            let mut out = Vec::new();
            let mut first_pts_ns: Option<u64> = None;
            let mut last_pts_ns: u64 = 0;
            let loop_wall_start = Instant::now();

            loop {
                let n = tokio::select! {
                    _ = cancel.cancelled() => {
                        return Ok(SourceReport {
                            kind: "flv".into(),
                            target: Some(input),
                            frames_emitted: total_emitted,
                            bytes_received: total_bytes,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            detail: None,
                        });
                    }
                    res = reader.read(&mut buf) => res?,
                };
                if n == 0 {
                    break;
                }
                total_bytes += n as u64;
                demux.push_bytes(&buf[..n], Instant::now(), &mut tap, &mut out)?;

                for SequencedMediaFrame { mut frame, .. } in out.drain(..) {
                    if let Some(pts_ns) = frame_timestamp_ns(&frame) {
                        let origin = *first_pts_ns.get_or_insert(pts_ns);
                        let rel_ns = pts_ns.saturating_sub(origin);
                        last_pts_ns = last_pts_ns.max(rel_ns);
                        if pace == PaceMode::Realtime {
                            let target_elapsed = Duration::from_nanos(rel_ns);
                            let wall_elapsed = loop_wall_start.elapsed();
                            if target_elapsed > wall_elapsed {
                                tokio::select! {
                                    _ = cancel.cancelled() => {
                                        return Ok(SourceReport {
                                            kind: "flv".into(),
                                            target: Some(input),
                                            frames_emitted: total_emitted,
                                            bytes_received: total_bytes,
                                            elapsed_ms: started.elapsed().as_millis() as u64,
                                            detail: None,
                                        });
                                    }
                                    _ = tokio::time::sleep(target_elapsed - wall_elapsed) => {}
                                }
                            }
                        }
                        if base_offset_ns > 0 {
                            shift_frame_timestamp(
                                &mut frame,
                                base_offset_ns.saturating_sub(origin),
                            );
                        }
                    }
                    if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                        total_emitted += 1;
                    }
                    if tx.send(frame).await.is_err() {
                        return Ok(SourceReport {
                            kind: "flv".into(),
                            target: Some(input),
                            frames_emitted: total_emitted,
                            bytes_received: total_bytes,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            detail: None,
                        });
                    }
                }
            }

            if !loop_input || is_stdin || cancel.is_cancelled() {
                break;
            }
            base_offset_ns = base_offset_ns
                .saturating_add(last_pts_ns)
                .saturating_add(33_333_333);
        }

        Ok(SourceReport {
            kind: "flv".into(),
            target: Some(input),
            frames_emitted: total_emitted,
            bytes_received: total_bytes,
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: None,
        })
    });

    Ok(MediaSourceHandle {
        rx,
        task,
        keyframe_tx: None,
    })
}

fn frame_timestamp_ns(frame: &MediaFrame) -> Option<u64> {
    match frame {
        MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
        MediaFrame::Audio { frame_info, .. } => Some(frame_info.timestamp_nano),
        _ => None,
    }
}

fn shift_frame_timestamp(frame: &mut MediaFrame, delta_ns: u64) {
    match frame {
        MediaFrame::Video { frame_info, .. } => {
            let pts = frame_info.timestamp.pts().saturating_add(delta_ns);
            let dts = frame_info.timestamp.dts().saturating_add(delta_ns);
            frame_info.timestamp.set_pts(pts).set_dts(dts);
        }
        MediaFrame::Audio { frame_info, .. } => {
            frame_info.timestamp_nano = frame_info.timestamp_nano.saturating_add(delta_ns);
        }
        MediaFrame::VideoConfig { timestamp_nano, .. }
        | MediaFrame::AudioConfig { timestamp_nano, .. }
        | MediaFrame::Metadata { timestamp_nano, .. } => {
            *timestamp_nano = timestamp_nano.saturating_add(delta_ns);
        }
    }
}
