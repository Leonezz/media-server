//! RFC 6386 §9.1 & §9.2 VP8 Uncompressed Data Chunk, Keyframe Start Code, Dimension/Upscale
//! Headers, and Zero-Copy [`Vp8Frame`].

use std::{borrow::Cow, num::NonZeroU16};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{
    bool_decoder::Vp8BoolDecoder,
    errors::{Vp8CodecError, Vp8CodecResult},
};

/// 3-byte VP8 keyframe sync start code (`0x9D 0x01 0x2A`, RFC 6386 §9.1).
pub const VP8_KEYFRAME_START_CODE: [u8; 3] = [0x9D, 0x01, 0x2A];

/// Maximum 19-bit unsigned Partition 0 byte length (`2^19 - 1 = 524_287`).
pub const MAX_VP8_PARTITION0_SIZE: u32 = (1 << 19) - 1;

/// Maximum 14-bit unsigned coded frame width or height (`2^14 - 1 = 16_383`).
pub const MAX_VP8_DIMENSION: u16 = 0x3FFF;

/// VP8 frame prediction type (`frame_type` bit 0 in RFC 6386: `0` = keyframe, `1` = interframe).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vp8.frame_type", spec = media_standards::RFC6386, clause = "9.1")]
pub enum Vp8FrameType {
    /// Intra-coded keyframe carrying sync code, coded dimensions, and color metadata.
    #[inspect(label = "KeyFrame (0)")]
    KeyFrame = 0,
    /// Inter-predicted frame referencing prior decoded buffers.
    #[inspect(label = "InterFrame (1)")]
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

/// Normative RFC 6386 reconstruction and loop-filter version (`0..=3`).
///
/// Values `4..=7` are undefined in RFC 6386 and rejected by [`Self::try_from_bits`].
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, InspectLabel)]
#[inspect(table = "vp8.version", spec = media_standards::RFC6386, clause = "9.1")]
pub enum Vp8Version {
    /// Bicubic subpixel interpolation, normal loop filter.
    #[default]
    #[inspect(label = "v0 (Bicubic, Normal Loop)")]
    BicubicNormalLoop = 0,
    /// Bilinear subpixel interpolation, simple loop filter.
    #[inspect(label = "v1 (Bilinear, Simple Loop)")]
    BilinearSimpleLoop = 1,
    /// Bilinear subpixel interpolation, no loop filter.
    #[inspect(label = "v2 (Bilinear, No Loop)")]
    BilinearNoLoop = 2,
    /// No subpixel reconstruction filters, no loop filter.
    #[inspect(label = "v3 (No Subpixel, No Loop)")]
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

impl InspectLabel for Vp8Partition0Size {}

/// 2-bit horizontal or vertical display upscaling ratio (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vp8.upscale_factor", spec = media_standards::RFC6386, clause = "9.1")]
pub enum Vp8UpscaleFactor {
    /// `1:1` (no display upscaling).
    #[default]
    #[inspect(label = "1:1")]
    None = 0,
    /// `5:4` display upscaling.
    #[inspect(label = "5:4")]
    FiveFourths = 1,
    /// `5:3` display upscaling.
    #[inspect(label = "5:3")]
    FiveThirds = 2,
    /// `2:1` display upscaling.
    #[inspect(label = "2:1")]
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

impl InspectLabel for Vp8Dimension {}

/// Partition 0 `color_space` bit (`L(1)`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vp8.color_space", spec = media_standards::RFC6386, clause = "9.2")]
pub enum Vp8ColorSpace {
    /// YUV color space compatible with ITU-R BT.601 (YCbCr).
    #[default]
    YuvRec601 = 0,
    /// Reserved for future definition.
    #[inspect(status = reserved)]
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

/// Partition 0 `clamping_type` bit (`L(1)`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vp8.clamping_type", spec = media_standards::RFC6386, clause = "9.2")]
pub enum Vp8Clamping {
    /// Decoder must clamp reconstructed pixel values to 0..=255.
    #[default]
    ClampRequired = 0,
    /// Encoder guarantees reconstructed pixels stay within 0..=255 without clamping.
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

/// VP8 keyframe header fields (7-byte uncompressed start code and dimensions, plus Partition 0 color flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "keyframe_header", spec = media_standards::RFC6386, syntax = "9.1", syntax = "9.2")]
#[wire_scope(
    horizontal_size_code,
    syntax = "9.1",
    doc = "16-bit little-endian field packing 14-bit coded width and 2-bit horizontal upscale code."
)]
#[wire_scope(
    vertical_size_code,
    syntax = "9.1",
    doc = "16-bit little-endian field packing 14-bit coded height and 2-bit vertical upscale code."
)]
#[wire_transient(
    start_code,
    domain = Fixed,
    syntax = "9.1",
    constraint = "9.1",
    doc = "RFC 6386 3-byte keyframe sync code 0x9D 0x01 0x2A",
    note = "Must equal 0x9D 0x01 0x2A."
)]
#[wire_computed(
    display_dimensions,
    domain = Text,
    semantics = "9.1",
    doc = "Upscaled display dimensions in pixels, formatted as width x height."
)]
pub struct Vp8KeyFrameHeader {
    /// Coded frame width in luma samples (14-bit non-zero unsigned integer).
    #[wire(
        domain = Numeric,
        syntax = "9.1",
        unit = "px",
        constraint = "9.1",
        note = "Must be in 1..=16383 px."
    )]
    pub width: Vp8Dimension,
    /// 2-bit horizontal display upscaling ratio code.
    #[wire(syntax = "9.1", values = Vp8UpscaleFactor)]
    pub horizontal_scale: Vp8UpscaleFactor,
    /// Coded frame height in luma samples (14-bit non-zero unsigned integer).
    #[wire(
        domain = Numeric,
        syntax = "9.1",
        unit = "px",
        constraint = "9.1",
        note = "Must be in 1..=16383 px."
    )]
    pub height: Vp8Dimension,
    /// 2-bit vertical display upscaling ratio code.
    #[wire(syntax = "9.1", values = Vp8UpscaleFactor)]
    pub vertical_scale: Vp8UpscaleFactor,
    /// Arithmetic-coded color_space flag from Partition 0 when Partition 0 is non-empty.
    #[wire(
        syntax = "9.2",
        semantics = "9.2",
        values = Vp8ColorSpace,
        constraint = "9.2",
        note = "Only 0 (YCbCr BT.601) is defined; 1 is reserved."
    )]
    pub color_space: Option<Vp8ColorSpace>,
    /// Arithmetic-coded clamping_type flag from Partition 0 when Partition 0 is non-empty.
    #[wire(syntax = "9.2", semantics = "9.2", values = Vp8Clamping)]
    pub clamping: Option<Vp8Clamping>,
}

