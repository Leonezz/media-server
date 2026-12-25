//! SMPTE ST 2094-40, application 4. Each variable-size list is bounded by
//! the syntax (3 windows, 15 percentiles/anchors and two 25 × 25 grids).

use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

/// Window geometry, per-window colour statistics and display mapping
/// parameters carried by an HDR10+ dynamic metadata message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
#[wire_scope(
    window,
    doc = "Geometry of an additional processing window. Window zero covers the complete picture."
)]
#[wire_transient(
    window_upper_left_corner_x,
    unit = "pixels",
    doc = "Horizontal position of the left edge of the window."
)]
#[wire_transient(
    window_upper_left_corner_y,
    unit = "pixels",
    doc = "Vertical position of the top edge of the window."
)]
#[wire_transient(
    window_lower_right_corner_x,
    unit = "pixels",
    doc = "Horizontal position of the right edge of the window."
)]
#[wire_transient(
    window_lower_right_corner_y,
    unit = "pixels",
    doc = "Vertical position of the bottom edge of the window."
)]
#[wire_transient(
    center_of_ellipse_x,
    unit = "pixels",
    doc = "Horizontal coordinate of the ellipse centre.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.2"
)]
#[wire_transient(
    center_of_ellipse_y,
    unit = "pixels",
    doc = "Vertical coordinate of the ellipse centre.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.2"
)]
#[wire_transient(
    rotation_angle,
    unit = "degrees",
    doc = "Rotation of the major axis of the ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.3"
)]
#[wire_transient(
    semimajor_axis_internal_ellipse,
    unit = "pixels",
    doc = "Semi-major axis of the inner ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.4"
)]
#[wire_transient(
    semimajor_axis_external_ellipse,
    unit = "pixels",
    doc = "Semi-major axis of the outer ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.5"
)]
#[wire_transient(
    semiminor_axis_external_ellipse,
    unit = "pixels",
    doc = "Semi-minor axis of the outer ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.6"
)]
#[wire_transient(
    overlap_process_option,
    doc = "Selects weighted averaging or layering for overlapping windows.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.7"
)]
#[wire_transient(
    targeted_system_display_actual_peak_luminance_flag,
    doc = "Indicates that a target display peak luminance grid follows."
)]
#[wire_scope(
    targeted_system_display_actual_peak_luminance,
    doc = "Actual peak luminance lookup table for the target display.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "7.2"
)]
#[wire_transient(
    mastering_display_actual_peak_luminance_flag,
    doc = "Indicates that a mastering display peak luminance grid follows."
)]
#[wire_scope(
    mastering_display_actual_peak_luminance,
    doc = "Actual peak luminance lookup table for the mastering display.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.2"
)]
#[wire_transient(num_rows, doc = "Number of rows in this peak luminance table.")]
#[wire_transient(num_cols, doc = "Number of columns in this peak luminance table.")]
#[wire_scope(row, doc = "Indexed row of the current display table.")]
#[wire_scope(column, doc = "Indexed cell in the current row.")]
#[wire_transient(
    peak_luminance,
    unit = "1/15",
    doc = "Normalised actual peak luminance at this table position."
)]
#[wire_scope(
    statistics,
    doc = "Signal statistics for one processing window, starting with the whole picture."
)]
#[wire_scope(
    maxscl,
    doc = "Maximum scene level for one colour component in red, green, blue order."
)]
#[wire_transient(
    maximum,
    unit = "1/100000",
    doc = "Maximum linearised component value within the selected pixels.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.3"
)]
#[wire_transient(
    average_maxrgb,
    unit = "1/100000",
    doc = "Mean of the per-pixel maxima of the linearised RGB components.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.4"
)]
#[wire_transient(
    num_distribution_maxrgb_percentiles,
    doc = "Number of percentage and MaxRGB value pairs in this window."
)]
#[wire_scope(
    distribution,
    doc = "One point in the distribution of per-pixel RGB maxima.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.5"
)]
#[wire_transient(
    distribution_maxrgb_percentages,
    unit = "%",
    doc = "Percentage associated with this MaxRGB distribution value."
)]
#[wire_transient(
    distribution_maxrgb_percentiles,
    unit = "1/100000",
    doc = "Linearised MaxRGB value at the associated percentage."
)]
#[wire_transient(
    fraction_bright_pixels,
    unit = "1/1000",
    doc = "Fraction of selected pixels classified as bright.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.6"
)]
#[wire_scope(
    mapping,
    doc = "Tone and saturation mapping parameters for one processing window."
)]
#[wire_transient(
    tone_mapping_flag,
    doc = "Indicates that a knee point and Bézier control points follow.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7"
)]
#[wire_transient(
    knee_point_x,
    unit = "1/4095",
    doc = "Normalised input coordinate where the linear segment meets the curve.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7.2"
)]
#[wire_transient(
    knee_point_y,
    unit = "1/4095",
    doc = "Normalised output coordinate at the tone mapping knee.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7.2"
)]
#[wire_transient(
    num_bezier_curve_anchors,
    doc = "Count of intermediate Bézier curve anchors."
)]
#[wire_scope(
    bezier_curve_anchors,
    doc = "One indexed control point between the knee and the endpoint."
)]
#[wire_transient(
    anchor,
    unit = "1/1023",
    doc = "Normalised Bézier anchor value.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7.3"
)]
#[wire_transient(
    color_saturation_mapping_flag,
    doc = "Indicates the presence of a saturation adjustment weight."
)]
#[wire_transient(
    color_saturation_weight,
    unit = "1/8",
    doc = "Weight governing saturation adjustment after tone mapping.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.8"
)]
#[wire_transient(
    alignment_zero_bit,
    doc = "Zero padding up to the next whole byte of registered data."
)]
pub struct Hdr10Plus {
    /// Version of application 4 carried by this message.
    #[wire(spec = media_standards::SMPTE_ST_2094_40_2020, semantics = "5")]
    pub application_version: u8,
    /// Number of processing windows including the full picture.
    #[wire(spec = media_standards::SMPTE_ST_2094_40_2020, semantics = "9.2")]
    pub num_windows: u8,
    /// Nominal maximum luminance of the target system display.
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
