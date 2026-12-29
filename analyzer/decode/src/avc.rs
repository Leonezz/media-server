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

/// One decoder submission can own two complete sample records. Replay
/// visits both physical IDs for budgets and cancellation, but only the first
/// submits coded slices. Raw streams and packet projections stay unchanged.
fn picture_records<'a>(
    session: &'a AnalysisSession,
    frame: &'a MediaFrame,
) -> Result<Option<impl Iterator<Item = &'a MediaFrame>>, VideoIssue> {
    use analyzer_core::presentation::ActionKind;
    let graph = session.presentation();
    if graph.continuation_of(frame).is_some() {
        return Ok(None);
    }
    let action = graph
        .actions_for_record(frame.id)
        .find(|a| matches!(a.kind, ActionKind::Reconstruct(_)));
    let last = if let Some(action) = action {
        session
            .action_last_record(action.id)
            .ok_or("Missing AVC reconstruction unit")?
    } else {
        frame.id
    };
    let second = if last == frame.id {
        None
    } else {
        let next = session
            .frame(last)
            .filter(|next| {
                next.track_id == frame.track_id
                    && next.codec == frame.codec
                    && !next.is_corrupted
                    && !next.is_error_propagated
                    && graph.continuation_of(next) == Some(frame.id)
            })
            .ok_or("Missing or damaged complementary AVC field")?;
        Some(next)
    };
    Ok(Some(std::iter::once(frame).chain(second)))
}

/// Use the snapshot at each indexed NAL. Reassembled slices can lack a
/// physical unit. Leave those to the decoder instead of assembling them twice.
fn check_indexed(session: &AnalysisSession, frame: &MediaFrame) -> Result<bool, VideoIssue> {
    use decode::DecodeError;
    let mut count = 0;
    let Some(records) = picture_records(session, frame)? else {
        return Ok(false);
    };
    for &id in records.flat_map(|f| &f.sub_units) {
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
        let bytes = session.source.slice_bytes(unit.byte_range.clone())?;
        match (Slice {
            nal: &bytes,
            parameters,
        })
        .check_configuration()
        {
            Ok(Some(_))
                if !session
                    .picture_references(frame.id)
                    .is_some_and(|p| p.field_pair()) =>
            {
                return Ok(false);
            }
            Ok(_) => {}
            Err(error) if error.is_unsupported() => return Ok(false),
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
        let Some(records) = picture_records(session, frame)? else {
            return Ok(slices);
        };
        for record in records {
            let failed = |e| VideoIssue::from(e).in_record(record.id);
            for unit in analyzer_inputs::avc_units(session, record.id).map_err(failed)? {
                if cancelled() {
                    return Err(VideoIssue::Cancelled);
                }
                let unit = unit.map_err(failed)?;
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
            .decode(frame.id.0, &slices, request, cancelled)
            .map_err(|error| {
                let record = error.slice_index().and_then(|i| coded.get(i as usize));
                let issue = VideoIssue::from(error);
                match record {
                    Some(unit) if unit.frame_id != frame.id => issue.in_record(unit.frame_id),
                    _ => issue,
                }
            })?;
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
    let blocks = blocks::indexed(
        session,
        target.id,
        geometry,
        picture.observations,
        picture.slices,
    )?;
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
        picture_hash: None,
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
        if session.presentation().continuation_of(target).is_some() {
            return Err(
                VideoIssue::Invalid("Select the first record of the AVC field pair")
                    .at(target.id, "avc.select"),
            );
        }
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

fn syntax_seek<'a>(session: &'a AnalysisSession, unit: &SubUnit) -> Result<Seek<'a>, FrameError> {
    let fail = |s| VideoIssue::Invalid(s).at(unit.frame_id, "avc.inspect");
    if !indexed_slice(unit) || session.sub_unit(unit.id) != Some(unit) {
        return Err(fail("Expected an indexed AVC slice"));
    }
    let target = session
        .frame(session.presentation().reconstruction_record(unit))
        .ok_or_else(|| fail("Missing AVC picture"))?;
    // Native::input submits the complete picture even for an arithmetic
    // page in the first field. Charge through the second field as well.
    let through = session
        .presentation()
        .action_for_unit(unit.id)
        .and_then(|a| session.action_last_record(a.id))
        .unwrap_or(unit.frame_id);
    Ok(Seek {
        session,
        target,
        observe_from: target.id,
        goal: ReplayGoal::UnitSyntax { through },
    })
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    let seek = syntax_seek(session, unit)?;
    let target = seek.target;
    let mut selected = None;
    seek.run_from(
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
    selected.ok_or_else(|| {
        VideoIssue::Invalid("Missing AVC inspection").at(unit.frame_id, "avc.inspect")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_fields_inspect_both_slices_with_the_same_physical_budget() {
        let bytes = include_bytes!("../tests/paff-pps.mp4");
        let session =
            analyzer_inputs::Inputs::from_bytes("pps.mp4", bytes.as_slice().into(), None).unwrap();
        let picture = session.picture_references(FrameId(1)).unwrap();
        assert_eq!(picture.slices.len(), 2);
        for slice in &picture.slices {
            let unit = session.sub_unit(slice.sub_unit_id).unwrap();
            let seek = syntax_seek(&session, unit).unwrap();
            assert_eq!(seek.target.id, FrameId(1));
            // Record 2 is a configuration. The last coded input is record 3.
            assert!(matches!(
                seek.goal,
                ReplayGoal::UnitSyntax {
                    through: FrameId(3)
                }
            ));
        }
    }
}
