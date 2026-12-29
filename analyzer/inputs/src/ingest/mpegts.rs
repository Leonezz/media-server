//! Shared MPEG-2 TS / M2TS indexing for local recordings, HTTP-TS, and `.ts` HLS captures.
//! Every NAL unit and elementary audio frame resolves back to its original TS packet slices
//! without duplicating transport bytes in the source buffer.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use codec_common::{
    FrameType,
    audio::AudioConfig,
    video::{VideoCodecCommon, VideoFrameUnit},
};
use media_core::MediaFrame as StreamMediaFrame;
use mpegts_adapter::{
    DemuxTraceEvent, MpegTsDemuxConfig, MpegTsStreamDemuxEngine, PacketSliceRef, PsiEvent,
    sub_slices_in_payload,
};
use mpegts_formats::{
    M2TS_PACKET_LEN, M2tsPacket, OPUS_CONTROL_SYNCWORD, OpusAudioHeader, PesHeader,
    TS_204_PACKET_LEN, TS_PACKET_LEN, Ts204Packet, TsPacket, TsPacketStride,
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    ClockDomain, CodecKind, FrameId, FrameKind, FrameTime, IndexObserver, IndexPhase, MediaFrame,
    MediaTrack, PacketId, PacketRecord, SignalingEvent, SignalingId, SubUnit, SubUnitId, TrackId,
    TrackKind,
    audio::DemuxedAudio,
    errors::{AnalyzerError, AnalyzerResult},
    ingest::{ContainerConfigs, IngestDraft, RecordMetadata},
    source::ByteSource,
};

use super::mpeg::{self, MpegUnitSpec, read_ranges, span_of};

mod parameters;
mod vvc;
pub use crate::index::parameters::mpegts::{ParameterPes, ParameterPublication};
pub use parameters::{index_parameter_pes, record_video_parameters};
pub use vvc::{VvcIndex, VvcPesRecord, VvcRecord, VvcTransport, vvc_source};

/// Local recovery may have consumed the next manifest number already.
/// Only discontinuities in this video stream advance its reference epoch.
pub(crate) fn video_epoch(previous: Option<u64>, sequence: Option<u64>, interrupted: bool) -> u64 {
    match previous {
        None => sequence.unwrap_or(u64::from(interrupted)),
        Some(epoch) if interrupted => epoch.saturating_add(1).max(sequence.unwrap_or_default()),
        Some(epoch) => epoch,
    }
}

/// Per-frame MPEG-TS metadata retained for clocks, discontinuity epochs, and multi-packet reads.
#[derive(Debug, Clone)]
pub struct MpegTsFrameRecord {
    pub dts_ns: u64,
    pub pts_ns: u64,
    pub epoch: u64,
    pub config: Option<FrameId>,
    pub is_config: bool,
    pub projected_units: Vec<MpegUnitSpec>,
    pub audio_fragments: Option<Vec<Range<usize>>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MpegTsRecords {
    pub(crate) frames: imbl::HashMap<FrameId, MpegTsFrameRecord>,
    pub(crate) pending_video_records: usize,
    pub(crate) parameters: crate::index::parameters::mpegts::TsParameters,
    parameter_units: imbl::HashMap<FrameId, Vec<MpegUnitSpec>>,
    pub(crate) vvc: imbl::HashMap<FrameId, VvcRecord>,
    pub(crate) signaling_psi: imbl::HashMap<SignalingId, (Bytes, Vec<Range<usize>>)>,
}

impl MpegTsRecords {
    pub fn install(draft: &mut IngestDraft) {
        draft.container_configs.project = Some(project_metadata);
        draft.container_configs.packet_units =
            Some(|configs, input| mpeg::project(configs.mpegts.units(input.frame.id)?, input));
    }

    pub(crate) fn sample_fragments(&self, id: FrameId) -> Option<&[Range<usize>]> {
        self.frames
            .get(&id)?
            .audio_fragments
            .as_deref()
            .or_else(|| self.vvc.get(&id).map(|au| au.payload.as_slice()))
    }

    fn units(&self, frame: FrameId) -> Option<&[MpegUnitSpec]> {
        self.frames
            .get(&frame)
            .map(|r| r.projected_units.as_slice())
            .or_else(|| self.parameter_units.get(&frame).map(Vec::as_slice))
    }

