//! Replay exactly the indexed frame and tile OBUs. A show-existing header
//! owns its display time, but its block map belongs to the earlier decode.
use std::sync::Arc;

use crate::{
    errors::VideoIssue,
    replay::{
        PictureTarget, Replay, ReplayGoal, Seek,
        region::{PointReplay, Selection, Source},
        start,
    },
    video::{DecodePurpose, PictureDecoder},
};
use analyzer_core::{
    AnalysisSession, FrameId, MediaFrame, SubUnitId, SubUnitKind,
    presentation::{ActionKind, ConfigurationId, DecodeAction, MissingDependency, PictureId},
};
use analyzer_inputs::units;
use analyzer_playback::{
    ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError, PlaneLayout, VideoPlanes,
    dependencies::Point,
    reconstruction::Component,
    regions::{PictureUse, PictureUses, ProducerCapture},
};
use codec_av1::{
    decode::{
        Capture, DecodedObu, Decoder, Frame, Inspection, ObuRequest, ParsedObu, SyntaxReader,
        SyntaxRequest, Unit,
    },
    headers::FrameHeader,
    seq::{Av1ColorConfig, Av1SequenceHeader},
};
use wire_codec::WireDecodeWith;

#[derive(Default)]
pub(crate) struct Av1Decoder {
    replay: Option<Box<Replay<State>>>,
}

type Slots = [Option<PictureId>; 8];
type Active<T> = Option<(ConfigurationId, T)>;

#[derive(Default)]
struct State {
    decoder: Active<Decoder>,
    slots: Slots,
}

mod blocks;

struct Map {
    source: Source,
    layout: PlaneLayout,
    grain: Option<Arc<Frame>>,
    units: Vec<SubUnitId>,
    before: Slots,
    after: Slots,
    redisplay: Option<u8>,
    header: Arc<FrameHeader>,
    reference: Arc<Frame>,
    inspection: Inspection,
}

fn sequence(s: &AnalysisSession, id: ConfigurationId) -> Result<&Av1SequenceHeader, VideoIssue> {
    analyzer_inputs::ingest::av1::sequence(s, id)
        .ok_or_else(|| MissingDependency::Configuration.into())
}

fn activate<'a, T>(
    active: &'a mut Active<T>,
    s: &AnalysisSession,
    action: &DecodeAction,
    create: impl FnOnce(Av1SequenceHeader) -> Result<T, VideoIssue>,
) -> Result<&'a mut T, VideoIssue> {
    let id = action
        .configuration
        .ok_or(MissingDependency::Configuration)?;
    if active.as_ref().is_none_or(|(previous, _)| *previous != id) {
        *active = Some((id, create(sequence(s, id)?.clone())?));
    }
    Ok(&mut active.as_mut().expect("active AV1 sequence").1)
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &analyzer_core::SubUnit,
    focus: Option<wire_codec::InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<analyzer_core::InspectView, FrameError> {
    if !matches!(
        unit.kind,
        SubUnitKind::Tagged {
            schema: units::AV1_OBU,
            code: 3 | 4 | 6 | 7
        }
    ) {
        return Err(
            VideoIssue::Invalid("Expected an indexed AV1 frame or tile group")
                .at(unit.frame_id, "av1.inspect"),
        );
    }
    crate::replay::inspect_unit::<Active<SyntaxReader>>(
        session,
        unit,
        focus,
        cancelled,
        |state, action, input, stop| {
            input.read::<ParsedObu, _, _>(SyntaxRequest {
                reader: activate(state, session, action, |seq| Ok(SyntaxReader::new(seq)))?,
                cancelled: stop,
            })
        },
    )
}

// A separate frame header owns no partition bits. Tile group n maps
// to the nth tile-bearing OBU in this action (possibly a later record).
fn tile_units(s: &AnalysisSession, a: &DecodeAction) -> Vec<SubUnitId> {
    use codec_av1::obu::Av1ObuType;
    a.units
        .iter()
        .copied()
        .filter(|&id| {
            let Some(u) = s.sub_unit(id) else {
                return false;
            };
            let SubUnitKind::Tagged {
                schema: units::AV1_OBU,
                code,
            } = u.kind
            else {
                return false;
            };
            code == Av1ObuType::Frame.as_u8() || code == Av1ObuType::TileGroup.as_u8()
        })
        .collect()
}

