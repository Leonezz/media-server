//! CDEF filter blocks and restoration units (AV1 §§5.11.55–58).
use wire_codec::WireSchema;

use crate::headers::{SGR_EPSILON, inverse_recenter};

use super::{Cdef, Leaf, Restoration, Result, TileError, cdf::Model, state::Reader};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_scope(restoration_unit)]
#[wire_scope(wiener_tap)]
#[wire_scope(sgr_xqd)]
#[wire_transient(cdef_idx)]
#[wire_transient(use_wiener)]
#[wire_transient(use_sgrproj)]
#[wire_transient(restoration_type)]
#[wire_transient(lr_sgr_set)]
#[wire_transient(subexp_more_bools)]
#[wire_transient(subexp_bools)]
#[wire_transient(subexp_unif_bools)]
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
