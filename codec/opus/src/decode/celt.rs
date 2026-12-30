//! CELT synthesis and optional frame/band/partition evidence, RFC 6716
//! §4.3 and RFC 8251 §§8–9. Hybrid frames enter with the range state
//! left by SILK. Their first CELT band starts at 8 kHz.

mod angle;
mod energy;
mod pyramid;
mod rate;
mod resolution;
mod shape;
mod synthesis;
#[cfg(test)]
mod tests;

use std::ops::Range;

use wire_codec::WireSchema;

use super::{DecodeError, range::RangeDecoder};
use crate::toc::{OpusBandwidth, OpusMode, OpusTocConfig};
use energy::Levels;
use rate::Plan;
use shape::{Controls, Spectrum};
use synthesis::Synthesis;

type Result<T> = std::result::Result<T, DecodeError>;

wire_codec::value_table! {
    ShapeSign, "opus.celt.sign", media_standards::RFC6716, "4.3.4",
    [
        (Exact(0), Assigned, "Positive", "Use a positive unit coefficient."),
        (Exact(1), Assigned, "Negative", "Use a negative unit coefficient."),
    ]
}

wire_codec::value_table! {
    FinalEnergy, "opus.celt.final_bit", media_standards::RFC6716, "4.3.2.2",
    [
        (Exact(0), Assigned, "Lower half", "Refine toward lower energy by a quarter of the current quantization step."),
        (Exact(1), Assigned, "Upper half", "Refine toward higher energy by a quarter of the current quantization step."),
    ]
}

