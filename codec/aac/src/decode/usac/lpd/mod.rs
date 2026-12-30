//! ISO/IEC 23003-3:2020 §§7.14–7.17. One continuous LPD
//! channel. Decoding prepares a new state, never mutating the committed one.
mod bass;
mod excitation;
mod synthesis;
mod tcx;

use std::ops::Range;

use super::{DecodeError, LpdBlockEvidence, LpdInput, Noise, Previous, UsacConfig, filterbank};
use crate::decode::WindowInput;
use crate::mpeg4_configuration::usac_specific_config::FrameLength;
use crate::usac_frame::{
    AcelpFrame, CoreMode, Division, FacData, FdTransition, LineSpectrum, LpCoefficients,
    LpcBoundary, LpcSet, LpdCoding, LpdPrefix, LpdTail, PitchLag, Side,
};
use bass::BassFilter;
use excitation::Excitation;
use synthesis::Synthesis;

const SAMPLES: usize = AcelpFrame::SUBFRAME_SAMPLES;
const ORDER: usize = LineSpectrum::ORDER;

pub(super) struct State {
    pub bits: Range<usize>,
    pub noise: Noise,
    last: LineSpectrum,
    tail: Tail,
}

#[derive(Clone)]
enum Tail {
    Speech(Box<Speech>),
    Transform(Vec<f32>),
}

#[derive(Clone)]
struct Speech {
    // The last interpolated subframe and the terminal LPC use distinct filters.
    fac_filter: LpCoefficients,
    excitation: Excitation,
    synthesis: Synthesis,
    bass: BassFilter,
}

