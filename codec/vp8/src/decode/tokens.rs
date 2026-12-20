//! RFC 6386 §13. Coefficient contexts follow neighboring image blocks,
//! not the independent token streams that carry alternating rows.
use super::{Bool, control::Probabilities, syntax::Syntax, transform::SCAN};

pub(super) type Levels = [[i16; 16]; 25];
const BAND: [usize; 16] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7];
const CATEGORIES: [(i16, &[u8]); 6] = [
    (5, &[159]),
    (7, &[165, 145]),
    (11, &[173, 148, 140]),
    (19, &[176, 155, 140, 135]),
    (35, &[180, 157, 141, 134, 130]),
    (67, &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129]),
];

fn magnitude(b: &mut Bool, p: &[u8; 11]) -> i16 {
    let f = Syntax::F;
    if !b.flag(f.nonzero, p[1]) {
        return 0;
    }
    if !b.flag(f.greater_than_one, p[2]) {
        return 1;
    }
    if !b.flag(f.greater_than_four, p[3]) {
        return if b.flag(f.greater_than_two, p[4]) {
            3 + i16::from(b.flag(f.is_four, p[5]))
        } else {
            2
        };
    }
    let category = if !b.flag(f.greater_than_ten, p[6]) {
        usize::from(b.flag(f.category_2, p[7]))
    } else if b.flag(f.category_5_or_6, p[8]) {
        4 + usize::from(b.flag(f.category_6, p[10]))
    } else {
        2 + usize::from(b.flag(f.category_4, p[9]))
    };
    let (base, extra) = CATEGORIES[category];
    base + extra.iter().fold(0, |n, &p| {
        2 * n + i16::from(b.flag(f.coefficient_extra_bit, p))
    })
}

fn read_transform(
    b: &mut Bool,
    probs: &Probabilities,
    kind: usize,
    mut context: usize,
    block: &mut [i16; 16],
) -> bool {
    let f = Syntax::F;
    let mut has_values = false;
    let mut allow_end = true;
    for i in usize::from(kind == 0)..16 {
        let p = &probs.coefficients[(8 * kind + BAND[i]) * 3 + context];
        if allow_end && !b.flag(f.more_coefficients, p[0]) {
            break;
        }
        let value = magnitude(b, p);
        context = value.min(2) as usize;
        // A zero token promises a later non-zero token.
        allow_end = value != 0;
        if allow_end {
            has_values = true;
            block[SCAN[i]] = if b.bit(f.coefficient_sign) {
                -value
            } else {
                value
            };
        }
    }
    has_values
}

/// Four luma, two U, two V and one Y2 edge flags. When B_PRED or
/// SPLITMV omits Y2, its most recent neighbor survives unchanged.
#[derive(Default, Clone)]
pub(super) struct Edge([u8; 9]);

/// A skipped macroblock updates coefficient contexts without consuming
/// a token. Preserve Y2 when the prediction mode has no second-order block.
pub(super) fn skip(above: &mut Edge, left: &mut Edge, separate_dc: bool) -> (Levels, bool) {
    let count = 8 + usize::from(separate_dc);
    above.0[..count].fill(0);
    left.0[..count].fill(0);
    ([[0; 16]; 25], false)
}

pub(super) fn read(
    b: &mut Bool,
    probs: &Probabilities,
    above: &mut Edge,
    left: &mut Edge,
    separate_dc: bool,
) -> (Levels, bool) {
    let mut levels = [[0; 16]; 25];
    let mut any = false;
    let mut decode = |index: usize, kind: usize, x: usize, y: usize| {
        let context = (above.0[x] + left.0[y]) as usize;
        let nonempty = b.scope(Syntax::F.transform, Some(index as u32), |b| {
            read_transform(b, probs, kind, context, &mut levels[index])
        });
        above.0[x] = nonempty.into();
        left.0[y] = nonempty.into();
        any |= nonempty;
    };
    if separate_dc {
        decode(24, 1, 8, 8);
    }
    for i in 0..16 {
        decode(i, if separate_dc { 0 } else { 3 }, i % 4, i / 4);
    }
    for i in 0..8 {
        let offset = 4 + (i / 4) * 2;
        decode(16 + i, 2, offset + i % 2, offset + (i % 4) / 2);
    }
    (levels, any)
}

#[cfg(test)]
#[test]
fn skipped_contexts_clear_only_the_transforms_present_in_this_mode() {
    for separate_dc in [false, true] {
        let mut above = Edge([1; 9]);
        let mut left = above.clone();
        let (levels, any) = skip(&mut above, &mut left, separate_dc);
        assert!(!any);
        assert_eq!(levels, [[0; 16]; 25]);
        let mut zero = [0; 9];
        zero[8] = u8::from(!separate_dc);
        assert_eq!(above.0, zero);
        assert_eq!(left.0, zero);
    }
}