#[derive(WireSchema)]
#[wire(
    doc = "CELT MDCT layer entropy-coded and raw-bit syntax symbols for CELT-only and Hybrid frames.",
    spec = media_standards::RFC6716,
    syntax = "4.3",
    semantics = "4.3",
    reference(spec = media_standards::RFC8251, clause = "8", role = semantics),
    reference(spec = media_standards::RFC8251, clause = "9", role = semantics)
)]
#[wire_scope(
    celt_header,
    doc = "CELT frame header containing silence, optional post-filter, transient, and intra flags.",
    syntax = "4.3",
    semantics = "4.3"
)]
#[wire_scope(
    coarse_energy,
    doc = "Per-band coarse log2 energy residual symbols (6 dB step resolution).",
    syntax = "4.3.2.1",
    semantics = "4.3.2.1"
)]
#[wire_scope(
    time_frequency,
    doc = "Per-band differential time-frequency resolution change symbols.",
    syntax = "4.3.4.5",
    semantics = "4.3.4.5"
)]
#[wire_scope(
    tf_selector,
    doc = "Optional alternate time-frequency resolution table selector.",
    syntax = "4.3.4.5",
    semantics = "4.3.4.5"
)]
#[wire_scope(
    celt_allocation,
    doc = "Frame-level CELT bit-allocation controls (spreading mode and allocation trim).",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_scope(
    band_boost,
    doc = "Per-band dynamic allocation boost symbols.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_scope(
    band_skip,
    doc = "Top-down band skipping decision symbols determining the highest shape-coded band.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_scope(
    stereo_allocation,
    doc = "Stereo bit-allocation controls signaling intensity stereo start band and dual-stereo mode.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_scope(
    fine_energy,
    doc = "Per-band raw-bit fine energy refinement values.",
    syntax = "4.3.2.2",
    semantics = "4.3.2.2"
)]
#[wire_scope(
    spectral_shape,
    doc = "Per-band PVQ spectral shape codewords, split angles, and sign bits.",
    syntax = "4.3.4",
    semantics = "4.3.4"
)]
#[wire_scope(
    celt_finalization,
    doc = "End-of-frame CELT anti-collapse flag preceding final energy refinement bits.",
    syntax = "4.3.5",
    semantics = "4.3.5"
)]
#[wire_scope(
    final_energy,
    doc = "Per-band extra 1-bit energy finalization symbols consuming remaining frame budget.",
    syntax = "4.3.2",
    semantics = "4.3.2"
)]
#[wire_transient(
    silence,
    domain = Flag,
    doc = "Flag indicating a silent CELT frame with zero spectral energy (logp=15 at frame start).",
    syntax = "4.3",
    semantics = "4.3"
)]
#[wire_transient(
    post_filter,
    domain = Flag,
    doc = "Flag enabling the pitch-enhancing CELT post-filter (CELT-only frames with >= 16 bits remaining).",
    syntax = "4.3.7.1",
    semantics = "4.3.7.1"
)]
#[wire_transient(
    octave,
    domain = Numeric,
    doc = "Post-filter pitch period octave index (uniform 0..=5).",
    syntax = "4.3.7.1",
    semantics = "4.3.7.1"
)]
#[wire_transient(
    fine_pitch,
    domain = Numeric,
    unit = "samples",
    doc = "Raw (4 + octave)-bit pitch offset combined as period = (16 << octave) + fine_pitch - 1.",
    note = "Pitch period is measured in 48 kHz samples.",
    syntax = "4.3.7.1",
    semantics = "4.3.7.1"
)]
#[wire_transient(
    pitch_gain,
    domain = Numeric,
    doc = "3-bit raw post-filter gain index (0..=7) mapping to gain = (pitch_gain + 1) * 3 / 32.",
    syntax = "4.3.7.1",
    semantics = "4.3.7.1"
)]
#[wire_transient(
    tapset,
    values = synthesis::TapSet,
    doc = "Selects the three coefficients of the symmetric pitch post-filter.",
    syntax = "4.3.7.1",
    semantics = "4.3.7.1"
)]
#[wire_transient(
    transient,
    domain = Flag,
    doc = "Flag selecting short-block MDCT transforms for transient frames (logp=3, omitted for 2.5 ms frames).",
    syntax = "4.3.1",
    semantics = "4.3.1"
)]
#[wire_transient(
    intra,
    domain = Flag,
    doc = "Flag disabling inter-frame temporal prediction for coarse energy decoding (logp=3).",
    syntax = "4.3.2.1",
    semantics = "4.3.2.1"
)]
#[wire_transient(
    energy_residual,
    domain = Numeric,
    unit = "6 dB",
    doc = "Laplace-coded signed coarse band energy prediction residual in 6 dB (1 log2 unit) steps.",
    syntax = "4.3.2.1",
    semantics = "4.3.2.1"
)]
#[wire_transient(
    energy_decrement,
    domain = Flag,
    unit = "6 dB",
    doc = "With one bit left, a set bit decreases the prediction by 6 dB. A clear bit keeps it unchanged.",
    syntax = "4.3.2.1",
    semantics = "4.3.2.1"
)]
#[wire_transient(
    small_energy_index,
    values = energy::SmallEnergy,
    unit = "6 dB",
    doc = "Three-symbol coarse energy correction used when 2..=14 bits remain.",
    syntax = "4.3.2.1",
    semantics = "4.3.2.1"
)]
#[wire_transient(
    tf_change,
    domain = Flag,
    doc = "A set bit toggles the time-frequency state inherited from the preceding band, initially clear.",
    syntax = "4.3.4.5",
    semantics = "4.3.4.5"
)]
#[wire_transient(
    tf_select,
    domain = Flag,
    doc = "A set bit selects the alternate mapping of band state to resolution for this frame duration and transient flag (Tables 60–63).",
    syntax = "4.3.4.5",
    semantics = "4.3.4.5"
)]
#[wire_transient(
    spread,
    values = resolution::Spread,
    doc = "Selects the rotation factor for spreading a normalized PVQ vector. Zero bypasses rotation.",
    syntax = "4.3.4.3",
    semantics = "4.3.4.3"
)]
#[wire_transient(
    boost,
    domain = Flag,
    doc = "Unary-coded per-band dynamic allocation boost flag adding extra bit budget to high-energy bands.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_transient(
    allocation_trim,
    domain = Numeric,
    doc = "Spectral tilt index (0..=10, default 5) biasing bit allocation toward lower (< 5) or higher (> 5) bands.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_transient(
    stop_skipping,
    domain = Flag,
    doc = "Flag (1 = stop skipping, 0 = skip band) determining the highest band that receives shape bits.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_transient(
    intensity_offset,
    domain = Numeric,
    unit = "bands",
    doc = "Uniform offset from the first coded band to the starting band of intensity stereo.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_transient(
    dual_stereo,
    domain = Flag,
    doc = "Flag enabling independent left/right channel shape coding below the intensity stereo start band.",
    syntax = "4.3.3",
    semantics = "4.3.3"
)]
#[wire_transient(
    refinement,
    domain = Contextual,
    doc = "Mono energy subinterval index. The band allocation determines the number of fine bits and thus the step size.",
    syntax = "4.3.2.2",
    semantics = "4.3.2.2"
)]
#[wire_transient(
    left_refinement,
    domain = Contextual,
    doc = "Left-channel energy subinterval index at the fine precision allocated to this band.",
    syntax = "4.3.2.2",
    semantics = "4.3.2.2"
)]
#[wire_transient(
    right_refinement,
    domain = Contextual,
    doc = "Right-channel energy subinterval index at the fine precision allocated to this band.",
    syntax = "4.3.2.2",
    semantics = "4.3.2.2"
)]
#[wire_transient(
    stereo_angle_index,
    domain = Contextual,
    doc = "Mid-side split angle index. The partition size and its bit budget set the number of steps in a quarter turn.",
    syntax = "4.3.4.4",
    semantics = "4.3.4.4"
)]
#[wire_transient(
    partition_angle_index,
    domain = Contextual,
    doc = "Time or frequency split angle index. The partition size and bit budget set the number of steps in a quarter turn.",
    syntax = "4.3.4.4",
    semantics = "4.3.4.4"
)]
#[wire_transient(
    invert_side,
    domain = Flag,
    doc = "Flag inverting the phase of the side/right band vector in intensity or low-precision stereo coding.",
    syntax = "4.3.4.4",
    semantics = "4.3.4.4"
)]
#[wire_transient(
    sign,
    values = ShapeSign,
    doc = "1-bit raw sign (0 = +1, 1 = -1) for a 1-bin band or 2-bin orthogonal stereo complement.",
    syntax = "4.3.4",
    semantics = "4.3.4"
)]
#[wire_transient(
    pvq_codeword,
    domain = Contextual,
    doc = "PVQ rank for the partition dimension and pulse count. Large alphabets split the rank between a range-coded prefix and a raw suffix.",
    syntax = "4.3.4.2",
    semantics = "4.3.4.2"
)]
#[wire_transient(
    anti_collapse,
    domain = Flag,
    doc = "1-bit raw flag enabling anti-collapse noise injection in transient frames with short blocks.",
    syntax = "4.3.5",
    semantics = "4.3.5"
)]
#[wire_transient(
    final_bit,
    values = FinalEnergy,
    doc = "Mono 1-bit raw energy finalization refinement consuming leftover frame bits.",
    syntax = "4.3.2",
    semantics = "4.3.2"
)]
#[wire_transient(
    left_final_bit,
    values = FinalEnergy,
    doc = "Left-channel 1-bit raw energy finalization refinement in a stereo frame.",
    syntax = "4.3.2",
    semantics = "4.3.2"
)]
#[wire_transient(
    right_final_bit,
    values = FinalEnergy,
    doc = "Right-channel 1-bit raw energy finalization refinement in a stereo frame.",
    syntax = "4.3.2",
    semantics = "4.3.2"
)]
struct CeltSymbols;

