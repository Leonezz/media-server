use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::Mp3Error;

/// The two version ID bits immediately following the 11-bit synchronization word.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "mp3.mpeg_version")]
pub enum MpegVersion {
    /// MPEG-1 Audio (syncword bit 11 = 1, ID = 1; 44.1/48/32 kHz, 1152 samples/frame).
    #[inspect(
        label = "MPEG-1",
        spec = media_standards::ISO_11172_3_1993,
        clause = "2.4.2.3"
    )]
    Mpeg1 = 3,
    /// MPEG-2 Audio LSF extension (syncword bit 11 = 1, ID = 0; 22.05/24/16 kHz, 576 samples/frame).
    #[inspect(
        label = "MPEG-2",
        spec = media_standards::ISO_13818_3_1998,
        clause = "2.4.2.3"
    )]
    Mpeg2 = 2,
    /// Non-standard Fraunhofer MPEG-2.5 low-rate extension (syncword bit 11 = 0, ID = 0; 11.025/12/8 kHz, 576 samples/frame).
    #[inspect(label = "MPEG-2.5", status = private)]
    Mpeg25 = 0,
}

impl MpegVersion {
    pub const fn rates(self) -> [u32; 3] {
        match self {
            Self::Mpeg1 => [44_100, 48_000, 32_000],
            Self::Mpeg2 => [22_050, 24_000, 16_000],
            Self::Mpeg25 => [11_025, 12_000, 8_000],
        }
    }

    /// Per-channel samples in a Layer III access unit.
    pub const fn samples_per_frame(self) -> u32 {
        match self {
            Self::Mpeg1 => 1152,
            Self::Mpeg2 | Self::Mpeg25 => 576,
        }
    }
}

/// Stable Layer III decoder identity. Padding, bitrate, CRC and joint-stereo tools
/// belong to individual frames and may change without changing this value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mp3Config {
    version: MpegVersion,
    sample_rate: u32,
    channels: u8,
}

impl Mp3Config {
    pub fn try_new(version: MpegVersion, sample_rate: u32, channels: u8) -> Result<Self, Mp3Error> {
        if !version.rates().contains(&sample_rate) {
            return Err(Mp3Error::InvalidSampleRate {
                version,
                sample_rate,
            });
        }
        if !matches!(channels, 1 | 2) {
            return Err(Mp3Error::InvalidChannels(channels));
        }
        Ok(Self {
            version,
            sample_rate,
            channels,
        })
    }

    pub const fn version(self) -> MpegVersion {
        self.version
    }
    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }
    pub const fn channels(self) -> u8 {
        self.channels
    }

    pub const fn samples_per_frame(self) -> u32 {
        self.version.samples_per_frame()
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "mp3.channel_mode",
    spec = media_standards::ISO_11172_3_1993,
    clause = "2.4.2.3"
)]
pub enum ChannelMode {
    /// Two independent stereo channels.
    Stereo = 0,
    /// Stereo pair using intensity stereo, mid/side stereo, or both.
    JointStereo = 1,
    /// Two independent single-channel audio programmes.
    DualChannel = 2,
    /// Single mono channel.
    Mono = 3,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "mp3.emphasis",
    spec = media_standards::ISO_11172_3_1993,
    clause = "2.4.2.3"
)]
pub enum Emphasis {
    /// No pre-emphasis applied.
    None = 0,
    /// 50/15 microseconds pre-emphasis.
    #[inspect(label = "50/15 µs")]
    FiftyFifteen = 1,
    /// CCITT J.17 pre-emphasis.
    #[inspect(label = "CCITT J.17")]
    CcittJ17 = 3,
}

wire_codec::value_table! {
    Layer, "mp3.layer", media_standards::ISO_11172_3_1993, "2.4.2.3",
    [
        (Exact(0), Reserved, "Reserved", "Reserved layer code."),
        (Exact(1), Assigned, "Layer III", "Layer III perceptual audio coding."),
        (Exact(2), Assigned, "Layer II", "Layer II perceptual audio coding."),
        (Exact(3), Assigned, "Layer I", "Layer I perceptual audio coding."),
    ]
}

