//! Project codec-owned picture state into stable session IDs in decoding
//! order. Appended snapshots share completed pictures and fork each track's DPB.

mod dpb;

pub use dpb::{DpbAction, DpbChange, DpbEntry, DpbMarking, DpbSlot, DpbTransition};

use std::{fmt, sync::Arc};

use codec_h264::{nalu_type::NALUType, picture as avc};
use codec_hevc::{
    nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType},
    picture as hevc,
};
use imbl::HashMap;
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason};

use super::parameters::{ParameterTimeline, VideoParameters};
use crate::{
    AnalysisSession, ByteSource, CodecKind, FrameId, MediaFrame, SnapshotVec, SubUnit, SubUnitId,
    SubUnitKind, TrackId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureReferences {
    pub poc: i64,
    pub details: PictureDetails,
    /// For HEVC this is relative to the picture's temporal sub-layer.
    pub is_reference: bool,
    pub dpb: DpbTransition,
    pub slices: Vec<SliceReferences>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PictureDetails {
    Avc {
        frame_num: u16,
        /// Current picture's POC before MMCO 5 resets the stored POC to zero.
        prediction_poc: i64,
    },
    Hevc {
        pps_id: u8,
        decode_start: Option<FrameId>,
        temporal_id: u8,
        skipped_rasl: bool,
        rps: Vec<HevcReference>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HevcReference {
    pub target: hevc::ReferenceTarget,
    pub frame_id: Option<FrameId>,
    pub used: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceKind {
    I,
    P,
    B,
    SP,
    SI,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceReferences {
    pub sub_unit_id: SubUnitId,
    pub slice_type: SliceKind,
    pub dependent: bool,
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
        write!(f, "POC {} · ", self.poc)?;
        match &self.details {
            PictureDetails::Avc { frame_num, .. } => write!(f, "frame_num {frame_num} · {status}"),
            PictureDetails::Hevc {
                temporal_id,
                skipped_rasl,
                ..
            } => {
                write!(f, "TID {temporal_id} · sub-layer {status}")?;
                if *skipped_rasl {
                    f.write_str(" · RASL skipped at random access")?;
                }
                Ok(())
            }
        }
    }
}

impl PictureReferences {
    fn slots(&self) -> impl Iterator<Item = &Option<FrameId>> {
        self.slices.iter().flat_map(|s| s.lists.iter().flatten())
    }

    /// Count unavailable active L0/L1 slots across every slice segment,
    /// including repetitions. A retained RPS entry alone is not a slot.
    pub fn missing_slot_count(&self) -> usize {
        self.slots().filter(|slot| slot.is_none()).count()
    }

    /// Leading pictures skipped when decoding from a random access point can
    /// refer outside the capture. Their lists remain available for inspection.
    pub fn skipped_rasl(&self) -> bool {
        matches!(
            self.details,
            PictureDetails::Hevc {
                skipped_rasl: true,
                ..
            }
        )
    }

    /// The RPS includes pictures retained for later use even when no active
    /// list selects them. Keep absolute POCs distinct from LSB-only targets.
    pub fn rps_summary(&self) -> Option<String> {
        use hevc::ReferenceTarget::*;
        let PictureDetails::Hevc { rps, .. } = &self.details else {
            return None;
        };
        if rps.is_empty() {
            return Some("RPS: empty".to_owned());
        }
        let entries = rps
            .iter()
            .map(|reference| {
                let target = match reference.target {
                    ShortTerm(poc) => format!("ST POC {poc}"),
                    LongTerm(poc) => format!("LT POC {poc}"),
                    LongTermLsb(lsb) => format!("LT LSB {lsb}"),
                };
                let id = reference
                    .frame_id
                    .map_or_else(|| "?".to_owned(), |id| format!("#{}", id.0));
                let usage = if reference.used {
                    "current"
                } else {
                    "retained"
                };
                format!("{target} → {id} ({usage})")
            })
            .collect::<Vec<_>>();
        Some(format!("RPS: {}", entries.join(", ")))
    }
}

impl fmt::Display for SliceReferences {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.slice_type)?;
        if self.dependent {
            f.write_str(" (dependent segment)")?;
        }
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

/// Snapshots share the original cause. Display and Debug never format input
/// bytes, foreign codec messages, or the source's unreviewed text.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ReferenceError {
    #[error("Damaged access unit at frame #{}", .frame.0)]
    Damaged { frame: FrameId },
    #[error("{summary}")]
    Failed {
        summary: &'static str,
        #[source]
        source: Arc<ContextError>,
    },
}

impl ReferenceError {
    #[track_caller]
    fn at(
        frame: &MediaFrame,
        operation: &'static str,
        unit: Option<SubUnitId>,
        summary: &'static str,
        source: impl std::error::Error + Diagnostic + Send + Sync + 'static,
    ) -> Self {
        let mut context = frame!(
            operation,
            frame_id = frame.id.0,
            track_id = frame.track_id.0
        )
        .with_reason(source.diagnostic_or("analyzer.references"));
        if let Some(id) = unit {
            context = context.field("unit_id", id.0);
        }
        Self::Failed {
            summary,
            source: Arc::new(ContextError::with_frame(source, context)),
        }
    }
}

impl Diagnostic for ReferenceError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Damaged { frame } => Some(reason!("analyzer.damaged", frame_id = frame.0)),
            Self::Failed { source, .. } => source.diagnostic(),
        }
    }
}

// A rebuilt live snapshot can reproduce a failure without sharing its Arc.
impl PartialEq for ReferenceError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Damaged { frame: a }, Self::Damaged { frame: b }) => a == b,
            (Self::Failed { source: a, .. }, Self::Failed { source: b, .. }) => {
                a.context() == b.context()
            }
            _ => false,
        }
    }
}

