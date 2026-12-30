use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{SpectrumInfo, block::invalid, coupling::Coupling, remaining};
use crate::Ac3Error;

#[derive(wire_codec::InspectLabel)]
#[inspect(table = "ac3.exponent_strategy", spec = media_standards::ETSI_TS_102_366_V141, clause = "Table 6.4")]
#[repr(u8)]
pub(super) enum ExponentStrategy {
    /// Reuse the exponents from the preceding block.
    Reuse = 0,
    /// Three exponents per differential group, one transform bin each.
    D15 = 1,
    /// Six exponents per group, two bins per differential step.
    D25 = 2,
    /// Twelve exponents per group, four bins per differential step.
    D45 = 3,
}

wire_codec::value_table! {
    pub(super) LfeExponentStrategy, "ac3.lfeexpstr", media_standards::ETSI_TS_102_366_V141, "Table 6.5",
    [
        (Exact(ExponentStrategy::Reuse as u64), Assigned, "Reuse", "Reuse the preceding LFE exponents."),
        (Exact(ExponentStrategy::D15 as u64), Assigned, "D15", "Two groups of three follow the absolute exponent for bin zero."),
    ]
}

wire_codec::value_table! {
    GainRange, "ac3.gainrng", media_standards::ETSI_TS_102_366_V141, "Table 6.33a",
    [
        (Exact(0), Assigned, "At least 0.5 or unknown", "Peak magnitude is at least one half, or the encoder did not measure the peak."),
        (Exact(1), Assigned, "0.25 to <0.5", "Peak magnitude is at least one quarter and below one half."),
        (Exact(2), Assigned, "0.125 to <0.25", "Peak magnitude is at least one eighth and below one quarter."),
        (Exact(3), Assigned, "Below 0.125", "Peak magnitude is below one eighth."),
    ]
}

