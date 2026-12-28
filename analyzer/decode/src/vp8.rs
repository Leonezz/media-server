//! VP8 playback. The track owns decode order. Reference slots are updated
//! even for pictures which do not emit a display event.
use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, FrameId, MediaFrame,
    presentation::{ActionKind, PictureId},
};
use analyzer_playback::{
    BlockMap, ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError, VideoPlanes,
};
use analyzer_playback::{
    PredictionError,
    dependencies::Point,
    reconstruction::Component as Channel,
    regions::{PictureUse, PictureUses, ProducerCapture, RegionProbe, SampleEvidence},
};
use codec_vp8::decode::{CaptureMode, Component, Decoded, Decoder, FrameRequest, Picture};
use wire_codec::WireDecodeWith;

use crate::{
    errors::VideoIssue,
    replay::{PictureTarget, Replay, ReplayGoal, Seek, start},
    video::{DecodePurpose, PictureDecoder},
    vpx,
};

mod blocks;
use blocks::Observation;

type Streams = vpx::Streams<Decoder<PictureId>, Decoder<()>>;

#[derive(Default)]
pub(crate) struct Vp8Decoder {
    replay: Option<Box<Replay<Streams>>>,
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &analyzer_core::SubUnit,
    focus: Option<wire_codec::InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<analyzer_core::InspectView, FrameError> {
    if unit.kind != analyzer_inputs::units::VP8_FRAME {
        return Err(
            VideoIssue::Invalid("Expected an indexed VP8 frame").at(unit.frame_id, "vp8.inspect")
        );
    }
    crate::replay::inspect_unit::<Decoder<()>>(
        session,
        unit,
        focus,
        cancelled,
        |decoder, _, input, stop| {
            input.read::<Decoded<()>, _, _>(FrameRequest {
                decoder,
                origin: (),
                capture: CaptureMode::None,
                cancelled: stop,
            })
        },
    )
}

impl PictureDecoder for Vp8Decoder {
    fn supports_thumbnail(&self, session: &AnalysisSession, id: FrameId) -> bool {
        vpx::available(session, id)
            && session.presentation().has_display(id) == Some(true)
            && start(session, id).is_some()
            && session
                .frame(id)
                .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
    }

