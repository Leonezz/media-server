//! Top-level Master & Media playlist models for HLS and LL-HLS.

use std::{
    fmt::{self, Write as _},
    str::FromStr,
};

use bytes::Buf;
use wire_codec::{
    ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect, WireDecode, WireEncode,
    WireSchema,
};

use crate::{
    errors::{HlsFormatError, HlsFormatResult},
    parser,
    types::{
        DateRange, EncryptionKey, InitMap, MediaRendition, MediaSegment, PartInf, PartialSegment,
        PlaylistType, PreloadHint, RenditionReport, ServerControl, SkipInfo, VariantStream,
    },
    writer,
};

// Each version sets a compatibility threshold. The tag alone does not imply
// that the playlist actually uses a feature introduced at that threshold.
wire_codec::value_table! {
    CompatibilityVersion, "hls.compatibility_version", media_standards::HLS_2ND_22, "8",
    [
        (Exact(1), Assigned, "Version 1", "Baseline compatibility when EXT-X-VERSION is absent."),
        (Exact(2), Assigned, "Version 2", "Minimum version for an explicit IV on EXT-X-KEY."),
        (Exact(3), Assigned, "Version 3", "Minimum version for fractional EXTINF durations."),
        (Exact(4), Assigned, "Version 4", "Minimum version for EXT-X-BYTERANGE and EXT-X-I-FRAMES-ONLY."),
        (Exact(5), Assigned, "Version 5", "Adds SAMPLE-AES and key format attributes. At this version EXT-X-MAP requires EXT-X-I-FRAMES-ONLY."),
        (Exact(6), Assigned, "Version 6", "Allows EXT-X-MAP without EXT-X-I-FRAMES-ONLY and applies the target duration limit after rounding."),
        (Exact(7), Assigned, "Version 7", "Minimum version for SERVICE identifiers on closed captions."),
        (Exact(8), Assigned, "Version 8", "Minimum version for variable substitution."),
        (Exact(9), Assigned, "Version 9", "Minimum version for EXT-X-SKIP."),
        (Exact(10), Assigned, "Version 10", "Minimum version for skipping date ranges in a delta update."),
        (Exact(11), Assigned, "Version 11", "Minimum version for the QUERYPARAM attribute on EXT-X-DEFINE."),
        (Exact(12), Assigned, "Version 12", "Minimum version for attributes with a REQ- prefix."),
        (Exact(13), Assigned, "Version 13", "Minimum version for INSTREAM-ID on renditions other than closed captions."),
    ]
}

/// HLS Master (Multivariant) Playlist listing Variant Streams and alternative Renditions.
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "hls_master_playlist",
    spec = media_standards::RFC8216,
    syntax = "4.3.4",
    semantics = "4.3.4",
    reference(spec = media_standards::HLS_2ND_22, role = informative, clause = "4.4.6")
)]
pub struct MasterPlaylist {
    /// Playlist protocol compatibility version (EXT-X-VERSION).
    #[wire(
        values = CompatibilityVersion,
        syntax = "4.3.1.2",
        semantics = "7",
        note = "Optional; defaults to version 1 when omitted and must appear at most once."
    )]
    pub version: Option<u8>,
    /// Indicates all media samples in every segment can be decoded independently (EXT-X-INDEPENDENT-SEGMENTS).
    #[wire(
        domain = Flag,
        syntax = "4.3.5.1",
        note = "Defaults to false when omitted; must appear at most once."
    )]
    pub independent_segments: bool,
    /// Playlist-wide content decryption key declarations (EXT-X-SESSION-KEY).
    #[wire(domain = Structure, rename = "session_key", spec = media_standards::RFC8216, syntax = "4.3.4.5")]
    pub session_keys: Vec<EncryptionKey>,
    /// Alternative Media Renditions declared via EXT-X-MEDIA.
    #[wire(domain = Structure, rename = "media_rendition", syntax = "4.3.4.1")]
    pub media: Vec<MediaRendition>,
    /// Variant Streams declared via EXT-X-STREAM-INF and their following URIs.
    #[wire(domain = Structure, rename = "variant", syntax = "4.3.4.2")]
    pub variants: Vec<VariantStream>,
}

impl MasterPlaylist {
    pub fn parse(input: &str) -> HlsFormatResult<Self> {
        match HlsPlaylist::parse(input)? {
            HlsPlaylist::Master(master) => Ok(master),
            HlsPlaylist::Media(_) => Err(HlsFormatError::MixedPlaylistType),
        }
    }

    pub fn validate(&self) -> HlsFormatResult<()> {
        writer::validate_master_playlist(self)
    }

    pub fn try_to_m3u8(&self) -> HlsFormatResult<String> {
        self.validate()?;
        Ok(writer::render_master_playlist(self))
    }

    pub fn to_m3u8(&self) -> String {
        writer::render_master_playlist(self)
    }
}

