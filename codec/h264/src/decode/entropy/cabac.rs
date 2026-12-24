//! Binary arithmetic decoding per H.264 §9.3. All binarizations below
//! consume bits through the same RBSP cursor as the slice header.

use wire_codec::{BitCursor, SyntaxValue};

use super::{
    Category, Invalid, Neighbours, Precision, Result, SliceType, Syntax,
    contexts::{INITIAL, LAST_8X8, RANGE_LPS, SIGNIFICANT_8X8, SIGNIFICANT_FIELD_8X8, TRANS_LPS},
    value,
};

#[derive(Clone, Copy)]
struct State {
    mps: u8,
    index: u8,
}

pub(super) struct Engine {
    range: u16,
    offset: u16,
    last_inserted: bool,
    states: [State; 1024],
    common_444: bool,
}

impl Engine {
    pub fn start(
        c: &mut impl BitCursor,
        qp: u8,
        init: Option<u8>,
        common_444: bool,
    ) -> Result<Self> {
        let column = init.map_or(0, |i| usize::from(i) + 1);
        if column > 3 {
            return Err(Invalid("cabac_init_idc"));
        }
        let initial = INITIAL.map(|row| {
            let (m, n) = row[column];
            let pre = (((i16::from(m) * i16::from(qp)) >> 4) + i16::from(n)).clamp(1, 126) as u8;
            if pre < 64 {
                State {
                    mps: 0,
                    index: 63 - pre,
                }
            } else {
                State {
                    mps: 1,
                    index: pre - 64,
                }
            }
        });
        let mut states = [State { mps: 0, index: 0 }; 1024];
        states[..initial.len()].copy_from_slice(&initial);
        if common_444 {
            // Tables 9-25..33. Cb and Cr start with the corresponding
            // luma (m, n) pairs and adapt independently from the first bin.
            for (from, cb, cr) in [
                (85..97, 460, 472),
                (105..149, 484, 528),
                (166..210, 572, 616),
                (402..417, 660, 718),
                (436..451, 675, 733),
                (417..426, 690, 748),
                (451..460, 699, 757),
                (277..321, 776, 820),
                (338..382, 864, 908),
                (426..436, 708, 766),
                (227..257, 952, 982),
            ] {
                states.copy_within(from.clone(), cb);
                states.copy_within(from, cr);
            }
            for start in [1012, 1016, 1020] {
                states.copy_within(93..97, start);
            }
        }
        let mut engine = Self {
            common_444,
            range: 0,
            offset: 0,
            last_inserted: false,
            states,
        };
        engine.restart(c)?;
        Ok(engine)
    }

    /// I_PCM restarts the registers, retaining every probability state.
    pub fn restart(&mut self, c: &mut impl BitCursor) -> Result<()> {
        self.range = 510;
        self.offset = c.try_map_bits(Syntax::F.cod_i_offset, 9, |x| {
            if x < 510 {
                Ok(x as u16)
            } else {
                Err(Invalid("codIOffset"))
            }
        })?;
        self.last_inserted = self.offset & 1 != 0;
        Ok(())
    }

    fn renormalize(&mut self, c: &mut impl BitCursor) -> Result<()> {
        if self.range < 256 {
            let bits = self.range.leading_zeros() - 7;
            let extra = c.u16_bits(Syntax::F.renormalization_bits, bits)?;
            self.last_inserted = extra & 1 != 0;
            self.range <<= bits;
            self.offset = (self.offset << bits) | extra;
        }
        Ok(())
    }

