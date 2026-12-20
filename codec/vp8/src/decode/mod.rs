// Adapted from vp8-decoder 0.1.3. See LICENSE-MIT and NOTICE.
// Analyzer changes: detect partition exhaustion, allow row-level cancellation,
// and observe decisions before transform, filtering and reference replacement.

/// Third-party notices for binaries distributing this decoder.
pub const NOTICES: &str = concat!(
    "vp8-decoder (instrumented)\n",
    include_str!("LICENSE-MIT"),
    "\n",
    include_str!("NOTICE"),
);

mod frame;
pub mod inspect;
mod residual;
mod syntax;
#[cfg(test)]
mod tests;

use crate::{
    bool_decoder::Vp8BoolDecoder,
    errors::Vp8CodecError,
    frame::{Vp8ColorSpace, Vp8FrameHeader, Vp8FrameKind, Vp8KeyFrameHeader},
};
use inspect::Capture;
pub use residual::residual;
use syntax::Syntax;
use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ScopeSpec, StructSchema, WireCodecError, WireDecodeWith,
    WireInspectWith,
};
type BoolDecoder = Vp8BoolDecoder<Bytes>;
pub use frame::{FrameBuf, Plane};
use std::sync::Arc;
use vp8_decoder::DEFAULT_MAX_PIXELS;
use vp8_decoder::loop_filter;
use vp8_decoder::modes::{Bounds, MbInfo, Mv, find_near_mvs, implied_bmode};
use vp8_decoder::predict::{
    CHROMA_WS_SIZE, CHROMA_WS_STRIDE, LUMA_WS_SIZE, LUMA_WS_STRIDE, RefPlane,
};
use vp8_decoder::tables::*;
pub use vp8_decoder::{Picture, idct, modes, predict, tables};

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("{0}")]
    Header(#[from] Vp8CodecError),
    #[error("{0}")]
    Wire(#[from] WireCodecError),
    #[error("VP8 reference picture unavailable")]
    NeedKeyframe,
    #[error("truncated VP8 arithmetic partition")]
    Truncated,
    #[error("invalid VP8 syntax: {0}")]
    Invalid(&'static str),
    #[error("unsupported VP8 frame: {0}")]
    Unsupported(&'static str),
    #[error("VP8 decoding cancelled")]
    Cancelled,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    #[default]
    None,
    Blocks,
    Samples,
}

/// A bounded frame and the state that precedes it in decode order.
pub struct FrameRequest<'a, 'b, Id> {
    pub decoder: &'a mut Decoder<Id>,
    pub origin: Id,
    pub capture: CaptureMode,
    pub cancelled: &'b mut dyn FnMut() -> bool,
}

impl<'a, 'b, Id: Copy> WireDecodeWith<FrameRequest<'a, 'b, Id>> for Decoded<'a, Id> {
    type Error = DecodeError;
    fn decode_with<B: Buf + Clone>(
        r: &mut ByteReader<B>,
        ctx: FrameRequest<'a, 'b, Id>,
    ) -> Result<Self, DecodeError> {
        Self::decode_wire_with(r, ctx)
    }
}

impl<'a, 'b, Id: Copy> WireInspectWith<FrameRequest<'a, 'b, Id>> for Decoded<'a, Id> {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Syntax::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: FrameRequest<'a, 'b, Id>,
    ) -> Result<Self, DecodeError> {
        let FrameRequest {
            decoder,
            origin,
            capture,
            cancelled,
        } = ctx;
        let mut header = c.scope(Syntax::F.frame_header, Vp8FrameHeader::decode_uncompressed)?;
        if !header.is_keyframe() && !decoder.ready {
            return Err(DecodeError::NeedKeyframe);
        }
        let mut capture = match capture {
            CaptureMode::None => None,
            mode => Some(Capture::new(origin, mode == CaptureMode::Samples)),
        };
        // A damaged or interrupted partition may have changed adaptive state.
        // Only a successful frame can be used as a reference.
        decoder.ready = false;
        decoder.decode_frame(c, &mut header, origin, &mut capture, cancelled)?;
        decoder.ready = true;
        Ok(Decoded {
            header,
            picture: header.show_frame.then(|| decoder.picture(decoder.shown)),
            capture,
        })
    }
}

fn optional_signed(bd: &mut BoolDecoder, field: ScopeSpec, bits: u32) -> i32 {
    let scope = bd.enter(field, None);
    let value = if bd.bit(Syntax::F.present) {
        let magnitude = bd.literal(Syntax::F.magnitude, bits) as i32;
        if bd.bit(Syntax::F.sign) {
            -magnitude
        } else {
            magnitude
        }
    } else {
        0
    };
    bd.exit(scope);
    value
}

/// The probabilities that persist from frame to frame.
#[derive(Clone)]
struct Entropy {
    coeff: CoeffProbs,
    mv: MvProbs,
    ymode: [u8; 4],
    uvmode: [u8; 3],
}

