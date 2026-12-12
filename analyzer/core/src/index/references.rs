//! Project codec-owned picture state into stable session IDs in decoding
//! order. Appended snapshots share completed pictures and fork each track's DPB.

use std::{fmt, sync::Arc};

use codec_h264::{
    errors::H264CodecError, nalu_type::NALUType, picture::PictureTracker, slice::SliceType,
};
use imbl::HashMap;

use super::parameters::{ParameterTimeline, VideoParameters};
use crate::{
    AnalysisSession, ByteSource, FrameId, MediaFrame, SnapshotVec, SubUnit, SubUnitId, SubUnitKind,
    TrackId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureReferences {
    pub poc: i64,
    pub frame_num: u16,
    pub is_reference: bool,
    pub slices: Vec<SliceReferences>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceReferences {
    pub sub_unit_id: SubUnitId,
    pub slice_type: SliceType,
    /// Candidate frame IDs by active reference index. A missing entry does
    /// not shift later slots. Actual block usage requires slice-data decoding.
    pub lists: [Vec<Option<FrameId>>; 2],
}

impl fmt::Display for PictureReferences {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = if self.is_reference {
            "reference"
        } else {
            "non-reference"
        };
        write!(
            f,
            "POC {} · frame_num {} · {status}",
            self.poc, self.frame_num
        )
    }
}

impl fmt::Display for SliceReferences {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.slice_type)?;
        for (i, slots) in self.lists.iter().enumerate() {
            if slots.is_empty() {
                continue;
            }
            write!(f, " · L{i} [")?;
            for (index, slot) in slots.iter().enumerate() {
                if index > 0 {
                    f.write_str(", ")?;
                }
                match slot {
                    Some(id) => write!(f, "#{}", id.0)?,
                    None => f.write_str("?")?,
                }
            }
            f.write_str("]")?;
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct ReferenceIndex {
    tracks: HashMap<TrackId, PictureTracker>,
    pictures: HashMap<FrameId, Result<Arc<PictureReferences>, Arc<str>>>,
}

impl ReferenceIndex {
    pub(super) fn observe(
        &mut self,
        frame: &MediaFrame,
        units: &SnapshotVec<SubUnit>,
        source: &ByteSource,
        parameters: Option<&ParameterTimeline>,
    ) {
        let track = frame.track_id;
        if frame.is_corrupted {
            self.tracks.remove(&track);
            self.pictures
                .insert(frame.id, Err("damaged AVC access unit".into()));
            return;
        }
        let mut slices = Vec::new();
        let mut sequence_end = false;
        for unit in frame
            .sub_units
            .iter()
            .filter_map(|id| units.get(id.0 as usize))
        {
            match unit.kind {
                SubUnitKind::AvcDecoderConfig => {
                    self.tracks.remove(&track);
                    return;
                }
                SubUnitKind::H264Nalu { nal_type } => {
                    let ty = NALUType::from_header_byte(nal_type);
                    if ty.is_vcl() {
                        slices.push(unit);
                    } else if matches!(ty, NALUType::EndOfSequence | NALUType::EndOfStream) {
                        sequence_end = true;
                    }
                }
                _ => {}
            }
        }
        if !slices.is_empty() {
            let headers = slices.iter().map(|unit| {
                let params = parameters.map_or(&VideoParameters::Missing, |timeline| {
                    timeline.at(unit.byte_range.start)
                });
                let bytes = source
                    .slice_bytes(unit.byte_range.clone())
                    .map_err(|e| H264CodecError::SyntaxError(e.to_string()))?;
                params.avc().parse_slice(&bytes)
            });
            let result = self
                .tracks
                .entry(track)
                .or_default()
                .push(frame.id.0, headers)
                .map(|picture| {
                    Arc::new(PictureReferences {
                        poc: picture.poc,
                        frame_num: picture.frame_num,
                        is_reference: picture.is_reference,
                        slices: picture
                            .slices
                            .into_iter()
                            .zip(slices)
                            .map(|(slice, unit)| SliceReferences {
                                sub_unit_id: unit.id,
                                slice_type: slice.slice_type,
                                lists: slice.lists.map(|list| {
                                    list.into_iter().map(|id| id.map(FrameId)).collect()
                                }),
                            })
                            .collect(),
                    })
                })
                .map_err(|e| Arc::from(e.to_string()));
            self.pictures.insert(frame.id, result);
        }
        if sequence_end {
            self.tracks.remove(&track);
        }
    }
}

impl AnalysisSession {
    /// None for non-pictures or if the current prediction chain is unavailable.
    pub fn picture_references(&self, id: FrameId) -> Option<&PictureReferences> {
        self.index.references.pictures.get(&id)?.as_deref().ok()
    }

    pub fn reference_error(&self, id: FrameId) -> Option<&str> {
        self.index
            .references
            .pictures
            .get(&id)?
            .as_ref()
            .err()
            .map(AsRef::as_ref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FilterExpr, InputFormat, SessionBuilder, SessionOrigin, ingest::annexb::ingest_annexb,
    };

    // Slice header prefixes from libx264 in decoding order, POC 0, 6, 2.
    const SPS: &[u8] = &[
        0x67, 0x64, 0, 0x0a, 0xac, 0xd3, 8, 0x36, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3, 0, 0xc8,
        0x3c, 0x48, 0x94, 0xe0,
    ];
    const PPS: &[u8] = &[0x68, 0xea, 0xa3, 0xcb, 0x22, 0xc0];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0xcf, 0xcc];
    const P: &[u8] = &[0x41, 0x9a, 0x26, 0xc8, 0x4b, 0xff];
    const B: &[u8] = &[0x01, 0x9e, 0x42, 0xf2, 0x16, 0xff];
    const AUD: &[u8] = &[9, 0x10];

    fn source(nalus: &[&[u8]]) -> ByteSource {
        let mut raw = Vec::new();
        for nal in nalus {
            raw.extend_from_slice(&[0, 0, 1]);
            raw.extend_from_slice(nal);
        }
        ByteSource::from_bytes("bframes.h264", raw.into())
    }

    #[test]
    fn b_slice_lists_map_to_picture_ids_and_keep_nal_identity() {
        let bytes = source(&[
            SPS,
            PPS,
            IDR,
            P,
            AUD,
            B,
            &[0x01, 0x0c, 0x9e, 0x42, 0xf2, 0x15, 0xff],
        ]);
        let session = AnalysisSession::from_source(bytes, InputFormat::AnnexBH264).unwrap();
        assert_eq!(session.frames.len(), 5);
        let picture = session.picture_references(FrameId(4)).unwrap();
        assert_eq!(picture.poc, 2);
        assert!(!picture.is_reference);
        assert_eq!(picture.slices.len(), 2);
        for (i, slice) in picture.slices.iter().enumerate() {
            assert_eq!(slice.sub_unit_id, session.frames[4].sub_units[i + 1]);
            assert_eq!(
                slice.lists,
                [vec![Some(FrameId(2))], vec![Some(FrameId(3))]]
            );
            assert_eq!(slice.to_string(), "B · L0 [#2] · L1 [#3]");
        }
        let filter = FilterExpr::parse("frame.poc == 2 && frame.reference == false")
            .unwrap()
            .unwrap();
        let found: Vec<_> = session
            .frames
            .iter()
            .filter(|f| filter.matches(f, &session))
            .map(|f| f.id)
            .collect();
        assert_eq!(found, [FrameId(4)]);
        assert_eq!(session.picture_references(FrameId(3)).unwrap().poc, 6);
        assert!(session.picture_references(FrameId(0)).is_none());
        assert!(session.reference_error(FrameId(0)).is_none());
    }

    #[test]
    fn snapshots_fork_per_track_and_replay_late_damage() {
        let bytes = source(&[SPS, PPS, IDR, SPS, PPS, IDR, P, AUD, P, B, AUD, B]);
        let mut draft = ingest_annexb(&bytes, false).unwrap();
        let mut other = draft.tracks[0].clone();
        other.id = TrackId(1);
        draft.tracks.push(other);
        for i in [3, 4, 5, 7, 9] {
            draft.frames[i].track_id = TrackId(1);
        }
        let mut builder =
            SessionBuilder::new(InputFormat::AnnexBH264, SessionOrigin::LiveTransport);
        let tail = draft.frames.split_off(6);
        let prefix = builder.snapshot_appended(bytes.clone(), &mut draft);
        for frame in tail {
            draft.frames.push(frame);
        }
        let appended = builder.snapshot_appended(bytes.clone(), &mut draft);
        assert_eq!(appended.append_base_revision(), Some(prefix.revision));
        assert!(prefix.picture_references(FrameId(8)).is_none());
        let offline = SessionBuilder::new(InputFormat::AnnexBH264, SessionOrigin::Recording)
            .finish(bytes.clone(), draft.clone());
        for (i, idr, p) in [(8, 2, 6), (9, 5, 7)] {
            let picture = appended.picture_references(FrameId(i)).unwrap();
            assert_eq!(
                picture.slices[0].lists,
                [vec![Some(FrameId(idr))], vec![Some(FrameId(p))]]
            );
            assert_eq!(Some(picture), offline.picture_references(FrameId(i)));
        }
        draft.frames[6].is_corrupted = true;
        builder.reset_diagnostics();
        let replay = builder.snapshot_appended(bytes, &mut draft);
        assert!(replay.reference_error(FrameId(6)).is_some());
        assert!(replay.reference_error(FrameId(8)).is_some());
        assert!(appended.picture_references(FrameId(8)).is_some());
        assert_eq!(
            replay.picture_references(FrameId(9)),
            appended.picture_references(FrameId(9))
        );
    }

    #[test]
    fn discontinuity_invalidates_only_until_next_idr() {
        for invalid in [&[0x41][..], &[0x42, 0x80], &[10, 0x80]] {
            let bytes = source(&[SPS, PPS, IDR, invalid, P, IDR, P]);
            let session = AnalysisSession::from_source(bytes, InputFormat::AnnexBH264).unwrap();
            let last = session.frames.last().unwrap().id;
            assert!(session.reference_error(FrameId(last.0 - 2)).is_some());
            let picture = session.picture_references(last).unwrap();
            assert_eq!(picture.slices[0].lists[0], [Some(FrameId(last.0 - 1))]);
        }
    }
}