/// AC-3 audio block spectral exponent strategies, channel bandwidth codes, differential exponent groups, gain ranges, and quantized mantissas.
#[derive(WireSchema)]
#[wire(
    id = "spectrum",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.3",
    semantics = "4.4.3",
    reference(spec = media_standards::ETSI_TS_102_366_V141, clause = "6.3", role = semantics)
)]
#[wire_transient(
    cplexpstr,
    values = ExponentStrategy,
    doc = "Two-bit coupling exponent strategy (0 = reuse, 1 = D15, 2 = D25, 3 = D45).",
    table = "Table 6.4",
    constraint = "4.4.3",
    note = "Cannot be 0 (reuse) when coupling newly activates or its bin range changes."
)]
#[wire_scope(strategy, doc = "Per-full-bandwidth-channel exponent strategy entry.")]
#[wire_transient(
    chexpstr,
    values = ExponentStrategy,
    doc = "Two-bit full-bandwidth channel exponent strategy (0 = reuse, 1 = D15, 2 = D25, 3 = D45).",
    table = "Table 6.4",
    constraint = "4.4.3",
    note = "Cannot be 0 (reuse) in block 0 or when a coupled channel's end bin changes to the coupling start bin."
)]
#[wire_transient(
    lfeexpstr,
    values = LfeExponentStrategy,
    doc = "One-bit LFE exponent strategy (0 = reuse, 1 = D15); always covers bins 0..7.",
    table = "Table 6.5",
    informative = "Table 6.4",
    constraint = "4.4.3",
    note = "Only reuse and D15 are shared with the full-bandwidth strategies. Block 0 cannot reuse exponents."
)]
#[wire_scope(
    bandwidth,
    doc = "Per-uncoupled-channel bandwidth code entry, present when chexpstr is nonzero."
)]
#[wire_transient(
    chbwcod,
    domain = Numeric,
    doc = "Six-bit channel bandwidth code setting the exclusive end transform bin to 73 + 3 * chbwcod.",
    constraint = "4.4.3",
    note = "Valid values are 0..=60 (end bin 73..=253)."
)]
#[wire_scope(
    coupling,
    doc = "Coupling channel absolute reference exponent and differential exponent groups."
)]
#[wire_scope(
    channel,
    doc = "Full-bandwidth channel absolute exponent, differential exponent groups, and gain range code."
)]
#[wire_scope(
    lfe,
    doc = "LFE channel absolute exponent and differential exponent groups."
)]
#[wire_transient(
    cplabsexp,
    domain = Numeric,
    doc = "Four-bit coupling absolute reference exponent (multiplied by 2 with an implicit zero LSB; does not itself encode a bin)."
)]
#[wire_transient(
    absexp,
    domain = Numeric,
    doc = "Four-bit absolute exponent for transform bin 0 of a full-bandwidth channel and starting point for differential groups."
)]
#[wire_transient(
    lfeabsexp,
    domain = Numeric,
    doc = "Four-bit absolute exponent for transform bin 0 of the LFE channel and starting point for differential groups."
)]
#[wire_scope(
    group,
    doc = "Indexed 7-bit packed differential exponent triplet (three base-5 steps in -2..=+2)."
)]
#[wire_transient(
    cplexps,
    domain = Contextual,
    doc = "Three base-5 steps relative to the previous coupling exponent. cplexpstr sets the bins per step.",
    constraint = "6.3",
    note = "Must be < 125 and keep every decoded exponent in 0..=24."
)]
#[wire_transient(
    exps,
    domain = Contextual,
    doc = "Three base-5 steps relative to the previous channel exponent. chexpstr sets the bins per step.",
    constraint = "6.3",
    note = "Must be < 125 and keep every decoded exponent in 0..=24."
)]
#[wire_transient(
    lfeexps,
    domain = Contextual,
    doc = "Three base-5 steps from the preceding LFE exponent, each changing the exponent by digit minus two.",
    constraint = "6.3",
    note = "Must be < 125 and keep every decoded exponent in 0..=24."
)]
#[wire_transient(
    gainrng,
    values = GainRange,
    doc = "Two-bit channel gain range code transmitted after each full-bandwidth channel's exponents."
)]
#[wire_scope(
    bin,
    doc = "Transform bin index at which a mantissa or packed mantissa group word is read from the bit stream."
)]
#[wire_transient(
    group_code,
    domain = Contextual,
    doc = "The bin BAP selects a triplet in base 3 (1), a triplet in base 5 (2) or a pair in base 11 (4). Only the first bin consumes the group.",
    table = "Table 6.17",
    constraint = "6.3",
    note = "Code must be strictly less than 27 (BAP 1), 125 (BAP 2), or 121 (BAP 4)."
)]
#[wire_transient(
    mantissa_code,
    domain = Contextual,
    doc = "Ungrouped symmetric quantizer code (3 bits < 7 for BAP 3; 4 bits < 15 for BAP 5).",
    table = "Table 6.17",
    constraint = "6.3",
    note = "All-ones code (7 for BAP 3, 15 for BAP 5) is invalid."
)]
#[wire_transient(
    mantissa,
    domain = Contextual,
    doc = "Signed mantissa scaled by 2^(1 - width). The bin BAP selects the width from 5 through 16 bits.",
    table = "Table 6.17"
)]
struct Syntax;

/// All persistent fields here are scoped to the six blocks of one sync frame.
pub(super) struct Spectrum {
    pub start: usize,
    pub end: usize,
    strategy: u8,
    pub switch: bool,
    pub dither: bool,
    pub gain_range: u8,
    pub fine: u8,
    pub fast_gain_code: u8,
    pub snr_offset: i16,
    pub delta: [i16; 50],
    pub exponents: [u8; 256],
    pub bap: [u8; 256],
    pub coefficients: [f32; 256],
    mantissa_bits: usize,
}

impl Spectrum {
    pub fn new() -> Self {
        Self {
            start: 0,
            end: 0,
            strategy: 0,
            switch: false,
            dither: false,
            gain_range: 0,
            fine: 0,
            fast_gain_code: 0,
            snr_offset: 0,
            delta: [0; 50],
            exponents: [0; 256],
            bap: [0; 256],
            coefficients: [0.; 256],
            mantissa_bits: 0,
        }
    }

    pub fn info(&self) -> SpectrumInfo {
        SpectrumInfo {
            start_bin: self.start as u16,
            end_bin: self.end as u16,
            exponent_strategy: self.strategy,
            exponents: self.exponents[self.start..self.end].to_vec(),
            bit_allocation: self.bap[self.start..self.end].to_vec(),
            mantissa_bits: self.mantissa_bits,
            snr_offset: self.snr_offset,
            fast_gain_code: self.fast_gain_code,
        }
    }

