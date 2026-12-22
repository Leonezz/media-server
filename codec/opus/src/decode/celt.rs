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

#[derive(WireSchema)]
#[wire_scope(celt_header)]
#[wire_scope(coarse_energy)]
#[wire_scope(time_frequency)]
#[wire_scope(tf_selector)]
#[wire_scope(celt_allocation)]
#[wire_scope(band_boost)]
#[wire_scope(band_skip)]
#[wire_scope(stereo_allocation)]
#[wire_scope(fine_energy)]
#[wire_scope(spectral_shape)]
#[wire_scope(celt_finalization)]
#[wire_scope(final_energy)]
#[wire_transient(silence)]
#[wire_transient(post_filter)]
#[wire_transient(octave)]
#[wire_transient(fine_pitch)]
#[wire_transient(pitch_gain)]
#[wire_transient(tapset)]
#[wire_transient(transient)]
#[wire_transient(intra)]
#[wire_transient(energy_residual)]
#[wire_transient(energy_decrement)]
#[wire_transient(small_energy_index)]
#[wire_transient(tf_change)]
#[wire_transient(tf_select)]
#[wire_transient(spread)]
#[wire_transient(boost)]
#[wire_transient(allocation_trim)]
#[wire_transient(stop_skipping)]
#[wire_transient(intensity_offset)]
#[wire_transient(dual_stereo)]
#[wire_transient(refinement)]
#[wire_transient(left_refinement)]
#[wire_transient(right_refinement)]
#[wire_transient(stereo_angle_index)]
#[wire_transient(partition_angle_index)]
#[wire_transient(invert_side)]
#[wire_transient(sign)]
#[wire_transient(pvq_codeword)]
#[wire_transient(anti_collapse)]
#[wire_transient(final_bit)]
#[wire_transient(left_final_bit)]
#[wire_transient(right_final_bit)]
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
