//! RFC 6386 §9.1 & §9.2 VP8 Uncompressed Data Chunk, Keyframe Start Code, Dimension/Upscale
//! Headers, and Zero-Copy [`Vp8Frame`].

use std::num::NonZeroU16;

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    bool_decoder::Vp8BoolDecoder,
    errors::{Vp8CodecError, Vp8CodecResult},
};

/// 3-byte VP8 keyframe sync start code (`0x9D 0x01 0x2A`, RFC 6386 §9.1).
pub const VP8_KEYFRAME_START_CODE: [u8; 3] = [0x9D, 0x01, 0x2A];

/// Maximum 19-bit unsigned Partition 0 byte length (`2^19 - 1 = 524_287`).
pub const MAX_VP8_PARTITION0_SIZE: u32 = 0x7F_FFFF;

/// Maximum 14-bit unsigned coded frame width or height (`2^14 - 1 = 16_383`).
pub const MAX_VP8_DIMENSION: u16 = 0x3FFF;

/// VP8 frame prediction type (`frame_type` bit 0 in RFC 6386 §9.1: `0` = keyframe, `1` = interframe).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp8FrameType {
    KeyFrame = 0,
    InterFrame = 1,
}

impl Vp8FrameType {
    #[inline]
    pub const fn from_bit(bit: u8) -> Self {
        if (bit & 1) == 0 {
            Self::KeyFrame
        } else {
            Self::InterFrame
        }
    }

    #[inline]
    pub const fn is_keyframe(self) -> bool {
        matches!(self, Self::KeyFrame)
    }
}

/// Normative RFC 6386 §9.1 VP8 reconstruction & loop-filter version (`0..=3`).
///
/// Values `4..=7` are undefined in RFC 6386 §9.1 and rejected by [`Self::try_from_bits`].
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Vp8Version {
    /// `0`: Bicubic subpixel interpolation, normal loop filter.
    #[default]
    BicubicNormalLoop = 0,
    /// `1`: Bilinear subpixel interpolation, simple loop filter.
    BilinearSimpleLoop = 1,
    /// `2`: Bilinear subpixel interpolation, no loop filter.
    BilinearNoLoop = 2,
    /// `3`: No subpixel reconstruction filters, no loop filter.
    NoSubpixelNoLoop = 3,
}

impl Vp8Version {
    pub const fn from_bits_opt(bits: u8) -> Option<Self> {
        match bits {
            0 => Some(Self::BicubicNormalLoop),
            1 => Some(Self::BilinearSimpleLoop),
            2 => Some(Self::BilinearNoLoop),
            3 => Some(Self::NoSubpixelNoLoop),
            _ => None,
        }
    }

    #[inline]
    pub fn try_from_bits(bits: u8) -> Vp8CodecResult<Self> {
        Self::from_bits_opt(bits).ok_or(Vp8CodecError::InvalidVersion(bits))
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for Vp8Version {
    type Error = Vp8CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_bits(value)
    }
}

impl From<Vp8Version> for u8 {
    #[inline]
    fn from(version: Vp8Version) -> Self {
        version.as_u8()
    }
}

/// Validated 19-bit unsigned Partition 0 byte length (`0..=524_287`, RFC 6386 §9.1).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Vp8Partition0Size(u32);

impl Vp8Partition0Size {
    pub fn try_new(size: u32) -> Vp8CodecResult<Self> {
        if size > MAX_VP8_PARTITION0_SIZE {
            return Err(Vp8CodecError::Partition0SizeOutOfRange(size));
        }
        Ok(Self(size))
    }

    #[inline]
    pub const fn get(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

impl TryFrom<u32> for Vp8Partition0Size {
    type Error = Vp8CodecError;

    #[inline]
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Vp8Partition0Size> for u32 {
    #[inline]
    fn from(size: Vp8Partition0Size) -> Self {
        size.0
    }
}

impl From<Vp8Partition0Size> for usize {
    #[inline]
    fn from(size: Vp8Partition0Size) -> Self {
        size.as_usize()
    }
}

/// 2-bit horizontal or vertical display upscaling ratio (`0..=3`, RFC 6386 §9.1).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp8UpscaleFactor {
    /// `0`: `1:1` (no upscaling).
    #[default]
    None = 0,
    /// `1`: `5:4` upscaling.
    FiveFourths = 1,
    /// `2`: `5:3` upscaling.
    FiveThirds = 2,
    /// `3`: `2:1` upscaling.
    Two = 3,
}

impl Vp8UpscaleFactor {
    #[inline]
    pub const fn from_2bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::None,
            1 => Self::FiveFourths,
            2 => Self::FiveThirds,
            _ => Self::Two,
        }
    }