impl Previous<'_> {
    fn spectrum(self) -> Option<LineSpectrum> {
        match self {
            Self::Lpd(state) => Some(state.last),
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
    pub input: LpdInput,
    pub blocks: Vec<LpdBlockEvidence>,
    pub synthesis: Vec<f32>,
}

impl State {
    pub(super) fn kind(&self) -> super::LpdKind {
        match self.tail {
            Tail::Speech(_) => super::LpdKind::Acelp,
            Tail::Transform(_) => super::LpdKind::Tcx,
        }
    }

    pub(super) fn window(&self, imdct: &[f32], block: &mut [f32], short: bool) {
        match &self.tail {
            Tail::Speech(_) => synthesis::window(imdct, block, short),
            Tail::Transform(_) => tcx::window(imdct, block, short),
        }
    }

    pub(super) fn finish(&self, block: &mut [f32], short: bool, fac: Option<&FacData>) {
        match &self.tail {
            Tail::Speech(s) => s.finish(self.last, block, short, fac),
            Tail::Transform(pending) => tcx::finish(pending, block, short),
        }
    }
}

impl Speech {
    /// Join the delayed speech signal to the already windowed FD
    /// contribution. Keep the complete correction before post-filtering.
    fn finish(&self, last: LineSpectrum, block: &mut [f32], short: bool, fac: Option<&FacData>) {
        let length = FacData::length(block.len(), short);
        let (past, next) = block.split_at_mut(block.len() / 2);
        past.copy_from_slice(self.bass.pending());
        for v in next.iter_mut() {
            *v *= filterbank::PCM_SCALE as f32;
        }
        self.synthesis
            .fade_out(&last.lp_filter(), past, &mut next[..length]);
        if let Some(fac) = fac {
            synthesis::add_fac(&mut next[..2 * length], fac, &self.fac_filter);
        }
        self.bass.finish(block, short);
        for v in block {
            *v /= filterbank::PCM_SCALE as f32;
        }
    }

    fn initial(first: LineSpectrum, overlap: &[f32]) -> Self {
        let mut synthesis = Synthesis::default();
        let fac_filter = first.lp_filter();
        let residual = synthesis.prime(overlap, &fac_filter);
        Self {
            fac_filter,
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

/// A superframe owns the tentative signal, the output and any
/// measurements until all four divisions have been reconstructed.
struct Superframe {
    clock: FrameLength,
    max_lag: usize,
    bass_enabled: bool,
    lead: usize,
    samples: Vec<f32>,
    pitch: Vec<usize>,
    measurements: Option<Measurements>,
}

impl Superframe {
    fn block(
        &mut self,
        state: &mut State,
        coding: &LpdCoding,
        end: LineSpectrum,
        length: usize,
    ) -> Result<(), DecodeError> {
        match (&mut state.tail, coding) {
            (Tail::Speech(speech), LpdCoding::Acelp(division)) => {
                let stable = stability(state.last, end);
                let filters = state.last.acelp_filters(end, self.clock);
                if filters.len() != division.subframes.len() {
                    return Err(DecodeError::Layout);
                }
                let mut excitation = Vec::new();
                let mut enhanced = Vec::new();
                for (sf, filter) in division.subframes.iter().zip(filters) {
                    let lag = sf.pitch_lag().ok_or(DecodeError::Layout)?;
                    let innovation = sf
                        .innovation(division.mean_energy)
                        .ok_or(DecodeError::Layout)?;
                    let contribution = speech.excitation.generate(sf, lag, &innovation, stable);
                    self.pitch.push(lag.rounded_samples().min(self.max_lag));
                    speech.fac_filter = filter;
                    speech
                        .synthesis
                        .render(&filter, &contribution.enhanced, &mut self.samples);
                    if self.measurements.is_some() {
                        excitation.extend_from_slice(&contribution.raw);
                        enhanced.extend_from_slice(&contribution.enhanced);
                    }
                }
                if let Some(m) = &mut self.measurements {
                    m.blocks.push(LpdBlockEvidence::Acelp {
                        excitation,
                        enhanced,
                    });
                }
            }
            (Tail::Transform(signal), LpdCoding::Tcx { header, spectrum }) => {
                let transform = tcx::Transform::new(
                    header,
                    spectrum,
                    state.last,
                    end,
                    self.clock.core_samples() as usize,
                    &mut state.noise,
                );
                transform.overlap(signal, length);
                if let Some(m) = &mut self.measurements {
                    m.blocks.push(LpdBlockEvidence::Tcx {
                        spectrum: transform.shaped,
                        gain: transform.gain,
                    });
                }
            }
            _ => return Err(DecodeError::Layout),
        }

        state.last = end;
        Ok(())
    }

    fn finish(self, mut state: Box<State>, channel: usize) -> Result<Output, DecodeError> {
        let Self {
            clock,
            samples,
            pitch,
            lead,
            mut measurements,
            ..
        } = self;
        let n = clock.core_samples() as usize;
        let mut pcm = match &mut state.tail {
            Tail::Speech(state) => {
                if !samples.iter().all(|x| x.is_finite()) {
                    return Err(DecodeError::NonFinite { channel });
                }
                let pcm =
                    state
                        .bass
                        .render(&samples, &pitch, self.bass_enabled, lead.div_ceil(SAMPLES));
                if let Some(m) = &mut measurements {
                    m.synthesis = samples;
                }
                pcm
            }
            Tail::Transform(signal) => {
                if signal.len() != n + n / 2 {
                    return Err(DecodeError::Layout);
                }
                if !signal.iter().all(|x| x.is_finite()) {
                    return Err(DecodeError::NonFinite { channel });
                }
                if let Some(m) = &mut measurements {
                    m.synthesis.extend_from_slice(&signal[n / 2..]);
                }
                signal.drain(..n).collect()
            }
        };
        for v in &mut pcm {
            *v /= filterbank::PCM_SCALE as f32;
        }
        if !pcm.iter().all(|x| x.is_finite()) {
            return Err(DecodeError::NonFinite { channel });
        }

        Ok(Output {
            state,
            pcm,
            measurements,
        })
    }
}

struct Start {
    tail: Tail,
    lead: usize,
    input: Option<LpdInput>,
}

fn start(
    n: usize,
    first: LineSpectrum,
    previous: Previous<'_>,
    prefix: &LpdPrefix,
    transition: Option<&FdTransition>,
    inputs_back: Option<usize>,
) -> Result<Start, DecodeError> {
    let source = |bits: &Range<usize>, inputs_back| WindowInput {
        bits: bits.clone(),
        inputs_back,
    };
    let speech = prefix.lpd_mode.divisions()[0] == Division::Acelp;
    let (tail, lead, input) = match (prefix.core_mode_last, previous) {
        (CoreMode::LinearPrediction, Previous::Lpd(prior)) => (
            prior.tail.clone(),
            0,
            inputs_back.map(|back| LpdInput::Prediction(source(&prior.bits, back))),
        ),
        (CoreMode::FrequencyDomain, Previous::Fd(fd)) => {
            let short = fd.is_some_and(|fd| fd.info.is_short());
            let length = FacData::length(n, short);
            let mut overlap = fd.map_or_else(
                || vec![0.; n / 2],
                |fd| {
                    if speech {
                        synthesis::fd_overlap(&fd.half, length)
                    } else {
                        fd.half
                            .iter()
                            .map(|&s| s * filterbank::PCM_SCALE as f32)
                            .collect()
                    }
                },
            );
            if let Some(fac) = transition {
                if !speech || fac.short_fac_flag != short {
                    return Err(DecodeError::Layout);
                }
                let start = overlap.len() - length;
                synthesis::add_fac(&mut overlap[start..], &fac.fac_data, &first.lp_filter());
            }
            let input = inputs_back.map(|back| LpdInput::Overlap {
                prior: fd.map(|fd| source(&fd.bits, back)),
                samples: overlap.clone(),
            });
            let tail = if speech {
                Tail::Speech(Box::new(Speech::initial(first, &overlap)))
            } else {
                Tail::Transform(overlap)
            };
            (tail, length, input)
        }
        _ => return Err(DecodeError::Layout),
    };
    Ok(Start { tail, lead, input })
}

pub(super) fn decode(
    config: &UsacConfig,
    prefix: &LpdPrefix,
    previous: Previous<'_>,
    bits: &Range<usize>,
    channel: usize,
    side: Side,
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
    let Start { tail, lead, input } =
        start(n, first, previous, prefix, transition.as_ref(), inputs_back)?;
    let mut state = Box::new(State {
        bits: bits.clone(),
        last: first,
        noise: previous.noise().unwrap_or_else(|| Noise::initial(side)),
        tail,
    });
    let mut output = Superframe {
        clock,
        max_lag,
        lead,
        bass_enabled: prefix.bpf_control_info,
        samples: Vec::new(),
        pitch: Vec::new(),
        measurements: input.map(|input| Measurements {
            input,
            blocks: Vec::with_capacity(prefix.blocks.len()),
            synthesis: Vec::new(),
        }),
    };
    let ends = [LpcSet::Lpc1, LpcSet::Lpc2, LpcSet::Lpc3, LpcSet::Lpc4];
    let divisions = prefix.lpd_mode.divisions();
    let mut at = 0;
    for block in &prefix.blocks {
        let division = divisions.get(at).ok_or(DecodeError::Layout)?;
        let length = if at == 0 && lead != 0 {
            lead
        } else {
            FacData::length(n, false)
        };
        at += division.span();
        let end = boundary(*ends.get(at - 1).ok_or(DecodeError::Layout)?)?;
        output.block(&mut state, &block.coding, end, length)?;
    }
    if at != divisions.len() {
        return Err(DecodeError::Layout);
    }
    output.finish(state, channel)
}
