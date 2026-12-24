//! A continuously paced H.264 source shared by protocol and relay tests.
use std::time::Duration;

use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use stream_center::{events::Publication, gop::MediaFrame, metadata::StreamMetadata};
use tokio::time;
use tokio_util::bytes::Bytes;

#[path = "h264.rs"]
mod h264;

pub const AUDIO_PACKET: &[u8] = &[0xfc, 0x10, 0x20, 0x30];

pub async fn feed(publisher: &Publication, audio_config: AudioConfig) {
    let audio = AudioCodecCommon::from(&audio_config);
    let (sps, pps, idr, _, video_config) = h264::make_test_video_config();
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
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(video_config),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: format,
            config: Box::new(audio_config),
        },
    ] {
        publisher.send(frame).await.unwrap();
    }
    let mut tick = time::interval(Duration::from_millis(20));
    let mut ts = 0;
    loop {
        tick.tick().await;
        for frame in [
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(ts),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![sps.clone(), pps.clone(), idr.clone()],
                },
            },
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    audio,
                    FrameType::CodedFrames,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    ts * 1_000_000,
                ),
                payload: Bytes::from_static(AUDIO_PACKET),
            },
        ] {
            publisher.send(frame).await.unwrap();
        }
        ts += 20;
    }
}
