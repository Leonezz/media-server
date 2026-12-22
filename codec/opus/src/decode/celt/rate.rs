//! RFC 6716 §4.3.3. Shape budgets, thresholds, boosts and reservations
//! are in eighths of a bit. Fine energy is in whole bits per channel.

use super::{BANDS, CeltSymbols, EDGES, Geometry, RangeDecoder, Result, width};

// Table 57, omitting the all-zero quality column.
#[rustfmt::skip]
const QUALITY: [[u8; 10]; BANDS] = [
    [ 90, 110, 118, 126, 134, 144, 152, 162, 172, 200],
    [ 80, 100, 110, 119, 127, 137, 145, 155, 165, 200],
    [ 75,  90, 103, 112, 120, 130, 138, 148, 158, 200],
    [ 69,  84,  93, 104, 114, 124, 132, 142, 152, 200],
    [ 63,  78,  86,  95, 103, 113, 123, 133, 143, 200],
    [ 56,  71,  80,  89,  97, 107, 117, 127, 137, 200],
    [ 49,  65,  75,  83,  91, 101, 111, 121, 131, 200],
    [ 40,  58,  70,  78,  85,  95, 105, 115, 125, 200],
    [ 34,  51,  65,  72,  78,  88,  98, 108, 118, 198],
    [ 29,  45,  59,  66,  72,  82,  92, 102, 112, 193],
    [ 20,  39,  53,  60,  66,  76,  86,  96, 106, 188],
    [ 18,  32,  47,  54,  60,  70,  80,  90, 100, 183],
    [ 10,  26,  40,  47,  54,  64,  74,  84,  94, 178],
    [  0,  20,  31,  39,  47,  57,  67,  77,  87, 173],
    [  0,  12,  23,  32,  41,  51,  61,  71,  81, 168],
    [  0,   0,  15,  25,  35,  45,  55,  65,  75, 163],
    [  0,   0,   4,  17,  29,  39,  49,  59,  69, 158],
    [  0,   0,   0,  12,  23,  33,  43,  53,  63, 153],
    [  0,   0,   0,   1,  16,  26,  36,  46,  56, 148],
    [  0,   0,   0,   0,  10,  15,  20,  30,  45, 129],
    [  0,   0,   0,   0,   1,   1,   1,   1,  20, 104],
];

// Appendix A maximum rates for the eight distinct 2.5 ms band widths
// (1, 2, 4, 6, 8, 12, 18 and 22), mono then stereo at each frame size.
const CEILINGS: [[u8; 8]; 8] = [
    [224, 160, 185, 178, 168, 134, 61, 37],
    [224, 240, 207, 198, 183, 144, 66, 40],
    [160, 185, 193, 183, 172, 138, 64, 38],
    [240, 207, 204, 193, 180, 143, 66, 40],
    [185, 193, 193, 183, 172, 138, 65, 39],
    [207, 204, 201, 188, 176, 141, 66, 40],
    [193, 193, 194, 184, 173, 139, 65, 39],
    [204, 201, 198, 187, 175, 140, 66, 40],
];
const LOG_BANDS: [i32; BANDS + 1] = [
    0, 8, 13, 16, 19, 21, 23, 24, 26, 27, 28, 29, 30, 31, 32, 32, 33, 34, 34, 35, 36, 36,
];

fn width_class(i: usize) -> usize {
    match i {
        0..=7 => 0,
        8..=11 => 1,
        12..=14 => 2,
        15..=16 => 3,
        _ => i - 13,
    }
}

pub(super) fn log_width(i: usize) -> i32 {
    [0, 8, 16, 21, 24, 29, 34, 36][width_class(i)]
}

#[derive(Default, Clone, Copy)]
pub(super) struct Budget {
    pub boost: i32,
    pub shape: i32,
    pub fine: u8,
    pub late: bool,
    ceiling: i32,
    threshold: i32,
    tilt: i32,
    bins: i32,
}

impl Budget {
    fn estimate(self, i: usize, quality: usize) -> i32 {
        if quality == 0 {
            return 0;
        }
        let base = if quality == 11 {
            self.ceiling
        } else {
            self.bins * i32::from(QUALITY[i][quality - 1]) / 4
        };
        let tilted = if base > 0 {
            (base + self.tilt).max(0)
        } else {
            0
        };
        tilted + self.boost
    }