    pub(crate) fn unit(&self, frame: FrameId, unit: SubUnitId) -> Option<&MpegUnitSpec> {
        if let Some(au) = self.vvc.get(&frame)
            && let Some(offset) = unit.0.checked_sub(au.pes.first()?.header.unit.0)
            && let Some(pes) = au.pes.get(offset as usize)
        {
            return Some(&pes.header);
        }
        let units = self.units(frame)?;
        let offset = unit.0.checked_sub(units.first()?.unit.0)?;
        units.get(offset as usize).filter(|spec| spec.unit == unit)
    }
}

fn project_metadata(configs: &ContainerConfigs, id: FrameId) -> Option<RecordMetadata> {
    if configs.mpegts.parameter_units.contains_key(&id) {
        return Some(RecordMetadata {
            suppress_output: true,
            untimed: true,
            ..Default::default()
        });
    }
    let rec = configs.mpegts.frames.get(&id)?;
    Some(RecordMetadata {
        binding: Some(crate::SampleBinding {
            configuration: rec.config,
            discontinuity: Some(rec.epoch),
            ..Default::default()
        }),
        sample: !rec.is_config,
        decode_us: Some((rec.dts_ns / 1000) as i64),
        ..Default::default()
    })
}

/// Coalesce adjacent byte ranges so single-packet or contiguous slices avoid reassembly copies.
fn coalesce_ranges(ranges: impl IntoIterator<Item = Range<usize>>) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for r in ranges {
        if r.is_empty() {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.end == r.start
        {
            last.end = r.end;
        } else {
            out.push(r);
        }
    }
    out
}

fn abs_ranges(
    pkt_origins: &HashMap<u64, (usize, usize)>,
    slices: &[PacketSliceRef],
) -> Vec<Range<usize>> {
    coalesce_ranges(slices.iter().filter_map(|s| {
        let &(start, shift) = pkt_origins.get(&s.packet_seq)?;
        Some((start + shift + s.byte_range.start)..(start + shift + s.byte_range.end))
    }))
}

fn frame_time_90k(pts_ticks: u64) -> FrameTime {
    FrameTime {
        domain: ClockDomain::MediaPts {
            timescale: mpegts_formats::TIMESCALE as u32,
        },
        ticks: pts_ticks,
        elapsed_ticks: pts_ticks.into(),
        numerator: 1,
        denominator: mpegts_formats::TIMESCALE as u32,
    }
}

fn codec_kind_for_video(video: VideoCodecCommon) -> CodecKind {
    match video {
        VideoCodecCommon::AVC => crate::codecs::AVC,
        VideoCodecCommon::HEVC => crate::codecs::HEVC,
        VideoCodecCommon::VVC => crate::codecs::VVC,
        other => CodecKind::Unknown(format!("{other:?}")),
    }
}

fn ensure_ts_track(
    draft: &mut IngestDraft,
    tracks: &mut HashMap<(TrackKind, u16), TrackId>,
    kind: TrackKind,
    key_id: u16,
    codec: CodecKind,
    label: String,
) -> TrackId {
    if let Some(&tid) = tracks.get(&(kind, key_id))
        && (kind != TrackKind::Video || draft.tracks[tid.0 as usize].codec == codec)
    {
        let track = &mut draft.tracks[tid.0 as usize];
        if track.codec != codec && matches!(kind, TrackKind::Audio | TrackKind::Video) {
            track.codec = codec;
            track.label = label;
        }
        return tid;
    }
    let tid = TrackId(draft.tracks.len() as u32);
    draft.tracks.push(MediaTrack {
        id: tid,
        kind,
        codec,
        label,
        timescale: mpegts_formats::TIMESCALE as u32,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: Some(u32::from(key_id)),
        init_packet: None,
        container_info: None,
    });
    tracks.insert((kind, key_id), tid);
    tid
}

fn index_psi_event(
    draft: &mut IngestDraft,
    pkt_origins: &HashMap<u64, (usize, usize)>,
    pkt_map: &HashMap<u64, PacketId>,
    event: &PsiEvent,
    ts_us: i64,
) {
    let (protocol, target, summary, raw, slices, packet_seq) = match event {
        PsiEvent::Pat {
            section,
            raw,
            packet_seq,
            slices,
        } => (
            "PAT",
            crate::targets::MPEGTS_PAT,
            format!(
                "PAT TSID=0x{:04x} v{} ({} programs)",
                section.transport_stream_id,
                section.version_number,
                section.programs.len()
            ),
            raw,
            slices.as_slice(),
            *packet_seq,
        ),
        PsiEvent::Pmt {
            pid,
            section,
            raw,
            packet_seq,
            slices,
        } => (
            "PMT",
            crate::targets::MPEGTS_PMT,
            format!(
                "PMT PID=0x{:04x} prog={} PCR=0x{:04x} ({} ES)",
                pid.get(),
                section.program_number,
                section.pcr_pid.get(),
                section.streams.len()
            ),
            raw,
            slices.as_slice(),
            *packet_seq,
        ),
    };
    let ranges = abs_ranges(pkt_origins, slices);
    let sig_id = SignalingId(draft.signaling.len() as u32);
    let byte_range = match ranges.as_slice() {
        [single] => single.clone(),
        [] => pkt_map
            .get(&packet_seq)
            .and_then(|id| draft.packets.get(id.0 as usize))
            .map_or(0..0, |p| p.byte_range.clone()),
        _ => {
            draft
                .container_configs
                .mpegts
                .signaling_psi
                .insert(sig_id, (raw.clone(), ranges.clone()));
            span_of(&ranges)
        }
    };
    draft.signaling.push(SignalingEvent {
        id: sig_id,
        index: draft.signaling.len(),
        timestamp_us: ts_us,
        direction: "Rx".to_owned(),
        protocol: protocol.to_owned(),
        summary,
        byte_range,
        frame_id: None,
        inspect_target: target,
        evidence: crate::SignalingEvidence::Metadata,
    });
}

fn push_pes_header_subunit(
    draft: &mut IngestDraft,
    frame_id: FrameId,
    pkt_origins: &HashMap<u64, (usize, usize)>,
    pes_header_ref: Option<&PacketSliceRef>,
    out_ids: &mut Vec<SubUnitId>,
) {
    let Some(hdr) = pes_header_ref else { return };
    let Some(&(start, shift)) = pkt_origins.get(&hdr.packet_seq) else {
        return;
    };
    let range = (start + shift + hdr.byte_range.start)..(start + shift + hdr.byte_range.end);
    if range.is_empty() {
        return;
    }
    let id = SubUnitId(draft.sub_units.len() as u32);
    draft.sub_units.push(SubUnit {
        id,
        frame_id,
        kind: crate::units::MPEGTS_PES_HEADER,
        label: format!("PES Header ({}B)", range.len()),
        byte_range: range,
        inspect_target: crate::targets::MPEGTS_PES_HEADER,
    });
    out_ids.push(id);
}

#[allow(clippy::too_many_arguments)]
fn index_video_units<F>(
    draft: &mut IngestDraft,
    frame_id: FrameId,
    is_hevc: bool,
    payload_slices: &[PacketSliceRef],
    pkt_origins: &HashMap<u64, (usize, usize)>,
    pkt_map: &HashMap<u64, PacketId>,
    read: &F,
    sub_ids: &mut Vec<SubUnitId>,
    projected: &mut Vec<MpegUnitSpec>,
) -> AnalyzerResult<()>
where
    F: Fn(Range<usize>) -> AnalyzerResult<Bytes>,
{
    let all_ranges = abs_ranges(pkt_origins, payload_slices);
    if all_ranges.is_empty() {
        return Ok(());
    }
    let full_payload = read_ranges(&all_ranges, read)?;
    mpeg::index_annex_b(
        draft,
        frame_id,
        is_hevc,
        &full_payload,
        |range| {
            let slices = sub_slices_in_payload(payload_slices, range);
            let first = slices
                .first()
                .and_then(|s| pkt_map.get(&s.packet_seq).copied());
            (first, abs_ranges(pkt_origins, &slices))
        },
        sub_ids,
        projected,
    )
}

/// Index a complete local MPEG-TS (188 B) or M2TS (192 B) recording.
pub fn ingest_mpegts(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_observed(source, &mut ())
}

pub(crate) fn ingest_observed(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if mpegts_formats::detect_ts_stride(bytes).is_none() {
        return Err(AnalyzerError::InvalidMagic("MPEG-TS"));
    }

    let mut draft = IngestDraft::default();
    MpegTsRecords::install(&mut draft);
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        resync_on_sync_loss: true,
        strict_eof: false,
        ..Default::default()
    });
    demux.set_parameter_tracing(true);
    let mut sample_parameters = None;
    let mut pkt_origins: HashMap<u64, (usize, usize)> = HashMap::new();
    let mut pkt_map: HashMap<u64, PacketId> = HashMap::new();
    let mut tracks: HashMap<(TrackKind, u16), TrackId> = HashMap::new();
    let mut latest_video_cfg: HashMap<TrackId, FrameId> = HashMap::new();
    let mut latest_audio_cfg: HashMap<TrackId, FrameId> = HashMap::new();
    let mut audio_state = DemuxedAudio::default();
    let mut vvc = VvcIndex::default();
    let mut epoch = 0u64;
    let mut pid_disc_pending: HashSet<u16> = HashSet::new();
    let mut last_frame_dts_us = 0i64;
    let read = |r: Range<usize>| source.slice_bytes(r);
    let mut fatal: Option<AnalyzerError> = None;

    let mut handle = |ev: DemuxTraceEvent<'_>| {
        if fatal.is_some() {
            return;
        }
        match ev {
            DemuxTraceEvent::Packet(dp) => {
                if dp.discontinuity {
                    epoch = epoch.saturating_add(1);
                    pid_disc_pending.insert(dp.packet.pid.get());
                }
                let start = dp.stream_offset as usize;
                let len = dp.stride.packet_len();
                let end = start.saturating_add(len).min(bytes.len());
                pkt_origins.insert(dp.packet_seq, (start, dp.stride.ts_offset()));
                let pkt_id = PacketId(draft.packets.len() as u32);
                pkt_map.insert(dp.packet_seq, pkt_id);
                let (protocol, target) = match dp.stride {
                    TsPacketStride::Ts188 => ("MPEG-TS", crate::targets::MPEGTS_PACKET),
                    TsPacketStride::M2ts192 => ("M2TS", crate::targets::M2TS_PACKET),
                    TsPacketStride::Ts204 => ("TS204", crate::targets::TS204_PACKET),
                };
                draft.packets.push(PacketRecord {
                    id: pkt_id,
                    index: draft.packets.len(),
                    arrival_us: last_frame_dts_us,
                    protocol: protocol.to_owned(),
                    seq: Some(u32::from(dp.packet.continuity_counter)),
                    byte_range: start..end,
                    frame_id: None,
                    extra_frame_ids: Vec::new(),
                    inspect_target: target,
                    summary: format!(
                        "PID=0x{:04x} CC={}{}",
                        dp.packet.pid.get(),
                        dp.packet.continuity_counter,
                        if dp.packet.payload_unit_start_indicator {
                            " [PUSI]"
                        } else {
                            ""
                        }
                    ),
                });
            }
            DemuxTraceEvent::VideoPes(pes) => {
                use mpegts_adapter::{StreamCodec, VideoPesOutput};
                let codec = match pes.codec {
                    StreamCodec::H264 => crate::codecs::AVC,
                    StreamCodec::Hevc => crate::codecs::HEVC,
                    _ => return,
                };
                let tid = ensure_ts_track(
                    &mut draft,
                    &mut tracks,
                    TrackKind::Video,
                    pes.pid.get(),
                    codec.clone(),
                    format!(
                        "Video ({}, PID 0x{:04x})",
                        codec.short_name(),
                        pes.pid.get()
                    ),
                );
                if pes.first_packet == pes.packet_seqs[0] {
                    latest_video_cfg.remove(&tid);
                }
                let parameters = ParameterPes {
                    table: pes.first_packet,
                    packet_seq: pes.packet_seqs[0],
                    after_discontinuity: pes.after_discontinuity,
                    discontinuity_sequence: None,
                    previous_update: pes.previous_update,
                    changes: pes.changes,
                    omitted: pes.omitted,
                    omitted_prefix: 0,
                    missing_prefix: false,
                    publication: None,
                };
                match pes.output {
                    VideoPesOutput::ParametersOnly | VideoPesOutput::Configuration => {
                        index_parameter_pes(
                            &mut draft,
                            tid,
                            parameters,
                            pes.payload_slices,
                            |seq| pkt_map.get(&seq).copied(),
                            &read,
                        );
                    }
                    VideoPesOutput::Sample | VideoPesOutput::ConfigurationAndSample => {
                        sample_parameters = Some(parameters);
                    }
                }
            }
            DemuxTraceEvent::Psi(psi) => {
                index_psi_event(&mut draft, &pkt_origins, &pkt_map, psi, last_frame_dts_us);
            }
            DemuxTraceEvent::Frame(df) => {
                let df = *df;
                let dts_ns = df.frame.get_decode_timestamp_ns();
                let pts_ns = df.frame.get_presentation_timestamp_ns();
                last_frame_dts_us = (dts_ns / 1000) as i64;
                let dts_ms = (dts_ns / 1_000_000) as i64;
                let pts_ms = (pts_ns / 1_000_000) as i64;
                let cts_ms = pts_ms - dts_ms;
                let frame_id = FrameId(draft.frames.len() as u32);
                let packet_ids: Vec<PacketId> = df
                    .packet_seqs
                    .iter()
                    .filter_map(|seq| pkt_map.get(seq).copied())
                    .collect();

                if !df.is_synthesized_config {
                    let saw_pkt_disc = pid_disc_pending.remove(&df.pid.get());
                    if df.after_discontinuity && !saw_pkt_disc {
                        epoch = epoch.saturating_add(1);
                    }
                }

                let mut sub_ids = Vec::new();
                let mut projected = Vec::new();
                let mut audio_fragments = None;

                if let Some(source) = df.vvc_source {
                    let tid = ensure_ts_track(
                        &mut draft,
                        &mut tracks,
                        TrackKind::Video,
                        df.pid.get(),
                        crate::codecs::VVC,
                        format!("Video (VVC, PID 0x{:04x})", df.pid.get()),
                    );
                    let origin = VvcTransport {
                        media: &df.frame,
                        packet_ids,
                        discontinuity_sequence: None,
                        after_discontinuity: df.after_discontinuity,
                        pid: df.pid.get(),
                        pts_ticks_rel: df.pts_ticks_rel,
                        dts_ticks_rel: df.dts_ticks_rel,
                        packet_seqs: &df.packet_seqs,
                        framed_slices: &df.framed_slices,
                        source: *source,
                    };
                    if let Err(error) = vvc.index(
                        &mut draft,
                        tid,
                        latest_video_cfg.get(&tid).copied(),
                        origin,
                        &read,
                    ) {
                        fatal = Some(error);
                    }
                    return;
                }

                match df.frame {
                    StreamMediaFrame::VideoConfig { config, .. } => {
                        let codec_common = VideoCodecCommon::from(config.as_ref());
                        if !matches!(
                            codec_common,
                            VideoCodecCommon::AVC | VideoCodecCommon::HEVC | VideoCodecCommon::VVC
                        ) {
                            return;
                        }
                        let codec = codec_kind_for_video(codec_common);
                        let tid = ensure_ts_track(
                            &mut draft,
                            &mut tracks,
                            TrackKind::Video,
                            df.pid.get(),
                            codec.clone(),
                            format!("Video ({}, PID 0x{:04x})", codec.short_name(), df.pid.get()),
                        );
                        if let Some((width, height)) = config.dimensions() {
                            let track = &mut draft.tracks[tid.0 as usize];
                            track.width = Some(width);
                            track.height = Some(height);
                        }
                        latest_video_cfg.insert(tid, frame_id);
                        if let Some(publication) =
                            ParameterPublication::from_config(frame_id, &config)
                        {
                            if let Some(parameters) = &mut sample_parameters {
                                // Its NALs are indexed with the following picture.
                                parameters.publication = Some(publication);
                            } else {
                                draft
                                    .container_configs
                                    .mpegts
                                    .parameters
                                    .publish(tid, publication);
                            }
                        }
                        let epoch = if codec_common == VideoCodecCommon::VVC {
                            vvc::register_track(&mut draft, tid);
                            vvc.epoch_for(tid, df.pid.get(), None, df.after_discontinuity)
                        } else {
                            draft
                                .frame_times
                                .insert(frame_id, frame_time_90k(df.pts_ticks_rel));
                            draft.container_configs.mpegts.parameters.epoch(tid)
                        };
                        draft.frames.push(MediaFrame {
                            id: frame_id,
                            track_id: tid,
                            index: draft.frames.len(),
                            kind: FrameKind::Config,
                            codec,
                            dts_ms,
                            pts_ms,
                            cts_ms: 0,
                            duration_ms: None,
                            byte_range: 0..0,
                            payload_range: 0..0,
                            gop_index: 0,
                            sub_units: Vec::new(),
                            packet_ids: Vec::new(),
                            is_corrupted: false,
                            is_error_propagated: false,
                            summary: format!(
                                "{} Sequence Config (PID 0x{:04x})",
                                codec_common_label(codec_common),
                                df.pid.get()
                            ),
                        });
                        draft.container_configs.mpegts.frames.insert(
                            frame_id,
                            MpegTsFrameRecord {
                                dts_ns,
                                pts_ns,
                                epoch,
                                config: None,
                                is_config: true,
                                projected_units: Vec::new(),
                                audio_fragments: None,
                            },
                        );
                        super::link_packets(&mut draft, frame_id, packet_ids);
                    }
                    StreamMediaFrame::Video {
                        frame_info,
                        payload,
                    } => {
                        if frame_info.codec_id == VideoCodecCommon::VVC
                            || matches!(payload, VideoFrameUnit::Vvc { .. })
                        {
                            fatal = Some(vvc::invalid_source());
                            return;
                        }
                        let is_hevc = matches!(payload, VideoFrameUnit::Hevc { .. });
                        let codec = codec_kind_for_video(frame_info.codec_id);
                        let tid = ensure_ts_track(
                            &mut draft,
                            &mut tracks,
                            TrackKind::Video,
                            df.pid.get(),
                            codec.clone(),
                            format!("Video ({}, PID 0x{:04x})", codec.short_name(), df.pid.get()),
                        );
                        push_pes_header_subunit(
                            &mut draft,
                            frame_id,
                            &pkt_origins,
                            df.pes_header_ref.as_ref(),
                            &mut sub_ids,
                        );
                        if let Err(err) = index_video_units(
                            &mut draft,
                            frame_id,
                            is_hevc,
                            &df.payload_slices,
                            &pkt_origins,
                            &pkt_map,
                            &read,
                            &mut sub_ids,
                            &mut projected,
                        ) {
                            fatal = Some(err);
                            return;
                        }
                        let payload_ranges = abs_ranges(&pkt_origins, &df.payload_slices);
                        let payload_range = span_of(&payload_ranges);
                        let frame_kind = if frame_info.frame_type == FrameType::KeyFrame {
                            FrameKind::VideoKey
                        } else {
                            FrameKind::VideoDelta
                        };
                        let config = latest_video_cfg.get(&tid).copied();
                        draft
                            .frame_times
                            .insert(frame_id, frame_time_90k(df.pts_ticks_rel));
                        draft.frames.push(MediaFrame {
                            id: frame_id,
                            track_id: tid,
                            index: draft.frames.len(),
                            kind: frame_kind,
                            codec: codec.clone(),
                            dts_ms,
                            pts_ms,
                            cts_ms,
                            duration_ms: None,
                            byte_range: payload_range.clone(),
                            payload_range,
                            gop_index: 0,
                            sub_units: sub_ids,
                            packet_ids: Vec::new(),
                            is_corrupted: df.after_discontinuity,
                            is_error_propagated: false,
                            summary: format!(
                                "{} {} (PID 0x{:04x})",
                                codec.short_name(),
                                if frame_kind == FrameKind::VideoKey {
                                    "Keyframe"
                                } else {
                                    "Frame"
                                },
                                df.pid.get()
                            ),
                        });
                        draft.container_configs.mpegts.frames.insert(
                            frame_id,
                            MpegTsFrameRecord {
                                dts_ns,
                                pts_ns,
                                epoch,
                                config,
                                is_config: false,
                                projected_units: projected,
                                audio_fragments: None,
                            },
                        );
                        if let Some(parameters) = sample_parameters.take() {
                            record_video_parameters(&mut draft, frame_id, parameters, &read);
                        }
                        super::link_packets(&mut draft, frame_id, packet_ids);
                    }
                    StreamMediaFrame::AudioConfig {
                        audio_format,
                        config,
                        ..
                    } => {
                        let rec =
                            audio_state.configure(&mut draft, frame_id, audio_format, *config);
                        let tid = ensure_ts_track(
                            &mut draft,
                            &mut tracks,
                            TrackKind::Audio,
                            df.pid.get(),
                            rec.codec.clone(),
                            format!(
                                "Audio ({}, PID 0x{:04x})",
                                rec.codec.short_name(),
                                df.pid.get()
                            ),
                        );
                        {
                            let track = &mut draft.tracks[tid.0 as usize];
                            track.sample_rate = Some(rec.rate);
                            track.channels = Some(rec.channels);
                        }
                        latest_audio_cfg.insert(tid, frame_id);
                        draft
                            .frame_times
                            .insert(frame_id, frame_time_90k(df.pts_ticks_rel));
                        draft.frames.push(MediaFrame {
                            id: frame_id,
                            track_id: tid,
                            index: draft.frames.len(),
                            kind: FrameKind::Config,
                            codec: rec.codec,
                            dts_ms,
                            pts_ms,
                            cts_ms: 0,
                            duration_ms: None,
                            byte_range: 0..0,
                            payload_range: 0..0,
                            gop_index: 0,
                            sub_units: Vec::new(),
                            packet_ids: Vec::new(),
                            is_corrupted: false,
                            is_error_propagated: false,
                            summary: format!("Audio Config (PID 0x{:04x})", df.pid.get()),
                        });
                        draft.container_configs.mpegts.frames.insert(
                            frame_id,
                            MpegTsFrameRecord {
                                dts_ns,
                                pts_ns,
                                epoch,
                                config: None,
                                is_config: true,
                                projected_units: Vec::new(),
                                audio_fragments: None,
                            },
                        );
                        super::link_packets(&mut draft, frame_id, packet_ids);
                    }
                    StreamMediaFrame::Audio {
                        frame_info,
                        payload,
                    } => {
                        let rec = audio_state.sample(&draft, &frame_info, &payload);
                        let tid = ensure_ts_track(
                            &mut draft,
                            &mut tracks,
                            TrackKind::Audio,
                            df.pid.get(),
                            rec.codec.clone(),
                            format!(
                                "Audio ({}, PID 0x{:04x})",
                                rec.codec.short_name(),
                                df.pid.get()
                            ),
                        );
                        {
                            let track = &mut draft.tracks[tid.0 as usize];
                            if !rec.damaged {
                                track.sample_rate = Some(rec.rate);
                                track.channels = Some(rec.channels);
                            }
                        }
                        push_pes_header_subunit(
                            &mut draft,
                            frame_id,
                            &pkt_origins,
                            df.pes_header_ref.as_ref(),
                            &mut sub_ids,
                        );
                        let payload_ranges = abs_ranges(&pkt_origins, &df.payload_slices);
                        let framed_ranges = abs_ranges(&pkt_origins, &df.framed_slices);
                        let payload_range = span_of(&payload_ranges);
                        let byte_range = if framed_ranges.is_empty() {
                            payload_range.clone()
                        } else {
                            span_of(&framed_ranges)
                        };
                        if rec.codec == crate::codecs::OPUS
                            && let (Some(f0), Some(p0)) =
                                (framed_ranges.first(), payload_ranges.first())
                            && f0.start < p0.start
                            && p0.start - f0.start <= 128
                            && let Ok(hdr_bytes) = read(f0.start..p0.start)
                            && hdr_bytes.len() >= 2
                            && u16::from_be_bytes([hdr_bytes[0], hdr_bytes[1]]) >> 5
                                == OPUS_CONTROL_SYNCWORD
                        {
                            let id = SubUnitId(draft.sub_units.len() as u32);
                            draft.sub_units.push(SubUnit {
                                id,
                                frame_id,
                                kind: crate::units::MPEGTS_OPUS_HEADER,
                                label: format!("Opus TS Header ({}B)", p0.start - f0.start),
                                byte_range: f0.start..p0.start,
                                inspect_target: crate::targets::MPEGTS_OPUS_HEADER,
                            });
                            sub_ids.push(id);
                        }
                        if payload_ranges.len() > 1 {
                            audio_fragments = Some(payload_ranges);
                        }
                        let config = latest_audio_cfg.get(&tid).copied();
                        draft
                            .frame_times
                            .insert(frame_id, frame_time_90k(df.pts_ticks_rel));
                        draft.frames.push(MediaFrame {
                            id: frame_id,
                            track_id: tid,
                            index: draft.frames.len(),
                            kind: rec.kind,
                            codec: rec.codec,
                            dts_ms,
                            pts_ms,
                            cts_ms: 0,
                            duration_ms: rec.duration_ms,
                            byte_range,
                            payload_range,
                            gop_index: 0,
                            sub_units: sub_ids,
                            packet_ids: Vec::new(),
                            is_corrupted: rec.damaged || df.after_discontinuity,
                            is_error_propagated: false,
                            summary: rec.summary,
                        });
                        draft.container_configs.mpegts.frames.insert(
                            frame_id,
                            MpegTsFrameRecord {
                                dts_ns,
                                pts_ns,
                                epoch,
                                config,
                                is_config: false,
                                projected_units: Vec::new(),
                                audio_fragments,
                            },
                        );
                        super::link_packets(&mut draft, frame_id, packet_ids);
                    }
                    StreamMediaFrame::Metadata { .. } => {}
                }
            }
        }
    };

    const STEP: usize = 64 * 1024;
    for (i, chunk) in bytes.chunks(STEP).enumerate() {
        let offset = (i * STEP).min(bytes.len());
        observer.checkpoint(IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        demux
            .push_bytes_traced(chunk, &mut handle)
            .ctx(AnalyzerError::Container, |e| {
                frame!("mpegts.ingest.push", offset).with_reason(e.diagnostic())
            })?;
    }
    demux
        .finish_eof_traced(&mut handle)
        .ctx(AnalyzerError::Container, |e| {
            frame!("mpegts.ingest.eof", bytes = bytes.len()).with_reason(e.diagnostic())
        })?;
    drop(handle);
    if let Some(err) = fatal.take() {
        return Err(err);
    }

    Ok(draft)
}

