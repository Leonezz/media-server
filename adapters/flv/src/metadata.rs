use std::collections::HashMap;

use amf_formats::amf0;
use num::ToPrimitive;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use flv_formats::{
    errors::FLVError,
    tag::{
        audio_tag_header::SoundFormat,
        enhanced::ex_audio::ex_audio_header::AudioFourCC,
        on_meta_data::{AudioCodecId, OnMetaData, VideoCodecId},
        video_tag_header::CodecID,
    },
};
use media_core::StreamMetadata;

use crate::{FlvMuxOptions, errors::FlvAdapterResult};

/// Keep the AMF declaration and the actual audio tag on the same signaling path.
pub(super) fn audio_id(
    codec: AudioCodecCommon,
    sample_rate: Option<u32>,
    options: FlvMuxOptions,
) -> Result<AudioCodecId, FLVError> {
    match codec {
        AudioCodecCommon::AAC if options.aac_fourcc => Ok(AudioCodecId::FourCC(AudioFourCC::AAC)),
        AudioCodecCommon::MP3 if options.mp3_fourcc() => Ok(AudioCodecId::FourCC(AudioFourCC::MP3)),
        AudioCodecCommon::MP3 if sample_rate == Some(8_000) => {
            Ok(AudioCodecId::Legacy(SoundFormat::MP38KHZ))
        }
        _ => codec
            .try_into()
            .map(AudioCodecId::Legacy)
            .or_else(|_| codec.try_into().map(AudioCodecId::FourCC)),
    }
}

pub(super) fn video_id(
    codec: VideoCodecCommon,
    options: FlvMuxOptions,
) -> Result<VideoCodecId, FLVError> {
    if codec == VideoCodecCommon::AVC && !options.avc_fourcc {
        return Ok(VideoCodecId::Legacy(CodecID::AVC));
    }
    codec.try_into().map(VideoCodecId::FourCC)
}

/// Project optional metadata without a delivery context, using the default
/// enhanced mux mode. Delivery performs its own capability check in encode_script.
pub fn stream_metadata_to_on_meta_data(meta: &StreamMetadata) -> OnMetaData {
    let options = FlvMuxOptions::enhanced(true);
    // A codec with no FLV identifier has no corresponding metadata field.
    let audio = meta
        .audio_codec
        .and_then(|codec| audio_id(codec, meta.audio_sample_rate, options).ok());
    let video = meta
        .video_codec
        .and_then(|codec| video_id(codec, options).ok());
    metadata_fields(meta, audio, video)
}

fn metadata_fields(
    meta: &StreamMetadata,
    audio_codec_id: Option<AudioCodecId>,
    video_codec_id: Option<VideoCodecId>,
) -> OnMetaData {
    OnMetaData {
        audio_codec_id,
        audio_data_rate: meta.audio_data_rate,
        audio_delay: None,
        audio_sample_rate: meta.audio_sample_rate.map(f64::from),
        audio_sample_size: meta.audio_sample_size.map(f64::from),
        can_seek_to_end: None,
        creation_date: None,
        duration: meta.duration,
        file_size: None,
        frame_rate: meta.frame_rate,
        height: meta.height.map(f64::from),
        stereo: meta.audio_channels.map(|ch| ch > 1),
        video_codec_id,
        video_data_rate: meta.video_data_rate,
        width: meta.width.map(f64::from),
        audio_track_id_info_map: None,
        video_track_id_info_map: None,
        keyframes: None,
    }
}

pub fn on_meta_data_to_stream_metadata(meta: &OnMetaData) -> StreamMetadata {
    let (audio_codec, audio_sample_rate) = match meta.audio_codec_id {
        // SoundFormat 14 is the legacy signal for an 8 kHz MP3 stream.
        Some(AudioCodecId::Legacy(SoundFormat::MP38KHZ)) => {
            (Some(AudioCodecCommon::MP3), Some(8_000))
        }
        id => (
            id.map(|id| match id {
                AudioCodecId::Legacy(format) => format.into(),
                AudioCodecId::FourCC(fourcc) => fourcc.into(),
            }),
            meta.audio_sample_rate.and_then(|v| v.to_u32()),
        ),
    };
    StreamMetadata {
        video_codec: meta.video_codec_id.map(|id| match id {
            VideoCodecId::Legacy(codec) => codec.into(),
            VideoCodecId::FourCC(codec) => codec.into(),
        }),
        audio_codec,
        width: meta.width.and_then(|v| v.to_u32()),
        height: meta.height.and_then(|v| v.to_u32()),
        frame_rate: meta.frame_rate,
        video_data_rate: meta.video_data_rate,
        audio_data_rate: meta.audio_data_rate,
        audio_sample_rate,
        audio_sample_size: meta.audio_sample_size.and_then(|v| v.to_u8()),
        audio_channels: meta.stereo.map(|s| if s { 2 } else { 1 }),
        duration: meta.duration,
        timed_event: None,
        subtitle: None,
        dtmf: None,
    }
}

