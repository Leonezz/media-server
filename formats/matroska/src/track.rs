//! TrackEntry only describes a track. A caller can still show the
//! metadata and private-byte range for an unrecognized or encoded track.
use std::ops::Range;

use wire_codec::{
    ByteCursor, InspectValues, RefRole, ValueInfo, ValueKey, ValueTable, WireSchema, cicp,
};

use crate::{Result, fields::*};

/// draft-ietf-cellar-codec-22 §3.3.10. The ID alone does not determine
/// the NAL length field in a stored frame.
pub const VVC_CODEC_ID: &str = "V_MPEGI/ISO/VVC";

pub(super) const TRACK_NUMBER: u32 = 0xd7;
pub(super) const TRACK_UID: u32 = 0x73c5;
pub(super) const TRACK_TYPE: u32 = 0x83;
pub(super) const CODEC_ID: u32 = 0x86;
pub(super) const CODEC_PRIVATE: u32 = 0x63a2;
pub(super) const CONTENT_ENCODINGS: u32 = 0x6d80;
pub(super) const NAME: u32 = 0x536e;
pub(super) const LANGUAGE: u32 = 0x22b59c;
pub(super) const LANGUAGE_BCP47: u32 = 0x22b59d;
const DEFAULT_LANGUAGE: &str = "eng";
pub(super) const FLAG_LACING: u32 = 0x9c;
pub(super) const DEFAULT_DURATION: u32 = 0x23e383;
pub(super) const TRACK_TIMESTAMP_SCALE: u32 = 0x23314f;
pub(super) const CODEC_DELAY: u32 = 0x56aa;
pub(super) const SEEK_PRE_ROLL: u32 = 0x56bb;
pub(super) const VIDEO: u32 = 0xe0;
pub(super) const AUDIO: u32 = 0xe1;
pub(super) const PIXEL_WIDTH: u32 = 0xb0;
pub(super) const PIXEL_HEIGHT: u32 = 0xba;
pub(super) const ALPHA_MODE: u32 = 0x53c0;
pub(super) const COLOUR: u32 = 0x55b0;
pub(super) const MATRIX_COEFFICIENTS: u32 = 0x55b1;
pub(super) const TRANSFER_CHARACTERISTICS: u32 = 0x55ba;
pub(super) const PRIMARIES: u32 = 0x55bb;
pub(super) const RANGE: u32 = 0x55b9;
pub(super) const BITS_PER_CHANNEL: u32 = 0x55b2;
pub(super) const SAMPLING_FREQUENCY: u32 = 0xb5;
pub(super) const OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78b5;
pub(super) const CHANNELS: u32 = 0x9f;
pub(super) const BIT_DEPTH: u32 = 0x6264;

wire_codec::value_table! {
    TrackType, "matroska.track_type", media_standards::RFC9559, "Table 2",
    [
        (Exact(1), Assigned, "Video", "Pictures for display."),
        (Exact(2), Assigned, "Audio", "Audio samples."),
        (Exact(3), Assigned, "Complex", "The codec defines how to interpret a mixture of track types."),
        (Exact(16), Assigned, "Logo", "An image overlaid on video."),
        (Exact(17), Assigned, "Subtitle", "Subtitles or closed captions."),
        (Exact(18), Assigned, "Buttons", "Interactive buttons overlaid on video."),
        (Exact(32), Assigned, "Control", "Commands that control the player."),
        (Exact(33), Assigned, "Metadata", "Metadata applicable to the track or file."),
    ]
}