    // Each vector has one fewer free coordinate at fixed radius. Joint
    // stereo can spend another degree of freedom coding the split angle.
    fn separate(&mut self, i: usize, g: Geometry, coupled: bool, bits: i32, carry: &mut i32) {
        let channels = g.channels as i32;
        let n = self.bins / channels;
        let unit = 8 * channels;
        let used = (bits + *carry).min(if n == 1 { unit } else { self.ceiling });
        let excess = bits + *carry - used;
        if n == 1 {
            self.late = true;
        } else {
            let dof = self.bins + i32::from(coupled && n > 2);
            let log = dof * (log_width(i) + 8 * g.lm as i32);
            let mut target = used + log / 2 - dof * if n == 2 { 19 } else { 21 };
            if target < 16 * dof {
                target += log / 4;
            } else if target < 24 * dof {
                target += log / 8;
            }
            let energy = ((target + 4 * dof) / (8 * dof)).clamp(0, (used / unit).min(8));
            self.fine = energy as u8;
            self.late = energy * dof * 8 >= target;
        }
        self.shape = used - unit * i32::from(self.fine);
        let extra = (excess / unit).min(8 - i32::from(self.fine));
        if excess > 0 {
            self.late = extra * unit >= excess - *carry;
            self.fine += extra as u8;
        }
        *carry = excess - extra * unit;
    }
}

#[derive(Default)]
pub(super) struct Plan {
    pub bands: [Budget; BANDS],
    pub trim: u8,
    pub intensity: usize,
    pub dual: bool,
    pub coded_end: usize,
    pub anti_reserved: bool,
    pub balance: i32,
}

/// Search a monotone staircase. The final fraction is truncated at 63/64,
/// keeping the previous and next quality anchors distinct even at saturation.
fn highest(limit: usize, fits: impl Fn(usize) -> bool) -> usize {
    let (mut yes, mut no) = (0, limit + 1);
    while yes + 1 < no {
        let next = (yes + no) / 2;
        if fits(next) {
            yes = next;
        } else {
            no = next;
        }
    }
    yes
}

impl Plan {
    fn controls(&mut self, rd: &mut RangeDecoder<'_>, g: Geometry) -> Result<()> {
        let mut free = rd.storage() as i32 * 64;
        let mut first_price = 6;
        let ceilings = &CEILINGS[2 * g.lm + g.channels - 1];
        for i in g.bands() {
            let b = &mut self.bands[i];
            let n = (width(i) << g.lm) as i32;
            b.bins = n * g.channels as i32;
            b.ceiling = b.bins * (64 + i32::from(ceilings[width_class(i)])) / 4;
            b.threshold = (8 * g.channels as i32).max(3 * n / 2);
            let step = (8 * b.bins).min(b.bins.max(48));
            let mut price = first_price;
            rd.group(CeltSymbols::F.band_boost, i as u32);
            rd.field(CeltSymbols::F.boost);
            while b.boost < b.ceiling && rd.tell_frac() as i32 + price * 8 < free {
                if !rd.bit_logp(price as u32)? {
                    break;
                }
                b.boost += step;
                free -= step;
                price = 1;
            }
            if b.boost != 0 {
                first_price = (first_price - 1).max(2);
            }
        }
        self.trim = if rd.tell_frac() as i32 + 48 <= free {
            rd.group(CeltSymbols::F.celt_allocation, 1);
            rd.field(CeltSymbols::F.allocation_trim);
            rd.cdf(&[2, 2, 5, 10, 22, 46, 22, 10, 5, 2, 2])? as u8
        } else {
            5
        };
        for i in g.bands() {
            let b = &mut self.bands[i];
            let slope = i32::from(self.trim) - 5 - g.lm as i32;
            b.tilt = (b.bins * slope * (g.end - i - 1) as i32) >> 3;
            if b.bins == g.channels as i32 {
                b.tilt -= 8 * g.channels as i32;
            }
        }
        Ok(())
    }

