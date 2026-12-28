use std::sync::{Arc, Weak};

use ratatui::text::Line;

use analyzer_app::{ReferenceProbe, SessionState};
use analyzer_core::SubUnitId;
use analyzer_playback::{
    DecodeState, DecodedVideoFrame,
    model::{Av2Block, Av2BlockReference, BlockRect, CodingUnit, SpatialMotion, SpatialSubblock},
    prediction::{TracePoint, UnitOrigin},
    reconstruction::Component,
    regions::{EvidenceError, RegionDetails, SampleEvidence},
};
use analyzer_runtime::decode::DecodedPicture;

use super::Point;
use crate::ui::{ACCENT, DIM, WARNING, clean};

/// A retained sample is only valid for one decode, visible point and plane.
/// Avoid reconstructing native sample matrices on every terminal redraw.
#[derive(Default)]
pub(super) struct Probe {
    owner: Weak<DecodeState>,
    point: Option<Point>,
    component: Component,
    unit: Option<SubUnitId>,
    pub(super) origin: Option<UnitOrigin>,
    pub(super) lines: Vec<Line<'static>>,
    pub(super) cell: Option<ReferenceProbe>,
    pub(super) regions: Option<RegionDetails>,
    pub(super) av2_refs: Option<[Option<Av2BlockReference>; 2]>,
}

impl Probe {
    pub(super) fn unit(&self, tab: &SessionState) -> Option<SubUnitId> {
        // The displayed pixels can belong to a different record than the
        // output trigger. Validate the exact source against their producer.
        let frame = tab.video_producer()?;
        self.unit
            .or_else(|| {
                Some(
                    tab.session
                        .picture_references(frame)?
                        .slices
                        .get(self.cell?.slice_index())?
                        .sub_unit_id,
                )
            })
            .filter(|&id| {
                tab.session
                    .sub_unit(id)
                    .is_some_and(|u| tab.session.presentation().reconstruction_record(u) == frame)
            })
    }

    pub(super) fn read(
        &mut self,
        picture: Option<&DecodedPicture>,
        point: Option<Point>,
        component: Component,
    ) -> bool {
        let owner = picture
            .map(|p| Arc::downgrade(&p.state))
            .unwrap_or_default();
        if self.owner.ptr_eq(&owner)
            && self.point == point
            && self.component == component
            && !self.lines.is_empty()
        {
            return false;
        }
        *self = Self {
            owner,
            point,
            component,
            ..Self::default()
        };
        let Some((state, point)) = picture.map(|p| &*p.state).zip(point) else {
            self.lines.push(Line::styled("No decoded samples", DIM));
            return true;
        };
        if let Some(frame) = state.frame() {
            self.preview(frame, point);
        }
        match state {
            DecodeState::Ready(frame) => self.evidence(frame, point),
            DecodeState::CorruptedBestEffort { .. } => self
                .lines
                .push(Line::styled("Damaged · preview only", WARNING)),
            DecodeState::Undecodable { .. } => {
                self.lines.push(Line::styled("Decode unavailable", WARNING))
            }
        }
        true
    }

    fn preview(&mut self, frame: &DecodedVideoFrame, (x, y): Point) {
        let values = frame
            .layout()
            .components()
            .iter()
            .map(|&component| {
                let label = frame.component_name(component);
                let value = frame
                    .component_at(component, x, y)
                    .map_or_else(|| "—".into(), |n| n.to_string());
                format!("{label} {value}")
            })
            .collect::<Vec<_>>();
        self.lines.push(Line::styled(
            format!("{}b  {}", frame.source_bit_depth(), values.join("  ")),
            ACCENT,
        ));
        if let Some(pixel) = frame.probe_pixel(x, y) {
            self.lines.push(Line::from(format!(
                "RGB  {} {} {}",
                pixel.r, pixel.g, pixel.b
            )));
        }
        if let Some((cx, cy)) = frame.layout().point(self.component, (x, y)) {
            self.lines.push(Line::styled(
                format!(
                    "p  {} ({cx},{cy}) · {} bit source",
                    frame.component_name(self.component),
                    frame.source_bit_depth()
                ),
                DIM,
            ));
        }
    }

