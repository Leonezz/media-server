//! SBR frequency grids and patch construction. ISO/IEC 14496-3
//! §§4.6.18.3.2, 4.6.18.6.3 and ISO/IEC 23003-3 §§7.5.1.2, 7.5.5.2.
//! Envelope and noise syntax need the frequency tables even in the
//! absence of a synthesis path. Derive each transposition plan from that grid.

use super::{BsHeaderExtra1, BsHeaderExtra2, SbrHeader};
use std::{ops::Range, sync::Arc};

const QMF_BANDS: u8 = 64;
const STOP_INTERVALS: usize = 13;
const MAX_NOISE_BANDS: usize = 5;
const MAX_HARMONIC_ORDER: u8 = 4;
// Figure 16 permits two further multiples of k_x by repeating bands.
const QUAD_HARMONIC_LIMIT: u8 = 6;

/// Each table contains both outer boundaries, in increasing QMF band order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbrFrequencies {
    // Resolve both patch plans once with the original clock and mode.
    // A failed transposition plan must not discard the syntax tables.
    patches: Result<Arc<[Range<usize>]>, PatchError>,
    harmonic: Option<HarmonicBorders>,
    master: Vec<u8>,
    crossover: usize,
    low: Vec<u8>,
    noise: Vec<u8>,
}

impl SbrFrequencies {
    /// All master borders, including the ones below the selected crossover.
    pub fn master(&self) -> &[u8] {
        &self.master
    }

    pub fn grid(&self, high: bool) -> &[u8] {
        if high {
            &self.master[self.crossover..]
        } else {
            &self.low
        }
    }

    pub fn noise_borders(&self) -> &[u8] {
        &self.noise
    }
}

/// Complete QMF band partition for harmonic transposition, ordered
/// from the first generated subband to the exclusive synthesis limit.
/// The first three intervals use orders two, three and four. In 4:1
/// mode any further intervals reuse the highest harmonic patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarmonicBorders {
    edges: [u8; QUAD_HARMONIC_LIMIT as usize],
    len: u8,
}

impl HarmonicBorders {
    // ISO/IEC 23003-3:2020 §§7.5.3.2, 7.5.4.1, 7.5.5.5 and Figures 7, 16.
    // For each multiple of k_x, prefer a low-resolution boundary within
    // three subbands. Otherwise take the last high border at or below it.
    fn derive(mode: BandMode, low: &[u8], high: &[u8]) -> Option<Self> {
        let limit = match mode {
            BandMode::Aac => return None,
            BandMode::Usac => MAX_HARMONIC_ORDER,
            BandMode::Usac4To1 => QUAD_HARMONIC_LIMIT,
        };
        let start = low[0];
        let end = low[low.len() - 1];
        let mut edges = [0; QUAD_HARMONIC_LIMIT as usize];
        edges[0] = start;
        for multiple in 2..=limit {
            let target = multiple * start;
            let i = usize::from(multiple - 1);
            if target >= end {
                edges[i] = end;
                // Every repeated run needs a source of matching QMF parity.
                if multiple > MAX_HARMONIC_ORDER && edges[3] - edges[2] < 2 {
                    return None;
                }
                return Some(Self {
                    edges,
                    len: multiple,
                });
            }
            let nearest = low[low.partition_point(|&x| x <= target) - 1];
            let edge = if target - nearest <= 3 {
                nearest
            } else {
                high[high.partition_point(|&x| x <= target) - 1]
            };
            if edge <= edges[i - 1] {
                return None;
            }
            edges[i] = edge;
        }
        None
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.edges[..usize::from(self.len)]
    }
}

/// Transposition actually selected for this channel. Each plan supplies
/// the patch borders for its own limiter, including a coupled element's
/// shared selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SbrPatches {
    /// Contiguous source runs in ascending target order.
    Conventional(Arc<[Range<usize>]>),
    /// QMF borders of the successive harmonic orders, including both
    /// endpoints. The pitch is absent when no cross products were coded.
    Harmonic {
        borders: HarmonicBorders,
        pitch_in_bins: Option<u8>,
    },
}

/// Fully prepared SBR synthesis bands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbrBands {
    frequencies: Arc<SbrFrequencies>,
    limiter: Vec<u8>,
    patches: SbrPatches,
}

