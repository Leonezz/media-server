//! VP9 Bitstream Specification Annex B — Superframe Index parser and packer.
//!
//! A VP9 superframe packs `1..=8` compressed frames (e.g. an invisible alternate-reference frame
//! followed by a visible interframe) with a trailing index delimited by two identical marker bytes:
//! `0b110_bb_fff` (`superframe_marker = 0b110`, `bytes_per_framesize_minus_1 = bb`,
//! `frames_in_superframe_minus_1 = fff`).

use bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectReport, StructSchema, WireDecode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{Vp9CodecError, Vp9CodecResult},
    header::Vp9Frame,
};

/// Superframe marker top-3-bit pattern (`0b1100_0000` = `0xC0`, mask `0xE0`).
pub const VP9_SUPERFRAME_MARKER_MASK: u8 = 0xE0;
pub const VP9_SUPERFRAME_MARKER_BITS: u8 = 0xC0;

// Both delimiters are traced as a single byte. Enumerate the combinations
// of size width and frame count, excluding bytes with another marker prefix.
macro_rules! superframe_markers {
    ($($width:literal => [$($count:literal),+]),+ $(,)?) => {
        wire_codec::value_table! {
            SuperframeMarker, "vp9.superframe_marker", media_standards::VP9, "Annex B.3",
            [
                $($(
                    (Exact(VP9_SUPERFRAME_MARKER_BITS as u64 | (($width - 1) << 3) | ($count - 1)),
                     Assigned, concat!($count, " × ", $width, "-byte sizes"),
                     concat!("Frame count = ", $count, ". Bytes per little-endian frame size = ", $width, ".")),
                )+)+
            ]
        }
    };
}

superframe_markers! {
    1 => [1, 2, 3, 4, 5, 6, 7, 8],
    2 => [1, 2, 3, 4, 5, 6, 7, 8],
    3 => [1, 2, 3, 4, 5, 6, 7, 8],
    4 => [1, 2, 3, 4, 5, 6, 7, 8],
}

/// Trailing VP9 Annex B superframe index mapping 1..=8 packed subframes at its original offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "superframe_index",
    spec = media_standards::VP9,
    syntax = "Annex B.2.1",
    semantics = "Annex B.3"
)]
#[wire_transient(
    superframe_header,
    values = SuperframeMarker,
    hex,
    syntax = "Annex B.2.2",
    semantics = "Annex B.3",
    constraint = "Annex B.3",
    doc = "Leading superframe marker byte packing 3-bit superframe_marker (0b110), 2-bit bytes_per_framesize_minus_1, and 3-bit frames_in_superframe_minus_1.",
    note = "Top 3 bits must equal 0b110 (0xC0) and match superframe_footer."
)]
#[wire_transient(
    frame_size,
    domain = Numeric,
    unit = "bytes",
    syntax = "Annex B.2.1",
    semantics = "Annex B.3",
    constraint = "Annex B.3",
    doc = "Little-endian byte length (1..=4 bytes wide) of one constituent compressed frame in decoding order.",
    note = "Each subframe length must be non-zero and sum to the payload preceding superframe_index."
)]
#[wire_transient(
    superframe_footer,
    values = SuperframeMarker,
    hex,
    syntax = "Annex B.2.2",
    semantics = "Annex B.3",
    constraint = "Annex B.3",
    doc = "Trailing duplicate of superframe_header enabling backward superframe detection from the end of a sample.",
    note = "Must equal superframe_header."
)]
pub struct Vp9SuperframeIndex {
    #[wire(skip)]
    sizes: [u32; 8],
    #[wire(skip)]
    count: usize,
}

impl Vp9SuperframeIndex {
    pub fn frame_sizes(&self) -> &[u32] {
        &self.sizes[..self.count]
    }
}

