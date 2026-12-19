//! HEVC picture reconstruction. The codec index owns parameter selection,
//! access-unit boundaries and open-GOP dependencies, independently of pixels.

mod blocks;
mod inputs;
mod reconstruct;
mod trace;

use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, FrameKind, MediaFrame, PictureDetails, PictureReferences,
    SourceId, TrackId,
};
use codec_hevc::picture::Reference;

use crate::DecodedVideoFrame;
pub use blocks::{HevcBlock, HevcBlockMap};
use reconstruct::{AccessUnit, CodedSegment, Output, Reconstructor};

#[derive(Default)]
pub(crate) struct HevcDecoder {
    replay: Option<Box<Replay>>,
}

struct Replay {
    decoder: Reconstructor,
    source: SourceId,
    revision: u64,
    track: TrackId,
    start: FrameId,
    position: Position,
}

#[derive(Clone, Copy)]
enum Position {
    Start,
    Before(FrameId),
    After(FrameId),
}

fn decode_start(picture: &PictureReferences) -> Option<FrameId> {
    match picture.details {
        PictureDetails::Hevc { decode_start, .. } => decode_start,
        _ => None,
    }
}

impl HevcDecoder {
    pub(crate) fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        inspect_blocks: bool,
        mut capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, String> {
        let picture = session.picture_references(target.id).ok_or_else(|| {
            session
                .reference_error(target.id)
                .map(ToString::to_string)
                .unwrap_or_else(|| "Missing HEVC slice or parameter sets".to_owned())
        })?;
        let start = decode_start(picture)
            .ok_or("HEVC RASL skipped at random access: preceding GOP unavailable")?;

        let ids = session.track_frames(target.track_id);
        let anchor = ids.partition_point(|&id| id < start);
        // Retain the previous GOP across a sequential CRA, including any
        // intervening parameter sets. Jumping over a picture invalidates that
        // history, even when the new anchor can decode without it.
        let continuous = |last| {
            last >= start
                || ids
                    .range(..anchor)
                    .rev()
                    .take_while(|&&id| id > last)
                    .all(|&id| {
                        session.frame(id).is_some_and(|frame| {
                            !frame.is_corrupted
                                && matches!(frame.kind, FrameKind::Config | FrameKind::Signaling)
                        })
                    })
        };
        // Taking the cursor makes cancellation or a partially decoded slice
        // discard the entire prediction state. Publish only after a full AU.
        let mut replay = self
            .replay
            .take()
            .filter(|r| {
                r.source == session.source_id
                    && r.track == target.track_id
                    && (r.revision == session.revision || session.extends_revision(r.revision))
                    && match r.position {
                        Position::Before(id) => r.start == start && id <= target.id,
                        Position::After(last) => {
                            r.start <= start && last < target.id && continuous(last)
                        }
                        Position::Start => false,
                    }
            })
            .unwrap_or_else(|| {
                Box::new(Replay {
                    decoder: Reconstructor::default(),
                    source: session.source_id,
                    revision: session.revision,
                    track: target.track_id,
                    start,
                    position: Position::Start,
                })
            });
        let cold = matches!(replay.position, Position::Start);
        let begin = match replay.position {
            Position::Before(next) => ids.partition_point(|&id| id < next),
            Position::After(last) if last >= start => ids.partition_point(|&id| id <= last),
            _ => anchor,
        };
        for &id in ids.range(begin..).take_while(|&&id| id <= target.id) {
            if cancelled() {
                return Err("HEVC seek cancelled".into());
            }
            let mut permanent = |reason: String| {
                if cold && id != target.id {
                    *blocked = Some(id);
                }
                reason
            };
            let frame = session.frame(id).ok_or("Missing HEVC access unit")?;
            if frame.kind == FrameKind::Signaling {
                continue;
            }
            if frame.is_corrupted || frame.codec != CodecKind::Hevc {
                return Err(permanent(format!(
                    "Cannot replay HEVC across damaged or incompatible frame #{}",
                    id.0
                )));
            }
            let Some(picture) = session.picture_references(id) else {
                if let Some(error) = session.reference_error(id) {
                    return Err(permanent(format!("HEVC frame #{}: {error}", id.0)));
                }
                // Standalone parameter sets, SEI and delimiters have no pixels.
                continue;
            };
            // Starting at a CRA omits its leading RASLs. Seeking directly to
            // one of them instead starts at the previous IRAP, when available.
            if decode_start(picture).is_none_or(|anchor| anchor < start) {
                // A later RASL may need the picture we just omitted.
                replay.start = start;
                continue;
            }
            let unit = access_unit(session, id, picture).map_err(&mut permanent)?;
            let output = if id != target.id {
                Output::ReferenceOnly
            } else if inspect_blocks {
                Output::Inspect
            } else {
                Output::Preview
            };
            let decoded = replay
                .decoder
                .decode(
                    unit,
                    output,
                    capture.as_deref_mut().filter(|_| id == target.id),
                    &mut cancelled,
                )
                .map_err(|e| {
                    let reason = format!("HEVC frame #{}: {e}", id.0);
                    match e {
                        rusty_h265::Error::InvalidData(_)
                        | rusty_h265::Error::Unsupported(_)
                        | rusty_h265::Error::Unimplemented(_) => permanent(reason),
                        _ => reason,
                    }
                })?;
            if let Some(preview) = decoded {
                replay.position = if capture.is_some() {
                    replay.start = start;
                    Position::Before(id)
                } else {
                    Position::After(id)
                };
                replay.revision = session.revision;
                self.replay = Some(replay);
                let [y_plane, u_plane, v_plane] = preview.planes;
                return Ok(DecodedVideoFrame {
                    width: preview.width,
                    height: preview.height,
                    source_bit_depth: preview.bit_depth,
                    blocks: preview
                        .blocks
                        .map(crate::VideoBlockMap::Hevc)
                        .map(Into::into),
                    block_error: None,
                    y_plane,
                    u_plane,
                    v_plane,
                    pts_ms: target.pts_ms,
                    label: format!("{} (HEVC, {}-bit)", target.summary, preview.bit_depth),
                });
            }
        }
        Err("No HEVC picture for the requested frame".into())
    }
}

