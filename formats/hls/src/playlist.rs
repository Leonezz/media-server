//! Top-level Master & Media playlist models for HLS and LL-HLS.

use crate::types::{
    InitMap, MediaRendition, MediaSegment, PartInf, PartialSegment, PlaylistType, PreloadHint,
    RenditionReport, ServerControl, VariantStream,
};
use crate::writer;

#[derive(Debug, Clone, PartialEq)]
pub struct MasterPlaylist {
    pub version: Option<u8>,
    pub independent_segments: bool,
    pub media: Vec<MediaRendition>,
    pub variants: Vec<VariantStream>,
}

impl MasterPlaylist {
    pub fn to_m3u8(&self) -> String {
        writer::render_master_playlist(self)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    pub version: Option<u8>,
    pub target_duration: u64,
    pub media_sequence: u64,
    pub discontinuity_sequence: Option<u64>,
    pub playlist_type: Option<PlaylistType>,
    pub independent_segments: bool,
    pub server_control: Option<ServerControl>,
    pub part_inf: Option<PartInf>,
    pub init_map: Option<InitMap>,
    pub segments: Vec<MediaSegment>,
    /// Partial segments belonging to the currently active (incomplete) segment
    /// following the last completed [`MediaSegment`].
    pub trailing_parts: Vec<PartialSegment>,
    pub preload_hints: Vec<PreloadHint>,
    pub rendition_reports: Vec<RenditionReport>,
    pub end_list: bool,
}

impl MediaPlaylist {
    pub fn to_m3u8(&self) -> String {
        writer::render_media_playlist(self)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum HlsPlaylist {
    Master(MasterPlaylist),
    Media(MediaPlaylist),
}

impl HlsPlaylist {
    pub fn to_m3u8(&self) -> String {
        writer::render_playlist(self)
    }
}
