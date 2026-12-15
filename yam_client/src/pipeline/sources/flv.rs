use std::{path::PathBuf, time::Instant};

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
    pipeline::{MediaSourceHandle, SourceReport, sources::pacing::LoopPacer},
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
    let stop = cancel.child_token();
    let cancel = stop.clone();
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut total_bytes = 0u64;
        let mut total_emitted = 0u64;
        let mut pacer = LoopPacer::new();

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
                    if !pacer.pace_and_shift(&mut frame, pace, &cancel).await {
                        return Ok(SourceReport {
                            kind: "flv".into(),
                            target: Some(input),
                            frames_emitted: total_emitted,
                            bytes_received: total_bytes,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            detail: None,
                        });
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
            pacer.start_next_loop(33_333_333);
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
        stop,
        rx,
        task,
        keyframe_tx: None,
    })
}
