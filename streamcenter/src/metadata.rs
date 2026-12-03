use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamMetadata {
    pub video_codec: Option<VideoCodecCommon>,
    pub audio_codec: Option<AudioCodecCommon>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub video_data_rate: Option<f64>,
    pub audio_data_rate: Option<f64>,
    pub audio_sample_rate: Option<u32>,
    pub audio_sample_size: Option<u8>,
    pub audio_channels: Option<u8>,
    pub duration: Option<f64>,
}
