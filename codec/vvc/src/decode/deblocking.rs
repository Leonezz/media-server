//! H.266 V4 §§7.4.3.8 and 7.4.8. An override of a disabled PPS
//! infers an enabled filter, with no disabled bit in the PH or SH.
//! oxideav-h266 0.0.14 infers the opposite, omits the offsets and
//! unconditionally disables the filter if the PPS disabled it.
//! It also leaves PH chroma offsets at zero when they should inherit
//! the signalled luma offsets. The PPS inheritance path handles both.
use super::DecodeError;
use crate::{VvcAccessUnit, access::VvcSliceHeader};

pub(super) type Offsets = [i32; 6];

/// None denotes a disabled filter. Only a signalled override takes
/// precedence. The missing disabled bit on that path infers false.
fn effective<T>(au: &VvcAccessUnit<T>, slice: &VvcSliceHeader) -> Option<Offsets> {
    let ph = au.picture_header();
    let pps = au.config().picture();
    let sh = &slice.controls;
    let (disabled, [y_b, y_t, cb_b, cb_t, cr_b, cr_t]) =
        if sh.sh_deblocking_params_present_flag == Some(true) {
            (
                sh.sh_deblocking_filter_disabled_flag,
                [
                    sh.sh_luma_beta_offset_div2,
                    sh.sh_luma_tc_offset_div2,
                    sh.sh_cb_beta_offset_div2,
                    sh.sh_cb_tc_offset_div2,
                    sh.sh_cr_beta_offset_div2,
                    sh.sh_cr_tc_offset_div2,
                ],
            )
        } else if ph.ph_deblocking_params_present_flag == Some(true) {
            (
                ph.ph_deblocking_filter_disabled_flag,
                [
                    ph.ph_luma_beta_offset_div2,
                    ph.ph_luma_tc_offset_div2,
                    ph.ph_cb_beta_offset_div2,
                    ph.ph_cb_tc_offset_div2,
                    ph.ph_cr_beta_offset_div2,
                    ph.ph_cr_tc_offset_div2,
                ],
            )
        } else {
            (
                pps.pps_deblocking_filter_disabled_flag,
                [
                    pps.pps_luma_beta_offset_div2,
                    pps.pps_luma_tc_offset_div2,
                    pps.pps_cb_beta_offset_div2,
                    pps.pps_cb_tc_offset_div2,
                    pps.pps_cr_beta_offset_div2,
                    pps.pps_cr_tc_offset_div2,
                ],
            )
        };
    let (beta, tc) = (y_b.unwrap_or(0), y_t.unwrap_or(0));
    (disabled != Some(true)).then_some([
        beta,
        tc,
        cb_b.unwrap_or(beta),
        cb_t.unwrap_or(tc),
        cr_b.unwrap_or(beta),
        cr_t.unwrap_or(tc),
    ])
}

pub(super) fn enabled<T>(au: &VvcAccessUnit<T>, slice: &VvcSliceHeader) -> bool {
    effective(au, slice).is_some()
}

#[cfg(feature = "decode")]
pub(super) fn replacement<T>(
    au: &VvcAccessUnit<T>,
    current: Option<&VvcSliceHeader>,
) -> Option<Offsets> {
    let pps = au.config().picture();
    pps.dbf_suffix_bits?;
    // A skipped RASL never runs the filter pass, but StreamDecoder
    // still parses its headers. Enable the temporary PPS whenever any
    // slice overrides it. Each SH consumes its own coded offset widths.
    let values = match current {
        Some(slice) => effective(au, slice)?,
        None => au.slices().iter().find_map(|s| effective(au, s))?,
    };
    let inferred_chroma = au.picture_header().dbf_suffix_bits.is_some() && values[..2] != [0, 0];
    (pps.pps_deblocking_filter_disabled_flag == Some(true) || inferred_chroma).then_some(values)
}

// CtuWalker::continue_slice uses a single picture-wide filter pass.
// All slices share the PPS and PH. Values routed through either one
// are already common, so only compare the effective SH overrides.
// LMCS can genuinely vary per slice and is deliberately excluded.
fn same_filters(a: &VvcSliceHeader, b: &VvcSliceHeader) -> bool {
    let (x, y) = (&a.controls, &b.controls);
    x.sh_sao_luma_used_flag == y.sh_sao_luma_used_flag
        && x.sh_sao_chroma_used_flag == y.sh_sao_chroma_used_flag
        && a.sh_alf_enabled_flag == b.sh_alf_enabled_flag
        && a.sh_alf_aps_id_luma == b.sh_alf_aps_id_luma
        && a.sh_alf_cb_enabled_flag == b.sh_alf_cb_enabled_flag
        && a.sh_alf_cr_enabled_flag == b.sh_alf_cr_enabled_flag
        && a.sh_alf_aps_id_chroma == b.sh_alf_aps_id_chroma
        && a.sh_alf_cc_cb_aps_id == b.sh_alf_cc_cb_aps_id
        && a.sh_alf_cc_cr_aps_id == b.sh_alf_cc_cr_aps_id
        && a.sh_explicit_scaling_list_used_flag == b.sh_explicit_scaling_list_used_flag
        && x.sh_cb_qp_offset.unwrap_or(0) == y.sh_cb_qp_offset.unwrap_or(0)
        && x.sh_cr_qp_offset.unwrap_or(0) == y.sh_cr_qp_offset.unwrap_or(0)
}

pub(super) fn check<T>(au: &VvcAccessUnit<T>) -> Result<(), DecodeError> {
    if au.slices().len() < 2 {
        return Ok(());
    }
    let first = &au.slices()[0];
    let common = effective(au, first);
    for slice in &au.slices()[1..] {
        if common != effective(au, slice) {
            return Err(DecodeError::Unsupported("per-slice deblocking overrides"));
        }
        if !same_filters(first, slice) {
            return Err(DecodeError::Unsupported("per-slice loop-filter parameters"));
        }
    }
    Ok(())
}