impl FromStr for MasterPlaylist {
    type Err = HlsFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for MasterPlaylist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writer::write_master_playlist(f, self)
    }
}

impl WireDecode for MasterPlaylist {
    type Error = HlsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let text = reader.read_utf8(reader.remaining())?;
        Self::parse(&text)
    }
}

impl WireEncode for MasterPlaylist {
    type Error = HlsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        write!(writer, "{self}")?;
        Ok(())
    }
}

/// HLS and Low-Latency HLS Media Playlist containing Media Segments and live delivery controls.
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "hls_media_playlist",
    spec = media_standards::HLS_2ND_22,
    semantics = "4.4.3",
    reference(spec = media_standards::RFC8216, role = informative, clause = "4.3.3")
)]
pub struct MediaPlaylist {
    /// Playlist protocol compatibility version (EXT-X-VERSION).
    #[wire(
        values = CompatibilityVersion,
        spec = media_standards::RFC8216,
        syntax = "4.3.1.2",
        semantics = "7",
        note = "Optional; defaults to version 1 when omitted and must appear at most once."
    )]
    pub version: Option<u8>,
    /// Maximum Media Segment duration in the playlist (EXT-X-TARGETDURATION).
    #[wire(
        domain = Numeric,
        unit = "s",
        spec = media_standards::RFC8216,
        syntax = "4.3.3.1",
        constraint = "4.3.3.1",
        note = "Required decimal-integer; must appear exactly once."
    )]
    pub target_duration: u64,
    /// Media Sequence Number of the first Media Segment in the playlist (EXT-X-MEDIA-SEQUENCE).
    #[wire(
        domain = Numeric,
        spec = media_standards::RFC8216,
        syntax = "4.3.3.2",
        note = "Defaults to 0 when omitted; must appear before any media segment."
    )]
    pub media_sequence: u64,
    /// Discontinuity Sequence Number of the first Media Segment in the playlist (EXT-X-DISCONTINUITY-SEQUENCE).
    #[wire(
        domain = Numeric,
        spec = media_standards::RFC8216,
        syntax = "4.3.3.3",
        note = "Defaults to 0 when omitted; must appear before any media segment or EXT-X-DISCONTINUITY."
    )]
    pub discontinuity_sequence: Option<u64>,
    /// Mutability classification of the Media Playlist (EXT-X-PLAYLIST-TYPE).
    #[wire(
        spec = media_standards::RFC8216,
        syntax = "4.3.3.5",
        values = PlaylistType,
        note = "Optional; omitted indicates a sliding live window."
    )]
    pub playlist_type: Option<PlaylistType>,
    /// Indicates all media samples in every segment can be decoded independently (EXT-X-INDEPENDENT-SEGMENTS).
    #[wire(
        domain = Flag,
        spec = media_standards::RFC8216,
        syntax = "4.3.5.1",
        note = "Defaults to false when omitted; must appear at most once."
    )]
    pub independent_segments: bool,
    /// Low-Latency HLS server capabilities and hold-back controls (EXT-X-SERVER-CONTROL).
    #[wire(domain = Structure, spec = media_standards::HLS_2ND_22, syntax = "4.4.3.8")]
    pub server_control: Option<ServerControl>,
    /// Partial Segment target duration declaration (EXT-X-PART-INF).
    #[wire(
        domain = Structure,
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.3.7",
        note = "Required when EXT-X-PART tags are present."
    )]
    pub part_inf: Option<PartInf>,
    /// Playlist Delta Update omission header (EXT-X-SKIP).
    #[wire(
        domain = Structure,
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.5.2",
        note = "Must appear before any media segment or segment tag."
    )]
    pub skip: Option<SkipInfo>,
    /// Header-level Media Initialization Section applying before the first segment (EXT-X-MAP).
    #[wire(domain = Structure, spec = media_standards::RFC8216, syntax = "4.3.2.5")]
    pub init_map: Option<InitMap>,
    /// Date range metadata tags associating time ranges with attributes and SCTE-35 markers (EXT-X-DATERANGE).
    #[wire(domain = Structure, rename = "date_range", spec = media_standards::RFC8216, syntax = "4.3.2.7")]
    pub date_ranges: Vec<DateRange>,
    /// Completed Media Segments in playlist order.
    #[wire(
        domain = Structure,
        rename = "segment",
        spec = media_standards::RFC8216,
        syntax = "4.3.2",
        reference(spec = media_standards::HLS_2ND_22, role = semantics, clause = "4.4.4")
    )]
    pub segments: Vec<MediaSegment>,
    /// Encryption keys declared after the last completed segment (EXT-X-KEY).
    #[wire(domain = Structure, rename = "trailing_key", spec = media_standards::RFC8216, syntax = "4.3.2.4")]
    pub trailing_keys: Vec<EncryptionKey>,
    /// Initialization section declared after the last completed segment for an open LL-HLS tail (EXT-X-MAP).
    #[wire(
        domain = Structure,
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.4.5",
        note = "Applies to trailing partial segments of the next incomplete segment."
    )]
    pub trailing_init_map: Option<InitMap>,
    /// Discontinuity declared after the last completed segment preceding an open LL-HLS tail (EXT-X-DISCONTINUITY).
    #[wire(
        domain = Flag,
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.4.3",
        note = "Defaults to false; precedes trailing partial segments of the next incomplete segment."
    )]
    pub trailing_discontinuity: bool,
    /// Partial Segments belonging to the currently incomplete segment at the live edge (EXT-X-PART).
    #[wire(domain = Structure, spec = media_standards::HLS_2ND_22, syntax = "4.4.4.9")]
    pub trailing_parts: Vec<PartialSegment>,
    /// Preload hints for upcoming partial segments or initialization maps (EXT-X-PRELOAD-HINT).
    #[wire(
        domain = Structure,
        rename = "preload_hint",
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.5.3"
    )]
    pub preload_hints: Vec<PreloadHint>,
    /// Status reports for sibling Media Playlists (EXT-X-RENDITION-REPORT).
    #[wire(
        domain = Structure,
        rename = "rendition_report",
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.5.4"
    )]
    pub rendition_reports: Vec<RenditionReport>,
    /// Indicates no more Media Segments will be added to the playlist (EXT-X-ENDLIST).
    #[wire(
        domain = Flag,
        spec = media_standards::RFC8216,
        syntax = "4.3.3.4",
        note = "Defaults to false; must appear at most once."
    )]
    pub end_list: bool,
}

