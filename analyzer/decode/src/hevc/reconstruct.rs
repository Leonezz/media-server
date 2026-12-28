//! Feed indexed VCL units to the native decoder and check the resulting
//! picture identity before exposing preview samples or observations.

use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, PictureDetails, PictureReferences,
    ReferenceTarget, SliceKind,
};
use analyzer_core::{
    model::{BlockRect, PictureGeometry},
    presentation::FieldPair,
};
use analyzer_inputs::{DecoderParameters, HevcAccessUnit};
use analyzer_playback::{DecodePurpose, DecodedVideoFrame, PlaneLayout, VideoPlanes};
use codec_hevc::{
    decode::{
        AccessUnit, Capture, DecodeError, DecodedPicture, Decoder, Image, Inspection, Segment,
    },
    picture::ReferenceTarget as Target,
    slice::SliceType,
};

use wire_codec::{InspectFocus, SyntaxTree};

use crate::{errors::VideoIssue, prediction};

use super::{HevcBlockMap, decode_start, inputs::Probe};

pub(super) enum Request<'a> {
    Reference,
    Display {
        blocks: bool,
        capture: Option<&'a mut prediction::Capture>,
    },
    Syntax {
        segment: usize,
        focus: InspectFocus,
        tree: &'a mut Option<SyntaxTree>,
    },
}

#[derive(Clone, Default)]
pub(super) struct Reconstructor {
    decoder: Decoder,
    first: Option<FrameId>,
    /// A cold CRA starts with PicOrderCntMsb zero. All subsequent POCs and
    /// reference targets differ from the continuous index by this same shift.
    poc_shift: i64,
}

/// A projection is local to this reconstruction. No source buffers or
/// reassembly state enter the decoder's reusable reference cache.
pub(super) struct Reconstructed<'a> {
    pub decoded: DecodedPicture,
    input: HevcAccessUnit<'a>,
}

fn segments<'a>(
    session: &'a AnalysisSession,
    id: FrameId,
    picture: &PictureReferences,
    input: &HevcAccessUnit<'_>,
) -> Result<Vec<Segment<'a>>, VideoIssue> {
    let frame = session.frame(id).ok_or("Missing HEVC frame")?;
    let mut units = input.ordered();
    let mut segments = Vec::with_capacity(picture.slices.len());
    for slice in &picture.slices {
        let entry = loop {
            let entry = units.next().ok_or("Missing HEVC segment")?.map_err(|e| {
                analyzer_core::ReferenceError::at(
                    frame,
                    "hevc.segment",
                    Some(e.0),
                    "Missing HEVC segment",
                    e,
                )
            })?;
            if entry.unit.id == slice.sub_unit_id {
                break entry;
            }
        };
        let sets = session
            .hevc_parameter_sets(entry.unit.id)
            .ok_or("Missing HEVC parameter sets at the slice")?;
        let nal = entry.bytes()?;
        segments.push(Segment { sets, nal });
    }
    Ok(segments)
}