impl WireInspect for Vp9SuperframeIndex {
    type Error = Vp9CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Vp9CodecResult<Self> {
        let f = &Self::F;
        let marker = c.try_map_u8(f.superframe_header, |actual| {
            if actual & VP9_SUPERFRAME_MARKER_MASK != VP9_SUPERFRAME_MARKER_BITS {
                return Err(Vp9CodecError::InvalidIndexMarker { actual });
            }
            Ok(actual)
        })?;
        let width = ((marker >> 3) & 3) + 1;
        let count = usize::from((marker & 7) + 1);
        let mut sizes = [0; 8];
        for (i, size) in sizes[..count].iter_mut().enumerate() {
            let index = i as u32;
            *size = match width {
                1 => u32::from(c.u8_indexed(f.frame_size, index)?),
                2 => u32::from(c.u16_le_indexed(f.frame_size, index)?),
                3 => c.u24_le_indexed(f.frame_size, index)?,
                _ => c.u32_le_indexed(f.frame_size, index)?,
            };
            if *size == 0 {
                return Err(Vp9CodecError::EmptySubframe { index: i });
            }
        }
        c.try_map_u8(f.superframe_footer, |actual| {
            if actual != marker {
                return Err(Vp9CodecError::InvalidIndexMarker { actual });
            }
            Ok(())
        })?;
        Ok(Self { sizes, count })
    }
}

/// Parsed VP9 Annex B superframe (1..=8 compressed frames and optional trailing superframe index).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "vp9_superframe",
    spec = media_standards::VP9,
    syntax = "Annex B",
    semantics = "Annex B.3"
)]
#[wire_scope(
    superframe_index,
    syntax = "Annex B.2.1",
    semantics = "Annex B.3",
    doc = "Trailing superframe index present when multiple frames are packed or when a single frame ends in 0b110xxxxx."
)]
pub struct Vp9Superframe {
    /// Constituent VP9 compressed frames in decoding order (1..=8 frames).
    #[wire(domain = Structure, syntax = "Annex B", semantics = "Annex B.3")]
    pub frames: Vec<Bytes>,
}

impl Vp9Superframe {
    /// Inspect an entire sample, including each uncompressed frame header.
    /// An ordinary frame has no index. Even a one-frame superframe has one.
    pub fn inspect_sample(body: Bytes) -> InspectReport<Self, Vp9CodecError> {
        let len = body.len();
        let mut report = Self::inspect_bytes(body);
        let Ok(sample) = &report.parsed else {
            return report;
        };
        let mut error = None;
        for (index, frame) in sample.frames.iter().enumerate() {
            let header = Vp9Frame::inspect_bytes(frame.clone());
            if frame.len() == len {
                report.tree = header.tree;
                error = header.parsed.err();
                break;
            }
            if let Some(parent) = report
                .tree
                .nodes
                .iter()
                .find(|node| node.name() == "frames" && node.index == Some(index as u32))
            {
                report
                    .tree
                    .mount_subtree(parent.id, parent.span.start.byte, header.tree);
            }
            if let Err(source) = header.parsed {
                error.get_or_insert_with(|| Vp9CodecError::FrameHeader {
                    index,
                    source: Box::new(source),
                });
            }
        }
        if let Some(err) = error {
            report.parsed = Err(err);
        }
        report
    }
}

impl WireInspect for Vp9Superframe {
    type Error = Vp9CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if !c.has_remaining() {
            return Err(Vp9CodecError::EmptyFrame);
        }
        let total_len = c.remaining();
        let mut tail = [0u8; 34];
        let tail_len = c.peek_tail(&mut tail);
        let tail_marker = tail[tail_len - 1];
        if (tail_marker & VP9_SUPERFRAME_MARKER_MASK) != VP9_SUPERFRAME_MARKER_BITS {
            return Ok(Self {
                frames: vec![c.remaining_bytes(f.frames)],
            });
        }

