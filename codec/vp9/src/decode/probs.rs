//! The probabilities everything after the frame headers is read with (a frame context, specification section 7.2
//! and 10.5), how often each value was read in a frame (section 8.3), and the backward adaptation of the
//! probabilities to those counts after the frame (section 8.4), as libvpx does it.

use crate::decode::tables;

/// Coefficient probabilities: by transform size, plane type (luma or chroma), reference (intra or inter), band,
/// context and node.
pub type CoefProbs = [[[[[[u8; 3]; 6]; 6]; 2]; 2]; 4];

/// One frame context: every probability that the compressed header can change and adaptation can learn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probs {
    /// Transform size probabilities, by the largest size allowed (8x8 to 32x32), context and node.
    pub tx: [[[u8; 3]; 2]; 4],
    pub coef: CoefProbs,
    pub skip: [u8; 3],
    pub inter_mode: [[u8; 3]; 7],
    pub interp_filter: [[u8; 2]; 4],
    pub is_inter: [u8; 4],
    pub comp_mode: [u8; 5],
    pub single_ref: [[u8; 2]; 5],
    pub comp_ref: [u8; 5],
    pub y_mode: [[u8; 9]; 4],
    pub uv_mode: [[u8; 9]; 10],
    pub partition: [[u8; 3]; 16],
    pub mv_joint: [u8; 3],
    pub mv_sign: [u8; 2],
    pub mv_class: [[u8; 10]; 2],
    pub mv_class0_bit: [u8; 2],
    pub mv_bits: [[u8; 10]; 2],
    pub mv_class0_fr: [[[u8; 3]; 2]; 2],
    pub mv_fr: [[u8; 3]; 2],
    pub mv_class0_hp: [u8; 2],
    pub mv_hp: [u8; 2],
}

impl Default for Probs {
    fn default() -> Probs {
        Probs {
            tx: tables::DEFAULT_TX_PROBS,
            coef: tables::DEFAULT_COEF_PROBS,
            skip: tables::DEFAULT_SKIP_PROBS,
            inter_mode: tables::DEFAULT_INTER_MODE_PROBS,
            interp_filter: tables::DEFAULT_INTERP_FILTER_PROBS,
            is_inter: tables::DEFAULT_IS_INTER_PROBS,
            comp_mode: tables::DEFAULT_COMP_MODE_PROBS,
            single_ref: tables::DEFAULT_SINGLE_REF_PROBS,
            comp_ref: tables::DEFAULT_COMP_REF_PROBS,
            y_mode: tables::DEFAULT_Y_MODE_PROBS,
            uv_mode: tables::DEFAULT_UV_MODE_PROBS,
            partition: tables::DEFAULT_PARTITION_PROBS,
            mv_joint: tables::DEFAULT_MV_JOINT_PROBS,
            mv_sign: tables::DEFAULT_MV_SIGN_PROBS,
            mv_class: tables::DEFAULT_MV_CLASS_PROBS,
            mv_class0_bit: tables::DEFAULT_MV_CLASS0_BIT_PROBS,
            mv_bits: tables::DEFAULT_MV_BITS_PROBS,
            mv_class0_fr: tables::DEFAULT_MV_CLASS0_FR_PROBS,
            mv_fr: tables::DEFAULT_MV_FR_PROBS,
            mv_class0_hp: tables::DEFAULT_MV_CLASS0_HP_PROBS,
            mv_hp: tables::DEFAULT_MV_HP_PROBS,
        }
    }
}

/// Token counts, in the same places as [`CoefProbs`].
pub type CoefCounts = [[[[[[u32; 4]; 6]; 6]; 2]; 2]; 4];

/// How many times each value was read in this frame, in each context.
#[derive(Clone, Debug, Default)]
pub struct Counts {
    pub y_mode: [[u32; 10]; 4],
    pub uv_mode: [[u32; 10]; 10],
    pub partition: [[u32; 4]; 16],
    pub interp_filter: [[u32; 3]; 4],
    pub inter_mode: [[u32; 4]; 7],
    /// By the largest size allowed, context and the size read.
    pub tx: [[[u32; 4]; 2]; 4],
    pub is_inter: [[u32; 2]; 4],
    pub comp_mode: [[u32; 2]; 5],
    pub single_ref: [[[u32; 2]; 2]; 5],
    pub comp_ref: [[u32; 2]; 5],
    pub skip: [[u32; 2]; 3],
    pub mv_joint: [u32; 4],
    pub mv_sign: [[u32; 2]; 2],
    pub mv_class: [[u32; 11]; 2],
    pub mv_class0_bit: [[u32; 2]; 2],
    pub mv_class0_fr: [[[u32; 4]; 2]; 2],
    pub mv_class0_hp: [[u32; 2]; 2],
    pub mv_bits: [[[u32; 2]; 10]; 2],
    pub mv_fr: [[u32; 4]; 2],
    pub mv_hp: [[u32; 2]; 2],
    /// Tokens by transform size, plane type, reference, band and context: zero, one, more than one, and no more
    /// coefficients (`more_coefs` read as 0).
    pub coef: CoefCounts,
    /// How many times `more_coefs` was read, in the same places.
    pub more_coefs: [[[[[u32; 6]; 6]; 2]; 2]; 4],
}

