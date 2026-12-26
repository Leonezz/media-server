//! VP9 units are already split and indexed by the input provider. Replay
//! them in decode order. A redisplay has timing but owns no reconstruction.
use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, FrameId, MediaFrame, SubUnitId,
    presentation::{ActionKind, DecodeAction, DecodeActionId, PictureId},
};
use analyzer_playback::{
    BlockMap, ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError, PlaneLayout,
    VideoPlanes,
    dependencies::Point,
    reconstruction::Component,
    regions::{PictureUse, PictureUses, ProducerCapture},
};
use codec_vp9::{
    config::{VpCodec, VpCodecConfigurationRecord},
    decode::{
        Capture, Decoded, Decoder, Frame, FrameRequest, Inspection, ParsedFrame, SyntaxReader,
        SyntaxRequest,
    },
    header::{
        Vp9ColorConfig, Vp9ColorSpace, Vp9Frame, Vp9FrameHeader, Vp9FrameHeaderKind, Vp9Restart,
    },
    superframe::split_superframe,
};
use wire_codec::{WireDecode, WireDecodeWith};

use crate::{
    errors::VideoIssue,
    replay::{
        PictureTarget, Replay, ReplayGoal, Seek,
        region::{PointReplay, Selection, Source},
        start,
    },
    video::{DecodePurpose, PictureDecoder},
    vpx,
};

mod blocks;

type Streams = vpx::Streams<Decoder<PictureId>, Decoder<()>>;

#[derive(Default)]
pub(crate) struct Vp9Decoder {
    replay: Option<Box<Replay<Streams>>>,
}

type Slots = [Option<PictureId>; 8];

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &analyzer_core::SubUnit,
    focus: Option<wire_codec::InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<analyzer_core::InspectView, FrameError> {
    if unit.kind != analyzer_inputs::units::VP9_FRAME {
        return Err(
            VideoIssue::Invalid("Expected an indexed VP9 frame").at(unit.frame_id, "vp9.inspect")
        );
    }
    crate::replay::inspect_unit::<SyntaxReader>(
        session,
        unit,
        focus,
        cancelled,
        |reader, _, input, stop| {
            input.read::<ParsedFrame, _, _>(SyntaxRequest {
                reader,
                cancelled: stop,
            })
        },
    )
}

struct Map {
    source: Source,
    unit: SubUnitId,
    before: Slots,
    after: Slots,
    redisplay: Option<u8>,
    header: Vp9FrameHeader,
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
    Ok(Some(VpCodecConfigurationRecord::decode_vpcc_flexible(
        &bytes,
        VpCodec::Vp9,
    )?))
}

fn matches_config(
    config: Option<&VpCodecConfigurationRecord>,
    header: &Vp9FrameHeader,
    color: Vp9ColorConfig,
) -> bool {
    config.is_none_or(|c| {
        c.profile.as_u8() == header.profile.as_u8()
            && c.bit_depth == color.bit_depth
            && color.matches_vpcc_sampling(c.chroma_subsampling)
    })
}

fn plane_layout(color: Vp9ColorConfig) -> PlaneLayout {
    PlaneLayout::from_subsampling(false, color.subsampling_x, color.subsampling_y)
}

