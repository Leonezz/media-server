mod aggregate;
mod demux;
pub mod errors;
mod metadata;
mod mux;

pub use aggregate::RtmpTag;
pub use demux::{FlvDemuxState, flv_tag_to_media_frames};
pub use metadata::{on_meta_data_to_stream_metadata, stream_metadata_to_on_meta_data};
pub use mux::{
    FlvMuxOptions, FlvMuxState, FlvOutput, media_frame_to_flv_tag,
    media_frame_to_flv_tag_with_options,
};

#[cfg(test)]
mod tests;
