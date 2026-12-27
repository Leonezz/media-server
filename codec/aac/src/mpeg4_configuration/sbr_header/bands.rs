//! SBR frequency grids and patch construction. ISO/IEC 14496-3
//! §§4.6.18.3.2, 4.6.18.6.3. Every grid includes both outside borders.

use super::SbrHeader;

/// Validated SBR grids for a particular header and core clock. All band
/// tables contain both outer boundaries, in increasing QMF frequency order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbrBands {
    high: Vec<u8>,
    low: Vec<u8>,
    noise: Vec<u8>,
    limiter: Vec<u8>,
    /// Contiguous source runs, in ascending target frequency.
    patches: Vec<std::ops::Range<usize>>,
}

impl SbrHeader {
    /// Derive the same tables for configuration checks and in-band updates.
    /// Single-rate SBR downsamples only at synthesis.
    pub fn frequency_bands(&self, core_rate: u32) -> Option<SbrBands> {
        let h = self;
        let rate = core_rate.checked_mul(2)?;
        // A caller can also construct or modify a header directly. Check
        // representability before indexing any table or computing its width.
        if h.bs_start_freq > 15
            || h.bs_stop_freq > 15
            || h.bs_xover_band > 7
            || h.bs_reserved > 3
            || h.extra1
                .is_some_and(|v| v.bs_freq_scale > 3 || v.bs_noise_bands > 3)
            || h.extra2
                .is_some_and(|v| v.bs_limiter_bands > 3 || v.bs_limiter_gains > 3)
        {
            return None;
        }
        let offset = match rate {
            16000 => [-8, -7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7],
            22050 => [-5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13],
            24000 => [-5, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
            32000 => [-6, -4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
            44100 | 48000 | 64000 => [-4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20],
            88200 | 96000 => [-2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20, 24],
            _ => return None,
        };
        let base = match rate {
            ..32000 => 3000,
            32000..64000 => 4000,
            _ => 5000,
        };
        let start = (128 * base + rate / 2) / rate;
        let k0 = (start as i32 + offset[h.bs_start_freq as usize]) as u8;
        let stop = ((256 * base + rate / 2) / rate) as u8;
        let k2 = match h.bs_stop_freq {
            14 => (2 * k0).min(64),
            15 => (3 * k0).min(64),
            n => stop + geometric(stop, 64, 13)[..n as usize].iter().sum::<u8>(),
        };
        let max_span = match rate {
            ..=32000 => 48,
            44100 => 35,
            _ => 32,
        };
        if k0 >= k2 || k2 - k0 > max_span {
            return None;
        }
        let scale = h.extra1.map_or(2, |s| s.bs_freq_scale);
        let alter = h.extra1.is_none_or(|s| s.bs_alter_scale);
        let steps = if scale == 0 {
            linear(k2 - k0, alter)?
        } else {
            logarithmic(k0, k2, scale, alter)?
        };
        let mut master = vec![k0];
        for step in steps {
            if step == 0 {
                return None;
            }
            master.push(master.last()? + step);
        }
        let high = master.get(h.bs_xover_band as usize..)?.to_vec();
        let kx = *high.first()?;
        if high.len() < 2 || kx > 32 {
            return None;
        }
        let mut low = vec![kx];
        low.extend(high.iter().skip(1 + high.len() % 2).step_by(2));
        let density = h.extra1.map_or(2, |s| s.bs_noise_bands);
        let nq = (f64::from(density) * octaves(kx, k2)).round().max(1.) as usize;
        if nq > 5 || nq >= low.len() {
            return None;
        }
        let mut noise = vec![kx];
        let mut i = 0;
        for remaining in (1..=nq).rev() {
            i += (low.len() - 1 - i) / remaining;
            noise.push(low[i]);
        }
        let patches = patches(&master, kx, rate)?;
        let limiter = limiter(&low, &patches, h.extra2.map_or(2, |s| s.bs_limiter_bands));
        Some(SbrBands {
            high,
            low,
            noise,
            limiter,
            patches,
        })
    }
}

impl SbrBands {
    /// Borders of an envelope at the selected frequency resolution.
    pub fn grid(&self, high: bool) -> &[u8] {
        if high { &self.high } else { &self.low }
    }

    pub fn noise_borders(&self) -> &[u8] {
        &self.noise
    }
    pub fn limiter_borders(&self) -> &[u8] {
        &self.limiter
    }
    /// Contiguous source runs in ascending target order.
    pub fn patches(&self) -> &[std::ops::Range<usize>] {
        &self.patches
    }

    /// Region reconstructed from lower frequencies.
    pub fn range(&self) -> std::ops::Range<usize> {
        self.high[0] as usize..self.high[self.high.len() - 1] as usize
    }
}

fn octaves(from: u8, to: u8) -> f64 {
    (f64::from(to) / f64::from(from)).log2()
}

fn geometric(start: u8, end: u8, count: usize) -> Vec<u8> {
    let ratio = f64::from(end) / f64::from(start);
    let mut prev = start;
    let mut widths = Vec::with_capacity(count);
    for i in 1..=count {
        let next = (f64::from(start) * ratio.powf(i as f64 / count as f64)).round() as u8;
        widths.push(next - prev);
        prev = next;
    }
    widths.sort_unstable();
    widths
}

fn linear(span: u8, alter: bool) -> Option<Vec<u8>> {
    let step = 1 + u8::from(alter);
    let n = if alter {
        2 * ((span + 2) / 4)
    } else {
        2 * (span / 2)
    };
    let mut widths = vec![step; n as usize];
    if widths.is_empty() {
        return None;
    }
    // If rounding undershot the border, widen the last interval. An
    // overshoot instead shortens the first one or two intervals.
    if span > n * step {
        *widths.last_mut()? += 1;
    } else {
        widths[..(n * step - span) as usize].fill(step - 1);
    }
    Some(widths)
}

fn logarithmic(k0: u8, k2: u8, scale: u8, alter: bool) -> Option<Vec<u8>> {
    let k1 = if f64::from(k2) > 2.2449 * f64::from(k0) {
        2 * k0
    } else {
        k2
    };
    let per_octave = f64::from(14 - 2 * scale);
    let count = |a, b, warp: f64| 2 * (per_octave * octaves(a, b) / (2. * warp)).round() as usize;
    let mut widths = geometric(k0, k1, count(k0, k1, 1.));
    let last = *widths.last()?;
    if k1 != k2 {
        let mut upper = geometric(k1, k2, count(k1, k2, if alter { 1.3 } else { 1. }));
        let spread = *upper.last()? - upper[0];
        let adjust = last.saturating_sub(upper[0]).min(spread / 2);
        upper[0] += adjust;
        *upper.last_mut()? -= adjust;
        upper.sort_unstable();
        widths.extend(upper);
    }
    Some(widths)
}

fn patches(master: &[u8], kx: u8, rate: u32) -> Option<Vec<std::ops::Range<usize>>> {
    let k0 = master[0];
    let end = *master.last()?;
    let goal = (((2_048_000 + rate / 2) / rate) as u8).min(end);
    let mut target = master.partition_point(|&b| b < goal);
    let mut output = Vec::new();
    let mut dest = kx;
    let mut ceiling = k0;
    while dest < end {
        let &border = master[..=target]
            .iter()
            .rev()
            .find(|&&k| k + ((k + k0) & 1) < k0 + ceiling)?;
        let len = border.saturating_sub(dest);
        let odd = (border + k0) & 1;
        if len > 0 {
            let high = (k0 - odd) as usize;
            output.push(high.checked_sub(len as usize)?..high);
            if output.len() > 6 {
                return None;
            }
            dest = border;
        } else if ceiling == kx && target == master.len() - 1 {
            return None;
        }
        let retry = len == 0 && ceiling != kx;
        ceiling = if len > 0 { border } else { kx };
        if master[target] - border < 3 {
            target = master.len() - 1;
        } else if len == 0 && !retry {
            return None;
        }
    }
    if output.len() > 1 && output.last()?.len() < 3 {
        output.pop();
    }
    (output.len() <= 5).then_some(output)
}

fn limiter(low: &[u8], patches: &[std::ops::Range<usize>], density: u8) -> Vec<u8> {
    if density == 0 {
        return vec![low[0], low[low.len() - 1]];
    }
    let per_octave = [0., 1.2, 2., 3.][density as usize];
    let mut borders = vec![low[0]];
    for patch in patches {
        borders.push(borders[borders.len() - 1] + patch.len() as u8);
    }
    let mut candidates = low.to_vec();
    candidates.extend_from_slice(&borders[1..patches.len()]);
    candidates.sort_unstable();
    candidates.dedup();
    let mut i = 1;
    while i < candidates.len() {
        let (a, b) = (candidates[i - 1], candidates[i]);
        if octaves(a, b) * per_octave >= 0.49 || (borders.contains(&a) && borders.contains(&b)) {
            i += 1;
        } else {
            candidates.remove(if borders.contains(&b) { i - 1 } else { i });
        }
    }
    candidates
}
