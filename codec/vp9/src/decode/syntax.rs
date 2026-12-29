//! Syntax names shared by all frame contexts and arithmetic partitions.
use wire_codec::WireSchema;

use super::probabilities::ReferenceMode;

// The uncompressed header encodes an index into literal_to_type. A block
// carries the filter symbol itself, with the first two entries reversed.
wire_codec::value_table! {
    FrameFilter, "vp9.raw_interpolation_filter", media_standards::VP9, "6.2.7",
    [
        (Exact(0), Assigned, "EIGHTTAP_SMOOTH", "Use the smooth eight-tap filter throughout this frame."),
        (Exact(1), Assigned, "EIGHTTAP", "Use the regular eight-tap filter throughout this frame."),
        (Exact(2), Assigned, "EIGHTTAP_SHARP", "Use the sharp eight-tap filter throughout this frame."),
        (Exact(3), Assigned, "BILINEAR", "Use bilinear interpolation throughout this frame."),
    ]
}

wire_codec::value_table! {
    BlockFilter, "vp9.interp_filter", media_standards::VP9, "7.4.11",
    [
        (Exact(0), Assigned, "EIGHTTAP", "Use the regular eight-tap filter for this block."),
        (Exact(1), Assigned, "EIGHTTAP_SMOOTH", "Use the smooth eight-tap filter for this block."),
        (Exact(2), Assigned, "EIGHTTAP_SHARP", "Use the sharp eight-tap filter for this block."),
        (Exact(3), Assigned, "BILINEAR", "Bilinear filter type. The switchable tree has no leaf for it."),
    ]
}

wire_codec::value_table! {
    FeatureMode, "vp9.segmentation_abs_or_delta_update", media_standards::VP9, "7.2.10",
    [
        (Exact(0), Assigned, "Delta", "Apply segment adjustments relative to the base parameters."),
        (Exact(1), Assigned, "Absolute", "Replace the base parameters with segment values."),
    ]
}

// Only the two-bit prefix is traced here. The derived mode 4 never
// appears as the raw value of tx_mode.
wire_codec::value_table! {
    TransformMode, "vp9.tx_mode", media_standards::VP9, "6.3.1",
    [
        (Exact(0), Assigned, "ONLY_4X4", "Use 4x4 transforms only."),
        (Exact(1), Assigned, "ALLOW_8X8", "Use the largest transform that fits, up to 8x8."),
        (Exact(2), Assigned, "ALLOW_16X16", "Use the largest transform that fits, up to 16x16."),
        (Exact(3), Assigned, "Extended", "Read tx_mode_select to choose ALLOW_32X32 or TX_MODE_SELECT."),
    ]
}

wire_codec::value_table! {
    ReferenceSelection, "vp9.reference_select", media_standards::VP9, "7.3.6",
    [
        (Exact(0), Assigned, "COMPOUND_REFERENCE", "Use two references for every inter block."),
        (Exact(1), Assigned, "REFERENCE_MODE_SELECT", "Read comp_mode to choose the reference count for each inter block."),
    ]
}

wire_codec::value_table! {
    Partition, "vp9.partition", media_standards::VP9, "7.4.3",
    [
        (Exact(0), Assigned, "PARTITION_NONE", "Keep the current block intact."),
        (Exact(1), Assigned, "PARTITION_HORZ", "Divide the block into top and bottom halves."),
        (Exact(2), Assigned, "PARTITION_VERT", "Divide the block into left and right halves."),
        (Exact(3), Assigned, "PARTITION_SPLIT", "Divide the block into four quadrants."),
    ]
}

wire_codec::value_table! {
    TransformSize, "vp9.tx_size", media_standards::VP9, "7.4.8",
    [
        (Exact(0), Assigned, "TX_4X4", "Use a 4x4 luma transform."),
        (Exact(1), Assigned, "TX_8X8", "Use an 8x8 luma transform."),
        (Exact(2), Assigned, "TX_16X16", "Use a 16x16 luma transform."),
        (Exact(3), Assigned, "TX_32X32", "Use a 32x32 luma transform."),
    ]
}

wire_codec::value_table! {
    IntraMode, "vp9.intra_mode", media_standards::VP9, "7.4.5",
    [
        (Exact(0), Assigned, "DC_PRED", "Predict a constant from the available edges."),
        (Exact(1), Assigned, "V_PRED", "Copy the row above the block."),
        (Exact(2), Assigned, "H_PRED", "Copy the column to the left of the block."),
        (Exact(3), Assigned, "D45_PRED", "Predict from neighboring samples along the 45-degree direction."),
        (Exact(4), Assigned, "D135_PRED", "Predict from neighboring samples along the 135-degree direction."),
        (Exact(5), Assigned, "D117_PRED", "Predict from neighboring samples along the 117-degree direction."),
        (Exact(6), Assigned, "D153_PRED", "Predict from neighboring samples along the 153-degree direction."),
        (Exact(7), Assigned, "D207_PRED", "Predict from neighboring samples along the 207-degree direction."),
        (Exact(8), Assigned, "D63_PRED", "Predict from neighboring samples along the 63-degree direction."),
        (Exact(9), Assigned, "TM_PRED", "Add the top and left samples and subtract the top-left sample."),
    ]
}

