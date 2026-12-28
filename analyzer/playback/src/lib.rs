//! Backend-independent media values and per-worker playback interfaces.
//! An optional block probe is retained by the picture that was verified.

use std::{any::Any, fmt::Debug, sync::Arc};
mod color;
pub use color::{ColorConversion, DefaultMatrix, DisplayMapping};
pub mod dependencies;
pub mod display;
pub mod model;
pub mod prediction;
pub mod reconstruction;
pub mod regions;
use model::{Av2Block, CodingUnit, PictureGeometry, PredictionCell, VideoBlock};

mod audio;
pub use audio::{
    AudioOrigin, AudioProbe, AudioRegion, AudioSeries, ChannelLayout, Speaker,
    audio_clock_tolerance_us,
};
mod context;
pub use context::{AudioChannelPlot, AudioContext, AudioSpan, SpanLevels};
mod providers;
pub use providers::{
    AudioCursor, AudioProvider, DecodePurpose, DuplicateProvider, MAX_ANALYSIS_RECORDS, Playback,
    UnitInspector, UnitPageError, VideoBackend, VideoCursor, VideoProbes, VideoProvider,
    VideoSelection, read_unit_page,
};

pub mod errors;
pub mod frame;
pub mod spectrum;
pub mod traits;
pub use errors::{BlockError, DecodeError, DecodeResult, FrameError, PredictionError};
pub use frame::{
    AlphaSample, AudioAnalysis, ChannelAnalysis, ChannelView, DecodedAudioChunk, DecodedVideoFrame,
    PictureHashCheck, PictureHashMethod, PixelSample, PlaneError, PlaneLayout, VideoPlanes,
    YuvHistogram, YuvMatrix, yuv_bt709_to_rgb,
};
pub use spectrum::Spectrum;
pub use traits::{AudioDecoder, AudioPurpose, DecodeState, VideoDecoder};

/// A region in visible luma coordinates. Providers can name and locate a
/// coding region without describing a slice, reference list or motion field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodingRegion {
    pub label: &'static str,
    pub index: u32,
    pub rect: model::BlockRect,
    pub unit: Option<analyzer_core::SubUnitId>,
}

/// Display sampling of a decoded motion grid. Unit sizes may vary within
/// one grid cell. A provider supplies the minimum step used for its overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridSampling {
    pub unit_step: std::num::NonZeroU32,
    pub subdivides: bool,
}

/// Optional detailed analysis for decoders that expose the two reference
/// lists and quarter-sample motion cells used by the prediction workspace.
pub trait MotionGrid: Send + Sync {
    fn sampling(&self) -> GridSampling;
    /// The coding grid can include both fields in the same visible bounds.
    fn interleaved_fields(&self) -> bool {
        false
    }
    fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell>;
    fn at(&self, x: u32, y: u32) -> Option<VideoBlock>;
}

/// Retained leaf coding units in visible luma coordinates. A spatial CU
/// vector alone cannot prove final sample dependencies or pixel coverage.
pub trait CodingUnits: Send + Sync {
    fn at(&self, x: u32, y: u32) -> Option<CodingUnit>;
    /// The spatial field at a visible luma point. Only applies to a CU
    /// marked Subblock. Absent evidence cannot establish an unused list.
    fn subblock_at(&self, x: u32, y: u32) -> Option<model::SpatialSubblock>;
    /// Iterate visible leaves in decoding order, including partially cropped units.
    fn visible(&self) -> Box<dyn Iterator<Item = CodingUnit> + '_>;
}

/// AV2 decisions for a single producer, queried in visible luma coordinates.
pub trait Av2Blocks: Send + Sync {
    fn at(&self, x: u32, y: u32) -> Option<Av2Block>;
    /// Visible leaves in decoding order, including partially cropped blocks.
    fn visible(&self) -> Box<dyn Iterator<Item = Av2Block> + '_>;
}

