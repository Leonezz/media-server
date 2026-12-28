//! Canonical decoding from the T.81 Annex C code-length histogram.
//! The current code is relative to the first free prefix at its depth.
use std::ops::Range;

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use crate::{HuffmanTable, Precision};

use super::{DecodeResult, entropy::Bits, error::invalid};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex C", semantics = "Annex F.2.2")]
#[wire_scope(position, doc = "One bit of the Huffman code in transmission order.")]
#[wire_computed(decoded, doc = "Symbol returned by the active Huffman table.")]
pub struct Codeword {
    /// Canonical code bits in transmission order.
    pub prefix: u16,
    /// Number of bits in the code, independent of stuffing.
    #[wire(skip)]
    pub length: u8,
    /// Value selected in the DHT symbol array.
    #[wire(skip)]
    pub symbol: u8,
    /// Physical bit range in the compressed image.
    #[wire(skip)]
    pub source: Range<usize>,
}

impl Codeword {
    pub(super) fn read(
        b: &mut impl BitCursor,
        bits: &mut Bits,
        table: &HuffmanTable,
    ) -> DecodeResult<Self> {
        let start = bits.position();
        let mut offset = 0;
        let mut index = 0usize;
        let mut prefix = 0u16;
        for (i, &count) in table.counts.iter().enumerate() {
            let bit =
                b.scope_indexed(Self::F.position, i as u32, |b| bits.bit(b, Self::F.prefix))?;
            prefix = (prefix << 1) | u16::from(bit);
            index = index * 2 + usize::from(bit);
            let count = usize::from(count);
            if index < count {
                let symbol = table.symbols[offset + index];
                b.computed(Self::F.decoded, || (SyntaxValue::UInt(symbol.into()), None));
                return Ok(Self {
                    prefix,
                    length: (i + 1) as u8,
                    symbol,
                    source: start..bits.position(),
                });
            }
            index -= count;
            offset += count;
        }
        Err(b.field_error(Self::F.prefix, invalid("huffman_code", prefix)))
    }

    pub(super) fn dc_width(&self, precision: Precision) -> DecodeResult<u8> {
        if self.symbol > precision as u8 + 3 {
            Err(invalid("dc_category", self.symbol))
        } else {
            Ok(self.symbol)
        }
    }

    pub(super) fn ac(&self, precision: Precision, pass: AcPass) -> DecodeResult<Ac> {
        const CATEGORY_COUNT: u8 = 16;
        const ZRL: u8 = 0xf0;
        let zeros = self.symbol / CATEGORY_COUNT;
        let width = self.symbol % CATEGORY_COUNT;
        match (self.symbol, width) {
            (ZRL, _) => Ok(Ac::SixteenZeros),
            (0, _) => Ok(Ac::End { extra: 0 }),
            (_, 0) if pass != AcPass::Sequential => Ok(Ac::End { extra: zeros }),
            (_, 0) => Err(invalid("ac_run", self.symbol)),
            (_, n) if pass == AcPass::Refine && n != 1 => Err(invalid("refinement_size", n)),
            (_, n) if n > precision as u8 + 2 => Err(invalid("ac_category", n)),
            _ => Ok(Ac::Value { zeros, width }),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AcPass {
    Sequential,
    First,
    Refine,
}

pub(super) enum Ac {
    SixteenZeros,
    End { extra: u8 },
    Value { zeros: u8, width: u8 },
}
