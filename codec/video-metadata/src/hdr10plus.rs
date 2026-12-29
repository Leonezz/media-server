//! SMPTE ST 2094-40, application 4. Each variable-size list is bounded by
//! the syntax (3 windows, 15 percentiles/anchors and two 25 × 25 grids).

use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

wire_codec::value_table! {
    ApplicationVersion, "st2094_40.application_version", media_standards::SMPTE_ST_2094_40_2020, "5",
    [
        (Exact(0), Assigned, "Version 0", "Up to 15 distribution entries and 15 Bézier anchors per window."),
        (Exact(1), Assigned, "Version 1", "Nine distribution entries and up to nine Bézier anchors per window."),
    ]
}

wire_codec::value_table! {
    OverlapProcess, "st2094_40.overlap_process_option", media_standards::SMPTE_ST_2094_40_2020, "6.7",
    [
        (Exact(0), Assigned, "WeightedAverage", "Blend each elliptical selection with the full-picture window."),
        (Exact(1), Assigned, "Layering", "Blend the lowest-numbered contributing additional window with the full-picture window."),
    ]
}

/// Window geometry, per-window colour statistics and display mapping
/// parameters carried by an HDR10+ dynamic metadata message.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
#[wire_transient(
    targeted_system_display_actual_peak_luminance_flag,
    domain = Flag,
    doc = "Indicates that a target display peak luminance grid follows."
)]
#[wire_transient(
    mastering_display_actual_peak_luminance_flag,
    domain = Flag,
    doc = "Indicates that a mastering display peak luminance grid follows."
)]
#[wire_transient(
    alignment_zero_bit,
    domain = Reserved,
    doc = "Zero padding up to the next whole byte of registered data."
)]
#[wire_transient(num_windows, domain = Numeric,doc="Number of processing windows including the full picture.",spec=media_standards::SMPTE_ST_2094_40_2020, semantics="9.2")]
pub struct Hdr10Plus {
    /// Version of application 4 carried by this message.
    #[wire(
        values = ApplicationVersion,
        spec = media_standards::SMPTE_ST_2094_40_2020,
        semantics = "5",
        constraint = "8.5.3",
        constraint = "8.5.4",
        constraint = "8.7.3"
    )]
    pub application_version: u8,
    /// Nominal maximum luminance of the target system display.
    #[wire(domain = Numeric, unit = "cd/m²")]
    pub targeted_system_display_maximum_luminance: u32,
    /// Processing windows, joined by index across the three runs of syntax.
    #[wire(domain = Structure)]
    pub windows: Vec<ProcessingWindow>,
    #[wire(domain = Structure, doc = "Actual peak luminance lookup table for the target display.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "7.2")]
    pub targeted_system_display_actual_peak_luminance: Option<PeakGrid>,
    #[wire(domain = Structure, doc = "Actual peak luminance lookup table for the mastering display.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.2")]
    pub mastering_display_actual_peak_luminance: Option<PeakGrid>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
pub struct ProcessingWindow {
    #[wire(
        domain = Structure,
        doc = "Geometry of an additional processing window. Window zero covers the complete picture."
    )]
    pub window: Option<Geometry>,
    #[wire(domain = Structure, doc = "Signal statistics for one processing window, starting with the whole picture.")]
    pub statistics: Statistics,
    #[wire(domain = Structure, doc = "Tone and saturation mapping parameters for one processing window.")]
    pub mapping: Mapping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
