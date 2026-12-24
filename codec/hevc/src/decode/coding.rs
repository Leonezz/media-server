//! Coding trees, coding units, and transform trees (§§7.3.8.2–7.3.8.10).

use wire_codec::{BitOrder, BitSpan};

use super::{
    Cabac, DecodeError, Frame, Mode, Origin, Rect, Result, Sao, SaoMerge, Syntax,
    intra::ChromaModes,
    trace::{Decision, Prediction, Residual},
    transform::{ComponentBlock, CrossComponent},
};
use crate::params::HevcChromaFormatIdc::{self, Chroma420, Chroma422, Chroma444};
use crate::slice::{SliceType, parameters::Pcm};

#[derive(Default)]
pub(super) struct Qp {
    pub value: i8,
    delta_read: bool,
    chroma_read: bool,
    pub chroma: [i8; 2],
}

impl Qp {
    pub fn reset(&mut self, value: i8) {
        *self = Self {
            value,
            ..Self::default()
        };
    }
}

#[derive(Clone, Copy)]
struct Tree {
    chroma_mode: Option<ChromaModes>,
    // Cb then Cr, with a bottom transform for 4:2:2 leaves.
    chroma_cbf: [[bool; 2]; 2],
    force_split: bool,
    max_depth: u8,
    depth: u8,
    bypass: bool,
}

pub(super) fn chroma_qp(q: i32, format: HevcChromaFormatIdc) -> i32 {
    if format != Chroma420 {
        return q.min(51);
    }
    match q {
        ..30 => q,
        30..=43 => [29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37][(q - 30) as usize],
        _ => q - 6,
    }
}

impl Frame<'_, '_> {
    pub(super) fn tree_unit(&mut self, c: &mut Cabac<'_>) -> Result<()> {
        if self.coding.sao.contains(&true) {
            self.read_sao(c)?;
        }
        let x = (self.addr % self.map.cols) << self.sps.ctb_log2;
        let y = (self.addr / self.map.cols) << self.sps.ctb_log2;
        self.quadtree(c, x, y, self.sps.ctb_log2)
    }

    fn read_sao(&mut self, c: &mut Cabac<'_>) -> Result<()> {
        let a = self.addr;
        let cols = self.map.cols;
        let here = self.map.ctus[a];
        let available = |v: usize| {
            self.map.ctus[v].tile == here.tile && self.map.ctus[v].independent == here.independent
        };
        if !a.is_multiple_of(cols) && available(a - 1) && c.sao_merge_left_flag(0)? {
            self.map.ctus[a].sao = self.map.ctus[a - 1].sao;
            self.map.ctus[a].merge = Some(SaoMerge::Left(a - 1));
            return Ok(());
        }
        if a >= cols && available(a - cols) && c.sao_up()? {
            self.map.ctus[a].sao = self.map.ctus[a - cols].sao;
            self.map.ctus[a].merge = Some(SaoMerge::Above(a - cols));
            return Ok(());
        }
        let f = Syntax::F;
        let mut active = false;
        let mut edge = false;
        let mut class = 0;
        let limit = (1usize << (self.image.bit_depth.min(10) - 5)) - 1;
        for plane in 0..self.image.component_count() {
            let chroma = usize::from(plane != 0);
            if !self.coding.sao[chroma] {
                continue;
            }
            if plane != 2 {
                active = if plane == 0 {
                    c.sao_type_idx_luma(0)?
                } else {
                    c.sao_chroma()?
                };
                edge = active && c.bypass(f.sao_type_suffix)?;
            }
            if !active {
                continue;
            }
            let mut offsets = [0; 4];
            for value in &mut offsets {
                *value = (c.unary(f.sao_offset_abs, limit)? as i16) << self.pps.sao_scale[chroma];
            }
            self.map.ctus[a].sao[plane] = if edge {
                offsets[2] *= -1;
                offsets[3] *= -1;
                if plane != 2 {
                    class = c.bins(
                        if plane == 0 {
                            f.sao_eo_class_luma
                        } else {
                            f.sao_eo_class_chroma
                        },
                        2,
                    )? as u8;
                }
                Sao::Edge { class, offsets }
            } else {
                for value in &mut offsets {
                    if *value != 0 && c.bypass(f.sao_offset_sign)? {
                        *value *= -1;
                    }
                }
                Sao::Band {
                    start: c.bins(f.sao_band_position, 5)? as u8,
                    offsets,
                }
            };
        }
        Ok(())
    }

