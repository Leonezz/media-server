//! GDF, CDEF and cross-component offset syntax (§§5.18.7.9–12).
use wire_codec::{BitCursor, WireSchema};

use super::{FrameToolsInput, codes::index};
use crate::errors::{Av2CodecError, Av2CodecResult};

/// Guided detail filter controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_gdf_params", spec = media_standards::AV2, syntax = "5.18.7.9", semantics = "6.17.7.5")]
pub struct Av2Gdf {
    /// Enable selection per block rather than for the entire frame.
    #[wire(domain = Flag)]
    pub gdf_per_block: bool,
    /// Picture quantizer adjustment.
    #[wire(domain = Numeric)]
    pub gdf_pic_qc_idx: u8,
    /// Picture adjustment scale index.
    #[wire(domain = Numeric)]
    pub gdf_pic_scale_idx: u8,
}

impl Av2Gdf {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
    ) -> Av2CodecResult<Self> {
        const GDF_MIN_SIZE: u32 = 128;
        let cfg = &ctx.seq.sequence_filter_config;
        let sb = ctx.sb();
        let block = if cfg.gdf_unit_matches_sb_size || !ctx.tiles.aligned_to(GDF_MIN_SIZE) {
            sb
        } else {
            sb.max(GDF_MIN_SIZE)
        };
        let signalled = ctx.size.0 > block
            || ctx.size.1 > block
            || (cfg.disable_loopfilters_across_tiles && ctx.tiles.grid().tile_count() > 1);
        let f = Self::F;
        Ok(Self {
            gdf_per_block: signalled && b.bit(f.gdf_per_block)?,
            gdf_pic_qc_idx: b.u8_bits(f.gdf_pic_qc_idx, 2)?,
            gdf_pic_scale_idx: b.u8_bits(f.gdf_pic_scale_idx, 2)?,
        })
    }
}

wire_codec::value_table! {
    CdefSecondaryStrength, "av2.cdef_secondary_strength", media_standards::AV2, "5.18.7.10",
    [
        (Exact(0), Assigned, "0", "Secondary filter strength 0 before bit-depth scaling."),
        (Exact(1), Assigned, "1", "Secondary filter strength 1 before bit-depth scaling."),
        (Exact(2), Assigned, "2", "Secondary filter strength 2 before bit-depth scaling."),
        (Exact(3), Assigned, "4", "Secondary filter strength 4 before bit-depth scaling."),
    ]
}

/// One CDEF strength pair. Secondary values retain the raw two-bit code
/// (including code three for effective strength four).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_cdef_strength", spec = media_standards::AV2, syntax = "5.18.7.10", semantics = "6.17.7.6")]
#[wire_transient(cdef_y_pri_zero, domain = Flag, doc = "Infer zero primary luma strength.")]
#[wire_transient(cdef_uv_pri_zero, domain = Flag, doc = "Infer zero primary chroma strength.")]
pub struct Av2CdefStrength {
    /// Explicit primary luma strength, absent for inferred zero.
    #[wire(domain = Numeric)]
    pub cdef_y_pri_strength: Option<u8>,
    /// Secondary luma strength code.
    #[wire(values = CdefSecondaryStrength)]
    pub cdef_y_sec_strength: u8,
    /// Explicit primary chroma strength, absent on monochrome or inferred zero.
    #[wire(domain = Numeric)]
    pub cdef_uv_pri_strength: Option<u8>,
    /// Secondary chroma strength code.
    #[wire(values = CdefSecondaryStrength)]
    pub cdef_uv_sec_strength: Option<u8>,
}