// Only Single and Compound can be signaled for an individual block.
wire_codec::value_table! {
    CompoundMode, "vp9.comp_mode", media_standards::VP9, "7.4.12",
    [
        (Exact(ReferenceMode::Single as u64), Assigned, "SINGLE_REFERENCE", "Use one reference for this block."),
        (Exact(ReferenceMode::Compound as u64), Assigned, "COMPOUND_REFERENCE", "Combine two references for this block."),
    ]
}

wire_codec::value_table! {
    FirstReferenceBit, "vp9.single_ref_p1", media_standards::VP9, "6.4.17",
    [
        (Exact(0), Assigned, "LAST_FRAME", "Predict from the last frame."),
        (Exact(1), Assigned, "Read single_ref_p2", "Read the second decision to select GOLDEN_FRAME or ALTREF_FRAME."),
    ]
}

wire_codec::value_table! {
    SecondReferenceBit, "vp9.single_ref_p2", media_standards::VP9, "6.4.17",
    [
        (Exact(0), Assigned, "GOLDEN_FRAME", "Predict from the golden frame."),
        (Exact(1), Assigned, "ALTREF_FRAME", "Predict from the alternate reference frame."),
    ]
}

wire_codec::value_table! {
    InterMode, "vp9.inter_mode", media_standards::VP9, "7.4.11",
    [
        (Exact(0), Assigned, "NEARESTMV", "Use the nearest candidate motion vector."),
        (Exact(1), Assigned, "NEARMV", "Use the next candidate motion vector."),
        (Exact(2), Assigned, "ZEROMV", "Use a zero motion vector."),
        (Exact(3), Assigned, "NEWMV", "Read a motion vector difference from the predictor."),
    ]
}

wire_codec::value_table! {
    MotionJoint, "vp9.mv_joint", media_standards::VP9, "7.4.13",
    [
        (Exact(0), Assigned, "MV_JOINT_ZERO", "Both motion vector differences are zero."),
        (Exact(1), Assigned, "MV_JOINT_HNZVZ", "Only the horizontal difference is nonzero."),
        (Exact(2), Assigned, "MV_JOINT_HZVNZ", "Only the vertical difference is nonzero."),
        (Exact(3), Assigned, "MV_JOINT_HNZVNZ", "Both motion vector differences are nonzero."),
    ]
}

wire_codec::value_table! {
    MotionClass, "vp9.mv_class", media_standards::VP9, "7.4.14",
    [
        (Exact(0), Assigned, "MV_CLASS_0", "Read the class-zero integer bit followed by class-zero fractional syntax."),
        (Exact(1), Assigned, "MV_CLASS_1", "Read one integer offset bit above a base of 2 pixels."),
        (Exact(2), Assigned, "MV_CLASS_2", "Read 2 integer offset bits above a base of 4 pixels."),
        (Exact(3), Assigned, "MV_CLASS_3", "Read 3 integer offset bits above a base of 8 pixels."),
        (Exact(4), Assigned, "MV_CLASS_4", "Read 4 integer offset bits above a base of 16 pixels."),
        (Exact(5), Assigned, "MV_CLASS_5", "Read 5 integer offset bits above a base of 32 pixels."),
        (Exact(6), Assigned, "MV_CLASS_6", "Read 6 integer offset bits above a base of 64 pixels."),
        (Exact(7), Assigned, "MV_CLASS_7", "Read 7 integer offset bits above a base of 128 pixels."),
        (Exact(8), Assigned, "MV_CLASS_8", "Read 8 integer offset bits above a base of 256 pixels."),
        (Exact(9), Assigned, "MV_CLASS_9", "Read 9 integer offset bits above a base of 512 pixels."),
        (Exact(10), Assigned, "MV_CLASS_10", "Read 10 integer offset bits above a base of 1024 pixels."),
    ]
}