impl Eq for ReferenceError {}

#[derive(Debug, Clone)]
enum Tracker {
    Avc(avc::PictureTracker, Arc<[DpbEntry]>),
    Hevc(hevc::PictureTracker, Arc<[DpbEntry]>),
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ReferenceIndex {
    tracks: HashMap<TrackId, Tracker>,
    pictures: HashMap<FrameId, Result<Arc<PictureReferences>, Arc<ReferenceError>>>,
    dependents: HashMap<FrameId, SnapshotVec<FrameId>>,
}

impl ReferenceIndex {
    pub(crate) fn picture(&self, id: FrameId) -> Option<&PictureReferences> {
        self.pictures.get(&id)?.as_deref().ok()
    }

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
            self.pictures.insert(
                frame.id,
                Err(Arc::new(ReferenceError::Damaged { frame: frame.id })),
            );
            return;
        }
        let mut slices = Vec::new();
        let mut sequence_end = false;
        for unit in frame
            .sub_units
            .iter()
            .filter_map(|id| units.get(id.0 as usize))
        {
            let vcl = match unit.kind {
                SubUnitKind::AvcDecoderConfig | SubUnitKind::HevcDecoderConfig => {
                    // A publisher can repeat its sequence header between pictures.
                    // The tracker checks the SPS in use at the next slice and
                    // applies IDR/IRAP semantics there, including open-GOP CRA.
                    let config =
                        parameters.map(|p| p.at_frame(unit.frame_id, unit.byte_range.start));
                    if !matches!(
                        (self.tracks.get(&track), config),
                        (Some(Tracker::Avc(..)), Some(VideoParameters::Avc(_)))
                            | (Some(Tracker::Hevc(..)), Some(VideoParameters::Hevc(_)))
                    ) {
                        self.tracks.remove(&track);
                    }
                    return;
                }
                SubUnitKind::H264Nalu { nal_type } => {
                    let ty = NALUType::from_header_byte(nal_type);
                    sequence_end |= matches!(ty, NALUType::EndOfSequence | NALUType::EndOfStream);
                    ty.is_vcl()
                }
                SubUnitKind::HevcNalu { nal_type } => {
                    let Ok(ty) = HevcNaluType::try_from_u8(nal_type) else {
                        continue;
                    };
                    // Enhancement-layer slices and end markers do not advance
                    // the base-layer DPB. Leave malformed headers to the parser.
                    let range = &unit.byte_range;
                    if range.len() >= HevcNaluHeader::LEN
                        && let Ok(bytes) =
                            source.slice_bytes(range.start..range.start + HevcNaluHeader::LEN)
                        && let Ok(header) = HevcNaluHeader::from_bytes([bytes[0], bytes[1]])
                        && header.layer_id != HevcLayerId::BASE
                    {
                        continue;
                    }
                    sequence_end |= matches!(ty, HevcNaluType::EosNut | HevcNaluType::EobNut);
                    ty.is_vcl()
                }
                _ => false,
            };
            if vcl {
                slices.push(unit);
            }
        }
        if !slices.is_empty() {
            let tracker = self
                .tracks
                .entry(track)
                .or_insert_with(|| Tracker::new(&frame.codec));
            let result = tracker.push(frame, &slices, source, parameters);
            if result.is_err() {
                self.tracks.remove(&track);
            }
            if let Ok(picture) = &result
                && !picture.skipped_rasl()
            {
                // Each frame is indexed once in decoding order. Multiple slots
                // and slices can name the same picture, so only append it once.
                for &candidate in picture.slots().flatten() {
                    let dependents = self.dependents.entry(candidate).or_default();
                    if dependents.last() != Some(&frame.id) {
                        dependents.push(frame.id);
                    }
                }
            }
            self.pictures
                .insert(frame.id, result.map(Arc::new).map_err(Arc::new));
        }
        if sequence_end {
            self.tracks.remove(&track);
        }
    }
}