pub(super) fn encode_script(
    metadata: &StreamMetadata,
    options: FlvMuxOptions,
) -> FlvAdapterResult<Vec<amf0::Value>> {
    let id = if let Some(codec) = metadata.audio_codec {
        options.check_audio(codec)?;
        Some(audio_id(codec, metadata.audio_sample_rate, options)?)
    } else {
        None
    };
    let video = metadata
        .video_codec
        .map(|codec| video_id(codec, options))
        .transpose()?;
    let meta = metadata_fields(metadata, id, video);
    Ok(vec![
        amf0::string("onMetaData"),
        amf0::Value::ECMAArray((&meta).into()),
    ])
}

pub(super) fn decode_script(values: Vec<amf0::Value>) -> StreamMetadata {
    let mut map = HashMap::new();
    for value in values {
        if let Ok(pairs) = value.try_into_pairs() {
            map.extend(pairs);
        }
    }
    on_meta_data_to_stream_metadata(&OnMetaData::from(map))
}

#[cfg(test)]
mod tests {
    use flv_formats::tag::{FLVTag, flv_tag_body::FLVTagBody};
    use media_core::MediaFrame;
    use wire_codec::{WireDecode, WireEncode};

    use super::*;
    use crate::{errors::FlvAdapterError, media_frame_to_flv_tag_with_options};

    #[test]
    fn script_tags_follow_the_negotiated_audio_header_format() {
        use AudioCodecCommon::{AAC, AC3, MP3, OPUS};
        let standard = FlvMuxOptions::STANDARD;
        let enhanced = FlvMuxOptions::enhanced(false);
        let ac3_only = FlvMuxOptions::negotiated(false, false, true);
        for (options, codec, rate, number) in [
            (standard, MP3, 44_100, 2),
            (standard, MP3, 8_000, 14),
            (ac3_only, MP3, 48_000, 2),
            (enhanced, MP3, 8_000, u32::from_be_bytes(*b".mp3")),
            (enhanced, MP3, 44_100, u32::from_be_bytes(*b".mp3")),
            (ac3_only, AC3, 48_000, u32::from_be_bytes(*b"ac-3")),
            (enhanced, OPUS, 48_000, u32::from_be_bytes(*b"Opus")),
            (standard, AAC, 44_100, 10),
            (standard, AudioCodecCommon::G711ALawLogarithmicPCM, 8_000, 7),
            (enhanced, AudioCodecCommon::Speex, 16_000, 11),
            (enhanced, AAC, 44_100, 10),
            (
                FlvMuxOptions::enhanced(true),
                AAC,
                48_000,
                u32::from_be_bytes(*b"mp4a"),
            ),
            (
                FlvMuxOptions::enhanced(true).restrict_fourcc(false, true),
                AAC,
                48_000,
                10,
            ),
        ] {
            let metadata = StreamMetadata {
                audio_codec: Some(codec),
                audio_sample_rate: Some(rate),
                ..Default::default()
            };
            let frame = MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::new(metadata.clone()),
            };
            let tag = media_frame_to_flv_tag_with_options(&frame, 4, options).unwrap();
            let decoded = FLVTag::decode_exact(tag.encode_to_bytes().unwrap()).unwrap();
            let FLVTagBody::Script { value } = decoded.body_with_filter.body else {
                panic!("expected script tag")
            };
            let [_, amf0::Value::ECMAArray(fields)] = value.as_slice() else {
                panic!("expected onMetaData array")
            };
            assert_eq!(fields[0], ("audiocodecid".to_owned(), amf0::number(number)));
            assert_eq!(decode_script(value), metadata);
        }
    }

    #[test]
    fn metadata_cannot_advertise_an_unsupported_audio_codec() {
        use AudioCodecCommon::{AC3, EAC3, OPUS};
        for (options, codec) in [
            (FlvMuxOptions::STANDARD, AC3),
            (FlvMuxOptions::STANDARD, OPUS),
            (FlvMuxOptions::negotiated(false, true, false), AC3),
            (FlvMuxOptions::enhanced(false), EAC3),
        ] {
            let meta = StreamMetadata {
                audio_codec: Some(codec),
                ..Default::default()
            };
            assert!(matches!(
                encode_script(&meta, options),
                Err(FlvAdapterError::UnsupportedAudioCodec(actual)) if actual == codec
            ));
        }
    }
}
