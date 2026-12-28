use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{
    BlockInfo, BlockOrigin, Channel, ChannelInfo, Decoder, Window,
    allocation::Allocation,
    coded_order,
    coupling::Coupling,
    plan::FramePlan,
    spectrum::{Dither, Mantissas, Spectrum},
    spx::Extension,
    transform::synthesize,
};
use crate::{Ac3Error, config::DecoderConfig};

/// Single AC-3 audio block (audblk) carrying side information, exponents, bit allocation parameters, optional skip data, and quantized mantissas for 256 PCM samples per channel.
#[derive(WireSchema)]
#[wire(
    id = "audio_block",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.3",
    semantics = "4.4.3"
)]
#[wire_scope(switch, doc = "Per-full-bandwidth-channel block switch flag entry.")]
#[wire_transient(
    blksw,
    doc = "Block switch flag selecting a 256-sample short MDCT transform (1) instead of the 512-sample long transform (0)."
)]
#[wire_scope(noise, doc = "Per-full-bandwidth-channel dither flag entry.")]
#[wire_transient(
    dithflag,
    doc = "Dither flag enabling pseudo-random noise substitution for zero-bit-allocated (bap == 0) mantissas.",
    semantics = "6.3.4"
)]
#[wire_transient(
    dynrnge,
    doc = "Dynamic range gain word exists flag for programme 1 (all channels except secondary dual mono)."
)]
#[wire_transient(
    dynrng,
    doc = "Eight-bit line-mode dynamic range gain word (3-bit signed exponent in 6 dB steps, 5-bit mantissa; 0 implies unity gain).",
    semantics = "6.7.2.2"
)]
#[wire_transient(
    dynrng2e,
    doc = "Dynamic range gain word exists flag for programme 2, present only in 1+1 dual mono mode (acmod == 0)."
)]
#[wire_transient(
    dynrng2,
    doc = "Eight-bit line-mode dynamic range gain word for programme 2 in 1+1 dual mono mode.",
    semantics = "6.7.2.2"
)]
#[wire_scope(
    coupling,
    doc = "Channel coupling strategy, band structure, coupling coordinates, and phase flags.",
    semantics = "6.4"
)]
#[wire_transient(
    rematstr,
    doc = "Rematrixing strategy flag present in 2/0 stereo mode (acmod == 2); required in block 0.",
    constraint = "4.4.3",
    note = "Must be 1 in audblk[0] when acmod == 2."
)]
#[wire_scope(
    rematrix,
    doc = "Per-rematrixing-band enable flag entry (up to four bands starting at bins 13, 25, 37, and 61, truncated by coupling start).",
    table = "Table 6.25"
)]
#[wire_transient(
    rematflg,
    doc = "Rematrixing flag enabling mid/side sum-and-difference decoding for this frequency band."
)]
#[wire_scope(
    exponents,
    doc = "Exponent strategies, channel bandwidth codes, differential exponent groups, and gain range codes.",
    semantics = "6.3"
)]
#[wire_scope(
    bit_allocation,
    doc = "Parametric bit allocation decay/gain/floor parameters, SNR offsets, coupling leak rates, and delta bit allocation segments.",
    semantics = "6.2"
)]
#[wire_transient(
    skiple,
    doc = "Skip length exists flag indicating presence of a byte-aligned skip field."
)]
#[wire_transient(
    skipl,
    unit = "bytes",
    doc = "Nine-bit length of the skip field in bytes (0..=511 bytes)."
)]
#[wire_scope(skip, doc = "Indexed byte container for skip field octets.")]
#[wire_transient(
    skipfld,
    hex,
    doc = "Single ignored byte within the audio block skip field."
)]
#[wire_scope(
    mantissas,
    doc = "Quantized mantissas for a full-bandwidth channel.",
    semantics = "6.3"
)]
#[wire_scope(
    coupling_mantissas,
    doc = "Shared quantized mantissas for the coupling channel, transmitted immediately after the first participating channel.",
    semantics = "6.3"
)]
#[wire_scope(
    lfe_mantissas,
    doc = "Quantized mantissas for the low-frequency effects (LFE) channel (bins 0..7).",
    semantics = "6.3"
)]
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
    extension: Extension,
    dynamic_range: [Option<u8>; 2],
    rematrix: [bool; 4],
    allocation: Allocation,
    noise: Dither,
}

impl Blocks {
    pub(super) fn new(config: DecoderConfig, seed: u16, plan: Option<FramePlan>) -> Self {
        let mut order: Vec<_> = coded_order(config.acmod, config.lfeon, config.chanmap)
            .into_iter()
            .enumerate()
            .collect();
        order.sort_unstable_by_key(|&(_, channel)| channel);
        let channels = (0..order.len())
            .map(|ch| Spectrum::new(plan.as_ref().and_then(|p| p.hybrid.channels[ch])))
            .collect();
        let coupling = Coupling::new(plan.as_ref().and_then(|p| p.hybrid.coupling));
        let full_band = order.len() - usize::from(config.lfeon);
        Self {
            config,
            plan,
            order,
            channels,
            full_band,
            coupling,
            extension: Extension::default(),
            dynamic_range: [None; 2],
            rematrix: [false; 4],
            allocation: Allocation::default(),
            noise: Dither::new(seed),
        }
    }