#[track_caller]
fn checked_picture<T>(
    frame: &MediaFrame,
    picture: Result<T, impl std::error::Error + Diagnostic + Send + Sync + 'static>,
    read_failure: Option<ReferenceError>,
    failed_slice: Option<SubUnitId>,
) -> Result<T, ReferenceError> {
    if let Some(error) = read_failure {
        return Err(error);
    }
    let source = match picture {
        Ok(picture) => return Ok(picture),
        Err(error) => error,
    };
    let (operation, summary) = match (frame.codec == CodecKind::Hevc, failed_slice.is_some()) {
        (false, true) => (
            "references.avc_slice",
            "Invalid AVC slice header or unavailable SPS/PPS",
        ),
        (false, false) => (
            "references.avc_picture",
            "Missing or inconsistent AVC picture references",
        ),
        (true, true) => (
            "references.hevc_slice",
            "Invalid HEVC slice header or unavailable SPS/PPS",
        ),
        (true, false) => (
            "references.hevc_picture",
            "Missing or inconsistent HEVC picture references",
        ),
    };
    Err(ReferenceError::at(
        frame,
        operation,
        failed_slice,
        summary,
        source,
    ))
}

impl Tracker {
    fn new(codec: &CodecKind) -> Self {
        if *codec == CodecKind::Hevc {
            Self::Hevc(hevc::PictureTracker::default(), Arc::default())
        } else {
            Self::Avc(avc::PictureTracker::default(), Arc::default())
        }
    }

