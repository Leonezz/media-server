//! ITU-T H.265 (01/2026) Tables 9-4 to 9-42. Rows are ordered by
//! initialization type (I, P, B), columns by ctxInc. 154 fills unused
//! positions. The additional range-extension contexts are at the end of
//! their corresponding rows, including cbf_cb/cr and sig_coeff_flag.

use super::*;

contexts! {
    #[wire(semantics = "7.4.9.3", doc = "A set flag copies sample adaptive offset parameters from the coding tree unit to the left.")]
    sao_merge_left_flag : 1 => [
        [153],
        [153],
        [153],
    ];
    #[wire(semantics = "7.4.9.3", doc = "First bin of the luma SAO type. Zero disables SAO and one signals an offset type.")]
    sao_type_idx_luma : 1 => [
        [200],
        [185],
        [160],
    ];
    #[wire(semantics = "7.4.9.4", doc = "A set flag splits the current coding quadtree node into four equal sub-blocks.")]
    split_cu_flag : 3 => [
        [139, 141, 157],
        [107, 139, 126],
        [107, 139, 126],
    ];
    #[wire(semantics = "7.4.9.5", doc = "A set flag bypasses transform and quantization for this coding unit.")]
    cu_transquant_bypass_flag : 1 => [
        [154],
        [154],
        [154],
    ];
    #[wire(semantics = "7.4.9.5", doc = "A set flag selects skip mode with merged motion information and no coded residual.")]
    cu_skip_flag : 3 => [
        [154, 154, 154],
        [197, 185, 201],
        [197, 185, 201],
    ];
    #[wire(semantics = "7.4.9.5", doc = "Selects intra prediction when set and inter prediction when clear.")]
    pred_mode_flag : 1 => [
        [154],
        [149],
        [134],
    ];
    #[wire(semantics = "7.4.9.5", doc = "Context-coded bin of the partition mode defining the prediction blocks of this coding unit.")]
    part_mode : 4 => [
        [184, 154, 154, 154],
        [154, 139, 154, 154],
        [154, 139, 154, 154],
    ];
    #[wire(semantics = "7.4.9.5", doc = "A set flag selects the luma intra mode from the most probable mode candidates.")]
    prev_intra_luma_pred_flag : 1 => [
        [184],
        [154],
        [183],
    ];
    #[wire(semantics = "7.4.9.5", doc = "First chroma mode bin. Zero derives the mode from luma and one signals an explicit choice.")]
    intra_chroma_pred_mode : 1 => [
        [63],
        [152],
        [152],
    ];
    #[wire(semantics = "7.4.9.5", doc = "A set flag signals the transform tree for this inter-predicted coding unit.")]
    rqt_root_cbf : 1 => [
        [154],
        [79],
        [79],
    ];
    #[wire(semantics = "7.4.9.6", doc = "A set flag derives motion information from a merge candidate.")]
    merge_flag : 1 => [
        [154],
        [110],
        [154],
    ];
    #[wire(semantics = "7.4.9.6", doc = "First bin of the merge candidate index. Zero selects the first candidate.")]
    merge_idx : 1 => [
        [154],
        [122],
        [137],
    ];
    #[wire(semantics = "7.4.9.6", doc = "Bin selecting prediction from reference list 0, list 1 or both lists.")]
    inter_pred_idc : 5 => [
        [154, 154, 154, 154, 154],
        [95, 79, 63, 31, 31],
        [95, 79, 63, 31, 31],
    ];
    #[wire(semantics = "7.4.9.6", doc = "Context-coded bin of the reference picture index in list 0.")]
    ref_idx_l0 : 2 => [
        [154, 154],
        [153, 153],
        [153, 153],
    ];
    #[wire(semantics = "7.4.9.6", doc = "Selects the motion vector predictor candidate for reference list 0.")]
    mvp_l0_flag : 1 => [
        [154],
        [168],
        [168],
    ];
    #[wire(semantics = "7.4.9.8", doc = "A set flag splits the current transform tree node into four sub-blocks.")]
    split_transform_flag : 3 => [
        [153, 138, 138],
        [124, 138, 94],
        [224, 167, 122],
    ];
    #[wire(semantics = "7.4.9.8", doc = "Indicates whether the luma transform block contains a nonzero coefficient.")]
    cbf_luma : 2 => [
        [111, 141],
        [153, 111],
        [153, 111],
    ];
    #[wire(semantics = "7.4.9.8", doc = "Indicates nonzero coefficients in the Cb transform block or its descendants.")]
    cbf_cb : 5 => [
        [94, 138, 182, 154, 154],
        [149, 107, 167, 154, 154],
        [149, 92, 167, 154, 154],
    ];
    #[wire(semantics = "7.4.9.9", doc = "Indicates whether the absolute motion vector difference component exceeds zero.")]
    abs_mvd_greater0_flag : 2 => [
        [154, 154],
        [140, 198],
        [169, 198],
    ];
    #[wire(semantics = "7.4.9.14", doc = "Context-coded bin of the magnitude of the coding unit quantization parameter delta.")]
    cu_qp_delta_abs : 2 => [
        [154, 154],
        [154, 154],
        [154, 154],
    ];
    #[wire(semantics = "7.4.9.11", doc = "A set flag skips the transform for this component block.")]
    transform_skip_flag : 2 => [
        [139, 139],
        [139, 139],
        [139, 139],
    ];
    #[wire(semantics = "7.4.9.11", doc = "Bin of the column position prefix for the last significant coefficient in scan order.")]
    last_sig_coeff_x_prefix : 18 => [
        [110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63],
        [125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108],
        [125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125, 126, 111, 111, 79, 108, 123, 93],
    ];
    #[wire(semantics = "7.4.9.11", doc = "Bin of the row position prefix for the last significant coefficient in scan order.")]
    last_sig_coeff_y_prefix : 18 => [
        [110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63],
        [125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108],
        [125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125, 126, 111, 111, 79, 108, 123, 93],
    ];
    #[wire(semantics = "7.4.9.11", doc = "Indicates whether a coefficient sub-block contains a significant coefficient.")]
    coded_sub_block_flag : 4 => [
        [91, 171, 134, 141],
        [121, 140, 61, 154],
        [121, 140, 61, 154],
    ];
    #[wire(semantics = "7.4.9.11", doc = "Indicates whether the transform coefficient at the current scan position is nonzero.")]
    sig_coeff_flag : 44 => [
        [111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107, 125, 141, 179, 153, 125, 107, 125, 141, 179, 153, 125, 140, 139, 182, 182, 152, 136, 152, 136, 153, 136, 139, 111, 136, 139, 111, 141, 111],
        [155, 154, 139, 153, 139, 123, 123, 63, 153, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 123, 123, 107, 121, 107, 121, 167, 151, 183, 140, 151, 183, 140, 140, 140],
        [170, 154, 139, 153, 139, 123, 123, 63, 124, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 138, 138, 122, 121, 122, 121, 167, 151, 183, 140, 151, 183, 140, 140, 140],
    ];
    #[wire(semantics = "7.4.9.11", doc = "Indicates whether the absolute coefficient level exceeds one.")]
    coeff_abs_level_greater1_flag : 24 => [
        [140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92, 139, 107, 122, 152, 140, 179, 166, 182, 140, 227, 122, 197],
        [154, 196, 196, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 137, 169, 194, 166, 167, 154, 167, 137, 182],
        [154, 196, 167, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 122, 169, 208, 166, 167, 154, 152, 167, 182],
    ];
    #[wire(semantics = "7.4.9.11", doc = "Indicates whether the absolute coefficient level exceeds two.")]
    coeff_abs_level_greater2_flag : 6 => [
        [138, 153, 136, 167, 152, 152],
        [107, 167, 91, 122, 107, 167],
        [107, 167, 91, 107, 107, 167],
    ];
    #[wire(semantics = "7.4.9.11", doc = "A set flag enables explicit residual differential pulse-code modulation for this block.")]
    explicit_rdpcm_flag : 2 => [
        [154, 154],
        [139, 139],
        [139, 139],
    ];
    #[wire(semantics = "7.4.9.11", doc = "Selects the horizontal or vertical direction for explicit residual prediction.")]
    explicit_rdpcm_dir_flag : 2 => [
        [154, 154],
        [139, 139],
        [139, 139],
    ];
    // Tables 9-36 and 9-37. Cb and Cr maintain independent models.
    #[wire(semantics = "7.4.9.12", doc = "Bin of the cross-component residual scale code. Zero magnitude disables the prediction.")]
    log2_res_scale_abs_plus1 : 8 => [[154; 8]; 3];
    #[wire(semantics = "7.4.9.12", doc = "A set flag makes the cross-component residual prediction scale negative.")]
    res_scale_sign_flag : 2 => [[154; 2]; 3];
    // Table 9-39. One context shared by all transform sizes.
    #[wire(semantics = "7.4.9.10", doc = "A set flag applies the adaptive colour transform to this transform unit's residual samples.")]
    tu_residual_act_flag : 1 => [[154]; 3];
    #[wire(semantics = "7.4.9.5", doc = "A set flag selects palette coding for the current coding unit.")]
    palette_mode_flag : 1 => [[154]; 3];
    #[wire(semantics = "7.4.9.13", doc = "A set flag transposes the sample array reconstructed by palette coding.")]
    palette_transpose_flag : 1 => [[154]; 3];
    #[wire(semantics = "7.4.9.13", doc = "A set flag copies palette indices from the preceding line for this run.")]
    copy_above_palette_indices_flag : 1 => [[154]; 3];
    #[wire(semantics = "7.4.9.13", doc = "Context-coded bin of the prefix used to derive the palette run length minus one.")]
    palette_run_prefix : 8 => [[154; 8]; 3];
    #[wire(semantics = "7.4.9.15", doc = "A set flag selects chroma quantization parameter offsets from the configured lists.")]
    cu_chroma_qp_offset_flag : 1 => [
        [154],
        [154],
        [154],
    ];
    #[wire(semantics = "7.4.9.15", doc = "Bin of the common index into the Cb and Cr quantization parameter offset lists.")]
    cu_chroma_qp_offset_idx : 1 => [
        [154],
        [154],
        [154],
    ];
}

