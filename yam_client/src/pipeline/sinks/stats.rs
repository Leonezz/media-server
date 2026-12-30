use std::{collections::BTreeMap, time::Instant};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_core::MediaFrame;
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

use crate::{
    cli::{AudioCodecExpect, PullAssertions, VideoCodecExpect},
    errors::ClientResult,
    pipeline::{MediaSinkHandle, SinkCompletion, SinkKind, SinkReport},
};

/// The first observed backstep per media type. Frame numbers are one-based
/// within that media type. A video comparison always uses the same layer.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PtsRegression {
    pub previous: SampleTime,
    pub current: SampleTime,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct SampleTime {
    pub frame: u64,
    pub pts_ns: u64,
    pub dts_ns: u64,
}

fn observe_timestamp(
    last: &mut Option<SampleTime>,
    current: SampleTime,
    count: &mut u64,
    first: &mut Option<PtsRegression>,
) {
    if let Some(previous) = last.replace(current)
        && current.pts_ns < previous.pts_ns
    {
        *count += 1;
        first.get_or_insert(PtsRegression { previous, current });
    }
}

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
    /// Dimensions from the effective configuration of that keyframe's layer.
    pub first_keyframe_dimensions: Option<(u32, u32)>,
    /// Last distinct size before the current run, independent of the number
    /// of repeated IDRs at either size. Keep this history constant-space.
    pub previous_keyframe_dimensions: Option<(u32, u32)>,
    pub last_keyframe_dimensions: Option<(u32, u32)>,
    pub audio_frames: u64,
    pub metadata_frames: u64,
    pub bytes_total: u64,
    pub layers_seen: Vec<String>,
    pub video_pts_regressions: u64,
    pub audio_pts_regressions: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_video_pts_regression: Option<PtsRegression>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_audio_pts_regression: Option<PtsRegression>,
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
                    AudioCodecExpect::Aac => AudioCodecCommon::AAC,
                    AudioCodecExpect::Opus => AudioCodecCommon::OPUS,
                    AudioCodecExpect::Mp3 => AudioCodecCommon::MP3,
                    AudioCodecExpect::Ac3 => AudioCodecCommon::AC3,
                    AudioCodecExpect::Eac3 => AudioCodecCommon::EAC3,
                    AudioCodecExpect::Any | AudioCodecExpect::None => unreachable!(),
                }
                .get_codec_name();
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
    spawn_observed_stats_sink(kind, None)
}

/// Signal once, when the stats sink actually sees a coded keyframe with
/// the requested dimensions. A configuration by itself never satisfies it.
pub(crate) fn spawn_keyframe_stats_sink(
    kind: &'static str,
    dimensions: (u32, u32),
) -> (MediaSinkHandle, oneshot::Receiver<()>) {
    let (tx, rx) = oneshot::channel();
    (spawn_observed_stats_sink(kind, Some((dimensions, tx))), rx)
}

