//! OpenH264 preview and optional macroblock reconstruction share one AVC replay.

use crate::CodecBlocks;
use analyzer_inputs::DecoderParameters;
mod blocks;
mod deblock;
mod inputs;
mod output;
mod reconstruct;
mod trace;

use crate::{
    BlockError, DecodedVideoFrame, FrameError, MAX_ANALYSIS_RECORDS, PredictionError,
    errors::VideoIssue, video::DecodePurpose,
};
use analyzer_inputs::{
    AnalysisSession, ByteBacking, FrameId, FrameKind, MediaFrame, PictureDetails, SourceId,
    SubUnitKind, TrackId, ingest::pcap::h264_units,
};
pub use blocks::{AvcBlock, AvcBlockMap};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu_type::NALUType,
    slice::{AvcParameterSets, SliceHeader},
};
use reconstruct::{AccessUnit, Preview, ReconstructionError, Reconstructor};

#[derive(Default)]
pub(crate) struct AvcDecoder {
    replay: Option<Box<Replay>>,
    probe: Option<Box<Probe>>,
}

/// OpenH264 cannot rewind. A successful trace releases it and retains only
/// the verified native references immediately before the selected picture.
struct Probe {
    source: SourceId,
    revision: u64,
    track: TrackId,
    key: FrameId,
    frame: FrameId,
    inspector: Reconstructor,
}

struct Replay {
    output: output::OutputQueue,
    // Captures index RTP packets, not the individual NALs. Retain parameter
    // sets across reassembled access units in this track's replay.
    rtp_parameters: Option<AvcParameterSets>,
    source: SourceId,
    revision: u64,
    track: TrackId,
    key: FrameId,
    last: Option<FrameId>,
    // A failed reference verification disables only this replay's block overlay.
    inspection: Option<Result<Reconstructor, BlockError>>,
}

