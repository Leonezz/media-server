//! Stateful AV1 uncompressed headers and tile groups (AV1 §§5.9–5.11).
//!
//! A header borrows the eight *committed* reference slots. Reading it does
//! not change them. The decoder applies invalidations and refreshes only
//! after the final tile of the frame has succeeded.

use std::ops::Range;

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecodeWith, WireInspectWith,
    WireSchema,
};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    frame::{
        Av1FrameAction, Av1FrameContext, Av1FrameHeaderPrefix, Av1FrameType, PrefixFlags,
        trailing_bytes,
    },
    obu::{Av1ObuExtensionHeader, Av1ObuType, trailing_bits},
    seq::Av1SequenceHeader,
};

mod grain;
mod motion;
mod params;
mod references;
#[cfg(test)]
pub(crate) mod tests;
mod tiles;

use references::{ReferenceMap, Size};
pub use tiles::read_tile_group;

/// Signed relative order in the sequence's finite ring (§5.9.3).
pub(crate) fn relative_dist(a: u8, b: u8, bits: u8) -> i32 {
    if !(1..=8).contains(&bits) {
        return 0;
    }
    let half = 1i32 << (bits - 1);
    let diff = i32::from(a) - i32::from(b);
    (diff & (half - 1)) - (diff & half)
}

fn invalid(field: &'static str, reason: &'static str) -> Av1CodecError {
    Av1CodecError::InvalidFrameHeader { field, reason }
}

/// A standalone frame header ends with a trailing one followed by zeros.
/// Retain the byte containing that bit and discard whole padding bytes.
pub fn frame_header_content(bytes: &[u8]) -> Av1CodecResult<&[u8]> {
    let end = bytes
        .iter()
        .rposition(|&value| value != 0)
        .ok_or_else(|| invalid("frame_header_copy", "empty frame header"))?;
    Ok(&bytes[..=end])
}

/// AV1 §6.8.1 requires each redundant frame header to carry the original
/// header bits. The amount of whole-byte zero padding can differ.
pub fn validate_header_copy(original: &[u8], copy: &[u8]) -> Av1CodecResult<()> {
    if frame_header_content(original)? == frame_header_content(copy)? {
        return Ok(());
    }
    Err(invalid(
        "frame_header_copy",
        "expected a nonempty copy of the current frame header",
    ))
}

/// AV1 §5.9.4. Frame IDs wrap at the signalled width and the oldest
/// reference exactly one window behind the current frame is still valid.
pub fn frame_id_expired(
    sequence: &Av1SequenceHeader,
    current: Option<u16>,
    saved: Option<u16>,
) -> bool {
    let (Some(lengths), Some(current)) = (sequence.tools.frame_id_lengths, current) else {
        return false;
    };
    let bits = u32::from(lengths.delta) + u32::from(lengths.additional);
    if bits > 16 || lengths.additional == 0 || lengths.delta < 2 {
        return true;
    }
    let mask = (1u32 << bits) - 1;
    saved.is_none_or(|old| (u32::from(current.wrapping_sub(old)) & mask) > 1u32 << lengths.delta)
}

pub(crate) fn inverse_recenter(r: u32, v: u32) -> u32 {
    if v > 2 * r {
        v
    } else if v & 1 == 1 {
        r - v.div_ceil(2)
    } else {
        r + v / 2
    }
}