/// A probability moved toward what was seen (`merge_prob`, section 8.4.1).
pub fn merge_prob(pre: u8, ct0: u32, ct1: u32, count_sat: u32, max_update_factor: u32) -> u8 {
    let den = u64::from(ct0) + u64::from(ct1);
    let prob = (u64::from(ct0) * 256 + (den >> 1))
        .checked_div(den)
        .map_or(128, |p| p.clamp(1, 255));
    let count = den.min(u64::from(count_sat));
    let factor = u64::from(max_update_factor) * count / u64::from(count_sat);
    ((u64::from(pre) * (256 - factor) + prob * factor + 128) >> 8) as u8
}

/// Each node of a tree's probabilities moved toward what was seen, from `pre`, written to `probs`; gives how often
/// the subtree at `i` was taken (`merge_probs`, section 8.4.2).
fn merge_probs(
    tree: &[i8],
    i: usize,
    pre: &[u8],
    counts: &[u32],
    probs: &mut [u8],
    sat: u32,
    factor: u32,
) -> u32 {
    let side = |probs: &mut [u8], n: i8| -> u32 {
        if n <= 0 {
            counts.get((-n) as usize).copied().unwrap_or(0)
        } else {
            merge_probs(tree, n as usize, pre, counts, probs, sat, factor)
        }
    };
    let left = side(probs, tree[i]);
    let right = side(probs, tree[i + 1]);
    let p = i >> 1;
    probs[p] = merge_prob(pre[p], left, right, sat, factor);
    left.wrapping_add(right)
}

const COUNT_SAT: u32 = 20;
const MAX_UPDATE_FACTOR: u32 = 128;

fn adapt_probs(tree: &[i8], pre: &[u8], counts: &[u32], probs: &mut [u8]) {
    merge_probs(tree, 0, pre, counts, probs, COUNT_SAT, MAX_UPDATE_FACTOR);
}

fn adapt_prob(pre: u8, counts: &[u32; 2]) -> u8 {
    merge_prob(pre, counts[0], counts[1], COUNT_SAT, MAX_UPDATE_FACTOR)
}

/// Adapts the coefficient probabilities from `pre`, the frame context the frame started from (section 8.4.3).
pub fn adapt_coef(
    probs: &mut Probs,
    pre: &Probs,
    counts: &Counts,
    frame_is_intra: bool,
    last_was_key: bool,
) {
    let factor = if !frame_is_intra && last_was_key {
        128
    } else {
        112
    };
    for t in 0..4 {
        for i in 0..2 {
            for j in 0..2 {
                for k in 0..6 {
                    for l in 0..if k == 0 { 3 } else { 6 } {
                        let c = &counts.coef[t][i][j][k][l];
                        let more = counts.more_coefs[t][i][j][k][l];
                        let p = &pre.coef[t][i][j][k][l];
                        let out = &mut probs.coef[t][i][j][k][l];
                        out[0] = merge_prob(p[0], c[3], more.wrapping_sub(c[3]), 24, factor);
                        out[1] = merge_prob(p[1], c[0], c[1].wrapping_add(c[2]), 24, factor);
                        out[2] = merge_prob(p[2], c[1], c[2], 24, factor);
                    }
                }
            }
        }
    }
}

/// What else adaptation needs to know about the frame.
pub struct FrameModes {
    pub switchable_filter: bool,
    pub tx_select: bool,
    pub allow_high_precision_mv: bool,
}

