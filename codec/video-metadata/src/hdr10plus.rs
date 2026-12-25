//! SMPTE ST 2094-40, application 4. Each variable-size list is bounded by
//! the syntax (3 windows, 15 percentiles/anchors and two 25 × 25 grids).

use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

/// Common summary. The inspection tree retains the individual window,
/// distribution, grid and mapping fields in transmission order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire_scope(window)]
#[wire_transient(window_upper_left_corner_x)]
#[wire_transient(window_upper_left_corner_y)]
#[wire_transient(window_lower_right_corner_x)]
#[wire_transient(window_lower_right_corner_y)]
#[wire_transient(center_of_ellipse_x)]
#[wire_transient(center_of_ellipse_y)]
#[wire_transient(rotation_angle, unit = "degrees")]
#[wire_transient(semimajor_axis_internal_ellipse)]
#[wire_transient(semimajor_axis_external_ellipse)]
#[wire_transient(semiminor_axis_external_ellipse)]
#[wire_transient(overlap_process_option)]
#[wire_transient(targeted_system_display_actual_peak_luminance_flag)]
#[wire_scope(targeted_system_display_actual_peak_luminance)]
#[wire_transient(mastering_display_actual_peak_luminance_flag)]
#[wire_scope(mastering_display_actual_peak_luminance)]
#[wire_transient(num_rows)]
#[wire_transient(num_cols)]
#[wire_scope(row)]
#[wire_scope(column)]
#[wire_transient(peak_luminance, unit = "1/15")]
#[wire_scope(statistics)]
#[wire_scope(maxscl)]
#[wire_transient(maximum, unit = "1/100000")]
#[wire_transient(average_maxrgb, unit = "1/100000")]
#[wire_transient(num_distribution_maxrgb_percentiles)]
#[wire_scope(distribution)]
#[wire_transient(distribution_maxrgb_percentages, unit = "%")]
#[wire_transient(distribution_maxrgb_percentiles, unit = "1/100000")]
#[wire_transient(fraction_bright_pixels, unit = "1/1000")]
#[wire_scope(mapping)]
#[wire_transient(tone_mapping_flag)]
#[wire_transient(knee_point_x, unit = "1/4095")]
#[wire_transient(knee_point_y, unit = "1/4095")]
#[wire_transient(num_bezier_curve_anchors)]
#[wire_scope(bezier_curve_anchors)]
#[wire_transient(anchor, unit = "1/1023")]
#[wire_transient(color_saturation_mapping_flag)]
#[wire_transient(color_saturation_weight, unit = "1/8")]
#[wire_transient(alignment_zero_bit)]
pub struct Hdr10Plus {
    pub application_version: u8,
    pub num_windows: u8,
    #[wire(unit = "cd/m²")]
    pub targeted_system_display_maximum_luminance: u32,
}

pub(super) fn decode(c: &mut impl BitCursor) -> WireCodecResult<Option<Hdr10Plus>> {
    let f = Hdr10Plus::F;
    let application_version = c.u8_bits(f.application_version, 8)?;
    if application_version > 1 {
        // A future version may change the layout. Preserve its bytes.
        return Ok(None);
    }
    let num_windows = c.try_map_bits(f.num_windows, 2, |n| {
        (n != 0)
            .then_some(n as u8)
            .ok_or(WireCodecError::InvalidData(
                "HDR10+ requires a processing window",
            ))
    })?;
    for i in 1..u32::from(num_windows) {
        c.scope_indexed(f.window, i, window)?;
    }
    let targeted_system_display_maximum_luminance =
        c.u32_bits(f.targeted_system_display_maximum_luminance, 27)?;
    if c.bit(f.targeted_system_display_actual_peak_luminance_flag)? {
        c.scope(f.targeted_system_display_actual_peak_luminance, grid)?;
    }
    for i in 0..u32::from(num_windows) {
        c.scope_indexed(f.statistics, i, statistics)?;
    }
    if c.bit(f.mastering_display_actual_peak_luminance_flag)? {
        c.scope(f.mastering_display_actual_peak_luminance, grid)?;
    }
    for i in 0..u32::from(num_windows) {
        c.scope_indexed(f.mapping, i, mapping)?;
    }
    while !c.is_byte_aligned() {
        c.try_map_bit(f.alignment_zero_bit, |bit| {
            (!bit)
                .then_some(())
                .ok_or(WireCodecError::InvalidData("nonzero HDR10+ alignment bit"))
        })?;
    }
    Ok(Some(Hdr10Plus {
        application_version,
        num_windows,
        targeted_system_display_maximum_luminance,
    }))
}