// The draft registry identifies codecs independently of local decoder support.
// A reclaimed spelling remains distinct from its replacement.
wire_codec::value_table! {
    CodecId, "matroska.codec_id", media_standards::MATROSKA_CODECS_22, "8.1",
    [
        (Text("A_AAC"), Assigned, "AAC", "Matroska audio mapping in section 3.4.1."),
        (Text("A_AAC/MPEG2/LC"), Assigned, "MPEG-2 AAC LC", "Matroska audio mapping in section 3.4.2."),
        (Text("A_AAC/MPEG2/LC/SBR"), Assigned, "MPEG-2 AAC LC with SBR", "Matroska audio mapping in section 3.4.3."),
        (Text("A_AAC/MPEG2/MAIN"), Assigned, "MPEG-2 AAC Main", "Matroska audio mapping in section 3.4.4."),
        (Text("A_AAC/MPEG2/SSR"), Assigned, "MPEG-2 AAC SSR", "Matroska audio mapping in section 3.4.5."),
        (Text("A_AAC/MPEG4/LC"), Assigned, "MPEG-4 AAC LC", "Matroska audio mapping in section 3.4.6."),
        (Text("A_AAC/MPEG4/LC/SBR"), Assigned, "MPEG-4 AAC LC with SBR", "Matroska audio mapping in section 3.4.7."),
        (Text("A_AAC/MPEG4/LTP"), Assigned, "MPEG-4 AAC LTP", "Matroska audio mapping in section 3.4.8."),
        (Text("A_AAC/MPEG4/MAIN"), Assigned, "MPEG-4 AAC Main", "Matroska audio mapping in section 3.4.9."),
        (Text("A_AAC/MPEG4/SSR"), Assigned, "MPEG-4 AAC SSR", "Matroska audio mapping in section 3.4.10."),
        (Text("A_AC3"), Assigned, "AC-3", "Matroska audio mapping in section 3.4.11."),
        (Text("A_AC3/BSID10"), Assigned, "AC-3 BSID 10", "Matroska audio mapping in section 3.4.13."),
        (Text("A_AC3/BSID9"), Assigned, "AC-3 BSID 9", "Matroska audio mapping in section 3.4.12."),
        (Text("A_ALAC"), Assigned, "Apple Lossless", "Matroska audio mapping in section 3.4.14."),
        (Text("A_ATRAC/AT1"), Assigned, "ATRAC1", "Matroska audio mapping in section 3.4.15."),
        (Text("A_DTS"), Assigned, "DTS", "Matroska audio mapping in section 3.4.16."),
        (Text("A_DTS/EXPRESS"), Assigned, "DTS Express", "Matroska audio mapping in section 3.4.17."),
        (Text("A_DTS/LOSSLESS"), Assigned, "DTS Lossless", "Matroska audio mapping in section 3.4.18."),
        (Text("A_EAC3"), Assigned, "E-AC-3", "Matroska audio mapping in section 3.4.19."),
        (Text("A_FLAC"), Assigned, "FLAC", "Matroska audio mapping in section 3.4.20."),
        (Text("A_MLP"), Assigned, "MLP", "Matroska audio mapping in section 3.4.21."),
        (Text("A_MPEG/L1"), Assigned, "MPEG Audio Layer I", "Matroska audio mapping in section 3.4.22."),
        (Text("A_MPEG/L2"), Assigned, "MPEG Audio Layer II", "Matroska audio mapping in section 3.4.23."),
        (Text("A_MPEG/L3"), Assigned, "MPEG Audio Layer III", "Matroska audio mapping in section 3.4.24."),
        (Text("A_MS/ACM"), Assigned, "Microsoft ACM", "Matroska audio mapping in section 3.4.25."),
        (Text("A_OPUS"), Assigned, "Opus", "Matroska audio mapping in section 3.4.32."),
        (Text("A_PCM/FLOAT/IEEE"), Assigned, "IEEE floating-point PCM", "Matroska audio mapping in section 3.4.33."),
        (Text("A_PCM/INT/BIG"), Assigned, "Big-endian integer PCM", "Matroska audio mapping in section 3.4.34."),
        (Text("A_PCM/INT/LIT"), Assigned, "Little-endian integer PCM", "Matroska audio mapping in section 3.4.35."),
        (Text("A_QUICKTIME"), Assigned, "QuickTime audio", "Matroska audio mapping in section 3.4.36."),
        (Text("A_QUICKTIME/QDM2"), Assigned, "QDesign Music 2", "Matroska audio mapping in section 3.4.38."),
        (Text("A_QUICKTIME/QDMC"), Assigned, "QDesign Music", "Matroska audio mapping in section 3.4.37."),
        (Text("A_REAL/14_4"), Assigned, "RealAudio 14.4", "Matroska audio mapping in section 3.4.26."),
        (Text("A_REAL/28_8"), Assigned, "RealAudio 28.8", "Matroska audio mapping in section 3.4.27."),
        (Text("A_REAL/ATRC"), Assigned, "RealAudio ATRAC3", "Matroska audio mapping in section 3.4.28."),
        (Text("A_REAL/COOK"), Assigned, "RealAudio Cook", "Matroska audio mapping in section 3.4.29."),
        (Text("A_REAL/RALF"), Assigned, "RealAudio Lossless", "Matroska audio mapping in section 3.4.30."),
        (Text("A_REAL/SIPR"), Assigned, "RealAudio SIPR", "Matroska audio mapping in section 3.4.31."),
        (Text("A_TRUEHD"), Assigned, "Dolby TrueHD", "Matroska audio mapping in section 3.4.39."),
        (Text("A_TTA1"), Assigned, "True Audio", "Matroska audio mapping in section 3.4.40."),
        (Text("A_VORBIS"), Assigned, "Vorbis", "Matroska audio mapping in section 3.4.41."),
        (Text("A_WAVPACK4"), Assigned, "WavPack 4", "Matroska audio mapping in section 3.4.42."),
        (Text("B_VOBBTN"), Assigned, "DVD buttons", "Matroska button mapping in section 3.6.1."),
        (Text("S_ARIBSUB"), Assigned, "ARIB subtitles", "Matroska subtitle mapping in section 3.5.1."),
        (Text("S_ASS"), Deprecated, "ASS", "Reclaimed ID. Use S_TEXT/ASS for new files."),
        (Text("S_DVBSUB"), Assigned, "DVB subtitles", "Matroska subtitle mapping in section 3.5.2."),
        (Text("S_HDMV/PGS"), Assigned, "HDMV presentation graphics", "Matroska subtitle mapping in section 3.5.3."),
        (Text("S_HDMV/TEXTST"), Assigned, "HDMV text", "Matroska subtitle mapping in section 3.5.4."),
        (Text("S_IMAGE/BMP"), Assigned, "Bitmap subtitles", "Matroska subtitle mapping in section 3.5.6."),
        (Text("S_KATE"), Assigned, "Kate", "Matroska subtitle mapping in section 3.5.5."),
        (Text("S_SSA"), Deprecated, "SSA", "Reclaimed ID. Use S_TEXT/SSA for new files."),
        (Text("S_TEXT/ASCII"), Assigned, "ASCII text", "Matroska subtitle mapping in section 3.5.8."),
        (Text("S_TEXT/ASS"), Assigned, "ASS", "Matroska subtitle mapping in section 3.5.7."),
        (Text("S_TEXT/SSA"), Assigned, "SSA", "Matroska subtitle mapping in section 3.5.9."),
        (Text("S_TEXT/USF"), Assigned, "Universal Subtitle Format", "Matroska subtitle mapping in section 3.5.10."),
        (Text("S_TEXT/UTF8"), Assigned, "UTF-8 text", "Matroska subtitle mapping in section 3.5.11."),
        (Text("S_TEXT/WEBVTT"), Assigned, "WebVTT", "Matroska subtitle mapping in section 3.5.12."),
        (Text("S_VOBSUB"), Assigned, "VobSub", "Matroska subtitle mapping in section 3.5.13."),
        (Text("V_AV1"), Assigned, "AV1", "Matroska video mapping in section 3.3.1."),
        (Text("V_AVS2"), Assigned, "AVS2", "Matroska video mapping in section 3.3.2."),
        (Text("V_AVS3"), Assigned, "AVS3", "Matroska video mapping in section 3.3.3."),
        (Text("V_CAVS"), Assigned, "AVS1", "Matroska video mapping in section 3.3.4."),
        (Text("V_DIRAC"), Assigned, "Dirac / VC-2", "Matroska video mapping in section 3.3.5."),
        (Text("V_FFV1"), Assigned, "FFV1", "Matroska video mapping in section 3.3.6."),
        (Text("V_JPEG2000"), Assigned, "JPEG 2000", "Matroska video mapping in section 3.3.7."),
        (Text("V_MJPEG"), Assigned, "Motion JPEG", "Matroska video mapping in section 3.3.8."),
        (Text("V_MPEG1"), Assigned, "MPEG-1 Video", "Matroska video mapping in section 3.3.11."),
        (Text("V_MPEG2"), Assigned, "MPEG-2 Video", "Matroska video mapping in section 3.3.12."),
        (Text("V_MPEG4/ISO/AP"), Assigned, "MPEG-4 Advanced Profile", "Matroska video mapping in section 3.3.14."),
        (Text("V_MPEG4/ISO/ASP"), Assigned, "MPEG-4 Advanced Simple Profile", "Matroska video mapping in section 3.3.15."),
        (Text("V_MPEG4/ISO/AVC"), Assigned, "AVC / H.264", "Matroska video mapping in section 3.3.13."),
        (Text("V_MPEG4/ISO/SP"), Assigned, "MPEG-4 Simple Profile", "Matroska video mapping in section 3.3.16."),
        (Text("V_MPEG4/MS/V3"), Assigned, "Microsoft MPEG-4 v3", "Matroska video mapping in section 3.3.17."),
        (Text("V_MPEGH/ISO/HEVC"), Assigned, "HEVC / H.265", "Matroska video mapping in section 3.3.9."),
        (Text(VVC_CODEC_ID), Assigned, "VVC / H.266", "Matroska video mapping in section 3.3.10."),
        (Text("V_MS/VFW/FOURCC"), Assigned, "Video for Windows", "Matroska video mapping in section 3.3.18."),
        (Text("V_PRORES"), Assigned, "Apple ProRes", "Matroska video mapping in section 3.3.20."),
        (Text("V_QUICKTIME"), Assigned, "QuickTime video", "Matroska video mapping in section 3.3.19."),
        (Text("V_REAL/RV10"), Assigned, "RealVideo RV10", "Matroska video mapping in section 3.3.21."),
        (Text("V_REAL/RV20"), Assigned, "RealVideo RV20", "Matroska video mapping in section 3.3.22."),
        (Text("V_REAL/RV30"), Assigned, "RealVideo RV30", "Matroska video mapping in section 3.3.23."),
        (Text("V_REAL/RV40"), Assigned, "RealVideo RV40", "Matroska video mapping in section 3.3.24."),
        (Text("V_THEORA"), Assigned, "Theora", "Matroska video mapping in section 3.3.25."),
        (Text("V_UNCOMPRESSED"), Assigned, "Uncompressed video", "Matroska video mapping in section 3.3.26."),
        (Text("V_VC1"), Assigned, "VC-1", "Matroska video mapping in section 3.3.27."),
        (Text("V_VP8"), Assigned, "VP8", "Matroska video mapping in section 3.3.28."),
        (Text("V_VP9"), Assigned, "VP9", "Matroska video mapping in section 3.3.29."),
    ]
}

