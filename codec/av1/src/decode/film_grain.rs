//! Film grain synthesis (section 7.18.3): grain made from a seeded random generator and an auto-regressive
//! filter, scaled by a piecewise linear function of the samples, and added to the frame as it's output.

use crate::decode::consts::*;
use crate::decode::frame_header::FilmGrainParams;
use crate::decode::sequence::MC_IDENTITY;
use crate::decode::tables::GAUSSIAN_SEQUENCE;

struct Rng(u32);

impl Rng {
    fn next(&mut self, bits: u32) -> i32 {
        let r = self.0;
        let bit = (r ^ (r >> 1) ^ (r >> 3) ^ (r >> 12)) & 1;
        let r = (r >> 1) | (bit << 15);
        self.0 = r;
        ((r >> (16 - bits)) & ((1 << bits) - 1)) as i32
    }
}

/// The frame the grain is added to: planes of w by h (chroma subsampled), stride per plane.
pub struct GrainTarget<'a> {
    pub planes: [&'a mut [u16]; 3],
    pub strides: [usize; 3],
    pub width: usize,
    pub height: usize,
    pub num_planes: usize,
    pub sub_x: usize,
    pub sub_y: usize,
    pub bit_depth: u32,
    pub matrix_coefficients: u8,
}

fn scaling_lut(points: &[u8], scaling: &[u8], n: usize) -> [i32; 256] {
    let mut lut = [0i32; 256];
    if n == 0 {
        return lut;
    }
    for x in 0..usize::from(points[0]) {
        lut[x] = i32::from(scaling[0]);
    }
    for i in 0..n - 1 {
        let delta_y = i32::from(scaling[i + 1]) - i32::from(scaling[i]);
        let delta_x = i32::from(points[i + 1]) - i32::from(points[i]);
        if delta_x <= 0 {
            continue;
        }
        let delta = delta_y * ((65536 + (delta_x >> 1)) / delta_x);
        for x in 0..delta_x {
            let v = i32::from(scaling[i]) + ((x * delta + 32768) >> 16);
            lut[(usize::from(points[i]) + x as usize).min(255)] = v;
        }
    }
    for x in usize::from(points[n - 1])..256 {
        lut[x] = i32::from(scaling[n - 1]);
    }
    lut
}

fn scale_lut(lut: &[i32; 256], index: i32, bd: u32) -> i32 {
    let shift = bd - 8;
    let x = (index >> shift).clamp(0, 255);
    let rem = index - (x << shift);
    if bd == 8 || x == 255 {
        lut[x as usize]
    } else {
        let start = lut[x as usize];
        let end = lut[x as usize + 1];
        start + round2((end - start) * rem, shift)
    }
}

