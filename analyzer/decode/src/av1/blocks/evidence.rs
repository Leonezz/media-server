use analyzer_playback::{
    dependencies::{Point, ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::{
        Component, ReconstructionBlock, ResidualSource, Scan, Transform, TransformKind,
    },
    regions::{EvidenceError, Resampling, SampleEvidence, SampleStage},
};
use codec_av1::decode::inspect::{
    self, Cell, FrameBuf, Leaf, RESTORE_NONE, RESTORE_SGRPROJ, RESTORE_WIENER, Samples, Upscale,
};

use super::{Map, mode, transform};

const TX_NAMES: [&str; 16] = [
    "DCT_DCT",
    "ADST_DCT",
    "DCT_ADST",
    "ADST_ADST",
    "FLIPADST_DCT",
    "DCT_FLIPADST",
    "FLIPADST_FLIPADST",
    "ADST_FLIPADST",
    "FLIPADST_ADST",
    "IDTX",
    "V_DCT",
    "H_DCT",
    "V_ADST",
    "H_ADST",
    "V_FLIPADST",
    "H_FLIPADST",
];

fn source(leaf: &Leaf, tx: &inspect::Transform, cells: &[Cell]) -> ResidualSource {
    if leaf.skip {
        return ResidualSource::Skip;
    }
    let Some(kind) = tx.kind else {
        return ResidualSource::Uncoded;
    };
    let name = if leaf.lossless {
        "WHT_WHT"
    } else {
        TX_NAMES[kind as usize]
    };
    // A 64-wide inverse transform has coefficients in its first 32
    // columns only. The decoder's scan indexes that compact band.
    let stride = inspect::tx_width(tx.size) as u16;
    let cols = stride.min(32);
    let scan = inspect::scan(tx.size, kind)
        .iter()
        .map(|&i| i / cols * stride + i % cols)
        .collect();
    ResidualSource::Coded(Box::new(Transform {
        kind: TransformKind::Named(name),
        qp: Some(leaf.qindex.into()),
        scan: match inspect::tx_class(kind) {
            1 => Scan::Vertical,
            2 => Scan::Horizontal,
            _ => Scan::Diagonal,
        },
        scan_to_raster: scan,
        levels: cells.iter().map(|c| c.level).collect(),
        dequantized: Some(cells.iter().map(|c| c.dequantized).collect()),
        before_modification: None,
    }))
}

fn index(r: BlockRect, (x, y): Point) -> usize {
    ((y - r.y) * r.width + x - r.x) as usize
}
fn positions(r: BlockRect) -> impl Iterator<Item = (usize, usize)> {
    (r.y..r.y + r.height)
        .flat_map(move |y| (r.x..r.x + r.width).map(move |x| (x as usize, y as usize)))
}
fn patch(f: &FrameBuf, plane: usize, r: BlockRect) -> Vec<u16> {
    let p = &f.planes[plane];
    positions(r).map(|(x, y)| p.at(x, y)).collect()
}

fn upscale(
    samples: &Samples,
    plane: usize,
    point: Point,
    rect: BlockRect,
    scale: Upscale,
    stage: usize,
) -> Result<Resampling, EvidenceError> {
    let before = samples
        .enhanced
        .as_ref()
        .or(samples.deblocked.as_ref())
        .unwrap_or(&samples.before);
    let p = &before.planes[plane];
    let (base, _, taps) = scale.kernel(point.0);
    let mut reads = Vec::with_capacity(8);
    let mut sum = 0i32;
    for (j, &t) in taps.iter().enumerate() {
        let want = base + j as i64 - 3;
        let x = want.clamp(0, scale.last);
        let value = p.at(x as usize, point.1 as usize);
        reads.push(SampleRead {
            at: (x as u32, point.1),
            value,
            extended_from: (x != want).then_some((want as i32, point.1 as i32)),
            role: ReadRole::Fir([t as i16, 1]),
        });
        sum += i32::from(value) * t;
    }
    let after = samples.upscaled.as_ref().ok_or(EvidenceError::Unverified)?;
    if ((sum + 64) >> 7).clamp(0, (1 << before.bit_depth) - 1) as u16
        != after.planes[plane].at(point.0 as usize, point.1 as usize)
    {
        return Err(EvidenceError::Unverified);
    }
    let x = scale.edge(rect.x);
    let visible = BlockRect {
        x,
        width: scale.edge(rect.x + rect.width) - x,
        ..rect
    };
    let columns = (rect.x..rect.x + rect.width)
        .map(|x| scale.edge(x)..scale.edge(x + 1))
        .collect();
    Ok(Resampling {
        first_stage: stage,
        rect: visible,
        selected: index(visible, point),
        columns,
        reads,
    })
}

impl Map {
    fn restoration(&self, plane: usize, (x, y): Point) -> Option<(&'static str, String)> {
        let i = &self.inspection;
        let unit = self.header.loop_restoration_size[plane];
        let sy = usize::from(plane > 0);
        if self.header.frame_restoration_type[plane] == RESTORE_NONE || unit == 0 {
            return None;
        }
        let row = ((y as usize + (8 >> sy)) / unit).min(i.lr_rows[plane].checked_sub(1)?);
        let col = (x as usize / unit).min(i.lr_cols[plane].checked_sub(1)?);
        let filter = i.restoration[plane].get(row * i.lr_cols[plane] + col)?;
        let name = match filter.kind {
            RESTORE_WIENER => format!("WIENER · {:?}", filter.wiener),
            RESTORE_SGRPROJ => format!("SGRPROJ · {} · {:?}", filter.sgr_set, filter.sgr_xqd),
            _ => "NONE".to_owned(),
        };
        Some(("Restoration unit", format!("({col}, {row}) · {name}")))
    }

    pub(super) fn trace(
        &self,
        point: Point,
        component: Component,
    ) -> Result<SampleEvidence, EvidenceError> {
        let h = &self.header;
        if point.0 >= h.upscaled_width || point.1 >= h.frame_height {
            return Err(EvidenceError::OutsidePicture);
        }
        let s = self
            .inspection
            .samples
            .as_ref()
            .ok_or(EvidenceError::Budget)?;
        let plane = component as usize;
        let output = component.point(point);
        let scale = self.scale(plane);
        let (x, y) = (scale.map_or(output.0, |k| k.coded(output.0)), output.1);
        let (_, b, tx) = self
            .inspection
            .at(plane, x as usize, y as usize)
            .ok_or(EvidenceError::Unverified)?;
        let rect = transform(tx);
        let selected = index(rect, (x, y));
        let p = &s.before.planes[plane];
        let cells: Vec<_> = positions(rect)
            .map(|(x, y)| s.cells[plane][y * p.stride + x])
            .collect();
        let pre_filter = patch(&s.before, plane, rect);
        let max = (1i32 << s.before.bit_depth) - 1;
        if !cells
            .iter()
            .zip(&pre_filter)
            .all(|(c, &v)| (i32::from(c.prediction) + c.residual).clamp(0, max) == i32::from(v))
        {
            return Err(EvidenceError::Unverified);
        }
        let mut fields = vec![("Plane mode", mode(b, plane).to_owned())];
        fields.push((
            "TX · origin",
            format!(
                "{} × {} @ ({}, {})",
                rect.width, rect.height, rect.x, rect.y
            ),
        ));
        if h.using_qmatrix && tx.kind.is_some_and(|k| k < inspect::IDTX) {
            fields.push((
                "QM level",
                h.seg_qm_level[plane][b.segment as usize].to_string(),
            ));
        }
        let mut stages = Vec::new();
        if let Some(deblocked) = &s.deblocked
            && (plane == 0 || h.loop_filter_level[1 + plane] != 0)
        {
            stages.push(SampleStage {
                name: "Deblock",
                values: patch(deblocked, plane, rect),
            });
        }
        if let Some(enhanced) = &s.enhanced {
            stages.push(SampleStage {
                name: "CDEF",
                values: patch(enhanced, plane, rect),
            });
            let sub = usize::from(plane > 0);
            let idx =
                (y as usize >> (6 - sub)) * self.inspection.cdef_stride + (x as usize >> (6 - sub));
            if let Some(&strength) = self.inspection.cdef_idx.get(idx).filter(|&&v| v >= 0) {
                fields.push(("cdef_idx", strength.to_string()));
            }
        }
        let (resampling, out_rect, out_idx) = if let Some(scale) = scale {
            let sampling = upscale(s, plane, output, rect, scale, stages.len())?;
            let r = sampling.rect;
            let i = sampling.selected;
            let (_, phase, _) = scale.kernel(output.0);
            fields.push(("Superres · phase", format!("{phase}/64")));
            stages.push(SampleStage {
                name: "Superres",
                values: patch(
                    s.upscaled.as_ref().ok_or(EvidenceError::Unverified)?,
                    plane,
                    r,
                ),
            });
            (Some(sampling), r, i)
        } else {
            (None, rect, selected)
        };
        if let Some(unit) = self.restoration(plane, output) {
            fields.push(unit);
            stages.push(SampleStage {
                name: "Loop restoration",
                values: patch(&self.reference, plane, out_rect),
            });
        }
        if stages
            .last()
            .map_or(pre_filter[selected], |s| s.values[out_idx])
            != self.reference.planes[plane].at(output.0 as usize, output.1 as usize)
        {
            return Err(EvidenceError::Unverified);
        }
        if let Some(display) = &self.grain {
            let (data, stride) = match component {
                Component::Y => (&display.y, display.y_stride),
                Component::Cb => (&display.u, display.uv_stride),
                Component::Cr => (&display.v, display.uv_stride),
            };
            let width = display.width.div_ceil(if plane == 0 { 1 } else { 2 });
            let height = data.len() / stride;
            let values = positions(out_rect)
                .map(|(x, y)| data.get(y.min(height - 1) * stride + x.min(width - 1)))
                .collect();
            stages.push(SampleStage {
                name: "Film grain · display only",
                values,
            });
        }
        let probe = super::predict::Probe {
            map: self,
            s,
            plane,
            point: (x, y),
            leaf: b,
            tx,
            cell: &cells[selected],
        };
        let (inputs, input_error) = match probe.inputs() {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        Ok(SampleEvidence {
            selected,
            resampling,
            fields,
            inputs,
            input_error,
            stages,
            block: ReconstructionBlock {
                rect,
                source: source(b, tx, &cells),
                dc: None,
                predictor: cells.iter().map(|c| c.prediction).collect(),
                residual: cells.iter().map(|c| c.residual).collect(),
                pre_filter,
            },
        })
    }
}