impl State {
    fn read(
        &mut self,
        s: &AnalysisSession,
        a: &DecodeAction,
        capture: Capture,
        render: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Unit, VideoIssue> {
        let decoder = activate(&mut self.decoder, s, a, |seq| {
            let decoder = Decoder::new(seq)?;
            self.slots = [None; 8];
            Ok(decoder)
        })?;
        let mut completed = None;
        for &id in &a.units {
            if completed.is_some() {
                return Err("Unexpected OBU after the last tile group".into());
            }
            let u = s
                .sub_unit(id)
                .filter(|u| {
                    matches!(
                        u.kind,
                        SubUnitKind::Tagged {
                            schema: units::AV1_OBU,
                            ..
                        }
                    )
                })
                .ok_or("Missing AV1 OBU")?;
            let owner = s.frame(u.frame_id).ok_or("Missing AV1 OBU record")?;
            if owner.track_id != a.track || owner.is_corrupted || owner.is_error_propagated {
                return Err("Invalid AV1 tile group record".into());
            }
            let bytes = s.source.slice_bytes(u.byte_range.clone())?;
            completed = DecodedObu::decode_with_exact(
                bytes,
                ObuRequest {
                    decoder,
                    capture,
                    render,
                    cancelled: stop,
                },
            )?
            .picture;
        }
        let unit = completed.ok_or(MissingDependency::MissingPayload)?;
        let h = &unit.header;
        if (h.show_frame || unit.redisplay.is_some()) != a.display.is_some() {
            return Err("AV1 display disagrees with the action index".into());
        }
        Ok(unit)
    }

    fn update(&mut self, unit: &Unit, kind: ActionKind) -> Result<PictureId, VideoIssue> {
        let picture = match kind {
            ActionKind::Reconstruct(picture) if unit.redisplay.is_none() => picture,
            ActionKind::ShowExisting { slot } if unit.redisplay == Some(slot) => {
                self.slots[slot as usize].ok_or("AV1 redisplay refers to an empty slot")?
            }
            _ => return Err("AV1 reconstruction disagrees with the action index".into()),
        };
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if unit.refresh & (1 << i) != 0 {
                *slot = Some(picture);
            } else if unit.invalidated & (1 << i) != 0 {
                *slot = None;
            }
        }
        Ok(picture)
    }
}

impl PictureDecoder for Av1Decoder {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        if !s
            .frame(id)
            .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
            || start(s, id).is_none()
        {
            return false;
        }
        let Ok(d) = PictureTarget::display(s, id, DecodePurpose::Thumbnail) else {
            return false;
        };
        s.presentation()
            .action(d.producer)
            .and_then(|a| a.configuration)
            .is_some_and(|c| sequence(s, c).is_ok_and(Decoder::supports))
    }

    fn decode(
        &mut self,
        s: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let capture = match purpose {
            DecodePurpose::Thumbnail => Capture::Off,
            DecodePurpose::Preview(_) | DecodePurpose::Display(_) | DecodePurpose::Picture(_) => {
                Capture::Samples
            }
            DecodePurpose::Analysis => Capture::Blocks,
        };
        let selected = PictureTarget::display(s, target.id, purpose)
            .map_err(|e| e.at(target.id, "av1.display"))?;
        let output = self.advance(
            s,
            target,
            Some(Selection {
                selected,
                purpose,
                capture,
            }),
            &mut cancelled,
            blocked,
        )?;
        output
            .frame
            .ok_or_else(|| VideoIssue::Invalid("Missing AV1 display").at(target.id, "av1.output"))
    }

    fn scan_pictures(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<PictureUses> {
        let target = s.frame(id)?;
        Some(
            self.advance(s, target, None, cancelled, &mut None)
                .map(|o| o.uses),
        )
    }
}

#[derive(Default)]
struct Output {
    frame: Option<DecodedVideoFrame>,
    uses: Vec<PictureUse>,
    reconstruction: Option<analyzer_playback::BlockMap>,
}

