//! Motion fields (sections 7.9 and 7.19): the motion vectors a frame keeps for later frames, and their
//! projection onto the current frame for temporal motion vector prediction.

use crate::consts::*;
use crate::frame::{FrameState, INVALID_MV, Mv};
use crate::frame_header::FrameHeader;
use crate::refs::RefSlot;
use crate::sequence::SequenceHeader;
use crate::tables::DIV_MULT;

/// The motion field motion vector storage process: per 4x4 block, the reference and motion vector to keep.
pub fn store(
    st: &FrameState,
    h: &FrameHeader,
    seq: &SequenceHeader,
    refs: &[RefSlot; 8],
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(Vec<i8>, Vec<Mv>), crate::Av1Error> {
    let n = st.mi_rows * st.mi_cols;
    let mut ref_frames = vec![NONE; n];
    let mut mvs = vec![[0, 0]; n];
    for row in 0..st.mi_rows {
        crate::inspect::check(cancelled)?;
        for col in 0..st.mi_cols {
            let m = st.mi(row, col);
            let i = row * st.mi_cols + col;
            for list in 0..2 {
                let r = m.ref_frame[list];
                if r > INTRA_FRAME {
                    let ref_idx = h.ref_frame_idx[(r - LAST_FRAME) as usize];
                    let dist =
                        FrameHeader::relative_dist(seq, refs[ref_idx].order_hint, h.order_hint);
                    if dist < 0 {
                        let mv = m.mv[list];
                        if mv[0].abs() < (1 << 12) && mv[1].abs() < (1 << 12) {
                            ref_frames[i] = r;
                            mvs[i] = mv;
                        }
                    }
                }
            }
        }
    }
    Ok((ref_frames, mvs))
}

fn mv_projection(mv: Mv, numerator: i32, denominator: i32) -> Mv {
    let den = denominator.clamp(0, MAX_FRAME_DISTANCE) as usize;
    let num = numerator.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE);
    let mut out = [0; 2];
    for i in 0..2 {
        let scaled = round2_signed_64(
            i64::from(mv[i]) * i64::from(num) * i64::from(DIV_MULT[den]),
            14,
        );
        out[i] = scaled.clamp(-(1 << 14) + 1, (1 << 14) - 1) as i32;
    }
    out
}

fn project(v8: i32, delta: i32, dst_sign: i32, max8: i32, max_off8: i32) -> Option<i32> {
    let base8 = (v8 >> 3) << 3;
    let offset8 = if delta >= 0 {
        delta >> (3 + 1 + 2)
    } else {
        -((-delta) >> (3 + 1 + 2))
    };
    let v = v8 + dst_sign * offset8;
    if v < 0 || v >= max8 || v < base8 - max_off8 || v >= base8 + 8 + max_off8 {
        None
    } else {
        Some(v)
    }
}

