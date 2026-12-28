//! Sample positions and coefficient positions have independent cursors. The
//! transform mixes a whole block, so a clicked pixel cannot select a frequency.

use std::borrow::Cow;

use analyzer_playback::reconstruction::{
    Component, FilterRegion, Reconstruction, ReconstructionBlock, ResidualSource, Scan, Transform,
    TransformKind,
};
use rust_i18n::t;

use super::FilterStep;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixStage {
    Prediction,
    Inverse,
    BeforeColour,
    Residual,
    PreFilter,
    Levels,
    Dequant,
    DcLevels,
    Hadamard,
    DcOutput,
}

impl MatrixStage {
    pub fn is_sample(self) -> bool {
        matches!(
            self,
            Self::Prediction
                | Self::Inverse
                | Self::BeforeColour
                | Self::Residual
                | Self::PreFilter
        )
    }

    pub fn is_dc_output(self) -> bool {
        matches!(self, Self::Hadamard | Self::DcOutput)
    }

    pub fn label(self) -> Cow<'static, str> {
        match self {
            Self::Prediction => t!("recon_prediction"),
            Self::Inverse => t!("recon_inverse"),
            Self::BeforeColour => t!("recon_before_colour"),
            Self::Residual => t!("recon_residual"),
            Self::PreFilter => t!("dep_unfiltered"),
            Self::Levels => t!("recon_quantized"),
            Self::Dequant => t!("recon_dequantized"),
            Self::DcLevels => t!("recon_dc"),
            Self::Hadamard => "Hadamard".into(),
            Self::DcOutput => t!("recon_dc_output"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReconstructionSelection {
    pub component: Component,
    samples: Option<MatrixStage>,
    coefficients: Option<MatrixStage>,
    sample: Option<usize>,
    coefficient: Option<usize>,
    dc_level: Option<usize>,
    dc_output: Option<usize>,
    pub zoom_samples: bool,
    pub zoom_coefficients: bool,
    /// The filter window can extend beyond the transform block.
    pub filter_cell: Option<usize>,
    pub filter_step: Option<FilterStep>,
}

impl ReconstructionSelection {
    pub fn component(self, component: Component) -> Self {
        if self.component == component {
            return self;
        }
        Self {
            component,
            filter_step: self.filter_step,
            ..Self::default()
        }
    }

    pub fn stage(mut self, stage: MatrixStage) -> Self {
        if stage.is_sample() {
            self.samples = Some(stage);
        } else {
            self.coefficients = Some(stage);
        }
        self
    }

    pub fn cell(self, stage: MatrixStage, index: usize) -> Self {
        let mut next = self.stage(stage);
        if stage.is_sample() {
            next.sample = Some(index);
        } else if stage == MatrixStage::DcLevels {
            next.dc_level = Some(index);
        } else if stage.is_dc_output() {
            next.dc_output = Some(index);
        } else {
            next.coefficient = Some(index);
        }
        next
    }
}

pub struct ReconstructionReport {
    pub summary: String,
    pub samples: BlockMatrix,
    pub coefficients: Result<BlockMatrix, Cow<'static, str>>,
}

/// Only a measured row has an associated matrix. Labels for a scan index,
/// an unclipped sum or a separate DC location are never selection keys.
#[derive(Debug, PartialEq, Eq)]
pub struct MatrixField {
    pub label: Cow<'static, str>,
    pub value: String,
    pub stage: Option<MatrixStage>,
}

impl MatrixField {
    fn metric(stage: MatrixStage, value: String) -> Self {
        Self {
            label: stage.label(),
            value,
            stage: Some(stage),
        }
    }

    fn context(label: Cow<'static, str>, value: String) -> Self {
        Self {
            label,
            value,
            stage: None,
        }
    }
}

pub struct BlockMatrix {
    pub stage: MatrixStage,
    pub choices: Vec<MatrixStage>,
    pub columns: usize,
    pub values: Vec<i32>,
    pub selected: usize,
    /// Previous and next raster positions in sample or logical scan order.
    pub adjacent: [usize; 2],
    /// Locked sample, or the DC output feeding the selected block.
    pub marker: Option<usize>,
    /// The first level cell belongs to the separate DC group.
    pub separate_dc: bool,
    pub heading: String,
    pub fields: Vec<MatrixField>,
    pub note: String,
}

fn transform_name(t: &Transform) -> Cow<'static, str> {
    match t.kind {
        TransformKind::Integer(name) => t!("recon_integer", name = name),
        TransformKind::Named(name) => name.into(),
        TransformKind::Dct => "DCT".into(),
        TransformKind::Dst => "DST".into(),
        TransformKind::TransformSkip => t!("recon_skip"),
        TransformKind::TransquantBypass => t!("recon_bypass"),
    }
}

/// A compact comparison at the lock, independent of the cursors in the
/// larger matrices. All stages use the same component sample coordinates.
pub struct SamplePatch {
    pub columns: usize,
    pub locked: usize,
    pub prediction: Option<(Vec<i32>, Vec<i32>)>,
    pub pre_filter: Vec<i32>,
    pub output: Option<Vec<i32>>,
}

pub fn sample_patch(
    data: &Reconstruction,
    coded: (u32, u32),
    component: Component,
    filter: Option<&FilterRegion>,
) -> Option<SamplePatch> {
    let block = data.planes[component as usize].as_ref().ok()?;
    let (px, py) = data.layout.point(component, coded)?;
    let area = block.rect;
    let (x, y) = (px.checked_sub(area.x)?, py.checked_sub(area.y)?);
    if x >= area.width || y >= area.height {
        return None;
    }
    let filter = filter.filter(|f| f.index_at((px, py)).is_some());
    // At cropped edges a native filter window can cover fewer samples than
    // the transform block. Compare only their actual intersection.
    let mut x0 = px - x % 4;
    let mut y0 = py - y % 4;
    let mut x1 = x0.saturating_add(4).min(area.x.checked_add(area.width)?);
    let mut y1 = y0.saturating_add(4).min(area.y.checked_add(area.height)?);
    if let Some(f) = filter {
        x0 = x0.max(f.rect.x);
        y0 = y0.max(f.rect.y);
        x1 = x1.min(f.rect.x.checked_add(f.rect.width)?);
        y1 = y1.min(f.rect.y.checked_add(f.rect.height)?);
    }
    let columns = (x1 - x0) as usize;
    let mut patch = SamplePatch {
        columns,
        locked: (py - y0) as usize * columns + (px - x0) as usize,
        prediction: block
            .source
            .has_predictor()
            .then(|| (Vec::new(), Vec::new())),
        pre_filter: Vec::new(),
        output: filter.map(|_| Vec::new()),
    };
    for row in y0..y1 {
        for col in x0..x1 {
            let i = (row - area.y) as usize * area.width as usize + (col - area.x) as usize;
            if let Some((pred, delta)) = &mut patch.prediction {
                pred.push(i32::from(*block.predictor.get(i)?));
                delta.push(*block.residual.get(i)?);
            }
            let sample = *block.pre_filter.get(i)?;
            patch.pre_filter.push(i32::from(sample));
            if let (Some(f), Some(output)) = (filter, &mut patch.output) {
                let j = f.index_at((col, row))?;
                if f.pre_filter.get(j) == Some(&sample)
                    && let Some(&value) = f.output().get(j)
                {
                    output.push(i32::from(value));
                } else {
                    patch.output = None;
                }
            }
        }
    }
    Some(patch)
}

pub fn project_reconstruction(
    data: &Reconstruction,
    coded: (u32, u32),
    selection: ReconstructionSelection,
) -> Result<ReconstructionReport, Cow<'static, str>> {
    let block = data.planes[selection.component as usize]
        .as_ref()
        .map_err(|&e| e)?;
    let area = block.rect;
    let (px, py) = data
        .layout
        .point(selection.component, coded)
        .ok_or_else(|| t!("recon_outside"))?;
    let (x, y) = (px.wrapping_sub(area.x), py.wrapping_sub(area.y));
    if x >= area.width || y >= area.height {
        return Err(t!("recon_outside"));
    }
    let locked = (y * area.width + x) as usize;
    let (kind, transform, reason) = match &block.source {
        ResidualSource::Coded(t) => (transform_name(t), Some(t.as_ref()), "".into()),
        ResidualSource::CrossComponent { scale, transform } => {
            let prediction = t!("recon_cross_component", scale = *scale);
            let name = match transform {
                Some(tx) => format!("{} · {prediction}", transform_name(tx)).into(),
                None => prediction,
            };
            (name, transform.as_deref(), t!("recon_cross_component_only"))
        }
        ResidualSource::AdaptiveColour {
            transform,
            scale,
            bypass,
            ..
        } => {
            let mut stages = Vec::new();
            if let Some(tx) = transform {
                stages.push(transform_name(tx));
            }
            if let Some(scale) = scale {
                stages.push(t!("recon_cross_component", scale = *scale));
            }
            stages.push(if *bypass {
                t!("recon_act_bypass")
            } else {
                "ACT".into()
            });
            (
                stages.join(" · ").into(),
                transform.as_deref(),
                t!("recon_act_only"),
            )
        }
        ResidualSource::Uncoded => (t!("recon_no_residual"), None, t!("recon_no_residual_help")),
        ResidualSource::Skip => (t!("recon_skipped"), None, t!("recon_skipped_help")),
        ResidualSource::NoTransformTree => (t!("recon_no_tree"), None, t!("recon_no_tree_help")),
        ResidualSource::Palette(_) => (t!("mv_palette"), None, t!("recon_palette_help")),
        ResidualSource::Pcm => ("PCM".into(), None, t!("recon_pcm_help")),
    };
    let qp = transform
        .and_then(|t| t.qp)
        .map(|q| format!(" · QP′ {q}"))
        .unwrap_or_default();
    let summary = t!(
        "recon_block",
        component = kind,
        extra = qp,
        depth = data.bit_depth,
        width = area.width,
        height = area.height,
        x = area.x,
        y = area.y
    )
    .into_owned();
    let samples = sample_matrix(block, transform, locked, selection);
    let coefficients = coefficient_matrix(block, transform, selection).ok_or(reason);
    Ok(ReconstructionReport {
        summary,
        samples,
        coefficients,
    })
}

fn sample_matrix(
    block: &ReconstructionBlock,
    transform: Option<&Transform>,
    locked: usize,
    selection: ReconstructionSelection,
) -> BlockMatrix {
    use MatrixStage::*;
    let side = block.rect.width as usize;
    let i = selection
        .sample
        .filter(|&i| i < block.pre_filter.len())
        .unwrap_or(locked);
    let x = block.rect.x as usize + i % side;
    let y = block.rect.y as usize + i / side;
    let inverse = transform.and_then(|t| t.before_modification.as_ref());
    let before_colour = match &block.source {
        ResidualSource::AdaptiveColour { before, .. } => Some(before),
        _ => None,
    };
    let mut choices = Vec::new();
    let mut fields = Vec::new();
    let pre = block.pre_filter[i];
    let mut note = t!("recon_pre_filter").into_owned();
    if let ResidualSource::Palette(samples) = &block.source {
        use analyzer_playback::reconstruction::PaletteSample;
        match samples[i] {
            PaletteSample::Entry { index, predictor } => {
                fields.push(MatrixField::context(t!("palette_index"), index.to_string()));
                if let Some(slot) = predictor {
                    fields.push(MatrixField::context(
                        t!("palette_predictor"),
                        slot.to_string(),
                    ));
                }
            }
            PaletteSample::Escape { value, qp } => {
                fields.push(MatrixField::context(
                    t!("palette_escape_value"),
                    value.to_string(),
                ));
                if let Some(qp) = qp {
                    fields.push(MatrixField::context("QP′".into(), qp.to_string()));
                }
            }
        }
    }
    if block.source.has_predictor() {
        choices.push(Prediction);
        let pred = block.predictor[i];
        let delta = block.residual[i];
        let sum = i64::from(pred) + i64::from(delta);
        fields.push(MatrixField::metric(Prediction, pred.to_string()));
        if let Some(values) = inverse {
            choices.push(Inverse);
            fields.push(MatrixField::metric(Inverse, values[i].to_string()));
        }
        if let Some(values) = before_colour {
            choices.push(BeforeColour);
            fields.push(MatrixField::metric(BeforeColour, values[i].to_string()));
        }
        choices.push(Residual);
        fields.push(MatrixField::metric(Residual, format!("{delta:+}")));
        if sum != i64::from(pre) {
            fields.push(MatrixField::context(t!("recon_sum"), sum.to_string()));
            note = t!("recon_clip", sum = sum, clipped = pre).into_owned();
        }
    }
    choices.push(PreFilter);
    fields.push(MatrixField::metric(PreFilter, pre.to_string()));
    let default = if transform.is_some() {
        Residual
    } else {
        PreFilter
    };
    let stage = selection
        .samples
        .filter(|s| choices.contains(s))
        .unwrap_or(default);
    let unsigned = |v: &[u16]| v.iter().copied().map(i32::from).collect();
    let values = match stage {
        Prediction => unsigned(&block.predictor),
        Inverse => inverse.unwrap().clone(),
        BeforeColour => before_colour.unwrap().clone(),
        Residual => block.residual.clone(),
        _ => unsigned(&block.pre_filter),
    };
    BlockMatrix {
        stage,
        choices,
        columns: side,
        values,
        selected: i,
        marker: Some(locked),
        adjacent: raster_neighbors(i, block.pre_filter.len()),
        separate_dc: false,
        heading: t!("recon_sample", x = x, y = y).into_owned(),
        fields,
        note,
    }
}

fn raster_neighbors(index: usize, len: usize) -> [usize; 2] {
    [(index + len - 1) % len, (index + 1) % len]
}

fn scan_neighbors(scan: &[u16], index: usize) -> [usize; 2] {
    let n = scan.len();
    scan.iter()
        .position(|&p| usize::from(p) == index)
        .map_or([n - 1, 0], |pos| raster_neighbors(pos, n))
        .map(|p| usize::from(scan[p]))
}

fn selected_level(selection: Option<usize>, scan: &[u16], levels: &[i32]) -> usize {
    selection
        .filter(|&i| i < levels.len())
        .or_else(|| {
            scan.iter()
                .map(|&p| usize::from(p))
                .find(|&i| levels[i] != 0)
        })
        .unwrap_or(0)
}

fn coefficient_matrix(
    block: &ReconstructionBlock,
    transform: Option<&Transform>,
    selection: ReconstructionSelection,
) -> Option<BlockMatrix> {
    use MatrixStage::*;
    let mut choices = Vec::new();
    if let Some(t) = transform {
        choices.push(Levels);
        if t.dequantized.is_some() {
            choices.push(Dequant);
        }
    }
    if let Some(dc) = &block.dc {
        choices.push(DcLevels);
        if !dc.hadamard.is_empty() {
            choices.extend([Hadamard, DcOutput]);
        }
    }
    let default = *choices.first()?;
    let stage = selection
        .coefficients
        .filter(|s| choices.contains(s))
        .unwrap_or(default);
    // Hadamard mixes every input. Only its outputs are indexed by 4×4 block.
    if stage == DcLevels {
        let dc = block.dc.as_ref()?;
        let side = dc.columns;
        let i = selected_level(selection.dc_level, &dc.scan_to_raster, &dc.levels);
        let scan = dc
            .scan_to_raster
            .iter()
            .position(|&p| usize::from(p) == i)?;
        return Some(BlockMatrix {
            stage,
            choices,
            columns: side,
            values: dc.levels.clone(),
            selected: i,
            marker: None,
            adjacent: scan_neighbors(&dc.scan_to_raster, i),
            separate_dc: false,
            heading: t!("recon_dc_at", x = i % side, y = i / side).into_owned(),
            fields: vec![
                MatrixField::context(t!("recon_scan_index"), scan.to_string()),
                MatrixField::metric(DcLevels, dc.levels[i].to_string()),
            ],
            note: if dc.hadamard.is_empty() {
                t!("recon_bypass")
            } else {
                t!("recon_dc_help")
            }
            .into_owned(),
        });
    }
    if stage.is_dc_output() {
        let dc = block.dc.as_ref()?;
        let side = dc.columns;
        let i = selection
            .dc_output
            .filter(|&i| i < dc.levels.len())
            .unwrap_or(dc.selected);
        return Some(BlockMatrix {
            stage,
            choices,
            columns: side,
            values: if stage == Hadamard {
                dc.hadamard.clone()
            } else {
                dc.dequantized.clone()
            },
            selected: i,
            marker: Some(dc.selected),
            adjacent: raster_neighbors(i, dc.levels.len()),
            separate_dc: false,
            heading: t!("recon_dc_output_at", x = i % side, y = i / side).into_owned(),
            fields: vec![
                MatrixField::metric(Hadamard, dc.hadamard[i].to_string()),
                MatrixField::metric(DcOutput, dc.dequantized[i].to_string()),
            ],
            note: t!(
                "recon_block_dc",
                x = dc.selected % side,
                y = dc.selected / side,
                value = dc.dequantized[dc.selected]
            )
            .into_owned(),
        });
    }
    let t = transform?;
    let side = block.rect.width as usize;
    let i = selected_level(selection.coefficient, &t.scan_to_raster, &t.levels);
    let mut fields = Vec::new();
    if let Some(dc) = block.dc.as_ref().filter(|_| i == 0) {
        let n = dc.columns;
        fields.push(MatrixField::context(
            t!("recon_dc_group"),
            format!("({}, {})", dc.selected % n, dc.selected / n),
        ));
        let metric = match dc.hadamard.get(dc.selected) {
            Some(v) => MatrixField::metric(Hadamard, v.to_string()),
            None => MatrixField::metric(DcLevels, dc.levels[dc.selected].to_string()),
        };
        fields.push(metric);
    } else {
        let scan = t.scan_to_raster.iter().position(|&p| usize::from(p) == i)?;
        if t.scan == Scan::Interleaved {
            fields.push(MatrixField::context(
                t!("recon_list_index"),
                format!("{} / {}", scan / 16, scan % 16),
            ));
        } else {
            fields.push(MatrixField::context(
                t!("recon_scan_index"),
                scan.to_string(),
            ));
        }
        fields.push(MatrixField::metric(Levels, t.levels[i].to_string()));
    }
    if let Some(dq) = &t.dequantized {
        fields.push(MatrixField::metric(Dequant, dq[i].to_string()));
    }
    let scan = match t.scan {
        Scan::Named(name) => name.into(),
        Scan::Zigzag => t!("recon_zigzag"),
        Scan::Interleaved => t!("recon_four_lists"),
        Scan::Diagonal => t!("recon_diagonal"),
        Scan::Horizontal => t!("recon_horizontal"),
        Scan::Vertical => t!("recon_vertical"),
    };
    let nz = t.levels.iter().filter(|&&v| v != 0).count();
    let domain = if block.dc.is_some() { " AC" } else { "" };
    let note = t!(
        "recon_nonzero",
        component = scan,
        kind = domain,
        nonzero = nz,
        total = t.scan_to_raster.len()
    )
    .into_owned();
    Some(BlockMatrix {
        stage,
        choices,
        columns: side,
        selected: i,
        marker: None,
        adjacent: scan_neighbors(&t.scan_to_raster, i),
        separate_dc: stage == Levels && block.dc.is_some(),
        values: if stage == Dequant {
            t.dequantized.clone()?
        } else {
            t.levels.clone()
        },
        heading: t!("recon_coefficient", x = i % side, y = i / side).into_owned(),
        fields,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::model::BlockRect;
    use analyzer_playback::reconstruction::DcGroup;

    fn chroma() -> Reconstruction {
        let mut levels = vec![0; 16];
        levels[1] = -4;
        let mut dq = vec![0; 16];
        dq[0] = -768;
        dq[1] = -640;
        let block = ReconstructionBlock {
            rect: BlockRect {
                x: 4,
                y: 0,
                width: 4,
                height: 4,
            },
            source: ResidualSource::Coded(Box::new(Transform {
                kind: TransformKind::Integer("AVC"),
                qp: Some(22),
                scan: Scan::Zigzag,
                scan_to_raster: vec![1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15],
                levels,
                dequantized: Some(dq),
                before_modification: None,
            })),
            dc: Some(DcGroup {
                columns: 2,
                scan_to_raster: vec![0, 1, 2, 3],
                levels: vec![-28, -16, 0, 0],
                hadamard: vec![-44, -12, -44, -12],
                dequantized: vec![-2816, -768, -2816, -768],
                selected: 1,
            }),
            predictor: vec![128; 16],
            residual: [-22, -17, -7, -2].repeat(4),
            pre_filter: [106, 111, 121, 126].repeat(4),
        };
        Reconstruction {
            layout: analyzer_playback::PlaneLayout::Yuv420,
            bit_depth: 8,
            planes: [Err("Missing Y"), Ok(block), Err("Missing Cr")],
        }
    }

    #[test]
    fn locked_patch_uses_native_chroma_and_only_matching_filter_observations() {
        let mut data = chroma();
        let filter = FilterRegion {
            rect: BlockRect {
                x: 5,
                y: 2,
                width: 2,
                height: 1,
            },
            pre_filter: vec![111, 121],
            deblocked: vec![113, 120],
            after_sao: Some(vec![114, 120]),
        };
        let project = |data: &Reconstruction, filter: Option<&FilterRegion>| {
            sample_patch(data, (12, 5), Component::Cb, filter).unwrap()
        };
        let patch = project(&data, Some(&filter));
        assert_eq!((patch.columns, patch.locked), (2, 1));
        assert_eq!(patch.prediction.unwrap(), (vec![128, 128], vec![-17, -7]));
        assert_eq!(patch.pre_filter, [111, 121]);
        assert_eq!(patch.output.unwrap(), [114, 120]);
        let block = data.planes[1].as_mut().unwrap();
        block.source = ResidualSource::Pcm;
        block.predictor.clear();
        block.residual.clear();
        block.pre_filter[10] = 110;
        let pcm = project(&data, Some(&filter));
        assert!(pcm.prediction.is_none() && pcm.output.is_none());
        assert_eq!(pcm.pre_filter[pcm.locked], 110);
        assert_eq!(project(&data, None).locked, 10);
        assert!(sample_patch(&data, (0, 0), Component::Cb, None).is_none());
    }

    #[test]
    fn component_markers_follow_the_captured_plane_layout() {
        use analyzer_playback::PlaneLayout::*;
        let mut data = chroma();
        let selection = ReconstructionSelection::default().component(Component::Cb);
        for (layout, point) in [
            (Yuv411, (31, 2)),
            (Yuv420, (15, 5)),
            (Yuv422, (15, 2)),
            (Yuv440, (7, 5)),
            (Yuv444, (7, 2)),
        ] {
            data.layout = layout;
            let view = project_reconstruction(&data, point, selection).unwrap();
            assert_eq!(view.samples.marker, Some(11));
        }
        data.layout = Monochrome;
        assert!(project_reconstruction(&data, (15, 5), selection).is_err());
    }

    #[test]
    fn chroma_with_only_luma_residual_has_no_coefficient_matrix() {
        let mut data = chroma();
        data.layout = analyzer_playback::PlaneLayout::Yuv444;
        let block = data.planes[1].as_mut().unwrap();
        block.source = ResidualSource::CrossComponent {
            scale: -4,
            transform: None,
        };
        block.dc = None;
        let report = project_reconstruction(
            &data,
            (4, 0),
            ReconstructionSelection::default()
                .component(Component::Cb)
                .stage(MatrixStage::Residual),
        )
        .unwrap();
        assert!(report.summary.contains("-4/8"));
        assert_eq!(report.samples.values[0], -22);
        assert_eq!(
            report.coefficients.err(),
            Some(t!("recon_cross_component_only"))
        );
    }

    #[test]
    fn palette_selection_shows_only_the_entry_or_escape_that_produced_the_sample() {
        use analyzer_playback::reconstruction::PaletteSample::*;
        let mut data = chroma();
        let block = data.planes[1].as_mut().unwrap();
        let mut samples = vec![
            Entry {
                index: 2,
                predictor: Some(5)
            };
            16
        ];
        samples[3] = Escape {
            value: 12,
            qp: Some(8),
        };
        block.source = ResidualSource::Palette(samples);
        block.predictor.clear();
        block.residual.clear();
        block.dc = None;
        let selection = ReconstructionSelection::default().component(Component::Cb);
        let first = project_reconstruction(&data, (8, 0), selection).unwrap();
        assert_eq!(first.samples.choices, [MatrixStage::PreFilter]);
        assert_eq!(first.coefficients.err(), Some(t!("recon_palette_help")));
        assert_eq!(
            first.samples.fields[0],
            MatrixField::context(t!("palette_index"), "2".into())
        );
        assert_eq!(
            first.samples.fields[1],
            MatrixField::context(t!("palette_predictor"), "5".into())
        );
        let escape =
            project_reconstruction(&data, (8, 0), selection.cell(MatrixStage::PreFilter, 3))
                .unwrap();
        assert_eq!(
            escape.samples.fields[0],
            MatrixField::context(t!("palette_escape_value"), "12".into())
        );
        assert_eq!(
            escape.samples.fields[1],
            MatrixField::context("QP′".into(), "8".into())
        );
    }

    #[test]
    fn adaptive_colour_shows_pre_lift_samples_without_local_coefficients() {
        let mut data = chroma();
        data.layout = analyzer_playback::PlaneLayout::Yuv444;
        let block = data.planes[1].as_mut().unwrap();
        block.source = ResidualSource::AdaptiveColour {
            scale: Some(-4),
            transform: None,
            before: vec![-7; 16],
            bypass: false,
        };
        block.dc = None;
        let selection = ReconstructionSelection::default().component(Component::Cb);
        let report =
            project_reconstruction(&data, (4, 0), selection.stage(MatrixStage::BeforeColour))
                .unwrap();
        assert!(report.summary.contains("ACT") && report.summary.contains("-4/8"));
        assert_eq!(report.samples.values, [-7; 16]);
        assert!(report.samples.choices.contains(&MatrixStage::Residual));
        assert_eq!(report.coefficients.err(), Some(t!("recon_act_only")));
        let after =
            project_reconstruction(&data, (4, 0), selection.stage(MatrixStage::Residual)).unwrap();
        assert_eq!(after.samples.values[0], -22);
    }

    #[test]
    fn bottom_half_of_a_422_coding_unit_remains_selectable() {
        let mut data = chroma();
        data.layout = analyzer_playback::PlaneLayout::Yuv422;
        let block = data.planes[1].as_mut().unwrap();
        block.rect.height = 8;
        block.source = ResidualSource::Skip;
        block.dc = None;
        block.pre_filter = (0..32).collect();
        block.predictor = block.pre_filter.clone();
        block.residual = vec![0; 32];
        let selection = ReconstructionSelection::default()
            .component(Component::Cb)
            .cell(MatrixStage::PreFilter, 31);
        let report = project_reconstruction(&data, (8, 0), selection).unwrap();
        let samples = report.samples;
        assert_eq!(samples.columns, 4);
        assert_eq!(samples.selected, 31);
        assert_eq!(samples.adjacent, [30, 0]);
        assert_eq!(samples.values[31], 31);
    }

    #[test]
    fn rectangular_dc_and_bypass_show_only_measured_stages() {
        use MatrixStage::*;
        let mut data = chroma();
        data.layout = analyzer_playback::PlaneLayout::Yuv422;
        let block = data.planes[1].as_mut().unwrap();
        block.rect.y = 12;
        let dc = block.dc.as_mut().unwrap();
        dc.scan_to_raster = vec![0, 2, 1, 4, 6, 3, 5, 7];
        dc.levels = vec![0, 0, 0, 0, 0, 0, 0, -12];
        dc.hadamard = vec![12, -12, -12, 12, -12, 12, 12, -12];
        dc.dequantized = dc.hadamard.iter().map(|v| v * 64).collect();
        dc.selected = 7;
        let at = |data: &Reconstruction, s| {
            project_reconstruction(data, (9, 13), s)
                .unwrap()
                .coefficients
                .unwrap()
        };
        let selection = ReconstructionSelection::default().component(Component::Cb);
        let matrix = at(&data, selection.stage(DcOutput));
        assert_eq!(
            (matrix.columns, matrix.marker, matrix.selected),
            (2, Some(7), 7)
        );
        assert_eq!(matrix.values[7], -768);
        assert_eq!(at(&data, selection.cell(DcLevels, 7)).adjacent, [5, 0]);

        let block = data.planes[1].as_mut().unwrap();
        let dc = block.dc.as_mut().unwrap();
        dc.hadamard.clear();
        dc.dequantized.clear();
        let ResidualSource::Coded(transform) = &mut block.source else {
            panic!()
        };
        transform.kind = TransformKind::TransquantBypass;
        transform.qp = None;
        transform.dequantized = None;
        let matrix = at(&data, selection.cell(Levels, 0).stage(Hadamard));
        assert_eq!(matrix.stage, Levels);
        assert_eq!(matrix.choices, [Levels, DcLevels]);
        assert_eq!(
            matrix.fields[1],
            MatrixField::metric(DcLevels, "-12".to_owned())
        );
        let input = at(&data, selection.stage(DcLevels));
        assert_eq!((input.columns, input.selected), (2, 7));
        assert_eq!(input.values[7], -12);
    }

    #[test]
    fn chroma_subsampling_and_independent_sample_and_scan_positions() {
        let data = chroma();
        let at = |s| project_reconstruction(&data, (15, 5), s).unwrap();
        let initial = ReconstructionSelection::default().component(Component::Cb);
        let report = at(initial);
        assert_eq!(report.samples.heading, "Sample (7, 2)");
        assert_eq!(report.samples.marker, Some(11));
        assert_eq!(report.samples.selected, 11);
        let coeff = report.coefficients.unwrap();
        assert_eq!(coeff.selected, 1);
        assert_eq!(coeff.adjacent, [15, 4]);
        assert!(coeff.separate_dc);
        let moved = initial
            .cell(MatrixStage::PreFilter, 2)
            .cell(MatrixStage::Levels, 4)
            .stage(MatrixStage::Dequant);
        let report = at(moved);
        assert_eq!(report.samples.selected, 2);
        assert_eq!(report.samples.values[2], 121);
        assert_eq!(report.samples.marker, Some(11));
        let coeff = report.coefficients.unwrap();
        assert_eq!(coeff.selected, 4);
        assert_eq!(
            coeff.fields[0],
            MatrixField::context("Scan index".into(), "1".to_owned())
        );
        assert_eq!(coeff.fields.last().unwrap().stage, Some(coeff.stage));
        assert_eq!(coeff.values[0], -768);
        let input = at(moved.stage(MatrixStage::DcLevels)).coefficients.unwrap();
        assert_eq!((input.marker, input.selected), (None, 0));
        assert_eq!(input.fields.len(), 2);
        assert_eq!(
            input.fields[1],
            MatrixField::metric(MatrixStage::DcLevels, "-28".to_owned())
        );
        let selected_input = moved.cell(MatrixStage::DcLevels, 3);
        let dc = at(selected_input.stage(MatrixStage::DcOutput))
            .coefficients
            .unwrap();
        assert_eq!((dc.columns, dc.marker, dc.selected), (2, Some(1), 1));
        assert_eq!(dc.values[dc.selected], coeff.values[0]);
        assert_eq!(dc.fields.len(), 2);
        assert_eq!(
            dc.fields[0],
            MatrixField::metric(MatrixStage::Hadamard, "-12".to_owned())
        );
        assert_eq!(dc.fields[1].stage, Some(dc.stage));
        let selected_output = selected_input.cell(MatrixStage::Hadamard, 2);
        for (stage, index) in [
            (MatrixStage::DcOutput, 2),
            (MatrixStage::DcLevels, 3),
            (MatrixStage::Levels, 4),
        ] {
            let matrix = at(selected_output.stage(stage)).coefficients.unwrap();
            assert_eq!(matrix.selected, index);
        }
        assert!(matches!(
            project_reconstruction(&data, (15, 5), moved.component(Component::Cr)),
            Err(reason) if reason == "Missing Cr"
        ));
        assert!(project_reconstruction(&data, (7, 5), initial).is_err());
    }

    #[test]
    fn luma_dc_inputs_follow_the_scan_but_outputs_follow_the_blocks() {
        let mut data = chroma();
        let block = data.planes[1].as_ref().unwrap();
        let mut luma = block.clone();
        let dc = luma.dc.as_mut().unwrap();
        dc.scan_to_raster = vec![0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
        dc.levels = vec![0; 16];
        dc.levels[1] = 12;
        dc.hadamard = [12, -12, -12, 12].repeat(4);
        dc.dequantized = [768, -768, -768, 768].repeat(4);
        data.planes[0] = Ok(luma);
        let at = |stage| {
            project_reconstruction(
                &data,
                (4, 0),
                ReconstructionSelection::default().stage(stage),
            )
            .unwrap()
            .coefficients
            .unwrap()
        };
        let input = at(MatrixStage::DcLevels);
        assert_eq!((input.selected, input.adjacent), (1, [0, 4]));
        for stage in [MatrixStage::Hadamard, MatrixStage::DcOutput] {
            let output = at(stage);
            assert_eq!((output.selected, output.adjacent), (1, [0, 2]));
        }
    }

    #[test]
    fn clipped_samples_expose_the_signed_sum_and_pcm_has_no_derived_fields() {
        let mut data = chroma();
        let selection = ReconstructionSelection::default().component(Component::Cb);
        let block = data.planes[1].as_mut().unwrap();
        block.residual[0] = -130;
        block.pre_filter[0] = 0;
        let report = project_reconstruction(&data, (8, 0), selection).unwrap();
        assert_eq!(report.samples.note, "Sum -2, clipped to 0");
        assert_eq!(report.samples.values[0], -130);
        let block = data.planes[1].as_mut().unwrap();
        block.source = ResidualSource::Pcm;
        block.dc = None;
        block.predictor.clear();
        block.residual.clear();
        let report =
            project_reconstruction(&data, (8, 0), selection.stage(MatrixStage::Residual)).unwrap();
        assert_eq!(report.samples.choices, [MatrixStage::PreFilter]);
        assert_eq!(report.samples.fields.len(), 1);
        assert!(report.coefficients.is_err());
    }
}