    fn push(
        &mut self,
        frame: &MediaFrame,
        units: &[&SubUnit],
        source: &ByteSource,
        parameters: Option<&ParameterTimeline>,
    ) -> Result<PictureReferences, ReferenceError> {
        if matches!(self, Self::Hevc(..)) != (frame.codec == CodecKind::Hevc) {
            *self = Self::new(&frame.codec);
        }
        // Keep reading and parsing lazy so a later unreadable slice cannot
        // replace an earlier codec failure. A read failure ends the iterator;
        // discard any partial picture and its tracker before publishing it.
        let mut read_failure = None;
        let data = units.iter().map_while(|unit| {
            let params = parameters.map_or(&VideoParameters::Missing, |timeline| {
                timeline.at_frame(unit.frame_id, unit.byte_range.start)
            });
            match source.slice_bytes(unit.byte_range.clone()) {
                Ok(bytes) => Some((unit.id, params, bytes)),
                Err(error) => {
                    read_failure = Some(ReferenceError::at(
                        frame,
                        "references.read",
                        Some(unit.id),
                        "Slice data unavailable",
                        error,
                    ));
                    None
                }
            }
        });
        let mut failed_slice = None;
        let ids = units.iter().map(|unit| unit.id);
        match self {
            Self::Avc(tracker, previous) => {
                use codec_h264::slice::SliceType;
                let headers = data.map(|(unit, params, bytes)| {
                    params
                        .avc()
                        .parse_slice(&bytes)
                        .inspect_err(|_| failed_slice = Some(unit))
                });
                let picture = tracker.push(frame.id.0, headers);
                let picture = checked_picture(frame, picture, read_failure, failed_slice)?;
                let slices = picture
                    .slices
                    .into_iter()
                    .zip(ids)
                    .map(|(s, sub_unit_id)| {
                        let slice_type = match s.slice_type {
                            SliceType::I => SliceKind::I,
                            SliceType::P => SliceKind::P,
                            SliceType::B => SliceKind::B,
                            SliceType::SP => SliceKind::SP,
                            SliceType::SI => SliceKind::SI,
                        };
                        SliceReferences {
                            sub_unit_id,
                            slice_type,
                            dependent: false,
                            lists: frame_lists(s.lists),
                        }
                    })
                    .collect();
                Ok(PictureReferences {
                    poc: picture.poc,
                    dpb: DpbTransition::capture(
                        previous,
                        DpbMarking::Avc(picture.marking),
                        tracker.retained_references().map(|(id, slot)| DpbEntry {
                            frame: FrameId(id),
                            slot: match slot {
                                avc::ReferenceSlot::Short(n) => DpbSlot::AvcShort(n),
                                // Validated against max_num_ref_frames (at most 16).
                                avc::ReferenceSlot::Long(n) => DpbSlot::AvcLong(n as u8),
                            },
                        }),
                    ),
                    details: PictureDetails::Avc {
                        frame_num: picture.frame_num,
                        prediction_poc: picture.prediction_poc,
                    },
                    is_reference: picture.is_reference,
                    slices,
                })
            }
            Self::Hevc(tracker, previous) => {
                use codec_hevc::slice::SliceType;
                let headers = data.map(|(unit, params, bytes)| {
                    params
                        .hevc()
                        .parse_slice(&bytes)
                        .inspect_err(|_| failed_slice = Some(unit))
                });
                let picture = tracker.push(frame.id.0, headers);
                let picture = checked_picture(frame, picture, read_failure, failed_slice)?;
                let slices = picture
                    .slices
                    .into_iter()
                    .zip(ids)
                    .map(|(s, sub_unit_id)| {
                        let slice_type = match s.slice_type {
                            SliceType::I => SliceKind::I,
                            SliceType::P => SliceKind::P,
                            SliceType::B => SliceKind::B,
                        };
                        SliceReferences {
                            sub_unit_id,
                            slice_type,
                            dependent: s.dependent,
                            lists: frame_lists(s.lists),
                        }
                    })
                    .collect();
                let rps = picture
                    .rps
                    .into_iter()
                    .map(|entry| HevcReference {
                        target: entry.target,
                        frame_id: entry.id.map(FrameId),
                        used: entry.used,
                    })
                    .collect();
                Ok(PictureReferences {
                    poc: picture.poc,
                    dpb: DpbTransition::capture(
                        previous,
                        if picture.skipped_rasl {
                            DpbMarking::SkippedRasl
                        } else if picture.reset {
                            DpbMarking::HevcReset
                        } else {
                            DpbMarking::HevcRps
                        },
                        tracker
                            .retained_references()
                            .map(|(id, long_term)| DpbEntry {
                                frame: FrameId(id),
                                slot: if long_term {
                                    DpbSlot::HevcLong
                                } else {
                                    DpbSlot::HevcShort
                                },
                            }),
                    ),
                    details: PictureDetails::Hevc {
                        pps_id: picture.pps_id,
                        decode_start: picture.decode_start.map(FrameId),
                        temporal_id: picture.temporal_id,
                        skipped_rasl: picture.skipped_rasl,
                        rps,
                    },
                    is_reference: picture.is_reference,
                    slices,
                })
            }
        }
    }
}

fn frame_lists(lists: [Vec<Option<u32>>; 2]) -> [Vec<Option<FrameId>>; 2] {
    lists.map(|list| list.into_iter().map(|id| id.map(FrameId)).collect())
}

impl AnalysisSession {
    /// None for non-pictures or if the current prediction chain is unavailable.
    pub fn picture_references(&self, id: FrameId) -> Option<&PictureReferences> {
        self.index.references.picture(id)
    }

    /// A successful picture index has already verified every slice identity.
    /// If the DPB could not be reconstructed, compare only parseable VCL
    /// headers against the parameter sets active at each NAL. An unsupported
    /// slice alone does not establish that a second picture is present.
    pub fn has_multiple_avc_pictures(&self, id: FrameId) -> bool {
        if self.picture_references(id).is_some() {
            return false;
        }
        let Some(frame) = self.frame(id) else {
            return false;
        };
        let mut slices = frame.sub_units.iter().filter_map(|&unit| {
            let unit = self.sub_unit(unit)?;
            let SubUnitKind::H264Nalu { nal_type } = unit.kind else {
                return None;
            };
            if !NALUType::from_header_byte(nal_type).is_vcl() {
                return None;
            }
            let params = self.video_parameters(Some(id), unit.byte_range.start);
            let nal = self.source.slice(unit.byte_range.clone()).ok()?;
            params.avc().parse_slice(nal).ok().map(|(slice, _)| slice)
        });
        slices
            .next()
            .is_some_and(|first| slices.any(|next| !first.same_picture(&next)))
    }