/// Adapts every probability but the coefficients' from `pre`, after an inter frame (section 8.4.4).
pub fn adapt_noncoef(probs: &mut Probs, pre: &Probs, counts: &Counts, modes: &FrameModes) {
    for i in 0..4 {
        probs.is_inter[i] = adapt_prob(pre.is_inter[i], &counts.is_inter[i]);
    }
    for i in 0..5 {
        probs.comp_mode[i] = adapt_prob(pre.comp_mode[i], &counts.comp_mode[i]);
        probs.comp_ref[i] = adapt_prob(pre.comp_ref[i], &counts.comp_ref[i]);
        for j in 0..2 {
            probs.single_ref[i][j] = adapt_prob(pre.single_ref[i][j], &counts.single_ref[i][j]);
        }
    }
    for i in 0..7 {
        adapt_probs(
            &tables::INTER_MODE_TREE,
            &pre.inter_mode[i],
            &counts.inter_mode[i],
            &mut probs.inter_mode[i],
        );
    }
    for i in 0..4 {
        adapt_probs(
            &tables::INTRA_MODE_TREE,
            &pre.y_mode[i],
            &counts.y_mode[i],
            &mut probs.y_mode[i],
        );
    }
    for i in 0..10 {
        adapt_probs(
            &tables::INTRA_MODE_TREE,
            &pre.uv_mode[i],
            &counts.uv_mode[i],
            &mut probs.uv_mode[i],
        );
    }
    for i in 0..16 {
        adapt_probs(
            &tables::PARTITION_TREE,
            &pre.partition[i],
            &counts.partition[i],
            &mut probs.partition[i],
        );
    }
    for i in 0..3 {
        probs.skip[i] = adapt_prob(pre.skip[i], &counts.skip[i]);
    }
    if modes.switchable_filter {
        for i in 0..4 {
            let (pre, counts) = (&pre.interp_filter[i], &counts.interp_filter[i]);
            adapt_probs(
                &tables::INTERP_FILTER_TREE,
                pre,
                counts,
                &mut probs.interp_filter[i],
            );
        }
    }
    if modes.tx_select {
        for i in 0..2 {
            adapt_probs(
                &tables::TX_SIZE_8_TREE,
                &pre.tx[1][i],
                &counts.tx[1][i],
                &mut probs.tx[1][i],
            );
            adapt_probs(
                &tables::TX_SIZE_16_TREE,
                &pre.tx[2][i],
                &counts.tx[2][i],
                &mut probs.tx[2][i],
            );
            adapt_probs(
                &tables::TX_SIZE_32_TREE,
                &pre.tx[3][i],
                &counts.tx[3][i],
                &mut probs.tx[3][i],
            );
        }
    }
    adapt_probs(
        &tables::MV_JOINT_TREE,
        &pre.mv_joint,
        &counts.mv_joint,
        &mut probs.mv_joint,
    );
    for i in 0..2 {
        probs.mv_sign[i] = adapt_prob(pre.mv_sign[i], &counts.mv_sign[i]);
        adapt_probs(
            &tables::MV_CLASS_TREE,
            &pre.mv_class[i],
            &counts.mv_class[i],
            &mut probs.mv_class[i],
        );
        probs.mv_class0_bit[i] = adapt_prob(pre.mv_class0_bit[i], &counts.mv_class0_bit[i]);
        for j in 0..10 {
            probs.mv_bits[i][j] = adapt_prob(pre.mv_bits[i][j], &counts.mv_bits[i][j]);
        }
        for j in 0..2 {
            let (pre, counts) = (&pre.mv_class0_fr[i][j], &counts.mv_class0_fr[i][j]);
            adapt_probs(
                &tables::MV_FR_TREE,
                pre,
                counts,
                &mut probs.mv_class0_fr[i][j],
            );
        }
        adapt_probs(
            &tables::MV_FR_TREE,
            &pre.mv_fr[i],
            &counts.mv_fr[i],
            &mut probs.mv_fr[i],
        );
        if modes.allow_high_precision_mv {
            probs.mv_class0_hp[i] = adapt_prob(pre.mv_class0_hp[i], &counts.mv_class0_hp[i]);
            probs.mv_hp[i] = adapt_prob(pre.mv_hp[i], &counts.mv_hp[i]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_moves_a_probability_by_how_much_was_seen() {
        // Nothing seen: unchanged
        assert_eq!(merge_prob(77, 0, 0, 20, 128), 77);
        // Saturated (20 or more) with all zeros: halfway (factor 128) from 100 to 255
        assert_eq!(
            merge_prob(100, 40, 0, 20, 128),
            ((100 * 128 + 255 * 128 + 128) >> 8) as u8
        );
        // 10 of 20 seen: a quarter of the way (factor 64) toward 128
        assert_eq!(
            merge_prob(200, 5, 5, 20, 128),
            ((200 * 192 + 128 * 64 + 128) >> 8) as u8
        );
        // The estimate is kept to 1..255
        assert_eq!(
            merge_prob(1, 0, 1000, 24, 112),
            ((256 - 112 + 112 + 128) >> 8) as u8
        );
    }

    #[test]
    fn tree_merging_counts_each_side_of_each_node() {
        // The partition tree: NONE | (HORZ | (VERT | SPLIT)). With 20 of each, node 0 sees 20 against 60.
        let pre = [128u8; 3];
        let mut probs = [0u8; 3];
        adapt_probs(&tables::PARTITION_TREE, &pre, &[20, 20, 20, 20], &mut probs);
        assert_eq!(
            probs,
            [
                merge_prob(128, 20, 60, 20, 128),
                merge_prob(128, 20, 40, 20, 128),
                128
            ]
        );
    }

    #[test]
    fn coefficient_adaptation_uses_the_more_coefs_counts() {
        let pre = Probs::default();
        let mut probs = pre.clone();
        let mut counts = Counts::default();
        counts.coef[0][0][0][1][0] = [10, 6, 2, 4];
        counts.more_coefs[0][0][0][1][0] = 22;
        adapt_coef(&mut probs, &pre, &counts, true, false);
        let p = pre.coef[0][0][0][1][0];
        assert_eq!(
            probs.coef[0][0][0][1][0],
            [
                merge_prob(p[0], 4, 18, 24, 112),
                merge_prob(p[1], 10, 8, 24, 112),
                merge_prob(p[2], 6, 2, 24, 112)
            ]
        );
        // Everything else is as it was
        probs.coef[0][0][0][1][0] = p;
        assert_eq!(probs, pre);
    }
}
