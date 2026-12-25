use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{
    BlockInfo, Channel, ChannelInfo, Decoder,
    allocation::Allocation,
    coded_order,
    coupling::Coupling,
    enhanced::unsupported_if_set,
    plan::FramePlan,
    spectrum::{Dither, Mantissas, Spectrum},
    transform::synthesize,
};
use crate::{Ac3Error, Eac3Feature, config::DecoderConfig};

#[derive(WireSchema)]
#[wire_scope(switch)]
#[wire_transient(blksw)]
#[wire_scope(noise)]
#[wire_transient(dithflag)]
#[wire_transient(dynrnge)]
#[wire_transient(dynrng)]
#[wire_transient(dynrng2e)]
#[wire_transient(dynrng2)]
#[wire_transient(spxstre)]
#[wire_transient(spxinu)]
#[wire_scope(coupling)]
#[wire_transient(rematstr)]
#[wire_scope(rematrix)]
#[wire_transient(rematflg)]
#[wire_scope(exponents)]
#[wire_scope(bit_allocation)]
#[wire_transient(skiple)]
#[wire_transient(skipl)]
#[wire_scope(skip)]
#[wire_transient(skipfld, hex)]
#[wire_scope(mantissas)]
#[wire_scope(coupling_mantissas)]
#[wire_scope(lfe_mantissas)]
struct Syntax;

pub(super) fn invalid(block: u8, field: FieldSpec, value: i32) -> Ac3Error {
    Ac3Error::Block {
        block,
        field: field.descriptor().name,
        value,
    }
}

/// A missing update may only reuse state established earlier in this frame.
pub(super) fn update(
    b: &mut impl BitCursor,
    block: u8,
    field: FieldSpec,
    required: bool,
) -> Result<bool, Ac3Error> {
    b.try_map_bit(field, |present| {
        if required && !present {
            Err(invalid(block, field, 0))
        } else {
            Ok(present)
        }
    })
}

pub(super) struct Blocks {
    config: DecoderConfig,
    plan: Option<FramePlan>,
    /// Maps a PCM slot to the index in AC-3 bitstream order.
    order: Vec<(usize, Channel)>,
    channels: Vec<Spectrum>,
    full_band: usize,
    coupling: Coupling,
    dynamic_range: [Option<u8>; 2],
    rematrix: [bool; 4],
    allocation: Allocation,
    noise: Dither,
}

impl Blocks {
    pub(super) fn new(config: DecoderConfig, seed: u16, plan: Option<FramePlan>) -> Self {
        let mut order: Vec<_> = coded_order(config.acmod, config.lfeon)
            .into_iter()
            .enumerate()
            .collect();
        order.sort_unstable_by_key(|&(_, channel)| channel);
        let channels = (0..order.len()).map(|_| Spectrum::new()).collect();
        let full_band = order.len() - usize::from(config.lfeon);
        Self {
            config,
            plan,
            order,
            channels,
            full_band,
            coupling: Coupling::new(),
            dynamic_range: [None; 2],
            rematrix: [false; 4],
            allocation: Allocation::default(),
            noise: Dither::new(seed),
        }
    }

    pub(super) fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        decoder: &mut Decoder,
        pcm: &mut [f32],
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let plan = self.plan.as_ref();
        let strategy = plan.map(|p| &p.blocks[usize::from(block)]);
        let full = &mut self.channels[..self.full_band];
        for (ch, spectrum) in full.iter_mut().enumerate() {
            spectrum.switch = plan.is_none_or(|p| p.switches)
                && b.scope_indexed(f.switch, ch as u32, |b| b.bit(f.blksw))?;
        }
        for (ch, spectrum) in full.iter_mut().enumerate() {
            spectrum.dither = plan.is_some_and(|p| !p.dither)
                || b.scope_indexed(f.noise, ch as u32, |b| b.bit(f.dithflag))?;
        }
        if b.bit(f.dynrnge)? {
            self.dynamic_range[0] = Some(b.u8_bits(f.dynrng, 8)?);
        }
        if self.config.acmod == 0 && b.bit(f.dynrng2e)? {
            self.dynamic_range[1] = Some(b.u8_bits(f.dynrng2, 8)?);
        }
        if plan.is_some() && (block == 0 || b.bit(f.spxstre)?) {
            unsupported_if_set(b, f.spxinu, Eac3Feature::SpectralExtension)?;
        }
        let stereo = self.config.acmod == 2;
        b.scope(f.coupling, |b| {
            self.coupling
                .read(b, block, self.full_band, stereo, strategy)
        })?;
        if stereo && ((plan.is_some() && block == 0) || update(b, block, f.rematstr, block == 0)?) {
            self.rematrix.fill(false);
            for (band, &start) in REMATRIX[..4].iter().enumerate() {
                if self.coupling.active && start >= self.coupling.start {
                    break;
                }
                self.rematrix[band] =
                    b.scope_indexed(f.rematrix, band as u32, |b| b.bit(f.rematflg))?;
            }
        }

