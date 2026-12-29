//! File-only MPEG video replay. The index owns the sample boundary and
//! restart, Seek owns the replay window, and the codec owns reference images.
pub(super) mod h262;
pub(super) mod visual;

use analyzer_core::{AnalysisSession, FrameId, MediaFrame, VideoColor};
use analyzer_inputs::{indexed_h262_sample, indexed_visual_sample};
use analyzer_playback::{
    ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError, PlaneLayout, VideoPlanes,
    reconstruction::Component,
};
use codec_mpeg_video::{
    VideoError,
    h262::{
        codes::ChromaFormat,
        decode::{Decoder, Plane},
    },
    visual::decode::SampleDecoder,
};
use tokio_util::bytes::Bytes;
use wire_codec::{Graft, GraftError, NodeId, SyntaxTree};

use crate::{
    errors::VideoIssue,
    prediction::Capture,
    replay::{Configuration, PictureTarget, Replay, ReplayGoal, ReplayPlan, Seek},
    video::{DecodePurpose, PictureDecoder},
};

pub(super) type H262Decoder = FileDecoder<Decoder>;
pub(super) type VisualDecoder = FileDecoder<SampleDecoder>;

#[derive(Default)]
pub(super) struct FileDecoder<D> {
    replay: Option<Box<Replay<Option<D>>>>,
}

fn issue(error: VideoError) -> VideoIssue {
    match error {
        VideoError::Cancelled => VideoIssue::Cancelled,
        other => other.into(),
    }
}

