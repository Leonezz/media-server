//! VP8 frame syntax. Each control and coefficient partition has an
//! independent boolean decoder even when macroblock rows alternate streams.
use wire_codec::WireSchema;

use super::prediction::{Direction, Intra, Luma, Split};

wire_codec::value_table! {
    FeatureMode, "vp8.segment_feature_mode", media_standards::RFC6386, "9.3",
    [
        (Exact(0), Assigned, "Delta", "Add segment adjustments to the frame values."),
        (Exact(1), Assigned, "Absolute", "Use the segment values in place of the frame values."),
    ]
}

wire_codec::value_table! {
    FilterType, "vp8.filter_type", media_standards::RFC6386, "9.4",
    [
        (Exact(0), Assigned, "Normal", "Filter edges in both luma and chroma."),
        (Exact(1), Assigned, "Simple", "Use the simplified filter on luma only."),
    ]
}

// Code 2 depends on the destination. The later reference update can
// resolve to an earlier copy, but that does not change the coded source.
wire_codec::value_table! {
    CopyToGolden, "vp8.copy_buffer_to_golden", media_standards::RFC6386, "9.7",
    [
        (Exact(0), Assigned, "No copy", "Retain the golden reference."),
        (Exact(1), Assigned, "Last", "Copy the last reference to the golden buffer."),
        (Exact(2), Assigned, "Altref", "Copy the alternate reference to the golden buffer."),
        (Exact(3), Reserved, "Reserved", "Reserved golden buffer copy selector."),
    ]
}

wire_codec::value_table! {
    CopyToAltref, "vp8.copy_buffer_to_alternate", media_standards::RFC6386, "9.7",
    [
        (Exact(0), Assigned, "No copy", "Retain the alternate reference."),
        (Exact(1), Assigned, "Last", "Copy the last reference to the alternate buffer."),
        (Exact(2), Assigned, "Golden", "Copy the golden reference to the alternate buffer."),
        (Exact(3), Reserved, "Reserved", "Reserved alternate buffer copy selector."),
    ]
}

wire_codec::value_table! {
    MotionMode, "vp8.mv_mode", media_standards::RFC6386, "16.2",
    [
        (Exact(5), Assigned, "NEARESTMV", "Use the highest ranked nonzero neighboring motion vector."),
        (Exact(6), Assigned, "NEARMV", "Use the second ranked nonzero neighboring motion vector."),
        (Exact(7), Assigned, "ZEROMV", "Use zero displacement."),
        (Exact(8), Assigned, "NEWMV", "Add an explicit difference to the predicted motion vector."),
        (Exact(9), Assigned, "SPLITMV", "Signal motion separately for each partition of the macroblock."),
    ]
}

wire_codec::value_table! {
    SubblockMotion, "vp8.sub_mv_ref", media_standards::RFC6386, "16.4",
    [
        (Exact(0), Assigned, "LEFT4X4", "Use the motion vector of the subblock to the left."),
        (Exact(1), Assigned, "ABOVE4X4", "Use the motion vector of the subblock above."),
        (Exact(2), Assigned, "ZERO4X4", "Use zero displacement for the partition."),
        (Exact(3), Assigned, "NEW4X4", "Read a new motion vector difference for the partition."),
    ]
}

