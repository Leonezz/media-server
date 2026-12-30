use crate::index::BuiltinSession;
use codec_av2::assembly::{Av2PresentationAnchors, Av2TemporalUnit};
use ivf_formats::{AV2_FOURCC, IvfFrameHeader, IvfHeader, IvfHeaderError};
use wire_codec::{ByteReader, WireCodecError, WireDecode};
use yams_diagnostics::ResultExt;

use super::elementary::Av2End;
use crate::video;
use crate::{
    errors::AnalyzerResult,
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, TrackId,
        TrackKind,
    },
    source::ByteSource,
};
use codec_common::video::VideoCodecCommon;

#[derive(Debug, Clone, Default)]
pub(crate) struct IvfRecords {
    pub(super) header: Option<IvfHeader>,
    records: crate::SnapshotVec<IvfFrameHeader>,
}

pub trait IvfSession {
    fn ivf_header(&self) -> Option<&IvfHeader>;
    fn ivf_record(&self, id: FrameId) -> Option<&IvfFrameHeader>;
}

impl IvfSession for crate::AnalysisSession {
    fn ivf_header(&self) -> Option<&IvfHeader> {
        self.builtin()?.container_configs.ivf.header.as_ref()
    }

    /// Retains the declared size even if the last payload is truncated.
    fn ivf_record(&self, id: FrameId) -> Option<&IvfFrameHeader> {
        self.builtin()?
            .container_configs
            .ivf
            .records
            .get(id.0 as usize)
    }
}

impl IvfRecords {
    pub(crate) fn report_clock(&self, issues: &mut Vec<crate::DiagnosticIssue>) {
        if let Some(header) = &self.header
            && header.time_base().is_none()
            && !issues.iter().any(|i| i.code == "IVF_INVALID_TIMEBASE")
        {
            issues.push(crate::DiagnosticIssue {
                evidence: None,
                id: crate::DiagnosticId(issues.len() as u32),
                severity: crate::DiagnosticSeverity::Error,
                code: "IVF_INVALID_TIMEBASE".into(),
                title: "Invalid IVF time base".into(),
                detail: format!(
                    "Record timestamps are in ticks. Cannot convert {}/{} to presentation time.",
                    header.timebase_numerator, header.timebase_denominator
                ),
                packet_id: None,
                frame_id: None,
                timestamp_ms: None,
                measured_ms: None,
                threshold_ms: None,
            });
        }
    }
}

/// A DKIF timestamp describes a record. Only compare it to an AV2
/// presentation when the original TU occupies that entire record, even
/// after selection. This does not bind the recording's display clock.
#[derive(Default)]
pub(super) struct Av2Clock(std::collections::BTreeMap<u8, Av2PresentationAnchors<Option<FrameId>>>);

impl Av2Clock {
    pub(super) fn observe(
        &mut self,
        draft: &mut IngestDraft,
        id: FrameId,
        full: &Av2TemporalUnit,
        unit: &Av2TemporalUnit,
    ) {
        let ivf = &draft.container_configs.ivf;
        let Some(header) = ivf.header.as_ref() else {
            return;
        };
        let base = header.time_base();
        let record = &draft.frames[id.0 as usize];
        let at = (record.payload_range.start == full.obus()[0].offset
            && record.sub_units.len() == full.obus().len()
            && full
                .obus()
                .last()
                .is_some_and(|o| o.range().end == record.payload_range.end))
        .then_some(id);
        if unit.ends_previous_multistream() {
            self.0.clear();
        }
        // §7.6. Reassign every old physical X, including streams absent
        // from the TU that first declares their logical identities.
        let mut physical = unit
            .initial_stream_assignment()
            .map(|_| std::mem::take(&mut self.0));
        let mut conflict = None;
        for group in unit.extended_layers() {
            let first = &group[0];
            let x = first.header().xlayer_id();
            let stream = first.stream_id();
            let previous = match &mut physical {
                Some(old) => old.remove(&x),
                None => self.0.get(&stream).copied(),
            }
            .unwrap_or_default();
            let Some((next, mut outputs)) = previous.advance(unit, x, at) else {
                continue;
            };
            self.0.insert(stream, next);
            if at.is_none() || conflict.is_some() {
                continue;
            }
            conflict = outputs.find_map(|(frame, reference)| {
                // §E.5.7. No prior RAP need exist for the first presentation.
                // An incomplete RAP is an unknown anchor, not zero ticks.
                let base = base?;
                let anchor = reference.flatten()?;
                frame.display_timing()?;
                let ticks = ivf.records[id.0 as usize]
                    .timestamp
                    .checked_sub(ivf.records[anchor.0 as usize].timestamp);
                // A known negative interval cannot equal an unsigned
                // tick count. Keep it distinct from a missing anchor.
                let source = frame.temporal_point_conflict(
                    ticks.map(u128::from),
                    base.numerator,
                    base.denominator,
                )?;
                Some((Some(anchor), source.payload_range()?.start))
            });
        }
        if let Some(old) = physical {
            for (x, previous) in old {
                if let Some(stream) = unit.successor_stream_id(x)
                    && let Some((next, _)) = previous.advance(unit, x, None)
                {
                    self.0.insert(stream, next);
                }
            }
        }
        // Different counts from the same RAP cannot agree on a single
        // instant, even when the unit of either clock is unknown.
        if let Some((anchor, offset)) = conflict.or_else(|| {
            at?;
            let source = unit.coincident_temporal_point_conflict()?;
            Some((None, source.payload_range()?.start))
        }) {
            let issues = &mut draft.container_configs.issues;
            issues.push(crate::DiagnosticIssue {
                evidence: None,
                id: crate::DiagnosticId(issues.len() as u32),
                severity: crate::DiagnosticSeverity::Warning,
                code: "IVF_AV2_TEMPORAL_POINT".into(),
                title: "AV2 temporal point differs from the IVF record clock".into(),
                detail: match anchor {
                    Some(anchor) => format!(
                        "The temporal point at byte {offset} disagrees with the IVF presentation interval from record {} to record {}.",
                        anchor.0, id.0,
                    ),
                    None => format!(
                        "The temporal point at byte {offset} conflicts with another output at the same instant in IVF record {}.", id.0,
                    ),
                },
                packet_id: record.packet_ids.first().copied(),
                frame_id: Some(id),
                timestamp_ms: draft.frame_times.get(&id).and_then(|time| time.checked_micros()).map(|us| us / 1000),
                measured_ms: None,
                threshold_ms: None,
            });
        }
    }
}

