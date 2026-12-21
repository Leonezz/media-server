//! HEVC picture reconstruction. The codec index owns parameter selection,
//! access-unit boundaries and open-GOP dependencies, independently of pixels.

use analyzer_inputs::DecoderParameters;
mod blocks;
mod inputs;
mod reconstruct;
mod trace;

use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, PictureDetails, PictureReferences, SourceId,
    TrackId,
};
use codec_hevc::picture::Reference;

use crate::{DecodedVideoFrame, FrameError, errors::VideoIssue};
pub(crate) use blocks::HevcBlockError;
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
        PictureDetails::ReferenceSet { decode_start, .. } => decode_start,
        _ => None,
    }
}

fn permanent_failure(error: &VideoIssue) -> bool {
    use rusty_h265::Error;
    matches!(error, VideoIssue::MissingCtu(_) | VideoIssue::HevcBlocks(_))
        || matches!(
            yams_diagnostics::find_source::<Error>(error),
            Some(Error::InvalidData(_) | Error::Unsupported(_) | Error::Unimplemented(_))
        )
}

impl crate::video::PictureDecoder for HevcDecoder {
    fn supports_thumbnail(&self, session: &AnalysisSession, id: FrameId) -> bool {
        session.picture_references(id).is_some_and(|p| {
            decode_start(p).is_some() && !p.skipped_rasl() && p.missing_slot_count() == 0
        })
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: analyzer_playback::DecodePurpose,
        mut capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let picture = session.picture_references(target.id).ok_or_else(|| {
            match session.reference_error(target.id) {
                Some(error) => VideoIssue::from(error.clone()),
                None => VideoIssue::Invalid("Missing HEVC slice or parameter sets"),
            }
            .at(target.id, "hevc.index")
        })?;
        let start = decode_start(picture).ok_or_else(|| {
            VideoIssue::Invalid("HEVC RASL skipped at random access: preceding GOP unavailable")
                .at(target.id, "hevc.seek")
        })?;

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
                return Err(VideoIssue::Cancelled.at(id, "hevc.seek"));
            }
            let mut permanent = || {
                if cold && id != target.id {
                    *blocked = Some(id);
                }
            };
            let frame = session.frame(id).ok_or_else(|| {
                VideoIssue::Invalid("Missing HEVC access unit").at(id, "hevc.input")
            })?;
            if frame.kind == FrameKind::Signaling {
                continue;
            }
            if frame.is_corrupted || frame.codec != analyzer_inputs::codecs::HEVC {
                permanent();
                return Err(VideoIssue::Invalid(
                    "Cannot replay HEVC across damaged or incompatible frame",
                )
                .at(id, "hevc.input"));
            }
            let Some(picture) = session.picture_references(id) else {
                if let Some(error) = session.reference_error(id) {
                    permanent();
                    return Err(VideoIssue::from(error.clone()).at(id, "hevc.index"));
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
            let unit = access_unit(session, id, picture).map_err(|error| {
                permanent();
                error.at(id, "hevc.input")
            })?;
            let output = if id != target.id {
                Output::ReferenceOnly
            } else if purpose != analyzer_playback::DecodePurpose::Thumbnail {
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
                .map_err(|error| {
                    if permanent_failure(&error) {
                        permanent();
                    }
                    error.at(id, "hevc.decode")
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
                    layout: analyzer_playback::PlaneLayout::Yuv420,
                    width: preview.width,
                    height: preview.height,
                    matrix: analyzer_playback::frame::YuvMatrix::Bt709,
                    source_bit_depth: preview.bit_depth,
                    blocks: preview.blocks.map(|map| {
                        let geometry = map.picture_geometry();
                        crate::blocks::indexed(map, geometry, session, id)
                    }),
                    block_error: None,
                    y_plane,
                    u_plane,
                    v_plane,
                    pts_ms: target.pts_ms,
                    label: format!("{} (HEVC, {}-bit)", target.summary, preview.bit_depth),
                });
            }
        }
        Err(
            VideoIssue::Invalid("No HEVC picture for the requested frame")
                .at(target.id, "hevc.output"),
        )
    }
}

/// The container index strips the start code or length prefix and selects
/// the active parameter sets at the first segment. Translate session IDs back
/// to the opaque IDs originally supplied to the codec's picture tracker.
fn access_unit<'a>(
    session: &'a AnalysisSession,
    id: FrameId,
    picture: &PictureReferences,
) -> Result<AccessUnit<'a>, VideoIssue> {
    let PictureDetails::ReferenceSet { rps, .. } = &picture.details else {
        return Err("Missing HEVC reference picture set".into());
    };
    let parameters = session
        .hevc_decoder_parameters(id)
        .ok_or("Missing HEVC SPS or PPS")?;
    let rps = rps
        .iter()
        .map(|r| Reference {
            id: r.frame_id.map(|id| id.0),
            target: match r.target {
                analyzer_core::ReferenceTarget::ShortTerm(n) => {
                    codec_hevc::picture::ReferenceTarget::ShortTerm(n)
                }
                analyzer_core::ReferenceTarget::LongTerm(n) => {
                    codec_hevc::picture::ReferenceTarget::LongTerm(n)
                }
                analyzer_core::ReferenceTarget::LongTermLsb(n) => {
                    codec_hevc::picture::ReferenceTarget::LongTermLsb(n)
                }
            },
            used: r.used,
        })
        .collect();
    let mut segments = Vec::with_capacity(picture.slices.len());
    for slice in &picture.slices {
        let unit = session
            .sub_unit(slice.sub_unit_id)
            .ok_or("Missing HEVC slice")?;
        let nal = session.source.slice_bytes(unit.byte_range.clone())?;
        let [l0, l1] = slice.lists.each_ref().map(|list| {
            list.iter()
                .map(|slot| slot.map(|id| id.0))
                .collect::<Option<Vec<_>>>()
        });
        let missing = || VideoIssue::Invalid("Missing HEVC reference");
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