impl Default for Entropy {
    fn default() -> Self {
        Entropy {
            coeff: DEFAULT_COEFF_PROBS,
            mv: DEFAULT_MV_PROBS,
            ymode: DEFAULT_YMODE_PROBS,
            uvmode: DEFAULT_UV_MODE_PROBS,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Segmentation {
    enabled: bool,
    update_map: bool,
    abs_values: bool,
    quant: [i32; 4],
    filter_level: [i32; 4],
    tree_probs: [u8; 3],
}

#[derive(Clone, Copy, Default)]
struct FilterDeltas {
    enabled: bool,
    ref_frame: [i32; 4],
    mode: [i32; 4],
}

/// Dequantization factors for one segment: `[dc, ac]` per block type.
#[derive(Clone, Copy, Default)]
pub struct Dequant {
    pub q: u8,
    pub y1: [i32; 2],
    pub y2: [i32; 2],
    pub uv: [i32; 2],
}

/// Everything parsed from the first partition's frame header.
struct Header {
    keyframe: bool,
    version: u8,
    filter_simple: bool,
    filter_level: i32,
    sharpness: u8,
    refresh_golden: bool,
    refresh_altref: bool,
    copy_to_golden: u32,
    copy_to_altref: u32,
    refresh_last: bool,
    skip_enabled: bool,
    prob_skip: u8,
    prob_intra: u8,
    prob_last: u8,
    prob_golden: u8,
}

pub struct Decoded<'a, Id> {
    pub header: Vp8FrameHeader,
    pub picture: Option<Picture<'a>>,
    pub capture: Option<Capture<Id>>,
}

/// The identity is opaque to the codec. It follows the three reference slots.
pub struct Decoder<Id = ()> {
    origins: [Option<Id>; 4],
    width: u16,
    height: u16,
    mb_cols: usize,
    mb_rows: usize,
    bufs: [Arc<FrameBuf>; 4],
    /// Buffer index of each reference frame (indexed by LAST_FRAME..=ALTREF_FRAME).
    refs: [usize; 4],
    shown: usize,
    sign_bias: [bool; 4],
    mbs: Vec<MbInfo>,
    above_ctx: Vec<[u8; 9]>,
    entropy: Entropy,
    seg: Segmentation,
    deltas: FilterDeltas,
    ready: bool,
    max_pixels: u64,
    coeffs: Box<[i16; 400]>,
}

impl<Id: Copy> Default for Decoder<Id> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Id: Copy> Decoder<Id> {
    /// A decoder waiting for its first keyframe.
    pub fn new() -> Self {
        Decoder {
            origins: [None; 4],
            width: 0,
            height: 0,
            mb_cols: 0,
            mb_rows: 0,
            bufs: Default::default(),
            refs: [1; 4],
            shown: 0,
            sign_bias: [false; 4],
            mbs: Vec::new(),
            above_ctx: Vec::new(),
            entropy: Entropy::default(),
            seg: Segmentation::default(),
            deltas: FilterDeltas::default(),
            ready: false,
            max_pixels: DEFAULT_MAX_PIXELS,
            coeffs: Box::new([0; 400]),
        }
    }

    pub fn decode(
        &mut self,
        data: Bytes,
        origin: Id,
        capture: CaptureMode,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Decoded<'_, Id>, DecodeError> {
        Decoded::decode_with_exact(
            data,
            FrameRequest {
                decoder: self,
                origin,
                capture,
                cancelled,
            },
        )
    }

    fn picture(&self, idx: usize) -> Picture<'_> {
        let b = &self.bufs[idx];
        Picture {
            width: self.width as u32,
            height: self.height as u32,
            y: &b.y.data,
            u: &b.u.data,
            v: &b.v.data,
            y_stride: b.y.w,
            uv_stride: b.u.w,
        }
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.mb_cols = (width as usize).div_ceil(16);
        self.mb_rows = (height as usize).div_ceil(16);
        for b in self.bufs.iter_mut() {
            *b = Arc::new(FrameBuf::new(self.mb_cols, self.mb_rows));
        }
        self.refs = [1; 4];
        self.mbs = vec![MbInfo::default(); (self.mb_cols + 1) * (self.mb_rows + 1)];
        self.above_ctx = vec![[0; 9]; self.mb_cols];
    }

    fn decode_frame(
        &mut self,
        c: &mut impl ByteCursor,
        info: &mut Vp8FrameHeader,
        origin: Id,
        observation: &mut Option<Capture<Id>>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), DecodeError> {
        if let Some(key) = info.keyframe() {
            let (width, height) = key.coded_dimensions();
            if u64::from(width) * u64::from(height) > self.max_pixels {
                return Err(DecodeError::Unsupported(
                    "frame larger than the decoder's limit",
                ));
            }
            if width != self.width || height != self.height || self.mbs.is_empty() {
                self.resize(width, height);
            }
        }
        let mut bd = info.control_partition(c)?;
        let mut parts = Vec::new();
        let result = (|| {
            let hdr = self.read_header(&mut bd, info)?;
            let num_parts = 1usize << bd.literal(Syntax::F.log2_nbr_of_dct_partitions, 2);
            if bd.exhausted() {
                return Err(DecodeError::Truncated);
            }
            // Sizes precede the token partitions. The last size is implicit.
            let mut sizes = [0; 8];
            for (i, size) in sizes[..num_parts - 1].iter_mut().enumerate() {
                *size = c.u24_le_indexed(Syntax::F.partition_size, i as u32)? as usize;
            }
            parts.reserve_exact(num_parts);
            for (i, &size) in sizes[..num_parts].iter().enumerate() {
                let size = if i + 1 == num_parts {
                    c.remaining()
                } else {
                    size
                };
                let (bytes, trace) =
                    c.take_partition(Syntax::F.token_partition, Some(i as u32), size)?;
                parts.push(BoolDecoder::from_partition(bytes, trace));
            }
            self.decode_partitions(
                info,
                hdr,
                &mut bd,
                &mut parts,
                origin,
                observation,
                cancelled,
            )
        })();
        bd.finish(c);
        for part in parts {
            part.finish(c);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_partitions(
        &mut self,
        info: &Vp8FrameHeader,
        hdr: Header,
        bd: &mut BoolDecoder,
        parts: &mut [BoolDecoder],
        origin: Id,
        observation: &mut Option<Capture<Id>>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), DecodeError> {
        // Quantizer indices.
        let quantization = bd.enter(Syntax::F.quantization, None);
        let q_index = bd.literal(Syntax::F.y_ac_qi, 7) as i32;
        let y1_dc = optional_signed(bd, Syntax::F.y_dc_delta, 4);
        let y2_dc = optional_signed(bd, Syntax::F.y2_dc_delta, 4);
        let y2_ac = optional_signed(bd, Syntax::F.y2_ac_delta, 4);
        let uv_dc = optional_signed(bd, Syntax::F.uv_dc_delta, 4);
        let uv_ac = optional_signed(bd, Syntax::F.uv_ac_delta, 4);
        bd.exit(quantization);
        let mut dequant = [Dequant::default(); 4];
        for (s, dq) in dequant.iter_mut().enumerate() {
            let q = if self.seg.enabled {
                if self.seg.abs_values {
                    self.seg.quant[s]
                } else {
                    q_index + self.seg.quant[s]
                }
            } else {
                q_index
            };
            // libvpx indexes its dequant tables by the clamped segment Q,
            // then each component applies its signed adjustment to that index.
            let q = q.clamp(0, 127);
            let qi = |delta: i32| (q + delta).clamp(0, 127) as usize;
            dq.q = qi(0) as u8;
            dq.y1 = [DC_QUANT[qi(y1_dc)], AC_QUANT[qi(0)]];
            dq.y2 = [
                DC_QUANT[qi(y2_dc)] * 2,
                (AC_QUANT[qi(y2_ac)] * 155 / 100).max(8),
            ];
            dq.uv = [DC_QUANT[qi(uv_dc)].min(132), AC_QUANT[qi(uv_ac)]];
        }

        // Reference updates and the entropy context.
        let reference_updates = bd.enter(Syntax::F.reference_updates, None);
        let mut hdr = hdr;
        let refresh_entropy;
        if info.is_keyframe() {
            hdr.refresh_golden = true;
            hdr.refresh_altref = true;
            self.sign_bias = [false; 4];
            refresh_entropy = bd.bit(Syntax::F.refresh_entropy_probs);
            hdr.refresh_last = true;
            self.entropy = Entropy::default();
        } else {
            hdr.refresh_golden = bd.bit(Syntax::F.refresh_golden_frame);
            hdr.refresh_altref = bd.bit(Syntax::F.refresh_alternate_frame);
            if !hdr.refresh_golden {
                hdr.copy_to_golden = bd.literal(Syntax::F.copy_buffer_to_golden, 2);
            }
            if !hdr.refresh_altref {
                hdr.copy_to_altref = bd.literal(Syntax::F.copy_buffer_to_alternate, 2);
            }
            self.sign_bias[GOLDEN_FRAME as usize] = bd.bit(Syntax::F.sign_bias_golden);
            self.sign_bias[ALTREF_FRAME as usize] = bd.bit(Syntax::F.sign_bias_alternate);
            refresh_entropy = bd.bit(Syntax::F.refresh_entropy_probs);
            hdr.refresh_last = bd.bit(Syntax::F.refresh_last);
        }
        if bd.exhausted() {
            return Err(DecodeError::Truncated);
        }
        if hdr.copy_to_golden == 3 || hdr.copy_to_altref == 3 {
            bd.invalid(
                if hdr.copy_to_golden == 3 {
                    Syntax::F.copy_buffer_to_golden
                } else {
                    Syntax::F.copy_buffer_to_alternate
                },
                "reserved VP8 reference copy",
            );
            return Err(DecodeError::Invalid("reserved reference copy"));
        }
        bd.exit(reference_updates);
        let saved_entropy = if refresh_entropy {
            None
        } else {
            Some(self.entropy.clone())
        };

        let coeff_prob_updates = bd.enter(Syntax::F.coeff_prob_updates, None);
        let coeff_probs = self.entropy.coeff.iter_mut().flatten().flatten().flatten();
        for (p, &update) in coeff_probs.zip(COEFF_UPDATE_PROBS.iter().flatten().flatten().flatten())
        {
            if bd.read(Syntax::F.update_coeff_prob, update) {
                *p = bd.literal(Syntax::F.coeff_prob, 8) as u8;
            }
        }
        bd.exit(coeff_prob_updates);
        hdr.skip_enabled = bd.bit(Syntax::F.mb_no_coeff_skip);
        if hdr.skip_enabled {
            hdr.prob_skip = bd.literal(Syntax::F.prob_skip_false, 8) as u8;
        }
        if !info.is_keyframe() {
            hdr.prob_intra = bd.literal(Syntax::F.prob_intra, 8) as u8;
            hdr.prob_last = bd.literal(Syntax::F.prob_last, 8) as u8;
            hdr.prob_golden = bd.literal(Syntax::F.prob_gf, 8) as u8;
            if bd.bit(Syntax::F.update_y_mode_probs) {
                for p in self.entropy.ymode.iter_mut() {
                    *p = bd.literal(Syntax::F.y_mode_prob, 8) as u8;
                }
            }
            if bd.bit(Syntax::F.update_uv_mode_probs) {
                for p in self.entropy.uvmode.iter_mut() {
                    *p = bd.literal(Syntax::F.uv_mode_prob, 8) as u8;
                }
            }
            for (p, &update) in self
                .entropy
                .mv
                .iter_mut()
                .flatten()
                .zip(MV_UPDATE_PROBS.iter().flatten())
            {
                if bd.read(Syntax::F.update_mv_prob, update) {
                    let x = bd.literal(Syntax::F.mv_prob, 7) as u8;
                    *p = if x != 0 { x << 1 } else { 1 };
                }
            }
        }

        if bd.exhausted() {
            return Err(DecodeError::Truncated);
        }
        // The buffer to decode into: one no reference frame uses.
        let cur_idx = (0..4)
            .find(|i| !self.refs[1..].contains(i))
            .expect("four buffers, three references");
        let mut cur = std::mem::take(&mut self.bufs[cur_idx]);
        if let Some(obs) = observation {
            obs.begin(
                self.mb_cols,
                self.mb_rows,
                hdr.version,
                hdr.filter_level != 0,
                hdr.filter_simple,
                hdr.sharpness,
                self.seg.enabled,
                dequant,
                std::array::from_fn(|i| self.origins[self.refs[i + 1]]),
                std::array::from_fn(|i| self.bufs[self.refs[i + 1]].clone()),
            );
        }
        // A displayed probe can still own an old reference. A new picture
        // overwrites every sample, so avoid copying a shared output buffer.
        if Arc::get_mut(&mut cur).is_none() {
            cur = Arc::new(FrameBuf::new(self.mb_cols, self.mb_rows));
        }
        let result = self.decode_macroblocks(
            Arc::make_mut(&mut cur),
            bd,
            parts,
            &hdr,
            &dequant,
            observation.as_mut(),
            cancelled,
        );
        self.bufs[cur_idx] = cur;
        result?;

        if let Some(e) = saved_entropy {
            self.entropy = e;
        }

        // Reference frame updates (the same order as the reference decoder).
        if info.is_keyframe() {
            self.refs[LAST_FRAME as usize] = cur_idx;
            self.refs[GOLDEN_FRAME as usize] = cur_idx;
            self.refs[ALTREF_FRAME as usize] = cur_idx;
        } else {
            match hdr.copy_to_altref {
                1 => self.refs[ALTREF_FRAME as usize] = self.refs[LAST_FRAME as usize],
                2 => self.refs[ALTREF_FRAME as usize] = self.refs[GOLDEN_FRAME as usize],
                _ => {}
            }
            match hdr.copy_to_golden {
                1 => self.refs[GOLDEN_FRAME as usize] = self.refs[LAST_FRAME as usize],
                2 => self.refs[GOLDEN_FRAME as usize] = self.refs[ALTREF_FRAME as usize],
                _ => {}
            }
            if hdr.refresh_golden {
                self.refs[GOLDEN_FRAME as usize] = cur_idx;
            }
            if hdr.refresh_altref {
                self.refs[ALTREF_FRAME as usize] = cur_idx;
            }
            if hdr.refresh_last {
                self.refs[LAST_FRAME as usize] = cur_idx;
            }
        }
        self.origins[cur_idx] = Some(origin);
        if let Some(obs) = observation {
            obs.finish(
                std::array::from_fn(|i| self.origins[self.refs[i + 1]]),
                self.bufs[cur_idx].clone(),
            );
        }
        self.shown = cur_idx;
        Ok(())
    }

    /// The frame header up to the token partition count.
    fn read_header(
        &mut self,
        bd: &mut BoolDecoder,
        info: &mut Vp8FrameHeader,
    ) -> Result<Header, DecodeError> {
        if let Vp8FrameKind::Key(key) = &mut info.kind {
            key.read_color(bd);
            if bd.exhausted() {
                return Err(DecodeError::Truncated);
            }
            if key.color_space == Some(Vp8ColorSpace::Reserved1) {
                bd.invalid(Vp8KeyFrameHeader::F.color_space, "reserved VP8 color space");
                return Err(DecodeError::Unsupported("reserved color space"));
            }
            self.seg = Segmentation::default();
            self.deltas = FilterDeltas::default();
        }
        // Segmentation (Section 9.3).
        let segmentation = bd.enter(Syntax::F.segmentation, None);
        self.seg.enabled = bd.bit(Syntax::F.segmentation_enabled);
        if self.seg.enabled {
            self.seg.update_map = bd.bit(Syntax::F.update_mb_segmentation_map);
            let update_data = bd.bit(Syntax::F.update_segment_feature_data);
            if update_data {
                self.seg.abs_values = bd.bit(Syntax::F.segment_feature_mode);
                for q in self.seg.quant.iter_mut() {
                    *q = optional_signed(bd, Syntax::F.quantizer_update_value, 7);
                }
                for l in self.seg.filter_level.iter_mut() {
                    *l = optional_signed(bd, Syntax::F.loop_filter_update_value, 6);
                }
            }
            if self.seg.update_map {
                for p in self.seg.tree_probs.iter_mut() {
                    *p = if bd.bit(Syntax::F.update_segment_prob) {
                        bd.literal(Syntax::F.segment_prob, 8) as u8
                    } else {
                        255
                    };
                }
            }
        } else {
            self.seg.update_map = false;
        }
        bd.exit(segmentation);
        // Loop filter (Section 9.4).
        let loop_filter = bd.enter(Syntax::F.loop_filter, None);
        let filter_simple = bd.bit(Syntax::F.filter_type);
        let filter_level = bd.literal(Syntax::F.loop_filter_level, 6) as i32;
        let sharpness = bd.literal(Syntax::F.sharpness_level, 3) as u8;
        self.deltas.enabled = bd.bit(Syntax::F.mode_ref_lf_delta_enabled);
        if self.deltas.enabled && bd.bit(Syntax::F.mode_ref_lf_delta_update) {
            // A delta keeps its old value unless its flag is set.
            for delta in self
                .deltas
                .ref_frame
                .iter_mut()
                .chain(self.deltas.mode.iter_mut())
            {
                if bd.bit(Syntax::F.update_lf_delta) {
                    let v = bd.literal(Syntax::F.lf_delta_magnitude, 6) as i32;
                    *delta = if bd.bit(Syntax::F.lf_delta_sign) {
                        -v
                    } else {
                        v
                    };
                }
            }
        }
        bd.exit(loop_filter);
        Ok(Header {
            keyframe: info.is_keyframe(),
            version: info.version.as_u8(),
            filter_simple,
            filter_level,
            sharpness,
            refresh_golden: false,
            refresh_altref: false,
            copy_to_golden: 0,
            copy_to_altref: 0,
            refresh_last: false,
            skip_enabled: false,
            prob_skip: 0,
            prob_intra: 0,
            prob_last: 0,
            prob_golden: 0,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_macroblocks(
        &mut self,
        cur: &mut FrameBuf,
        bd: &mut BoolDecoder,
        parts: &mut [BoolDecoder],
        hdr: &Header,
        dequant: &[Dequant; 4],
        mut observation: Option<&mut Capture<Id>>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), DecodeError> {
        let cols = self.mb_cols;
        let rows = self.mb_rows;
        let stride = cols + 1;
        for c in self.above_ctx.iter_mut() {
            *c = [0; 9];
        }
        let (filters, bilinear) = if hdr.version == 0 {
            (&predict::SIXTAP_FILTERS, false)
        } else {
            (&predict::BILINEAR_FILTERS, true)
        };
        let full_pixel = hdr.version == 3;
        let num_parts = parts.len();
        for row in 0..rows {
            if cancelled() {
                return Err(DecodeError::Cancelled);
            }
            let mut left_ctx = [0u8; 9];
            let tbd = &mut parts[row % num_parts];
            for col in 0..cols {
                let i = (row + 1) * stride + col + 1;
                let mb_index = (row * cols + col) as u32;
                let mode = bd.enter(Syntax::F.macroblock, Some(mb_index));
                let (mut mb, skip, partition) = self.read_modes(bd, hdr, i, row, col);
                bd.exit(mode);
                if bd.exhausted() {
                    return Err(DecodeError::Truncated);
                }
                let has_y2 = mb.y_mode != B_PRED && mb.y_mode != SPLITMV;
                let mut eobs = [0u8; 25];
                let raw = observation.as_deref_mut().and_then(Capture::tokens);
                let ctx_above = &mut self.above_ctx[col];
                if skip {
                    for k in 0..8 {
                        left_ctx[k] = 0;
                        ctx_above[k] = 0;
                    }
                    if has_y2 {
                        left_ctx[8] = 0;
                        ctx_above[8] = 0;
                    }
                } else {
                    let seg = if self.seg.enabled {
                        mb.segment as usize
                    } else {
                        0
                    };
                    let tokens = tbd.enter(Syntax::F.macroblock, Some(mb_index));
                    mb.has_coeffs = decode_mb_tokens(
                        tbd,
                        &self.entropy.coeff,
                        ctx_above,
                        &mut left_ctx,
                        has_y2,
                        &dequant[seg],
                        &mut self.coeffs,
                        &mut eobs,
                        raw,
                    );
                    tbd.exit(tokens);
                }
                if tbd.exhausted() {
                    return Err(DecodeError::Truncated);
                }
                if let Some(obs) = observation.as_deref_mut() {
                    let level = if hdr.filter_level == 0 {
                        0
                    } else {
                        self.filter_level(&mb, hdr.filter_level)
                    };
                    obs.block(mb, hdr.skip_enabled.then_some(skip), partition, level as u8);
                }
                let x = col * 16;
                let y = row * 16;
                if mb.ref_frame == INTRA_FRAME {
                    recon_intra(cur, &mb, col, row, cols, &mut self.coeffs, &eobs, has_y2);
                } else {
                    let refb = &self.bufs[self.refs[mb.ref_frame as usize]];
                    predict_inter(cur, refb, &mb, x, y, filters, bilinear, full_pixel);
                    add_inter_residual(cur, x, y, &mut self.coeffs, &eobs, has_y2);
                }
                self.mbs[i] = mb;
            }
            if let Some(obs) = observation.as_deref_mut() {
                obs.before_filter(cur, row);
            }
            if hdr.filter_level != 0 && row > 0 {
                self.filter_row(cur, row - 1, hdr);
            }
        }
        if hdr.filter_level != 0 && rows > 0 {
            self.filter_row(cur, rows - 1, hdr);
        }
        Ok(())
    }

    /// Reads one macroblock header (Section 19.3): segment, skip flag and
    /// modes. Returns the macroblock and its skip flag.
    fn read_modes(
        &self,
        bd: &mut BoolDecoder,
        hdr: &Header,
        i: usize,
        row: usize,
        col: usize,
    ) -> (MbInfo, bool, Option<u8>) {
        let stride = self.mb_cols + 1;
        let mut mb = MbInfo {
            segment: self.mbs[i].segment,
            ..MbInfo::default()
        };
        if self.seg.update_map {
            let p = &self.seg.tree_probs;
            mb.segment = if bd.read(Syntax::F.segment_id_msb, p[0]) {
                2 + bd.read(Syntax::F.segment_id_lsb, p[2]) as u8
            } else {
                bd.read(Syntax::F.segment_id_lsb, p[1]) as u8
            };
        } else if hdr.keyframe {
            mb.segment = 0;
        }
        let skip = hdr.skip_enabled && bd.read(Syntax::F.mb_skip_coeff, hdr.prob_skip);

        if hdr.keyframe {
            mb.y_mode = bd.tree(Syntax::F.y_mode, &KF_YMODE_TREE, &KF_YMODE_PROBS);
            if mb.y_mode == B_PRED {
                let above = &self.mbs[i - stride];
                let left = &self.mbs[i - 1];
                for b in 0..16 {
                    let a = if b < 4 {
                        above.bmodes[b + 12]
                    } else {
                        mb.bmodes[b - 4]
                    };
                    let l = if b & 3 == 0 {
                        left.bmodes[b + 3]
                    } else {
                        mb.bmodes[b - 1]
                    };
                    mb.bmodes[b] = bd.tree(
                        Syntax::F.b_mode,
                        &BMODE_TREE,
                        &KF_BMODE_PROBS[a as usize][l as usize],
                    );
                }
            } else {
                mb.bmodes = [implied_bmode(mb.y_mode); 16];
            }
            mb.uv_mode = bd.tree(Syntax::F.uv_mode, &UV_MODE_TREE, &KF_UV_MODE_PROBS);
            return (mb, skip, None);
        }

        if !bd.read(Syntax::F.is_inter, hdr.prob_intra) {
            mb.y_mode = bd.tree(Syntax::F.y_mode, &YMODE_TREE, &self.entropy.ymode);
            if mb.y_mode == B_PRED {
                for m in mb.bmodes.iter_mut() {
                    *m = bd.tree(Syntax::F.b_mode, &BMODE_TREE, &BMODE_PROBS);
                }
            } else {
                mb.bmodes = [implied_bmode(mb.y_mode); 16];
            }
            mb.uv_mode = bd.tree(Syntax::F.uv_mode, &UV_MODE_TREE, &self.entropy.uvmode);
            return (mb, skip, None);
        }

        // An inter macroblock (Section 16.2).
        mb.ref_frame = if bd.read(Syntax::F.not_last, hdr.prob_last) {
            GOLDEN_FRAME + bd.read(Syntax::F.use_altref, hdr.prob_golden) as u8
        } else {
            LAST_FRAME
        };
        let above = &self.mbs[i - stride];
        let left = &self.mbs[i - 1];
        let above_left = &self.mbs[i - stride - 1];
        let (near, cnt) = find_near_mvs(above, left, above_left, mb.ref_frame, &self.sign_bias);
        let probs = [
            MODE_CONTEXTS[cnt[0] as usize][0],
            MODE_CONTEXTS[cnt[1] as usize][1],
            MODE_CONTEXTS[cnt[2] as usize][2],
            MODE_CONTEXTS[cnt[3] as usize][3],
        ];
        mb.y_mode = bd.tree(Syntax::F.mv_mode, &MV_REF_TREE, &probs);
        mb.uv_mode = mb.y_mode;
        let bounds = Bounds::for_mb(row, col, self.mb_rows, self.mb_cols);
        match mb.y_mode {
            NEARESTMV => mb.mv = bounds.clamp(near[1]),
            NEARMV => mb.mv = bounds.clamp(near[2]),
            ZEROMV => mb.mv = Mv::ZERO,
            NEWMV => {
                let best = bounds.clamp(near[0]);
                let d = read_mv(bd, &self.entropy.mv);
                mb.mv = Mv {
                    x: d.x.wrapping_add(best.x),
                    y: d.y.wrapping_add(best.y),
                };
            }
            SPLITMV => {
                let best = bounds.clamp(near[0]);
                let part = bd.tree(
                    Syntax::F.split_mv_partition,
                    &SPLIT_MV_TREE,
                    &SPLIT_MV_PROBS,
                ) as usize;
                let map = &MV_PARTITIONS[part];
                for j in 0..MV_PARTITION_COUNT[part] as u8 {
                    let k = map
                        .iter()
                        .position(|&m| m == j)
                        .expect("every part has a block");
                    let left_mv = if k & 3 != 0 {
                        mb.mvs[k - 1]
                    } else {
                        left.mvs[k + 3]
                    };
                    let above_mv = if k >= 4 {
                        mb.mvs[k - 4]
                    } else {
                        above.mvs[k + 12]
                    };
                    let lez = left_mv.is_zero();
                    let aez = above_mv.is_zero();
                    let lea = left_mv == above_mv;
                    let ctx = if lea && lez {
                        4
                    } else if lea {
                        3
                    } else if aez {
                        2
                    } else if lez {
                        1
                    } else {
                        0
                    };
                    let mv =
                        match bd.tree(Syntax::F.sub_mv_ref, &SUBMV_REF_TREE, &SUBMV_REF_PROBS[ctx])
                        {
                            LEFT4X4 => left_mv,
                            ABOVE4X4 => above_mv,
                            ZERO4X4 => Mv::ZERO,
                            _ => {
                                let d = read_mv(bd, &self.entropy.mv);
                                Mv {
                                    x: d.x.wrapping_add(best.x),
                                    y: d.y.wrapping_add(best.y),
                                }
                            }
                        };
                    for (kk, &m) in map.iter().enumerate() {
                        if m == j {
                            mb.mvs[kk] = mv;
                        }
                    }
                }
                mb.mv = mb.mvs[15];
                return (mb, skip, Some(part as u8));
            }
            _ => unreachable!("MV_REF_TREE has five leaves"),
        }
        mb.mvs = [mb.mv; 16];
        (mb, skip, None)
    }

    fn filter_level(&self, mb: &MbInfo, base: i32) -> i32 {
        let mut level = base;
        if self.seg.enabled {
            let s = mb.segment as usize;
            level = if self.seg.abs_values {
                self.seg.filter_level[s]
            } else {
                level + self.seg.filter_level[s]
            };
            level = level.clamp(0, 63);
        }
        if self.deltas.enabled {
            level += self.deltas.ref_frame[mb.ref_frame as usize];
            if mb.ref_frame == INTRA_FRAME {
                if mb.y_mode == B_PRED {
                    level += self.deltas.mode[0];
                }
            } else if mb.y_mode == ZEROMV {
                level += self.deltas.mode[1];
            } else if mb.y_mode == SPLITMV {
                level += self.deltas.mode[3];
            } else {
                level += self.deltas.mode[2];
            }
            level = level.clamp(0, 63);
        }
        level
    }

    fn filter_row(&self, cur: &mut FrameBuf, row: usize, hdr: &Header) {
        let stride = self.mb_cols + 1;
        for col in 0..self.mb_cols {
            let mb = &self.mbs[(row + 1) * stride + col + 1];
            let level = self.filter_level(mb, hdr.filter_level);
            if level == 0 {
                continue;
            }
            let inner = mb.has_coeffs || mb.y_mode == B_PRED || mb.y_mode == SPLITMV;
            let FrameBuf { y, u, v } = cur;
            let planes = loop_filter::Planes {
                y: &mut y.data,
                u: &mut u.data,
                v: &mut v.data,
                y_stride: y.w,
                uv_stride: u.w,
            };
            loop_filter::filter_mb(
                planes,
                row,
                col,
                level,
                hdr.sharpness,
                hdr.keyframe,
                inner,
                hdr.filter_simple,
            );
        }
    }
}

fn read_mv_component(bd: &mut BoolDecoder, p: &[u8; MV_PROB_COUNT]) -> i16 {
    let mut x: i32;
    if bd.read(Syntax::F.mv_is_long, p[MVP_IS_SHORT]) {
        x = 0;
        for i in 0..3 {
            x += (bd.read(Syntax::F.mv_magnitude_bit, p[MVP_BITS + i]) as i32) << i;
        }
        for i in (4..MV_LONG_BITS).rev() {
            x += (bd.read(Syntax::F.mv_magnitude_bit, p[MVP_BITS + i]) as i32) << i;
        }
        if x & 0xfff0 == 0 || bd.read(Syntax::F.mv_magnitude_bit, p[MVP_BITS + 3]) {
            x += 8;
        }
    } else {
        x = bd.tree(
            Syntax::F.mv_short,
            &SMALL_MV_TREE,
            &p[MVP_SHORT..MVP_SHORT + 7],
        ) as i32;
    }
    if x != 0 && bd.read(Syntax::F.mv_sign, p[MVP_SIGN]) {
        x = -x;
    }
    (x << 1) as i16
}

fn read_mv(bd: &mut BoolDecoder, probs: &MvProbs) -> Mv {
    let motion_vector = bd.enter(Syntax::F.motion_vector, None);
    let y = read_mv_component(bd, &probs[0]);
    let x = read_mv_component(bd, &probs[1]);
    bd.exit(motion_vector);
    Mv { x, y }
}

/// Reads one block's tokens (Section 13) into `out` (dequantized, natural
/// order). Returns the index after the last token decoded (0 = none, or
/// `first` if the block ended at once).
#[inline]
fn decode_block(
    bd: &mut BoolDecoder,
    probs: &[[[u8; 11]; 3]; 8],
    ctx: usize,
    first: usize,
    dq: &[i32; 2],
    out: &mut [i16],
    mut raw: Option<&mut [i16]>,
) -> usize {
    let mut c = first;
    let mut p = &probs[COEFF_BANDS[c]][ctx];
    if !bd.read(Syntax::F.more_coefficients, p[0]) {
        return c;
    }
    loop {
        if !bd.read(Syntax::F.nonzero, p[1]) {
            // A zero; the next token can't be the end of block.
            c += 1;
            if c == 16 {
                return 16;
            }
            p = &probs[COEFF_BANDS[c]][0];
            continue;
        }
        let v: i32;
        let next_ctx;
        if !bd.read(Syntax::F.greater_than_one, p[2]) {
            v = 1;
            next_ctx = 1;
        } else {
            next_ctx = 2;
            if !bd.read(Syntax::F.greater_than_four, p[3]) {
                v = if !bd.read(Syntax::F.greater_than_two, p[4]) {
                    2
                } else {
                    3 + bd.read(Syntax::F.is_four, p[5]) as i32
                };
            } else if !bd.read(Syntax::F.greater_than_ten, p[6]) {
                v = if !bd.read(Syntax::F.category_2, p[7]) {
                    5 + extra(bd, &PCAT1)
                } else {
                    7 + extra(bd, &PCAT2)
                };
            } else if !bd.read(Syntax::F.category_5_or_6, p[8]) {
                v = if !bd.read(Syntax::F.category_4, p[9]) {
                    11 + extra(bd, &PCAT3)
                } else {
                    19 + extra(bd, &PCAT4)
                };
            } else if !bd.read(Syntax::F.category_6, p[10]) {
                v = 35 + extra(bd, &PCAT5);
            } else {
                v = 67 + extra(bd, &PCAT6);
            }
        }
        let signed = if bd.bit(Syntax::F.coefficient_sign) {
            -v
        } else {
            v
        };
        if let Some(raw) = &mut raw {
            raw[ZIGZAG[c]] = signed as i16;
        }
        out[ZIGZAG[c]] = (signed * dq[(c > 0) as usize]) as i16;
        c += 1;
        if c == 16 {
            return 16;
        }
        p = &probs[COEFF_BANDS[c]][next_ctx];
        if !bd.read(Syntax::F.more_coefficients, p[0]) {
            return c;
        }
    }
}

#[inline]
fn extra(bd: &mut BoolDecoder, probs: &[u8]) -> i32 {
    let mut v = 0;
    for &p in probs {
        v = (v << 1) | bd.read(Syntax::F.coefficient_extra_bit, p) as i32;
    }
    v
}

/// Reads all tokens of a macroblock. Returns whether any token was read.
#[allow(clippy::too_many_arguments)]
fn decode_mb_tokens(
    bd: &mut BoolDecoder,
    probs: &CoeffProbs,
    above: &mut [u8; 9],
    left: &mut [u8; 9],
    has_y2: bool,
    dq: &Dequant,
    coeffs: &mut [i16; 400],
    eobs: &mut [u8; 25],
    mut raw: Option<&mut [i16; 400]>,
) -> bool {
    let mut any = false;
    let (y_type, y_first) = if has_y2 {
        let ctx = (above[8] + left[8]) as usize;
        let transform = bd.enter(Syntax::F.transform, Some(24));
        let eob = decode_block(
            bd,
            &probs[1],
            ctx,
            0,
            &dq.y2,
            &mut coeffs[384..400],
            raw.as_deref_mut().map(|r| &mut r[384..400]),
        );
        bd.exit(transform);
        let nz = (eob > 0) as u8;
        above[8] = nz;
        left[8] = nz;
        eobs[24] = eob as u8;
        any |= eob > 0;
        (0, 1)
    } else {
        (3, 0)
    };
    for b in 0..16 {
        let ctx = (above[b & 3] + left[b >> 2]) as usize;
        let transform = bd.enter(Syntax::F.transform, Some(b as u32));
        let eob = decode_block(
            bd,
            &probs[y_type],
            ctx,
            y_first,
            &dq.y1,
            &mut coeffs[b * 16..b * 16 + 16],
            raw.as_deref_mut().map(|r| &mut r[b * 16..b * 16 + 16]),
        );
        bd.exit(transform);
        let nz = (eob > y_first) as u8;
        above[b & 3] = nz;
        left[b >> 2] = nz;
        eobs[b] = eob as u8;
        any |= eob > y_first;
    }
    for b in 16..24 {
        // U blocks 16..20 use contexts 4..6, V blocks 20..24 use 6..8.
        let base = if b < 20 { 4 } else { 6 };
        let j = b & 3;
        let ai = base + (j & 1);
        let li = base + (j >> 1);
        let ctx = (above[ai] + left[li]) as usize;
        let transform = bd.enter(Syntax::F.transform, Some(b as u32));
        let eob = decode_block(
            bd,
            &probs[2],
            ctx,
            0,
            &dq.uv,
            &mut coeffs[b * 16..b * 16 + 16],
            raw.as_deref_mut().map(|r| &mut r[b * 16..b * 16 + 16]),
        );
        bd.exit(transform);
        let nz = (eob > 0) as u8;
        above[ai] = nz;
        left[li] = nz;
        eobs[b] = eob as u8;
        any |= eob > 0;
    }
    any
}

/// Adds one block's residual to `dst` and clears its coefficients.
#[inline]
fn add_residual(coeffs: &mut [i16], eob: u8, dst: &mut [u8], pos: usize, stride: usize) {
    if eob > 1 {
        idct::idct_add(coeffs, dst, pos, stride);
        coeffs[..16].fill(0);
    } else if coeffs[0] != 0 {
        idct::idct_dc_add(coeffs[0], dst, pos, stride);
        coeffs[0] = 0;
    }
}

/// Runs the inverse WHT of the Y2 block into the luma DCs.
fn apply_y2(coeffs: &mut [i16; 400]) {
    let mut y2 = [0i16; 16];
    y2.copy_from_slice(&coeffs[384..400]);
    coeffs[384..400].fill(0);
    idct::inverse_wht(&y2, &mut coeffs[..256]);
}

#[allow(clippy::too_many_arguments)]
fn recon_intra(
    cur: &mut FrameBuf,
    mb: &MbInfo,
    mbx: usize,
    mby: usize,
    mb_cols: usize,
    coeffs: &mut [i16; 400],
    eobs: &[u8; 25],
    has_y2: bool,
) {
    // Luma.
    let mut ws = [0u8; LUMA_WS_SIZE];
    let st = LUMA_WS_STRIDE;
    predict::fill_ws_border(
        &mut ws,
        st,
        &cur.y.data,
        cur.y.w,
        16,
        mbx,
        mby,
        true,
        mbx + 1 == mb_cols,
    );
    if mb.y_mode == B_PRED {
        // Subblocks on the right use the macroblock's above-right pixels.
        let (top, rest) = ws.split_at_mut(st);
        for k in 1..4 {
            rest[(4 * k - 1) * st + 17..(4 * k - 1) * st + 21].copy_from_slice(&top[17..21]);
        }
        for b in 0..16 {
            let pos = (1 + (b >> 2) * 4) * st + 1 + (b & 3) * 4;
            predict::predict_subblock(&mut ws, st, pos, mb.bmodes[b]);
            add_residual(&mut coeffs[b * 16..b * 16 + 16], eobs[b], &mut ws, pos, st);
        }
    } else {
        predict::predict_block(&mut ws, st, 16, mb.y_mode, mby > 0, mbx > 0);
        if has_y2 && eobs_any(eobs) {
            apply_y2(coeffs);
        }
        for b in 0..16 {
            let pos = (1 + (b >> 2) * 4) * st + 1 + (b & 3) * 4;
            add_residual(&mut coeffs[b * 16..b * 16 + 16], eobs[b], &mut ws, pos, st);
        }
    }
    predict::store_ws(&ws, st, &mut cur.y.data, cur.y.w, 16, mbx, mby);

    // Chroma.
    for (plane, first) in [(&mut cur.u, 16usize), (&mut cur.v, 20usize)] {
        let mut ws = [0u8; CHROMA_WS_SIZE];
        let st = CHROMA_WS_STRIDE;
        predict::fill_ws_border(&mut ws, st, &plane.data, plane.w, 8, mbx, mby, false, false);
        predict::predict_block(&mut ws, st, 8, mb.uv_mode, mby > 0, mbx > 0);
        for j in 0..4 {
            let b = first + j;
            let pos = (1 + (j >> 1) * 4) * st + 1 + (j & 1) * 4;
            add_residual(&mut coeffs[b * 16..b * 16 + 16], eobs[b], &mut ws, pos, st);
        }
        predict::store_ws(&ws, st, &mut plane.data, plane.w, 8, mbx, mby);
    }
}

/// Whether the macroblock had tokens at all (so the Y2 block may be non-zero).
fn eobs_any(eobs: &[u8; 25]) -> bool {
    eobs[24] > 0
}

/// Motion compensation for one inter macroblock (luma and chroma).
#[allow(clippy::too_many_arguments)]
fn predict_inter(
    cur: &mut FrameBuf,
    refb: &FrameBuf,
    mb: &MbInfo,
    x: usize,
    y: usize,
    filters: &[predict::Filter; 8],
    bilinear: bool,
    full_pixel: bool,
) {
    let split = mb.y_mode == SPLITMV;
    // Luma.
    {
        let refp = RefPlane {
            data: &refb.y.data,
            w: refb.y.w,
            h: refb.y.h,
        };
        let s = cur.y.w;
        if !split {
            predict::inter_predict(
                &mut cur.y.data,
                y * s + x,
                s,
                &refp,
                x as i32,
                y as i32,
                16,
                16,
                mb.mv.x as i32,
                mb.mv.y as i32,
                filters,
                bilinear,
            );
        } else {
            for (b, mv) in mb.mvs.iter().enumerate() {
                let bx = x + (b & 3) * 4;
                let by = y + (b >> 2) * 4;
                predict::inter_predict(
                    &mut cur.y.data,
                    by * s + bx,
                    s,
                    &refp,
                    bx as i32,
                    by as i32,
                    4,
                    4,
                    mv.x as i32,
                    mv.y as i32,
                    filters,
                    bilinear,
                );
            }
        }
    }

    let cmv = chroma_mvs(mb, full_pixel);
    let cx0 = x / 2;
    let cy0 = y / 2;
    for (plane, refplane) in [(&mut cur.u, &refb.u), (&mut cur.v, &refb.v)] {
        let refp = RefPlane {
            data: &refplane.data,
            w: refplane.w,
            h: refplane.h,
        };
        let s = plane.w;
        if !split {
            predict::inter_predict(
                &mut plane.data,
                cy0 * s + cx0,
                s,
                &refp,
                cx0 as i32,
                cy0 as i32,
                8,
                8,
                cmv[0].0,
                cmv[0].1,
                filters,
                bilinear,
            );
        } else {
            for (j, &(mx, my)) in cmv.iter().enumerate() {
                let bx = cx0 + (j & 1) * 4;
                let by = cy0 + (j >> 1) * 4;
                predict::inter_predict(
                    &mut plane.data,
                    by * s + bx,
                    s,
                    &refp,
                    bx as i32,
                    by as i32,
                    4,
                    4,
                    mx,
                    my,
                    filters,
                    bilinear,
                );
            }
        }
    }
}

/// Adds an inter macroblock's residual to its prediction.
fn add_inter_residual(
    cur: &mut FrameBuf,
    x: usize,
    y: usize,
    coeffs: &mut [i16; 400],
    eobs: &[u8; 25],
    has_y2: bool,
) {
    if has_y2 && eobs_any(eobs) {
        apply_y2(coeffs);
    }
    let s = cur.y.w;
    for b in 0..16 {
        let pos = (y + (b >> 2) * 4) * s + x + (b & 3) * 4;
        add_residual(
            &mut coeffs[b * 16..b * 16 + 16],
            eobs[b],
            &mut cur.y.data,
            pos,
            s,
        );
    }
    let (cx0, cy0) = (x / 2, y / 2);
    for (plane, first) in [(&mut cur.u, 16usize), (&mut cur.v, 20usize)] {
        let s = plane.w;
        for j in 0..4 {
            let b = first + j;
            let pos = (cy0 + (j >> 1) * 4) * s + cx0 + (j & 1) * 4;
            add_residual(
                &mut coeffs[b * 16..b * 16 + 16],
                eobs[b],
                &mut plane.data,
                pos,
                s,
            );
        }
    }
}

pub fn chroma_mvs(mb: &MbInfo, full_pixel: bool) -> [(i32, i32); 4] {
    let split = mb.y_mode == SPLITMV;
    // Chroma motion vectors (Section 17.4 of the reference decoder).
    let mut cmv = [(0i32, 0i32); 4];
    if !split {
        let cx = mb.mv.x as i32;
        let cy = mb.mv.y as i32;
        // Round half away from zero; the luma value is even, so this is exact.
        let mut c = ((cx + 1 + (cx >> 31) * 2) / 2, (cy + 1 + (cy >> 31) * 2) / 2);
        if full_pixel {
            c = (c.0 & !7, c.1 & !7);
        }
        cmv = [c; 4];
    } else {
        for (j, c) in cmv.iter_mut().enumerate() {
            let b = (j >> 1) * 8 + (j & 1) * 2;
            let mut sx = 0i32;
            let mut sy = 0i32;
            for k in [b, b + 1, b + 4, b + 5] {
                sx += mb.mvs[k].x as i32;
                sy += mb.mvs[k].y as i32;
            }
            let round = |t: i32| if t < 0 { (t - 4) / 8 } else { (t + 4) / 8 };
            let mut v = (round(sx), round(sy));
            if full_pixel {
                v = (v.0 & !7, v.1 & !7);
            }
            *c = v;
        }
    }
    cmv
}
