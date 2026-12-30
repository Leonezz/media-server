//! Frequency-domain reconstruction (ISO/IEC 23003-3:2020 §§7.1–4,
//! 7.7–8). The parser has already deinterleaved and zero-extended each
//! transform. Only scalefactors and noise are walked in group/band order.
use super::{
    DecodeError, Previous, SynthesisWindow, WindowSequence, Windowing, filterbank::WindowSlope,
};
use crate::{
    decode::{spectral::inverse_power, tns},
    mpeg4_configuration::audio_specific_config::sampling_frequency_index::KnownFrequencyIndex,
    transform::window_groups,
    usac_frame::{
        BandTable, FacData, FdChannel, IcsInfo, NoiseFilling, Side, SpectralWindow, Spectrum,
        StereoTools, TnsData, TnsPlacement,
    },
};
use std::ops::Range;

/// §7.2.4. One continuous sign sequence per core channel, including
/// independent access units within the same decoding run.
#[derive(Clone, Copy)]
pub(super) struct Noise(u32);

impl Noise {
    pub(super) fn initial(side: Side) -> Self {
        match side {
            Side::First => Self(0x3039),
            Side::Second => Self(0x10932),
        }
    }

    pub(super) fn sample(&mut self, amplitude: f32) -> f32 {
        self.0 = self.0.wrapping_mul(69069).wrapping_add(5);
        if self.0 & 0x10000 != 0 {
            -amplitude
        } else {
            amplitude
        }
    }
}

struct Filling {
    amplitude: f32,
    offset: i16,
}