fn codec_common_label(c: VideoCodecCommon) -> &'static str {
    match c {
        VideoCodecCommon::AVC => "H.264",
        VideoCodecCommon::HEVC => "HEVC",
        VideoCodecCommon::VVC => "VVC",
        _ => "Video",
    }
}

/// Index a delivered `media_core::MediaFrame` from a live HTTP-TS, `.ts` HLS, or local `.m3u8`
/// capture directly against the already-retained TS packets in `draft.packets`, writing zero
/// extra bytes into the capture buffer.
#[allow(clippy::too_many_arguments)]
pub fn index_delivered_ts_frame<F>(
    draft: &mut IngestDraft,
    frame_id: FrameId,
    media: StreamMediaFrame,
    packet_ids: Vec<PacketId>,
    read: F,
    audio_state: &mut DemuxedAudio,
    track_id: TrackId,
    epoch: u64,
    missing_fragments: u16,
    video_config: Option<FrameId>,
    audio_config: Option<FrameId>,
    audio_cursor: &mut Option<(PacketId, usize)>,
) -> AnalyzerResult<FrameKind>
where
    F: Fn(Range<usize>) -> AnalyzerResult<Bytes>,
{
    if let StreamMediaFrame::Video {
        frame_info,
        payload,
    } = &media
        && (frame_info.codec_id == VideoCodecCommon::VVC
            || matches!(payload, VideoFrameUnit::Vvc { .. }))
    {
        return Err(vvc::invalid_source());
    }
    let dts_ns = media.get_decode_timestamp_ns();
    let pts_ns = media.get_presentation_timestamp_ns();
    let dts_ms = (dts_ns / 1_000_000) as i64;
    let pts_ms = (pts_ns / 1_000_000) as i64;
    let cts_ms = pts_ms - dts_ms;
    let pts_ticks =
        (u128::from(pts_ns) * u128::from(mpegts_formats::TIMESCALE) / 1_000_000_000) as u64;

    let mut pkt_origins: HashMap<u64, (usize, usize)> = HashMap::new();
    let mut pkt_map: HashMap<u64, PacketId> = HashMap::new();
    let mut payload_slices: Vec<PacketSliceRef> = Vec::new();
    let mut pes_header_ref: Option<PacketSliceRef> = None;
    let mut pes_hdr_buf = BytesMut::new();
    let mut pes_hdr_slices: Vec<PacketSliceRef> = Vec::new();
    let mut assembling_pes_hdr = false;
    const MAX_PES_HEADER_BYTES: usize = 9 + u8::MAX as usize;

    // A synthesized configuration has no independent PES or wire clock.
    let vvc_config = matches!(&media, StreamMediaFrame::VideoConfig { config, .. }
        if VideoCodecCommon::from(config.as_ref()) == VideoCodecCommon::VVC);
    let wire_packets = if vvc_config {
        &[][..]
    } else {
        packet_ids.as_slice()
    };
    for &pkt_id in wire_packets {
        let Some(pkt) = draft.packets.get(pkt_id.0 as usize) else {
            continue;
        };
        let pkt_range = pkt.byte_range.clone();
        let raw = read(pkt_range.clone())?;
        let (ts, shift) = if raw.len() == M2TS_PACKET_LEN {
            match M2tsPacket::decode_exact(raw) {
                Ok(m) => (m.packet, 4usize),
                Err(_) => continue,
            }
        } else if raw.len() == TS_204_PACKET_LEN {
            match Ts204Packet::decode_exact(raw) {
                Ok(t) => (t.packet, 0usize),
                Err(_) => continue,
            }
        } else if raw.len() == TS_PACKET_LEN {
            match TsPacket::decode_exact(raw) {
                Ok(t) => (t, 0usize),
                Err(_) => continue,
            }
        } else {
            continue;
        };
        if !ts.adaptation_field_control.has_payload() {
            continue;
        }
        let seq = u64::from(pkt_id.0);
        pkt_origins.insert(seq, (pkt_range.start, shift));
        pkt_map.insert(seq, pkt_id);

        let base = ts.payload_offset();
        let payload_len = ts.payload.len();
        if payload_len == 0 {
            continue;
        }
        if ts.payload_unit_start_indicator {
            pes_hdr_buf.clear();
            pes_hdr_slices.clear();
            assembling_pes_hdr = true;
        }
        if assembling_pes_hdr {
            pes_hdr_buf.extend_from_slice(&ts.payload);
            pes_hdr_slices.push(PacketSliceRef {
                packet_seq: seq,
                byte_range: base..(base + payload_len),
            });
            match PesHeader::decode_prefix(pes_hdr_buf.clone().freeze()) {
                Ok((_pes, rem)) => {
                    let consumed = pes_hdr_buf.len() - rem.len();
                    let hdr_slices = sub_slices_in_payload(&pes_hdr_slices, 0..consumed);
                    if pes_header_ref.is_none() {
                        pes_header_ref = hdr_slices.first().cloned();
                    }
                    let tail_slices =
                        sub_slices_in_payload(&pes_hdr_slices, consumed..pes_hdr_buf.len());
                    payload_slices.extend(tail_slices);
                    pes_hdr_buf.clear();
                    pes_hdr_slices.clear();
                    assembling_pes_hdr = false;
                }
                Err(e) if e.is_truncated() && pes_hdr_buf.len() < MAX_PES_HEADER_BYTES => {
                    // Wait for the continuation packet(s) before exposing any PES body bytes.
                    continue;
                }
                Err(_) => {
                    pes_hdr_buf.clear();
                    pes_hdr_slices.clear();
                    assembling_pes_hdr = false;
                }
            }
            continue;
        }
        payload_slices.push(PacketSliceRef {
            packet_seq: seq,
            byte_range: base..(base + payload_len),
        });
    }

    let mut sub_ids = Vec::new();
    let mut projected = Vec::new();
    let mut audio_fragments = None;
    if vvc_config {
        vvc::register_track(draft, track_id);
    } else {
        draft
            .frame_times
            .insert(frame_id, frame_time_90k(pts_ticks));
    }

    let kind = match media {
        StreamMediaFrame::VideoConfig { config, .. } => {
            let codec_common = VideoCodecCommon::from(config.as_ref());
            let codec = codec_kind_for_video(codec_common);
            if let Some((width, height)) = config.dimensions()
                && let Some(track) = draft.tracks.get_mut(track_id.0 as usize)
            {
                track.width = Some(width);
                track.height = Some(height);
            }
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: FrameKind::Config,
                codec,
                dts_ms,
                pts_ms,
                cts_ms: 0,
                duration_ms: None,
                byte_range: 0..0,
                payload_range: 0..0,
                gop_index: 0,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                is_corrupted: false,
                is_error_propagated: false,
                summary: format!("{} Sequence Config", codec_common_label(codec_common)),
            });
            draft.container_configs.mpegts.frames.insert(
                frame_id,
                MpegTsFrameRecord {
                    dts_ns,
                    pts_ns,
                    epoch,
                    config: None,
                    is_config: true,
                    projected_units: Vec::new(),
                    audio_fragments: None,
                },
            );
            draft
                .container_configs
                .mpegts
                .parameters
                .await_source(&draft.frames[frame_id.0 as usize]);
            FrameKind::Config
        }
        StreamMediaFrame::Video {
            frame_info,
            payload,
        } => {
            let is_hevc = matches!(payload, VideoFrameUnit::Hevc { .. });
            let codec = codec_kind_for_video(frame_info.codec_id);
            push_pes_header_subunit(
                draft,
                frame_id,
                &pkt_origins,
                pes_header_ref.as_ref(),
                &mut sub_ids,
            );
            index_video_units(
                draft,
                frame_id,
                is_hevc,
                &payload_slices,
                &pkt_origins,
                &pkt_map,
                &read,
                &mut sub_ids,
                &mut projected,
            )?;
            let payload_ranges = abs_ranges(&pkt_origins, &payload_slices);
            let payload_range = span_of(&payload_ranges);
            let kind = if frame_info.frame_type == FrameType::KeyFrame {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind,
                codec: codec.clone(),
                dts_ms,
                pts_ms,
                cts_ms,
                duration_ms: None,
                byte_range: payload_range.clone(),
                payload_range,
                gop_index: 0,
                sub_units: sub_ids,
                packet_ids: Vec::new(),
                is_corrupted: missing_fragments > 0,
                is_error_propagated: false,
                summary: format!(
                    "Live {} {}",
                    codec.short_name(),
                    if kind == FrameKind::VideoKey {
                        "Keyframe"
                    } else {
                        "Frame"
                    }
                ),
            });
            draft.container_configs.mpegts.frames.insert(
                frame_id,
                MpegTsFrameRecord {
                    dts_ns,
                    pts_ns,
                    epoch,
                    config: video_config,
                    is_config: false,
                    projected_units: projected,
                    audio_fragments: None,
                },
            );
            kind
        }
        StreamMediaFrame::AudioConfig {
            audio_format,
            config,
            ..
        } => {
            let rec = audio_state.configure(draft, frame_id, audio_format, *config);
            if let Some(track) = draft.tracks.get_mut(track_id.0 as usize) {
                track.sample_rate = Some(rec.rate);
                track.channels = Some(rec.channels);
            }
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: FrameKind::Config,
                codec: rec.codec,
                dts_ms,
                pts_ms,
                cts_ms: 0,
                duration_ms: None,
                byte_range: 0..0,
                payload_range: 0..0,
                gop_index: 0,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                is_corrupted: false,
                is_error_propagated: false,
                summary: "Live Audio Config".to_owned(),
            });
            draft.container_configs.mpegts.frames.insert(
                frame_id,
                MpegTsFrameRecord {
                    dts_ns,
                    pts_ns,
                    epoch,
                    config: None,
                    is_config: true,
                    projected_units: Vec::new(),
                    audio_fragments: None,
                },
            );
            FrameKind::Config
        }
        StreamMediaFrame::Audio {
            frame_info,
            payload,
        } => {
            let rec = audio_state.sample(draft, &frame_info, &payload);
            if let Some(track) = draft.tracks.get_mut(track_id.0 as usize)
                && !rec.damaged
            {
                track.sample_rate = Some(rec.rate);
                track.channels = Some(rec.channels);
            }
            push_pes_header_subunit(
                draft,
                frame_id,
                &pkt_origins,
                pes_header_ref.as_ref(),
                &mut sub_ids,
            );
            let search_offset = if let Some((cursor_pkt, cursor_end)) = *audio_cursor {
                let mut skip = 0usize;
                let mut matched = false;
                for slice in &payload_slices {
                    if slice.packet_seq == u64::from(cursor_pkt.0) {
                        if cursor_end > slice.byte_range.start {
                            skip += cursor_end
                                .min(slice.byte_range.end)
                                .saturating_sub(slice.byte_range.start);
                        }
                        matched = true;
                        break;
                    }
                    skip += slice.byte_range.len();
                }
                if matched { skip } else { 0 }
            } else {
                0
            };
            let all_ranges = abs_ranges(&pkt_origins, &payload_slices);
            let pes_payload = if all_ranges.is_empty() {
                Bytes::new()
            } else {
                read_ranges(&all_ranges, &read)?
            };
            let (elem_slices, matched_opus_hdr) = if !payload.is_empty()
                && search_offset < pes_payload.len()
                && let Some(rel) = find_subslice(&pes_payload[search_offset..], &payload)
            {
                let start = search_offset + rel;
                let matched = sub_slices_in_payload(&payload_slices, start..start + payload.len());
                if let Some(last) = matched.last() {
                    *audio_cursor = Some((PacketId(last.packet_seq as u32), last.byte_range.end));
                }
                let opus_hdr = (rec.codec == crate::codecs::OPUS)
                    .then(|| {
                        find_opus_header_start(&pes_payload, search_offset, start, payload.len())
                    })
                    .flatten()
                    .map(|hdr_start| sub_slices_in_payload(&payload_slices, hdr_start..start));
                (matched, opus_hdr)
            } else if !payload.is_empty()
                && let Some(pos) = find_subslice(&pes_payload, &payload)
            {
                let matched = sub_slices_in_payload(&payload_slices, pos..pos + payload.len());
                if let Some(last) = matched.last() {
                    *audio_cursor = Some((PacketId(last.packet_seq as u32), last.byte_range.end));
                }
                let opus_hdr = (rec.codec == crate::codecs::OPUS)
                    .then(|| find_opus_header_start(&pes_payload, 0, pos, payload.len()))
                    .flatten()
                    .map(|hdr_start| sub_slices_in_payload(&payload_slices, hdr_start..pos));
                (matched, opus_hdr)
            } else {
                (payload_slices, None)
            };
            if let Some(hdr_slices) = matched_opus_hdr {
                let hdr_ranges = abs_ranges(&pkt_origins, &hdr_slices);
                let hdr_len: usize = hdr_ranges.iter().map(Range::len).sum();
                if hdr_len > 0 {
                    let id = SubUnitId(draft.sub_units.len() as u32);
                    draft.sub_units.push(SubUnit {
                        id,
                        frame_id,
                        kind: crate::units::MPEGTS_OPUS_HEADER,
                        label: format!("Opus TS Header ({hdr_len}B)"),
                        byte_range: span_of(&hdr_ranges),
                        inspect_target: crate::targets::MPEGTS_OPUS_HEADER,
                    });
                    sub_ids.push(id);
                }
            }
            let elem_ranges = abs_ranges(&pkt_origins, &elem_slices);
            let payload_range = span_of(&elem_ranges);
            if elem_ranges.len() > 1 {
                audio_fragments = Some(elem_ranges);
            }
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: rec.kind,
                codec: rec.codec,
                dts_ms,
                pts_ms,
                cts_ms: 0,
                duration_ms: rec.duration_ms,
                byte_range: payload_range.clone(),
                payload_range,
                gop_index: 0,
                sub_units: sub_ids,
                packet_ids: Vec::new(),
                is_corrupted: rec.damaged || missing_fragments > 0,
                is_error_propagated: false,
                summary: rec.summary,
            });
            draft.container_configs.mpegts.frames.insert(
                frame_id,
                MpegTsFrameRecord {
                    dts_ns,
                    pts_ns,
                    epoch,
                    config: audio_config,
                    is_config: false,
                    projected_units: Vec::new(),
                    audio_fragments,
                },
            );
            rec.kind
        }
        StreamMediaFrame::Metadata { .. } => {
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: FrameKind::Script,
                codec: CodecKind::Unknown("TS".to_owned()),
                dts_ms,
                pts_ms,
                cts_ms: 0,
                duration_ms: None,
                byte_range: 0..0,
                payload_range: 0..0,
                gop_index: 0,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                is_corrupted: false,
                is_error_propagated: false,
                summary: "TS Metadata".to_owned(),
            });
            FrameKind::Script
        }
    };

    super::link_packets(draft, frame_id, packet_ids);
    Ok(kind)
}

