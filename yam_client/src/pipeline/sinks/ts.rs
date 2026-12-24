use std::{io::Write, path::PathBuf};

use bytes::BytesMut;
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use tokio_util::sync::CancellationToken;

use crate::{
    errors::{ClientError, ClientResult},
    pipeline::{MediaSinkHandle, SinkReport},
};

use super::recording::spawn_recording;

pub fn spawn_ts_file_sink(path: PathBuf, cancel: CancellationToken) -> MediaSinkHandle {
    spawn_recording(path, cancel, move |writer, mut rx, stop| {
        write_ts(writer, std::iter::from_fn(|| rx.blocking_recv()), &stop)
    })
}

fn write_ts(
    writer: &mut impl Write,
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
            writer.write_all(&buf)?;
            bytes_written += buf.len() as u64;
        }
        if frame.is_video_key_frame() {
            keyframes += 1;
        }
        frames_consumed += 1;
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
