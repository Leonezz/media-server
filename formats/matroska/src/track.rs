//! TrackEntry only describes a track. A caller can still show the
//! metadata and private-byte range for an unrecognized or encoded track.
use std::ops::Range;

use wire_codec::{ByteCursor, WireSchema};

use crate::{Result, fields::*};

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub number: u64,
    pub uid: u64,
    pub track_type: u64,
    pub codec_id: String,
    /// These ranges are relative to the start of the TrackEntry body.
    pub codec_private: Option<Range<usize>>,
    pub content_encodings: Option<Range<usize>>,
    pub name: Option<String>,
    pub language: Option<String>,
    pub lacing: bool,
    pub default_duration_ns: Option<u64>,
    pub timestamp_scale: f64,
    pub codec_delay_ns: u64,
    pub seek_pre_roll_ns: u64,
    pub video: Option<Video>,
    pub audio: Option<Audio>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Video {
    pub width: u64,
    pub height: u64,
    pub alpha_mode: AlphaMode,
    pub colour: Option<Colour>,
}

/// RFC 9559 §5.1.4.1.28.4, Table 6. Other registry values are inspectable
/// without assigning them the semantics of the current codec mapping.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "matroska.alpha_mode", spec = media_standards::RFC9559, clause = "5.1.4.1.28.4")]
pub enum AlphaMode {
    #[default]
    #[inspect(value = 0)]
    None,
    #[inspect(value = 1)]
    Present,
    #[inspect(range = 2..=18_446_744_073_709_551_615, status = unassigned)]
    Unassigned(OtherAlphaMode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherAlphaMode(u64);

impl From<OtherAlphaMode> for u64 {
    fn from(value: OtherAlphaMode) -> Self {
        value.0
    }
}

impl From<u64> for AlphaMode {
    fn from(value: u64) -> Self {
        match value {
            0 => Self::None,
            1 => Self::Present,
            other => Self::Unassigned(OtherAlphaMode(other)),
        }
    }
}

impl From<AlphaMode> for u64 {
    fn from(value: AlphaMode) -> Self {
        match value {
            AlphaMode::None => 0,
            AlphaMode::Present => 1,
            AlphaMode::Unassigned(other) => other.into(),
        }
    }
}

impl AlphaMode {
    pub fn is_none(self) -> bool {
        self == Self::None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub matrix: u64,
    pub transfer: u64,
    pub primaries: u64,
    pub range: u64,
    pub bits_per_channel: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Audio {
    pub sampling_frequency: f64,
    pub output_sampling_frequency: f64,
    pub channels: u64,
    pub bit_depth: Option<u64>,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1")]
#[wire(name = "matroska_track")]
#[wire_transient(
    track_number,
    semantics = "5.1.4.1.1",
    doc = "Positive number used by blocks to select this track within the Segment."
)]
#[wire_transient(
    track_uid,
    semantics = "5.1.4.1.2",
    doc = "Persistent identifier for this track across remuxing operations."
)]
#[wire_transient(
    track_type,
    semantics = "5.1.4.1.3",
    doc = "Class of media carried by the track, such as video, audio or subtitles."
)]
#[wire_transient(
    codec_id,
    semantics = "5.1.4.1.21",
    doc = "Registered codec identifier that determines how to interpret the track data."
)]
#[wire_transient(
    codec_private,
    semantics = "5.1.4.1.22",
    doc = "Codec-specific initialization bytes for the track."
)]
#[wire_scope(
    content_encodings,
    semantics = "5.1.4.1.31",
    doc = "Ordered transformations applied to track data, such as compression or encryption."
)]
#[wire_transient(name, semantics = "5.1.4.1.18", doc = "Human-readable track name.")]
#[wire_transient(
    language,
    semantics = "5.1.4.1.19",
    doc = "Legacy Matroska language identifier, superseded by LanguageBCP47 when present."
)]
#[wire_transient(
    language_bcp47,
    semantics = "5.1.4.1.20",
    doc = "BCP 47 language tag for the track."
)]
#[wire_transient(
    flag_lacing,
    semantics = "5.1.4.1.12",
    doc = "Whether a block of this track may contain multiple laced frames."
)]
#[wire_transient(
    default_duration,
    semantics = "5.1.4.1.13",
    doc = "Nominal duration of a frame in nanoseconds."
)]
#[wire_transient(
    track_timestamp_scale,
    semantics = "5.1.4.1.15",
    doc = "Multiplier converting Track Ticks to Segment Ticks."
)]
#[wire_transient(
    codec_delay,
    semantics = "5.1.4.1.25",
    doc = "Codec-inherent delay in nanoseconds subtracted from the frame timestamp."
)]
#[wire_transient(
    seek_pre_roll,
    semantics = "5.1.4.1.26",
    doc = "Nanoseconds of data to decode before presenting at a seek target."
)]
#[wire_scope(
    video,
    semantics = "5.1.4.1.28",
    doc = "Image geometry, display and colour properties of a video track."
)]
#[wire_scope(
    audio,
    semantics = "5.1.4.1.29",
    doc = "Sampling and channel properties of an audio track."
)]
struct Fields;

