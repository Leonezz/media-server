use flv_tag_body::FLVTagBodyWithFilter;
use flv_tag_header::FLVTagHeader;
use wire_codec::WireSchema;

pub mod audio_tag_header;
pub mod audio_tag_header_info;
pub mod encryption;
pub mod enhanced;
pub mod flv_tag_body;
pub mod flv_tag_header;
#[cfg(feature = "framed")]
pub mod framed;
pub mod on_meta_data;
pub mod reader;
pub mod video_tag_header;
pub mod video_tag_header_info;
pub mod writer;

#[derive(Debug, WireSchema)]
#[wire(name = "flv_tag", spec = media_standards::FLV_10_1, syntax = "Annex E.4.1")]
pub struct FLVTag {
    /// 11-byte FLV tag header carrying tag type, filter flag, body size, timestamp, and stream ID.
    #[wire(domain = Structure)]
    pub tag_header: FLVTagHeader,
    /// DataSize-bounded tag body containing an optional encryption filter prefix followed by audio, video, or script data.
    #[wire(domain = Structure)]
    pub body_with_filter: FLVTagBodyWithFilter,
}
