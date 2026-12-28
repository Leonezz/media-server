//! H.266 V4 §§7.3.11.2, 8.4.4. Global dual trees share one arithmetic
//! stream and context bank but maintain separate split neighbourhoods.

use oxideav_h266::leaf_cu::IspSplitType;

use super::{
    Branch, Cu, CuPredMode, CuToolFlags, DecodeError, INTRA_PLANAR, LeafCuInfo, LeafCuReader,
    LeafCuResidual, Leaves, Modes, Neighbours, Reader, Result, Split, SplitConstraints, backend,
};

pub(super) struct Chroma {
    pub(super) splits: SplitConstraints,
    pub(super) neighbours: Neighbours,
}

// CclmEnabled for a chroma leaf. At most the first two chroma splits
// in each 64x64 region matter. Each horizontal half has its own decision.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cclm {
    Disabled,
    Enabled,
    Root64,
    HorizontalHalf,
}

impl Cclm {
    fn for_luma(root: Cu, first: Cu, isp: IspSplitType) -> Self {
        if root.w < 64 {
            Self::Enabled
        } else if first.cqt_depth > root.cqt_depth
            || (first.w == 64 && first.h == 64 && isp == IspSplitType::NoSplit)
        {
            Self::Root64
        } else {
            Self::Disabled
        }
    }

    pub(super) fn split(self, split: Split) -> Self {
        match (self, split) {
            (Self::Root64, Split::Qt) | (Self::HorizontalHalf, Split::Bt(true)) => Self::Enabled,
            (Self::Root64, Split::Bt(false)) => Self::HorizontalHalf,
            (Self::Root64 | Self::HorizontalHalf, _) => Self::Disabled,
            _ => self,
        }
    }
}

impl Reader<'_, '_> {
    // §§7.3.11.5, 8.4.4, 8.7.1. The entire chroma CU shares one
    // prediction mode and the luma QP at its centre, including when
    // the transform tree has several leaves.
    pub(super) fn read_chroma(
        &mut self,
        tools: CuToolFlags,
        info: &mut LeafCuInfo,
        residual: &mut LeafCuResidual,
        modes: Modes,
        cclm: bool,
    ) -> Result<()> {
        let (w, h) = (info.cb_width, info.cb_height);
        if info.x0 + w > self.splits.pic_w || info.y0 + h > self.splits.pic_h {
            return Err(DecodeError::InconsistentPicture);
        }
        let centre = self.neighbours.index(info.x0 + w / 2, info.y0 + h / 2);
        let cell = self.neighbours.cells[centre];
        // §8.4.3 uses DC when the collocated luma CU uses IBC.
        let luma = match cell.mode.pred_mode {
            Some(CuPredMode::Ibc) => oxideav_h266::leaf_cu::INTRA_DC,
            Some(CuPredMode::Intra) if cell.mode.mip => INTRA_PLANAR,
            Some(CuPredMode::Intra) => cell.mode.intra_pred_mode_y,
            _ => return Err(DecodeError::InconsistentPicture),
        };

        if w.max(h) > tools.max_tb_size_y
            && (self.chroma.is_none()
                || tools.palette
                || tools.max_tb_size_y != 32
                || w.max(h) > 64)
        {
            return Err(DecodeError::Unsupported("chroma transform tree"));
        }
        LeafCuReader::new(&mut self.arith, &mut self.ctx.leaf, tools)
            .with_tree_type(info.tree)
            .with_mode_type(modes as u8)
            .decode_dual_chroma(info, residual, luma, tools.cclm_enabled && cclm)
            .map_err(backend)?;
        info.cu_qp_delta_val = i32::from(cell.qp_delta);
        Ok(())
    }

    pub(super) fn read_dual(&mut self, root: Cu, out: &mut Leaves) -> Result<()> {
        // At CTU size 128 the top-level QT is implicit. Process both
        // trees in one quadrant before advancing to the next quadrant.
        let size = root.w.min(64);
        for y in (root.y..(root.y + root.h).min(self.splits.pic_h)).step_by(size as usize) {
            for x in (root.x..(root.x + root.w).min(self.splits.pic_w)).step_by(size as usize) {
                let node = Cu {
                    x,
                    y,
                    w: size,
                    h: size,
                    cqt_depth: u32::from(root.w > 64),
                    mtt_depth: 0,
                };
                let index = out.0.len();
                self.visit(node, 0, None, Branch::Luma, out)?;
                // The first luma leaf always contains (xCb64, yCb64).
                let first = out.0.get(index).ok_or(DecodeError::InconsistentPicture)?;
                let info = out.1.get(index).ok_or(DecodeError::InconsistentPicture)?;
                let cclm = Cclm::for_luma(node, first.cu, info.isp_split);
                self.visit(node, 0, None, Branch::Chroma(cclm), out)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cclm_combines_luma_isp_and_chroma_split_history_within_one_region() {
        let root = Cu {
            x: 64,
            y: 64,
            w: 64,
            h: 64,
            cqt_depth: 1,
            mtt_depth: 0,
        };
        let qt = Cu {
            w: 32,
            h: 32,
            cqt_depth: 2,
            ..root
        };
        let bt = Cu {
            w: 32,
            mtt_depth: 1,
            ..root
        };
        let isp = IspSplitType::HorSplit;
        let none = IspSplitType::NoSplit;
        // Even if the chroma root takes a QT split, an unsplit luma
        // block with ISP or an initial luma MTT suppresses the CCLM flag.
        for disabled in [
            Cclm::for_luma(root, root, isp),
            Cclm::for_luma(root, bt, none),
        ] {
            assert!(disabled == Cclm::Disabled);
            assert!(disabled.split(Split::Qt) == Cclm::Disabled);
        }
        for allowed in [
            Cclm::for_luma(root, root, none),
            Cclm::for_luma(root, qt, isp),
        ] {
            assert!(allowed == Cclm::Root64);
            assert!(allowed.split(Split::Qt).split(Split::Tt(true)) == Cclm::Enabled);
            assert!(allowed.split(Split::Tt(false)) == Cclm::Disabled);
            assert!(allowed.split(Split::Bt(true)) == Cclm::Disabled);
            let half = allowed.split(Split::Bt(false));
            assert!(half == Cclm::HorizontalHalf);
            assert!(half.split(Split::Bt(true)) == Cclm::Enabled);
            assert!(half.split(Split::Bt(false)) == Cclm::Disabled);
            assert!(half.split(Split::Tt(true)) == Cclm::Disabled);
        }
        // At CTU size 32 the above split constraints do not apply.
        let small = Cu { cqt_depth: 0, ..qt };
        assert!(Cclm::for_luma(small, small, isp).split(Split::Bt(true)) == Cclm::Enabled);
    }
}
