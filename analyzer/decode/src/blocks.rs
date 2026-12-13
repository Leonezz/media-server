//! Common probes over backend-specific maps. Reference scans read prediction
//! cells directly and leave coefficient and filter details to the viewport.

use analyzer_core::model::PredictionCell;

use crate::{AvcBlockMap, BlockRect, HevcBlockMap, MotionVector};

pub use analyzer_core::model::{BlockDetails, VideoBlock};

/// Both backends keep signed list indices with -1 denoting an unused list.
pub(crate) fn motion_vectors(
    indices: [i8; 2],
    vectors: [[i16; 2]; 2],
) -> [Option<MotionVector>; 2] {
    std::array::from_fn(|i| {
        let ref_idx = u8::try_from(indices[i]).ok()?;
        let [dx, dy] = vectors[i];
        Some(MotionVector { dx, dy, ref_idx })
    })
}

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
    /// Lightweight lookup in visible luma coordinates, on the same grid as `at`.
    pub fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        match self {
            Self::Avc(map) => map.prediction_at(x, y),
            Self::Hevc(map) => map.prediction_at(x, y),
        }
    }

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

    #[cfg(test)]
    pub(crate) fn assert_prediction_grid(&self, width: u32, height: u32) {
        for y in 0..height {
            for x in 0..width {
                let block = self.at(x, y).unwrap();
                assert_eq!(
                    self.prediction_at(x, y),
                    Some(PredictionCell {
                        cell: block.cell,
                        slice_index: block.slice_index,
                        mode: block.mode,
                        motion: block.motion,
                    }),
                    "prediction at ({x}, {y})"
                );
            }
        }
        assert_eq!(self.prediction_at(width, 0), None);
        assert_eq!(self.prediction_at(0, height), None);
    }
}
