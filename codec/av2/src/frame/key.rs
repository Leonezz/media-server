//! Coding tools shared by intra, inter and switch pictures (§5.18.2).

use wire_codec::{BitCursor, WireSchema};

use super::{
    Av2Ccso, Av2Cdef, Av2CdefStrength, Av2Gdf, Av2Quantization, Av2Restoration,
    Av2SegmentQuantization, FrameToolsInput,
};
use crate::errors::Av2CodecResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "deblocking_filter_params", spec = media_standards::AV2, syntax = "5.18.5.2", semantics = "6.17.5.2")]
#[wire_scope(filter, doc = "One plane and direction combination.")]
#[wire_scope(delta, doc = "Quantizer adjustment for an enabled direction.")]
#[wire_transient(
    df_delta_q_present,
    doc = "Presence of a coded deblocking filter adjustment."
)]
pub struct Av2Deblocking {
    /// Allow filtering across sub-block edges in an inter frame.
    #[wire(syntax = "5.18.2", semantics = "6.17.2")]
    pub allow_df_sub_pu: bool,
    /// Effective vertical Y, horizontal Y, U and V filter flags.
    pub apply_deblocking_filter: [bool; 4],
    /// Raw coded adjustments before bias removal. None means absent.
    pub df_delta_q: [Option<u8>; 4],
}

impl Av2Deblocking {
    fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
        before_mask: impl FnOnce(&B),
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let chroma = ctx.chroma();
        let width = u32::from(ctx.seq.sequence_filter_config.df_par_bits_minus_2) + 2;
        let allow_df_sub_pu = ctx.is_inter()
            && ctx.seq.sequence_inter_config.enable_df_sub_pu
            && b.bit(f.allow_df_sub_pu)?;
        let inherited = ctx.mfh.and_then(|h| h.mfh_apply_deblocking_filter);
        if inherited.is_some() || ctx.is_switch() {
            before_mask(b);
        }
        let mut filters = [false; 4];
        for i in 0..filters.len() {
            if i == 2 && !(chroma && (filters[0] || filters[1])) {
                break;
            }
            filters[i] = if let Some(enabled) = inherited {
                enabled[i]
            } else {
                b.scope_indexed(f.filter, i as u32, |b| b.bit(f.apply_deblocking_filter))?
            };
        }
        let mut df_delta_q = [None; 4];
        for (i, enabled) in filters.iter().enumerate() {
            if *enabled {
                df_delta_q[i] = b.scope_indexed(f.delta, i as u32, |b| {
                    b.bit(f.df_delta_q_present)?
                        .then(|| b.u8_bits(f.df_delta_q, width))
                        .transpose()
                })?;
            }
        }
        Ok(Self {
            allow_df_sub_pu,
            apply_deblocking_filter: filters,
            df_delta_q,
        })
    }
}

/// Syntax after quantization_params() for a frame with entropy-coded tiles.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_frame_tools", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_transient(
    gdf_frame_enable,
    syntax = "5.18.7.9",
    doc = "Guided detail filtering is present."
)]
#[wire_transient(
    cdef_frame_enable,
    syntax = "5.18.7.10",
    doc = "Directional enhancement filtering is present."
)]
#[wire_transient(
    ccso_frame_flag,
    syntax = "5.18.7.12",
    doc = "Cross-component offset filtering is present."
)]
pub struct Av2FrameTools {
    /// Segment parameters, quantizer matrices, delta-Q, TCQ and parity hiding.
    pub segments: Av2SegmentQuantization,
    /// Deblocking controls, absent on lossless frames.
    pub deblocking: Option<Av2Deblocking>,
    /// Guided detail filter controls.
    pub gdf: Option<Av2Gdf>,
    /// Directional enhancement filter controls.
    pub cdef: Option<Av2Cdef>,
    /// Restoration tools, unit sizes and frame filter banks.
    pub restoration: Option<Av2Restoration>,
    /// Per-plane cross-component sample offsets.
    pub ccso: Option<Av2Ccso>,
    /// Select transform dimensions in the tile.
    #[wire(syntax = "5.18.8.1", semantics = "6.17.8.1")]
    pub tx_mode_select: Option<bool>,
    /// Allow compound reference selection.
    #[wire(syntax = "5.18.8.3", semantics = "6.17.8.3")]
    pub reference_select: bool,
    /// Signal skip-mode flags for eligible blocks.
    #[wire(syntax = "5.18.8.2", semantics = "6.17.8.2")]
    pub skip_mode_present: bool,
    /// Allow block-adaptive weighted prediction.
    pub allow_bawp: bool,
    /// Allow warp motion vector mode.
    pub allow_warpmv_mode: bool,
    /// Restriction on the set of allowed transforms.
    pub reduced_tx_set: u8,
}

