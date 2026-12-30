//! VP9 §§6.3, 8.3 and 8.4. The counts at a node are the sums for its
//! two subtrees. Record the path once while decoding so adaptation never
//! has to reconstruct or walk the symbol trees.
use wire_codec::ScopeSpec;

use super::{DecodeError, boolean::Bool, control::Header, syntax::Syntax, tables::*};

#[derive(Clone, Copy)]
pub(super) struct Bin {
    original: u8,
    pub value: u8,
    counts: [u32; 2],
}

impl Bin {
    pub fn count(&mut self, bit: bool) {
        self.counts[usize::from(bit)] += 1;
    }

    pub(super) fn finish(&mut self, adapt: Option<(u32, u32)>) {
        if let Some((saturation, max_factor)) = adapt {
            let [zero, one] = self.counts;
            let total = zero + one;
            // Backward adaptation uses the saved context, before any
            // forward updates from this frame's compressed header.
            self.value = self.original;
            if total != 0 {
                let estimate = ((u64::from(zero) * 256 + u64::from(total / 2)) / u64::from(total))
                    .clamp(1, 255) as u32;
                let factor = total.min(saturation) * max_factor / saturation;
                self.value = ((u32::from(self.original) * (256 - factor) + estimate * factor + 128)
                    >> 8) as u8;
            }
        }
        self.original = self.value;
        self.counts = [0; 2];
    }
}

trait Bins {
    type Initial;

    fn initial(defaults: Self::Initial) -> Self;
    fn visit(&mut self, update: &mut impl FnMut(&mut Bin));
}

impl Bins for Bin {
    type Initial = u8;

    fn initial(value: u8) -> Self {
        Self {
            original: value,
            value,
            counts: [0; 2],
        }
    }
    fn visit(&mut self, update: &mut impl FnMut(&mut Bin)) {
        update(self);
    }
}

impl<T: Bins, const N: usize> Bins for [T; N] {
    type Initial = [T::Initial; N];

    fn initial(values: Self::Initial) -> Self {
        values.map(T::initial)
    }
    fn visit(&mut self, update: &mut impl FnMut(&mut Bin)) {
        for row in self {
            row.visit(update);
        }
    }
}

// Keep each context's dimensions, initial values and refresh membership
// together. Coefficient and mode tables have different update factors.
macro_rules! model {
    ($($field:ident : $ty:ty = $initial:ident),+ $(,)?) => {
        #[derive(Clone)]
        pub(super) struct Model {
            pub coef: [[[[[[Bin; 3]; 6]; 6]; 2]; 2]; 4],
            $(pub $field: $ty,)+
        }

        impl Default for Model {
            fn default() -> Self {
                Self {
                    coef: Bins::initial(DEFAULT_COEF_PROBS),
                    $($field: Bins::initial($initial),)+
                }
            }
        }

        impl Model {
            pub fn finish(&mut self, h: &Header, after_key: bool) {
                let backward = !h.parallel && !h.resilient;
                let coef = backward.then_some((24, if after_key && !h.intra {128} else {112}));
                self.coef.visit(&mut |p| p.finish(coef));
                let modes = (backward && !h.intra).then_some((20, 128));
                $(self.$field.visit(&mut |p| p.finish(modes));)+
            }
        }
    };
}