pub struct Geometry {
    #[wire(
        domain = Numeric,
        unit = "pixels",
        doc = "Horizontal position of the left edge of the window."
    )]
    pub window_upper_left_corner_x: u16,
    #[wire(
        domain = Numeric,
        unit = "pixels",
        doc = "Vertical position of the top edge of the window."
    )]
    pub window_upper_left_corner_y: u16,
    #[wire(
        domain = Numeric,
        unit = "pixels",
        doc = "Horizontal position of the right edge of the window."
    )]
    pub window_lower_right_corner_x: u16,
    #[wire(
        domain = Numeric,
        unit = "pixels",
        doc = "Vertical position of the bottom edge of the window."
    )]
    pub window_lower_right_corner_y: u16,
    #[wire(domain = Numeric, unit = "pixels",
    doc = "Horizontal coordinate of the ellipse centre.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.2")]
    pub center_of_ellipse_x: u16,
    #[wire(domain = Numeric, unit = "pixels",
    doc = "Vertical coordinate of the ellipse centre.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.2")]
    pub center_of_ellipse_y: u16,
    #[wire(domain = Numeric, unit = "degrees",
    doc = "Rotation of the major axis of the ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.3")]
    pub rotation_angle: u8,
    #[wire(domain = Numeric, unit = "pixels",
    doc = "Semi-major axis of the inner ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.4")]
    pub semimajor_axis_internal_ellipse: u16,
    #[wire(domain = Numeric, unit = "pixels",
    doc = "Semi-major axis of the outer ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.5")]
    pub semimajor_axis_external_ellipse: u16,
    #[wire(domain = Numeric, unit = "pixels",
    doc = "Semi-minor axis of the outer ellipse.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.6")]
    pub semiminor_axis_external_ellipse: u16,
    #[wire(values = OverlapProcess, doc = "Selects layering when set and weighted averaging when clear for overlapping windows.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "6.7")]
    pub overlap_process_option: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
#[wire_transient(num_rows, domain = Numeric, doc = "Number of rows in this peak luminance table.")]
#[wire_transient(num_cols, domain = Numeric, doc = "Number of columns in this peak luminance table.")]
pub struct PeakGrid {
    #[wire(domain = Structure, doc = "Indexed row of the current display table.")]
    pub row: Vec<PeakRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
pub struct PeakRow {
    #[wire(domain = Structure, doc = "Indexed cell in the current row.")]
    pub column: Vec<PeakCell>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
pub struct PeakCell {
    #[wire(
        domain = Numeric,
        unit = "1/15",
        doc = "Normalised actual peak luminance at this table position."
    )]
    pub peak_luminance: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
#[wire_transient(
    num_distribution_maxrgb_percentiles,
    domain = Numeric,
    doc = "Number of percentage and MaxRGB value pairs in this window."
)]
pub struct Statistics {
    #[wire(domain = Structure, doc = "Maximum scene level for one colour component in red, green, blue order.")]
    pub maxscl: [Component; 3],
    #[wire(domain = Numeric, unit = "1/100000",
    doc = "Mean of the per-pixel maxima of the linearised RGB components.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.4")]
    pub average_maxrgb: u32,
    #[wire(domain = Structure, doc = "One point in the distribution of per-pixel RGB maxima.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.5")]
    pub distribution: Vec<Distribution>,
    #[wire(domain = Numeric, unit = "1/1000",
    doc = "Fraction of selected pixels classified as bright.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.6")]
    pub fraction_bright_pixels: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
pub struct Component {
    #[wire(domain = Numeric, unit = "1/100000",
    doc = "Maximum linearised component value within the selected pixels.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.3")]
    pub maximum: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
pub struct Distribution {
    #[wire(
        domain = Numeric,
        unit = "%",
        doc = "Percentage associated with this MaxRGB distribution value."
    )]
    pub distribution_maxrgb_percentages: u8,
    #[wire(
        domain = Numeric,
        unit = "1/100000",
        doc = "Linearised MaxRGB value at the associated percentage."
    )]
    pub distribution_maxrgb_percentiles: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
#[wire_transient(tone_mapping_flag, domain = Flag, doc = "Indicates that a knee point and Bézier control points follow.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7")]
#[wire_transient(
    color_saturation_mapping_flag,
    domain = Flag,
    doc = "Indicates the presence of a saturation adjustment weight."
)]
pub struct Mapping {
    #[wire(domain = Numeric, unit = "1/8",
    doc = "Weight governing saturation adjustment after tone mapping.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.8")]
    pub color_saturation_weight: Option<u8>,
    /// Optional knee point and control points of the tone-mapping curve.
    #[wire(domain = Structure)]
    pub tone_mapping: Option<ToneMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