pub(super) enum SwitchControl {
    Deblocking,
    WienerTemporal(usize),
    WienerStart(usize, u8),
    WienerEnd(usize),
    Ccso(usize),
    SkipMode,
}

impl Av2FrameTools {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
        q: &Av2Quantization,
        mut before_switch_control: impl FnMut(SwitchControl, &B),
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let segments = b.scope(f.segments, |b| {
            Av2SegmentQuantization::parse(b, ctx.seq, ctx.mfh, q, ctx.has_primary)
        })?;
        let lossy = !segments.coded_lossless();
        let filter = &ctx.seq.sequence_filter_config;
        let single = ctx.seq.prefix.single_picture_header_flag;
        let deblocking = lossy
            .then(|| {
                b.scope(f.deblocking, |b| {
                    Av2Deblocking::parse(b, ctx, |b| {
                        before_switch_control(SwitchControl::Deblocking, b)
                    })
                })
            })
            .transpose()?;
        let gdf = (lossy && filter.enable_gdf && (single || b.bit(f.gdf_frame_enable)?))
            .then(|| b.scope(f.gdf, |b| Av2Gdf::parse(b, ctx)))
            .transpose()?;
        let cdef = (lossy && filter.enable_cdef && (single || b.bit(f.cdef_frame_enable)?))
            .then(|| b.scope(f.cdef, |b| Av2Cdef::parse(b, ctx)))
            .transpose()?;
        let restoration = (lossy && filter.enable_restoration)
            .then(|| {
                b.scope(f.restoration, |b| {
                    Av2Restoration::parse(b, ctx, &mut before_switch_control)
                })
            })
            .transpose()?;
        let ccso = (lossy && filter.enable_ccso && (single || b.bit(f.ccso_frame_flag)?))
            .then(|| {
                b.scope(f.ccso, |b| {
                    Av2Ccso::parse(b, ctx, |plane, b| {
                        before_switch_control(SwitchControl::Ccso(plane), b);
                    })
                })
            })
            .transpose()?;
        let tx_mode_select = lossy.then(|| b.bit(f.tx_mode_select)).transpose()?;
        let reference_select = !ctx.intra && b.bit(f.reference_select)?;
        if ctx.is_switch() {
            before_switch_control(SwitchControl::SkipMode, b);
        }
        let skip_mode_present = ctx.is_inter() && b.bit(f.skip_mode_present)?;
        let allow_bawp =
            !ctx.intra && ctx.seq.sequence_inter_config.enable_bawp && b.bit(f.allow_bawp)?;
        let allow_warpmv_mode = !ctx.intra && ctx.delta_warp && b.bit(f.allow_warpmv_mode)?;
        let reduced_tx_set = b.u8_bits(f.reduced_tx_set, 2)?;
        Ok(Self {
            segments,
            deblocking,
            gdf,
            cdef,
            restoration,
            ccso,
            tx_mode_select,
            reference_select,
            skip_mode_present,
            allow_bawp,
            allow_warpmv_mode,
            reduced_tx_set,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.segments.retained_heap_bytes()
            + self
                .cdef
                .as_ref()
                .map_or(0, |p| p.strengths.capacity() * size_of::<Av2CdefStrength>())
            + self
                .restoration
                .as_ref()
                .map_or(0, Av2Restoration::retained_heap_bytes)
            + self.ccso.as_ref().map_or(0, Av2Ccso::retained_heap_bytes)
    }
}
