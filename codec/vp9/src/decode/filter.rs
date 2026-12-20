//! VP9 §8.8. References contain the filtered reconstruction. Filtering a
//! whole plane vertically before the horizontal pass would change pixels at
//! superblock boundaries, so each superblock completes both passes in order.

use super::{DecodeError, Filter, Frame, MiInfo};

pub(super) fn apply(
    frame: &mut Frame,
    grid: &[MiInfo],
    filter: &Filter,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(), DecodeError> {
    if filter.level == 0 {
        return Ok(());
    }
    let cols = frame.width.div_ceil(8);
    let rows = frame.height.div_ceil(8);
    let depth = frame.color.bit_depth.as_u8();
    let strengths: [Strength; 64] =
        std::array::from_fn(|level| Strength::new(level as i32, filter.sharpness, depth));
    for row in (0..rows).step_by(8) {
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        for col in (0..cols).step_by(8) {
            for (index, plane) in frame.planes.iter_mut().enumerate() {
                let sub = usize::from(index != 0);
                let side = 64 >> sub;
                let left = (col * 8) >> sub;
                let top = (row * 8) >> sub;
                let right = (left + side).min((cols * 8) >> sub);
                let bottom = (top + side).min((rows * 8) >> sub);
                let stride = plane.stride;
                for horizontal in [false, true] {
                    let (start, end, along, until, step, delta) = if horizontal {
                        (top, bottom, left, right, stride, 1)
                    } else {
                        (left, right, top, bottom, 1, stride)
                    };
                    for edge in (start..end).step_by(4) {
                        if edge == 0 {
                            continue;
                        }
                        for offset in (along..until).step_by(4) {
                            let (x, y) = if horizontal {
                                (offset, edge)
                            } else {
                                (edge, offset)
                            };
                            // Chroma always takes its mode from the top-left
                            // luma MI of the containing group, including 4×4s.
                            let mi = &grid[((y / 8) << sub) * cols + ((x / 8) << sub)];
                            let tx = if sub == 0 {
                                mi.tx_size
                            } else {
                                mi.uv_tx_size()
                            };
                            let prediction_edge = block_edge(edge << sub, mi, horizontal, sub);
                            let partial = horizontal
                                && sub != 0
                                && cols % 2 == 1
                                && edge % 8 != 0
                                && x + 4 >= right
                                && right == (cols * 4);
                            let tx_edge = edge.is_multiple_of(4 << tx) && !partial;
                            if !prediction_edge && (!tx_edge || mi.is_inter() && mi.skip) {
                                continue;
                            }
                            let level = filter_level(mi, filter);
                            if level == 0 {
                                continue;
                            }
                            let mut size = tx.min(2);
                            if edge.is_multiple_of(32) {
                                size = size.max(1);
                            }
                            if sub != 0 && edge + 4 == end {
                                size = size.min(1);
                            }
                            for i in 0..4 {
                                filter_line(
                                    &mut plane.data,
                                    y * stride + x + i * delta,
                                    step,
                                    size,
                                    strengths[level],
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn block_edge(coord: usize, mi: &MiInfo, horizontal: bool, sub: usize) -> bool {
    // Block dimensions in luma MI units (VP9 §10.1). In 4:2:0 the
    // smallest prediction boundary for chroma spans two luma MIs.
    let (width, height) = mi.mi_size();
    let units = if horizontal { height } else { width };
    coord.is_multiple_of(8 * units.max(1 << sub))
}

fn filter_level(mi: &MiInfo, filter: &Filter) -> usize {
    let mut level = i32::from(filter.segment_levels[mi.segment_id as usize]);
    if filter.deltas_enabled {
        let reference = mi.ref_frame[0] as usize;
        let mut delta = i32::from(filter.ref_deltas[reference]);
        if mi.is_inter() {
            // NEARESTMV, NEARMV and NEWMV share the nonzero-motion delta.
            let mode = usize::from(matches!(mi.y_mode, 10 | 11 | 13));
            delta += i32::from(filter.mode_deltas[mode]);
        }
        level += delta << (filter.level >> 5);
    }
    level.clamp(0, 63) as usize
}

#[derive(Clone, Copy)]
struct Strength {
    adjacent: i32,
    boundary: i32,
    variance: i32,
    unit: i32,
}

impl Strength {
    fn new(level: i32, sharpness: u8, depth: u8) -> Self {
        let limit = if sharpness == 0 {
            level.max(1)
        } else {
            let shift = if sharpness > 4 { 2 } else { 1 };
            (level >> shift).clamp(1, 9 - i32::from(sharpness))
        };
        let unit = 1 << (depth - 8);
        Self {
            adjacent: limit * unit,
            boundary: (2 * (level + 2) + limit) * unit,
            variance: (level >> 4) * unit,
            unit,
        }
    }
}

fn filter_line(pixels: &mut [u16], edge: usize, step: usize, size: u8, s: Strength) {
    let mut samples = [0i32; 16];
    let radius = if size == 2 { 8 } else { 4 };
    let input = &mut samples[8 - radius..8 + radius];
    let start = edge - radius * step;
    for (i, sample) in input.iter_mut().enumerate() {
        *sample = i32::from(pixels[start + i * step]);
    }
    let [p1, p0, q0, q1] = [samples[6], samples[7], samples[8], samples[9]];
    if (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > s.boundary {
        return;
    }
    let smooth = |line: &[i32]| {
        line.windows(2)
            .all(|pair| (pair[0] - pair[1]).abs() <= s.adjacent)
    };
    if !smooth(&samples[4..8]) || !smooth(&samples[8..12]) {
        return;
    }
    let flat = |from: usize, to: usize| {
        (from..to)
            .all(|i| (samples[7 - i] - p0).abs() <= s.unit && (samples[8 + i] - q0).abs() <= s.unit)
    };
    if size > 0 && flat(1, 4) {
        let half = if size == 2 && flat(4, 8) { 8 } else { 4 };
        wide(pixels, edge, step, &samples[8 - half..8 + half]);
        return;
    }

    let high_variance = (p1 - p0).abs().max((q1 - q0).abs()) > s.variance;
    let range = 128 * s.unit;
    let signed = |v: i32| v.clamp(-range, range - 1);
    let pixel = |v: i32| v.clamp(0, 2 * range - 1) as u16;
    let correction = if high_variance { signed(p1 - q1) } else { 0 };
    let slope = signed(correction + 3 * (q0 - p0));
    let q_adjust = signed(slope + 4) >> 3;
    let p_adjust = signed(slope + 3) >> 3;
    pixels[edge - step] = pixel(p0 + p_adjust);
    pixels[edge] = pixel(q0 - q_adjust);
    if !high_variance {
        let outer = (q_adjust + 1) >> 1;
        pixels[edge - 2 * step] = pixel(p1 + outer);
        pixels[edge + step] = pixel(q1 - outer);
    }
}

fn wide(pixels: &mut [u16], edge: usize, step: usize, line: &[i32]) {
    // A box window with one additional centre tap. Keep a running sum
    // over the original samples and replicate the two endpoints.
    let half = line.len() / 2;
    let start = edge - half * step;
    let last = line.len() - 1;
    let mut sum = line[0] * (half as i32 - 1) + line[1..=half].iter().sum::<i32>();
    for i in 1..last {
        pixels[start + i * step] = ((sum + line[i] + half as i32) >> line.len().ilog2()) as u16;
        sum += line[(i + half).min(last)] - line[(i + 1).saturating_sub(half)];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_boundary_uses_all_available_taps_in_sample_order() {
        let mut pixels = [80u16; 16];
        pixels[8..].fill(96);
        filter_line(&mut pixels, 8, 1, 2, Strength::new(24, 0, 8));
        assert_eq!(
            pixels,
            [
                80, 81, 82, 83, 84, 85, 86, 87, 89, 90, 91, 92, 93, 94, 95, 96
            ]
        );
        let mut pixels = [80u16; 16];
        pixels[8..].fill(96);
        filter_line(&mut pixels, 8, 1, 1, Strength::new(24, 0, 8));
        assert_eq!(
            pixels,
            [
                80, 80, 80, 80, 80, 82, 84, 86, 90, 92, 94, 96, 96, 96, 96, 96
            ]
        );
    }

    #[test]
    fn narrow_clips_and_rounds_on_the_native_bit_depth() {
        let mut pixels = [400, 400, 400, 400, 440, 440, 440, 440];
        filter_line(&mut pixels, 4, 1, 0, Strength::new(20, 0, 10));
        assert_eq!(pixels, [400, 400, 408, 415, 425, 432, 440, 440]);
        let original = [400, 400, 400, 400, 440, 440, 440, 440];
        let mut pixels = original;
        filter_line(&mut pixels, 4, 1, 0, Strength::new(1, 0, 10));
        assert_eq!(pixels, original);
    }
}