impl Vp8KeyFrameHeader {
    pub(crate) fn read_color<B: AsRef<[u8]>>(&mut self, bd: &mut Vp8BoolDecoder<B>) {
        self.color_space = Some(Vp8ColorSpace::from_bool(bd.bit(Self::F.color_space)));
        self.clamping = Some(Vp8Clamping::from_bool(bd.bit(Self::F.clamping)));
    }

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

/// Uncompressed VP8 frame header (`3` bytes for interframes, `10` bytes for keyframes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vp8_frame_header", spec = media_standards::RFC6386, syntax = "9.1", semantics = "9.1")]
#[wire_scope(
    frame_tag,
    syntax = "9.1",
    doc = "3-byte LSB-first uncompressed frame tag carrying frame_type, version, show_frame, and first_partition_size."
)]
#[wire_scope(
    keyframe_header,
    syntax = "9.1",
    doc = "7-byte keyframe extension carrying the start code and coded dimensions when frame_type is 0."
)]
#[wire_transient(frame_type, syntax = "9.1", values = Vp8FrameType, doc = "1-bit frame prediction type (0 = keyframe, 1 = interframe).")]
pub struct Vp8FrameHeader {
    /// 3-bit reconstruction and loop-filter profile version (0..=3).
    #[wire(values = Vp8Version, constraint = "9.1", note = "Only versions 0..=3 are defined; 4..=7 are invalid.")]
    pub version: Vp8Version,
    /// 1-bit display flag: 1 displays the decoded frame, 0 keeps it hidden as a reference update.
    #[wire(domain = Flag)]
    pub show_frame: bool,
    /// 19-bit byte length of Partition 0 (control and prediction header boolean stream).
    #[wire(
        domain = Numeric,
        unit = "bytes",
        constraint = "9.1",
        note = "19-bit unsigned byte count (0..=524287)."
    )]
    pub first_partition_size: Vp8Partition0Size,
    #[wire(skip)]
    pub kind: Vp8FrameKind,
}