fn verify(
    index: &PictureReferences,
    decoded: &DecodedPicture,
    previous_shift: i64,
) -> Result<i64, VideoIssue> {
    let picture = &decoded.picture;
    let shift = if picture.reset {
        index
            .poc
            .checked_sub(picture.poc)
            .filter(|shift| {
                *shift == 0
                    || (!index.dpb.marking.is_random_access_reset()
                        && decoded
                            .cold_cra_period
                            .is_some_and(|period| shift % period == 0))
            })
            .ok_or("HEVC random access picture order disagrees with the index")?
    } else {
        previous_shift
    };
    let PictureDetails::ReferenceSet {
        pps_id,
        decode_start,
        temporal_id,
        output,
        timing,
        skipped_rasl,
        rps,
    } = &index.details
    else {
        return Err("Missing HEVC reference picture set".into());
    };
    if picture.poc.checked_add(shift) != Some(index.poc)
        || picture.pps_id != *pps_id
        || picture.decode_start.map(FrameId) != *decode_start
        || picture.temporal_id != *temporal_id
        || picture.output != *output
        || picture.timing.field_sequence() != timing.field_sequence
        || picture.skipped_rasl != *skipped_rasl
        || index.is_reference != picture.is_reference
        || index.slices.len() != picture.slices.len()
        || rps.len() != picture.rps.len()
    {
        return Err("HEVC picture identity disagrees with the index".into());
    }
    for (a, b) in index.slices.iter().zip(&picture.slices) {
        let kind = match b.slice_type {
            SliceType::I => SliceKind::I,
            SliceType::P => SliceKind::P,
            SliceType::B => SliceKind::B,
        };
        if a.dependent != b.dependent
            || a.slice_type != kind
            || a.lists.iter().zip(&b.lists).any(|(expected, actual)| {
                expected
                    .iter()
                    .copied()
                    .ne(actual.iter().map(|id| id.map(FrameId)))
            })
        {
            return Err("HEVC reference lists disagree with the indexed segment".into());
        }
    }
    for (a, b) in rps.iter().zip(&picture.rps) {
        let same = match (a.target, b.target) {
            (ReferenceTarget::ShortTerm(x), Target::ShortTerm(y))
            | (ReferenceTarget::LongTerm(x), Target::LongTerm(y)) => {
                y.checked_add(shift) == Some(x)
            }
            (ReferenceTarget::LongTermLsb(x), Target::LongTermLsb(y)) => x == y,
            _ => false,
        };
        // Unused prior-GOP references can be absent after a cold restart.
        let prior_gop = !b.used
            && b.id.is_none()
            && a.frame_id
                .zip(*decode_start)
                .is_some_and(|(id, anchor)| id < anchor);
        if !same || a.used != b.used || (!prior_gop && a.frame_id != b.id.map(FrameId)) {
            return Err("HEVC reference picture set disagrees with the index".into());
        }
    }
    Ok(shift)
}

impl Reconstructor {
    pub(super) fn push<'a>(
        &mut self,
        session: &'a AnalysisSession,
        frame: &MediaFrame,
        request: Request<'_>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Reconstructed<'a>>, VideoIssue> {
        let id = frame.id;
        if matches!(frame.kind, FrameKind::Config | FrameKind::Signaling) {
            return Ok(None);
        }
        let Some(picture) = session.picture_references(id) else {
            if let Some(error) = session.reference_error(id) {
                return Err(VideoIssue::from(error.clone()));
            }
            // A standalone parameter set, delimiter or SEI updates no pixels.
            return Ok(None);
        };
        let input = HevcAccessUnit::read(session, id)?;
        let segments = segments(session, id, picture, &input)?;
        // EOS/EOB close the preceding sequence outside the VCL units we
        // feed this decoder. The index accounts for these layer-specific
        // markers. A CRA following one is a fresh access point even during
        // continuous playback, unlike a CRA within the same open GOP.
        if picture.dpb.marking.is_random_access_reset() {
            *self = Self::default();
        }
        let mut receive;
        let (blocks, mut probe, inspect) = match request {
            Request::Reference => (false, None, None),
            Request::Display { blocks, capture } => {
                (blocks, capture.map(|c| Probe::new(c, self.poc_shift)), None)
            }
            Request::Syntax {
                segment,
                focus,
                tree,
            } => {
                receive = |page| *tree = Some(page);
                (
                    false,
                    None,
                    Some(Inspection {
                        segment,
                        focus: Some(focus),
                        receive: &mut receive,
                    }),
                )
            }
        };
        let capture = Capture {
            blocks,
            watch: probe.as_mut().map(Probe::watch),
            inspect,
        };
        let decoded = self
            .decoder
            .decode(
                AccessUnit {
                    id: id.0,
                    segments: &segments,
                },
                capture,
                cancelled,
            )
            .map_err(|e| match e {
                DecodeError::Cancelled => VideoIssue::Cancelled,
                error => VideoIssue::from(error),
            })?;
        let start = *self.first.get_or_insert(id);
        let Some(decoded) = decoded else {
            if decode_start(picture).is_none_or(|anchor| anchor < start) {
                return Ok(None);
            }
            return Err("HEVC skipped a required leading picture".into());
        };
        self.poc_shift = verify(picture, &decoded, self.poc_shift)?;
        if let Some(probe) = probe {
            probe.finish(&decoded, &segments)?;
        }
        Ok(Some(Reconstructed { decoded, input }))
    }
}

