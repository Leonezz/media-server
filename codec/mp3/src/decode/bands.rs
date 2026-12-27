//! Scalefactor bands and reconstruction, ISO/IEC 11172-3 §2.4.3.4.7,
//! Tables B.6, B.8, and ISO/IEC 13818-3 §2.4.3.2, Table B.2.

use std::f64::consts::{FRAC_1_SQRT_2, PI};

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{BandEvidence, ChannelEvidence, DecodeError, main_data::Budget};
use crate::{BlockType, GranuleChannel, Mp3Frame, MpegVersion, Window};

pub(super) struct Layout {
    long: &'static [usize; 23],
    short: &'static [usize; 14],
}

impl Layout {
    pub(super) fn new(rate: u32) -> Self {
        let long: &[_; 23] = match rate {
            48_000 => &[
                0, 4, 8, 12, 16, 20, 24, 30, 36, 42, 50, 60, 72, 88, 106, 128, 156, 190, 230, 276,
                330, 384, 576,
            ],
            44_100 => &[
                0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 52, 62, 74, 90, 110, 134, 162, 196, 238, 288,
                342, 418, 576,
            ],
            32_000 => &[
                0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 54, 66, 82, 102, 126, 156, 194, 240, 296, 364,
                448, 550, 576,
            ],
            24_000 => &[
                0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 114, 136, 162, 194, 232, 278, 332,
                394, 464, 540, 576,
            ],
            8_000 => &[
                0, 12, 24, 36, 48, 60, 72, 88, 108, 132, 160, 192, 232, 280, 336, 400, 476, 566,
                568, 570, 572, 574, 576,
            ],
            _ => &[
                0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336,
                396, 464, 522, 576,
            ],
        };
        let short: &[_; 14] = match rate {
            48_000 => &[0, 4, 8, 12, 16, 22, 28, 38, 50, 64, 80, 100, 126, 192],
            44_100 => &[0, 4, 8, 12, 16, 22, 30, 40, 52, 66, 84, 106, 136, 192],
            32_000 => &[0, 4, 8, 12, 16, 22, 30, 42, 58, 78, 104, 138, 180, 192],
            24_000 => &[0, 4, 8, 12, 18, 26, 36, 48, 62, 80, 104, 136, 180, 192],
            22_050 => &[0, 4, 8, 12, 18, 24, 32, 42, 56, 74, 100, 132, 174, 192],
            8_000 => &[0, 8, 16, 24, 36, 52, 72, 96, 124, 160, 162, 164, 166, 192],
            _ => &[0, 4, 8, 12, 18, 26, 36, 48, 62, 80, 104, 134, 174, 192],
        };
        Self { long, short }
    }

    pub(super) fn regions(&self, window: Window) -> [(usize, u8); 3] {
        match window {
            Window::Long {
                table_select: [a, b, c],
                region0_count,
                region1_count,
            } => {
                let r1 = 1 + usize::from(region0_count);
                let r2 = r1 + 1 + usize::from(region1_count);
                [
                    (self.long[r1.min(22)], a),
                    (self.long[r2.min(22)], b),
                    (576, c),
                ]
            }
            Window::Switched {
                block_type,
                table_select: [a, b],
                ..
            } => {
                let r1 = if block_type == BlockType::Short {
                    3 * self.short[3]
                } else {
                    self.long[8]
                };
                [(r1, a), (576, b), (576, 0)]
            }
        }
    }

    fn bands(&self, shape: Shape, mpeg1: bool) -> Vec<BandEvidence> {
        let mut bands = Vec::with_capacity(39);
        let mut start = 0;
        let mut push = |band: usize, window, width| {
            bands.push(BandEvidence {
                band: band as u8,
                window,
                lines: start..start + width,
                scalefactor: 0,
                scalefactor_bits: 0..0,
                gain: 1.0,
                energy: 0.0,
                intensity: false,
                mid_side: false,
            });
            start += width;
        };
        let long_end = match shape {
            Shape::Long => 22,
            Shape::Mixed if mpeg1 => 8,
            Shape::Mixed => 6,
            Shape::Short => 0,
        };
        for band in 0..long_end {
            push(band, None, self.long[band + 1] - self.long[band]);
        }
        if !matches!(shape, Shape::Long) {
            let first = if matches!(shape, Shape::Mixed) { 3 } else { 0 };
            for band in first..13 {
                for window in 0..3 {
                    push(band, Some(window), self.short[band + 1] - self.short[band]);
                }
            }
        }
        debug_assert_eq!(start, 576);
        bands
    }