wire_codec::value_table! {
    AlphaMode, "matroska.alpha_mode", media_standards::RFC9559, "Table 6",
    [
        (Exact(0), Assigned, "None", "BlockAddID 1 does not signal an alpha channel."),
        (Exact(1), Assigned, "Present", "BlockAdditional with BlockAddID 1 carries alpha data."),
    ]
}

wire_codec::value_table! {
    ColourRange, "matroska.range", media_standards::RFC9559, "Table 15",
    [
        (Exact(0), Unspecified, "Unspecified", "The track does not specify a sample range."),
        (Exact(1), Assigned, "Broadcast", "Samples use broadcast range."),
        (Exact(2), Assigned, "Full", "Samples use the full range without clipping."),
        (Exact(3), Assigned, "Derived", "MatrixCoefficients and TransferCharacteristics determine the range."),
    ]
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1")]
#[wire(name = "matroska_track")]
pub struct Track {
    #[wire(
        domain = Identifier,
        rename = "track_number",
        semantics = "5.1.4.1.1",
        doc = "Positive number used by blocks to select this track within the Segment."
    )]
    pub number: u64,
    #[wire(
        domain = Identifier,
        rename = "track_uid",
        semantics = "5.1.4.1.2",
        doc = "Persistent identifier for this track across remuxing operations."
    )]
    pub uid: u64,
    #[wire(
        values = TrackType,
        semantics = "5.1.4.1.3",
        doc = "Class of media carried by the track, such as video, audio or subtitles."
    )]
    pub track_type: u64,
    #[wire(
        values = CodecId,
        semantics = "5.1.4.1.21",
        doc = "Registered codec identifier that determines how to interpret the track data."
    )]
    pub codec_id: String,
    #[wire(
        domain = Opaque,
        semantics = "5.1.4.1.22",
        doc = "Codec-specific initialization bytes for the track."
    )]
    pub codec_private: Option<Range<usize>>,
    #[wire(
        domain = Structure,
        semantics = "5.1.4.1.31",
        doc = "Ordered transformations applied to track data, such as compression or encryption."
    )]
    pub content_encodings: Option<crate::ContentEncodings>,
    #[wire(domain = Text, semantics = "5.1.4.1.18", doc = "Human-readable track name.")]
    pub name: Option<String>,
    #[wire(
        domain = Text,
        semantics = "5.1.4.1.19",
        doc = "Legacy Matroska language identifier. Defaults to eng and is superseded by LanguageBCP47 when present."
    )]
    pub language: Option<String>,
    #[wire(domain = Text, semantics = "5.1.4.1.20", doc = "BCP 47 language tag for the track.")]
    pub language_bcp47: Option<String>,
    #[wire(
        domain = Flag,
        rename = "flag_lacing",
        semantics = "5.1.4.1.12",
        doc = "Whether a block of this track may contain multiple laced frames."
    )]
    pub lacing: bool,
    #[wire(
        domain = Numeric,
        rename = "default_duration",
        semantics = "5.1.4.1.13",
        doc = "Nominal duration of a frame in nanoseconds."
    )]
    pub default_duration_ns: Option<u64>,
    #[wire(
        domain = Numeric,
        rename = "track_timestamp_scale",
        semantics = "5.1.4.1.15",
        doc = "Multiplier converting Track Ticks to Segment Ticks."
    )]
    pub timestamp_scale: f64,
    #[wire(
        domain = Numeric,
        rename = "codec_delay",
        semantics = "5.1.4.1.25",
        doc = "Codec-inherent delay in nanoseconds subtracted from the frame timestamp."
    )]
    pub codec_delay_ns: u64,
    #[wire(
        domain = Numeric,
        rename = "seek_pre_roll",
        semantics = "5.1.4.1.26",
        doc = "Nanoseconds of data to decode before presenting at a seek target."
    )]
    pub seek_pre_roll_ns: u64,
    #[wire(
        domain = Structure,
        semantics = "5.1.4.1.28",
        doc = "Image geometry, display and colour properties of a video track."
    )]
    pub video: Option<Video>,
    #[wire(
        domain = Structure,
        semantics = "5.1.4.1.29",
        doc = "Sampling and channel properties of an audio track."
    )]
    pub audio: Option<Audio>,
}

