//! Optional observations for one reconstruction. The decoder never retains a
//! callback or an inspection after the last tile. Only reference pixels are
//! shared with the slot store, through an immutable buffer.
use std::sync::Arc;

pub use crate::decode::frame::FrameBuf;
pub use crate::decode::frame_header::FrameHeader;
pub use crate::decode::superres::Upscale;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    Off,
    Map,
    Samples,
}

pub struct Unit {
    pub header: FrameHeader,
    /// Deblocked, enhanced, upscaled and restored. Never contains film grain.
    pub reference: Arc<FrameBuf>,
    /// Only generated on request, including when showing a saved frame.
    pub display: Option<crate::decode::Picture>,
    pub used_slots: u8,
    pub inspection: Option<Inspection>,
}

pub use crate::decode::consts::*;
pub use crate::decode::frame::{LrUnit, Mv};
pub use crate::decode::intra::{Direction, edge_filter_strength, sm_weights, use_upsample};
use crate::decode::refs::RefSlot;
pub use crate::decode::residual::{scan, tx_class};
pub use crate::decode::tables::{INTRA_EDGE_KERNEL, INTRA_FILTER_TAPS, MODE_TO_ANGLE};
use crate::decode::tile::Block;

/// One address per component 4×4 cell. For subsampled blocks the UV owner
/// can be a different leaf from the one that owns the selected luma point.
#[derive(Clone, Copy, Debug, Default)]
pub struct Transform {
    owner: u32,
    pub x: u16,
    pub y: u16,
    pub size: u8,
    pub kind: Option<u8>,
    pub eob: u16,
    pub edges: Edges,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Edges {
    pub left: bool,
    pub above: bool,
    pub above_right: bool,
    pub below_left: bool,
    pub filter_type: bool,
    pub enabled: bool,
    pub max_luma: [u16; 2],
}

struct PlaneMap {
    cols: usize,
    cells: Vec<Transform>,
}

pub struct Leaf {
    pub x: u16,
    pub y: u16,
    pub width: u8,
    pub height: u8,
    pub tile: u16,
    pub group: u16,
    pub path: [u8; 6],
    pub segment: u8,
    pub qindex: u8,
    pub skip: bool,
    pub skip_mode: bool,
    pub lossless: bool,
    pub inter: bool,
    pub intrabc: bool,
    pub available: [[bool; 2]; 2],
    pub modes: [u8; 2],
    pub angles: [i8; 2],
    pub filter_intra: Option<u8>,
    pub cfl: [i32; 2],
    pub palette: [u8; 2],
    pub ref_frame: [i8; 2],
    pub mv: [Mv; 2],
    pub interp_filter: [u8; 2],
    pub motion_mode: u8,
    pub compound: Option<u8>,
    pub interintra: Option<u8>,
    pub predictions: std::ops::Range<usize>,
}

#[derive(Clone, Copy, Default)]
pub struct Cell {
    /// Unrounded filter results before compound masks, distance weights or OBMC.
    pub inter: [i32; 2],
    pub weight: u8,
    pub palette_index: u8,
    pub palette_value: u16,
    pub prediction: u16,
    pub level: i32,
    pub dequantized: i32,
    pub residual: i32,
}

pub struct Samples {
    pub predictions: Vec<Prediction>,
    limit: usize,
    pub cells: Vec<Vec<Cell>>,
    pub references: [Option<Arc<FrameBuf>>; 8],
    pub before: FrameBuf,
    pub deblocked: Option<FrameBuf>,
    pub enhanced: Option<FrameBuf>,
    pub upscaled: Option<FrameBuf>,
}

pub struct Inspection {
    pub superblock: usize,
    pub leaves: Vec<Leaf>,
    address: Vec<PlaneMap>,
    pub samples: Option<Samples>,
    pub cdef_idx: Vec<i8>,
    pub cdef_stride: usize,
    pub restoration: [Vec<LrUnit>; 3],
    pub lr_cols: [usize; 3],
    pub lr_rows: [usize; 3],
    pub(crate) tile: u16,
    pub(crate) group: u16,
    path: [u8; 6],
}

const BUDGET: usize = 192 * 1024 * 1024;

impl Inspection {
    pub(crate) fn begin(
        capture: Capture,
        superblock: usize,
        f: &FrameBuf,
        h: &FrameHeader,
        refs: &[RefSlot; 8],
    ) -> Self {
        let address = f
            .planes
            .iter()
            .map(|p| PlaneMap {
                cols: p.width / 4,
                cells: vec![Transform::default(); p.width * p.height / 16],
            })
            .collect();
        let samples = if capture == Capture::Samples {
            Samples::begin(f, h, superblock, refs, BUDGET)
        } else {
            None
        };
        Self {
            superblock,
            address,
            samples,
            leaves: Vec::new(),
            tile: 0,
            group: 0,
            cdef_idx: Vec::new(),
            cdef_stride: 0,
            restoration: Default::default(),
            lr_cols: [0; 3],
            lr_rows: [0; 3],
            path: [u8::MAX; 6],
        }
    }

