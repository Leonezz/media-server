//! H.266 V4 §§7.3.11.1–4, 9.3.2.3–4. With one CTU per row, the
//! context bundle at the end of a WPP subset is exactly the bundle
//! needed for the next row. Only the arithmetic engine restarts.
//! Non-WPP SAO keeps the engine and makes the preceding CTU available.
//! Both use the same public leaf reader as ordinary reconstruction.

use oxideav_h266::{
    cabac::{ArithDecoder, ContextModel},
    coding_tree::{Cu, SplitConstraints, TreeCtxs, TreeType},
    ctu::{CtuCu, CtuLayout, CtuPos, CtuWalker},
    ctx,
    leaf_cu::{
        CuNeighbourhood, CuPredMode, CuToolFlags, IntraNeighbour, LeafCuCtxs, LeafCuInfo,
        LeafCuReader, LeafCuResidual,
    },
    sao::SaoPicture,
    sao_syntax::{SaoCtxs, SaoSyntaxConfig, decode_sao_ctb},
};

use super::{DecodeError, Leaves, Result, backend, tiles::Subsets};

// Keep only this CTU and the preceding CTU's bottom edge. The first
// row and column are availability sentinels at a slice or tile edge.
#[derive(Clone, Copy, Default)]
struct Cell {
    width: u32,
    height: u32,
    depth: u32,
    skip: bool,
    mode: IntraNeighbour,
}

struct Neighbours {
    cells: Vec<Cell>,
    stride: usize,
}

impl Neighbours {
    fn new(size: u32) -> Self {
        // At most (128 / 4 + 1)^2 cells regardless of picture height.
        let stride = size as usize / 4 + 1;
        Self {
            cells: vec![Cell::default(); stride * stride],
            stride,
        }
    }

    fn advance(&mut self) {
        let bottom = self.stride * (self.stride - 1);
        self.cells.copy_within(bottom.., 0);
        self.cells[self.stride..].fill(Cell::default());
    }

    fn start(&self, cu: Cu) -> usize {
        let row = (cu.y as usize / 4) % (self.stride - 1);
        (row + 1) * self.stride + cu.x as usize / 4 + 1
    }

    fn commit(&mut self, cu: Cu, info: &LeafCuInfo) {
        let cell = Cell {
            width: cu.w,
            height: cu.h,
            depth: cu.cqt_depth,
            skip: info.inter.cu_skip_flag,
            mode: IntraNeighbour {
                intra_pred_mode_y: info.intra_pred_mode_y,
                mip: info.intra_mip_flag,
                pred_mode: Some(info.pred_mode),
            },
        };
        let base = self.start(cu);
        for i in 0..cu.h as usize / 4 {
            let pos = base + i * self.stride;
            self.cells[pos..pos + cu.w as usize / 4].fill(cell);
        }
    }

    fn leaf(&self, cu: Cu) -> CuNeighbourhood {
        let pos = self.start(cu);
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
            left_cu_skip: self.cells[pos - 1].skip,
            above_cu_skip: self.cells[pos - self.stride].skip,
            left_intra: left.and_then(|r| r.pred_mode) == Some(CuPredMode::Intra),
            above_intra: above.and_then(|r| r.pred_mode) == Some(CuPredMode::Intra),
            ..CuNeighbourhood::default()
        }
    }
}

pub(super) struct Column<'a, 's> {
    data: &'s mut Subsets<'a>,
    arith: ArithDecoder<'a>,
    wpp: bool,
    size: u32,
    row: u32,
    sao: SaoPicture,
    cfg: SaoSyntaxConfig,
    sao_ctx: SaoCtxs,
    splits: SplitConstraints,
    tree: TreeCtxs,
    neighbours: Neighbours,
    leaf: LeafCuCtxs,
    tools: CuToolFlags,
}

