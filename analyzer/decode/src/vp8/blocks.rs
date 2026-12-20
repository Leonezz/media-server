//! Snapshot of the selected reconstruction. No macroblock or coefficient
//! history is retained for thumbnails or for pictures decoded just to seek.
use std::{any::Any, fmt};

use analyzer_playback::{
    BlockProbe, CodingRegion,
    model::{BlockRect, PictureGeometry},
};
use analyzer_playback::{
    dependencies::Point,
    reconstruction::Component,
    regions::{
        Displacement, EvidenceError, RegionDetails, RegionLayout, RegionProbe, SampleEvidence, Slot,
    },
};
use codec_vp8::decode::chroma_mvs;
use codec_vp8::decode::{modes::MbInfo, tables::*};
mod evidence;
mod predict;

use super::Origin;
use codec_vp8::decode::{
    Dequant,
    inspect::{Block, Capture, Samples},
};

pub(super) struct Observation {
    native: Capture<Origin>,
    geometry: PictureGeometry,
}

impl Observation {
    pub(super) fn new(native: Capture<Origin>, width: u32, height: u32) -> Self {
        let geometry = PictureGeometry {
            crop: BlockRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            coded_width: native.coded_width,
            coded_height: native.coded_height,
        };
        Self { native, geometry }
    }

    pub(super) fn usage(
        native: &Capture<Origin>,
    ) -> Result<analyzer_playback::regions::PictureUse, &'static str> {
        let mut used = [false; 3];
        for block in &native.blocks {
            if let Some(i) = block.mb.ref_frame.checked_sub(1) {
                used[i as usize] = true;
            }
        }
        let mut references = Vec::new();
        for (slot, used) in native.prior.iter().zip(used) {
            if used {
                let id = slot.ok_or("Missing VP8 prediction reference")?.picture;
                if !references.contains(&id) {
                    references.push(id);
                }
            }
        }
        Ok(analyzer_playback::regions::PictureUse {
            picture: native.origin.picture,
            references,
        })
    }
}

impl fmt::Debug for Observation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VP8")
            .field("origin", &self.native.origin)
            .field("geometry", &self.geometry)
            .field("macroblocks", &self.native.blocks.len())
            .finish_non_exhaustive()
    }
}

impl BlockProbe for Observation {
    fn picture_geometry(&self) -> PictureGeometry {
        self.geometry
    }
    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        if x >= self.geometry.crop.width || y >= self.geometry.crop.height {
            return None;
        }
        let index = (y / 16) * (self.geometry.coded_width / 16) + x / 16;
        self.native.blocks.get(index as usize)?;
        Some(CodingRegion {
            label: "Macroblock",
            index,
            rect: BlockRect {
                x: x / 16 * 16,
                y: y / 16 * 16,
                width: 16,
                height: 16,
            },
            unit: Some(self.native.origin.unit),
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
    fn at(&self, (x, y): Point) -> Option<(&Block, usize)> {
        let region = self.region_at(x, y)?;
        Some((
            self.native.blocks.get(region.index as usize)?,
            region.index as usize,
        ))
    }

    fn quantizer(&self, mb: &MbInfo) -> Dequant {
        self.native.quant[if self.native.segmentation {
            mb.segment as usize
        } else {
            0
        }]
    }

    fn motion(&self, mb: &MbInfo, point: Point, component: Component) -> Displacement {
        let (delta, denominator) = if component == Component::Y {
            let mv = mb.mvs[luma_block(point)];
            ([i32::from(mv.x) / 2, i32::from(mv.y) / 2], 4)
        } else {
            let (x, y) = component.point(point);
            let index = ((y % 8) / 4 * 2 + (x % 8) / 4) as usize;
            let (dx, dy) = chroma_mvs(mb, self.native.version == 3)[index];
            ([dx, dy], 8)
        };
        Displacement {
            delta,
            denominator: std::num::NonZeroU8::new(denominator).unwrap(),
        }
    }
}

fn luma_block((x, y): Point) -> usize {
    ((y % 16) / 4 * 4 + (x % 16) / 4) as usize
}

fn mode_name(mode: u8) -> &'static str {
    match mode {
        DC_PRED => "DC_PRED",
        V_PRED => "V_PRED",
        H_PRED => "H_PRED",
        TM_PRED => "TM_PRED",
        B_PRED => "B_PRED",
        NEARESTMV => "NEARESTMV",
        NEARMV => "NEARMV",
        ZEROMV => "ZEROMV",
        NEWMV => "NEWMV",
        SPLITMV => "SPLITMV",
        _ => "reserved",
    }
}

fn submode(mode: u8) -> &'static str {
    match mode {
        B_DC_PRED => "B_DC",
        B_TM_PRED => "B_TM",
        B_VE_PRED => "B_VE",
        B_HE_PRED => "B_HE",
        B_LD_PRED => "B_LD",
        B_RD_PRED => "B_RD",
        B_VR_PRED => "B_VR",
        B_VL_PRED => "B_VL",
        B_HD_PRED => "B_HD",
        B_HU_PRED => "B_HU",
        _ => "reserved",
    }
}

