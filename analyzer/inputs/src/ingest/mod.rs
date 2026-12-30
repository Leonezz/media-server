use crate::Movie;

use codec_h26x::{LengthPrefixedNalu, length_prefixed_nalus};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu_header::NaluHeader,
    nalu_type::NALUType,
};
use codec_hevc::nalu::{HevcAccessUnitHeaders, HevcLayerId, HevcNaluHeader, HevcNaluType};
use tokio_util::bytes::Bytes;

use crate::{
    detect::InputFormat,
    errors::AnalyzerResult,
    model::{FrameId, FrameKind, SubUnit, SubUnitId, SubUnitKind},
    source::ByteSource,
};

pub mod adts;
pub mod annexb;
mod audio;
pub mod av1;
pub mod detect;
pub mod elementary;
pub mod flv;
pub mod ivf;
pub mod matroska;
pub mod moq;
pub mod mp4;
pub(crate) mod mpeg;
pub mod mpegps;
pub mod mpegts;
pub mod ogg;
pub mod pcap;
pub(crate) mod presentation;
pub mod signaling;
pub(crate) mod vp;

/// A single video sample cannot reconstruct a separate alpha plane.
/// An incomplete association also precludes an opaque fallback.
pub fn requires_separate_alpha(session: &crate::AnalysisSession, id: crate::TrackId) -> bool {
    use self::{matroska::MatroskaSession, mp4::MovieInventory};
    session.mp4_av2_alpha(id).is_some()
        || session
            .matroska_track(id)
            .is_some_and(matroska::separate_alpha)
}

/// AV2-ISOBMFF §3.2.3 applies sample-entry properties to the direct
/// layer. Resolve its physical X/M numbers in the presentation sample,
/// which may predate both a renumbering and the sample that released it.
fn av2_direct_description<'a>(
    session: &'a crate::AnalysisSession,
    output: &elementary::FrameAssembly,
) -> Option<&'a mp4::Mp4Description> {
    use self::mp4::MovieInventory;
    let elementary::FrameSyntax::Av2 { header, .. } = output.syntax else {
        return None;
    };
    let direct = session.mp4_record(output.record)?.av2_direct_layer?;
    if (header.xlayer_id(), header.mlayer_id()) != direct {
        return None;
    }
    session.mp4_description(output.record)
}

pub fn av2_container_color(
    session: &crate::AnalysisSession,
    output: &elementary::FrameAssembly,
) -> Option<crate::VideoColor> {
    av2_direct_description(session, output)?.color
}

/// Keep raw components available without interpreting depth or segmentation
/// data as a colour texture. Monochrome auxiliary images remain viewable.
pub fn av2_allows_colour_preview(
    session: &crate::AnalysisSession,
    output: &elementary::FrameAssembly,
) -> bool {
    use analyzer_core::presentation::AuxiliaryPlane;
    use codec_av2::seq::Av2ChromaFormat;
    let elementary::FrameSyntax::Av2 {
        auxiliary_plane,
        chroma_format,
        ..
    } = output.syntax
    else {
        return false;
    };
    if auxiliary_plane == Some(AuxiliaryPlane::Conflicting) {
        return false;
    }
    // An LCR can describe another layer beyond the direct pixi, or an
    // elementary stream with no container declaration at all.
    if matches!(
        auxiliary_plane,
        Some(AuxiliaryPlane::Depth | AuxiliaryPlane::Segmentation)
    ) && chroma_format != Av2ChromaFormat::Monochrome
    {
        return false;
    }
    let pixi = av2_direct_description(session, output).and_then(mp4::Mp4Description::av2_pixels);
    mp4_adapter::track::av2_allows_colour_preview(pixi)
        || pixi
            .and_then(mp4::direct_auxiliary)
            .is_some_and(|plane| Some(plane) == auxiliary_plane)
}

