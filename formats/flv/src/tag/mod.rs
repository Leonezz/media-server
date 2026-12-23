use flv_tag_body::FLVTagBodyWithFilter;
use flv_tag_header::FLVTagHeader;
use wire_codec::WireSchema;

pub mod audio_tag_header;
pub mod audio_tag_header_info;
pub mod encryption;
pub mod enhanced;
pub mod flv_tag_body;
pub mod flv_tag_header;
pub mod framed;
pub mod on_meta_data;
pub mod reader;
pub mod video_tag_header;
pub mod video_tag_header_info;
pub mod writer;

#[derive(Debug, WireSchema)]
#[wire(name = "flv_tag", spec = media_standards::FLV_10_1, syntax = "Annex E.4.1")]
pub struct FLVTag {
    pub tag_header: FLVTagHeader,
    pub body_with_filter: FLVTagBodyWithFilter,
}