wire_codec::value_table! {
    CoefficientToken, "vp9.token", media_standards::VP9, "7.4.16",
    [
        (Exact(0), Assigned, "ZERO_TOKEN", "The coefficient is zero."),
        (Exact(1), Assigned, "ONE_TOKEN", "The coefficient magnitude is 1."),
        (Exact(2), Assigned, "TWO_TOKEN", "The coefficient magnitude is 2."),
        (Exact(3), Assigned, "THREE_TOKEN", "The coefficient magnitude is 3."),
        (Exact(4), Assigned, "FOUR_TOKEN", "The coefficient magnitude is 4."),
        (Exact(5), Assigned, "DCT_VAL_CAT1", "Add the extra bits to a base magnitude of 5."),
        (Exact(6), Assigned, "DCT_VAL_CAT2", "Add the extra bits to a base magnitude of 7."),
        (Exact(7), Assigned, "DCT_VAL_CAT3", "Add the extra bits to a base magnitude of 11."),
        (Exact(8), Assigned, "DCT_VAL_CAT4", "Add the extra bits to a base magnitude of 19."),
        (Exact(9), Assigned, "DCT_VAL_CAT5", "Add the extra bits to a base magnitude of 35."),
        (Exact(10), Assigned, "DCT_VAL_CAT6", "Add the bit-depth-dependent extra bits to a base magnitude of 67."),
    ]
}