    pub(crate) fn partition(&mut self, width: usize, partition: u8) {
        let depth = (self.superblock.ilog2() - width.ilog2()) as usize;
        self.path[depth] = partition;
        self.path[depth + 1..].fill(u8::MAX);
    }

    pub(crate) fn block(&mut self, b: &Block, qindex: i32) {
        let compound = b.is_inter && b.ref_frame[1] > INTRA_FRAME;
        self.leaves.push(Leaf {
            x: (b.mi_col * 4) as u16,
            y: (b.mi_row * 4) as u16,
            width: (b.bw4 * 4) as u8,
            height: (b.bh4 * 4) as u8,
            tile: self.tile,
            group: self.group,
            path: self.path,
            segment: b.segment_id as u8,
            qindex: qindex as u8,
            skip: b.skip,
            skip_mode: b.skip_mode,
            lossless: b.lossless,
            inter: b.is_inter,
            intrabc: b.use_intrabc,
            available: [[b.avail_l, b.avail_u], [b.avail_l_chroma, b.avail_u_chroma]],
            modes: [b.y_mode, b.uv_mode],
            angles: [b.angle_delta_y as i8, b.angle_delta_uv as i8],
            filter_intra: (!b.is_inter && b.use_filter_intra).then_some(b.filter_intra_mode),
            cfl: [b.cfl_alpha_u, b.cfl_alpha_v],
            palette: [b.palette_size_y as u8, b.palette_size_uv as u8],
            ref_frame: b.ref_frame,
            mv: b.mv,
            interp_filter: b.interp_filter,
            motion_mode: b.motion_mode,
            compound: compound.then_some(b.compound_type),
            interintra: (b.is_inter && b.interintra).then_some(b.interintra_mode),
            predictions: 0..0,
        });
    }

    pub(crate) fn transform(
        &mut self,
        plane: usize,
        xy: (usize, usize),
        size: u8,
        kind: Option<u8>,
        eob: usize,
        edges: Edges,
    ) {
        let (x, y) = xy;
        let map = &mut self.address[plane];
        let tx = Transform {
            owner: self.leaves.len() as u32,
            x: x as u16,
            y: y as u16,
            size,
            kind,
            eob: eob as u16,
            edges,
        };
        for row in y / 4..(y + tx_height(size)) / 4 {
            let start = row * map.cols + x / 4;
            if let Some(cells) = map.cells.get_mut(start..start + tx_width(size) / 4) {
                cells.fill(tx);
            }
        }
    }