    /// Use the parameter snapshot visible at the first coded slice, including
    /// any SPS/PPS preceding it inside the same access unit.
    pub fn avc_decoder_parameters(
        &self,
        id: FrameId,
    ) -> Option<&codec_h264::slice::AvcParameterSets> {
        // A preview backend may support slice syntax the tracker cannot index.
        // Locate the first VCL independently of reference reconstruction.
        let first = self
            .frame(id)?
            .sub_units
            .iter()
            .filter_map(|&id| self.sub_unit(id))
            .find(|unit| {
                matches!(unit.kind, SubUnitKind::H264Nalu { nal_type }
                if NALUType::from_header_byte(nal_type).is_vcl())
            })?;
        match self.video_parameters(Some(id), first.byte_range.start) {
            VideoParameters::Avc(sets) => Some(sets),
            _ => None,
        }
    }

    /// Resolve the active PPS and its dependencies at the first slice. A
    /// later hvcC or in-band parameter set with the same ID cannot leak back.
    pub fn hevc_decoder_parameters(
        &self,
        id: FrameId,
    ) -> Option<codec_hevc::slice::DecoderParameterSets<'_>> {
        let picture = self.picture_references(id)?;
        let PictureDetails::Hevc { pps_id, .. } = picture.details else {
            return None;
        };
        let first = self.sub_unit(picture.slices.first()?.sub_unit_id)?;
        self.video_parameters(Some(id), first.byte_range.start)
            .hevc()
            .decoder_parameters(pps_id)
    }

    /// Pictures whose active lists include this candidate, once per picture
    /// in decoding order. This excludes skipped RASLs and retained-only RPS
    /// entries. It does not imply a block actually used the candidate.
    pub fn reference_dependents(&self, id: FrameId) -> &SnapshotVec<FrameId> {
        self.index
            .references
            .dependents
            .get(&id)
            .unwrap_or(&super::NO_FRAMES)
    }

    pub fn reference_error(&self, id: FrameId) -> Option<&ReferenceError> {
        self.index
            .references
            .pictures
            .get(&id)?
            .as_ref()
            .err()
            .map(Arc::as_ref)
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
    fn unreadable_slice_rejects_partial_picture_and_respects_first_failure() {
        use codec_h264::errors::H264CodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let session =
            AnalysisSession::from_source(source(&[SPS, PPS, IDR]), InputFormat::AnnexBH264)
                .unwrap();
        let mut frame = session.frames.last().unwrap().clone();
        let first = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
        let mut units = session.sub_units.clone();
        let mut missing = session.sub_unit(first).unwrap().clone();
        missing.id = SubUnitId(units.len() as u32);
        missing.byte_range = session.source.len()..session.source.len() + 1;
        frame.sub_units.push(missing.id);
        units.push(missing);
        let parameters = session.index.parameters.get(&frame.track_id);
        let observe = |units: &SnapshotVec<SubUnit>| {
            let mut index = ReferenceIndex::default();
            index.observe(&frame, units, &session.source, parameters);
            assert!(!index.tracks.contains_key(&frame.track_id));
            assert!(index.picture(frame.id).is_none());
            index
                .pictures
                .get(&frame.id)
                .unwrap()
                .as_ref()
                .unwrap_err()
                .as_ref()
                .clone()
        };

        let failure = observe(&units);
        assert!(matches!(
            find_source::<crate::AnalyzerError>(&failure),
            Some(crate::AnalyzerError::InvalidRange(_))
        ));
        assert_eq!(
            DiagnosticReport::capture(&failure).code(),
            "analyzer.invalid_range"
        );
        assert!(!format!("{failure} {failure:?}").contains("out of bounds"));
        assert_eq!(failure, observe(&units));

        // An earlier codec error must stop iteration before the invalid range.
        let first = &mut units[first.0 as usize];
        first.byte_range.end = first.byte_range.start + 1;
        let header = observe(&units);
        assert!(find_source::<H264CodecError>(&header).is_some());
        assert!(find_source::<crate::AnalyzerError>(&header).is_none());
        assert_ne!(failure, header);
    }

    #[test]
    fn repeated_avcc_preserves_the_dpb_and_defaults_to_the_first_slice() {
        use crate::{EntityAnchor, LayerRole};
        let mut bytes = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        let mut tag = |time: u8, body: &[u8]| {
            bytes.extend_from_slice(&[9, 0, 0, body.len() as u8, 0, 0, time, 0, 0, 0, 0]);
            bytes.extend_from_slice(body);
            bytes.extend_from_slice(&(11 + body.len() as u32).to_be_bytes());
        };
        let mut config = vec![0x17, 0, 0, 0, 0, 1, SPS[1], SPS[2], SPS[3], 0xff, 0xe1];
        config.extend_from_slice(&(SPS.len() as u16).to_be_bytes());
        config.extend_from_slice(SPS);
        config.extend_from_slice(&[1, 0, PPS.len() as u8]);
        config.extend_from_slice(PPS);
        let sample = |header, units: &[&[u8]]| {
            let mut body = vec![header, 1, 0, 0, 0];
            for unit in units {
                body.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                body.extend_from_slice(unit);
            }
            body
        };
        tag(0, &config);
        tag(0, &sample(0x17, &[IDR]));
        tag(33, &config);
        tag(33, &sample(0x27, &[AUD, &[6, 6, 1, 0xc4, 0x80], P]));
        let session = AnalysisSession::from_bytes("again.flv", bytes.into(), None).unwrap();
        let id = FrameId(3);
        let picture = session.picture_references(id).unwrap();
        assert_eq!(picture.slices[0].lists[0], [Some(FrameId(1))]);
        let mut stack = session.resolve_lineage(EntityAnchor::Frame(id));
        stack.select_preferred_role(LayerRole::CodecUnit);
        assert_eq!(
            stack.active_node().unwrap().sub_unit_id,
            Some(picture.slices[0].sub_unit_id)
        );
        for &prefix in &session.frames[3].sub_units[..2] {
            let selected = session.resolve_lineage(EntityAnchor::SubUnit(prefix));
            assert_eq!(selected.active_node().unwrap().sub_unit_id, Some(prefix));
        }
    }

    #[test]
    fn live_annex_b_keeps_packet_and_slice_selection_paired() {
        use crate::EntityAnchor;
        let bytes = source(&[SPS, PPS, AUD, IDR, P]);
        let session = AnalysisSession::from_source(bytes, InputFormat::AnnexBH264)
            .unwrap()
            .with_origin(SessionOrigin::LiveTransport);
        let mut stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(2)));
        assert_eq!(stack.slots.len(), 2);
        assert!(stack.slots.iter().all(|slot| slot.active_idx == 1));
        stack.step_sibling(1, -1);
        assert!(stack.slots.iter().all(|slot| slot.active_idx == 0));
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
        assert_eq!(picture.missing_slot_count(), 0);
        // Both slices use the same candidates, but each has just one edge to B.
        assert_eq!(
            session.reference_dependents(FrameId(2)),
            &SnapshotVec::from(vec![FrameId(3), FrameId(4)])
        );
        assert_eq!(
            session.reference_dependents(FrameId(3)),
            &SnapshotVec::from(vec![FrameId(4)])
        );
        assert!(session.reference_dependents(FrameId(4)).is_empty());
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
    fn avc_mmco_five_preserves_the_prediction_poc_before_marking() {
        // The P header above with adaptive_ref_pic_marking_mode_flag = 1
        // and memory_management_control_operation = 5, 0.
        let reset = &[0x41, 0x9a, 0x26, 0xd3, 0x61, 0x2f, 0xff];
        let bytes = source(&[SPS, PPS, IDR, reset]);
        let session = AnalysisSession::from_source(bytes, InputFormat::AnnexBH264).unwrap();
        let picture = session.picture_references(FrameId(3)).unwrap();
        assert_eq!(picture.poc, 0);
        assert_eq!(
            picture.details,
            PictureDetails::Avc {
                frame_num: 1,
                prediction_poc: 6,
            }
        );
        assert_eq!(picture.slices[0].lists[0], [Some(FrameId(2))]);
        assert_eq!(
            picture.dpb.to_string(),
            "Reference DPB 1 → 1 · Adaptive · MMCO 5 reset · − #2 ST 0 · + #3 ST 0"
        );
        let prior = session.picture_references(FrameId(2)).unwrap();
        assert!(Arc::ptr_eq(&prior.dpb.after, &picture.dpb.before));
    }

    #[test]
    fn hevc_open_gop_distinguishes_continuous_decode_from_random_access() {
        // Real x265 slice headers in decoding order. The second GOP starts
        // with a CRA at POC 8, followed by RASL pictures 6, 5 and 7.
        let sps: &[u8] = &[
            0x42, 0x1, 0x1, 0x1, 0x60, 0x0, 0x0, 0x3, 0x0, 0x90, 0x0, 0x0, 0x3, 0x0, 0x0, 0x3, 0x0,
            0x1e, 0xa0, 0x30, 0x81, 0x5, 0x96, 0x56, 0x59, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0x0,
            0x0, 0x3, 0x0, 0x80, 0x0, 0x0, 0xc, 0x84,
        ];
        let pps: &[u8] = &[0x44, 0x1, 0xc1, 0x72, 0xb4, 0x22, 0x40];
        let nalus: &[&[u8]] = &[
            sps,
            pps,
            &[
                0x28, 0x1, 0xaf, 0x1d, 0x80, 0x62, 0x78, 0x4b, 0x99, 0x55, 0xcb, 0xb6, 0xce, 0xdb,
            ],
            &[
                0x2, 0x1, 0xd0, 0x21, 0x49, 0xe1, 0x11, 0x8e, 0xc0, 0xb6, 0xa4, 0x42, 0xea, 0x82,
            ],
            &[
                0x2, 0x1, 0xe0, 0x44, 0x95, 0x78, 0x61, 0x24, 0xfe, 0x89, 0x1, 0x5f, 0x4c, 0xb,
            ],
            &[
                0x0, 0x1, 0xe0, 0x24, 0xfd, 0x7e, 0x8b, 0xa, 0x60, 0xf0, 0xc1, 0xdf, 0x47, 0xbf,
            ],
            &[
                0x0, 0x1, 0xe0, 0x66, 0xb5, 0xfd, 0x46, 0x14, 0x40, 0xe8, 0xdc, 0xcf, 0x40, 0xfb,
            ],
            sps,
            pps,
            &[
                0x2a, 0x1, 0xac, 0x20, 0x49, 0x8, 0x9c, 0x62, 0xba, 0x12, 0x7b, 0xf5, 0x6e, 0x62,
            ],
            &[
                0x12, 0x1, 0xe0, 0xc2, 0x25, 0x55, 0x5f, 0x71, 0x84, 0xb0, 0xe9, 0xf7, 0x74, 0xb9,
            ],
            &[
                0x10, 0x1, 0xe0, 0xa6, 0xf5, 0xd7, 0xd2, 0x2c, 0x28, 0x80, 0xfc, 0xbd, 0xac, 0xa8,
            ],
            &[
                0x10, 0x1, 0xe0, 0xe2, 0x2d, 0x57, 0xf7, 0x18, 0x51, 0xfb, 0x6, 0xef, 0x89, 0xa0,
            ],
            &[
                0x2, 0x1, 0xd0, 0x61, 0x49, 0xe1, 0xc, 0x63, 0x90, 0x2d, 0x56, 0x58, 0x62, 0x33,
            ],
        ];
        let analyze =
            |nals| AnalysisSession::from_source(source(nals), InputFormat::AnnexBHevc).unwrap();
        let full = analyze(nalus);
        // Insert an enhancement-layer copy of the IDR and an enhancement EOS.
        // Neither may clear the base layer before its first trailing picture.
        let mut other_idr = nalus[2].to_vec();
        other_idr[1] |= 8;
        let with_layer = [sps, pps, nalus[2], &other_idr, &[0x48, 9], nalus[3]];
        let layered = analyze(&with_layer);
        let last = layered.frames.last().unwrap().id;
        assert_eq!(
            layered.picture_references(last).unwrap().slices[0].lists[0],
            [Some(FrameId(2))]
        );
        let pic = |id| full.picture_references(FrameId(id)).unwrap();
        let f = |id| Some(FrameId(id));
        assert_eq!(pic(9).poc, 8);
        let PictureDetails::Hevc { rps, .. } = &pic(9).details else {
            panic!()
        };
        assert_eq!(
            rps.iter().map(|r| r.frame_id).collect::<Vec<_>>(),
            [f(3), f(4), f(2)]
        );
        assert!(rps.iter().all(|r| !r.used));
        assert_eq!(pic(9).dpb.marking, DpbMarking::HevcRps);
        assert_eq!(pic(9).dpb.after.len(), 4);
        assert!(
            pic(9)
                .dpb
                .changes()
                .any(|c| { c.entry.frame == FrameId(3) && c.kind == DpbAction::Retained })
        );
        assert!(
            pic(9)
                .rps_summary()
                .unwrap()
                .contains("ST POC 4 → #3 (retained)")
        );
        assert_eq!(
            pic(10).slices[0].lists,
            [vec![f(3), f(4), f(2)], vec![f(9)]]
        );
        assert_eq!(
            pic(11).slices[0].lists,
            [vec![f(3), f(4)], vec![f(10), f(9)]]
        );
        assert!(matches!(
            pic(10).details,
            PictureDetails::Hevc {
                skipped_rasl: false,
                ..
            }
        ));
        let filter = FilterExpr::parse("frame.poc == 6 && frame.reference == true")
            .unwrap()
            .unwrap();
        assert!(filter.matches(&full.frames[10], &full));

        // A CRA retains the old pictures without selecting them. The following
        // RASLs do select them when the preceding GOP was captured.
        let previous = full.reference_dependents(FrameId(3));
        assert!(!previous.iter().any(|&id| id == FrameId(9)));
        assert!(previous.iter().any(|&id| id == FrameId(10)));

        let missing = FilterExpr::parse("frame.missing_refs > 0")
            .unwrap()
            .unwrap();
        // Remove the POC 4 picture. The B picture at POC 2 still has its
        // earlier reference, while the L1 slot is now missing.
        let with_gap = [sps, pps, nalus[2], nalus[4]];
        let gap = analyze(&with_gap);
        let b = gap.picture_references(FrameId(3)).unwrap();
        assert_eq!(b.slices[0].lists, [vec![f(2)], vec![None]]);
        assert_eq!(b.missing_slot_count(), 1);
        assert!(missing.matches(&gap.frames[3], &gap));
        assert!(!missing.matches(&full.frames[4], &full));
        assert_eq!(
            gap.reference_dependents(FrameId(2)).first(),
            Some(&FrameId(3))
        );

        let partial = analyze(&nalus[7..]);
        let pic = |id| partial.picture_references(FrameId(id)).unwrap();
        assert!(matches!(
            pic(3).details,
            PictureDetails::Hevc {
                skipped_rasl: true,
                ..
            }
        ));
        assert_eq!(pic(3).slices[0].lists, [vec![None, None, None], vec![f(2)]]);
        assert_eq!(pic(4).slices[0].lists[1], [f(3), f(2)]);
        assert_eq!(pic(6).poc, 12);
        assert_eq!(pic(6).slices[0].lists[0], [f(2)]);
        assert_eq!(pic(3).missing_slot_count(), 3);
        assert_eq!(pic(2).dpb.marking, DpbMarking::HevcReset);
        for id in 3..=5 {
            let dpb = &pic(id).dpb;
            assert_eq!(dpb.marking, DpbMarking::SkippedRasl);
            assert!(Arc::ptr_eq(&dpb.before, &dpb.after));
            assert!(Arc::ptr_eq(&dpb.after, &pic(2).dpb.after));
            assert_eq!(dpb.after.len(), 1);
        }
        assert!(!missing.matches(&partial.frames[3], &partial));
        assert!(
            partial
                .diagnostics
                .iter()
                .all(|d| d.code != "MISSING_REFERENCE")
        );
        assert_eq!(
            partial.reference_dependents(FrameId(2)),
            &SnapshotVec::from(vec![FrameId(6)])
        );
        assert!(partial.reference_dependents(FrameId(3)).is_empty());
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
        let tail = draft.frames.split_off(8);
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
            assert!(Arc::ptr_eq(&picture.dpb.before, &picture.dpb.after));
            assert_eq!(
                picture
                    .dpb
                    .before
                    .iter()
                    .map(|e| e.frame.0)
                    .collect::<Vec<_>>(),
                [idr, p]
            );
            assert_eq!(
                picture.slices[0].lists,
                [vec![Some(FrameId(idr))], vec![Some(FrameId(p))]]
            );
            assert_eq!(Some(picture), offline.picture_references(FrameId(i)));
            let idr = FrameId(idr);
            assert_eq!(
                prefix.reference_dependents(idr),
                &SnapshotVec::from(vec![FrameId(p)])
            );
            assert_eq!(
                appended.reference_dependents(idr),
                &SnapshotVec::from(vec![FrameId(p), FrameId(i)])
            );
            assert_eq!(
                appended.reference_dependents(idr),
                offline.reference_dependents(idr)
            );
        }
        draft.frames[6].is_corrupted = true;
        builder.reset_diagnostics();
        let replay = builder.snapshot_appended(bytes, &mut draft);
        assert!(replay.reference_error(FrameId(6)).is_some());
        assert!(replay.reference_error(FrameId(8)).is_some());
        assert!(appended.picture_references(FrameId(8)).is_some());
        assert!(replay.reference_dependents(FrameId(2)).is_empty());
        assert_eq!(appended.reference_dependents(FrameId(2)).len(), 2);
        assert_eq!(
            replay.reference_dependents(FrameId(5)),
            appended.reference_dependents(FrameId(5))
        );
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
            assert!(
                session
                    .avc_decoder_parameters(FrameId(last.0 - 2))
                    .is_some()
            );
            let picture = session.picture_references(last).unwrap();
            assert_eq!(picture.slices[0].lists[0], [Some(FrameId(last.0 - 1))]);
            let recovered = session.picture_references(FrameId(last.0 - 1)).unwrap();
            assert!(recovered.dpb.before.is_empty());
        }
    }
}