#[test]
fn decision_fields_retain_their_element_and_cabac_references() {
    use media_standards::H265_V11;
    use wire_codec::{FieldRole, RefOrigin, RefRole};

    let schema = Decision::SCHEMA;
    let root = schema.root.descriptor();
    eprintln!("{}: {} generated fields", root.key, schema.items.len());
    assert_eq!(root.key, "codec-hevc/hevc_cabac_decision@1");
    assert!(!schema.items.is_empty());
    assert_eq!(schema.items.len(), DECISION_FIELDS.len());
    for (field, &(name, handle, clause, summary)) in
        schema.items.iter().copied().zip(DECISION_FIELDS)
    {
        assert!(std::ptr::eq(field, handle.descriptor()));
        assert_eq!(field.owner, Some(root));
        assert_eq!(field.role, FieldRole::Transient);
        assert_eq!(field.name, name);
        assert_eq!(field.key, format!("{}.{name}", root.key));
        assert_eq!(field.semantics.summary, Some(summary));
        assert!(clause.starts_with("7.4.9."), "{}", field.key);
        let element = H265_V11.reference(RefRole::Semantics, Some(clause));
        let cabac = H265_V11.reference(RefRole::Semantics, Some("9.3"));
        assert_eq!(
            field
                .resolve(None)
                .sources()
                .map(|(origin, source)| (origin, *source))
                .collect::<Vec<_>>(),
            [(RefOrigin::Field, element), (RefOrigin::Schema, cabac)],
            "{}",
            field.key
        );
    }
}

// Tables 9-52 and 9-53, indexed by pStateIdx.
pub(super) const LPS_RANGE: [[u16; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];

pub(super) const NEXT_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21,
    21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34,
    34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];