    fn quadtree(&mut self, c: &mut Cabac<'_>, x: usize, y: usize, log: u8) -> Result<()> {
        let n = 1usize << log;
        let split = if x + n > self.image.width || y + n > self.image.height {
            true
        } else if log > self.sps.min_cb_log2 {
            let neighbors = [
                self.available(x as isize - 1, y as isize),
                self.available(x as isize, y as isize - 1),
            ];
            let inc = neighbors
                .iter()
                .filter(|v| v.is_some_and(|cell| cell.cu_log2 < log))
                .count();
            c.split_cu_flag(inc)?
        } else {
            false
        };

        let group = self.sps.ctb_log2 - self.pps.cu_qp_delta_depth.unwrap_or(0);
        if log == group || (!split && log > group) {
            // §8.6.1 A neighbouring CTB contributes QpYprev, even if its
            // block would otherwise be available for prediction.
            let mask = (1 << self.sps.ctb_log2) - 1;
            let left = if x & mask != 0 {
                self.map.cell(x - 1, y).qp
            } else {
                self.qp.value
            };
            let top = if y & mask != 0 {
                self.map.cell(x, y - 1).qp
            } else {
                self.qp.value
            };
            self.qp.value = (left + top + 1) >> 1;
            self.qp.delta_read = false;
        }
        if log >= self.sps.ctb_log2 - self.pps.chroma_depth {
            self.qp.chroma = [0; 2];
            self.qp.chroma_read = false;
        }

        if split {
            if log <= self.sps.min_cb_log2 {
                return Err(DecodeError::Invalid("coding block at picture edge"));
            }
            let h = n / 2;
            for (xx, yy) in [(x, y), (x + h, y), (x, y + h), (x + h, y + h)] {
                if xx < self.image.width && yy < self.image.height {
                    self.quadtree(c, xx, yy, log - 1)?;
                }
            }
            return Ok(());
        }
        let rect = Rect::square(x, y, n);
        let selected = self.watch.as_ref().is_some_and(|w| rect.contains(w.point));
        let start = c.reader.position();
        let bits = c.reader.consumed();
        c.group(
            Syntax::F.coding_unit,
            (y / 4) * (self.image.width / 4) + x / 4,
            |c| self.coding_unit(c, rect, log),
        )?;
        if selected {
            self.origin = Some(Origin {
                segment: self.segment,
                substream: self.substream,
                substream_offset: self.offset,
                ctu_address: self.addr,
                cu: BitSpan {
                    start: start.shifted_bytes(self.offset),
                    end: c.reader.position().shifted_bytes(self.offset),
                    effective_bits: c.reader.consumed() - bits,
                    bit_order: BitOrder::Msb0,
                },
            });
        }
        self.map.fill(rect, |cell| {
            cell.qp = self.qp.value;
            cell.ready = (1 << self.image.component_count()) - 1;
        });
        Ok(())
    }

    fn coding_unit(&mut self, c: &mut Cabac<'_>, rect: Rect, log: u8) -> Result<()> {
        let x = rect.x as isize;
        let y = rect.y as isize;
        let bypass = self.pps.transquant_bypass_enabled_flag && c.cu_transquant_bypass_flag(0)?;
        let intra_slice = self.slice().slice_type == SliceType::I;
        let skip = if intra_slice {
            false
        } else {
            let neighbors = [self.available(x - 1, y), self.available(x, y - 1)];
            let inc = neighbors
                .iter()
                .filter(|v| v.is_some_and(|cell| cell.mode == Mode::Skip))
                .count();
            c.cu_skip_flag(inc)?
        };
        self.map.fill(rect, |cell| {
            cell.cu_log2 = log;
            cell.bypass = bypass;
        });
        let intra = intra_slice || (!skip && c.pred_mode_flag(0)?);
        let (chroma_mode, force_split, max_depth) = if intra {
            let split = log == self.sps.min_cb_log2 && !c.part_mode(0)?;
            if !split
                && let Some(pcm) = self.sps.pcm
                && (pcm.min_log2..=pcm.max_log2).contains(&log)
                && c.pcm_flag()?
            {
                return self.pcm(c, rect, pcm);
            }
            let mode = self.intra_modes(c, rect, split)?;
            (
                mode,
                split,
                self.sps.max_transform_hierarchy_depth_intra + u8::from(split),
            )
        } else {
            let (partitioned, full_merge) = self.inter(c, rect, skip)?;
            if skip || (!full_merge && !c.rqt_root_cbf(0)?) {
                if let Some(w) = &mut self.watch
                    && rect.contains(w.point)
                {
                    w.observer.residual(if skip {
                        Residual::Skip(rect)
                    } else {
                        Residual::NoTree(rect)
                    });
                }
                return Ok(());
            }
            let max = self.sps.max_transform_hierarchy_depth_inter;
            (None, partitioned && max == 0, max)
        };
        self.transform_tree(
            c,
            rect,
            Tree {
                chroma_mode,
                chroma_cbf: [[self.image.has_chroma(), false]; 2],
                force_split,
                max_depth,
                depth: 0,
                bypass,
            },
        )
    }