impl From<NoiseFilling> for Filling {
    fn from(data: NoiseFilling) -> Self {
        if data.noise_level == 0 {
            Self {
                amplitude: 0.,
                offset: 0,
            }
        } else {
            Self {
                amplitude: ((f32::from(data.noise_level) - 14.) / 3.).exp2(),
                offset: i16::from(data.noise_offset) - 16,
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Bands {
    starts: &'static [usize],
    lines: usize,
    tns_limit: usize,
}

impl Bands {
    fn new(table: BandTable, short: bool) -> Self {
        // Table 136 differs from the general audio limits below 32 kHz.
        use KnownFrequencyIndex::*;
        let (long_limit, short_limit) = match table.rate() {
            F96000 | F88200 => (31, 9),
            F64000 => (34, 10),
            F48000 => (40, 14),
            F44100 => (42, 14),
            F32000 => (51, 14),
            F24000 | F22050 => (47, 15),
            F16000 | F12000 | F11025 => (43, 15),
            F8000 | F7350 => (40, 15),
        };
        Self {
            starts: table.starts(short),
            lines: table.lines(short),
            tns_limit: if short { short_limit } else { long_limit },
        }
    }

    fn offset(self, band: usize) -> usize {
        self.starts.get(band).copied().unwrap_or(self.lines)
    }

    fn range(self, window: usize, band: usize) -> Range<usize> {
        let base = window * self.lines;
        base + self.starts[band]..base + self.offset(band + 1)
    }
}

pub(super) struct Channel<'a> {
    pub previous: Previous<'a>,
    pub info: IcsInfo,
    pub global_gain: u8,
    pub quantized: &'a [SpectralWindow],
    pub fac: Option<&'a FacData>,
    pub values: Vec<f32>,
    pub noise: Noise,
    bands: Bands,
    tns: Option<&'a TnsData>,
}

impl<'a> Channel<'a> {
    /// The MDST uses the coded sequence, including the implied STOP_START.
    /// Recovery of a discontinuous overlap happens only at synthesis.
    pub(super) fn coded_windowing(&self) -> Windowing {
        let switched = match self.previous {
            Previous::Lpd(_) => true,
            Previous::Fd(previous) => previous.is_some_and(|p| {
                Windowing::Standard(p.info.window_sequence).right_slope() == WindowSlope::Short
            }),
        };
        if switched && self.info.window_sequence == WindowSequence::LongStart {
            Windowing::StopStart
        } else {
            Windowing::Standard(self.info.window_sequence)
        }
    }

    /// ISO/IEC 23003-3:2020 Table 138 specifies matching slopes.
    /// ISO/IEC 23003-7:2022 §4.3.4.2.2 also requires decoding other
    /// transitions. Match both halves to the shorter slope and use
    /// the shape of the block supplying it. Never lengthen a short
    /// tail: it may already contain the inner eight-short overlaps.
    pub(super) fn synthesis_window(&self) -> SynthesisWindow {
        let mut sequence = self.coded_windowing();
        let left_shape = match self.previous {
            Previous::Fd(None) => self.info.window_shape,
            // The LPD transition replaces the whole left half after the
            // symmetric transform. Its evidence has no FD overlap.
            Previous::Lpd(_) => super::TransformShape::Sine,
            Previous::Fd(Some(previous)) => {
                let last = Windowing::Standard(previous.info.window_sequence);
                match (last.right_slope(), sequence.left_slope()) {
                    (WindowSlope::Long, WindowSlope::Short) => self.info.window_shape,
                    (WindowSlope::Short, WindowSlope::Long) => {
                        // LONG_START following a short tail already selected STOP_START.
                        sequence = Windowing::Standard(WindowSequence::LongStop);
                        previous.info.window_shape
                    }
                    _ => previous.info.window_shape,
                }
            }
        };
        SynthesisWindow {
            sequence,
            left_shape,
        }
    }

    pub(super) fn new(
        table: BandTable,
        channel: &'a FdChannel,
        stereo: Option<&'a StereoTools>,
        side: Side,
        previous: Previous<'a>,
        bit: usize,
    ) -> Result<Self, DecodeError> {
        let info = channel
            .ics_info
            .or_else(|| stereo?.window.as_ref().map(|w| w.info(side)))
            .ok_or(DecodeError::MissingHistory { bit })?;
        let tns = match stereo.and_then(|s| s.tns.as_ref()) {
            Some(t) if let TnsPlacement::Shared(data) = &t.placement => Some(data),
            _ => channel.tns_data.as_ref(),
        };
        let Spectrum::Decoded(windows) = &channel.ac_spectral_data.spectrum else {
            return Err(DecodeError::MissingHistory { bit });
        };
        let mut values = Vec::with_capacity(table.core_samples());
        for window in windows {
            values.extend(window.coefficients().map(|q| inverse_power(q as f32)));
        }
        let mut result = Self {
            info,
            global_gain: channel.global_gain,
            quantized: windows,
            fac: channel.fac_data.as_ref(),
            values,
            bands: Bands::new(table, info.is_short()),
            previous,
            noise: previous.noise().unwrap_or_else(|| Noise::initial(side)),
            tns,
        };
        result.scale(channel);
        Ok(result)
    }

    fn scale(&mut self, channel: &FdChannel) {
        let fill = channel.noise_filling.map(Filling::from);
        // Table 114: 160/20 lines for 1024/128 and 120/15 for 768/96.
        let threshold = self.bands.lines * 5 / 32;
        let mut scale = i16::from(channel.global_gain);
        let mut deltas = std::iter::once(0).chain(
            channel
                .scale_factor_data
                .groups
                .iter()
                .flat_map(|g| g.hcod_sf.iter().copied()),
        );
        for windows in window_groups(self.info.scale_factor_grouping) {
            for band in 0..usize::from(self.info.max_sfb) {
                scale += deltas
                    .next()
                    .expect("one validated scalefactor per grouped band");
                let fill = fill
                    .as_ref()
                    .filter(|_| self.bands.starts[band] >= threshold);
                // The offset applies once to this entire grouped band,
                // without modifying the differential predictor.
                let mut adjusted = scale;
                if let Some(fill) = fill
                    && windows.clone().all(|w| {
                        self.values[self.bands.range(w, band)]
                            .iter()
                            .all(|&v| v == 0.)
                    })
                {
                    adjusted += fill.offset;
                }
                let gain = ((f32::from(adjusted) - 100.) * 0.25).exp2();
                for w in windows.clone() {
                    for value in &mut self.values[self.bands.range(w, band)] {
                        if *value == 0.
                            && let Some(fill) = fill
                        {
                            *value = self.noise.sample(fill.amplitude);
                        }
                        *value *= gain;
                    }
                }
            }
        }
    }

    pub(super) fn filter(&mut self) {
        let Some(tns) = self.tns else { return };
        let limit = usize::from(self.info.max_sfb).min(self.bands.tns_limit);
        let offset = |band: usize| self.bands.offset(band.min(limit));
        for (window, lines) in tns
            .windows
            .iter()
            .zip(self.values.chunks_exact_mut(self.bands.lines))
        {
            let Some(high) = window.coef_res else {
                continue;
            };
            let resolution = 3 + u32::from(high);
            let mut bottom = self.bands.starts.len();
            for filter in &window.filters {
                let top = bottom;
                bottom -= usize::from(filter.length);
                let Some(data) = &filter.coefficients else {
                    continue;
                };
                let width = resolution - u32::from(data.coef_compress);
                let mut taps = [0.; 15]; // Table 135
                let taps = &mut taps[..data.coef.len()];
                for (&raw, tap) in data.coef.iter().zip(taps.iter_mut()) {
                    let shift = u8::BITS - width;
                    let signed = ((raw << shift) as i8) >> shift;
                    *tap = tns::reflection(i64::from(signed), resolution);
                }
                tns::synthesize(
                    &mut lines[offset(bottom)..offset(top)],
                    data.direction,
                    &tns::lpc(taps),
                );
            }
        }
    }

    pub(super) fn lines(&self) -> usize {
        self.bands.lines
    }

    pub(super) fn band_start(&self, band: u8) -> usize {
        self.bands.offset(band.into())
    }

    pub(super) fn into_last_window(mut self) -> Vec<f32> {
        if self.info.is_short() {
            self.values.split_off(self.values.len() - self.lines())
        } else {
            self.values
        }
    }
}
