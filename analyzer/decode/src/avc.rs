//! The playback cursor owns track identity and scheduling. A codec cursor
//! produces the preview and all optional observations in the same decode.

mod blocks;
mod observe;

pub use blocks::{AvcBlock, AvcBlockMap};

use analyzer_core::{
    AnalysisSession, ByteBacking, FrameId, FrameKind, InspectView, MediaFrame, SubUnit, SubUnitKind,
};
use analyzer_inputs::{AvcUnit, DecoderParameters};
use analyzer_playback::{DecodedVideoFrame, FrameError, PlaneLayout, VideoPlanes};
use codec_h264::{
    decode::{self, DecodedPicture, Decoder, Slice},
    nalu_type::NALUType,
};
use wire_codec::{InspectFocus, InspectOptions};

use crate::{
    errors::VideoIssue,
    prediction::Capture,
    replay::{Configuration, Replay, ReplayGoal, ReplayPlan, Seek},
    video::{DecodePurpose, PictureDecoder},
};

#[derive(Default)]
pub(crate) struct AvcDecoder {
    replay: Option<Box<Replay<Native>>>,
}

#[derive(Clone, Default)]
struct Native {
    decoder: Decoder,
}

fn slice<'a>(unit: &'a AvcUnit<'_>) -> Slice<'a> {
    Slice {
        nal: &unit.bytes,
        parameters: unit.parameters,
    }
}

fn indexed_slice(unit: &SubUnit) -> bool {
    matches!(
        unit.kind,
        SubUnitKind::Tagged {
            schema: analyzer_inputs::units::H264_NALU,
            code: 1 | 5,
        }
    )
}

fn primary_slice(kind: NALUType) -> bool {
    matches!(kind, NALUType::NonIDRSlice | NALUType::IDRSlice)
}

