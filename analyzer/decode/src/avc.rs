//! The playback cursor owns track identity and scheduling. A codec cursor
//! produces the preview and all optional observations in the same decode.

mod blocks;
mod observe;

pub use blocks::{AvcBlock, AvcBlockMap};

use analyzer_core::{
    AnalysisSession, ByteBacking, FrameId, FrameKind, InspectView, MediaFrame, SubUnit, SubUnitId,
    SubUnitKind,
};
use analyzer_inputs::{DecoderParameters, ingest::pcap::h264_units};
use analyzer_playback::{DecodedVideoFrame, FrameError, PlaneLayout, YuvMatrix};
use codec_h264::{
    decode::{self, DecodedPicture, Decoder, Slice},
    nalu::NalUnit,
    nalu_type::NALUType,
    slice::AvcParameterSets,
};
use tokio_util::bytes::Bytes;
use wire_codec::{InspectFocus, InspectOptions, WireDecode};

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
    // Packet captures index packets rather than individual NALs. Observe
    // parameter sets in the order produced by the RTP access-unit assembler.
    rtp: AvcParameterSets,
}

struct Coded {
    unit: Option<SubUnitId>,
    bytes: Bytes,
    parameters: AvcParameterSets,
}

impl Coded {
    fn slice(&self) -> Slice<'_> {
        Slice {
            nal: &self.bytes,
            parameters: &self.parameters,
        }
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

impl Native {
    fn input(
        &mut self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<Coded>, VideoIssue> {
        let mut slices = Vec::new();
        if frame.kind == FrameKind::Signaling {
            return Ok(slices);
        }
        let mut push = |unit, bytes, parameters| -> Result<(), VideoIssue> {
            if slices.len() == decode::MAX_SLICES {
                return Err(decode::DecodeError::Limit("slice count").into());
            }
            slices.push(Coded {
                unit,
                bytes,
                parameters,
            });
            Ok(())
        };
        if matches!(
            session.format,
            analyzer_inputs::formats::PCAP | analyzer_inputs::formats::PCAP_NG
        ) {
            for unit in h264_units(session, frame.id).ok_or("Incomplete AVC RTP access unit")? {
                if cancelled() {
                    return Err(VideoIssue::Cancelled);
                }
                let bytes = match unit {
                    ByteBacking::StreamSlice { layer_range, .. } => {
                        session.source.slice_bytes(layer_range)?
                    }
                    ByteBacking::Reassembled { bytes, .. } => bytes,
                    _ => return Err("Unavailable AVC RTP payload".into()),
                };
                let kind = NALUType::from_header_byte(*bytes.first().ok_or("Empty AVC RTP NAL")?);
                if matches!(kind, NALUType::SPS | NALUType::PPS) {
                    let nalu = NalUnit::decode_exact(bytes).map_err(decode::DecodeError::from)?;
                    self.rtp
                        .try_observe(&nalu)
                        .map_err(decode::DecodeError::from)?;
                } else if kind.is_vcl() {
                    push(None, bytes, self.rtp.clone())?;
                }
            }
        } else {
            if frame.sub_units.len() > 1 && session.has_multiple_avc_pictures(frame.id) {
                return Err("Frame contains multiple AVC pictures".into());
            }
            for unit in session.sub_units_of(frame.id) {
                if cancelled() {
                    return Err(VideoIssue::Cancelled);
                }
                let SubUnitKind::Tagged {
                    schema: analyzer_inputs::units::H264_NALU,
                    code,
                } = unit.kind
                else {
                    continue;
                };
                if !NALUType::from_header_byte(code).is_vcl() {
                    continue;
                }
                if !indexed_slice(unit) {
                    return Err("Unsupported AVC slice partition or extension".into());
                }
                let bytes = session.source.slice_bytes(unit.byte_range.clone())?;
                // An empty snapshot still lets the codec report the exact
                // missing PPS ID, including its location in Wire Inspect.
                let parameters = session
                    .avc_parameter_sets(unit.id)
                    .cloned()
                    .unwrap_or_default();
                push(Some(unit.id), bytes, parameters)?;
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
        let coded = self.input(session, frame, cancelled)?;
        if coded.is_empty() {
            return Ok(None);
        }
        let slices: Vec<_> = coded.iter().map(Coded::slice).collect();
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
    let plane = |component: usize| {
        picture
            .pixels
            .planes
            .get(component)
            .map(|p| p.visible_rows().flatten().copied().collect())
            .unwrap_or_default()
    };
    Ok(DecodedVideoFrame {
        blocks,
        block_error: None,
        layout: PlaneLayout::from_subsampling(geometry.plane_count() == 1, true, true),
        source_bit_depth: geometry.bit_depth,
        matrix: YuvMatrix::from_cicp(picture.matrix_coefficients.unwrap_or(1), picture.full_range),
        width: geometry.crop.width,
        height: geometry.crop.height,
        y_plane: plane(0),
        u_plane: plane(1),
        v_plane: plane(2),
        pts_ms: target.pts_ms,
        label: format!("{} (H.264, {}-bit)", target.summary, geometry.bit_depth),
    })
}

impl PictureDecoder for AvcDecoder {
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
                    point: capture.as_deref().filter(|_| chosen).map(|c| c.point),
                };
                let decoded = cursor.push(session, frame, request, stop)?;
                if chosen {
                    selected = Some(present(
                        session,
                        frame,
                        decoded.ok_or("Missing AVC picture")?,
                        capture.take(),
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
            let coded = cursor.input(session, frame, stop)?;
            let index = coded
                .iter()
                .position(|s| s.unit == Some(unit.id))
                .ok_or("Missing selected AVC slice")?;
            let slices: Vec<_> = coded.iter().map(Coded::slice).collect();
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
