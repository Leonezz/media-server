//! Inter mode, compound blending and separable interpolation filter syntax.
use wire_codec::WireSchema;

use super::{
    COMPOUND_AVERAGE, COMPOUND_DIFFWTD, COMPOUND_DISTANCE, COMPOUND_WEDGE, Leaf, Result,
    cdf::Model, state::Reader,
};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(
    compound_mode,
    doc = "Add 18 to this symbol to select a pair of inter motion modes for compound prediction. Skip mode infers the pair."
)]
#[wire_transient(
    new_mv,
    doc = "Adaptive flag for a single-reference inter block. False selects NEWMV directly, and true proceeds to zero_mv."
)]
#[wire_transient(
    zero_mv,
    doc = "Adaptive flag coded when new_mv is true. False selects GLOBALMV, and true proceeds to ref_mv."
)]
#[wire_transient(
    ref_mv,
    doc = "Adaptive flag coded when new_mv and zero_mv are true. False selects NEARESTMV and true selects NEARMV."
)]
#[wire_transient(
    interintra,
    doc = "Enables inter-intra blending for eligible single-reference blocks with sides from 8 to 32 samples and aspect ratio 1:1, 1:2 or 2:1."
)]
#[wire_transient(
    interintra_mode,
    doc = "Adaptive symbol (0-3) selecting the intra prediction mode (DC, V, H, or smooth) blended in inter-intra prediction."
)]
#[wire_transient(
    wedge_interintra,
    doc = "Selects a wedge mask for inter-intra blending. If set, wedge_index identifies the mask."
)]
#[wire_transient(
    wedge_index,
    doc = "Adaptive symbol (0-15) indexing the wedge partition mask pattern for wedge-masked compound or inter-intra blending."
)]
#[wire_transient(
    wedge_sign,
    doc = "Equiprobable bypass bit in compound wedge blending selecting which reference receives the primary mask weights (true inverts the sides)."
)]
#[wire_transient(
    comp_group_idx,
    doc = "Selects masked blending for compound prediction when enabled. A clear bit selects averaging or distance weighting. Skip mode omits this flag."
)]
#[wire_transient(
    compound_idx,
    doc = "Adaptive flag for unmasked compound blocks when distance-weighted compound is enabled. False selects distance-weighted blending and true selects equal averaging."
)]
#[wire_transient(
    compound_type,
    doc = "Adaptive flag for wedge-eligible masked compound blocks. False selects wedge blending (wedge_index, wedge_sign) and true selects difference-weighted blending (mask_type)."
)]
#[wire_transient(
    mask_type,
    doc = "Equiprobable bypass bit for difference-weighted compound blending selecting standard (false) or inverted (true) difference mask weights."
)]
#[wire_transient(
    interp_filter,
    doc = "Filter index for regular (0), smooth (1) or sharp (2) interpolation. Dual filtering signals vertical and horizontal choices separately."
)]
struct Inter;

