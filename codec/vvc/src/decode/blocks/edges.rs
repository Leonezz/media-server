//! H.266 V4 §8.8.3.5. Separate RPR tiles need a crossing pass only
//! if a boundary has nonzero bS. In that case a whole-picture luma
//! pass is safe when *every interior edge* has already been proven inert.
//! Retain one row and column of actual post-merge motion, independently
//! of the optional block map and its budget.
use oxideav_h266::{
    coding_tree::TreeType,
    ctu::CtuWalker,
    inter::MotionField,
    leaf_cu::{CuPredMode, LeafCuInfo, LeafCuResidual},
    reconstruct::PictureBuffer,
};

use super::{CELL, Rect, Translation, capture::translations};
use crate::{
    decode::DecodeError,
    output::{VvcReferenceSource, VvcSliceReferences},
};

mod uniform;
use uniform::UniformTiles;

type Result<T> = std::result::Result<T, DecodeError>;
type Motion = [Option<Translation>; 2];
const FILTER: &str = "RPR cross-tile deblocking";

pub(super) struct TileEdges {
    width: u32,
    height: u32,
    left: Vec<Option<Motion>>,
    above: Vec<Option<Motion>>,
    // A missing whole-picture proof is only fatal if an actual
    // crossing edge will need filtering after the independent passes.
    uniform: Result<UniformTiles>,
    needs_filter: bool,
}

impl TileEdges {
    pub(super) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            left: vec![None; height.div_ceil(CELL) as usize],
            above: vec![None; width.div_ceil(CELL) as usize],
            uniform: Ok(UniformTiles::default()),
            needs_filter: false,
        }
    }

    // A transform on either side could change bS. Require every TB
    // of a touching CU to be uncoded, including joint chroma.
    pub(super) fn check_leaf(
        &mut self,
        tile: Rect,
        cu: &LeafCuInfo,
        tus: &LeafCuResidual,
        walker: &CtuWalker<'_, '_>,
    ) -> Result<()> {
        let right = tile.x + tile.width;
        let bottom = tile.y + tile.height;
        let touches = (tile.x != 0 && cu.x0 == tile.x)
            || (tile.y != 0 && cu.y0 == tile.y)
            || (right != self.width && cu.x0 + cu.cb_width == right)
            || (bottom != self.height && cu.y0 + cu.cb_height == bottom);
        let unsupported = cu.tree != TreeType::SingleTree
            || cu.pred_mode != CuPredMode::Inter
            || cu.inter.merge_data.ciip_flag
            || cu.inter.merge_data.gpm_flag
            || cu.inter.merge_data.merge_subblock_flag
            || cu.inter.non_merge.inter_affine_flag
            || cu.cu_sbt_flag
            || cu.tu_y_coded_flag
            || cu.tu_cb_coded_flag
            || cu.tu_cr_coded_flag
            || cu.tu_joint_cbcr_residual_flag
            || !tus.luma_subparts.is_empty()
            || tus
                .inter_tus
                .iter()
                .any(|tu| tu.tu_y_coded || tu.tu_cb_coded || tu.tu_cr_coded || tu.joint_cbcr);
        if touches && unsupported {
            return Err(DecodeError::Unsupported(FILTER));
        }
        if let Ok(uniform) = &mut self.uniform {
            if unsupported || !tus.inter_tus.is_empty() {
                self.uniform = Err(DecodeError::Unsupported(FILTER));
            } else if let Err(e) = uniform.record(walker, cu) {
                self.uniform = Err(e);
            }
        }
        Ok(())
    }

    pub(super) fn finish_tile<R: Copy>(
        &mut self,
        tile: Rect,
        field: &MotionField,
        refs: &VvcSliceReferences<R>,
    ) -> Result<()> {
        let at = |x: u32, y: u32| {
            let cell = field.get_at_luma(x as i32, y as i32);
            if !cell.available || !cell.mode_inter || !(cell.pred_flag_l0 || cell.pred_flag_l1) {
                return Err(DecodeError::InconsistentPicture);
            }
            translations(cell, refs).map_err(|_| DecodeError::InconsistentPicture)
        };
        self.needs_filter |= scan(
            &mut self.left,
            tile.y..tile.y + tile.height,
            tile.x..tile.x + tile.width,
            self.width,
            at,
        )?;
        self.needs_filter |= scan(
            &mut self.above,
            tile.x..tile.x + tile.width,
            tile.y..tile.y + tile.height,
            self.height,
            |y, x| at(x, y),
        )?;
        if let Ok(uniform) = &mut self.uniform
            && let Err(e) = uniform.finish_tile(tile, at)
        {
            self.uniform = Err(e);
        }
        Ok(())
    }

    pub(super) fn filter(
        self,
        walker: &CtuWalker<'_, '_>,
        frame: &mut PictureBuffer,
    ) -> Result<()> {
        if self.needs_filter {
            self.uniform?.filter(walker, frame)?;
        }
        Ok(())
    }
}