impl SbrHeader {
    /// Derive the same tables for configuration checks and in-band updates.
    /// Single-rate SBR downsamples only at synthesis.
    pub fn frequency_bands(&self, core_rate: u32) -> Option<SbrBands> {
        self.validate().ok()?;
        let rate = core_rate.checked_mul(2)?;
        let frequencies = BandMode::Aac.derive(rate, self.band_parameters()).ok()?;
        Arc::new(frequencies).synthesis_bands(self.extra2)
    }

    pub(crate) fn band_parameters(&self) -> BandParameters {
        BandParameters {
            start: self.bs_start_freq,
            stop: self.bs_stop_freq,
            crossover: self.bs_xover_band,
            extra1: self.extra1.unwrap_or_default(),
        }
    }
}

impl SbrFrequencies {
    /// Only a known resource limit makes a syntactically decoded AU
    /// unsupported. Invalid geometry is reported by the rendering path.
    pub(crate) fn patch_limit(&self) -> Option<usize> {
        match self.patches {
            Err(PatchError::Limit { limit }) => Some(limit),
            Ok(_) | Err(PatchError::Layout) => None,
        }
    }

    pub(crate) fn synthesis_bands(
        self: &Arc<Self>,
        extra2: Option<BsHeaderExtra2>,
    ) -> Option<SbrBands> {
        let patches = self.patches.as_ref().ok()?;
        let mut borders = vec![self.low[0]];
        for patch in patches.iter() {
            borders.push(borders[borders.len() - 1] + patch.len() as u8);
        }
        Some(SbrBands {
            frequencies: Arc::clone(self),
            limiter: limiter(&self.low, &borders, extra2),
            patches: SbrPatches::Conventional(Arc::clone(patches)),
        })
    }

    pub(crate) fn harmonic_borders(&self) -> Option<HarmonicBorders> {
        self.harmonic
    }

    #[cfg(feature = "decode")]
    pub(crate) fn harmonic_bands(
        self: &Arc<Self>,
        extra2: Option<BsHeaderExtra2>,
        pitch_in_bins: Option<u8>,
    ) -> Option<SbrBands> {
        let borders = self.harmonic_borders()?;
        Some(SbrBands {
            frequencies: Arc::clone(self),
            limiter: limiter(&self.low, borders.as_slice(), extra2),
            patches: SbrPatches::Harmonic {
                borders,
                pitch_in_bins,
            },
        })
    }
}

impl SbrBands {
    pub fn frequencies(&self) -> &SbrFrequencies {
        &self.frequencies
    }
    pub fn limiter_borders(&self) -> &[u8] {
        &self.limiter
    }
    pub fn patches(&self) -> &SbrPatches {
        &self.patches
    }

    /// Region reconstructed from lower frequencies.
    pub fn range(&self) -> std::ops::Range<usize> {
        let high = self.frequencies.grid(true);
        high[0] as usize..high[high.len() - 1] as usize
    }
}

