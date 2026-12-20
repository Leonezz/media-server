//! The set of adaptive CDFs a frame's tiles start from (the arrays named in the semantics for `init_coeff_cdfs`
//! and `init_non_coeff_cdfs`), initialised from the specification's defaults, saved with each reference frame and
//! loaded again with their counts cleared.

use crate::decode::default_cdfs::*;

/// Visits every CDF in a nested array of them.
pub trait CdfArray {
    fn each(&mut self, f: &mut dyn FnMut(&mut [u16]));
}

impl<const N: usize> CdfArray for [u16; N] {
    fn each(&mut self, f: &mut dyn FnMut(&mut [u16])) {
        f(self)
    }
}

impl<T: CdfArray, const M: usize> CdfArray for [T; M] {
    fn each(&mut self, f: &mut dyn FnMut(&mut [u16])) {
        for x in self.iter_mut() {
            x.each(f);
        }
    }
}

macro_rules! cdfs {
    ($($field:ident: $ty:ty = $init:expr,)*) => {
        /// Every CDF the symbol decoder adapts, for one frame or tile.
        #[derive(Clone)]
        pub struct Cdfs {
            $(pub $field: $ty,)*
        }

        impl Cdfs {
            fn defaults(q: usize) -> Cdfs {
                Cdfs { $($field: $init(q),)* }
            }

            /// Calls f with every CDF.
            pub fn each(&mut self, f: &mut dyn FnMut(&mut [u16])) {
                $(self.$field.each(f);)*
            }
        }
    };
}

fn same<T: Copy>(v: &T) -> impl Fn(usize) -> T + '_ {
    move |_| *v
}

fn mv_ctx<T: Copy>(v: &T) -> impl Fn(usize) -> [T; 2] + '_ {
    move |_| [*v, *v]
}

