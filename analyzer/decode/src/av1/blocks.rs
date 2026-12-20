use std::{any::Any, fmt, num::NonZeroU8};

use analyzer_playback::{
    BlockProbe, CodingRegion,
    dependencies::Point,
    model::{BlockRect, PictureGeometry},
    reconstruction::Component,
    regions::{
        Displacement, EvidenceError, RegionDetails, RegionLayout, RegionProbe, SampleEvidence, Slot,
    },
};
use codec_av1::decode::{
    Upscale,
    tiles::{Leaf, Mv, Transform},
};

use super::Map;
mod evidence;
mod intra;
mod predict;

const MODES: [&str; 26] = [
    "DC_PRED",
    "V_PRED",
    "H_PRED",
    "D45_PRED",
    "D135_PRED",
    "D113_PRED",
    "D157_PRED",
    "D203_PRED",
    "D67_PRED",
    "SMOOTH_PRED",
    "SMOOTH_V_PRED",
    "SMOOTH_H_PRED",
    "PAETH_PRED",
    "CFL_PRED",
    "NEARESTMV",
    "NEARMV",
    "GLOBALMV",
    "NEWMV",
    "NEAREST_NEARESTMV",
    "NEAR_NEARMV",
    "NEAREST_NEWMV",
    "NEW_NEARESTMV",
    "NEAR_NEWMV",
    "NEW_NEARMV",
    "GLOBAL_GLOBALMV",
    "NEW_NEWMV",
];
const PARTITIONS: [&str; 10] = [
    "NONE", "HORZ", "VERT", "SPLIT", "HORZ_A", "HORZ_B", "VERT_A", "VERT_B", "HORZ_4", "VERT_4",
];
const NAMES: [&str; 7] = [
    "LAST", "LAST2", "LAST3", "GOLDEN", "BWDREF", "ALTREF2", "ALTREF",
];
const FILTERS: [&str; 4] = ["EIGHTTAP", "EIGHTTAP_SMOOTH", "EIGHTTAP_SHARP", "BILINEAR"];
const BLENDS: [&str; 5] = ["WEDGE", "DIFFWTD", "AVERAGE", "INTRA", "DISTANCE"];

fn bounds(b: &Leaf) -> BlockRect {
    BlockRect {
        x: b.x.into(),
        y: b.y.into(),
        width: b.width.into(),
        height: b.height.into(),
    }
}

fn transform(tx: &Transform) -> BlockRect {
    BlockRect {
        x: tx.x.into(),
        y: tx.y.into(),
        width: u32::from(tx.width),
        height: u32::from(tx.height),
    }
}

fn motion([row, col]: Mv, plane: usize) -> Displacement {
    Displacement {
        delta: [col, row].map(i32::from),
        denominator: NonZeroU8::new(if plane == 0 { 8 } else { 16 }).unwrap(),
    }
}

fn mode(b: &Leaf, plane: usize) -> &'static str {
    if b.intrabc {
        return "IntraBC";
    }
    if b.inter {
        return MODES[b.modes[0] as usize];
    }
    let p = usize::from(plane > 0);
    if b.palette[p] > 0 {
        return "Palette";
    }
    if plane == 0 && b.filter_intra.is_some() {
        return "Filter Intra";
    }
    MODES[b.modes[p] as usize]
}

impl fmt::Debug for Map {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AV1")
            .field("picture", &self.picture)
            .field("blocks", &self.inspection.block_count())
            .finish_non_exhaustive()
    }
}

impl Map {
    fn scale(&self, plane: usize) -> Option<Upscale> {
        (self.header.superres_denom != 8).then(|| Upscale::new(&self.header, u32::from(plane > 0)))
    }

    fn at(&self, (x, y): Point) -> Option<(usize, &Leaf, &Transform)> {
        if x as usize >= self.header.upscaled_width || y as usize >= self.header.height {
            return None;
        }
        let (cx, cy) = self.coded_luma((x, y));
        self.inspection.at(0, cx as usize, cy as usize)
    }

    fn visible(&self, mut rect: BlockRect) -> BlockRect {
        if let Some(scale) = self.scale(0) {
            let left = scale.edge(rect.x);
            rect.width = scale.edge(rect.x + rect.width) - left;
            rect.x = left;
        }
        rect.width = rect
            .width
            .min((self.header.upscaled_width as u32).saturating_sub(rect.x));
        rect.height = rect
            .height
            .min((self.header.height as u32).saturating_sub(rect.y));
        rect
    }

    fn vectors(&self, b: &Leaf, mut emit: impl FnMut(usize, Displacement)) {
        if b.inter && !b.intrabc {
            for (n, &logical) in b.ref_frame.iter().enumerate() {
                if logical > 0 {
                    emit(
                        usize::from(self.header.ref_frame_idx[logical as usize - 1]),
                        motion(b.mv[n], 0),
                    );
                }
            }
        }
    }
}

