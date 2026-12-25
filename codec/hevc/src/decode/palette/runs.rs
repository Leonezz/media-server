//! H.265 §§7.3.8.13, 7.4.9.13 and 9.3.3.13–14. Expand the run map in
//! traversal order. Sample transposition happens only after index prediction.

use super::super::{Cabac, DecodeError, Result, Syntax};
use wire_codec::FieldSpec;

pub(super) struct IndexMap {
    pub transpose: bool,
    // Row-major, in the untransposed luma grid.
    pub indices: [u8; 1024],
}

/// §6.5.6. Adjacent rows alternate direction.
pub(super) fn scan(side: usize, pos: usize) -> usize {
    if (pos / side) & 1 == 0 {
        pos
    } else {
        pos ^ (side - 1)
    }
}

// Truncated binary over [0, maximum]. A single symbol consumes no bins.
fn truncated(c: &mut Cabac<'_>, field: FieldSpec, maximum: usize) -> Result<usize> {
    let count = maximum + 1;
    let bits = count.ilog2();
    let cutoff = (2usize << bits) - count;
    let prefix = c.bins(field, bits)? as usize;
    Ok(if prefix < cutoff {
        prefix
    } else {
        (prefix << 1) + usize::from(c.bypass(field)?) - cutoff
    })
}

fn index_count(c: &mut Cabac<'_>, maximum: usize) -> Result<usize> {
    let field = Syntax::F.num_palette_indices_minus1;
    let rice = 3 + ((maximum + 1) >> 3) as u32;
    let prefix = c.unary(field, 4)?;
    let suffix = if prefix == 4 {
        c.exp_golomb(field, rice + 1)?
    } else {
        c.bins(field, rice)?
    };
    Ok((prefix << rice) + suffix as usize + 1)
}

// Table 9-51. The context uses the signalled index, before excluding
// the neighbouring entry. Indices are inferred as zero for two colours.
fn run_context(above: bool, idc: u8, bin: usize) -> usize {
    if above {
        return 5 + bin.div_ceil(2);
    }
    match bin {
        0 => usize::from(idc > 0) + usize::from(idc > 2),
        1 | 2 => 3,
        _ => 4,
    }
}

fn run_minus_one(c: &mut Cabac<'_>, maximum: usize, above: bool, idc: u8) -> Result<usize> {
    if maximum == 0 {
        return Ok(0);
    }
    let cap = maximum.ilog2() as usize + 1;
    let mut prefix = 0;
    while prefix < cap {
        let bin = if prefix < 5 {
            c.palette_run_prefix(run_context(above, idc, prefix))?
        } else {
            c.bypass(Syntax::F.palette_run_prefix)?
        };
        if !bin {
            break;
        }
        prefix += 1;
    }
    if prefix < 2 {
        return Ok(prefix);
    }
    let base = 1 << (prefix - 1);
    Ok(base
        + truncated(
            c,
            Syntax::F.palette_run_suffix,
            (maximum - base).min(base - 1),
        )?)
}

impl IndexMap {
    pub fn read(c: &mut Cabac<'_>, side: usize, maximum: usize) -> Result<Self> {
        let mut map = Self {
            transpose: false,
            indices: [0; 1024],
        };
        if maximum == 0 {
            return Ok(map);
        }
        let f = Syntax::F;
        let area = side * side;
        let total = index_count(c, maximum)?;
        if total > area {
            return Err(DecodeError::Invalid("palette index count"));
        }
        let mut indices = [0u8; 1024];
        for (i, index) in indices[..total].iter_mut().enumerate() {
            let max = maximum - usize::from(i != 0);
            if max != 0 {
                *index = c.group(f.palette_index, i, |c| {
                    Ok(truncated(c, f.palette_idx_idc, max)? as u8)
                })?;
            }
        }
        let final_copy = c.final_copy()?;
        map.transpose = c.palette_transpose_flag(0)?;
        let mut pos = 0;
        let mut next = 0;
        let mut previous_copy = false;
        while pos < area {
            let (above, value, count) = c.group(f.palette_run, pos, |c| {
                let above = if pos < side || previous_copy {
                    false
                } else if next == total {
                    true
                } else {
                    pos + 1 < area && c.copy_above_palette_indices_flag(0)?
                };
                let mut idc = 0;
                let mut value = 0;
                if !above {
                    if next == total {
                        return Err(DecodeError::Invalid("palette run without index"));
                    }
                    idc = indices[next];
                    next += 1;
                    value = idc;
                    if pos > 0 {
                        let reference = if previous_copy {
                            scan(side, pos) - side
                        } else {
                            scan(side, pos - 1)
                        };
                        value += u8::from(value >= map.indices[reference]);
                    }
                }
                let remaining = total - next;
                let count = if remaining == 0 && above == final_copy {
                    area - pos
                } else {
                    let max = (area - pos - 1)
                        .checked_sub(remaining + usize::from(final_copy))
                        .ok_or(DecodeError::Invalid("palette run reservation"))?;
                    run_minus_one(c, max, above, idc)? + 1
                };
                Ok((above, value, count))
            })?;
            for i in pos..pos + count {
                let p = scan(side, i);
                map.indices[p] = if above { map.indices[p - side] } else { value };
            }
            pos += count;
            previous_copy = above;
        }
        if next != total || previous_copy != final_copy {
            return Err(DecodeError::Invalid("incomplete palette map"));
        }
        Ok(map)
    }
}
