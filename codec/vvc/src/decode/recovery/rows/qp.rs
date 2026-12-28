//! H.266 §§7.3.11.3–4 and 8.7.1. CABAC contexts synchronize at
//! wavefront boundaries. QP prediction follows actual coding order.

use super::{Cu, LeafCuInfo, Neighbours, Result};

pub(super) struct Groups {
    max_subdiv: u32,
    slice: i32,
    bd_offset: i32,
    previous: i32,
    current: i32,
    coded: bool,
}

impl Groups {
    pub(super) fn new(max_subdiv: u32, slice: i32, bitdepth_minus8: u32) -> Self {
        Self {
            max_subdiv,
            slice,
            bd_offset: 6 * bitdepth_minus8 as i32,
            previous: slice,
            current: slice,
            coded: false,
        }
    }

    pub(super) fn coded(&self) -> bool {
        self.coded
    }

    pub(super) fn enter(&mut self, cu: Cu, middle_tt: bool, n: &Neighbours) {
        let size = (n.stride as u32 - 1) * 4;
        // Each halving increments cbSubdiv. For a ternary split all
        // children use the outer child's depth to test qgNextOnY.
        // Any descendant of an excluded centre exceeds the limit too.
        let subdiv = 2 * size.ilog2() - cu.w.ilog2() - cu.h.ilog2();
        if subdiv + u32::from(middle_tt) > self.max_subdiv {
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
        let mut qp = Groups::new(1, 30, 2);
        let centre = Cu {
            x: 16,
            y: 0,
            w: 32,
            h: 64,
            cqt_depth: 0,
            mtt_depth: 1,
        };
        qp.commit(&mut leaf(Some(0))).unwrap();
        qp.enter(centre, true, &n);
        assert!(qp.coded());
        // Identical subdivision in a binary split opens a new group.
        qp.enter(Cu { x: 32, ..centre }, false, &n);
        assert!(!qp.coded());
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
                let mut qp = Groups::new(0, slice, bits);
                let mut first = leaf(Some(delta));
                qp.commit(&mut first).unwrap();
                assert_eq!(first.cu_qp_delta_val + slice, expected);
                let mut next = leaf(None);
                qp.commit(&mut next).unwrap();
                assert_eq!(next.cu_qp_delta_val + slice, expected);
            }
            for invalid in [-half - 1, half] {
                let mut qp = Groups::new(0, 0, bits);
                assert!(qp.commit(&mut leaf(Some(invalid))).is_err());
                assert!(!qp.coded());
            }
        }
    }
}
