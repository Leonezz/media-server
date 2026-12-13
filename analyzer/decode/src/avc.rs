//! OpenH264 preview and optional macroblock reconstruction share one AVC replay.

mod blocks;
mod deblock;
mod inputs;
mod reconstruct;
mod trace;

use analyzer_core::{
    AnalysisSession, ByteBacking, CodecKind, FrameId, FrameKind, InputFormat, MediaFrame,
    PictureDetails, SourceId, SubUnitKind, TrackId, ingest::pcap::h264_units,
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use openh264::{
    decoder::{DecodedYUV, Decoder},
    formats::YUVSource,
};

use crate::DecodedVideoFrame;
pub use blocks::{AvcBlock, AvcBlockMap};
use reconstruct::{AccessUnit, Preview, Reconstructor};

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
    decoder: Decoder,
    source: SourceId,
    revision: u64,
    track: TrackId,
    key: FrameId,
    last: Option<FrameId>,
    // A failed reference verification disables only this replay's block overlay.
    inspection: Option<Result<Reconstructor, String>>,
}

impl AvcDecoder {
    pub(crate) fn repeat_probe(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        expected: &DecodedVideoFrame,
        capture: &mut crate::prediction::Capture,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<bool, String> {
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
        let preview = Preview {
            width: expected.width,
            height: expected.height,
            planes: [&expected.y_plane, &expected.u_plane, &expected.v_plane],
            strides: [w, w.div_ceil(2), w.div_ceil(2)],
        };
        let map = inspect_picture(
            &mut probe.inspector,
            session,
            target.id,
            Some(preview),
            true,
            Some(capture),
            &mut cancelled,
        )?;
        if map.is_none() || map.as_ref() != expected.avc_blocks() {
            return Err("AVC probe disagrees with the displayed block map".into());
        }
        probe.revision = session.revision;
        Ok(true)
    }

    pub(crate) fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        inspect_blocks: bool,
        mut capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, String> {
        self.probe = None;
        let key = session
            .nearest_keyframe_before(target.id)
            .ok_or("Missing preceding AVC keyframe (IDR)")?;
        // Take the entire prediction state. On cancellation or failure, a
        // partially advanced decoder must never be reused by the next seek.
        let previous = self.replay.take().filter(|r| {
            r.source == session.source_id
                && r.track == target.track_id
                && r.key == key
                && (r.revision == session.revision || session.extends_revision(r.revision))
                && r.inspection.is_some() == inspect_blocks
                && r.last.is_some_and(|last| last < target.id)
        });
        let mut replay = match previous {
            Some(replay) => replay,
            None => Box::new(Replay {
                decoder: Decoder::new().map_err(|e| format!("Cannot initialize OpenH264: {e}"))?,
                source: session.source_id,
                revision: session.revision,
                track: target.track_id,
                key,
                last: None,
                inspection: inspect_blocks.then(|| Ok(Reconstructor::default())),
            }),
        };
        let ids = session.track_frames(target.track_id);
        let cold = replay.last.is_none();
        let begin = ids.partition_point(|&id| replay.last.map_or(id < key, |last| id <= last));
        for &id in ids.range(begin..).take_while(|&&id| id <= target.id) {
            if cancelled() {
                return Err("AVC seek cancelled".into());
            }
            let frame = session.frame(id).ok_or("Missing AVC access unit")?;
            if frame.kind == FrameKind::Signaling {
                continue;
            }
            let selected = id == target.id;
            let mut permanent = |reason: String| {
                if cold && !selected {
                    *blocked = Some(id);
                }
                reason
            };
            if !selected && frame.is_corrupted {
                if frame.kind == FrameKind::Config {
                    return Err(permanent(format!(
                        "Damaged AVC configuration at frame #{}",
                        id.0
                    )));
                }
                continue;
            }
            if frame.codec != CodecKind::H264 {
                return Err(permanent(format!(
                    "Incompatible codec at AVC frame #{}",
                    id.0
                )));
            }
            // Use every active ID at the first slice, including in-band changes
            // after avcC. RTP captures carry their own reassembled NALs instead.
            let mut bytes = if id == key
                && !matches!(session.format, InputFormat::Pcap | InputFormat::PcapNg)
            {
                session
                    .avc_decoder_parameters(key)
                    .ok_or_else(|| permanent("Missing AVC SPS or PPS at keyframe".into()))?
                    .annex_b()
            } else {
                Vec::new()
            };
            let has_picture =
                append_access_unit(session, frame, &mut bytes).map_err(&mut permanent)?;
            if bytes.is_empty() {
                continue;
            }
            // A trace can be superseded during either full-frame decode.
            // Drop the replay cursor on cancellation, even if the preview
            // decoder already returned a complete picture.
            let mut interrupted = false;
            let result = decode_unit(&mut replay.decoder, &bytes, id, permanent, |image| {
                let mut stop = || {
                    interrupted = cancelled();
                    interrupted
                };
                if !has_picture || (capture.is_some() && stop()) {
                    return None;
                }
                let blocks = replay.inspection.as_mut().map(|state| {
                    let inspector = state.as_mut().map_err(|err| err.clone())?;
                    let result = inspect_picture(
                        inspector,
                        session,
                        id,
                        image.map(|decoded| {
                            let (width, height) = decoded.dimensions();
                            Preview {
                                width: width as u32,
                                height: height as u32,
                                planes: [decoded.y(), decoded.u(), decoded.v()],
                                strides: decoded.strides().into(),
                            }
                        }),
                        selected,
                        capture.as_deref_mut().filter(|_| selected),
                        &mut stop,
                    );
                    if let Err(reason) = &result
                        && session
                            .picture_references(id)
                            .is_none_or(|p| p.is_reference)
                    {
                        *state = Err(reason.clone());
                    }
                    result
                });
                if !selected || interrupted {
                    return None;
                }
                let mut preview = copy_yuv_source(
                    image?,
                    frame.pts_ms,
                    format!("{} (OpenH264)", frame.summary),
                );
                match blocks {
                    Some(Ok(Some(map))) => {
                        preview.blocks = Some(crate::VideoBlockMap::Avc(map).into())
                    }
                    Some(Err(reason)) => preview.block_error = Some(reason),
                    _ => {}
                }
                Some(preview)
            })?;
            if interrupted {
                return Err("AVC seek cancelled".into());
            }
            if let Some(preview) = result {
                // Direct seeks skip damaged pictures. Stepping from a
                // best-effort preview must produce the same subsequent pixels.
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
                } else if !frame.is_corrupted {
                    replay.last = Some(id);
                    replay.revision = session.revision;
                    self.replay = Some(replay);
                }
                return Ok(preview);
            }
        }
        Err(format!(
            "OpenH264 produced no picture for frame #{}",
            target.id.0
        ))
    }
}

