//! Replay exactly the indexed frame and tile OBUs. A show-existing header
//! owns its display time, but its block map belongs to the earlier decode.
use std::sync::Arc;

use crate::{
    errors::VideoIssue,
    replay::{Display, Replay, ReplayGoal, Seek, start},
    video::{DecodePurpose, PictureDecoder},
};
use analyzer_core::{
    AnalysisSession, FrameId, MediaFrame, SubUnitId, SubUnitKind,
    presentation::{ActionKind, ConfigurationId, DecodeAction, PictureId},
};
use analyzer_inputs::{DecoderParameters, units};
use analyzer_playback::{
    DecodedVideoFrame, VideoError,
    frame::YuvMatrix,
    regions::{PictureUse, PictureUses},
};
use codec_av1::av1c::Av1SequenceConfig;
use codec_av1::decode::{
    Decoder, Picture, Samples,
    inspect::{Capture, FrameBuf, FrameHeader, Inspection, Unit},
};

#[derive(Default)]
pub(crate) struct Av1Decoder {
    replay: Option<Box<Replay<State>>>,
}

type Slots = [Option<PictureId>; 8];

#[derive(Default)]
struct State {
    decoder: Decoder,
    sequence: Option<ConfigurationId>,
    slots: Slots,
}

mod blocks;

struct Map {
    grain: Option<Picture>,
    picture: PictureId,
    units: Vec<SubUnitId>,
    before: Slots,
    after: Slots,
    redisplay: Option<u8>,
    header: FrameHeader,
    reference: Arc<FrameBuf>,
    inspection: Inspection,
}

fn configuration(
    s: &AnalysisSession,
    id: ConfigurationId,
) -> Result<&Av1SequenceConfig, VideoIssue> {
    s.av1_sequence_config(id)
        .ok_or_else(|| VideoIssue::from("Missing AV1 sequence configuration"))
}

