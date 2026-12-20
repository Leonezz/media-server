// Decoder source from fabric_vp9 0.1.3, revision 5c28fab14f9f9eef0594fc68a840dab5fe56c824.
// https://github.com/Wyrdloom/FabricMedia (MIT). Original codec notices are kept alongside this module.
//! Fabric Media's VP9 decoder, ported to safe Rust: profiles 0 to 3 to YUV pictures.
//!
//! The decoder follows the VP9 Bitstream & Decoding Process Specification (v0.6, 31 March 2016, from the WebM
//! project), and libvpx's VP9 decoder (Copyright (c) 2010 The WebM project authors, under its BSD-style licence and
//! patent grant: `LICENSE-VP9` and `PATENTS-VP9` beside this module) where the specification is unclear or libvpx's
//! own way of doing the same thing is simpler: the counts the coefficient probabilities adapt to, the partition
//! context read from one neighbour, and refusing frames that read past the end of their data.
//!
//! It decodes everything in the format: the uncompressed and compressed frame headers, the boolean entropy decoder,
//! segmentation (with its map predicted from the previous frame), the loop filter with its reference and mode
//! deltas, quantization (lossless frames with the Walsh-Hadamard transform), tile columns and rows, probability
//! updates in the compressed header and backward adaptation after each frame (or not, in frame parallel and error
//! resilient mode), the four saved probability contexts and their resets, intra prediction with all ten modes and
//! inter prediction with all four filters, compound prediction, motion vector prediction from neighbours and the
//! previous frame, reference frames of other sizes (scaled prediction), the inverse DCT and ADST from 4x4 to 32x32,
//! the 4, 8 and 16-wide loop filters, the eight reference slots, frames shown again (`show_existing_frame`),
//! intra-only frames, frame size changes, and profiles 0 to 3: 4:2:0, 4:2:2, 4:4:0 and 4:4:4 at 8, 10 and 12 bits.
//!
//! [`Decoder::decode`] takes one packet as WebM or IVF carries it, splits a
//! superframe into its frames, and gives every picture shown, in order. Decoding is bit-exact with libvpx.

/// Third-party notices for binaries distributing this decoder.
pub const NOTICES: &str = concat!(
    "fabric_vp9 (instrumented)\n",
    include_str!("LICENSE-MIT"),
    "\n",
    include_str!("LICENSE-VP9"),
    "\n",
    include_str!("PATENTS-VP9"),
);

mod block;
mod bool_decoder;
mod header;
pub mod inspect;
mod inter;
mod intra;
mod loop_filter;
mod modes;
mod mvpred;
mod picture;
mod probs;
mod syntax;
mod tables;
mod tiles;
mod tokens;
mod transform;
#[cfg(test)]
mod wire_tests;

use crate::{errors::Vp9CodecError, superframe::Vp9Superframe};
use std::sync::Arc;
use syntax::Syntax;
use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecode, WireDecodeWith,
    WireInspectWith,
};

use block::{MiInfo, PrevMv};
use header::{HeaderState, RefSizes};
use picture::Frame;
pub use picture::{Picture, Plane, Samples};
use probs::{Counts, FrameModes, Probs};
use tiles::{FrameCtx, Parts, RefFrame};

/// The most pixels a frame may have (8192 by 8192, past every VP9 level): a header can say up to 65536 by 65536,
/// which would ask for many gigabytes before a single block was read.
pub const MOST_PIXELS: usize = 8192 * 8192;

/// The most frames a packet may hold: as many as a superframe's index can list.
const MOST_FRAMES: usize = 8;