impl Track {
    /// RFC 9559 §5.1.4.1.19 gives LanguageBCP47 precedence and defaults
    /// an omitted or empty Language to `eng`. Keep both wire fields intact.
    pub fn effective_language(&self) -> &str {
        self.language_bcp47
            .as_deref()
            .or(self.language.as_deref().filter(|tag| !tag.is_empty()))
            .unwrap_or(DEFAULT_LANGUAGE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1.28")]
#[wire(name = "matroska_video")]
pub struct Video {
    #[wire(
        domain = Numeric,
        rename = "pixel_width",
        semantics = "5.1.4.1.28.6",
        doc = "Encoded video width in pixels before cropping."
    )]
    pub width: u64,
    #[wire(
        domain = Numeric,
        rename = "pixel_height",
        semantics = "5.1.4.1.28.7",
        doc = "Encoded video height in pixels before cropping."
    )]
    pub height: u64,
    #[wire(
        values = AlphaMode,
        semantics = "5.1.4.1.28.4",
        doc = "Indicates whether supplementary block data can carry an alpha channel."
    )]
    pub alpha_mode: u64,
    #[wire(
        domain = Structure,
        semantics = "5.1.4.1.28.16",
        doc = "Colour representation and mastering information for the video."
    )]
    pub colour: Option<Colour>,
}

