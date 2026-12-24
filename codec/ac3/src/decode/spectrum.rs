use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{SpectrumInfo, block::invalid, coupling::Coupling, remaining};
use crate::Ac3Error;

#[derive(WireSchema)]
#[wire_transient(cplexpstr)]
#[wire_scope(strategy)]
#[wire_transient(chexpstr)]
#[wire_transient(lfeexpstr)]
#[wire_scope(bandwidth)]
#[wire_transient(chbwcod)]
#[wire_scope(coupling)]
#[wire_scope(channel)]
#[wire_scope(lfe)]
#[wire_transient(cplabsexp)]
#[wire_transient(absexp)]
#[wire_transient(lfeabsexp)]
#[wire_scope(group)]
#[wire_transient(cplexps)]
#[wire_transient(exps)]
#[wire_transient(lfeexps)]
#[wire_transient(gainrng)]
#[wire_scope(bin)]
#[wire_transient(group_code)]
#[wire_transient(mantissa_code)]
#[wire_transient(mantissa)]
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