pub(super) fn track(c: &mut impl ByteCursor, max: u8) -> Result<Track> {
    let f = Fields::F;
    let (mut number, mut uid, mut track_type, mut codec_id) = (None, None, None, None);
    let (mut private, mut encodings, mut name, mut language, mut bcp47) =
        (None, None, None, None, None);
    let (mut lacing, mut duration, mut scale, mut delay, mut pre_roll) =
        (None, None, None, None, None);
    let (mut picture, mut sound) = (None, None);
    children(c, max, |id, range, v| match id {
        0xd7 => once(&mut number, id, uint(v, f.track_number, id, |n| n > 0)?),
        0x73c5 => once(&mut uid, id, uint(v, f.track_uid, id, |n| n > 0)?),
        0x83 => once(&mut track_type, id, uint(v, f.track_type, id, |n| n > 0)?),
        0x86 => once(&mut codec_id, id, string(v, f.codec_id, id, true)?),
        0x63a2 => {
            v.advance(f.codec_private, range.len())?;
            once(&mut private, id, range)
        }
        0x6d80 => {
            v.scope(f.content_encodings, |v| crate::wrappers::encodings(v, max))?;
            once(&mut encodings, id, range)
        }
        0x536e => once(&mut name, id, string(v, f.name, id, false)?),
        0x22b59c => once(&mut language, id, string(v, f.language, id, true)?),
        0x22b59d => once(&mut bcp47, id, string(v, f.language_bcp47, id, true)?),
        0x9c => once(
            &mut lacing,
            id,
            default_uint(v, f.flag_lacing, id, 1, |n| n <= 1)? != 0,
        ),
        0x23e383 => once(
            &mut duration,
            id,
            uint(v, f.default_duration, id, |n| n > 0)?,
        ),
        0x23314f => once(
            &mut scale,
            id,
            default_float(v, f.track_timestamp_scale, id, 1.)?,
        ),
        0x56aa => once(&mut delay, id, unsigned(v, f.codec_delay, id)?),
        0x56bb => once(&mut pre_roll, id, unsigned(v, f.seek_pre_roll, id)?),
        0xe0 => once(&mut picture, id, v.scope(f.video, |v| video(v, max))?),
        0xe1 => once(&mut sound, id, v.scope(f.audio, |v| audio(v, max))?),
        _ => extension(v),
    })?;
    Ok(Track {
        number: required(number, 0xd7)?,
        uid: required(uid, 0x73c5)?,
        track_type: required(track_type, 0x83)?,
        codec_id: required(codec_id, 0x86)?,
        codec_private: private,
        content_encodings: encodings,
        name,
        language: bcp47.or(language),
        lacing: lacing.unwrap_or(true),
        default_duration_ns: duration,
        timestamp_scale: scale.unwrap_or(1.),
        codec_delay_ns: delay.unwrap_or(0),
        seek_pre_roll_ns: pre_roll.unwrap_or(0),
        video: picture,
        audio: sound,
    })
}

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1.28")]
#[wire(name = "matroska_video")]
#[wire_transient(
    pixel_width,
    semantics = "5.1.4.1.28.6",
    doc = "Encoded video width in pixels before cropping."
)]
#[wire_transient(
    pixel_height,
    semantics = "5.1.4.1.28.7",
    doc = "Encoded video height in pixels before cropping."
)]
#[wire_transient(
    alpha_mode,
    values = AlphaMode,
    semantics = "5.1.4.1.28.4",
    doc = "Indicates whether supplementary block data can carry an alpha channel."
)]
#[wire_scope(
    colour,
    semantics = "5.1.4.1.28.16",
    doc = "Colour representation and mastering information for the video."
)]
#[wire_transient(
    matrix_coefficients,
    semantics = "5.1.4.1.28.17",
    doc = "Matrix used to derive luma and chroma from the colour components."
)]
#[wire_transient(
    transfer_characteristics,
    semantics = "5.1.4.1.28.26",
    doc = "Transfer function relating colour values to the underlying light intensity."
)]
#[wire_transient(
    primaries,
    semantics = "5.1.4.1.28.27",
    doc = "Chromaticities of the colour primaries and the reference white point."
)]
#[wire_transient(
    range,
    semantics = "5.1.4.1.28.25",
    doc = "Code identifying the range of sample values, including broadcast and full range."
)]
#[wire_transient(
    bits_per_channel,
    semantics = "5.1.4.1.28.18",
    doc = "Number of bits per colour channel, with zero denoting unspecified depth."
)]
struct Picture;

