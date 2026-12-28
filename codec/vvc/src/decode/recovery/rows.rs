//! H.266 V4 §§7.3.11.1–4, 9.3.2.3–4. Each WPP row starts a new
//! arithmetic engine with the contexts after the preceding row's first
//! CTU. In one-column tiles those contexts are still current.
//! Non-WPP SAO keeps the engine and reads both left and upper neighbours.
//! Both use the same public leaf reader as ordinary reconstruction.

mod dual;
mod qp;

use dual::{Cclm, Chroma};
use oxideav_h266::{
    alf::AlfPicture,
    alf_syntax::{AlfCtxs, AlfNeighbours, AlfSyntaxConfig, decode_alf_ctu},
    cabac::{ArithDecoder, ContextModel},
    coding_tree::{Cu, SplitConstraints, TreeCtxs, TreeType},
    ctu::{CtuCu, CtuLayout, CtuPos, CtuWalker},
    ctx,
    leaf_cu::{
        CuNeighbourhood, CuPredMode, CuToolFlags, INTRA_PLANAR, IntraNeighbour, LeafCuCtxs,
        LeafCuInfo, LeafCuReader, LeafCuResidual,
    },
    sao::SaoPicture,
    sao_syntax::{SaoCtxs, SaoSyntaxConfig, decode_sao_ctb},
};

use super::{DecodeError, Leaves, QpSubdivisions, Rect, Result, backend, tiles::Subsets};
use crate::VvcChromaFormat;

// Keep only this CTU and the previous CTU row's bottom edge. The first
// row and column are availability sentinels at a slice or tile edge.
#[derive(Clone, Copy, Default)]
struct Cell {
    width: u32,
    height: u32,
    depth: u32,
    skip: bool,
    merge_subblock: bool,
    inter_affine: bool,
    mode: IntraNeighbour,
    // Effective QpY − SliceQpY. Both are in −48..=63.
    qp_delta: i8,
}

struct Neighbours {
    cells: Vec<Cell>,
    above: Vec<Cell>,
    stride: usize,
}

impl Neighbours {
    fn new(size: u32, cols: u32) -> Self {
        // At most (128 / 4 + 1)^2 cells plus one per 4x4 column
        // up to the next CTU boundary, regardless of picture height.
        let stride = size as usize / 4 + 1;
        Self {
            cells: vec![Cell::default(); stride * stride],
            above: vec![Cell::default(); cols as usize * (stride - 1)],
            stride,
        }
    }

    fn begin(&mut self, column: u32) {
        let width = self.stride - 1;
        let x = column as usize * width;
        self.cells[1..self.stride].copy_from_slice(&self.above[x..x + width]);
        for row in self.cells[self.stride..].chunks_exact_mut(self.stride) {
            row[0] = if column == 0 {
                Cell::default()
            } else {
                row[width]
            };
            row[1..].fill(Cell::default());
        }
    }

    fn finish(&mut self, column: u32) {
        let width = self.stride - 1;
        let x = column as usize * width;
        self.above[x..x + width].copy_from_slice(&self.cells[width * self.stride + 1..]);
    }

    fn index(&self, x: u32, y: u32) -> usize {
        let row = (y as usize / 4) % (self.stride - 1);
        let column = (x as usize / 4) % (self.stride - 1);
        (row + 1) * self.stride + column + 1
    }

    fn commit(&mut self, cu: Cu, info: &LeafCuInfo) {
        let cell = Cell {
            width: cu.w,
            height: cu.h,
            depth: cu.cqt_depth,
            skip: info.inter.cu_skip_flag,
            merge_subblock: info.inter.merge_data.merge_subblock_flag,
            inter_affine: info.inter.non_merge.inter_affine_flag,
            qp_delta: info.cu_qp_delta_val as i8,
            mode: IntraNeighbour {
                intra_pred_mode_y: info.intra_pred_mode_y,
                mip: info.intra_mip_flag,
                pred_mode: Some(info.pred_mode),
            },
        };
        let base = self.index(cu.x, cu.y);
        for i in 0..cu.h as usize / 4 {
            let pos = base + i * self.stride;
            self.cells[pos..pos + cu.w as usize / 4].fill(cell);
        }
    }