impl MediaPlaylist {
    pub fn parse(input: &str) -> HlsFormatResult<Self> {
        match HlsPlaylist::parse(input)? {
            HlsPlaylist::Media(media) => Ok(media),
            HlsPlaylist::Master(_) => Err(HlsFormatError::MixedPlaylistType),
        }
    }

    pub fn validate(&self) -> HlsFormatResult<()> {
        writer::validate_media_playlist(self)
    }

    pub fn try_to_m3u8(&self) -> HlsFormatResult<String> {
        self.validate()?;
        Ok(writer::render_media_playlist(self))
    }

    pub fn to_m3u8(&self) -> String {
        writer::render_media_playlist(self)
    }
}

impl FromStr for MediaPlaylist {
    type Err = HlsFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for MediaPlaylist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writer::write_media_playlist(f, self)
    }
}

impl WireDecode for MediaPlaylist {
    type Error = HlsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let text = reader.read_utf8(reader.remaining())?;
        Self::parse(&text)
    }
}

impl WireEncode for MediaPlaylist {
    type Error = HlsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        write!(writer, "{self}")?;
        Ok(())
    }
}

/// Top-level HLS Extended M3U playlist envelope (Master/Multivariant or Media Playlist).
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "hls_playlist",
    spec = media_standards::RFC8216,
    syntax = "4.1",
    reference(spec = media_standards::HLS_2ND_22, role = informative, clause = "4.1")
)]
#[wire_transient(
    header,
    domain = Fixed,
    syntax = "4.3.1.1",
    doc = "Mandatory #EXTM3U file header tag.",
    note = "Must be the first non-empty line (after an optional UTF-8 BOM)."
)]
#[wire_transient(
    comment,
    domain = Text,
    syntax = "4.1",
    doc = "Comment line or unrecognized tag line starting with '#'.",
    note = "Ignored by parsers per RFC 8216 sections 4.1 and 6.3.1."
)]
#[wire_transient(
    tag,
    local,
    doc = "Diagnostic location for a rejected playlist tag, duplicate singleton or misplaced URI line."
)]
#[allow(clippy::large_enum_variant)]
pub enum HlsPlaylist {
    Master(MasterPlaylist),
    Media(MediaPlaylist),
}

impl HlsPlaylist {
    pub fn parse(input: &str) -> HlsFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }

    pub fn validate(&self) -> HlsFormatResult<()> {
        match self {
            Self::Master(master) => master.validate(),
            Self::Media(media) => media.validate(),
        }
    }

    pub fn try_to_m3u8(&self) -> HlsFormatResult<String> {
        self.validate()?;
        Ok(writer::render_playlist(self))
    }

    pub fn to_m3u8(&self) -> String {
        writer::render_playlist(self)
    }
}

impl FromStr for HlsPlaylist {
    type Err = HlsFormatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TextInspect for HlsPlaylist {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        parser::decode_playlist_cursor(cursor)
    }
}

impl WireDecode for HlsPlaylist {
    type Error = HlsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let text = reader.read_utf8(reader.remaining())?;
        Self::parse(&text)
    }
}

impl fmt::Display for HlsPlaylist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writer::write_playlist(f, self)
    }
}

impl WireEncode for HlsPlaylist {
    type Error = HlsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        write!(writer, "{self}")?;
        Ok(())
    }
}