    fn pcm(&mut self, c: &mut Cabac<'_>, rect: Rect, pcm: Pcm) -> Result<()> {
        let f = Syntax::F;
        c.zero_alignment(f.pcm_alignment_zero_bit)?;
        let mut i = 0;
        for plane in 0..self.image.component_count() {
            let depth = pcm.depths[usize::from(plane != 0)];
            let shift = self.image.bit_depth - depth;
            let block = self.image.grid(plane).component(rect);
            let stride = self.image.stride(plane);
            let field = if plane == 0 {
                f.pcm_sample_luma
            } else {
                f.pcm_sample_chroma
            };
            for y in block.y..block.y + block.height {
                for x in block.x..block.x + block.width {
                    self.image.planes[plane][y * stride + x] = c.group(f.pcm_sample, i, |c| {
                        Ok(c.reader.raw(field, u32::from(depth))? << shift)
                    })?;
                    i += 1;
                }
            }
        }
        self.map.prediction(rect, Mode::Pcm, [None; 2]);
        self.map
            .fill(rect, |cell| cell.bypass |= pcm.filter_disabled);
        if let Some(w) = &mut self.watch
            && rect.contains(w.point)
        {
            w.observer.prediction(Prediction {
                rect,
                partition: "2N×2N",
                index: 0,
                decision: Decision::Pcm,
                motion: [None; 2],
                weights: None,
                temporal: Vec::new(),
            });
            w.observer.residual(Residual::Pcm(rect));
        }
        c.restart()
    }