/// Four-byte MPEG Audio Layer III frame header (ISO/IEC 11172-3 MPEG-1, ISO/IEC 13818-3 MPEG-2 LSF, and non-standard MPEG-2.5).
///
/// The protection bit is set when the optional 16-bit CRC immediately after this header is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "mp3_header",
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.3",
    semantics = "2.4.2.3",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.3", role = semantics)
)]
#[wire_scope(
    header,
    doc = "The 32-bit Layer III header starting with the synchronization prefix."
)]
#[wire_transient(
    syncword,
    domain = Fixed,
    hex,
    doc = "11-bit frame synchronization prefix (ISO/IEC 11172-3 and 13818-3 define a 12-bit 0xfff syncword; bit 11 is split into version to recognize the non-standard MPEG-2.5 extension).",
    constraint = "2.4.2.3",
    note = "Must be 0x7ff; bit 11 is 1 for ISO MPEG-1/MPEG-2 and 0 for MPEG-2.5."
)]
#[wire_transient(
    layer,
    values = Layer,
    doc = "Two-bit MPEG audio layer code (3 = Layer I, 2 = Layer II, 1 = Layer III, 0 = reserved).",
    constraint = "2.4.2.3",
    note = "1 selects Layer III, 2 selects Layer II, 3 selects Layer I and 0 is reserved."
)]
#[wire_computed(
    bitrate,
    domain = Numeric,
    unit = "bit/s",
    doc = "Nominal frame bitrate in bit/s looked up from version and bitrate_index (1..=14; MPEG-1 32..=320 kbit/s, MPEG-2 LSF and MPEG-2.5 8..=160 kbit/s).",
    semantics = "2.4.2.3",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.3", role = semantics)
)]
#[wire_computed(
    sample_rate,
    domain = Numeric,
    unit = "Hz",
    doc = "Sampling frequency in Hz looked up from version and sampling_frequency_index (MPEG-1 44100/48000/32000, MPEG-2 LSF 22050/24000/16000, non-standard MPEG-2.5 11025/12000/8000).",
    semantics = "2.4.2.3",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.3", role = semantics)
)]
#[wire_computed(
    samples_per_frame,
    domain = Numeric,
    unit = "samples",
    doc = "PCM samples per channel in one frame derived from version: 1152 (two 576-sample granules) for MPEG-1, 576 (one granule) for MPEG-2 LSF and MPEG-2.5.",
    semantics = "2.4.2.7",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.3.2", role = semantics)
)]
#[wire_computed(
    frame_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Total physical frame size in bytes computed as floor((samples_per_frame / 8) * bitrate / sample_rate) + padding, including header, optional CRC, side information, main data, and ancillary bytes.",
    semantics = "2.4.2.3",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.3", role = semantics)
)]
pub struct Mp3Header {
    /// Two-bit MPEG audio version selector combining ISO syncword bit 11 and the 1-bit ID field.
    #[wire(
        values = MpegVersion,
        note = "3 = MPEG-1 (ISO/IEC 11172-3), 2 = MPEG-2 LSF (ISO/IEC 13818-3), 0 = non-standard MPEG-2.5, 1 = reserved."
    )]
    pub version: MpegVersion,
    /// Error protection bit (protection_bit): 1 when no CRC follows the header, 0 when a 16-bit CRC immediately follows.
    #[wire(
        domain = Flag,
        semantics = "2.4.2.4",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.4", role = semantics)
    )]
    pub protection_absent: bool,
    /// Four-bit bitrate table index (1..=14 maps to 32..=320 kbit/s in MPEG-1 and 8..=160 kbit/s in MPEG-2 LSF and MPEG-2.5).
    #[wire(
        domain = Contextual,
        constraint = "2.4.2.3",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.3", role = semantics),
        note = "Indices 1 through 14 select the bitrate for the version and layer. Index 0 signals free format and 15 is invalid."
    )]
    bitrate_index: u8,
    /// Two-bit sampling frequency index (0..=2 maps to 44.1/48/32 kHz in MPEG-1, 22.05/24/16 kHz in MPEG-2 LSF, and 11.025/12/8 kHz in MPEG-2.5).
    #[wire(
        domain = Contextual,
        constraint = "2.4.2.3",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.3", role = semantics),
        note = "Valid values are 0..=2; value 3 is reserved."
    )]
    sampling_frequency_index: u8,
    /// Padding slot flag (padding_bit): when set, one extra byte is appended to the physical frame to maintain the nominal bitrate.
    #[wire(domain = Flag)]
    pub padding: bool,
    /// Private bit whose meaning is defined by the application.
    #[wire(domain = Contextual)]
    pub private_bit: bool,
    /// Two-bit audio channel mode (0 = stereo, 1 = joint stereo, 2 = dual channel, 3 = mono).
    #[wire(values = ChannelMode)]
    pub channel_mode: ChannelMode,
    /// Upper bit of Layer III mode_extension enabling mid/side stereo coding when channel_mode is JointStereo.
    #[wire(domain = Flag, semantics = "2.4.3.4.9")]
    ms_stereo: bool,
    /// Lower bit of Layer III mode_extension enabling intensity stereo coding when channel_mode is JointStereo.
    #[wire(
        domain = Flag,
        semantics = "2.4.3.4.9",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.3.2", role = semantics)
    )]
    intensity_stereo: bool,
    /// Set when the audio stream is copyright protected.
    #[wire(domain = Flag)]
    pub copyright: bool,
    /// Original/home flag (1 = original media, 0 = copy).
    #[wire(domain = Flag)]
    pub original: bool,
    /// Two-bit pre-emphasis indicator (0 = none, 1 = 50/15 us, 3 = CCITT J.17; 2 is reserved).
    #[wire(
        values = Emphasis,
        constraint = "2.4.2.3",
        note = "Value 2 is reserved."
    )]
    pub emphasis: Emphasis,
}