/// Full VP8 frame syntax covering the compressed header, token partitions, macroblock prediction, motion vectors, and DCT residuals.
#[derive(WireSchema)]
#[wire(
    name = "vp8_frame",
    id = "vp8_frame_syntax",
    spec = media_standards::RFC6386,
    syntax = "19.2",
    syntax = "19.3"
)]
#[wire_scope(
    macroblock,
    syntax = "19.3",
    semantics = "11",
    semantics = "16",
    doc = "Per-macroblock prediction record (in Partition 0) or DCT residual block group (in a token partition) for one 16x16 luma / 8x8 chroma unit."
)]
#[wire_scope(
    transform,
    syntax = "19.3",
    semantics = "13",
    doc = "4x4 transform coefficient block (index 24 is the second-order Y2 Walsh-Hadamard DC block, 0..15 are luma blocks, 16..23 are U/V chroma blocks)."
)]
#[wire_scope(
    subblock,
    syntax = "19.3",
    semantics = "16.4",
    doc = "Sub-macroblock motion partition within a SPLITMV inter macroblock, indexed by top-left 4x4 subblock 0..15."
)]
#[wire_scope(
    motion_vector,
    syntax = "19.3",
    semantics = "17.1",
    doc = "Differential motion vector component (index 0 is vertical row delta, index 1 is horizontal column delta, in quarter-luma-pixel units)."
)]
#[wire_scope(
    segmentation,
    syntax = "19.2",
    semantics = "9.3",
    doc = "Frame-header segmentation controls updating map probabilities and per-segment quantizer and loop filter adjustments."
)]
#[wire_scope(
    loop_filter,
    syntax = "19.2",
    semantics = "9.4",
    doc = "Frame-header deblocking loop filter configuration (filter type, base strength, sharpness, and reference/mode deltas)."
)]
#[wire_scope(
    quantization,
    syntax = "19.2",
    semantics = "9.6",
    doc = "Frame-header base luma AC quantization index and optional signed deltas for DC and chroma planes."
)]
#[wire_scope(
    coeff_prob_updates,
    syntax = "19.2",
    semantics = "9.9",
    semantics = "13.4",
    doc = "Frame-header updates to the 4x8x3x11 DCT coefficient token probability table."
)]
#[wire_scope(
    coeff_context,
    syntax = "19.2",
    semantics = "9.9",
    semantics = "13.3",
    doc = "One (block type, frequency band, neighbor context) slice of 11 token probabilities indexed 0..95."
)]
#[wire_scope(
    filter_delta,
    syntax = "19.2",
    semantics = "9.4",
    doc = "One reference-frame (indices 0..3) or prediction-mode (indices 4..7) loop filter level delta entry."
)]
#[wire_scope(
    mv_prob_updates,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "17.2",
    doc = "Per-axis motion vector probability updates (index 0 for vertical row, index 1 for horizontal column; 19 probabilities each)."
)]
#[wire_scope(
    reference_updates,
    syntax = "19.2",
    semantics = "9.7",
    semantics = "9.8",
    doc = "Frame-header reference buffer refresh and copy selectors, MV sign biases, and entropy persistence flag."
)]
#[wire_scope(
    y_dc_delta,
    syntax = "19.2",
    semantics = "9.6",
    doc = "Optional signed 4-bit quantization index delta for first-order luma DC coefficients."
)]
#[wire_scope(
    y2_dc_delta,
    syntax = "19.2",
    semantics = "9.6",
    doc = "Optional signed 4-bit quantization index delta for second-order luma Y2 DC coefficients."
)]
#[wire_scope(
    y2_ac_delta,
    syntax = "19.2",
    semantics = "9.6",
    doc = "Optional signed 4-bit quantization index delta for second-order luma Y2 AC coefficients."
)]
#[wire_scope(
    uv_dc_delta,
    syntax = "19.2",
    semantics = "9.6",
    doc = "Optional signed 4-bit quantization index delta for chroma DC coefficients."
)]
#[wire_scope(
    uv_ac_delta,
    syntax = "19.2",
    semantics = "9.6",
    doc = "Optional signed 4-bit quantization index delta for chroma AC coefficients."
)]
#[wire_scope(
    quantizer_update_value,
    syntax = "19.2",
    semantics = "9.3",
    doc = "Optional signed 7-bit per-segment quantizer value (absolute or delta per segment_feature_mode, indexed by segment 0..3)."
)]
#[wire_scope(
    loop_filter_update_value,
    syntax = "19.2",
    semantics = "9.3",
    doc = "Optional signed 6-bit per-segment loop filter level (absolute or delta per segment_feature_mode, indexed by segment 0..3)."
)]
#[wire_transient(
    partition_size,
    domain = Numeric,
    unit = "bytes",
    syntax = "9.5",
    semantics = "9.5",
    doc = "24-bit little-endian byte length of a non-final DCT coefficient token partition (present for partitions 0..N-2 when N > 1)."
)]
#[wire_transient(
    token_partition,
    domain = Structure,
    syntax = "9.5",
    semantics = "9.5",
    doc = "Independent boolean-coded DCT coefficient partition serving alternating macroblock rows (row mod N)."
)]
#[wire_transient(
    present,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "9.6",
    doc = "1-bit presence flag indicating whether an optional signed magnitude/sign adjustment follows."
)]
#[wire_transient(
    magnitude,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "9.6",
    doc = "Unsigned magnitude bits of an optional signed adjustment (4 bits for quant deltas, 7 bits for segment quantizer, 6 bits for segment filter level)."
)]
#[wire_transient(
    sign,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "9.6",
    doc = "Sign bit of an optional signed adjustment (0 = positive, 1 = negative)."
)]
#[wire_transient(
    log2_nbr_of_dct_partitions,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.5",
    doc = "2-bit base-2 logarithm of the DCT token partition count (0..=3 yielding 1, 2, 4, or 8 partitions)."
)]
#[wire_transient(
    y_ac_qi,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.6",
    doc = "7-bit base quantization table index (0..=127) for luma AC coefficients."
)]
#[wire_transient(
    refresh_entropy_probs,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.9",
    doc = "1-bit flag controlling whether frame-header probability updates persist to subsequent frames (1) or revert after this frame (0)."
)]
#[wire_transient(
    refresh_golden_frame,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.7",
    doc = "1-bit interframe flag indicating whether the decoded picture replaces the golden reference buffer."
)]
#[wire_transient(
    refresh_alternate_frame,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.7",
    doc = "1-bit interframe flag indicating whether the decoded picture replaces the altref reference buffer."
)]
#[wire_transient(
    copy_buffer_to_golden,
    values = CopyToGolden,
    syntax = "19.2",
    semantics = "9.7",
    constraint = "9.7",
    doc = "2-bit interframe copy selector when golden is not refreshed (0 = no copy, 1 = copy last, 2 = copy altref).",
    note = "Value 3 is reserved."
)]
#[wire_transient(
    copy_buffer_to_alternate,
    values = CopyToAltref,
    syntax = "19.2",
    semantics = "9.7",
    constraint = "9.7",
    doc = "2-bit interframe copy selector when altref is not refreshed (0 = no copy, 1 = copy last, 2 = copy golden).",
    note = "Value 3 is reserved."
)]
#[wire_transient(
    sign_bias_golden,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.7",
    doc = "Bias bit for the golden reference. Negate a neighbor vector when its reference has the opposite bias."
)]
#[wire_transient(
    sign_bias_alternate,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.7",
    doc = "Bias bit for the alternate reference. Negate a neighbor vector when its reference has the opposite bias."
)]
#[wire_transient(
    refresh_last,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.8",
    doc = "1-bit interframe flag indicating whether the decoded picture replaces the last-frame reference buffer."
)]
#[wire_transient(
    update_coeff_prob,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.9",
    semantics = "13.4",
    doc = "Boolean flag (coded with fixed per-entry update probability) indicating whether an explicit 8-bit replacement token probability follows."
)]
#[wire_transient(
    coeff_prob,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.9",
    semantics = "13.4",
    doc = "8-bit replacement boolean probability (0..=255) for a DCT coefficient token tree node."
)]
#[wire_transient(
    mb_no_coeff_skip,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "9.11",
    semantics = "13.1",
    doc = "1-bit frame flag enabling per-macroblock mb_skip_coeff signaling to omit all-zero residual blocks."
)]
#[wire_transient(
    prob_skip_false,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "9.11",
    semantics = "13.1",
    doc = "8-bit boolean probability that a macroblock is not skipped (contains coded coefficients) when mb_no_coeff_skip is enabled."
)]
#[wire_transient(
    prob_intra,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "16.2",
    doc = "8-bit boolean probability that an interframe macroblock is intra-coded (0) rather than inter-predicted (1)."
)]
#[wire_transient(
    prob_last,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "16.2",
    doc = "8-bit boolean probability that an inter-predicted macroblock uses the last reference frame rather than golden or altref."
)]
#[wire_transient(
    prob_gf,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "16.2",
    doc = "8-bit boolean probability that a non-last inter macroblock uses the golden reference frame rather than altref."
)]
#[wire_transient(
    update_y_mode_probs,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "16.1",
    doc = "1-bit interframe flag indicating whether 4 replacement 16x16 intra luma mode tree probabilities follow."
)]
#[wire_transient(
    y_mode_prob,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "16.1",
    doc = "8-bit replacement boolean probability for one node of the interframe intra luma mode tree."
)]
#[wire_transient(
    update_uv_mode_probs,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "16.1",
    doc = "1-bit interframe flag indicating whether 3 replacement chroma intra mode tree probabilities follow."
)]
#[wire_transient(
    uv_mode_prob,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "16.1",
    doc = "8-bit replacement boolean probability for one node of the interframe chroma intra mode tree."
)]
#[wire_transient(
    update_mv_prob,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "17.2",
    doc = "Boolean flag indicating whether a replacement 7-bit motion vector component probability follows."
)]
#[wire_transient(
    mv_prob,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.10",
    semantics = "17.2",
    doc = "7-bit encoded motion vector probability mapped to max(1, 2 * value) in 1..=254."
)]
#[wire_transient(
    segmentation_enabled,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "10",
    doc = "1-bit flag enabling macroblock segmentation (up to 4 segments with distinct quantizer and loop filter values)."
)]
#[wire_transient(
    update_mb_segmentation_map,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "10",
    doc = "1-bit flag indicating whether per-macroblock segment IDs and map tree probabilities are coded in this frame."
)]
#[wire_transient(
    update_segment_feature_data,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "10",
    doc = "1-bit flag indicating whether per-segment quantizer and loop filter feature tables are updated."
)]
#[wire_transient(
    segment_feature_mode,
    values = FeatureMode,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "10",
    doc = "1-bit mode selector for segment feature values (0 = delta relative to frame base, 1 = absolute replacement value)."
)]
#[wire_transient(
    update_segment_prob,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "10",
    doc = "1-bit flag indicating whether an explicit 8-bit probability follows for one branch of the 4-way segment ID tree (defaults to 255 when 0)."
)]
#[wire_transient(
    segment_prob,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.3",
    semantics = "10",
    doc = "8-bit boolean probability for one branch of the 4-way macroblock segment ID tree."
)]
#[wire_transient(
    filter_type,
    values = FilterType,
    syntax = "19.2",
    semantics = "9.4",
    doc = "1-bit deblocking filter selector (0 = normal loop filter on luma and chroma, 1 = simple loop filter on luma only)."
)]
#[wire_transient(
    loop_filter_level,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.4",
    doc = "6-bit base deblocking filter strength (0..=63; 0 disables loop filtering for the frame)."
)]
#[wire_transient(
    sharpness_level,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.4",
    doc = "3-bit loop filter sharpness parameter (0..=7) limiting interior edge thresholds."
)]
#[wire_transient(
    mode_ref_lf_delta_enabled,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.4",
    doc = "1-bit flag enabling reference-frame and prediction-mode deltas on top of the loop filter level."
)]
#[wire_transient(
    mode_ref_lf_delta_update,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.4",
    doc = "1-bit flag indicating whether persistent reference-frame and prediction-mode loop filter deltas are updated in this frame."
)]
#[wire_transient(
    update_lf_delta,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.4",
    doc = "1-bit flag indicating whether a signed 6-bit loop filter delta follows for this reference or mode slot."
)]
#[wire_transient(
    lf_delta_magnitude,
    domain = Numeric,
    syntax = "19.2",
    semantics = "9.4",
    doc = "6-bit unsigned magnitude (0..=63) of a reference-frame or prediction-mode loop filter delta."
)]
#[wire_transient(
    lf_delta_sign,
    domain = Flag,
    syntax = "19.2",
    semantics = "9.4",
    doc = "1-bit sign of a loop filter delta (0 = positive, 1 = negative)."
)]
#[wire_transient(
    segment_id_msb,
    domain = Contextual,
    syntax = "19.3",
    semantics = "10",
    doc = "Most-significant bit of the 2-bit macroblock segment ID (0..=3) coded with the root map probability."
)]
#[wire_transient(
    segment_id_lsb,
    domain = Contextual,
    syntax = "19.3",
    semantics = "10",
    doc = "Least-significant bit of the 2-bit macroblock segment ID coded with the lower or upper branch map probability."
)]
#[wire_transient(
    mb_skip_coeff,
    domain = Flag,
    syntax = "19.3",
    semantics = "11.1",
    semantics = "13.1",
    doc = "Boolean flag indicating that all DCT residual coefficients in this macroblock are zero and omitted from token partitions."
)]
#[wire_transient(
    y_mode,
    values = Luma,
    syntax = "19.3",
    semantics = "11.2",
    semantics = "16.1",
    doc = "Tree-coded macroblock luma intra prediction mode (0 = DC, 1 = V, 2 = H, 3 = TM, 4 = B_PRED 4x4 subblocks)."
)]
#[wire_transient(
    b_mode,
    values = Direction,
    syntax = "19.3",
    semantics = "11.3",
    semantics = "16.1",
    doc = "Tree-coded 4x4 subblock intra prediction direction (0..=9) decoded when y_mode is B_PRED."
)]
#[wire_transient(
    uv_mode,
    values = Intra,
    syntax = "19.3",
    semantics = "11.4",
    semantics = "16.1",
    doc = "Tree-coded 8x8 chroma intra prediction mode (0 = DC, 1 = V, 2 = H, 3 = TM)."
)]
#[wire_transient(
    is_inter,
    domain = Flag,
    syntax = "19.3",
    semantics = "16.2",
    doc = "Boolean flag in interframes selecting intra (0) or inter (1) prediction for this macroblock."
)]
#[wire_transient(
    not_last,
    domain = Flag,
    syntax = "19.3",
    semantics = "16.2",
    doc = "Boolean flag selecting the last reference frame (0) or golden/altref (1) for an inter macroblock."
)]
#[wire_transient(
    use_altref,
    domain = Flag,
    syntax = "19.3",
    semantics = "16.2",
    doc = "Boolean flag selecting the golden (0) or altref (1) reference frame when not_last is 1."
)]
#[wire_transient(
    mv_mode,
    values = MotionMode,
    syntax = "19.3",
    semantics = "16.2",
    semantics = "16.3",
    doc = "Tree-coded inter macroblock motion mode (5 = NEARESTMV, 6 = NEARMV, 7 = ZEROMV, 8 = NEWMV, 9 = SPLITMV)."
)]
#[wire_transient(
    split_mv_partition,
    values = Split,
    syntax = "19.3",
    semantics = "16.4",
    doc = "Tree-coded SPLITMV layout dividing the 16x16 macroblock into 16x8 (0), 8x16 (1), 8x8 (2), or 4x4 (3) motion partitions."
)]
#[wire_transient(
    sub_mv_ref,
    values = SubblockMotion,
    syntax = "19.3",
    semantics = "16.4",
    doc = "Tree-coded motion vector predictor for a SPLITMV subblock (0 = left, 1 = above, 2 = zero, 3 = new delta)."
)]
#[wire_transient(
    mv_is_long,
    domain = Flag,
    syntax = "19.3",
    semantics = "17.1",
    doc = "Boolean flag selecting short tree-coded MV delta magnitude 0..=7 (0) or long bit-coded magnitude 8..=1023 (1)."
)]
#[wire_transient(
    mv_magnitude_bit,
    domain = Contextual,
    unit = "1/4 px",
    syntax = "19.3",
    semantics = "17.1",
    doc = "One bit of a long motion difference magnitude. Its weight follows the component bit order and the conditional bit 3 rule."
)]
#[wire_transient(
    mv_short,
    domain = Numeric,
    unit = "1/4 px",
    syntax = "19.3",
    semantics = "17.1",
    doc = "Tree-coded short differential motion vector component magnitude (0..=7 quarter-luma-pixels)."
)]
#[wire_transient(
    mv_sign,
    domain = Flag,
    syntax = "19.3",
    semantics = "17.1",
    doc = "Boolean sign bit for a non-zero differential motion vector component (0 = positive, 1 = negative)."
)]
#[wire_transient(
    more_coefficients,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token tree root bit: 0 signals end-of-block (EOB) with remaining coefficients zero; 1 indicates more tokens follow."
)]
#[wire_transient(
    nonzero,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token bit distinguishing a zero coefficient (0) from a non-zero coefficient (1)."
)]
#[wire_transient(
    greater_than_one,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token bit distinguishing magnitude 1 (0) from magnitudes >= 2 (1)."
)]
#[wire_transient(
    greater_than_four,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token bit distinguishing small magnitudes 2..=4 (0) from extra-bit categories >= 5 (1)."
)]
#[wire_transient(
    greater_than_two,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token bit distinguishing magnitude 2 (0) from magnitudes 3 or 4 (1)."
)]
#[wire_transient(
    is_four,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token bit distinguishing magnitude 3 (0) from magnitude 4 (1)."
)]
#[wire_transient(
    greater_than_ten,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token bit splitting categories 1–2 (magnitudes 5..=10, bit 0) from categories 3–6 (magnitudes >= 11, bit 1)."
)]
#[wire_transient(
    category_2,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Select category 1 (0, base 5, one extra bit) or category 2 (1, base 7, two extra bits)."
)]
#[wire_transient(
    category_5_or_6,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Boolean token bit splitting categories 3–4 (bit 0) from categories 5–6 (bit 1)."
)]
#[wire_transient(
    category_4,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Select category 3 (0, base 11, three extra bits) or category 4 (1, base 19, four extra bits)."
)]
#[wire_transient(
    category_6,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Select category 5 (0, base 35, five extra bits) or category 6 (1, base 67, eleven extra bits)."
)]
#[wire_transient(
    coefficient_sign,
    domain = Flag,
    syntax = "19.3",
    semantics = "13.2",
    doc = "Equally-probable sign bit of a non-zero quantized DCT coefficient (0 = positive, 1 = negative)."
)]
#[wire_transient(
    coefficient_extra_bit,
    domain = Contextual,
    syntax = "19.3",
    semantics = "13.2",
    doc = "One MSB-first offset bit. The coefficient category selects the base and the number of bits."
)]
pub(super) struct Syntax;