const BANDS: usize = 21;
// Table 55, in 200 Hz steps. The uncoded interval ends at 24 kHz.
const EDGES: [usize; BANDS + 1] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 34, 40, 48, 60, 78, 100,
];

fn width(i: usize) -> usize {
    EDGES[i + 1] - EDGES[i]
}

#[derive(Clone, Copy)]
struct Geometry {
    start: usize,
    end: usize,
    lm: usize,
    channels: usize,
}

impl Geometry {
    fn new(config: OpusTocConfig, channels: usize) -> Result<Self> {
        if !matches!(channels, 1 | 2) || config.mode() == OpusMode::SilkOnly {
            return Err(DecodeError::Invalid("invalid CELT configuration"));
        }
        let start = if config.mode() == OpusMode::Hybrid {
            17
        } else {
            0
        };
        let end = match config.bandwidth() {
            OpusBandwidth::Narrowband => 13,
            OpusBandwidth::Mediumband => return Err(DecodeError::Invalid("medium-band CELT")),
            OpusBandwidth::Wideband => 17,
            OpusBandwidth::SuperWideband => 19,
            OpusBandwidth::Fullband => 21,
        };
        let lm = (config.frame_duration().samples_48k() / 120).ilog2() as usize;
        Ok(Self {
            start,
            end,
            lm,
            channels,
        })
    }