/// Colour information belongs to the sample's actual description, even
/// when another description of its track is now active.
pub fn video_color(session: &crate::AnalysisSession, id: FrameId) -> Option<crate::VideoColor> {
    use self::matroska::MatroskaSession;
    use self::mp4::MovieInventory;
    if session.frame(id)?.codec == crate::codecs::AV2 {
        return av2_container_color(session, elementary::output_for_record(session, id)?);
    }
    if let Some(desc) = session.mp4_description(id) {
        return desc.color;
    }
    let video = session.matroska_track(session.frame(id)?.track_id)?.video?;
    let color = video.colour?;
    Some(crate::VideoColor {
        primaries: u16::try_from(color.primaries).ok(),
        transfer: u16::try_from(color.transfer).ok(),
        matrix: u16::try_from(color.matrix).ok(),
        // RFC 9559 §5.1.4.1.28.25. Unspecified and matrix-defined
        // ranges do not assert either of the two explicit values.
        full_range: match color.range {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        },
    })
}

/// Opaque container state shared by an ingest draft and its published snapshots.
/// Each format owns its accessors and the meaning of configuration offsets.
#[derive(Debug, Clone, Default)]
pub struct ContainerConfigs {
    /// Append-only findings produced while reading the physical container.
    pub(crate) issues: crate::SnapshotVec<crate::DiagnosticIssue>,
    /// Optional reader-owned lookup into its existing record table. A snapshot
    /// retains the table and this stateless projection together.
    project: Option<fn(&ContainerConfigs, FrameId) -> Option<RecordMetadata>>,
    /// Installed by the reader. Fragmentation alone says nothing about how
    /// packets must be assembled, validated or mapped to their original bytes.
    pub(crate) packet_units: Option<fn(&ContainerConfigs, UnitInput<'_>) -> Projection>,
    pub(crate) video: crate::video::Bindings,
    pub(crate) video_track: Option<Box<crate::TrackCapabilities>>,
    pub(crate) video_assembly: elementary::AssemblyIndex,
    pub(crate) video_metadata: imbl::HashSet<FrameId>,
    pub(crate) flv: flv::FlvConfigs,
    pub(crate) framing: Option<analyzer_core::FramingIndex>,
    pub(crate) elementary: audio::Runs,
    pub(crate) adts: adts::Index,
    pub(crate) audio_configs: imbl::HashMap<FrameId, crate::audio::IndexedAudioConfig>,
    pub(crate) matroska: matroska::Records,
    pub(crate) loc_packets: imbl::HashMap<crate::TransportId, crate::PacketId>,
    pub(crate) rtp_evidence: imbl::HashMap<crate::TransportId, crate::RtpEvidence>,
    pub(crate) rtp_parameters: crate::index::parameters::rtp::RtpRecords,
    pub(crate) local_delivery: imbl::HashMap<crate::TransportId, LocalDelivery>,
    pub(crate) live_queue_events: imbl::HashMap<u64, crate::SnapshotVec<crate::TransportId>>,
    pub(crate) delivery_events: imbl::HashMap<FrameId, crate::SnapshotVec<crate::TransportId>>,
    pub(crate) ogg: ogg::Records,
    pub(crate) ivf: ivf::IvfRecords,
    pub(crate) mp4: mp4::Mp4Records,
    pub(crate) mpegts: mpegts::MpegTsRecords,
    pub(crate) mpeg_tracks: imbl::HashMap<crate::TrackId, crate::TrackCapabilities>,
    pub(crate) mpegps: imbl::HashMap<FrameId, mpegps::PsFrameRecord>,
    pub(crate) pcap: pcap::PcapRecords,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum RecordOutput {
    #[default]
    Unchanged,
    /// Preserve coded displays for inspection but hide the block during playback.
    Suppress,
    /// The composition time of the sample is absent from the movie timeline.
    ExcludeClock,
    /// A suppressed physical observation with neither decoding nor presentation time.
    Untimed,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RecordMetadata {
    pub binding: Option<crate::SampleBinding>,
    pub description: Option<crate::SampleDescription>,
    pub sample: bool,
    pub output: RecordOutput,
    pub decode_us: Option<i64>,
}

impl RecordMetadata {
    fn epoch(epoch: u64) -> Self {
        Self {
            binding: Some(crate::SampleBinding {
                discontinuity: Some(epoch),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

/// One local transport event is either a queue decision or a sink receipt.
/// Their reverse indexes use distinct identities, including for a replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalDelivery {
    Queue(crate::LiveQueueDecision),
    Sink(crate::DeliveryEvidence),
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
#[error("transport event {0:?} already has different local delivery evidence")]
pub struct DeliveryConflict(pub crate::TransportId);

impl ContainerConfigs {
    /// Only the first registration adds reverse links. Repeating that exact
    /// evidence is idempotent, and a conflict leaves all indexes unchanged.
    pub fn record_local_delivery(
        &mut self,
        event: crate::TransportId,
        evidence: LocalDelivery,
    ) -> Result<(), DeliveryConflict> {
        use imbl::hashmap::Entry;

        match self.local_delivery.entry(event) {
            Entry::Occupied(entry) if *entry.get() == evidence => Ok(()),
            Entry::Occupied(_) => Err(DeliveryConflict(event)),
            Entry::Vacant(entry) => {
                match entry.insert(evidence) {
                    LocalDelivery::Queue(decision) => {
                        for seq in decision.related_frames() {
                            self.live_queue_events.entry(seq).or_default().push(event);
                        }
                    }
                    LocalDelivery::Sink(receipt) => {
                        if let Some(record) = receipt.record {
                            self.delivery_events.entry(record).or_default().push(event);
                        }
                    }
                }
                Ok(())
            }
        }
    }

    pub fn record_rtp_evidence(
        &mut self,
        record: crate::TransportId,
        evidence: crate::RtpEvidence,
    ) {
        self.rtp_evidence.insert(record, evidence);
    }

    /// Resolve a late datagram only through the original capture unit.
    pub fn link_rtp_packet(
        &mut self,
        record: crate::TransportId,
        unit: u64,
        packet: crate::PacketId,
    ) {
        if let Some(evidence) = self.rtp_evidence.get_mut(&record)
            && evidence.unit == unit
            && evidence.packet_id.is_none()
        {
            evidence.packet_id = Some(packet);
        }
    }

    pub(crate) fn metadata(&self, id: FrameId) -> RecordMetadata {
        self.project
            .and_then(|lookup| lookup(self, id))
            .unwrap_or_default()
    }
}

pub type IngestDraft = analyzer_core::Records<ContainerConfigs>;

/// Link `MediaFrame.packet_ids` and `PacketRecord.frame_id` / `extra_frame_ids` bidirectionally.
/// Zero-byte synthesized `Config` frames never steal primary `pkt.frame_id` from real media packets.
fn link_packets(draft: &mut IngestDraft, frame_id: FrameId, packet_ids: Vec<crate::PacketId>) {
    let is_synthesized_config = draft
        .frames
        .get(frame_id.0 as usize)
        .is_some_and(|f| f.kind == FrameKind::Config && f.payload_range.is_empty());
    for &pid in &packet_ids {
        let idx = pid.0 as usize;
        if idx < draft.packets.len() {
            let pkt = &mut draft.packets[idx];
            if is_synthesized_config {
                if pkt.frame_id != Some(frame_id) && !pkt.extra_frame_ids.contains(&frame_id) {
                    pkt.extra_frame_ids.push(frame_id);
                }
                continue;
            }
            match pkt.frame_id {
                None => pkt.frame_id = Some(frame_id),
                Some(first) if first != frame_id && !pkt.extra_frame_ids.contains(&frame_id) => {
                    pkt.extra_frame_ids.push(frame_id);
                }
                _ => {}
            }
        }
    }
    draft.frames[frame_id.0 as usize].packet_ids = packet_ids;
}

// Enhancement-only samples stay navigable and do not consume a
// description on the base-layer presentation timeline.
pub(crate) fn note_hevc_auxiliary(caps: &mut crate::TrackCapabilities) {
    if !caps.indexed && caps.demux_supported && caps.reason.is_none() {
        caps.preview_compatible = false;
        caps.reason = Some(crate::codecs::hevc_base_layer());
    }
}

pub(crate) fn track_capabilities_mut(
    draft: &mut IngestDraft,
    id: crate::TrackId,
) -> Option<&mut crate::TrackCapabilities> {
    let track = draft.tracks.get_mut(id.0 as usize)?;
    if let Some(info) = &mut track.container_info {
        return Some(&mut info.capabilities);
    }
    let records = &mut draft.container_configs;
    records
        .matroska
        .capabilities_mut(id)
        .or_else(|| records.video_track.as_deref_mut().filter(|_| id.0 == 0))
}

/// Project one record at a time. Indexing and published queries supply the
/// same facts. A reader can decline a record, or report that it is damaged.
pub(crate) type Projection = Option<AnalyzerResult<Vec<crate::SourceUnit>>>;

#[derive(Clone, Copy)]
pub(crate) struct UnitInput<'a> {
    pub source: &'a ByteSource,
    pub frame: &'a crate::MediaFrame,
    pub units: &'a crate::SnapshotVec<SubUnit>,
    pub packets: &'a crate::SnapshotVec<crate::PacketRecord>,
    pub time: Option<crate::FrameTime>,
}

impl<'a> UnitInput<'a> {
    pub(crate) fn draft(
        source: &'a ByteSource,
        draft: &'a IngestDraft,
        frame: &'a crate::MediaFrame,
    ) -> Self {
        Self {
            source,
            frame,
            units: &draft.sub_units,
            packets: &draft.packets,
            time: draft.frame_times.get(&frame.id).copied(),
        }
    }
}

pub(crate) fn projected_units(
    session: &crate::AnalysisSession,
    frame: &crate::MediaFrame,
) -> Projection {
    use crate::index::BuiltinSession;
    let configs = &session.builtin()?.container_configs;
    configs.packet_units?(
        configs,
        UnitInput {
            source: &session.source,
            frame,
            units: &session.sub_units,
            packets: &session.packets,
            time: session.frame_time(frame.id),
        },
    )
}

pub fn ingest_source(source: &ByteSource, format: InputFormat) -> AnalyzerResult<IngestDraft> {
    ingest_observed(source, format, &mut ())
}

pub(crate) fn ingest_observed(
    source: &ByteSource,
    format: InputFormat,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    crate::detect::readers().read(format, source, observer, &mut |_, _, _| Ok(()))
}

/// Keep the NAL selectors consistent across files and live captures.
fn hevc_nalu_label(ty: HevcNaluType, len: usize) -> String {
    let name = match ty {
        HevcNaluType::PrefixSeiNut => "Prefix SEI",
        HevcNaluType::SuffixSeiNut => "Suffix SEI",
        HevcNaluType::VpsNut => "VPS",
        HevcNaluType::SpsNut => "SPS",
        HevcNaluType::PpsNut => "PPS",
        HevcNaluType::AudNut => "AUD",
        HevcNaluType::EosNut => "End of sequence",
        HevcNaluType::EobNut => "End of bitstream",
        HevcNaluType::FdNut => "Filler data",
        HevcNaluType::BlaWLp | HevcNaluType::BlaWRadl | HevcNaluType::BlaNLp => "BLA",
        HevcNaluType::IdrWRadl | HevcNaluType::IdrNLp => "IDR",
        HevcNaluType::CraNut => "CRA",
        _ => return format!("HEVC NALU type {} ({len}B)", ty.as_u8()),
    };
    format!("HEVC {name} (type {}, {len}B)", ty.as_u8())
}

fn avc_nalu_label(ty: NALUType, len: usize) -> String {
    let name = match ty {
        NALUType::SPS => "SPS",
        NALUType::PPS => "PPS",
        NALUType::IDRSlice => "IDR Slice",
        NALUType::NonIDRSlice => "Non-IDR Slice",
        NALUType::SEI => "SEI",
        NALUType::AccessUnitDelimiter => "AUD",
        _ => "NALU",
    };
    format!("H.264 {name} (type {}, {len}B)", u8::from(ty))
}

/// Common damage and layer accounting for elementary and length-prefixed NALs.
#[derive(Default)]
pub(crate) struct NaluSample {
    pub damaged: bool,
    pub hevc: HevcAccessUnitHeaders,
    pub hevc_base_vcl: Option<SubUnitId>,
    pub failures: analyzer_core::LengthFailures,
}

impl NaluSample {
    pub(crate) fn index(
        &mut self,
        id: SubUnitId,
        frame_id: FrameId,
        start: usize,
        bytes: &[u8],
        is_hevc: bool,
    ) -> (SubUnit, FrameKind) {
        let len = bytes.len();
        let first = bytes[0];
        let (kind, inspect_target, label, frame_kind) = if is_hevc {
            let ty = HevcNaluType::from_header_byte(first);
            let nal_type = ty.as_u8();
            let mut label = hevc_nalu_label(ty, len);
            let header = match HevcNaluHeader::from_prefix(bytes) {
                Ok(header) => {
                    self.hevc.observe(header);
                    if self.hevc.base_vcl().is_some() {
                        self.hevc_base_vcl.get_or_insert(id);
                    }
                    Some(header)
                }
                Err(_) => {
                    self.damaged = true;
                    None
                }
            };
            let frame_kind = if let Some(header) = header
                && header.layer_id != HevcLayerId::BASE
            {
                label = format!("{label} · layer {}", header.layer_id.get());
                FrameKind::Script
            } else if ty.is_parameter_set() {
                FrameKind::Config
            } else if ty.is_random_access() {
                FrameKind::VideoKey
            } else if ty.is_vcl() {
                FrameKind::VideoDelta
            } else {
                FrameKind::Script
            };
            (
                SubUnitKind::Tagged {
                    schema: crate::units::HEVC_NALU,
                    code: nal_type,
                },
                crate::targets::HEVC_NALU,
                label,
                frame_kind,
            )
        } else {
            let ty = match NaluHeader::try_from(first) {
                Ok(header) => header.nal_unit_type,
                Err(_) => {
                    self.damaged = true;
                    NALUType::from_header_byte(first)
                }
            };
            let nal_type = u8::from(ty);
            let target = match ty {
                NALUType::SPS => crate::targets::H264_SPS,
                NALUType::PPS => crate::targets::H264_PPS,
                _ => crate::targets::H264_NALU,
            };
            let frame_kind = match ty {
                NALUType::SPS | NALUType::PPS | NALUType::SPSExtension => FrameKind::Config,
                NALUType::IDRSlice => FrameKind::VideoKey,
                _ if ty.is_vcl() => FrameKind::VideoDelta,
                _ => FrameKind::Script,
            };
            (
                SubUnitKind::Tagged {
                    schema: crate::units::H264_NALU,
                    code: nal_type,
                },
                target,
                avc_nalu_label(ty, len),
                frame_kind,
            )
        };
        (
            SubUnit {
                id,
                frame_id,
                kind,
                label,
                byte_range: start..start + len,
                inspect_target,
            },
            frame_kind,
        )
    }
}

pub trait SampleFraming {
    fn sample_nalu_length_size(&self, id: FrameId) -> Option<u8>;
    fn truncated_nalu_size(&self, id: FrameId) -> Option<(u64, usize)>;
}

impl SampleFraming for crate::AnalysisSession {
    /// Width of the NAL length prefix in this coded sample. Parameter sets in
    /// configuration records have their own lengths, independent of this width.
    fn sample_nalu_length_size(&self, id: FrameId) -> Option<u8> {
        if let Some(binding) = self.framing().and_then(|index| index.widths.binding(id)) {
            return Some(binding.state.value);
        }
        match self.format {
            // A failed payload still uses the width of its validated
            // description. Configuration records have no sample clock.
            crate::formats::MATROSKA => {
                crate::MatroskaSession::matroska_sample(self, id)?.length_size
            }
            crate::formats::MP4 if self.mp4_record(id)?.clock().is_some() => {
                self.mp4_nalu_length_size(id)
            }
            _ => None,
        }
    }

    /// Read only the indexed tail's length prefix. This keeps diagnostic lists
    /// independent of the active inspector and of the size of a coded picture.
    /// A damaged sample or incomplete prefix alone is not evidence of a short NAL.
    fn truncated_nalu_size(&self, id: FrameId) -> Option<(u64, usize)> {
        if let Some(index) = self.framing()
            && index.widths.binding(id).is_some()
        {
            let analyzer_core::LengthFailure::ShortPayload {
                declared,
                available,
                ..
            } = index.failures(id)?.terminal.as_ref()?
            else {
                return None;
            };
            return Some((*declared as u64, available.len()));
        }
        let f = self.frame(id)?;
        if !f.is_corrupted {
            return None;
        }
        let width = usize::from(self.sample_nalu_length_size(id)?);
        let data = &f.payload_range;
        let end = match f.sub_units.last().and_then(|&id| self.sub_unit(id)) {
            Some(unit)
                if unit.kind == SubUnitKind::RawPayload && unit.byte_range.end == data.end =>
            {
                unit.byte_range.start
            }
            // A complete length may have arrived without any NAL body.
            Some(unit) if unit.byte_range.end.checked_add(width) == Some(data.end) => data.end,
            None if data.len() == width => data.end,
            _ => return None,
        };
        let start = end.checked_sub(width).filter(|&at| at >= data.start)?;
        let prefix = self.source.slice_bytes(start..end).ok()?;
        let declared = wire_codec::ByteReader::from_slice(&prefix)
            .read_uint_be(width)
            .ok()?;
        let available = data.end.checked_sub(end)?;
        (declared > available as u64).then_some((declared, available))
    }
}

pub(crate) fn split_length_prefixed_sub_units(
    payload_file_start: usize,
    payload: &Bytes,
    len_size: u8,
    is_hevc: bool,
    frame_id: FrameId,
    sub_units: &mut crate::SnapshotVec<SubUnit>,
    out_ids: &mut Vec<SubUnitId>,
) -> NaluSample {
    let mut sample = NaluSample::default();
    for unit in length_prefixed_nalus(payload, len_size) {
        let complete = matches!(unit, LengthPrefixedNalu::Complete(_));
        let range = match unit {
            LengthPrefixedNalu::Complete(range) => range,
            LengthPrefixedNalu::Empty(prefix) => {
                sample.failures.first_empty.get_or_insert(prefix);
                sample.failures.empty_count += 1;
                sample.damaged = true;
                continue;
            }
            LengthPrefixedNalu::Truncated {
                prefix,
                declared,
                available,
            } => {
                sample.failures.terminal = Some(analyzer_core::LengthFailure::ShortPayload {
                    prefix,
                    declared,
                    available: available.clone(),
                });
                sample.damaged = true;
                available
            }
            LengthPrefixedNalu::TruncatedPrefix(prefix) => {
                sample.failures.terminal = Some(analyzer_core::LengthFailure::IncompletePrefix {
                    prefix,
                    expected: len_size,
                });
                sample.damaged = true;
                break;
            }
            LengthPrefixedNalu::InvalidWidth(width) => {
                sample.failures.terminal =
                    Some(analyzer_core::LengthFailure::InvalidWidth { width });
                sample.damaged = true;
                break;
            }
        };
        if !range.is_empty() {
            let id = SubUnitId(sub_units.len() as u32);
            let (mut unit, _) = sample.index(
                id,
                frame_id,
                payload_file_start + range.start,
                &payload[range],
                is_hevc,
            );
            if !complete {
                // Keep the bytes and the codec inspector, but never publish a
                // partial parameter set as state for subsequent pictures.
                unit.kind = SubUnitKind::RawPayload;
                unit.label.insert_str(0, "Truncated ");
            }
            sub_units.push(unit);
            out_ids.push(id);
        }
    }
    sample
}

pub(crate) fn extract_avcc_ps_subunits(
    payload_file_start: usize,
    avcc: &[u8],
    frame_id: FrameId,
    sub_units: &mut crate::SnapshotVec<SubUnit>,
    out_ids: &mut Vec<SubUnitId>,
) {
    for (kind, idx, range) in AvcDecoderConfigurationRecord::parameter_set_ranges(avcc) {
        let (name, target) = match kind {
            NALUType::SPS => ("SPS", crate::targets::H264_SPS),
            NALUType::PPS => ("PPS", crate::targets::H264_PPS),
            _ => continue,
        };
        let id = SubUnitId(sub_units.len() as u32);
        sub_units.push(SubUnit {
            id,
            frame_id,
            kind: SubUnitKind::Tagged {
                schema: crate::units::H264_NALU,
                code: kind.into(),
            },
            label: format!("H.264 {name} #{idx} ({}B)", range.len()),
            byte_range: payload_file_start + range.start..payload_file_start + range.end,
            inspect_target: target,
        });
        out_ids.push(id);
    }
}
