//! CAVLC, H.264 §9.2. A coefficient list is returned in *scan* order.
//! The syntax sends its non-zero entries in reverse order.

use wire_codec::{BitCursor, SyntaxValue};

use super::{Category, Invalid, Neighbours, Precision, Result, Syntax, limited_ue, value, vlc};

// Table 9-4. Separate codebooks apply when no chroma pattern is sent.
#[rustfmt::skip]
const COLOUR: [[u8; 48]; 2] = [
    [0,16,1,2,4,8,32,3,5,10,12,15,47,7,11,13,14,6,9,31,35,37,42,44,
     33,34,36,40,39,43,45,46,17,18,20,24,19,21,26,28,23,27,29,30,22,25,38,41],
    [47,31,15,0,23,27,29,30,7,11,13,14,39,43,45,46,16,3,5,10,12,19,21,26,
     28,35,37,42,44,1,2,4,8,17,18,20,24,6,9,22,25,32,33,34,36,40,38,41],
];
#[rustfmt::skip]
const MONO: [[u8; 16]; 2] = [
    [0,1,2,4,8,3,5,10,12,15,7,11,13,14,6,9],
    [15,0,7,11,13,14,3,5,10,12,1,2,4,8,6,9],
];

pub(super) fn pattern(c: &mut impl BitCursor, intra: bool, chroma: bool) -> Result<u8> {
    let code = limited_ue(c, if chroma { 47 } else { 15 }, "coded_block_pattern")?;
    Ok(if chroma {
        COLOUR[usize::from(intra)][usize::from(code)]
    } else {
        MONO[usize::from(intra)][usize::from(code)]
    })
}

fn symbol(c: &mut impl BitCursor, tree: &[[i8; 2]]) -> Result<u8> {
    let mut at = 0;
    loop {
        let bit = c.bit(Syntax::F.code_bit)?;
        let next = tree[at][usize::from(bit)];
        if next < 0 {
            return Ok(!next as u8);
        }
        if next == 0 {
            return Err(c.field_error(Syntax::F.code_bit, Invalid("CAVLC codeword")));
        }
        at = next as usize;
    }
}

fn token(
    c: &mut impl BitCursor,
    cat: Category,
    n: Neighbours,
    size: usize,
) -> Result<(usize, usize)> {
    let nc = match (n.left, n.top) {
        (Some(a), Some(b)) => (a + b + 1) >> 1,
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => 0,
    };
    let packed = if cat == Category::ChromaDc {
        symbol(c, vlc::TOKEN[if size == 8 { 4 } else { 3 }])?
    } else if nc < 8 {
        let column = usize::from(nc >= 2) + usize::from(nc >= 4);
        symbol(c, vlc::TOKEN[column])?
    } else {
        let code = c.u8_bits(Syntax::F.code_num, 6)?;
        if code == 3 { 0 } else { code + 4 }
    };
    let total = usize::from(packed >> 2);
    let trailing = usize::from(packed & 3);
    if trailing > total || total > size {
        return Err(Invalid("coeff_token"));
    }
    c.computed(Syntax::F.total_coeff, || {
        (SyntaxValue::UInt(total as u64), None)
    });
    c.computed(Syntax::F.trailing_ones, || {
        (SyntaxValue::UInt(trailing as u64), None)
    });
    Ok((total, trailing))
}

fn level(
    c: &mut impl BitCursor,
    length: &mut u32,
    skip_one: bool,
    precision: Precision,
) -> Result<i32> {
    let f = Syntax::F;
    let mut prefix = 0;
    while !c.bit(f.level_prefix)? {
        prefix += 1;
        // For prefix >= 16 the leading contribution grows as 2^(prefix-3).
        if prefix > 19 + u32::from(precision.extra_bits) {
            return Err(c.field_error(f.level_prefix, Invalid("level_prefix")));
        }
    }
    let width = match prefix {
        14 if *length == 0 => 4,
        15.. => prefix - 3,
        _ => *length,
    };
    let mut code = prefix.min(15) << *length;
    if width != 0 {
        code += c.u32_bits(f.level_suffix, width)?;
    }
    if prefix >= 15 && *length == 0 {
        code += 15;
    }
    if prefix >= 16 {
        code += (1 << (prefix - 3)) - 4096;
    }
    if skip_one {
        code += 2;
    }
    let magnitude = (code / 2 + 1) as i32;
    *length = (*length).max(1);
    if *length < 6 && magnitude > (3 << (*length - 1)) {
        *length += 1;
    }
    let signed = if code & 1 == 0 { magnitude } else { -magnitude };
    precision.check_level(signed)?;
    value(c, signed);
    Ok(signed)
}

pub(super) fn residual(
    c: &mut impl BitCursor,
    cat: Category,
    n: Neighbours,
    levels: &mut [i32],
    precision: Precision,
) -> Result<u8> {
    let f = Syntax::F;
    let (count, trailing) = c.scope(f.coeff_token, |c| token(c, cat, n, levels.len()))?;
    if count == 0 {
        return Ok(0);
    }

    let mut suffix_length = u32::from(count > 10 && trailing < 3);
    let mut reverse = [0; 16];
    for (index, signed) in reverse[..count].iter_mut().enumerate() {
        *signed = if index < trailing {
            if c.bit(f.trailing_ones_sign_flag)? {
                -1
            } else {
                1
            }
        } else {
            c.scope_indexed(f.level, index as u32, |c| {
                level(
                    c,
                    &mut suffix_length,
                    index == trailing && trailing < 3,
                    precision,
                )
            })?
        };
    }

    let mut zeros = if count == levels.len() {
        0
    } else {
        let base = match (cat, levels.len()) {
            (Category::ChromaDc, 4) => 15,
            (Category::ChromaDc, 8) => 18,
            _ => 0,
        };
        let row = base + count - 1;
        c.scope(f.total_zeros, |c| -> Result<usize> {
            let zeros = symbol(c, vlc::TOTAL_ZEROS[row])?;
            value(c, zeros);
            if count + usize::from(zeros) > levels.len() {
                return Err(Invalid("total_zeros"));
            }
            Ok(usize::from(zeros))
        })?
    };
    for (index, &signed) in reverse[..count].iter().enumerate() {
        levels[count - index - 1 + zeros] = signed;
        if zeros > 0 && index + 1 != count {
            c.scope_indexed(f.run_before, index as u32, |c| -> Result<()> {
                let run = symbol(c, vlc::RUN[zeros.min(7) - 1])?;
                value(c, run);
                zeros = zeros
                    .checked_sub(usize::from(run))
                    .ok_or(Invalid("run_before"))?;
                Ok(())
            })?;
        }
    }
    Ok(count as u8)
}
