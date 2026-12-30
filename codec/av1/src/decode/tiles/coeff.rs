//! Transform type and level-map syntax (§§5.11.39–41, 5.11.47–48, 8.3.2).
//! Magnitudes are decoded in reverse scan order, signs and the Golomb
//! extensions in forward order. Probability contexts use the bounded
//! magnitudes available during the first pass.
use wire_codec::WireSchema;

use super::{
    Leaf, Result, Transform,
    cdf::Model,
    entropy::Entropy,
    scan,
    state::{CoeffContext, Reader},
    tx_class,
};

// EOB is one past the last nonzero coefficient in scan order. The raw
// arithmetic symbol selects a bucket before the extra bits are read.
wire_codec::value_table! {
    Eob1024, "av1.eob_pt_1024", media_standards::AV1, "5.11.39",
    [
        (Exact(0), Assigned, "EOB 1", "Only the first coefficient is nonzero."),
        (Exact(1), Assigned, "EOB 2", "The second coefficient is the last nonzero one."),
        (Exact(2), Assigned, "EOB 3-4", "Refine the end position with 1 extra bit."),
        (Exact(3), Assigned, "EOB 5-8", "Refine the end position with 2 extra bits."),
        (Exact(4), Assigned, "EOB 9-16", "Refine the end position with 3 extra bits."),
        (Exact(5), Assigned, "EOB 17-32", "Refine the end position with 4 extra bits."),
        (Exact(6), Assigned, "EOB 33-64", "Refine the end position with 5 extra bits."),
        (Exact(7), Assigned, "EOB 65-128", "Refine the end position with 6 extra bits."),
        (Exact(8), Assigned, "EOB 129-256", "Refine the end position with 7 extra bits."),
        (Exact(9), Assigned, "EOB 257-512", "Refine the end position with 8 extra bits."),
        (Exact(10), Assigned, "EOB 513-1024", "Refine the end position with 9 extra bits."),
    ]
}

// A smaller transform can only signal a prefix of the same buckets.
macro_rules! eob_prefix {
    ($ty:ident, $name:literal) => {
        struct $ty;
        impl wire_codec::InspectValues for $ty {
            const TABLE: &'static wire_codec::ValueTable = &wire_codec::ValueTable::new(
                $name,
                Eob1024::TABLE.refs,
                Eob1024::TABLE.entries().split_at(Model::$ty.alphabet()).0,
            );
        }
    };
}
eob_prefix!(EobPt16, "av1.eob_pt_16");
eob_prefix!(EobPt32, "av1.eob_pt_32");
eob_prefix!(EobPt64, "av1.eob_pt_64");
eob_prefix!(EobPt128, "av1.eob_pt_128");
eob_prefix!(EobPt256, "av1.eob_pt_256");
eob_prefix!(EobPt512, "av1.eob_pt_512");

wire_codec::value_table! {
    LastCoefficientBase, "av1.coeff_base_eob", media_standards::AV1, "5.11.39",
    [
        (Exact(0), Assigned, "1", "The last nonzero coefficient has magnitude one."),
        (Exact(1), Assigned, "2", "The last nonzero coefficient has magnitude two."),
        (Exact(2), Assigned, "3+", "Start at magnitude three and read range increments."),
    ]
}

wire_codec::value_table! {
    CoefficientBase, "av1.coeff_base", media_standards::AV1, "5.11.39",
    [
        (Exact(0), Assigned, "0", "This coefficient is zero."),
        (Exact(1), Assigned, "1", "This coefficient has magnitude one."),
        (Exact(2), Assigned, "2", "This coefficient has magnitude two."),
        (Exact(3), Assigned, "3+", "Start at magnitude three and read range increments."),
    ]
}

