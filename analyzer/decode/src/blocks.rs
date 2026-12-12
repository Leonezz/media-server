//! A common probe over codec-owned maps. Keep the backing arrays in their
//! native layouts and project only the block requested by the viewport.

use codec_h264::reconstruct::AvcBlockMap;
use codec_hevc::reconstruct::HevcBlockMap;

use crate::{BlockRect, MotionVector, Prediction};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoBlockMap {
    Avc(AvcBlockMap),
    Hevc(HevcBlockMap),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockDetails {
    Avc {
        transform_8x8: Option<bool>,
        cbp: Option<u8>,
        cabac: bool,
    },
    Hevc {
        tile_id: u32,
        cell: BlockRect,
        intra_mode: Option<u8>,
        luma_cbf: Option<bool>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoBlock {
    /// Raster grid (MB or CTU) and actual coding unit, clipped to the preview.
    pub grid: BlockRect,
    pub grid_size: u32,
    pub address: u32,
    pub unit: BlockRect,
    pub unit_size: u32,
    pub slice_index: usize,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    pub motion: [Option<MotionVector>; 2],
    pub details: BlockDetails,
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
                    slice_index: 0,
                    qp_y: b.qp_y,
                    slice_qp_y: b.slice_qp_y,
                    mode: b.mode,
                    motion: b.motion,
                    details: BlockDetails::Avc {
                        transform_8x8: b.transform_8x8,
                        cbp: b.cbp,
                        cabac: b.cabac,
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
                    slice_index: b.slice_index,
                    qp_y: b.qp_y,
                    slice_qp_y: b.slice_qp_y,
                    mode: b.mode,
                    motion: b.motion,
                    details: BlockDetails::Hevc {
                        tile_id: b.tile_id,
                        cell: b.cell,
                        intra_mode: b.intra_mode,
                        luma_cbf: b.luma_cbf,
                    },
                }
            }
        })
    }
}
