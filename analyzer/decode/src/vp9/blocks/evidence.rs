//! All matrices are read in the transform's native raster coordinates. A
//! hidden producer keeps its own prediction sources and effective quantizer.
use analyzer_playback::{
    dependencies::Point,
    reconstruction::{
        Component, ReconstructionBlock, ResidualSource, Scan, Transform, TransformKind,
    },
    regions::{EvidenceError, RegionProbe, SampleEvidence, SampleStage},
};
use codec_vp9::decode::{self, Cell};

use super::{Map, transform};

impl Map {
    pub(super) fn trace(
        &self,
        point: Point,
        component: Component,
    ) -> Result<SampleEvidence, EvidenceError> {
        let leaf = self.leaf(point).ok_or(EvidenceError::OutsidePicture)?;
        let samples = self.inspection.samples.as_ref().map_err(|e| match e {
            decode::SampleError::NotRequested => EvidenceError::NotCaptured,
            decode::SampleError::Budget => EvidenceError::Budget,
            decode::SampleError::OutsidePicture { .. } => EvidenceError::OutsidePicture,
        })?;
        let mi = &leaf.mode;
        let plane = component as usize;
        let tx = mi.plane_tx_size(plane, self.frame.color);
        let (x, y) = self
            .plane_layout()
            .point(component, point)
            .ok_or(EvidenceError::OutsidePicture)?;
        let rect = transform((x, y), tx);
        let side = rect.width as usize;
        let selected = (y - rect.y) as usize * side + (x - rect.x) as usize;
        let p = &samples.before.planes[plane];
        let offset = rect.y as usize * p.stride + rect.x as usize;
        let indices = (0..side * side).map(|i| offset + i / side * p.stride + i % side);
        let cells: Vec<Cell> = indices
            .clone()
            .map(|i| {
                samples
                    .cell(plane, i % p.stride, i / p.stride)
                    .copied()
                    .ok_or(EvidenceError::NotCaptured)
            })
            .collect::<Result<_, _>>()?;
        let pre_filter: Vec<_> = indices.clone().map(|i| p.data[i]).collect();
        let output: Vec<_> = indices.map(|i| self.frame.planes[plane].data[i]).collect();
        let max = (1i64 << self.frame.color.bit_depth.as_u8()) - 1;
        if !cells.iter().zip(&pre_filter).all(|(c, &v)| {
            (i64::from(c.prediction) + i64::from(c.residual)).clamp(0, max) == i64::from(v)
        }) {
            return Err(EvidenceError::Unverified);
        }
        let source = if mi.skip {
            ResidualSource::Skip
        } else if cells.iter().all(|c| c.level == 0) {
            ResidualSource::Uncoded
        } else {
            let lossless = self.inspection.lossless;
            let kind = decode::transform_type(
                plane,
                tx,
                lossless,
                mi.is_inter(),
                leaf.mode_at(point.0 as usize, point.1 as usize),
            );
            let segment = mi.segment_id as usize;
            let name = if lossless {
                "WHT_WHT"
            } else {
                ["DCT_DCT", "ADST_DCT", "DCT_ADST", "ADST_ADST"][kind as usize]
            };
            let dq = self.inspection.dequant[segment][usize::from(plane != 0)];
            for (i, c) in cells.iter().enumerate() {
                let product = i64::from(c.level) * i64::from(dq[usize::from(i != 0)]);
                if product / if tx == 3 { 2 } else { 1 } != i64::from(c.dequantized) {
                    return Err(EvidenceError::Unverified);
                }
            }
            ResidualSource::Coded(Box::new(Transform {
                kind: TransformKind::Named(name),
                qp: Some(i32::from(self.inspection.quantizers[segment])),
                scan: match kind {
                    1 => Scan::Horizontal,
                    2 => Scan::Vertical,
                    _ => Scan::Diagonal,
                },
                scan_to_raster: decode::scan(tx, kind).to_vec(),
                levels: cells.iter().map(|c| c.level).collect(),
                dequantized: Some(cells.iter().map(|c| c.dequantized).collect()),
                before_modification: None,
            }))
        };
        let inputs = self.inputs((x, y), component)?;
        let mut stages = Vec::new();
        if self.inspection.filter_level > 0 {
            stages.push(SampleStage {
                name: "VP9 loop filter",
                values: output,
            });
        } else if output != pre_filter {
            return Err(EvidenceError::Unverified);
        }
        Ok(SampleEvidence {
            rows: analyzer_playback::regions::SampleRows::Frame,
            fields: Vec::new(),
            resampling: None,
            input_error: None,
            selected,
            inputs,
            stages,
            block: ReconstructionBlock {
                rect,
                source,
                dc: None,
                predictor: cells.iter().map(|c| c.prediction).collect(),
                residual: cells.iter().map(|c| c.residual).collect(),
                pre_filter,
            },
        })
    }
}