fn byte_alignment<C: BitCursor>(b: &mut C) -> Av1CodecResult<()> {
    let mut index = 0;
    while !b.is_byte_aligned() {
        b.scope_indexed(FrameSyntax::F.alignment, index, |b| {
            b.try_map_bit(FrameSyntax::F.zero_bit, |v| {
                (!v).then_some(v)
                    .ok_or(Av1CodecError::InvalidTrailingBits { field: "zero_bit" })
            })
        })?;
        index += 1;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct HeaderContext<'a> {
    pub sequence: &'a Av1SequenceHeader,
    pub obu_type: Av1ObuType,
    pub extension: Option<Av1ObuExtensionHeader>,
    pub references: [Option<&'a FrameHeader>; 8],
    /// Last committed current_frame_id, including pictures that refreshed no
    /// slots. None at a sequence start or when frame IDs are disabled.
    pub previous_frame_id: Option<u16>,
}

// SWITCHABLE is inferred from is_filter_switchable, never a coded filter.
// The block symbol uses the same assignments (§6.10.22).
wire_codec::value_table! {
    pub(crate) InterpolationFilter, "av1.interpolation_filter", media_standards::AV1, "6.8.9",
    [
        (Exact(0), Assigned, "EIGHTTAP", "Regular eight-tap interpolation."),
        (Exact(1), Assigned, "EIGHTTAP_SMOOTH", "Smooth eight-tap interpolation."),
        (Exact(2), Assigned, "EIGHTTAP_SHARP", "Sharp eight-tap interpolation."),
        (Exact(3), Assigned, "BILINEAR", "Bilinear interpolation."),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av1_frame_header", spec = media_standards::AV1, syntax = "5.9")]
#[wire_scope(
    uncompressed_header,
    doc = "Uncompressed frame header with byte alignment in a frame OBU or a stop bit and zero padding in a standalone frame header OBU."
)]
#[wire_scope(
    alignment,
    doc = "Zero-padding bit scope indexed sequentially from 0 while advancing to the next byte boundary."
)]
#[wire_transient(
    zero_bit,
    domain = Reserved,
    doc = "Zero bit padding the frame header to a byte boundary."
)]
#[wire_scope(
    frame_references,
    doc = "Inter-frame reference slot assignments and optional delta frame ID checks, omitted on intra frames."
)]
#[wire_scope(
    frame_size,
    doc = "Coded, upscaled, and render dimensions together with optional super-resolution scaling."
)]
#[wire_transient(
    allow_intrabc,
    domain = Flag,
    doc = "Enables intra block copy on intra frames without super-resolution, which disables in-loop filters and delta loop-filter coding."
)]
#[wire_transient(
    allow_high_precision_mv,
    domain = Flag,
    doc = "Enables eighth-pel motion vector precision and higher-precision global translation parameters on inter frames when integer MVs are not forced."
)]
#[wire_transient(
    is_filter_switchable,
    domain = Flag,
    doc = "Selects per-block switchable interpolation filtering on inter frames. When zero, a fixed 2-bit interpolation_filter follows."
)]
#[wire_transient(
    interpolation_filter,
    values = InterpolationFilter,
    doc = "Raw 2-bit frame-wide sub-pixel interpolation filter selection when is_filter_switchable is zero."
)]
#[wire_transient(
    is_motion_mode_switchable,
    domain = Flag,
    doc = "Enables per-block motion mode selection beyond simple translation on inter frames."
)]
#[wire_transient(
    use_ref_frame_mvs,
    domain = Flag,
    doc = "Enables temporal motion vector prediction from reference frames on non-error-resilient inter frames."
)]
#[wire_transient(
    disable_frame_end_update_cdf,
    domain = Flag,
    doc = "Prevents the context-update tile from saving adapted CDF tables at the end of the frame."
)]
#[wire_scope(
    tile_info,
    doc = "Tile grid spacing, superblock-based column and row boundaries, context-update tile ID, and tile size width."
)]
#[wire_scope(
    quantization_params,
    doc = "Base quantizer index, per-plane DC/AC quantizer deltas, and optional quantization matrix levels."
)]
#[wire_scope(
    segmentation_params,
    doc = "Per-segment map update flags and optional feature enables and values for up to eight segments."
)]
#[wire_transient(
    delta_q_present,
    domain = Flag,
    doc = "Enables per-superblock quantizer deltas and gates their resolution and the loop-filter delta syntax."
)]
#[wire_transient(
    delta_q_res,
    domain = Numeric,
    doc = "Raw 2-bit left-shift exponent scaling superblock quantizer deltas when delta_q_present is set."
)]
#[wire_transient(
    delta_lf_present,
    domain = Flag,
    doc = "Signals superblock-level loop-filter delta coding when delta_q_present is set and allow_intrabc is clear."
)]
#[wire_transient(
    delta_lf_res,
    domain = Numeric,
    doc = "Raw 2-bit left-shift exponent scaling superblock loop-filter deltas when delta_lf_present is set."
)]
#[wire_transient(
    delta_lf_multi,
    domain = Flag,
    doc = "Signals separate loop-filter deltas for the luma directions and any chroma planes. A clear bit uses one shared delta."
)]
#[wire_computed(
    coded_lossless,
    domain = Flag,
    doc = "True when every segment has quantizer index zero and all plane quantizer deltas are zero."
)]
#[wire_computed(
    all_lossless,
    domain = Flag,
    doc = "True when coded_lossless holds and the coded and upscaled widths match."
)]
#[wire_scope(
    loop_filter_params,
    doc = "Deblocking filter levels, sharpness, and optional reference and mode deltas, omitted when coded lossless or intraBC is active."
)]
#[wire_scope(
    cdef_params,
    doc = "Constrained directional enhancement filter damping and per-preset strengths, omitted when disabled, coded lossless, or intraBC is active."
)]
#[wire_scope(
    lr_params,
    doc = "Loop restoration filter types per plane and restoration unit sizing, omitted when disabled, all lossless, or intraBC is active."
)]
#[wire_transient(
    tx_mode_select,
    domain = Flag,
    doc = "Allows per-block transform size selection. A clear bit uses the largest allowed size for frames with lossy coding."
)]
#[wire_transient(
    reference_select,
    domain = Flag,
    doc = "Enables compound inter prediction using two reference frames and gates skip_mode_present on inter frames."
)]
#[wire_transient(
    skip_mode_present,
    domain = Flag,
    doc = "Enables compound skip-mode signaling in tiles when reference_select is set and a valid reference pair is derived from order hints."
)]
#[wire_transient(
    allow_warped_motion,
    domain = Flag,
    doc = "Enables local warped-motion prediction on non-error-resilient inter frames when allowed by the sequence."
)]
#[wire_transient(
    reduced_tx_set,
    domain = Flag,
    doc = "Restricts coded blocks to the reduced set of transform types."
)]
#[wire_scope(
    global_motion_params,
    doc = "Per-reference global motion model types and sub-exponentially coded parameters, omitted on intra frames."
)]
#[wire_scope(
    film_grain_params,
    doc = "Display-only film grain synthesis model or reference inheritance, present when sequence grain is enabled on shown or showable frames."
)]
pub enum FrameSyntax {
    ShowExisting {
        slot: u8,
        display_frame_id: Option<u16>,
    },
    Coded(Box<FrameHeader>),
}

