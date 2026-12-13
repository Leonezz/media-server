//! A common probe over codec-owned maps. Keep the backing arrays in their
//! native layouts and project only the block requested by the viewport.

use codec_h264::reconstruct::AvcBlockMap;
use codec_hevc::reconstruct::HevcBlockMap;

pub use analyzer_core::model::{BlockDetails, VideoBlock};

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
