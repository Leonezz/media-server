//! RFC 9639 §9.1. A header has its own checksum and a variable-length
//! position. Physical frame boundaries are the responsibility of the caller.
use crate::{
    AudioFormat, BlockCode, ChannelAssignment, DepthCode, FlacError, RateCode, StreamInfo,
};
use bytes::Buf;
use std::ops::Range;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema, crc::crc8_07,
};

const SYNC_CODE: u16 = 0x7ffc;
const PREFIX_BYTES: usize = 4;
const MAX_NUMBER_BYTES: usize = 7;
const MAX_FRAME_NUMBER: u64 = (1 << 31) - 1;
// Both uncommon values can consume two bytes each.
const MAX_BEFORE_CRC: usize = PREFIX_BYTES + MAX_NUMBER_BYTES + 2 + 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CodedNumber {
    /// Fixed blocking uses the zero-based index of this frame.
    Frame(u32),
    /// Variable blocking uses the zero-based sample index of the first sample.
    Sample(u64),
}
impl InspectLabel for CodedNumber {}

/// Supplied by an input that knows the end of the stream. Only the last
/// frame may be shorter than the minimum in STREAMINFO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameBoundary {
    Interior,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec=media_standards::RFC9639, syntax="9.1",doc="Fixed portion of the FLAC frame header.")]
#[wire_transient(sync_code, hex, doc = "15-bit FLAC frame sync code.")]
#[wire_transient(
    blocking_strategy,
    doc = "Zero selects a frame number, one selects a sample number."
)]
#[wire_transient(reserved_zero, doc = "Must be zero.")]
struct Prefix {
    #[wire(values=BlockCode,syntax="9.1.1",doc="Block size table or width of the following literal.")]
    block_size_code: BlockCode,
    #[wire(values=RateCode,syntax="9.1.2",doc="Sample rate table or unit of the following literal.")]
    sample_rate_code: RateCode,
    #[wire(values=ChannelAssignment,syntax="9.1.3",doc="Channel order and stereo decorrelation mode.")]
    channel_assignment: ChannelAssignment,
    #[wire(values=DepthCode,syntax="9.1.4",doc="PCM sample precision or inheritance from STREAMINFO.")]
    bit_depth_code: DepthCode,
}
impl Prefix {
    fn read(b: &mut impl BitCursor) -> Result<(Self, bool), FlacError> {
        let f = Self::F;
        b.try_map_bits(f.sync_code, 15, |raw| {
            if raw == u64::from(SYNC_CODE) {
                Ok(())
            } else {
                Err(FlacError::Sync(raw as u16))
            }
        })?;
        let variable = b.bit(f.blocking_strategy)?;
        let block_size_code =
            b.try_map_bits(f.block_size_code, 4, |raw| BlockCode::try_from(raw as u8))?;
        let sample_rate_code =
            b.try_map_bits(f.sample_rate_code, 4, |raw| RateCode::try_from(raw as u8))?;
        let channel_assignment = b.try_map_bits(f.channel_assignment, 4, |raw| {
            ChannelAssignment::try_from(raw as u8)
        })?;
        let bit_depth_code =
            b.try_map_bits(f.bit_depth_code, 3, |raw| DepthCode::try_from(raw as u8))?;
        b.try_map_bit(f.reserved_zero, |set| {
            if set {
                Err(FlacError::ReservedBit)
            } else {
                Ok(())
            }
        })?;
        Ok((
            Self {
                block_size_code,
                sample_rate_code,
                channel_assignment,
                bit_depth_code,
            },
            variable,
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec=media_standards::RFC9639, syntax="9.1",doc="Checksummed FLAC frame header.")]
pub struct FrameHeader {
    /// Sync, blocking strategy and four format selectors.
    prefix: Prefix,
    #[wire(syntax = "9.1.5", doc = "UTF-8 coded frame or sample number.")]
    coded_number: CodedNumber,
    #[wire(
        syntax = "9.1.6",
        doc = "Literal block size minus one, in 8 or 16 bits."
    )]
    uncommon_block_size_minus_one: Option<u16>,
    #[wire(
        syntax = "9.1.7",
        doc = "Literal sample rate in the units selected by sample_rate_code."
    )]
    uncommon_sample_rate: Option<u16>,
    #[wire(
        syntax = "9.1.8",
        hex,
        doc = "CRC-8 over the preceding bytes, including sync."
    )]
    header_crc8: u8,
}
impl FrameHeader {
    pub const fn coded_number(self) -> CodedNumber {
        self.coded_number
    }
    pub const fn channel_assignment(self) -> ChannelAssignment {
        self.prefix.channel_assignment
    }
    pub const fn block_size_code(self) -> BlockCode {
        self.prefix.block_size_code
    }
    pub const fn rate_code(self) -> RateCode {
        self.prefix.sample_rate_code
    }
    pub const fn depth_code(self) -> DepthCode {
        self.prefix.bit_depth_code
    }
    pub const fn header_crc8(self) -> u8 {
        self.header_crc8
    }