    pub fn bin(&mut self, c: &mut impl BitCursor, index: usize) -> Result<u8> {
        let state = &mut self.states[index];
        let lps =
            u16::from(RANGE_LPS[usize::from(state.index)][usize::from((self.range >> 6) & 3)]);
        self.range -= lps;
        let mut bit = state.mps;
        if self.offset >= self.range {
            bit ^= 1;
            self.offset -= self.range;
            self.range = lps;
            if state.index == 0 {
                state.mps ^= 1;
            }
            state.index = TRANS_LPS[usize::from(state.index)];
        } else if state.index < 62 {
            state.index += 1;
        }
        self.renormalize(c)?;
        c.computed(Syntax::F.ctx_idx, || {
            (SyntaxValue::UInt(index as u64), None)
        });
        c.computed(Syntax::F.bin_val, || (SyntaxValue::Bool(bit != 0), None));
        Ok(bit)
    }

    fn bypass(&mut self, c: &mut impl BitCursor) -> Result<u8> {
        self.last_inserted = c.bit(Syntax::F.bypass_bit)?;
        self.offset = (self.offset << 1) | u16::from(self.last_inserted);
        let bit = self.offset >= self.range;
        if bit {
            self.offset -= self.range;
        }
        c.computed(Syntax::F.bypass_val, || (SyntaxValue::Bool(bit), None));
        Ok(u8::from(bit))
    }

    pub fn terminate(&mut self, c: &mut impl BitCursor) -> Result<bool> {
        self.range -= 2;
        let end = self.offset >= self.range;
        if !end {
            self.renormalize(c)?;
        }
        c.computed(Syntax::F.termination, || (SyntaxValue::Bool(end), None));
        // §9.3.3.2.4: end_of_slice_flag reuses this bit as rbsp_stop_one_bit.
        if end && !self.last_inserted {
            return Err(c.field_error(Syntax::F.cabac_terminate, Invalid("CABAC termination bit")));
        }
        Ok(end)
    }

    /// Bypass-coded UEGk suffix. Bound the prefix before growing the shift.
    fn suffix(&mut self, c: &mut impl BitCursor, mut k: u32, max: u32) -> Result<i32> {
        let mut base = 0;
        while self.bypass(c)? != 0 {
            if k >= max {
                return Err(Invalid("CABAC escape prefix"));
            }
            base += 1 << k;
            k += 1;
        }
        let mut tail = 0;
        for _ in 0..k {
            tail = (tail << 1) | i32::from(self.bypass(c)?);
        }
        Ok(base + tail)
    }

    pub fn flag(&mut self, c: &mut impl BitCursor, index: usize) -> Result<bool> {
        let bit = self.bin(c, index)?;
        value(c, bit);
        Ok(bit != 0)
    }

    pub fn unary(&mut self, c: &mut impl BitCursor, contexts: [usize; 3], max: u8) -> Result<u8> {
        let mut n = 0;
        while n < max && self.bin(c, contexts[usize::from(n.min(2))])? != 0 {
            n += 1;
        }
        Ok(n)
    }

    // Tables 9-36 and 9-39 use different context increments for the
    // stand-alone I code and the I suffix of an inter code.
    fn intra(&mut self, c: &mut impl BitCursor, start: usize, inc: usize) -> Result<u8> {
        if self.bin(c, start + inc)? == 0 {
            return Ok(0);
        }
        if self.terminate(c)? {
            return Ok(25);
        }
        let [luma, chroma, second, high, low] = match start {
            3 => [6, 7, 8, 9, 10],
            _ => [start + 1, start + 2, start + 2, start + 3, start + 3],
        };
        let luma_ac = self.bin(c, luma)?;
        let chroma_pattern = if self.bin(c, chroma)? == 0 {
            0
        } else {
            1 + self.bin(c, second)?
        };
        let mode = (self.bin(c, high)? << 1) | self.bin(c, low)?;
        Ok(1 + 12 * luma_ac + 4 * chroma_pattern + mode)
    }

