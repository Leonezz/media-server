use crate::index::BuiltinSession;
use ivf_formats::{IvfFrameHeader, IvfHeader, IvfHeaderError};
use wire_codec::{ByteReader, WireCodecError, WireDecode};
use yams_diagnostics::ResultExt;

use super::vp::{self, VpCodec};
use crate::{
    errors::AnalyzerResult,
    ingest::{IngestDraft, av1::Av1Index},
    model::{
        CodecKind, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, TrackId,
        TrackKind,
    },
    source::ByteSource,
};

#[derive(Debug, Clone, Default)]
pub(crate) struct IvfRecords {
    header: Option<IvfHeader>,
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

/// Ingest an IVF container (`DKIF` file header + 12-byte frame headers) carrying AV1/VP8/VP9.
pub fn ingest_ivf(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_ivf_observed(source, &mut ())
}

pub(super) fn ingest_ivf_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let header = match IvfHeader::decode(&mut ByteReader::from_slice(bytes)) {
        Ok(header) => header,
        Err(IvfHeaderError::Wire(WireCodecError::UnexpectedEof { .. }))
            if bytes.starts_with(b"DKIF") =>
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
    let codec = match &header.fourcc {
        b"AV01" => crate::codecs::AV1,
        b"VP80" => crate::codecs::VP8,
        b"VP90" => crate::codecs::VP9,
        other => CodecKind::Unknown(String::from_utf8_lossy(other).into_owned()),
    };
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
            label: format!("IVF ({} {}x{})", codec.short_name(), width, height),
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
    draft.container_configs.ivf.header = Some(header);
    let mut gop_index = 0u32;
    let mut av1 = Av1Index::default();

    while offset < bytes.len() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let mut reader = ByteReader::from_slice(&bytes[offset..]);
        let Ok(frame) = IvfFrameHeader::decode(&mut reader) else {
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
        let pts_us = time
            .and_then(crate::FrameTime::checked_micros)
            .unwrap_or_default();
        let pts_ms = pts_us / 1000;
        let packet_id = PacketId(draft.packets.len() as u32);
        let payload = &bytes[payload_range.clone()];

        let mut kind = FrameKind::Unit;
        let mut is_corrupted = truncated;
        let mut sub_units = Vec::new();

        let summary = match codec {
            crate::codecs::AV1 => {
                let mut candidate = av1.clone();
                let parsed = candidate.collect_payload(
                    source.slice_bytes(payload_range.clone())?,
                    payload_start,
                    frame_id,
                    &mut draft.sub_units,
                    &mut sub_units,
                );
                is_corrupted |= parsed.is_err();
                kind = parsed.unwrap_or(FrameKind::VideoDelta);
                if is_corrupted {
                    av1.invalidate();
                } else {
                    av1 = candidate;
                }
                format!(
                    "IVF AV1 frame #{} ({} units, {}B)",
                    draft.frames.len(),
                    sub_units.len(),
                    payload.len()
                )
            }
            crate::codecs::VP8 | crate::codecs::VP9 => {
                let vp_codec = if codec == crate::codecs::VP8 {
                    VpCodec::Vp8
                } else {
                    VpCodec::Vp9
                };
                match vp::index_sample(
                    vp_codec,
                    source.slice_bytes(payload_range.clone())?,
                    payload_start,
                    frame_id,
                    &mut draft.sub_units,
                    &mut sub_units,
                ) {
                    Ok(true) => kind = FrameKind::VideoKey,
                    Ok(false) => kind = FrameKind::VideoDelta,
                    Err(_) => {
                        is_corrupted = true;
                        kind = FrameKind::VideoDelta;
                    }
                }
                let role = if is_corrupted {
                    "damaged sample"
                } else if kind == FrameKind::VideoKey {
                    "Keyframe"
                } else {
                    "Interframe"
                };
                format!("{} {role}", codec.short_name())
            }
            _ => format!("IVF Frame ({}B)", payload.len()),
        };

        if kind == FrameKind::VideoKey {
            if is_corrupted {
                kind = FrameKind::VideoDelta;
            } else {
                gop_index = gop_index.saturating_add(1);
            }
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

        if truncated {
            break;
        }
        offset = payload_end;
    }

    Ok(draft)
}