/// Each source has already passed the decoder's picture/POC checks. A
/// woven surface has neither a single coded checksum nor a single block map.
pub(super) fn weave(
    frame: &MediaFrame,
    pair: FieldPair,
    [first, second]: [&Image; 2],
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    if first.crop != second.crop
        || first.width != second.width
        || first.height != second.height
        || first.bit_depth != second.bit_depth
        || first.chroma_format != second.chroma_format
        || first.video_signal != second.video_signal
    {
        return Err("Incompatible HEVC display fields".into());
    }
    Ok(DecodedVideoFrame {
        planes: visible_planes(first, Some((pair, second)), cancelled)?,
        color: crate::video::h26x_color(first.video_signal),
        blocks: None,
        block_error: None,
        picture_hash: None,
        pts_ms: frame.pts_ms,
        label: format!(
            "{} (HEVC, {}-bit, paired fields)",
            frame.summary, first.bit_depth
        ),
    })
}

fn visible_planes(
    image: &Image,
    partner: Option<(FieldPair, &Image)>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<VideoPlanes, VideoIssue> {
    let (sub_w, sub_h) = image.chroma_format.sub_width_height_c(false);
    let layout = PlaneLayout::from_subsampling(!image.has_chroma(), sub_w == 2, sub_h == 2);
    let rows = if partner.is_some() { 2 } else { 1 };
    let width = image.crop.width as u32;
    let height = (image.crop.height as u32)
        .checked_mul(rows)
        .ok_or("Invalid HEVC display height")?;
    let planes = VideoPlanes::try_from_rows(
        (width, height),
        layout,
        image.bit_depth,
        |component| {
            let c = component as usize;
            let crop = image.component_crop(c);
            (0..crop.height as u32 * rows).map(move |row| {
                let (source, y) = if let Some((pair, other)) = partner {
                    let (id, local) = pair.source(row);
                    (if id == pair.first() { image } else { other }, local)
                } else {
                    (image, row)
                };
                let start = (crop.y + y as usize) * source.stride(c) + crop.x;
                &source.planes[c][start..start + crop.width]
            })
        },
        cancelled,
    )?;
    if partner.is_some() && layout == PlaneLayout::Yuv420 {
        // Chroma rows alternate independently. A 2x2 group belongs to a
        // single field, not to vertically adjacent lines of the woven image.
        let geometry = PictureGeometry {
            coded_width: width,
            coded_height: height,
            crop: BlockRect {
                x: 0,
                y: 0,
                width,
                height,
            },
        };
        return Ok(planes.with_field_chroma(geometry, (width, height), vec![true])?);
    }
    Ok(planes)
}

pub(super) fn preview(
    session: &AnalysisSession,
    frame: &MediaFrame,
    Reconstructed { decoded, input }: Reconstructed<'_>,
    purpose: DecodePurpose,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    let image = decoded.image;
    let picture_hash = match purpose {
        DecodePurpose::Thumbnail => None,
        DecodePurpose::Analysis | DecodePurpose::Preview(_) => {
            super::hash::check(session, frame, &input, &image, cancelled)?
        }
    };
    let depth = image.bit_depth;
    let planes = visible_planes(&image, None, cancelled)?;
    Ok(DecodedVideoFrame {
        planes,
        color: crate::video::h26x_color(image.video_signal),
        blocks: decoded.blocks.map(HevcBlockMap::new).map(|map| {
            let geometry = map.picture_geometry();
            crate::blocks::indexed(map, geometry, session, frame.id)
        }),
        block_error: None,
        picture_hash,
        pts_ms: frame.pts_ms,
        label: format!("{} (HEVC, {}-bit)", frame.summary, depth),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (AnalysisSession, Vec<FrameId>) {
        let session = analyzer_inputs::Inputs::from_source(
            analyzer_core::ByteSource::from_bytes(
                "slices.h265",
                include_bytes!("../../tests/open_gop.h265")
                    .as_slice()
                    .into(),
            ),
            analyzer_inputs::formats::HEVC_ANNEX_B,
        )
        .unwrap();
        let frames = session
            .frames
            .iter()
            .filter(|f| session.picture_references(f.id).is_some())
            .map(|f| f.id)
            .collect();
        (session, frames)
    }

    fn picture(
        decoder: &mut Reconstructor,
        session: &AnalysisSession,
        id: FrameId,
    ) -> DecodedPicture {
        decoder
            .push(
                session,
                session.frame(id).unwrap(),
                Request::Display {
                    blocks: true,
                    capture: None,
                },
                &mut || false,
            )
            .unwrap()
            .unwrap()
            .decoded
    }

    #[test]
    fn source_index_must_agree_with_each_slice_and_decoded_reference() {
        let (session, ids) = sample();
        let mut decoder = Reconstructor::default();
        let first = picture(&mut decoder, &session, ids[0]);
        let idr = session.picture_references(ids[0]).unwrap();
        assert_eq!(verify(idr, &first, 256).unwrap(), 0);
        let mut wrong = idr.clone();
        wrong.poc += 256;
        assert!(verify(&wrong, &first, 0).is_err());
        let second = picture(&mut decoder, &session, ids[1]);
        let index = session.picture_references(ids[1]).unwrap();
        let reject = |change: fn(&mut PictureReferences)| {
            let mut wrong = index.clone();
            change(&mut wrong);
            assert!(verify(&wrong, &second, 0).is_err());
        };
        reject(|i| i.poc += 1);
        reject(|i| i.is_reference = !i.is_reference);
        reject(|i| i.slices.truncate(1));
        reject(|i| i.slices[1].dependent = true);
        reject(|i| i.slices[1].lists[0][0] = None);
        reject(|i| {
            if let PictureDetails::ReferenceSet { pps_id, .. } = &mut i.details {
                *pps_id += 1;
            }
        });
        reject(|i| {
            if let PictureDetails::ReferenceSet { rps, .. } = &mut i.details {
                rps[0].frame_id = None;
            }
        });
        reject(|i| {
            if let PictureDetails::ReferenceSet { rps, .. } = &mut i.details {
                rps[0].used = !rps[0].used;
            }
        });
        let input = HevcAccessUnit::read(&session, ids[0]).unwrap();
        assert!(segments(&session, ids[0], index, &input).is_err());
    }

    #[test]
    fn only_complete_poc_cycles_are_ambiguous_after_a_cold_cra() {
        let (session, ids) = sample();
        let cra = picture(&mut Reconstructor::default(), &session, ids[5]);
        let period = cra.cold_cra_period.unwrap();
        for shift in [1, period, -period] {
            let mut index = session.picture_references(ids[5]).unwrap().clone();
            index.poc += shift;
            let PictureDetails::ReferenceSet { rps, .. } = &mut index.details else {
                unreachable!()
            };
            for entry in rps {
                match &mut entry.target {
                    ReferenceTarget::LongTermLsb(_) => {}
                    ReferenceTarget::ShortTerm(x) | ReferenceTarget::LongTerm(x) => *x += shift,
                }
            }
            if shift == 1 {
                assert!(verify(&index, &cra, 0).is_err());
            } else {
                assert_eq!(verify(&index, &cra, 0).unwrap(), shift);
            }
        }
    }

    #[test]
    fn crop_clips_visible_cells_but_keeps_coded_ctu_and_slice_indices() {
        let (session, ids) = sample();
        let original = picture(&mut Reconstructor::default(), &session, ids[0]);
        let mut raw = original.blocks.unwrap();
        assert_eq!((raw.width, raw.height), (96, 64));
        raw.crop = codec_hevc::decode::Rect {
            x: 2,
            y: 2,
            width: 92,
            height: 60,
        };
        let blocks = HevcBlockMap::new(raw);
        let first = blocks.at(0, 0).unwrap();
        assert_eq!(first.cell, prediction::rect(0, 0, 2, 2));
        assert_eq!(first.ctu, prediction::rect(0, 0, 30, 30));
        assert_eq!(blocks.at(0, 29).unwrap().slice_index, 0);
        assert_eq!(blocks.at(0, 30).unwrap().slice_index, 1);
        let last = blocks.at(91, 59).unwrap();
        assert_eq!(last.cell, prediction::rect(90, 58, 2, 2));
        assert_eq!(last.ctu_address, 5);
        assert_eq!(last.slice_index, 1);
        assert_eq!(blocks.at(92, 0), None);
        assert_eq!(blocks.at(0, 60), None);
        crate::blocks::assert_prediction_grid(&blocks, 92, 60);
    }
}
