use std::fmt;

use bytes::Bytes;
use wire_codec::WireSchema;

use super::{
    audio_tag_header::AudioTagHeader,
    encryption::{EncryptionTagHeader, FilterParams},
    video_tag_header::VideoTagHeader,
};

pub mod reader;
pub mod writer;

/// Pre-processing encryption header and filter parameters preceding a filtered FLV tag body.
#[derive(Debug, WireSchema)]
#[wire(
    name = "flv_filter",
    spec = media_standards::FLV_10_1,
    syntax = "Annex E.4.1",
    semantics = "Annex F.3"
)]
pub struct Filter {
    /// Filter count, filter name, and byte length of the following filter parameters.
    #[wire(domain = Structure, syntax = "Annex F.3.1")]
    encryption_header: EncryptionTagHeader,
    /// Cipher-specific parameters such as AES-CBC initialization vectors.
    #[wire(domain = Structure, syntax = "Annex F.3.2")]
    filter_params: FilterParams,
}

pub enum FLVTagBody {
    Audio {
        header: AudioTagHeader,
        body: Bytes,
    },
    Video {
        header: VideoTagHeader,
        body: Bytes,
    },
    Script {
        value: Vec<amf_formats::amf0::Value>,
    },
}

impl fmt::Debug for FLVTagBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FLVTagBody::Audio { header, body } => f.write_fmt(format_args!(
                "Audio tag body, header: {:?}, payload length: {}",
                header,
                body.len()
            )),
            FLVTagBody::Video { header, body } => f.write_fmt(format_args!(
                "Video tag body, header: {:?}, payload length: {}",
                header,
                body.len()
            )),
            FLVTagBody::Script { value } => {
                f.write_fmt(format_args!("Meta tag body, value: {:?}", value))
            }
        }
    }
}

/// Bounded FLV tag data section containing an optional filter prefix and typed tag payload.
#[derive(Debug, WireSchema)]
#[wire(
    name = "flv_tag_body_with_filter",
    spec = media_standards::FLV_10_1,
    syntax = "Annex E.4.1"
)]
#[wire_transient(
    payload,
    domain = Opaque,
    doc = "Coded audio or video payload bytes following the media tag header."
)]
#[wire_scope(
    script_data,
    doc = "Sequence of AMF 0 script values carried in a ScriptData tag.",
    syntax = "Annex E.4.4.1",
    reference(spec = media_standards::AMF0, clause = "2", role = semantics)
)]
#[wire_scope(
    value,
    direct_only,
    doc = "Individual AMF 0 value decoded from the script data payload.",
    spec = media_standards::AMF0,
    syntax = "2"
)]
#[wire_transient(
    unparsed,
    local,
    doc = "Trailing script data bytes left unparsed after a malformed AMF value for tolerant playback."
)]
pub struct FLVTagBodyWithFilter {
    /// Optional encryption header and filter parameters present when the tag Filter bit is set.
    #[wire(domain = Structure, syntax = "Annex E.4.1", semantics = "Annex F.3")]
    pub filter: Option<Filter>,
    /// Tag data bounded by the 24-bit DataSize field in the FLV tag header.
    #[wire(domain = Structure)]
    pub body: FLVTagBody,
}
