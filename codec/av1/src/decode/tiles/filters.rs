//! CDEF filter blocks and restoration units (AV1 §§5.11.55–58).
use wire_codec::WireSchema;

use crate::headers::{SGR_EPSILON, inverse_recenter};

use super::{Cdef, Leaf, Restoration, Result, TileError, cdf::Model, state::Reader};

// These are FrameRestorationType values after the plane-level lr_type remapping.
wire_codec::value_table! {
    UnitRestoration, "av1.restoration_type", media_standards::AV1, "6.10.41",
    [
        (Exact(0), Assigned, "RESTORE_NONE", "Leave this unit unfiltered."),
        (Exact(1), Assigned, "RESTORE_WIENER", "Use Wiener restoration for this unit."),
        (Exact(2), Assigned, "RESTORE_SGRPROJ", "Use self-guided restoration for this unit."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_scope(
    restoration_unit,
    doc = "Loop-restoration unit syntax group for one plane unit intersecting the current superblock, indexed by (plane << 24) | (row << 12) | col."
)]
#[wire_scope(
    wiener_tap,
    doc = "Wiener tap coded as a signed subexponential value at index (1 - axis) * 3 + tap. Vertical taps come first and chroma skips tap 0."
)]
#[wire_scope(
    sgr_xqd,
    doc = "Self-guided restoration weight group, indexed by filter stage (0 or 1) when its epsilon is nonzero, containing its signed sub-exponential code."
)]
#[wire_transient(
    cdef_idx,
    domain = Numeric,
    doc = "Equiprobable bypass literal of cdef_bits bits selecting the CDEF filter strength preset for a 64x64 block on its first non-skip coding block."
)]
#[wire_transient(
    use_wiener,
    domain = Flag,
    doc = "Adaptive flag for a Wiener-configured plane selecting whether this restoration unit applies Wiener filtering (true) or no restoration (false)."
)]
#[wire_transient(
    use_sgrproj,
    domain = Flag,
    doc = "Adaptive flag for an SGRPROJ-configured plane selecting whether this restoration unit applies self-guided restoration (true) or no restoration (false)."
)]
#[wire_transient(
    restoration_type,
    values = UnitRestoration,
    doc = "Adaptive symbol for a switchable plane selecting the unit's restoration filter (0 = none, 1 = Wiener, 2 = self-guided projection)."
)]
#[wire_transient(
    lr_sgr_set,
    values = crate::headers::SgrSet,
    doc = "4-bit equiprobable bypass literal indexing the 16-entry self-guided restoration parameter table that sets filter radii and which sgr_xqd weights are coded."
)]
#[wire_transient(
    subexp_more_bools,
    domain = Flag,
    doc = "Equiprobable bypass continuation flag in signed sub-exponential coding. True advances to the next bucket and false selects subexp_bools in the current bucket."
)]
#[wire_transient(
    subexp_bools,
    domain = Numeric,
    doc = "Equiprobable bypass literal giving the unsigned offset within the selected sub-exponential bucket before inverse recentering around the previous tap or weight."
)]
#[wire_transient(
    subexp_unif_bools,
    domain = Numeric,
    doc = "Non-symmetric unsigned bypass code in 0..(count - start) giving the offset in the final sub-exponential bucket before inverse recentering."
)]
struct Filter;