    pub fn read_exponents(
        b: &mut impl BitCursor,
        block: u8,
        channels: &mut [Self],
        full_band: usize,
        cpl: &mut Coupling,
        plan: Option<&super::plan::BlockPlan>,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let (full, lfe) = channels.split_at_mut(full_band);
        if cpl.active {
            let coupled = &mut cpl.spectrum;
            let needed = cpl.newly_active || cpl.start != coupled.start || cpl.end != coupled.end;
            coupled.strategy = match plan {
                Some(p) => checked_strategy(block, f.cplexpstr, p.coupling_exponents, needed)?,
                None => strategy(b, block, f.cplexpstr, 2, needed)?,
            };
            coupled.start = cpl.start;
            coupled.end = cpl.end;
        }
        for (idx, spectrum) in full.iter_mut().enumerate() {
            let required = block == 0 || (cpl.includes(idx) && spectrum.end != cpl.start);
            spectrum.strategy = match plan {
                Some(p) => checked_strategy(block, f.chexpstr, p.exponents[idx], required)?,
                None => b.scope_indexed(f.strategy, idx as u32, |b| {
                    strategy(b, block, f.chexpstr, 2, required)
                })?,
            };
        }
        if let Some(lfe) = lfe.first_mut() {
            lfe.strategy = match plan {
                Some(p) => checked_strategy(block, f.lfeexpstr, p.lfe, block == 0)?,
                None => strategy(b, block, f.lfeexpstr, 1, block == 0)?,
            };
            lfe.end = 7;
        }
        for (idx, spectrum) in full.iter_mut().enumerate() {
            if spectrum.strategy != 0 {
                spectrum.end = if cpl.includes(idx) {
                    cpl.start
                } else {
                    let code = b.scope_indexed(f.bandwidth, idx as u32, |b| {
                        b.try_map_bits(f.chbwcod, 6, |v| {
                            if v > 60 {
                                Err(invalid(block, f.chbwcod, v as i32))
                            } else {
                                Ok(v as u8)
                            }
                        })
                    })?;
                    73 + 3 * usize::from(code)
                };
            }
        }

        if cpl.active && cpl.spectrum.strategy != 0 {
            b.scope(f.coupling, |b| {
                cpl.spectrum
                    .expand_exponents(b, block, f.cplabsexp, f.cplexps)
            })?;
        }
        for (idx, spectrum) in full.iter_mut().enumerate() {
            if spectrum.strategy != 0 {
                b.scope_indexed(f.channel, idx as u32, |b| {
                    spectrum.expand_exponents(b, block, f.absexp, f.exps)?;
                    spectrum.gain_range = b.u8_bits(f.gainrng, 2)?;
                    Ok::<_, Ac3Error>(())
                })?;
            }
        }
        if let Some(lfe) = lfe.first_mut()
            && lfe.strategy != 0
        {
            b.scope(f.lfe, |b| {
                lfe.expand_exponents(b, block, f.lfeabsexp, f.lfeexps)
            })?;
        }
        Ok(())
    }

    fn expand_exponents(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        absolute: FieldSpec,
        packed: FieldSpec,
    ) -> Result<(), Ac3Error> {
        // Each 7-bit word carries three base-5 differences. D15/D25/D45
        // replicate each result across one, two or four transform bins.
        let repeats = 1usize << (self.strategy - 1);
        let mut exponent = i32::from(b.u8_bits(absolute, 4)?);
        let mut bin = self.start;
        if bin == 0 {
            self.exponents[0] = exponent as u8;
            bin = 1;
        } else {
            // The coupling reference has an implicit zero LSB. It does not
            // itself describe a coefficient.
            exponent *= 2;
        }
        let groups = (self.end - bin).div_ceil(3 * repeats);
        for idx in 0..groups {
            b.scope_indexed(Syntax::F.group, idx as u32, |b| {
                b.try_map_bits(packed, 7, |v| {
                    if v >= 125 {
                        return Err(invalid(block, packed, v as i32));
                    }
                    for divisor in [25, 5, 1] {
                        exponent += (v as i32 / divisor) % 5 - 2;
                        if bin < self.end {
                            if !(0..=24).contains(&exponent) {
                                return Err(invalid(block, packed, exponent));
                            }
                            let next = (bin + repeats).min(self.end);
                            self.exponents[bin..next].fill(exponent as u8);
                            bin = next;
                        }
                    }
                    Ok(v as u8)
                })
            })?;
        }
        Ok(())
    }
}

