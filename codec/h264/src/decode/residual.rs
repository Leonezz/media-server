//! Residual syntax (§7.3.5.3), context derivation and routing of chroma
//! and Intra16x16 DC into the individual 4×4 inverse transforms.

use wire_codec::BitCursor;

use super::{
    Geometry, Grid, Macroblock, Mode, PlaneSample, Rect, Result,
    entropy::{Category, Entropy, Neighbours, Syntax},
    neighbours::{Location, RASTER},
    probe::Probe,
    transform::{Quant, Scaling},
};

pub(super) type Residual = [[i32; 256]; 3];

pub(super) struct Blocks<'a, 'b> {
    pub at: Location<'a>,
    pub entropy: &'b mut Entropy,
    pub mb: &'b mut Macroblock,
    pub scaling: &'a Scaling,
    pub cabac: bool,
    pub geometry: Geometry,
    pub probe: Option<&'b mut Probe>,
}

fn selected(p: &PlaneSample, grid: Grid) -> usize {
    let (x, y) = p.point;
    (y as usize % grid.height() / 4) * (grid.width() / 4) + x as usize % grid.width() / 4
}

impl<'a> Blocks<'a, '_> {
    fn context(&self, plane: usize, raster: usize, dc: bool) -> Neighbours {
        let at = self.at;
        let intra = self.mb.mode.intra();
        // In CAVLC the DC token of I16 uses the 4×4 AC context at the
        // origin. CABAC uses the separate coded DC group across the edge.
        if dc && self.cabac {
            let group = |m: &Macroblock| m.dc[plane];
            return Neighbours {
                left: at.left.map(group),
                top: at.top.map(group),
                field: self.mb.field_coded,
                intra,
            };
        }
        let grid = self.geometry.grid(plane);
        let width = grid.width() / 4;
        let current = &self.mb.nonzero[plane];
        // §9.3.3.1.1.9. An 8×8 flag only takes context from another
        // 8×8 transform (or PCM). The converse uses the containing 8×8.
        let neighbour = |m: &Macroblock, i: usize| {
            if self.cabac
                && self.mb.transform_8x8 == Some(true)
                && !grid.subsampled()
                && m.mode != Mode::Pcm
                && m.transform_8x8 != Some(true)
            {
                0
            } else {
                m.nonzero[plane][i]
            }
        };
        let left = if raster.is_multiple_of(width) {
            at.block(-1, (raster / width) as isize, grid.width(), grid.height())
                .map(|(m, i)| neighbour(m, i))
        } else {
            Some(current[raster - 1])
        };
        let top = if raster < width {
            at.block(raster as isize, -1, grid.width(), grid.height())
                .map(|(m, i)| neighbour(m, i))
        } else {
            Some(current[raster - width])
        };
        Neighbours {
            left,
            top,
            intra,
            field: self.mb.field_coded,
        }
    }

    fn quant(&self, component: usize) -> Quant<'a> {
        let offset = self.scaling.precision.qp_offset();
        Quant {
            scaling: self.scaling,
            field: self.mb.field_coded,
            qp: (self.mb.qp[component] + offset) as u8,
            component,
            intra: self.mb.mode.intra(),
            bypass: self.mb.qp[0] == -offset && self.scaling.bypass_zero,
        }
    }

    fn dc(&mut self, c: &mut impl BitCursor, component: usize) -> Result<[i32; 16]> {
        let mut levels = [0; 16];
        let grid = self.geometry.grid(component);
        // In common 4:4:4 each component repeats residual_luma().
        // Give each copy distinct slots for DC and 16 scanned blocks.
        let (index, cat) = if grid.subsampled() {
            (16 + component as u32, Category::ChromaDc)
        } else {
            (
                17 * component as u32,
                [Category::LumaDc, Category::CbDc, Category::CrDc][component],
            )
        };
        let n = self.context(component, 0, true);
        let list = &mut levels[..grid.width() * grid.height() / 16];
        self.mb.dc[component] = self.entropy.residual(c, index, cat, n, list)?;
        if self.mb.dc[component] == 0 && self.probe.is_none() {
            return Ok([0; 16]);
        }
        let q = self.quant(component);
        let p = self.probe.as_mut().map(|p| &mut p.planes[component]);
        let index = p.as_ref().map_or(0, |p| selected(p, grid));
        q.dc(list, p, index)
    }

    fn small(
        &mut self,
        c: &mut impl BitCursor,
        component: usize,
        dc: Option<[i32; 16]>,
        out: &mut [i32],
    ) -> Result<()> {
        let grid = self.geometry.grid(component);
        let full = !grid.subsampled();
        let stride = grid.width() / 4;
        let kind = if !full {
            Category::ChromaAc
        } else if dc.is_some() {
            [Category::LumaAc, Category::CbAc, Category::CrAc][component]
        } else {
            [Category::Luma4, Category::Cb4, Category::Cr4][component]
        };
        let indices: &[usize] = if full {
            &RASTER
        } else {
            &[0, 1, 2, 3, 4, 5, 6, 7][..stride * (grid.height() / 4)]
        };
        for (i, &raster) in indices.iter().enumerate() {
            let coded = if full {
                self.mb.pattern & (1 << (i / 4)) != 0
            } else {
                self.mb.pattern >= 32
            };
            let mut levels = [0; 16];
            let mut count = 0;
            if coded {
                let n = self.context(component, raster, false);
                let index = if full {
                    17 * component + i + 1
                } else {
                    19 + (component - 1) * indices.len() + i
                };
                count = self.entropy.residual(
                    c,
                    index as u32,
                    kind,
                    n,
                    &mut levels[usize::from(dc.is_some())..],
                )?;
                self.mb.nonzero[component][raster] = count;
            }
            if count == 0 && self.mb.dc[component] == 0 {
                continue;
            }
            let q = self.quant(component);
            let p = self
                .probe
                .as_mut()
                .map(|p| &mut p.planes[component])
                .filter(|p| selected(p, grid) == raster);
            let data = q.block(&levels, dc.as_ref().map(|d| d[raster]), false, p)?;
            copy_block(out, 4 * stride, raster, 4, &data);
        }
        Ok(())
    }

    fn large(&mut self, c: &mut impl BitCursor, component: usize, out: &mut [i32]) -> Result<()> {
        let first = 1 + 17 * component as u32;
        for group in 0..4 {
            if self.mb.pattern & (1 << group) == 0 {
                continue;
            }
            let mut levels = [0; 64];
            if self.cabac {
                let n = self.context(component, RASTER[4 * group], false);
                let count = self.entropy.residual(
                    c,
                    first + group as u32,
                    [Category::Luma8, Category::Cb8, Category::Cr8][component],
                    n,
                    &mut levels,
                )?;
                if count == 0 {
                    continue;
                }
                for &raster in &RASTER[group * 4..group * 4 + 4] {
                    self.mb.nonzero[component][raster] = count;
                }
            } else {
                // Four syntax lists share a single 8×8 transform (§7.3.5.3.1).
                for part in 0..4 {
                    let index = group * 4 + part;
                    let raster = RASTER[index];
                    let n = self.context(component, raster, false);
                    let mut list = [0; 16];
                    self.mb.nonzero[component][raster] = self.entropy.residual(
                        c,
                        first + index as u32,
                        [Category::Luma4, Category::Cb4, Category::Cr4][component],
                        n,
                        &mut list,
                    )?;
                    for (i, x) in list.into_iter().enumerate() {
                        levels[4 * i + part] = x;
                    }
                }
                if levels.iter().all(|&x| x == 0) {
                    continue;
                }
            }
            let q = self.quant(component);
            let p = self
                .probe
                .as_mut()
                .map(|p| &mut p.planes[component])
                .filter(|p| {
                    let (x, y) = p.point;
                    (x as usize / 8 % 2) + 2 * (y as usize / 8 % 2) == group
                });
            let data = q.block(&levels, None, !self.cabac, p)?;
            copy_block(out, 16, group, 8, &data);
        }
        Ok(())
    }

    pub fn read(mut self, c: &mut impl BitCursor) -> Result<Residual> {
        let large = self.mb.transform_8x8 == Some(true);
        let separate = matches!(self.mb.mode, Mode::Intra16(_));
        if let Some(probe) = &mut self.probe {
            for (component, plane) in probe.planes.iter_mut().enumerate() {
                let subsampled = self.geometry.grid(component).subsampled();
                if subsampled && self.mb.pattern < 16 {
                    plane.rect = self
                        .geometry
                        .grid(component)
                        .component(Rect::square(self.at.x, self.at.y, 16));
                    continue;
                }
                let size = if subsampled {
                    4
                } else if large {
                    8
                } else if self.mb.mode.intra() || self.mb.pattern & 15 != 0 {
                    4
                } else {
                    16
                };
                let (x, y) = plane.point;
                plane.rect = Rect::square(x as usize / size * size, y as usize / size * size, size);
            }
        }
        let mut out = [[0; 256]; 3];
        if self.mb.pattern != 0 || separate {
            c.scope(Syntax::F.residual, |c| -> Result<()> {
                let full_planes = if self.geometry.common_444() { 3 } else { 1 };
                for (component, band) in out.iter_mut().enumerate().take(full_planes) {
                    let dc = separate.then(|| self.dc(c, component)).transpose()?;
                    if large {
                        self.large(c, component, band)?;
                    } else {
                        self.small(c, component, dc, band)?;
                    }
                }
                if self.geometry.grid(1).subsampled() && self.mb.pattern >= 16 {
                    let cb = self.dc(c, 1)?;
                    let cr = self.dc(c, 2)?;
                    self.small(c, 1, Some(cb), &mut out[1])?;
                    self.small(c, 2, Some(cr), &mut out[2])?;
                }
                Ok(())
            })?;
        }
        if self.quant(0).bypass && self.mb.mode.intra() {
            let planes = self.geometry.plane_count();
            for (i, band) in out.iter_mut().enumerate().take(planes) {
                let p = self.probe.as_mut().map(|p| &mut p.planes[i]);
                dpcm(self.mb, self.geometry.grid(i), band, p);
            }
        }
        Ok(out)
    }
}