impl Reader<'_> {
    pub(super) fn read_cdef(&mut self, b: &Leaf) -> Result<()> {
        if b.skip || self.h.coded_lossless || !self.seq.tools.enable_cdef || self.h.allow_intrabc {
            return Ok(());
        }
        let col = b.col() / 16;
        let row = b.row() / 16;
        if self.cdef_set[2 * (row & 1) + (col & 1)] {
            return Ok(());
        }
        let bits = self.h.cdef.bits as usize;
        let index = if bits == 0 {
            0
        } else {
            self.r.literal(Filter::F.cdef_idx, bits)? as u8
        };
        for y in row..row + b.h4().div_ceil(16) {
            for x in col..col + b.w4().div_ceil(16) {
                self.cdef_set[2 * (y & 1) + (x & 1)] = true;
                if x * 16 < self.h.mi_cols && y * 16 < self.h.mi_rows {
                    self.charge::<Cdef>(1)?;
                    self.out.cdef.push(Cdef {
                        x: (x * 64) as u16,
                        y: (y * 64) as u16,
                        index,
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn read_restoration(&mut self, x: usize, y: usize) -> Result<()> {
        if self.h.allow_intrabc {
            return Ok(());
        }
        for plane in 0..self.planes {
            let filter = self.h.restoration.frame_restoration_type[plane];
            if filter == 0 {
                continue;
            }
            let unit = self.h.restoration.unit_size[plane];
            if !matches!(unit, 32 | 64 | 128 | 256) {
                return Err(TileError::Invalid("invalid loop restoration unit size"));
            }
            let (sx, sy) = self.subsampling(plane);
            let units = |dim: usize| self.h.restoration.unit_count(plane, dim);
            let rows = units(self.h.height.div_ceil(1 << sy));
            let cols = units(self.h.upscaled_width.div_ceil(1 << sx));
            let row_at = |mi: usize| (mi * (4 >> sy)).div_ceil(unit);
            let col_at =
                |mi: usize| (mi * (4 >> sx) * self.h.superres_denom as usize).div_ceil(8 * unit);
            for row in row_at(y)..row_at(y + self.sb).min(rows) {
                for col in col_at(x)..col_at(x + self.sb).min(cols) {
                    // Stable across tiles and groups even when unit sizes differ by plane.
                    let address = (plane << 24) | (row << 12) | col;
                    self.scope(Filter::F.restoration_unit, address, |reader| {
                        reader.restoration_unit(plane, row, col, filter)
                    })?;
                }
            }
        }
        Ok(())
    }

    fn restoration_unit(&mut self, p: usize, row: usize, col: usize, filter: u8) -> Result<()> {
        let f = &Filter::F;
        let kind = match filter {
            1 => u8::from(self.r.flag(f.use_wiener, Model::UseWiener, 0)?),
            2 => 2 * u8::from(self.r.flag(f.use_sgrproj, Model::UseSgrproj, 0)?),
            3 => self
                .r
                .symbol(f.restoration_type, Model::RestorationType, 0)?,
            _ => return Err(TileError::Invalid("unknown loop restoration type")),
        };
        let mut unit = Restoration {
            plane: p as u8,
            row: row as u16,
            col: col as u16,
            kind,
            wiener: [[0; 3]; 2],
            sgr_set: 0,
            sgr_xqd: [0; 2],
        };
        if kind == 1 {
            // The bitstream signals vertical first. Reconstruction applies
            // horizontal first, hence the reverse axis mapping on storage.
            for axis in [1, 0] {
                for tap in usize::from(p != 0)..3 {
                    let midpoint = self.wiener[p][axis][tap];
                    let value = self.scope(f.wiener_tap, (1 - axis) * 3 + tap, |r| {
                        r.signed_subexp([-5, -23, -17][tap], 16 << tap, tap + 1, midpoint)
                    })?;
                    unit.wiener[axis][tap] = value;
                    self.wiener[p][axis][tap] = value;
                }
            }
        } else if kind == 2 {
            unit.sgr_set = self.r.literal(f.lr_sgr_set, 4)? as u8;
            for i in 0..2 {
                let value = match (i, SGR_EPSILON[unit.sgr_set as usize][i]) {
                    (0, 0) => 0,
                    (1, 0) => (128 - self.sgr[p][0]).clamp(-32, 95),
                    _ => self.scope(f.sgr_xqd, i, |r| {
                        r.signed_subexp([-96, -32][i], 128, 4, r.sgr[p][i])
                    })?,
                };
                self.sgr[p][i] = value;
                unit.sgr_xqd[i] = value;
            }
        }
        self.charge::<Restoration>(1)?;
        self.out.restoration.push(unit);
        Ok(())
    }

    fn signed_subexp(&mut self, low: i16, count: u32, k: usize, reference: i16) -> Result<i16> {
        let f = &Filter::F;
        let mut start = 0;
        let mut bits = k;
        let value = loop {
            let span = 1 << bits;
            if count - start <= 3 * span {
                break start + self.r.ns(f.subexp_unif_bools, count - start)?;
            }
            if !self.r.bit(f.subexp_more_bools)? {
                break start + self.r.literal(f.subexp_bools, bits)?;
            }
            if start != 0 {
                bits += 1;
            }
            start += span;
        };
        let r = (reference - low) as u32;
        let code = if 2 * r <= count {
            inverse_recenter(r, value)
        } else {
            count - 1 - inverse_recenter(count - 1 - r, value)
        };
        Ok(low + code as i16)
    }
}

#[test]
fn switchable_units_signal_a_filter_and_never_another_switchable_mode() {
    let unit = Filter::F
        .restoration_type
        .descriptor()
        .semantics
        .values
        .unwrap();
    assert_eq!(unit.lookup(1).unwrap().label, "RESTORE_WIENER");
    assert_eq!(unit.lookup(2).unwrap().label, "RESTORE_SGRPROJ");
    assert!(unit.lookup(3).is_none());

    let sets = Filter::F.lr_sgr_set.descriptor().semantics.values.unwrap();
    assert_eq!(sets.entries().len(), 16);
    for (code, epsilons) in [(0, [12, 4]), (10, [0, 5]), (15, [75, 0])] {
        assert_eq!(SGR_EPSILON[code], epsilons);
        let row = sets.lookup(code as u64).unwrap();
        assert_eq!(row.label, format!("SGR {code}"));
        assert!(
            row.summary
                .unwrap()
                .contains(&format!("{} and {}", epsilons[0], epsilons[1]))
        );
    }
    assert!(sets.lookup(16).is_none());
}
