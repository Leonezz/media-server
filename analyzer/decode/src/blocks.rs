//! A common probe over backend-specific maps. Keep the backing arrays in their
//! native layouts and project only the block requested by the viewport.

use crate::{AvcBlockMap, BlockRect, HevcBlockMap};

pub use analyzer_core::model::{BlockDetails, VideoBlock};

/// Clip the square containing a coded pixel to the displayed viewport. The
/// sample grid stays aligned to the coded origin even with a left/top crop.
pub(crate) fn visible_square(crop: BlockRect, x: u32, y: u32, size: u32) -> BlockRect {
    let left = x / size * size;
    let top = y / size * size;
    let x = left.saturating_sub(crop.x);
    let y = top.saturating_sub(crop.y);
    BlockRect {
        x,
        y,
        width: (left + size - crop.x).min(crop.width) - x,
        height: (top + size - crop.y).min(crop.height) - y,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoBlockMap {
    Avc(AvcBlockMap),
    Hevc(HevcBlockMap),
}

impl VideoBlockMap {
    pub fn at(&self, x: u32, y: u32) -> Option<VideoBlock> {
        Some(match self {
            Self::Avc(map) => {
                let b = map.at(x, y)?;
                VideoBlock {
                    grid: b.rect,
                    grid_size: 16,
                    address: b.address,
                    unit: b.rect,
                    unit_size: 16,
                    cell: b.cell,
                    slice_index: 0,
                    qp_y: b.qp_y,
                    slice_qp_y: b.slice_qp_y,
                    mode: b.mode,
                    motion: b.motion,
                    details: BlockDetails::Avc {
                        transform_8x8: b.transform_8x8,
                        cbp: b.cbp,
                        cabac: b.cabac,
                        sample: b.sample,
                    },
                }
            }
            Self::Hevc(map) => {
                let b = map.at(x, y)?;
                VideoBlock {
                    grid: b.ctu,
                    grid_size: b.ctu_size,
                    address: b.ctu_address,
                    unit: b.cu,
                    unit_size: b.cu_size,
                    cell: b.cell,
                    slice_index: b.slice_index,
                    qp_y: b.qp_y,
                    slice_qp_y: b.slice_qp_y,
                    mode: b.mode,
                    motion: b.motion,
                    details: BlockDetails::Hevc {
                        tile_id: b.tile_id,
                        intra_mode: b.intra_mode,
                        luma_cbf: b.luma_cbf,
                        filters: b.filters,
                    },
                }
            }
        })
    }
}
