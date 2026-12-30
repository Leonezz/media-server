//! H.266 §§7.3.11.3–4 and 8.7.1. CABAC contexts synchronize at
//! wavefront boundaries. QP prediction follows actual coding order.

use super::{Branch, Cu, CuToolFlags, LeafCuInfo, Neighbours, QpSubdivisions, Result, TreeType};

// §7.4.12.10. A decoded zero closes the offset syntax just like
// a nonzero selection. List index zero is a real adjustment.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChromaOffset {
    Pending,
    Unadjusted,
    Entry(u32),
}

pub(super) struct Groups {
    subdiv: QpSubdivisions,
    slice: i32,
    bd_offset: i32,
    previous: i32,
    current: i32,
    coded: bool,
    chroma: ChromaOffset,
}

impl Groups {
    pub(super) fn new(subdiv: QpSubdivisions, slice: i32, bitdepth_minus8: u32) -> Self {
        Self {
            subdiv,
            slice,
            bd_offset: 6 * bitdepth_minus8 as i32,
            previous: slice,
            current: slice,
            coded: false,
            chroma: ChromaOffset::Pending,
        }
    }

    pub(super) fn prepare(&self, tools: &mut CuToolFlags, info: &mut LeafCuInfo) {
        tools.cu_qp_delta_already_coded = self.coded;
        tools.cu_chroma_qp_offset_already_coded = self.chroma != ChromaOffset::Pending;
        if info.tree != TreeType::DualTreeLuma
            && let ChromaOffset::Entry(i) = self.chroma
        {
            info.cu_chroma_qp_offset_flag = true;
            info.cu_chroma_qp_offset_idx = i;
        }
    }

    pub(super) fn enter(&mut self, cu: Cu, middle_tt: bool, branch: Branch, n: &Neighbours) {
        let size = (n.stride as u32 - 1) * 4;
        // Each halving increments cbSubdiv. For a ternary split all
        // children use the outer child's depth to test qgNextOnY/C.
        // Any descendant of an excluded centre exceeds the limit too.
        let subdiv = 2 * size.ilog2() - cu.w.ilog2() - cu.h.ilog2() + u32::from(middle_tt);
        // Global dual trees open independent groups. In a local split
        // qgOnC propagates through the intra children of the joint tree.
        if branch != Branch::Luma && self.subdiv.chroma.is_some_and(|max| subdiv <= max) {
            self.chroma = ChromaOffset::Pending;
        }
        if branch.kind() == TreeType::DualTreeChroma
            || self.subdiv.luma.is_none_or(|max| subdiv > max)
        {
            return;
        }
        let pos = n.index(cu.x, cu.y);
        let left = n.cells[pos - 1];
        let above = n.cells[pos - n.stride];
        let neighbour = |cell: super::Cell, boundary| {
            if boundary || cell.mode.pred_mode.is_none() {
                self.previous
            } else {
                self.slice + i32::from(cell.qp_delta)
            }
        };
        // §8.7.1 (1119). Only a tile row's first group can use
        // another CTU's QpY directly, including in the non-WPP case.
        self.current = if cu.x == 0 && cu.y.is_multiple_of(size) && above.mode.pred_mode.is_some() {
            self.slice + i32::from(above.qp_delta)
        } else {
            let a = neighbour(left, cu.x.is_multiple_of(size));
            let b = neighbour(above, cu.y.is_multiple_of(size));
            (a + b + 1) >> 1
        };
        self.coded = false;
    }