    fn interpolate(&self, g: Geometry, total: i32) -> ([i32; BANDS], i32) {
        let floor = g.channels as i32 * 8;
        let measure = |q, fraction: i32| {
            let mut allocations = [0; BANDS];
            let mut active = false;
            let mut used = 0;
            // Bands above the last useful shape get at most a single
            // fine-energy bit. Lower bands must include their full rate.
            for i in g.bands().rev() {
                let b = self.bands[i];
                let base = b.estimate(i, q);
                let step = (b.estimate(i, q + 1) - base).max(0);
                let raw = base + ((fraction * step) >> 6);
                active |= raw >= b.threshold;
                let bits = if active {
                    raw.min(b.ceiling)
                } else if raw >= floor {
                    floor
                } else {
                    0
                };
                allocations[i] = bits;
                used += bits;
            }
            (allocations, used)
        };
        let q = highest(10, |q| measure(q, 0).1 <= total);
        let f = highest(63, |f| measure(q, f as i32).1 <= total);
        measure(q, f as i32)
    }

    pub fn read(rd: &mut RangeDecoder<'_>, g: Geometry, transient: bool) -> Result<Self> {
        let mut plan = Plan::default();
        plan.controls(rd, g)?;
        let mut room = (rd.storage() as i32 * 64 - rd.tell_frac() as i32 - 1).max(0);
        plan.anti_reserved = transient && g.lm >= 2 && room >= (g.lm as i32 + 2) * 8;
        if plan.anti_reserved {
            room -= 8;
        }
        let stop = if room >= 8 { 8 } else { 0 };
        room -= stop;
        let mut intensity = LOG_BANDS[g.end - g.start];
        if g.channels != 2 || room < intensity {
            intensity = 0;
        }
        room -= intensity;
        let dual = if intensity != 0 && room >= 8 { 8 } else { 0 };
        room -= dual;
        let (mut bits, used) = plan.interpolate(g, room);
        let mut free = room - used;
        let floor = 8 * g.channels as i32;
        plan.coded_end = g.end;
        for i in g.bands().rev() {
            let band = plan.bands[i];
            if i == g.start || band.boost > 0 {
                free += stop;
                break;
            }
            let bins = (EDGES[i + 1] - EDGES[g.start]) as i32;
            let before = (EDGES[i] - EDGES[g.start]) as i32;
            let mut adjusted =
                bits[i] + (free / bins) * width(i) as i32 + (free % bins - before).max(0);
            if adjusted >= band.threshold.max(floor + 8) {
                rd.group(CeltSymbols::F.band_skip, i as u32);
                rd.field(CeltSymbols::F.stop_skipping);
                if rd.bit_logp(1)? {
                    break;
                }
                adjusted -= 8;
                free -= 8;
            }
            if intensity != 0 {
                let smaller = LOG_BANDS[i - g.start];
                free += intensity - smaller;
                intensity = smaller;
            }
            let kept = if adjusted >= floor { floor } else { 0 };
            free += bits[i] - kept;
            bits[i] = kept;
            plan.coded_end = i;
        }
        if intensity > 0 {
            rd.group(CeltSymbols::F.stereo_allocation, 0);
            rd.field(CeltSymbols::F.intensity_offset);
            plan.intensity = g.start + rd.uint((plan.coded_end + 1 - g.start) as u32)? as usize;
        }
        if plan.intensity <= g.start {
            free += dual;
        } else if dual > 0 {
            rd.field(CeltSymbols::F.dual_stereo);
            plan.dual = rd.bit_logp(1)?;
        }
        let bins = (EDGES[plan.coded_end] - EDGES[g.start]) as i32;
        let mut leftover = free % bins;
        for i in g.bands() {
            let band = &mut plan.bands[i];
            if i < plan.coded_end {
                let span = width(i) as i32;
                let tail = leftover.min(span);
                leftover -= tail;
                let assigned = bits[i] + free / bins * span + tail;
                let coupled = !plan.dual && i < plan.intensity;
                band.separate(i, g, coupled, assigned, &mut plan.balance);
            } else {
                band.fine = (bits[i] / floor) as u8;
                band.late = band.fine == 0;
            }
        }
        Ok(plan)
    }
}