wire_codec::value_table! {
    CoefficientIncrement, "av1.coeff_br", media_standards::AV1, "5.11.39",
    [
        (Exact(0), Assigned, "+0", "Keep the current magnitude and stop."),
        (Exact(1), Assigned, "+1", "Add one and stop."),
        (Exact(2), Assigned, "+2", "Add two and stop."),
        (Exact(3), Assigned, "+3", "Add three and continue with another increment or the Golomb extension at level 15."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(
    all_zero,
    domain = Flag,
    doc = "Adaptive flag indicating that all coefficients in the transform block are zero, skipping transform type, EOB, and coefficient coding."
)]
#[wire_transient(
    intra_tx_type,
    domain = Contextual,
    doc = "Index in the intra transform set selected by reduced_tx_set and the transform dimensions for nonzero lossy luma blocks."
)]
#[wire_transient(
    inter_tx_type,
    domain = Contextual,
    doc = "Index in the inter transform set selected by reduced_tx_set and the transform dimensions for nonzero lossy luma blocks."
)]
#[wire_transient(
    eob_pt_16,
    values = EobPt16,
    doc = "Adaptive EOB position bucket symbol for a 16-coefficient transform block. Values 0-1 give EOB 1-2 directly and higher values trigger eob_extra refinement."
)]
#[wire_transient(
    eob_pt_32,
    values = EobPt32,
    doc = "Adaptive EOB position bucket symbol for a 32-coefficient transform block. Values 0-1 give EOB 1-2 directly and higher values trigger eob_extra refinement."
)]
#[wire_transient(
    eob_pt_64,
    values = EobPt64,
    doc = "Adaptive EOB position bucket symbol for a 64-coefficient transform block. Values 0-1 give EOB 1-2 directly and higher values trigger eob_extra refinement."
)]
#[wire_transient(
    eob_pt_128,
    values = EobPt128,
    doc = "Adaptive EOB position bucket symbol for a 128-coefficient transform block. Values 0-1 give EOB 1-2 directly and higher values trigger eob_extra refinement."
)]
#[wire_transient(
    eob_pt_256,
    values = EobPt256,
    doc = "Adaptive EOB position bucket symbol for a 256-coefficient transform block. Values 0-1 give EOB 1-2 directly and higher values trigger eob_extra refinement."
)]
#[wire_transient(
    eob_pt_512,
    values = EobPt512,
    doc = "Adaptive EOB position bucket symbol for a 512-coefficient transform block. Values 0-1 give EOB 1-2 directly and higher values trigger eob_extra refinement."
)]
#[wire_transient(
    eob_pt_1024,
    values = Eob1024,
    doc = "Adaptive EOB position bucket symbol for a 1024-coefficient coded region (including larger transforms capped at 32x32). Values 0-1 give EOB 1-2 directly and higher values trigger eob_extra refinement."
)]
#[wire_transient(
    eob_extra,
    domain = Numeric,
    doc = "Adaptive flag supplying the most significant offset bit within an EOB bucket when the EOB position bucket symbol is at least 2."
)]
#[wire_transient(
    eob_extra_bit,
    domain = Numeric,
    doc = "Equiprobable bypass bit, repeated from most to least significant, refining the exact EOB offset after eob_extra."
)]
#[wire_transient(
    coeff_base_eob,
    values = LastCoefficientBase,
    doc = "Adaptive base-magnitude symbol (0-2, representing level 1-3) for the last nonzero coefficient at EOB. Value 2 triggers coeff_br refinement."
)]
#[wire_transient(
    coeff_base,
    values = CoefficientBase,
    doc = "Adaptive base-magnitude symbol (0-3) for a coefficient before EOB in reverse scan order. Value 3 triggers coeff_br refinement."
)]
#[wire_transient(
    coeff_br,
    values = CoefficientIncrement,
    doc = "Adaptive magnitude-range increment (0-3), repeated up to four times per level-3 coefficient until below 3. Reaching level 15 triggers Golomb coding."
)]
#[wire_transient(
    dc_sign,
    domain = Flag,
    doc = "Adaptive sign flag for a nonzero DC coefficient (false = positive, true = negative)."
)]
#[wire_transient(
    sign_bit,
    domain = Flag,
    doc = "Equiprobable bypass sign bit for a nonzero AC coefficient in forward scan order (false = positive, true = negative)."
)]
#[wire_transient(
    golomb_length_bit,
    domain = Flag,
    doc = "Unary Golomb prefix bit for a coefficient at level 15. Up to 19 zeros before the first one set the suffix width."
)]
#[wire_transient(
    golomb_data_bit,
    domain = Numeric,
    doc = "Golomb suffix bit following the implicit leading one, read most significant bit first. Add 14 to the resulting value and keep the low 20 bits for the magnitude."
)]
struct Coeff;