impl Vp8FrameHeader {
    /// Inspect the RFC 6386 §9.1–§9.2 VP8 frame header in O(1) without allocating.
    ///
    /// Suitable for both complete VP8 frames and the leading RTP fragment of a VP8 frame (`S=1, PID=0`).
    pub fn inspect(raw: &[u8]) -> Vp8CodecResult<Self> {
        let mut reader = ByteReader::from_slice(raw);
        Self::decode_wire(&mut reader)
    }

    pub(crate) fn control_partition(
        &self,
        c: &mut impl ByteCursor,
    ) -> wire_codec::WireCodecResult<Vp8BoolDecoder<Bytes>> {
        let (data, trace) = c.take_partition(
            Vp8Frame::F.control_partition,
            None,
            self.first_partition_size.as_usize(),
        )?;
        Ok(Vp8BoolDecoder::from_partition(data, trace))
    }

    pub(crate) fn decode_uncompressed<C: ByteCursor>(c: &mut C) -> Vp8CodecResult<Self> {
        if !c.has_remaining() {
            return Err(Vp8CodecError::EmptyFrame);
        }

        let f = &Self::F;
        let kf_fields = &Vp8KeyFrameHeader::F;

        let (frame_type, version, show_frame, first_partition_size) = c
            .lsb_fields::<3, _, _, Vp8CodecError, _>(f.frame_tag, |b| {
                let frame_type = b.try_map_bit(f.frame_type, |bit| {
                    Ok::<_, Vp8CodecError>(Vp8FrameType::from_bit(u8::from(bit)))
                })?;
                let version =
                    b.try_map_bits(f.version, 3, |v| Vp8Version::try_from_bits(v as u8))?;
                let show_frame = b.bit(f.show_frame)?;
                let first_partition_size = b.try_map_bits(f.first_partition_size, 19, |v| {
                    Vp8Partition0Size::try_new(v as u32)
                })?;
                Ok((frame_type, version, show_frame, first_partition_size))
            })?;

        let kind = match frame_type {
            Vp8FrameType::InterFrame => Vp8FrameKind::Inter,
            Vp8FrameType::KeyFrame => c.scope(f.keyframe_header, |kc| {
                kc.try_map_array::<3, _, Vp8CodecError, _>(kf_fields.start_code, |sync| {
                    if sync != VP8_KEYFRAME_START_CODE {
                        Err(Vp8CodecError::InvalidStartCode(sync[0], sync[1], sync[2]))
                    } else {
                        Ok(sync)
                    }
                })?;

                let (width, horizontal_scale) = kc.lsb_fields::<2, _, _, Vp8CodecError, _>(
                    kf_fields.horizontal_size_code,
                    |b| {
                        let w = b.try_map_bits(kf_fields.width, 14, |v| {
                            Vp8Dimension::try_new("width", v as u16)
                        })?;
                        let scale = b.try_map_bits(kf_fields.horizontal_scale, 2, |v| {
                            Ok::<_, Vp8CodecError>(Vp8UpscaleFactor::from_2bits(v as u8))
                        })?;
                        Ok((w, scale))
                    },
                )?;

                let (height, vertical_scale) = kc.lsb_fields::<2, _, _, Vp8CodecError, _>(
                    kf_fields.vertical_size_code,
                    |b| {
                        let h = b.try_map_bits(kf_fields.height, 14, |v| {
                            Vp8Dimension::try_new("height", v as u16)
                        })?;
                        let scale = b.try_map_bits(kf_fields.vertical_scale, 2, |v| {
                            Ok::<_, Vp8CodecError>(Vp8UpscaleFactor::from_2bits(v as u8))
                        })?;
                        Ok((h, scale))
                    },
                )?;

                let kf = Vp8KeyFrameHeader {
                    width,
                    horizontal_scale,
                    height,
                    vertical_scale,
                    color_space: None,
                    clamping: None,
                };
                kc.computed(kf_fields.display_dimensions, || {
                    let (dw, dh) = kf.display_dimensions();
                    (SyntaxValue::Text(Cow::Owned(format!("{dw}x{dh}"))), None)
                });
                Ok::<_, Vp8CodecError>(Vp8FrameKind::Key(kf))
            })?,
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

/// Zero-copy parsed VP8 compressed frame (uncompressed header followed by arithmetic partitions).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vp8_frame", spec = media_standards::RFC6386, syntax = "9.1", syntax = "9.5", syntax = "19.1")]
#[wire_transient(
    control_partition,
    domain = Structure,
    syntax = "9.1",
    semantics = "9.2",
    doc = "First boolean-coded partition (Partition 0) carrying the compressed frame header and macroblock prediction records."
)]
#[wire_transient(
    token_partitions,
    domain = Structure,
    syntax = "9.5",
    semantics = "13",
    doc = "Remaining DCT coefficient token partitions and optional 24-bit partition size table when multiple partitions are used."
)]
pub struct Vp8Frame {
    #[wire(skip)]
    pub header: Vp8FrameHeader,
    /// Compressed partition bytes following the 3-byte interframe or 10-byte keyframe uncompressed header.
    #[wire(domain = Structure, rename = "compressed_partitions", syntax = "9.1", syntax = "9.5")]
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
                source: None,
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

impl WireInspect for Vp8FrameHeader {
    type Error = Vp8CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let mut header = Self::decode_uncompressed(c)?;
        if let Vp8FrameKind::Key(key) = &mut header.kind {
            // Indexing may only have the first RTP fragment. Do not commit
            // the compressed partition when probing its first two decisions.
            let mut scratch = [0; 2];
            let limit = header.first_partition_size.as_usize().min(scratch.len());
            let n = c.peek_up_to(&mut scratch[..limit]);
            if let Some(mut bd) = Vp8BoolDecoder::new(&scratch[..n]) {
                key.read_color(&mut bd);
            }
        }
        Ok(header)
    }
}

impl WireInspect for Vp8Frame {
    type Error = Vp8CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let mut header = Vp8FrameHeader::decode_uncompressed(c)?;
        let declared = header.first_partition_size.as_usize();
        let actual = c.remaining();
        // A bounded sample must contain partition 0. Attribute a short
        // read to the partition and keep its available prefix in the trace.
        let (compressed_data, ()) = c
            .sub_bytes_with_raw(Self::F.compressed_data, actual.max(declared), |payload| {
                if declared != 0 {
                    let mut control = header.control_partition(payload)?;
                    if let Vp8FrameKind::Key(key) = &mut header.kind {
                        key.read_color(&mut control);
                    }
                    control.finish(payload);
                }
                if payload.has_remaining() {
                    payload.remaining_bytes(Self::F.token_partitions);
                }
                Ok::<_, wire_codec::WireCodecError>(())
            })
            .map_err(|source| Vp8CodecError::TruncatedPartition0 {
                source: Some(source),
                header_len: header.uncompressed_header_len(),
                declared,
                actual,
            })?;
        Ok(Self {
            header,
            compressed_data,
        })
    }
}

impl WireDecode for Vp8Frame {
    type Error = Vp8CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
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
