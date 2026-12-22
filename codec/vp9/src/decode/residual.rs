//! Transform traversal, coefficient contexts and reconstruction. VP9
//! §§6.4.21–26, 8.6 and 9.3.2. Coefficients are stored in raster order.
use super::{
    Block, DecodeError, boolean::Bool, prediction::Transform, probabilities::Bin, syntax::Syntax,
    tables::*, tiles::Picture, transform,
};

pub fn transform_type(plane: usize, tx: u8, lossless: bool, inter: bool, mode: u8) -> u8 {
    if plane != 0 || tx == 3 || lossless || inter {
        0
    } else {
        match mode {
            1 | 5 | 8 => 1,
            2 | 6 | 7 => 2,
            4 | 9 => 3,
            _ => 0,
        }
    }
}

pub fn scan(tx: u8, kind: u8) -> &'static [u16] {
    match (tx, kind) {
        (0, 1) => &ROW_SCAN_4,
        (0, 2) => &COL_SCAN_4,
        (0, _) => &DEFAULT_SCAN_4,
        (1, 1) => &ROW_SCAN_8,
        (1, 2) => &COL_SCAN_8,
        (1, _) => &DEFAULT_SCAN_8,
        (2, 1) => &ROW_SCAN_16,
        (2, 2) => &COL_SCAN_16,
        (2, _) => &DEFAULT_SCAN_16,
        _ => &DEFAULT_SCAN_32,
    }
}

impl Picture<'_> {
    pub fn residual(&mut self, b: &mut Bool<'_>, block: &Block) -> Result<bool, DecodeError> {
        let mut any = false;
        let mut serial = 0;
        for plane in 0..3 {
            let (sx, sy) = self.h.color.subsampling(plane);
            let (width, height) = block.mode.plane_size(plane, self.h.color);
            if width > 2 * height || height > 2 * width {
                return Err(DecodeError::ChromaBlock { width, height });
            }
            let tx = block.mode.plane_tx_size(plane, self.h.color);
            let side = 4 << tx;
            let base_x = block.x >> sx;
            let base_y = block.y >> sy;
            let max_x = (self.cols * 8) >> sx;
            let max_y = (self.rows * 8) >> sy;
            for dy in (0..height).step_by(side) {
                for dx in (0..width).step_by(side) {
                    let (x, y) = (base_x + dx, base_y + dy);
                    let area = Transform { plane, x, y, tx };
                    let mut nonzero = false;
                    if x < max_x && y < max_y {
                        if let Some(surface) = &mut self.surface {
                            surface.predict(block, area);
                        }
                        let start_x = x / 4;
                        let start_y = y / 4 % (16 >> sy);
                        let len_x = side.min(max_x - x) / 4;
                        let len_y = side.min(max_y - y) / 4;
                        let top = self.above_coeff[plane][start_x..start_x + len_x].contains(&true);
                        let left = self.left_coeff[plane][start_y..start_y + len_y].contains(&true);
                        let ctx = usize::from(top) + usize::from(left);
                        if block.mode.skip {
                            self.record_skip(area);
                        } else {
                            nonzero = b.scope(Syntax::F.transform, Some(serial), |b| {
                                self.reconstruct(b, block, area, ctx)
                            })?;
                            any |= nonzero;
                        }
                    }
                    let col = x / 4;
                    let row = y / 4 % (16 >> sy);
                    self.above_coeff[plane][col..col + side / 4].fill(nonzero);
                    self.left_coeff[plane][row..row + side / 4].fill(nonzero);
                    serial += 1;
                }
            }
        }
        Ok(any)
    }

    fn record_skip(&mut self, area: Transform) {
        let Some(surface) = &mut self.surface else {
            return;
        };
        let Some(record) = &mut surface.recording.cells else {
            return;
        };
        let plane = &surface.frame.planes[area.plane];
        let n = area.side();
        for y in area.y..area.y + n {
            let first = y * plane.stride + area.x;
            for i in first..first + n {
                record[area.plane][i].prediction = plane.data[i];
            }
        }
    }

    fn reconstruct(
        &mut self,
        b: &mut Bool<'_>,
        block: &Block,
        area: Transform,
        ctx: usize,
    ) -> Result<bool, DecodeError> {
        let depth = self.h.color.bit_depth.as_u8();
        let inter = block.mode.is_inter();
        let lossless = self.h.lossless;
        let kind = transform_type(area.plane, area.tx, lossless, inter, area.mode(block));
        let chroma = usize::from(area.plane != 0);
        let probs = &mut self.model.coef[usize::from(area.tx)][chroma][usize::from(inter)];
        let n = area.side();
        let len = n * n;
        let mut values = [0; 1024];
        let values = &mut values[..len];
        let mut energy = [0u8; 1024];
        let mut eob = true;
        let mut nonzero = false;
        for (i, &pos) in scan(area.tx, kind).iter().enumerate() {
            let pos = usize::from(pos);
            let context = if i == 0 {
                ctx
            } else {
                neighbors(&energy, pos, n, kind)
            };
            let p = &mut probs[band(i, area.tx)][context];
            let level = b.scope(Syntax::F.coefficient, Some(i as u32), |b| {
                if eob && !b.binary(Syntax::F.more_coefs, &mut p[0]) {
                    return None;
                }
                let token = token(b, p);
                energy[pos] = [0, 1, 2, 3, 3, 4, 4, 5, 5, 5, 5][usize::from(token)];
                Some(coefficient(b, token, depth))
            });
            b.check()?;
            let Some(level) = level else { break };
            nonzero = true;
            eob = level != 0;
            values[pos] = level;
        }
        let quant = self.h.dequant[usize::from(block.mode.segment_id)][chroma];
        // Check coefficient ranges for both readers, even when no sample
        // planes are requested. Only the inverse transform needs a surface.
        let at = |i: usize, stride| (area.y + i / n) * stride + area.x + i % n;
        let mut cells = self.surface.as_mut().and_then(|surface| {
            let stride = surface.frame.planes[area.plane].stride;
            surface
                .recording
                .cells
                .as_mut()
                .map(|cells| (&mut cells[area.plane], stride))
        });
        if nonzero {
            let limit = 1i64 << (depth + 7);
            let divisor = if area.tx == 3 { 2 } else { 1 };
            for (i, value) in values.iter_mut().enumerate() {
                let level = *value;
                let product = i64::from(level) * i64::from(quant[usize::from(i != 0)]) / divisor;
                if !(-limit..limit).contains(&product) {
                    return Err(DecodeError::Coefficient);
                }
                *value = product as i32;
                if let Some((cells, stride)) = &mut cells {
                    let cell = &mut cells[at(i, *stride)];
                    cell.level = level;
                    cell.dequantized = *value;
                }
            }
        }
        let Some(surface) = &mut self.surface else {
            return Ok(nonzero);
        };
        let plane = &mut surface.frame.planes[area.plane];
        let cells = &mut surface.recording.cells;
        if nonzero {
            transform::inverse(values, area.tx, kind, lossless, depth);
        }
        for (i, &residual) in values.iter().enumerate() {
            let dst = at(i, plane.stride);
            let prediction = plane.data[dst];
            if let Some(cells) = cells {
                let cell = &mut cells[area.plane][dst];
                cell.prediction = prediction;
                cell.residual = residual;
            }
            plane.data[dst] = (i32::from(prediction) + residual).clamp(0, (1 << depth) - 1) as u16;
        }
        Ok(nonzero)
    }
}