impl WireDecodeWith<HeaderContext<'_>> for FrameSyntax {
    type Error = Av1CodecError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: HeaderContext<'_>,
    ) -> Av1CodecResult<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<HeaderContext<'_>> for FrameSyntax {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: HeaderContext<'_>) -> Av1CodecResult<Self> {
        if !matches!(ctx.obu_type, Av1ObuType::Frame | Av1ObuType::FrameHeader) {
            return Err(Av1CodecError::UnexpectedObuType {
                expected: Av1ObuType::FrameHeader,
                actual: ctx.obu_type,
            });
        }
        // Bounded lookahead independent of coded tile size. Even 32 timing
        // entries, two explicit 64-entry tile axes, eight segments, seven
        // affine models and full grain curves fit in this window.
        let syntax = c.msb_prefix::<2048, _, _, _, _>(Self::F.uncompressed_header, |b| {
            let result = Self::read(b, ctx)?;
            if ctx.obu_type == Av1ObuType::Frame {
                byte_alignment(b)?;
            } else if matches!(result, Self::Coded(_)) {
                let f = &Av1FrameHeaderPrefix::F;
                trailing_bits(b, f.trailing_one_bit, f.trailing_zero_bit)?;
            }
            Ok::<_, Av1CodecError>(result)
        })?;
        if ctx.obu_type == Av1ObuType::FrameHeader {
            trailing_bytes(c)?;
        }
        Ok(syntax)
    }
}

