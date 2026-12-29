//! Noiseless decoding of scalefactor deltas and spectral pairs/quads.
//! ISO/IEC 14496-3 §4.6.3.3, Tables 4.94, 4.95.

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

use super::{DecodeError, books::BOOKS, syntax::Input};

/// Huffman-coded spectral tuple, sign bits, and codebook-11 escape sequence elements.
#[derive(WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2",
    semantics = "4.6.3"
)]
#[wire_scope(
    tuple,
    doc = "One Huffman-coded 4-tuple (codebooks 1..=4) or 2-tuple (codebooks 5..=11) of quantized spectral lines."
)]
#[wire_transient(
    codeword,
    domain = Contextual,
    binary,
    doc = "Variable-length Huffman codeword indexing a 2-tuple or 4-tuple in the section's spectral codebook (1..=11)."
)]
#[wire_transient(
    sign_w,
    domain = Flag,
    doc = "1-bit sign flag for line w of an unsigned 4-tuple (codebooks 3..=4), present when w != 0 (1 negates)."
)]
#[wire_transient(
    sign_x,
    domain = Flag,
    doc = "1-bit sign flag for line x of an unsigned 4-tuple (codebooks 3..=4), present when x != 0 (1 negates)."
)]
#[wire_transient(
    sign_y,
    domain = Flag,
    doc = "1-bit sign flag for line y of an unsigned tuple (codebooks 3..=4, 7..=11), present when y != 0 (1 negates)."
)]
#[wire_transient(
    sign_z,
    domain = Flag,
    doc = "1-bit sign flag for line z of an unsigned tuple (codebooks 3..=4, 7..=11), present when z != 0 (1 negates)."
)]
#[wire_scope(
    escape,
    doc = "One codebook-11 escape sequence replacing an unsigned magnitude of 16."
)]
#[wire_transient(
    escape_prefix,
    domain = Numeric,
    binary,
    constraint = "4.6.3",
    note = "At most 8 leading one bits; 9 or more imply magnitude >= 8192.",
    doc = "Unary prefix of N consecutive 1-bits setting escape_word width to N + 4 bits."
)]
#[wire_transient(
    escape_separator,
    domain = Fixed,
    constraint = "4.6.3",
    note = "Always 0.",
    doc = "Terminating 0-bit separating escape_prefix from escape_word."
)]
#[wire_transient(
    escape_word,
    domain = Numeric,
    binary,
    doc = "(N + 4)-bit unsigned remainder combined with 2^(N + 4) to form the escaped spectral magnitude."
)]
#[wire_computed(
    w,
    domain = Numeric,
    doc = "First signed quantized spectral coefficient of a 4-tuple (codebooks 1..=4), unpacked from the Huffman index in base 3 with bias 1 (signed) or sign_w (unsigned)."
)]
#[wire_computed(
    x,
    domain = Numeric,
    doc = "Second signed quantized spectral coefficient of a 4-tuple (codebooks 1..=4), unpacked from the Huffman index in base 3 with bias 1 (signed) or sign_x (unsigned)."
)]
#[wire_computed(
    y,
    domain = Numeric,
    doc = "Third coefficient of a 4-tuple (codebooks 1..=4) or first of a 2-tuple (codebooks 5..=11), unpacked in codebook radix with sign_y and codebook-11 escape applied."
)]
#[wire_computed(
    z,
    domain = Numeric,
    doc = "Fourth coefficient of a 4-tuple (codebooks 1..=4) or second of a 2-tuple (codebooks 5..=11), unpacked in codebook radix with sign_z and codebook-11 escape applied."
)]
struct Symbols;

fn symbol(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    field: FieldSpec,
    codebook: u8,
) -> Result<u16, DecodeError> {
    // Only probe to determine the width. The cursor must accept that many
    // real bits before the symbol can be used, even at the end of a packet.
    let (index, width) = BOOKS[usize::from(codebook)].lookup(input.lookahead());
    input.bits(b, field, width)?;
    Ok(index)
}

pub(super) fn delta(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    field: FieldSpec,
) -> Result<i16, DecodeError> {
    Ok(symbol(b, input, field, 0)? as i16 - 60)
}

fn escape(b: &mut impl BitCursor, input: &mut Input<'_>) -> Result<i16, DecodeError> {
    let f = &Symbols::F;
    let ones = input.lookahead().leading_ones().min(9);
    if ones > 0 {
        let start = input.pos;
        input.bits(b, f.escape_prefix, ones)?;
        if ones > 8 {
            // Nine ones already imply a magnitude of at least 8192.
            return Err(input.invalid(b, f.escape_prefix, start, ones));
        }
    }
    input.flag(b, f.escape_separator)?;
    let width = 4 + ones;
    Ok((1 << width) + input.bits(b, f.escape_word, width)? as i16)
}

pub(super) fn spectral(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    codebook: u8,
    lines: &mut [i16],
) -> Result<(), DecodeError> {
    let (width, radix, bias) = match codebook {
        1 | 2 => (4, 3, 1),
        3 | 4 => (4, 3, 0),
        5 | 6 => (2, 9, 4),
        7 | 8 => (2, 8, 0),
        9 | 10 => (2, 13, 0),
        11 => (2, 17, 0),
        _ => unreachable!("section uses a pseudo-codebook"),
    };
    let f = &Symbols::F;
    let signs = [f.sign_w, f.sign_x, f.sign_y, f.sign_z];
    let values = [f.w, f.x, f.y, f.z];
    for (i, tuple) in lines.chunks_exact_mut(width).enumerate() {
        b.scope_indexed(f.tuple, i as u32, |b| {
            let mut index = symbol(b, input, f.codeword, codebook)?;
            for line in tuple.iter_mut().rev() {
                *line = (index % radix) as i16 - bias;
                index /= radix;
            }
            if bias == 0 {
                for (line, &sign) in tuple.iter_mut().zip(&signs[4 - width..]) {
                    if *line != 0 && input.flag(b, sign)? {
                        *line = -*line;
                    }
                }
            }
            // All signs precede both escape sequences.
            if codebook == 11 {
                for (j, line) in tuple.iter_mut().enumerate() {
                    if line.abs() == 16 {
                        let magnitude =
                            b.scope_indexed(f.escape, j as u32, |b| escape(b, input))?;
                        *line = line.signum() * magnitude;
                    }
                }
            }
            for (&line, &field) in tuple.iter().zip(&values[4 - width..]) {
                b.computed(field, || (SyntaxValue::Int(line.into()), None));
            }
            Ok::<_, DecodeError>(())
        })?;
    }
    Ok(())
}
