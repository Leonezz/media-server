use std::{io::Write, path::PathBuf};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use flv_adapter::{FlvMuxState, errors::FlvAdapterError};
use flv_formats::header::FLVHeader;
use media_core::MediaFrame;
use tokio_util::sync::CancellationToken;
use wire_codec::WireEncode;
use yams_diagnostics::{DiagnosticReport, reason};

use crate::{
    cli::FlvOutputMode,
    pipeline::{MediaSinkHandle, SinkReport},
};

use super::recording::spawn_recording;

const MAX_PRE_MEDIA_FLV_BYTES: usize = 1024 * 1024;

pub fn spawn_flv_file_sink(
    path: PathBuf,
    mode: FlvOutputMode,
    cancel: CancellationToken,
) -> MediaSinkHandle {
    spawn_recording(path, cancel, move |writer, mut rx, stop| {
        let mut header_flushed = false;
        let mut pre_media_buf = Vec::new();
        let mut mux_state = FlvMuxState::default();
        let mut frames_consumed = 0u64;
        let mut bytes_written = 0u64;
        let mut skipped = 0u64;
        let mut first_skip = None;
        let emit_mod_ex = matches!(mode, FlvOutputMode::EnhancedModex);

        while let Some(frame) = rx.blocking_recv() {
            if matches!(mode, FlvOutputMode::Standard) && !is_standard_flv_compatible(&frame) {
                continue;
            }
            let tag = match mux_state.mux(&frame, emit_mod_ex) {
                Ok(tag) => tag,
                Err(err @ (FlvAdapterError::RemuxFailed(_) | FlvAdapterError::EncodeVideo(_))) => {
                    skipped += 1;
                    if first_skip.is_none() && tracing::enabled!(tracing::Level::WARN) {
                        first_skip = Some(
                            DiagnosticReport::capture(&err)
                                .with_fallback(reason!("flv.incompatible_frame")),
                        );
                    }
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            let tag_bytes = tag.encode_to_bytes()?;
            let prev_tag_size = (tag_bytes.len() as u32).to_be_bytes();
            let is_media = matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });

            if !is_media && !header_flushed {
                if pre_media_buf
                    .len()
                    .saturating_add(tag_bytes.len())
                    .saturating_add(4)
                    > MAX_PRE_MEDIA_FLV_BYTES
                {
                    return Err(FlvAdapterError::RemuxFailed(
                        "FLV pre-media metadata/config exceeded buffer limit".into(),
                    )
                    .into());
                }
                pre_media_buf.extend_from_slice(&tag_bytes);
                pre_media_buf.extend_from_slice(&prev_tag_size);
                continue;
            }

            if !header_flushed {
                let header = FLVHeader::new(true, true);
                let hdr_bytes = header.encode_to_bytes()?;
                writer.write_all(&hdr_bytes)?;
                writer.write_all(&0u32.to_be_bytes())?;
                bytes_written += (FLVHeader::LEN + 4) as u64;
                if !pre_media_buf.is_empty() {
                    writer.write_all(&pre_media_buf)?;
                    bytes_written += pre_media_buf.len() as u64;
                    pre_media_buf.clear();
                    pre_media_buf.shrink_to_fit();
                }
                header_flushed = true;
            }

            writer.write_all(&tag_bytes)?;
            writer.write_all(&prev_tag_size)?;
            bytes_written += (tag_bytes.len() + 4) as u64;
            if is_media {
                frames_consumed += 1;
            }
        }

        if frames_consumed == 0 {
            if stop.is_cancelled() {
                return Ok(SinkReport {
                    kind: "flv-file".into(),
                    frames_consumed: 0,
                    bytes_sent: 0,
                    ..Default::default()
                });
            }
            return Err(
                FlvAdapterError::RemuxFailed("no compatible FLV media frames".into()).into(),
            );
        }

        // Report degradation once. A zero-media recording already fails above.
        if let Some(report) = first_skip {
            tracing::warn!(operation = "recording.flv", skipped, frames_consumed, code = report.code(),
                truncated = report.truncated(), error = %report, "skipped incompatible FLV frames");
        }
        Ok(SinkReport {
            kind: "flv-file".into(),
            detail: (skipped > 0).then(|| serde_json::json!({ "skipped_frames": skipped })),
            frames_consumed,
            bytes_sent: bytes_written,
            ..Default::default()
        })
    })
}