    pub fn mb_type(&mut self, c: &mut impl BitCursor, kind: SliceType, inc: usize) -> Result<u8> {
        match kind {
            SliceType::I => self.intra(c, 3, inc),
            SliceType::P => {
                if self.bin(c, 14)? != 0 {
                    return Ok(5 + self.intra(c, 17, 0)?);
                }
                if self.bin(c, 15)? == 0 {
                    Ok(3 * self.bin(c, 16)?)
                } else {
                    Ok(2 - self.bin(c, 17)?)
                }
            }
            SliceType::B => {
                if self.bin(c, 27 + inc)? == 0 {
                    return Ok(0);
                }
                if self.bin(c, 30)? == 0 {
                    return Ok(1 + self.bin(c, 32)?);
                }
                let mut tail = self.bin(c, 31)?;
                for _ in 0..3 {
                    tail = 2 * tail + self.bin(c, 32)?;
                }
                Ok(match tail {
                    0..=7 => tail + 3,
                    13 => 23 + self.intra(c, 32, 0)?,
                    14 => 11,
                    15 => 22,
                    _ => 2 * tail + self.bin(c, 32)? - 4,
                })
            }
            _ => Err(Invalid("CABAC slice type")),
        }
    }

    pub fn sub_type(&mut self, c: &mut impl BitCursor, b: bool) -> Result<u8> {
        if !b {
            if self.bin(c, 21)? != 0 {
                return Ok(0);
            }
            if self.bin(c, 22)? == 0 {
                return Ok(1);
            }
            return Ok(3 - self.bin(c, 23)?);
        }
        if self.bin(c, 36)? == 0 {
            return Ok(0);
        }
        if self.bin(c, 37)? == 0 {
            return Ok(1 + self.bin(c, 39)?);
        }
        let base = if self.bin(c, 38)? == 0 {
            3
        } else if self.bin(c, 39)? == 0 {
            7
        } else {
            return Ok(11 + self.bin(c, 39)?);
        };
        Ok(base + 2 * self.bin(c, 39)? + self.bin(c, 39)?)
    }

    pub fn mvd(&mut self, c: &mut impl BitCursor, axis: usize, sum: u32) -> Result<i16> {
        let base = 40 + 7 * axis;
        let inc = usize::from(sum > 2) + usize::from(sum > 32);
        if self.bin(c, base + inc)? == 0 {
            return Ok(0);
        }
        let mut magnitude = 1;
        while magnitude < 9 && self.bin(c, base + (magnitude + 2).min(6))? != 0 {
            magnitude += 1;
        }
        let mut delta = magnitude as i32;
        if magnitude == 9 {
            delta += self.suffix(c, 3, 15)?;
        }
        if self.bypass(c)? != 0 {
            delta = -delta;
        }
        i16::try_from(delta).map_err(|_| Invalid("mvd"))
    }

    pub fn pattern(
        &mut self,
        c: &mut impl BitCursor,
        chroma: bool,
        [left, top]: [Option<u8>; 2],
    ) -> Result<u8> {
        let mut pattern = 0;
        for block in 0..4 {
            let a = if block & 1 != 0 {
                pattern & (1 << (block - 1)) == 0
            } else {
                left.is_some_and(|v| v & (1 << (block + 1)) == 0)
            };
            let b = if block >= 2 {
                pattern & (1 << (block - 2)) == 0
            } else {
                top.is_some_and(|v| v & (1 << (block + 2)) == 0)
            };
            pattern |= self.bin(c, 73 + usize::from(a) + 2 * usize::from(b))? << block;
        }
        if chroma {
            let inc = |min| {
                usize::from(left.is_some_and(|v| v >= min))
                    + 2 * usize::from(top.is_some_and(|v| v >= min))
            };
            if self.bin(c, 77 + inc(16))? != 0 {
                pattern |= (1 + self.bin(c, 81 + inc(32))?) << 4;
            }
        }
        Ok(pattern)
    }