    fn transform_tree(&mut self, c: &mut Cabac<'_>, rect: Rect, mut tree: Tree) -> Result<()> {
        let n = rect.width;
        let log = n.ilog2() as u8;
        let depth = usize::from(tree.depth);
        let split = if log > self.sps.max_tb_log2 || tree.force_split {
            true
        } else if log > self.sps.min_tb_log2 && tree.depth < tree.max_depth {
            c.split_transform_flag(usize::from(5 - log))?
        } else {
            false
        };
        let format = self.image.chroma_format;
        if log > 2 || format == Chroma444 {
            let paired = format == Chroma422 && (!split || log == 3);
            for (i, flags) in tree.chroma_cbf.iter_mut().enumerate() {
                if !flags[0] {
                    continue;
                }
                let flag = |c: &mut Cabac<'_>| {
                    if i == 0 {
                        c.cbf_cb(depth)
                    } else {
                        c.cbf_cr(depth)
                    }
                };
                if paired {
                    for (j, value) in flags.iter_mut().enumerate() {
                        *value = c.group(Syntax::F.chroma_cbf, 2 * i + j, flag)?;
                    }
                } else {
                    flags[0] = flag(c)?;
                }
            }
        }
        if split {
            if log <= self.sps.min_tb_log2 {
                return Err(DecodeError::Invalid("transform depth"));
            }
            tree.depth += 1;
            tree.force_split = false;
            let h = n / 2;
            for (dx, dy) in [(0, 0), (h, 0), (0, h), (h, h)] {
                self.transform_tree(c, Rect::square(rect.x + dx, rect.y + dy, h), tree)?;
            }
            return Ok(());
        }
        let chroma = tree.chroma_cbf.iter().flatten().any(|&v| v);
        let mode = match self.map.cell(rect.x, rect.y).mode {
            Mode::Intra(m) => Some(m),
            _ => None,
        };
        let inferred = mode.is_none() && depth == 0 && !chroma;
        let luma = inferred || c.cbf_luma(usize::from(depth == 0))?;
        self.map.fill(rect, |cell| {
            cell.tu_log2 = log;
            cell.cbf = luma;
        });
        let index = (rect.y / 4) * (self.image.width / 4) + rect.x / 4;
        c.group(Syntax::F.transform_unit, index, |c| {
            if luma || chroma {
                self.delta_qp(c, chroma && !tree.bypass)?;
            }
            let block = ComponentBlock {
                rect,
                plane: 0,
                mode,
                bypass: tree.bypass,
            };
            // In 4:4:4 an explicit mode is always different from luma
            // (Table 8-2). Equal directions therefore mean derived mode.
            // Both are None for an inter block.
            if self.pps.cross_component_prediction_enabled_flag
                && luma
                && mode == tree.chroma_mode.map(|m| m.at(rect))
            {
                return self.cross_components(c, block, tree.chroma_cbf);
            }
            self.component(c, block, luma, CrossComponent::Off)?;
            if self.image.has_chroma() {
                self.chroma_transforms(c, rect, tree)?;
            }
            Ok(())
        })
    }

    fn cross_components(
        &mut self,
        c: &mut Cabac<'_>,
        block: ComponentBlock,
        flags: [[bool; 2]; 2],
    ) -> Result<()> {
        let mut scratch = [0; 1024];
        let luma = &mut scratch[..block.rect.width * block.rect.height];
        self.component(c, block, true, CrossComponent::Store(luma))?;
        for (i, [coded, _]) in flags.into_iter().enumerate() {
            let scale = c.cross_component_scale(i)?;
            let cross = if scale == 0 {
                CrossComponent::Off
            } else {
                CrossComponent::Predict { scale, luma }
            };
            self.component(
                c,
                ComponentBlock {
                    plane: i + 1,
                    ..block
                },
                coded,
                cross,
            )?;
        }
        Ok(())
    }

    fn chroma_transforms(&mut self, c: &mut Cabac<'_>, rect: Rect, tree: Tree) -> Result<()> {
        // On subsampled grids four 4×4 luma transforms share the chroma
        // transform(s) of their 8×8 parent, coded at the bottom-right child.
        let grid = self.image.grid(1);
        let parent = if rect.width == 4 && grid.x != 0 {
            if rect.x & 4 == 0 || rect.y & 4 == 0 {
                return Ok(());
            }
            Rect::square(rect.x - 4, rect.y - 4, 8)
        } else {
            rect
        };
        let area = grid.component(parent);
        let mode = tree.chroma_mode.map(|m| m.at(parent));
        for (i, flags) in tree.chroma_cbf.into_iter().enumerate() {
            let component = ComponentBlock {
                rect: area,
                plane: i + 1,
                mode,
                bypass: tree.bypass,
            };
            if area.width == area.height {
                self.component(c, component, flags[0], CrossComponent::Off)?;
            } else {
                for (j, cbf) in flags.into_iter().enumerate() {
                    let block = Rect::square(area.x, area.y + j * area.width, area.width);
                    c.group(Syntax::F.chroma_block, 2 * i + j, |c| {
                        self.component(
                            c,
                            ComponentBlock {
                                rect: block,
                                ..component
                            },
                            cbf,
                            CrossComponent::Off,
                        )
                    })?;
                }
            }
        }
        Ok(())
    }

    fn delta_qp(&mut self, c: &mut Cabac<'_>, chroma: bool) -> Result<()> {
        let f = Syntax::F;
        if self.pps.cu_qp_delta_depth.is_some() && !self.qp.delta_read {
            self.qp.delta_read = true;
            let mut delta = 0;
            while delta < 5 && c.cu_qp_delta_abs(usize::from(delta != 0))? {
                delta += 1;
            }
            if delta == 5 {
                delta += c.exp_golomb(f.cu_qp_delta_abs_suffix, 0)? as i32;
            }
            if delta != 0 && c.bypass(f.cu_qp_delta_sign_flag)? {
                delta = -delta;
            }
            let offset = 6 * i32::from(self.image.bit_depth - 8);
            let modulus = 52 + offset;
            if !(-modulus / 2..modulus / 2).contains(&delta) {
                return Err(DecodeError::Invalid("CU QP delta"));
            }
            self.qp.value =
                ((i32::from(self.qp.value) + delta + offset).rem_euclid(modulus) - offset) as i8;
        }
        if chroma && self.coding.chroma_qp_enabled && !self.qp.chroma_read {
            self.qp.chroma_read = true;
            if c.cu_chroma_qp_offset_flag(0)? {
                let mut index = 0;
                while index + 1 < self.pps.chroma_offsets.len() && c.cu_chroma_qp_offset_idx(0)? {
                    index += 1;
                }
                self.qp.chroma = self.pps.chroma_offsets[index];
            }
        }
        Ok(())
    }
}