fn video(c: &mut impl ByteCursor, max: u8) -> Result<Video> {
    let f = Picture::F;
    let (mut width, mut height, mut alpha, mut signal) = (None, None, None, None);
    children(c, max, |id, _, v| match id {
        0xb0 => once(&mut width, id, uint(v, f.pixel_width, id, |n| n > 0)?),
        0xba => once(&mut height, id, uint(v, f.pixel_height, id, |n| n > 0)?),
        0x53c0 => once(
            &mut alpha,
            id,
            labeled_uint::<AlphaMode>(v, f.alpha_mode, id)?,
        ),
        0x55b0 => once(&mut signal, id, v.scope(f.colour, |v| colour(v, max))?),
        _ => extension(v),
    })?;
    Ok(Video {
        width: required(width, 0xb0)?,
        height: required(height, 0xba)?,
        alpha_mode: alpha.unwrap_or_default(),
        colour: signal,
    })
}

fn colour(c: &mut impl ByteCursor, max: u8) -> Result<Colour> {
    let f = Picture::F;
    let (mut matrix, mut transfer, mut primaries, mut range, mut bits) =
        (None, None, None, None, None);
    children(c, max, |id, _, v| match id {
        0x55b1 => once(
            &mut matrix,
            id,
            default_uint(v, f.matrix_coefficients, id, 2, |_| true)?,
        ),
        0x55ba => once(
            &mut transfer,
            id,
            default_uint(v, f.transfer_characteristics, id, 2, |_| true)?,
        ),
        0x55bb => once(
            &mut primaries,
            id,
            default_uint(v, f.primaries, id, 2, |_| true)?,
        ),
        0x55b9 => once(&mut range, id, unsigned(v, f.range, id)?),
        0x55b2 => once(&mut bits, id, unsigned(v, f.bits_per_channel, id)?),
        _ => extension(v),
    })?;
    Ok(Colour {
        matrix: matrix.unwrap_or(2),
        transfer: transfer.unwrap_or(2),
        primaries: primaries.unwrap_or(2),
        range: range.unwrap_or(0),
        bits_per_channel: bits,
    })
}

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1.29")]
#[wire(name = "matroska_audio")]
#[wire_transient(
    sampling_frequency,
    semantics = "5.1.4.1.29.1",
    doc = "Sampling frequency of the encoded audio in hertz."
)]
#[wire_transient(
    output_sampling_frequency,
    semantics = "5.1.4.1.29.2",
    doc = "Output sampling frequency in hertz after any codec-specific reconstruction."
)]
#[wire_transient(
    channels,
    semantics = "5.1.4.1.29.3",
    doc = "Number of channels in the audio track."
)]
#[wire_transient(
    bit_depth,
    semantics = "5.1.4.1.29.4",
    doc = "Number of significant bits per audio sample."
)]
struct Sound;

fn audio(c: &mut impl ByteCursor, max: u8) -> Result<Audio> {
    let f = Sound::F;
    let (mut sample, mut output, mut channels, mut bits) = (None, None, None, None);
    children(c, max, |id, _, v| match id {
        0xb5 => once(
            &mut sample,
            id,
            default_float(v, f.sampling_frequency, id, 8000.)?,
        ),
        0x78b5 => once(
            &mut output,
            id,
            positive_float(v, f.output_sampling_frequency, id)?,
        ),
        0x9f => once(
            &mut channels,
            id,
            default_uint(v, f.channels, id, 1, |n| n > 0)?,
        ),
        0x6264 => once(&mut bits, id, uint(v, f.bit_depth, id, |n| n > 0)?),
        _ => extension(v),
    })?;
    let hz = sample.unwrap_or(8000.);
    Ok(Audio {
        sampling_frequency: hz,
        output_sampling_frequency: output.unwrap_or(hz),
        channels: channels.unwrap_or(1),
        bit_depth: bits,
    })
}
