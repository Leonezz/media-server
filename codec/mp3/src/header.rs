use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::Mp3Error;

/// The two version ID bits immediately following the 11-bit synchronization word.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum MpegVersion {
    #[inspect(label = "MPEG-1")]
    Mpeg1 = 3,
    #[inspect(label = "MPEG-2")]
    Mpeg2 = 2,
    #[inspect(label = "MPEG-2.5")]
    Mpeg25 = 0,
}

impl MpegVersion {
    const fn rates(self) -> [u32; 3] {
        match self {
            Self::Mpeg1 => [44_100, 48_000, 32_000],
            Self::Mpeg2 => [22_050, 24_000, 16_000],
            Self::Mpeg25 => [11_025, 12_000, 8_000],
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
        match self.version {
            MpegVersion::Mpeg1 => 1152,
            MpegVersion::Mpeg2 | MpegVersion::Mpeg25 => 576,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum ChannelMode {
    Stereo = 0,
    JointStereo = 1,
    DualChannel = 2,
    Mono = 3,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum Emphasis {
    None = 0,
    #[inspect(label = "50/15 µs")]
    FiftyFifteen = 1,
    #[inspect(label = "CCITT J.17")]
    CcittJ17 = 3,
}

/// ISO/IEC 11172-3 and 13818-3 Layer III header. The protection bit is set
/// when the optional 16-bit CRC immediately after this header is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mp3_header")]
#[wire_scope(header)]
#[wire_transient(syncword, hex)]
#[wire_transient(layer)]
#[wire_computed(bitrate, unit = "bit/s")]
#[wire_computed(sample_rate, unit = "Hz")]
#[wire_computed(samples_per_frame, unit = "samples")]
#[wire_computed(frame_length, unit = "bytes")]
pub struct Mp3Header {
    pub version: MpegVersion,
    pub protection_absent: bool,
    bitrate_index: u8,
    sampling_frequency_index: u8,
    pub padding: bool,
    pub private_bit: bool,
    pub channel_mode: ChannelMode,
    /// Raw mode extension bits. Only meaningful in joint stereo mode.
    ms_stereo: bool,
    intensity_stereo: bool,
    pub copyright: bool,
    pub original: bool,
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
