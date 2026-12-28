//! A single FLAC frame in a caller-established byte range. The checksum
//! covers the actual encoded frame, including any subframe alignment bits.
use crate::{
    FlacError, FrameBoundary, FrameHeader, SampleCode, StreamInfo, Subframe, samples::Recorder,
};
use bytes::{Buf, Bytes};
use std::{fmt, ops::Range};
use wire_codec::{
    BitCursor, BitPos, BitRead, ByteCursor, ByteReader, ByteWriter, DEFAULT_MAX_WIRE_FRAME_LEN,
    StructSchema, WireCodecError, WireDecodeWith, WireEncode, WireInspect, WireInspectWith,
    WireSchema, crc::crc16_8005,
};

const FOOTER_BYTES: usize = 2;

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="flac_frame",spec = media_standards::RFC9639, syntax = "9", doc = "One bounded audio frame.")]
#[wire_scope(
    body,
    local,
    doc = "Consecutive subframes, byte alignment and frame CRC."
)]
#[wire_transient(
    zero_padding,
    syntax = "9.3",
    doc = "Zero bits before the byte-aligned footer."
)]
pub struct Frame {
    /// Original encoding including both checksums.
    encoded: Bytes,
    #[wire(syntax = "9.1", doc = "Frame header including CRC-8.")]
    header: FrameHeader,
    #[wire(syntax = "9.2", doc = "One subframe for each coded channel.")]
    subframes: Vec<Subframe>,
    #[wire(hex, syntax = "9.3", doc = "CRC-16 of the frame up to this field.")]
    crc16: u16,
    #[wire(skip)]
    info: StreamInfo,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("bytes", &self.encoded.len())
            .field("header", &self.header)
            .field("channels", &self.subframes.len())
            .finish_non_exhaustive()
    }
}

impl Frame {
    pub const fn header(&self) -> FrameHeader {
        self.header
    }
    pub const fn stream_info(&self) -> &StreamInfo {
        &self.info
    }
    pub fn subframes(&self) -> &[Subframe] {
        &self.subframes
    }
    pub const fn crc16(&self) -> u16 {
        self.crc16
    }
    /// Verify fixed audio format, size bounds and the position in the stream.
    /// A syntactically valid standalone frame may signal a format change.
    pub fn sample_range(&self, boundary: FrameBoundary) -> Result<Range<u64>, FlacError> {
        let actual = self.encoded.len();
        let min = self.info.min_frame_size().map_or(0, |n| n.get() as usize);
        let max = self
            .info
            .max_frame_size()
            .map_or(DEFAULT_MAX_WIRE_FRAME_LEN, |n| n.get() as usize);
        if !(min..=max).contains(&actual) {
            return Err(FlacError::FrameSize { actual, min, max });
        }
        self.header.sample_range(&self.info, boundary)
    }
}

impl WireInspectWith<&StreamInfo> for Frame {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, info: &StreamInfo) -> Result<Self, FlacError> {
        Self::read(c, info, None)
    }
}

impl Frame {
    pub(crate) fn read<C: ByteCursor>(
        c: &mut C,
        info: &StreamInfo,
        mut channels: Option<&mut Vec<Vec<SampleCode>>>,
    ) -> Result<Self, FlacError> {
        let f = Self::F;
        let start = c.current_byte_offset();
        let len = c.remaining();
        if len > DEFAULT_MAX_WIRE_FRAME_LEN {
            return Err(WireCodecError::LengthOverflow {
                value: len,
                max: DEFAULT_MAX_WIRE_FRAME_LEN,
            }
            .into());
        }
        let (encoded, (header, subframes, crc16)) = c.sub_bytes_with_raw(f.encoded, len, |c| {
            let header = c.scope(f.header, FrameHeader::decode_wire)?;
            let precision = header.bits_per_sample().unwrap_or(info.bits_per_sample());
            let assignment = header.channel_assignment();
            let mut subframes = Vec::with_capacity(assignment.channels().into());
            let crc = c.msb_bits(f.body, c.remaining(), |b| {
                for channel in 0..assignment.channels() {
                    let width = assignment.channel_bits(channel, precision);
                    let mut recorder = channels
                        .as_ref()
                        .map(|_| Recorder::new(len * 8, header.block_size()));
                    let subframe = b.scope_indexed(f.subframes, channel.into(), |b| {
                        Subframe::read(b, header.block_size(), width, len * 8, recorder.as_mut())
                    })?;
                    if let (Some(channels), Some(recorder)) = (&mut channels, recorder) {
                        debug_assert_eq!(recorder.codes.len(), usize::from(header.block_size()));
                        channels.push(recorder.codes);
                    }
                    subframes.push(subframe);
                }
                while !b.is_byte_aligned() {
                    b.try_map_bit(f.zero_padding, |bit| {
                        if bit {
                            Err(FlacError::FramePadding)
                        } else {
                            Ok(())
                        }
                    })?;
                }
                let crc = b.u16_bits(f.crc16, 16)?;
                if b.has_bits(1) {
                    return Err(FlacError::from(WireCodecError::TrailingBytes(
                        b.available_bits_up_to(len * 8) / 8,
                    )));
                }
                Ok(crc)
            })?;
            Ok::<_, FlacError>((header, subframes, crc))
        })?;
        // The complete footer was read above, so this subtraction is bounded.
        let footer = len - FOOTER_BYTES;
        let expected = crc16_8005(0, &encoded[..footer]);
        if crc16 != expected {
            return Err(c.field_error_at(
                f.crc16,
                BitPos::from_byte(start + footer),
                FlacError::FrameCrc {
                    expected,
                    actual: crc16,
                },
            ));
        }
        Ok(Self {
            encoded,
            header,
            subframes,
            crc16,
            info: *info,
        })
    }
}

impl WireDecodeWith<&StreamInfo> for Frame {
    type Error = FlacError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        info: &StreamInfo,
    ) -> Result<Self, FlacError> {
        Self::decode_wire_with(c, info)
    }
}

/// The representation is immutable and retains the original Rice choices.
impl WireEncode for Frame {
    type Error = FlacError;
    fn encoded_size_hint(&self) -> usize {
        self.encoded.len()
    }
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        writer.write_slice(&self.encoded);
        Ok(())
    }
}