// RFC 9559 enumerates exactly the individual codes from the original CICP
// tables. It does not list their reserved ranges or later matrix assignments.
// Reuse the code definitions while citing the RFC's own restrictions.
const fn listed_codes<const N: usize>(table: &ValueTable) -> [ValueInfo; N] {
    let source = table.entries();
    let mut entries = [source[0]; N];
    let mut i = 0;
    let mut n = 0;
    while i < source.len() {
        if let ValueKey::Exact(_) = source[i].key {
            entries[n] = source[i];
            n += 1;
        }
        i += 1;
    }
    assert!(n == N);
    entries
}

macro_rules! colour_codes {
    ($name:ident, $source:ident, $count:literal, $id:literal, $table:literal) => {
        struct $name;
        impl InspectValues for $name {
            const TABLE: &'static ValueTable = {
                static ENTRIES: [ValueInfo; $count] = listed_codes(cicp::$source::TABLE);
                static TABLE: ValueTable = ValueTable::new(
                    $id,
                    &[media_standards::RFC9559.reference(RefRole::ValueTable, Some($table))],
                    &ENTRIES,
                );
                &TABLE
            };
        }
    };
}

colour_codes!(
    Matrix,
    CicpMatrixCoefficients,
    15,
    "matroska.matrix_coefficients",
    "Table 12"
);
colour_codes!(
    Transfer,
    CicpTransferCharacteristics,
    19,
    "matroska.transfer_characteristics",
    "Table 16"
);
colour_codes!(
    Primaries,
    CicpColorPrimaries,
    14,
    "matroska.primaries",
    "Table 17"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name="matroska_colour",spec=media_standards::RFC9559,syntax="5.1.4.1.28.16")]