    pub fn at(&self, plane: usize, x: usize, y: usize) -> Option<(usize, &Leaf, &Transform)> {
        let map = self.address.get(plane)?;
        if x / 4 >= map.cols {
            return None;
        }
        let tx = map.cells.get((y / 4).checked_mul(map.cols)? + x / 4)?;
        let i = tx.owner.checked_sub(1)? as usize;
        Some((i, self.leaves.get(i)?, tx))
    }
}

impl Samples {
    fn begin(
        f: &FrameBuf,
        h: &FrameHeader,
        sb: usize,
        slots: &[RefSlot; 8],
        budget: usize,
    ) -> Option<Self> {
        let count = |f: &FrameBuf| f.planes.iter().map(|p| p.data.len()).sum::<usize>();
        let coded = count(f);
        let output = (h.upscaled_width as usize).next_multiple_of(sb)
            * (h.frame_height as usize).next_multiple_of(sb)
            * 3
            / 2;
        let mut references: [Option<Arc<FrameBuf>>; 8] = Default::default();
        let mut bytes =
            coded * (size_of::<Cell>() + 3 * size_of::<u16>()) + output * 3 * size_of::<u16>();
        // Count even aliased slots separately. Retain no other decoder state.
        for (i, slot) in slots.iter().enumerate() {
            if h.valid_slots[i]
                && let Some(src) = &slot.frame
            {
                bytes += count(&src.buf) * size_of::<u16>();
                references[i] = Some(src.buf.clone());
            }
        }
        if bytes > budget {
            return None;
        }
        Some(Self {
            predictions: Vec::new(),
            limit: (budget - bytes) / size_of::<Prediction>(),
            cells: f
                .planes
                .iter()
                .map(|p| vec![Cell::default(); p.data.len()])
                .collect(),
            references,
            before: FrameBuf::default(),
            deblocked: None,
            enhanced: None,
            upscaled: None,
        })
    }

    pub(crate) fn predictor(&mut self, f: &FrameBuf, plane: usize, x: usize, y: usize, size: u8) {
        let p = &f.planes[plane];
        for row in y..(y + tx_height(size)).min(p.height) {
            let indices = row * p.stride + x..row * p.stride + (x + tx_width(size)).min(p.width);
            for (c, &v) in self.cells[plane][indices.clone()]
                .iter_mut()
                .zip(&p.data[indices])
            {
                c.prediction = v;
            }
        }
    }
}

pub(crate) struct Request<'a> {
    pub capture: Capture,
    pub render: bool,
    pub cancelled: &'a mut dyn FnMut() -> bool,
    pub unit: Option<Unit>,
}

pub(crate) fn check(cancelled: &mut dyn FnMut() -> bool) -> Result<(), crate::decode::Av1Error> {
    if cancelled() {
        Err(crate::decode::Av1Error::Cancelled)
    } else {
        Ok(())
    }
}

/// One invocation of inter prediction, before blending. Chroma may use
/// several smaller, co-located luma predictors in a single UV transform.
pub struct Prediction {
    pub plane: u8,
    pub slot: Option<u8>,
    pub mv: Mv,
    pub origin: [usize; 2],
    pub extent: [usize; 2],
    pub start: [i64; 2],
    pub step: [i64; 2],
    pub last: [i64; 2],
    pub filters: [u8; 2],
    pub warp: Option<[i32; 6]>,
    pub shifts: [u32; 3],
    pub overlap: Option<u8>,
}

pub struct Kernel {
    pub center: [i64; 2],
    pub vertical: &'static [i32; 8],
    pub horizontal: [&'static [i32; 8]; 8],
}

impl Prediction {
    pub fn contains(&self, plane: usize, x: usize, y: usize) -> bool {
        usize::from(self.plane) == plane
            && (self.origin[0]..self.origin[0] + self.extent[0]).contains(&x)
            && (self.origin[1]..self.origin[1] + self.extent[1]).contains(&y)
    }

    pub fn overlap_weight(&self, x: usize, y: usize) -> Option<i32> {
        let axis = usize::from(self.overlap? == 0);
        let mask = crate::decode::inter::overlap_mask(self.extent[axis]);
        let at = [x, y][axis].checked_sub(self.origin[axis])?;
        Some(mask[at.min(mask.len() - 1)])
    }

    /// Center before edge extension, in source plane coordinates.
    pub fn center(&self, x: usize, y: usize) -> [i64; 2] {
        if let Some(wp) = self.warp {
            let (w, dx, dy) = self.warp_at(&wp, x, y);
            [w.ix + i64::from(dx), w.iy + i64::from(dy)]
        } else {
            self.position(x, y).map(|v| v >> 10)
        }
    }