/// Ingest an IVF container (`DKIF` file header + 12-byte frame headers) carrying AV1/AV2/VP8/VP9.
pub fn ingest_ivf(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_ivf_observed(source, &mut ())
}

pub(super) fn ingest_ivf_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    read(source, observer, video::Bindings::default())
}

pub(crate) fn read(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
    bindings: video::Bindings,
) -> AnalyzerResult<IngestDraft> {
    read_at(source, observer, bindings, crate::InputOptions::default())
}

pub(crate) fn read_at(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
    bindings: video::Bindings,
    options: crate::InputOptions,
) -> AnalyzerResult<IngestDraft> {
    let end = options.av2_end();
    let point = options.av2_operating_point();
    let bytes = source.as_slice();
    let header = match IvfHeader::decode(&mut ByteReader::from_slice(bytes)) {
        Ok(header) => header,
        Err(IvfHeaderError::Wire(WireCodecError::UnexpectedEof { .. }))
            if end == Av2End::Recording && point.is_none() && bytes.starts_with(b"DKIF") =>
        {
            return Ok(IngestDraft {
                container_header_range: Some(0..bytes.len()),
                ..Default::default()
            });
        }
        Err(err) => {
            return Err(err).ctx(crate::AnalyzerError::RecordingHeader, |e| {
                yams_diagnostics::frame!("analyzer.ivf_header", format = "IVF")
                    .with_reason(yams_diagnostics::Diagnostic::diagnostic(e))
            });
        }
    };
    // SVT-AV2 0.1 writes AV02 and a sequence of Annex B OBUs per IVF record.
    let codec = match &header.fourcc {
        b"AV01" => bindings.identify(VideoCodecCommon::AV1),
        AV2_FOURCC => bindings.identify(VideoCodecCommon::AV2),
        b"VP80" => bindings.identify(VideoCodecCommon::VP8),
        b"VP90" => bindings.identify(VideoCodecCommon::VP9),
        other => CodecKind::Unknown(String::from_utf8_lossy(other).into_owned()),
    };
    if point.is_some() && codec != crate::codecs::AV2 {
        return Err(crate::AnalyzerError::UnsupportedFormat(
            "AV2 operating point requires an AV02 IVF recording".into(),
        ));
    }
    if end == Av2End::Bitstream && codec != crate::codecs::AV2 {
        return Err(crate::AnalyzerError::UnsupportedFormat(
            "Complete AV2 requires an AV02 IVF recording".into(),
        ));
    }
    let width = u32::from(header.width);
    let height = u32::from(header.height);
    let time_base = header.time_base();

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        container_header_range: Some(0..header.header_size()),
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: codec.clone(),
            label: if codec == crate::codecs::AV2 {
                format!("IVF ({} declared {}x{})", codec.short_name(), width, height)
            } else {
                format!("IVF ({} {}x{})", codec.short_name(), width, height)
            },
            timescale: header.timebase_denominator,
            decoder_config: None,
            width: Some(width),
            height: Some(height),
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        }],
        ..Default::default()
    };

    let mut offset = header.header_size();
    draft.container_configs.video = bindings;
    draft.container_configs.ivf.header = Some(header);
    let mut av2 = (codec == crate::codecs::AV2).then(|| {
        draft.container_configs.video_track = Some(super::elementary::capabilities());
        // The container declaration is available through ivf_header(). Use
        // only the selected and cropped codec dimensions for the track.
        draft.tracks[0].width = None;
        draft.tracks[0].height = None;
        super::elementary::Av2Index::new(&mut draft, options)
    });
    let mut gop_index = 0u32;
    let mut track = video::Track::default();
    let binding = bindings.get(&codec);

    while offset < bytes.len() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let mut reader = ByteReader::from_slice(&bytes[offset..]);
        let Ok(frame) = IvfFrameHeader::decode(&mut reader) else {
            if end == Av2End::Bitstream || point.is_some() {
                return Err(crate::AnalyzerError::InvalidRange(format!(
                    "Incomplete IVF frame header at byte {offset}"
                )));
            }
            let index = draft.packets.len();
            draft.packets.push(PacketRecord {
                id: PacketId(index as u32),
                index,
                arrival_us: draft.packets.last().map_or(0, |p| p.arrival_us),
                protocol: "IVF".into(),
                seq: Some(index as u32),
                byte_range: offset..bytes.len(),
                frame_id: None,
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::IVF_FRAME,
                summary: "Truncated IVF frame header".into(),
            });
            break;
        };
        let pts_ticks = frame.timestamp;
        let payload_start = bytes.len() - reader.remaining();
        let declared_end = payload_start.saturating_add(frame.frame_size as usize);
        let truncated = declared_end > bytes.len();
        if truncated && (end == Av2End::Bitstream || point.is_some()) {
            return Err(crate::AnalyzerError::InvalidRange(format!(
                "Incomplete IVF frame payload at byte {payload_start}"
            )));
        }
        let payload_end = declared_end.min(bytes.len());
        let frame_range = offset..payload_end;
        let payload_range = payload_start..payload_end;
        let frame_id = FrameId(draft.frames.len() as u32);
        draft.container_configs.ivf.records.push(frame);
        let time = time_base.map(|tb| crate::FrameTime {
            domain: crate::ClockDomain::MediaPts {
                timescale: tb.denominator.get(),
            },
            ticks: pts_ticks,
            elapsed_ticks: pts_ticks.into(),
            numerator: tb.numerator.get(),
            denominator: tb.denominator.get(),
        });
        if let Some(time) = time {
            draft.frame_times.insert(frame_id, time);
        }
        // The legacy numeric columns are projections only. Missing or
        // unrepresentable times never enter the time indexes.
        let presentation_us = time.and_then(crate::FrameTime::checked_micros);
        let pts_us = presentation_us.unwrap_or_default();
        let pts_ms = pts_us / 1000;
        let packet_id = PacketId(draft.packets.len() as u32);
        let mut sub_units = Vec::new();
        let result = track.index(
            binding,
            video::Packet {
                bytes: source.slice_bytes(payload_range.clone())?,
                start: payload_start,
                id: frame_id,
                kind: FrameKind::Unit,
                framing: video::Framing::Sample(None),
                truncated,
                units: &mut draft.sub_units,
                children: &mut sub_units,
            },
        );
        let kind = result.kind;
        let is_corrupted = result.damaged;
        let tail = video::uninspected_tail(&draft.sub_units, &sub_units);
        let indexed_units = sub_units.len() - usize::from(tail.is_some());
        if let Some(tail) = tail {
            let issues = &mut draft.container_configs.issues;
            issues.push(crate::DiagnosticIssue {
                evidence: None,
                id: crate::DiagnosticId(issues.len() as u32),
                severity: crate::DiagnosticSeverity::Warning,
                code: "IVF_UNIT_LIMIT".into(),
                title: "IVF record inspection limit reached".into(),
                detail: format!(
                    "Indexed {} {} units. Bytes {}..{} remain available as raw data.",
                    indexed_units,
                    codec.short_name(),
                    tail.byte_range.start,
                    tail.byte_range.end,
                ),
                frame_id: Some(frame_id),
                packet_id: Some(packet_id),
                timestamp_ms: presentation_us.map(|us| us / 1000),
                measured_ms: None,
                threshold_ms: None,
            });
        }
        let summary = if binding.is_some() {
            let role = if is_corrupted {
                "damaged sample"
            } else if tail.is_some() {
                "partially inspected sample"
            } else if av2.is_some() {
                "record"
            } else {
                kind.short_badge()
            };
            format!(
                "IVF {} {role} #{} ({} units, {}B)",
                codec.short_name(),
                draft.frames.len(),
                indexed_units,
                payload_range.len()
            )
        } else {
            format!("IVF Frame ({}B)", payload_range.len())
        };
        if kind == FrameKind::VideoKey {
            gop_index = gop_index.saturating_add(1);
        }

        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: pts_us,
            protocol: "IVF".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: frame_range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::IVF_FRAME,
            summary: summary.clone(),
        });

        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec: codec.clone(),
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: None,
            byte_range: frame_range,
            payload_range,
            gop_index,
            sub_units,
            packet_ids: vec![packet_id],
            is_corrupted,
            is_error_propagated: false,
            summary,
        });

        if let Some(assembler) = &mut av2 {
            assembler.record(source, &mut draft)?;
        }
        if truncated {
            break;
        }
        offset = payload_end;
    }

    if let Some(assembler) = av2 {
        assembler.finish(&mut draft)?;
    }
    Ok(draft)
}