#[wire_transient(
    num_bezier_curve_anchors,
    domain = Numeric,
    doc = "Count of intermediate Bézier curve anchors."
)]
pub struct ToneMapping {
    #[wire(domain = Numeric, unit = "1/4095",
    doc = "Normalised input coordinate where the linear segment meets the curve.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7.2")]
    pub knee_point_x: u16,
    #[wire(domain = Numeric, unit = "1/4095",
    doc = "Normalised output coordinate at the tone mapping knee.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7.2")]
    pub knee_point_y: u16,
    #[wire(domain = Structure, doc = "One indexed control point between the knee and the endpoint.")]
    pub bezier_curve_anchors: Vec<Anchor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "9.1", role = semantics)
)]
pub struct Anchor {
    #[wire(domain = Numeric, unit = "1/1023",
    doc = "Normalised Bézier anchor value.",
    spec = media_standards::SMPTE_ST_2094_40_2020,
    semantics = "8.7.3")]
    pub anchor: u16,
}

/// Future versions have a different, unknown layout. The caller retains
/// the remaining bytes rather than interpreting them as an ST 2094-40 table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Application4 {
    Known(Hdr10Plus),
    Future { application_version: u8 },
}

pub(super) fn decode(c: &mut impl BitCursor) -> WireCodecResult<Application4> {
    let f = Hdr10Plus::F;
    let application_version = c.u8_bits(f.application_version, 8)?;
    if application_version > 1 {
        return Ok(Application4::Future {
            application_version,
        });
    }
    let count = c.try_map_bits(f.num_windows, 2, |n| {
        (n != 0)
            .then_some(n as usize)
            .ok_or(WireCodecError::InvalidData(
                "HDR10+ requires a processing window",
            ))
    })?;
    // The full-picture window has no geometry in the bitstream. All three
    // loops use the same indices even though other syntax separates them.
    let w = ProcessingWindow::F;
    let mut geometry = [None; 3];
    for (i, slot) in geometry[..count].iter_mut().enumerate().skip(1) {
        *slot = Some(c.scope_indexed(w.window, i as u32, window)?);
    }
    let targeted_system_display_maximum_luminance =
        c.u32_bits(f.targeted_system_display_maximum_luminance, 27)?;
    let targeted_system_display_actual_peak_luminance = c
        .bit(f.targeted_system_display_actual_peak_luminance_flag)?
        .then(|| c.scope(f.targeted_system_display_actual_peak_luminance, grid))
        .transpose()?;
    let mut statistics_by_index = Vec::with_capacity(count);
    for i in 0..count {
        statistics_by_index.push(c.scope_indexed(w.statistics, i as u32, statistics)?);
    }
    let mastering_display_actual_peak_luminance = c
        .bit(f.mastering_display_actual_peak_luminance_flag)?
        .then(|| c.scope(f.mastering_display_actual_peak_luminance, grid))
        .transpose()?;
    let mut windows = Vec::with_capacity(count);
    for (i, statistics) in statistics_by_index.into_iter().enumerate() {
        windows.push(ProcessingWindow {
            window: geometry[i],
            statistics,
            mapping: c.scope_indexed(w.mapping, i as u32, mapping)?,
        });
    }
    while !c.is_byte_aligned() {
        c.try_map_bit(f.alignment_zero_bit, |bit| {
            (!bit)
                .then_some(())
                .ok_or(WireCodecError::InvalidData("nonzero HDR10+ alignment bit"))
        })?;
    }

    Ok(Application4::Known(Hdr10Plus {
        application_version,
        windows,
        targeted_system_display_maximum_luminance,
        targeted_system_display_actual_peak_luminance,
        mastering_display_actual_peak_luminance,
    }))
}