fn band(index: usize, tx: u8) -> usize {
    match index {
        0 => 0,
        1..=2 => 1,
        3..=5 => 2,
        6..=9 => 3,
        10..=12 => 4,
        13..=20 if tx != 0 => 4,
        _ => 5,
    }
}

fn neighbors(energy: &[u8], pos: usize, size: usize, kind: u8) -> usize {
    let first_row = pos < size;
    let first_col = pos.is_multiple_of(size);
    if first_row || (!first_col && kind == 1) {
        usize::from(energy[pos - 1])
    } else if first_col || kind == 2 {
        usize::from(energy[pos - size])
    } else {
        usize::from((energy[pos - 1] + energy[pos - size]).div_ceil(2))
    }
}

fn token(b: &mut Bool<'_>, p: &mut [Bin; 3]) -> u8 {
    const TREE: [[i8; 2]; 10] = [
        [0, 1],
        [-1, 2],
        [3, 5],
        [-2, 4],
        [-3, -4],
        [6, 7],
        [-5, -6],
        [8, 9],
        [-7, -8],
        [-9, -10],
    ];
    b.tree(Syntax::F.token, &TREE, |b, node| {
        if node < 2 {
            b.decision(&mut p[1 + node])
        } else {
            let pivot = p[2].value;
            let row = usize::from((pivot - 1) / 2);
            let mut prob = PARETO_TABLE[row][node - 2];
            if pivot & 1 == 0 {
                prob = prob.midpoint(PARETO_TABLE[row + 1][node - 2]);
            }
            b.raw(prob)
        }
    })
}

fn coefficient(b: &mut Bool<'_>, token: u8, depth: u8) -> i32 {
    const EXTRA: [&[u8]; 6] = [
        &[159],
        &[165, 145],
        &[173, 148, 140],
        &[176, 155, 140, 135],
        &[180, 157, 141, 134, 130],
        &[
            254, 254, 254, 252, 249, 243, 230, 196, 177, 153, 140, 133, 130, 129,
        ],
    ];
    let f = Syntax::F;
    if token == 0 {
        return 0;
    }
    let mag = if token <= 4 {
        i32::from(token)
    } else {
        let category = usize::from(token - 5);
        let mut extra = 0;
        if token == 10 {
            for _ in 8..depth {
                extra = extra * 2 + i32::from(b.flag(f.high_bit, 255));
            }
        }
        for &prob in EXTRA[category] {
            extra = extra * 2 + i32::from(b.flag(f.coef_bit, prob));
        }
        [5, 7, 11, 19, 35, 67][category] + extra
    };
    if b.bit(f.sign_bit) { -mag } else { mag }
}