fn find_opus_header_start(
    pes_payload: &[u8],
    hint: usize,
    au_start: usize,
    au_len: usize,
) -> Option<usize> {
    let matches_at = |pos: usize| -> bool {
        if pos + 2 > au_start {
            return false;
        }
        if (u16::from_be_bytes([pes_payload[pos], pes_payload[pos + 1]]) >> 5)
            != OPUS_CONTROL_SYNCWORD
        {
            return false;
        }
        let mut reader = wire_codec::ByteReader::from_slice(&pes_payload[pos..au_start]);
        OpusAudioHeader::decode(&mut reader)
            .is_ok_and(|hdr| reader.remaining() == 0 && hdr.au_size == au_len)
    };
    if hint < au_start && matches_at(hint) {
        return Some(hint);
    }
    let lower = au_start.saturating_sub(270);
    (lower..au_start).rev().find(|&pos| matches_at(pos))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Ensure `MpegTsRecords` hooks are installed on a draft upgraded from another format (e.g. HLS).
pub fn install_live_mpegts(draft: &mut IngestDraft) {
    MpegTsRecords::install(draft);
}

/// Delivered AVC/HEVC records awaiting their wire sources have no FrameId
/// yet. Replace this snapshot-local count as the sink and tap catch up.
pub fn set_pending_video_records(draft: &mut IngestDraft, count: usize) {
    draft.container_configs.mpegts.pending_video_records = count;
}

/// Retain a reassembled multi-packet PAT/PMT PSI section for inspector backing.
pub fn record_live_psi(
    draft: &mut IngestDraft,
    sig_id: SignalingId,
    bytes: Bytes,
    ranges: Vec<Range<usize>>,
) {
    draft
        .container_configs
        .mpegts
        .signaling_psi
        .insert(sig_id, (bytes, ranges));
}

/// Convenience helper for `AudioConfig` codec lookup when callers only have `media_core`.
pub fn audio_codec_from_config(config: &AudioConfig) -> CodecKind {
    crate::audio::identify(config.into())
}