/// Full VP9 frame syntax covering uncompressed header extensions, compressed header probability updates, tile partitions, modes, motion vectors, and transform residuals.
#[derive(WireSchema)]
#[wire(
    name = "vp9_frame",
    id = "vp9_frame_syntax",
    spec = media_standards::VP9,
    syntax = "6.1",
    syntax = "6.2",
    syntax = "6.3",
    syntax = "6.4"
)]
#[wire_scope(
    reference,
    syntax = "6.2",
    semantics = "7.2",
    doc = "Active inter-prediction reference slot binding (indices 0..2 correspond to LAST, GOLDEN, and ALTREF) with its temporal sign bias."
)]
#[wire_scope(
    loop_filter_params,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "Uncompressed header deblocking loop filter base strength, sharpness, and reference/mode delta updates."
)]
#[wire_scope(
    ref_delta,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "Loop filter level delta for one reference frame category (indices 0..3: INTRA, LAST, GOLDEN, ALTREF)."
)]
#[wire_scope(
    mode_delta,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "Loop filter level delta for one prediction mode category (index 0: zero-MV/intra, index 1: non-zero inter)."
)]
#[wire_scope(
    quantization_params,
    syntax = "6.2.9",
    semantics = "7.2",
    doc = "Frame base quantization index and signed DC/chroma quantization deltas (all zero indicates lossless coding)."
)]
#[wire_scope(
    delta_q_y_dc,
    syntax = "6.2.9",
    syntax = "6.2.10",
    semantics = "7.2",
    doc = "Optional signed 4-bit quantization index delta for luma DC coefficients."
)]
#[wire_scope(
    delta_q_uv_dc,
    syntax = "6.2.9",
    syntax = "6.2.10",
    semantics = "7.2",
    doc = "Optional signed 4-bit quantization index delta for chroma DC coefficients."
)]
#[wire_scope(
    delta_q_uv_ac,
    syntax = "6.2.9",
    syntax = "6.2.10",
    semantics = "7.2",
    doc = "Optional signed 4-bit quantization index delta for chroma AC coefficients."
)]
#[wire_scope(
    segmentation_params,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "Uncompressed header segmentation map tree probabilities, temporal prediction probabilities, and per-segment feature table."
)]
#[wire_scope(
    tree_prob,
    syntax = "6.2.11",
    syntax = "6.2.12",
    semantics = "7.2",
    doc = "Optional 8-bit probability for one branch of the 8-segment binary tree (indices 0..6; defaults to 255 when uncoded)."
)]
#[wire_scope(
    pred_prob,
    syntax = "6.2.11",
    syntax = "6.2.12",
    semantics = "7.2",
    doc = "Optional 8-bit temporal segment-ID prediction probability (indices 0..2 by neighbor context; defaults to 255 when uncoded)."
)]
#[wire_scope(
    segment,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "Feature update group for one segment (indexed 0..7)."
)]
#[wire_scope(
    feature,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "One segment feature slot (0 = quantizer, 1 = loop filter level, 2 = forced reference frame, 3 = forced skip)."
)]
#[wire_scope(
    tile_info,
    syntax = "6.2.13",
    semantics = "7.2",
    doc = "Log2 tile column and tile row layout constrained by frame superblock width."
)]
#[wire_scope(
    tx_probs,
    syntax = "6.3.2",
    semantics = "7.3",
    doc = "Compressed-header probability updates for adaptive transform size selection (indexed 1..=3 for 8x8, 16x16, and 32x32 max transforms)."
)]
#[wire_scope(
    coef_probs,
    syntax = "6.3.7",
    semantics = "7.3",
    doc = "Compressed-header differential updates to transform coefficient token probabilities for one transform size (0 = 4x4 through 3 = 32x32)."
)]
#[wire_scope(
    coef_context,
    syntax = "6.3.7",
    semantics = "7.3",
    doc = "One (plane, inter/intra, frequency band, energy context) slice of 3 coefficient token node probabilities."
)]
#[wire_scope(
    skip_probs,
    syntax = "6.3.8",
    semantics = "7.3",
    doc = "Compressed-header probability updates for the 3 neighbor contexts of the block skip flag."
)]
#[wire_scope(
    inter_mode_probs,
    syntax = "6.3.9",
    semantics = "7.3",
    doc = "Compressed-header probability updates for the 7x3 inter prediction mode tree (NEAREST, NEAR, ZERO, NEW)."
)]
#[wire_scope(
    interp_filter_probs,
    syntax = "6.3.10",
    semantics = "7.3",
    doc = "Compressed-header probability updates for switchable subpixel interpolation filter selection (4x2 contexts)."
)]
#[wire_scope(
    is_inter_probs,
    syntax = "6.3.11",
    semantics = "7.3",
    doc = "Compressed-header probability updates for the 4 neighbor contexts selecting intra vs inter block prediction."
)]
#[wire_scope(
    comp_mode_probs,
    syntax = "6.3.13",
    semantics = "7.3",
    doc = "Compressed-header probability updates for single vs compound reference selection under REFERENCE_MODE_SELECT."
)]
#[wire_scope(
    single_ref_probs,
    syntax = "6.3.13",
    semantics = "7.3",
    doc = "Compressed-header probability updates for single-reference frame choice (LAST vs GOLDEN vs ALTREF across 5x2 contexts)."
)]
#[wire_scope(
    comp_ref_probs,
    syntax = "6.3.13",
    semantics = "7.3",
    doc = "Compressed-header probability updates for selecting the variable second reference in compound prediction."
)]
#[wire_scope(
    y_mode_probs,
    syntax = "6.3.14",
    semantics = "7.3",
    doc = "Compressed-header probability updates for intra luma prediction modes in interframes (4 block-size groups x 9 nodes)."
)]
#[wire_scope(
    partition_probs,
    syntax = "6.3.15",
    semantics = "7.3",
    doc = "Compressed-header probability updates for recursive superblock partitioning (16 contexts x 3 tree nodes)."
)]
#[wire_scope(
    mv_probs,
    syntax = "6.3.16",
    semantics = "7.3",
    doc = "Compressed-header updates to motion vector joint, sign, class, magnitude, fractional, and high-precision probabilities."
)]
#[wire_scope(
    mv_component,
    syntax = "6.3.16",
    syntax = "6.4.20",
    semantics = "7.3",
    semantics = "7.4",
    doc = "Per-axis motion vector syntax group (index 0 = vertical row, index 1 = horizontal column) used in probability updates and block MV deltas."
)]
#[wire_scope(
    mv_fraction,
    syntax = "6.3.16",
    semantics = "7.3",
    doc = "Per-axis quarter-pel fractional motion vector probability updates (class-0 and general fractional trees)."
)]
#[wire_scope(
    mv_high_precision,
    syntax = "6.3.16",
    semantics = "7.3",
    doc = "Per-axis eighth-pel high-precision motion vector probability updates present when allow_high_precision_mv is 1."
)]
#[wire_scope(
    superblock,
    syntax = "6.4.2",
    semantics = "7.4",
    doc = "64x64 luma superblock decoded in raster order within a tile."
)]
#[wire_scope(
    partition_node,
    syntax = "6.4.3",
    semantics = "7.4",
    doc = "One quadrant child (indexed 0..3 in raster order) of a recursive PARTITION_SPLIT quadtree node."
)]
#[wire_scope(
    block,
    syntax = "6.4.4",
    semantics = "7.4",
    doc = "Leaf coding block (4x4 up to 64x64) containing mode info and transform residuals, indexed by top-left 8x8 MI cell."
)]
#[wire_scope(
    subblock,
    syntax = "6.4.16",
    syntax = "6.4.18",
    semantics = "7.4",
    doc = "Sub-8x8 inter prediction unit (4x4, 4x8, or 8x4) carrying its own inter mode and motion vectors."
)]
#[wire_scope(
    motion_vector,
    syntax = "6.4.19",
    semantics = "7.4",
    doc = "Differential motion vector for one reference list (index 0 = primary reference, index 1 = compound second reference) in eighth-luma-pixel units."
)]
#[wire_scope(
    transform,
    syntax = "6.4.21",
    syntax = "6.4.24",
    semantics = "7.4",
    doc = "One 4x4, 8x8, 16x16, or 32x32 transform block across Y, U, and V planes decoded in scan order."
)]
#[wire_scope(
    coefficient,
    syntax = "6.4.24",
    syntax = "6.4.26",
    semantics = "7.4",
    doc = "One scan-order coefficient slot inside a transform block, indexed from DC = 0 up to EOB."
)]
#[wire_transient(
    header_size_in_bytes,
    domain = Numeric,
    unit = "bytes",
    syntax = "6.2",
    semantics = "7.2",
    constraint = "6.2",
    doc = "16-bit byte length of the boolean-coded compressed header immediately following the uncompressed header.",
    note = "Must be non-zero."
)]
#[wire_transient(
    tile_size,
    domain = Numeric,
    unit = "bytes",
    syntax = "6.4",
    semantics = "7.4",
    doc = "32-bit big-endian byte length preceding every tile except the final tile in the frame."
)]
#[wire_transient(
    ref_frame_idx,
    domain = Numeric,
    syntax = "6.2",
    semantics = "7.2",
    doc = "3-bit reference buffer slot index (0..=7) bound to LAST, GOLDEN, or ALTREF for this interframe."
)]
#[wire_transient(
    ref_frame_sign_bias,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "Temporal direction hint (0 = backward, 1 = forward) for motion prediction and compound reference pairing. It need not match display order."
)]
#[wire_transient(
    found_ref,
    domain = Flag,
    syntax = "6.2.5",
    semantics = "7.2.5",
    doc = "1-bit flag testing whether the interframe inherits the coded width and height of the corresponding active reference frame."
)]
#[wire_transient(
    allow_high_precision_mv,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "1-bit flag enabling eighth-pixel motion vector precision for small predictors instead of quarter-pixel precision."
)]
#[wire_transient(
    is_filter_switchable,
    domain = Flag,
    syntax = "6.2.7",
    semantics = "7.2.7",
    doc = "1-bit flag selecting per-block switchable interpolation filters (1) or a single frame-wide filter (0)."
)]
#[wire_transient(
    raw_interpolation_filter,
    values = FrameFilter,
    syntax = "6.2.7",
    semantics = "7.2.7",
    doc = "2-bit coded frame-wide interpolation filter index (0 = EIGHTTAP_SMOOTH, 1 = EIGHTTAP, 2 = EIGHTTAP_SHARP, 3 = BILINEAR)."
)]
#[wire_transient(
    loop_filter_level,
    domain = Numeric,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "6-bit base deblocking filter strength (0..=63; 0 disables loop filtering)."
)]
#[wire_transient(
    loop_filter_sharpness,
    domain = Numeric,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "3-bit loop filter sharpness parameter (0..=7) governing interior edge thresholds."
)]
#[wire_transient(
    loop_filter_delta_enabled,
    domain = Flag,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "1-bit flag enabling reference-frame and prediction-mode adjustments to the loop filter level."
)]
#[wire_transient(
    loop_filter_delta_update,
    domain = Flag,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "1-bit flag indicating whether persistent reference or mode loop filter deltas are updated in this frame."
)]
#[wire_transient(
    update_ref_delta,
    domain = Flag,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "1-bit flag indicating whether a signed 6-bit loop filter delta follows for this reference frame category."
)]
#[wire_transient(
    update_mode_delta,
    domain = Flag,
    syntax = "6.2.8",
    semantics = "7.2.8",
    doc = "1-bit flag indicating whether a signed 6-bit loop filter delta follows for this prediction mode category."
)]
#[wire_transient(
    magnitude,
    domain = Numeric,
    syntax = "6.2.8",
    syntax = "6.2.10",
    semantics = "7.2",
    doc = "Unsigned magnitude bits of a signed uncompressed-header delta (6 bits for loop filter deltas, 4 bits for quantizer deltas)."
)]
#[wire_transient(
    sign,
    domain = Flag,
    syntax = "6.2.8",
    syntax = "6.2.10",
    semantics = "7.2",
    doc = "Sign bit of a signed uncompressed-header delta (0 = positive, 1 = negative)."
)]
#[wire_transient(
    base_q_idx,
    domain = Numeric,
    syntax = "6.2.9",
    semantics = "7.2",
    doc = "8-bit base quantization table index (0..=255) for luma AC coefficients."
)]
#[wire_transient(
    delta_coded,
    domain = Flag,
    syntax = "6.2.10",
    semantics = "7.2",
    doc = "1-bit flag indicating whether a signed 4-bit quantizer index delta follows (0 implies delta = 0)."
)]
#[wire_transient(
    segmentation_enabled,
    domain = Flag,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "1-bit flag enabling frame segmentation across up to 8 segments."
)]
#[wire_transient(
    segmentation_update_map,
    domain = Flag,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "1-bit flag indicating whether the segmentation map and tree probabilities are updated in this frame."
)]
#[wire_transient(
    segmentation_temporal_update,
    domain = Flag,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "1-bit flag enabling temporal prediction of block segment IDs from the previous frame's segment map."
)]
#[wire_transient(
    segmentation_update_data,
    domain = Flag,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "1-bit flag indicating whether per-segment feature values are updated in this frame."
)]
#[wire_transient(
    segmentation_abs_or_delta_update,
    values = FeatureMode,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "1-bit selector for segment feature interpretation (0 = delta relative to frame base, 1 = absolute replacement value)."
)]
#[wire_transient(
    feature_enabled,
    domain = Flag,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "1-bit flag enabling a specific feature slot (quantizer, loop filter, reference, or skip) for a segment."
)]
#[wire_transient(
    feature_value,
    domain = Contextual,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "The feature index selects an 8-bit quantizer magnitude (0), a 6-bit filter magnitude (1), or a 2-bit reference code (2, INTRA/LAST/GOLDEN/ALTREF)."
)]
#[wire_transient(
    feature_sign,
    domain = Flag,
    syntax = "6.2.11",
    semantics = "7.2",
    doc = "Sign bit for a signed segment feature value (quantizer or loop filter; 0 = positive, 1 = negative)."
)]
#[wire_transient(
    prob_coded,
    domain = Flag,
    syntax = "6.2.12",
    semantics = "7.2",
    doc = "1-bit flag indicating whether an explicit 8-bit segmentation probability follows (0 defaults to 255)."
)]
#[wire_transient(
    prob,
    domain = Numeric,
    syntax = "6.2.12",
    semantics = "7.2",
    doc = "8-bit boolean probability (0..=255) for a segmentation tree or temporal prediction node."
)]
#[wire_transient(
    increment_tile_cols_log2,
    domain = Flag,
    syntax = "6.2.13",
    semantics = "7.2",
    doc = "Unary continuation bit incrementing tile_cols_log2 by 1 while below the maximum permitted column count."
)]
#[wire_transient(
    tile_rows_log2,
    domain = Flag,
    syntax = "6.2.13",
    semantics = "7.2",
    doc = "First bit of log2 tile row count (0 selects 1 tile row; 1 enables increment_tile_rows_log2)."
)]
#[wire_transient(
    increment_tile_rows_log2,
    domain = Flag,
    syntax = "6.2.13",
    semantics = "7.2",
    doc = "Second bit extending tile_rows_log2 from 1 (2 tile rows) to 2 (4 tile rows)."
)]
#[wire_transient(
    compressed_header,
    domain = Structure,
    syntax = "6.1",
    syntax = "6.3",
    semantics = "7.3",
    doc = "Boolean-coded compressed header partition carrying transform mode, reference mode, and probability table updates."
)]
#[wire_transient(
    tile,
    domain = Structure,
    syntax = "6.4",
    syntax = "6.4.2",
    semantics = "7.4",
    doc = "Independently initialized boolean-coded tile partition containing superblocks in raster order."
)]
#[wire_transient(
    marker,
    domain = Fixed,
    syntax = "9.2.1",
    constraint = "9.2.1",
    doc = "Initial 1-bit boolean decoder marker read by init_bool at the start of the compressed header and each tile.",
    note = "Must be 0."
)]
#[wire_transient(
    coder_tail,
    local,
    doc = "Final 8-bit active window of the boolean arithmetic coder retained at exit_bool before trailing zero padding."
)]
#[wire_transient(
    padding,
    domain = Reserved,
    syntax = "9.2.3",
    constraint = "9.2.3",
    doc = "Trailing zero bits and bytes after exit_bool filling the remainder of a compressed header or tile partition.",
    note = "Must be all zeros and final tile byte must not emulate a superframe marker 0b110xxxxx."
)]
#[wire_transient(
    tx_mode,
    values = TransformMode,
    syntax = "6.3.1",
    semantics = "7.3",
    doc = "2-bit frame transform mode (0 = ONLY_4X4, 1 = ALLOW_8X8, 2 = ALLOW_16X16, 3 = ALLOW_32X32 or TX_MODE_SELECT)."
)]
#[wire_transient(
    tx_mode_select,
    domain = Flag,
    syntax = "6.3.1",
    semantics = "7.3",
    doc = "Extension of tx_mode 3 selecting ALLOW_32X32 (0) or per-block TX_MODE_SELECT (1)."
)]
#[wire_transient(
    update_probs,
    domain = Flag,
    syntax = "6.3.7",
    semantics = "7.3",
    doc = "1-bit flag indicating whether differential coefficient probability updates follow for this transform size."
)]
#[wire_transient(
    update_prob,
    domain = Flag,
    syntax = "6.3.3",
    semantics = "7.3",
    doc = "Boolean flag (probability 252) indicating whether a sub-exponential differential probability update follows."
)]
#[wire_transient(
    sub_exp_bit,
    domain = Contextual,
    syntax = "6.3.4",
    semantics = "7.3",
    doc = "Range continuation bit in decode_term_subexp, or the final low bit when sub_exp_v is at least 65."
)]
#[wire_transient(
    sub_exp_val,
    domain = Numeric,
    syntax = "6.3.4",
    semantics = "7.3",
    doc = "4-bit sub-exponential value in range 0..=15 for small probability deltas."
)]
#[wire_transient(
    sub_exp_val_minus_16,
    domain = Numeric,
    syntax = "6.3.4",
    semantics = "7.3",
    doc = "4-bit offset added to 16 (range 16..=31) in decode_term_subexp."
)]
#[wire_transient(
    sub_exp_val_minus_32,
    domain = Numeric,
    syntax = "6.3.4",
    semantics = "7.3",
    doc = "5-bit offset added to 32 (range 32..=63) in decode_term_subexp."
)]
#[wire_transient(
    sub_exp_v,
    domain = Numeric,
    syntax = "6.3.4",
    semantics = "7.3",
    doc = "7-bit truncated value encoding larger probability deltas (64..=254) in decode_term_subexp."
)]
#[wire_transient(
    non_single_reference,
    domain = Flag,
    syntax = "6.3.12",
    semantics = "7.3",
    doc = "1-bit interframe flag (when reference sign biases differ) enabling compound or hybrid reference modes instead of single-reference-only."
)]
#[wire_transient(
    reference_select,
    values = ReferenceSelection,
    syntax = "6.3.12",
    semantics = "7.3",
    doc = "When non_single_reference is 1, choose compound-only (0) or per-block reference selection (1)."
)]
#[wire_transient(
    update_mv_prob,
    domain = Flag,
    syntax = "6.3.16",
    semantics = "7.3",
    doc = "Boolean flag (probability 252) indicating whether a 7-bit replacement motion vector probability follows."
)]
#[wire_transient(
    mv_prob,
    domain = Numeric,
    syntax = "6.3.16",
    semantics = "7.3",
    doc = "7-bit coded motion vector probability mapped to (value << 1) | 1 in 1..=255."
)]
#[wire_transient(
    partition,
    values = Partition,
    syntax = "6.4.3",
    semantics = "7.4",
    doc = "Recursive block partition choice (0 = NONE, 1 = HORZ, 2 = VERT, 3 = SPLIT into four quadrants)."
)]
#[wire_transient(
    segment_id,
    domain = Identifier,
    syntax = "6.4.7",
    syntax = "6.4.12",
    semantics = "7.4",
    doc = "Tree-coded block segment index (0..=7) selecting per-segment quantizer, filter, reference, and skip features."
)]
#[wire_transient(
    seg_id_predicted,
    domain = Flag,
    syntax = "6.4.12",
    semantics = "7.4",
    doc = "Boolean flag indicating that the block's segment_id is inherited from the collocated previous-frame segment map instead of coded."
)]
#[wire_transient(
    skip,
    domain = Flag,
    syntax = "6.4.8",
    semantics = "7.4",
    doc = "Boolean flag indicating that the block contains no non-zero transform coefficients and omits residual coding."
)]
#[wire_transient(
    tx_size,
    values = TransformSize,
    syntax = "6.4.10",
    semantics = "7.4",
    doc = "Block luma transform size (0 = 4x4, 1 = 8x8, 2 = 16x16, 3 = 32x32) coded when TX_MODE_SELECT is active."
)]
#[wire_transient(
    default_intra_mode,
    values = IntraMode,
    syntax = "6.4.6",
    semantics = "7.4",
    doc = "Intra luma prediction mode (0..=9: DC, V, H, D45, D135, D117, D153, D207, D63, TM) coded with fixed keyframe/intra-only neighbor tables."
)]
#[wire_transient(
    default_uv_mode,
    values = IntraMode,
    syntax = "6.4.6",
    semantics = "7.4",
    doc = "Intra chroma prediction mode (0..=9) coded with fixed keyframe/intra-only tables conditioned on y_mode."
)]
#[wire_transient(
    is_inter,
    domain = Flag,
    syntax = "6.4.13",
    semantics = "7.4",
    doc = "Boolean flag in interframes selecting intra prediction (0) or inter prediction (1) for this block."
)]
#[wire_transient(
    intra_mode,
    values = IntraMode,
    syntax = "6.4.15",
    semantics = "7.4",
    doc = "Adaptive-context luma intra prediction mode (0..=9) for blocks of size 8x8 or larger in an interframe."
)]
#[wire_transient(
    sub_intra_mode,
    values = IntraMode,
    syntax = "6.4.15",
    semantics = "7.4",
    doc = "Adaptive-context luma intra prediction mode (0..=9) for a sub-8x8 partition in an interframe."
)]
#[wire_transient(
    uv_mode,
    values = IntraMode,
    syntax = "6.4.15",
    semantics = "7.4",
    doc = "Adaptive-context chroma intra prediction mode (0..=9) in an interframe conditioned on the block's luma y_mode."
)]
#[wire_transient(
    comp_mode,
    values = CompoundMode,
    syntax = "6.4.17",
    semantics = "7.4",
    doc = "Boolean flag selecting single-reference (0) or compound two-reference (1) prediction under REFERENCE_MODE_SELECT."
)]
#[wire_transient(
    comp_ref,
    domain = Contextual,
    syntax = "6.4.17",
    semantics = "7.4",
    doc = "Index 0 or 1 into the two variable references selected by ref_frame_sign_bias for compound prediction."
)]
#[wire_transient(
    single_ref_p1,
    values = FirstReferenceBit,
    syntax = "6.4.17",
    semantics = "7.4",
    doc = "First single-reference decision selecting LAST_FRAME (0) vs GOLDEN_FRAME or ALTREF_FRAME (1)."
)]
#[wire_transient(
    single_ref_p2,
    values = SecondReferenceBit,
    syntax = "6.4.17",
    semantics = "7.4",
    doc = "Second single-reference decision selecting GOLDEN_FRAME (0) vs ALTREF_FRAME (1) when single_ref_p1 is 1."
)]
#[wire_transient(
    inter_mode,
    values = InterMode,
    syntax = "6.4.16",
    semantics = "7.4",
    doc = "Inter prediction mode offset (0 = NEARESTMV, 1 = NEARMV, 2 = ZEROMV, 3 = NEWMV, mapped to modes 10..=13)."
)]
#[wire_transient(
    interp_filter,
    values = BlockFilter,
    syntax = "6.4.16",
    semantics = "7.4",
    doc = "Per-block subpixel interpolation filter (0 = EIGHTTAP, 1 = EIGHTTAP_SMOOTH, 2 = EIGHTTAP_SHARP) when is_filter_switchable is 1."
)]
#[wire_transient(
    mv_joint,
    values = MotionJoint,
    syntax = "6.4.19",
    semantics = "7.4",
    doc = "Joint non-zero component pattern for a differential MV (0 = zero, 1 = horizontal only, 2 = vertical only, 3 = both)."
)]
#[wire_transient(
    mv_sign,
    domain = Flag,
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "Sign bit of a non-zero motion vector component delta (0 = positive, 1 = negative)."
)]
#[wire_transient(
    mv_class,
    values = MotionClass,
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "Logarithmic integer-pel magnitude class (0..=10) determining how many integer offset bits follow."
)]
#[wire_transient(
    mv_class0_bit,
    domain = Numeric,
    unit = "px",
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "1-bit integer-pixel magnitude (0 or 1) for mv_class 0."
)]
#[wire_transient(
    mv_bit,
    domain = Contextual,
    unit = "px",
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "Integer magnitude offset bit for mv_class >= 1. The first bit has weight 1 pixel, doubling with each following bit in this component."
)]
#[wire_transient(
    mv_class0_fr,
    domain = Numeric,
    unit = "1/4 px",
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "Quarter-pixel fractional offset (0..=3) for mv_class 0."
)]
#[wire_transient(
    mv_class0_hp,
    domain = Numeric,
    unit = "1/8 px",
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "Eighth-pixel high-precision offset bit for mv_class 0 when high-precision MV is active and predictor is small."
)]
#[wire_transient(
    mv_fr,
    domain = Numeric,
    unit = "1/4 px",
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "Quarter-pixel fractional offset (0..=3) for mv_class >= 1."
)]
#[wire_transient(
    mv_hp,
    domain = Numeric,
    unit = "1/8 px",
    syntax = "6.4.20",
    semantics = "7.4",
    doc = "Eighth-pixel high-precision offset bit for mv_class >= 1 when high-precision MV is active and predictor is small."
)]
#[wire_transient(
    more_coefs,
    domain = Flag,
    syntax = "6.4.24",
    semantics = "7.4",
    doc = "Boolean end-of-block flag: 0 terminates the transform block with zeros; 1 indicates another coefficient token follows."
)]
#[wire_transient(
    token,
    values = CoefficientToken,
    syntax = "6.4.24",
    semantics = "7.4",
    doc = "Tree-coded transform coefficient token (0 = zero, 1..=4 = literal magnitudes, 5..=10 = categories 1..=6 with extra bits)."
)]
#[wire_transient(
    high_bit,
    domain = Contextual,
    syntax = "6.4.26",
    semantics = "7.4",
    doc = "Additional MSB-first magnitude bit for category-6 coefficients in 10-bit or 12-bit profiles (bit_depth - 8 bits, probability 255)."
)]
#[wire_transient(
    coef_bit,
    domain = Contextual,
    syntax = "6.4.26",
    semantics = "7.4",
    doc = "Magnitude bit whose weight depends on the coefficient token category and its MSB-first position in the extra bits."
)]
#[wire_transient(
    sign_bit,
    domain = Flag,
    syntax = "6.4.24",
    semantics = "7.4",
    doc = "Equally-probable sign bit of a non-zero quantized transform coefficient (0 = positive, 1 = negative)."
)]
pub(super) struct Syntax;
