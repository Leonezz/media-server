//! H.262 file replay. The input index owns sample/configuration identity,
//! Seek owns the replay window, and the codec owns both reference pictures.
mod inspect;
pub(super) use inspect::inspect_unit;

use analyzer_core::{AnalysisSession, FrameId, MediaFrame};
use analyzer_inputs::indexed_h262_sample;
use analyzer_playback::{
    ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError, PlaneLayout, VideoPlanes,
    reconstruction::Component,
};
use codec_mpeg_video::{
    VideoError,
    h262::{
        codes::ChromaFormat,
        decode::{DecodedFrame, Decoder, Plane},
    },
};

use crate::{
    errors::VideoIssue,
    prediction::Capture,
    replay::{Configuration, PictureTarget, Replay, ReplayGoal, ReplayPlan, Seek},
    video::{DecodePurpose, PictureDecoder},
};

#[derive(Default)]
pub(super) struct Mpeg2Decoder {
    replay: Option<Box<Replay<Option<Decoder>>>>,
}

fn issue(error: VideoError) -> VideoIssue {
    match error {
        VideoError::Cancelled => VideoIssue::Cancelled,
        other => other.into(),
    }
}

impl PictureDecoder for Mpeg2Decoder {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        indexed_h262_sample(s, id).is_some_and(|input| input.replay_anchor().is_some())
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let display = PictureTarget::display(session, target.id, purpose)
            .map_err(|e| e.at(target.id, "mpeg2.select"))?;
        if display.record != target.id {
            return Err(
                VideoIssue::Invalid("H.262 display belongs to another record")
                    .at(target.id, "mpeg2.select"),
            );
        }
        let anchor = indexed_h262_sample(session, target.id)
            .and_then(|input| input.replay_anchor())
            .ok_or_else(|| {
                VideoIssue::from(VideoError::Missing {
                    syntax: "intra picture in this sequence",
                })
                .at(target.id, "mpeg2.select")
            })?;
        let mut selected = None;
        Seek {
            session,
            target,
            observe_from: target.id,
            goal: ReplayGoal::Picture(purpose),
        }
        .run_from(
            ReplayPlan {
                configuration: Configuration::Fixed,
                anchor: Some(anchor),
                fork: None,
            },
            &mut self.replay,
            cancelled,
            blocked,
            |cursor, frame, stop| {
                let input = indexed_h262_sample(session, frame.id)
                    .ok_or("Missing H.262 sample boundary")?;
                let raw = session.source.slice_bytes(frame.payload_range.clone())?;
                // A dropped container sample may leave no record in the
                // replay window. Without an incoming sequence even identical
                // in-band headers must start with empty reference planes.
                let decoder = match input.configuration() {
                    Some(config) => {
                        cursor.get_or_insert_with(|| Decoder::from_configuration(config.clone()))
                    }
                    None => cursor.insert(Decoder::default()),
                };
                if frame.id == target.id {
                    let picture = decoder.decode(raw, &mut *stop).map_err(issue)?;
                    selected = Some(present(&picture, target, stop)?);
                } else {
                    decoder.advance_references(raw, stop).map_err(issue)?;
                }
                Ok(true)
            },
        )?;
        selected.ok_or_else(|| {
            VideoIssue::Invalid("Missing H.262 picture").at(target.id, "mpeg2.output")
        })
    }
}

fn present(
    picture: &DecodedFrame,
    target: &MediaFrame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    let sequence = picture.sequence();
    let (w, h) = sequence.dimensions();
    let (width, height) = (u32::from(w), u32::from(h));
    let layout = match sequence.extension().chroma_format {
        ChromaFormat::Yuv420 => PlaneLayout::Yuv420,
        ChromaFormat::Yuv422 => PlaneLayout::Yuv422,
        ChromaFormat::Yuv444 => PlaneLayout::Yuv444,
        ChromaFormat::Reserved(_) => return Err("Reserved H.262 chroma format".into()),
    };
    let mut planes = VideoPlanes::try_from_rows(
        (width, height),
        layout,
        8,
        |c| {
            picture.visible_rows(match c {
                Component::Y => Plane::Luma,
                Component::Cb => Plane::Cb,
                Component::Cr => Plane::Cr,
            })
        },
        cancelled,
    )?;
    // A single visible chroma row has no second row to interleave.
    // Both visible luma lines, when present, address its only sample row.
    if layout == PlaneLayout::Yuv420
        && height.div_ceil(2) > 1
        && !picture.first_picture().coding.chroma_420_type
    {
        planes = planes.with_interleaved_chroma()?;
    }
    let signal = analyzer_inputs::h262_signal(picture.display().and_then(|d| d.colour));
    Ok(DecodedVideoFrame {
        blocks: None,
        block_error: None,
        picture_hash: None,
        planes,
        color: ColorConversion::new(signal, DefaultMatrix::Bt601),
        pts_ms: target.pts_ms,
        label: format!("{} (MPEG-2 Video, 8-bit)", target.summary),
    })
}