    #[inline]
    pub const fn to_2bits(self) -> u8 {
        self as u8
    }

    /// `(numerator, denominator)` display scaling ratio.
    #[inline]
    pub const fn ratio(self) -> (u32, u32) {
        match self {
            Self::None => (1, 1),
            Self::FiveFourths => (5, 4),
            Self::FiveThirds => (5, 3),
            Self::Two => (2, 1),
        }
    }
}

/// Validated 14-bit non-zero coded pixel dimension (`1..=16_383`, RFC 6386 §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Vp8Dimension(NonZeroU16);

impl Vp8Dimension {
    pub fn try_new(axis: &'static str, raw: u16) -> Vp8CodecResult<Self> {
        if raw == 0 || raw > MAX_VP8_DIMENSION {
            return Err(Vp8CodecError::InvalidDimension { axis, value: raw });
        }
        Ok(Self(NonZeroU16::new(raw).unwrap()))
    }

    #[inline]
    pub const fn get(self) -> u16 {
        self.0.get()
    }

    /// Compute the upscaled display dimension after applying `scale` (`(dim * num) / den`).
    #[inline]
    pub const fn display_dimension(self, scale: Vp8UpscaleFactor) -> u32 {
        let (num, den) = scale.ratio();
        ((self.0.get() as u32) * num) / den
    }
}

impl From<Vp8Dimension> for NonZeroU16 {
    #[inline]
    fn from(dim: Vp8Dimension) -> Self {
        dim.0
    }
}

impl From<Vp8Dimension> for u16 {
    #[inline]
    fn from(dim: Vp8Dimension) -> Self {
        dim.0.get()
    }
}

impl From<Vp8Dimension> for u32 {
    #[inline]
    fn from(dim: Vp8Dimension) -> Self {
        u32::from(dim.0.get())
    }
}

/// RFC 6386 §9.2 Partition 0 `color_space` bit (`L(1)`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp8ColorSpace {
    /// `0`: YUV color space similar to ITU-R BT.601 (`YCbCr`).
    #[default]
    YuvRec601 = 0,
    /// `1`: Reserved for future definition by RFC 6386 §9.2.
    Reserved1 = 1,
}

impl Vp8ColorSpace {
    #[inline]
    pub const fn from_bool(bit: bool) -> Self {
        if bit {
            Self::Reserved1
        } else {
            Self::YuvRec601
        }
    }
}

/// RFC 6386 §9.2 Partition 0 `clamping_type` bit (`L(1)`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp8Clamping {
    /// `0`: Decoder is required to clamp reconstructed pixel values to `[0, 255]`.
    #[default]
    ClampRequired = 0,
    /// `1`: Reconstructed pixels are guaranteed to stay within `[0, 255]` without clamping.
    NoClampingRequired = 1,
}

impl Vp8Clamping {
    #[inline]
    pub const fn from_bool(bit: bool) -> Self {
        if bit {
            Self::NoClampingRequired
        } else {
            Self::ClampRequired
        }
    }
}

/// Parsed RFC 6386 §9.1 & §9.2 keyframe header fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp8KeyFrameHeader {
    pub width: Vp8Dimension,
    pub horizontal_scale: Vp8UpscaleFactor,
    pub height: Vp8Dimension,
    pub vertical_scale: Vp8UpscaleFactor,
    /// Arithmetic-coded `color_space` (`L(1)`) from Partition 0 when Partition 0 is non-empty.
    pub color_space: Option<Vp8ColorSpace>,
    /// Arithmetic-coded `clamping_type` (`L(1)`) from Partition 0 when Partition 0 is non-empty.
    pub clamping: Option<Vp8Clamping>,
}