impl Av2CdefStrength {
    fn parse<B: BitCursor>(b: &mut B, chroma: bool) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            cdef_y_pri_strength: (!b.bit(f.cdef_y_pri_zero)?)
                .then(|| b.u8_bits(f.cdef_y_pri_strength, 4))
                .transpose()?,
            cdef_y_sec_strength: b.u8_bits(f.cdef_y_sec_strength, 2)?,
            cdef_uv_pri_strength: (chroma && !b.bit(f.cdef_uv_pri_zero)?)
                .then(|| b.u8_bits(f.cdef_uv_pri_strength, 4))
                .transpose()?,
            cdef_uv_sec_strength: chroma
                .then(|| b.u8_bits(f.cdef_uv_sec_strength, 2))
                .transpose()?,
        })
    }
}

/// Directional enhancement filter controls.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_cdef_params", spec = media_standards::AV2, syntax = "5.18.7.10", semantics = "6.17.7.6")]
#[wire_transient(cdef_strengths_minus_1, domain = Numeric, doc = "Number of strength settings minus one.")]
pub struct Av2Cdef {
    /// Damping value minus three.
    #[wire(domain = Numeric)]
    pub cdef_damping_minus_3: u8,
    /// Effective CDEF setting for skipped transforms.
    #[wire(domain = Flag)]
    pub cdef_on_skip_txfm_frame_enable: bool,
    /// Strength settings in coding order.
    #[wire(domain = Structure)]
    pub strengths: Vec<Av2CdefStrength>,
}

impl Av2Cdef {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let cfg = &ctx.seq.sequence_filter_config;
        let cdef_damping_minus_3 = b.u8_bits(f.cdef_damping_minus_3, 2)?;
        let count = b.u8_bits(f.cdef_strengths_minus_1, 3)? + 1;
        let cdef_on_skip_txfm_frame_enable = cfg.cdef_on_skip_txfm_always_on
            || (!cfg.cdef_on_skip_txfm_disabled && b.bit(f.cdef_on_skip_txfm_frame_enable)?);
        let mut strengths = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            strengths.push(b.scope_indexed(f.strengths, u32::from(i), |b| {
                Av2CdefStrength::parse(b, ctx.chroma())
            })?);
        }
        Ok(Self {
            cdef_damping_minus_3,
            cdef_on_skip_txfm_frame_enable,
            strengths,
        })
    }
}

/// Frame-level CCSO parameters in a single plane.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ccso_parameters", spec = media_standards::AV2, syntax = "5.18.7.12", semantics = "6.17.7.8")]
#[wire_transient(
    tu_bit,
    domain = Flag,
    syntax = "4.11.9",
    doc = "One truncated-unary bit of a CCSO offset index."
)]
#[wire_scope(
    unary,
    syntax = "4.11.9",
    doc = "One possible increment of the offset index."
)]
pub struct Av2CcsoParameters {
    /// Only band offsets are used.
    #[wire(domain = Flag)]
    pub ccso_bo_only: bool,
    /// Offset scaling index and row of the quantization-step table.
    #[wire(domain = Contextual)]
    pub ccso_scale_idx: u8,
    /// Column of the quantization-step table selected by ccso_scale_idx.
    #[wire(domain = Contextual)]
    pub ccso_quant_idx: Option<u8>,
    /// Extended filter type.
    #[wire(values = CcsoFilterPosition)]
    pub ccso_ext_filter: Option<u8>,
    /// Reduce the number of edge classes.
    #[wire(domain = Flag)]
    pub ccso_edge_clf: bool,
    /// Logarithm of the number of bands.
    #[wire(domain = Numeric)]
    pub ccso_max_band_log2: u8,
    /// Offset indices in edge-class pair and band order.
    #[wire(domain = Structure)]
    pub ccso_offset_idx: Vec<u8>,
}