/// Adds film grain to a frame.
pub fn apply(
    p: &FilmGrainParams,
    t: &mut GrainTarget,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(), crate::decode::Av1Error> {
    let bd = t.bit_depth;
    let mono = t.num_planes == 1;
    let (sx, sy) = (t.sub_x, t.sub_y);
    let grain_center = 128i32 << (bd - 8);
    let grain_min = -grain_center;
    let grain_max = (256 << (bd - 8)) - 1 - grain_center;
    // Generate grain
    let mut rng = Rng(p.grain_seed);
    let shift = 12 - bd + u32::from(p.grain_scale_shift);
    let mut luma = vec![[0i32; 82]; 73];
    for row in luma.iter_mut() {
        for v in row.iter_mut() {
            let g = if p.num_y_points > 0 {
                GAUSSIAN_SEQUENCE[rng.next(11) as usize]
            } else {
                0
            };
            *v = round2(g, shift);
        }
    }
    let ar_shift = u32::from(p.ar_coeff_shift_minus_6) + 6;
    let lag = p.ar_coeff_lag as i32;
    for y in 3..73 {
        for x in 3..82 - 3 {
            let mut s = 0;
            let mut pos = 0;
            'outer: for dr in -lag..=0 {
                for dc in -lag..=lag {
                    if dr == 0 && dc == 0 {
                        break 'outer;
                    }
                    let c = i32::from(p.ar_coeffs_y_plus_128[pos]) - 128;
                    s += luma[(y as i32 + dr) as usize][(x as i32 + dc) as usize] * c;
                    pos += 1;
                }
            }
            luma[y][x] = (luma[y][x] + round2(s, ar_shift)).clamp(grain_min, grain_max);
        }
    }
    let chroma_w = if sx == 1 { 44 } else { 82 };
    let chroma_h = if sy == 1 { 38 } else { 73 };
    let mut cb = vec![[0i32; 82]; 73];
    let mut cr = vec![[0i32; 82]; 73];
    if !mono {
        for (grain, seed_xor, active) in [
            (
                &mut cb,
                0xb524u32,
                p.num_cb_points > 0 || p.chroma_scaling_from_luma,
            ),
            (
                &mut cr,
                0x49d8,
                p.num_cr_points > 0 || p.chroma_scaling_from_luma,
            ),
        ] {
            let mut rng = Rng(p.grain_seed ^ seed_xor);
            for row in grain.iter_mut().take(chroma_h) {
                for v in row.iter_mut().take(chroma_w) {
                    let g = if active {
                        GAUSSIAN_SEQUENCE[rng.next(11) as usize]
                    } else {
                        0
                    };
                    *v = round2(g, shift);
                }
            }
        }
        for y in 3..chroma_h {
            for x in 3..chroma_w - 3 {
                let mut s0 = 0;
                let mut s1 = 0;
                let mut pos = 0;
                'outer: for dr in -lag..=0 {
                    for dc in -lag..=lag {
                        let c0 = i32::from(p.ar_coeffs_cb_plus_128[pos]) - 128;
                        let c1 = i32::from(p.ar_coeffs_cr_plus_128[pos]) - 128;
                        if dr == 0 && dc == 0 {
                            if p.num_y_points > 0 {
                                let mut l = 0;
                                let luma_x = ((x - 3) << sx) + 3;
                                let luma_y = ((y - 3) << sy) + 3;
                                for i in 0..=sy {
                                    for j in 0..=sx {
                                        l += luma[luma_y + i][luma_x + j];
                                    }
                                }
                                let l = round2(l, (sx + sy) as u32);
                                s0 += l * c0;
                                s1 += l * c1;
                            }
                            break 'outer;
                        }
                        s0 += cb[(y as i32 + dr) as usize][(x as i32 + dc) as usize] * c0;
                        s1 += cr[(y as i32 + dr) as usize][(x as i32 + dc) as usize] * c1;
                        pos += 1;
                    }
                }
                cb[y][x] = (cb[y][x] + round2(s0, ar_shift)).clamp(grain_min, grain_max);
                cr[y][x] = (cr[y][x] + round2(s1, ar_shift)).clamp(grain_min, grain_max);
            }
        }
    }
    // Scaling lookups
    let luts: Vec<[i32; 256]> = (0..t.num_planes)
        .map(|plane| {
            if plane == 0 || p.chroma_scaling_from_luma {
                scaling_lut(&p.point_y_value, &p.point_y_scaling, p.num_y_points)
            } else if plane == 1 {
                scaling_lut(&p.point_cb_value, &p.point_cb_scaling, p.num_cb_points)
            } else {
                scaling_lut(&p.point_cr_value, &p.point_cr_scaling, p.num_cr_points)
            }
        })
        .collect();
    // Noise stripes, then the noise image
    let (w, h) = (t.width, t.height);
    let stripes = h.div_ceil(2).div_ceil(16);
    let mut noise_stripe: Vec<[Vec<i32>; 3]> = Vec::with_capacity(stripes);
    let stripe_w = [w + 34, (w >> sx) + 34, (w >> sx) + 34];
    for luma_num in 0..stripes {
        crate::decode::inspect::check(cancelled)?;
        let mut planes: [Vec<i32>; 3] = [
            vec![0; 34 * stripe_w[0]],
            vec![0; 34 * stripe_w[1]],
            vec![0; 34 * stripe_w[2]],
        ];
        let mut rng = Rng(p.grain_seed
            ^ ((((luma_num as u32 * 37 + 178) & 255) << 8)
                | ((luma_num as u32 * 173 + 105) & 255)));
        let mut x = 0;
        while x < w.div_ceil(2) {
            let rand = rng.next(8);
            let offset_x = (rand >> 4) as usize;
            let offset_y = (rand & 15) as usize;
            for plane in 0..t.num_planes {
                let (psx, psy) = if plane > 0 { (sx, sy) } else { (0, 0) };
                let pox = if psx == 1 {
                    6 + offset_x
                } else {
                    9 + offset_x * 2
                };
                let poy = if psy == 1 {
                    6 + offset_y
                } else {
                    9 + offset_y * 2
                };
                let sw = stripe_w[plane];
                let stripe = &mut planes[plane];
                for i in 0..(34 >> psy) {
                    for j in 0..(34 >> psx) {
                        let src = match plane {
                            0 => &luma,
                            1 => &cb,
                            _ => &cr,
                        };
                        let mut g = src[(poy + i).min(72)][(pox + j).min(81)];
                        if psx == 0 {
                            let idx = i * sw + x * 2 + j;
                            if idx >= stripe.len() {
                                continue;
                            }
                            if j < 2 && p.overlap_flag && x > 0 {
                                let old = stripe[idx];
                                g = if j == 0 {
                                    old * 27 + g * 17
                                } else {
                                    old * 17 + g * 27
                                };
                                g = round2(g, 5).clamp(grain_min, grain_max);
                            }
                            stripe[idx] = g;
                        } else {
                            let idx = i * sw + x + j;
                            if idx >= stripe.len() {
                                continue;
                            }
                            if j == 0 && p.overlap_flag && x > 0 {
                                let old = stripe[idx];
                                g = round2(old * 23 + g * 22, 5).clamp(grain_min, grain_max);
                            }
                            stripe[idx] = g;
                        }
                    }
                }
            }
            x += 16;
        }
        noise_stripe.push(planes);
    }
    let noise_at = |plane: usize, x: usize, y: usize| -> i32 {
        let (psx, psy) = if plane > 0 { (sx, sy) } else { (0, 0) };
        let _ = psx;
        let luma_num = y >> (5 - psy);
        let i = y - (luma_num << (5 - psy));
        let sw = stripe_w[plane];
        let Some(stripe) = noise_stripe.get(luma_num) else {
            return 0;
        };
        let mut g = stripe[plane].get(i * sw + x).copied().unwrap_or(0);
        if psy == 0 {
            if i < 2 && luma_num > 0 && p.overlap_flag {
                let old = noise_stripe[luma_num - 1][plane]
                    .get((i + 32) * sw + x)
                    .copied()
                    .unwrap_or(0);
                g = if i == 0 {
                    old * 27 + g * 17
                } else {
                    old * 17 + g * 27
                };
                g = round2(g, 5).clamp(grain_min, grain_max);
            }
        } else if i < 1 && luma_num > 0 && p.overlap_flag {
            let old = noise_stripe[luma_num - 1][plane]
                .get((i + 16) * sw + x)
                .copied()
                .unwrap_or(0);
            g = round2(old * 23 + g * 22, 5).clamp(grain_min, grain_max);
        }
        g
    };
    // Blending
    let (min_value, max_luma, max_chroma) = if p.clip_to_restricted_range {
        let max_luma = 235 << (bd - 8);
        (
            16 << (bd - 8),
            max_luma,
            if t.matrix_coefficients == MC_IDENTITY {
                max_luma
            } else {
                240 << (bd - 8)
            },
        )
    } else {
        (0, (256 << (bd - 8)) - 1, (256 << (bd - 8)) - 1)
    };
    let scaling_shift = u32::from(p.grain_scaling_minus_8) + 8;
    let pmax = (1i32 << bd) - 1;
    if t.num_planes > 1 {
        let (yp, rest) = t.planes.split_at_mut(1);
        let (up, vp) = rest.split_at_mut(1);
        let (ys, us, vs) = (t.strides[0], t.strides[1], t.strides[2]);
        for y in 0..(h + sy) >> sy {
            crate::decode::inspect::check(cancelled)?;
            for x in 0..(w + sx) >> sx {
                let luma_x = x << sx;
                let luma_y = y << sy;
                let next_x = (luma_x + 1).min(w - 1);
                let average = if sx == 1 {
                    round2(
                        i32::from(yp[0][luma_y * ys + luma_x])
                            + i32::from(yp[0][luma_y * ys + next_x]),
                        1,
                    )
                } else {
                    i32::from(yp[0][luma_y * ys + luma_x])
                };
                for (plane, data, stride, points, mult, luma_mult, offset) in [
                    (
                        1usize,
                        &mut *up[0],
                        us,
                        p.num_cb_points,
                        p.cb_mult,
                        p.cb_luma_mult,
                        p.cb_offset,
                    ),
                    (
                        2,
                        &mut *vp[0],
                        vs,
                        p.num_cr_points,
                        p.cr_mult,
                        p.cr_luma_mult,
                        p.cr_offset,
                    ),
                ] {
                    if points > 0 || p.chroma_scaling_from_luma {
                        let orig = i32::from(data[y * stride + x]);
                        let merged = if p.chroma_scaling_from_luma {
                            average
                        } else {
                            let combined = average * (i32::from(luma_mult) - 128)
                                + orig * (i32::from(mult) - 128);
                            ((combined >> 6) + ((i32::from(offset) - 256) << (bd - 8)))
                                .clamp(0, pmax)
                        };
                        let noise = round2(
                            scale_lut(&luts[plane], merged, bd) * noise_at(plane, x, y),
                            scaling_shift,
                        );
                        data[y * stride + x] = (orig + noise).clamp(min_value, max_chroma) as u16;
                    }
                }
            }
        }
    }
    if p.num_y_points > 0 {
        let ys = t.strides[0];
        for y in 0..h {
            crate::decode::inspect::check(cancelled)?;
            for x in 0..w {
                let orig = i32::from(t.planes[0][y * ys + x]);
                let noise = round2(
                    scale_lut(&luts[0], orig, bd) * noise_at(0, x, y),
                    scaling_shift,
                );
                t.planes[0][y * ys + x] = (orig + noise).clamp(min_value, max_luma) as u16;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_random_generator_is_the_specifications() {
        // A 16-bit LFSR: from 1, the first bit fed back is 1 ^ 0 ^ 0 ^ 0 = 1
        let mut r = Rng(1);
        assert_eq!(r.next(16), 0x8000);
        assert_eq!(r.0, 0x8000);
        let mut r = Rng(0xffff);
        let first = r.next(11);
        assert_eq!(first, 0x7fff >> 5);
    }

    #[test]
    fn scaling_is_piecewise_linear() {
        let points = [0u8, 128, 255];
        let scaling = [0u8, 64, 64];
        let lut = scaling_lut(&points, &scaling, 3);
        assert_eq!(lut[0], 0);
        assert_eq!(lut[64], 32);
        assert_eq!(lut[128], 64);
        assert_eq!(lut[255], 64);
        // Ten bits interpolate between entries
        assert_eq!(scale_lut(&lut, 64 * 4 + 1, 10), 32);
        assert_eq!(scale_lut(&lut, 64 * 4 + 2, 10), 33);
        assert_eq!(scale_lut(&lut, 255 * 4 + 3, 10), 64);
    }

    #[test]
    fn grain_changes_a_flat_frame_the_same_way_each_time() {
        let params = FilmGrainParams {
            apply_grain: true,
            grain_seed: 1234,
            num_y_points: 2,
            point_y_value: {
                let mut v = [0; 16];
                v[1] = 255;
                v
            },
            point_y_scaling: {
                let mut v = [0; 16];
                v[0] = 40;
                v[1] = 40;
                v
            },
            chroma_scaling_from_luma: true,
            ar_coeff_lag: 1,
            ar_coeffs_y_plus_128: [130; 24],
            ar_coeffs_cb_plus_128: [128; 25],
            ar_coeffs_cr_plus_128: [128; 25],
            overlap_flag: true,
            ..Default::default()
        };
        let run = || {
            let (mut y, mut u, mut v) = (
                vec![128u16; 40 * 36],
                vec![128u16; 20 * 18],
                vec![128u16; 20 * 18],
            );
            let mut t = GrainTarget {
                planes: [&mut y, &mut u, &mut v],
                strides: [40, 20, 20],
                width: 40,
                height: 36,
                num_planes: 3,
                sub_x: 1,
                sub_y: 1,
                bit_depth: 8,
                matrix_coefficients: 1,
            };
            apply(&params, &mut t, &mut || false).unwrap();
            (y, u)
        };
        let (y, u) = run();
        assert!(y.iter().any(|&s| s != 128));
        assert!(u.iter().any(|&s| s != 128));
        assert_eq!(run(), (y, u));
    }
}