        let bytes_per_size = (((tail_marker >> 3) & 0x03) as usize) + 1;
        let frame_count = ((tail_marker & 0x07) as usize) + 1;
        let index_size = 2 + frame_count * bytes_per_size;
        if total_len <= index_size || tail[tail_len - index_size] != tail_marker {
            return Ok(Self {
                frames: vec![c.remaining_bytes(f.frames)],
            });
        }

        let index_start = total_len - index_size;
        // The bounded tail determines how to split the preceding data.
        // The same grammar records its fields once the main cursor arrives.
        let mut probe = ByteReader::new(&tail[tail_len - index_size..tail_len]);
        let index = Vp9SuperframeIndex::decode_wire(&mut probe)?;
        let sizes = index.frame_sizes();
        let sum = sizes.iter().copied().map(u64::from).sum::<u64>();
        if sum != index_start as u64 {
            return Err(Vp9CodecError::SuperframeSize {
                declared: sum,
                actual: index_start,
                count: frame_count,
            });
        }
        let mut frames = Vec::with_capacity(frame_count);
        for (idx, sz) in sizes.iter().enumerate() {
            frames.push(c.bytes_indexed(f.frames, idx as u32, *sz as usize)?);
        }
        c.scope(f.superframe_index, Vp9SuperframeIndex::decode_wire)?;

        Ok(Self { frames })
    }
}

impl WireDecode for Vp9Superframe {
    type Error = Vp9CodecError;

    #[inline]
    fn decode<B: bytes::Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

/// Split a VP9 sample (`Bytes`) into its `1..=8` constituent zero-copy sub-frames per VP9 Annex B.
///
/// If `sample` does not carry a valid trailing Annex B superframe index, returns `Ok(vec![sample])`.
pub fn split_superframe(sample: Bytes) -> Vp9CodecResult<Vec<Bytes>> {
    let mut reader = ByteReader::from_bytes(sample);
    Vp9Superframe::decode(&mut reader).map(|sf| sf.frames)
}

/// Pack `1..=8` VP9 sub-frames into a sample, appending an Annex B superframe index when `frames.len() >= 2`
/// (or when a single frame's trailing byte matches `0b110x_xxxx`, which Annex B requires escaping via a 1-frame index).
pub fn pack_superframe(frames: &[Bytes]) -> Vp9CodecResult<Bytes> {
    if frames.is_empty() || frames.len() > 8 {
        return Err(Vp9CodecError::InvalidSuperframeCount(frames.len()));
    }
    if frames.iter().any(Bytes::is_empty) {
        return Err(Vp9CodecError::EmptyFrame);
    }

    if frames.len() == 1 {
        let single = &frames[0];
        let last = single[single.len() - 1];
        if (last & VP9_SUPERFRAME_MARKER_MASK) != VP9_SUPERFRAME_MARKER_BITS {
            return Ok(single.clone());
        }
    }

    let max_len = frames.iter().map(Bytes::len).max().unwrap_or(0);
    let bytes_per_size: usize = if max_len <= 0xFF {
        1
    } else if max_len <= 0xFFFF {
        2
    } else if max_len <= 0xFF_FFFF {
        3
    } else {
        4
    };

    let marker = VP9_SUPERFRAME_MARKER_BITS
        | (((bytes_per_size - 1) as u8) << 3)
        | ((frames.len() - 1) as u8);
    let payload_sum: usize = frames.iter().map(Bytes::len).sum();
    let index_len = 2 + frames.len() * bytes_per_size;

    let mut out = BytesMut::with_capacity(payload_sum + index_len);
    {
        let mut writer = ByteWriter::new(&mut out);
        for f in frames {
            writer.write_slice(f);
        }
        writer.write_u8(marker);
        for f in frames {
            let sz = f.len() as u32;
            for i in 0..bytes_per_size {
                writer.write_u8(((sz >> (i * 8)) & 0xFF) as u8);
            }
        }
        writer.write_u8(marker);
    }
    Ok(out.freeze())
}