fn window(c: &mut impl BitCursor) -> WireCodecResult<()> {
    let f = Hdr10Plus::F;
    c.u16_bits(f.window_upper_left_corner_x, 16)?;
    c.u16_bits(f.window_upper_left_corner_y, 16)?;
    c.u16_bits(f.window_lower_right_corner_x, 16)?;
    c.u16_bits(f.window_lower_right_corner_y, 16)?;
    c.u16_bits(f.center_of_ellipse_x, 16)?;
    c.u16_bits(f.center_of_ellipse_y, 16)?;
    c.u8_bits(f.rotation_angle, 8)?;
    c.u16_bits(f.semimajor_axis_internal_ellipse, 16)?;
    c.u16_bits(f.semimajor_axis_external_ellipse, 16)?;
    c.u16_bits(f.semiminor_axis_external_ellipse, 16)?;
    c.bit(f.overlap_process_option)?;
    Ok(())
}

fn grid_size(c: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u32> {
    c.try_map_bits(field, 5, |n| {
        (2..=25)
            .contains(&n)
            .then_some(n as u32)
            .ok_or(WireCodecError::InvalidData(
                "HDR10+ grid dimension outside 2..=25",
            ))
    })
}

fn grid(c: &mut impl BitCursor) -> WireCodecResult<()> {
    let f = Hdr10Plus::F;
    let rows = grid_size(c, f.num_rows)?;
    let cols = grid_size(c, f.num_cols)?;
    for row in 0..rows {
        c.scope_indexed(f.row, row, |c| -> WireCodecResult<()> {
            for col in 0..cols {
                c.scope_indexed(f.column, col, |c| c.bits(f.peak_luminance, 4))?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn statistics(c: &mut impl BitCursor) -> WireCodecResult<()> {
    let f = Hdr10Plus::F;
    for component in 0..3 {
        c.scope_indexed(f.maxscl, component, |c| c.bits(f.maximum, 17))?;
    }
    c.bits(f.average_maxrgb, 17)?;
    let n = c.u32_bits(f.num_distribution_maxrgb_percentiles, 4)?;
    for i in 0..n {
        c.scope_indexed(f.distribution, i, |c| -> WireCodecResult<()> {
            c.bits(f.distribution_maxrgb_percentages, 7)?;
            c.bits(f.distribution_maxrgb_percentiles, 17)?;
            Ok(())
        })?;
    }
    c.bits(f.fraction_bright_pixels, 10)?;
    Ok(())
}

fn mapping(c: &mut impl BitCursor) -> WireCodecResult<()> {
    let f = Hdr10Plus::F;
    if c.bit(f.tone_mapping_flag)? {
        c.bits(f.knee_point_x, 12)?;
        c.bits(f.knee_point_y, 12)?;
        let n = c.u32_bits(f.num_bezier_curve_anchors, 4)?;
        for i in 0..n {
            c.scope_indexed(f.bezier_curve_anchors, i, |c| c.bits(f.anchor, 10))?;
        }
    }
    if c.bit(f.color_saturation_mapping_flag)? {
        c.bits(f.color_saturation_weight, 6)?;
    }
    Ok(())
}