impl FrameSyntax {
    fn read<C: BitCursor>(b: &mut C, mut ctx: HeaderContext<'_>) -> Av1CodecResult<Self> {
        let seq = ctx.sequence;
        let tools = &seq.tools;
        let prefix_ctx = Av1FrameContext {
            sequence: seq,
            obu_type: ctx.obu_type,
            extension: ctx.extension,
        };
        let mut flags = PrefixFlags::default();
        let prefix =
            Av1FrameHeaderPrefix::decode_bits(b, prefix_ctx, ctx.previous_frame_id, &mut flags)?;
        let pf = &Av1FrameHeaderPrefix::F;
        let Av1FrameAction::Coded {
            kind,
            show_frame,
            showable_frame,
            error_resilient_mode,
            current_frame_id,
            order_hint,
            refresh_frame_flags,
            ref_order_hints,
        } = prefix.action
        else {
            let Av1FrameAction::ShowExisting {
                slot,
                display_frame_id,
            } = prefix.action
            else {
                unreachable!()
            };
            let reference = ctx
                .reference(slot)
                .map_err(|e| b.field_error(pf.frame_to_show_map_idx, e))?;
            if !reference.showable_frame {
                return Err(b.field_error(
                    pf.frame_to_show_map_idx,
                    invalid("frame_to_show_map_idx", "reference is not showable"),
                ));
            }
            if display_frame_id != reference.current_frame_id {
                return Err(b.field_error(
                    pf.display_frame_id,
                    invalid("display_frame_id", "reference frame ID mismatch"),
                ));
            }
            return Ok(Self::ShowExisting {
                slot,
                display_frame_id,
            });
        };
        if kind == Av1FrameType::IntraOnly && refresh_frame_flags == 0xff {
            return Err(b.field_error(
                pf.refresh_frame_flags,
                invalid(
                    "refresh_frame_flags",
                    "an intra-only frame cannot refresh all slots",
                ),
            ));
        }
        if seq.still_picture && (kind != Av1FrameType::Key || !show_frame) {
            return Err(b.field_error(
                pf.frame_type,
                invalid("frame_type", "still picture requires a shown key frame"),
            ));
        }
        let order_hint = order_hint.unwrap_or(0);
        let invalidated_slots = ctx.invalidate(
            kind == Av1FrameType::Key && show_frame,
            current_frame_id,
            ref_order_hints,
        );
        let f = &Self::F;
        let intra = matches!(kind, Av1FrameType::Key | Av1FrameType::IntraOnly);
        let refs = if intra {
            ReferenceMap {
                slots: [0; 7],
                hints: [0; 7],
            }
        } else {
            b.scope(f.frame_references, |b| {
                ReferenceMap::read(b, &ctx, current_frame_id, order_hint)
            })?
        };
        let size = b.scope(f.frame_size, |b| {
            Size::read(
                b,
                &ctx,
                (!intra).then_some(&refs),
                flags.frame_size_override_flag,
                error_resilient_mode,
            )
        })?;
        let allow_intrabc = intra
            && flags.allow_screen_content_tools
            && size.width == size.upscaled_width
            && b.bit(f.allow_intrabc)?;
        let allow_high_precision_mv =
            !intra && !flags.force_integer_mv && b.bit(f.allow_high_precision_mv)?;
        let interpolation_filter = if intra || b.bit(f.is_filter_switchable)? {
            4
        } else {
            b.u8_bits(f.interpolation_filter, 2)?
        };
        let is_motion_mode_switchable = !intra && b.bit(f.is_motion_mode_switchable)?;
        let use_ref_frame_mvs = !intra
            && !error_resilient_mode
            && tools.enable_ref_frame_mvs
            && b.bit(f.use_ref_frame_mvs)?;
        let disable_frame_end_update_cdf = seq.reduced_still_picture_header
            || flags.disable_cdf_update
            || b.bit(f.disable_frame_end_update_cdf)?;
        let primary = refs
            .slots
            .get(flags.primary_ref_frame as usize)
            .map(|&slot| ctx.reference(slot))
            .transpose()?;
        let mi_cols = size.width.div_ceil(8) * 2;
        let mi_rows = size.height.div_ceil(8) * 2;
        let tile_info = b.scope(f.tile_info, |b| {
            TileInfo::read(b, mi_cols, mi_rows, tools.use_128x128_superblock)
        })?;
        let quant = b.scope(f.quantization_params, |b| {
            Quantization::read(b, &seq.color_config)
        })?;
        let segmentation = b.scope(f.segmentation_params, |b| Segmentation::read(b, primary))?;
        let delta_q_present = quant.base_q_idx > 0 && b.bit(f.delta_q_present)?;
        let delta_q_res = if delta_q_present {
            b.u8_bits(f.delta_q_res, 2)?
        } else {
            0
        };
        let delta_lf_present = delta_q_present && !allow_intrabc && b.bit(f.delta_lf_present)?;
        let delta_lf_res = if delta_lf_present {
            b.u8_bits(f.delta_lf_res, 2)?
        } else {
            0
        };
        let delta_lf_multi = delta_lf_present && b.bit(f.delta_lf_multi)?;
        let lossless = quant.lossless(&segmentation);
        let coded_lossless = lossless.iter().all(|&v| v);
        let all_lossless = coded_lossless && size.width == size.upscaled_width;
        b.computed(f.coded_lossless, || {
            (SyntaxValue::Bool(coded_lossless), None)
        });
        b.computed(f.all_lossless, || (SyntaxValue::Bool(all_lossless), None));
        let mono = seq.color_config.mono_chrome;
        let loop_filter = if coded_lossless || allow_intrabc {
            LoopFilter::default()
        } else {
            b.scope(f.loop_filter_params, |b| LoopFilter::read(b, mono, primary))?
        };
        let cdef = if !coded_lossless && !allow_intrabc && tools.enable_cdef {
            b.scope(f.cdef_params, |b| Cdef::read(b, mono))?
        } else {
            Cdef {
                damping: 3,
                ..Cdef::default()
            }
        };
        let restoration = if !all_lossless && !allow_intrabc && tools.enable_restoration {
            b.scope(f.lr_params, |b| Restoration::read(b, seq))?
        } else {
            Restoration::default()
        };
        let tx_mode = if coded_lossless {
            0
        } else {
            1 + u8::from(b.bit(f.tx_mode_select)?)
        };
        let reference_select = !intra && b.bit(f.reference_select)?;
        let pair = if reference_select && tools.order_hint_bits != 0 {
            refs.skip_pair(order_hint, tools.order_hint_bits)
        } else {
            None
        };
        let skip_mode_present = pair.is_some() && b.bit(f.skip_mode_present)?;
        let allow_warped_motion = !intra
            && !error_resilient_mode
            && tools.enable_warped_motion
            && b.bit(f.allow_warped_motion)?;
        let reduced_tx_set = b.bit(f.reduced_tx_set)?;
        let global_motion = if intra {
            [GlobalMotion::default(); 7]
        } else {
            b.scope(f.global_motion_params, |b| {
                GlobalMotion::read(b, primary, allow_high_precision_mv)
            })?
        };
        let grain = if seq.film_grain_params_present && (show_frame || showable_frame) {
            b.scope(f.film_grain_params, |b| {
                FilmGrain::read(b, &ctx, kind, &refs)
            })?
        } else {
            None
        };
        Ok(Self::Coded(Box::new(FrameHeader {
            kind,
            show_frame,
            showable_frame,
            frame_presentation_time: prefix.frame_presentation_time,
            error_resilient_mode,
            disable_cdf_update: flags.disable_cdf_update,
            disable_frame_end_update_cdf,
            allow_screen_content_tools: flags.allow_screen_content_tools,
            force_integer_mv: flags.force_integer_mv,
            current_frame_id,
            order_hint,
            primary_ref_frame: flags.primary_ref_frame,
            refresh_frame_flags,
            invalidated_slots,
            ref_frame_idx: refs.slots,
            ref_order_hint: refs.hints,
            upscaled_width: size.upscaled_width,
            width: size.width,
            height: size.height,
            render_width: size.render_width,
            render_height: size.render_height,
            mi_cols,
            mi_rows,
            superres_denom: size.superres_denom,
            allow_intrabc,
            allow_high_precision_mv,
            interpolation_filter,
            is_motion_mode_switchable,
            use_ref_frame_mvs,
            tile_info,
            quant,
            segmentation,
            delta_q_present,
            delta_q_res,
            delta_lf_present,
            delta_lf_res,
            delta_lf_multi,
            lossless,
            coded_lossless,
            all_lossless,
            loop_filter,
            cdef,
            restoration,
            tx_mode,
            reference_select,
            skip_mode_present,
            skip_mode_frame: pair.unwrap_or([0; 2]),
            allow_warped_motion,
            reduced_tx_set,
            global_motion,
            grain,
        })))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameHeader {
    pub kind: Av1FrameType,
    pub show_frame: bool,
    pub showable_frame: bool,
    pub frame_presentation_time: Option<u32>,
    pub error_resilient_mode: bool,
    pub disable_cdf_update: bool,
    pub disable_frame_end_update_cdf: bool,
    pub allow_screen_content_tools: bool,
    pub force_integer_mv: bool,
    pub current_frame_id: Option<u16>,
    pub order_hint: u8,
    /// Logical reference index (0..7), or PRIMARY_REF_NONE (7).
    pub primary_ref_frame: u8,
    pub refresh_frame_flags: u8,
    pub invalidated_slots: u8,
    /// LAST through ALTREF, each mapped to a physical slot.
    pub ref_frame_idx: [u8; 7],
    pub ref_order_hint: [u8; 7],
    pub upscaled_width: usize,
    pub width: usize,
    pub height: usize,
    pub render_width: usize,
    pub render_height: usize,
    pub mi_cols: usize,
    pub mi_rows: usize,
    pub superres_denom: u8,
    pub allow_intrabc: bool,
    pub allow_high_precision_mv: bool,
    pub interpolation_filter: u8,
    pub is_motion_mode_switchable: bool,
    pub use_ref_frame_mvs: bool,
    pub tile_info: TileInfo,
    pub quant: Quantization,
    pub segmentation: Segmentation,
    pub delta_q_present: bool,
    pub delta_q_res: u8,
    pub delta_lf_present: bool,
    pub delta_lf_res: u8,
    pub delta_lf_multi: bool,
    pub lossless: [bool; 8],
    pub coded_lossless: bool,
    pub all_lossless: bool,
    pub loop_filter: LoopFilter,
    pub cdef: Cdef,
    pub restoration: Restoration,
    pub tx_mode: u8,
    pub reference_select: bool,
    pub skip_mode_present: bool,
    /// Logical reference numbers (1..=7), or zeros if skip mode is unavailable.
    pub skip_mode_frame: [u8; 2],
    pub allow_warped_motion: bool,
    pub reduced_tx_set: bool,
    pub global_motion: [GlobalMotion; 7],
    pub grain: Option<FilmGrain>,
}

impl FrameHeader {
    pub fn is_intra(&self) -> bool {
        matches!(self.kind, Av1FrameType::Key | Av1FrameType::IntraOnly)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileInfo {
    /// Half-open boundaries in 4x4 units, with one sentinel on each axis.
    pub mi_col_starts: Vec<usize>,
    pub mi_row_starts: Vec<usize>,
    pub cols_log2: u8,
    pub rows_log2: u8,
    pub context_update_tile_id: usize,
    pub tile_size_bytes: u8,
}

impl TileInfo {
    pub fn cols(&self) -> usize {
        self.mi_col_starts.len().saturating_sub(1)
    }
    pub fn rows(&self) -> usize {
        self.mi_row_starts.len().saturating_sub(1)
    }
    pub fn count(&self) -> usize {
        self.cols() * self.rows()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub index: usize,
    pub row: usize,
    pub col: usize,
    pub mi_row_start: usize,
    pub mi_row_end: usize,
    pub mi_col_start: usize,
    pub mi_col_end: usize,
    /// Bytes relative to the beginning of the group, excluding its size field.
    pub range: Range<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Quantization {
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_u_dc: i8,
    pub delta_q_u_ac: i8,
    pub delta_q_v_dc: i8,
    pub delta_q_v_ac: i8,
    pub using_qmatrix: bool,
    pub qm_y: u8,
    pub qm_u: u8,
    pub qm_v: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Segmentation {
    pub enabled: bool,
    pub update_map: bool,
    pub temporal_update: bool,
    pub update_data: bool,
    pub feature_enabled: [[bool; 8]; 8],
    pub feature_data: [[i16; 8]; 8],
    pub seg_id_pre_skip: bool,
    pub last_active_seg_id: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopFilter {
    pub level: [u8; 4],
    pub sharpness: u8,
    pub delta_enabled: bool,
    pub ref_deltas: [i8; 8],
    pub mode_deltas: [i8; 2],
}

impl Default for LoopFilter {
    fn default() -> Self {
        Self {
            level: [0; 4],
            sharpness: 0,
            delta_enabled: true,
            ref_deltas: [1, 0, 0, 0, -1, 0, -1, -1],
            mode_deltas: [0; 2],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cdef {
    pub bits: u8,
    pub damping: u8,
    pub y_pri_strength: [u8; 8],
    pub y_sec_strength: [u8; 8],
    pub uv_pri_strength: [u8; 8],
    pub uv_sec_strength: [u8; 8],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Restoration {
    pub frame_restoration_type: [u8; 3],
    pub unit_size: [usize; 3],
}

impl Restoration {
    /// Units at the far edge absorb a remainder smaller than half a unit.
    pub fn unit_count(&self, plane: usize, extent: usize) -> usize {
        let size = self.unit_size[plane];
        extent
            .saturating_add(size / 2)
            .checked_div(size)
            .map_or(0, |count| count.max(1))
    }
}

// Keep the reconstruction parameters and the labels for lr_sgr_set in sync.
#[cfg(feature = "decode")]
macro_rules! sgr_sets {
    ($($index:literal => [$wide:literal, $narrow:literal],)+) => {
        /// §7.17.3. Radii are two and one respectively unless the corresponding
        /// epsilon is zero, in which case that pass is disabled.
        pub(crate) const SGR_EPSILON: [[u16; 2]; 16] = [$( [$wide, $narrow], )+];

        wire_codec::value_table! {
            pub(crate) SgrSet, "av1.lr_sgr_set", media_standards::AV1, "7.17.3",
            [
                $( (Exact($index), Assigned, concat!("SGR ", stringify!($index)),
                    concat!("Epsilon values for radii 2 and 1 are ", stringify!($wide),
                        " and ", stringify!($narrow), ". Zero disables that pass.")), )+
            ]
        }
    };
}

#[cfg(feature = "decode")]
sgr_sets! {
    0 => [12, 4],
    1 => [15, 6],
    2 => [18, 8],
    3 => [21, 9],
    4 => [24, 10],
    5 => [29, 11],
    6 => [36, 12],
    7 => [45, 13],
    8 => [56, 14],
    9 => [68, 15],
    10 => [0, 5],
    11 => [0, 8],
    12 => [0, 11],
    13 => [0, 14],
    14 => [30, 0],
    15 => [75, 0],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalMotion {
    pub kind: u8,
    pub params: [i32; 6],
}

impl Default for GlobalMotion {
    fn default() -> Self {
        Self {
            kind: 0,
            params: [0, 0, 1 << 16, 0, 0, 1 << 16],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilmGrain {
    pub seed: u16,
    pub points: [Vec<(u8, u8)>; 3],
    pub chroma_scaling_from_luma: bool,
    pub grain_scaling: u8,
    pub ar_coeff_lag: u8,
    pub ar_coeffs: [Vec<i8>; 3],
    pub ar_coeff_shift: u8,
    pub grain_scale_shift: u8,
    pub mult: [u8; 2],
    pub luma_mult: [u8; 2],
    pub offset: [u16; 2],
    pub overlap_flag: bool,
    pub clip_to_restricted_range: bool,
}
