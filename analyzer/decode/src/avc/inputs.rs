//! Pointwise AVC interpolation on the same borrowed DPB planes as the
//! block kernel. Verify each list separately, before weighting and clipping
//! the combined prediction. Keep both branches of quarter-pel averages.

use analyzer_core::{FrameId, model::PictureGeometry};
use analyzer_playback::dependencies::{InputKind, ReadRole, SampleRead};
use h264r_common::frame::FrameBuf;

use super::trace::Probe;
use crate::prediction::rect;

impl Probe<'_> {
    pub(super) fn motion(
        &mut self,
        [xb, yb, w, h]: [usize; 4],
        (list, slot): (usize, usize),
        mv: [i16; 2],
        reference: &FrameBuf,
        pred: [&[u8]; 3],
    ) {
        if !self.capture.contains(rect(xb, yb, w, h)) {
            return;
        }
        let inputs = &mut self.capture.inputs;
        let Some(info) = self.references.get(&reference.pts) else {
            for c in 0..3 {
                inputs.fail(c, "Missing AVC reference geometry");
            }
            return;
        };
        let geometry = PictureGeometry {
            crop: info.crop,
            coded_width: reference.coded_width as u32,
            coded_height: reference.coded_height as u32,
        };
        for (c, plane) in [&reference.y, &reference.u, &reference.v]
            .into_iter()
            .enumerate()
        {
            let s = usize::from(c != 0);
            let Some((x, y)) = inputs.selected(c) else {
                continue;
            };
            let stride = if c == 0 {
                reference.y_stride()
            } else {
                reference.c_stride()
            };
            let mut kernel = Kernel {
                plane,
                stride,
                width: (reference.coded_width >> s) as i32,
                height: (reference.coded_height >> s) as i32,
                reads: Vec::new(),
            };
            let scale = 4 << s;
            let [dx, dy] = mv.map(i32::from);
            let (rx, ry) = (
                x as i32 + dx.div_euclid(scale),
                y as i32 + dy.div_euclid(scale),
            );
            let (fx, fy) = (dx.rem_euclid(scale), dy.rem_euclid(scale));
            let interpolated = if c == 0 {
                kernel.luma(rx, ry, fx, fy)
            } else {
                kernel.chroma(rx, ry, fx, fy)
            };
            let i = (y as usize - (yb >> s)) * (w >> s) + (x as usize - (xb >> s));
            if i32::from(pred[c][i]) != interpolated {
                inputs.fail(c, "AVC filter taps disagree with the interpolation kernel");
                continue;
            }
            inputs.record(
                c,
                InputKind::Inter {
                    list,
                    slot,
                    frame: FrameId(reference.pts as u32),
                    geometry,
                    motion_qpel: mv,
                    phase: [fx as u8, fy as u8],
                    denominator: scale as u8,
                    interpolated,
                    fractional_bits: 0,
                },
                kernel.reads,
            );
        }
    }
}

struct Kernel<'a> {
    plane: &'a [u8],
    stride: usize,
    width: i32,
    height: i32,
    reads: Vec<SampleRead>,
}