fn window(c: &mut impl BitCursor) -> WireCodecResult<Geometry> {
    let f = Geometry::F;
    Ok(Geometry {
        window_upper_left_corner_x: c.u16_bits(f.window_upper_left_corner_x, 16)?,
        window_upper_left_corner_y: c.u16_bits(f.window_upper_left_corner_y, 16)?,
        window_lower_right_corner_x: c.u16_bits(f.window_lower_right_corner_x, 16)?,
        window_lower_right_corner_y: c.u16_bits(f.window_lower_right_corner_y, 16)?,
        center_of_ellipse_x: c.u16_bits(f.center_of_ellipse_x, 16)?,
        center_of_ellipse_y: c.u16_bits(f.center_of_ellipse_y, 16)?,
        rotation_angle: c.u8_bits(f.rotation_angle, 8)?,
        semimajor_axis_internal_ellipse: c.u16_bits(f.semimajor_axis_internal_ellipse, 16)?,
        semimajor_axis_external_ellipse: c.u16_bits(f.semimajor_axis_external_ellipse, 16)?,
        semiminor_axis_external_ellipse: c.u16_bits(f.semiminor_axis_external_ellipse, 16)?,
        overlap_process_option: c.bit(f.overlap_process_option)?,
    })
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

fn grid(c: &mut impl BitCursor) -> WireCodecResult<PeakGrid> {
    let f = PeakGrid::F;
    let rows = grid_size(c, f.num_rows)?;
    let cols = grid_size(c, f.num_cols)?;
    let mut row = Vec::with_capacity(rows as usize);
    for i in 0..rows {
        row.push(c.scope_indexed(f.row, i, |c| -> WireCodecResult<_> {
            let mut column = Vec::with_capacity(cols as usize);
            for j in 0..cols {
                column.push(
                    c.scope_indexed(PeakRow::F.column, j, |c| -> WireCodecResult<_> {
                        Ok(PeakCell {
                            peak_luminance: c.u8_bits(PeakCell::F.peak_luminance, 4)?,
                        })
                    })?,
                );
            }
            Ok(PeakRow { column })
        })?);
    }
    Ok(PeakGrid { row })
}

fn statistics(c: &mut impl BitCursor) -> WireCodecResult<Statistics> {
    let f = Statistics::F;
    let mut maxscl = [Component { maximum: 0 }; 3];
    for (i, component) in maxscl.iter_mut().enumerate() {
        component.maximum =
            c.scope_indexed(f.maxscl, i as u32, |c| c.u32_bits(Component::F.maximum, 17))?;
    }
    let average_maxrgb = c.u32_bits(f.average_maxrgb, 17)?;
    let n = c.u32_bits(f.num_distribution_maxrgb_percentiles, 4)?;
    let mut distribution = Vec::with_capacity(n as usize);
    for i in 0..n {
        distribution.push(
            c.scope_indexed(f.distribution, i, |c| -> WireCodecResult<_> {
                let d = Distribution::F;
                Ok(Distribution {
                    distribution_maxrgb_percentages: c
                        .u8_bits(d.distribution_maxrgb_percentages, 7)?,
                    distribution_maxrgb_percentiles: c
                        .u32_bits(d.distribution_maxrgb_percentiles, 17)?,
                })
            })?,
        );
    }
    Ok(Statistics {
        maxscl,
        average_maxrgb,
        distribution,
        fraction_bright_pixels: c.u16_bits(f.fraction_bright_pixels, 10)?,
    })
}

fn mapping(c: &mut impl BitCursor) -> WireCodecResult<Mapping> {
    let f = Mapping::F;
    let tone_mapping = if c.bit(f.tone_mapping_flag)? {
        let t = ToneMapping::F;
        let knee_point_x = c.u16_bits(t.knee_point_x, 12)?;
        let knee_point_y = c.u16_bits(t.knee_point_y, 12)?;
        let n = c.u32_bits(t.num_bezier_curve_anchors, 4)?;
        let mut bezier_curve_anchors = Vec::with_capacity(n as usize);
        for i in 0..n {
            let anchor = c.scope_indexed(t.bezier_curve_anchors, i, |c| {
                c.u16_bits(Anchor::F.anchor, 10)
            })?;
            bezier_curve_anchors.push(Anchor { anchor });
        }
        Some(ToneMapping {
            knee_point_x,
            knee_point_y,
            bezier_curve_anchors,
        })
    } else {
        None
    };
    let color_saturation_weight = c
        .bit(f.color_saturation_mapping_flag)?
        .then(|| c.u8_bits(f.color_saturation_weight, 6))
        .transpose()?;
    Ok(Mapping {
        tone_mapping,
        color_saturation_weight,
    })
}