    fn position(&self, x: usize, y: usize) -> [i64; 2] {
        std::array::from_fn(|axis| {
            self.start[axis] + ([x, y][axis] as i64 - self.origin[axis] as i64) * self.step[axis]
        })
    }

    fn warp_at(&self, wp: &[i32; 6], x: usize, y: usize) -> (crate::decode::inter::Warp, i32, i32) {
        let col = x.saturating_sub(self.origin[0]);
        let row = y.saturating_sub(self.origin[1]);
        let sub = u32::from(self.plane > 0);
        let w = crate::decode::inter::Warp::new(
            wp,
            self.origin[0] + col / 8 * 8,
            self.origin[1] + row / 8 * 8,
            sub,
            sub,
        );
        (w, (col % 8) as i32 - 4, (row % 8) as i32 - 4)
    }

    /// Same phases and filter selection as the two production paths.
    pub fn kernel(&self, x: usize, y: usize) -> Kernel {
        if let Some(wp) = self.warp {
            let (w, dx, dy) = self.warp_at(&wp, x, y);
            Kernel {
                center: [w.ix + i64::from(dx), w.iy + i64::from(dy)],
                vertical: w.vertical(dx, dy),
                horizontal: std::array::from_fn(|k| w.horizontal(dx, dy + k as i32 - 3)),
            }
        } else {
            let [px, py] = self.position(x, y);
            let [fx, fy] = crate::decode::inter::effective_filters(
                self.extent[0],
                self.extent[1],
                self.filters,
            );
            let filters = &crate::decode::tables::SUBPEL_FILTERS;
            Kernel {
                center: [px >> 10, py >> 10],
                vertical: &filters[fy][((py >> 6) & 15) as usize],
                horizontal: [&filters[fx][((px >> 6) & 15) as usize]; 8],
            }
        }
    }
}

impl Inspection {
    pub(crate) fn prediction(&mut self, p: Prediction) {
        let Some(s) = self.samples.as_mut() else {
            return;
        };
        // A pathological set of partitions or OBMC contributors must
        // never expand sample capture past the per-picture limit.
        if s.predictions.len() == s.predictions.capacity() {
            let next = (2 * s.predictions.len()).max(64).min(s.limit);
            if s.predictions.len() >= next
                || s.predictions
                    .try_reserve_exact(next - s.predictions.len())
                    .is_err()
            {
                self.samples = None;
                return;
            }
        }
        let Some(leaf) = self.leaves.last_mut() else {
            return;
        };
        if leaf.predictions.is_empty() {
            leaf.predictions.start = s.predictions.len();
        }
        s.predictions.push(p);
        leaf.predictions.end = s.predictions.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconstruction_and_predictor_buffers_share_one_limit() {
        let f = FrameBuf::new(64, 64, 64, 3, 1, 1, 10);
        let h = FrameHeader {
            upscaled_width: 64,
            frame_height: 64,
            ..Default::default()
        };
        let refs = Default::default();
        let base = 64 * 64 * 3 / 2 * (size_of::<Cell>() + 6 * size_of::<u16>());
        assert!(Samples::begin(&f, &h, 64, &refs, base - 1).is_none());
        let mut inspection = Inspection::begin(Capture::Map, 64, &f, &h, &refs);
        assert!(inspection.samples.is_none());
        inspection.samples = Samples::begin(&f, &h, 64, &refs, base);
        assert!(inspection.samples.is_some());
        inspection.prediction(Prediction {
            plane: 0,
            slot: Some(0),
            mv: [0, 0],
            origin: [0, 0],
            extent: [8, 8],
            start: [0, 0],
            step: [1024, 1024],
            last: [63, 63],
            filters: [0, 0],
            warp: None,
            shifts: [3, 11, 0],
            overlap: None,
        });
        assert!(inspection.samples.is_none());
        assert_eq!(inspection.address[0].cells.len(), 16 * 16);
    }
}