impl Av1Decoder {
    fn advance(
        &mut self,
        s: &AnalysisSession,
        target: &MediaFrame,
        selection: Option<Selection<Capture>>,
        cancelled: &mut dyn FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<Output, FrameError> {
        let capture = selection.map_or(Capture::Off, |s| s.capture);
        let selected = selection.map(|s| s.selected);
        let seek = Seek {
            session: s,
            target,
            observe_from: selected
                .filter(|_| capture != Capture::Off)
                .map_or(target.id, |d| d.record),
            goal: ReplayGoal::Picture(selection.map_or(DecodePurpose::Analysis, |s| s.purpose)),
        };
        let mut output = Output::default();
        let mut observation = None;
        seek.run(
            &mut self.replay,
            cancelled,
            blocked,
            |state, record, stop| {
                let graph = s.presentation();
                let mut actions = graph
                    .actions_for_record(record.id)
                    .filter(|a| !matches!(a.kind, ActionKind::Configure(_)))
                    .peekable();
                // Delimiters, metadata and continuation records carry no new
                // picture. The header's action already includes their tile OBUs.
                while let Some(a) = actions.next() {
                    if let ActionKind::Unresolved(reason) = a.kind {
                        return Err(reason.into());
                    }
                    let observe = selected.is_some_and(|d| d.producer == a.id);
                    let render = selected.is_some_and(|d| d.trigger == Some(a.id));
                    let read = state.read(
                        s,
                        a,
                        if observe { capture } else { Capture::Off },
                        render,
                        stop,
                    )?;
                    let mut before = state.slots;
                    let picture = state.update(&read, a.kind)?;
                    let repeated = read.redisplay;
                    if repeated.is_none() {
                        for (i, slot) in before.iter_mut().enumerate() {
                            if read.invalidated & (1 << i) != 0 {
                                *slot = None;
                            }
                        }
                        if selected.is_none() && record.id == target.id {
                            let mut references = Vec::new();
                            for (i, slot) in before.iter().enumerate() {
                                if read.used & (1 << i) != 0 {
                                    let id = slot.ok_or("Missing AV1 prediction source")?;
                                    if !references.contains(&id) {
                                        references.push(id);
                                    }
                                }
                            }
                            output.uses.push(PictureUse {
                                picture,
                                references,
                            });
                        }
                        if let (Some(inspection), Some(selected)) = (read.inspection, selected) {
                            if picture != selected.picture {
                                return Err(
                                    "Sample producer disagrees with the action index".into()
                                );
                            }
                            observation = Some(Map {
                                source: Source {
                                    source_id: s.source_id,
                                    revision: s.revision,
                                    selected,
                                },
                                layout: plane_layout(read.color),
                                grain: None,
                                units: tile_units(s, a),
                                before,
                                after: state.slots,
                                redisplay: None,
                                header: read.header,
                                reference: read.reference.clone(),
                                inspection,
                            });
                        }
                    }
                    if observe && selected.is_some_and(|target| target.trigger.is_none()) {
                        output.reconstruction =
                            observation.take().map(analyzer_playback::BlockMap::new);
                        return Ok(actions.peek().is_none());
                    }
                    if let Some(d) = selected.filter(|_| render) {
                        if picture != d.picture
                            || (capture != Capture::Off
                                && !observation.as_ref().is_some_and(|m| {
                                    m.source.selected.picture == picture
                                        && Arc::ptr_eq(&m.reference, &read.reference)
                                }))
                        {
                            return Err("AV1 display and reconstruction identities differ".into());
                        }
                        if let Some(m) = observation.as_mut() {
                            m.redisplay = repeated;
                        }
                        let picture = read.display.ok_or("Missing decoded AV1 picture")?;
                        output.frame = Some(preview(
                            record,
                            picture,
                            read.color,
                            observation.take(),
                            stop,
                        )?);
                        return Ok(actions.peek().is_none());
                    }
                }
                Ok(true)
            },
        )?;
        Ok(output)
    }
}

fn plane_layout(color: Av1ColorConfig) -> PlaneLayout {
    PlaneLayout::from_subsampling(color.mono_chrome, color.subsampling_x, color.subsampling_y)
}

fn replay_producer(
    session: &AnalysisSession,
    picture: PictureId,
    request: ProducerCapture,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<analyzer_playback::BlockMap, analyzer_playback::PredictionError> {
    let (record, selected) = crate::replay::region::producer(session, picture)?;
    let capture = match request {
        ProducerCapture::Samples => Capture::Samples,
        ProducerCapture::Point {
            component,
            at: (x, y),
        } => Capture::Point {
            plane: component as usize,
            x,
            y,
        },
    };
    let selection = Selection {
        selected,
        purpose: DecodePurpose::Analysis,
        capture,
    };
    Av1Decoder::default()
        .advance(session, record, Some(selection), cancelled, &mut None)?
        .reconstruction
        .ok_or_else(|| "Missing AV1 producer observation".into())
}

impl PointReplay for Map {
    fn source(&self) -> Source {
        self.source
    }

    fn same_reconstruction(&self, other: &Self) -> bool {
        self.units == other.units
            && self.before == other.before
            && self.after == other.after
            && self.redisplay == other.redisplay
    }

    fn render_point(
        session: &AnalysisSession,
        target: &MediaFrame,
        selected: PictureTarget,
        component: Component,
        (x, y): Point,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let selection = Selection {
            selected,
            purpose: DecodePurpose::Analysis,
            capture: Capture::Point {
                plane: component as usize,
                x,
                y,
            },
        };
        Av1Decoder::default()
            .advance(session, target, Some(selection), cancelled, &mut None)?
            .frame
            .ok_or_else(|| {
                VideoIssue::Invalid("Missing AV1 point reconstruction").at(target.id, "av1.point")
            })
    }
}

fn preview(
    record: &MediaFrame,
    picture: Arc<Frame>,
    color: Av1ColorConfig,
    mut map: Option<Map>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    if let Some(m) = &mut map
        && m.header.grain.is_some()
        && m.inspection.samples.is_ok()
    {
        m.grain = Some(picture.clone());
    }
    let depth = picture.bit_depth;
    Ok(DecodedVideoFrame {
        planes: VideoPlanes::try_from_rows(
            (picture.width as u32, picture.height as u32),
            plane_layout(color),
            depth,
            |c| picture.planes[c as usize].rows(),
            cancelled,
        )?,
        blocks: map.map(analyzer_playback::BlockMap::new),
        block_error: None,
        picture_hash: None,
        color: ColorConversion::new(analyzer_inputs::av1_signal(color), DefaultMatrix::Bt601),
        pts_ms: record.pts_ms,
        label: format!("{} (AV1)", record.summary),
    })
}