struct Map {
    w: usize,
    h: usize,
    class: u8,
    /// Combined txSzCtx / plane-type index.
    table: usize,
    /// Context selection uses the nominal, not the capped dimensions.
    aspect: std::cmp::Ordering,
}

impl Reader<'_> {
    pub(super) fn coeffs(&mut self, b: &Leaf, tx: &mut Transform) -> Result<CoeffContext> {
        let p = usize::from(tx.plane != 0);
        let size_ctx = ((tx.width.ilog2() + tx.height.ilog2() - 4).div_ceil(2)) as usize;
        let (zero_ctx, dc_ctx) = self.coeff_context(b, tx);
        if self
            .r
            .flag(Coeff::F.all_zero, Model::TxbSkip, size_ctx * 13 + zero_ctx)?
        {
            return Ok(CoeffContext::default());
        }
        let kind = self.transform_type(b, tx)?;
        tx.kind = Some(kind);
        let map = Map {
            w: tx.width.min(32) as usize,
            h: tx.height.min(32) as usize,
            class: tx_class(kind),
            table: 2 * size_ctx + p,
            aspect: tx.width.cmp(&tx.height),
        };
        let positions = scan(tx.size, kind);
        let eob = map.end_of_block(&mut self.r)?;
        tx.eob = eob as u16;
        self.charge::<i32>(positions.len())?;
        let start = self.out.levels.len();
        self.out.levels.resize(start + positions.len(), 0);
        tx.levels = start..self.out.levels.len();
        let levels = &mut self.out.levels[tx.levels.clone()];
        map.magnitudes(&mut self.r, &positions[..eob], levels)?;
        signs(&mut self.r, &positions[..eob], levels, 3 * p + dc_ctx)
    }

    fn coeff_context(&self, b: &Leaf, tx: &Transform) -> (usize, usize) {
        let p = tx.plane as usize;
        let (sx, sy) = self.subsampling(p);
        let (x, y) = (tx.x as usize / 4, tx.y as usize / 4);
        let (w, h) = (tx.width as usize / 4, tx.height as usize / 4);
        let above = &self.above[p][x..(x + w).min(self.h.mi_cols >> sx)];
        let left = &self.left[p][y..(y + h).min(self.h.mi_rows >> sy)];
        let sum: i32 = above.iter().chain(left).map(|c| i32::from(c.dc)).sum();
        let sign = if sum < 0 {
            1
        } else if sum > 0 {
            2
        } else {
            0
        };
        let full = (b.w4() >> sx).max(1) == w && (b.h4() >> sy).max(1) == h;
        let index = if p != 0 {
            let present =
                |edge: &[CoeffContext]| usize::from(edge.iter().any(|c| c.level != 0 || c.dc != 0));
            7 + 3 * usize::from(!full) + present(above) + present(left)
        } else if full {
            0
        } else {
            let level = |edge: &[CoeffContext]| edge.iter().map(|c| c.level).max().unwrap_or(0);
            let a = level(above);
            let l = level(left);
            match (a.min(l), a.max(l)) {
                (0, 0) => 1,
                (0, max) => 2 + usize::from(max > 3),
                (min, max) => 4 + usize::from(max > 3) + usize::from(min > 3),
            }
        };
        (index, sign)
    }

    fn transform_type(&mut self, b: &Leaf, tx: &Transform) -> Result<u8> {
        const INTRA_1: &[u8] = &[9, 0, 10, 11, 3, 1, 2];
        const INTRA_2: &[u8] = &[9, 0, 3, 1, 2];
        const INTER_1: &[u8] = &[9, 10, 11, 12, 13, 14, 15, 0, 1, 2, 4, 5, 3, 6, 7, 8];
        const INTER_2: &[u8] = &[9, 10, 11, 0, 1, 2, 4, 5, 3, 6, 7, 8];
        const INTER_3: &[u8] = &[9, 0];
        const UV_TYPE: [u8; 14] = [0, 1, 2, 0, 3, 1, 2, 2, 1, 3, 1, 2, 3, 0];
        let long = tx.width.max(tx.height);
        if b.lossless || long > 32 || (!b.inter && long == 32) {
            return Ok(0);
        }
        let reduced = self.h.reduced_tx_set;
        let square = (tx.width.min(tx.height).ilog2() - 2) as usize;
        let (table, set, ctx) = if b.inter {
            if reduced || long == 32 {
                (Model::InterTxTypeSet3, INTER_3, square)
            } else if square == 2 {
                (Model::InterTxTypeSet2, INTER_2, 0)
            } else {
                (Model::InterTxTypeSet1, INTER_1, square)
            }
        } else {
            let mode = b
                .filter_intra
                .map_or(b.modes[0], |m| [0, 1, 2, 6, 0][m as usize]);
            let index = 13 * square + mode as usize;
            if reduced || square == 2 {
                (Model::IntraTxTypeSet2, INTRA_2, index)
            } else {
                (Model::IntraTxTypeSet1, INTRA_1, index)
            }
        };
        let x = tx.x as usize / 4;
        let y = tx.y as usize / 4;
        if tx.plane != 0 {
            let candidate = if b.inter {
                self.cell((x << self.sx).max(b.col()), (y << self.sy).max(b.row()))
                    .map_or(0, |c| c.kind)
            } else {
                UV_TYPE[b.modes[1] as usize]
            };
            return Ok(if set.contains(&candidate) {
                candidate
            } else {
                0
            });
        }
        let base = self
            .h
            .segmentation
            .qindex(b.segment as usize, self.h.quant.base_q_idx);
        if base == 0 {
            return Ok(0);
        }
        let field = if b.inter {
            Coeff::F.inter_tx_type
        } else {
            Coeff::F.intra_tx_type
        };
        let kind = set[self.r.symbol(field, table, ctx)? as usize];
        self.fill(
            x,
            y,
            tx.width as usize / 4,
            tx.height as usize / 4,
            |cell| cell.kind = kind,
        );
        Ok(kind)
    }
}