impl Mp3Header {
    pub const fn config(&self) -> Mp3Config {
        Mp3Config {
            version: self.version,
            sample_rate: self.version.rates()[self.sampling_frequency_index as usize],
            channels: if matches!(self.channel_mode, ChannelMode::Mono) {
                1
            } else {
                2
            },
        }
    }

    pub const fn bitrate_bps(&self) -> u32 {
        // The checked index is in 1..=14. Zero denotes unsupported free format.
        let kbps = match self.version {
            MpegVersion::Mpeg1 => [
                32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
            ],
            MpegVersion::Mpeg2 | MpegVersion::Mpeg25 => {
                [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
            }
        };
        kbps[self.bitrate_index as usize - 1] * 1000
    }

    /// Includes the four-byte header, optional CRC, side information and padding.
    pub const fn frame_len(&self) -> usize {
        let cfg = self.config();
        ((cfg.samples_per_frame() / 8) * self.bitrate_bps() / cfg.sample_rate()) as usize
            + self.padding as usize
    }

    pub const fn side_info_len(&self) -> usize {
        match (self.version, self.channel_mode) {
            (MpegVersion::Mpeg1, ChannelMode::Mono) => 17,
            (MpegVersion::Mpeg1, _) => 32,
            (_, ChannelMode::Mono) => 9,
            _ => 17,
        }
    }

    pub fn mid_side_stereo(&self) -> bool {
        self.channel_mode == ChannelMode::JointStereo && self.ms_stereo
    }

    pub fn intensity_stereo(&self) -> bool {
        self.channel_mode == ChannelMode::JointStereo && self.intensity_stereo
    }
}

impl WireInspect for Mp3Header {
    type Error = Mp3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Mp3Error> {
        if c.remaining() < Self::LEN {
            return c.msb_bits(Self::F.header, c.remaining(), Self::decode_bits);
        }
        c.msb_fields::<4, _, _, Mp3Error, _>(Self::F.header, Self::decode_bits)
    }
}

impl Mp3Header {
    pub const LEN: usize = 4;

