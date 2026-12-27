//! Project the parsed slice index onto native playback coordinates. The
//! map owns no compressed data, decoder state, or coefficient histories.
use std::{any::Any, fmt};

use analyzer_core::{SourceId, SubUnitId, presentation::PictureId};
use analyzer_playback::{
    BlockProbe, CodingRegion, PlaneLayout,
    dependencies::Point,
    model::{BlockRect, PictureGeometry},
    prediction::{TracePoint, UnitOrigin},
    reconstruction::Component,
    regions::{
        AlphaReplay, Displacement, EvidenceError, RegionDetails, RegionLayout, RegionProbe,
        RegionReplay, SampleEvidence, SampleRows,
    },
};
use codec_prores::{Alpha, Field, FieldOrder, ProResFrame, decode::SliceAt};

pub(super) struct Observation {
    pub source_id: SourceId,
    pub revision: u64,
    pub unit: SubUnitId,
    pub picture: PictureId,
    pub frame: ProResFrame,
}

impl fmt::Debug for Observation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProRes")
            .field("picture", &self.picture)
            .field("geometry", &self.picture_geometry())
            .finish_non_exhaustive()
    }
}

pub(super) fn rows(field: Field) -> SampleRows {
    match field {
        Field::Progressive => SampleRows::Frame,
        Field::Top => SampleRows::TopField,
        Field::Bottom => SampleRows::BottomField,
    }
}

impl Observation {
    pub(super) fn slice_origin(&self, at: &SliceAt<'_>) -> UnitOrigin {
        let range = at.slice.range();
        UnitOrigin {
            source_id: self.source_id,
            revision: self.revision,
            unit: self.unit,
            bits: range.start as u64 * 8..range.end as u64 * 8,
        }
    }

    // One contiguous rectangle must never include lines of the other
    // field. The complete extent remains available in picture coordinates.
    fn rect(&self, at: &SliceAt<'_>, y: u32, x: u32, width: u32, side: u32) -> BlockRect {
        let visible = self.picture_geometry().crop;
        let (top, height) = if at.field == Field::Progressive {
            let top = y / side * side;
            (top, side.min(visible.height - top))
        } else {
            (y, 1)
        };
        BlockRect {
            x,
            y: top,
            width: width.min(visible.width - x),
            height,
        }
    }
    fn slice_rect(&self, at: &SliceAt<'_>, y: u32) -> BlockRect {
        self.rect(
            at,
            y,
            u32::from(at.slice.mb_x) * 16,
            u32::from(at.slice.width_in_mb) * 16,
            16,
        )
    }
}

impl BlockProbe for Observation {
    fn picture_geometry(&self) -> PictureGeometry {
        let h = &self.frame.header;
        let width = u32::from(h.horizontal_size);
        let height = u32::from(h.vertical_size);
        let rows = if h.order == FieldOrder::Progressive {
            16
        } else {
            32
        };
        PictureGeometry {
            crop: BlockRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            coded_width: width.next_multiple_of(16),
            coded_height: height.next_multiple_of(rows),
        }
    }

    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let at = self.frame.slice_at(x, y)?;
        Some(CodingRegion {
            label: "Slice",
            index: at.index as u32,
            rect: self.slice_rect(&at, y),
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
        let (x, y) = point.visible;
        Some(self.slice_origin(&self.frame.slice_at(x, y)?))
    }

    fn sample_replay(&self) -> Option<RegionReplay> {
        Some(super::sample::replay)
    }
    fn alpha_replay(&self) -> Option<AlphaReplay> {
        (self.frame.header.alpha != Alpha::None).then_some(super::sample::alpha)
    }
    fn plane_layout(&self) -> PlaneLayout {
        super::plane_layout(self.frame.header.chroma)
    }
    fn coded_luma(&self, (x, y): Point) -> Point {
        if self.frame.header.order == FieldOrder::Progressive {
            (x, y)
        } else {
            (x, y / 2)
        }
    }
    fn interleaved_fields(&self) -> bool {
        self.frame.header.order != FieldOrder::Progressive
    }
    fn layout(&self, (x, y): Point) -> Option<RegionLayout> {
        let at = self.frame.slice_at(x, y)?;
        Some(RegionLayout {
            prediction: self.slice_rect(&at, y),
            transform: self.rect(&at, y, x / 8 * 8, 8, 8),
        })
    }

    fn visit_motion(&self, _point: Point, _emit: &mut dyn FnMut(Displacement)) {}

    fn details(&self, (x, y): Point) -> Option<RegionDetails> {
        let at = self.frame.slice_at(x, y)?;
        let slice = at.slice;
        let mut fields = vec![
            ("picture", format!("{:?}", at.field)),
            ("slice", at.index.to_string()),
            ("mb_x", slice.mb_x.to_string()),
            ("mb_y", slice.mb_y.to_string()),
            ("width_in_mb", slice.width_in_mb.to_string()),
            ("quantization_index", slice.quantization_index.to_string()),
            ("Y bytes", slice.luma.range().len().to_string()),
            ("Cb bytes", slice.cb.range().len().to_string()),
            ("Cr bytes", slice.cr.range().len().to_string()),
        ];
        if let Some(a) = slice.alpha {
            fields.push(("alpha bytes", a.range().len().to_string()));
        }
        Some(RegionDetails {
            picture: self.picture,
            mode: "Intra",
            fields,
            slots: Vec::new(),
        })
    }
    fn sample(
        &self,
        (x, y): Point,
        _component: Component,
    ) -> Result<SampleEvidence, EvidenceError> {
        if self.frame.slice_at(x, y).is_some() {
            Err(EvidenceError::NotCaptured)
        } else {
            Err(EvidenceError::OutsidePicture)
        }
    }
}