    pub fn block_size(self) -> u16 {
        let code = self.block_size_code();
        match code {
            BlockCode::Samples192 => 192,
            BlockCode::Samples576
            | BlockCode::Samples1152
            | BlockCode::Samples2304
            | BlockCode::Samples4608 => 144_u16 << u8::from(code),
            BlockCode::Byte | BlockCode::Word => {
                self.uncommon_block_size_minus_one
                    .expect("literal required by block code")
                    + 1
            }
            _ => 1_u16 << u8::from(code),
        }
    }

    /// None means the rate comes from STREAMINFO. An explicit zero denotes non-audio.
    pub fn sample_rate(self) -> Option<u32> {
        let literal = || {
            u32::from(
                self.uncommon_sample_rate
                    .expect("literal required by rate code"),
            )
        };
        Some(match self.rate_code() {
            RateCode::StreamInfo => return None,
            RateCode::Hz88200 => 88200,
            RateCode::Hz176400 => 176400,
            RateCode::Hz192000 => 192000,
            RateCode::Hz8000 => 8000,
            RateCode::Hz16000 => 16000,
            RateCode::Hz22050 => 22050,
            RateCode::Hz24000 => 24000,
            RateCode::Hz32000 => 32000,
            RateCode::Hz44100 => 44100,
            RateCode::Hz48000 => 48000,
            RateCode::Hz96000 => 96000,
            RateCode::Kilohertz => literal() * 1000,
            RateCode::Hertz => literal(),
            RateCode::TensOfHertz => literal() * 10,
        })
    }
    /// None means the precision comes from STREAMINFO.
    pub fn bits_per_sample(self) -> Option<u8> {
        Some(match self.depth_code() {
            DepthCode::StreamInfo => return None,
            DepthCode::Bits8 => 8,
            DepthCode::Bits12 => 12,
            DepthCode::Bits16 => 16,
            DepthCode::Bits20 => 20,
            DepthCode::Bits24 => 24,
            DepthCode::Bits32 => 32,
        })
    }

    /// RFC 9639 §9 permits property changes. A consumer requiring one
    /// continuous PCM format must decline them before allocating channels.
    pub fn check_format(self, format: AudioFormat) -> Result<(), FlacError> {
        let expected = format.channels();
        let actual = self.channel_assignment().channels();
        if expected != actual {
            return Err(FlacError::ChannelChange { expected, actual });
        }
        let expected = format.sample_rate().get();
        if let Some(actual) = self.sample_rate()
            && expected != actual
        {
            return Err(FlacError::RateChange { expected, actual });
        }
        let expected = format.bits_per_sample();
        if let Some(actual) = self.bits_per_sample()
            && expected != actual
        {
            return Err(FlacError::DepthChange { expected, actual });
        }
        Ok(())
    }

    fn coded_span(self, info: &StreamInfo) -> Result<Range<u64>, FlacError> {
        self.check_format(info.audio_format()?)?;
        let (min, max) = info.block_sizes().into_inner();
        let start = match self.coded_number {
            CodedNumber::Frame(n) if min == max => u64::from(n) * u64::from(max),
            CodedNumber::Sample(n) if min != max => n,
            _ => return Err(FlacError::BlockingStrategy { min, max }),
        };
        // The 31-bit frame number times 16-bit block size fits in u64.
        Ok(start..start + u64::from(self.block_size()))
    }

    /// Evidence from the native sample count alone, independent of a
    /// container's fragment or edit boundary. Zero means no declared end.
    pub fn declared_boundary(self, info: &StreamInfo) -> Result<Option<FrameBoundary>, FlacError> {
        let Some(count) = info.total_samples() else {
            return Ok(None);
        };
        let end = self.coded_span(info)?.end;
        let total = count.get();
        match end.cmp(&total) {
            std::cmp::Ordering::Greater => Err(FlacError::SampleEnd { end, total }),
            std::cmp::Ordering::Equal => Ok(Some(FrameBoundary::Last)),
            std::cmp::Ordering::Less => Ok(Some(FrameBoundary::Interior)),
        }
    }