    fn decode_bits<B: BitCursor>(b: &mut B) -> Result<Self, Mp3Error> {
        let f = &Self::F;
        b.try_map_bits(f.syncword, 11, |v| match v {
            0x7ff => Ok(()),
            _ => Err(Mp3Error::InvalidSync(v as u16)),
        })?;
        let version = b.try_map_bits(f.version, 2, |v| match v {
            3 => Ok(MpegVersion::Mpeg1),
            2 => Ok(MpegVersion::Mpeg2),
            0 => Ok(MpegVersion::Mpeg25),
            _ => Err(Mp3Error::ReservedVersion),
        })?;
        b.try_map_bits(f.layer, 2, |v| match v {
            1 => Ok(()),
            0 => Err(Mp3Error::ReservedLayer),
            _ => Err(Mp3Error::UnsupportedLayer(4 - v as u8)),
        })?;
        let protection_absent = b.bit(f.protection_absent)?;
        let bitrate_index = b.try_map_bits(f.bitrate_index, 4, |v| match v {
            0 => Err(Mp3Error::UnsupportedFreeFormat),
            15 => Err(Mp3Error::InvalidBitrate),
            _ => Ok(v as u8),
        })?;
        let sampling_frequency_index = b.try_map_bits(f.sampling_frequency_index, 2, |v| {
            if v == 3 {
                Err(Mp3Error::InvalidFrequency)
            } else {
                Ok(v as u8)
            }
        })?;
        let padding = b.bit(f.padding)?;
        let private_bit = b.bit(f.private_bit)?;
        let channel_mode = b.try_map_bits(f.channel_mode, 2, |v| {
            Ok::<_, Mp3Error>(match v {
                0 => ChannelMode::Stereo,
                1 => ChannelMode::JointStereo,
                2 => ChannelMode::DualChannel,
                _ => ChannelMode::Mono,
            })
        })?;
        let ms_stereo = b.bit(f.ms_stereo)?;
        let intensity_stereo = b.bit(f.intensity_stereo)?;
        let copyright = b.bit(f.copyright)?;
        let original = b.bit(f.original)?;
        let emphasis = b.try_map_bits(f.emphasis, 2, |v| match v {
            0 => Ok(Emphasis::None),
            1 => Ok(Emphasis::FiftyFifteen),
            3 => Ok(Emphasis::CcittJ17),
            _ => Err(Mp3Error::ReservedEmphasis),
        })?;
        let header = Self {
            version,
            protection_absent,
            bitrate_index,
            sampling_frequency_index,
            padding,
            private_bit,
            channel_mode,
            ms_stereo,
            intensity_stereo,
            copyright,
            original,
            emphasis,
        };
        let cfg = header.config();
        b.computed(f.bitrate, || {
            (SyntaxValue::UInt(header.bitrate_bps().into()), None)
        });
        b.computed(f.sample_rate, || {
            (SyntaxValue::UInt(cfg.sample_rate().into()), None)
        });
        b.computed(f.samples_per_frame, || {
            (SyntaxValue::UInt(cfg.samples_per_frame().into()), None)
        });
        b.computed(f.frame_length, || {
            (SyntaxValue::UInt(header.frame_len() as u64), None)
        });
        Ok(header)
    }
}

impl WireDecode for Mp3Header {
    type Error = Mp3Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Mp3Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Mp3Header {
    type Error = Mp3Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Mp3Error> {
        writer.write_slice(&[
            0xff,
            0xe2 | ((self.version as u8) << 3) | self.protection_absent as u8,
            self.bitrate_index << 4
                | self.sampling_frequency_index << 2
                | (self.padding as u8) << 1
                | self.private_bit as u8,
            (self.channel_mode as u8) << 6
                | (self.ms_stereo as u8) << 5
                | (self.intensity_stereo as u8) << 4
                | (self.copyright as u8) << 3
                | (self.original as u8) << 2
                | self.emphasis as u8,
        ]);
        Ok(())
    }
}
