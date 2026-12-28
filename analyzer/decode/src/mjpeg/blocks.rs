//! Native block grid. The record extent locates the independent picture.
//! A progressive block may have bits in several scans, so only a requested
//! replay reports its individual source ranges.
use std::{any::Any, fmt};

use analyzer_core::{SourceId, SubUnitId, presentation::PictureId};
use analyzer_playback::{
    BlockProbe, CodingRegion, PlaneLayout,
    dependencies::Point,
    model::{BlockRect, PictureGeometry},
    prediction::{TracePoint, UnitOrigin},
    reconstruction::Component,
    regions::{
        Displacement, EvidenceError, RegionDetails, RegionLayout, RegionProbe, RegionReplay,
        SampleEvidence,
    },
};
use codec_jpeg::{ColorInterpretation, Marker};

use super::{Components, SIDE};

pub(super) struct Observation {
    pub source_id: SourceId,
    pub revision: u64,
    pub unit: SubUnitId,
    pub length: usize,
    pub picture: PictureId,
    pub size: (u32, u32),
    pub components: Components,
    pub color: ColorInterpretation,
    pub process: Marker,
    pub depth: u8,
}

impl fmt::Debug for Observation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Motion JPEG")
            .field("picture", &self.picture)
            .field("size", &self.size)
            .field("components", &self.components)
            .finish_non_exhaustive()
    }
}

impl BlockProbe for Observation {
    fn picture_geometry(&self) -> PictureGeometry {
        let (width, height) = self.size;
        PictureGeometry {
            crop: BlockRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            coded_width: width.next_multiple_of(SIDE),
            coded_height: height.next_multiple_of(SIDE),
        }
    }

    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let (width, height) = self.size;
        if x >= width || y >= height {
            return None;
        }
        let (bx, by) = (x / SIDE, y / SIDE);
        Some(CodingRegion {
            label: "DCT block",
            index: by * width.div_ceil(SIDE) + bx,
            rect: BlockRect {
                x: bx * SIDE,
                y: by * SIDE,
                width: SIDE.min(width - bx * SIDE),
                height: SIDE.min(height - by * SIDE),
            },
            unit: Some(self.unit),
        })
    }
    fn regions(&self) -> Option<&dyn RegionProbe> {
        Some(self)
    }
    fn same_map(&self, other: &dyn BlockProbe) -> bool {
        (other as &dyn Any)
            .downcast_ref::<Self>()
            .is_some_and(|v| std::ptr::eq(self, v))
    }
}

impl RegionProbe for Observation {
    fn origin(&self, point: TracePoint) -> Option<UnitOrigin> {
        self.region_at(point.visible.0, point.visible.1)?;
        self.components.id(point.component)?;
        Some(UnitOrigin {
            source_id: self.source_id,
            revision: self.revision,
            unit: self.unit,
            bits: 0..u64::try_from(self.length).ok()?.checked_mul(8)?,
        })
    }

    fn sample_replay(&self) -> Option<RegionReplay> {
        Some(super::sample::replay)
    }
    fn plane_layout(&self) -> PlaneLayout {
        self.components.layout()
    }
    fn layout(&self, (x, y): Point) -> Option<RegionLayout> {
        let rect = self.region_at(x, y)?.rect;
        Some(RegionLayout {
            prediction: rect,
            transform: rect,
        })
    }

    fn visit_motion(&self, _point: Point, _emit: &mut dyn FnMut(Displacement)) {}

    fn details(&self, (x, y): Point) -> Option<RegionDetails> {
        let region = self.region_at(x, y)?;
        Some(RegionDetails {
            picture: self.picture,
            mode: "Intra",
            fields: vec![
                ("frame process", format!("{:?}", self.process)),
                ("colour", format!("{:?}", self.color)),
                ("precision", self.depth.to_string()),
                ("block", region.index.to_string()),
            ],
            slots: Vec::new(),
        })
    }
    fn sample(&self, (x, y): Point, component: Component) -> Result<SampleEvidence, EvidenceError> {
        if self.region_at(x, y).is_some() && self.components.id(component).is_some() {
            Err(EvidenceError::NotCaptured)
        } else {
            Err(EvidenceError::OutsidePicture)
        }
    }
}
