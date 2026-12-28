use std::{collections::BTreeSet, time::Instant};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_core::MediaFrame;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::{
    cli::{AudioCodecExpect, PullAssertions, VideoCodecExpect},
    errors::ClientResult,
    pipeline::{MediaSinkHandle, SinkCompletion, SinkKind, SinkReport},
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct StatsSnapshot {
    pub ttff_ms: Option<u64>,
    pub first_video_ms: Option<u64>,
    pub first_audio_ms: Option<u64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub video_config_count: u64,
    pub audio_config_count: u64,
    pub video_frames: u64,
    pub video_keyframes: u64,
    pub audio_frames: u64,
    pub metadata_frames: u64,
    pub bytes_total: u64,
    pub layers_seen: Vec<String>,
    pub video_pts_regressions: u64,
    pub audio_pts_regressions: u64,
}

pub fn evaluate_assertions(
    stats: &StatsSnapshot,
    assertions: &PullAssertions,
) -> Result<(), Vec<String>> {
    let mut failures = Vec::new();

    if let Some(expect_v) = assertions.expect_video {
        match expect_v {
            VideoCodecExpect::None => {
                if stats.video_frames > 0 || stats.video_codec.is_some() {
                    failures.push(format!(
                        "expected no video, got codec={:?} frames={}",
                        stats.video_codec, stats.video_frames
                    ));
                }
            }
            VideoCodecExpect::Any => {
                if stats.video_codec.is_none() || stats.video_frames == 0 {
                    failures.push("expected video frames, got none".into());
                }
            }
            specific => {
                let expected_name = video_codec_name(match specific {
                    VideoCodecExpect::H264 => VideoCodecCommon::AVC,
                    VideoCodecExpect::Hevc => VideoCodecCommon::HEVC,
                    VideoCodecExpect::Vvc => VideoCodecCommon::VVC,
                    VideoCodecExpect::Vp8 => VideoCodecCommon::VP8,
                    VideoCodecExpect::Vp9 => VideoCodecCommon::VP9,
                    VideoCodecExpect::Av1 => VideoCodecCommon::AV1,
                    VideoCodecExpect::Av2 => VideoCodecCommon::AV2,
                    VideoCodecExpect::Any | VideoCodecExpect::None => unreachable!(),
                });
                if stats.video_codec.as_deref() != Some(expected_name) {
                    failures.push(format!(
                        "expected video codec {expected_name}, got {:?}",
                        stats.video_codec
                    ));
                }
            }
        }
    }

    if let Some(expect_a) = assertions.expect_audio {
        match expect_a {
            AudioCodecExpect::None => {
                if stats.audio_frames > 0 || stats.audio_codec.is_some() {
                    failures.push(format!(
                        "expected no audio, got codec={:?} frames={}",
                        stats.audio_codec, stats.audio_frames
                    ));
                }
            }
            AudioCodecExpect::Any => {
                if stats.audio_codec.is_none() || stats.audio_frames == 0 {
                    failures.push("expected audio frames, got none".into());
                }
            }
            specific => {
                let expected_name = match specific {
                    AudioCodecExpect::Aac => "AAC",
                    AudioCodecExpect::Opus => "OPUS",
                    AudioCodecExpect::Any | AudioCodecExpect::None => unreachable!(),
                };
                if stats.audio_codec.as_deref() != Some(expected_name) {
                    failures.push(format!(
                        "expected audio codec {expected_name}, got {:?}",
                        stats.audio_codec
                    ));
                }
            }
        }
    }

    if let Some(min_v) = assertions.min_video_frames
        && stats.video_frames < min_v
    {
        failures.push(format!(
            "expected at least {min_v} video frames, got {}",
            stats.video_frames
        ));
    }

    if let Some(min_a) = assertions.min_audio_frames
        && stats.audio_frames < min_a
    {
        failures.push(format!(
            "expected at least {min_a} audio frames, got {}",
            stats.audio_frames
        ));
    }

    if let Some(max_ttff) = assertions.max_ttff_ms {
        match stats.ttff_ms {
            Some(actual) if actual <= max_ttff => {}
            Some(actual) => failures.push(format!("expected TTFF <= {max_ttff}ms, got {actual}ms")),
            None => failures.push(format!(
                "expected TTFF <= {max_ttff}ms, but no media frame arrived"
            )),
        }
    }

    if assertions.check_monotonic_pts
        && (stats.video_pts_regressions > 0 || stats.audio_pts_regressions > 0)
    {
        failures.push(format!(
            "non-monotonic PTS detected (video={}, audio={})",
            stats.video_pts_regressions, stats.audio_pts_regressions
        ));
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

pub fn spawn_stats_sink(kind: &'static str) -> MediaSinkHandle {
    let (tx, mut rx) = mpsc::channel::<MediaFrame>(128);
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut stats = StatsSnapshot::default();
        let mut layers = BTreeSet::new();
        let mut last_video_pts: Option<u64> = None;
        let mut last_audio_pts: Option<u64> = None;

        while let Some(frame) = rx.recv().await {
            let elapsed = started.elapsed().as_millis() as u64;
            match &frame {
                MediaFrame::VideoConfig {
                    config, layer_id, ..
                } => {
                    stats.video_config_count += 1;
                    stats.video_codec = Some(video_codec_name(config.as_ref().into()).to_owned());
                    if let Some(rid) = layer_id {
                        layers.insert(rid.clone());
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    stats.audio_config_count += 1;
                    stats.audio_codec = Some(audio_codec_name(config.as_ref().into()).to_owned());
                }
                MediaFrame::Video { frame_info, .. } => {
                    if stats.ttff_ms.is_none() {
                        stats.ttff_ms = Some(elapsed);
                    }
                    if stats.first_video_ms.is_none() {
                        stats.first_video_ms = Some(elapsed);
                    }
                    if stats.video_codec.is_none() {
                        stats.video_codec = Some(video_codec_name(frame_info.codec_id).to_owned());
                    }
                    stats.video_frames += 1;
                    if frame.is_video_key_frame() {
                        stats.video_keyframes += 1;
                    }
                    if let Some(rid) = &frame_info.layer_id {
                        layers.insert(rid.clone());
                    }
                    let pts = frame_info.timestamp.pts();
                    if let Some(prev) = last_video_pts
                        && pts < prev
                    {
                        stats.video_pts_regressions += 1;
                    }
                    last_video_pts = Some(pts);
                    stats.bytes_total += frame.payload_bytes_len() as u64;
                }
                MediaFrame::Audio { frame_info, .. } => {
                    if stats.ttff_ms.is_none() {
                        stats.ttff_ms = Some(elapsed);
                    }
                    if stats.first_audio_ms.is_none() {
                        stats.first_audio_ms = Some(elapsed);
                    }
                    if stats.audio_codec.is_none() {
                        stats.audio_codec = Some(audio_codec_name(frame_info.codec_id).to_owned());
                    }
                    stats.audio_frames += 1;
                    let pts = frame_info.timestamp_nano;
                    if let Some(prev) = last_audio_pts
                        && pts < prev
                    {
                        stats.audio_pts_regressions += 1;
                    }
                    last_audio_pts = Some(pts);
                    stats.bytes_total += frame.payload_bytes_len() as u64;
                }
                MediaFrame::Metadata { .. } => {
                    stats.metadata_frames += 1;
                }
            }
        }

        stats.layers_seen = layers.into_iter().collect();
        let consumed = stats.video_frames + stats.audio_frames;
        let bytes = stats.bytes_total;

        ClientResult::Ok(SinkCompletion::Complete(SinkReport {
            kind: kind.into(),
            target: None,
            frames_consumed: consumed,
            bytes_sent: bytes,
            elapsed_ms: started.elapsed().as_millis() as u64,
            stats: Some(stats),
            detail: None,
        }))
    });

    MediaSinkHandle {
        tx: tx.into(),
        task,
        kind: SinkKind::Local,
    }
}

fn video_codec_name(codec: VideoCodecCommon) -> &'static str {
    match codec {
        VideoCodecCommon::AVC => "H264",
        _ => codec.get_codec_name(),
    }
}

fn audio_codec_name(codec: AudioCodecCommon) -> &'static str {
    match codec {
        AudioCodecCommon::AAC => "AAC",
        AudioCodecCommon::OPUS => "OPUS",
        _ => codec.get_codec_name(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assertions_catch_codec_counts_ttff_and_pts() {
        let stats = StatsSnapshot {
            ttff_ms: Some(120),
            video_codec: Some("H264".into()),
            audio_codec: Some("OPUS".into()),
            video_frames: 60,
            audio_frames: 90,
            video_pts_regressions: 0,
            audio_pts_regressions: 0,
            ..Default::default()
        };
        let ok = PullAssertions {
            expect_video: Some(VideoCodecExpect::H264),
            expect_audio: Some(AudioCodecExpect::Opus),
            min_video_frames: Some(30),
            min_audio_frames: Some(50),
            max_ttff_ms: Some(500),
            check_monotonic_pts: true,
        };
        assert!(evaluate_assertions(&stats, &ok).is_ok());

        let bad = PullAssertions {
            expect_video: Some(VideoCodecExpect::Hevc),
            min_audio_frames: Some(100),
            max_ttff_ms: Some(50),
            ..Default::default()
        };
        let errs = evaluate_assertions(&stats, &bad).unwrap_err();
        assert_eq!(errs.len(), 3);
    }
}
