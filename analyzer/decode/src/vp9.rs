//! VP9 units are already split and indexed by the input provider. Replay
//! them in decode order. A redisplay has timing but owns no reconstruction.
use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, FrameId, MediaFrame, SubUnitId,
    presentation::{ActionKind, DecodeAction, PictureId},
};
use analyzer_playback::{
    BlockMap, DecodedVideoFrame, VideoError,
    frame::YuvMatrix,
    regions::{PictureUse, PictureUses},
};
use codec_vp8::vpcc::{VpCodec, VpCodecConfigurationRecord};
use codec_vp9::decode::{
    Decoder,
    inspect::{Capture, Frame, FrameHeader, Inspection},
};
use codec_vp9::header::Vp9FrameHeader;

use crate::{
    errors::VideoIssue,
    replay::{Display, Replay, ReplayGoal, Seek, start},
    video::{DecodePurpose, PictureDecoder},
};

mod blocks;

#[derive(Default)]
pub(crate) struct Vp9Decoder {
    replay: Option<Box<Replay<State>>>,
}

type Slots = [Option<PictureId>; 8];

#[derive(Default)]
struct State {
    decoder: Decoder,
    slots: Slots,
}

struct Map {
    picture: PictureId,
    unit: SubUnitId,
    before: Slots,
    after: Slots,
    redisplay: Option<u8>,
    header: FrameHeader,
    frame: Arc<Frame>,
    inspection: Inspection,
}

fn payload(
    s: &AnalysisSession,
    a: &DecodeAction,
) -> Result<(SubUnitId, tokio_util::bytes::Bytes), VideoIssue> {
    let [id] = a.units.as_slice() else {
        return Err("Missing VP9 decode unit".into());
    };
    let u = s
        .sub_unit(*id)
        .filter(|u| u.frame_id == a.record && u.kind == analyzer_inputs::units::VP9_FRAME)
        .ok_or("Missing VP9 frame payload")?;
    Ok((*id, s.source.slice_bytes(u.byte_range.clone())?))
}

fn configuration(
    s: &AnalysisSession,
    id: FrameId,
) -> Result<Option<VpCodecConfigurationRecord>, VideoIssue> {
    let graph = s.presentation();
    let Some(config) = graph.sample_for_record(id).and_then(|s| s.configuration) else {
        return Ok(None);
    };
    let u = graph
        .configuration(config)
        .ok_or("Missing VP9 configuration")?
        .units
        .iter()
        .filter_map(|&id| s.sub_unit(id))
        .find(|u| u.kind == analyzer_inputs::units::VP_CODEC_CONFIG)
        .ok_or("Missing vpcC for VP9")?;
    let bytes = s.source.slice_bytes(u.byte_range.clone())?;
    let v = VpCodecConfigurationRecord::decode_vpcc_flexible(&bytes, VpCodec::Vp9)?;
    if !matches!(v.profile.as_u8(), 0 | 2) {
        return Err(FORMAT.into());
    }
    Ok(Some(v))
}

const FORMAT: &str = "VP9 preview requires profile 0 or 2, 4:2:0 at 8, 10 or 12 bits";

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &analyzer_core::SubUnit,
    focus: Option<usize>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<analyzer_core::InspectView, VideoError> {
    crate::replay::inspect_unit::<Decoder>(
        session,
        unit,
        focus,
        cancelled,
        |decoder, _, input, stop| {
            input.read::<codec_vp9::decode::inspect::Unit, _, _>(codec_vp9::decode::FrameRequest {
                decoder,
                capture: Capture::Off,
                cancelled: stop,
            })
        },
    )
}