/// Why a frame couldn't be decoded.
#[derive(Debug, thiserror::Error)]
pub enum Vp9Error {
    #[error("{0}")]
    Header(#[from] Vp9CodecError),
    #[error("{0}")]
    Wire(#[from] WireCodecError),
    #[error("The VP9 video ends in the middle of a frame.")]
    Truncated,
    #[error("VP9 decoding was cancelled")]
    Cancelled,
    #[error("The VP9 video doesn't start with a key frame, so it can't be shown from there.")]
    NoKeyFrame,
    #[error("This VP9 video can't be played: {0}.")]
    Unsupported(&'static str),
    #[error("The VP9 video is damaged: {0}.")]
    Corrupt(&'static str),
}

pub struct FrameRequest<'a> {
    pub decoder: &'a mut Decoder,
    pub capture: inspect::Capture,
    pub cancelled: &'a mut dyn FnMut() -> bool,
}

impl WireDecodeWith<FrameRequest<'_>> for inspect::Unit {
    type Error = Vp9Error;
    fn decode_with<B: Buf + Clone>(
        r: &mut ByteReader<B>,
        ctx: FrameRequest<'_>,
    ) -> Result<Self, Vp9Error> {
        Self::decode_wire_with(r, ctx)
    }
}

impl WireInspectWith<FrameRequest<'_>> for inspect::Unit {
    type Error = Vp9Error;
    const SCHEMA: &'static StructSchema = &Syntax::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: FrameRequest<'_>) -> Result<Self, Vp9Error> {
        ctx.decoder.decode_frame(c, ctx.capture, ctx.cancelled)
    }
}

/// Decodes a VP9 stream one packet at a time, keeping the reference frames, probabilities and block information
/// later frames build on.
pub struct Decoder {
    state: HeaderState,
    slots: [Option<Arc<Frame>>; 8],
    contexts: [Probs; 4],
    /// About the last frame decoded (not counting frames shown again).
    last_size: Option<(usize, usize)>,
    last_show_frame: bool,
    last_key_frame: bool,
    last_intra: bool,
    prev_mvs: Vec<PrevMv>,
    prev_segment_ids: Vec<u8>,
}

impl Default for Decoder {
    fn default() -> Decoder {
        Decoder::new()
    }
}

impl Decoder {
    /// A decoder waiting for its first key frame.
    pub fn new() -> Decoder {
        Decoder {
            state: HeaderState::default(),
            slots: Default::default(),
            contexts: Default::default(),
            last_size: None,
            last_show_frame: false,
            last_key_frame: false,
            last_intra: false,
            prev_mvs: Vec::new(),
            prev_segment_ids: Vec::new(),
        }
    }

