use std::{io::Read, time::Instant};

use client_utils::{sink::SequencedMediaFrame, tap::NoopTap};
use httpflv_client::engine::{FlvStreamDemuxConfig, FlvStreamDemuxEngine};
use tokio::{fs::File, io::AsyncReadExt, sync::mpsc};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::stdin::{MediaStdin, was_stopped};
use crate::{
    cli::PaceMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceReport, sources::pacing::LoopPacer},
};

enum Input {
    File(File),
    Stdin(MediaStdin),
}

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
        let mut pacer = LoopPacer::new();

        let read_stop = cancel.child_token();
        let _stop_reader_on_drop = read_stop.clone().drop_guard();
        'input: loop {
            let mut reader = if is_stdin {
                Input::Stdin(
                    MediaStdin::open(read_stop.clone()).ctx(ClientError::FlvInput, |error| {
                        frame!("flv.open_input", stdin = true).with_reason(error.diagnostic())
                    })?,
                )
            } else {
                Input::File(
                    File::open(&input)
                        .await
                        .ctx(ClientError::FlvInput, |error| {
                            frame!("flv.open_input", bytes_read = total_bytes)
                                .with_reason(error.diagnostic())
                        })?,
                )
            };

            let mut demux = FlvStreamDemuxEngine::new(FlvStreamDemuxConfig::default());
            let mut tap = NoopTap;
            let mut buf = vec![0u8; 16 * 1024];
            let mut out = Vec::new();

            loop {
                let read = match reader {
                    Input::File(ref mut file) => tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break 'input,
                        result = file.read(&mut buf) => result,
                    },
                    Input::Stdin(mut stdin) => {
                        let (input, returned, result) = tokio::task::spawn_blocking(move || {
                            let result = stdin.read(&mut buf);
                            (stdin, buf, result)
                        })
                        .await
                        .map_err(ClientError::task_failure)?;
                        reader = Input::Stdin(input);
                        buf = returned;
                        if matches!(&result, Err(err) if was_stopped(err)) {
                            break 'input;
                        }
                        result
                    }
                };
                let n = read.ctx(ClientError::FlvInput, |error| {
                    frame!("flv.read_input", stdin = is_stdin, bytes_read = total_bytes)
                        .with_reason(error.diagnostic())
                })?;
                if n == 0 {
                    demux.finish_eof().ctx(ClientError::FlvInput, |error| {
                        frame!(
                            "flv.finish_input",
                            stdin = is_stdin,
                            bytes_read = total_bytes
                        )
                        .with_reason(error.diagnostic())
                    })?;
                    break;
                }
                total_bytes += n as u64;
                let decoded = demux
                    .push_bytes(&buf[..n], Instant::now(), &mut tap, &mut out)
                    .ctx(ClientError::FlvInput, |error| {
                        frame!(
                            "flv.decode_input",
                            stdin = is_stdin,
                            bytes_read = total_bytes
                        )
                        .with_reason(error.diagnostic())
                    });

                // An error in the same read must not discard already committed tags.
                for SequencedMediaFrame { frame, .. } in out.drain(..) {
                    if !pacer.send(frame, pace, &cancel, &tx).await {
                        decoded?;
                        break 'input;
                    }
                }
                decoded?;
            }

            if !loop_input || is_stdin || cancel.is_cancelled() {
                break;
            }
            pacer.start_next_loop(33_333_333);
        }

        Ok(SourceReport {
            kind: "flv".into(),
            target: Some(input),
            frames_emitted: pacer.frames_emitted(),
            bytes_received: Some(total_bytes),
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: None,
        })
    });

    Ok(MediaSourceHandle {
        stop,
        rx,
        task,
        capabilities: Default::default(),
    })
}
