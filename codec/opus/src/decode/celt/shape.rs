//! RFC 6716 §§4.3.4–4.3.6. Decoding consumes one shared range state.
//! Recursive partitions use estimated costs within a band. At each new
//! band, the balance is reconciled against the actual entropy consumed.

use super::{
    BANDS, CeltPartition, CeltSymbols, EDGES, Geometry, RangeDecoder, Result,
    angle::{Angle, Split},
    energy::{Levels, mean},
    pyramid::Book,
    rate::{Plan, log_width},
    resolution::{Resolution, spread},
};

#[derive(Default)]
pub(super) struct Evidence {
    pub cost: std::ops::Range<u32>,
    pub theta: Option<u16>,
    pub inverted: bool,
    pub partitions: Vec<CeltPartition>,
}

#[derive(Default)]
pub(super) struct Spectrum {
    pub channels: [Vec<f32>; 2],
    pub masks: [[u8; 2]; BANDS],
    pub evidence: [Evidence; BANDS],
}

#[derive(Clone, Copy)]
struct Vector<'a> {
    lm: i32,
    blocks: usize,
    component: u8,
    bits: i32,
    gain: f32,
    fill: u32,
    source: &'a [f32],
}

struct Reader<'a, 'b> {
    rd: &'a mut RangeDecoder<'b>,
    seed: &'a mut u32,
    band: usize,
    spread: u8,
    available: i32,
    trace: Option<&'a mut Evidence>,
}

fn random(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    *seed
}

fn normalize(v: &mut [f32], gain: f32) {
    let power = v.iter().map(|x| x * x).sum::<f32>();
    if power > 0.0 {
        let scale = gain / power.sqrt();
        for x in v {
            *x *= scale;
        }
    }
}

impl Reader<'_, '_> {
    fn angle(&mut self, split: Split, n: usize, lm: i32, bits: &mut i32) -> Result<Angle> {
        let before = self.rd.tell_frac();
        let angle = Angle::read(
            self.rd,
            split,
            n,
            *bits,
            log_width(self.band) + lm * 8,
            self.available,
        )?;
        let price = (self.rd.tell_frac() - before) as i32;
        *bits -= price;
        self.available -= price;
        Ok(angle)
    }

    fn sign(&mut self) -> Result<f32> {
        if self.available < 8 {
            return Ok(1.0);
        }
        self.available -= 8;
        self.rd.field(CeltSymbols::F.sign);
        Ok(if self.rd.bits(1)? == 0 { 1.0 } else { -1.0 })
    }

    fn leaf(&mut self, p: Vector<'_>, out: &mut [f32]) -> Result<u32> {
        let book = Book::nearest(out.len(), p.bits, self.available);
        if book.pulses != 0 {
            self.available -= book.cost;
            self.rd.field(CeltSymbols::F.pvq_codeword);
            let index = self.rd.uint(book.size)?;
            let mask = book.unpack(index, out, p.blocks)?;
            if let Some(trace) = self.trace.as_mut() {
                trace.partitions.push(CeltPartition {
                    component: p.component,
                    dimensions: out.len() as u16,
                    pulses: book.pulses as u16,
                    codewords: book.size,
                    index,
                    vector: out.iter().map(|&x| x as i16).collect(),
                });
            }
            normalize(out, p.gain);
            spread(out, p.blocks, book.pulses, self.spread);
            return Ok(mask);
        }
        let mask = (1 << p.blocks) - 1;
        let mut fill = p.fill & mask;
        if fill == 0 {
            out.fill(0.);
        } else if p.source.is_empty() {
            for x in out.iter_mut() {
                *x = ((random(self.seed) as i32) >> 20) as f32;
            }
            fill = mask;
        } else {
            for (x, &lower) in out.iter_mut().zip(p.source) {
                let sign = if random(self.seed) & 0x8000 != 0 {
                    1.0
                } else {
                    -1.0
                };
                *x = lower + sign / 256.;
            }
        }
        normalize(out, p.gain);
        Ok(fill)
    }

