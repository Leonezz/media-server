use std::{io::Write, path::PathBuf};

use bytes::BytesMut;
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use tokio_util::sync::CancellationToken;

use crate::{
    errors::{ClientError, ClientResult},
    pipeline::{MediaSinkHandle, SinkReport},
};

use super::recording::{RecordingStage, spawn_recording};

pub fn spawn_ts_file_sink(path: PathBuf, cancel: CancellationToken) -> MediaSinkHandle {
    spawn_recording(path, cancel, move |writer, mut rx, stop| {
        write_ts(writer, std::iter::from_fn(|| rx.blocking_recv()), &stop)
    })
}

fn write_ts(
    stage: &mut RecordingStage,
    frames: impl IntoIterator<Item = MediaFrame>,
    stop: &CancellationToken,
) -> ClientResult<SinkReport> {
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default())?;
    let mut buf = BytesMut::new();
    let mut frames_consumed = 0u64;
    let mut bytes_written = 0u64;
    let mut keyframes = 0u64;

    for frame in frames {
        if stop.is_cancelled() {
            return Err(ClientError::ClientUtils(
                client_utils::errors::ClientUtilsError::Cancelled,
            ));
        }
        buf.clear();
        mux.push_frame(&frame, &mut buf)?;
        if !buf.is_empty() {
            stage.writer()?.write_all(&buf)?;
            bytes_written += buf.len() as u64;
        }
        if frame.is_video_key_frame() {
            keyframes += 1;
        }
        frames_consumed += 1;
    }

    if bytes_written == 0 && !stop.is_cancelled() {
        return Err(ClientError::NoTsMedia);
    }
    Ok(SinkReport {
        kind: "ts-file".into(),
        target: None,
        frames_consumed,
        bytes_sent: bytes_written,
        elapsed_ms: 0,
        stats: None,
        detail: Some(serde_json::json!({
            "keyframes": keyframes,
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_ts_waits_for_muxed_data_and_preserves_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording.ts");
        std::fs::write(&path, b"existing").unwrap();
        for target in [path.clone(), dir.path().join("missing/empty.ts")] {
            let sink = spawn_ts_file_sink(target.clone(), CancellationToken::new());
            drop(sink.tx);
            assert!(matches!(
                sink.task.await.unwrap(),
                Err(ClientError::NoTsMedia)
            ));
            let cancel = CancellationToken::new();
            cancel.cancel();
            let sink = spawn_ts_file_sink(target, cancel);
            drop(sink.tx);
            assert!(matches!(sink.task.await.unwrap(),
                Ok(crate::pipeline::SinkCompletion::Complete(report)) if report.bytes_sent == 0));
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