// §6.17.7.8 excludes the last three-bit code.
const FORBIDDEN_CCSO_FILTER: u64 = 7;
wire_codec::value_table! {
    CcsoFilterPosition, "av2.ccso_ext_filter", media_standards::AV2, "7.19.1",
    [
        (Exact(0), Assigned, "(-1, 0)", "CCSO vertical and horizontal sample offsets."),
        (Exact(1), Assigned, "(0, -1)", "CCSO vertical and horizontal sample offsets."),
        (Exact(2), Assigned, "(-1, -1)", "CCSO vertical and horizontal sample offsets."),
        (Exact(3), Assigned, "(-1, 1)", "CCSO vertical and horizontal sample offsets."),
        (Exact(4), Assigned, "(-1, -2)", "CCSO vertical and horizontal sample offsets."),
        (Exact(5), Assigned, "(1, -2)", "CCSO vertical and horizontal sample offsets."),
        (Exact(6), Assigned, "(0, 2)", "CCSO vertical and horizontal sample offsets."),
        (Exact(FORBIDDEN_CCSO_FILTER), Forbidden, "Forbidden", "AV2 prohibits filter index 7."),
    ]
}

// §7.19.1 CCSO_Quant_Sz.
const CCSO_QUANT_SZ: [[u16; 4]; 4] = [
    [16, 8, 32, 0],
    [56, 40, 64, 128],
    [48, 24, 96, 192],
    [80, 112, 160, 256],
];

impl Av2CcsoParameters {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        const CCSO_INPUT_INTERVAL: usize = 3;
        const CCSO_BAND_NUM: usize = 64;
        const LAST_OFFSET_INDEX: u8 = 7;
        let f = Self::F;
        let ccso_bo_only = b.bit(f.ccso_bo_only)?;
        let ccso_scale_idx = b.u8_bits(f.ccso_scale_idx, 2)?;
        let (ccso_quant_idx, ccso_ext_filter, ccso_edge_clf) = if ccso_bo_only {
            (None, None, false)
        } else {
            let q = b.u8_bits(f.ccso_quant_idx, 2)?;
            let ext = b.try_map_bits(f.ccso_ext_filter, 3, |v| {
                if v == FORBIDDEN_CCSO_FILTER {
                    return Err(Av2CodecError::invalid("ccso_ext_filter", v));
                }
                Ok(v as u8)
            })?;
            let edge = CCSO_QUANT_SZ[usize::from(ccso_scale_idx)][usize::from(q)] != 0
                && b.bit(f.ccso_edge_clf)?;
            (Some(q), Some(ext), edge)
        };
        let ccso_max_band_log2 =
            b.try_map_bits(f.ccso_max_band_log2, 2 + u32::from(ccso_bo_only), |v| {
                if 1usize << v > CCSO_BAND_NUM {
                    return Err(Av2CodecError::invalid("ccso_max_band_log2", v));
                }
                Ok(v as u8)
            })?;
        let edge_count = if ccso_bo_only {
            1
        } else {
            CCSO_INPUT_INTERVAL - usize::from(ccso_edge_clf)
        };
        let count = (edge_count * edge_count) << ccso_max_band_log2;
        let mut ccso_offset_idx = Vec::with_capacity(count);
        for i in 0..count {
            ccso_offset_idx.push(b.scope_indexed(f.ccso_offset_idx, i as u32, |b| {
                let mut value = 0;
                while value < LAST_OFFSET_INDEX
                    && b.scope_indexed(f.unary, u32::from(value), |b| b.bit(f.tu_bit))?
                {
                    value += 1;
                }
                Ok::<_, Av2CodecError>(value)
            })?);
        }
        Ok(Self {
            ccso_bo_only,
            ccso_scale_idx,
            ccso_quant_idx,
            ccso_ext_filter,
            ccso_edge_clf,
            ccso_max_band_log2,
            ccso_offset_idx,
        })
    }
}