impl<'a, 's> Column<'a, 's> {
    pub(super) fn new(
        walker: &CtuWalker<'_, '_>,
        layout: CtuLayout,
        data: &'s mut Subsets<'a>,
    ) -> Result<Self> {
        if layout.pic_width_in_ctbs_y != 1 || !matches!(layout.ctb_size_y, 64 | 128) {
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
        Ok(Self {
            arith: Self::engine(data, 0)?,
            size: layout.ctb_size_y,
            row: 0,
            data,
            wpp: sps.sps_entropy_coding_sync_enabled_flag,
            sao: SaoPicture::empty(1, layout.pic_height_in_ctbs_y),
            cfg,
            sao_ctx: SaoCtxs::init(qp),
            splits: SplitConstraints::inter(sps, layout.pic_width_luma, layout.pic_height_luma),
            tree: TreeCtxs::init_with_init_type(qp, init),
            neighbours: Neighbours::new(layout.ctb_size_y),
            leaf: LeafCuCtxs::init_with_init_type(qp, init),
            tools: walker.cu_tool_flags(),
        })
    }

    fn engine(data: &Subsets<'a>, row: u32) -> Result<ArithDecoder<'a>> {
        data.data()
            .and_then(|bytes| ArithDecoder::new(bytes).map_err(backend))
            .map_err(|error| data.failure(row, error))
    }

    pub(super) fn decode(&mut self, ctu: &CtuPos) -> Result<Leaves> {
        if ctu.y_ctb != 0 {
            self.neighbours.advance();
            if self.wpp {
                let consumed = self.terminate("end_of_subset_one_bit")?;
                self.data
                    .finish(consumed)
                    .map_err(|cause| self.data.failure(self.row, cause))?;
                self.arith = Self::engine(self.data, ctu.y_ctb)?;
            }
        }
        self.row = ctu.y_ctb;
        self.read(ctu)
            .map_err(|cause| self.data.failure(self.row, cause))
    }

    fn read(&mut self, ctu: &CtuPos) -> Result<Leaves> {
        let params = decode_sao_ctb(
            &mut self.arith,
            &mut self.sao_ctx,
            &self.cfg,
            &self.sao,
            0,
            ctu.y_ctb,
            false,
            ctu.y_ctb != 0,
        )
        .map_err(backend)?;
        self.sao.set(0, ctu.y_ctb, params);
        let size = self.size;
        let root = Cu {
            x: 0,
            y: ctu.y0,
            w: size,
            h: size,
            cqt_depth: 0,
            mtt_depth: 0,
        };
        let mut leaves = Leaves::default();
        self.visit(root, 0, None, &mut leaves)?;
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

    pub(super) fn finish(&mut self) -> Result<(u64, &SaoPicture)> {
        let end = if self.data.is_last() {
            "end_of_slice_one_bit"
        } else {
            "end_of_tile_one_bit"
        };
        Ok((self.terminate(end)?, &self.sao))
    }

    // §7.3.11.4. Read a leaf immediately when its split decision is
    // known. The next split shares this arithmetic stream and sees
    // its predecessor's actual decoded dimensions and prediction mode.
    fn visit(
        &mut self,
        cu: Cu,
        offset: u32,
        middle_tt: Option<bool>,
        out: &mut Leaves,
    ) -> Result<()> {
        if cu.x >= self.splits.pic_w || cu.y >= self.splits.pic_h {
            return Ok(());
        }
        if cu.w < 4 || cu.h < 4 {
            return Err(DecodeError::InconsistentPicture);
        }
        // Each branch at least halves one dimension. A 128x128
        // root can descend at most ten levels before the 4x4 floor.
        let split = self.split(cu, offset, middle_tt)?;
        let Some(split) = split else {
            let mut info = LeafCuInfo {
                x0: cu.x,
                y0: cu.y,
                cb_width: cu.w,
                cb_height: cu.h,
                tree: TreeType::SingleTree,
                ..LeafCuInfo::default()
            };
            let mut residual = LeafCuResidual::default();
            LeafCuReader::new(&mut self.arith, &mut self.leaf, self.tools)
                .decode(&mut info, &mut residual, &self.neighbours.leaf(cu))
                .map_err(backend)?;
            self.neighbours.commit(cu, &info);
            let size = self.size;
            out.0.push(CtuCu {
                cu,
                ctu_addr_rs: cu.y / size,
            });
            out.1.push(info);
            out.2.push(residual);
            return Ok(());
        };
        // §7.4.12.4. Stop before a mode-constrained subtree. Its
        // non_inter_flag or separate chroma tree cannot be skipped.
        if split.constrained(cu) {
            return Err(DecodeError::Unsupported("mode-constrained RPR row"));
        }
        let offset = offset
            + u32::from(match split {
                Split::Bt(true) => cu.x + cu.w > self.splits.pic_w,
                Split::Bt(false) => cu.y + cu.h > self.splits.pic_h,
                _ => false,
            });
        for (i, &[x, y, w, h]) in split.parts().iter().enumerate() {
            let child = Cu {
                x: cu.x + cu.w * x / 4,
                y: cu.y + cu.h * y / 4,
                w: cu.w * w / 4,
                h: cu.h * h / 4,
                cqt_depth: cu.cqt_depth + u32::from(split == Split::Qt),
                mtt_depth: cu.mtt_depth + u32::from(split != Split::Qt),
            };
            let next = match split {
                Split::Tt(v) if i == 1 => Some(v),
                _ => None,
            };
            self.visit(child, offset, next, out)?;
        }
        Ok(())
    }

    fn split(&mut self, cu: Cu, offset: u32, middle_tt: Option<bool>) -> Result<Option<Split>> {
        let a = self.splits.allows_off(
            cu.x,
            cu.y,
            cu.w,
            cu.h,
            cu.mtt_depth,
            TreeType::SingleTree,
            middle_tt,
            u32::from(middle_tt.is_some()),
            offset,
        );
        let pos = self.neighbours.start(cu);
        let l = self.neighbours.cells[pos - 1];
        let u = self.neighbours.cells[pos - self.neighbours.stride];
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
            return if inside {
                Ok(None)
            } else {
                Err(DecodeError::InconsistentPicture)
            };
        }
        let bv = u32::from(a.bt_ver);
        let bh = u32::from(a.bt_hor);
        let tv = u32::from(a.tt_ver);
        let th = u32::from(a.tt_hor);
        if inside
            && !read(
                &mut self.tree.split_cu,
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
                    &mut self.tree.split_qt,
                    ctx::ctx_inc_split_qt_flag(left, above, l.depth, u.depth, cu.cqt_depth),
                )?)
        {
            return Ok(Some(Split::Qt));
        }
        let vertical = (a.bt_ver || a.tt_ver)
            && (!(a.bt_hor || a.tt_hor)
                || read(
                    &mut self.tree.mtt_split_vertical,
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
                    &mut self.tree.mtt_split_binary,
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
    fn constrained(self, cu: Cu) -> bool {
        let area = cu.w * cu.h;
        match self {
            Self::Qt => area == 64,
            Self::Bt(v) => matches!(area, 32 | 64) || (v && cu.w == 8),
            Self::Tt(v) => matches!(area, 64 | 128) || (v && cu.w == 16),
        }
    }
}
