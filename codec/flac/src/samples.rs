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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleCode {
    pub field: SampleField,
    /// Half-open physical bit range relative to the frame sync code.
    pub bits: Range<u32>,
}

/// One checked frame with random access to its original sample fields.
/// Only this entry point retains per-sample positions. Ordinary inspection
/// and playback share the same grammar without allocating a sample index.
#[derive(PartialEq, Eq)]
pub struct IndexedFrame {
    frame: Frame,
    channels: Vec<Vec<SampleCode>>,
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

    /// One entry per sample in the untrimmed block, before decorrelation.
    pub fn channel(&self, index: usize) -> Option<&[SampleCode]> {
        self.channels.get(index).map(Vec::as_slice)
    }

    pub fn into_parts(self) -> (Frame, Vec<Vec<SampleCode>>) {
        (self.frame, self.channels)
    }
}

impl WireInspectWith<&StreamInfo> for IndexedFrame {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Frame::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, info: &StreamInfo) -> Result<Self, FlacError> {
        let mut channels = Vec::new();
        let frame = Frame::read(c, info, Some(&mut channels))?;
        Ok(Self { frame, channels })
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
    pub(crate) codes: Vec<SampleCode>,
}

impl Recorder {
    pub(crate) fn new(frame_bits: usize, block: u16) -> Self {
        Self {
            frame_bits,
            codes: Vec::with_capacity(block.into()),
        }
    }

    fn pos(&self, b: &impl BitCursor) -> u32 {
        (self.frame_bits - b.available_bits_up_to(self.frame_bits)) as u32
    }
}

/// Append only to the current table accumulator. Probing a row or replaying
/// a failed field uses a fresh default accumulator with no recorder.
#[inline]
pub(crate) fn capture<C: BitCursor, T, E>(
    b: &mut C,
    recorder: Option<&mut Recorder>,
    count: u16,
    read: impl FnOnce(&mut C) -> Result<T, E>,
    field: impl FnOnce(&T) -> Option<SampleField>,
) -> Result<T, E> {
    let Some(recorder) = recorder else {
        return read(b);
    };
    let start = recorder.pos(b);
    let value = read(b)?;
    if let Some(field) = field(&value) {
        let code = SampleCode {
            field,
            bits: start..recorder.pos(b),
        };
        recorder
            .codes
            .extend(std::iter::repeat_n(code, count.into()));
    }
    Ok(value)
}
