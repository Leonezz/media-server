//! VP9 Bitstream Specification Annex B — Superframe Index parser and packer.
//!
//! A VP9 superframe packs `1..=8` compressed frames (e.g. an invisible alternate-reference frame
//! followed by a visible interframe) with a trailing index delimited by two identical marker bytes:
//! `0b110_bb_fff` (`superframe_marker = 0b110`, `bytes_per_framesize_minus_1 = bb`,
//! `frames_in_superframe_minus_1 = fff`).

use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectReport, StructSchema, WireDecode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{Vp9CodecError, Vp9CodecResult},
    header::Vp9FrameHeader,
};

/// Superframe marker top-3-bit pattern (`0b1100_0000` = `0xC0`, mask `0xE0`).
pub const VP9_SUPERFRAME_MARKER_MASK: u8 = 0xE0;
pub const VP9_SUPERFRAME_MARKER_BITS: u8 = 0xC0;

/// Parsed VP9 Annex B superframe (1..=8 compressed frames + optional trailing superframe index).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vp9_superframe")]
#[wire_scope(superframe_index)]
#[wire_transient(superframe_header, hex)]
#[wire_transient(frame_size, unit = "bytes")]
#[wire_transient(superframe_footer, hex)]
pub struct Vp9Superframe {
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
            let (header, _) = Vp9FrameHeader::inspect_prefix(frame.clone());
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
        let mut sizes = Vec::with_capacity(frame_count);
        let mut sum = 0usize;
        let mut pos = tail_len - index_size + 1;
        for _ in 0..frame_count {
            let mut sz = 0usize;
            for i in 0..bytes_per_size {
                sz |= (tail[pos + i] as usize) << (i * 8);
            }
            pos += bytes_per_size;
            sum = sum.checked_add(sz).ok_or_else(|| {
                Vp9CodecError::InvalidSuperframe("superframe size sum overflow".to_owned())
            })?;
            sizes.push(sz);
        }
        if sum != index_start {
            return Err(Vp9CodecError::InvalidSuperframe(format!(
                "superframe sizes sum to {sum}, expected payload size {index_start}"
            )));
        }
        for &sz in &sizes {
            if sz == 0 {
                return Err(Vp9CodecError::InvalidSuperframe(
                    "zero-length sub-frame inside VP9 superframe".to_owned(),
                ));
            }
        }

        let mut frames = Vec::with_capacity(frame_count);
        for (idx, sz) in sizes.iter().enumerate() {
            frames.push(c.bytes_indexed(f.frames, idx as u32, *sz)?);
        }
        c.scope(f.superframe_index, |ic| {
            let _hdr = ic.u8(f.superframe_header)?;
            for idx in 0..frame_count {
                match bytes_per_size {
                    1 => {
                        let _ = ic.u8_indexed(f.frame_size, idx as u32)?;
                    }
                    2 => {
                        let _ = ic.u16_le_indexed(f.frame_size, idx as u32)?;
                    }
                    3 => {
                        let _ = ic.u24_le_indexed(f.frame_size, idx as u32)?;
                    }
                    _ => {
                        let _ = ic.u32_le_indexed(f.frame_size, idx as u32)?;
                    }
                }
            }
            let _ftr = ic.u8(f.superframe_footer)?;
            Ok::<_, Vp9CodecError>(())
        })?;

        Ok(Self { frames })
    }
}

impl WireDecode for Vp9Superframe {
    type Error = Vp9CodecError;

    #[inline]
    fn decode<B: tokio_util::bytes::Buf + Clone>(
        reader: &mut ByteReader<B>,
    ) -> Result<Self, Self::Error> {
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