pub(super) fn strategy(
    b: &mut impl BitCursor,
    block: u8,
    field: FieldSpec,
    bits: u32,
    required: bool,
) -> Result<u8, Ac3Error> {
    b.try_map_bits(field, bits, |v| {
        checked_strategy(block, field, v as u8, required)
    })
}

fn checked_strategy(block: u8, field: FieldSpec, v: u8, required: bool) -> Result<u8, Ac3Error> {
    if v == 0 && required {
        Err(invalid(block, field, 0))
    } else {
        Ok(v)
    }
}

/// A deterministic noise stream per sync frame makes random access
/// reproducible after one frame of pre-roll. Clause 6.3.4 allows any
/// uniform noise source, with an optimal peak of 1/sqrt(2).
pub(super) struct Dither(u32);

impl Dither {
    pub fn new(seed: u16) -> Self {
        // Vary the start of the sequence with the coded signal. This keeps
        // the noise from repeating at the frame rate on changing content.
        Self(0xa3c0_0000 | u32::from(seed))
    }

    pub fn value(&mut self, exponent: u8) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        let sample = (self.0 as i32) as f32 * (std::f32::consts::FRAC_1_SQRT_2 / 2147483648.);
        sample / (1u32 << exponent) as f32
    }
}

#[derive(Default)]
struct Group {
    code: u8,
    divisor: u8,
}

impl Group {
    fn next(&mut self, radix: u8) -> u8 {
        let digit = self.code / self.divisor;
        self.code %= self.divisor;
        self.divisor /= radix;
        digit
    }
}

#[derive(Default)]
pub(super) struct Mantissas {
    triples_3: Group,
    triples_5: Group,
    pairs_11: Group,
}

impl Mantissas {
    pub fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        spectrum: &mut Spectrum,
        noise: &mut Dither,
    ) -> Result<(), Ac3Error> {
        let initial = remaining(b);
        spectrum.coefficients.fill(0.);
        for bin in spectrum.start..spectrum.end {
            let bap = spectrum.bap[bin];
            let exponent = spectrum.exponents[bin];
            spectrum.coefficients[bin] = if bap == 0 {
                if spectrum.dither {
                    noise.value(exponent)
                } else {
                    0.
                }
            } else {
                let mantissa = self.read_mantissa(b, block, bin as u32, bap)?;
                mantissa / (1u32 << exponent) as f32
            };
        }
        spectrum.mantissa_bits = initial - remaining(b);
        Ok(())
    }

    fn read_mantissa(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        bin: u32,
        bap: u8,
    ) -> Result<f32, Ac3Error> {
        let f = Syntax::F;
        // Table 6.17. Only the first coefficient using a packed word
        // consumes bits. Its other digits can belong to later channels.
        let (group, levels, divisor, width) = match bap {
            1 => (&mut self.triples_3, 3, 9, 5),
            2 => (&mut self.triples_5, 5, 25, 7),
            4 => (&mut self.pairs_11, 11, 11, 7),
            3 | 5 => {
                let width = if bap == 3 { 3 } else { 4 };
                let levels = (1 << width) - 1;
                let digit = b.scope_indexed(f.bin, bin, |b| {
                    quantizer_code(b, block, f.mantissa_code, width, levels)
                })?;
                return Ok(symmetric(digit, levels));
            }
            6..=15 => {
                let width = if bap <= 13 { bap - 1 } else { 2 * bap - 14 };
                let signed =
                    b.scope_indexed(f.bin, bin, |b| b.signed_bits(f.mantissa, u32::from(width)))?;
                return Ok(signed as f32 / (1u32 << (width - 1)) as f32);
            }
            _ => unreachable!("nonzero BAP derived from table 6.16"),
        };
        if group.divisor == 0 {
            group.code = b.scope_indexed(f.bin, bin, |b| {
                quantizer_code(b, block, f.group_code, width, divisor * levels)
            })?;
            group.divisor = divisor;
        }
        Ok(symmetric(group.next(levels), levels))
    }
}

fn symmetric(digit: u8, levels: u8) -> f32 {
    (f32::from(digit * 2 + 1) - f32::from(levels)) / f32::from(levels)
}

fn quantizer_code(
    b: &mut impl BitCursor,
    block: u8,
    field: FieldSpec,
    width: u32,
    limit: u8,
) -> Result<u8, Ac3Error> {
    b.try_map_bits(field, width, |v| {
        if v >= u64::from(limit) {
            Err(invalid(block, field, v as i32))
        } else {
            Ok(v as u8)
        }
    })
}
