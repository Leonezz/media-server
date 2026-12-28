//! T.81 F.2 and G.2. Each restart interval begins with independent
//! DC predictions and no pending end-of-band run.
use std::ops::Range;

use wire_codec::{BitCursor, WireSchema};

use crate::{HuffmanTable, Precision, ScanHeader, tables::BLOCK_LEN};

use super::{
    AdditionalBits, BlockScan, Codeword, Correction, DecodeResult, Token,
    entropy::Bits,
    error::invalid,
    huffman::{Ac, AcPass},
    idct::Block,
    plan::Coding,
};

#[derive(Clone)]
pub(super) struct EndRun {
    remaining: u16,
    pub source: Range<usize>,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex F.2.2", syntax = "Annex G.2")]
#[wire_scope(dc, doc = "DC difference size and amplitude.")]
#[wire_scope(
    ac,
    doc = "Run and amplitude or end-of-band extension at this spectral index."
)]
#[wire_scope(code, doc = "Huffman code for this symbol.")]
#[wire_scope(extra, doc = "Additional bits following the Huffman code.")]
#[wire_scope(
    correction,
    doc = "One successive approximation bit at this coefficient index."
)]
pub(super) struct BlockReader<'a> {
    #[wire(skip)]
    pub header: &'a ScanHeader,
    #[wire(skip)]
    pub precision: Precision,
    #[wire(skip)]
    pub bits: &'a mut Bits,
    #[wire(skip)]
    pub trace: Option<&'a mut BlockScan>,
}

fn coefficient(value: i32) -> DecodeResult<i16> {
    i16::try_from(value).map_err(|_| invalid("coefficient", value))
}

