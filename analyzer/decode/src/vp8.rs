//! VP8 playback. The track owns decode order. Reference slots are updated
//! even for pictures which do not emit a display event.
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, SubUnitId,
    presentation::{ActionKind, PictureId},
};
use analyzer_playback::regions::{PictureUse, PictureUses};
use analyzer_playback::{BlockMap, DecodedVideoFrame, VideoError, frame::YuvMatrix};
use codec_vp8::decode::{CaptureMode, Decoder, Picture, inspect::Capture};

use crate::{
    errors::VideoIssue,
    replay::{Replay, ReplayGoal, Seek, start},
    video::{DecodePurpose, PictureDecoder},
};

mod blocks;
use blocks::Observation;

#[derive(Default)]
pub(crate) struct Vp8Decoder {
    replay: Option<Box<Replay<Decoder<Origin>>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Origin {
    record: FrameId,
    picture: PictureId,
    unit: SubUnitId,
    key: bool,
    shown: bool,
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &analyzer_core::SubUnit,
    focus: Option<usize>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<analyzer_core::InspectView, VideoError> {
    crate::replay::inspect_unit::<Decoder<()>>(
        session,
        unit,
        focus,
        cancelled,
        |decoder, _, input, stop| {
            input.read::<codec_vp8::decode::Decoded<'_, ()>, _, _>(
                codec_vp8::decode::FrameRequest {
                    decoder,
                    origin: (),
                    capture: CaptureMode::None,
                    cancelled: stop,
                },
            )
        },
    )
}

impl PictureDecoder for Vp8Decoder {
    fn supports_thumbnail(&self, session: &AnalysisSession, id: FrameId) -> bool {
        session.presentation().has_display(id) == Some(true)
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
    ) -> Result<DecodedVideoFrame, VideoError> {
        let output = self.advance(
            session,
            target,
            Request::Display(purpose),
            cancelled,
            blocked,
        )?;
        output.display.ok_or_else(|| {
            VideoIssue::Invalid("Invisible VP8 picture updates references only")
                .at(target.id, "vp8.output")
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Display(DecodePurpose),
    References,
}

#[derive(Default)]
struct Output {
    display: Option<DecodedVideoFrame>,
    usage: Option<PictureUse>,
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
        let usage = result.usage.ok_or_else(|| {
            VideoIssue::Invalid("Missing VP8 reference evidence").at(id, "vp8.scan")
        })?;
        Ok(vec![usage])
    }

    fn advance(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        request: Request,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<Output, VideoError> {
        let seek = Seek {
            session,
            target,
            observe_from: target.id,
            goal: ReplayGoal::Picture(match request {
                Request::Display(purpose) => purpose,
                Request::References => DecodePurpose::Analysis,
            }),
        };
        let mut output = Output::default();
        seek.run(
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
        decoder: &mut Decoder<Origin>,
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
        let origin = Origin {
            record: id,
            picture,
            unit: unit.id,
            key: record.kind == FrameKind::VideoKey,
            shown: action.display.is_some(),
        };
        let bytes = s.source.slice_bytes(unit.byte_range.clone())?;
        let capture = match selected {
            Some(Request::References) => CaptureMode::Blocks,
            Some(Request::Display(DecodePurpose::Preview(_))) if origin.shown => {
                CaptureMode::Samples
            }
            Some(Request::Display(purpose))
                if origin.shown && purpose != DecodePurpose::Thumbnail =>
            {
                CaptureMode::Blocks
            }
            _ => CaptureMode::None,
        };
        let decoded = decoder.decode(bytes, origin, capture, cancelled)?;
        if decoded.header.is_keyframe() != origin.key || decoded.header.show_frame != origin.shown {
            return Err("Inconsistent VP8 presentation index".into());
        }
        let observation = decoded.capture;
        if selected == Some(Request::References) {
            let map = observation.ok_or("Missing VP8 reference evidence")?;
            return Ok(Output {
                display: None,
                usage: Some(Observation::usage(&map)?),
            });
        }
        let display = match (decoded.picture, selected) {
            (Some(picture), Some(Request::Display(_))) => {
                Some(display(record, picture, observation))
            }
            _ => None,
        };
        Ok(Output {
            display,
            usage: None,
        })
    }
}

fn display(
    record: &MediaFrame,
    picture: Picture<'_>,
    observation: Option<Capture<Origin>>,
) -> DecodedVideoFrame {
    fn plane(src: &[u8], stride: usize, width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(width as usize * height as usize);
        for row in src.chunks_exact(stride).take(height as usize) {
            out.extend_from_slice(&row[..width as usize]);
        }
        out
    }
    let (width, height) = (picture.width, picture.height);
    let (cw, ch) = (picture.chroma_width(), picture.chroma_height());
    DecodedVideoFrame {
        blocks: observation.map(|o| BlockMap::new(Observation::new(o, width, height))),
        block_error: None,
        source_bit_depth: 8,
        matrix: YuvMatrix::Bt601,
        width,
        height,
        y_plane: plane(picture.y, picture.y_stride, width, height),
        u_plane: plane(picture.u, picture.uv_stride, cw, ch),
        v_plane: plane(picture.v, picture.uv_stride, cw, ch),
        pts_ms: record.pts_ms,
        label: format!("{} (VP8)", record.summary),
    }
}
