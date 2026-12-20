//! VP8 playback. The track owns decode order. Reference slots are updated
//! even for pictures which do not emit a display event.
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, SubUnitId,
    presentation::{ActionKind, PictureId},
};
use analyzer_playback::regions::{PictureUse, PictureUses};
use analyzer_playback::{BlockMap, DecodedVideoFrame, VideoError, frame::YuvMatrix};
use vp8_decoder::Picture;

use crate::{
    errors::VideoIssue,
    replay::{Replay, Seek, start},
    video::{DecodePurpose, PictureDecoder},
};

mod blocks;
use blocks::Observation;

// The upstream decoder does not expose macroblock decisions. Share its
// tables, transforms, predictors and loop filters. The instrumented driver
// and boolean reader are tied to the exact workspace dependency version.
#[path = "../vendor/vp8-decoder/driver.rs"]
mod driver;
#[path = "../vendor/vp8-decoder/residual.rs"]
mod inverse;

#[derive(Default)]
pub(crate) struct Vp8Decoder {
    replay: Option<Box<Replay<driver::Decoder>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Origin {
    record: FrameId,
    picture: PictureId,
    unit: SubUnitId,
    key: bool,
    shown: bool,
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
            bounded: matches!(
                request,
                Request::References | Request::Display(DecodePurpose::Analysis)
            ),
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
        decoder: &mut driver::Decoder,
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
        let mut observation = match selected {
            Some(Request::References) => Some(Observation::new(origin, false)),
            Some(Request::Display(purpose))
                if origin.shown && purpose != DecodePurpose::Thumbnail =>
            {
                Some(Observation::new(
                    origin,
                    matches!(purpose, DecodePurpose::Preview(_)),
                ))
            }
            _ => None,
        };
        let output = decoder.decode(&bytes, origin, &mut observation, cancelled)?;
        if selected == Some(Request::References) {
            let map = observation.ok_or("Missing VP8 reference evidence")?;
            return Ok(Output {
                display: None,
                usage: Some(map.usage()?),
            });
        }
        let display = match (output, selected) {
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
    observation: Option<Observation>,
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
        blocks: observation.map(|o| BlockMap::new(o.into_map(width, height))),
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