    fn partition(&mut self, p: Vector<'_>, out: &mut [f32]) -> Result<u32> {
        if p.lm < 0 || out.len() <= 2 || p.bits < Book::max_cost(out.len()) + 12 {
            return self.leaf(p, out);
        }
        let n = out.len() / 2;
        let lm = p.lm - 1;
        let mut bits = p.bits;
        let split = if p.blocks == 1 {
            Split::Frequency
        } else {
            Split::Time
        };
        let angle = self.angle(split, n, lm, &mut bits)?;
        let mut budgets = angle.budgets(bits, (p.blocks > 1).then_some((n, lm)));
        let blocks = p.blocks.div_ceil(2);
        let first = usize::from(budgets[1] > budgets[0]);
        let mut combined = 0;
        for i in [first, 1 - first] {
            let offset = i * n;
            let fill = if angle.gains[i] == 0. {
                0
            } else {
                p.fill >> (i * (p.blocks / 2))
            };
            let part = Vector {
                lm,
                blocks,
                bits: budgets[i],
                gain: p.gain * angle.gains[i],
                fill,
                source: if p.source.is_empty() {
                    &[]
                } else {
                    &p.source[offset..offset + n]
                },
                ..p
            };
            let before = self.available;
            let mask = self.partition(part, &mut out[offset..offset + n])?;
            combined |= mask << (i * (p.blocks / 2));
            if i == first && angle.gains[1 - i] != 0. {
                let saved = budgets[i] - (before - self.available);
                budgets[1 - i] += (saved - 24).max(0);
            }
        }
        Ok(combined)
    }

    fn mono(&mut self, p: Vector<'_>, tf: i8, out: &mut [f32]) -> Result<u32> {
        if out.len() == 1 {
            out[0] = self.sign()?;
            return Ok(1);
        }
        let layout = Resolution::new(out.len(), p.blocks, tf);
        let mut scratch = [0.0; 176];
        let fold = &mut scratch[..p.source.len()];
        fold.copy_from_slice(p.source);
        let fill = layout.prepare(fold, p.fill);
        let coded = Vector {
            fill,
            blocks: layout.blocks,
            source: fold,
            ..p
        };
        let mask = self.partition(coded, out)?;
        Ok(layout.restore(out, mask))
    }

    fn joint(
        &mut self,
        mut p: Vector<'_>,
        tf: i8,
        intensity: bool,
        left: &mut [f32],
        right: &mut [f32],
        history: &mut [f32],
    ) -> Result<u32> {
        if left.len() == 1 {
            left[0] = self.sign()?;
            right[0] = self.sign()?;
            history[0] = left[0];
            return Ok(1);
        }
        let split = if intensity {
            Split::Intensity
        } else {
            Split::Stereo
        };
        let angle = self.angle(split, left.len(), p.lm, &mut p.bits)?;
        if let Some(trace) = self.trace.as_mut() {
            trace.theta = Some(angle.q14 as u16);
            trace.inverted = angle.inverted;
        }
        let [mid, side] = angle.gains;
        let mask;
        if left.len() == 2 {
            // In two dimensions the orthogonal complement has only a sign.
            let sign = if mid != 0.0 && side != 0.0 {
                p.bits -= 8;
                self.sign()?
            } else {
                1.0
            };
            let (primary, other) = if angle.q14 > 8192 {
                p.component = 1;
                (&mut *right, &mut *left)
            } else {
                (&mut *left, &mut *right)
            };
            mask = self.mono(p, tf, primary)?;
            save(primary, history);
            other[0] = -sign * primary[1];
            other[1] = sign * primary[0];
            for (a, b) in left.iter_mut().zip(right.iter_mut()) {
                (*a, *b) = (mid * *a - side * *b, mid * *a + side * *b);
            }
        } else {
            let mut budgets = angle.budgets(p.bits, None);
            let first = usize::from(budgets[1] > budgets[0]);
            let mut combined = 0;
            for i in [first, 1 - first] {
                let before = self.available;
                let mut part = Vector {
                    bits: budgets[i],
                    component: i as u8,
                    ..p
                };
                if i == 0 {
                    if mid == 0.0 {
                        part.fill = 0;
                    }
                    combined |= self.mono(part, tf, left)?;
                    save(left, history);
                } else {
                    // Only the normalized mid vector can be folded.
                    part.source = &[];
                    part.fill = 0;
                    part.gain = side;
                    combined |= self.mono(part, tf, right)?;
                }
                if i == first && angle.gains[1 - i] != 0.0 {
                    let saved = budgets[i] - (before - self.available);
                    budgets[1 - i] += (saved - 24).max(0);
                }
            }
            mask = combined;
            mix(left, right, mid);
        }
        if angle.inverted {
            for x in right {
                *x = -*x;
            }
        }
        Ok(mask)
    }
}