    /// The Huffman order has a contiguous block per short window. IMDCT
    /// expects the three windows interleaved at each frequency instead.
    pub(super) fn reorder(&self, bands: &mut [BandEvidence], lines: &mut [f64; 576]) {
        let original = *lines;
        for band in bands {
            let values = &original[band.lines.clone()];
            band.energy = values.iter().map(|x| x * x).sum::<f64>() as f32;
            if let Some(w) = band.window {
                let start = 3 * self.short[usize::from(band.band)] + usize::from(w);
                for (i, &x) in values.iter().enumerate() {
                    lines[start + 3 * i] = x;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Shape {
    Long,
    Short,
    Mixed,
}

impl Shape {
    fn of(window: Window) -> Self {
        match window {
            Window::Switched {
                block_type: BlockType::Short,
                mixed_block_flag: true,
                ..
            } => Self::Mixed,
            Window::Switched {
                block_type: BlockType::Short,
                ..
            } => Self::Short,
            _ => Self::Long,
        }
    }
}

struct Partition {
    widths: [u8; 4],
    counts: [usize; 4],
    preflag: bool,
}

impl Partition {
    fn mpeg1(info: GranuleChannel, shape: Shape) -> Self {
        let (a, b) = [
            (0, 0),
            (0, 1),
            (0, 2),
            (0, 3),
            (3, 0),
            (1, 1),
            (1, 2),
            (1, 3),
            (2, 1),
            (2, 2),
            (2, 3),
            (3, 1),
            (3, 2),
            (3, 3),
            (4, 2),
            (4, 3),
        ][usize::from(info.scalefac_compress)];
        let counts = match shape {
            Shape::Long => [6, 5, 5, 5],
            Shape::Short => [9, 9, 9, 9],
            Shape::Mixed => [8, 9, 9, 9],
        };
        Self {
            widths: [a, a, b, b],
            counts,
            preflag: info.preflag == Some(true),
        }
    }

    // Four partitions, including implicit zero-width scalefactors.
    fn lsf(compress: u16, shape: Shape, intensity: bool) -> Self {
        const SIZES: [[[usize; 4]; 3]; 6] = [
            [[6, 5, 5, 5], [9, 9, 9, 9], [6, 9, 9, 9]],
            [[6, 5, 7, 3], [9, 9, 12, 6], [6, 9, 12, 6]],
            [[11, 10, 0, 0], [18, 18, 0, 0], [15, 18, 0, 0]],
            [[7, 7, 7, 0], [12, 12, 12, 0], [6, 15, 12, 0]],
            [[6, 6, 6, 3], [12, 9, 9, 6], [6, 12, 9, 6]],
            [[8, 8, 5, 0], [15, 12, 9, 0], [6, 18, 9, 0]],
        ];
        let (group, widths) = if intensity {
            let n = compress / 2;
            if n < 180 {
                (3, [n / 36, n / 6 % 6, n % 6, 0])
            } else if n < 244 {
                let t = n - 180;
                (4, [t / 16, t / 4 % 4, t % 4, 0])
            } else {
                let t = n - 244;
                (5, [t / 3, t % 3, 0, 0])
            }
        } else if compress < 400 {
            (
                0,
                [
                    compress / 80,
                    compress / 16 % 5,
                    compress / 4 % 4,
                    compress % 4,
                ],
            )
        } else if compress < 500 {
            let t = compress - 400;
            (1, [t / 20, t / 4 % 5, t % 4, 0])
        } else {
            let t = compress - 500;
            (2, [t / 3, t % 3, 0, 0])
        };
        Self {
            widths: widths.map(|n| n as u8),
            counts: SIZES[group][shape as usize],
            preflag: group == 2,
        }
    }
}

/// Layer III part-2 scalefactor entry (transmitted bits, MPEG-1 scfsi reuse, or zero-width implicit scalefactor) for one scalefactor band.
#[derive(WireSchema)]
#[wire(
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.3.4.7",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.3.2", role = semantics)
)]
#[wire_scope(
    scalefactor,
    doc = "Indexed scalefactor band entry in bitstream transmission order."
)]
#[wire_transient(
    value,
    doc = "Transmitted unsigned scalefactor (or intensity stereo position on right channel when intensity stereo is active) read using the active partition bit width (1..=5 bits)."
)]
#[wire_computed(
    reused,
    direct_only,
    spec = media_standards::ISO_11172_3_1993,
    semantics = "2.4.2.7",
    doc = "Scalefactor value copied from granule 0 of the same channel when MPEG-1 long-window scfsi reuse is enabled for this band group (zero wire bits consumed)."
)]
#[wire_computed(
    implicit,
    doc = "Implicit zero scalefactor emitted when the partition bit width derived from scalefac_compress is zero (zero wire bits consumed).",
    semantics = "2.4.2.7",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.3.2", role = semantics)
)]
#[wire_computed(
    sfb,
    doc = "Zero-based scalefactor band index derived from the active long, short, or mixed window layout and sampling rate.",
    semantics = "2.4.3.4.7",
    reference(spec = media_standards::ISO_11172_3_1993, clause = "Table B.8", role = table),
    reference(spec = media_standards::ISO_13818_3_1998, clause = "Table B.2", role = table)
)]
#[wire_computed(
    window,
    doc = "Short-window subblock index (0..=2) derived from the short or mixed window band layout; omitted for long-window bands.",
    semantics = "2.4.3.4.7"
)]
struct Scale;

