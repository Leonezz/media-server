//! ISO/IEC 11172-3 §2.4.2.7 and §2.4.3.4.6. A channel's bit budget
//! ends at part2_3_length, even when the next channel shares its last byte.

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{DecodeError, main_data::Budget, tables::*};

/// Positive edges index branch nodes. Negative edges encode a leaf as
/// !symbol. Zero is reserved for uninitialized edges during construction.
pub(super) struct Tree<const N: usize>([[i16; 2]; N]);

impl<const N: usize> Tree<N> {
    pub(super) const fn build(dimension: usize, codes: [u32; N]) -> Self {
        let mut nodes = [[0i16; 2]; N];
        let mut next = 1;
        let mut i = 0;
        while i < N {
            let mut node = 0;
            let mut shift = codes[i].ilog2();
            assert!(shift > 0 && shift <= 19);
            loop {
                shift -= 1;
                let bit = ((codes[i] >> shift) & 1) as usize;
                let edge = &mut nodes[node][bit];
                if shift == 0 {
                    assert!(*edge == 0);
                    let symbol = match i.checked_div(dimension) {
                        Some(row) => 16 * row + i % dimension,
                        None => i,
                    };
                    *edge = !(symbol as i16);
                    break;
                }
                assert!(*edge >= 0);
                if *edge == 0 {
                    *edge = next as i16;
                    next += 1;
                }
                node = *edge as usize;
            }
            i += 1;
        }
        // A complete binary tree with N leaves has exactly N-1 branches.
        assert!(next == N - 1);
        Self(nodes)
    }
}

type Book = &'static [[i16; 2]];

fn book(id: u8, bit: usize) -> Result<(Book, usize), DecodeError> {
    let tree: Book = match id {
        1 => &BOOK_1.0,
        2 => &BOOK_2.0,
        3 => &BOOK_3.0,
        5 => &BOOK_5.0,
        6 => &BOOK_6.0,
        7 => &BOOK_7.0,
        8 => &BOOK_8.0,
        9 => &BOOK_9.0,
        10 => &BOOK_10.0,
        11 => &BOOK_11.0,
        12 => &BOOK_12.0,
        13 => &BOOK_13.0,
        15 => &BOOK_15.0,
        16..=23 => &BOOK_16.0,
        24..=31 => &BOOK_24.0,
        _ => return Err(DecodeError::InvalidTable { table: id, bit }),
    };
    Ok((tree, crate::side_info::PairCodebook::linbits(id)))
}

/// Probe just the prefix length before committing the variable-width
/// field. Padding past the end of the probe can never be consumed.
fn probe(tree: Book, budget: &Budget<'_>) -> (u8, usize) {
    let pos = budget.pos;
    let start = pos / 8;
    let bytes = budget.probe;
    let mut word =
        u32::from_be_bytes(bytes[start..start + 4].try_into().expect("padded probe")) << (pos % 8);
    // A malformed prefix must fail identically regardless of bits in the
    // next channel. Nineteen is the longest code in Table B.7.
    let available = (budget.end - pos).min(19);
    word &= !(u32::MAX >> available);
    let mut node = 0;
    let mut width = 0;
    loop {
        let edge = tree[node][(word >> 31) as usize];
        width += 1;
        if edge < 0 {
            return ((!edge) as u8, width);
        }
        node = edge as usize;
        word <<= 1;
    }
}