impl Map {
    fn end_of_block(&self, r: &mut Entropy<'_>) -> Result<usize> {
        let f = &Coeff::F;
        let size = (self.w * self.h).ilog2() as usize - 4;
        let (field, model) = [
            (f.eob_pt_16, Model::EobPt16),
            (f.eob_pt_32, Model::EobPt32),
            (f.eob_pt_64, Model::EobPt64),
            (f.eob_pt_128, Model::EobPt128),
            (f.eob_pt_256, Model::EobPt256),
            (f.eob_pt_512, Model::EobPt512),
            (f.eob_pt_1024, Model::EobPt1024),
        ][size];
        let plane = self.table % 2;
        let context = if size >= 5 {
            plane
        } else {
            plane * 2 + usize::from(self.class != 0)
        };
        let token = r.symbol(field, model, context)? as usize;
        if token < 2 {
            return Ok(token + 1);
        }
        let n = token - 2;
        let extra = r.flag(f.eob_extra, Model::EobExtra, self.table * 9 + n)?;
        let mut end = 1 + (1 << (n + 1)) + (usize::from(extra) << n);
        for i in (0..n).rev() {
            end += usize::from(r.bit(f.eob_extra_bit)?) << i;
        }
        Ok(end)
    }

    fn magnitudes(&self, r: &mut Entropy<'_>, order: &[u16], levels: &mut [i32]) -> Result<()> {
        let f = &Coeff::F;
        let last = order.len() - 1;
        let eob_context = usize::from(last > 0)
            + usize::from(last > levels.len() / 8)
            + usize::from(last > levels.len() / 4);
        for (i, &raster) in order.iter().enumerate().rev() {
            let pos = raster as usize;
            let x = pos % self.w;
            let y = pos / self.w;
            let mut level = if i == last {
                1 + r.symbol(
                    f.coeff_base_eob,
                    Model::CoeffBaseEob,
                    4 * self.table + eob_context,
                )?
            } else {
                let context = self.base_context(levels, x, y);
                r.symbol(f.coeff_base, Model::CoeffBase, 42 * self.table + context)?
            };
            if level == 3 {
                let context = self.range_context(levels, x, y);
                let table = (self.table / 2).min(3) * 2 + self.table % 2;
                for _ in 0..4 {
                    let extra = r.symbol(f.coeff_br, Model::CoeffBr, 21 * table + context)?;
                    level += extra;
                    if extra < 3 {
                        break;
                    }
                }
            }
            levels[pos] = level.into();
        }
        Ok(())
    }

