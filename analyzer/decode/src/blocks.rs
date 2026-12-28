//! Common probes over backend-specific maps. Reference scans read prediction
//! cells directly and leave coefficient and filter details to the viewport.

use analyzer_core::{AnalysisSession, FrameId, SubUnitId, model::PictureGeometry};
use analyzer_playback::{BlockMap, BlockProbe, CodingRegion, MotionGrid};
use std::fmt::Debug;

use crate::{BlockRect, MotionVector};

/// Map one active reference. Each decoder owns its absent-list encoding.
pub(crate) fn motion_vector(ref_idx: u8, [dx, dy]: [i16; 2]) -> MotionVector {
    MotionVector {
        dx,
        dy,
        ref_idx,
        field: None,
    }
}

/// Preserve rectangular splits, including leaves partially outside a crop.
pub(crate) fn visible_rect(r: BlockRect, crop: BlockRect) -> Option<BlockRect> {
    let left = r.x.max(crop.x);
    let top = r.y.max(crop.y);
    let right =
        r.x.checked_add(r.width)?
            .min(crop.x.checked_add(crop.width)?);
    let bottom =
        r.y.checked_add(r.height)?
            .min(crop.y.checked_add(crop.height)?);
    (left < right && top < bottom).then(|| BlockRect {
        x: left - crop.x,
        y: top - crop.y,
        width: right - left,
        height: bottom - top,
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

/// Bind the native grid to the indexed units of this exact picture. Only
/// identifiers are retained, never a session, sample buffer or decoder state.
#[derive(Debug, PartialEq, Eq)]
struct IndexedGrid<M> {
    map: M,
    geometry: PictureGeometry,
    units: Box<[SubUnitId]>,
}

pub(crate) fn indexed<M: MotionGrid + Debug + Eq + 'static>(
    map: M,
    geometry: PictureGeometry,
    session: &AnalysisSession,
    frame: FrameId,
) -> BlockMap {
    let units = session
        .picture_references(frame)
        .into_iter()
        .flat_map(|picture| picture.slices.iter().map(|s| s.sub_unit_id))
        .collect();
    BlockMap::new(IndexedGrid {
        map,
        geometry,
        units,
    })
}

impl<M: MotionGrid + Debug + Eq + 'static> BlockProbe for IndexedGrid<M> {
    fn picture_geometry(&self) -> PictureGeometry {
        self.geometry
    }

    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let block = self.map.at(x, y)?;
        Some(CodingRegion {
            label: block.evidence.grid_label,
            index: block.address,
            rect: block.grid,
            unit: self.units.get(block.slice_index).copied(),
        })
    }

    fn motion_grid(&self) -> Option<&dyn MotionGrid> {
        Some(&self.map)
    }

    fn same_map(&self, other: &dyn BlockProbe) -> bool {
        (other as &dyn std::any::Any).downcast_ref::<Self>() == Some(self)
    }
}

/// A backend may verify replay against its own compact, typed proof.
pub trait CodecBlocks {
    fn motion_blocks<M: MotionGrid + Debug + Eq + 'static>(&self) -> Option<&M>;
}
impl CodecBlocks for crate::DecodedVideoFrame {
    fn motion_blocks<M: MotionGrid + Debug + Eq + 'static>(&self) -> Option<&M> {
        Some(
            &self
                .blocks
                .as_ref()?
                .for_component(analyzer_playback::reconstruction::Component::Y)
                .native::<IndexedGrid<M>>()?
                .map,
        )
    }
}

#[cfg(test)]
pub(crate) fn assert_prediction_grid(map: &dyn MotionGrid, width: u32, height: u32) {
    use analyzer_core::model::PredictionCell;
    for y in 0..height {
        for x in 0..width {
            let block = map.at(x, y).unwrap();
            assert_eq!(
                map.prediction_at(x, y),
                Some(PredictionCell {
                    rows: block.evidence.rows,
                    cell: block.cell,
                    slice_index: block.slice_index,
                    mode: block.mode,
                    motion: block.motion,
                }),
                "prediction at ({x}, {y})"
            );
        }
    }
    assert_eq!(map.prediction_at(width, 0), None);
    assert_eq!(map.prediction_at(0, height), None);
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
            let map = frame.blocks.as_ref().unwrap();
            assert_eq!((frame.width(), frame.height()), (width, height));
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
            assert_prediction_grid(map.motion_grid().unwrap(), width, height);
            assert_eq!(
                map.region_at(0, 0).unwrap().unit,
                Some(session.picture_references(id).unwrap().slices[0].sub_unit_id)
            );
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
