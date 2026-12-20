//! VP9 §6.2. Only feature data and loop filter deltas survive a frame.
//! A failed header or tile leaves those persistent values untouched.
use std::{num::NonZeroU32, sync::Arc};

use wire_codec::{BitCursor, WireCodecError};

use crate::header::{
    CodedFrame, Vp9ColorConfig, Vp9FrameHeader, Vp9FrameHeaderKind,
    read_frame_and_render_size_cursor, read_render_size,
};

use super::{
    DecodeError, Frame,
    syntax::Syntax,
    tables::{AC_QLOOKUP, DC_QLOOKUP},
};

#[derive(Clone, Copy, Default)]
pub(super) struct Features {
    absolute: bool,
    entries: [[Option<i16>; 4]; 8],
}

impl Features {
    fn adjust(&self, segment: usize, feature: usize, base: u8, max: i16) -> u8 {
        let Some(delta) = self.entries[segment][feature] else {
            return base;
        };
        let initial = if self.absolute { 0 } else { i16::from(base) };
        (initial + delta).clamp(0, max) as u8
    }

    pub fn reference(&self, segment: u8) -> Option<u8> {
        self.entries[usize::from(segment)][2].map(|r| r as u8)
    }

    pub fn skip(&self, segment: u8) -> bool {
        self.entries[usize::from(segment)][3].is_some()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Settings {
    ref_deltas: [i8; 4],
    mode_deltas: [i8; 2],
    features: Features,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ref_deltas: [1, 0, -1, -1],
            mode_deltas: [0; 2],
            features: Features::default(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Filter {
    pub level: u8,
    pub sharpness: u8,
    pub deltas_enabled: bool,
    pub ref_deltas: [i8; 4],
    pub mode_deltas: [i8; 2],
    pub segment_levels: [u8; 8],
}

#[derive(Default)]
pub(super) struct Segmentation {
    pub enabled: bool,
    pub update: bool,
    pub tree: [u8; 7],
    pub temporal: Option<[u8; 3]>,
    pub features: Features,
}

pub(super) type Dequant = [[[i32; 2]; 2]; 8];

pub(super) struct Header {
    pub summary: Vp9FrameHeader,
    pub width: usize,
    pub height: usize,
    pub color: Vp9ColorConfig,
    pub intra: bool,
    pub resilient: bool,
    pub ref_frame_idx: [u8; 3],
    pub sign_bias: [bool; 4],
    pub high_precision: bool,
    pub interpolation: Option<u8>,
    pub parallel: bool,
    pub refresh_context: bool,
    pub context: usize,
    pub reset_mask: u8,
    pub filter: Filter,
    pub segmentation: Segmentation,
    pub lossless: bool,
    pub quantizers: [u8; 8],
    pub dequant: Dequant,
    pub tile_cols_log2: usize,
    pub tile_rows_log2: usize,
    pub compressed_size: usize,
}

impl Header {
    pub fn read(
        start: CodedFrame,
        b: &mut impl BitCursor,
        frames: &[Option<Arc<Frame>>; 8],
        settings: &mut Settings,
    ) -> Result<Self, DecodeError> {
        let f = Syntax::F;
        let (summary, reset) = start.read_summary(b)?;
        if summary.profile.allows_non_420() {
            return Err(DecodeError::UnsupportedProfile(summary.profile));
        }
        let resilient = match summary.kind {
            Vp9FrameHeaderKind::KeyFrame {
                error_resilient_mode,
                ..
            }
            | Vp9FrameHeaderKind::IntraOnly {
                error_resilient_mode,
                ..
            }
            | Vp9FrameHeaderKind::InterFrame {
                error_resilient_mode,
                ..
            } => error_resilient_mode,
            Vp9FrameHeaderKind::ShowExistingFrame { .. } => unreachable!("coded frame"),
        };
        let intra = summary.intra_info().is_some();
        let mut ref_frame_idx = [0; 3];
        let mut sign_bias = [false; 4];
        let mut high_precision = false;
        let mut interpolation = None;
        let (width, height, color) = if let Some(info) = summary.intra_info() {
            (
                info.width.get() as usize,
                info.height.get() as usize,
                info.color_config,
            )
        } else {
            for (i, slot) in ref_frame_idx.iter_mut().enumerate() {
                b.scope_indexed(f.reference, i as u32, |b| {
                    *slot = b.try_map_bits(f.ref_frame_idx, 3, |n| {
                        frames[n as usize]
                            .as_ref()
                            .ok_or(DecodeError::MissingReference(n as u8))?;
                        Ok::<_, DecodeError>(n as u8)
                    })?;
                    sign_bias[i + 1] = b.bit(f.ref_frame_sign_bias)?;
                    Ok::<_, DecodeError>(())
                })?;
            }
            let refs = ref_frame_idx.map(|slot| frames[usize::from(slot)].as_deref().unwrap());
            let color = refs[0].color;
            if refs.iter().any(|r| r.color != color)
                || summary.profile.is_high_bit_depth() != (color.bit_depth.as_u8() > 8)
            {
                return Err(DecodeError::ReferenceFormat);
            }
            let (w, h) = inter_size(b, refs)?;
            if !refs.iter().any(|r| r.can_predict(w, h)) {
                return Err(DecodeError::Scale);
            }
            high_precision = b.bit(f.allow_high_precision_mv)?;
            if !b.bit(f.is_filter_switchable)? {
                interpolation =
                    Some([1, 0, 2, 3][usize::from(b.u8_bits(f.raw_interpolation_filter, 2)?)]);
            }
            (w, h, color)
        };
        // Bound the padded candidate and every retained reference before
        // allocating planes, per-block modes or inspection samples.
        let sb_cols = width.div_ceil(64);
        let sb_rows = height.div_ceil(64);
        if sb_cols * sb_rows > 128 * 68 {
            return Err(DecodeError::Dimensions { width, height });
        }
        let refresh_context = !resilient && b.bit(f.refresh_frame_context)?;
        let parallel = resilient || b.bit(f.frame_parallel_decoding_mode)?;
        let mut context = usize::from(b.u8_bits(f.frame_context_idx, 2)?);
        let mut reset_mask = 0;
        if intra || resilient {
            *settings = Settings::default();
            if summary.is_keyframe() || resilient || reset == 3 {
                reset_mask = 0x0f;
            } else if reset == 2 {
                reset_mask = 1 << context;
            }
            context = 0;
        }
        let mut filter = b.scope(f.loop_filter_params, |b| settings.read_filter(b))?;
        let [base, y_dc, uv_dc, uv_ac] = b.scope(f.quantization_params, quantization)?;
        let lossless = [base, y_dc, uv_dc, uv_ac] == [0; 4];
        let segmentation = b.scope(f.segmentation_params, |b| settings.read_segments(b))?;
        let features = segmentation.features;
        filter.segment_levels = std::array::from_fn(|i| features.adjust(i, 1, filter.level, 63));
        let quantizers = std::array::from_fn(|i| features.adjust(i, 0, base as u8, 255));
        let row = usize::from((color.bit_depth.as_u8() - 8) / 2);
        let dequant = quantizers.map(|q| {
            let index = |delta: i16| (i16::from(q) + delta).clamp(0, 255) as usize;
            [
                [DC_QLOOKUP[row][index(y_dc)], AC_QLOOKUP[row][index(0)]],
                [DC_QLOOKUP[row][index(uv_dc)], AC_QLOOKUP[row][index(uv_ac)]],
            ]
        });
        let (tile_cols_log2, tile_rows_log2) = b.scope(f.tile_info, |b| tile_layout(b, sb_cols))?;
        let compressed_size = b.try_map_bits(f.header_size_in_bytes, 16, |len| {
            if len == 0 {
                return Err(DecodeError::EmptyHeader);
            }
            Ok(len as u16)
        })? as usize;
        while !b.is_byte_aligned() {
            b.try_map_bit(f.zero_bit, |bit| {
                if bit {
                    Err(DecodeError::Padding)
                } else {
                    Ok(bit)
                }
            })?;
        }
        Ok(Self {
            summary,
            width,
            height,
            color,
            intra,
            resilient,
            ref_frame_idx,
            sign_bias,
            high_precision,
            interpolation,
            parallel,
            refresh_context,
            context,
            reset_mask,
            filter,
            segmentation,
            lossless,
            quantizers,
            dequant,
            tile_cols_log2,
            tile_rows_log2,
            compressed_size,
        })
    }
}

fn inter_size(b: &mut impl BitCursor, refs: [&Frame; 3]) -> Result<(usize, usize), DecodeError> {
    for frame in refs {
        if b.bit(Syntax::F.found_ref)? {
            let w = NonZeroU32::new(frame.width as u32).unwrap();
            let h = NonZeroU32::new(frame.height as u32).unwrap();
            read_render_size(b, w, h)?;
            return Ok((frame.width, frame.height));
        }
    }
    let (w, h, _, _) = read_frame_and_render_size_cursor(b)?;
    Ok((w.get() as usize, h.get() as usize))
}

fn tile_layout(b: &mut impl BitCursor, columns: usize) -> Result<(usize, usize), WireCodecError> {
    let f = Syntax::F;
    let mut cols = 0;
    while (64 << cols) < columns {
        cols += 1;
    }
    while (columns >> (cols + 1)) >= 4 && b.bit(f.increment_tile_cols_log2)? {
        cols += 1;
    }
    let rows = if b.bit(f.tile_rows_log2)? {
        1 + usize::from(b.bit(f.increment_tile_rows_log2)?)
    } else {
        0
    };
    Ok((cols, rows))
}

fn signed(b: &mut impl BitCursor, bits: u32) -> Result<i8, WireCodecError> {
    let magnitude = b.u8_bits(Syntax::F.magnitude, bits)? as i8;
    Ok(if b.bit(Syntax::F.sign)? {
        -magnitude
    } else {
        magnitude
    })
}

fn quantization(b: &mut impl BitCursor) -> Result<[i16; 4], WireCodecError> {
    let f = Syntax::F;
    let mut values = [0; 4];
    values[0] = i16::from(b.u8_bits(f.base_q_idx, 8)?);
    for (dst, scope) in
        values[1..]
            .iter_mut()
            .zip([f.delta_q_y_dc, f.delta_q_uv_dc, f.delta_q_uv_ac])
    {
        *dst = b.scope(scope, |b| {
            if b.bit(f.delta_coded)? {
                signed(b, 4).map(i16::from)
            } else {
                Ok(0)
            }
        })?;
    }
    Ok(values)
}

impl Settings {
    fn read_filter(&mut self, b: &mut impl BitCursor) -> Result<Filter, WireCodecError> {
        let f = Syntax::F;
        let level = b.u8_bits(f.loop_filter_level, 6)?;
        let sharpness = b.u8_bits(f.loop_filter_sharpness, 3)?;
        let deltas_enabled = b.bit(f.loop_filter_delta_enabled)?;
        if deltas_enabled && b.bit(f.loop_filter_delta_update)? {
            for (scope, flag, deltas) in [
                (f.ref_delta, f.update_ref_delta, &mut self.ref_deltas[..]),
                (f.mode_delta, f.update_mode_delta, &mut self.mode_deltas[..]),
            ] {
                for (i, dst) in deltas.iter_mut().enumerate() {
                    b.scope_indexed(scope, i as u32, |b| {
                        if b.bit(flag)? {
                            *dst = signed(b, 6)?;
                        }
                        Ok::<_, WireCodecError>(())
                    })?;
                }
            }
        }
        Ok(Filter {
            level,
            sharpness,
            deltas_enabled,
            ref_deltas: self.ref_deltas,
            mode_deltas: self.mode_deltas,
            segment_levels: [level; 8],
        })
    }

    fn read_segments(&mut self, b: &mut impl BitCursor) -> Result<Segmentation, WireCodecError> {
        let f = Syntax::F;
        if !b.bit(f.segmentation_enabled)? {
            return Ok(Segmentation::default());
        }
        let update = b.bit(f.segmentation_update_map)?;
        let mut tree = [255; 7];
        let mut temporal = None;
        if update {
            for (i, dst) in tree.iter_mut().enumerate() {
                *dst = b.scope_indexed(f.tree_prob, i as u32, prob)?;
            }
            if b.bit(f.segmentation_temporal_update)? {
                let mut probs = [255; 3];
                for (i, dst) in probs.iter_mut().enumerate() {
                    *dst = b.scope_indexed(f.pred_prob, i as u32, prob)?;
                }
                temporal = Some(probs);
            }
        }
        if b.bit(f.segmentation_update_data)? {
            self.features.absolute = b.bit(f.segmentation_abs_or_delta_update)?;
            for (i, row) in self.features.entries.iter_mut().enumerate() {
                b.scope_indexed(f.segment, i as u32, |b| {
                    for (j, dst) in row.iter_mut().enumerate() {
                        *dst = b.scope_indexed(f.feature, j as u32, |b| {
                            if !b.bit(f.feature_enabled)? {
                                return Ok::<_, WireCodecError>(None);
                            }
                            let bits = [8, 6, 2, 0][j];
                            let n = if bits == 0 {
                                0
                            } else {
                                i16::from(b.u8_bits(f.feature_value, bits)?)
                            };
                            Ok(Some(if j < 2 && b.bit(f.feature_sign)? {
                                -n
                            } else {
                                n
                            }))
                        })?;
                    }
                    Ok::<_, WireCodecError>(())
                })?;
            }
        }
        Ok(Segmentation {
            enabled: true,
            update,
            tree,
            temporal,
            features: self.features,
        })
    }
}

fn prob(b: &mut impl BitCursor) -> Result<u8, WireCodecError> {
    if b.bit(Syntax::F.prob_coded)? {
        b.u8_bits(Syntax::F.prob, 8)
    } else {
        Ok(255)
    }
}