impl Vp8KeyFrameHeader {
    #[inline]
    pub const fn coded_dimensions(&self) -> (u16, u16) {
        (self.width.get(), self.height.get())
    }

    #[inline]
    pub const fn display_dimensions(&self) -> (u32, u32) {
        (
            self.width.display_dimension(self.horizontal_scale),
            self.height.display_dimension(self.vertical_scale),
        )
    }
}

/// Frame prediction kind (`Key` carries the 7-byte start-code + dimensions header; `Inter` does not).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp8FrameKind {
    Key(Vp8KeyFrameHeader),
    Inter,
}

impl Vp8FrameKind {
    #[inline]
    pub const fn frame_type(&self) -> Vp8FrameType {
        match self {
            Self::Key(_) => Vp8FrameType::KeyFrame,
            Self::Inter => Vp8FrameType::InterFrame,
        }
    }

    #[inline]
    pub const fn uncompressed_header_len(&self) -> usize {
        match self {
            Self::Key(_) => 10,
            Self::Inter => 3,
        }
    }
}

/// Parsed RFC 6386 §9.1 uncompressed VP8 frame header (`3` bytes for interframes, `10` bytes for keyframes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp8FrameHeader {
    pub version: Vp8Version,
    pub show_frame: bool,
    pub first_partition_size: Vp8Partition0Size,
    pub kind: Vp8FrameKind,
}

impl Vp8FrameHeader {
    /// Inspect the RFC 6386 §9.1–§9.2 VP8 frame header in O(1) without allocating.
    ///
    /// Suitable for both complete VP8 frames and the leading RTP fragment of a VP8 frame (`S=1, PID=0`).
    pub fn inspect(raw: &[u8]) -> Vp8CodecResult<Self> {
        if raw.is_empty() {
            return Err(Vp8CodecError::EmptyFrame);
        }
        let mut reader = ByteReader::from_slice(raw);
        Self::decode_header(&mut reader)
    }

    fn decode_header<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Vp8CodecResult<Self> {
        let b0 = reader.read_u8()?;
        let b1 = reader.read_u8()?;
        let b2 = reader.read_u8()?;
        let frame_tag = u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16);

        let frame_type = Vp8FrameType::from_bit((frame_tag & 0x01) as u8);
        let version = Vp8Version::try_from_bits(((frame_tag >> 1) & 0x07) as u8)?;
        let show_frame = ((frame_tag >> 4) & 0x01) != 0;
        let first_partition_size = Vp8Partition0Size::try_new(frame_tag >> 5)?;

        let kind = match frame_type {
            Vp8FrameType::InterFrame => Vp8FrameKind::Inter,
            Vp8FrameType::KeyFrame => {
                let sync = reader.read_array::<3>()?;
                if sync != VP8_KEYFRAME_START_CODE {
                    return Err(Vp8CodecError::InvalidStartCode(sync[0], sync[1], sync[2]));
                }
                let raw_w = reader.read_u16_le()?;
                let raw_h = reader.read_u16_le()?;
                let width = Vp8Dimension::try_new("width", raw_w & MAX_VP8_DIMENSION)?;
                let horizontal_scale = Vp8UpscaleFactor::from_2bits((raw_w >> 14) as u8);
                let height = Vp8Dimension::try_new("height", raw_h & MAX_VP8_DIMENSION)?;
                let vertical_scale = Vp8UpscaleFactor::from_2bits((raw_h >> 14) as u8);

                let (color_space, clamping) =
                    if first_partition_size.get() > 0 && reader.has_remaining() {
                        let peek_len = reader.remaining().min(2);
                        let mut scratch = [0u8; 2];
                        let mut sub = reader.clone();
                        for slot in &mut scratch[..peek_len] {
                            *slot = sub.read_u8()?;
                        }
                        if let Some(mut bd) = Vp8BoolDecoder::new(&scratch[..peek_len]) {
                            let cs = Vp8ColorSpace::from_bool(bd.read_bool(128));
                            let cl = Vp8Clamping::from_bool(bd.read_bool(128));
                            (Some(cs), Some(cl))
                        } else {
                            (None, None)
                        }
                    } else {
                        (None, None)
                    };

                Vp8FrameKind::Key(Vp8KeyFrameHeader {
                    width,
                    horizontal_scale,
                    height,
                    vertical_scale,
                    color_space,
                    clamping,
                })
            }
        };