    /// Zero-based interchannel samples. In a fixed-block stream the final
    /// short frame still starts at frame_number times the nominal block size.
    /// Continuity with other frames must be checked by the stream reader.
    pub fn sample_range(
        self,
        info: &StreamInfo,
        boundary: FrameBoundary,
    ) -> Result<Range<u64>, FlacError> {
        let span = self.coded_span(info)?;
        let (min, max) = info.block_sizes().into_inner();
        let min = if boundary == FrameBoundary::Last {
            1
        } else {
            min
        };
        let actual = self.block_size();
        if !(min..=max).contains(&actual) {
            return Err(FlacError::BlockSize { min, max, actual });
        }
        let end = span.end;
        if let Some(count) = info.total_samples() {
            let total = count.get();
            if end > total || (end == total) != (boundary == FrameBoundary::Last) {
                return Err(FlacError::SampleEnd { end, total });
            }
        }
        Ok(span)
    }
}
impl WireInspect for FrameHeader {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, FlacError> {
        let f = Self::F;
        let mut bytes = [0; MAX_BEFORE_CRC];
        c.peek_up_to(&mut bytes);
        let start = c.remaining();
        let (prefix, variable) =
            c.msb_prefix::<PREFIX_BYTES, _, _, FlacError, _>(f.prefix, |b| Prefix::read(b))?;
        let coded_number = c.try_map_utf8_uint(f.coded_number, |n| {
            if variable {
                Ok(CodedNumber::Sample(n))
            } else if n <= MAX_FRAME_NUMBER {
                Ok(CodedNumber::Frame(n as u32))
            } else {
                Err(FlacError::FrameNumber(n))
            }
        })?;
        let field = f.uncommon_block_size_minus_one;
        let uncommon_block_size_minus_one = match prefix.block_size_code {
            BlockCode::Byte => Some(u16::from(c.u8(field)?)),
            BlockCode::Word => Some(c.try_map_u16_be(field, |raw| {
                if raw == u16::MAX {
                    Err(FlacError::BlockOverflow)
                } else {
                    Ok(raw)
                }
            })?),
            _ => None,
        };
        let uncommon_sample_rate = match prefix.sample_rate_code {
            RateCode::Kilohertz => Some(u16::from(c.u8(f.uncommon_sample_rate)?)),
            RateCode::Hertz | RateCode::TensOfHertz => Some(c.u16_be(f.uncommon_sample_rate)?),
            _ => None,
        };
        let expected = crc8_07(0, &bytes[..start - c.remaining()]);
        let header_crc8 = c.try_map_u8(f.header_crc8, |actual| {
            if expected != actual {
                Err(FlacError::HeaderCrc { expected, actual })
            } else {
                Ok(actual)
            }
        })?;
        Ok(Self {
            prefix,
            coded_number,
            uncommon_block_size_minus_one,
            uncommon_sample_rate,
            header_crc8,
        })
    }
}
impl WireDecode for FrameHeader {
    type Error = FlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, FlacError> {
        Self::decode_wire(c)
    }
}
impl WireEncode for FrameHeader {
    type Error = FlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        w.transaction(|w| {
            let start = w.len();
            let variable = matches!(self.coded_number, CodedNumber::Sample(_));
            w.write_u16_be((SYNC_CODE << 1) | u16::from(variable));
            w.write_u8(u8::from(self.block_size_code()) << 4 | u8::from(self.rate_code()));
            w.write_u8(u8::from(self.channel_assignment()) << 4 | u8::from(self.depth_code()) << 1);
            let number = match self.coded_number {
                CodedNumber::Frame(n) => u64::from(n),
                CodedNumber::Sample(n) => n,
            };
            w.write_utf8_uint(number)?;
            if let Some(n) = self.uncommon_block_size_minus_one {
                if self.block_size_code() == BlockCode::Byte {
                    w.write_u8(n as u8)
                } else {
                    w.write_u16_be(n)
                }
            }
            if let Some(n) = self.uncommon_sample_rate {
                if self.rate_code() == RateCode::Kilohertz {
                    w.write_u8(n as u8)
                } else {
                    w.write_u16_be(n)
                }
            }
            let crc = crc8_07(0, &w.as_slice()[start..]);
            w.write_u8(crc);
            Ok(())
        })
    }
}
