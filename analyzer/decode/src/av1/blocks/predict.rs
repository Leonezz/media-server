//! Resolve contributors from the predictor calls captured before residual
//! decoding. Validate the two filter passes and the blend independently.
use super::{Map, motion, transform};
use analyzer_playback::{
    dependencies::{Point, ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::Component,
    regions::{EvidenceError, PredictorInputs},
};
use codec_av1::decode::{
    Cell, Prediction, Samples,
    intra::round2,
    tiles::{self, Leaf, Transform},
};

pub(super) struct Probe<'a> {
    pub map: &'a Map,
    pub s: &'a Samples,
    pub plane: usize,
    pub point: Point,
    pub block: usize,
    pub leaf: &'a Leaf,
    pub tx: &'a Transform,
    pub cell: &'a Cell,
}

impl Probe<'_> {
    pub fn max(&self) -> i32 {
        (1 << self.s.before.bit_depth) - 1
    }

    pub(super) fn inputs(&self) -> Result<Vec<PredictorInputs>, EvidenceError> {
        let b = self.leaf;
        if !b.inter {
            return self.intra(self.cell.prediction);
        }
        let (x, y) = (self.point.0 as usize, self.point.1 as usize);
        let parts = self
            .s
            .reconstruction
            .predictions(self.block)
            .ok_or(EvidenceError::Unverified)?;
        let mut contributors = parts.iter().filter(|p| p.contains(self.plane, x, y));
        let first = contributors
            .next()
            .filter(|p| p.overlap.is_none())
            .ok_or(EvidenceError::MissingReference)?;
        let mut inputs = Vec::new();
        let mut predict = |p: &Prediction, n: usize| -> Result<i32, EvidenceError> {
            let (v, input) = self.filter(p, transform(self.tx))?;
            if self.cell.inter[n] != v {
                return Err(EvidenceError::Unverified);
            }
            inputs.push(input);
            Ok(v)
        };
        let a = predict(first, 0)?;
        let post = first.shifts[2];
        let m = i32::from(self.cell.weight);
        let mut value = if b.compound.is_some() {
            let second = contributors
                .next()
                .filter(|p| p.overlap.is_none())
                .ok_or(EvidenceError::MissingReference)?;
            let other = predict(second, 1)?;
            let (den, wt) = match b.compound {
                Some(tiles::COMPOUND_AVERAGE) => (1, 1),
                Some(tiles::COMPOUND_DISTANCE) => (4, m),
                Some(tiles::COMPOUND_DIFFWTD | tiles::COMPOUND_WEDGE) => (6, m),
                _ => return Err(EvidenceError::Unverified),
            };
            // Blend in the decoder's fixed-point domain. Reporting two
            // rounded integer predictions here would lose precision.
            let max = 1 << den;
            inputs[0].prediction = None;
            inputs[1].prediction = None;
            inputs[0].note = Some(format!("{} × {wt}/{max} · Q{post}", a));
            inputs[1].note = Some(format!("{} × {}/{max} · Q{post}", other, max - wt));
            round2(a * wt + other * (max - wt), den + post).clamp(0, self.max())
        } else if b.interintra.is_some() {
            let prior = self.cell.inter[1];
            inputs[0].note = Some(format!("Inter × {}/64", 64 - m));
            let mut intra = self.intra(prior as u16)?;
            intra[0].prediction = Some(prior as u16);
            intra[0].note = Some(format!("Intra × {m}/64"));
            inputs.extend(intra);
            round2(
                (64 - m) * round2(a, post).clamp(0, self.max()) + m * prior,
                6,
            )
        } else {
            round2(a, post).clamp(0, self.max())
        };
        for p in contributors {
            let weight = p.overlap_weight(x, y).ok_or(EvidenceError::Unverified)?;
            let (v, mut input) = self.filter(p, transform(self.tx))?;
            input.note = Some(format!(
                "OBMC · {value} × {weight}/64 + {} × {}/64",
                v.clamp(0, self.max()),
                64 - weight
            ));
            value = round2(weight * value + (64 - weight) * v.clamp(0, self.max()), 6);
            inputs.push(input);
        }
        if value != i32::from(self.cell.prediction) {
            return Err(EvidenceError::Unverified);
        }
        Ok(inputs)
    }

    fn filter(
        &self,
        p: &Prediction,
        rect: BlockRect,
    ) -> Result<(i32, PredictorInputs), EvidenceError> {
        let (picture, f) = match p.slot {
            Some(id) => {
                let i = usize::from(id);
                (
                    self.map.before[i].ok_or(EvidenceError::MissingReference)?,
                    self.s.references[i]
                        .as_deref()
                        .ok_or(EvidenceError::MissingReference)?,
                )
            }
            None => (self.map.picture, &self.s.before),
        };
        let src = &f.planes[self.plane];
        let [mx, my] = p.last;
        // IntraBC can refer to reconstructed samples in the padded mi grid.
        let (width, height) = if p.slot.is_none() {
            (src.stride, src.samples().len() / src.stride)
        } else {
            (src.width, src.height)
        };
        if mx < 0 || my < 0 || mx as usize >= width || my as usize >= height {
            return Err(EvidenceError::Unverified);
        }
        let clamp = |x: i64, y: i64| (x.clamp(0, mx) as usize, y.clamp(0, my) as usize);
        let (x, y) = (self.point.0 as usize, self.point.1 as usize);
        let k = p.kernel(x, y);
        let [cx, cy] = k.center;
        let [r0, r1, post] = p.shifts;
        let mut result = 0;
        let mut reads = Vec::new();
        for (j, &vy) in k.vertical.iter().enumerate() {
            if vy == 0 {
                continue;
            }
            let mut row = 0i32;
            for (i, &hx) in k.horizontal[j].iter().enumerate() {
                if hx == 0 {
                    continue;
                }
                let (rx, ry) = (cx + i as i64 - 3, cy + j as i64 - 3);
                let (ax, ay) = clamp(rx, ry);
                let value = src.at(ax, ay);
                row += i32::from(value) * hx;
                reads.push(SampleRead {
                    at: (ax as u32, ay as u32),
                    value,
                    role: ReadRole::Fir([hx as i16, vy as i16]),
                    extended_from: ((rx, ry) != (ax as i64, ay as i64))
                        .then_some((rx as i32, ry as i32)),
                });
            }
            result += round2(row, r0) * vy;
        }
        let raw = round2(result, r1);
        // The comparison patch follows this source's coordinates. A
        // sub-8×8 contributor need not cover the entire UV transform.
        let mut patch = Vec::with_capacity((rect.width * rect.height) as usize);
        for row in rect.y..rect.y + rect.height {
            for col in rect.x..rect.x + rect.width {
                let (x, y) = (col as usize, row as usize);
                let [rx, ry] = if p.contains(self.plane, x, y) {
                    p.center(x, y)
                } else {
                    [
                        cx + i64::from(col) - i64::from(self.point.0),
                        cy + i64::from(row) - i64::from(self.point.1),
                    ]
                };
                let (u, v) = clamp(rx, ry);
                patch.push(src.at(u, v));
            }
        }
        Ok((
            raw,
            PredictorInputs {
                component: Component::ALL[self.plane],
                note: p.warp.map(|_| "Warped motion".to_owned()),
                prediction: Some(round2(raw, post).clamp(0, self.max()) as u16),
                picture: Some(picture),
                motion: Some(motion(p.mv, self.plane)),
                reads,
                defaults: Vec::new(),
                source_patch: Some(patch),
            },
        ))
    }
}