impl PictureDecoder for Vp9Decoder {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        let Some(key) = start(s, id) else {
            return false;
        };
        if !s
            .frame(id)
            .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
            || Display::resolve(s, id, DecodePurpose::Thumbnail).is_err()
            || configuration(s, id).is_err()
        {
            return false;
        }
        s.presentation()
            .actions_for_record(key)
            .find(|a| matches!(a.kind, ActionKind::Reconstruct(_)))
            .and_then(|a| payload(s, a).ok())
            .and_then(|(_, raw)| Vp9FrameHeader::inspect(&raw).ok())
            .is_some_and(|h| matches!(h.profile.as_u8(), 0 | 2))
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
            Display::resolve(s, target.id, purpose).map_err(|e| e.at(target.id, "vp9.display"))?;
        self.advance(s, target, Some((display, purpose)), &mut cancelled, blocked)?
            .frame
            .ok_or_else(|| VideoIssue::Invalid("Missing VP9 display").at(target.id, "vp9.output"))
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

impl Vp9Decoder {
    fn advance(
        &mut self,
        s: &AnalysisSession,
        target: &MediaFrame,
        selection: Option<(Display, DecodePurpose)>,
        cancelled: &mut dyn FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<Output, VideoError> {
        let config = configuration(s, target.id).map_err(|e| e.at(target.id, "vp9.config"))?;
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
                if actions.peek().is_none() {
                    return Err("Missing VP9 picture actions".into());
                }
                while let Some(a) = actions.next() {
                    if let ActionKind::Unresolved(reason) = a.kind {
                        return Err(reason.into());
                    }
                    let (unit, raw) = payload(s, a)?;
                    let observe = display.is_some_and(|d| d.producer == a.id);
                    let read = state.decoder.decode_unit(
                        raw,
                        if observe { capture } else { Capture::Off },
                        stop,
                    )?;
                    let h = &read.header;
                    let color = read.frame.color;
                    if !matches!((h.profile, color.bit_depth), (0, 8) | (2, 10 | 12))
                        || (color.ss_x, color.ss_y) != (1, 1)
                    {
                        return Err(FORMAT.into());
                    }
                    if config.as_ref().is_some_and(|c| {
                        c.profile.as_u8() != h.profile || c.bit_depth.as_u8() != color.bit_depth
                    }) {
                        return Err("VP9 picture disagrees with the effective vpcC".into());
                    }
                    if read.shown() != a.display.is_some() {
                        return Err("VP9 display disagrees with the action index".into());
                    }
                    let repeated = h.show_existing_frame;
                    let picture = match (a.kind, repeated) {
                        (ActionKind::Reconstruct(picture), None) => {
                            let before = state.slots;
                            if display.is_none() && record.id == target.id {
                                let mut references = Vec::new();
                                for (i, slot) in before.iter().enumerate() {
                                    if read.used_slots & (1 << i) != 0 {
                                        let id = slot.ok_or("Missing VP9 prediction source")?;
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
                            for (i, slot) in state.slots.iter_mut().enumerate() {
                                if h.refresh_frame_flags & (1 << i) != 0 {
                                    *slot = Some(picture)
                                }
                            }
                            if let Some(inspection) = read.inspection {
                                observation = Some(Map {
                                    picture,
                                    unit,
                                    before,
                                    after: state.slots,
                                    redisplay: None,
                                    header: read.header,
                                    frame: read.frame.clone(),
                                    inspection,
                                });
                            }
                            picture
                        }
                        (ActionKind::ShowExisting { slot }, Some(decoded)) if decoded == slot => {
                            state.slots[slot as usize]
                                .ok_or("VP9 redisplay refers to an empty slot")?
                        }
                        _ => {
                            return Err("VP9 reconstruction disagrees with the action index".into());
                        }
                    };
                    if let Some(d) = display.filter(|d| d.trigger == a.id) {
                        if picture != d.picture
                            || (capture != Capture::Off
                                && !observation.as_ref().is_some_and(|m| {
                                    m.picture == picture && Arc::ptr_eq(&m.frame, &read.frame)
                                }))
                        {
                            return Err("VP9 display and reconstruction identities differ".into());
                        }
                        if let Some(m) = observation.as_mut() {
                            m.redisplay = repeated;
                        }
                        output.frame = Some(preview(
                            record,
                            &read.frame,
                            config.as_ref(),
                            observation.take(),
                        ));
                        return Ok(actions.peek().is_none());
                    }
                }
                Ok(true)
            },
        )?;
        Ok(output)
    }
}

fn preview(
    record: &MediaFrame,
    frame: &Frame,
    config: Option<&VpCodecConfigurationRecord>,
    map: Option<Map>,
) -> DecodedVideoFrame {
    let color = frame.color;
    let plane = |p: usize| {
        let p = &frame.planes[p];
        let mut out = Vec::with_capacity(p.width * p.height);
        for row in p.data.chunks_exact(p.stride).take(p.height) {
            out.extend(
                row[..p.width]
                    .iter()
                    .map(|v| (v >> (color.bit_depth - 8)) as u8),
            );
        }
        out
    };
    let matrix = match color.color_space {
        2 => 1,
        5 => 9,
        4 => 7,
        0 => config.map_or(2, |c| c.matrix_coefficients.as_u8()),
        _ => 6,
    };
    DecodedVideoFrame {
        blocks: map.map(BlockMap::new),
        block_error: None,
        source_bit_depth: color.bit_depth,
        matrix: YuvMatrix::from_cicp(
            matrix,
            config.map_or(color.full_range, |c| c.video_full_range_flag),
        ),
        width: frame.width as u32,
        height: frame.height as u32,
        y_plane: plane(0),
        u_plane: plane(1),
        v_plane: plane(2),
        pts_ms: record.pts_ms,
        label: format!("{} (VP9)", record.summary),
    }
}