    fn leaf(&self, cu: Cu) -> CuNeighbourhood {
        let pos = self.index(cu.x, cu.y);
        let mode = |pos: usize| {
            let mode = self.cells[pos].mode;
            mode.pred_mode.map(|_| mode)
        };
        let left = mode(pos - 1);
        let above = mode(pos - self.stride);
        let a = mode(pos - 1 + (cu.h as usize / 4 - 1) * self.stride);
        let b = mode(pos - self.stride + cu.w as usize / 4 - 1);
        CuNeighbourhood {
            left_available: left.is_some(),
            above_available: above.is_some(),
            left,
            above,
            mpm_left: a,
            mpm_above: b,
            mpm_left_available: a.is_some(),
            mpm_above_available: b.is_some(),
            left_ibc: left.and_then(|r| r.pred_mode) == Some(CuPredMode::Ibc),
            above_ibc: above.and_then(|r| r.pred_mode) == Some(CuPredMode::Ibc),
            left_cu_skip: self.cells[pos - 1].skip,
            above_cu_skip: self.cells[pos - self.stride].skip,
            left_intra: left.and_then(|r| r.pred_mode) == Some(CuPredMode::Intra),
            above_intra: above.and_then(|r| r.pred_mode) == Some(CuPredMode::Intra),
            // §9.3.4.2.2, Table 133. Both flags contribute at the
            // neighbours of the top-left sample, not the MPM endpoints.
            left_merge_subblock: self.cells[pos - 1].merge_subblock,
            above_merge_subblock: self.cells[pos - self.stride].merge_subblock,
            left_inter_affine: self.cells[pos - 1].inter_affine,
            above_inter_affine: self.cells[pos - self.stride].inter_affine,
        }
    }
}

#[derive(Clone)]
struct Contexts {
    sao: SaoCtxs,
    alf: Option<AlfCtxs>,
    tree: TreeCtxs,
    leaf: LeafCuCtxs,
}

enum AlfGrid<'s> {
    Picture(AlfPicture),
    Tile {
        picture: &'s mut AlfPicture,
        x: u32,
        y: u32,
    },
}