    pub fn residual(
        &mut self,
        c: &mut impl BitCursor,
        cat: Category,
        n: Neighbours,
        levels: &mut [i32],
        precision: Precision,
    ) -> Result<u8> {
        let f = Syntax::F;
        // Tables 9-34, 9-40. coded, significant, last and magnitude.
        const BASE: [[usize; 4]; 14] = [
            [85, 105, 166, 227],
            [89, 120, 181, 237],
            [93, 134, 195, 247],
            [97, 149, 210, 257],
            [101, 152, 213, 266],
            [1012, 402, 417, 426],
            [460, 484, 572, 952],
            [464, 499, 587, 962],
            [468, 513, 601, 972],
            [1016, 660, 690, 708],
            [472, 528, 616, 982],
            [476, 543, 631, 992],
            [480, 557, 645, 1002],
            [1020, 718, 748, 766],
        ];
        // Field scans have independent probability models. The coded
        // block and magnitude contexts are shared between both scans.
        const FIELD: [[usize; 2]; 14] = [
            [277, 338],
            [292, 353],
            [306, 367],
            [321, 382],
            [324, 385],
            [436, 451],
            [776, 864],
            [791, 879],
            [805, 893],
            [675, 699],
            [820, 908],
            [835, 923],
            [849, 937],
            [733, 757],
        ];
        let [coded, sig, last, abs] = BASE[cat as usize];
        let ([sig, last], significant) = if n.field {
            (FIELD[cat as usize], &SIGNIFICANT_FIELD_8X8)
        } else {
            ([sig, last], &SIGNIFICANT_8X8)
        };
        if cat != Category::Luma8 || self.common_444 {
            let available = |count: Option<u8>| usize::from(count.map_or(n.intra, |v| v != 0));
            let context = coded + available(n.left) + 2 * available(n.top);
            if !c.scope(f.coded_block_flag, |c| self.flag(c, context))? {
                return Ok(0);
            }
        }

        // Equation 9-22 pairs successive positions of a 2×4 chroma
        // DC group. The last two pairs share the third context.
        let increment = |pos: usize, large: &[u8]| match cat {
            Category::Luma8 | Category::Cb8 | Category::Cr8 => usize::from(large[pos]),
            Category::ChromaDc => (pos / (levels.len() / 4)).min(2),
            _ => pos,
        };
        let mut indices = [0usize; 64];
        let mut count = 0;
        for pos in 0..levels.len() {
            let final_pos = pos + 1 == levels.len();
            if !final_pos {
                let inc = increment(pos, significant);
                if !c.scope_indexed(f.significant_coeff_flag, pos as u32, |c| {
                    self.flag(c, sig + inc)
                })? {
                    continue;
                }
            }
            indices[count] = pos;
            count += 1;
            if final_pos {
                break;
            }
            let inc = increment(pos, &LAST_8X8);
            if c.scope_indexed(f.last_significant_coeff_flag, pos as u32, |c| {
                self.flag(c, last + inc)
            })? {
                break;
            }
        }
        let mut ones = 0;
        let mut larger = 0;
        for &pos in indices[..count].iter().rev() {
            let first = if larger == 0 { (ones + 1).min(4) } else { 0 };
            let next = 5 + larger.min(if cat == Category::ChromaDc { 3 } else { 4 });
            let magnitude =
                c.scope_indexed(f.coeff_abs_level_minus1, pos as u32, |c| -> Result<i32> {
                    let mut code =
                        i32::from(self.unary(c, [abs + first, abs + next, abs + next], 14)?);
                    if code == 14 {
                        code += self.suffix(c, 0, 15 + u32::from(precision.extra_bits))?;
                    }
                    if code >= 1 << (15 + precision.extra_bits) {
                        return Err(Invalid("coeff_abs_level_minus1"));
                    }
                    value(c, code);
                    Ok(code + 1)
                })?;
            let sign = c.scope_indexed(f.coeff_sign_flag, pos as u32, |c| -> Result<bool> {
                let bit = self.bypass(c)?;
                value(c, bit);
                Ok(bit != 0)
            })?;
            levels[pos] = precision.check_level(if sign { -magnitude } else { magnitude })?;
            if magnitude == 1 {
                ones += 1;
            } else {
                larger += 1;
            }
        }
        Ok(count as u8)
    }
}
