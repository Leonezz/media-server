use std::collections::HashMap;

use amf_formats::amf0;
use flv_formats::tag::on_meta_data::OnMetaData;
use media_core::StreamMetadata;
use num::ToPrimitive;

pub fn stream_metadata_to_on_meta_data(meta: &StreamMetadata) -> OnMetaData {
    OnMetaData {
        audio_codec_id: meta.audio_codec,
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
        video_codec_id: meta.video_codec,
        video_data_rate: meta.video_data_rate,
        width: meta.width.map(f64::from),
        audio_track_id_info_map: None,
        video_track_id_info_map: None,
        keyframes: None,
    }
}

pub fn on_meta_data_to_stream_metadata(meta: &OnMetaData) -> StreamMetadata {
    StreamMetadata {
        video_codec: meta.video_codec_id,
        audio_codec: meta.audio_codec_id,
        width: meta.width.and_then(|v| v.to_u32()),
        height: meta.height.and_then(|v| v.to_u32()),
        frame_rate: meta.frame_rate,
        video_data_rate: meta.video_data_rate,
        audio_data_rate: meta.audio_data_rate,
        audio_sample_rate: meta.audio_sample_rate.and_then(|v| v.to_u32()),
        audio_sample_size: meta.audio_sample_size.and_then(|v| v.to_u8()),
        audio_channels: meta.stereo.map(|s| if s { 2 } else { 1 }),
        duration: meta.duration,
    }
}

pub(super) fn encode_script(metadata: &StreamMetadata) -> Vec<amf0::Value> {
    let meta = stream_metadata_to_on_meta_data(metadata);
    vec![
        amf0::string("onMetaData"),
        amf0::Value::ECMAArray((&meta).into()),
    ]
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
