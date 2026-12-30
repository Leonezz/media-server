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
    LpcBoundary, LpcSet, LpdBlock, LpdCoding, LpdPrefix, LpdTail, PitchLag, Side,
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
    prediction: Prediction,
}

/// The pending samples are shared. A speech tail is immediately
/// final, while a TCX flank still needs its right window or FAC.
enum Tail {
    Speech(LpCoefficients),
    Transform(tcx::Overlap),
}

#[derive(Clone)]
struct Prediction {
    excitation: Excitation,
    synthesis: Synthesis,
    bass: BassFilter,
}

impl Prediction {
    fn new(first: LineSpectrum, overlap: &[f32], pending: usize) -> Self {
        let mut prediction = Self {
            excitation: Excitation::new(),
            synthesis: Synthesis::default(),
            bass: BassFilter::new(overlap),
        };
        prediction.absorb(&overlap[..overlap.len() - pending], &first.lp_filter());
        prediction
    }

    /// Advance the speech memories once, after the final contribution
    /// to these samples. The unwindowed TCX flank stays pending.
    fn absorb(&mut self, final_samples: &[f32], filter: &LpCoefficients) {
        self.excitation
            .remember(self.synthesis.residuals(final_samples, filter));
    }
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
        let history = &self.prediction;
        match &self.tail {
            Tail::Speech(filter) => {
                let length = FacData::length(block.len(), short);
                let (past, next) = block.split_at_mut(block.len() / 2);
                past.copy_from_slice(history.bass.pending());
                for v in next.iter_mut() {
                    *v *= filterbank::PCM_SCALE as f32;
                }
                history
                    .synthesis
                    .fade_out(&self.last.lp_filter(), past, &mut next[..length]);
                if let Some(fac) = fac {
                    synthesis::add_fac(&mut next[..2 * length], fac, filter);
                }
            }
            Tail::Transform(overlap) => overlap.finish(history.bass.pending(), block, short),
        }
        // Even when the last division was TCX, the delayed output can
        // still contain speech and its bass-filter memory.
        history.bass.finish(block, short);
        for v in block {
            *v /= filterbank::PCM_SCALE as f32;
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
    samples: Vec<f32>,
    prediction: Prediction,
    noise: Noise,
    measurements: Option<Measurements>,
}

impl Superframe {
    fn speech(
        &mut self,
        division: &AcelpFrame,
        from: LineSpectrum,
        end: LineSpectrum,
        preceding: usize,
    ) -> Result<Tail, DecodeError> {
        let stable = stability(from, end);
        let filters = from.acelp_filters(end, self.clock);
        if filters.len() != division.subframes.len() {
            return Err(DecodeError::Layout);
        }
        let mut excitation = Vec::new();
        let mut enhanced = Vec::new();
        let mut final_filter = None;
        for (i, (sf, filter)) in division.subframes.iter().zip(filters).enumerate() {
            let lag = sf.pitch_lag().ok_or(DecodeError::Layout)?;
            let innovation = sf
                .innovation(division.mean_energy)
                .ok_or(DecodeError::Layout)?;
            let contribution = self
                .prediction
                .excitation
                .generate(sf, lag, &innovation, stable);
            let lag = self
                .bass_enabled
                .then(|| lag.rounded_samples().min(self.max_lag));
            self.prediction
                .bass
                .speech(lag, if i == 0 { preceding } else { 0 });
            self.prediction
                .synthesis
                .render(&filter, &contribution.enhanced, &mut self.samples);
            final_filter = Some(filter);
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
        Ok(Tail::Speech(final_filter.ok_or(DecodeError::Layout)?))
    }

    fn block(
        &mut self,
        prior: Entry<'_>,
        block: &LpdBlock,
        from: LineSpectrum,
        end: LineSpectrum,
    ) -> Result<Tail, DecodeError> {
        let n = self.clock.core_samples() as usize;
        let length = FacData::length(n, false);
        let at = self.samples.len();
        let fac = block.fac_data.as_deref();
        if fac.is_some()
            && !matches!(
                (prior, &block.coding),
                (Entry::Lpd(Tail::Speech(_)), LpdCoding::Tcx { .. })
                    | (Entry::Lpd(Tail::Transform(_)), LpdCoding::Acelp(_))
            )
        {
            return Err(DecodeError::Layout);
        }
        match &block.coding {
            LpdCoding::Acelp(division) => {
                let preceding = match prior {
                    Entry::Fd(width) => width.div_ceil(SAMPLES),
                    Entry::Lpd(Tail::Speech(_)) => 0,
                    Entry::Lpd(Tail::Transform(overlap)) => {
                        let flank = &mut self.samples[at - length..];
                        let filter = from.lp_filter();
                        overlap.end(flank, fac, &filter);
                        self.prediction.absorb(flank, &filter);
                        length.div_ceil(SAMPLES)
                    }
                };
                self.speech(division, from, end, preceding)
            }
            LpdCoding::Tcx { header, spectrum } => {
                let mut transform =
                    tcx::Transform::new(header, spectrum, from, end, n, &mut self.noise);
                let follows_speech = matches!(prior, Entry::Lpd(Tail::Speech(_)));
                if follows_speech {
                    transform.after_speech(&mut self.samples, length);
                    let (past, next) = self.samples.split_at_mut(at);
                    let filter = from.lp_filter();
                    self.prediction
                        .synthesis
                        .fade_out(&filter, past, &mut next[..length]);
                    if let Some(fac) = fac {
                        transform.overlap.begin(next, fac, &filter);
                    }
                } else {
                    let width = match prior {
                        Entry::Fd(width) => width,
                        Entry::Lpd(_) => length,
                    };
                    let flank = transform.overlap_add(&mut self.samples, width);
                    if let Entry::Lpd(Tail::Transform(overlap)) = prior {
                        overlap.add_response(flank);
                    }
                    self.prediction.absorb(flank, &from.lp_filter());
                }
                let ready = self.samples.len() - length;
                self.prediction
                    .absorb(&self.samples[at..ready], &end.lp_filter());
                self.prediction
                    .bass
                    .transform(self.samples.len() - at, follows_speech);
                if let Some(m) = &mut self.measurements {
                    m.blocks.push(LpdBlockEvidence::Tcx {
                        spectrum: transform.shaped,
                        gain: transform.gain,
                    });
                }
                Ok(Tail::Transform(transform.overlap))
            }
        }
    }

    fn finish(
        self,
        bits: Range<usize>,
        last: LineSpectrum,
        tail: Tail,
        channel: usize,
    ) -> Result<Output, DecodeError> {
        let Self {
            clock,
            samples,
            mut prediction,
            noise,
            mut measurements,
            ..
        } = self;
        let n = clock.core_samples() as usize;
        if samples.len() != n + n / 2 {
            return Err(DecodeError::Layout);
        }
        if !samples.iter().all(|x| x.is_finite()) {
            return Err(DecodeError::NonFinite { channel });
        }
        let pending = match tail {
            Tail::Speech(_) => 0,
            Tail::Transform(_) => FacData::length(n, false),
        };
        let mut pcm = prediction.bass.render(&samples, pending);
        if let Some(m) = &mut measurements {
            m.synthesis.extend_from_slice(&samples[n / 2..]);
        }
        for v in &mut pcm {
            *v /= filterbank::PCM_SCALE as f32;
        }
        if !pcm.iter().all(|x| x.is_finite()) {
            return Err(DecodeError::NonFinite { channel });
        }
        Ok(Output {
            state: Box::new(State {
                bits,
                noise,
                last,
                tail,
                prediction,
            }),
            pcm,
            measurements,
        })
    }
}

#[derive(Clone, Copy)]
enum Entry<'a> {
    Fd(usize),
    Lpd(&'a Tail),
}

struct Start<'a> {
    prediction: Prediction,
    entry: Entry<'a>,
    input: Option<LpdInput>,
}

fn start<'a>(
    n: usize,
    first: LineSpectrum,
    previous: Previous<'a>,
    prefix: &LpdPrefix,
    transition: Option<&FdTransition>,
    inputs_back: Option<usize>,
) -> Result<Start<'a>, DecodeError> {
    let source = |bits: &Range<usize>, inputs_back| WindowInput {
        bits: bits.clone(),
        inputs_back,
    };
    let speech = prefix.lpd_mode.divisions()[0] == Division::Acelp;
    let (prediction, entry, input) = match (prefix.core_mode_last, previous) {
        (CoreMode::LinearPrediction, Previous::Lpd(prior)) => (
            prior.prediction.clone(),
            Entry::Lpd(&prior.tail),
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
            let pending = if speech { 0 } else { length };
            let prediction = Prediction::new(first, &overlap, pending);
            (prediction, Entry::Fd(length), input)
        }
        _ => return Err(DecodeError::Layout),
    };
    Ok(Start {
        prediction,
        entry,
        input,
    })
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
    let Start {
        prediction,
        entry,
        input,
    } = start(n, first, previous, prefix, transition.as_ref(), inputs_back)?;
    let mut samples = Vec::with_capacity(n + n / 2);
    samples.extend_from_slice(prediction.bass.pending());
    let mut output = Superframe {
        clock,
        max_lag,
        samples,
        prediction,
        noise: previous.noise().unwrap_or_else(|| Noise::initial(side)),
        bass_enabled: prefix.bpf_control_info,
        measurements: input.map(|input| Measurements {
            input,
            blocks: Vec::with_capacity(prefix.blocks.len()),
            synthesis: Vec::new(),
        }),
    };
    let ends = [LpcSet::Lpc1, LpcSet::Lpc2, LpcSet::Lpc3, LpcSet::Lpc4];
    let divisions = prefix.lpd_mode.divisions();
    let mut at = 0;
    let mut last = first;
    let mut tail = None;
    for block in &prefix.blocks {
        let division = divisions.get(at).ok_or(DecodeError::Layout)?;
        at += division.span();
        let end = boundary(*ends.get(at - 1).ok_or(DecodeError::Layout)?)?;
        let prior = tail.as_ref().map_or(entry, Entry::Lpd);
        tail = Some(output.block(prior, block, last, end)?);
        last = end;
    }
    if at != divisions.len() {
        return Err(DecodeError::Layout);
    }
    output.finish(
        bits.clone(),
        last,
        tail.ok_or(DecodeError::Layout)?,
        channel,
    )
}