    pub(super) fn commit(&mut self, info: &mut LeafCuInfo) -> Result<()> {
        if info.cu_chroma_qp_offset_read {
            self.chroma = if info.cu_chroma_qp_offset_flag {
                ChromaOffset::Entry(info.cu_chroma_qp_offset_idx)
            } else {
                ChromaOffset::Unadjusted
            };
        }
        if info.tree == TreeType::DualTreeChroma {
            return Ok(());
        }
        // The group uses the prediction until a TU signals the delta.
        // A signalled zero also closes the syntax for subsequent CUs.
        if info.cu_qp_delta_read {
            let delta = info.cu_qp_delta_val;
            let offset = self.bd_offset;
            let half = 32 + offset / 2;
            if !(-half..half).contains(&delta) {
                return Err(crate::VvcCodecError::InvalidField {
                    field: "cu_qp_delta_abs",
                    value: u64::from(delta.unsigned_abs()),
                }
                .into());
            }
            self.coded = true;
            self.current = (self.current + delta + 64 + 2 * offset) % (64 + offset) - offset;
        }
        // The public reconstruction and block-capture inputs both
        // consume an effective delta relative to this slice.
        info.cu_qp_delta_val = self.current - self.slice;
        self.previous = self.current;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luma(max: u32) -> QpSubdivisions {
        QpSubdivisions {
            luma: Some(max),
            chroma: None,
        }
    }

    fn leaf(delta: Option<i32>) -> LeafCuInfo {
        LeafCuInfo {
            cu_qp_delta_read: delta.is_some(),
            cu_qp_delta_val: delta.unwrap_or(0),
            ..Default::default()
        }
    }

    #[test]
    fn a_coded_zero_is_inherited_across_the_middle_ternary_child() {
        let n = Neighbours::new(64, 1);
        let mut qp = Groups::new(luma(1), 30, 2);
        let centre = Cu {
            x: 16,
            y: 0,
            w: 32,
            h: 64,
            cqt_depth: 0,
            mtt_depth: 1,
        };
        qp.commit(&mut leaf(Some(0))).unwrap();
        qp.enter(centre, true, Branch::Luma, &n);
        assert!(qp.coded);
        // Identical subdivision in a binary split opens a new group.
        qp.enter(Cu { x: 32, ..centre }, false, Branch::Luma, &n);
        assert!(!qp.coded);
    }

    #[test]
    fn chroma_groups_distinguish_an_unread_flag_from_zero_and_list_entry_zero() {
        let n = Neighbours::new(64, 1);
        let root = Cu {
            x: 0,
            y: 0,
            w: 64,
            h: 64,
            cqt_depth: 0,
            mtt_depth: 0,
        };
        let mut qp = Groups::new(
            QpSubdivisions {
                luma: Some(2),
                chroma: Some(1),
            },
            30,
            2,
        );
        let mut tools = CuToolFlags::default();
        let chroma = Branch::Chroma(super::super::Cclm::Enabled);
        for selected in [false, true] {
            qp.enter(root, false, chroma, &n);
            let mut info = LeafCuInfo {
                tree: TreeType::DualTreeChroma,
                ..leaf(None)
            };
            qp.prepare(&mut tools, &mut info);
            assert!(!tools.cu_chroma_qp_offset_already_coded);
            info.cu_chroma_qp_offset_read = true;
            info.cu_chroma_qp_offset_flag = selected;
            qp.commit(&mut info).unwrap();
            // A luma group and a chroma node below the chroma limit
            // both preserve the previous chroma selection.
            qp.enter(root, false, Branch::Luma, &n);
            qp.enter(
                Cu {
                    w: 32,
                    h: 32,
                    ..root
                },
                false,
                chroma,
                &n,
            );
            let mut next = leaf(None);
            qp.prepare(&mut tools, &mut next);
            assert!(tools.cu_chroma_qp_offset_already_coded);
            assert_eq!(next.cu_chroma_qp_offset_flag, selected);
            assert_eq!(next.cu_chroma_qp_offset_idx, 0);
        }
    }

    #[test]
    fn qp_wrap_and_delta_bounds_follow_the_active_bit_depth() {
        for bits in [0, 2, 8] {
            let offset = bits as i32 * 6;
            let half = 32 + offset / 2;
            for (slice, delta, expected) in [
                (63, 1, -offset),
                (-offset, -1, 63),
                (0, -half, half),
                (0, half - 1, half - 1),
            ] {
                let mut qp = Groups::new(luma(0), slice, bits);
                let mut first = leaf(Some(delta));
                qp.commit(&mut first).unwrap();
                assert_eq!(first.cu_qp_delta_val + slice, expected);
                let mut next = leaf(None);
                qp.commit(&mut next).unwrap();
                assert_eq!(next.cu_qp_delta_val + slice, expected);
            }
            for invalid in [-half - 1, half] {
                let mut qp = Groups::new(luma(0), 0, bits);
                assert!(qp.commit(&mut leaf(Some(invalid))).is_err());
                assert!(!qp.coded);
            }
        }
    }
}
