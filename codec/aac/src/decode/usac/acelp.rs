//! ISO/IEC 23003-3:2020 §§7.14, 7.16 and 7.17. One continuous ACELP
//! channel. Decoding prepares a new state, never mutating the committed one.
mod bass;
mod excitation;
mod synthesis;

use std::ops::Range;

use super::{AcelpInput, DecodeError, Overlap, UsacConfig, filterbank};
use crate::decode::WindowInput;
use crate::usac_frame::{
    AcelpFrame, CoreMode, LineSpectrum, LpcBoundary, LpcSet, LpdCoding, LpdPrefix, LpdTail,
    PitchLag,
};
use bass::BassFilter;
use excitation::Excitation;
use synthesis::Synthesis;

const SAMPLES: usize = AcelpFrame::SUBFRAME_SAMPLES;
const ORDER: usize = LineSpectrum::ORDER;

#[derive(Clone)]
pub(super) struct State {
    pub bits: Range<usize>,
    last: LineSpectrum,
    excitation: Excitation,
    synthesis: Synthesis,
    bass: BassFilter,
}

#[derive(Clone, Copy)]
pub(super) enum Previous<'a> {
    /// No previous transform at stream start.
    Fd(Option<&'a Overlap>),
    Acelp(&'a State),
}

impl Previous<'_> {
    fn spectrum(self) -> Option<LineSpectrum> {
        match self {
            Self::Acelp(state) => Some(state.last),
            Self::Fd(_) => None,
        }
    }
}

pub(super) struct Output {
    pub state: Box<State>,
    pub pcm: Vec<f32>,
    pub measurements: Option<Measurements>,
}

pub(super) struct Measurements {
    pub input: AcelpInput,
    pub excitation: Vec<f32>,
    pub enhanced: Vec<f32>,
    pub synthesis: Vec<f32>,
}

impl State {
    fn initial(bits: Range<usize>, first: LineSpectrum, overlap: &[f32]) -> Self {
        let mut synthesis = Synthesis::default();
        let residual = synthesis.prime(overlap, &first.lp_filter());
        Self {
            bits,
            last: first,
            excitation: Excitation::new(&residual),
            synthesis,
            bass: BassFilter::new(overlap),
        }
    }
}

fn stability(from: LineSpectrum, to: LineSpectrum) -> f32 {
    const DISTANCE_SCALE: f64 = 400_000.;
    let sum: f64 = from
        .hz()
        .iter()
        .zip(to.hz())
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    (1.25 - sum / DISTANCE_SCALE).clamp(0., 1.) as f32
}

pub(super) fn decode(
    config: &UsacConfig,
    prefix: &LpdPrefix,
    previous: Previous<'_>,
    bits: &Range<usize>,
    channel: usize,
    inputs_back: Option<usize>,
) -> Result<Output, DecodeError> {
    let clock = config.frame_length();
    let n = clock.core_samples() as usize;
    let max_lag = PitchLag::postfilter_limit(config).ok_or(DecodeError::Layout)?;
    let LpdTail::Complete {
        lpc_data,
        transition,
    } = &prefix.tail
    else {
        return Err(DecodeError::Layout);
    };
    let spectra = lpc_data.line_spectra(previous.spectrum());
    let boundary = |set| match spectra.get(set) {
        LpcBoundary::Available(value) => Ok(value),
        LpcBoundary::MissingPrevious => Err(DecodeError::MissingHistory { bit: bits.start }),
        LpcBoundary::Omitted => Err(DecodeError::Layout),
    };
    let first = boundary(LpcSet::Lpc0)?;
    let source = |bits: &Range<usize>, inputs_back| WindowInput {
        bits: bits.clone(),
        inputs_back,
    };
    let (mut state, lead, input) = match (prefix.core_mode_last, previous) {
        (CoreMode::LinearPrediction, Previous::Acelp(prior)) => (
            Box::new(prior.clone()),
            0,
            inputs_back.map(|back| AcelpInput::Prediction(source(&prior.bits, back))),
        ),
        (CoreMode::FrequencyDomain, Previous::Fd(fd)) => {
            let short = fd.is_some_and(|fd| fd.info.is_short());
            let length = n / if short { 16 } else { 8 };
            let mut overlap = fd.map_or_else(
                || vec![0.; n / 2],
                |fd| synthesis::fd_overlap(&fd.half, length),
            );
            if let Some(fac) = transition {
                // The signal state must agree with the validated syntax
                // history before mixing either length of correction.
                if fac.short_fac_flag != short {
                    return Err(DecodeError::Layout);
                }
                synthesis::add_fac(&mut overlap, &fac.fac_data, &first.lp_filter());
            }
            (
                Box::new(State::initial(bits.clone(), first, &overlap)),
                length.div_ceil(SAMPLES),
                inputs_back.map(|back| AcelpInput::Overlap {
                    prior: fd.map(|fd| source(&fd.bits, back)),
                    samples: overlap,
                }),
            )
        }
        _ => return Err(DecodeError::Layout),
    };
    let mut samples = Vec::with_capacity(n);
    let mut pitch = Vec::with_capacity(n / SAMPLES);
    let mut measurements = input.map(|input| Measurements {
        input,
        excitation: Vec::with_capacity(n),
        enhanced: Vec::with_capacity(n),
        synthesis: Vec::new(),
    });
    let ends = [LpcSet::Lpc1, LpcSet::Lpc2, LpcSet::Lpc3, LpcSet::Lpc4];
    if prefix.blocks.len() != ends.len() {
        return Err(DecodeError::Layout);
    }
    for (block, set) in prefix.blocks.iter().zip(ends) {
        let LpdCoding::Acelp(division) = &block.coding else {
            return Err(DecodeError::Layout);
        };
        let end = boundary(set)?;
        let stable = stability(state.last, end);
        let filters = state.last.acelp_filters(end, clock);
        if filters.len() != division.subframes.len() {
            return Err(DecodeError::Layout);
        }
        for (sf, filter) in division.subframes.iter().zip(filters) {
            let lag = sf.pitch_lag().ok_or(DecodeError::Layout)?;
            let innovation = sf
                .innovation(division.mean_energy)
                .ok_or(DecodeError::Layout)?;
            let contribution = state.excitation.generate(sf, lag, &innovation, stable);
            pitch.push(lag.rounded_samples().min(max_lag));
            state
                .synthesis
                .render(&filter, &contribution.enhanced, &mut samples);
            if let Some(m) = &mut measurements {
                m.excitation.extend_from_slice(&contribution.raw);
                m.enhanced.extend_from_slice(&contribution.enhanced);
            }
        }
        state.last = end;
    }
    if !samples.iter().all(|x| x.is_finite()) {
        return Err(DecodeError::NonFinite { channel });
    }
    let mut pcm = state
        .bass
        .render(&samples, &pitch, prefix.bpf_control_info, lead);
    for v in &mut pcm {
        *v /= filterbank::PCM_SCALE as f32;
    }
    if !pcm.iter().all(|x| x.is_finite()) {
        return Err(DecodeError::NonFinite { channel });
    }
    if let Some(m) = &mut measurements {
        m.synthesis = samples;
    }
    state.bits = bits.clone();
    Ok(Output {
        state,
        pcm,
        measurements,
    })
}
