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
    spawn_recording(path, cancel, move |writer, rx, stop| {
        write_ts(writer, rx, &stop)
    })
}

fn write_ts(
    stage: &mut RecordingStage,
    frames: impl IntoIterator<Item = ClientResult<MediaFrame>>,
    stop: &CancellationToken,
) -> ClientResult<SinkReport> {
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig::default())?;
    let mut buf = BytesMut::new();
    let mut frames_consumed = 0u64;
    let mut bytes_written = 0u64;
    let mut keyframes = 0u64;

    for frame in frames {
        let frame = frame?;
        // The driver also stops empty recordings at a duration limit.
        // Drain queued metadata and configuration so the driver can report that limit.
        let media = matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });
        if media && stop.is_cancelled() {
            return Err(ClientError::ClientUtils(
                client_utils::errors::ClientUtilsError::Cancelled,
            ));
        }
        buf.clear();
        mux.push_frame(&frame, &mut buf)?;
        if !buf.is_empty() {
            stage.writer()?.write_all(&buf)?;
            bytes_written += buf.len() as u64;
            if media {
                frames_consumed += 1;
                keyframes += u64::from(frame.is_video_key_frame());
            }
        }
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
    async fn av2_cannot_replace_a_ts_recording() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoFrameInfo, reader::parse_to_nal_units},
        };
        use mpegts_adapter::MpegTsAdapterError;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording.ts");
        std::fs::write(&path, b"existing").unwrap();
        let sink = spawn_ts_file_sink(path.clone(), CancellationToken::new());
        let ivf = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
        let frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap(),
        };
        sink.tx.send(frame).await.unwrap();
        drop(sink.tx);
        assert!(matches!(
            sink.task.await.unwrap(),
            Err(ClientError::MpegTsAdapter(
                MpegTsAdapterError::UnsupportedVideoCodec(VideoCodecCommon::AV2)
            ))
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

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
            // A zero-media limit may stop the worker before it sees queued metadata.
            sink.tx
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Default::default(),
                })
                .await
                .unwrap();
            drop(sink.tx);
            assert!(matches!(sink.task.await.unwrap(),
                Ok(crate::pipeline::SinkCompletion::Complete(report)) if report.bytes_sent == 0));
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