    fn magnitude(&self, levels: &[i32], x: usize, y: usize, n: usize, max: i32) -> usize {
        const OFFSETS: [[(usize, usize); 5]; 3] = [
            [(1, 0), (0, 1), (1, 1), (2, 0), (0, 2)],
            [(1, 0), (0, 1), (2, 0), (3, 0), (4, 0)],
            [(1, 0), (0, 1), (0, 2), (0, 3), (0, 4)],
        ];
        let mut sum = 0usize;
        for &(dx, dy) in &OFFSETS[self.class as usize][..n] {
            if x + dx < self.w && y + dy < self.h {
                sum += levels[(y + dy) * self.w + x + dx].min(max) as usize;
            }
        }
        sum.div_ceil(2)
    }

    fn base_context(&self, levels: &[i32], x: usize, y: usize) -> usize {
        if self.class == 0 && x + y == 0 {
            return 0;
        }
        // The 19 coefficient offset maps in §8.3.2 have just three shapes.
        // The long side of a rectangle contributes a two-row/column band.
        let offset = match self.class {
            1 => 26 + 5 * x.min(2),
            2 => 26 + 5 * y.min(2),
            _ if self.aspect.is_lt() && y < 2 => 11,
            _ if self.aspect.is_gt() && x < 2 => 16,
            _ if x + y == 1 => 1,
            _ if x + y <= 3 => 6,
            _ => 21,
        };
        offset + self.magnitude(levels, x, y, 5, 3).min(4)
    }

    fn range_context(&self, levels: &[i32], x: usize, y: usize) -> usize {
        let near = match self.class {
            1 => x == 0,
            2 => y == 0,
            _ => x < 2 && y < 2,
        };
        let offset = if x + y == 0 {
            0
        } else if near {
            7
        } else {
            14
        };
        offset + self.magnitude(levels, x, y, 3, 15).min(6)
    }
}

fn signs(
    r: &mut Entropy<'_>,
    order: &[u16],
    levels: &mut [i32],
    dc_context: usize,
) -> Result<CoeffContext> {
    let f = &Coeff::F;
    let mut context = CoeffContext::default();
    for &raster in order {
        let value = &mut levels[raster as usize];
        if *value == 0 {
            continue;
        }
        let negative = if raster == 0 {
            let neg = r.flag(f.dc_sign, Model::DcSign, dc_context)?;
            context.dc = if neg { -1 } else { 1 };
            neg
        } else {
            r.bit(f.sign_bit)?
        };
        if *value == 15 {
            let mut zeros = 0;
            while !r.bit(f.golomb_length_bit)? {
                zeros += 1;
                if zeros == 20 {
                    return Err(r.invalid(
                        f.golomb_length_bit,
                        "AV1 coefficient Golomb code exceeds 20 bits",
                    ));
                }
            }
            let mut suffix = 1;
            for _ in 0..zeros {
                suffix = 2 * suffix + i32::from(r.bit(f.golomb_data_bit)?);
            }
            *value = (14 + suffix) & 0xfffff;
        }
        context.level = (i32::from(context.level) + *value).min(63) as u8;
        if negative {
            *value = -*value;
        }
    }
    Ok(context)
}

#[test]
fn coefficient_codes_follow_the_coded_region_and_last_position() {
    use wire_codec::ValueDomain;

    let f = &Coeff::F;
    for (field, last) in [
        (f.eob_pt_16, 4),
        (f.eob_pt_32, 5),
        (f.eob_pt_64, 6),
        (f.eob_pt_128, 7),
        (f.eob_pt_256, 8),
        (f.eob_pt_512, 9),
        (f.eob_pt_1024, 10),
    ] {
        let table = field.descriptor().semantics.values.unwrap();
        assert!(table.lookup(last).is_some());
        assert!(table.lookup(last + 1).is_none());
    }
    let base = f.coeff_base.descriptor().semantics.values.unwrap();
    let last = f.coeff_base_eob.descriptor().semantics.values.unwrap();
    assert_eq!(base.lookup(0).unwrap().label, "0");
    assert_eq!(last.lookup(0).unwrap().label, "1");
    assert_eq!(base.lookup(3).unwrap().label, "3+");
    assert!(last.lookup(3).is_none());
    for field in [f.intra_tx_type, f.inter_tx_type] {
        let semantics = field.descriptor().semantics;
        assert_eq!(semantics.domain, Some(ValueDomain::Contextual));
        assert!(semantics.values.is_none());
    }
}
