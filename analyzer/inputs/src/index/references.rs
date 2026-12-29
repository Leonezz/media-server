//! Project codec-owned picture state into stable session IDs in decoding
//! order. Appended snapshots share completed pictures and fork each track's DPB.

mod selections;

pub use super::parameters::rtp::{
    RtpParameterDelivery, RtpParameterRecord, RtpParameterSource, RtpRecordKind,
};
pub use super::parameters::{ParameterActivation, ParameterDeclaration, ParameterKind};
use super::parameters::{ParameterChange, ParameterSnapshot, ParameterTimeline, VideoParameters};
use crate::index::{BuiltinSession, parameters::ParameterQuery};
use crate::{
    AnalysisSession, ByteSource, CodecKind, FrameId, MediaFrame, SnapshotVec, SubUnit, SubUnitId,
    SubUnitKind, TrackId,
};
use crate::{
    DpbEntry, DpbMarking, DpbSlot, DpbTransition, Mmco, PictureDetails, PictureReferences,
    RefMarking, ReferenceError, ReferenceSetEntry, ReferenceTarget, SliceKind, SliceReferences,
};
use codec_h264::{nalu_type::NALUType, picture as avc};
use codec_hevc::{
    nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType},
    picture as hevc,
};
use imbl::HashMap;
pub use selections::ParameterCoverage;
use selections::Selections;
use std::sync::Arc;
use yams_diagnostics::Diagnostic;

fn hevc_header(source: &ByteSource, unit: &SubUnit) -> Option<HevcNaluHeader> {
    let range = &unit.byte_range;
    if range.len() < HevcNaluHeader::LEN || range.end > source.len() {
        return None;
    }
    let bytes = source
        .slice_bytes(range.start..range.start + HevcNaluHeader::LEN)
        .ok()?;
    HevcNaluHeader::from_bytes([bytes[0], bytes[1]]).ok()
}

fn marking(value: codec_h264::slice::RefMarking) -> RefMarking {
    use codec_h264::slice::{Mmco as Op, RefMarking as Mark};
    match value {
        Mark::None => RefMarking::None,
        Mark::Idr { long_term } => RefMarking::Idr { long_term },
        Mark::Sliding => RefMarking::Sliding,
        Mark::Adaptive(ops) => RefMarking::Adaptive(
            ops.into_iter()
                .map(|op| match op {
                    Op::ForgetShort(n) => Mmco::ForgetShort(n),
                    Op::ForgetLong(n) => Mmco::ForgetLong(n),
                    Op::AssignLong { difference, index } => Mmco::AssignLong { difference, index },
                    Op::SetMaxLongPlusOne(n) => Mmco::SetMaxLongPlusOne(n),
                    Op::Reset => Mmco::Reset,
                    Op::MarkLong(n) => Mmco::MarkLong(n),
                })
                .collect(),
        ),
    }
}
impl crate::ReferenceLists for ReferenceIndex {
    fn replay_start(&self, session: &crate::AnalysisSession, id: FrameId) -> Option<FrameId> {
        match self.picture(id)?.details {
            PictureDetails::FrameNumber { .. } => session.nearest_keyframe_before(id),
            PictureDetails::ReferenceSet { decode_start, .. } => decode_start,
        }
    }

    fn picture(&self, id: FrameId) -> Option<&PictureReferences> {
        self.picture(id)
    }
    fn dependents(&self, id: FrameId) -> Option<&SnapshotVec<FrameId>> {
        self.dependents.get(&id)
    }
    fn failure(&self, id: FrameId) -> Option<&ReferenceError> {
        self.pictures.get(&id)?.as_ref().err().map(Arc::as_ref)
    }
}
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
    selections: Selections,
}

impl ReferenceIndex {
    pub(crate) fn picture(&self, id: FrameId) -> Option<&PictureReferences> {
        self.pictures.get(&id)?.as_deref().ok()
    }

    pub(super) fn interrupt(&mut self, track: TrackId) {
        self.tracks.remove(&track);
    }

    pub(super) fn note_unindexed_record(&mut self) {
        let count = &mut self.selections.coverage.unindexed_records;
        *count = count.saturating_add(1);
    }

    /// The layout parser can resolve a field before its partner is available.
    pub(super) fn select_avc(
        &mut self,
        unit: SubUnitId,
        snapshot: &ParameterSnapshot,
        pps: u8,
        sps: u8,
    ) {
        self.selections.resolve(unit, snapshot, pps, sps, None);
    }

    pub(super) fn reject(&mut self, frame: &MediaFrame, error: ReferenceError) {
        let count = &mut self.selections.coverage.failed_pictures;
        *count = count.saturating_add(1);
        self.interrupt(frame.track_id);
        self.pictures.insert(frame.id, Err(Arc::new(error)));
    }