pub(super) struct StereoPositions([Option<u8>; 39]);

impl Layout {
    pub(super) fn read_scales(
        &self,
        b: &mut impl BitCursor,
        budget: &mut Budget<'_>,
        frame: &Mp3Frame,
        e: &mut ChannelEvidence,
        previous: Option<&ChannelEvidence>,
    ) -> Result<StereoPositions, DecodeError> {
        let mpeg1 = frame.header.version == MpegVersion::Mpeg1;
        let shape = Shape::of(e.info.window);
        let intensity = frame.header.intensity_stereo() && e.channel == 1;
        let part = if mpeg1 {
            Partition::mpeg1(e.info, shape)
        } else {
            Partition::lsf(e.info.scalefac_compress, shape, intensity)
        };
        let mut positions = StereoPositions([None; 39]);
        e.bands = self.bands(shape, mpeg1);
        let reuse = frame.side_info.scalefactor_reuse[usize::from(e.channel)].unwrap_or([false; 4]);
        let mut idx = 0;
        for (group, (&count, &width)) in part.counts.iter().zip(&part.widths).enumerate() {
            for _ in 0..count {
                let band = &mut e.bands[idx];
                let f = &Scale::F;
                let value = b.scope_indexed(f.scalefactor, idx as u32, |b| {
                    b.computed(f.sfb, || (SyntaxValue::UInt(band.band.into()), None));
                    if let Some(w) = band.window {
                        b.computed(f.window, || (SyntaxValue::UInt(w.into()), None));
                    }
                    if mpeg1 && e.granule == 1 && matches!(shape, Shape::Long) && reuse[group] {
                        let original = &previous.ok_or(DecodeError::InvalidFrame)?.bands[idx];
                        band.scalefactor_bits = original.scalefactor_bits.clone();
                        b.computed(f.reused, || {
                            (SyntaxValue::UInt(original.scalefactor.into()), None)
                        });
                        Ok(original.scalefactor)
                    } else if width == 0 {
                        b.computed(f.implicit, || (SyntaxValue::UInt(0), None));
                        Ok(0)
                    } else {
                        let start = budget.pos;
                        let value = budget.read(b, f.value, usize::from(width))? as u8;
                        band.scalefactor_bits = start..budget.pos;
                        Ok::<_, DecodeError>(value)
                    }
                })?;
                band.scalefactor = value;
                if intensity {
                    let legal = if mpeg1 {
                        value < 7
                    } else {
                        width == 0 || value < (1u8 << width) - 1
                    };
                    positions.0[idx] = legal.then_some(value);
                }
                idx += 1;
            }
        }
        // No scale is transmitted for the final band of each window.
        // Intensity panning extends the preceding position into that band.
        let last = e.bands.len() - idx;
        for i in idx..e.bands.len() {
            positions.0[i] = positions.0[i - last];
        }
        for band in &mut e.bands {
            band.gain = gain(e.info, part.preflag, band);
        }
        Ok(positions)
    }
}