impl BlockProbe for Map {
    fn picture_geometry(&self) -> PictureGeometry {
        let h = &self.header;
        PictureGeometry {
            coded_width: h.width as u32,
            coded_height: h.height as u32,
            crop: BlockRect {
                x: 0,
                y: 0,
                width: h.upscaled_width as u32,
                height: h.height as u32,
            },
        }
    }
    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let (idx, b, _) = self.at((x, y))?;
        Some(CodingRegion {
            label: "AV1 · Block",
            index: idx as u32,
            rect: self.visible(bounds(b)),
            unit: self.units.get(b.group as usize).copied(),
        })
    }
    fn regions(&self) -> Option<&dyn RegionProbe> {
        Some(self)
    }
    fn same_map(&self, other: &dyn BlockProbe) -> bool {
        (other as &dyn Any)
            .downcast_ref::<Self>()
            .is_some_and(|m| std::ptr::eq(self, m))
    }
}

impl RegionProbe for Map {
    fn coded_luma(&self, (x, y): Point) -> Point {
        (self.scale(0).map_or(x, |s| s.coded(x)), y)
    }

    fn layout(&self, point: Point) -> Option<RegionLayout> {
        let (_, b, tx) = self.at(point)?;
        let transform = self.visible(transform(tx));
        let prediction = if b.inter {
            self.visible(bounds(b))
        } else {
            transform
        };
        Some(RegionLayout {
            prediction,
            transform,
        })
    }

    fn visit_motion(&self, point: Point, emit: &mut dyn FnMut(Displacement)) {
        if let Some((_, b, _)) = self.at(point) {
            self.vectors(b, |_, mv| emit(mv));
        }
    }

    fn details(&self, point: Point) -> Option<RegionDetails> {
        let (_, b, tx) = self.at(point)?;
        let sb = self.inspection.superblock;
        let h = &self.header;
        let mut fields = Vec::new();
        if let Some(slot) = self.redisplay {
            fields.push((
                "show_existing_frame",
                format!("slot {slot} → P{}", self.picture.0),
            ));
        }
        fields.push(("order_hint", h.order_hint.to_string()));
        fields.push(("Tile · group", format!("{} · {}", b.tile, b.group)));
        fields.push((
            "Superblock",
            format!(
                "{sb} × {sb} @ ({}, {})",
                b.x as usize / sb * sb,
                b.y as usize / sb * sb
            ),
        ));
        let path = b
            .path
            .iter()
            .take_while(|&&v| v != u8::MAX)
            .enumerate()
            .map(|(i, &v)| format!("{} {}", sb >> i, PARTITIONS[v as usize]))
            .collect::<Vec<_>>()
            .join(" → ");
        fields.push(("Partition", path));
        if h.superres_denom != 8 {
            fields.push((
                "Superres",
                format!(
                    "{} → {} · {}/8",
                    h.width, h.upscaled_width, h.superres_denom
                ),
            ));
            fields.push((
                "Coded block",
                format!("{} × {} @ ({}, {})", b.width, b.height, b.x, b.y),
            ));
        }
        if h.segmentation.enabled {
            fields.push(("segment_id", b.segment.to_string()));
        }
        fields.push(("Q index", format!("{} → {}", h.quant.base_q_idx, b.qindex)));
        fields.push(("skip · skip_mode", format!("{} · {}", b.skip, b.skip_mode)));
        if b.lossless {
            fields.push(("Lossless", "true".into()));
        }
        if b.inter && !b.intrabc {
            fields.push((
                "Motion",
                ["SIMPLE", "OBMC", "LOCALWARP"][b.motion_mode as usize].into(),
            ));
            let [v, h] = b
                .interp_filter
                .map(|f| FILTERS.get(f as usize).copied().unwrap_or("—"));
            fields.push(("Interpolation · X / Y", format!("{h} / {v}")));
            if let Some(method) = b.compound {
                fields.push(("Compound", BLENDS[method as usize].into()));
            }
            if let Some(v) = b.interintra {
                fields.push(("Inter-intra", ["DC", "V", "H", "SMOOTH"][v as usize].into()));
            }
        }
        if let Some(filter) = b.filter_intra {
            fields.push(("filter_intra_mode", filter.to_string()));
        }
        fields.push((
            "Y · EOB",
            if b.skip {
                "—".into()
            } else {
                tx.eob.to_string()
            },
        ));
        fields.push((
            "refresh_frame_flags",
            format!("{:#04x}", h.refresh_frame_flags),
        ));
        if let Some(grain) = &h.grain {
            fields.push(("Film grain · seed", grain.seed.to_string()));
        }
        let mut slots: Vec<_> = (0..8)
            .map(|i| {
                let mut name = format!("slot {i}");
                if !h.is_intra() {
                    for (j, idx) in h.ref_frame_idx.iter().enumerate() {
                        if usize::from(*idx) == i {
                            name.push_str(" · ");
                            name.push_str(NAMES[j]);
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
        self.vectors(b, |slot, mv| slots[slot].motion = Some(mv));
        Some(RegionDetails {
            picture: self.picture,
            mode: mode(b, 0),
            fields,
            slots,
        })
    }

    fn sample(&self, point: Point, component: Component) -> Result<SampleEvidence, EvidenceError> {
        self.trace(point, component)
    }
}