impl BlockReader<'_> {
    pub fn read(
        &mut self,
        b: &mut impl BitCursor,
        coding: Coding<'_>,
        block: &mut Block,
        predictor: &mut i32,
        pending: &mut Option<EndRun>,
    ) -> DecodeResult<()> {
        match coding {
            Coding::Sequential { dc, ac } => {
                self.dc(b, dc, &mut block[0], predictor)?;
                self.ac(b, ac, block, pending, AcPass::Sequential)
            }
            Coding::DcFirst(table) => self.dc(b, table, &mut block[0], predictor),
            Coding::DcRefine => self.correct(b, 0, &mut block[0]),
            Coding::AcFirst(table) => self.ac(b, table, block, pending, AcPass::First),
            Coding::AcRefine(table) => self.ac(b, table, block, pending, AcPass::Refine),
        }
    }

    fn dc(
        &mut self,
        b: &mut impl BitCursor,
        table: &HuffmanTable,
        dc: &mut i16,
        predictor: &mut i32,
    ) -> DecodeResult<()> {
        let f = Self::F;
        b.scope(f.dc, |b| {
            let (code, width) = b.scope(f.code, |b| {
                let code = Codeword::read(b, self.bits, table)?;
                let width = code
                    .dc_width(self.precision)
                    .map_err(|e| b.field_error(Codeword::F.prefix, e))?;
                Ok::<_, super::DecodeError>((code, width))
            })?;
            let magnitude = b.scope(f.extra, |b| AdditionalBits::read(b, self.bits, width))?;
            let value = *predictor + magnitude.signed();
            if let Some(trace) = &mut self.trace {
                trace.dc_predictor = Some(*predictor);
                trace.tokens.push(Token::Dc { code, magnitude });
            }
            // The previous value has already fit in i16 and widths are
            // at most 15 bits. Shifting by at most 13 is safe in i32.
            *dc = coefficient(value << self.header.low)?;
            *predictor = value;
            Ok(())
        })
    }

    fn correct(&mut self, b: &mut impl BitCursor, k: usize, value: &mut i16) -> DecodeResult<()> {
        let correction = b.scope_indexed(Self::F.correction, k as u32, |b| {
            Correction::read(b, self.bits, k)
        })?;
        if correction.bit {
            let delta = 1i32 << self.header.low;
            let previous = i32::from(*value);
            // DC uses an arithmetic point transform. AC refines magnitude.
            *value = coefficient(if k == 0 {
                previous | delta
            } else if previous < 0 {
                previous - delta
            } else {
                previous + delta
            })?;
        }
        if let Some(trace) = &mut self.trace {
            trace.tokens.push(Token::Correction(correction));
        }
        Ok(())
    }

    fn correct_tail(
        &mut self,
        b: &mut impl BitCursor,
        block: &mut Block,
        start: usize,
        end: usize,
    ) -> DecodeResult<()> {
        for (index, value) in block.iter_mut().enumerate().take(end + 1).skip(start) {
            if *value != 0 {
                self.correct(b, index, value)?;
            }
        }
        Ok(())
    }

    fn ac(
        &mut self,
        b: &mut impl BitCursor,
        table: &HuffmanTable,
        block: &mut Block,
        pending: &mut Option<EndRun>,
        pass: AcPass,
    ) -> DecodeResult<()> {
        let f = Self::F;
        let refine = pass == AcPass::Refine;
        let mut k = usize::from(self.header.start).max(1);
        let end = usize::from(self.header.end);
        if let Some(run) = pending {
            if let Some(trace) = &mut self.trace {
                trace.inherited_eob = Some(run.source.clone());
            }
            run.remaining -= 1;
            if run.remaining == 0 {
                *pending = None;
            }
            if refine {
                self.correct_tail(b, block, k, end)?;
            }
            return Ok(());
        }
        while k <= end {
            let first_bit = self.bits.position();
            let (symbol, additional) = b.scope_indexed(f.ac, k as u32, |b| {
                let (code, symbol) = b.scope(f.code, |b| {
                    let code = Codeword::read(b, self.bits, table)?;
                    let symbol = code
                        .ac(self.precision, pass)
                        .map_err(|e| b.field_error(Codeword::F.prefix, e))?;
                    Ok::<_, super::DecodeError>((code, symbol))
                })?;
                let size = match symbol {
                    Ac::Value { width, .. } => width,
                    Ac::End { extra } => extra,
                    Ac::SixteenZeros => 0,
                };
                let extra = b.scope(f.extra, |b| AdditionalBits::read(b, self.bits, size))?;
                let value = match symbol {
                    Ac::End { .. } => i32::from(extra.raw),
                    _ => extra.signed(),
                };
                if let Some(trace) = &mut self.trace {
                    trace.tokens.push(Token::Ac {
                        start: k as u8,
                        code,
                        extra,
                    });
                }
                Ok::<_, super::DecodeError>((symbol, value))
            })?;
            let (mut zeros, next) = match symbol {
                Ac::End { extra } => {
                    // EOBRUN includes this block. No run may cross a restart.
                    let remaining = (1u16 << extra) + additional as u16 - 1;
                    if remaining != 0 {
                        *pending = Some(EndRun {
                            remaining,
                            source: first_bit..self.bits.position(),
                        });
                    }
                    if refine {
                        self.correct_tail(b, block, k, end)?;
                    }
                    break;
                }
                Ac::SixteenZeros => (16, None),
                Ac::Value { zeros, .. } => {
                    (zeros, Some(coefficient(additional << self.header.low)?))
                }
            };
            // A newly significant sign bit precedes corrections to older
            // coefficients. Only zero positions count towards the run.
            while zeros != 0 || next.is_some() {
                if k > end {
                    return Err(invalid("ac_run_past_band", k as i64));
                }
                if refine && block[k] != 0 {
                    self.correct(b, k, &mut block[k])?;
                } else if zeros != 0 {
                    zeros -= 1;
                } else if let Some(value) = next {
                    block[k] = value;
                    k += 1;
                    break;
                }
                k += 1;
            }
        }
        debug_assert!(k <= BLOCK_LEN);
        Ok(())
    }
}