impl Reader<'_> {
    pub(super) fn inter(&mut self, b: &mut Leaf) -> Result<()> {
        let f = &Inter::F;
        b.ref_frame = self.references(b)?;
        let compound = b.ref_frame[1] > 0;
        let stack = self.motion_stack(b);
        let seg = &self.h.segmentation;
        let active = seg.feature_enabled[b.segment as usize];
        b.modes[0] = if b.skip_mode {
            18
        } else if seg.enabled && (active[6] || active[7]) {
            16
        } else if compound {
            const CONTEXT: [[usize; 5]; 3] = [[0, 1, 1, 1, 1], [1, 2, 3, 4, 4], [4, 4, 5, 6, 7]];
            let ctx = CONTEXT[stack.ref_ctx / 2][stack.new_ctx.min(4)];
            18 + self.r.symbol(f.compound_mode, Model::CompoundMode, ctx)?
        } else if !self.r.flag(f.new_mv, Model::NewMv, stack.new_ctx)? {
            17
        } else if !self.r.flag(f.zero_mv, Model::ZeroMv, stack.zero_ctx)? {
            16
        } else {
            14 + u8::from(self.r.flag(f.ref_mv, Model::RefMv, stack.ref_ctx)?)
        };
        self.assign_motion(b, &stack)?;
        if !compound
            && !b.skip_mode
            && self.seq.tools.enable_interintra_compound
            && (3..=9).contains(&b.size())
        {
            let ctx = b.size_group() - 1;
            if self.r.flag(f.interintra, Model::InterIntra, ctx)? {
                b.interintra = Some(self.r.symbol(
                    f.interintra_mode,
                    Model::InterIntraMode,
                    ctx,
                )?);
                b.ref_frame[1] = 0;
                if self
                    .r
                    .flag(f.wedge_interintra, Model::WedgeInterIntra, b.size())?
                {
                    b.wedge_index =
                        Some(self.r.symbol(f.wedge_index, Model::WedgeIndex, b.size())?);
                }
            }
        }
        self.motion_mode(b)?;
        if compound {
            self.blend(b)?;
        }
        self.interpolation(b)?;
        Ok(())
    }

    fn blend(&mut self, b: &mut Leaf) -> Result<()> {
        let f = &Inter::F;
        let mut group_ctx = 0;
        let mut index_ctx = 0;
        for n in self.neighbors(b.col(), b.row()).into_iter().flatten() {
            if let Some(kind) = n.compound {
                group_ctx += usize::from(matches!(kind, COMPOUND_WEDGE | COMPOUND_DIFFWTD));
                index_ctx += usize::from(kind != COMPOUND_DISTANCE);
            } else if n.ref_frame[0] == 7 {
                group_ctx += 3;
                index_ctx += 1;
            }
        }
        b.compound = Some(if b.skip_mode {
            COMPOUND_AVERAGE
        } else if self.seq.tools.enable_masked_compound
            && self
                .r
                .flag(f.comp_group_idx, Model::CompGroupIdx, group_ctx.min(5))?
        {
            let has_wedge = matches!(b.size(), 3..=9 | 18 | 19);
            if !has_wedge
                || self
                    .r
                    .flag(f.compound_type, Model::CompoundType, b.size())?
            {
                b.mask_type = u8::from(self.r.bit(f.mask_type)?);
                COMPOUND_DIFFWTD
            } else {
                b.wedge_index = Some(self.r.symbol(f.wedge_index, Model::WedgeIndex, b.size())?);
                b.wedge_sign = self.r.bit(f.wedge_sign)?;
                COMPOUND_WEDGE
            }
        } else if self.seq.tools.enable_jnt_comp {
            let [a, c] = b.ref_frame.map(|reference| {
                self.frame
                    .distance(
                        self.h.ref_order_hint[reference as usize - 1],
                        self.h.order_hint,
                    )
                    .abs()
            });
            index_ctx += 3 * usize::from(a == c);
            if self.r.flag(f.compound_idx, Model::CompoundIdx, index_ctx)? {
                COMPOUND_AVERAGE
            } else {
                COMPOUND_DISTANCE
            }
        } else {
            COMPOUND_AVERAGE
        });
        Ok(())
    }

    fn interpolation(&mut self, b: &mut Leaf) -> Result<()> {
        if self.h.interpolation_filter != 4 {
            b.interp_filter = [self.h.interpolation_filter; 2];
            return Ok(());
        }
        if b.skip_mode || b.motion_mode == 2 {
            return Ok(());
        }
        if b.width.min(b.height) >= 8
            && matches!(b.modes[0], 16 | 24)
            && !b
                .ref_frame
                .iter()
                .any(|&r| r > 0 && self.h.global_motion[r as usize - 1].kind == 1)
        {
            return Ok(());
        }
        for direction in 0..=usize::from(self.seq.tools.enable_dual_filter) {
            let [left, above] = self.neighbors(b.col(), b.row()).map(|n| {
                n.filter(|n| n.ref_frame.contains(&b.ref_frame[0]))
                    .map_or(3, |n| n.interp_filter[direction] as usize)
            });
            let predictor = if left == above || above == 3 {
                left
            } else if left == 3 {
                above
            } else {
                3
            };
            let context = 8 * direction + 4 * usize::from(b.ref_frame[1] > 0) + predictor;
            b.interp_filter[direction] =
                self.r
                    .symbol(Inter::F.interp_filter, Model::InterpFilter, context)?;
        }
        if !self.seq.tools.enable_dual_filter {
            b.interp_filter[1] = b.interp_filter[0];
        }
        Ok(())
    }
}
