//! Project codec-owned VP8 evidence onto the playback region model.
use std::{any::Any, fmt, num::NonZeroU8};

use analyzer_core::{SourceId, SubUnitId, presentation::PictureId};
use analyzer_playback::{
    BlockProbe, CodingRegion,
    dependencies::Point,
    model::{BlockRect, PictureGeometry},
    prediction::{TracePoint, UnitOrigin},
    reconstruction::Component,
    regions::{
        Displacement, EvidenceError, RegionDetails, RegionLayout, RegionProbe, RegionReplay,
        SampleEvidence, Slot,
    },
};
use codec_vp8::{
    decode::{
        Component as Plane, Direction, Inspection, Intra, Luma, Motion, Prediction, References,
    },
    frame::Vp8Version,
};

mod evidence;

pub(super) struct Observation {
    pub source_id: SourceId,
    pub revision: u64,
    pub unit: SubUnitId,
    pub picture: PictureId,
    pub trigger: Option<analyzer_core::presentation::DecodeActionId>,
    pub references: References<PictureId>,
    pub inspection: Inspection,
}

impl fmt::Debug for Observation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VP8")
            .field("picture", &self.picture)
            .field("geometry", &self.picture_geometry())
            .field("macroblocks", &self.inspection.blocks().len())
            .finish_non_exhaustive()
    }
}