    fn evidence(&mut self, frame: &DecodedVideoFrame, (x, y): Point) {
        let Some(map) = frame.blocks.as_ref() else {
            let reason = frame
                .block_error
                .as_ref()
                .map_or_else(|| "No block observations".into(), |e| clean(&e.to_string()));
            self.lines.push(Line::styled(reason, WARNING));
            return;
        };
        let map = map.for_component(self.component);
        if let Some(blocks) = map.av2_blocks() {
            if let Some(block) = blocks.at(x, y) {
                self.av2_block(block);
            } else {
                self.av2_refs = Some([None; 2]);
                self.lines
                    .push(Line::styled("No AV2 block at this pixel", WARNING));
            }
            return;
        }
        let region = map.region_at(x, y);
        self.unit = region.and_then(|r| r.unit);
        self.cell = ReferenceProbe::at(map, x, y);
        if let Some(units) = map.coding_units() {
            if let Some(cu) = units.at(x, y) {
                self.coding_unit(cu, units.subblock_at(x, y));
            }
            return;
        }
        if let Some(block) = map.at(x, y) {
            let rect = block.unit;
            self.lines.push(Line::from(format!(
                "{} #{} · {:?} · QP {}",
                block.evidence.grid_label, block.address, block.mode, block.qp_y
            )));
            self.lines.push(Line::from(format!(
                "{}×{} at ({},{})",
                rect.width, rect.height, rect.x, rect.y
            )));
            if let Some(entropy) = block.evidence.entropy {
                self.lines.push(Line::styled(entropy, DIM));
            }
        } else if let Some(r) = region {
            self.lines.push(Line::from(format!(
                "{} #{} · {}×{}",
                r.label, r.index, r.rect.width, r.rect.height
            )));
        }
        let Some(probe) = map.regions() else {
            self.lines
                .push(Line::styled("Native sample needs replay", DIM));
            return;
        };
        self.origin = probe.origin(TracePoint {
            visible: (x, y),
            component: self.component,
        });
        self.regions = probe.details((x, y));
        if let Some(details) = &self.regions {
            self.lines.push(Line::from(format!(
                "P{} · {}",
                details.picture.0, details.mode
            )));
        }
        if probe.plane_layout() != frame.layout() {
            self.lines
                .push(Line::styled("Plane mapping unverified", WARNING));
            return;
        }
        // RegionProbe::sample only reads the retained inspection. In
        // particular, never invoke its optional replay on the UI thread.
        match probe.sample((x, y), self.component) {
            Ok(sample) => native(&mut self.lines, &sample, frame.source_bit_depth()),
            Err(EvidenceError::NotCaptured | EvidenceError::Budget)
                if probe.sample_replay().is_some() =>
            {
                self.lines
                    .push(Line::styled("Native sample needs replay", DIM))
            }
            Err(error) => self.lines.push(Line::styled(reason(error), WARNING)),
        }
    }

    fn av2_block(&mut self, block: Av2Block) {
        self.unit = Some(block.unit_id);
        self.av2_refs = Some(block.references);
        let rect = |r: BlockRect| format!("{}×{} @ ({},{})", r.width, r.height, r.x, r.y);
        self.lines
            .push(Line::from(format!("AV2 · {}", block.prediction.label())));
        self.lines.push(Line::from(format!(
            "QIndex {} · Segment {}",
            block.q_index, block.segment_id
        )));
        self.lines.push(Line::from(format!(
            "Tile {} · OBU #{}",
            block.tile, block.unit_id.0
        )));
        self.lines.push(Line::from(format!(
            "skip_mode {} · skip_txfm {}",
            u8::from(block.skip_mode),
            u8::from(block.skip_txfm)
        )));
        if let Some(mode) = block.intra_mode {
            self.lines.push(Line::from(format!("Intra mode {mode}")));
        }
        if let Some(mode) = block.inter_mode {
            self.lines
                .push(Line::from(format!("AVM base inter mode {mode}")));
        }
        self.lines
            .push(Line::from(format!("Visible {}", rect(block.rect))));
        self.lines
            .push(Line::from(format!("Coded {}", rect(block.coded_rect))));
        self.lines
            .push(Line::from(format!("Superblock {}", rect(block.superblock))));
    }

