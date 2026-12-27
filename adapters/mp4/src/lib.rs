//! ISO BMFF / MP4 and fragmented MP4 (fMP4) adapter providing seekable and streaming demuxers,
//! standard MP4 and fMP4 muxers, Sans-I/O live fMP4 engines, and CMAF/LL-HLS/LL-DASH segmentation.

mod av2;
pub mod cenc;
pub mod cmaf;
pub mod demux;
pub mod errors;
pub mod fragment;
pub mod inventory;
pub mod live;
pub mod mux;
pub mod stream;
pub mod subtitle;
pub mod timeline;
pub mod track;
pub mod vod;

pub use av2::matching_av2_sample_clocks;

/// File name hint used by recording inputs and by the default output muxer.
/// Input parsers still determine fragmentation from the actual boxes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mp4FileKind {
    Standard,
    Fragmented,
}

impl Mp4FileKind {
    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" | "m4a" | "mov" => Some(Self::Standard),
            "m4s" | "fmp4" | "cmfv" | "cmfa" | "cmfs" | "cmf" => Some(Self::Fragmented),
            _ => None,
        }
    }
}