/// Layer III part-3 Huffman-coded big_values spectral pairs, count1 quadruples, and remaining channel stuffing bits.
#[derive(WireSchema)]
#[wire(
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.7",
    semantics = "2.4.3.4.6",
    reference(spec = media_standards::ISO_11172_3_1993, clause = "Table B.7", role = table)
)]
#[wire_scope(
    pair,
    doc = "Indexed big_values spectral pair (lines 2*i and 2*i+1) decoded using the region's selected Huffman table."
)]
#[wire_scope(
    quad,
    doc = "Indexed count1 quadruple (four consecutive spectral lines in {-1, 0, +1}) decoded using table A (book 32) or table B (book 33)."
)]
#[wire_transient(
    code,
    domain = Contextual,
    binary,
    doc = "Variable-length Huffman codeword (up to 19 bits). Its bit length and the active table_select or count1table_select determine the pair magnitudes or quadruple mask."
)]
#[wire_transient(
    linbits_x,
    domain = Numeric,
    doc = "Unsigned linear escape bits added to x magnitude 15 when the selected table (16..=31) specifies nonzero linbits."
)]
#[wire_transient(
    linbits_y,
    domain = Numeric,
    doc = "Unsigned linear escape bits added to y magnitude 15 when the selected table (16..=31) specifies nonzero linbits."
)]
#[wire_transient(sign_v, domain = Flag, doc = "Sign bit for nonzero count1 sample v (0 = +1, 1 = -1).")]
#[wire_transient(sign_w, domain = Flag, doc = "Sign bit for nonzero count1 sample w (0 = +1, 1 = -1).")]
#[wire_transient(
    sign_x,
    domain = Flag,
    doc = "Sign bit for nonzero big_values or count1 sample x (0 = positive, 1 = negative)."
)]
#[wire_transient(
    sign_y,
    domain = Flag,
    doc = "Sign bit for nonzero big_values or count1 sample y (0 = positive, 1 = negative)."
)]
#[wire_computed(
    table,
    values = crate::side_info::PairCodebook,
    doc = "Active big_values Huffman codebook number (1..=31, excluding reserved 4 and 14) selected for this pair from side_info table_select and region boundaries.",
    semantics = "2.4.2.7"
)]
#[wire_computed(
    v,
    domain = Numeric,
    doc = "Decoded signed count1 spectral value v (-1, 0, or +1) derived from the count1 codeword mask and sign_v.",
    semantics = "2.4.3.4.6"
)]
#[wire_computed(
    w,
    domain = Numeric,
    doc = "Decoded signed count1 spectral value w (-1, 0, or +1) derived from the count1 codeword mask and sign_w.",
    semantics = "2.4.3.4.6"
)]
#[wire_computed(
    x,
    domain = Numeric,
    doc = "Decoded signed spectral value x derived from the Huffman codeword magnitude, optional linbits_x escape value, and sign_x.",
    semantics = "2.4.3.4.6"
)]
#[wire_computed(
    y,
    domain = Numeric,
    doc = "Decoded signed spectral value y derived from the Huffman codeword magnitude, optional linbits_y escape value, and sign_y.",
    semantics = "2.4.3.4.6"
)]
#[wire_scope(
    stuffing,
    local,
    doc = "Bits between the last complete Huffman symbol and the channel's part2_3_length boundary, including a possible partial count1 prefix."
)]
#[wire_transient(
    bits,
    domain = Reserved,
    binary,
    doc = "Unused stuffing bits (up to 64 bits per chunk) remaining within the channel's part2_3_length bit budget.",
    semantics = "2.4.2.7"
)]
struct Symbols;

fn pair(
    b: &mut impl BitCursor,
    budget: &mut Budget<'_>,
    id: u8,
    out: &mut [i16],
) -> Result<(), DecodeError> {
    let f = &Symbols::F;
    let (tree, escape) = book(id, budget.pos)?;
    let (symbol, width) = probe(tree, budget);
    b.computed(f.table, || (SyntaxValue::UInt(id.into()), None));
    budget.read(b, f.code, width)?;
    for (i, value) in out.iter_mut().enumerate() {
        let mut magnitude = i16::from(if i == 0 { symbol >> 4 } else { symbol & 15 });
        if magnitude == 15 && escape != 0 {
            magnitude += budget.read(b, [f.linbits_x, f.linbits_y][i], escape)? as i16;
        }
        if magnitude != 0 && budget.read(b, [f.sign_x, f.sign_y][i], 1)? != 0 {
            magnitude = -magnitude;
        }
        *value = magnitude;
        b.computed([f.x, f.y][i], || (SyntaxValue::Int(magnitude.into()), None));
    }
    Ok(())
}

pub(super) fn decode(
    b: &mut impl BitCursor,
    budget: &mut Budget<'_>,
    pairs: usize,
    regions: [(usize, u8); 3],
    table_b: bool,
    lines: &mut [i16; 576],
) -> Result<usize, DecodeError> {
    let f = &Symbols::F;
    let mut line = 0;
    for (end, id) in regions {
        let limit = end.min(2 * pairs);
        if id == 0 {
            line = limit;
            continue;
        }
        while line < limit {
            b.scope_indexed(f.pair, (line / 2) as u32, |b| {
                pair(b, budget, id, &mut lines[line..line + 2])
            })?;
            line += 2;
        }
    }

    let mut quad = 0;
    let tree: Book = if table_b { &BOOK_33.0 } else { &BOOK_32.0 };
    while line + 4 <= 576 && budget.pos < budget.end {
        let (symbol, width) = probe(tree, budget);
        // A trailing incomplete count1 code (including its signs) belongs
        // to stuffing. Do not borrow even a single bit from the next part2.
        if width + symbol.count_ones() as usize > budget.end - budget.pos {
            break;
        }
        b.scope_indexed(f.quad, quad, |b| {
            budget.read(b, f.code, width)?;
            let signs = [f.sign_v, f.sign_w, f.sign_x, f.sign_y];
            for i in 0..4 {
                let value = if symbol & (8 >> i) == 0 {
                    0
                } else if budget.read(b, signs[i], 1)? != 0 {
                    -1
                } else {
                    1
                };
                lines[line + i] = value;
                b.computed([f.v, f.w, f.x, f.y][i], || {
                    (SyntaxValue::Int(value.into()), None)
                });
            }
            Ok::<_, DecodeError>(())
        })?;
        quad += 1;
        line += 4;
    }
    let stuffing = budget.end - budget.pos;
    for i in 0..stuffing.div_ceil(64) {
        b.scope_indexed(f.stuffing, i as u32, |b| {
            budget.read(b, f.bits, (budget.end - budget.pos).min(64))
        })?;
    }
    Ok(stuffing)
}