fn save(v: &[f32], history: &mut [f32]) {
    let scale = (v.len() as f32).sqrt();
    for (x, &y) in history.iter_mut().zip(v) {
        *x = y * scale;
    }
}

fn mix(mid: &mut [f32], side: &mut [f32], scale: f32) {
    let overlap = mid.iter().zip(&*side).map(|(x, y)| x * y).sum::<f32>() * (2. * scale);
    let combined = scale * scale + side.iter().map(|x| x * x).sum::<f32>();
    if combined - overlap.abs() < 0.0006 {
        side.copy_from_slice(mid);
        return;
    }
    let a = (combined - overlap).sqrt().recip();
    let b = (combined + overlap).sqrt().recip();
    for (x, y) in mid.iter_mut().zip(side) {
        (*x, *y) = (a * (scale * *x - *y), b * (scale * *x + *y));
    }
}

#[derive(Clone, Copy)]
pub(super) struct Controls {
    pub transient: bool,
    pub spread: u8,
    pub tf: [i8; BANDS],
    pub trace: bool,
}

pub(super) fn read(
    g: Geometry,
    rd: &mut RangeDecoder<'_>,
    plan: &Plan,
    tools: Controls,
    seed: &mut u32,
) -> Result<Spectrum> {
    let mut out = Spectrum::new(g);
    let mut saved: [Vec<f32>; 2] = std::array::from_fn(|_| vec![0.; g.samples()]);
    let blocks = if tools.transient { 1 << g.lm } else { 1 };
    let limit = rd.storage() as i32 * 64 - 8 * i32::from(plan.anti_reserved);
    let first_bin = EDGES[g.start] << g.lm;
    let mut balance = plan.balance;
    let mut anchor = None;
    let mut move_anchor = true;
    for i in g.bands() {
        let bins = g.bins(i);
        let n = bins.len();
        let before = rd.tell_frac() as i32;
        let available = limit - before - 1;
        let shape = plan.bands[i].shape;
        let bits = if i < plan.coded_end {
            let correction = balance / (plan.coded_end - i).min(3) as i32;
            (shape + correction).min(available + 1).clamp(0, 16383)
        } else {
            0
        };

        if (move_anchor || anchor.is_none()) && (bins.start >= first_bin + n || i == g.start + 1) {
            anchor = Some(bins.start);
        }
        move_anchor = bits > 8 * n as i32;
        if plan.dual && i == plan.intensity {
            // The first intensity band already folds from a shared mid.
            let [l, r] = &mut saved;
            for (a, b) in l[..bins.start].iter_mut().zip(&r[..bins.start]) {
                *a = (*a + b) * 0.5;
            }
        }
        let tf = tools.tf[i];
        let folded = anchor
            .filter(|_| tools.spread != 3 || blocks > 1 || tf < 0)
            .map(|edge| first_bin.max(edge.saturating_sub(n)));
        let mut fill = [(1 << blocks) - 1; 2];
        let mut source = [[0.0; 176]; 2];
        if let Some(at) = folded {
            fill = [0; 2];
            for (j, masks) in out.masks.iter().enumerate().take(i).skip(g.start) {
                let from = g.bins(j);
                if from.start < at + n && from.end > at {
                    for (mask, &prior) in fill.iter_mut().zip(masks) {
                        *mask |= u32::from(prior);
                    }
                }
            }
            for (history, dst) in saved.iter().zip(&mut source) {
                let count = n.min(bins.start - at);
                dst[..count].copy_from_slice(&history[at..at + count]);
                if count < n {
                    // RFC 8251 §9: hybrid band 18 needs the final half
                    // of band 17 a second time to span all twelve bins.
                    dst.copy_within(count * 2 - n..count, count);
                }
            }
        }
        rd.group(CeltSymbols::F.spectral_shape, i as u32);
        let mut reader = Reader {
            rd,
            seed,
            band: i,
            spread: tools.spread,
            available,
            trace: tools.trace.then_some(&mut out.evidence[i]),
        };
        let v = Vector {
            lm: g.lm as i32,
            blocks,
            bits,
            component: 0,
            gain: 1.,
            fill: fill[0] | fill[1],
            source: if folded.is_some() {
                &source[0][..n]
            } else {
                &[]
            },
        };
        if g.channels == 2 && (!plan.dual || i >= plan.intensity) {
            let [l, r] = &mut out.channels;
            let mask = reader.joint(
                v,
                tf,
                i >= plan.intensity,
                &mut l[bins.clone()],
                &mut r[bins.clone()],
                &mut saved[0][bins],
            )?;
            out.masks[i] = [mask as u8; 2];
        } else {
            for ch in 0..g.channels {
                let target = &mut out.channels[ch][bins.clone()];
                let part = Vector {
                    component: ch as u8,
                    bits: bits / g.channels as i32,
                    fill: fill[ch],
                    source: if folded.is_some() {
                        &source[ch][..n]
                    } else {
                        &[]
                    },
                    ..v
                };
                out.masks[i][ch] = reader.mono(part, tf, target)? as u8;
                save(target, &mut saved[ch][bins.clone()]);
            }
        }
        let after = rd.tell_frac();
        if tools.trace {
            out.evidence[i].cost = before as u32..after;
        }
        balance += shape - (after as i32 - before);
    }
    Ok(out)
}