// Tile raster order. Every saved outgoing subblock must meet one
// incoming subblock before its slot can be reused.
fn scan(
    pending: &mut [Option<Motion>],
    along: std::ops::Range<u32>,
    across: std::ops::Range<u32>,
    limit: u32,
    at: impl Fn(u32, u32) -> Result<Motion>,
) -> Result<bool> {
    let mut needs_filter = false;
    for t in along.step_by(CELL as usize) {
        let slot = pending
            .get_mut((t / CELL) as usize)
            .ok_or(DecodeError::InconsistentPicture)?;
        match (across.start, slot.take()) {
            (0, None) => {}
            (0, Some(_)) | (_, None) => return Err(DecodeError::InconsistentPicture),
            (pos, Some(p)) => {
                needs_filter |= !compatible(p, at(pos, t)?);
            }
        }
        if across.end < limit {
            *slot = Some(at(across.end - 1, t)?);
        }
    }
    Ok(needs_filter)
}

// List and slot identities do not matter. The reference pictures must
// match and both components of each MV must differ by less than half
// a luma sample. For two predictions of the same picture either pairing
// suffices. This path admits only single-layer short-term pictures.
fn compatible([p0, p1]: Motion, [q0, q1]: Motion) -> bool {
    fn close(p: Option<Translation>, q: Option<Translation>) -> bool {
        const HALF: u32 = 8;
        match (p, q) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                matches!(a.reference, VvcReferenceSource::Picture { .. })
                    && a.reference == b.reference
                    && a.dx_16.abs_diff(b.dx_16) < HALF
                    && a.dy_16.abs_diff(b.dy_16) < HALF
            }
            _ => false,
        }
    }
    (p0.is_some() || p1.is_some())
        && ((close(p0, q0) && close(p1, q1)) || (close(p0, q1) && close(p1, q0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mv(poc: i32, x: i32, y: i32) -> Translation {
        Translation {
            ref_idx: 0,
            reference: VvcReferenceSource::Picture { id: (), poc },
            dx_16: x,
            dy_16: y,
        }
    }

    #[test]
    fn half_sample_boundary_checks_both_axes_and_actual_pictures() {
        let p = [Some(mv(0, 0, 0)), None];
        let q = Translation {
            ref_idx: 1,
            ..mv(0, 7, -7)
        };
        assert!(compatible(p, [None, Some(q)]));
        assert!(!compatible(p, [Some(mv(0, -8, 0)), None]));
        assert!(!compatible(p, [None, Some(mv(0, 0, 8))]));
        assert!(!compatible(p, [Some(mv(1, 0, 0)), None]));
        assert!(!compatible(p, [Some(q), Some(q)]));
        assert!(!compatible([None; 2], [None; 2]));
        let generated = [
            Some(Translation {
                reference: VvcReferenceSource::Generated { poc: 0 },
                ..q
            }),
            None,
        ];
        assert!(!compatible(generated, generated));
    }

    #[test]
    fn biprediction_accepts_either_complete_pairing() {
        for poc in [0, 1] {
            let p = [Some(mv(0, 0, 0)), Some(mv(poc, 20, -8))];
            let q = [Some(mv(poc, 13, -1)), Some(mv(0, -7, 7))];
            assert!(compatible(p, p));
            assert!(compatible(p, q));
            assert!(!compatible(p, [Some(mv(poc, 12, -1)), q[1]]));
            assert!(!compatible(p, [Some(mv(0, -7, 0)), Some(mv(poc, 0, 0))]));
        }
    }

    #[test]
    fn a_single_interior_cell_can_prevent_a_second_deblocking_pass() {
        let tile = Rect {
            x: 64,
            y: 32,
            width: 32,
            height: 32,
        };
        let mut uniform = UniformTiles::default();
        let result = uniform.finish_tile(tile, |x, y| {
            let delta = if (x, y) == (80, 48) { 8 } else { 0 };
            Ok([Some(mv(4, delta, 0)), None])
        });
        assert!(matches!(result, Err(DecodeError::Unsupported(FILTER))));
        let generated = Translation {
            reference: VvcReferenceSource::Generated { poc: 4 },
            ..mv(4, 0, 0)
        };
        let result = uniform.finish_tile(tile, |_, _| Ok([None, Some(generated)]));
        assert!(matches!(result, Err(DecodeError::Unsupported(FILTER))));
    }

    #[test]
    fn a_late_subblock_can_be_the_only_edge_requiring_a_filter() {
        let mut pending = [None; 3];
        scan(&mut pending, 0..12, 0..8, 16, |x, _| {
            assert_eq!(x, 7);
            Ok([Some(mv(0, 0, 0)), None])
        })
        .unwrap();
        let result = scan(&mut pending, 0..12, 8..16, 16, |x, y| {
            assert_eq!(x, 8);
            Ok([Some(mv(0, 0, y as i32)), None])
        });
        assert!(result.unwrap());
    }
}