impl<'s> AlfGrid<'s> {
    fn new(layout: CtuLayout, tile: Option<(&'s mut AlfPicture, Rect)>) -> Result<Self> {
        let cols = layout.pic_width_in_ctbs_y;
        let rows = layout.pic_height_in_ctbs_y;
        let Some((picture, rect)) = tile else {
            return Ok(Self::Picture(AlfPicture::empty(cols, rows)));
        };
        let size = layout.ctb_size_y;
        let (x, y) = (rect.x / size, rect.y / size);
        if !rect.x.is_multiple_of(size)
            || !rect.y.is_multiple_of(size)
            || x + cols > picture.pic_width_in_ctbs_y
            || y + rows > picture.pic_height_in_ctbs_y
        {
            return Err(DecodeError::InconsistentPicture);
        }
        Ok(Self::Tile { picture, x, y })
    }
}

pub(super) struct Reader<'a, 's> {
    data: &'s mut Subsets<'a>,
    arith: ArithDecoder<'a>,
    wpp: bool,
    size: u32,
    row: u32,
    sao: SaoPicture,
    alf: Option<(AlfSyntaxConfig, AlfGrid<'s>)>,
    cfg: SaoSyntaxConfig,
    ctx: Contexts,
    sync: Option<Box<Contexts>>,
    splits: SplitConstraints,
    neighbours: Neighbours,
    tools: CuToolFlags,
    qp: Option<qp::Groups>,
    chroma: Option<Chroma>,
}

impl<'a, 's> Reader<'a, 's> {
    pub(super) fn new(
        walker: &CtuWalker<'_, '_>,
        layout: CtuLayout,
        data: &'s mut Subsets<'a>,
        alf: Option<AlfSyntaxConfig>,
        tile_alf: Option<(&'s mut AlfPicture, Rect)>,
        qp_subdiv: QpSubdivisions,
    ) -> Result<Self> {
        if !matches!(layout.ctb_size_y, 32 | 64 | 128) {
            return Err(DecodeError::InconsistentPicture);
        }
        let sps = walker.sps();
        let sh = walker.slice_header();
        let cfg = SaoSyntaxConfig {
            luma_used: sh.sh_sao_luma_used_flag,
            chroma_used: sh.sh_sao_chroma_used_flag,
            chroma_format_idc: u32::from(sps.sps_chroma_format_idc),
            bit_depth: 8 + sps.sps_bitdepth_minus8,
            slice_type: sh.sh_slice_type,
            sh_cabac_init_flag: walker.sh_cabac_init_flag(),
        };
        let init = cfg.init_type() as u8;
        let qp = walker.slice_qp_y().as_init_qp();
        let mut tools = walker.cu_tool_flags();
        // The backend defaults to 64 for both absent and zero flags.
        tools.max_tb_size_y = crate::decode::rpr::max_tb_size(walker);
        let splits = if tools.slice_is_inter {
            SplitConstraints::inter(sps, layout.pic_width_luma, layout.pic_height_luma)
        } else {
            SplitConstraints::intra_luma(sps, layout.pic_width_luma, layout.pic_height_luma)
        };
        Ok(Self {
            arith: Self::engine(data, 0)?,
            size: layout.ctb_size_y,
            row: 0,
            data,
            wpp: sps.sps_entropy_coding_sync_enabled_flag,
            sao: SaoPicture::empty(layout.pic_width_in_ctbs_y, layout.pic_height_in_ctbs_y),
            cfg,
            alf: alf
                .map(|cfg| AlfGrid::new(layout, tile_alf).map(|grid| (cfg, grid)))
                .transpose()?,
            ctx: Contexts {
                alf: alf.map(|_| AlfCtxs::init(qp)),
                sao: SaoCtxs::init(qp),
                tree: TreeCtxs::init_with_init_type(qp, init),
                leaf: LeafCuCtxs::init_with_init_type(qp, init),
            },
            sync: None,
            splits,
            neighbours: Neighbours::new(layout.ctb_size_y, layout.pic_width_in_ctbs_y),
            tools,
            qp: (qp_subdiv.luma.is_some() || qp_subdiv.chroma.is_some()).then(|| {
                qp::Groups::new(qp_subdiv, walker.slice_qp_y().0, sps.sps_bitdepth_minus8)
            }),
            chroma: (!tools.slice_is_inter && tools.qtbtt_dual_tree_intra).then(|| Chroma {
                splits: SplitConstraints::intra_chroma(
                    sps,
                    layout.pic_width_luma,
                    layout.pic_height_luma,
                )
                .with_chroma_format(tools.chroma_format_idc),
                neighbours: Neighbours::new(layout.ctb_size_y, layout.pic_width_in_ctbs_y),
            }),
        })
    }

    fn engine(data: &Subsets<'a>, row: u32) -> Result<ArithDecoder<'a>> {
        data.data()
            .and_then(|bytes| ArithDecoder::new(bytes).map_err(backend))
            .map_err(|error| data.failure(row, error))
    }

    pub(super) fn decode(&mut self, ctu: &CtuPos) -> Result<Leaves> {
        let first = self.wpp && ctu.x_ctb == 0;
        let wide = self.splits.pic_w > self.size;
        if first && ctu.y_ctb != 0 {
            let consumed = self.terminate("end_of_subset_one_bit")?;
            self.data
                .finish(consumed)
                .map_err(|cause| self.data.failure(self.row, cause))?;
            self.arith = Self::engine(self.data, ctu.y_ctb)?;
            if wide {
                self.ctx = *self.sync.take().ok_or(DecodeError::InconsistentPicture)?;
            }
        }
        self.row = ctu.y_ctb;
        let leaves = self
            .read(ctu)
            .map_err(|cause| self.data.failure(self.row, cause))?;
        if first && wide && ctu.y0 + self.size < self.splits.pic_h {
            self.sync = Some(Box::new(self.ctx.clone()));
        }
        Ok(leaves)
    }

    fn read(&mut self, ctu: &CtuPos) -> Result<Leaves> {
        let params = decode_sao_ctb(
            &mut self.arith,
            &mut self.ctx.sao,
            &self.cfg,
            &self.sao,
            ctu.x_ctb,
            ctu.y_ctb,
            ctu.x_ctb != 0,
            ctu.y_ctb != 0,
        )
        .map_err(backend)?;
        self.sao.set(ctu.x_ctb, ctu.y_ctb, params);
        // §7.3.11.2. The ALF decisions precede both coding trees.
        // CABAC availability is tile-local even when filtering across
        // tiles. Store each decision at its final picture coordinates.
        if let Some((cfg, grid)) = &mut self.alf {
            let (picture, x, y) = match grid {
                AlfGrid::Picture(p) => (p, 0, 0),
                AlfGrid::Tile { picture, x, y } => (&mut **picture, *x, *y),
            };
            decode_alf_ctu(
                &mut self.arith,
                self.ctx
                    .alf
                    .as_mut()
                    .ok_or(DecodeError::InconsistentPicture)?,
                cfg,
                picture,
                x + ctu.x_ctb,
                y + ctu.y_ctb,
                AlfNeighbours {
                    left_avail: ctu.x_ctb != 0,
                    up_avail: ctu.y_ctb != 0,
                },
            )
            .map_err(backend)?;
        }
        let size = self.size;
        let root = Cu {
            x: ctu.x0,
            y: ctu.y0,
            w: size,
            h: size,
            cqt_depth: 0,
            mtt_depth: 0,
        };
        let mut leaves = Leaves::default();
        self.neighbours.begin(ctu.x_ctb);
        // §7.3.11.3. A 128x128 implicit QT can share a single
        // quantization group across its four luma/chroma pairs.
        if self.chroma.is_some()
            && size > 64
            && let Some(qp) = &mut self.qp
        {
            qp.enter(root, false, Branch::Joint(Modes::All), &self.neighbours);
        }
        if let Some(chroma) = &mut self.chroma {
            chroma.neighbours.begin(ctu.x_ctb);
            self.read_dual(root, &mut leaves)?;
            self.chroma
                .as_mut()
                .ok_or(DecodeError::InconsistentPicture)?
                .neighbours
                .finish(ctu.x_ctb);
        } else {
            self.visit(root, 0, None, Branch::Joint(Modes::All), &mut leaves)?;
        }
        self.neighbours.finish(ctu.x_ctb);
        Ok(leaves)
    }

    fn terminate(&mut self, flag: &'static str) -> Result<u64> {
        let value = self
            .arith
            .decode_terminate()
            .map_err(|error| self.data.failure(self.row, backend(error)))?;
        if value != 1 {
            return Err(self.data.failure(
                self.row,
                crate::VvcCodecError::InvalidField {
                    field: flag,
                    value: 0,
                }
                .into(),
            ));
        }
        Ok(self.arith.bits_consumed())
    }

    pub(super) fn finish(&mut self, walker: &mut CtuWalker<'_, '_>) -> Result<(u64, &SaoPicture)> {
        let end = if self.data.is_last() {
            "end_of_slice_one_bit"
        } else {
            "end_of_tile_one_bit"
        };
        let consumed = self.terminate(end)?;
        if let Some((_, AlfGrid::Picture(picture))) = self.alf.take() {
            walker.set_alf_picture(picture).map_err(backend)?;
        }
        Ok((consumed, &self.sao))
    }

    // §7.3.11.4. Read a leaf immediately when its split decision is
    // known. The next split shares this arithmetic stream and sees
    // its predecessor's actual decoded dimensions and prediction mode.
    fn visit(
        &mut self,
        cu: Cu,
        offset: u32,
        middle_tt: Option<bool>,
        parent: Branch,
        out: &mut Leaves,
    ) -> Result<()> {
        if cu.x >= self.splits.pic_w || cu.y >= self.splits.pic_h {
            return Ok(());
        }
        if cu.w < 4 || cu.h < 4 {
            return Err(DecodeError::InconsistentPicture);
        }
        if let Some(qp) = &mut self.qp {
            qp.enter(cu, middle_tt.is_some(), parent, &self.neighbours);
        }
        // Each branch at least halves one dimension. A 128x128
        // root can descend at most ten levels before the 4x4 floor.
        let Some(split) = self.split(cu, offset, middle_tt, parent)? else {
            let cclm = parent != Branch::Chroma(Cclm::Disabled);
            return self.read_leaf(cu, parent.modes(), parent.kind(), cclm, out);
        };
        let child_branch = match parent {
            Branch::Joint(modes) => Branch::Joint(self.child_modes(cu, split, modes)?),
            Branch::Luma => Branch::Luma,
            Branch::Chroma(cclm) => Branch::Chroma(cclm.split(split)),
        };
        // §7.3.11.4 resets both MTT depth and the boundary offset
        // on a quad split, including a split inferred at the edge.
        let (offset, mtt_depth) = match split {
            Split::Qt => (0, 0),
            Split::Bt(vertical) => {
                let outside = if vertical {
                    cu.x + cu.w > self.splits.pic_w
                } else {
                    cu.y + cu.h > self.splits.pic_h
                };
                (offset + u32::from(outside), cu.mtt_depth + 1)
            }
            Split::Tt(_) => (offset, cu.mtt_depth + 1),
        };
        for (i, &[x, y, w, h]) in split.parts().iter().enumerate() {
            let child = Cu {
                x: cu.x + cu.w * x / 4,
                y: cu.y + cu.h * y / 4,
                w: cu.w * w / 4,
                h: cu.h * h / 4,
                cqt_depth: cu.cqt_depth + u32::from(split == Split::Qt),
                mtt_depth,
            };
            let next = match split {
                Split::Tt(v) if i == 1 => Some(v),
                _ => None,
            };
            self.visit(child, offset, next, child_branch, out)?;
        }
        // §§6.4.1–3, 7.3.11.4. A local intra subtree ends in a
        // single unsplit chroma CU covering its luma children.
        if parent == Branch::Joint(Modes::All) && child_branch == Branch::Joint(Modes::Intra) {
            self.read_leaf(cu, Modes::Intra, TreeType::DualTreeChroma, true, out)?;
        }
        Ok(())
    }

    fn child_modes(&mut self, cu: Cu, split: Split, parent: Modes) -> Result<Modes> {
        // §7.4.12.4. Monochrome and 4:4:4 infer ModeTypeCondition = 0
        // even for the smallest splits. There is no non_inter_flag
        // or deferred chroma subtree.
        let format = self.tools.chroma_format_idc;
        if parent != Modes::All
            || format == VvcChromaFormat::Monochrome as u32
            || format == VvcChromaFormat::Yuv444 as u32
        {
            return Ok(parent);
        }
        // Only 4:2:0 also applies the two area-only tests for condition 2.
        let yuv420 = format == VvcChromaFormat::Yuv420 as u32;
        let area = cu.w * cu.h;
        match split {
            Split::Qt | Split::Tt(_) if area == 64 => return Ok(Modes::Intra),
            Split::Bt(_) if area == 32 => return Ok(Modes::Intra),
            Split::Bt(v) if (yuv420 && area == 64) || (v && cu.w == 8) => (),
            Split::Tt(v) if (yuv420 && area == 128) || (v && cu.w == 16) => (),
            _ => return Ok(Modes::All),
        }
        // For these splits an I slice infers MODE_TYPE_INTRA (condition 1).
        // Only an inter slice signals non_inter_flag (condition 2).
        if !self.tools.slice_is_inter {
            return Ok(Modes::Intra);
        }
        // Equation (1552) is common to non_inter_flag and pred_mode_flag.
        let n = self.neighbours.leaf(cu);
        let index = ctx::ctx_inc_pred_mode_flag(
            n.left_available,
            n.above_available,
            n.left_intra,
            n.above_intra,
        );
        let context = self
            .ctx
            .tree
            .non_inter
            .get_mut(index as usize)
            .ok_or(DecodeError::InconsistentPicture)?;
        let non_inter = self.arith.decode_decision(context).map_err(backend)? == 1;
        Ok(if non_inter {
            Modes::Intra
        } else {
            Modes::Inter
        })
    }

    fn read_leaf(
        &mut self,
        cu: Cu,
        modes: Modes,
        tree: TreeType,
        cclm: bool,
        out: &mut Leaves,
    ) -> Result<()> {
        let mut info = LeafCuInfo {
            x0: cu.x,
            y0: cu.y,
            cb_width: cu.w,
            cb_height: cu.h,
            tree,
            ..LeafCuInfo::default()
        };
        let mut residual = LeafCuResidual::default();
        let mut tools = self.tools;
        if let Some(qp) = &self.qp {
            qp.prepare(&mut tools, &mut info);
        }
        if tree == TreeType::DualTreeChroma {
            self.read_chroma(tools, &mut info, &mut residual, modes, cclm)?;
        } else {
            LeafCuReader::new(&mut self.arith, &mut self.ctx.leaf, tools)
                .with_tree_type(tree)
                .with_mode_type(modes as u8)
                .decode(&mut info, &mut residual, &self.neighbours.leaf(cu))
                .map_err(backend)?;
        }
        // §7.3.11.10. The tiled reader in 0.0.14 omits the luma
        // transform_skip_flag even when MaxTsSize == MaxTbSizeY == 32.
        // The first affected Y CBF precedes that bin. Its TU persists
        // in inter_tus on success, even if later CBFs were misread.
        // On failure propagate the original CABAC error above.
        if tools.transform_skip_enabled
            && tools.max_ts_size >= tools.max_tb_size_y
            && residual.inter_tus.iter().any(|tu| tu.tu_y_coded)
        {
            return Err(DecodeError::Unsupported("tiled luma transform skip syntax"));
        }
        if let Some(qp) = &mut self.qp {
            qp.commit(&mut info)?;
        }
        if tree == TreeType::DualTreeChroma {
            if let Some(chroma) = &mut self.chroma {
                chroma.neighbours.commit(cu, &info);
            }
        } else {
            self.neighbours.commit(cu, &info);
        }
        let size = self.size;
        out.0.push(CtuCu {
            cu,
            ctu_addr_rs: cu.y / size * self.splits.pic_w.div_ceil(size) + cu.x / size,
        });
        out.1.push(info);
        out.2.push(residual);
        Ok(())
    }

    fn split(
        &mut self,
        cu: Cu,
        offset: u32,
        middle_tt: Option<bool>,
        branch: Branch,
    ) -> Result<Option<Split>> {
        let (splits, neighbours) = if matches!(branch, Branch::Chroma(_)) {
            let chroma = self
                .chroma
                .as_ref()
                .ok_or(DecodeError::InconsistentPicture)?;
            (&chroma.splits, &chroma.neighbours)
        } else {
            (&self.splits, &self.neighbours)
        };
        let mut a = splits.allows_off(
            cu.x,
            cu.y,
            cu.w,
            cu.h,
            cu.mtt_depth,
            branch.kind(),
            middle_tt,
            u32::from(middle_tt.is_some()),
            offset,
        );
        // §§6.4.2–3 prohibit 4x4 inter children.
        if branch.modes() == Modes::Inter {
            match cu.w * cu.h {
                32 => {
                    a.bt_ver = false;
                    a.bt_hor = false;
                }
                64 => {
                    a.tt_ver = false;
                    a.tt_hor = false;
                }
                _ => (),
            }
        }
        let pos = neighbours.index(cu.x, cu.y);
        let l = neighbours.cells[pos - 1];
        let u = neighbours.cells[pos - neighbours.stride];
        let left = l.width != 0;
        let above = u.width != 0;
        let mut read = |contexts: &mut [ContextModel], index: u32| -> Result<bool> {
            let ctx = contexts
                .get_mut(index as usize)
                .ok_or(DecodeError::InconsistentPicture)?;
            Ok(self.arith.decode_decision(ctx).map_err(backend)? != 0)
        };
        let inside = cu.x + cu.w <= self.splits.pic_w && cu.y + cu.h <= self.splits.pic_h;
        if !a.any() {
            // §7.4.12.4. An edge node still infers both split_cu_flag
            // and split_qt_flag as one when all five allows are false.
            return Ok((!inside).then_some(Split::Qt));
        }
        let bv = u32::from(a.bt_ver);
        let bh = u32::from(a.bt_hor);
        let tv = u32::from(a.tt_ver);
        let th = u32::from(a.tt_hor);
        if inside
            && !read(
                &mut self.ctx.tree.split_cu,
                ctx::ctx_inc_split_cu_flag(
                    left,
                    above,
                    l.height,
                    u.width,
                    cu.w,
                    cu.h,
                    bv,
                    bh,
                    tv,
                    th,
                    u32::from(a.qt),
                ),
            )?
        {
            return Ok(None);
        }
        if a.qt
            && (!a.any_mtt()
                || read(
                    &mut self.ctx.tree.split_qt,
                    ctx::ctx_inc_split_qt_flag(left, above, l.depth, u.depth, cu.cqt_depth),
                )?)
        {
            return Ok(Some(Split::Qt));
        }
        let vertical = (a.bt_ver || a.tt_ver)
            && (!(a.bt_hor || a.tt_hor)
                || read(
                    &mut self.ctx.tree.mtt_split_vertical,
                    ctx::ctx_inc_mtt_split_cu_vertical_flag(
                        left, above, l.height, u.width, cu.w, cu.h, bv, bh, tv, th,
                    ),
                )?);
        let (bt, tt) = if vertical {
            (a.bt_ver, a.tt_ver)
        } else {
            (a.bt_hor, a.tt_hor)
        };
        let binary = bt
            && (!tt
                || read(
                    &mut self.ctx.tree.mtt_split_binary,
                    ctx::ctx_inc_mtt_split_cu_binary_flag(u32::from(vertical), cu.mtt_depth),
                )?);
        Ok(Some(if binary {
            Split::Bt(vertical)
        } else {
            Split::Tt(vertical)
        }))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Split {
    Qt,
    Bt(bool),
    Tt(bool),
}
impl Split {
    // Child rectangles in quarters of their parent, in decoding order.
    fn parts(self) -> &'static [[u32; 4]] {
        match self {
            Self::Qt => &[[0, 0, 2, 2], [2, 0, 2, 2], [0, 2, 2, 2], [2, 2, 2, 2]],
            Self::Bt(true) => &[[0, 0, 2, 4], [2, 0, 2, 4]],
            Self::Bt(false) => &[[0, 0, 4, 2], [0, 2, 4, 2]],
            Self::Tt(true) => &[[0, 0, 1, 4], [1, 0, 2, 4], [3, 0, 1, 4]],
            Self::Tt(false) => &[[0, 0, 4, 1], [0, 1, 4, 2], [0, 3, 4, 1]],
        }
    }
}

// Numeric selectors of LeafCuReader::with_mode_type.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Modes {
    All = 0,
    Intra = 1,
    Inter = 2,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Branch {
    Joint(Modes),
    Luma,
    Chroma(Cclm),
}

impl Branch {
    fn kind(self) -> TreeType {
        match self {
            Self::Luma | Self::Joint(Modes::Intra) => TreeType::DualTreeLuma,
            Self::Chroma(_) => TreeType::DualTreeChroma,
            Self::Joint(_) => TreeType::SingleTree,
        }
    }

    fn modes(self) -> Modes {
        match self {
            Self::Joint(modes) => modes,
            Self::Luma | Self::Chroma(_) => Modes::All,
        }
    }
}