    fn samples(self) -> usize {
        120 << self.lm
    }
    fn bands(self) -> Range<usize> {
        self.start..self.end
    }
    fn bins(self, i: usize) -> Range<usize> {
        (EDGES[i] << self.lm)..(EDGES[i + 1] << self.lm)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CeltPostFilter {
    /// Pitch period in samples at 48 kHz.
    pub period: u16,
    pub gain: f32,
    pub tapset: u8,
}

/// A single leaf of the recursively split signed-pyramid codebook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CeltPartition {
    /// 0 for mono, left or mid. 1 for right or side.
    pub component: u8,
    pub dimensions: u16,
    pub pulses: u16,
    pub codewords: u32,
    pub index: u32,
    /// Signed pulse counts before normalization and spreading.
    pub vector: Vec<i16>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CeltBand {
    pub index: u8,
    pub start_hz: u16,
    pub end_hz: u16,
    /// Positive values improve frequency resolution, negative values time.
    pub tf_change: i8,
    pub boost_eighths: u16,
    /// Nominal shape allocation in eighths of a bit before balancing.
    pub shape_eighths: u16,
    /// Actual entropy cost interval for shape decoding in eighths of a
    /// bit, including raw bits. Wire Inspect supplies physical input positions.
    pub shape_bits_q3: Range<u32>,
    pub fine_bits: u8,
    pub finalized: bool,
    pub pulses: u16,
    /// Stereo angle in units of a quarter-turn / 16384.
    pub theta_q14: Option<u16>,
    pub inverted: bool,
    pub residuals: Vec<i16>,
    /// Both logarithms include the band's mean. Values are per coded
    /// channel, measured as log2 of the spectral norm in 16-bit PCM units.
    pub coarse_log2: Vec<f32>,
    pub energy_log2: Vec<f32>,
    /// One bit per non-empty transform block before anti-collapse.
    pub collapse_masks: Vec<u8>,
    pub partitions: Vec<CeltPartition>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CeltTrace {
    pub silence: bool,
    pub transient: bool,
    pub intra: bool,
    pub post_filter: Option<CeltPostFilter>,
    pub spread: u8,
    pub trim: u8,
    pub intensity_start: Option<u8>,
    pub dual_stereo: bool,
    /// Count of bands retained for shape coding, excluding the SILK band.
    pub coded_bands: u8,
    pub anti_collapse: bool,
    pub bands: Vec<CeltBand>,
}

#[derive(Clone)]
pub(super) struct CeltDecoder {
    predictor: Levels,
    history: [Levels; 2],
    seed: u32,
    synthesis: Synthesis,
}

impl Default for CeltDecoder {
    fn default() -> Self {
        Self {
            predictor: [[0.; 2]; BANDS],
            history: [[[-28.; 2]; BANDS]; 2],
            seed: 0,
            synthesis: Synthesis::default(),
        }
    }
}

fn post_filter(rd: &mut RangeDecoder<'_>, total: u32) -> Result<Option<CeltPostFilter>> {
    rd.field(CeltSymbols::F.post_filter);
    if rd.tell() + 16 > total || !rd.bit_logp(1)? {
        return Ok(None);
    }
    rd.field(CeltSymbols::F.octave);
    let octave = rd.uint(6)?;
    rd.field(CeltSymbols::F.fine_pitch);
    let period = (16 << octave) + rd.bits(4 + octave)? - 1;
    rd.field(CeltSymbols::F.pitch_gain);
    let gain = (rd.bits(3)? + 1) as f32 * (3. / 32.);
    let tapset = if rd.tell() + 2 <= total {
        rd.field(CeltSymbols::F.tapset);
        rd.icdf(&[2, 1, 0], 2)? as u8
    } else {
        0
    };
    Ok(Some(CeltPostFilter {
        period: period as u16,
        gain,
        tapset,
    }))
}

impl CeltDecoder {
    pub(super) fn decode_to(
        &mut self,
        rd: &mut RangeDecoder<'_>,
        config: OpusTocConfig,
        channels: usize,
        output_channels: usize,
        trace: bool,
    ) -> Result<(Vec<f32>, Option<CeltTrace>)> {
        let g = Geometry::new(config, channels)?;
        if !matches!(output_channels, 1 | 2) {
            return Err(DecodeError::Invalid("invalid CELT output channels"));
        }
        let total = rd.storage() as u32 * 8;
        rd.group(CeltSymbols::F.celt_header, 0);
        rd.field(CeltSymbols::F.silence);
        if rd.tell() >= total || (rd.tell() == 1 && rd.bit_logp(15)?) {
            let zeros = Spectrum::new(g);
            self.commit(g, [[-28.; 2]; BANDS], false, rd.range());
            let samples = self
                .synthesis
                .render(g, output_channels, false, None, &zeros.channels);
            return Ok((
                samples,
                trace.then(|| CeltTrace {
                    silence: true,
                    ..Default::default()
                }),
            ));
        }
        let post = if g.start == 0 {
            post_filter(rd, total)?
        } else {
            None
        };
        rd.field(CeltSymbols::F.transient);
        let transient = g.lm != 0 && rd.tell() + 3 <= total && rd.bit_logp(3)?;
        rd.field(CeltSymbols::F.intra);
        let intra = rd.tell() + 3 <= total && rd.bit_logp(3)?;
        let coarse = energy::coarse(g, rd, &self.predictor, intra)?;
        let mut levels = coarse.decoded;
        let tf = resolution::changes(g, rd, transient)?;
        rd.group(CeltSymbols::F.celt_allocation, 0);
        rd.field(CeltSymbols::F.spread);
        let spread = if rd.tell() + 4 <= total {
            rd.cdf(&[7, 2, 21, 2])? as u8
        } else {
            2
        };
        let plan = Plan::read(rd, g, transient)?;
        energy::refine(g, rd, &plan, &mut levels)?;
        let mut seed = self.seed;
        let controls = Controls {
            transient,
            spread,
            tf,
            trace,
        };
        let mut shape = shape::read(g, rd, &plan, controls, &mut seed)?;
        rd.group(CeltSymbols::F.celt_finalization, 0);
        rd.field(CeltSymbols::F.anti_collapse);
        let anti_collapse = plan.anti_reserved && rd.bits(1)? == 1;
        let final_bits = energy::finish(g, rd, &plan, &mut levels)?;
        if rd.tell() > total {
            return Err(DecodeError::BitBudget {
                used: rd.tell(),
                available: total,
            });
        }
        if anti_collapse {
            shape.prevent_collapse(g, &plan, &levels, &self.history, seed);
        }
        shape.scale(g, &levels);
        let samples = self
            .synthesis
            .render(g, output_channels, transient, post, &shape.channels);
        self.commit(g, levels, transient, rd.range());
        let evidence = trace.then(|| {
            let bands = g
                .bands()
                .map(|i| {
                    let budget = plan.bands[i];
                    let details = std::mem::take(&mut shape.evidence[i]);
                    let absolute = |energy: [f32; 2]| {
                        energy[..channels]
                            .iter()
                            .map(|x| x + energy::mean(i))
                            .collect()
                    };
                    CeltBand {
                        index: i as u8,
                        start_hz: (EDGES[i] * 200) as u16,
                        end_hz: (EDGES[i + 1] * 200) as u16,
                        tf_change: tf[i],
                        boost_eighths: budget.boost as u16,
                        shape_eighths: budget.shape as u16,
                        shape_bits_q3: details.cost,
                        fine_bits: budget.fine,
                        finalized: final_bits[i],
                        pulses: details.partitions.iter().map(|p| p.pulses).sum(),
                        theta_q14: details.theta,
                        inverted: details.inverted,
                        residuals: coarse.residuals[i][..channels].to_vec(),
                        coarse_log2: absolute(coarse.decoded[i]),
                        energy_log2: absolute(levels[i]),
                        collapse_masks: shape.masks[i][..channels].to_vec(),
                        partitions: details.partitions,
                    }
                })
                .collect();
            CeltTrace {
                silence: false,
                transient,
                intra,
                post_filter: post,
                spread,
                trim: plan.trim,
                intensity_start: (channels == 2 && plan.intensity < g.end)
                    .then_some(plan.intensity.max(g.start) as u8),
                dual_stereo: plan.dual,
                coded_bands: (plan.coded_end - g.start) as u8,
                anti_collapse,
                bands,
            }
        });
        Ok((samples, evidence))
    }

    fn commit(&mut self, g: Geometry, levels: Levels, transient: bool, seed: u32) {
        self.seed = seed;
        let [recent, older] = &mut self.history;
        for i in 0..BANDS {
            if g.bands().contains(&i) {
                let values = if g.channels == 1 {
                    [levels[i][0]; 2]
                } else {
                    levels[i]
                };
                self.predictor[i] = values;
                if transient {
                    for (old, value) in recent[i].iter_mut().zip(values) {
                        *old = old.min(value);
                    }
                } else {
                    older[i] = recent[i];
                    recent[i] = values;
                }
            } else {
                self.predictor[i] = [0.; 2];
                older[i] = [-28.; 2];
                recent[i] = [-28.; 2];
            }
        }
    }
}