fn copy_block(out: &mut [i32], stride: usize, index: usize, width: usize, block: &[i32]) {
    let columns = stride / width;
    let offset = (index / columns * stride + index % columns) * width;
    for row in 0..width {
        let start = offset + row * stride;
        out[start..start + width].copy_from_slice(&block[row * width..(row + 1) * width]);
    }
}

// §8.5.15: in transform bypass, directional residual accumulation runs
// across the entire prediction block, not the separate AC transforms.
fn dpcm(mb: &Macroblock, grid: Grid, values: &mut [i32], mut capture: Option<&mut PlaneSample>) {
    let stride = grid.width();
    let size = if grid.subsampled() {
        stride
    } else if matches!(mb.mode, Mode::Intra16(_)) {
        16
    } else if mb.transform_8x8 == Some(true) {
        8
    } else {
        4
    };
    let height = if grid.subsampled() {
        grid.height()
    } else {
        size
    };
    for y in (0..grid.height()).step_by(height) {
        for x in (0..stride).step_by(size) {
            let vertical = if grid.subsampled() {
                match mb.chroma_mode {
                    Some(2) => true,
                    Some(1) => false,
                    _ => continue,
                }
            } else {
                let mode = if let Mode::Intra16(mode) = mb.mode {
                    mode
                } else {
                    mb.intra_modes[y + x / 4]
                };
                match mode {
                    0 => true,
                    1 => false,
                    _ => continue,
                }
            };
            if let Some(p) = &mut capture {
                let px = p.rect.x as usize % stride;
                let py = p.rect.y as usize % grid.height();
                if (px / size, py / height) == (x / size, y / height)
                    && let Some(t) = &mut p.transform
                {
                    let width = p.rect.width as usize;
                    let mut before = Vec::with_capacity(width * width);
                    for j in py..py + width {
                        before.extend_from_slice(&values[j * stride + px..j * stride + px + width]);
                    }
                    t.before_dpcm = Some(before);
                }
            }
            for row in 0..height {
                for column in 0..size {
                    let pos = (y + row) * stride + x + column;
                    if vertical && row > 0 {
                        values[pos] += values[pos - stride];
                    } else if !vertical && column > 0 {
                        values[pos] += values[pos - 1];
                    }
                }
            }
        }
    }
}