impl crate::video::PictureDecoder for AvcDecoder {
    fn repeat_probe(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        expected: &DecodedVideoFrame,
        capture: &mut crate::prediction::Capture,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<bool, PredictionError> {
        let Some(probe) = self.probe.as_mut().filter(|p| {
            p.source == session.source_id
                && p.track == target.track_id
                && p.frame == target.id
                && (p.revision == session.revision || session.extends_revision(p.revision))
                && session.nearest_keyframe_before(target.id) == Some(p.key)
        }) else {
            return Ok(false);
        };
        if cancelled() {
            return Err("AVC seek cancelled".into());
        }
        let w = expected.width as usize;
        let h = expected.height as usize;
        let chroma = w.div_ceil(2).checked_mul(h.div_ceil(2));
        if expected.source_bit_depth != 8
            || expected.pts_ms != target.pts_ms
            || expected.label != format!("{} (OpenH264)", target.summary)
            || expected.block_error.is_some()
            || Some(expected.y_plane.len()) != w.checked_mul(h)
            || Some(expected.u_plane.len()) != chroma
            || Some(expected.v_plane.len()) != chroma
        {
            return Err("AVC probe disagrees with the displayed picture".into());
        }
        // The inspector compares every reconstructed sample with the displayed
        // OpenH264 image. Neither the preview nor the DPB is copied here.
        let preview = frame_preview(expected);
        let map = inspect_picture(
            &mut probe.inspector,
            session,
            target.id,
            preview,
            true,
            Some(capture),
            &mut cancelled,
        )
        .map_err(|error| error.at_frame(target.id, "probe"))?;
        if map.is_none() || map.as_ref() != expected.motion_blocks::<AvcBlockMap>() {
            return Err("AVC probe disagrees with the displayed block map".into());
        }
        probe.revision = session.revision;
        Ok(true)
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        mut capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        self.probe = None;
        let key = session.nearest_keyframe_before(target.id).ok_or_else(|| {
            VideoIssue::Invalid("Missing preceding AVC keyframe (IDR)").at(target.id, "avc.seek")
        })?;
        let inspect_blocks = purpose != DecodePurpose::Thumbnail;
        let track = session.track_frames(target.track_id);
        let start = track.partition_point(|&id| id < key);
        let bounded = purpose == DecodePurpose::Analysis;
        let end = if bounded {
            start.saturating_add(MAX_ANALYSIS_RECORDS).min(track.len())
        } else {
            track.len()
        };
        // Take the entire prediction state. On cancellation or failure, a
        // partially advanced decoder must never be reused by the next seek.
        let mut previous = self.replay.take().filter(|r| {
            r.source == session.source_id
                && r.track == target.track_id
                && r.key == key
                && (r.revision == session.revision || session.extends_revision(r.revision))
                && r.output.next_input <= end
                && r.inspection.is_some() == inspect_blocks
                && r.last.is_some_and(|last| last < target.id)
        });
        let mut read_ahead_end = end;
        if bounded {
            let to = track.partition_point(|&id| id <= target.id);
            if to > end {
                return Err(VideoIssue::Invalid("AVC analysis replay limit exceeded")
                    .at(target.id, "avc.seek"));
            }
            // A malformed future picture can require one retry through the
            // target. Reserve that cold replay within the same work budget.
            let next = previous.as_ref().map_or(start, |r| r.output.next_input);
            let retry_cost = to - start;
            read_ahead_end = end.min(next.saturating_add(MAX_ANALYSIS_RECORDS - retry_cost));
        }
        'attempt: loop {
            let mut replay = match previous.take() {
                Some(replay) => replay,
                None => Box::new(Replay {
                    output: output::OutputQueue::new(start)
                        .map_err(|error| error.at(target.id, "avc.init"))?,
                    rtp_parameters: matches!(
                        session.format,
                        analyzer_inputs::formats::PCAP | analyzer_inputs::formats::PCAP_NG
                    )
                    .then(AvcParameterSets::default),
                    source: session.source_id,
                    revision: session.revision,
                    track: target.track_id,
                    key,
                    last: None,
                    inspection: inspect_blocks.then(|| Ok(Reconstructor::default())),
                }),
            };
            let cold = replay.last.is_none();
            loop {
                let mut request = ReadRequest {
                    session,
                    target,
                    read_ahead_end,
                    reading_ahead: false,
                    blocked,
                    cold,
                };
                let (id, mut preview) = match replay.next_picture(&mut request, &mut cancelled) {
                    Ok(output) => output,
                    // A later malformed picture must not invalidate an earlier one.
                    // Retry without reading beyond the target, then discard the drained decoder.
                    Err(_) if request.reading_ahead && !cancelled() => {
                        read_ahead_end = 0;
                        continue 'attempt;
                    }
                    Err(error) => return Err(error),
                };
                let selected = id == target.id;
                if id > target.id {
                    return Err(
                        VideoIssue::Invalid("Missing AVC picture").at(target.id, "avc.output")
                    );
                }
                let mut interrupted = false;
                let mut stop = || {
                    interrupted = cancelled();
                    interrupted
                };
                if let Some(Ok(inspector)) = replay.inspection.as_mut() {
                    let result = inspect_picture(
                        inspector,
                        session,
                        id,
                        frame_preview(&preview),
                        selected,
                        capture.as_deref_mut().filter(|_| selected),
                        &mut stop,
                    );
                    match result {
                        Ok(Some(map)) => {
                            let geometry = map.picture_geometry();
                            preview.blocks =
                                Some(crate::blocks::indexed(map, geometry, session, id))
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let stage = if !selected {
                                "reference"
                            } else if capture.is_some() {
                                "probe"
                            } else {
                                "selected"
                            };
                            let reason = error.at_frame(id, stage);
                            if session
                                .picture_references(id)
                                .is_none_or(|p| p.is_reference)
                            {
                                replay.inspection = Some(Err(reason.clone()));
                            }
                            preview.block_error = Some(reason);
                        }
                    }
                } else if let Some(Err(error)) = &replay.inspection {
                    preview.block_error = Some(error.clone());
                }
                if interrupted {
                    return Err(VideoIssue::Cancelled.at(id, "avc.inspect"));
                }
                if !selected {
                    continue;
                }
                if capture.is_some() {
                    if let Some(Ok(inspector)) = replay.inspection.take() {
                        self.probe = Some(Box::new(Probe {
                            source: session.source_id,
                            revision: session.revision,
                            track: target.track_id,
                            key,
                            frame: id,
                            inspector,
                        }));
                    }
                } else if !target.is_corrupted && !replay.output.draining {
                    replay.last = Some(id);
                    replay.revision = session.revision;
                    self.replay = Some(replay);
                }
                return Ok(preview);
            }
        }
    }
}