        b.scope(f.exponents, |b| {
            Spectrum::read_exponents(
                b,
                block,
                &mut self.channels,
                self.full_band,
                &mut self.coupling,
                strategy,
            )
        })?;
        b.scope(f.bit_allocation, |b| {
            self.allocation.read(
                b,
                block,
                self.config,
                &mut self.channels,
                &mut self.coupling,
                plan.map(|p| &p.allocation),
            )
        })?;
        if plan.is_none_or(|p| p.skip) && b.bit(f.skiple)? {
            let bytes = b.u32_bits(f.skipl, 9)?;
            for idx in 0..bytes {
                b.scope_indexed(f.skip, idx, |b| b.u8_bits(f.skipfld, 8))?;
            }
        }

        // The packed 3-, 5- and 11-level groups span channels, including
        // coupling immediately after its first participant and LFE last.
        let mut groups = Mantissas::default();
        let mut read_coupling = false;
        for (ch, spectrum) in self.channels.iter_mut().enumerate() {
            if ch == self.full_band {
                b.scope(f.lfe_mantissas, |b| {
                    groups.read(b, block, spectrum, &mut self.noise)
                })?;
            } else {
                b.scope_indexed(f.mantissas, ch as u32, |b| {
                    groups.read(b, block, spectrum, &mut self.noise)
                })?;
            }
            if self.coupling.includes(ch) && !read_coupling {
                b.scope(f.coupling_mantissas, |b| {
                    groups.read(b, block, &mut self.coupling.spectrum, &mut self.noise)
                })?;
                read_coupling = true;
            }
        }
        if self.coupling.active {
            self.coupling
                .expand(&mut self.channels[..self.full_band], &mut self.noise);
        }
        if stereo {
            self.undo_rematrix();
        }

        for (slot, &(ch, channel)) in self.order.iter().enumerate() {
            let spectrum = &mut self.channels[ch];
            if decoder.drc {
                let programme = usize::from(channel == Channel::DualMono2);
                if let Some(code) = self.dynamic_range[programme] {
                    let gain = dynamic_gain(code);
                    for value in &mut spectrum.coefficients {
                        *value *= gain;
                    }
                }
            }
            synthesize(
                &spectrum.coefficients,
                spectrum.switch,
                &mut decoder.overlap[slot],
                &mut pcm[slot..],
                self.order.len(),
                decoder.unclipped,
            );
        }
        Ok(())
    }

    // Spectrum snapshots copy the exponent and allocation bins. Materialize
    // them only for analysis, after the identical synthesis path has run.
    pub(super) fn info(&self, start_bit: usize, end_bit: usize) -> BlockInfo {
        let channels = self
            .order
            .iter()
            .map(|&(ch, channel)| {
                let spectrum = &self.channels[ch];
                ChannelInfo {
                    channel,
                    block_switch: spectrum.switch,
                    dither: spectrum.dither,
                    coupled: self.coupling.includes(ch),
                    gain_range: spectrum.gain_range,
                    spectrum: spectrum.info(),
                }
            })
            .collect();
        BlockInfo {
            start_bit,
            end_bit,
            dynamic_range: self.dynamic_range,
            rematrix: self.rematrix,
            coupling: self.coupling.info(),
            channels,
        }
    }

    fn undo_rematrix(&mut self) {
        let [left, right, ..] = &mut self.channels[..] else {
            unreachable!()
        };
        let limit = left.end.min(right.end);
        for (band, &enabled) in self.rematrix.iter().enumerate() {
            if enabled {
                for k in REMATRIX[band]..limit.min(REMATRIX[band + 1]) {
                    let (mid, side) = (left.coefficients[k], right.coefficients[k]);
                    left.coefficients[k] = mid + side;
                    right.coefficients[k] = mid - side;
                }
            }
        }
    }
}

// Tables 6.25–6.28. Coupling can shorten or remove the upper two bands.
const REMATRIX: [usize; 5] = [13, 25, 37, 61, 253];

/// Line-mode gain word in clause 6.7.2.2. A zero word means unity.
fn dynamic_gain(code: u8) -> f32 {
    let exponent = (code as i8) >> 5;
    f32::from(32 + (code & 31)) / 32.0 * 2.0_f32.powi(i32::from(exponent))
}