/// OpenH264 owns the YUV buffers until the next mutable decoder call. Consume
/// a direct output before flushing, or use the single delayed output instead.
/// Never attribute a second decoded picture to the selected access unit.
fn decode_unit<T>(
    decoder: &mut Decoder,
    bytes: &[u8],
    id: FrameId,
    mut permanent: impl FnMut(String) -> String,
    consume: impl FnOnce(Option<&DecodedYUV<'_>>) -> T,
) -> Result<T, String> {
    let mut failed = |e: openh264::Error| {
        // OpenH264 can report dsOutOfMemory when its reorder queue runs
        // out of pictures. A delayed output cannot stand in for this AU.
        if e.native_code() == 0x4000 {
            format!(
                "OpenH264 frame #{} · decoder buffer allocation failed (native 16384)",
                id.0
            )
        } else if e.native_code() != 0 && e.native_code() & !0x7e == 0 {
            // OpenH264 DECODING_STATE bits dsRefLost through dsRefListNullPtrs.
            // Never memoize pending output, resource or initialization errors.
            permanent(format!("OpenH264 frame #{}: {e}", id.0))
        } else {
            format!("OpenH264 frame #{}: {e}", id.0)
        }
    };
    let multiple = || format!("Multiple pictures for AVC frame #{}", id.0);
    if let Some(image) = decoder.decode(bytes).map_err(&mut failed)? {
        let result = consume(Some(&image));
        if !decoder.flush_remaining().map_err(failed)?.is_empty() {
            return Err(permanent(multiple()));
        }
        Ok(result)
    } else {
        let delayed = decoder.flush_remaining().map_err(failed)?;
        if delayed.len() > 1 {
            return Err(permanent(multiple()));
        }
        Ok(consume(delayed.first()))
    }
}

/// The reference index owns slot order and the active parameter timeline.
/// In particular, never use a packet range as a substitute for a slice NAL.
fn inspect_picture(
    decoder: &mut Reconstructor,
    session: &AnalysisSession,
    id: FrameId,
    preview: Option<Preview<'_>>,
    selected: bool,
    capture: Option<&mut crate::prediction::Capture>,
    cancelled: impl FnMut() -> bool,
) -> Result<Option<AvcBlockMap>, String> {
    let picture = session.picture_references(id).ok_or_else(|| {
        session
            .reference_error(id)
            .unwrap_or("Missing AVC picture index")
            .to_owned()
    })?;
    if !selected && !picture.is_reference {
        return Ok(None);
    }
    let PictureDetails::Avc { prediction_poc, .. } = picture.details else {
        return Err("Missing AVC picture order count".into());
    };
    let [slice] = picture.slices.as_slice() else {
        return Err("AVC block inspection requires one slice per picture".into());
    };
    let unit = session
        .sub_unit(slice.sub_unit_id)
        .ok_or("Missing AVC slice")?;
    let nal = session
        .source
        .slice_bytes(unit.byte_range.clone())
        .map_err(|e| e.to_string())?;
    let parameters = session
        .avc_decoder_parameters(id)
        .ok_or("Missing AVC parameter sets")?;
    let lists = slice
        .lists
        .each_ref()
        .map(|list| list.iter().map(|slot| slot.map(|id| id.0)).collect());
    let preview = preview.ok_or("No AVC preview for reference verification")?;
    decoder
        .decode(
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
        .map_err(|error| format!("AVC frame #{} · {error}", id.0))
}

/// Replay standalone configuration records as well as in-band NALs. FLV
/// indexes children of avcC alongside their parent, while live tracks can
/// contain just the record. Consume its arrays exactly once in wire order.
fn append_access_unit(
    session: &AnalysisSession,
    frame: &MediaFrame,
    out: &mut Vec<u8>,
) -> Result<bool, String> {
    let mut has_picture = false;
    let mut append = |nalu: &[u8]| {
        has_picture |= nalu
            .first()
            .is_some_and(|header| matches!(header & 0x1f, 1..=5));
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nalu);
    };
    if matches!(session.format, InputFormat::Pcap | InputFormat::PcapNg) {
        for unit in h264_units(session, frame.id).ok_or("Incomplete AVC RTP access unit")? {
            match unit {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    append(
                        session
                            .source
                            .slice(layer_range)
                            .map_err(|e| e.to_string())?,
                    );
                }
                ByteBacking::Reassembled { bytes, .. } => append(&bytes),
                ByteBacking::Redacted { .. } | ByteBacking::Http { .. } => {
                    return Err("Unavailable AVC RTP payload".into());
                }
            }
        }
    } else {
        for sub in session.sub_units_of(frame.id) {
            let bytes = session
                .source
                .slice(sub.byte_range.clone())
                .map_err(|e| e.to_string())?;
            match sub.kind {
                SubUnitKind::AvcDecoderConfig => {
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
                SubUnitKind::H264Nalu { .. } => append(bytes),
                _ => {}
            }
        }
    }
    Ok(has_picture)
}

fn copy_yuv_source<S: YUVSource>(src: &S, pts_ms: i64, label: String) -> DecodedVideoFrame {
    let (w, h) = src.dimensions();
    let (y_stride, u_stride, v_stride) = src.strides();
    let uv_w = w.div_ceil(2);
    let uv_h = h.div_ceil(2);

    let y_src = src.y();
    let u_src = src.u();
    let v_src = src.v();

    let mut y_plane = Vec::with_capacity(w * h);
    for row in 0..h {
        let start = row * y_stride;
        y_plane.extend_from_slice(&y_src[start..start + w]);
    }

    let mut u_plane = Vec::with_capacity(uv_w * uv_h);
    let mut v_plane = Vec::with_capacity(uv_w * uv_h);
    for row in 0..uv_h {
        let u_start = row * u_stride;
        let v_start = row * v_stride;
        u_plane.extend_from_slice(&u_src[u_start..u_start + uv_w]);
        v_plane.extend_from_slice(&v_src[v_start..v_start + uv_w]);
    }

    DecodedVideoFrame {
        blocks: None,
        block_error: None,
        source_bit_depth: 8,
        width: w as u32,
        height: h as u32,
        y_plane,
        u_plane,
        v_plane,
        pts_ms,
        label,
    }
}
