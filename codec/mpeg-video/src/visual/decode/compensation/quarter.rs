//! ISO/IEC 14496-2:2004 §7.6.2 and Cor.1. Extend the padded
//! reference block by reflection, not by fetching other macroblocks.
//! Complete the horizontal quarter step before filtering vertically.
use super::{MB, Reference, Rounding, Vector};

const BORDER: usize = 3;
const TAPS: usize = 8;
pub(super) const PER_PIXEL: i32 = 4;

fn line(
    len: usize,
    phase: i32,
    rounding: Rounding,
    read: impl Fn(usize) -> u8,
    mut write: impl FnMut(usize, u8),
) {
    debug_assert!((BORDER..=MB).contains(&len));
    if phase == 0 {
        for i in 0..len {
            write(i, read(i));
        }
        return;
    }
    // Mirror about the edges of the len + 1 input samples. In
    // particular the immediate exterior taps repeat the endpoints.
    let mut extended = [0i32; MB + 1 + 2 * BORDER];
    let last = BORDER + len;
    for (i, value) in extended[BORDER..=last].iter_mut().enumerate() {
        *value = i32::from(read(i));
    }
    for i in 0..BORDER {
        extended[BORDER - 1 - i] = extended[BORDER + i];
        extended[last + 1 + i] = extended[last - i];
    }
    let bias = match rounding {
        Rounding::Up => 16,
        Rounding::Down => 15,
    };
    for (i, s) in extended.windows(TAPS).take(len).enumerate() {
        let sum = 20 * (s[3] + s[4]) - 6 * (s[2] + s[5]) + 3 * (s[1] + s[6]) - (s[0] + s[7]);
        let half = ((sum + bias) >> 5).clamp(0, i32::from(u8::MAX)) as u8;
        let sample = match phase {
            1 => rounding.mean(s[3] as u8, half),
            3 => rounding.mean(s[4] as u8, half),
            _ => half,
        };
        write(i, sample);
    }
}

pub(super) fn predict(
    source: &Reference<'_>,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    vector: Vector,
    rounding: Rounding,
    mut put: impl FnMut(usize, usize, u8),
) {
    let x = x as i32 + vector.x.div_euclid(PER_PIXEL);
    let y = y as i32 + vector.y.div_euclid(PER_PIXEL);
    let dx = vector.x.rem_euclid(PER_PIXEL);
    let dy = vector.y.rem_euclid(PER_PIXEL);
    // Transpose as we go so the vertical pass reads contiguous lines.
    let mut columns = [[0; MB + 1]; MB];
    let lines = h as i32 + i32::from(dy != 0);
    for (j, source_y) in (y..y + lines).enumerate() {
        line(
            w,
            dx,
            rounding,
            |i| source.at(x + i as i32, source_y),
            |i, v| columns[i][j] = v,
        );
    }
    for (i, column) in columns[..w].iter().enumerate() {
        line(h, dy, rounding, |j| column[j], |j, v| put(i, j, v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_subpixel_positions_at_a_mirrored_corner() {
        let data: [u8; MB * MB] = std::array::from_fn(|n| {
            let (x, y) = (n % MB, n / MB);
            (37 * x * x + 83 * x * y + 29 * y + 45) as u8
        });
        let source = Reference {
            data: &data,
            stride: MB,
            height: MB as i32,
            first: 0,
            step: 1,
        };
        // Both ends reflect inside the local support even with valid
        // neighbouring samples outside it. Half phase in both axes.
        for (origin, size, sample, expected) in
            [((4, 4), (8, 8), (0, 0), 121), ((0, 1), (16, 8), (0, 7), 78)]
        {
            let mut corner = None;
            predict(
                &source,
                origin,
                size,
                Vector { x: 2, y: 2 },
                Rounding::Up,
                |x, y, value| {
                    if (x, y) == sample {
                        corner = Some(value);
                    }
                },
            );
            assert_eq!(corner, Some(expected));
        }
        // Direct eight-coefficient sums, horizontal phase fastest.
        // Beyond sample 8 the support reflects even though the source
        // contains real pixels at those locations.
        for (rounding, samples) in [
            (
                Rounding::Up,
                [
                    240, 215, 190, 143, 208, 183, 158, 119, 175, 150, 126, 94, 129, 103, 78, 60,
                ],
            ),
            (
                Rounding::Down,
                [
                    240, 215, 190, 143, 207, 183, 158, 118, 175, 151, 126, 94, 128, 103, 78, 59,
                ],
            ),
        ] {
            for (i, expected) in samples.into_iter().enumerate() {
                let v = Vector {
                    x: i as i32 % PER_PIXEL,
                    y: i as i32 / PER_PIXEL,
                };
                let mut corner = None;
                predict(&source, (0, 0), (8, 8), v, rounding, |x, y, value| {
                    if (x, y) == (7, 7) {
                        corner = Some(value);
                    }
                });
                assert_eq!(corner, Some(expected), "{v:?}");
            }
        }
    }
}
