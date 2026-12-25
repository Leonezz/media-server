//! A continuously paced H.264 source shared by protocol and relay tests.
use std::time::Duration;

use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use stream_center::{events::Publication, gop::MediaFrame, metadata::StreamMetadata};
use stream_types::TrackSelection;
use tokio::time;
use tokio_util::bytes::Bytes;

#[path = "h264.rs"]
mod h264;

pub const AUDIO_PACKET: &[u8] = &[0xfc, 0x10, 0x20, 0x30];

pub async fn feed(publisher: &Publication, audio_config: AudioConfig) {
    feed_tracks(publisher, audio_config, TrackSelection::Auto, &mut 0).await;
}

pub async fn feed_tracks(
    publisher: &Publication,
    audio_config: AudioConfig,
    tracks: TrackSelection,
    ts: &mut u64,
) {
    feed_layer(publisher, audio_config, tracks, ts, None).await;
}

pub fn video_frames(layer: Option<&str>) -> (MediaFrame, MediaFrame) {
    let (sps, pps, idr, _, video_config) = h264::make_test_video_config();
    let config = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(video_config),
        layer_id: layer.map(str::to_owned),
    };
    let sample = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(0),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![sps, pps, idr],
        },
    }
    .with_video_layer(layer.map(str::to_owned));
    (config, sample)
}

pub async fn feed_layer(
    publisher: &Publication,
    audio_config: AudioConfig,
    tracks: TrackSelection,
    ts: &mut u64,
    layer: Option<&str>,
) {
    let selected = |frame: &MediaFrame| match frame {
        MediaFrame::Metadata { .. } => tracks == TrackSelection::Auto,
        _ if frame.is_audio() => tracks.audio(),
        _ => tracks.video(),
    };
    let audio = AudioCodecCommon::from(&audio_config);
    let (video_config, mut keyframe) = video_frames(layer);
    let format = audio_config.audio_format().unwrap();
    for frame in [
        MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata {
                video_codec: Some(VideoCodecCommon::AVC),
                audio_codec: Some(audio),
                ..Default::default()
            }),
        },
        video_config,
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: format,
            config: Box::new(audio_config),
        },
    ]
    .into_iter()
    .filter(selected)
    {
        publisher.send(frame).await.unwrap();
    }
    let mut tick = time::interval(Duration::from_millis(20));
    loop {
        tick.tick().await;
        let now = *ts;
        *ts += 20;
        keyframe.set_decode_timestamp_ms(now);
        keyframe.set_presentation_timestamp_ms(now);
        for frame in [
            keyframe.clone(),
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    audio,
                    FrameType::CodedFrames,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    now * 1_000_000,
                ),
                payload: Bytes::from_static(AUDIO_PACKET),
            },
        ]
        .into_iter()
        .filter(selected)
        {
            publisher.send(frame).await.unwrap();
        }
    }
}