fn gain(info: GranuleChannel, preflag: bool, band: &BandEvidence) -> f32 {
    const PRE: [i32; 22] = [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 3, 2, 0,
    ];
    let sub = match (info.window, band.window) {
        (Window::Switched { subblock_gain, .. }, Some(w)) => {
            i32::from(subblock_gain[usize::from(w)])
        }
        _ => 0,
    };
    let pre = if preflag && band.window.is_none() {
        PRE[usize::from(band.band)]
    } else {
        0
    };
    let scale = (i32::from(band.scalefactor) + pre) * (if info.scalefac_scale { 4 } else { 2 });
    let exponent = i32::from(info.global_gain) - 210 - 8 * sub - scale;
    (exponent as f32 * 0.25).exp2()
}

pub(super) fn requantize(values: &[i16; 576], e: &ChannelEvidence) -> [f64; 576] {
    let mut out = [0.0; 576];
    for band in &e.bands {
        for i in band.lines.clone() {
            let n = f64::from(values[i]);
            if n != 0.0 {
                out[i] = n * n.abs().cbrt() * f64::from(band.gain);
            }
        }
    }
    out
}

fn pan(position: u8, mpeg1: bool, intensity_scale: bool) -> (f64, f64) {
    if mpeg1 {
        let (s, c) = (PI * f64::from(position) / 12.0).sin_cos();
        (s / (s + c), c / (s + c))
    } else {
        let step = if intensity_scale { -0.5 } else { -0.25 };
        let ratio = (step * f64::from(position.div_ceil(2))).exp2();
        if position.is_multiple_of(2) {
            (1.0, ratio)
        } else {
            (ratio, 1.0)
        }
    }
}

pub(super) fn stereo(
    frame: &Mp3Frame,
    channels: &mut [ChannelEvidence],
    spectral: &mut [[f64; 576]],
    positions: &StereoPositions,
) -> Result<(), DecodeError> {
    let ms = frame.header.mid_side_stereo();
    let intensity = frame.header.intensity_stereo();
    if !ms && !intensity {
        return Ok(());
    }
    let [left, right] = spectral else {
        return Err(DecodeError::InvalidFrame);
    };
    let [l, r] = channels else {
        return Err(DecodeError::InvalidFrame);
    };
    // ISO/IEC 11172-3 §2.4.3.4.9 requires synchronous window
    // switching for MS. Start and stop windows have the same band count.
    let block = |window| match window {
        Window::Long { .. } => None,
        Window::Switched { block_type, .. } => Some(block_type),
    };
    if l.bands.len() != r.bands.len() || (ms && block(l.info.window) != block(r.info.window)) {
        return Err(DecodeError::StereoWindows { granule: l.granule });
    }
    // Walk down from Nyquist so the first nonzero right-channel band
    // independently terminates intensity for each short window.
    let mut active = [intensity; 4];
    let mpeg1 = frame.header.version == MpegVersion::Mpeg1;
    let scale = r.info.scalefac_compress & 1 != 0;
    for (idx, (a, b)) in l.bands.iter_mut().zip(&mut r.bands).enumerate().rev() {
        let lane = usize::from(b.window.unwrap_or(3));
        if right[b.lines.clone()].iter().any(|&x| x != 0.0) {
            active[lane] = false;
            active[3] = false;
        }
        if let Some(pos) = positions.0[idx].filter(|_| active[lane]) {
            a.intensity = true;
            b.intensity = true;
            let (ls, rs) = pan(pos, mpeg1, scale);
            for i in b.lines.clone() {
                right[i] = left[i] * rs;
                left[i] *= ls;
            }
        } else if ms {
            a.mid_side = true;
            b.mid_side = true;
            for i in b.lines.clone() {
                let (m, s) = (left[i], right[i]);
                left[i] = (m + s) * FRAC_1_SQRT_2;
                right[i] = (m - s) * FRAC_1_SQRT_2;
            }
        }
    }
    Ok(())
}