/// Use the snapshot at each indexed NAL. Reassembled slices can lack a
/// physical unit. Leave those to the decoder instead of assembling them twice.
fn check_indexed(session: &AnalysisSession, frame: &MediaFrame) -> Result<bool, VideoIssue> {
    use decode::DecodeError;
    let mut count = 0;
    for &id in &frame.sub_units {
        let Some(unit) = session.sub_unit(id) else {
            return Err("Missing indexed AVC unit".into());
        };
        let SubUnitKind::Tagged {
            schema: analyzer_inputs::units::H264_NALU,
            code,
        } = unit.kind
        else {
            continue;
        };
        let kind = NALUType::from_header_byte(code);
        if !kind.is_vcl() {
            continue;
        }
        if !primary_slice(kind) {
            return Ok(false);
        }
        count += 1;
        if count > decode::MAX_SLICES {
            return Err(DecodeError::Limit("slice count").into());
        }
        let parameters = session
            .avc_parameter_sets(id)
            .ok_or(DecodeError::Invalid("missing parameter sets"))?;
        let nal = session.source.slice(unit.byte_range.clone())?;
        match (Slice { nal, parameters }).check_configuration() {
            Ok(Some(_))
                if !session
                    .picture_references(frame.id)
                    .is_some_and(|p| p.field_pair()) =>
            {
                return Ok(false);
            }
            Ok(_) => {}
            Err(DecodeError::Unsupported(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

pub(super) fn accepts_configuration(session: &AnalysisSession, frame: &MediaFrame) -> bool {
    !matches!(check_indexed(session, frame), Ok(false))
}

impl Native {
    fn input<'a>(
        session: &'a AnalysisSession,
        frame: &'a MediaFrame,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<AvcUnit<'a>>, VideoIssue> {
        let mut slices = Vec::new();
        if frame.kind == FrameKind::Signaling {
            return Ok(slices);
        }
        for unit in analyzer_inputs::avc_units(session, frame.id)? {
            if cancelled() {
                return Err(VideoIssue::Cancelled);
            }
            let unit = unit?;
            let kind = NALUType::from_header_byte(*unit.bytes.first().ok_or("Empty AVC NAL")?);
            if !kind.is_vcl() {
                continue;
            }
            if !primary_slice(kind) {
                return Err("Unsupported AVC slice partition or extension".into());
            }
            if slices.len() == decode::MAX_SLICES {
                return Err(decode::DecodeError::Limit("slice count").into());
            }
            slices.push(unit);
        }
        Ok(slices)
    }

    fn push(
        &mut self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        request: decode::Capture,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<DecodedPicture>, VideoIssue> {
        let coded = Self::input(session, frame, cancelled)?;
        if coded.is_empty() {
            return Ok(None);
        }
        let slices: Vec<_> = coded.iter().map(slice).collect();
        let picture = self
            .decoder
            .decode(frame.id.0, &slices, request, cancelled)?;
        Ok(Some(picture))
    }
}

fn present(
    session: &AnalysisSession,
    target: &MediaFrame,
    mut picture: DecodedPicture,
    capture: Option<&mut Capture>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    if picture.id != target.id.0 {
        return Err("AVC decoder returned a different picture".into());
    }
    let pixels = &picture.pixels;
    let geometry = pixels.geometry;
    if let Some(capture) = capture {
        observe::record(capture, &mut picture)?;
    }
    let blocks = picture.blocks.map(|mbs| {
        let map = AvcBlockMap::new(geometry, mbs, picture.slices);
        let geometry = map.picture_geometry();
        crate::blocks::indexed(map, geometry, session, target.id)
    });
    let layout = match geometry.chroma.subsampling() {
        None => PlaneLayout::Monochrome,
        Some((x, y)) => PlaneLayout::from_subsampling(false, x != 0, y != 0),
    };
    let planes = VideoPlanes::try_from_rows(
        (geometry.crop.width, geometry.crop.height),
        layout,
        geometry.bit_depth,
        |c| picture.pixels.planes[c as usize].visible_rows(),
        cancelled,
    )?;
    let planes = match picture.field_chroma {
        Some(mask) => planes.with_field_chroma(blocks::geometry(geometry), (16, 32), mask)?,
        None => planes,
    };
    Ok(DecodedVideoFrame {
        blocks,
        block_error: None,
        planes,
        color: crate::video::h26x_color(picture.video_signal),
        pts_ms: target.pts_ms,
        label: format!("{} (H.264, {}-bit)", target.summary, geometry.bit_depth),
    })
}

impl PictureDecoder for AvcDecoder {
    fn supports_thumbnail(&self, session: &AnalysisSession, id: FrameId) -> bool {
        let Some(frame) = session.frame(id) else {
            return false;
        };
        if !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) || frame.is_corrupted
        {
            return false;
        }
        matches!(check_indexed(session, frame), Ok(true))
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        mut capture: Option<&mut Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let damaged = target.is_corrupted || target.is_error_propagated;
        let best_effort =
            damaged && matches!(purpose, DecodePurpose::Preview(_)) && capture.is_none();
        let mut selected = None;
        let seek = Seek {
            session,
            target,
            observe_from: target.id,
            goal: if best_effort {
                ReplayGoal::BestEffortPreview
            } else {
                ReplayGoal::Picture(purpose)
            },
        };
        seek.run_from(
            ReplayPlan {
                configuration: Configuration::PerUnit,
                anchor: None,
                fork: capture.is_some().then_some(Clone::clone),
            },
            &mut self.replay,
            cancelled,
            blocked,
            |cursor, frame, stop| {
                let chosen = frame.id == target.id;
                let request = decode::Capture {
                    blocks: chosen && !damaged && purpose != DecodePurpose::Thumbnail,
                    point: capture.as_deref().filter(|_| chosen).map(|c| c.display),
                };
                let decoded = cursor.push(session, frame, request, stop)?;
                if chosen {
                    selected = Some(present(
                        session,
                        frame,
                        decoded.ok_or("Missing AVC picture")?,
                        capture.take(),
                        stop,
                    )?);
                }
                Ok(true)
            },
        )?;
        selected
            .ok_or_else(|| VideoIssue::Invalid("Missing AVC picture").at(target.id, "avc.output"))
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    let fail = |s| VideoIssue::Invalid(s).at(unit.frame_id, "avc.inspect");
    if !indexed_slice(unit) {
        return Err(fail("Expected an indexed AVC slice"));
    }
    let target = session
        .frame(unit.frame_id)
        .ok_or_else(|| fail("Missing AVC picture"))?;
    let mut selected = None;
    Seek {
        session,
        target,
        observe_from: target.id,
        goal: ReplayGoal::UnitSyntax,
    }
    .run_from(
        ReplayPlan {
            configuration: Configuration::PerUnit,
            anchor: None,
            fork: None,
        },
        &mut None::<Box<Replay<Native>>>,
        cancelled,
        &mut None,
        |cursor, frame, stop| {
            if frame.id != target.id {
                cursor.push(session, frame, decode::Capture::default(), stop)?;
                return Ok(true);
            }
            let coded = Native::input(session, frame, stop)?;
            let index = coded
                .iter()
                .position(|s| s.unit == Some(unit.id))
                .ok_or("Missing selected AVC slice")?;
            let slices: Vec<_> = coded.iter().map(slice).collect();
            let options = InspectOptions::new()
                .with_arithmetic_page(focus.unwrap_or(InspectFocus::Byte(0)), 2048);
            let report = cursor.decoder.inspect_with_options(
                frame.id.0,
                &slices,
                index,
                decode::Capture::default(),
                options,
                stop,
            );
            let error = report.parsed.err().map(|e| {
                VideoIssue::from(e)
                    .at(unit.frame_id, "avc.inspect")
                    .summary()
                    .to_owned()
            });
            let range = unit.byte_range.clone();
            let backing = ByteBacking::StreamSlice {
                outer_range: range.clone(),
                layer_range: range,
            };
            selected = Some(InspectView::new(
                session,
                unit.inspect_target,
                &unit.label,
                backing,
                coded[index].bytes.clone(),
                report.tree,
                error,
            ));
            Ok(false)
        },
    )?;
    selected.ok_or_else(|| fail("Missing AVC inspection"))
}
