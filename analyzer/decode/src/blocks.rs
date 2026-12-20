//! Common probes over backend-specific maps. Reference scans read prediction
//! cells directly and leave coefficient and filter details to the viewport.

use analyzer_core::model::{PictureGeometry, PredictionCell};

use crate::{AvcBlockMap, BlockRect, HevcBlockMap, MotionVector};

pub use analyzer_playback::model::{BlockDetails, VideoBlock};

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

impl analyzer_playback::BlockProbe for VideoBlockMap {
    fn picture_geometry(&self) -> PictureGeometry {
        self.picture_geometry()
    }
    fn region_at(&self, x: u32, y: u32) -> Option<analyzer_playback::CodingRegion> {
        let block = self.at(x, y)?;
        Some(analyzer_playback::CodingRegion {
            label: match self {
                Self::Avc(_) => "MB",
                Self::Hevc(_) => "CTU",
            },
            index: block.address,
            rect: block.grid,
            unit: None,
        })
    }
    fn motion_grid(&self) -> Option<&dyn analyzer_playback::MotionGrid> {
        Some(self)
    }
    fn same_map(&self, other: &dyn analyzer_playback::BlockProbe) -> bool {
        (other as &dyn std::any::Any).downcast_ref::<Self>() == Some(self)
    }
}

impl analyzer_playback::MotionGrid for VideoBlockMap {
    fn sampling(&self) -> analyzer_playback::GridSampling {
        use std::num::NonZeroU32;
        match self {
            Self::Avc(_) => analyzer_playback::GridSampling {
                unit_step: const { NonZeroU32::new(16).unwrap() },
                subdivides: false,
            },
            Self::Hevc(_) => analyzer_playback::GridSampling {
                unit_step: const { NonZeroU32::new(8).unwrap() },
                subdivides: true,
            },
        }
    }
    fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        self.prediction_at(x, y)
    }
    fn at(&self, x: u32, y: u32) -> Option<VideoBlock> {
        self.at(x, y)
    }
}
impl From<VideoBlockMap> for analyzer_playback::BlockMap {
    fn from(probe: VideoBlockMap) -> Self {
        Self::new(probe)
    }
}

/// Access to backend-specific proof data is confined to the producing crate.
pub trait CodecBlocks {
    fn avc_blocks(&self) -> Option<&crate::AvcBlockMap>;
    fn hevc_blocks(&self) -> Option<&crate::HevcBlockMap>;
}
impl CodecBlocks for crate::DecodedVideoFrame {
    fn avc_blocks(&self) -> Option<&crate::AvcBlockMap> {
        match self.blocks.as_ref()?.native()? {
            crate::VideoBlockMap::Avc(map) => Some(map),
            crate::VideoBlockMap::Hevc(_) => None,
        }
    }

    fn hevc_blocks(&self) -> Option<&crate::HevcBlockMap> {
        match self.blocks.as_ref()?.native()? {
            crate::VideoBlockMap::Hevc(map) => Some(map),
            crate::VideoBlockMap::Avc(_) => None,
        }
    }
}

impl VideoBlockMap {
    /// Coded bounds and visible origin from the same reconstruction as the probes.
    pub fn picture_geometry(&self) -> PictureGeometry {
        match self {
            Self::Avc(map) => map.picture_geometry(),
            Self::Hevc(map) => map.picture_geometry(),
        }
    }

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

#[cfg(test)]
mod tests {
    use analyzer_core::{ByteSource, FrameKind};
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::VideoDecoder;

    #[test]
    fn geometry_tracks_coded_edges_and_conformance_window_on_decoded_pictures() {
        // Black 38×46 libx265 IDR, ctu=32:info=0:qp=24, hevc_metadata moves
        // the crop to the left and top. The last CTU ends outside the 40×48 SPS.
        const HEVC: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00,
            0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x98, 0x09,
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x52, 0x0c, 0x6a, 0xb9, 0x65,
            0x66, 0xb9, 0x32, 0xbc, 0x05, 0xa0, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00,
            0x03, 0x03, 0x21, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc1, 0x71, 0xa1, 0x12, 0x00,
            0x00, 0x01, 0x28, 0x01, 0xaf, 0x17, 0x80, 0xf9, 0xfd, 0xff, 0xfd, 0xe5, 0xe3, 0xe7,
            0xd5, 0x6e, 0x7c, 0xc8, 0xa3, 0x59, 0x60,
        ];
        for (format, stream, (x, y, width, height), (coded_width, coded_height)) in [
            (
                analyzer_inputs::formats::HEVC_ANNEX_B,
                HEVC,
                (2, 2, 38, 46),
                (40, 48),
            ),
            (
                analyzer_inputs::formats::AVC_ANNEX_B,
                include_bytes!("../tests/avc_cabac.h264"),
                (0, 0, 62, 46),
                (64, 48),
            ),
            (
                analyzer_inputs::formats::HEVC_ANNEX_B,
                include_bytes!("../tests/translation.h265"),
                (0, 0, 64, 64),
                (64, 64),
            ),
        ] {
            let source = ByteSource::from_bytes("sample", Bytes::from_static(stream));
            let session = analyzer_inputs::Inputs::from_source(source, format).unwrap();
            let id = session
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::VideoKey)
                .unwrap()
                .id;
            let state = crate::playback().video().decode_frame(&session, id);
            let frame = state.frame().unwrap();
            let map = frame
                .blocks
                .as_ref()
                .unwrap()
                .native::<crate::VideoBlockMap>()
                .unwrap();
            assert_eq!((frame.width, frame.height), (width, height));
            assert_eq!(
                map.picture_geometry(),
                PictureGeometry {
                    crop: BlockRect {
                        x,
                        y,
                        width,
                        height
                    },
                    coded_width,
                    coded_height,
                }
            );
            map.assert_prediction_grid(width, height);
            // A trace takes visible coordinates, but the coding decisions
            // and the prediction partition are in the uncropped picture.
            for (u, v) in [(0, 0), (width - 1, height - 1)] {
                let trace = crate::playback()
                    .video()
                    .trace_prediction(&session, id, frame, (u, v), || false)
                    .unwrap();
                assert_eq!(trace.coded, (x + u, y + v));
                let filters = trace.filters.as_ref().unwrap();
                for (c, plane) in trace.reconstruction.planes.iter().enumerate() {
                    let block = plane.as_ref().unwrap();
                    let shift = usize::from(c != 0);
                    let (px, py) = ((x + u) >> shift, (y + v) >> shift);
                    let window = &filters.planes[c];
                    let area = window.rect;
                    assert!(area.x >= x >> shift && area.y >= y >> shift);
                    assert!(area.x + area.width <= (x + width) >> shift);
                    assert!(area.y + area.height <= (y + height) >> shift);
                    let i = window.index_at((px, py)).unwrap();
                    assert_eq!(i, if u == 0 { 0 } else { 63 });
                    assert!(px.wrapping_sub(block.rect.x) < block.rect.width);
                    assert!(py.wrapping_sub(block.rect.y) < block.rect.height);
                }
                let part = trace.visible_partition();
                assert!((part.x..part.x + part.width).contains(&u));
                assert!((part.y..part.y + part.height).contains(&v));
                assert!(part.x + part.width <= width && part.y + part.height <= height);
            }
        }
    }
}