// The native decoder also understands 4:4:4 and monochrome pictures.
// The preview pixel adapter currently accepts only Main 4:2:0.
fn preview_configuration(
    s: &AnalysisSession,
    id: ConfigurationId,
) -> Result<&Av1SequenceConfig, VideoIssue> {
    use codec_av1::seq::Av1Profile;

    let config = configuration(s, id)?;
    let seq = config.sequence();
    let color = &seq.color_config;
    if seq.seq_profile != Av1Profile::Main
        || color.mono_chrome
        || !color.subsampling_x
        || !color.subsampling_y
        || !matches!(color.bit_depth.as_u8(), 8 | 10)
    {
        return Err(codec_av1::decode::Av1Error::Unsupported(
            "only Main 4:2:0 at 8 or 10 bits is enabled for preview",
        )
        .into());
    }
    Ok(config)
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
    fn configure<'a>(
        &mut self,
        a: &DecodeAction,
        load: impl FnOnce(ConfigurationId) -> Result<&'a Av1SequenceConfig, VideoIssue>,
    ) -> Result<(), VideoIssue> {
        let sequence = a.configuration.ok_or("Missing AV1 sequence header")?;
        if self.sequence != Some(sequence) {
            self.decoder = Decoder::try_from(load(sequence)?)?;
            self.sequence = Some(sequence);
            self.slots = [None; 8];
        }
        Ok(())
    }

    fn read(
        &mut self,
        s: &AnalysisSession,
        a: &DecodeAction,
        capture: Capture,
        render: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Unit, VideoIssue> {
        self.configure(a, |id| preview_configuration(s, id))?;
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
            completed = self.decoder.decode_obu(bytes, capture, render, stop)?;
        }
        let unit = completed.ok_or("AV1 picture is missing a complete tile group")?;
        let h = &unit.header;
        if (h.show_frame || h.show_existing_frame) != a.display.is_some() {
            return Err("AV1 display disagrees with the action index".into());
        }
        Ok(unit)
    }

    fn update(&mut self, h: &FrameHeader, kind: ActionKind) -> Result<PictureId, VideoIssue> {
        let picture = match kind {
            ActionKind::Reconstruct(picture) if !h.show_existing_frame => picture,
            ActionKind::ShowExisting { slot }
                if h.show_existing_frame && h.frame_to_show_map_idx == slot as usize =>
            {
                self.slots[slot as usize].ok_or("AV1 redisplay refers to an empty slot")?
            }
            _ => return Err("AV1 reconstruction disagrees with the action index".into()),
        };
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if h.refresh_frame_flags & (1 << i) != 0 {
                *slot = Some(picture);
            } else if !h.show_existing_frame && !h.valid_slots[i] {
                *slot = None;
            }
        }
        Ok(picture)
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &analyzer_core::SubUnit,
    focus: Option<usize>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<analyzer_core::InspectView, VideoError> {
    crate::replay::inspect_unit::<State>(
        session,
        unit,
        focus,
        cancelled,
        |state, action, input, stop| {
            state.configure(action, |id| configuration(session, id))?;
            input.read::<codec_av1::decode::DecodedObu, _, _>(codec_av1::decode::ObuRequest {
                decoder: &mut state.decoder,
                capture: Capture::Off,
                render: false,
                cancelled: stop,
            })
        },
    )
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
        let Ok(d) = Display::resolve(s, id, DecodePurpose::Thumbnail) else {
            return false;
        };
        s.presentation()
            .action(d.producer)
            .and_then(|a| a.configuration)
            .is_some_and(|c| {
                preview_configuration(s, c).is_ok_and(|config| config.validate_decode().is_ok())
            })
    }

    fn decode(
        &mut self,
        s: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, VideoError> {
        let display =
            Display::resolve(s, target.id, purpose).map_err(|e| e.at(target.id, "av1.display"))?;
        let output = self.advance(s, target, Some((display, purpose)), &mut cancelled, blocked)?;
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
}

impl Av1Decoder {
    fn advance(
        &mut self,
        s: &AnalysisSession,
        target: &MediaFrame,
        selection: Option<(Display, DecodePurpose)>,
        cancelled: &mut dyn FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<Output, VideoError> {
        let capture = match selection {
            Some((_, DecodePurpose::Preview(_))) => Capture::Samples,
            Some((_, DecodePurpose::Analysis)) => Capture::Map,
            _ => Capture::Off,
        };
        let display = selection.map(|(d, _)| d);
        let seek = Seek {
            session: s,
            target,
            observe_from: display
                .filter(|_| capture != Capture::Off)
                .map_or(target.id, |d| d.record),
            goal: ReplayGoal::Picture(
                selection.map_or(DecodePurpose::Analysis, |(_, purpose)| purpose),
            ),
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
                    let observe = display.is_some_and(|d| d.producer == a.id);
                    let render = display.is_some_and(|d| d.trigger == a.id);
                    let read = state.read(
                        s,
                        a,
                        if observe { capture } else { Capture::Off },
                        render,
                        stop,
                    )?;
                    let mut before = state.slots;
                    let h = &read.header;
                    let picture = state.update(h, a.kind)?;
                    let repeated = h
                        .show_existing_frame
                        .then_some(h.frame_to_show_map_idx as u8);
                    if !h.show_existing_frame {
                        for (slot, valid) in before.iter_mut().zip(h.valid_slots) {
                            if !valid {
                                *slot = None;
                            }
                        }
                        if display.is_none() && record.id == target.id {
                            let mut references = Vec::new();
                            for (i, slot) in before.iter().enumerate() {
                                if read.used_slots & (1 << i) != 0 {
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
                        if let Some(inspection) = read.inspection {
                            observation = Some(Map {
                                picture,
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
                    if let Some(d) = display.filter(|_| render) {
                        if picture != d.picture
                            || (capture != Capture::Off
                                && !observation.as_ref().is_some_and(|m| {
                                    m.picture == picture
                                        && Arc::ptr_eq(&m.reference, &read.reference)
                                }))
                        {
                            return Err("AV1 display and reconstruction identities differ".into());
                        }
                        if let Some(m) = observation.as_mut() {
                            m.redisplay = repeated;
                        }
                        let picture = read.display.ok_or("Missing decoded AV1 picture")?;
                        output.frame = Some(preview(record, picture, observation.take()));
                        return Ok(actions.peek().is_none());
                    }
                }
                Ok(true)
            },
        )?;
        Ok(output)
    }
}

fn preview(record: &MediaFrame, picture: Picture, mut map: Option<Map>) -> DecodedVideoFrame {
    if let Some(m) = &mut map
        && m.header.film_grain.apply_grain
        && m.inspection.samples.is_some()
    {
        m.grain = Some(picture.clone());
    }
    let depth = picture.bit_depth;
    let plane = |samples: Samples| match samples {
        Samples::Eight(v) => v,
        Samples::High(v) => v.into_iter().map(|n| (n >> (depth - 8)) as u8).collect(),
    };
    DecodedVideoFrame {
        blocks: map.map(analyzer_playback::BlockMap::new),
        block_error: None,
        source_bit_depth: depth,
        matrix: YuvMatrix::from_cicp(picture.matrix_coefficients, picture.full_range),
        width: picture.width as u32,
        height: picture.height as u32,
        y_plane: plane(picture.y),
        u_plane: plane(picture.u),
        v_plane: plane(picture.v),
        pts_ms: record.pts_ms,
        label: format!("{} (AV1)", record.summary),
    }
}