impl BlockProbe for Observation {
    fn picture_geometry(&self) -> PictureGeometry {
        let (width, height) = self.inspection.visible_size();
        let (coded_width, coded_height) = self.inspection.coded_size();
        PictureGeometry {
            crop: BlockRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            coded_width,
            coded_height,
        }
    }

    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let (index, _) = self.inspection.block_at(x, y)?;
        Some(CodingRegion {
            label: "Macroblock",
            index: index as u32,
            rect: BlockRect {
                x: x / 16 * 16,
                y: y / 16 * 16,
                width: 16,
                height: 16,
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

impl Observation {
    fn motion(&self, (x, y): Point, plane: Plane) -> Option<Displacement> {
        let vector = self.inspection.motion(x, y, plane)?;
        Some(Displacement {
            delta: [vector.x, vector.y],
            denominator: NonZeroU8::new(if plane == Plane::Y { 4 } else { 8 }).unwrap(),
        })
    }
}

fn intra_name(mode: Intra) -> &'static str {
    match mode {
        Intra::Dc => "DC_PRED",
        Intra::Vertical => "V_PRED",
        Intra::Horizontal => "H_PRED",
        Intra::TrueMotion => "TM_PRED",
    }
}

fn submode(mode: Direction) -> &'static str {
    match mode {
        Direction::Dc => "B_DC",
        Direction::TrueMotion => "B_TM",
        Direction::Vertical => "B_VE",
        Direction::Horizontal => "B_HE",
        Direction::LeftDown => "B_LD",
        Direction::RightDown => "B_RD",
        Direction::VerticalRight => "B_VR",
        Direction::VerticalLeft => "B_VL",
        Direction::HorizontalDown => "B_HD",
        Direction::HorizontalUp => "B_HU",
    }
}

impl RegionProbe for Observation {
    fn dependency_source(&self) -> Option<analyzer_playback::regions::RegionSource> {
        Some(analyzer_playback::regions::RegionSource {
            source_id: self.source_id,
            revision: self.revision,
            picture: self.picture,
            trigger: self.trigger,
            bit_depth: 8,
            replay: super::replay_producer,
        })
    }

    fn origin(&self, point: TracePoint) -> Option<UnitOrigin> {
        let (x, y) = point.visible;
        Some(UnitOrigin {
            source_id: self.source_id,
            revision: self.revision,
            unit: self.unit,
            bits: self.inspection.origin(x, y)?,
        })
    }

    fn sample_replay(&self) -> Option<RegionReplay> {
        Some(super::replay_point)
    }

    fn layout(&self, (x, y): Point) -> Option<RegionLayout> {
        let (_, block) = self.inspection.block_at(x, y)?;
        let (w, h) = block.prediction_dimensions();
        let (width, height) = self.inspection.visible_size();
        let rect = |w: u32, h: u32| {
            let (x, y) = (x / w * w, y / h * h);
            BlockRect {
                x,
                y,
                width: w.min(width - x),
                height: h.min(height - y),
            }
        };
        Some(RegionLayout {
            prediction: rect(w as u32, h as u32),
            transform: rect(4, 4),
        })
    }

    fn visit_motion(&self, point: Point, emit: &mut dyn FnMut(Displacement)) {
        if let Some(motion) = self.motion(point, Plane::Y) {
            emit(motion);
        }
    }

    fn details(&self, (x, y): Point) -> Option<RegionDetails> {
        let (_, block) = self.inspection.block_at(x, y)?;
        let dq = block.quantizer;
        let mut fields = vec![
            (
                "segment_id",
                block.segment.map_or_else(|| "—".into(), |v| v.to_string()),
            ),
            ("Q index", dq.index.to_string()),
            (
                "Y / UV · DC, AC",
                format!(
                    "{}, {}  /  {}, {}",
                    dq.luma[0], dq.luma[1], dq.chroma[0], dq.chroma[1]
                ),
            ),
            (
                "mb_skip_coeff",
                block
                    .skip
                    .map_or_else(|| "—".into(), |v| u8::from(v).to_string()),
            ),
            (
                "filter_type",
                if self.inspection.simple {
                    "simple"
                } else {
                    "normal"
                }
                .into(),
            ),
            (
                "level / sharpness",
                format!("{} / {}", block.level, self.inspection.sharpness),
            ),
        ];
        let mode = match &block.prediction {
            Prediction::Intra { luma, chroma } => {
                fields.push(("UV", intra_name(*chroma).into()));
                match luma {
                    Luma::Whole(mode) => intra_name(*mode),
                    Luma::Subblocks(modes) => {
                        let index = ((y % 16) / 4 * 4 + (x % 16) / 4) as usize;
                        fields.push(("Y · 4×4", format!("#{}  {}", index, submode(modes[index]))));
                        "B_PRED"
                    }
                }
            }
            Prediction::Inter { motion, .. } => {
                fields.push((
                    "interpolation",
                    match self.inspection.version {
                        Vp8Version::BicubicNormalLoop => "6-tap",
                        Vp8Version::NoSubpixelNoLoop => "full-pel",
                        Vp8Version::BilinearSimpleLoop | Vp8Version::BilinearNoLoop => "bilinear",
                    }
                    .into(),
                ));
                match motion {
                    Motion::Zero => "ZEROMV",
                    Motion::Nearest(_) => "NEARESTMV",
                    Motion::Near(_) => "NEARMV",
                    Motion::New(raw) => {
                        if self
                            .inspection
                            .motion(x, y, Plane::Y)
                            .is_some_and(|v| v != *raw)
                        {
                            fields.push((
                                "NEWMV before edge adjustment (¼ Y)",
                                format!("({}, {})", raw.x, raw.y),
                            ));
                        }
                        "NEWMV"
                    }
                    Motion::Split(..) => "SPLITMV",
                }
            }
        };
        let reference = block.reference().map(|r| r as usize);
        let slots = ["LAST", "GOLDEN", "ALTREF"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| Slot {
                name: name.to_owned(),
                before: self.references.prior[i],
                after: Some(self.references.next[i]),
                motion: if reference == Some(i) {
                    self.motion((x, y), Plane::Y)
                } else {
                    None
                },
            })
            .collect();
        Some(RegionDetails {
            picture: self.picture,
            mode,
            fields,
            slots,
        })
    }

    fn sample(&self, point: Point, component: Component) -> Result<SampleEvidence, EvidenceError> {
        self.trace(point, component)
    }
}