model! {
    tx: [[[Bin; 3]; 2]; 4] = DEFAULT_TX_PROBS,
    skip: [Bin; 3] = DEFAULT_SKIP_PROB,
    inter_mode: [[Bin; 3]; 7] = DEFAULT_INTER_MODE_PROBS,
    interp: [[Bin; 2]; 4] = DEFAULT_INTERP_FILTER_PROBS,
    is_inter: [Bin; 4] = DEFAULT_IS_INTER_PROB,
    compound: [Bin; 5] = DEFAULT_COMP_MODE_PROB,
    single_ref: [[Bin; 2]; 5] = DEFAULT_SINGLE_REF_PROB,
    comp_ref: [Bin; 5] = DEFAULT_COMP_REF_PROB,
    luma: [[Bin; 9]; 4] = DEFAULT_Y_MODE_PROBS,
    chroma: [[Bin; 9]; 10] = DEFAULT_UV_MODE_PROBS,
    partition: [[Bin; 3]; 16] = DEFAULT_PARTITION_PROBS,
    joint: [Bin; 3] = DEFAULT_MV_JOINT_PROBS,
    sign: [Bin; 2] = DEFAULT_MV_SIGN_PROB,
    class: [[Bin; 10]; 2] = DEFAULT_MV_CLASS_PROBS,
    class0: [Bin; 2] = DEFAULT_MV_CLASS0_BIT_PROB,
    bits: [[Bin; 10]; 2] = DEFAULT_MV_BITS_PROB,
    class0_fraction: [[[Bin; 3]; 2]; 2] = DEFAULT_MV_CLASS0_FR_PROBS,
    fraction: [[Bin; 3]; 2] = DEFAULT_MV_FR_PROBS,
    class0_hp: [Bin; 2] = DEFAULT_MV_CLASS0_HP_PROB,
    hp: [Bin; 2] = DEFAULT_MV_HP_PROB,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReferenceMode {
    Single = 0,
    Compound = 1,
    Select = 2,
}

pub(super) struct Coding {
    pub tx_mode: u8,
    pub references: ReferenceMode,
    pub fixed: u8,
    pub variable: [u8; 2],
}

impl Model {
    pub fn compressed(&mut self, b: &mut Bool<'_>, h: &Header) -> Result<Coding, DecodeError> {
        let f = Syntax::F;
        let mut tx_mode = if h.lossless {
            0
        } else {
            b.literal(f.tx_mode, 2)
        };
        if tx_mode == 3 && b.bit(f.tx_mode_select) {
            tx_mode = 4;
            for (size, rows) in self.tx.iter_mut().enumerate().skip(1) {
                b.scope(f.tx_probs, Some(size as u32), |b| {
                    for row in rows {
                        for p in &mut row[..size] {
                            update(b, p);
                        }
                    }
                });
            }
        }
        for (size, tx) in self
            .coef
            .iter_mut()
            .enumerate()
            .take(usize::from(tx_mode.min(3)) + 1)
        {
            b.scope(f.coef_probs, Some(size as u32), |b| {
                if b.bit(f.update_probs) {
                    for (i, bands) in tx.iter_mut().flatten().enumerate() {
                        for (band, groups) in bands.iter_mut().enumerate() {
                            let n = if band == 0 { 3 } else { 6 };
                            for (ctx, row) in groups[..n].iter_mut().enumerate() {
                                let index = (i * 6 + band) * 6 + ctx;
                                b.scope(f.coef_context, Some(index as u32), |b| {
                                    row.visit(&mut |p| update(b, p));
                                });
                            }
                        }
                    }
                }
            });
        }
        deltas(b, f.skip_probs, &mut self.skip);
        let mut coding = Coding {
            tx_mode,
            references: ReferenceMode::Single,
            fixed: 0,
            variable: [0; 2],
        };
        if !h.intra {
            deltas(b, f.inter_mode_probs, &mut self.inter_mode);
            if h.interpolation.is_none() {
                deltas(b, f.interp_filter_probs, &mut self.interp);
            }
            deltas(b, f.is_inter_probs, &mut self.is_inter);
            let [_, last, golden, alt] = h.sign_bias;
            if (last != golden || last != alt) && b.bit(f.non_single_reference) {
                coding.references = if b.bit(f.reference_select) {
                    ReferenceMode::Select
                } else {
                    ReferenceMode::Compound
                };
                (coding.fixed, coding.variable) = if last == golden {
                    (3, [1, 2])
                } else if last == alt {
                    (2, [1, 3])
                } else {
                    (1, [2, 3])
                };
            }
            if coding.references == ReferenceMode::Select {
                deltas(b, f.comp_mode_probs, &mut self.compound);
            }
            if coding.references != ReferenceMode::Compound {
                deltas(b, f.single_ref_probs, &mut self.single_ref);
            }
            if coding.references != ReferenceMode::Single {
                deltas(b, f.comp_ref_probs, &mut self.comp_ref);
            }
            deltas(b, f.y_mode_probs, &mut self.luma);
            deltas(b, f.partition_probs, &mut self.partition);
            b.scope(f.mv_probs, None, |b| self.motion(b, h.high_precision));
        }
        b.check()?;
        Ok(coding)
    }

    fn motion(&mut self, b: &mut Bool<'_>, hp: bool) {
        let f = Syntax::F;
        let mv = |b: &mut Bool<'_>, p: &mut Bin| {
            if b.flag(f.update_mv_prob, 252) {
                p.value = (b.literal(f.mv_prob, 7) << 1) | 1;
            }
        };
        self.joint.visit(&mut |p| mv(b, p));
        for i in 0..2 {
            b.scope(f.mv_component, Some(i as u32), |b| {
                mv(b, &mut self.sign[i]);
                self.class[i].visit(&mut |p| mv(b, p));
                mv(b, &mut self.class0[i]);
                self.bits[i].visit(&mut |p| mv(b, p));
            });
        }
        for i in 0..2 {
            b.scope(f.mv_fraction, Some(i as u32), |b| {
                self.class0_fraction[i].visit(&mut |p| mv(b, p));
                self.fraction[i].visit(&mut |p| mv(b, p));
            });
        }
        if hp {
            for i in 0..2 {
                b.scope(f.mv_high_precision, Some(i as u32), |b| {
                    mv(b, &mut self.class0_hp[i]);
                    mv(b, &mut self.hp[i]);
                });
            }
        }
    }
}

fn deltas(b: &mut Bool<'_>, name: ScopeSpec, bins: &mut impl Bins) {
    b.scope(name, None, |b| bins.visit(&mut |p| update(b, p)));
}

fn update(b: &mut Bool<'_>, p: &mut Bin) {
    let f = Syntax::F;
    if !b.flag(f.update_prob, 252) {
        return;
    }
    let delta = if !b.bit(f.sub_exp_bit) {
        b.literal(f.sub_exp_val, 4)
    } else if !b.bit(f.sub_exp_bit) {
        16 + b.literal(f.sub_exp_val_minus_16, 4)
    } else if !b.bit(f.sub_exp_bit) {
        32 + b.literal(f.sub_exp_val_minus_32, 5)
    } else {
        let v = b.literal(f.sub_exp_v, 7);
        if v < 65 {
            64 + v
        } else {
            2 * v - 1 + u8::from(b.bit(f.sub_exp_bit))
        }
    };
    let v = INV_MAP_TABLE[usize::from(delta)];
    let recenter = |m: u8| {
        if v > 2 * m {
            v
        } else if v & 1 != 0 {
            m - v.div_ceil(2)
        } else {
            m + v / 2
        }
    };
    p.value = if p.value <= 128 {
        1 + recenter(p.value - 1)
    } else {
        255 - recenter(255 - p.value)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backward_adaptation_uses_saved_probabilities_and_resets_counts() {
        let mut p = Bin::initial(40);
        p.value = 210;
        p.counts = [20, 0];
        p.finish(Some((20, 128)));
        assert_eq!(p.value, 148);
        p.finish(Some((20, 128)));
        assert_eq!(p.value, 148);
        p.value = 196;
        p.finish(None);
        assert_eq!(p.value, 196);
    }
}