/// The container index strips the start code or length prefix and selects
/// the active parameter sets at the first segment. Translate session IDs back
/// to the opaque IDs originally supplied to the codec's picture tracker.
fn access_unit<'a>(
    session: &'a AnalysisSession,
    id: FrameId,
    picture: &PictureReferences,
) -> Result<AccessUnit<'a>, String> {
    let PictureDetails::Hevc { rps, .. } = &picture.details else {
        return Err("Missing HEVC reference picture set".into());
    };
    let parameters = session
        .hevc_decoder_parameters(id)
        .ok_or("Missing HEVC SPS or PPS")?;
    let rps = rps
        .iter()
        .map(|r| Reference {
            id: r.frame_id.map(|id| id.0),
            target: r.target,
            used: r.used,
        })
        .collect();
    let mut segments = Vec::with_capacity(picture.slices.len());
    for slice in &picture.slices {
        let unit = session
            .sub_unit(slice.sub_unit_id)
            .ok_or("Missing HEVC slice")?;
        let nal = session
            .source
            .slice_bytes(unit.byte_range.clone())
            .map_err(|e| e.to_string())?;
        let [l0, l1] = slice.lists.each_ref().map(|list| {
            list.iter()
                .map(|slot| slot.map(|id| id.0))
                .collect::<Option<Vec<_>>>()
        });
        let missing = || format!("Missing HEVC reference for frame #{}", id.0);
        segments.push(CodedSegment {
            nal,
            lists: [l0.ok_or_else(missing)?, l1.ok_or_else(missing)?],
        });
    }
    Ok(AccessUnit {
        id: id.0,
        poc: picture.poc,
        parameters,
        rps,
        segments,
    })
}
