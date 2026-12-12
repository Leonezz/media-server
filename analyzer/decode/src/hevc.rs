//! HEVC picture reconstruction. The codec index owns parameter selection,
//! access-unit boundaries and open-GOP dependencies, independently of pixels.

use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, MediaFrame, PictureDetails, PictureReferences, SourceId,
    TrackId,
};
use codec_hevc::{
    picture::Reference,
    reconstruct::{AccessUnit, CodedSegment, Output, Reconstructor},
};

use crate::DecodedVideoFrame;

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
    last: Option<FrameId>,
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
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<DecodedVideoFrame, String> {
        let picture = session.picture_references(target.id).ok_or_else(|| {
            session
                .reference_error(target.id)
                .unwrap_or("Missing HEVC slice or parameter sets")
                .to_owned()
        })?;
        let start = decode_start(picture)
            .ok_or("HEVC RASL skipped at random access: preceding GOP unavailable")?;

        // Taking the cursor makes cancellation or a partially decoded slice
        // discard the entire prediction state. Publish only after a full AU.
        let mut replay = self
            .replay
            .take()
            .filter(|r| {
                r.source == session.source_id
                    && r.track == target.track_id
                    && (r.revision == session.revision
                        || session.append_base_revision() == Some(r.revision))
                    && r.start == start
                    && r.last.is_some_and(|id| id < target.id)
            })
            .unwrap_or_else(|| {
                Box::new(Replay {
                    decoder: Reconstructor::default(),
                    source: session.source_id,
                    revision: session.revision,
                    track: target.track_id,
                    start,
                    last: None,
                })
            });
        let ids = session.track_frames(target.track_id);
        let begin = ids.partition_point(|&id| replay.last.map_or(id < start, |last| id <= last));
        for &id in ids.range(begin..).take_while(|&&id| id <= target.id) {
            if cancelled() {
                return Err("HEVC seek cancelled".into());
            }
            let frame = session.frame(id).ok_or("Missing HEVC access unit")?;
            if frame.is_corrupted || frame.codec != CodecKind::Hevc {
                return Err(format!(
                    "Cannot replay HEVC across damaged or incompatible frame #{}",
                    id.0
                ));
            }
            let Some(picture) = session.picture_references(id) else {
                if let Some(error) = session.reference_error(id) {
                    return Err(format!("HEVC frame #{}: {error}", id.0));
                }
                // Standalone parameter sets, SEI and delimiters have no pixels.
                continue;
            };
            // Starting at a CRA omits its leading RASLs. Seeking directly to
            // one of them instead starts at the previous IRAP, when available.
            if decode_start(picture).is_none_or(|anchor| anchor < start) {
                continue;
            }
            let unit = access_unit(session, id, picture)?;
            let output = if id != target.id {
                Output::ReferenceOnly
            } else if inspect_blocks {
                Output::Inspect
            } else {
                Output::Preview
            };
            let decoded = replay
                .decoder
                .decode(unit, output, &mut cancelled)
                .map_err(|e| format!("HEVC frame #{}: {e}", id.0))?;
            if let Some(preview) = decoded {
                replay.last = Some(id);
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