// Replacing a header branch must not lose the original inspection if the
// combined projection exceeds either tree budget.
fn replace_branch(
    tree: &mut SyntaxTree,
    parent: NodeId,
    graft: Graft<'_>,
    reload: impl FnOnce() -> SyntaxTree,
) -> Result<(), VideoIssue> {
    tree.clear_children(parent)?;
    match tree.try_graft(parent, graft) {
        Ok(_) => {}
        Err(GraftError::Budget | GraftError::Depth) => {
            *tree = reload();
            tree.mark_output_budget_exhausted();
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

// Only the two native sample decoders know how to initialize a cold
// cursor or replay a reference without publishing an intermediate picture.
trait Stream: Default + Send {
    const SELECT: &'static str;
    const OUTPUT: &'static str;
    fn anchor(session: &AnalysisSession, id: FrameId) -> Option<FrameId>;
    fn replay(
        cursor: &mut Option<Self>,
        session: &AnalysisSession,
        frame: &MediaFrame,
        raw: Bytes,
        selected: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<DecodedVideoFrame>, VideoIssue>;
}

impl<D: Stream> PictureDecoder for FileDecoder<D> {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        s.frame(id)
            .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
            && D::anchor(s, id).is_some()
            && PictureTarget::display(s, id, DecodePurpose::Thumbnail)
                .is_ok_and(|display| display.record == id)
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
            .map_err(|e| e.at(target.id, D::SELECT))?;
        if display.record != target.id {
            return Err(
                VideoIssue::Invalid("MPEG display belongs to another record")
                    .at(target.id, D::SELECT),
            );
        }
        let anchor = D::anchor(session, target.id).ok_or_else(|| {
            VideoIssue::from(VideoError::Missing {
                syntax: "intra picture in this sequence",
            })
            .at(target.id, D::SELECT)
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
                let raw = session.source.slice_bytes(frame.payload_range.clone())?;
                selected = D::replay(cursor, session, frame, raw, frame.id == target.id, stop)?;
                Ok(true)
            },
        )?;
        selected.ok_or_else(|| {
            VideoIssue::Invalid("Missing MPEG video picture").at(target.id, D::OUTPUT)
        })
    }
}

impl Stream for Decoder {
    const SELECT: &'static str = "mpeg2.select";
    const OUTPUT: &'static str = "mpeg2.output";
    fn anchor(session: &AnalysisSession, id: FrameId) -> Option<FrameId> {
        indexed_h262_sample(session, id)?.replay_anchor()
    }
    fn replay(
        cursor: &mut Option<Self>,
        session: &AnalysisSession,
        frame: &MediaFrame,
        raw: Bytes,
        selected: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<DecodedVideoFrame>, VideoIssue> {
        let input =
            indexed_h262_sample(session, frame.id).ok_or("Missing H.262 sample boundary")?;
        // A dropped container sample may leave no record in the
        // replay window. Without an incoming sequence even identical
        // in-band headers must start with empty reference planes.
        let decoder = match input.configuration() {
            Some(config) => {
                cursor.get_or_insert_with(|| Decoder::from_configuration(config.clone()))
            }
            None => cursor.insert(Decoder::default()),
        };
        if !selected {
            return decoder
                .advance_references(raw, stop)
                .map(|()| None)
                .map_err(issue);
        }
        let picture = decoder.decode(raw, &mut *stop).map_err(issue)?;
        let sequence = picture.sequence();
        let layout = match sequence.extension().chroma_format {
            ChromaFormat::Yuv420 => PlaneLayout::Yuv420,
            ChromaFormat::Yuv422 => PlaneLayout::Yuv422,
            ChromaFormat::Yuv444 => PlaneLayout::Yuv444,
            ChromaFormat::Reserved(_) => return Err("Reserved H.262 chroma format".into()),
        };
        let planes = copy_planes(
            sequence.dimensions(),
            layout,
            !picture.first_picture().coding.chroma_420_type,
            |plane| picture.visible_rows(plane),
            stop,
        )?;
        let signal = analyzer_inputs::h262_signal(picture.display().and_then(|d| d.colour));
        Ok(Some(output(planes, signal, frame)))
    }
}

impl Stream for SampleDecoder {
    const SELECT: &'static str = "mpeg4.select";
    const OUTPUT: &'static str = "mpeg4.output";
    fn anchor(session: &AnalysisSession, id: FrameId) -> Option<FrameId> {
        indexed_visual_sample(session, id)?.replay_anchor()
    }
    fn replay(
        cursor: &mut Option<Self>,
        session: &AnalysisSession,
        frame: &MediaFrame,
        raw: Bytes,
        selected: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<DecodedVideoFrame>, VideoIssue> {
        let input = indexed_visual_sample(session, frame.id)
            .ok_or("Missing MPEG-4 Visual sample boundary")?;
        let timeline = input.timeline();
        // The saved clock restores field rounding at an arbitrary I. A
        // missing layer at entry invalidates even a matching warm cursor.
        let decoder = match cursor {
            Some(decoder) if timeline.configuration().is_some() => decoder,
            _ => cursor.insert(Self::from_timeline(timeline.clone()).map_err(issue)?),
        };
        if !selected {
            return decoder
                .advance_references(raw, stop)
                .map(|()| None)
                .map_err(issue);
        }
        let picture = decoder.decode(raw, &mut *stop).map_err(issue)?;
        let interlaced = picture
            .header()
            .coded
            .as_ref()
            .is_some_and(|c| c.interlace.is_some());
        let planes = copy_planes(
            picture.dimensions(),
            PlaneLayout::Yuv420,
            interlaced,
            |plane| picture.visible_rows(plane),
            stop,
        )?;
        let config = picture
            .configuration()
            .ok_or("Missing MPEG-4 Visual picture configuration")?;
        Ok(Some(output(
            planes,
            analyzer_inputs::visual_signal(config.signal()),
            frame,
        )))
    }
}

fn copy_planes<'a, Rows: Iterator<Item = &'a [u8]>>(
    (w, h): (u16, u16),
    layout: PlaneLayout,
    interleaved: bool,
    rows: impl Fn(Plane) -> Rows,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<VideoPlanes, VideoIssue> {
    let (width, height) = (u32::from(w), u32::from(h));
    let mut planes = VideoPlanes::try_from_rows(
        (width, height),
        layout,
        8,
        |c| {
            rows(match c {
                Component::Y => Plane::Luma,
                Component::Cb => Plane::Cb,
                Component::Cr => Plane::Cr,
            })
        },
        cancelled,
    )?;
    // A single visible chroma row has no second row to interleave.
    // Both visible luma lines, when present, address its only sample row.
    if layout == PlaneLayout::Yuv420 && height.div_ceil(2) > 1 && interleaved {
        planes = planes.with_interleaved_chroma()?;
    }
    Ok(planes)
}

fn output(planes: VideoPlanes, signal: VideoColor, target: &MediaFrame) -> DecodedVideoFrame {
    DecodedVideoFrame {
        blocks: None,
        block_error: None,
        picture_hash: None,
        planes,
        color: ColorConversion::new(signal, DefaultMatrix::Bt601),
        pts_ms: target.pts_ms,
        label: format!("{} ({}, 8-bit)", target.summary, target.codec.short_name()),
    }
}