/// CCSO inheritance and local parameters for one enabled plane.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ccso_plane", spec = media_standards::AV2, syntax = "5.18.7.12", semantics = "6.17.7.8")]
#[wire_transient(
    reuse_ccso,
    domain = Flag,
    doc = "Inherit filter parameters instead of signalling them."
)]
pub struct Av2CcsoPlane {
    /// Inherit the reference's block enable map.
    #[wire(domain = Flag)]
    pub sb_reuse_ccso: bool,
    /// Reference list index used for either kind of reuse.
    #[wire(domain = Numeric)]
    pub ccso_ref_idx: Option<u8>,
    /// Local parameter set, absent when parameters are inherited.
    #[wire(domain = Structure)]
    pub parameters: Option<Av2CcsoParameters>,
}

impl Av2CcsoPlane {
    fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
        plane: usize,
        size: u8,
    ) -> Av2CodecResult<Self> {
        const CCSO_LUMA_SIZE_LOG2: u8 = 8;
        let f = Self::F;
        let reuse = ctx.is_inter() && b.bit(f.reuse_ccso)?;
        let sb_reuse_ccso = ctx.is_inter() && b.bit(f.sb_reuse_ccso)?;
        let ccso_ref_idx = if reuse || sb_reuse_ccso {
            let idx = index(b, f.ccso_ref_idx, ctx.references.len())?;
            let prev = &ctx.references[usize::from(idx)];
            let units = |(w, h): (u32, u32)| (w.div_ceil(8), h.div_ceil(8));
            if !prev.ccso_sizes[plane].is_some_and(|saved| {
                prev.order_hint >= 0
                    && (!sb_reuse_ccso
                        || (size == CCSO_LUMA_SIZE_LOG2
                            && saved == size
                            && units(ctx.size) == units(prev.size)))
            }) {
                let field = if ctx.references.len() > 1 {
                    f.ccso_ref_idx
                } else if sb_reuse_ccso {
                    f.sb_reuse_ccso
                } else {
                    f.reuse_ccso
                };
                return Err(b.field_error(field, Av2CodecError::invalid("ccso_ref_idx", idx)));
            }
            Some(idx)
        } else {
            None
        };
        let parameters = (!reuse)
            .then(|| b.scope(f.parameters, Av2CcsoParameters::parse))
            .transpose()?;
        Ok(Self {
            sb_reuse_ccso,
            ccso_ref_idx,
            parameters,
        })
    }
}

/// Cross-component sample offsets for the coded planes.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ccso", spec = media_standards::AV2, syntax = "5.18.7.12", semantics = "6.17.7.8")]
#[wire_transient(ccso_planes, domain = Flag, doc = "Enable CCSO for this plane.")]
#[wire_scope(plane, doc = "One plane's CCSO enable and parameters.")]
pub struct Av2Ccso {
    /// Parameters for enabled planes in Y, U, V order.
    #[wire(domain = Structure)]
    pub planes: [Option<Av2CcsoPlane>; 3],
    #[wire(skip)]
    size_log2: u8,
}

impl Av2Ccso {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let size_log2 = if ctx.seq.sequence_filter_config.ccso_unit_matches_sb_size {
            ctx.sb().ilog2() as u8
        } else if ctx.tiles.aligned_to(256) {
            8
        } else if ctx.tiles.aligned_to(128) {
            7
        } else {
            6
        };
        let mut planes = [None, None, None];
        for (plane, entry) in planes.iter_mut().enumerate().take(ctx.planes()) {
            *entry = b.scope_indexed(f.plane, plane as u32, |b| {
                if b.bit(f.ccso_planes)? {
                    b.scope(f.planes, |b| Av2CcsoPlane::parse(b, ctx, plane, size_log2))
                        .map(Some)
                } else {
                    Ok(None)
                }
            })?;
        }
        Ok(Self { planes, size_log2 })
    }

    pub(super) fn saved_sizes(&self) -> [Option<u8>; 3] {
        self.planes
            .each_ref()
            .map(|p| p.as_ref().map(|_| self.size_log2))
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.planes
            .iter()
            .flatten()
            .filter_map(|p| p.parameters.as_ref())
            .map(|p| p.ccso_offset_idx.capacity())
            .sum()
    }
}