fn frame_preview(image: &DecodedVideoFrame) -> Preview<'_> {
    let w = image.width as usize;
    Preview {
        width: image.width,
        height: image.height,
        planes: [&image.y_plane, &image.u_plane, &image.v_plane],
        strides: [w, w.div_ceil(2), w.div_ceil(2)],
    }
}

struct ReadRequest<'a> {
    session: &'a AnalysisSession,
    target: &'a MediaFrame,
    read_ahead_end: usize,
    reading_ahead: bool,
    blocked: &'a mut Option<FrameId>,
    cold: bool,
}

impl Replay {
    /// Feed decode order until the oldest required picture is available.
    /// Preserve later outputs for forward stepping. Never read ahead across
    /// a keyframe, changed configuration, damaged record, or track boundary.
    fn next_picture(
        &mut self,
        request: &mut ReadRequest<'_>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(FrameId, DecodedVideoFrame), FrameError> {
        let session = request.session;
        let target = request.target;
        let ids = session.track_frames(self.track);
        loop {
            // A single input can unblock several outputs. Poll even when
            // popping buffered pictures or draining after the last input.
            if cancelled() {
                request.reading_ahead = false;
                return Err(VideoIssue::Cancelled.at(target.id, "avc.seek"));
            }
            if let Some(output) = self.output.pop() {
                return Ok(output);
            }
            let next = ids
                .get(self.output.next_input)
                .copied()
                .and_then(|id| session.frame(id));
            let next = next.filter(|frame| {
                !self.output.draining
                    && (frame.id <= target.id
                        || (self.output.next_input < request.read_ahead_end
                            && !target.is_corrupted
                            && frame.kind == FrameKind::VideoDelta
                            && frame.codec == analyzer_inputs::codecs::AVC
                            && !frame.is_corrupted))
            });
            let keep = |id: FrameId| {
                id >= target.id
                    || (matches!(&self.inspection, Some(Ok(_)))
                        && session
                            .picture_references(id)
                            .is_none_or(|p| p.is_reference))
            };
            let Some(frame) = next else {
                self.output.advance(session, target.id, None, keep, || {})?;
                continue;
            };
            let id = frame.id;
            request.reading_ahead = id > target.id;
            self.output.next_input += 1;
            if frame.kind == FrameKind::Signaling {
                continue;
            }
            let mut permanent = || {
                if request.cold && id < target.id {
                    *request.blocked = Some(id);
                }
            };
            if id != target.id && frame.is_corrupted {
                if frame.kind == FrameKind::Config {
                    permanent();
                    return Err(
                        VideoIssue::Invalid("Damaged AVC configuration").at(id, "avc.input")
                    );
                }
                continue;
            }
            if frame.codec != analyzer_inputs::codecs::AVC {
                permanent();
                return Err(
                    VideoIssue::Invalid("Incompatible codec in AVC stream").at(id, "avc.input")
                );
            }
            // Include in-band parameter changes at the first slice. RTP
            // captures carry their own reassembled NALs instead.
            let mut bytes = if id == self.key && self.rtp_parameters.is_none() {
                session
                    .avc_decoder_parameters(self.key)
                    .ok_or_else(|| {
                        permanent();
                        VideoIssue::Invalid("Missing AVC SPS or PPS at keyframe")
                            .at(id, "avc.input")
                    })?
                    .annex_b()
            } else {
                Vec::new()
            };
            let has_picture =
                append_access_unit(session, frame, &mut bytes, self.rtp_parameters.as_mut())
                    .map_err(|error| {
                        permanent();
                        error.at(id, "avc.input")
                    })?;
            if id >= target.id && !has_picture {
                return Err(VideoIssue::Invalid("Missing AVC picture").at(id, "avc.input"));
            }
            if let Some(reason) = self.output.input_limit(has_picture) {
                if request.reading_ahead {
                    // Stop speculating and drain the inputs already submitted.
                    self.output.advance(session, target.id, None, keep, || {})?;
                    continue;
                }
                return Err(VideoIssue::Invalid(reason).at(id, "avc.queue"));
            }
            if !bytes.is_empty() {
                self.output
                    .advance(session, id, Some((&bytes, has_picture)), keep, permanent)?;
            }
        }
    }
}

