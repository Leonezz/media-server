//! H.265 §7.3.8.13 and §8.4.4.2.7. Each coding unit starts with a
//! predictor from the current entropy substream and updates it once.

mod runs;

use super::{
    Cabac, DecodeError, Frame, Mode, Rect, Result, Syntax,
    trace::{Decision, PaletteSample, Prediction, Residual},
};
use runs::{IndexMap, scan};

struct Table {
    entries: Vec<[u16; 3]>,
    // Predictor positions in the order reused at the start of this table.
    reused: Vec<u8>,
    escape: bool,
}

impl Table {
    fn read(c: &mut Cabac<'_>, max: usize, components: usize, depth: u8) -> Result<Self> {
        let f = Syntax::F;
        let mut entries = Vec::with_capacity(max);
        let mut reused = Vec::new();
        let mut pos = 0;
        while pos < c.models.palette.len() && entries.len() < max {
            let run = c.group(f.predictor, pos, |c| {
                let run = c.exp_golomb(f.palette_predictor_run, 0)? as usize;
                if run > c.models.palette.len() - pos {
                    return Err(DecodeError::Invalid("palette predictor run"));
                }
                Ok(run)
            })?;
            if run == 1 {
                break;
            }
            pos += run.saturating_sub(1);
            entries.push(c.models.palette[pos]);
            reused.push(pos as u8);
            pos += 1;
        }
        let first = entries.len();
        if first < max {
            let count = c.exp_golomb(f.num_signalled_palette_entries, 0)? as usize;
            if count > max - first {
                return Err(DecodeError::Invalid("signalled palette size"));
            }
            entries.resize(first + count, [0; 3]);
            if count != 0 {
                for plane in 0..components {
                    c.group(f.palette_component, plane, |c| {
                        for (i, entry) in entries[first..].iter_mut().enumerate() {
                            entry[plane] = c.group(f.palette_entry, i, |c| {
                                Ok(c.bins(f.new_palette_entries, u32::from(depth))? as u16)
                            })?;
                        }
                        Ok(())
                    })?;
                }
            }
        }
        let escape = entries.is_empty() || c.bypass(f.palette_escape_val_present_flag)?;
        Ok(Self {
            entries,
            reused,
            escape,
        })
    }

    // §8.4.4.2.7. Keep unselected entries in predictor order. Equal
    // colours may have distinct indices and must not be deduplicated.
    fn update(mut self, previous: &mut Vec<[u16; 3]>, limit: usize) {
        let mut reused = self.reused.into_iter().peekable();
        for (pos, &entry) in previous.iter().enumerate() {
            if self.entries.len() == limit {
                break;
            }
            if reused.next_if_eq(&(pos as u8)).is_none() {
                self.entries.push(entry)
            }
        }
        *previous = self.entries;
    }
}

fn escape(c: &mut Cabac<'_>, depth: u8, qp: Option<u8>) -> Result<(u16, PaletteSample)> {
    let f = Syntax::F.palette_escape_val;
    let (value, pixel) = if let Some(qp) = qp {
        let value = c.exp_golomb(f, 3)?;
        if value >= 1 << (depth + 1) {
            return Err(DecodeError::Invalid("palette escape level"));
        }
        let scale = [40u64, 45, 51, 57, 64, 72][usize::from(qp % 6)] << (qp / 6);
        let pixel = ((u64::from(value) * scale + 32) >> 6).min((1 << depth) - 1);
        (value as u16, pixel as u16)
    } else {
        let value = c.bins(f, u32::from(depth))? as u16;
        (value, value)
    };
    Ok((pixel, PaletteSample::Escape { value, qp }))
}

impl Frame<'_, '_> {
    pub(super) fn palette(&mut self, c: &mut Cabac<'_>, rect: Rect, bypass: bool) -> Result<()> {
        let config = self
            .sps
            .screen
            .palette
            .as_ref()
            .ok_or(DecodeError::Invalid("missing palette parameters"))?;
        let capacity = usize::from(config.max_predictors);
        let table = Table::read(
            c,
            usize::from(config.max_size),
            self.image.component_count(),
            self.image.bit_depth,
        )?;
        let max = table.entries.len() + usize::from(table.escape) - 1;
        let map = IndexMap::read(c, rect.width, max)?;
        if table.escape {
            self.delta_qp(c, !bypass)?;
        }
        self.map.prediction(rect, Mode::Palette, [None; 2]);
        if let Some(w) = &mut self.watch
            && rect.contains(w.point)
        {
            w.observer.prediction(Prediction {
                rect,
                partition: "2N×2N",
                index: 0,
                decision: Decision::Palette {
                    entries: table.entries.len() as u8,
                    reused: table.reused.len() as u8,
                    escape: table.escape,
                    transpose: map.transpose,
                },
                motion: [None; 2],
                weights: None,
                temporal: Vec::new(),
            });
        }
        for plane in 0..self.image.component_count() {
            let qp = (!bypass).then(|| self.component_qp(plane, false) as u8);
            self.palette_plane(c, rect, plane, qp, &table, &map)?;
        }
        table.update(&mut c.models.palette, capacity);
        Ok(())
    }

    fn palette_plane(
        &mut self,
        c: &mut Cabac<'_>,
        rect: Rect,
        plane: usize,
        qp: Option<u8>,
        table: &Table,
        map: &IndexMap,
    ) -> Result<()> {
        let grid = self.image.grid(plane);
        let area = grid.component(rect);
        let stride = self.image.stride(plane);
        let watch = self.watch.as_mut().filter(|w| rect.contains(w.point));
        let mut samples = watch.as_ref().map(|_| {
            vec![
                PaletteSample::Entry {
                    index: 0,
                    predictor: None
                };
                area.width * area.height
            ]
        });
        let side = rect.width;
        let mut has_escape = false;
        for pos in 0..side * side {
            let p = scan(side, pos);
            let (x, y) = if map.transpose {
                (p / side, p % side)
            } else {
                (p % side, p / side)
            };
            // Traverse in coding order, but select the top-left luma site
            // on the final grid. Transposed 4:2:2 thus tests the other axis.
            if !x.is_multiple_of(1 << grid.x) || !y.is_multiple_of(1 << grid.y) {
                continue;
            }
            let (x, y) = grid.point((x, y));
            let index = map.indices[p];
            let (pixel, sample) = if let Some(entry) = table.entries.get(usize::from(index)) {
                (
                    entry[plane],
                    PaletteSample::Entry {
                        index,
                        predictor: table.reused.get(usize::from(index)).copied(),
                    },
                )
            } else if table.escape && usize::from(index) == table.entries.len() {
                has_escape = true;
                c.group(Syntax::F.palette_escape, plane * side * side + pos, |c| {
                    escape(c, self.image.bit_depth, qp)
                })?
            } else {
                return Err(DecodeError::Invalid("palette index"));
            };
            self.image.planes[plane][(area.y + y) * stride + area.x + x] = pixel;
            if let Some(s) = &mut samples {
                s[y * area.width + x] = sample
            }
        }
        if plane == 0 && table.escape != has_escape {
            return Err(DecodeError::Invalid("palette escape flag"));
        }
        if let (Some(w), Some(samples)) = (watch, samples) {
            w.observer.residual(Residual::Palette {
                c: plane,
                rect: area,
                samples,
            });
        }
        Ok(())
    }
}