pub struct Colour {
    #[wire(
        rename = "matrix_coefficients",
        values = Matrix,
        semantics = "5.1.4.1.28.17",
        doc = "Matrix used to derive luma and chroma from the colour components."
    )]
    pub matrix: u64,
    #[wire(
        rename = "transfer_characteristics",
        values = Transfer,
        semantics = "5.1.4.1.28.26",
        doc = "Transfer function relating colour values to the underlying light intensity."
    )]
    pub transfer: u64,
    #[wire(
        values = Primaries,
        semantics = "5.1.4.1.28.27",
        doc = "Chromaticities of the colour primaries and the reference white point."
    )]
    pub primaries: u64,
    #[wire(
        values = ColourRange,
        semantics = "5.1.4.1.28.25",
        doc = "Code identifying the range of sample values, including broadcast and full range."
    )]
    pub range: u64,
    #[wire(
        domain = Numeric,
        semantics = "5.1.4.1.28.18",
        doc = "Number of bits per colour channel, with zero denoting unspecified depth."
    )]
    pub bits_per_channel: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1.29")]
#[wire(name = "matroska_audio")]
pub struct Audio {
    #[wire(
        domain = Numeric,
        semantics = "5.1.4.1.29.1",
        doc = "Sampling frequency of the encoded audio in hertz."
    )]
    pub sampling_frequency: f64,
    #[wire(
        domain = Numeric,
        semantics = "5.1.4.1.29.2",
        doc = "Output sampling frequency in hertz after any codec-specific reconstruction."
    )]
    pub output_sampling_frequency: f64,
    #[wire(
        domain = Numeric,
        semantics = "5.1.4.1.29.3",
        doc = "Number of channels in the audio track."
    )]
    pub channels: u64,
    #[wire(
        domain = Numeric,
        semantics = "5.1.4.1.29.4",
        doc = "Number of significant bits per audio sample."
    )]
    pub bit_depth: Option<u64>,
}

