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

const TRACK_NUMBER: u32 = 0xd7;
const TRACK_UID: u32 = 0x73c5;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63a2;
const CONTENT_ENCODINGS: u32 = 0x6d80;
const NAME: u32 = 0x536e;
const LANGUAGE: u32 = 0x22b59c;
const LANGUAGE_BCP47: u32 = 0x22b59d;
const DEFAULT_LANGUAGE: &str = "eng";
const FLAG_LACING: u32 = 0x9c;
const DEFAULT_DURATION: u32 = 0x23e383;
const TRACK_TIMESTAMP_SCALE: u32 = 0x23314f;
const CODEC_DELAY: u32 = 0x56aa;
const SEEK_PRE_ROLL: u32 = 0x56bb;
const VIDEO: u32 = 0xe0;
const AUDIO: u32 = 0xe1;
const PIXEL_WIDTH: u32 = 0xb0;
const PIXEL_HEIGHT: u32 = 0xba;
const ALPHA_MODE: u32 = 0x53c0;
const COLOUR: u32 = 0x55b0;
const MATRIX_COEFFICIENTS: u32 = 0x55b1;
const TRANSFER_CHARACTERISTICS: u32 = 0x55ba;
const PRIMARIES: u32 = 0x55bb;
const RANGE: u32 = 0x55b9;
const BITS_PER_CHANNEL: u32 = 0x55b2;
const SAMPLING_FREQUENCY: u32 = 0xb5;
const OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78b5;
const CHANNELS: u32 = 0x9f;
const BIT_DEPTH: u32 = 0x6264;

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1")]
#[wire(name = "matroska_track")]
pub struct Track {
    #[wire(
        rename = "track_number",
        semantics = "5.1.4.1.1",
        doc = "Positive number used by blocks to select this track within the Segment."
    )]
    pub number: u64,
    #[wire(
        rename = "track_uid",
        semantics = "5.1.4.1.2",
        doc = "Persistent identifier for this track across remuxing operations."
    )]
    pub uid: u64,
    #[wire(
        semantics = "5.1.4.1.3",
        doc = "Class of media carried by the track, such as video, audio or subtitles."
    )]
    pub track_type: u64,
    #[wire(
        semantics = "5.1.4.1.21",
        doc = "Registered codec identifier that determines how to interpret the track data."
    )]
    pub codec_id: String,
    #[wire(
        semantics = "5.1.4.1.22",
        doc = "Codec-specific initialization bytes for the track."
    )]
    pub codec_private: Option<Range<usize>>,
    #[wire(
        semantics = "5.1.4.1.31",
        doc = "Ordered transformations applied to track data, such as compression or encryption."
    )]
    pub content_encodings: Option<crate::ContentEncodings>,
    #[wire(semantics = "5.1.4.1.18", doc = "Human-readable track name.")]
    pub name: Option<String>,
    #[wire(
        semantics = "5.1.4.1.19",
        doc = "Legacy Matroska language identifier. Defaults to eng and is superseded by LanguageBCP47 when present."
    )]
    pub language: Option<String>,
    #[wire(semantics = "5.1.4.1.20", doc = "BCP 47 language tag for the track.")]
    pub language_bcp47: Option<String>,
    #[wire(
        rename = "flag_lacing",
        semantics = "5.1.4.1.12",
        doc = "Whether a block of this track may contain multiple laced frames."
    )]
    pub lacing: bool,
    #[wire(
        rename = "default_duration",
        semantics = "5.1.4.1.13",
        doc = "Nominal duration of a frame in nanoseconds."
    )]
    pub default_duration_ns: Option<u64>,
    #[wire(
        rename = "track_timestamp_scale",
        semantics = "5.1.4.1.15",
        doc = "Multiplier converting Track Ticks to Segment Ticks."
    )]
    pub timestamp_scale: f64,
    #[wire(
        rename = "codec_delay",
        semantics = "5.1.4.1.25",
        doc = "Codec-inherent delay in nanoseconds subtracted from the frame timestamp."
    )]
    pub codec_delay_ns: u64,
    #[wire(
        rename = "seek_pre_roll",
        semantics = "5.1.4.1.26",
        doc = "Nanoseconds of data to decode before presenting at a seek target."
    )]
    pub seek_pre_roll_ns: u64,
    #[wire(
        semantics = "5.1.4.1.28",
        doc = "Image geometry, display and colour properties of a video track."
    )]
    pub video: Option<Video>,
    #[wire(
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
        rename = "pixel_width",
        semantics = "5.1.4.1.28.6",
        doc = "Encoded video width in pixels before cropping."
    )]
    pub width: u64,
    #[wire(
        rename = "pixel_height",
        semantics = "5.1.4.1.28.7",
        doc = "Encoded video height in pixels before cropping."
    )]
    pub height: u64,
    #[wire(
        semantics = "5.1.4.1.28.4",
        doc = "Indicates whether supplementary block data can carry an alpha channel."
    )]
    pub alpha_mode: u64,
    #[wire(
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
        semantics = "5.1.4.1.28.25",
        doc = "Code identifying the range of sample values, including broadcast and full range."
    )]
    pub range: u64,
    #[wire(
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
        semantics = "5.1.4.1.29.1",
        doc = "Sampling frequency of the encoded audio in hertz."
    )]
    pub sampling_frequency: f64,
    #[wire(
        semantics = "5.1.4.1.29.2",
        doc = "Output sampling frequency in hertz after any codec-specific reconstruction."
    )]
    pub output_sampling_frequency: f64,
    #[wire(
        semantics = "5.1.4.1.29.3",
        doc = "Number of channels in the audio track."
    )]
    pub channels: u64,
    #[wire(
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