pub trait BlockProbe: Any + Debug + Send + Sync {
    fn picture_geometry(&self) -> PictureGeometry;
    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion>;
    fn coding_units(&self) -> Option<&dyn CodingUnits> {
        None
    }
    fn av2_blocks(&self) -> Option<&dyn Av2Blocks> {
        None
    }
    fn motion_grid(&self) -> Option<&dyn MotionGrid> {
        None
    }
    fn regions(&self) -> Option<&dyn regions::RegionProbe> {
        None
    }
    /// Independent component maps in Y, Cb, Cr order. A joint grid
    /// uses its ordinary motion and region lookups for all components.
    fn independent_planes(&self) -> Option<&[BlockMap; 3]> {
        None
    }
    fn same_map(&self, other: &dyn BlockProbe) -> bool;
}

#[derive(Clone, Debug)]
pub struct BlockMap(Arc<dyn BlockProbe>);

impl BlockMap {
    pub fn new(probe: impl BlockProbe) -> Self {
        Self(Arc::new(probe))
    }
    /// A coding-unit map alone provides no sample reconstruction trace.
    pub fn supports_sample_trace(&self) -> bool {
        self.motion_grid().is_some() || self.regions().is_some()
    }
    pub fn for_component(&self, component: reconstruction::Component) -> &Self {
        self.independent_planes()
            .map_or(self, |maps| &maps[component as usize])
    }
    /// A provider may report an edge unit padded outside the visible picture.
    /// Clip to the visible window and never attribute another unit to the point.
    pub fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let crop = self.picture_geometry().crop;
        if x >= crop.width || y >= crop.height {
            return None;
        }
        let mut region = self.0.region_at(x, y)?;
        let rect = &mut region.rect;
        if x.checked_sub(rect.x)? >= rect.width || y.checked_sub(rect.y)? >= rect.height {
            return None;
        }
        rect.width = rect.width.min(crop.width - rect.x);
        rect.height = rect.height.min(crop.height - rect.y);
        Some(region)
    }
    pub fn at(&self, x: u32, y: u32) -> Option<VideoBlock> {
        self.motion_grid()?.at(x, y)
    }
    pub fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        self.motion_grid()?.prediction_at(x, y)
    }
    /// Only the producing backend may require its native proof for deeper replay.
    pub fn native<T: BlockProbe>(&self) -> Option<&T> {
        (self.0.as_ref() as &dyn Any).downcast_ref()
    }
}
impl std::ops::Deref for BlockMap {
    type Target = dyn BlockProbe;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}
impl PartialEq for BlockMap {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.same_map(other.0.as_ref())
    }
}
impl Eq for BlockMap {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BlockRect;

    #[derive(Debug, PartialEq)]
    struct Regions;

    impl BlockProbe for Regions {
        fn picture_geometry(&self) -> PictureGeometry {
            PictureGeometry {
                crop: BlockRect {
                    x: 2,
                    y: 2,
                    width: 10,
                    height: 9,
                },
                coded_width: 16,
                coded_height: 16,
            }
        }
        fn region_at(&self, _: u32, _: u32) -> Option<CodingRegion> {
            Some(CodingRegion {
                label: "Partition",
                index: 4,
                rect: BlockRect {
                    x: 7,
                    y: 8,
                    width: 8,
                    height: 8,
                },
                unit: Some(analyzer_core::SubUnitId(5)),
            })
        }
        fn same_map(&self, other: &dyn BlockProbe) -> bool {
            (other as &dyn Any).is::<Self>()
        }
    }

    #[test]
    fn a_region_does_not_require_a_motion_grid_or_a_slice() {
        let map = BlockMap::new(Regions);
        let region = map.region_at(9, 8).unwrap();
        assert_eq!(
            region.rect,
            BlockRect {
                x: 7,
                y: 8,
                width: 3,
                height: 1
            }
        );
        assert_eq!(region.unit, Some(analyzer_core::SubUnitId(5)));
        assert!(map.region_at(6, 8).is_none());
        assert!(map.region_at(10, 8).is_none());
        assert!(map.region_at(9, 9).is_none());
        assert!(map.motion_grid().is_none());
        assert!(map.at(9, 8).is_none());
        assert!(map.prediction_at(9, 8).is_none());
    }
}
