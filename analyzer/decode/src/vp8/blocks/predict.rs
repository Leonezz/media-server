//! VP8 predictor footprints in coded component coordinates. Evaluate the
//! selected kernel with its original rounding, including the intermediate
//! 8-bit clamp between passes. The caller verifies the entire transform.
use analyzer_playback::{
    dependencies::{Point, ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::Component,
    regions::{Displacement, EvidenceError, PredictorInputs},
};
use codec_vp8::decode::{
    Plane,
    modes::MbInfo,
    predict::{BILINEAR_FILTERS, SIXTAP_FILTERS},
    tables::*,
};

use super::{Observation, Samples, evidence::plane, luma_block};

impl Observation {
    pub(super) fn predict(
        &self,
        samples: &Samples,
        mb: &MbInfo,
        point: Point,
        component: Component,
        rect: BlockRect,
    ) -> Result<(Vec<u16>, PredictorInputs), EvidenceError> {
        let mut inputs = PredictorInputs {
            component,
            note: None,
            prediction: None,
            picture: None,
            motion: None,
            reads: Vec::new(),
            defaults: Vec::new(),
            source_patch: None,
        };
        let selected = component.point(point);
        let mut prediction = Vec::with_capacity(16);
        let points = (0..16).map(|i| (rect.x + i % 4, rect.y + i / 4));
        if mb.ref_frame == INTRA_FRAME {
            let source = plane(&samples.before, component);
            let (size, mode) = match component {
                Component::Y if mb.y_mode == B_PRED => (4, mb.bmodes[luma_block(point)]),
                Component::Y => (16, mb.y_mode),
                _ => (8, mb.uv_mode),
            };
            for p in points {
                prediction.push(intra(
                    source,
                    size,
                    mode,
                    p,
                    (p == selected).then_some(&mut inputs),
                ));
            }
        } else {
            let slot = mb.ref_frame as usize - 1;
            let origin = self.native.prior[slot].ok_or(EvidenceError::MissingReference)?;
            let source = plane(&samples.references[slot], component);
            let motion = self.motion(mb, point, component);
            inputs.picture = Some(origin.picture);
            inputs.motion = Some(motion);
            let mut patch = Vec::with_capacity(16);
            for p in points {
                let (value, integer) = inter(
                    source,
                    motion,
                    self.native.version,
                    p,
                    (p == selected).then_some(&mut inputs),
                );
                prediction.push(value);
                patch.push(integer);
            }
            inputs.source_patch = Some(patch);
        }
        Ok((prediction, inputs))
    }
}

fn inter(
    plane: &Plane,
    motion: Displacement,
    version: u8,
    (x, y): Point,
    mut inputs: Option<&mut PredictorInputs>,
) -> (u16, u16) {
    let scale = 8 / i32::from(motion.denominator.get());
    let [dx, dy] = motion.delta.map(|n| n * scale);
    let (ix, iy) = (x as i32 + (dx >> 3), y as i32 + (dy >> 3));
    let filters = if version == 0 {
        &SIXTAP_FILTERS
    } else {
        &BILINEAR_FILTERS
    };
    let fx = filters[(dx & 7) as usize];
    let fy = filters[(dy & 7) as usize];
    let edge = |x: i32, y: i32| {
        let at = (
            x.clamp(0, plane.w as i32 - 1) as u32,
            y.clamp(0, plane.h as i32 - 1) as u32,
        );
        (at, plane.data[at.1 as usize * plane.w + at.0 as usize])
    };
    let round = |sum: i32| ((sum + 64) >> 7).clamp(0, 255);
    let mut vertical = 0;
    for (row, wy) in fy.into_iter().enumerate().filter(|(_, w)| *w != 0) {
        let mut horizontal = 0;
        for (col, wx) in fx.into_iter().enumerate().filter(|(_, w)| *w != 0) {
            let (x, y) = (ix + col as i32 - 2, iy + row as i32 - 2);
            let (at, value) = edge(x, y);
            horizontal += i32::from(value) * wx;
            if let Some(inputs) = &mut inputs {
                let mut read =
                    SampleRead::new(at, u16::from(value), ReadRole::Fir([wx as i16, wy as i16]));
                read.extended_from = ((x, y) != (at.0 as i32, at.1 as i32)).then_some((x, y));
                inputs.reads.push(read);
            }
        }
        vertical += round(horizontal) * wy;
    }
    (round(vertical) as u16, u16::from(edge(ix, iy).1))
}

// Neighbor index 0 is the top-left corner. Positive indices run along
// the top, negative indices down the left. Subblocks at the right edge
// take their extra four top samples from above the *macroblock*.
fn intra(
    plane: &Plane,
    size: i32,
    mode: u8,
    point: Point,
    mut inputs: Option<&mut PredictorInputs>,
) -> u16 {
    let (x, y) = (point.0 as i32, point.1 as i32);
    let (c, r) = (x % size, y % size);
    let (bx, by) = (x - c, y - r);
    let mut read = |index: i32| -> i32 {
        let (x, y, role) = match index.cmp(&0) {
            std::cmp::Ordering::Equal => (bx - 1, by - 1, ReadRole::Corner),
            std::cmp::Ordering::Less => (bx - 1, by - index - 1, ReadRole::Left),
            std::cmp::Ordering::Greater => {
                let extra = size == 4 && bx % 16 == 12 && index > 4;
                (
                    bx + index - 1,
                    if extra { by / 16 * 16 - 1 } else { by - 1 },
                    ReadRole::Top,
                )
            }
        };
        if x < 0 || y < 0 {
            let value = if y < 0 { 127 } else { 129 };
            if let Some(inputs) = &mut inputs {
                inputs.defaults.push((role, value));
            }
            return i32::from(value);
        }
        let sx = x.min(plane.w as i32 - 1);
        let value = plane.data[y as usize * plane.w + sx as usize];
        if let Some(inputs) = &mut inputs {
            let mut tap = SampleRead::new((sx as u32, y as u32), u16::from(value), role);
            tap.extended_from = (x != sx).then_some((x, y));
            inputs.reads.push(tap);
        }
        i32::from(value)
    };
    let pred = if mode == DC_PRED {
        let mut count = 0;
        let mut sum = 0;
        for k in 1..=size {
            if size == 4 || by > 0 {
                sum += read(k);
                count += 1;
            }
            if size == 4 || bx > 0 {
                sum += read(-k);
                count += 1;
            }
        }
        if count == 0 {
            if let Some(inputs) = inputs {
                inputs.defaults.push((ReadRole::Center, 128));
            }
            128
        } else {
            (sum + count / 2) / count
        }
    } else if (size == 4 && mode == B_TM_PRED) || (size != 4 && mode == TM_PRED) {
        (read(c + 1) + read(-r - 1) - read(0)).clamp(0, 255)
    } else if size != 4 {
        if mode == V_PRED {
            read(c + 1)
        } else {
            read(-r - 1)
        }
    } else {
        let (i, j, k) = directional(mode, c, r);
        let a = read(i);
        let b = read(j);
        if let Some(k) = k {
            (a + 2 * b + read(k) + 2) >> 2
        } else {
            (a + b + 1) >> 1
        }
    };
    pred as u16
}

/// RFC 6386 §12.3. Two taps are averaged. Three use weights 1,2,1.
fn directional(mode: u8, c: i32, r: i32) -> (i32, i32, Option<i32>) {
    let three = |n: i32| (n, n + 1, Some(n + 2));
    let mirror = |(a, b, z): (i32, i32, Option<i32>)| (-a, -b, z.map(|v| -v));
    let right = |k: i32| {
        if k < 0 {
            three(k)
        } else if k % 2 == 0 {
            (k / 2, k / 2 + 1, None)
        } else {
            three(k / 2)
        }
    };
    let left = |k: i32| {
        if k % 2 == 0 {
            (1 + k / 2, 2 + k / 2, None)
        } else {
            three(1 + k / 2)
        }
    };
    match mode {
        B_VE_PRED => three(c),
        B_HE_PRED => (-r, -r - 1, Some((-r - 2).max(-4))),
        B_LD_PRED => (c + r + 1, c + r + 2, Some((c + r + 3).min(8))),
        B_RD_PRED => three(c - r - 1),
        B_VR_PRED => right(2 * c - r),
        B_HD_PRED => mirror(right(2 * r - c)),
        B_VL_PRED if c == 3 && r >= 2 => three(3 + r),
        B_VL_PRED => left(2 * c + r),
        B_HU_PRED => {
            let (a, b, z) = mirror(left(2 * r + c));
            (a.max(-4), b.max(-4), z.map(|v| v.max(-4)))
        }
        _ => unreachable!("validated subblock mode"),
    }
}