impl PictureDecoder for Vp9Decoder {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        let (Some(restart), Ok(config)) = (start(s, id), configuration(s, id)) else {
            return false;
        };
        if !vpx::available(s, id)
            || !s
                .frame(id)
                .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
            || PictureTarget::display(s, id, DecodePurpose::Thumbnail).is_err()
        {
            return false;
        }
        s.presentation()
            .actions_for_record(restart)
            .find(|a| matches!(a.kind, ActionKind::Reconstruct(_)))
            .and_then(|a| payload(s, a).ok())
            .and_then(|(_, raw)| Vp9FrameHeader::inspect(&raw).ok())
            .is_some_and(|h| {
                h.intra_info()
                    .is_some_and(|info| matches_config(config.as_ref(), &h, info.color_config))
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
    ) -> Result<DecodedVideoFrame, FrameError> {
        let capture = match purpose {
            DecodePurpose::Thumbnail => Capture::Off,
            DecodePurpose::Preview(_) => Capture::Samples,
            DecodePurpose::Analysis => Capture::Map,
        };
        let selected = PictureTarget::display(s, target.id, purpose)
            .map_err(|e| e.at(target.id, "vp9.display"))?;
        self.advance(
            s,
            target,
            Some(Selection {
                selected,
                purpose,
                capture,
            }),
            &mut cancelled,
            blocked,
        )?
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
    reconstruction: Option<analyzer_playback::BlockMap>,
}

impl Vp9Decoder {
    fn advance(
        &mut self,
        s: &AnalysisSession,
        target: &MediaFrame,
        selection: Option<Selection<Capture>>,
        cancelled: &mut dyn FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<Output, FrameError> {
        let config = configuration(s, target.id).map_err(|e| e.at(target.id, "vp9.config"))?;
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
        let plan = vpx::plan(&seek, self.replay.as_deref(), blocked, cancelled, |bytes| {
            let first = split_superframe(bytes)
                .map_err(codec_vp9::decode::DecodeError::from)?
                .into_iter()
                .next()
                .ok_or("Empty VP9 alpha superframe")?;
            let frame =
                Vp9Frame::decode_exact(first).map_err(codec_vp9::decode::DecodeError::from)?;
            Ok(frame.restart == Vp9Restart::Independent)
        })?;
        seek.run_from(
            plan,
            &mut self.replay,
            cancelled,
            blocked,
            |streams, record, stop| {
                let graph = s.presentation();
                let mut alpha = alpha_displays(
                    streams,
                    s,
                    record.id,
                    selected.and_then(|d| d.trigger),
                    stop,
                )?;
                let decoder = &mut streams.color;
                let mut actions = graph
                    .actions_for_record(record.id)
                    .filter(|a| !matches!(a.kind, ActionKind::Configure(_)))
                    .peekable();
                if actions.peek().is_none() {
                    return Err("Missing VP9 picture actions".into());
                }
                while let Some(a) = actions.next() {
                    let origin = match a.kind {
                        ActionKind::Reconstruct(picture) => picture,
                        ActionKind::ShowExisting { slot } => decoder
                            .origin(slot)
                            .copied()
                            .ok_or(codec_vp9::decode::DecodeError::MissingReference(slot))?,
                        ActionKind::Unresolved(reason) => return Err(reason.into()),
                        ActionKind::Configure(_) => unreachable!("filtered configuration"),
                    };
                    let (unit, raw) = payload(s, a)?;
                    let observe = selected.is_some_and(|d| d.producer == a.id);
                    let read = Decoded::decode_with_exact(
                        raw,
                        FrameRequest {
                            decoder,
                            origin,
                            capture: if observe { capture } else { Capture::Off },
                            cancelled: stop,
                        },
                    )?;
                    let h = &read.header;
                    if !matches_config(config.as_ref(), h, read.frame.color) {
                        return Err("VP9 picture disagrees with the effective vpcC".into());
                    }
                    if h.shown() != a.display.is_some() {
                        return Err("VP9 display disagrees with the action index".into());
                    }
                    if let Some(opacity) = &mut alpha
                        && h.shown()
                        && opacity.sizes.next() != Some((read.frame.width, read.frame.height))
                    {
                        return Err(VideoIssue::Invalid(
                            "VP9 alpha dimensions disagree with the color picture",
                        )
                        .alpha());
                    }
                    let repeated = match h.kind {
                        Vp9FrameHeaderKind::ShowExistingFrame {
                            frame_to_show_map_idx,
                        } => Some(frame_to_show_map_idx),
                        _ => None,
                    };
                    match (a.kind, repeated) {
                        (ActionKind::Reconstruct(picture), None) => {
                            let before = read.before;
                            if selected.is_none() && record.id == target.id {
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
                            if let (Some(inspection), Some(selected)) = (read.inspection, selected)
                            {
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
                                    unit,
                                    before,
                                    after: read.after,
                                    redisplay: None,
                                    header: read.header,
                                    frame: read.frame.clone(),
                                    inspection,
                                });
                            }
                        }
                        (ActionKind::ShowExisting { slot }, Some(decoded)) if decoded == slot => {}
                        _ => {
                            return Err("VP9 reconstruction disagrees with the action index".into());
                        }
                    };
                    if observe && selected.is_some_and(|target| target.trigger.is_none()) {
                        output.reconstruction =
                            observation.take().map(analyzer_playback::BlockMap::new);
                        return Ok(actions.peek().is_none());
                    }
                    if let Some(d) = selected.filter(|d| d.trigger == Some(a.id)) {
                        if origin != d.picture
                            || (capture != Capture::Off
                                && !observation.as_ref().is_some_and(|m| {
                                    m.source.selected.picture == origin
                                        && Arc::ptr_eq(&m.frame, &read.frame)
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
                            alpha.as_ref().map(AlphaDisplays::selected).transpose()?,
                            config.as_ref(),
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
            x: x as usize,
            y: y as usize,
        },
    };
    let selection = Selection {
        selected,
        purpose: DecodePurpose::Analysis,
        capture,
    };
    Vp9Decoder::default()
        .advance(session, record, Some(selection), cancelled, &mut None)?
        .reconstruction
        .ok_or_else(|| "Missing VP9 producer observation".into())
}

impl PointReplay for Map {
    fn source(&self) -> Source {
        self.source
    }

    fn same_reconstruction(&self, other: &Self) -> bool {
        self.unit == other.unit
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
                x: x as usize,
                y: y as usize,
            },
        };
        Vp9Decoder::default()
            .advance(session, target, Some(selection), cancelled, &mut None)?
            .frame
            .ok_or_else(|| {
                VideoIssue::Invalid("Missing VP9 point reconstruction").at(target.id, "vp9.point")
            })
    }
}

struct AlphaDisplays {
    sizes: std::vec::IntoIter<(usize, usize)>,
    selected: Option<Arc<Frame>>,
}

impl AlphaDisplays {
    fn selected(&self) -> Result<&Frame, VideoIssue> {
        self.selected
            .as_deref()
            .ok_or_else(|| VideoIssue::Invalid("Missing selected VP9 alpha display").alpha())
    }
}

/// Pair visible outputs by their ordinal in this block. The alpha encoder
/// chooses its own hidden frames and slots, including show-existing triggers.
/// Only the selected surface survives the packet, even for a superframe.
fn alpha_displays(
    streams: &mut Streams,
    s: &AnalysisSession,
    id: FrameId,
    trigger: Option<DecodeActionId>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Option<AlphaDisplays>, VideoIssue> {
    streams.alpha(s, id, |decoder, bytes| {
        let mut displays = s
            .presentation()
            .actions_for_record(id)
            .filter(|a| a.display.is_some());
        let mut selected = None;
        let mut sizes = Vec::new();
        for raw in split_superframe(bytes).map_err(codec_vp9::decode::DecodeError::from)? {
            let read = Decoded::decode_with_exact(
                raw,
                FrameRequest {
                    decoder,
                    origin: (),
                    capture: Capture::Off,
                    cancelled: stop,
                },
            )?;
            if read.frame.color.bit_depth.as_u8() != 8
                || read.frame.color.color_space == Vp9ColorSpace::Srgb
            {
                return Err("VP9 alpha requires an 8-bit luma plane".into());
            }
            if read.header.shown() {
                let action = displays.next().ok_or("Extra VP9 alpha display")?;
                sizes.push((read.frame.width, read.frame.height));
                if Some(action.id) == trigger {
                    selected = Some(read.frame);
                }
            }
        }
        if displays.next().is_some() {
            return Err("Missing VP9 alpha display".into());
        }
        Ok(AlphaDisplays {
            sizes: sizes.into_iter(),
            selected,
        })
    })
}

fn preview(
    record: &MediaFrame,
    frame: &Frame,
    alpha: Option<&Frame>,
    config: Option<&VpCodecConfigurationRecord>,
    map: Option<Map>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    let color = frame.color;
    let depth = color.bit_depth.as_u8();
    let signal = analyzer_inputs::vp9_signal(color, config);
    let planes = VideoPlanes::try_from_rows(
        (frame.width as u32, frame.height as u32),
        plane_layout(color),
        depth,
        |c| frame.planes[c as usize].visible(),
        &mut *cancelled,
    )?;
    let planes = match alpha {
        Some(a) => vpx::attach(planes, a.planes[0].visible(), cancelled)?,
        None => planes,
    };
    Ok(DecodedVideoFrame {
        planes,
        blocks: map.map(BlockMap::new),
        block_error: None,
        picture_hash: None,
        color: ColorConversion::new(signal, DefaultMatrix::Bt601),
        pts_ms: record.pts_ms,
        label: format!("{} (VP9)", record.summary),
    })
}