/// The reference index owns slot order and the active parameter timeline.
/// In particular, never use a packet range as a substitute for a slice NAL.
fn inspect_picture(
    decoder: &mut Reconstructor,
    session: &AnalysisSession,
    id: FrameId,
    preview: Preview<'_>,
    selected: bool,
    capture: Option<&mut crate::prediction::Capture>,
    cancelled: impl FnMut() -> bool,
) -> Result<Option<AvcBlockMap>, ReconstructionError> {
    use ReconstructionError::Invalid;

    let Some(picture) = session.picture_references(id) else {
        if let Some(error) = session.reference_error(id) {
            return Err(error.clone().into());
        }
        return Err(Invalid("Missing AVC picture index"));
    };
    if !selected && !picture.is_reference {
        return Ok(None);
    }
    let PictureDetails::FrameNumber { prediction_poc, .. } = picture.details else {
        return Err(Invalid("Missing AVC picture order count"));
    };
    let [slice] = picture.slices.as_slice() else {
        return Err(ReconstructionError::SliceCount(picture.slices.len()));
    };
    let unit = session
        .sub_unit(slice.sub_unit_id)
        .ok_or(Invalid("Missing AVC slice"))?;
    let nal = session.source.slice_bytes(unit.byte_range.clone())?;
    let parameters = session
        .avc_decoder_parameters(id)
        .ok_or(Invalid("Missing AVC parameter sets"))?;
    let lists = slice
        .lists
        .each_ref()
        .map(|list| list.iter().map(|slot| slot.map(|id| id.0)).collect());
    decoder.decode(
        AccessUnit {
            id: id.0,
            prediction_poc,
            parameters,
            nal: &nal,
            lists,
        },
        preview,
        selected,
        capture,
        cancelled,
    )
}

/// Replay standalone configuration records as well as in-band NALs. FLV
/// indexes children of avcC alongside their parent, while live tracks can
/// contain just the record. Consume its arrays exactly once in wire order.
fn append_access_unit(
    session: &AnalysisSession,
    frame: &MediaFrame,
    out: &mut Vec<u8>,
    rtp_parameters: Option<&mut AvcParameterSets>,
) -> Result<bool, VideoIssue> {
    let multiple = || VideoIssue::Invalid("Frame contains multiple AVC pictures");
    let mut has_picture = false;
    let mut append = |nalu: &[u8]| {
        has_picture |= nalu
            .first()
            .is_some_and(|header| matches!(header & 0x1f, 1..=5));
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nalu);
    };
    if let Some(sets) = rtp_parameters {
        // A STAP-A packet can contain several pictures, and one picture
        // can span multiple packets. Compare parsed primary slice headers.
        let mut first: Option<SliceHeader> = None;
        for unit in h264_units(session, frame.id).ok_or("Incomplete AVC RTP access unit")? {
            let nal = match unit {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    session.source.slice_bytes(layer_range)?
                }
                ByteBacking::Reassembled { bytes, .. } => bytes,
                ByteBacking::Decoded { .. }
                | ByteBacking::Redacted { .. }
                | ByteBacking::Transport { .. } => {
                    return Err("Unavailable AVC RTP payload".into());
                }
            };
            let kind = NALUType::from_header_byte(*nal.first().ok_or("Empty AVC RTP NAL")?);
            append(&nal);
            if matches!(kind, NALUType::SPS | NALUType::PPS) {
                sets.observe_bytes(nal);
            } else if kind.is_vcl()
                && let Ok((slice, _)) = sets.parse_slice(&nal)
            {
                if let Some(first) = &first {
                    if !first.same_picture(&slice) {
                        return Err(multiple());
                    }
                } else {
                    first = Some(slice);
                }
            }
        }
    } else {
        if frame.sub_units.len() > 1 && session.has_multiple_avc_pictures(frame.id) {
            return Err(multiple());
        }
        for sub in session.sub_units_of(frame.id) {
            let bytes = session.source.slice(sub.byte_range.clone())?;
            match sub.kind {
                analyzer_inputs::units::AVC_DECODER_CONFIG => {
                    for (kind, _, range) in
                        AvcDecoderConfigurationRecord::parameter_set_ranges(bytes)
                    {
                        let nal = &bytes[range];
                        if nal[0] & 0x9f != u8::from(kind) {
                            return Err("Invalid AVC configuration NAL type".into());
                        }
                        append(nal);
                    }
                    break;
                }
                SubUnitKind::Tagged {
                    schema: analyzer_inputs::units::H264_NALU,
                    ..
                } => append(bytes),
                _ => {}
            }
        }
    }
    Ok(has_picture)
}