fn spawn_observed_stats_sink(
    kind: &'static str,
    mut observer: Option<((u32, u32), oneshot::Sender<()>)>,
) -> MediaSinkHandle {
    let (tx, mut rx) = mpsc::channel::<MediaFrame>(128);
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let mut stats = StatsSnapshot::default();
        let mut layers = BTreeMap::new();
        let mut dimensions = BTreeMap::new();
        let mut unlayered = None;
        let mut last_audio = None;

        while let Some(frame) = rx.recv().await {
            let elapsed = started.elapsed().as_millis() as u64;
            match &frame {
                MediaFrame::VideoConfig {
                    config, layer_id, ..
                } => {
                    stats.video_config_count += 1;
                    dimensions.insert(layer_id.clone(), config.dimensions());
                    stats.video_codec = Some(video_codec_name(config.as_ref().into()).to_owned());
                    if let Some(rid) = layer_id {
                        layers.entry(rid.clone()).or_default();
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    stats.audio_config_count += 1;
                    stats.audio_codec = Some(
                        AudioCodecCommon::from(config.as_ref())
                            .get_codec_name()
                            .to_owned(),
                    );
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
                        let size = dimensions.get(&frame_info.layer_id).copied().flatten();
                        if stats.video_keyframes == 0 {
                            stats.first_keyframe_dimensions = size;
                        }
                        if stats.last_keyframe_dimensions != size {
                            stats.previous_keyframe_dimensions = stats.last_keyframe_dimensions;
                            stats.last_keyframe_dimensions = size;
                        }
                        stats.video_keyframes += 1;
                        if let Some((_, tx)) = observer.take_if(|(target, _)| Some(*target) == size)
                        {
                            let _ = tx.send(());
                        }
                    }
                    let last = match &frame_info.layer_id {
                        Some(rid) => layers.entry(rid.clone()).or_default(),
                        None => &mut unlayered,
                    };
                    observe_timestamp(
                        last,
                        SampleTime {
                            frame: stats.video_frames,
                            pts_ns: frame_info.timestamp.pts(),
                            dts_ns: frame_info.timestamp.dts(),
                        },
                        &mut stats.video_pts_regressions,
                        &mut stats.first_video_pts_regression,
                    );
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
                        stats.audio_codec = Some(frame_info.codec_id.get_codec_name().to_owned());
                    }
                    stats.audio_frames += 1;
                    observe_timestamp(
                        &mut last_audio,
                        SampleTime {
                            frame: stats.audio_frames,
                            pts_ns: frame_info.timestamp_nano,
                            dts_ns: frame_info.timestamp_nano,
                        },
                        &mut stats.audio_pts_regressions,
                        &mut stats.first_audio_pts_regression,
                    );
                    stats.bytes_total += frame.payload_bytes_len() as u64;
                }
                MediaFrame::Metadata { .. } => {
                    stats.metadata_frames += 1;
                }
            }
        }

        stats.layers_seen = layers.into_keys().collect();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keyframe_observer_ignores_configs_other_layers_and_predicted_frames() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
        };
        let config = |rid: &str, width, height| MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                width: Some(width),
                height: Some(height),
                ..Default::default()
            })),
            layer_id: Some(rid.into()),
        };
        let video = |rid: &str, kind| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                kind,
                MediaFrameTimestamp::with_timestamp_ms(10),
            )
            .with_layer(Some(rid.into())),
            payload: VideoFrameUnit::Vp8 {
                frame: bytes::Bytes::new(),
            },
        };
        for include_low in [false, true] {
            let (sink, observed) = spawn_keyframe_stats_sink("layer", (160, 96));
            for frame in [
                config("h", 320, 192),
                config("l", 160, 96),
                video("h", FrameType::KeyFrame),
                video("l", FrameType::CodedFrames),
            ] {
                sink.tx.send(frame).await.unwrap();
            }
            if include_low {
                sink.tx.send(video("l", FrameType::KeyFrame)).await.unwrap();
            }
            drop(sink.tx);
            sink.task.await.unwrap().unwrap();
            assert_eq!(observed.await.is_ok(), include_low);
        }
    }

    #[tokio::test]
    async fn regressions_compare_each_layer_and_keep_the_first_pair() {
        use bytes::Bytes;
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoFrameInfo, VideoFrameUnit},
        };
        let sink = spawn_stats_sink("timestamps");
        for (rid, ms) in [("h", 90), ("l", 20), ("h", 90), ("l", 19), ("h", 66)] {
            sink.tx
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ms),
                    )
                    .with_layer(Some(rid.into())),
                    payload: VideoFrameUnit::Vp8 {
                        frame: Bytes::new(),
                    },
                })
                .await
                .unwrap();
        }
        drop(sink.tx);
        let SinkCompletion::Complete(report) = sink.task.await.unwrap().unwrap() else {
            panic!()
        };
        let stats = report.stats.unwrap();
        assert_eq!(stats.layers_seen, ["h", "l"]);
        assert_eq!(stats.video_pts_regressions, 2);
        let first = stats.first_video_pts_regression.unwrap();
        assert_eq!((first.previous.frame, first.current.frame), (2, 4));
        assert_eq!(first.previous.pts_ns, 20_000_000);
        assert_eq!(first.current.dts_ns, 19_000_000);
        assert!(stats.first_audio_pts_regression.is_none());
    }

    #[test]
    fn inband_audio_expectations_check_the_exact_codec_and_sample_count() {
        use clap::ValueEnum;

        for (option, name) in [("mp3", "MP3"), ("ac3", "AC3"), ("eac3", "EAC3")] {
            let assertions = PullAssertions {
                expect_audio: Some(AudioCodecExpect::from_str(option, false).unwrap()),
                min_audio_frames: Some(1),
                ..Default::default()
            };
            let mut stats = StatsSnapshot {
                audio_codec: Some(name.into()),
                ..Default::default()
            };
            assert!(evaluate_assertions(&stats, &assertions).is_err());
            stats.audio_frames = 1;
            for actual in ["MP3", "AC3", "EAC3"] {
                stats.audio_codec = Some(actual.into());
                assert_eq!(
                    evaluate_assertions(&stats, &assertions).is_ok(),
                    actual == name
                );
            }
        }
    }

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