impl Spectrum {
    pub fn new(g: Geometry) -> Self {
        Self {
            channels: std::array::from_fn(|i| {
                if i < g.channels {
                    vec![0.; g.samples()]
                } else {
                    Vec::new()
                }
            }),
            ..Self::default()
        }
    }

    pub fn prevent_collapse(
        &mut self,
        g: Geometry,
        plan: &Plan,
        levels: &Levels,
        history: &[Levels; 2],
        mut seed: u32,
    ) {
        let blocks = 1 << g.lm;
        for i in g.bands() {
            let width = g.bins(i).len();
            let depth = (1 + plan.bands[i].shape) / width as i32;
            let threshold = 0.5 * (-0.125 * depth as f32).exp2();
            for ch in 0..g.channels {
                let vector = &mut self.channels[ch][g.bins(i)];
                let previous = history.each_ref().map(|frame| {
                    if g.channels == 1 {
                        frame[i][0].max(frame[i][1])
                    } else {
                        frame[i][ch]
                    }
                });
                let increase = (levels[i][ch] - previous[0].min(previous[1])).max(0.);
                let gain = if blocks == 8 {
                    2.0 * std::f32::consts::SQRT_2
                } else {
                    2.0
                };
                let level = threshold.min(gain * (-increase).exp2()) / (width as f32).sqrt();
                let mut changed = false;
                for b in 0..blocks {
                    if self.masks[i][ch] & (1 << b) == 0 {
                        for x in vector[b..].iter_mut().step_by(blocks) {
                            *x = if random(&mut seed) & 0x8000 != 0 {
                                level
                            } else {
                                -level
                            };
                        }
                        changed = true;
                    }
                }
                if changed {
                    normalize(vector, 1.0);
                }
            }
        }
    }

    pub fn scale(&mut self, g: Geometry, levels: &Levels) {
        for i in g.bands() {
            for ch in 0..g.channels {
                // RFC 8251 §8 bounds extreme energy before exponentiation.
                let multiplier = (levels[i][ch] + mean(i)).min(32.0).exp2() / 32768.;
                for x in &mut self.channels[ch][g.bins(i)] {
                    *x *= multiplier;
                }
            }
        }
    }
}