    pub(super) fn observe(
        &mut self,
        frame: &MediaFrame,
        continuation: Option<&MediaFrame>,
        units: &SnapshotVec<SubUnit>,
        source: &ByteSource,
        projected: Option<&[crate::SourceUnit]>,
        parameters: Option<&ParameterTimeline>,
    ) {
        let track = frame.track_id;
        if frame.is_corrupted {
            self.reject(frame, ReferenceError::Damaged { frame: frame.id });
            return;
        }
        let mut slices = Vec::new();
        let mut sequence_end = false;
        for unit in frame
            .sub_units
            .iter()
            .chain(continuation.into_iter().flat_map(|next| &next.sub_units))
            .filter_map(|id| units.get(id.0 as usize))
        {
            let vcl = match unit.kind {
                crate::units::AVC_DECODER_CONFIG | crate::units::HEVC_DECODER_CONFIG => {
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
                SubUnitKind::Tagged {
                    schema: crate::units::H264_NALU,
                    code: nal_type,
                } => {
                    let ty = NALUType::from_header_byte(nal_type);
                    sequence_end |= matches!(ty, NALUType::EndOfSequence | NALUType::EndOfStream);
                    ty.is_vcl()
                }
                SubUnitKind::Tagged {
                    schema: crate::units::HEVC_NALU,
                    code: nal_type,
                } => {
                    let Ok(ty) = HevcNaluType::try_from_u8(nal_type) else {
                        continue;
                    };
                    // Enhancement-layer slices and end markers do not advance
                    // the base-layer DPB. Leave malformed headers to the parser.
                    let header = projected
                        .and_then(|list| list.iter().find(|u| u.unit == Some(unit.id)))
                        .and_then(|u| u.backing.source_bytes(source).ok())
                        .filter(|bytes| bytes.len() >= HevcNaluHeader::LEN)
                        .and_then(|bytes| HevcNaluHeader::from_bytes([bytes[0], bytes[1]]).ok())
                        .or_else(|| hevc_header(source, unit));
                    if let Some(header) = header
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
            // The lazy iterator records exactly the headers that parsed.
            // Only the completed picture can promote them to actual users.
            let picture = match tracker.push(
                frame,
                &slices,
                source,
                projected,
                parameters,
                &mut self.selections,
            ) {
                Ok(picture) => picture,
                Err(error) => {
                    self.reject(frame, error);
                    return;
                }
            };
            for slice in &picture.slices {
                self.selections.activate(slice.sub_unit_id);
            }
            if !picture.skipped_rasl() {
                // Each frame is indexed once in decoding order. Multiple slots
                // and slices can name the same picture, so only append it once.
                for &candidate in picture.slots().flatten() {
                    // A second field can read its already reconstructed first
                    // field. Keep that list slot, without a frame-level cycle.
                    if candidate == frame.id {
                        continue;
                    }
                    let dependents = self.dependents.entry(candidate).or_default();
                    if dependents.last() != Some(&frame.id) {
                        dependents.push(frame.id);
                    }
                }
            }
            self.pictures.insert(frame.id, Ok(Arc::new(picture)));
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
    let (operation, summary) = match (frame.codec == crate::codecs::HEVC, failed_slice.is_some()) {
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
        if *codec == crate::codecs::HEVC {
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
        projected: Option<&[crate::SourceUnit]>,
        parameters: Option<&ParameterTimeline>,
        selections: &mut Selections,
    ) -> Result<PictureReferences, ReferenceError> {
        if matches!(self, Self::Hevc(..)) != (frame.codec == crate::codecs::HEVC) {
            *self = Self::new(&frame.codec);
        }
        // Keep reading and parsing lazy so a later unreadable slice cannot
        // replace an earlier codec failure. A read failure ends the iterator;
        // discard any partial picture and its tracker before publishing it.
        let mut read_failure = None;
        let data = units.iter().map_while(|unit| {
            let entry =
                projected.and_then(|list| list.iter().find(|entry| entry.unit == Some(unit.id)));
            let before = entry.map_or(unit.byte_range.start, |entry| entry.before);
            let snapshot = parameters.and_then(|timeline| timeline.snapshot(unit.frame_id, before));
            let params = snapshot.map_or(&VideoParameters::Missing, |s| &s.sets);
            let loaded = match entry {
                Some(entry) => entry.backing.source_bytes(source),
                None => source.slice_bytes(unit.byte_range.clone()),
            };
            match loaded {
                Ok(bytes) => Some((unit.id, snapshot, params, bytes)),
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
                let headers = data.map(|(unit, snapshot, params, bytes)| {
                    params
                        .avc()
                        .parse_slice(&bytes)
                        .inspect(|(header, sps)| {
                            if let Some(snapshot) = snapshot {
                                selections.resolve(
                                    unit,
                                    snapshot,
                                    header.pic_parameter_set_id,
                                    sps.seq_parameter_set_id,
                                    None,
                                );
                            }
                        })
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
                            colour_plane_id: s.colour_plane_id,
                            dependent: false,
                            field: field_references(&s, picture.prediction_fields),
                            lists: frame_lists(s.lists),
                        }
                    })
                    .collect();
                Ok(PictureReferences {
                    color: picture.video_signal.map(crate::h26x_signal),
                    poc: picture.poc,
                    dpb: DpbTransition::capture(
                        previous,
                        DpbMarking::MemoryManagement(marking(picture.marking)),
                        tracker.retained_references().map(|(id, slot)| DpbEntry {
                            frame: FrameId(id),
                            slot: match slot {
                                avc::ReferenceSlot::Short(n) => DpbSlot::NumberedShort(n),
                                // Validated against max_num_ref_frames (at most 16).
                                avc::ReferenceSlot::Long(n) => DpbSlot::NumberedLong(n as u8),
                            },
                        }),
                    ),
                    details: PictureDetails::FrameNumber {
                        frame_num: picture.frame_num,
                        prediction_poc: picture.prediction_poc,
                    },
                    is_reference: picture.is_reference,
                    slices,
                })
            }
            Self::Hevc(tracker, previous) => {
                use codec_hevc::slice::SliceType;
                let headers = data.map(|(unit, snapshot, params, bytes)| {
                    params
                        .hevc()
                        .parse_slice(&bytes)
                        .inspect(|header| {
                            if let Some(snapshot) = snapshot
                                && let Some(chain) = params.hevc().decoder_parameters(header.pps_id)
                            {
                                selections.resolve(
                                    unit,
                                    snapshot,
                                    header.pps_id,
                                    chain.sequence.sps_id.get(),
                                    chain.vps.map(|_| chain.sequence.vps_id.get()),
                                );
                            }
                        })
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
                            colour_plane_id: None,
                            dependent: s.dependent,
                            field: None,
                            lists: frame_lists(s.lists),
                        }
                    })
                    .collect();
                let rps = picture
                    .rps
                    .into_iter()
                    .map(|entry| ReferenceSetEntry {
                        target: match entry.target {
                            hevc::ReferenceTarget::ShortTerm(n) => ReferenceTarget::ShortTerm(n),
                            hevc::ReferenceTarget::LongTerm(n) => ReferenceTarget::LongTerm(n),
                            hevc::ReferenceTarget::LongTermLsb(n) => {
                                ReferenceTarget::LongTermLsb(n)
                            }
                        },
                        frame_id: entry.id.map(FrameId),
                        used: entry.used,
                    })
                    .collect();
                Ok(PictureReferences {
                    color: picture.video_signal.map(crate::h26x_signal),
                    poc: picture.poc,
                    dpb: DpbTransition::capture(
                        previous,
                        if picture.skipped_rasl {
                            DpbMarking::SkippedRasl
                        } else if picture.reset {
                            DpbMarking::RandomAccessReset
                        } else {
                            DpbMarking::ReferenceSet
                        },
                        tracker
                            .retained_references()
                            .map(|(id, long_term)| DpbEntry {
                                frame: FrameId(id),
                                slot: if long_term {
                                    DpbSlot::LongTerm
                                } else {
                                    DpbSlot::ShortTerm
                                },
                            }),
                    ),
                    details: PictureDetails::ReferenceSet {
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

fn field_references(
    slice: &avc::SliceReferences,
    pocs: [i64; 2],
) -> Option<Box<crate::FieldReferences>> {
    use crate::model::SampleRows;
    let field = slice.field()?;
    let rows = |p| match p {
        avc::Parity::Top => SampleRows::TopField,
        avc::Parity::Bottom => SampleRows::BottomField,
    };
    let targets = std::array::from_fn(|list| {
        (0..slice.lists[list].len())
            .map(|index| slice.target_field(list, index).map(rows))
            .collect()
    });
    Some(Box::new(crate::FieldReferences {
        rows: rows(field),
        poc: pocs[field as usize],
        targets,
    }))
}

fn frame_lists(lists: [Vec<Option<u32>>; 2]) -> [Vec<Option<FrameId>>; 2] {
    lists.map(|list| list.into_iter().map(|id| id.map(FrameId)).collect())
}

pub(super) fn selected_hevc<'a>(
    picture: &PictureReferences,
    sets: impl FnOnce(SubUnitId) -> Option<&'a codec_hevc::slice::HevcParameterSets>,
) -> Option<codec_hevc::slice::DecoderParameterSets<'a>> {
    let PictureDetails::ReferenceSet { pps_id, .. } = picture.details else {
        return None;
    };
    sets(picture.slices.first()?.sub_unit_id)?.decoder_parameters(pps_id)
}

fn slice_index(session: &AnalysisSession, unit: SubUnitId) -> Option<&Selections> {
    let frame = session.frame(session.sub_unit(unit)?.frame_id)?;
    Some(
        &session
            .builtin()?
            .video(frame.codec.id()?)?
            .reference_index()
            .selections,
    )
}

pub trait DecoderParameters {
    /// Change attempts and their codec-owned outcomes in observation order.
    fn parameter_changes(&self, frame: FrameId) -> &[ParameterChange];
    /// Gaps across the snapshot, independent of the current page or filter.
    fn parameter_coverage(&self) -> ParameterCoverage;
    /// Successfully installed parameter sets, in commit order within a record.
    fn parameter_declarations(&self, frame: FrameId) -> Option<&SnapshotVec<ParameterDeclaration>>;
    /// Producer evidence in the order of the delivered decoder record or
    /// picture, including unchanged entries that installed no declaration.
    fn rtp_parameter_record(&self, frame: FrameId) -> Option<&RtpParameterRecord>;
    /// Delivery identity and exact evidence gaps, including missing sources
    /// for which no producer record is available yet.
    fn rtp_parameter_delivery(&self, frame: FrameId) -> Option<RtpParameterDelivery>;
    /// Packet-level evidence for this exact installed version, if the reader
    /// provides it. A generated decoder record owns no RTP byte ranges.
    fn rtp_parameter_source(
        &self,
        declaration: ParameterDeclaration,
    ) -> Option<&RtpParameterSource>;
    /// Successfully parsed slice headers, including those from incomplete pictures.
    /// Use `parameter_activation` to require a completed picture.
    fn parameter_selection(&self, unit: SubUnitId) -> Option<&ParameterActivation>;
    /// The exact parameter chain used by this slice of a successfully indexed picture.
    fn parameter_activation(&self, unit: SubUnitId) -> Option<&ParameterActivation>;
    /// Completed VCL consumers of this declaration, independent of later ID
    /// reuse. Check `parameter_coverage` before treating the count as exact.
    fn parameter_users(&self, declaration: ParameterDeclaration)
    -> Option<&SnapshotVec<SubUnitId>>;
    /// Resolve the snapshot at this NAL's position. An individual NAL takes
    /// effect at its end. A sample interpreter may instead commit prefix and
    /// tail batches on opposite sides of the coded picture. PPS inspection
    /// uses the SPS table of its own batch even when the SPS follows it.
    fn avc_parameter_sets(&self, unit: SubUnitId) -> Option<&codec_h264::slice::AvcParameterSets>;
    fn hevc_parameter_sets(&self, unit: SubUnitId)
    -> Option<&codec_hevc::slice::HevcParameterSets>;
    fn avc_decoder_parameters(&self, id: FrameId) -> Option<&codec_h264::slice::AvcParameterSets>;
    fn hevc_decoder_parameters(
        &self,
        id: FrameId,
    ) -> Option<codec_hevc::slice::DecoderParameterSets<'_>>;
    /// Whether a decoder can submit the original configuration and complete
    /// sample without having to distinguish output layers.
    fn hevc_single_layer_sample(&self, id: FrameId) -> bool;
}

impl DecoderParameters for AnalysisSession {
    fn parameter_changes(&self, id: FrameId) -> &[ParameterChange] {
        let timeline = self.frame(id).and_then(|frame| {
            self.builtin()?
                .video(frame.codec.id()?)?
                .parameters(frame.track_id)
        });
        timeline.map_or(&[], |timeline| timeline.changes_for(id))
    }

    fn parameter_coverage(&self) -> ParameterCoverage {
        use crate::CaptureEnd;
        let index = self.builtin();
        let mut coverage = ParameterCoverage {
            unobserved_parameter_records: index.map_or(0, |index| {
                index.container_configs.mpegts.pending_video_records
            }),
            uninterpreted_samples: index.map_or(0, |index| {
                index.container_configs.mp4.uninterpreted_parameter_samples
            }),
            capture_incomplete: self.capture.is_some_and(|boundary| {
                boundary.first_rejected.is_some()
                    || matches!(
                        boundary.end,
                        Some(CaptureEnd::Limit | CaptureEnd::Failed | CaptureEnd::ForcedStop)
                    )
            }),
            ..Default::default()
        };
        for codec in [crate::codecs::AVC_ID, crate::codecs::HEVC_ID] {
            if let Some(video) = index.and_then(|index| index.video(codec)) {
                coverage.include(ParameterCoverage {
                    unobserved_parameter_records: video.unobserved_parameter_records(),
                    first_unobserved_record: video.first_unobserved_record(),
                    omitted_changes: video.omitted_parameter_changes(),
                    first_omitted_change: video.first_omitted_change(),
                    ..video.reference_index().selections.coverage
                });
            } else if self
                .tracks
                .iter()
                .any(|track| track.codec.id() == Some(codec))
            {
                coverage.unavailable = true;
            }
        }
        coverage
    }

    fn parameter_declarations(&self, id: FrameId) -> Option<&SnapshotVec<ParameterDeclaration>> {
        let frame = self.frame(id)?;
        self.builtin()?
            .video(frame.codec.id()?)?
            .parameters(frame.track_id)?
            .declarations(id)
    }

    fn rtp_parameter_record(&self, id: FrameId) -> Option<&RtpParameterRecord> {
        self.builtin()?.container_configs.rtp_parameters.record(id)
    }

    fn rtp_parameter_delivery(&self, id: FrameId) -> Option<RtpParameterDelivery> {
        let index = self.builtin()?;
        index.container_configs.rtp_parameters.delivery(id, || {
            let frame = self.frame(id)?;
            let timeline = index.video(frame.codec.id()?)?.parameters(frame.track_id)?;
            Some(timeline.awaiting_sources.contains(&id))
        })
    }

    fn rtp_parameter_source(
        &self,
        declaration: ParameterDeclaration,
    ) -> Option<&RtpParameterSource> {
        let records = &self.builtin()?.container_configs.rtp_parameters;
        if !records.contains(declaration.frame) {
            return None;
        }
        let frame = self.frame(declaration.frame)?;
        if !self
            .parameter_declarations(frame.id)?
            .iter()
            .any(|d| *d == declaration)
        {
            return None;
        }
        records.source(frame, declaration)
    }

    fn parameter_selection(&self, unit: SubUnitId) -> Option<&ParameterActivation> {
        slice_index(self, unit)?.selection(unit)
    }

    fn parameter_activation(&self, unit: SubUnitId) -> Option<&ParameterActivation> {
        slice_index(self, unit)?.activation(unit)
    }

    fn parameter_users(
        &self,
        declaration: ParameterDeclaration,
    ) -> Option<&SnapshotVec<SubUnitId>> {
        let frame = self.frame(declaration.frame)?;
        self.builtin()?
            .video(frame.codec.id()?)?
            .reference_index()
            .selections
            .users(declaration)
    }

    fn avc_parameter_sets(&self, id: SubUnitId) -> Option<&codec_h264::slice::AvcParameterSets> {
        let unit = self.sub_unit(id)?;
        if !matches!(
            unit.kind,
            SubUnitKind::Tagged {
                schema: crate::units::H264_NALU,
                ..
            }
        ) {
            return None;
        }
        match self.unit_parameters(unit) {
            VideoParameters::Avc(sets) => Some(sets),
            _ => None,
        }
    }
    fn hevc_parameter_sets(&self, id: SubUnitId) -> Option<&codec_hevc::slice::HevcParameterSets> {
        let unit = self.sub_unit(id)?;
        if !matches!(
            unit.kind,
            SubUnitKind::Tagged {
                schema: crate::units::HEVC_NALU,
                ..
            }
        ) {
            return None;
        }
        match self.video_parameters(Some(unit.frame_id), unit.byte_range.start) {
            VideoParameters::Hevc(sets) => Some(sets),
            _ => None,
        }
    }

    /// Use the parameter snapshot visible at the first coded slice, including
    /// any SPS/PPS preceding it inside the same access unit.
    fn avc_decoder_parameters(&self, id: FrameId) -> Option<&codec_h264::slice::AvcParameterSets> {
        // A preview backend may support slice syntax the tracker cannot index.
        // Locate the first VCL independently of reference reconstruction.
        let first = self
            .frame(id)?
            .sub_units
            .iter()
            .filter_map(|&id| self.sub_unit(id))
            .find(|unit| {
                matches!(unit.kind, SubUnitKind::Tagged{schema:crate::units::H264_NALU,code:nal_type}
                if NALUType::from_header_byte(nal_type).is_vcl())
            })?;
        self.avc_parameter_sets(first.id)
    }

    /// Resolve the active PPS and its dependencies at the first slice. A
    /// later hvcC or in-band parameter set with the same ID cannot leak back.
    fn hevc_decoder_parameters(
        &self,
        id: FrameId,
    ) -> Option<codec_hevc::slice::DecoderParameterSets<'_>> {
        selected_hevc(self.picture_references(id)?, |unit| {
            self.hevc_parameter_sets(unit)
        })
    }

    fn hevc_single_layer_sample(&self, id: FrameId) -> bool {
        let Some(frame) = self.frame(id) else {
            return false;
        };
        self.hevc_decoder_parameters(id)
            .is_some_and(|p| p.single_layer_configuration)
            && frame.sub_units.iter().all(|&unit| {
                self.sub_unit(unit)
                    .and_then(|u| hevc_header(&self.source, u))
                    .is_some_and(|h| h.layer_id == HevcLayerId::BASE)
            })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::DpbAction;
    use crate::{FilterExpr, SessionBuilder, SessionOrigin, ingest::annexb::ingest_annexb};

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
    fn missing_rtp_units_keep_journal_origins_instead_of_swapping_nal_ordinals() {
        use codec_common::video::{
            ParameterCommit, ParameterEffect, ParameterKey, ParameterKind as Slot, ParameterPhase,
        };

        // Simulate a receiver whose two ordered decisions were captured, but
        // the reconstructed media failed to supply their physical children.
        for publication in [false, true] {
            let bytes = source(&[IDR]);
            let mut draft = ingest_annexb(&bytes, false).unwrap();
            let frame = &mut draft.frames[0];
            let id = frame.id;
            frame.kind = if publication {
                crate::FrameKind::Config
            } else {
                crate::FrameKind::VideoKey
            };
            frame.sub_units.clear();
            frame.is_corrupted = true;
            let install = |ordinal: u8, source| ParameterCommit {
                effect: ParameterEffect::Installed(ParameterKey::new(Slot::Sps, ordinal)),
                phase: ParameterPhase::Prefix,
                version: 2 - u64::from(ordinal),
                source,
                sample_ordinal: (!publication).then_some(usize::from(ordinal)),
                config_ordinal: publication.then_some(usize::from(ordinal)),
            };
            let record = RtpParameterRecord {
                table: 1,
                epoch: 0,
                revision: u64::from(publication),
                binding: 2,
                commits: 0..2,
                selected_after: Some(2),
                changes: vec![
                    install(1, RtpParameterSource::NoUniquePacket),
                    install(0, RtpParameterSource::NotCaptured),
                ],
                kind: if publication {
                    RtpRecordKind::Configuration
                } else {
                    RtpRecordKind::Picture {
                        inserted_prefix: 0,
                        incomplete: true,
                    }
                },
                parameters: vec![],
                omitted: false,
            };
            draft
                .container_configs
                .record_rtp_parameters(id, Some(record));
            let session = SessionBuilder::new(crate::formats::RTSP, SessionOrigin::LiveTransport)
                .finish(bytes, draft)
                .unwrap();
            let declarations = session.parameter_declarations(id).unwrap();
            assert_eq!(declarations.len(), 2);
            for (index, expected) in [
                RtpParameterSource::NoUniquePacket,
                RtpParameterSource::NotCaptured,
            ]
            .into_iter()
            .enumerate()
            {
                let declaration = declarations[index];
                assert!(declaration.unit.is_none());
                assert_eq!(session.rtp_parameter_source(declaration), Some(&expected));
                assert_eq!(declaration.ordinal, index);
                let producer = session.rtp_parameter_record(id).unwrap();
                assert_eq!(
                    producer.change_source(&session.parameter_changes(id)[index]),
                    &expected
                );
            }
        }
    }

    #[test]
    fn a_clipped_selection_index_cannot_change_the_picture_graph_or_parameter_history() {
        let session =
            crate::Inputs::from_source(source(&[SPS, PPS, IDR, P, B]), crate::formats::AVC_ANNEX_B)
                .unwrap();
        let video = session
            .builtin()
            .unwrap()
            .video(crate::codecs::AVC_ID)
            .unwrap();
        let mut limited = ReferenceIndex {
            selections: Selections::with_selection_limit(1),
            ..Default::default()
        };
        for frame in &session.frames {
            limited.observe(
                frame,
                None,
                &session.sub_units,
                &session.source,
                None,
                video.parameters(frame.track_id),
            );
            assert_eq!(
                limited.picture(frame.id),
                session.picture_references(frame.id)
            );
        }
        assert_eq!(limited.dependents, video.reference_index().dependents);
        let slice =
            |frame| session.picture_references(FrameId(frame)).unwrap().slices[0].sub_unit_id;
        let first = slice(2);
        let retained = &limited.selections;
        let chain = session.parameter_activation(first).unwrap();
        assert_eq!(retained.activation(first), Some(chain));
        for frame in [3, 4] {
            assert!(retained.selection(slice(frame)).is_none());
            assert_eq!(session.parameter_activation(slice(frame)), Some(chain));
            assert!(session.avc_parameter_sets(slice(frame)).is_some());
        }
        assert_eq!(retained.coverage.omitted_selections, 2);
        assert_eq!(retained.coverage.local_selections, 0);
        assert_eq!(
            retained.users(chain.pps.unwrap()).unwrap(),
            &SnapshotVec::from(vec![first])
        );
        assert!(session.parameter_coverage().is_complete());
    }

    #[test]
    fn unreadable_slice_rejects_partial_picture_and_respects_first_failure() {
        use codec_h264::errors::H264CodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let session =
            crate::Inputs::from_source(source(&[SPS, PPS, IDR]), crate::formats::AVC_ANNEX_B)
                .unwrap();
        let mut frame = session.frames.last().unwrap().clone();
        let first = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
        let mut units = session.sub_units.clone();
        let mut missing = session.sub_unit(first).unwrap().clone();
        missing.id = SubUnitId(units.len() as u32);
        missing.byte_range = session.source.len()..session.source.len() + 1;
        frame.sub_units.push(missing.id);
        units.push(missing);
        let parameters = session
            .builtin()
            .unwrap()
            .video(frame.codec.id().unwrap())
            .unwrap()
            .parameters(frame.track_id);
        let observe = |units: &SnapshotVec<SubUnit>, parsed_first: bool| {
            let mut index = ReferenceIndex::default();
            index.observe(&frame, None, units, &session.source, None, parameters);
            assert!(!index.tracks.contains_key(&frame.track_id));
            assert!(index.picture(frame.id).is_none());
            let selected = &index.selections;
            assert_eq!(selected.coverage.failed_pictures, 1);
            assert_eq!(
                selected.coverage.local_selections,
                usize::from(parsed_first)
            );
            assert!(selected.activation(first).is_none());
            assert!(
                selected
                    .selection(*frame.sub_units.last().unwrap())
                    .is_none()
            );
            let chain = session.parameter_activation(first).unwrap();
            assert_eq!(selected.selection(first), parsed_first.then_some(chain));
            assert!(selected.users(chain.pps.unwrap()).is_none());
            assert!(selected.users(chain.sps.unwrap()).is_none());
            index
                .pictures
                .get(&frame.id)
                .unwrap()
                .as_ref()
                .unwrap_err()
                .as_ref()
                .clone()
        };

        let failure = observe(&units, true);
        assert!(matches!(
            find_source::<crate::AnalyzerError>(&failure),
            Some(crate::AnalyzerError::InvalidRange(_))
        ));
        assert_eq!(
            DiagnosticReport::capture(&failure).code(),
            "analyzer.invalid_range"
        );
        assert!(!format!("{failure} {failure:?}").contains("out of bounds"));
        assert_eq!(failure, observe(&units, true));

        // An earlier codec error must stop iteration before the invalid range.
        let first = &mut units[first.0 as usize];
        first.byte_range.end = first.byte_range.start + 1;
        let header = observe(&units, false);
        assert!(find_source::<H264CodecError>(&header).is_some());
        assert!(find_source::<crate::AnalyzerError>(&header).is_none());
        assert_ne!(failure, header);
    }

    fn repeated_config(extra: &[&[&[u8]]]) -> AnalysisSession {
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
        for (i, units) in extra.iter().enumerate() {
            tag(66 + i as u8, &sample(0x17, units));
        }
        crate::Inputs::from_bytes("again.flv", bytes.into(), None).unwrap()
    }

    #[test]
    fn malformed_second_slice_keeps_only_the_successfully_parsed_prefix() {
        let session = repeated_config(&[&[IDR, &[0x65], IDR]]);
        let failed = &session.frames[4];
        let [first, bad, skipped] = failed.sub_units.as_slice() else {
            panic!("expected three physical VCL units");
        };
        assert!(session.reference_error(failed.id).is_some());
        assert!(session.picture_references(failed.id).is_none());
        let selected = session.parameter_selection(*first).unwrap();
        let previous = session.picture_references(FrameId(3)).unwrap().slices[0].sub_unit_id;
        assert_eq!(session.parameter_activation(previous), Some(selected));
        assert!(session.parameter_activation(*first).is_none());
        assert!(session.parameter_selection(*bad).is_none());
        assert!(session.parameter_selection(*skipped).is_none());
        assert_eq!(session.parameter_coverage().local_selections, 1);
        for owner in [selected.pps.unwrap(), selected.sps.unwrap()] {
            assert_eq!(
                session.parameter_users(owner).unwrap(),
                &SnapshotVec::from(vec![previous])
            );
        }
    }

    #[test]
    fn activation_tracks_real_commits_even_with_id_reuse_inside_one_record() {
        use codec_h264::{nalu::NalUnit, pps::Pps, sps::chroma_format_idc::ChromaFormatIdc};
        use tokio_util::bytes::Bytes;
        use wire_codec::{WireDecode, WireEncode};

        let nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let mut changed = Pps::try_from((ChromaFormatIdc::Chroma420, &nal)).unwrap();
        changed.pic_init_qp_minus26 += 1;
        let changed = changed.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let session = repeated_config(&[&[&changed, IDR, PPS], &[PPS, IDR]]);
        let slice = |id| session.picture_references(FrameId(id)).unwrap().slices[0].sub_unit_id;
        let active = |id| *session.parameter_activation(slice(id)).unwrap();
        let declarations = |id| session.parameter_declarations(FrameId(id)).unwrap();
        let first = active(1);
        let second = active(3);
        // Even an identical sequence header replaces the complete table.
        for (id, chain) in [(0, first), (2, second)] {
            let records = declarations(id);
            assert_eq!(records.len(), 2);
            assert_eq!(chain.sps, Some(records[0]));
            assert_eq!(chain.pps, Some(records[1]));
            assert_eq!((records[0].ordinal, records[1].ordinal), (0, 1));
            assert_eq!(
                (records[0].kind, records[1].kind),
                (ParameterKind::Sps, ParameterKind::Pps)
            );
            assert!(chain.vps.is_none());
        }
        assert_ne!(first.pps, second.pps);
        // A PPS on either side of one slice has the same ID. Only the first
        // applies to that slice. An exact in-band repeat keeps its owner.
        let commits = declarations(4);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].id, commits[1].id);
        assert_eq!(commits[0].unit, Some(session.frames[4].sub_units[0]));
        assert_eq!(commits[1].unit, Some(session.frames[4].sub_units[2]));
        assert!(session.parameter_declarations(FrameId(5)).is_none());
        for (id, declaration) in [(4, commits[0]), (5, commits[1])] {
            assert_eq!(active(id).pps, Some(declaration));
            assert_eq!(active(id).sps, second.sps);
            assert_eq!(
                session.parameter_users(declaration).unwrap(),
                &SnapshotVec::from(vec![slice(id)])
            );
            assert!(
                session
                    .parameter_activation(declaration.unit.unwrap())
                    .is_none()
            );
        }
        assert_eq!(
            session.parameter_users(first.pps.unwrap()).unwrap(),
            &SnapshotVec::from(vec![slice(1)])
        );
        assert_eq!(
            session.parameter_users(second.sps.unwrap()).unwrap(),
            &SnapshotVec::from(vec![slice(3), slice(4), slice(5)])
        );
    }

    #[test]
    fn projected_parameter_trial_and_epoch_reset_preserve_historical_users() {
        use crate::index::video::NalVideo;
        use crate::presentation::{PresentationIndex, Restart};
        use crate::{ByteBacking, RecordContext, SourceUnit, VideoAnalyzer};
        use tokio_util::bytes::Bytes;

        let session = repeated_config(&[&[IDR], &[IDR], &[IDR], &[IDR]]);
        let track = session.frames[0].track_id;
        let mut analyzer = NalVideo::default();
        let mut graph = Default::default();
        let projected = |bytes: &'static [u8], i| SourceUnit {
            unit: None,
            packet: None,
            target: crate::targets::H264_NALU,
            backing: ByteBacking::Decoded {
                bytes: Bytes::from_static(bytes),
            },
            before: i,
            after: i + 1,
        };
        let config = [projected(SPS, 0), projected(PPS, 1)];
        let coded = |i: usize| session.frames[i].sub_units[0];
        let slice = |i| SourceUnit {
            unit: Some(coded(i)),
            ..projected(IDR, 0)
        };
        let observe = |analyzer: &mut NalVideo,
                       graph: &mut PresentationIndex,
                       i: usize,
                       epoch,
                       projection: &[SourceUnit]| {
            graph.begin(session.frames[i].id, Restart::Unknown);
            analyzer
                .observe(
                    RecordContext {
                        format: crate::formats::RTSP,
                        source: &session.source,
                        frame: &session.frames[i],
                        units: &session.sub_units,
                        projected: Some(Ok(projection)),
                        sample: projection.iter().any(|n| n.unit.is_some()),
                        epoch: Some(epoch),
                        description: None,
                    },
                    graph,
                )
                .unwrap();
        };
        observe(&mut analyzer, &mut graph, 0, 1, &config);
        observe(&mut analyzer, &mut graph, 1, 1, &[slice(1)]);
        let prefix = analyzer.clone();
        let initial = &prefix.reference_index().selections;
        let old = initial.activation(coded(1)).unwrap().pps.unwrap();
        assert_eq!((old.frame, old.unit, old.ordinal), (FrameId(0), None, 1));
        // The new epoch clears slots. Its valid SPS must not survive a
        // malformed PPS later in the very same projected update.
        observe(
            &mut analyzer,
            &mut graph,
            2,
            2,
            &[projected(SPS, 0), projected(&[0x68], 1)],
        );
        assert!(
            analyzer
                .parameters(track)
                .unwrap()
                .declarations(FrameId(2))
                .is_none()
        );
        // The fixture's intervening P picture has no projected IDR.
        graph.begin(FrameId(3), Restart::Unknown);
        observe(&mut analyzer, &mut graph, 4, 2, &[slice(4)]);
        assert!(analyzer.reference_index().pictures[&FrameId(4)].is_err());
        observe(&mut analyzer, &mut graph, 5, 2, &config);
        observe(&mut analyzer, &mut graph, 6, 2, &[slice(6)]);
        // A later epoch without a declaration cannot inherit the old chain.
        observe(&mut analyzer, &mut graph, 7, 3, &[slice(7)]);
        let links = analyzer.reference_index();
        assert!(links.pictures[&FrameId(7)].is_err());
        let selections = &links.selections;
        let new = selections.activation(coded(6)).unwrap().pps.unwrap();
        assert_eq!(new.frame, FrameId(5));
        assert_eq!(
            selections.users(old).unwrap(),
            &SnapshotVec::from(vec![coded(1)])
        );
        assert_eq!(
            selections.users(new).unwrap(),
            &SnapshotVec::from(vec![coded(6)])
        );
        assert_eq!(initial.users(old), selections.users(old));
        assert!(initial.users(new).is_none());
    }

    #[test]
    fn repeated_avcc_preserves_the_dpb_and_defaults_to_the_first_slice() {
        use crate::{EntityAnchor, LayerRole};
        let session = repeated_config(&[]);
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
        let session = crate::Inputs::from_source(bytes, crate::formats::AVC_ANNEX_B)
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
        let session = crate::Inputs::from_source(bytes, crate::formats::AVC_ANNEX_B).unwrap();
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
        let session = crate::Inputs::from_source(bytes, crate::formats::AVC_ANNEX_B).unwrap();
        let picture = session.picture_references(FrameId(3)).unwrap();
        assert_eq!(picture.poc, 0);
        assert_eq!(
            picture.details,
            PictureDetails::FrameNumber {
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
    fn invalid_hevc_pps_ends_its_lifetime_without_claiming_a_new_declaration() {
        use codec_hevc::params::{HevcPps, HevcSps, HevcVps};
        use std::num::NonZeroU32;
        use wire_codec::WireEncode;

        let vps = HevcVps::default().to_nalu().encode_to_bytes().unwrap();
        let sps = HevcSps::minimal_main(
            NonZeroU32::new(640).unwrap(),
            NonZeroU32::new(360).unwrap(),
            Default::default(),
        )
        .to_nalu()
        .encode_to_bytes()
        .unwrap();
        let pps = HevcPps::default().to_nalu().encode_to_bytes().unwrap();
        // PPS 0 with an unsupported POC reset extension invalidates that ID.
        let invalid = &[0x44, 1, 0xc5, 0xf5, 0x81, 0x15, 2, 0xa0];
        let idr = &[0x26, 1, 0xef, 0xca, 0xba];
        let bytes = source(&[&vps, &sps, &pps, idr, invalid, idr, &pps, idr]);
        let s = crate::Inputs::from_source(bytes, crate::formats::HEVC_ANNEX_B).unwrap();
        let unit = |i: usize| s.frames[i].sub_units[0];
        let first = s.parameter_activation(unit(3)).unwrap();
        assert!(s.parameter_declarations(FrameId(4)).is_none());
        assert!(s.parameter_activation(unit(5)).is_none());
        let recovered = s.parameter_activation(unit(7)).unwrap();
        assert_eq!(first.vps.unwrap().frame, FrameId(0));
        assert_eq!((first.vps, first.sps), (recovered.vps, recovered.sps));
        for (chain, id) in [(first, 2), (recovered, 6)] {
            let pps = chain.pps.unwrap();
            assert_eq!(pps.frame, FrameId(id));
            assert_eq!(
                s.parameter_users(pps).unwrap(),
                &SnapshotVec::from(vec![unit(id as usize + 1)])
            );
        }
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
            |nals| crate::Inputs::from_source(source(nals), crate::formats::HEVC_ANNEX_B).unwrap();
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
        let first = full
            .parameter_activation(pic(2).slices[0].sub_unit_id)
            .unwrap();
        assert_eq!(first.sps.unwrap().frame, FrameId(0));
        assert_eq!(first.pps.unwrap().frame, FrameId(1));
        assert_eq!(first.vps, None);
        assert_eq!(
            full.parameter_activation(pic(9).slices[0].sub_unit_id),
            Some(first)
        );
        assert_eq!(pic(9).poc, 8);
        let PictureDetails::ReferenceSet { rps, .. } = &pic(9).details else {
            panic!()
        };
        assert_eq!(
            rps.iter().map(|r| r.frame_id).collect::<Vec<_>>(),
            [f(3), f(4), f(2)]
        );
        assert!(rps.iter().all(|r| !r.used));
        assert_eq!(pic(9).dpb.marking, DpbMarking::ReferenceSet);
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
            PictureDetails::ReferenceSet {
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
            PictureDetails::ReferenceSet {
                skipped_rasl: true,
                ..
            }
        ));
        assert_eq!(pic(3).slices[0].lists, [vec![None, None, None], vec![f(2)]]);
        assert_eq!(pic(4).slices[0].lists[1], [f(3), f(2)]);
        assert_eq!(pic(6).poc, 12);
        assert_eq!(pic(6).slices[0].lists[0], [f(2)]);
        assert_eq!(pic(3).missing_slot_count(), 3);
        assert_eq!(pic(2).dpb.marking, DpbMarking::RandomAccessReset);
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
            SessionBuilder::new(crate::formats::AVC_ANNEX_B, SessionOrigin::LiveTransport);
        let tail = draft.frames.split_off(8);
        let prefix = builder
            .snapshot_appended(bytes.clone(), &mut draft)
            .unwrap();
        for frame in tail {
            draft.frames.push(frame);
        }
        let appended = builder
            .snapshot_appended(bytes.clone(), &mut draft)
            .unwrap();
        assert_eq!(appended.append_base_revision(), Some(prefix.revision));
        assert!(prefix.picture_references(FrameId(8)).is_none());
        let offline = SessionBuilder::new(crate::formats::AVC_ANNEX_B, SessionOrigin::Recording)
            .finish(bytes.clone(), draft.clone())
            .unwrap();
        for (i, idr, p) in [(8, 2, 6), (9, 5, 7)] {
            let picture = appended.picture_references(FrameId(i)).unwrap();
            let slice = picture.slices[0].sub_unit_id;
            let selected = appended.parameter_activation(slice).unwrap();
            assert_eq!(Some(selected), offline.parameter_activation(slice));
            assert!(prefix.parameter_activation(slice).is_none());
            let pps = selected.pps.unwrap();
            assert_eq!(prefix.parameter_users(pps).unwrap().len(), 2);
            assert_eq!(appended.parameter_users(pps).unwrap().len(), 3);
            assert_eq!(appended.parameter_users(pps), offline.parameter_users(pps));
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
        let replay = builder.snapshot_appended(bytes, &mut draft).unwrap();
        assert!(replay.reference_error(FrameId(6)).is_some());
        assert!(replay.reference_error(FrameId(8)).is_some());
        assert!(appended.picture_references(FrameId(8)).is_some());
        let changed = appended.picture_references(FrameId(8)).unwrap().slices[0].sub_unit_id;
        assert!(replay.parameter_activation(changed).is_none());
        assert_eq!(
            replay.parameter_selection(changed),
            appended.parameter_activation(changed)
        );
        assert!(!replay.parameter_coverage().is_complete());
        assert!(appended.parameter_coverage().is_complete());
        assert!(prefix.parameter_coverage().is_complete());
        let pps = appended.parameter_activation(changed).unwrap().pps.unwrap();
        assert_eq!(appended.parameter_users(pps).unwrap().len(), 3);
        assert_eq!(replay.parameter_users(pps).unwrap().len(), 1);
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
    fn resolved_sets_belong_to_the_exact_coded_unit_and_codec() {
        let s =
            crate::Inputs::from_source(source(&[SPS, PPS, IDR, P]), crate::formats::AVC_ANNEX_B)
                .unwrap();
        let coded = s.picture_references(FrameId(2)).unwrap().slices[0].sub_unit_id;
        assert!(std::ptr::eq(
            s.avc_parameter_sets(coded).unwrap(),
            s.avc_decoder_parameters(FrameId(2)).unwrap()
        ));
        assert!(s.hevc_parameter_sets(coded).is_none());
        assert!(s.avc_parameter_sets(SubUnitId(0)).is_none());
        assert!(s.avc_parameter_sets(SubUnitId(u32::MAX)).is_none());
    }

    #[test]
    fn discontinuity_invalidates_only_until_next_idr() {
        for invalid in [&[0x41][..], &[0x42, 0x80], &[10, 0x80]] {
            let bytes = source(&[SPS, PPS, IDR, invalid, P, IDR, P]);
            let session = crate::Inputs::from_source(bytes, crate::formats::AVC_ANNEX_B).unwrap();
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
