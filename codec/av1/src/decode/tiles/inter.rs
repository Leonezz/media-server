//! Inter mode, compound blending and separable interpolation filter syntax.
use wire_codec::WireSchema;

use super::{
    COMPOUND_AVERAGE, COMPOUND_DIFFWTD, COMPOUND_DISTANCE, COMPOUND_WEDGE, Leaf, Result,
    cdf::Model, state::Reader,
};

// The coded symbol precedes the offset of 18 used to form YMode.
wire_codec::value_table! {
    CompoundMode, "av1.compound_mode", media_standards::AV1, "6.10.22",
    [
        (Exact(0), Assigned, "NEAREST_NEARESTMV", "Use the nearest candidate for both references."),
        (Exact(1), Assigned, "NEAR_NEARMV", "Use near candidates for both references."),
        (Exact(2), Assigned, "NEAREST_NEWMV", "Use the nearest candidate and a new vector."),
        (Exact(3), Assigned, "NEW_NEARESTMV", "Use a new vector and the nearest candidate."),
        (Exact(4), Assigned, "NEAR_NEWMV", "Use a near candidate and a new vector."),
        (Exact(5), Assigned, "NEW_NEARMV", "Use a new vector and a near candidate."),
        (Exact(6), Assigned, "GLOBAL_GLOBALMV", "Use global motion for both references."),
        (Exact(7), Assigned, "NEW_NEWMV", "Code new vectors for both references."),
    ]
}

// Average, intra and distance weighting are inferred on other branches.
wire_codec::value_table! {
    CompoundType, "av1.compound_type", media_standards::AV1, "6.10.28",
    [
        (Exact(COMPOUND_WEDGE as u64), Assigned, "COMPOUND_WEDGE", "Blend with a wedge mask."),
        (Exact(COMPOUND_DIFFWTD as u64), Assigned, "COMPOUND_DIFFWTD", "Weight by the prediction difference."),
    ]
}

wire_codec::value_table! {
    MaskType, "av1.mask_type", media_standards::AV1, "6.10.28",
    [
        (Exact(0), Assigned, "UNIFORM_45", "Use the difference mask directly."),
        (Exact(1), Assigned, "UNIFORM_45_INV", "Invert the difference mask."),
    ]
}

// The frame header can select BILINEAR. A switchable block codes only
// the prefix of that same table supported by its interpolation CDF.
struct BlockInterpolation;

impl wire_codec::InspectValues for BlockInterpolation {
    const TABLE: &'static wire_codec::ValueTable = {
        use crate::headers::InterpolationFilter;

        &wire_codec::ValueTable::new(
            "av1.interp_filter",
            InterpolationFilter::TABLE.refs,
            InterpolationFilter::TABLE
                .entries()
                .split_at(Model::InterpFilter.alphabet())
                .0,
        )
    };
}

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(
    compound_mode,
    values = CompoundMode,
    doc = "Add 18 to this symbol to select a pair of inter motion modes for compound prediction. Skip mode infers the pair."
)]
#[wire_transient(
    new_mv,
    domain = Flag,
    doc = "Adaptive flag for a single-reference inter block. False selects NEWMV directly, and true proceeds to zero_mv."
)]
#[wire_transient(
    zero_mv,
    domain = Flag,
    doc = "Adaptive flag coded when new_mv is true. False selects GLOBALMV, and true proceeds to ref_mv."
)]
#[wire_transient(
    ref_mv,
    domain = Flag,
    doc = "Adaptive flag coded when new_mv and zero_mv are true. False selects NEARESTMV and true selects NEARMV."
)]
#[wire_transient(
    interintra,
    domain = Flag,
    doc = "Enables inter-intra blending for eligible single-reference blocks with sides from 8 to 32 samples and aspect ratio 1:1, 1:2 or 2:1."
)]
#[wire_transient(
    interintra_mode,
    values = crate::decode::intra::InterIntraMode,
    doc = "Adaptive symbol (0-3) selecting the intra prediction mode (DC, V, H, or smooth) blended in inter-intra prediction."
)]
#[wire_transient(
    wedge_interintra,
    domain = Flag,
    doc = "Selects a wedge mask for inter-intra blending. If set, wedge_index identifies the mask."
)]
#[wire_transient(
    wedge_index,
    domain = Contextual,
    doc = "The block aspect ratio selects the wedge codebook that maps this index to a direction and displacement."
)]
#[wire_transient(
    wedge_sign,
    domain = Flag,
    doc = "Equiprobable bypass bit in compound wedge blending selecting which reference receives the primary mask weights (true inverts the sides)."
)]
#[wire_transient(
    comp_group_idx,
    domain = Flag,
    doc = "Selects masked blending for compound prediction when enabled. A clear bit selects averaging or distance weighting. Skip mode omits this flag."
)]
#[wire_transient(
    compound_idx,
    domain = Flag,
    doc = "Adaptive flag for unmasked compound blocks when distance-weighted compound is enabled. False selects distance-weighted blending and true selects equal averaging."
)]
#[wire_transient(
    compound_type,
    values = CompoundType,
    doc = "Adaptive flag for wedge-eligible masked compound blocks. False selects wedge blending (wedge_index, wedge_sign) and true selects difference-weighted blending (mask_type)."
)]
#[wire_transient(
    mask_type,
    values = MaskType,
    doc = "Equiprobable bypass bit for difference-weighted compound blending selecting standard (false) or inverted (true) difference mask weights."
)]
#[wire_transient(
    interp_filter,
    values = BlockInterpolation,
    semantics = "6.10.22",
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

#[test]
fn compound_codes_exclude_derived_modes_and_context_dependent_masks() {
    use wire_codec::ValueDomain;

    let modes = Inter::F
        .compound_mode
        .descriptor()
        .semantics
        .values
        .unwrap();
    assert_eq!(modes.lookup(0).unwrap().label, "NEAREST_NEARESTMV");
    assert_eq!(modes.lookup(7).unwrap().label, "NEW_NEWMV");
    assert!(modes.lookup(18).is_none());
    let blend = Inter::F
        .compound_type
        .descriptor()
        .semantics
        .values
        .unwrap();
    assert_eq!(blend.lookup(1).unwrap().label, "COMPOUND_DIFFWTD");
    assert!(blend.lookup(COMPOUND_AVERAGE.into()).is_none());
    assert!(blend.lookup(COMPOUND_DISTANCE.into()).is_none());
    let wedge = Inter::F.wedge_index.descriptor().semantics;
    assert_eq!(wedge.domain, Some(ValueDomain::Contextual));
    assert!(wedge.values.is_none());
}

#[test]
fn block_filter_codes_stop_before_the_frame_only_bilinear_choice() {
    use crate::headers::FrameSyntax;

    let frame = FrameSyntax::F
        .interpolation_filter
        .descriptor()
        .semantics
        .values
        .unwrap();
    let block = Inter::F
        .interp_filter
        .descriptor()
        .semantics
        .values
        .unwrap();
    assert_eq!(block.lookup(2).unwrap().label, "EIGHTTAP_SHARP");
    assert_eq!(block.lookup(2), frame.lookup(2));
    assert_eq!(frame.lookup(3).unwrap().label, "BILINEAR");
    assert!(block.lookup(3).is_none());
    assert!(frame.lookup(4).is_none());
}