    /// Decodes one packet, and gives the pictures it shows, in order: none for a frame that isn't shown (an alt-ref
    /// frame), one for most packets, more for a superframe that shows more than one. A damaged packet gives an error
    /// or damaged pictures, never a panic; after an error, decoding goes on from the next packet as well as it can.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<Picture>, Vp9Error> {
        let mut out = Vec::new();
        let mut frames = 0;
        if packet.is_empty() {
            return Ok(out);
        }
        for frame in Vp9Superframe::decode_exact(packet)?.frames {
            let mut data = frame;
            while !data.is_empty() {
                // (A frame that only shows another again is a byte long, so without this a packet of them would
                // give a picture for each of its bytes)
                frames += 1;
                if frames > MOST_FRAMES {
                    return Err(Vp9Error::Corrupt(
                        "a packet holds more frames than a superframe can",
                    ));
                }
                let (unit, rest) = inspect::Unit::decode_with_prefix(
                    data,
                    FrameRequest {
                        decoder: self,
                        capture: inspect::Capture::Off,
                        cancelled: &mut || false,
                    },
                )?;
                if unit.shown() {
                    out.push(Picture::from_frame(&unit.frame));
                }
                data = rest;
            }
        }
        Ok(out)
    }

    /// Decode one indexed VP9 frame without parsing a second superframe
    /// envelope. Drop this decoder after cancellation or an error.
    pub fn decode_unit(
        &mut self,
        data: Bytes,
        capture: inspect::Capture,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<inspect::Unit, Vp9Error> {
        inspect::Unit::decode_with_exact(
            data,
            FrameRequest {
                decoder: self,
                capture,
                cancelled,
            },
        )
    }

    fn decode_frame(
        &mut self,
        c: &mut impl ByteCursor,
        capture: inspect::Capture,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<inspect::Unit, Vp9Error> {
        if cancel() {
            return Err(Vp9Error::Cancelled);
        }
        let sizes: RefSizes = std::array::from_fn(|i| {
            self.slots[i]
                .as_ref()
                .map(|f| (f.width as u32, f.height as u32))
        });
        let h = header::uncompressed(c, &mut self.state, &sizes)?;
        if let Some(slot) = h.show_existing_frame {
            let frame = self.slots[usize::from(slot)]
                .as_ref()
                .ok_or(Vp9Error::Corrupt(
                    "a frame shows a reference slot that's empty",
                ))?;
            // Zero padding between display triggers belongs to this record.
            let mut next = [0u8; 1];
            let mut i = 0;
            while c.peek_up_to(&mut next) == 1 && next[0] == 0 {
                c.u8_indexed(Syntax::F.padding, i)?;
                i += 1;
            }
            return Ok(inspect::Unit {
                header: h,
                frame: frame.clone(),
                used_slots: 0,
                inspection: None,
            });
        }
        let intra = h.is_intra();
        let color = self.state.color;
        // The references, which must be there and in the same format
        let mut refs: [Option<Arc<Frame>>; 3] = [None, None, None];
        if !intra {
            for (i, r) in refs.iter_mut().enumerate() {
                let frame = self.slots[usize::from(h.ref_frame_idx[i])]
                    .clone()
                    .ok_or(Vp9Error::NoKeyFrame)?;
                if frame.color.bit_depth != color.bit_depth
                    || frame.color.ss_x != color.ss_x
                    || frame.color.ss_y != color.ss_y
                {
                    return Err(Vp9Error::Corrupt(
                        "a frame uses a reference frame of another format",
                    ));
                }
                *r = Some(frame);
            }
        }
        let (width, height) = (h.width as usize, h.height as usize);
        // A very narrow image can still allocate many padded superblocks.
        if width.next_multiple_of(64) * height.next_multiple_of(64) > 4096 * 2304 {
            return Err(Vp9Error::Unsupported(
                "picture exceeds the padded decode budget",
            ));
        }
        // How each reference's size compares, for those whose size this frame can use
        let scales: [Option<(i64, i64)>; 3] = std::array::from_fn(|i| {
            let f = refs[i].as_ref()?;
            let (rw, rh) = (f.width as i64, f.height as i64);
            let (w, hh) = (width as i64, height as i64);
            (2 * w >= rw && 2 * hh >= rh && w <= 16 * rw && hh <= 16 * rh)
                .then(|| ((rw << 14) / w, (rh << 14) / hh))
        });
        if !intra && scales.iter().all(Option::is_none) {
            return Err(Vp9Error::Corrupt(
                "a frame's reference frames are all of sizes it can't use",
            ));
        }
        let (mi_cols, mi_rows) = (width.div_ceil(8), height.div_ceil(8));
        let size_changed = self.last_size != Some((width, height));
        if size_changed {
            self.prev_segment_ids = vec![0; mi_rows * mi_cols];
        }
        let use_prev_mvs = !h.error_resilient
            && !size_changed
            && self.last_show_frame
            && !self.last_intra
            && self.prev_mvs.len() == mi_rows * mi_cols;
        if intra || h.error_resilient {
            // setup_past_independence: default probabilities, saved to the contexts the frame resets
            let defaults = Probs::default();
            if h.key_frame || h.error_resilient || h.reset_frame_context == 3 {
                self.contexts = std::array::from_fn(|_| defaults.clone());
            } else if h.reset_frame_context == 2 {
                self.contexts[usize::from(h.frame_context_idx)] = defaults;
            }
            self.prev_segment_ids.fill(0);
        }
        let context_idx = if intra || h.error_resilient {
            0
        } else {
            usize::from(h.frame_context_idx)
        };
        let mut probs = self.contexts[context_idx].clone();
        let comp =
            bool_decoder::partition(c, Syntax::F.compressed_header, None, h.header_size, |d| {
                Ok(header::read_compressed(d, &h, &mut probs))
            })?;

        let mut frame = Frame::new(width, height, color);
        frame.render = (h.render_width as usize, h.render_height as usize);
        let mut counts = Counts::default();
        let mut mi = vec![MiInfo::default(); mi_rows * mi_cols];
        let mut segment_ids = vec![0u8; mi_rows * mi_cols];
        let seg = self.state.segmentation.clone();
        let mut inspection = inspect::Inspection::begin(&frame, &h, &self.state, &refs, capture);
        let used_slots;
        {
            let parts = Parts {
                frame: &mut frame,
                mi: &mut mi,
                segment_ids: &mut segment_ids,
                counts: &mut counts,
            };
            let mut ctx = FrameCtx::new(&h, comp, &probs, &seg, parts);
            for (i, r) in refs.iter().enumerate() {
                if let (Some(frame), Some((x_scale, y_scale))) = (r, scales[i]) {
                    ctx.refs[i] = Some(RefFrame {
                        frame,
                        x_scale,
                        y_scale,
                    });
                }
            }
            ctx.prev_mvs = use_prev_mvs.then_some(&self.prev_mvs[..]);
            ctx.prev_segment_ids = &self.prev_segment_ids;
            ctx.inspection = inspection.as_mut();
            ctx.decode_tiles(c, cancel)?;
            used_slots = ctx.used_slots;
        }
        if let Some(samples) = inspection.as_mut().and_then(|i| i.samples.as_mut()) {
            samples.before = frame.clone();
        }
        if self.state.loop_filter.level != 0 {
            loop_filter::filter_frame(
                &mut frame,
                &mi,
                mi_rows,
                mi_cols,
                &self.state.loop_filter,
                &seg,
                cancel,
            )?;
        }
        if cancel() {
            return Err(Vp9Error::Cancelled);
        }
        // Backward adaptation, and the probabilities saved for later frames
        if !h.error_resilient && !h.frame_parallel {
            let pre = &self.contexts[context_idx];
            probs::adapt_coef(&mut probs, pre, &counts, intra, self.last_key_frame);
            if !intra {
                let modes = FrameModes {
                    switchable_filter: h.interp_filter == header::SWITCHABLE,
                    tx_select: comp.tx_mode == header::TX_MODE_SELECT,
                    allow_high_precision_mv: h.allow_high_precision_mv,
                };
                probs::adapt_noncoef(&mut probs, pre, &counts, &modes);
            }
        }
        if h.refresh_frame_context {
            self.contexts[context_idx] = probs;
        }
        if seg.enabled && seg.update_map {
            self.prev_segment_ids = segment_ids;
        }
        self.prev_mvs.clear();
        self.prev_mvs.extend(mi.iter().map(|m| PrevMv {
            ref_frame: m.ref_frame,
            mv: [m.mv[0][3], m.mv[1][3]],
        }));
        self.last_size = Some((width, height));
        self.last_show_frame = h.show_frame;
        self.last_key_frame = h.key_frame;
        self.last_intra = intra;
        let frame = Arc::new(frame);
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if h.refresh_frame_flags >> i & 1 == 1 {
                *slot = Some(frame.clone());
            }
        }
        Ok(inspect::Unit {
            header: h,
            frame,
            used_slots,
            inspection,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes bits, most significant first.
    struct Bits(Vec<u8>, usize);

    impl Bits {
        fn put(&mut self, n: u32, v: u32) -> &mut Bits {
            for i in (0..n).rev() {
                if self.1.is_multiple_of(8) {
                    self.0.push(0);
                }
                if v >> i & 1 != 0 {
                    *self.0.last_mut().unwrap() |= 0x80 >> (self.1 % 8);
                }
                self.1 += 1;
            }
            self
        }
    }

    /// A tiny key frame made by hand: 8x8, profile 0, no loop filter, quantizer 0 (lossless). Its compressed header
    /// and tile are all zeros: no updates, then one block, DC_PRED with no coefficients.
    fn tiny_key_frame() -> Vec<u8> {
        key_frame_sized(7, 7)
    }

    /// The tiny key frame's header saying another size (each side less one, as written).
    fn key_frame_sized(width: u32, height: u32) -> Vec<u8> {
        let mut b = Bits(Vec::new(), 0);
        b.put(2, 2)
            .put(2, 0)
            .put(1, 0)
            .put(1, 0)
            .put(1, 1)
            .put(1, 0);
        b.put(24, 0x49_83_42)
            .put(3, 1)
            .put(1, 0)
            .put(16, width)
            .put(16, height)
            .put(1, 0);
        b.put(1, 0).put(1, 0).put(2, 0);
        // Loop filter level 0, sharpness 0, no deltas; quantizer 0 with no deltas; no segmentation; one tile row
        b.put(6, 0)
            .put(3, 0)
            .put(1, 0)
            .put(8, 0)
            .put(3, 0)
            .put(1, 0)
            .put(1, 0);
        b.put(16, 4);
        let mut data = b.0;
        data.extend_from_slice(&[0; 4]);
        data.extend_from_slice(&[0; 8]);
        data
    }

    #[test]
    fn a_hand_made_key_frame_decodes() {
        let mut dec = Decoder::new();
        let pics = dec.decode(&tiny_key_frame()).unwrap();
        assert_eq!(pics.len(), 1);
        let pic = &pics[0];
        assert_eq!(
            (pic.width, pic.height, pic.bit_depth, pic.subsampling_x),
            (8, 8, 8, 1)
        );
        // DC prediction with no edges is the middle of the range
        assert_eq!(pic.planes[0].samples, Samples::Eight(vec![128; 64]));
        assert_eq!(pic.to_rgba().len(), 8 * 8 * 4);
        // And shown again from slot 3 by a one-byte frame
        let again = dec.decode(&[0b1000_1011]).unwrap();
        assert_eq!(again, pics);
    }

    #[test]
    fn a_packet_of_more_frames_than_a_superframe_holds_is_refused() {
        let mut dec = Decoder::new();
        assert_eq!(dec.decode(&tiny_key_frame()).unwrap().len(), 1);
        // Slot 3 shown again by each byte: eight are as many as a superframe lists, a ninth is one too many
        assert_eq!(dec.decode(&[0b1000_1011; 8]).unwrap().len(), 8);
        assert!(matches!(
            dec.decode(&[0b1000_1011; 9]),
            Err(Vp9Error::Corrupt(
                "a packet holds more frames than a superframe can"
            ))
        ));
        // And the decoder still decodes what comes next
        assert_eq!(dec.decode(&[0b1000_1011]).unwrap().len(), 1);
    }

    #[test]
    fn a_frame_too_large_to_make_is_refused_before_anything_is_made() {
        let mut dec = Decoder::new();
        assert!(matches!(
            dec.decode(&key_frame_sized(16383, 16383)),
            Err(Vp9Error::Unsupported(
                "frames larger than 8192 by 8192 pixels"
            ))
        ));
        // And the decoder still decodes what comes next
        assert_eq!(dec.decode(&tiny_key_frame()).unwrap().len(), 1);
    }

    #[test]
    fn an_intra_only_frame_refreshes_only_its_slots() {
        let mut dec = Decoder::new();
        assert_eq!(dec.decode(&tiny_key_frame()).unwrap().len(), 1);
        // Not a key frame, not shown, intra-only, no context reset; sync code; profile 0 has no colour config;
        // refresh slot 2 only; 16x16
        let mut b = Bits(Vec::new(), 0);
        b.put(2, 2)
            .put(2, 0)
            .put(1, 0)
            .put(1, 1)
            .put(1, 0)
            .put(1, 0)
            .put(1, 1)
            .put(2, 0);
        b.put(24, 0x49_83_42)
            .put(8, 0b100)
            .put(16, 15)
            .put(16, 15)
            .put(1, 0);
        b.put(1, 0).put(1, 0).put(2, 0);
        b.put(6, 0)
            .put(3, 0)
            .put(1, 0)
            .put(8, 0)
            .put(3, 0)
            .put(1, 0)
            .put(1, 0)
            .put(16, 4);
        b.0.extend_from_slice(&[0; 4 + 16]);
        assert!(dec.decode(&b.0).unwrap().is_empty());
        // Slot 2 shows the 16x16 intra-only frame, slot 3 still the 8x8 key frame
        let two = dec.decode(&[0b1000_1010]).unwrap();
        assert_eq!((two[0].width, two[0].height), (16, 16));
        assert_eq!(two[0].planes[0].samples, Samples::Eight(vec![128; 256]));
        let three = dec.decode(&[0b1000_1011]).unwrap();
        assert_eq!((three[0].width, three[0].height), (8, 8));
    }

    #[test]
    fn inter_frames_need_a_key_frame_first() {
        let mut dec = Decoder::new();
        // Marker, profile 0, not show-existing, inter frame, shown, not error resilient, reset 0, refresh 1
        let mut b = Bits(Vec::new(), 0);
        b.put(2, 2)
            .put(2, 0)
            .put(1, 0)
            .put(1, 1)
            .put(1, 1)
            .put(1, 0)
            .put(2, 0)
            .put(8, 1);
        // Three references and their sign bias, the size sent (not from a reference), no render size
        b.put(3, 0)
            .put(1, 0)
            .put(3, 1)
            .put(1, 0)
            .put(3, 2)
            .put(1, 0)
            .put(3, 0)
            .put(16, 7)
            .put(16, 7)
            .put(1, 0);
        // No high precision, switchable filter; no context refresh, not parallel, context 0
        b.put(1, 0).put(1, 1).put(1, 0).put(1, 0).put(2, 0);
        // Loop filter, quantizer, segmentation, tile rows, compressed header size
        b.put(6, 0)
            .put(3, 0)
            .put(1, 0)
            .put(8, 0)
            .put(3, 0)
            .put(1, 0)
            .put(1, 0)
            .put(16, 1);
        b.0.extend_from_slice(&[0; 8]);
        assert!(matches!(dec.decode(&b.0), Err(Vp9Error::NoKeyFrame)));
        assert!(dec.decode(&[]).unwrap().is_empty());
        assert!(matches!(dec.decode(&[0x8b]), Err(Vp9Error::Corrupt(_))));
    }

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(
            Vp9Error::Truncated.to_string(),
            "The VP9 video ends in the middle of a frame."
        );
        assert_eq!(
            Vp9Error::Corrupt("a frame lacks its sync code").to_string(),
            "The VP9 video is damaged: a frame lacks its sync code."
        );
        assert_eq!(
            Vp9Error::Unsupported("it uses a profile above 3").to_string(),
            "This VP9 video can't be played: it uses a profile above 3."
        );
    }

    /// A small pseudo-random generator for damaging frames the same way each run.
    fn noise(seed: &mut u32) -> u8 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        (*seed >> 24) as u8
    }

    #[test]
    fn random_bytes_after_a_key_frame_header_never_panic() {
        let mut seed = 0x1234_5678;
        let header_len = tiny_key_frame().len() - 12;
        for len in [header_len, header_len + 1, header_len + 4, 40, 200, 3000] {
            for _ in 0..30 {
                let mut data = tiny_key_frame();
                data.truncate(header_len);
                while data.len() < len {
                    data.push(noise(&mut seed));
                }
                let mut dec = Decoder::new();
                let _ = dec.decode(&data);
                // And frames of random bytes after it
                for _ in 0..3 {
                    let frame: Vec<u8> = (0..len).map(|_| noise(&mut seed)).collect();
                    let _ = dec.decode(&frame);
                }
            }
        }
    }

    #[test]
    fn truncated_frames_give_errors() {
        let data = tiny_key_frame();
        let mut dec = Decoder::new();
        for n in 1..data.len() - 12 {
            assert!(dec.decode(&data[..n]).is_err(), "{n} bytes");
        }
    }
}