        Ok(Self {
            version,
            show_frame,
            first_partition_size,
            kind,
        })
    }

    #[inline]
    pub const fn is_keyframe(&self) -> bool {
        self.kind.frame_type().is_keyframe()
    }

    #[inline]
    pub const fn keyframe(&self) -> Option<&Vp8KeyFrameHeader> {
        match &self.kind {
            Vp8FrameKind::Key(k) => Some(k),
            Vp8FrameKind::Inter => None,
        }
    }

    #[inline]
    pub const fn uncompressed_header_len(&self) -> usize {
        self.kind.uncompressed_header_len()
    }

    /// Encode the 3-byte (inter) or 10-byte (keyframe) uncompressed header chunk.
    pub fn encode_uncompressed_header(&self, writer: &mut ByteWriter<'_>) {
        let frame_tag: u32 = (self.kind.frame_type() as u32)
            | ((self.version.as_u8() as u32) << 1)
            | (u32::from(self.show_frame) << 4)
            | (self.first_partition_size.get() << 5);
        writer.write_u8((frame_tag & 0xFF) as u8);
        writer.write_u8(((frame_tag >> 8) & 0xFF) as u8);
        writer.write_u8(((frame_tag >> 16) & 0xFF) as u8);

        if let Vp8FrameKind::Key(kf) = &self.kind {
            writer.write_slice(&VP8_KEYFRAME_START_CODE);
            let w_field = kf.width.get() | (u16::from(kf.horizontal_scale.to_2bits()) << 14);
            let h_field = kf.height.get() | (u16::from(kf.vertical_scale.to_2bits()) << 14);
            writer.write_u16_le(w_field);
            writer.write_u16_le(h_field);
        }
    }
}

/// Zero-copy parsed RFC 6386 VP8 compressed frame (`header` + compressed partition payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vp8Frame {
    pub header: Vp8FrameHeader,
    /// Compressed data bytes following the 3-byte (inter) or 10-byte (keyframe) uncompressed header.
    pub compressed_data: Bytes,
}

impl Vp8Frame {
    pub fn new(header: Vp8FrameHeader, compressed_data: Bytes) -> Vp8CodecResult<Self> {
        let frame = Self {
            header,
            compressed_data,
        };
        frame.validate_partition_bounds()?;
        Ok(frame)
    }

    pub fn validate_partition_bounds(&self) -> Vp8CodecResult<()> {
        let declared = self.header.first_partition_size.as_usize();
        if self.compressed_data.len() < declared {
            return Err(Vp8CodecError::TruncatedPartition0 {
                header_len: self.header.uncompressed_header_len(),
                declared,
                actual: self.compressed_data.len(),
            });
        }
        Ok(())
    }

    /// Zero-copy slice of Partition 0 (macroblock prediction/mode boolean entropy stream).
    pub fn partition0(&self) -> Vp8CodecResult<Bytes> {
        self.validate_partition_bounds()?;
        Ok(self
            .compressed_data
            .slice(..self.header.first_partition_size.as_usize()))
    }

    /// Zero-copy slice of remaining DCT token partitions (`1..N`).
    pub fn residual_partitions(&self) -> Vp8CodecResult<Bytes> {
        self.validate_partition_bounds()?;
        Ok(self
            .compressed_data
            .slice(self.header.first_partition_size.as_usize()..))
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.header.uncompressed_header_len() + self.compressed_data.len()
    }
}

impl WireDecode for Vp8Frame {
    type Error = Vp8CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        if !reader.has_remaining() {
            return Err(Vp8CodecError::EmptyFrame);
        }
        let header = Vp8FrameHeader::decode_header(reader)?;
        let compressed_data = reader.read_remaining_bytes();
        Self::new(header, compressed_data)
    }
}

impl WireEncode for Vp8Frame {
    type Error = Vp8CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate_partition_bounds()?;
        self.header.encode_uncompressed_header(writer);
        writer.write_slice(&self.compressed_data);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