/// The motion field estimation process: `MotionFieldMvs`, per reference frame, per 8x8 block.
pub fn estimate(
    st: &mut FrameState,
    h: &FrameHeader,
    seq: &SequenceHeader,
    refs: &[RefSlot; 8],
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(), crate::Av1Error> {
    let w8 = st.mi_cols >> 1;
    let h8 = st.mi_rows >> 1;
    let mut field = vec![vec![[INVALID_MV; 2]; w8 * h8]; 8];
    let dist = |a: u32, b: u32| FrameHeader::relative_dist(seq, a, b);
    let last_idx = h.ref_frame_idx[0];
    let cur_gold_hint = h.order_hints[GOLDEN_FRAME as usize];
    let last_alt_hint = refs[last_idx].saved_order_hints[ALTREF_FRAME as usize];
    let mut projection =
        |src: i8, dst_sign: i32, field: &mut Vec<Vec<Mv>>| -> Result<bool, crate::Av1Error> {
            let src_idx = h.ref_frame_idx[(src - LAST_FRAME) as usize];
            let slot = &refs[src_idx];
            if slot.mi_rows != st.mi_rows
                || slot.mi_cols != st.mi_cols
                || slot.frame_type == INTRA_ONLY_FRAME
                || slot.frame_type == KEY_FRAME
            {
                return Ok(false);
            }
            let Some(saved) = slot.frame.as_ref() else {
                return Ok(false);
            };
            for y8 in 0..h8 {
                crate::inspect::check(cancelled)?;
                for x8 in 0..w8 {
                    let row = 2 * y8 + 1;
                    let col = 2 * x8 + 1;
                    let i = row * st.mi_cols + col;
                    let src_ref = saved.mf_ref_frames.get(i).copied().unwrap_or(NONE);
                    if src_ref > INTRA_FRAME {
                        let ref_to_cur = dist(h.order_hints[src as usize], h.order_hint);
                        let ref_offset = dist(
                            h.order_hints[src as usize],
                            slot.saved_order_hints[src_ref as usize],
                        );
                        let pos_valid = ref_to_cur.abs() <= MAX_FRAME_DISTANCE
                            && ref_offset.abs() <= MAX_FRAME_DISTANCE
                            && ref_offset > 0;
                        if pos_valid {
                            let mv = saved.mf_mvs[i];
                            let proj = mv_projection(mv, ref_to_cur * dst_sign, ref_offset);
                            let py = project(y8 as i32, proj[0], dst_sign, h8 as i32, 0);
                            let px = project(x8 as i32, proj[1], dst_sign, w8 as i32, 8);
                            if let (Some(py), Some(px)) = (py, px) {
                                for dst in LAST_FRAME..=ALTREF_FRAME {
                                    let ref_to_dst =
                                        dist(h.order_hint, h.order_hints[dst as usize]);
                                    let proj = mv_projection(mv, ref_to_dst, ref_offset);
                                    field[dst as usize][py as usize * w8 + px as usize] = proj;
                                }
                            }
                        }
                    }
                }
            }
            Ok(true)
        };
    if last_alt_hint != cur_gold_hint {
        projection(LAST_FRAME, -1, &mut field)?;
    }
    let mut ref_stamp = 3 - 2i32;
    if dist(h.order_hints[BWDREF_FRAME as usize], h.order_hint) > 0
        && projection(BWDREF_FRAME, 1, &mut field)?
    {
        ref_stamp -= 1;
    }
    if dist(h.order_hints[ALTREF2_FRAME as usize], h.order_hint) > 0
        && projection(ALTREF2_FRAME, 1, &mut field)?
    {
        ref_stamp -= 1;
    }
    if dist(h.order_hints[ALTREF_FRAME as usize], h.order_hint) > 0
        && ref_stamp >= 0
        && projection(ALTREF_FRAME, 1, &mut field)?
    {
        ref_stamp -= 1;
    }
    if ref_stamp >= 0 {
        projection(LAST2_FRAME, -1, &mut field)?;
    }
    st.motion_field = field;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projections_scale_by_distance() {
        // The same distance keeps the vector
        assert_eq!(mv_projection([64, -32], 2, 2), [64, -32]);
        // Half the distance halves it, the opposite direction negates it
        assert_eq!(mv_projection([64, -32], 1, 2), [32, -16]);
        assert_eq!(mv_projection([64, -32], -2, 2), [-64, 32]);
        // Distances past 31 are clipped
        assert_eq!(
            mv_projection([100, 0], 40, 1),
            mv_projection([100, 0], 31, 1)
        );
    }

    #[test]
    fn projected_positions_stay_near_their_block() {
        assert_eq!(project(10, 0, 1, 40, 8), Some(10));
        // 64 eighths of a 4x4 block row: one 8x8 block on
        assert_eq!(project(10, 64, 1, 40, 8), Some(11));
        assert_eq!(project(10, 64, -1, 40, 0), Some(9));
        assert_eq!(project(0, -64, 1, 40, 8), None);
        // Too far from the 64-pixel-wide column it started in
        assert_eq!(project(10, 64 * 20, 1, 40, 8), None);
    }
}