    fn scan_pictures(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<PictureUses> {
        Some(self.scan(s, id, cancelled))
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut crate::prediction::Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        if matches!(purpose, DecodePurpose::Preview(Some(_))) {
            PictureTarget::display(session, target.id, purpose)
                .map_err(|e| e.at(target.id, "vp8.select"))?;
        }
        let output = self.advance(
            session,
            target,
            Request::Display(purpose),
            cancelled,
            blocked,
        )?;
        match output {
            Output::Display(frame) => Ok(frame),
            _ => Err(
                VideoIssue::Invalid("Invisible VP8 picture updates references only")
                    .at(target.id, "vp8.output"),
            ),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Display(DecodePurpose),
    References,
    Point(Point),
    Producer(ProducerCapture),
}

enum Output {
    None,
    Display(DecodedVideoFrame),
    Usage(PictureUse),
    Producer(BlockMap),
    Point(Arc<Picture>, Box<Observation>),
}

impl Vp8Decoder {
    fn scan(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> PictureUses {
        let target = s
            .frame(id)
            .ok_or_else(|| VideoIssue::Invalid("Missing VP8 record").at(id, "vp8.scan"))?;
        let result = self.advance(s, target, Request::References, cancelled, &mut None)?;
        match result {
            Output::Usage(usage) => Ok(vec![usage]),
            _ => Err(VideoIssue::Invalid("Missing VP8 reference evidence").at(id, "vp8.scan")),
        }
    }

    fn advance(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        request: Request,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<Output, FrameError> {
        let seek = Seek {
            session,
            target,
            observe_from: target.id,
            goal: ReplayGoal::Picture(match request {
                Request::References | Request::Point(..) | Request::Producer(_) => {
                    DecodePurpose::Analysis
                }
                Request::Display(purpose) => purpose,
            }),
        };
        let mut output = Output::None;
        let plan = vpx::plan(
            &seek,
            self.replay.as_deref(),
            blocked,
            &mut cancelled,
            |bytes| {
                let header = codec_vp8::frame::Vp8FrameHeader::inspect(&bytes)
                    .map_err(codec_vp8::decode::DecodeError::from)?;
                Ok(header.is_keyframe())
            },
        )?;
        seek.run_from(
            plan,
            &mut self.replay,
            cancelled,
            blocked,
            |decoder, record, stop| {
                let selected = (record.id == target.id).then_some(request);
                output = Self::push(decoder, session, record, selected, stop)?;
                Ok(true)
            },
        )?;
        Ok(output)
    }

    fn push(
        streams: &mut Streams,
        s: &AnalysisSession,
        record: &MediaFrame,
        selected: Option<Request>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Output, VideoIssue> {
        let id = record.id;
        let graph = s.presentation();
        let mut actions = graph.actions_for_record(id);
        let action = actions.next().ok_or("Missing VP8 reconstruction")?;
        let (ActionKind::Reconstruct(picture), [unit], None) =
            (action.kind, action.units.as_slice(), actions.next())
        else {
            return Err("Unresolved VP8 picture".into());
        };
        let unit = s
            .sub_unit(*unit)
            .filter(|u| u.kind == analyzer_inputs::units::VP8_FRAME && u.frame_id == id)
            .ok_or("Missing VP8 payload")?;
        let capture = match selected {
            Some(Request::Display(DecodePurpose::Preview(_))) if action.display.is_some() => {
                CaptureMode::Samples
            }
            Some(Request::Display(DecodePurpose::Analysis)) if action.display.is_some() => {
                CaptureMode::Blocks
            }
            Some(Request::Point((x, y))) if action.display.is_some() => CaptureMode::Point(x, y),
            Some(Request::Producer(ProducerCapture::Samples)) => CaptureMode::Samples,
            Some(Request::Producer(ProducerCapture::Point { component, at })) => {
                let (x, y) = analyzer_playback::PlaneLayout::Yuv420
                    .sampling(component)
                    .ok_or("Missing VP8 component")?;
                CaptureMode::Point(
                    at.0.checked_mul(1 << x).ok_or("VP8 column overflow")?,
                    at.1.checked_mul(1 << y).ok_or("VP8 row overflow")?,
                )
            }
            _ => CaptureMode::None,
        };
        let bytes = s.source.slice_bytes(unit.byte_range.clone())?;
        let decoded = Decoded::decode_with_exact(
            bytes,
            FrameRequest {
                decoder: &mut streams.color,
                origin: picture,
                capture,
                cancelled,
            },
        )?;
        let alpha = streams
            .alpha(s, id, |decoder, bytes| {
                let opacity = Decoded::decode_with_exact(
                    bytes,
                    FrameRequest {
                        decoder,
                        origin: (),
                        capture: CaptureMode::None,
                        cancelled,
                    },
                )?;
                match (&decoded.picture, &opacity.picture) {
                    (None, None) => {}
                    (Some(color), Some(alpha))
                        if color.width == alpha.width && color.height == alpha.height => {}
                    (Some(_), Some(_)) => {
                        return Err("VP8 alpha dimensions disagree with the color picture".into());
                    }
                    _ => return Err("VP8 alpha visibility disagrees with the color picture".into()),
                }
                Ok(opacity.picture)
            })?
            .flatten();
        if selected == Some(Request::References) {
            let mut references = Vec::new();
            for (previous, used) in decoded
                .references
                .prior
                .into_iter()
                .zip(decoded.references.used)
            {
                if used {
                    let id = previous.ok_or("Missing VP8 prediction reference")?;
                    if !references.contains(&id) {
                        references.push(id);
                    }
                }
            }
            return Ok(Output::Usage(PictureUse {
                picture,
                references,
            }));
        }
        let observation = decoded.inspection.map(|inspection| Observation {
            source_id: s.source_id,
            revision: s.revision,
            unit: unit.id,
            trigger: action
                .display
                .filter(|_| !matches!(selected, Some(Request::Producer(_))))
                .map(|_| action.id),
            picture,
            references: decoded.references,
            inspection,
        });
        if matches!(selected, Some(Request::Producer(_))) {
            return Ok(Output::Producer(BlockMap::new(
                observation.ok_or("Missing VP8 producer observation")?,
            )));
        }
        let (Some(pixels), Some(request), Some(_)) = (decoded.picture, selected, action.display)
        else {
            return Ok(Output::None);
        };
        if matches!(request, Request::Point(_)) {
            let point = observation.ok_or("Missing selected VP8 sample")?;
            return Ok(Output::Point(pixels, Box::new(point)));
        }
        Ok(Output::Display(display(
            record,
            &pixels,
            alpha.as_deref(),
            observation,
            cancelled,
        )?))
    }
}

fn display(
    record: &MediaFrame,
    picture: &Picture,
    alpha: Option<&Picture>,
    observation: Option<Observation>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    let planes = VideoPlanes::try_from_rows(
        (picture.width, picture.height),
        analyzer_playback::PlaneLayout::Yuv420,
        8,
        |c| picture.visible([Component::Y, Component::U, Component::V][c as usize]),
        &mut *cancelled,
    )?;
    let planes = match alpha {
        Some(a) => vpx::attach(planes, a.visible(Component::Y), cancelled)?,
        None => planes,
    };
    Ok(DecodedVideoFrame {
        planes,
        blocks: observation.map(BlockMap::new),
        block_error: None,
        picture_hash: None,
        color: ColorConversion::new(Default::default(), DefaultMatrix::Bt601),
        pts_ms: record.pts_ms,
        label: format!("{} (VP8)", record.summary),
    })
}

// A point lookup always uses an isolated, bounded cursor. The preview
// retains no decoder or task, and a failed replay cannot advance playback.
fn replay_producer(
    session: &AnalysisSession,
    picture: PictureId,
    request: ProducerCapture,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<BlockMap, PredictionError> {
    let (record, _) = crate::replay::region::producer(session, picture)?;
    let output = Vp8Decoder::default().advance(
        session,
        record,
        Request::Producer(request),
        cancelled,
        &mut None,
    )?;
    match output {
        Output::Producer(map)
            if map
                .native::<Observation>()
                .is_some_and(|probe| probe.picture == picture) =>
        {
            Ok(map)
        }
        _ => Err("Missing VP8 producer".into()),
    }
}

fn replay_point(
    session: &AnalysisSession,
    frame: FrameId,
    expected: &DecodedVideoFrame,
    point: Point,
    component: Channel,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<SampleEvidence, PredictionError> {
    let target = session.frame(frame).ok_or("Missing VP8 picture")?;
    let map = expected
        .blocks
        .as_ref()
        .and_then(|v| v.native::<Observation>())
        .ok_or("Missing VP8 block evidence")?;
    let (x, y) = point;
    let block = map
        .inspection
        .block_at(x, y)
        .ok_or("Point outside the VP8 picture")?;
    if map.source_id != session.source_id
        || (map.revision != session.revision && !session.extends_revision(map.revision))
        || session
            .sub_unit(map.unit)
            .is_none_or(|u| u.frame_id != frame)
        || target.is_corrupted
        || target.is_error_propagated
        || expected.block_error.is_some()
        || expected.pts_ms != target.pts_ms
        || expected.layout() != analyzer_playback::PlaneLayout::Yuv420
        || expected.source_bit_depth() != 8
        || (expected.width(), expected.height()) != map.inspection.visible_size()
    {
        return Err("Stale or damaged VP8 preview".into());
    }
    let output = Vp8Decoder::default().advance(
        session,
        target,
        Request::Point(point),
        &mut *cancelled,
        &mut None,
    )?;
    let Output::Point(pixels, sample) = output else {
        return Err("Missing VP8 point reconstruction".into());
    };
    if (pixels.width, pixels.height) != (expected.width(), expected.height())
        || sample.picture != map.picture
        || sample.unit != map.unit
        || sample.references != map.references
        || sample.inspection.block_at(x, y) != Some(block)
        || sample.inspection.version != map.inspection.version
        || sample.inspection.simple != map.inspection.simple
        || sample.inspection.sharpness != map.inspection.sharpness
    {
        return Err("VP8 point replay disagrees with the displayed block".into());
    }
    let planes = expected.planes.as_u8().ok_or("Invalid VP8 sample depth")?;
    for (c, plane) in [Component::Y, Component::U, Component::V]
        .into_iter()
        .zip(planes)
    {
        let mut rows = plane.as_slice();
        for (index, row) in pixels.visible(c).enumerate() {
            if index.is_multiple_of(32) && cancelled() {
                return Err(PredictionError::Cancelled);
            }
            rows = rows
                .strip_prefix(row)
                .ok_or("VP8 point replay disagrees with the displayed picture")?;
        }
        if !rows.is_empty() {
            return Err("Unexpected VP8 preview plane length".into());
        }
    }
    let evidence = sample.sample(point, component)?;
    if cancelled() {
        return Err(PredictionError::Cancelled);
    }
    Ok(evidence)
}