cdfs! {
    intra_frame_y_mode: [[[u16; 14]; 5]; 5] = same(&DEFAULT_INTRA_FRAME_Y_MODE_CDF),
    y_mode: [[u16; 14]; 4] = same(&DEFAULT_Y_MODE_CDF),
    uv_mode_cfl_not_allowed: [[u16; 14]; 13] = same(&DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF),
    uv_mode_cfl_allowed: [[u16; 15]; 13] = same(&DEFAULT_UV_MODE_CFL_ALLOWED_CDF),
    angle_delta: [[u16; 8]; 8] = same(&DEFAULT_ANGLE_DELTA_CDF),
    intrabc: [u16; 3] = same(&DEFAULT_INTRABC_CDF),
    partition_w8: [[u16; 5]; 4] = same(&DEFAULT_PARTITION_W8_CDF),
    partition_w16: [[u16; 11]; 4] = same(&DEFAULT_PARTITION_W16_CDF),
    partition_w32: [[u16; 11]; 4] = same(&DEFAULT_PARTITION_W32_CDF),
    partition_w64: [[u16; 11]; 4] = same(&DEFAULT_PARTITION_W64_CDF),
    partition_w128: [[u16; 9]; 4] = same(&DEFAULT_PARTITION_W128_CDF),
    segment_id: [[u16; 9]; 3] = same(&DEFAULT_SEGMENT_ID_CDF),
    segment_id_predicted: [[u16; 3]; 3] = same(&DEFAULT_SEGMENT_ID_PREDICTED_CDF),
    tx_8x8: [[u16; 3]; 3] = same(&DEFAULT_TX_8X8_CDF),
    tx_16x16: [[u16; 4]; 3] = same(&DEFAULT_TX_16X16_CDF),
    tx_32x32: [[u16; 4]; 3] = same(&DEFAULT_TX_32X32_CDF),
    tx_64x64: [[u16; 4]; 3] = same(&DEFAULT_TX_64X64_CDF),
    txfm_split: [[u16; 3]; 21] = same(&DEFAULT_TXFM_SPLIT_CDF),
    filter_intra_mode: [u16; 6] = same(&DEFAULT_FILTER_INTRA_MODE_CDF),
    filter_intra: [[u16; 3]; 22] = same(&DEFAULT_FILTER_INTRA_CDF),
    interp_filter: [[u16; 4]; 16] = same(&DEFAULT_INTERP_FILTER_CDF),
    motion_mode: [[u16; 4]; 22] = same(&DEFAULT_MOTION_MODE_CDF),
    new_mv: [[u16; 3]; 6] = same(&DEFAULT_NEW_MV_CDF),
    zero_mv: [[u16; 3]; 2] = same(&DEFAULT_ZERO_MV_CDF),
    ref_mv: [[u16; 3]; 6] = same(&DEFAULT_REF_MV_CDF),
    compound_mode: [[u16; 9]; 8] = same(&DEFAULT_COMPOUND_MODE_CDF),
    drl_mode: [[u16; 3]; 3] = same(&DEFAULT_DRL_MODE_CDF),
    is_inter: [[u16; 3]; 4] = same(&DEFAULT_IS_INTER_CDF),
    comp_mode: [[u16; 3]; 5] = same(&DEFAULT_COMP_MODE_CDF),
    skip_mode: [[u16; 3]; 3] = same(&DEFAULT_SKIP_MODE_CDF),
    skip: [[u16; 3]; 3] = same(&DEFAULT_SKIP_CDF),
    comp_ref: [[[u16; 3]; 3]; 3] = same(&DEFAULT_COMP_REF_CDF),
    comp_bwd_ref: [[[u16; 3]; 2]; 3] = same(&DEFAULT_COMP_BWD_REF_CDF),
    single_ref: [[[u16; 3]; 6]; 3] = same(&DEFAULT_SINGLE_REF_CDF),
    mv_joint: [[u16; 5]; 2] = mv_ctx(&DEFAULT_MV_JOINT_CDF),
    mv_class: [[[u16; 12]; 2]; 2] = mv_ctx(&DEFAULT_MV_CLASS_CDF),
    mv_class0_bit: [[[u16; 3]; 2]; 2] = mv_ctx(&[DEFAULT_MV_CLASS0_BIT_CDF; 2]),
    mv_fr: [[[u16; 5]; 2]; 2] = mv_ctx(&DEFAULT_MV_FR_CDF),
    mv_class0_fr: [[[[u16; 5]; 2]; 2]; 2] = mv_ctx(&DEFAULT_MV_CLASS0_FR_CDF),
    mv_class0_hp: [[[u16; 3]; 2]; 2] = mv_ctx(&[DEFAULT_MV_CLASS0_HP_CDF; 2]),
    mv_sign: [[[u16; 3]; 2]; 2] = mv_ctx(&[DEFAULT_MV_SIGN_CDF; 2]),
    mv_bit: [[[[u16; 3]; 10]; 2]; 2] = mv_ctx(&[DEFAULT_MV_BIT_CDF; 2]),
    mv_hp: [[[u16; 3]; 2]; 2] = mv_ctx(&[DEFAULT_MV_HP_CDF; 2]),
    palette_y_mode: [[[u16; 3]; 3]; 7] = same(&DEFAULT_PALETTE_Y_MODE_CDF),
    palette_uv_mode: [[u16; 3]; 2] = same(&DEFAULT_PALETTE_UV_MODE_CDF),
    palette_y_size: [[u16; 8]; 7] = same(&DEFAULT_PALETTE_Y_SIZE_CDF),
    palette_uv_size: [[u16; 8]; 7] = same(&DEFAULT_PALETTE_UV_SIZE_CDF),
    palette_size_2_y_color: [[u16; 3]; 5] = same(&DEFAULT_PALETTE_SIZE_2_Y_COLOR_CDF),
    palette_size_3_y_color: [[u16; 4]; 5] = same(&DEFAULT_PALETTE_SIZE_3_Y_COLOR_CDF),
    palette_size_4_y_color: [[u16; 5]; 5] = same(&DEFAULT_PALETTE_SIZE_4_Y_COLOR_CDF),
    palette_size_5_y_color: [[u16; 6]; 5] = same(&DEFAULT_PALETTE_SIZE_5_Y_COLOR_CDF),
    palette_size_6_y_color: [[u16; 7]; 5] = same(&DEFAULT_PALETTE_SIZE_6_Y_COLOR_CDF),
    palette_size_7_y_color: [[u16; 8]; 5] = same(&DEFAULT_PALETTE_SIZE_7_Y_COLOR_CDF),
    palette_size_8_y_color: [[u16; 9]; 5] = same(&DEFAULT_PALETTE_SIZE_8_Y_COLOR_CDF),
    palette_size_2_uv_color: [[u16; 3]; 5] = same(&DEFAULT_PALETTE_SIZE_2_UV_COLOR_CDF),
    palette_size_3_uv_color: [[u16; 4]; 5] = same(&DEFAULT_PALETTE_SIZE_3_UV_COLOR_CDF),
    palette_size_4_uv_color: [[u16; 5]; 5] = same(&DEFAULT_PALETTE_SIZE_4_UV_COLOR_CDF),
    palette_size_5_uv_color: [[u16; 6]; 5] = same(&DEFAULT_PALETTE_SIZE_5_UV_COLOR_CDF),
    palette_size_6_uv_color: [[u16; 7]; 5] = same(&DEFAULT_PALETTE_SIZE_6_UV_COLOR_CDF),
    palette_size_7_uv_color: [[u16; 8]; 5] = same(&DEFAULT_PALETTE_SIZE_7_UV_COLOR_CDF),
    palette_size_8_uv_color: [[u16; 9]; 5] = same(&DEFAULT_PALETTE_SIZE_8_UV_COLOR_CDF),
    delta_q: [u16; 5] = same(&DEFAULT_DELTA_Q_CDF),
    delta_lf: [u16; 5] = same(&DEFAULT_DELTA_LF_CDF),
    delta_lf_multi: [[u16; 5]; 4] = same(&[DEFAULT_DELTA_LF_CDF; 4]),
    intra_tx_type_set1: [[[u16; 8]; 13]; 2] = same(&DEFAULT_INTRA_TX_TYPE_SET1_CDF),
    intra_tx_type_set2: [[[u16; 6]; 13]; 3] = same(&DEFAULT_INTRA_TX_TYPE_SET2_CDF),
    inter_tx_type_set1: [[u16; 17]; 2] = same(&DEFAULT_INTER_TX_TYPE_SET1_CDF),
    inter_tx_type_set2: [u16; 13] = same(&DEFAULT_INTER_TX_TYPE_SET2_CDF),
    inter_tx_type_set3: [[u16; 3]; 4] = same(&DEFAULT_INTER_TX_TYPE_SET3_CDF),
    use_obmc: [[u16; 3]; 22] = same(&DEFAULT_USE_OBMC_CDF),
    inter_intra: [[u16; 3]; 3] = same(&DEFAULT_INTER_INTRA_CDF),
    comp_ref_type: [[u16; 3]; 5] = same(&DEFAULT_COMP_REF_TYPE_CDF),
    cfl_sign: [u16; 9] = same(&DEFAULT_CFL_SIGN_CDF),
    uni_comp_ref: [[[u16; 3]; 3]; 3] = same(&DEFAULT_UNI_COMP_REF_CDF),
    wedge_inter_intra: [[u16; 3]; 22] = same(&DEFAULT_WEDGE_INTER_INTRA_CDF),
    comp_group_idx: [[u16; 3]; 6] = same(&DEFAULT_COMP_GROUP_IDX_CDF),
    compound_idx: [[u16; 3]; 6] = same(&DEFAULT_COMPOUND_IDX_CDF),
    compound_type: [[u16; 3]; 22] = same(&DEFAULT_COMPOUND_TYPE_CDF),
    inter_intra_mode: [[u16; 5]; 3] = same(&DEFAULT_INTER_INTRA_MODE_CDF),
    wedge_index: [[u16; 17]; 22] = same(&DEFAULT_WEDGE_INDEX_CDF),
    cfl_alpha: [[u16; 17]; 6] = same(&DEFAULT_CFL_ALPHA_CDF),
    use_wiener: [u16; 3] = same(&DEFAULT_USE_WIENER_CDF),
    use_sgrproj: [u16; 3] = same(&DEFAULT_USE_SGRPROJ_CDF),
    restoration_type: [u16; 4] = same(&DEFAULT_RESTORATION_TYPE_CDF),
    txb_skip: [[[u16; 3]; 13]; 5] = |q: usize| DEFAULT_TXB_SKIP_CDF[q],
    eob_pt_16: [[[u16; 6]; 2]; 2] = |q: usize| DEFAULT_EOB_PT_16_CDF[q],
    eob_pt_32: [[[u16; 7]; 2]; 2] = |q: usize| DEFAULT_EOB_PT_32_CDF[q],
    eob_pt_64: [[[u16; 8]; 2]; 2] = |q: usize| DEFAULT_EOB_PT_64_CDF[q],
    eob_pt_128: [[[u16; 9]; 2]; 2] = |q: usize| DEFAULT_EOB_PT_128_CDF[q],
    eob_pt_256: [[[u16; 10]; 2]; 2] = |q: usize| DEFAULT_EOB_PT_256_CDF[q],
    eob_pt_512: [[u16; 11]; 2] = |q: usize| DEFAULT_EOB_PT_512_CDF[q],
    eob_pt_1024: [[u16; 12]; 2] = |q: usize| DEFAULT_EOB_PT_1024_CDF[q],
    eob_extra: [[[[u16; 3]; 9]; 2]; 5] = |q: usize| DEFAULT_EOB_EXTRA_CDF[q],
    dc_sign: [[[u16; 3]; 3]; 2] = |q: usize| DEFAULT_DC_SIGN_CDF[q],
    coeff_base_eob: [[[[u16; 4]; 4]; 2]; 5] = |q: usize| DEFAULT_COEFF_BASE_EOB_CDF[q],
    coeff_base: [[[[u16; 5]; 42]; 2]; 5] = |q: usize| DEFAULT_COEFF_BASE_CDF[q],
    coeff_br: [[[[u16; 5]; 21]; 2]; 5] = |q: usize| DEFAULT_COEFF_BR_CDF[q],
}

