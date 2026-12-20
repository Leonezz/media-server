//! Read one 4×4 transform from the observed token stream. Replaying it
//! against the captured prediction inputs must reproduce all sixteen
//! pre-filter samples, including coded padding at the picture edge.
use analyzer_playback::{
    dependencies::Point,
    model::BlockRect,
    reconstruction::{
        Component, DcGroup, ReconstructionBlock, ResidualSource, Scan, Transform, TransformKind,
    },
    regions::{EvidenceError, SampleEvidence, SampleStage},
};
use vp8_decoder::{
    idct,
    tables::{B_PRED, SPLITMV, ZIGZAG},
};

use super::{
    super::{
        driver::{FrameBuf, Plane},
        inverse::residual,
    },
    Observation,
};

pub(super) fn plane(frame: &FrameBuf, c: Component) -> &Plane {
    match c {
        Component::Y => &frame.y,
        Component::Cb => &frame.u,
        Component::Cr => &frame.v,
    }
}

fn window(plane: &Plane, rect: BlockRect) -> Vec<u16> {
    let start = rect.y as usize * plane.w + rect.x as usize;
    (0..16)
        .map(|i| u16::from(plane.data[start + i / 4 * plane.w + i % 4]))
        .collect()
}

fn dequant(raw: &[i16], factors: [i32; 2]) -> [i16; 16] {
    std::array::from_fn(|i| (i32::from(raw[i]) * factors[usize::from(i != 0)]) as i16)
}

fn signed(values: &[i16]) -> Vec<i32> {
    values.iter().copied().map(i32::from).collect()
}

impl Observation {
    pub(super) fn trace(
        &self,
        point: Point,
        component: Component,
    ) -> Result<SampleEvidence, EvidenceError> {
        let (block, index) = self.at(point).ok_or(EvidenceError::OutsidePicture)?;
        let samples = self.samples.as_ref().ok_or(EvidenceError::Budget)?;
        let raw = samples.raw.get(index).ok_or(EvidenceError::Unverified)?;
        let mb = &block.mb;
        let dq = self.quantizer(mb);
        let (x, y) = component.point(point);
        let rect = BlockRect {
            x: x / 4 * 4,
            y: y / 4 * 4,
            width: 4,
            height: 4,
        };
        let selected = (y % 4 * 4 + x % 4) as usize;
        let (base, side, factors) = match component {
            Component::Y => (0, 4, dq.y1),
            Component::Cb => (16, 2, dq.uv),
            Component::Cr => (20, 2, dq.uv),
        };
        let b = (base + (y / 4 % side) * side + x / 4 % side) as usize;
        let levels = &raw[16 * b..16 * b + 16];
        let mut coeffs = dequant(levels, factors);
        let separate_dc = component == Component::Y && !matches!(mb.y_mode, B_PRED | SPLITMV);
        let dc = (separate_dc && block.skip != Some(true)).then(|| {
            let y2 = dequant(&raw[384..], dq.y2);
            let mut routed = [0; 256];
            idct::inverse_wht(&y2, &mut routed);
            coeffs[0] = routed[16 * b];
            DcGroup {
                scan_to_raster: ZIGZAG.map(|x| x as u16).to_vec(),
                levels: signed(&raw[384..]),
                hadamard: routed.iter().step_by(16).copied().map(i32::from).collect(),
                dequantized: signed(&y2),
                selected: b,
            }
        });
        let source = if block.skip == Some(true) {
            ResidualSource::Skip
        } else if levels.iter().all(|&v| v == 0) && coeffs[0] == 0 {
            ResidualSource::Uncoded
        } else {
            ResidualSource::Coded(Box::new(Transform {
                kind: TransformKind::Dct,
                qp: Some(i32::from(dq.q)),
                scan: Scan::Zigzag,
                scan_to_raster: ZIGZAG[usize::from(separate_dc)..]
                    .iter()
                    .map(|&i| i as u16)
                    .collect(),
                levels: signed(levels),
                dequantized: Some(signed(&coeffs)),
                before_modification: None,
            }))
        };

        let (predictor, inputs) = self.predict(samples, mb, point, component, rect)?;
        let residual = residual(&coeffs).to_vec();
        let pre_filter = window(plane(&samples.before, component), rect);
        if (0..16).any(|i| {
            (i32::from(predictor[i]) + residual[i]).clamp(0, 255) != i32::from(pre_filter[i])
        }) {
            return Err(EvidenceError::Unverified);
        }
        let filtered = samples
            .filtered
            .as_deref()
            .ok_or(EvidenceError::Unverified)?;
        let output = window(plane(filtered, component), rect);
        let mut stages = Vec::new();
        // An adjacent macroblock can also filter the boundary. Use the
        // frame-level switch rather than assuming a local zero means bypass.
        if self.filter && (!self.simple || component == Component::Y) {
            stages.push(SampleStage {
                name: if self.simple {
                    "Simple loop filter"
                } else {
                    "Normal loop filter"
                },
                values: output,
            });
        } else if output != pre_filter {
            return Err(EvidenceError::Unverified);
        }
        Ok(SampleEvidence {
            fields: Vec::new(),
            resampling: None,
            input_error: None,
            selected,
            block: ReconstructionBlock {
                rect,
                source,
                dc,
                predictor,
                residual,
                pre_filter,
            },
            inputs: vec![inputs],
            stages,
        })
    }
}
