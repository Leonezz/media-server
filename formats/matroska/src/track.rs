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
    pub alpha_mode: u64,
    pub colour: Option<Colour>,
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
#[wire(name = "matroska_track")]
#[wire_transient(track_number)]
#[wire_transient(track_uid)]
#[wire_transient(track_type)]
#[wire_transient(codec_id)]
#[wire_transient(codec_private)]
#[wire_scope(content_encodings)]
#[wire_transient(name)]
#[wire_transient(language)]
#[wire_transient(language_bcp47)]
#[wire_transient(flag_lacing)]
#[wire_transient(default_duration)]
#[wire_transient(track_timestamp_scale)]
#[wire_transient(codec_delay)]
#[wire_transient(seek_pre_roll)]
#[wire_scope(video)]
#[wire_scope(audio)]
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
#[wire(name = "matroska_video")]
#[wire_transient(pixel_width)]
#[wire_transient(pixel_height)]
#[wire_transient(alpha_mode)]
#[wire_scope(colour)]
#[wire_transient(matrix_coefficients)]
#[wire_transient(transfer_characteristics)]
#[wire_transient(primaries)]
#[wire_transient(range)]
#[wire_transient(bits_per_channel)]
struct Picture;

fn video(c: &mut impl ByteCursor, max: u8) -> Result<Video> {
    let f = Picture::F;
    let (mut width, mut height, mut alpha, mut signal) = (None, None, None, None);
    children(c, max, |id, _, v| match id {
        0xb0 => once(&mut width, id, uint(v, f.pixel_width, id, |n| n > 0)?),
        0xba => once(&mut height, id, uint(v, f.pixel_height, id, |n| n > 0)?),
        0x53c0 => once(&mut alpha, id, unsigned(v, f.alpha_mode, id)?),
        0x55b0 => once(&mut signal, id, v.scope(f.colour, |v| colour(v, max))?),
        _ => extension(v),
    })?;
    Ok(Video {
        width: required(width, 0xb0)?,
        height: required(height, 0xba)?,
        alpha_mode: alpha.unwrap_or(0),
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
#[wire(name = "matroska_audio")]
#[wire_transient(sampling_frequency)]
#[wire_transient(output_sampling_frequency)]
#[wire_transient(channels)]
#[wire_transient(bit_depth)]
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