/// Which set of default coefficient CDFs a frame's base quantizer index starts from.
fn coeff_ctx(base_q_idx: i32) -> usize {
    match base_q_idx {
        ..=20 => 0,
        21..=60 => 1,
        61..=120 => 2,
        _ => 3,
    }
}

impl Cdfs {
    /// `init_non_coeff_cdfs` and `init_coeff_cdfs` together, for a frame starting afresh.
    pub fn new(base_q_idx: i32) -> Box<Cdfs> {
        Box::new(Cdfs::defaults(coeff_ctx(base_q_idx)))
    }

    /// Sets every symbol count to zero, as `load_cdfs` does.
    pub fn clear_counts(&mut self) {
        self.each(&mut |c: &mut [u16]| {
            let n = c.len();
            c[n - 1] = 0;
        });
    }

    /// The palette colour index CDF for a palette of `size` colours (2 to 8), luma or chroma.
    pub fn palette_color(&mut self, uv: bool, size: usize, ctx: usize) -> &mut [u16] {
        match (uv, size) {
            (false, 2) => &mut self.palette_size_2_y_color[ctx],
            (false, 3) => &mut self.palette_size_3_y_color[ctx],
            (false, 4) => &mut self.palette_size_4_y_color[ctx],
            (false, 5) => &mut self.palette_size_5_y_color[ctx],
            (false, 6) => &mut self.palette_size_6_y_color[ctx],
            (false, 7) => &mut self.palette_size_7_y_color[ctx],
            (false, _) => &mut self.palette_size_8_y_color[ctx],
            (true, 2) => &mut self.palette_size_2_uv_color[ctx],
            (true, 3) => &mut self.palette_size_3_uv_color[ctx],
            (true, 4) => &mut self.palette_size_4_uv_color[ctx],
            (true, 5) => &mut self.palette_size_5_uv_color[ctx],
            (true, 6) => &mut self.palette_size_6_uv_color[ctx],
            (true, 7) => &mut self.palette_size_7_uv_color[ctx],
            (true, _) => &mut self.palette_size_8_uv_color[ctx],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_end_at_32768_with_a_zero_count() {
        let mut c = Cdfs::new(0);
        let mut n = 0;
        c.each(&mut |cdf: &mut [u16]| {
            let len = cdf.len();
            assert_eq!(cdf[len - 2], 32768);
            assert_eq!(cdf[len - 1], 0);
            assert!(cdf[..len - 1].windows(2).all(|w| w[0] <= w[1]));
            n += 1;
        });
        assert!(n > 1000);
    }

    #[test]
    fn coefficient_defaults_follow_the_quantizer() {
        let low = Cdfs::new(10);
        let high = Cdfs::new(200);
        assert_eq!(low.txb_skip, DEFAULT_TXB_SKIP_CDF[0]);
        assert_eq!(high.txb_skip, DEFAULT_TXB_SKIP_CDF[3]);
        assert_eq!(Cdfs::new(61).coeff_br, DEFAULT_COEFF_BR_CDF[2]);
    }

    #[test]
    fn loading_clears_the_counts() {
        let mut c = Cdfs::new(0);
        c.skip[1][2] = 17;
        c.coeff_base[0][1][3][4] = 30;
        c.clear_counts();
        assert_eq!(c.skip[1][2], 0);
        assert_eq!(c.coeff_base[0][1][3][4], 0);
        assert_eq!(c.palette_color(true, 3, 4).len(), 4);
    }
}