    fn coding_unit(&mut self, cu: CodingUnit, cell: Option<SpatialSubblock>) {
        let rect = cu.rect;
        self.lines.push(Line::from(format!(
            "CTU #{} · {} · QP {} · slice QP {}",
            cu.ctu_address,
            cu.mode.label(),
            cu.qp_y,
            cu.slice_qp_y
        )));
        self.lines.push(Line::from(format!(
            "CU {}×{} at ({},{}) · QT {} · MTT {}",
            rect.width, rect.height, rect.x, rect.y, cu.qt_depth, cu.mtt_depth
        )));
        self.lines.push(Line::from(format!(
            "ACT {} · mts_idx {}",
            u8::from(cu.cu_act_enabled_flag),
            cu.mts_idx
        )));
        if let Some(mode) = cu.intra_mode {
            self.lines
                .push(Line::from(format!("IntraPredModeY {mode}")));
        }
        if cu.skip || cu.merge {
            self.lines
                .push(Line::from(format!("Skip {} · merge {}", cu.skip, cu.merge)));
        }
        let vectors = match cu.motion {
            SpatialMotion::NotInter => return,
            SpatialMotion::Translational(vectors) => vectors,
            SpatialMotion::Geometric => {
                self.lines.push(Line::styled(
                    "Geometric partitions · no single CU vector",
                    DIM,
                ));
                return;
            }
            SpatialMotion::Subblock => {
                let Some(cell) = cell else {
                    self.lines
                        .push(Line::styled("Unverified 4×4 spatial motion", WARNING));
                    return;
                };
                let r = cell.rect;
                self.lines.push(Line::from(format!(
                    "Subblock · visible {}×{} at ({},{})",
                    r.width, r.height, r.x, r.y
                )));
                cell.vectors
            }
        };
        for (list, vector) in vectors.into_iter().enumerate() {
            if let Some(mv) = vector {
                let stage = if cell.is_some() {
                    "spatial MvLX"
                } else {
                    "pre-DMVR"
                };
                self.lines.push(Line::from(format!(
                    "L{list}[{}] {} · {stage} ({:+},{:+})/16",
                    mv.slot, mv.source, mv.dx_16, mv.dy_16
                )));
            } else if cell.is_some() {
                self.lines
                    .push(Line::styled(format!("L{list} unused"), DIM));
            }
        }
    }
}

pub(super) fn reason(error: EvidenceError) -> &'static str {
    match error {
        EvidenceError::OutsidePicture => "Outside picture",
        EvidenceError::NotCaptured => "Sample not captured",
        EvidenceError::Budget => "Capture budget reached",
        EvidenceError::MissingReference => "Missing reference",
        EvidenceError::Unverified => "Unverified sample",
    }
}

pub(super) fn native(lines: &mut Vec<Line<'static>>, sample: &SampleEvidence, depth: u8) {
    let index = sample.selected;
    let block = &sample.block;
    let value = |v: Option<&u16>| v.map_or_else(|| "—".into(), u16::to_string);
    let prediction = value(block.predictor.get(index));
    let residual = block
        .residual
        .get(index)
        .map_or_else(|| "—".into(), |v| format!("{v:+}"));
    let before = value(block.pre_filter.get(index));
    lines.push(Line::styled(
        format!("Native {depth}b · pre-filter {before}"),
        ACCENT,
    ));
    lines.push(Line::from(format!(
        "Pred {prediction} · residual {residual}"
    )));
    if let Some((i, stage)) = sample.stages.iter().enumerate().next_back() {
        let (_, offset) = sample.stage_grid(i);
        lines.push(Line::from(format!(
            "{}  {}",
            stage.name,
            value(stage.values.get(offset))
        )));
    }
    if let Some(error) = sample.input_error {
        lines.push(Line::styled(format!("Inputs · {}", reason(error)), WARNING));
    }
}