pub(super) fn track(c: &mut impl ByteCursor, context: &mut Children) -> Result<Track> {
    let f = Track::F;
    let (mut number, mut uid, mut track_type, mut codec_id) = (None, None, None, None);
    let (mut private, mut encodings, mut name, mut language, mut bcp47) =
        (None, None, None, None, None);
    let (mut lacing, mut duration, mut scale, mut delay, mut pre_roll) =
        (None, None, None, None, None);
    let (mut picture, mut sound) = (None, None);
    context.read(c, |id, range, v, child| match id {
        TRACK_NUMBER => once(&mut number, id, uint(v, f.number, id, |n| n > 0)?),
        TRACK_UID => once(&mut uid, id, uint(v, f.uid, id, |n| n > 0)?),
        TRACK_TYPE => once(&mut track_type, id, uint(v, f.track_type, id, |n| n > 0)?),
        CODEC_ID => once(&mut codec_id, id, string(v, f.codec_id, id, true)?),
        CODEC_PRIVATE => {
            v.advance(f.codec_private, range.len())?;
            once(&mut private, id, range)
        }
        CONTENT_ENCODINGS => {
            let items = v.scope(f.content_encodings, |v| {
                crate::wrappers::encodings(v, child)
            })?;
            once(&mut encodings, id, crate::ContentEncodings { range, items })
        }
        NAME => once(&mut name, id, string(v, f.name, id, false)?),
        LANGUAGE => once(&mut language, id, string(v, f.language, id, true)?),
        LANGUAGE_BCP47 => once(&mut bcp47, id, string(v, f.language_bcp47, id, true)?),
        FLAG_LACING => once(
            &mut lacing,
            id,
            default_uint(v, f.lacing, id, 1, |n| n <= 1)? != 0,
        ),
        DEFAULT_DURATION => once(
            &mut duration,
            id,
            uint(v, f.default_duration_ns, id, |n| n > 0)?,
        ),
        TRACK_TIMESTAMP_SCALE => once(&mut scale, id, default_float(v, f.timestamp_scale, id, 1.)?),
        CODEC_DELAY => once(&mut delay, id, unsigned(v, f.codec_delay_ns, id)?),
        SEEK_PRE_ROLL => once(&mut pre_roll, id, unsigned(v, f.seek_pre_roll_ns, id)?),
        VIDEO => once(&mut picture, id, v.scope(f.video, |v| video(v, child))?),
        AUDIO => once(&mut sound, id, v.scope(f.audio, |v| audio(v, child))?),
        _ => child.extension(v),
    })?;
    Ok(Track {
        number: required(number, TRACK_NUMBER)?,
        uid: required(uid, TRACK_UID)?,
        track_type: required(track_type, TRACK_TYPE)?,
        codec_id: required(codec_id, CODEC_ID)?,
        codec_private: private,
        content_encodings: encodings,
        name,
        language,
        language_bcp47: bcp47,
        lacing: lacing.unwrap_or(true),
        default_duration_ns: duration,
        timestamp_scale: scale.unwrap_or(1.),
        codec_delay_ns: delay.unwrap_or(0),
        seek_pre_roll_ns: pre_roll.unwrap_or(0),
        video: picture,
        audio: sound,
    })
}

