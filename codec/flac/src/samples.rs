//! Physical fields directly consumed for samples, in coded channel order.
//! The full subframe retains the remaining prediction and channel context.
use std::{fmt, ops::Range};

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, DEFAULT_MAX_WIRE_FRAME_LEN, StructSchema, WireDecodeWith,
    WireInspectWith,
};

use crate::{FlacError, Frame, ResidualCoding, StreamInfo};

/// The field carrying one input to reconstruction (RFC 9639 §9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleField {
    Constant,
    Verbatim,
    WarmUp,
    /// A zero-width escape has no individual sample bits. All its
    /// samples point to the one raw-width field declaring that run.
    Residual(ResidualCoding),
}

/// One coded field, ending at an exclusive sample index in this channel.
/// Constant subframes and zero-width partitions each have one shared field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleCode {
    field: SampleField,
    end_sample: u16,
    start_bit: u32,
    end_bit: u32,
}

impl SampleCode {
    pub const fn field(self) -> SampleField {
        self.field
    }

    pub const fn end_sample(self) -> u16 {
        self.end_sample
    }

    /// Half-open physical bit range relative to the frame sync code.
    pub const fn bit_range(self) -> Range<u32> {
        self.start_bit..self.end_bit
    }
}

/// Per-channel runs in the untrimmed block, before decorrelation.
#[derive(PartialEq, Eq)]
pub struct SampleIndex {
    channels: Vec<Vec<SampleCode>>,
}

impl fmt::Debug for SampleIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SampleIndex")
            .field("channels", &self.channels.len())
            .finish_non_exhaustive()
    }
}

impl SampleIndex {
    pub fn codes(&self, channel: usize) -> Option<&[SampleCode]> {
        self.channels.get(channel).map(Vec::as_slice)
    }

    pub fn sample(&self, channel: usize, index: usize) -> Option<SampleCode> {
        let codes = self.codes(channel)?;
        let row = codes.partition_point(|code| usize::from(code.end_sample) <= index);
        codes.get(row).copied()
    }

    pub(crate) fn push(&mut self, recorder: Recorder, block: u16) {
        debug_assert_eq!(
            recorder.codes.last().map(|code| code.end_sample),
            Some(block)
        );
        self.channels.push(recorder.codes);
    }
}

/// One checked frame with random access to its original sample fields.
/// Only this entry point retains sample positions. Ordinary inspection
/// and playback share the same grammar without allocating a sample index.
#[derive(PartialEq, Eq)]
pub struct IndexedFrame {
    frame: Frame,
    index: SampleIndex,
}

impl fmt::Debug for IndexedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexedFrame")
            .field("frame", &self.frame)
            .finish_non_exhaustive()
    }
}

impl IndexedFrame {
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    pub fn index(&self) -> &SampleIndex {
        &self.index
    }

    pub fn into_parts(self) -> (Frame, SampleIndex) {
        (self.frame, self.index)
    }
}

impl WireInspectWith<&StreamInfo> for IndexedFrame {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Frame::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, info: &StreamInfo) -> Result<Self, FlacError> {
        let mut index = SampleIndex {
            channels: Vec::new(),
        };
        let frame = Frame::read(c, info, Some(&mut index))?;
        Ok(Self { frame, index })
    }
}

impl WireDecodeWith<&StreamInfo> for IndexedFrame {
    type Error = FlacError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        info: &StreamInfo,
    ) -> Result<Self, FlacError> {
        Self::decode_wire_with(reader, info)
    }
}

// The frame length is checked before reading the first subframe.
const _: () = assert!(DEFAULT_MAX_WIRE_FRAME_LEN <= u32::MAX as usize / 8);

pub(crate) struct Recorder {
    frame_bits: usize,
    codes: Vec<SampleCode>,
}

impl Recorder {
    pub(crate) fn new(frame_bits: usize) -> Self {
        Self {
            frame_bits,
            codes: Vec::new(),
        }
    }

    fn pos(&self, b: &impl BitCursor) -> u32 {
        (self.frame_bits - b.available_bits_up_to(self.frame_bits)) as u32
    }
}

/// The ordinary grammar is monomorphized with (). Both default sinks are
/// inert so locating rows and replaying failed fields cannot append codes.
pub(crate) trait SampleSink: Default {
    fn recorder(&mut self) -> Option<&mut Recorder>;
}

impl SampleSink for () {
    #[inline]
    fn recorder(&mut self) -> Option<&mut Recorder> {
        None
    }
}

impl SampleSink for Option<&mut Recorder> {
    #[inline]
    fn recorder(&mut self) -> Option<&mut Recorder> {
        self.as_deref_mut()
    }
}

#[inline]
pub(crate) fn capture<C: BitCursor, T, E>(
    b: &mut C,
    sink: &mut impl SampleSink,
    count: u16,
    read: impl FnOnce(&mut C) -> Result<T, E>,
    field: impl FnOnce(&T) -> Option<SampleField>,
) -> Result<T, E> {
    let Some(recorder) = sink.recorder() else {
        return read(b);
    };
    let start = recorder.pos(b);
    let value = read(b)?;
    if let Some(field) = field(&value) {
        // The header and partition checks bound this sum by the block size.
        let first = recorder.codes.last().map_or(0, |code| code.end_sample);
        recorder.codes.push(SampleCode {
            field,
            end_sample: first + count,
            start_bit: start,
            end_bit: recorder.pos(b),
        });
    }
    Ok(value)
}