/// The two header grammars give the crossover different widths and
/// locations. Only their decoded parameters are common.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BandParameters {
    pub start: u8,
    pub stop: u8,
    pub crossover: u8,
    pub extra1: BsHeaderExtra1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BandMode {
    Aac,
    Usac,
    Usac4To1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BandError {
    Start,
    Range,
    Master,
    Crossover,
    Noise,
}

// Table 115 maps the start-frequency offsets. In particular, the 40 kHz
// interval differs from the core transform's Table 84.
fn mapped_rate(hz: u32) -> u32 {
    match hz {
        92_017.. => 96_000,
        75_132.. => 88_200,
        55_426.. => 64_000,
        46_009.. => 48_000,
        42_000.. => 44_100,
        35_777.. => 40_000,
        27_713.. => 32_000,
        23_004.. => 24_000,
        18_783.. => 22_050,
        _ => 16_000,
    }
}

fn base_frequency(rate: u32) -> u32 {
    match rate {
        ..32_000 => 3000,
        32_000..64_000 => 4000,
        _ => 5000,
    }
}

impl BandMode {
    // Conventional transposition budget. In 4:1 mode, six patches
    // are needed even for a 48 kHz default-scale grid from 9 to 42
    // (FDK AAC 2.0.3 resetLppTransposer). Keep the regular AAC limit.
    fn max_patches(self) -> usize {
        match self {
            Self::Usac4To1 => 6,
            Self::Aac | Self::Usac => 5,
        }
    }

    // §7.5.1.6 changes the analysis filterbank for 8:3, but not the
    // MPEG-4 SBR crossover constraint. Only §7.5.5.2 lowers k_x to 16.
    fn max_crossover(self) -> u8 {
        match self {
            Self::Usac4To1 => 16,
            Self::Aac | Self::Usac => 32,
        }
    }

    fn range(self, output_rate: u32, p: &BandParameters) -> Result<(u8, u8), BandError> {
        let quad = self == Self::Usac4To1;
        let rate = if quad { output_rate / 2 } else { output_rate };
        if rate == 0 || p.start > 15 || p.stop > 15 {
            return Err(BandError::Range);
        }
        let mapped = if self == Self::Aac {
            rate
        } else {
            mapped_rate(rate)
        };
        let offset = match mapped {
            16000 => [-8, -7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7],
            22050 => [-5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13],
            24000 => [-5, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
            32000 => [-6, -4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
            40000 if self != Self::Aac => [-1, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 13, 15, 17, 19],
            44100 | 48000 | 64000 => [-4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20],
            88200 | 96000 => [-2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20, 24],
            _ => return Err(BandError::Range),
        };

        // §7.5.5.2 halves both the reference frequency and QMF count
        // in the boundary formulae. The stop vector uses the actual rate.
        let units = if quad { 64 } else { 128 };
        let start = (units * base_frequency(mapped) + mapped / 2) / mapped;
        let k0 = u8::try_from(start as i32 + offset[usize::from(p.start)])
            .map_err(|_| BandError::Range)?;
        let k2 = match p.stop {
            14 => (2 * k0).min(QMF_BANDS),
            15 => (3 * k0).min(QMF_BANDS),
            n => {
                let stop = ((2 * units * base_frequency(rate) + rate / 2) / rate)
                    .min(u32::from(QMF_BANDS)) as u8;
                if stop == 0 {
                    return Err(BandError::Range);
                }
                stop + geometric(stop, QMF_BANDS, STOP_INTERVALS)[..usize::from(n)]
                    .iter()
                    .sum::<u8>()
            }
        };
        let max_span = match (quad, mapped) {
            (true, _) => 56,
            (false, ..=40_000) => 48,
            (false, 44_100) => 35,
            _ => 32,
        };
        if k0 >= k2 || k2 - k0 > max_span {
            return Err(BandError::Range);
        }
        Ok((k0, k2))
    }

    pub(crate) fn derive(
        self,
        output_rate: u32,
        p: BandParameters,
    ) -> Result<SbrFrequencies, BandError> {
        let (k0, k2) = self.range(output_rate, &p)?;
        // No choice of crossover can undo an excessive lower border.
        if k0 > self.max_crossover() {
            return Err(BandError::Start);
        }
        let scale = p.extra1.bs_freq_scale;
        if scale > 3 {
            return Err(BandError::Master);
        }
        let alter = p.extra1.bs_alter_scale;
        let quad = self == Self::Usac4To1;
        let steps = if scale == 0 {
            linear(k2 - k0, alter)
        } else {
            // Figure 12 caps logarithmic density at the largest even
            // number of bands no greater than the lower border.
            let bands = 14 - 2 * scale;
            let density = if quad { bands.min(k0 & !1) } else { bands };
            logarithmic(k0, k2, density, alter)
        }
        .ok_or(BandError::Master)?;
        if quad && steps.last().is_none_or(|&step| step + 2 > k0) {
            return Err(BandError::Master);
        }
        let mut master = Vec::with_capacity(steps.len() + 1);
        master.push(k0);
        let mut edge = k0;
        for step in steps {
            if step == 0 {
                return Err(BandError::Master);
            }
            edge += step;
            master.push(edge);
        }
        let crossover = usize::from(p.crossover);
        let high = master
            .get(crossover..)
            .filter(|h| h.len() >= 2)
            .ok_or(BandError::Crossover)?;
        let kx = high[0];
        if kx > self.max_crossover() {
            return Err(BandError::Crossover);
        }
        let mut low = vec![kx];
        low.extend(high.iter().skip(1 + high.len() % 2).step_by(2));
        let density = p.extra1.bs_noise_bands;
        if density > 3 {
            return Err(BandError::Noise);
        }
        let nq = (f64::from(density) * octaves(kx, k2)).round().max(1.) as usize;
        if nq > MAX_NOISE_BANDS || nq >= low.len() {
            return Err(BandError::Noise);
        }
        let mut noise = vec![kx];
        let mut i = 0;
        for remaining in (1..=nq).rev() {
            i += (low.len() - 1 - i) / remaining;
            noise.push(low[i]);
        }
        Ok(SbrFrequencies {
            patches: patches(&master, kx, output_rate, self),
            harmonic: HarmonicBorders::derive(self, &low, high),
            master,
            crossover,
            low,
            noise,
        })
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

fn logarithmic(k0: u8, k2: u8, per_octave: u8, alter: bool) -> Option<Vec<u8>> {
    let k1 = if f64::from(k2) > 2.2449 * f64::from(k0) {
        2 * k0
    } else {
        k2
    };
    let per_octave = f64::from(per_octave);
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PatchError {
    Layout,
    Limit { limit: usize },
}

fn patches(
    master: &[u8],
    kx: u8,
    rate: u32,
    mode: BandMode,
) -> Result<Arc<[Range<usize>]>, PatchError> {
    let k0 = master[0];
    let end = master[master.len() - 1];
    let limit = mode.max_patches();
    let goal = ((2_048_000 + rate / 2) / rate).min(u32::from(end)) as u8;
    let mut target = master.partition_point(|&b| b < goal);
    let mut output = Vec::new();
    let mut dest = kx;
    let mut ceiling = k0;
    while dest < end {
        let &border = master[..=target]
            .iter()
            .rev()
            .find(|&&k| k + ((k + k0) & 1) < k0 + ceiling)
            .ok_or(PatchError::Layout)?;
        let len = border.saturating_sub(dest);
        let odd = (border + k0) & 1;
        if len > 0 {
            let high = (k0 - odd) as usize;
            output.push(high.checked_sub(len as usize).ok_or(PatchError::Layout)?..high);
            // A final run shorter than three subbands is dropped below.
            if output.len() > limit + 1 {
                return Err(PatchError::Limit { limit });
            }
            dest = border;
        } else if ceiling == kx && target == master.len() - 1 {
            return Err(PatchError::Layout);
        }
        let retry = len == 0 && ceiling != kx;
        ceiling = if len > 0 { border } else { kx };
        if master[target] - border < 3 {
            target = master.len() - 1;
        } else if len == 0 && !retry {
            return Err(PatchError::Layout);
        }
    }
    if output.len() > 1 && output.last().is_some_and(|p| p.len() < 3) {
        output.pop();
    }
    if output.len() > limit {
        return Err(PatchError::Limit { limit });
    }
    Ok(output.into())
}

fn limiter(low: &[u8], borders: &[u8], extra2: Option<BsHeaderExtra2>) -> Vec<u8> {
    let density = extra2.map_or(2, |s| s.bs_limiter_bands);
    if density == 0 {
        return vec![low[0], low[low.len() - 1]];
    }
    let per_octave = [0., 1.2, 2., 3.][density as usize];
    let mut candidates = low.to_vec();
    candidates.extend_from_slice(&borders[1..borders.len() - 1]);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn params(start: u8, stop: u8) -> BandParameters {
        BandParameters {
            start,
            stop,
            crossover: 0,
            extra1: BsHeaderExtra1::default(),
        }
    }

    #[test]
    fn usac_uses_the_40_khz_offset_row_and_an_unmapped_stop_minimum() {
        // Table 115 chooses the start row. With stop_freq=0 the upper
        // border is NINT(8000 * 128 / actual_rate).
        for (rate, range) in [
            (35_776, (10, 29)),
            (35_777, (12, 29)),
            (38_400, (12, 27)),
            (40_000, (12, 26)),
            (41_999, (12, 24)),
            (42_000, (8, 24)),
        ] {
            assert_eq!(
                BandMode::Usac.range(rate, &params(0, 0)),
                Ok(range),
                "{rate}"
            );
        }
        assert_eq!(
            BandMode::Aac.range(40_000, &params(0, 0)),
            Err(BandError::Range)
        );
    }

    #[test]
    fn harmonic_coverage_and_limiter_follow_the_selected_grid() {
        let mode = BandMode::Usac;
        for (start, stop, expected) in [
            (4, 1, &[12, 23][..]),
            (5, 5, &[13, 26, 32]),
            (5, 9, &[13, 26, 37, 45]),
            // At 2*k_x=34 the preceding low edge is 30. Use high edge 32.
            (9, 6, &[17, 32, 35]),
        ] {
            let grid = mode.derive(48_000, params(start, stop)).unwrap();
            let borders = grid.harmonic_borders().unwrap();
            assert_eq!(borders.as_slice(), expected);
            let selected = limiter(&grid.low, borders.as_slice(), None);
            assert!(expected.iter().all(|b| selected.contains(b)));
        }
        let wide = mode.derive(32_000, params(1, 8)).unwrap();
        assert_eq!(wide.low[0], 12);
        assert_eq!(wide.low.last(), Some(&49));
        assert!(wide.harmonic_borders().is_none());
    }

    #[test]
    fn quad_rate_includes_the_repeated_intervals_in_the_limiter() {
        let grid = BandMode::Usac4To1.derive(88_200, params(9, 13)).unwrap();
        let borders = grid.harmonic_borders().unwrap();
        assert_eq!(borders.as_slice(), &[12, 24, 35, 48, 58, 64]);
        for density in 0..=3 {
            let extra = BsHeaderExtra2 {
                bs_limiter_bands: density,
                bs_limiter_gains: 2,
                bs_interpol_freq: true,
                bs_smoothing_mode: true,
            };
            let chosen = limiter(&grid.low, borders.as_slice(), Some(extra));
            if density == 0 {
                assert_eq!(chosen, [12, 64]);
            } else {
                assert!(borders.as_slice().iter().all(|b| chosen.contains(b)));
                assert!(chosen.windows(2).all(|w| w[0] < w[1]));
            }
        }
        let wide = BandMode::Usac4To1.derive(88_200, params(6, 12)).unwrap();
        assert_eq!((wide.low[0], wide.low.last().copied()), (9, Some(56)));
        assert!(wide.harmonic_borders().is_none());
    }

    #[test]
    fn six_conventional_patches_fit_only_the_quad_rate_budget() {
        let quad = BandMode::Usac4To1;
        let grid = quad.derive(48_000, params(5, 9)).unwrap();
        for mode in [BandMode::Aac, BandMode::Usac] {
            assert_eq!(
                patches(grid.master(), 9, 48_000, mode),
                Err(PatchError::Limit { limit: 5 })
            );
        }
        assert_eq!(grid.patch_limit(), None);
        let bands = Arc::new(grid).synthesis_bands(None).unwrap();
        assert_eq!(bands.range(), 9..42);
        let SbrPatches::Conventional(patches) = bands.patches() else {
            panic!()
        };
        assert_eq!(&**patches, &[1..8, 2..8, 4..9, 1..8, 4..8, 4..8]);
        // Syntax remains inspectable even if the renderer would need seven.
        let wider = quad.derive(48_000, params(7, 13)).unwrap();
        assert_eq!(wider.grid(true).last(), Some(&64));
        assert_eq!(wider.patch_limit(), Some(6));
        assert!(Arc::new(wider).synthesis_bands(None).is_none());
    }

    #[test]
    fn distinguish_an_unreachable_border_from_a_discarded_short_patch() {
        assert_eq!(
            patches(&[4, 8], 4, 48_000, BandMode::Usac),
            Err(PatchError::Layout)
        );
        // Six runs of two bins. Drop the last one before enforcing the limit.
        let runs = patches(&[4, 6, 8, 10, 12, 14, 16], 4, 48_000, BandMode::Usac).unwrap();
        assert_eq!(runs.len(), 5);
    }

    #[test]
    fn quad_rate_checks_the_selected_crossover_and_the_largest_step() {
        let quad = BandMode::Usac4To1;
        assert_eq!(quad.derive(48_000, params(15, 14)), Err(BandError::Start));
        let mut p = params(10, 11);
        p.extra1 = BsHeaderExtra1 {
            bs_freq_scale: 3,
            bs_alter_scale: true,
            bs_noise_bands: 1,
        };
        p.crossover = 3; // Master borders start at 14, 15, 16, 18.
        assert_eq!(quad.derive(48_000, p), Err(BandError::Crossover));
        // A valid k0=3 with linear two-bin steps violates step <= k0 - 2.
        let mut p = params(0, 14);
        p.extra1 = BsHeaderExtra1 {
            bs_freq_scale: 0,
            bs_alter_scale: true,
            bs_noise_bands: 1,
        };
        assert_eq!(quad.range(48_000, &p), Ok((3, 6)));
        assert_eq!(quad.derive(48_000, p), Err(BandError::Master));
        assert_eq!(quad.range(48_000, &params(0, 13)), Err(BandError::Range));
    }
}