impl RegionProbe for Observation {
    fn layout(&self, (x, y): Point) -> Option<RegionLayout> {
        let (block, _) = self.at((x, y))?;
        let (w, h) = match block.partition {
            Some(0) => (16, 8),
            Some(1) => (8, 16),
            Some(2) => (8, 8),
            Some(3) => (4, 4),
            _ if block.mb.y_mode == B_PRED => (4, 4),
            _ => (16, 16),
        };
        let rect = |w: u32, h: u32| {
            let (x, y) = (x / w * w, y / h * h);
            BlockRect {
                x,
                y,
                width: w.min(self.geometry.crop.width - x),
                height: h.min(self.geometry.crop.height - y),
            }
        };
        Some(RegionLayout {
            prediction: rect(w, h),
            transform: rect(4, 4),
        })
    }

    fn visit_motion(&self, point: Point, emit: &mut dyn FnMut(Displacement)) {
        if let Some((block, _)) = self.at(point)
            && block.mb.ref_frame != INTRA_FRAME
        {
            emit(self.motion(&block.mb, point, Component::Y));
        }
    }

    fn details(&self, point: Point) -> Option<RegionDetails> {
        let (block, _) = self.at(point)?;
        let mb = &block.mb;
        let dq = self.quantizer(mb);
        let mut fields = vec![
            (
                "segment_id",
                if self.native.segmentation {
                    mb.segment.to_string()
                } else {
                    "—".into()
                },
            ),
            ("Q index", dq.q.to_string()),
            (
                "Y / UV · DC, AC",
                format!("{}, {}  /  {}, {}", dq.y1[0], dq.y1[1], dq.uv[0], dq.uv[1]),
            ),
            (
                "mb_skip_coeff",
                block
                    .skip
                    .map_or_else(|| "—".into(), |v| u8::from(v).to_string()),
            ),
            (
                "filter_type",
                if self.native.simple {
                    "simple"
                } else {
                    "normal"
                }
                .into(),
            ),
            (
                "level / sharpness",
                format!("{} / {}", block.level, self.native.sharpness),
            ),
        ];
        if mb.ref_frame == INTRA_FRAME {
            fields.push(("UV", mode_name(mb.uv_mode).into()));
            if mb.y_mode == B_PRED {
                let index = luma_block(point);
                fields.push((
                    "Y · 4×4",
                    format!("#{}  {}", index, submode(mb.bmodes[index])),
                ));
            }
        } else {
            fields.push((
                "interpolation",
                match self.native.version {
                    0 => "6-tap",
                    3 => "full-pel",
                    _ => "bilinear",
                }
                .into(),
            ));
        }
        let slots = ["LAST", "GOLDEN", "ALTREF"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| Slot {
                name: name.to_owned(),
                before: self.native.prior[i].map(|p| p.picture),
                after: self.native.next[i].map(|p| p.picture),
                motion: (mb.ref_frame as usize == i + 1)
                    .then(|| self.motion(mb, point, Component::Y)),
            })
            .collect();
        Some(RegionDetails {
            picture: self.native.origin.picture,
            mode: mode_name(mb.y_mode),
            fields,
            slots,
        })
    }

    fn sample(&self, point: Point, component: Component) -> Result<SampleEvidence, EvidenceError> {
        self.trace(point, component)
    }
}