fn is_standard_flv_compatible(frame: &MediaFrame) -> bool {
    match frame {
        MediaFrame::VideoConfig { config, .. } => {
            matches!(
                VideoCodecCommon::from(config.as_ref()),
                VideoCodecCommon::AVC
            )
        }
        MediaFrame::Video { frame_info, .. } => {
            matches!(frame_info.codec_id, VideoCodecCommon::AVC)
        }
        MediaFrame::AudioConfig { config, .. } => {
            matches!(
                AudioCodecCommon::from(config.as_ref()),
                AudioCodecCommon::AAC
            )
        }
        MediaFrame::Audio { frame_info, .. } => {
            matches!(frame_info.codec_id, AudioCodecCommon::AAC)
        }
        MediaFrame::Metadata { .. } => true,
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use crate::{
        cli::SyntheticArgs,
        pipeline::sources::{flv::spawn_flv_source, synthetic::spawn_synthetic_source},
    };

    use super::*;

    #[tokio::test]
    async fn flv_file_sink_and_source_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roundtrip.flv");

        let cancel = CancellationToken::new();
        let src = spawn_synthetic_source(SyntheticArgs::default(), cancel.clone()).unwrap();
        let sink = spawn_flv_file_sink(path.clone(), FlvOutputMode::Enhanced, cancel.clone());

        let report = crate::pipeline::run_fanout_pump(
            src,
            vec![sink],
            Some(std::time::Duration::from_millis(350)),
            None,
            cancel,
        )
        .await
        .unwrap();
        assert!(report.sinks[0].frames_consumed > 0);
        assert!(report.sinks[0].bytes_sent > 13);

        let cancel2 = CancellationToken::new();
        let src2 = spawn_flv_source(
            path.display().to_string(),
            false,
            crate::cli::PaceMode::Asap,
            cancel2.clone(),
        )
        .unwrap();
        let stats = crate::pipeline::sinks::stats::spawn_stats_sink("stats");
        let report2 = crate::pipeline::run_fanout_pump(src2, vec![stats], None, None, cancel2)
            .await
            .unwrap();
        let snap = report2.sinks[0].stats.as_ref().unwrap();
        assert_eq!(snap.video_codec.as_deref(), Some("H264"));
        assert_eq!(snap.audio_codec.as_deref(), Some("OPUS"));
        assert!(snap.video_frames > 0);
        assert!(snap.audio_frames > 0);
    }

    #[tokio::test]
    async fn recording_skips_oversize_nalus_and_keeps_compatible_media() {
        use crate::pipeline::SinkCompletion;
        use flv_adapter::FlvDemuxState;
        use flv_formats::tag::flv_tag_header::FLVTagType;

        let mut demux = FlvDemuxState::default();
        let mut decode = |payload: Vec<u8>| {
            demux
                .demux_body(FLVTagType::Video, 100, payload.into())
                .unwrap()
                .pop()
                .unwrap()
        };
        let config = |width| {
            vec![
                0x17,
                0,
                0,
                0,
                0,
                1,
                0x42,
                0,
                0x1e,
                0xfc | (width - 1),
                0xe0,
                0,
            ]
        };
        let narrow = decode(config(1u8));
        // Input uses two-byte sizes, but the output declared one byte.
        decode(config(2));
        let mut oversize = vec![0x17, 1, 0, 0, 0, 1, 0, 0x65];
        oversize.resize(7 + 256, 0x88);
        let oversize = decode(oversize);
        let valid = decode(vec![0x17, 1, 0, 0, 0, 0, 2, 0x65, 0x88]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recover.flv");
        let sink = spawn_flv_file_sink(
            path.clone(),
            FlvOutputMode::Enhanced,
            CancellationToken::new(),
        );
        for frame in [narrow, oversize.clone(), oversize, valid] {
            sink.tx.send(frame).await.unwrap();
        }
        drop(sink.tx);
        let SinkCompletion::Prepared(_, report) = sink.task.await.unwrap().unwrap() else {
            panic!("compatible media should prepare a recording")
        };
        assert_eq!(report.frames_consumed, 1);
        assert_eq!(report.detail.unwrap()["skipped_frames"], 2);
        assert!(!path.exists(), "only the pump may publish the recording");
    }

    #[tokio::test]
    async fn flv_file_sink_defers_header_and_preserves_existing_file_on_zero_media_frames() {
        use std::fs;

        use codec_common::video::{VideoConfig, Vp8VideoConfig};
        use media_core::StreamMetadata;

        use crate::pipeline::SinkCompletion;

        let dir = tempfile::tempdir().unwrap();
        let existing_flv = dir.path().join("existing.flv");
        let fresh_flv = dir.path().join("fresh.flv");
        let sentinel = b"EXISTING_FLV_RECORDING_MUST_NOT_BE_CLOBBERED";
        fs::write(&existing_flv, sentinel).unwrap();

        // 1. Metadata + VideoConfig only (0 Video/Audio media frames), uncancelled -> returns Err and leaves pre-existing file untouched!
        {
            let sink = spawn_flv_file_sink(
                existing_flv.clone(),
                FlvOutputMode::Enhanced,
                CancellationToken::new(),
            );
            sink.tx
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(StreamMetadata::default()),
                })
                .await
                .unwrap();
            sink.tx
                .send(MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                        width: Some(640),
                        height: Some(360),
                        ..Default::default()
                    })),
                    layer_id: None,
                })
                .await
                .unwrap();
            drop(sink.tx);
            assert!(sink.task.await.unwrap().is_err());
            assert_eq!(fs::read(&existing_flv).unwrap(), sentinel);
        }

        // 2. Incompatible VP8 frames into Standard FLV mode -> 0 compatible media frames -> returns Err and creates no file on fresh target!
        {
            let sink = spawn_flv_file_sink(
                fresh_flv.clone(),
                FlvOutputMode::Standard,
                CancellationToken::new(),
            );
            sink.tx
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(StreamMetadata::default()),
                })
                .await
                .unwrap();
            sink.tx
                .send(MediaFrame::Video {
                    frame_info: codec_common::video::VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        codec_common::FrameType::KeyFrame,
                        codec_common::MediaFrameTimestamp::with_timestamp_ms(0),
                    ),
                    payload: codec_common::video::VideoFrameUnit::Vp8 {
                        frame: tokio_util::bytes::Bytes::from_static(&[
                            0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 0, 0x40, 0,
                        ]),
                    },
                })
                .await
                .unwrap();
            drop(sink.tx);
            assert!(sink.task.await.unwrap().is_err());
            assert!(!fresh_flv.exists());
        }

        // 3. Intentional stop/cancellation with Metadata + 0 media frames -> returns Ok(Complete(0 bytes)) and preserves pre-existing file!
        {
            let cancel = CancellationToken::new();
            let sink = spawn_flv_file_sink(
                existing_flv.clone(),
                FlvOutputMode::Enhanced,
                cancel.clone(),
            );
            sink.tx
                .send(MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(StreamMetadata::default()),
                })
                .await
                .unwrap();
            cancel.cancel();
            drop(sink.tx);
            let completion = sink.task.await.unwrap().unwrap();
            let SinkCompletion::Complete(rep) = completion else {
                panic!("0-frame stopped FLV sink must not prepare a file replacement");
            };
            assert_eq!(rep.frames_consumed, 0);
            assert_eq!(rep.bytes_sent, 0);
            assert_eq!(fs::read(&existing_flv).unwrap(), sentinel);
        }

        for entry in fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".yams-tmp-"), "leaked temp file: {name}");
        }
    }
}
