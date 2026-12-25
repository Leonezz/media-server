use std::{any::Any, fmt, num::NonZeroU8};

use analyzer_playback::{
    BlockProbe, CodingRegion, PlaneLayout,
    dependencies::Point,
    model::{BlockRect, PictureGeometry},
    prediction::{TracePoint, UnitOrigin},
    reconstruction::Component,
    regions::{
        Displacement, EvidenceError, RegionDetails, RegionLayout, RegionProbe, SampleEvidence, Slot,
    },
};
use codec_vp9::decode::{BLOCK_8X8, Block, Mv};

use super::Map;
mod evidence;
mod predict;

impl fmt::Debug for Map {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VP9")
            .field("picture", &self.source.selected.picture)
            .field("blocks", &self.inspection.blocks.len())
            .finish_non_exhaustive()
    }
}

fn bounds(leaf: &Block, x: u32, y: u32) -> BlockRect {
    let (w, h) = leaf.size();
    let (width, height) = (w as u32, h as u32);
    let (left, top) = if leaf.mode.size < BLOCK_8X8 {
        (x / width * width, y / height * height)
    } else {
        (leaf.x as u32, leaf.y as u32)
    };
    BlockRect {
        x: left,
        y: top,
        width,
        height,
    }
}

impl BlockProbe for Map {
    fn picture_geometry(&self) -> PictureGeometry {
        let (width, height) = (self.frame.width as u32, self.frame.height as u32);
        PictureGeometry {
            crop: BlockRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            coded_width: width.next_multiple_of(8),
            coded_height: height.next_multiple_of(8),
        }
    }
    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        if x as usize >= self.frame.width || y as usize >= self.frame.height {
            return None;
        }
        let (idx, leaf) = self.inspection.block(x as usize, y as usize)?;
        Some(CodingRegion {
            label: "VP9 · Block",
            index: idx as u32,
            rect: bounds(leaf, x, y),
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

const MODES: [&str; 14] = [
    "DC_PRED",
    "V_PRED",
    "H_PRED",
    "D45_PRED",
    "D135_PRED",
    "D117_PRED",
    "D153_PRED",
    "D207_PRED",
    "D63_PRED",
    "TM_PRED",
    "NEARESTMV",
    "NEARMV",
    "ZEROMV",
    "NEWMV",
];
const REFERENCES: [&str; 3] = ["LAST", "GOLDEN", "ALTREF"];

fn motion(mv: Mv, denominator: u8) -> Displacement {
    Displacement {
        delta: [mv.col, mv.row],
        denominator: NonZeroU8::new(denominator).unwrap(),
    }
}

fn transform((x, y): Point, tx: u8) -> BlockRect {
    let size = 4 << tx;
    BlockRect {
        x: x / size * size,
        y: y / size * size,
        width: size,
        height: size,
    }
}

impl Map {
    fn leaf(&self, (x, y): Point) -> Option<&Block> {
        if x as usize >= self.frame.width || y as usize >= self.frame.height {
            return None;
        }
        Some(self.inspection.block(x as usize, y as usize)?.1)
    }

    fn vectors(&self, block: &Block, point: Point, mut emit: impl FnMut(usize, Displacement)) {
        for (r, mv) in block.motion_at(point.0 as usize, point.1 as usize) {
            let slot = self.inspection.ref_frame_idx[r as usize - 1] as usize;
            emit(slot, motion(mv, 8))
        }
    }
}

impl RegionProbe for Map {
    fn dependency_source(&self) -> Option<analyzer_playback::regions::RegionSource> {
        Some(
            self.source
                .dependencies(self.frame.color.bit_depth.as_u8(), super::replay_producer),
        )
    }

    fn sample_replay(&self) -> Option<analyzer_playback::regions::RegionReplay> {
        Some(<Self as super::PointReplay>::replay_point)
    }

    fn origin(&self, point: TracePoint) -> Option<UnitOrigin> {
        Some(UnitOrigin {
            source_id: self.source.source_id,
            revision: self.source.revision,
            unit: self.unit,
            bits: self.leaf(point.visible)?.syntax_bits()?,
        })
    }

    fn plane_layout(&self) -> PlaneLayout {
        super::plane_layout(self.frame.color)
    }

    fn layout(&self, point: Point) -> Option<RegionLayout> {
        let leaf = self.leaf(point)?;
        let clip = |mut r: BlockRect| {
            r.width = r.width.min(self.frame.width as u32 - r.x);
            r.height = r.height.min(self.frame.height as u32 - r.y);
            r
        };
        let transform = clip(transform(point, leaf.mode.tx_size));
        let prediction = if leaf.mode.is_inter() {
            clip(bounds(leaf, point.0, point.1))
        } else {
            transform
        };
        Some(RegionLayout {
            prediction,
            transform,
        })
    }

    fn visit_motion(&self, point: Point, emit: &mut dyn FnMut(Displacement)) {
        if let Some(leaf) = self.leaf(point) {
            self.vectors(leaf, point, |_, m| emit(m))
        }
    }

    fn details(&self, point: Point) -> Option<RegionDetails> {
        let leaf = self.leaf(point)?;
        let mi = &leaf.mode;
        let h = &self.header;
        let segment = mi.segment_id as usize;
        let [y, uv] = self.inspection.dequant[segment];
        let path = leaf
            .path
            .iter()
            .enumerate()
            .take_while(|(_, v)| **v != 255)
            .map(|(i, &p)| {
                format!(
                    "{} {}",
                    64 >> i,
                    ["NONE", "HORZ", "VERT", "SPLIT"][p as usize]
                )
            })
            .collect::<Vec<_>>()
            .join(" → ");
        let mut fields = vec![
            (
                "Superblock · X, Y",
                format!("{}, {}", leaf.x / 64 * 64, leaf.y / 64 * 64),
            ),
            ("Partition", path),
            (
                "TX · Y / UV",
                format!(
                    "{} / {}",
                    4 << mi.tx_size,
                    4 << mi.plane_tx_size(1, self.frame.color)
                ),
            ),
            (
                "segment_id",
                if self.inspection.segmented {
                    segment.to_string()
                } else {
                    "—".into()
                },
            ),
            ("Q index", self.inspection.quantizers[segment].to_string()),
            (
                "Y / UV · DC, AC",
                format!("{}, {} / {}, {}", y[0], y[1], uv[0], uv[1]),
            ),
            ("skip", mi.skip.to_string()),
            (
                "loop_filter_level",
                self.inspection.filter_level.to_string(),
            ),
            (
                "refresh_frame_flags",
                format!("0x{:02X}", h.refresh_frame_flags()),
            ),
        ];
        if let Some(slot) = self.redisplay {
            fields.insert(
                0,
                (
                    "show_existing_frame",
                    format!("slot {slot} → P{}", self.source.selected.picture.0),
                ),
            );
        }
        if mi.is_inter() {
            fields.push((
                "Interpolation",
                ["EIGHTTAP", "EIGHTTAP_SMOOTH", "EIGHTTAP_SHARP", "BILINEAR"]
                    [mi.interp_filter as usize]
                    .into(),
            ));
            let refs = mi
                .ref_frame
                .iter()
                .filter(|&&r| r > 0)
                .map(|&r| REFERENCES[r as usize - 1])
                .collect::<Vec<_>>();
            fields.push((
                "Prediction",
                if refs.len() > 1 {
                    format!("({} + {} + 1) >> 1", refs[0], refs[1])
                } else {
                    refs[0].into()
                },
            ));
        } else {
            fields.push(("UV mode", MODES[mi.uv_mode as usize].into()));
        }
        let mut slots: Vec<_> = (0..8)
            .map(|i| {
                let mut name = i.to_string();
                if h.intra_info().is_none() {
                    for (r, &slot) in self.inspection.ref_frame_idx.iter().enumerate() {
                        if i == slot as usize {
                            name.push(' ');
                            name.push_str(REFERENCES[r]);
                        }
                    }
                }
                Slot {
                    name,
                    before: self.before[i],
                    after: self.after[i],
                    motion: None,
                }
            })
            .collect();
        self.vectors(leaf, point, |i, m| slots[i].motion = Some(m));
        Some(RegionDetails {
            picture: self.source.selected.picture,
            mode: MODES[leaf.mode_at(point.0 as usize, point.1 as usize) as usize],
            fields,
            slots,
        })
    }

    fn sample(&self, point: Point, component: Component) -> Result<SampleEvidence, EvidenceError> {
        self.trace(point, component)
    }
}
