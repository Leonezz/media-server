//! GDF, CDEF and cross-component offset syntax (§§5.18.7.9–12).
use wire_codec::{BitCursor, WireSchema};

use super::{FrameToolsInput, codes::index};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    seq::Av2TileGrid,
};

/// Guided detail filter controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_gdf_params", spec = media_standards::AV2, syntax = "5.18.7.9", semantics = "6.17.7.5")]
pub struct Av2Gdf {
    /// Enable selection per block rather than for the entire frame.
    pub gdf_per_block: bool,
    /// Picture quantizer adjustment.
    pub gdf_pic_qc_idx: u8,
    /// Picture adjustment scale index.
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

/// One CDEF strength pair. Secondary values retain the raw two-bit code
/// (including code three for effective strength four).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_cdef_strength", spec = media_standards::AV2, syntax = "5.18.7.10", semantics = "6.17.7.6")]
#[wire_transient(cdef_y_pri_zero, doc = "Infer zero primary luma strength.")]
#[wire_transient(cdef_uv_pri_zero, doc = "Infer zero primary chroma strength.")]
pub struct Av2CdefStrength {
    /// Explicit primary luma strength, absent for inferred zero.
    pub cdef_y_pri_strength: Option<u8>,
    /// Secondary luma strength code.
    pub cdef_y_sec_strength: u8,
    /// Explicit primary chroma strength, absent on monochrome or inferred zero.
    pub cdef_uv_pri_strength: Option<u8>,
    /// Secondary chroma strength code.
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
#[wire_transient(cdef_strengths_minus_1, doc = "Number of strength settings minus one.")]
pub struct Av2Cdef {
    /// Damping value minus three.
    pub cdef_damping_minus_3: u8,
    /// Effective CDEF setting for skipped transforms.
    pub cdef_on_skip_txfm_frame_enable: bool,
    /// Strength settings in coding order.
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
    pub ccso_bo_only: bool,
    /// Offset scaling index.
    pub ccso_scale_idx: u8,
    /// Edge quantizer index.
    pub ccso_quant_idx: Option<u8>,
    /// Extended filter type.
    pub ccso_ext_filter: Option<u8>,
    /// Reduce the number of edge classes.
    pub ccso_edge_clf: bool,
    /// Logarithm of the number of bands.
    pub ccso_max_band_log2: u8,
    /// Offset indices in edge-class pair and band order.
    pub ccso_offset_idx: Vec<u8>,
}

// §7.19.1 Ccso_Pos, in (dy, dx) order, and CCSO_Quant_Sz.
const CCSO_POS: [(i8, i8); 7] = [
    (-1, 0),
    (0, -1),
    (-1, -1),
    (-1, 1),
    (-1, -2),
    (1, -2),
    (0, 2),
];
const CCSO_QUANT_SZ: [[u16; 4]; 4] = [
    [16, 8, 32, 0],
    [56, 40, 64, 128],
    [48, 24, 96, 192],
    [80, 112, 160, 256],
];

// §§6.17.7.8, 7.23. Retain just the unit size and the axes on which
// offsets can depend. The consuming picture may use a different tile grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SavedCcsoPlane {
    size_log2: u8,
    support: CcsoSupport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CcsoSupport {
    Center,
    Horizontal,
    Vertical,
    Diagonal,
}

impl Av2CcsoParameters {
    fn support(&self, bit_depth: u8) -> CcsoSupport {
        let (Some(filter), Some(q)) = (self.ccso_ext_filter, self.ccso_quant_idx) else {
            return CcsoSupport::Center; // band offset only
        };
        // A difference cannot exceed the sample range. The edge class
        // also has no effect when every class uses the same band offsets.
        let step = CCSO_QUANT_SZ[usize::from(self.ccso_scale_idx)][usize::from(q)];
        let (first, others) = self.ccso_offset_idx.split_at(1 << self.ccso_max_band_log2);
        if step >= 1 << bit_depth || others.chunks_exact(first.len()).all(|row| row == first) {
            return CcsoSupport::Center;
        }
        match CCSO_POS[usize::from(filter)] {
            (0, _) => CcsoSupport::Horizontal,
            (_, 0) => CcsoSupport::Vertical,
            _ => CcsoSupport::Diagonal,
        }
    }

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
                if v >= CCSO_POS.len() as u64 {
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
    doc = "Inherit filter parameters instead of signalling them."
)]
pub struct Av2CcsoPlane {
    /// Inherit the reference's block enable map.
    pub sb_reuse_ccso: bool,
    /// Reference list index used for either kind of reuse.
    pub ccso_ref_idx: Option<u8>,
    /// Local parameter set, absent when parameters are inherited.
    pub parameters: Option<Av2CcsoParameters>,
}

impl Av2CcsoPlane {
    fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
        plane: usize,
        size: u8,
        inherited: &mut Option<CcsoSupport>,
    ) -> Av2CodecResult<Self> {
        const CCSO_LUMA_SIZE_LOG2: u8 = 8;
        let f = Self::F;
        let reuse = ctx.is_inter() && b.bit(f.reuse_ccso)?;
        let sb_reuse_ccso = ctx.is_inter() && b.bit(f.sb_reuse_ccso)?;
        let ccso_ref_idx = if reuse || sb_reuse_ccso {
            let idx = index(b, f.ccso_ref_idx, ctx.references.len())?;
            let prev = &ctx.references[usize::from(idx)];
            let units = |(w, h): (u32, u32)| (w.div_ceil(8), h.div_ceil(8));
            let Some(saved) = prev.ccso[plane].filter(|saved| {
                prev.order_hint >= 0
                    && (!sb_reuse_ccso
                        || (size == CCSO_LUMA_SIZE_LOG2
                            && saved.size_log2 == size
                            && units(ctx.size) == units(prev.size)))
            }) else {
                let field = if ctx.references.len() > 1 {
                    f.ccso_ref_idx
                } else if sb_reuse_ccso {
                    f.sb_reuse_ccso
                } else {
                    f.reuse_ccso
                };
                return Err(b.field_error(field, Av2CodecError::invalid("ccso_ref_idx", idx)));
            };
            if reuse {
                *inherited = Some(saved.support);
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
#[wire_transient(ccso_planes, doc = "Enable CCSO for this plane.")]
#[wire_scope(plane, doc = "One plane's CCSO enable and parameters.")]
pub struct Av2Ccso {
    /// Parameters for enabled planes in Y, U, V order.
    pub planes: [Option<Av2CcsoPlane>; 3],
    #[wire(skip)]
    size_log2: u8,
    // Only parameter reuse needs information absent from the wire.
    // Reusing the block map alone still selects the local parameters.
    #[wire(skip)]
    inherited: [Option<CcsoSupport>; 3],
}

impl Av2Ccso {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
        mut before_switch_plane: impl FnMut(usize, &B),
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
        let mut inherited = [None; 3];
        for (plane, entry) in planes.iter_mut().enumerate().take(ctx.planes()) {
            *entry = b.scope_indexed(f.plane, plane as u32, |b| {
                if b.bit(f.ccso_planes)? {
                    if ctx.is_switch() {
                        before_switch_plane(plane, b);
                    }
                    b.scope(f.planes, |b| {
                        Av2CcsoPlane::parse(b, ctx, plane, size_log2, &mut inherited[plane])
                    })
                    .map(Some)
                } else {
                    Ok(None)
                }
            })?;
        }
        Ok(Self {
            planes,
            size_log2,
            inherited,
        })
    }

    pub(super) fn saved_planes(&self, bit_depth: u8) -> [Option<SavedCcsoPlane>; 3] {
        std::array::from_fn(|i| {
            let plane = self.planes[i].as_ref()?;
            let support = plane
                .parameters
                .as_ref()
                .map(|p| p.support(bit_depth))
                .or(self.inherited[i])?;
            Some(SavedCcsoPlane {
                size_log2: self.size_log2,
                support,
            })
        })
    }

    pub(crate) fn crosses_tiles(&self, grid: Av2TileGrid, bit_depth: u8) -> bool {
        self.saved_planes(bit_depth)
            .iter()
            .flatten()
            .any(|plane| match plane.support {
                CcsoSupport::Center => false,
                CcsoSupport::Horizontal => grid.columns() > 1,
                CcsoSupport::Vertical => grid.rows() > 1,
                CcsoSupport::Diagonal => grid.tile_count() > 1,
            })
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