fn video(c: &mut impl ByteCursor, context: &mut Children) -> Result<Video> {
    let f = Video::F;
    let (mut width, mut height, mut alpha, mut signal) = (None, None, None, None);
    context.read(c, |id, _, v, child| match id {
        PIXEL_WIDTH => once(&mut width, id, uint(v, f.width, id, |n| n > 0)?),
        PIXEL_HEIGHT => once(&mut height, id, uint(v, f.height, id, |n| n > 0)?),
        ALPHA_MODE => once(&mut alpha, id, unsigned(v, f.alpha_mode, id)?),
        COLOUR => once(&mut signal, id, v.scope(f.colour, |v| colour(v, child))?),
        _ => child.extension(v),
    })?;
    Ok(Video {
        width: required(width, PIXEL_WIDTH)?,
        height: required(height, PIXEL_HEIGHT)?,
        alpha_mode: alpha.unwrap_or(0),
        colour: signal,
    })
}

fn colour(c: &mut impl ByteCursor, context: &mut Children) -> Result<Colour> {
    let f = Colour::F;
    let (mut matrix, mut transfer, mut primaries, mut range, mut bits) =
        (None, None, None, None, None);
    context.read(c, |id, _, v, child| match id {
        MATRIX_COEFFICIENTS => once(&mut matrix, id, default_uint(v, f.matrix, id, 2, |_| true)?),
        TRANSFER_CHARACTERISTICS => once(
            &mut transfer,
            id,
            default_uint(v, f.transfer, id, 2, |_| true)?,
        ),
        PRIMARIES => once(
            &mut primaries,
            id,
            default_uint(v, f.primaries, id, 2, |_| true)?,
        ),
        RANGE => once(&mut range, id, unsigned(v, f.range, id)?),
        BITS_PER_CHANNEL => once(&mut bits, id, unsigned(v, f.bits_per_channel, id)?),
        _ => child.extension(v),
    })?;
    Ok(Colour {
        matrix: matrix.unwrap_or(2),
        transfer: transfer.unwrap_or(2),
        primaries: primaries.unwrap_or(2),
        range: range.unwrap_or(0),
        bits_per_channel: bits,
    })
}

fn audio(c: &mut impl ByteCursor, context: &mut Children) -> Result<Audio> {
    let f = Audio::F;
    let (mut sample, mut output, mut channels, mut bits) = (None, None, None, None);
    context.read(c, |id, _, v, child| match id {
        SAMPLING_FREQUENCY => once(
            &mut sample,
            id,
            default_float(v, f.sampling_frequency, id, 8000.)?,
        ),
        OUTPUT_SAMPLING_FREQUENCY => once(
            &mut output,
            id,
            positive_float(v, f.output_sampling_frequency, id)?,
        ),
        CHANNELS => once(
            &mut channels,
            id,
            default_uint(v, f.channels, id, 1, |n| n > 0)?,
        ),
        BIT_DEPTH => once(&mut bits, id, uint(v, f.bit_depth, id, |n| n > 0)?),
        _ => child.extension(v),
    })?;
    let hz = sample.unwrap_or(8000.);
    Ok(Audio {
        sampling_frequency: hz,
        output_sampling_frequency: output.unwrap_or(hz),
        channels: channels.unwrap_or(1),
        bit_depth: bits,
    })
}