impl Kernel<'_> {
    fn sample(&mut self, x: i32, y: i32, role: ReadRole) -> i32 {
        let (sx, sy) = (x.clamp(0, self.width - 1), y.clamp(0, self.height - 1));
        let value = self.plane[sy as usize * self.stride + sx as usize];
        self.reads.push(SampleRead {
            at: (sx as u32, sy as u32),
            value: value.into(),
            role,
            extended_from: ((sx, sy) != (x, y)).then_some((x, y)),
        });
        value.into()
    }

    fn chroma(&mut self, x: i32, y: i32, fx: i32, fy: i32) -> i32 {
        let mut sum = 0;
        for (j, cy) in [8 - fy, fy].into_iter().enumerate() {
            for (i, cx) in [8 - fx, fx].into_iter().enumerate() {
                let role = if cx * cy == 0 {
                    ReadRole::LoadedOnly
                } else {
                    ReadRole::Fir([cx as i16, cy as i16])
                };
                sum += cx * cy * self.sample(x + i as i32, y + j as i32, role);
            }
        }
        (sum + 32) >> 6
    }

    fn luma(&mut self, x: i32, y: i32, fx: i32, fy: i32) -> i32 {
        const TAPS: [i16; 6] = [1, -5, 20, 20, -5, 1];
        let half = |v: i32| ((v + 16) >> 5).clamp(0, 255);
        let avg = |a: i32, b: i32| (a + b + 1) >> 1;
        let mut horizontal = 0;
        let mut vertical = 0;
        let mut diagonal = 0;
        let dx = i32::from(fx == 3);
        let dy = i32::from(fy == 3);
        // A two-axis block builds unrounded rows for the diagonal. At an
        // odd/odd phase only one row and one column supply the final average.
        if fx != 0 && fy != 0 {
            for (j, cy) in TAPS.into_iter().enumerate() {
                let row = j as i32 - 2;
                let mut sum = 0;
                for (i, cx) in TAPS.into_iter().enumerate() {
                    let role = if fx == 2 && fy != 2 && row == dy {
                        ReadRole::SharedRow([cx, cy])
                    } else if fx == 2 || fy == 2 {
                        ReadRole::DiagonalTap([cx, cy])
                    } else if row == dy {
                        ReadRole::HorizontalTap(cx)
                    } else {
                        ReadRole::LoadedOnly
                    };
                    sum += i32::from(cx) * self.sample(x + i as i32 - 2, y + row, role);
                }
                if row == dy {
                    horizontal = half(sum);
                }
                diagonal += i32::from(cy) * sum;
            }
            diagonal = ((diagonal + 512) >> 10).clamp(0, 255);
        } else if fx != 0 {
            let mut sum = 0;
            for (i, k) in TAPS.into_iter().enumerate() {
                sum += i32::from(k) * self.sample(x + i as i32 - 2, y, ReadRole::HorizontalTap(k));
            }
            horizontal = half(sum);
        }
        if fy != 0 && fx != 2 {
            let mut sum = 0;
            for (i, k) in TAPS.into_iter().enumerate() {
                sum +=
                    i32::from(k) * self.sample(x + dx, y + i as i32 - 2, ReadRole::VerticalTap(k));
            }
            vertical = half(sum);
        }
        match (fx, fy) {
            (0, 0) => self.sample(x, y, ReadRole::IntegerSample),
            (2, 0) => horizontal,
            (0, 2) => vertical,
            (2, 2) => diagonal,
            (0, _) => avg(vertical, self.sample(x, y + dy, ReadRole::IntegerSample)),
            (_, 0) => avg(horizontal, self.sample(x + dx, y, ReadRole::IntegerSample)),
            (2, _) => avg(horizontal, diagonal),
            (_, 2) => avg(vertical, diagonal),
            _ => avg(horizontal, vertical),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use h264r_common::inter::{mc_chroma, mc_luma};

    #[test]
    fn every_avc_phase_matches_the_block_kernel_at_both_edges() {
        let plane: Vec<_> = (0..16 * 16).map(|i| (i * 73 + i * i * 17) as u8).collect();
        for scale in [4, 8] {
            let mc = if scale == 4 { mc_luma } else { mc_chroma };
            for (x, y) in [(-2, -1), (5, 6), (14, 15)] {
                for fy in 0..scale {
                    for fx in 0..scale {
                        let mut expected = [0; 16];
                        mc(
                            &plane,
                            16,
                            16,
                            16,
                            x * scale + fx,
                            y * scale + fy,
                            4,
                            4,
                            &mut expected,
                            4,
                        );
                        let mut k = Kernel {
                            plane: &plane,
                            stride: 16,
                            width: 16,
                            height: 16,
                            reads: vec![],
                        };
                        let v = if scale == 4 {
                            k.luma(x, y, fx, fy)
                        } else {
                            k.chroma(x, y, fx, fy)
                        };
                        assert_eq!(
                            v,
                            i32::from(expected[0]),
                            "{scale} ({x}, {y}) phase {fx},{fy}"
                        );
                        for r in k.reads {
                            assert_eq!(r.value, u16::from(plane[(r.at.1 * 16 + r.at.0) as usize]));
                        }
                    }
                }
            }
        }
    }
}
