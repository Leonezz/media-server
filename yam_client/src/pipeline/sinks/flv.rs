use std::{io::Write, path::PathBuf};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use flv_adapter::{FlvMuxState, errors::FlvAdapterError};
use flv_formats::header::FLVHeader;
use media_core::MediaFrame;
use wire_codec::WireEncode;

use crate::{
    cli::FlvOutputMode,
    pipeline::{MediaSinkHandle, SinkReport},
};

use super::recording::spawn_recording;

pub fn spawn_flv_file_sink(path: PathBuf, mode: FlvOutputMode) -> MediaSinkHandle {
    spawn_recording(path, move |writer, mut rx| {
        let mut header_written = false;
        let mut mux_state = FlvMuxState::default();
        let mut frames_consumed = 0u64;
        let mut bytes_written = 0u64;
        let emit_mod_ex = matches!(mode, FlvOutputMode::EnhancedModex);

        while let Some(frame) = rx.blocking_recv() {
            if matches!(mode, FlvOutputMode::Standard) && !is_standard_flv_compatible(&frame) {
                continue;
            }
            if !header_written {
                let header = FLVHeader::new(true, true);
                let mut preamble = Vec::with_capacity(FLVHeader::LEN + 4);
                let hdr_bytes = header.encode_to_bytes()?;
                preamble.extend_from_slice(&hdr_bytes);
                preamble.extend_from_slice(&0u32.to_be_bytes());
                writer.write_all(&preamble)?;
                bytes_written += preamble.len() as u64;
                header_written = true;
            }

            let tag = match mux_state.mux(&frame, emit_mod_ex) {
                Ok(tag) => tag,
                Err(FlvAdapterError::RemuxFailed(_)) => continue,
                Err(err) => return Err(err.into()),
            };
            let tag_bytes = tag.encode_to_bytes()?;
            let prev_tag_size = (tag_bytes.len() as u32).to_be_bytes();
            writer.write_all(&tag_bytes)?;
            writer.write_all(&prev_tag_size)?;
            bytes_written += (tag_bytes.len() + 4) as u64;
            if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                frames_consumed += 1;
            }
        }

        Ok(SinkReport {
            kind: "flv-file".into(),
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
        let sink = spawn_flv_file_sink(path.clone(), FlvOutputMode::Enhanced);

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
}