    pub(super) fn read(&mut self, b: &mut impl BitCursor, block: u8) -> Result<(), Ac3Error> {
        b.scope_indexed(super::Syntax::F.audblk, u32::from(block), |b| {
            self.read_syntax(b, block)
        })
    }

    fn read_syntax(&mut self, b: &mut impl BitCursor, block: u8) -> Result<(), Ac3Error> {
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
        if let Some(strategy) = strategy {
            // cplstre is in the already parsed frame plan. A new SPX
            // strategy must meet the retained coupling band exactly.
            let retained_end =
                (self.coupling.active() && !strategy.update_coupling).then_some(self.coupling.end);
            self.extension
                .read(b, block, self.full_band, retained_end)?;
        }
        let stereo = self.config.acmod == 2;
        b.scope(f.coupling, |b| {
            self.coupling.read(
                b,
                block,
                self.full_band,
                stereo,
                strategy,
                self.extension.start(),
            )
        })?;
        if stereo && ((plan.is_some() && block == 0) || update(b, block, f.rematstr, block == 0)?) {
            self.rematrix.fill(false);
            let limit = if self.coupling.active() {
                Some(self.coupling.start)
            } else {
                self.extension.start().map(|s| s.bin)
            };
            for (band, &start) in REMATRIX[..4].iter().enumerate() {
                if limit.is_some_and(|end| start >= end) {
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
                &self.extension,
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
        if self.coupling.active() {
            self.coupling
                .expand(block, &mut self.channels[..self.full_band], &mut self.noise);
        }
        if stereo {
            self.undo_rematrix();
        }
        Ok(())
    }

    pub(super) fn announce_transients(&self, decoder: &mut Decoder, frame_end: usize) {
        if let Some(plan) = &self.plan {
            for (slot, &(ch, _)) in self.order.iter().enumerate() {
                if let Some(&Some(parameters)) = plan.transients.get(ch) {
                    decoder.transients.announce(ch, slot, parameters, frame_end);
                }
            }
        }
    }

    pub(super) fn synthesize(
        &mut self,
        decoder: &mut Decoder,
        pcm: &mut [f32],
        mut info: Option<&mut BlockInfo>,
    ) {
        if let Some(plan) = &self.plan {
            self.extension.expand(
                &mut self.channels[..self.full_band],
                &plan.spx_attenuation,
                &mut self.noise,
            );
        }
        for (slot, &(ch, _)) in self.order.iter().enumerate() {
            let spectrum = &mut self.channels[ch];
            if decoder.drc {
                let programme = usize::from(self.config.acmod == 0 && ch == 1);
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
                info.as_mut().map(|block| &mut block.channels[slot].window),
            );
        }
    }

    pub(super) fn origin(&self, coded: std::ops::Range<usize>, frame_end: usize) -> BlockOrigin {
        let mut dependencies = Vec::new();
        if self.coupling.spectrum.hybrid.is_some()
            || self.coupling.enhanced()
            || self.channels.iter().any(|s| s.hybrid.is_some())
        {
            let rematrix = self.rematrix_ranges().iter().any(|range| !range.is_empty());
            for &(ch, _) in &self.order {
                let mut extra = Vec::new();
                // The current coded block already owns its in-band payload.
                // Later blocks also depend on the first block's vector data.
                let mut include = |spectrum: &Spectrum| {
                    if let Some(hybrid) = &spectrum.hybrid {
                        extra.extend(
                            hybrid
                                .sources(frame_end)
                                .into_iter()
                                .filter(|bits| bits.end <= coded.start),
                        );
                    }
                };
                include(&self.channels[ch]);
                if ch < 2 && rematrix {
                    include(&self.channels[1 - ch]);
                }
                if self.coupling.includes(ch) {
                    include(&self.coupling.spectrum);
                    extra.extend(
                        self.coupling
                            .inherited(ch, frame_end)
                            .into_iter()
                            .filter(|r| r.end <= coded.start),
                    );
                }
                extra.sort_unstable_by_key(|range| range.start);
                dependencies.push(extra);
            }
        }
        BlockOrigin {
            inputs_back: 0,
            coded,
            dependencies,
        }
    }

    // Allocate the spectrum and window snapshots together, after parsing
    // all coded data. Synthesis then fills the two terms in output order.
    pub(super) fn info(
        &self,
        current: &BlockOrigin,
        previous: Option<&BlockOrigin>,
        frame_end: usize,
    ) -> BlockInfo {
        let channels = self
            .order
            .iter()
            .enumerate()
            .map(|(slot, &(ch, channel))| {
                let spectrum = &self.channels[ch];
                ChannelInfo {
                    channel,
                    coding: if ch < self.full_band {
                        super::ChannelCoding::FullBand
                    } else {
                        super::ChannelCoding::LowFrequency
                    },
                    block_switch: spectrum.switch,
                    dither: spectrum.dither,
                    coupling: self.coupling.channel(ch, frame_end),
                    gain_range: spectrum.gain_range,
                    spectrum: spectrum.info(frame_end),
                    spectral_extension: self.plan.as_ref().and_then(|plan| {
                        self.extension.info(
                            ch,
                            plan.spx_attenuation.get(ch).copied().flatten(),
                            frame_end,
                        )
                    }),
                    transient: Vec::new(),
                    window: Window {
                        current: Box::new([0.; 256]),
                        previous: Box::new([0.; 256]),
                        current_dependencies: current.for_slot(slot),
                        previous_dependencies: previous
                            .map(|p| p.for_slot(slot))
                            .unwrap_or_default(),
                    },
                }
            })
            .collect();
        BlockInfo {
            start_bit: current.coded.start,
            end_bit: current.coded.end,
            previous: previous.map(|p| p.coded.clone()),
            dynamic_range: self.dynamic_range,
            rematrix: self.rematrix_ranges().map(|bins| !bins.is_empty()),
            coupling: self.coupling.info(frame_end),
            channels,
        }
    }

    // Reused flags survive a change in the coupling boundary. Only bands
    // with independent bins on both sides participate in this block.
    fn rematrix_ranges(&self) -> [std::ops::Range<usize>; 4] {
        let limit = match &self.channels[..] {
            [left, right, ..] => left.end.min(right.end),
            _ => 0,
        };
        std::array::from_fn(|band| {
            if self.rematrix[band] {
                REMATRIX[band].min(limit)..limit.min(REMATRIX[band + 1])
            } else {
                0..0
            }
        })
    }

    fn undo_rematrix(&mut self) {
        let bands = self.rematrix_ranges();
        let [left, right, ..] = &mut self.channels[..] else {
            unreachable!()
        };
        for k in bands.into_iter().flatten() {
            let (mid, side) = (left.coefficients[k], right.coefficients[k]);
            left.coefficients[k] = mid + side;
            right.coefficients[k] = mid - side;
        }
    }
}

#[test]
fn coding_follows_the_slot_through_dependent_speaker_reordering() {
    use super::ChannelCoding::{FullBand, LowFrequency};
    let config = DecoderConfig {
        fscod: 0,
        bsid: 16,
        acmod: 2,
        lfeon: true,
        // Rear stereo + LFE. The last coded slot sorts before both surrounds.
        chanmap: Some(crate::Eac3ChannelMap::try_new(0x0201, 3).unwrap()),
    };
    let blocks = Blocks::new(config, 1, None);
    let info = blocks.info(&blocks.origin(0..1, 1), None, 1);
    assert_eq!(
        info.channels
            .iter()
            .map(|v| (v.channel, v.coding))
            .collect::<Vec<_>>(),
        [
            (Channel::LowFrequency, LowFrequency),
            (Channel::BackLeft, FullBand),
            (Channel::BackRight, FullBand),
        ]
    );
}

#[test]
fn reused_rematrix_flags_exclude_bands_above_the_current_coupling_boundary() {
    let config = DecoderConfig {
        fscod: 0,
        bsid: 8,
        acmod: 2,
        lfeon: false,
        chanmap: None,
    };
    let mut blocks = Blocks::new(config, 1, None);
    let first = REMATRIX[3];
    blocks.rematrix[3] = true;
    blocks.channels[0].end = first + 1;
    blocks.channels[0].coefficients[first] = 2.;
    blocks.channels[1].coefficients[first] = 1.;
    for (end, active) in [(first, false), (first + 1, true)] {
        blocks.channels[1].end = end;
        blocks.undo_rematrix();
        assert_eq!(
            blocks.info(&blocks.origin(0..1, 1), None, 1).rematrix[3],
            active
        );
        assert_eq!(
            blocks.channels[0].coefficients[first],
            if active { 3. } else { 2. }
        );
    }
}

// Tables 6.25–6.28. Coupling can shorten or remove the upper two bands.
const REMATRIX: [usize; 5] = [13, 25, 37, 61, 253];

/// Line-mode gain word in clause 6.7.2.2. A zero word means unity.
fn dynamic_gain(code: u8) -> f32 {
    let exponent = (code as i8) >> 5;
    f32::from(32 + (code & 31)) / 32.0 * 2.0_f32.powi(i32::from(exponent))
}
