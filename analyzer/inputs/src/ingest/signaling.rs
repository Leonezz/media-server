use rtsp_formats::{RtspMessage, consts::methods::RtspMethod};
use sdp_formats::session::Sdp;
use wire_codec::{ByteReader, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, SignalingEvent, SignalingId, SubUnit, SubUnitId, TrackId, TrackKind,
    },
    source::ByteSource,
};

/// RTSP transcripts omit the stream URL and credentials, retaining only the
/// request method or response status, protocol version and transaction number.
pub fn redacted_rtsp_message(raw: &[u8]) -> Option<(String, String)> {
    let mut lines = raw.split(|&b| b == b'\n');
    let mut parts = std::str::from_utf8(lines.next()?)
        .ok()?
        .split_ascii_whitespace();
    let first = parts.next()?;
    let second = parts.next()?;
    let is_version = |version: &str| matches!(version, "RTSP/1.0" | "RTSP/2.0");
    let (mut summary, mut transcript) = if is_version(first) {
        if second.len() != 3 || !second.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (format!("RTSP {second}"), format!("{first} {second}"))
    } else {
        let version = parts.next()?;
        if !is_version(version) || parts.next().is_some() || first.parse::<RtspMethod>().is_err() {
            return None;
        }
        (first.to_owned(), format!("{first} [redacted] {version}"))
    };
    for raw_line in lines {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if raw_line.is_empty() {
            break;
        }
        if let Some((name, value)) = std::str::from_utf8(raw_line)
            .ok()
            .and_then(|line| line.split_once(':'))
            && name.eq_ignore_ascii_case("CSeq")
            && let Ok(cseq) = value.trim().parse::<u32>()
        {
            summary.push_str(&format!(" (CSeq={cseq})"));
            transcript.push_str(&format!("\nCSeq: {cseq}"));
            break;
        }
    }
    Some((summary, transcript))
}

/// Ingest a standalone WebVTT document with cue-level presentation timing and `TextInspect`.
pub fn ingest_webvtt(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    use webvtt_formats::WebVttDocument;
    use wire_codec::TextInspect;

    let bytes = source.as_slice();
    let text = std::str::from_utf8(bytes).ctx(AnalyzerError::TextEncoding, |error| {
        frame!("analyzer.webvtt", bytes = bytes.len()).with_reason(reason!(
            "webvtt.invalid_utf8",
            byte_offset = error.valid_up_to()
        ))
    })?;

    let report = WebVttDocument::inspect_text(text);
    let track_id = TrackId(0);
    let sig_id = SignalingId(0);
    let doc_range = 0..bytes.len();
    let track = MediaTrack {
        id: track_id,
        kind: TrackKind::Script,
        codec: CodecKind::Unknown("WebVTT".to_owned()),
        label: "WebVTT Subtitles".to_owned(),
        timescale: 1000,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: None,
        init_packet: None,
        container_info: None,
    };

    let mut draft = IngestDraft {
        container_header_range: None,
        tracks: vec![track],
        ..Default::default()
    };

    match report.parsed {
        Ok(doc) if !doc.cues.is_empty() => {
            let summary = format!("WebVTT ({} cues)", doc.cues.len());
            for (idx, cue) in doc.cues.iter().enumerate() {
                let frame_id = FrameId(draft.frames.len() as u32);
                let sub_id = SubUnitId(draft.sub_units.len() as u32);
                let byte_range = report
                    .tree
                    .find_by_path(&format!("cue[{idx}]"))
                    .map(|n| n.span.byte_range())
                    .unwrap_or_else(|| doc_range.clone());
                let cue_label = cue
                    .id
                    .as_deref()
                    .map(|id| format!("WebVTT cue #{id}"))
                    .unwrap_or_else(|| format!("WebVTT cue #{idx}"));
                let dur_ms = cue.end_ms.saturating_sub(cue.start_ms);
                draft.sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: crate::units::WEBVTT_DOCUMENT,
                    label: cue_label.clone(),
                    byte_range: byte_range.clone(),
                    inspect_target: crate::targets::WEBVTT_DOCUMENT,
                });
                draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id,
                    index: idx,
                    kind: FrameKind::Script,
                    codec: CodecKind::Unknown("WebVTT".to_owned()),
                    dts_ms: cue.start_ms.min(i64::MAX as u64) as i64,
                    pts_ms: cue.start_ms.min(i64::MAX as u64) as i64,
                    cts_ms: 0,
                    duration_ms: Some(dur_ms.min(i64::MAX as u64) as i64),
                    byte_range: byte_range.clone(),
                    payload_range: byte_range,
                    gop_index: 0,
                    sub_units: vec![sub_id],
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: cue_label,
                });
            }
            draft.signaling.push(SignalingEvent {
                id: sig_id,
                index: 0,
                timestamp_us: 0,
                direction: "SUB".to_owned(),
                protocol: "WebVTT".to_owned(),
                summary,
                byte_range: doc_range,
                frame_id: Some(FrameId(0)),
                inspect_target: crate::targets::WEBVTT_DOCUMENT,
                evidence: analyzer_core::SignalingEvidence::Metadata,
            });
        }
        other => {
            let (summary, corrupted) = match other {
                Ok(_) => ("WebVTT (0 cues)".to_owned(), false),
                Err(err) => (
                    format!(
                        "Invalid WebVTT ({})",
                        err.diagnostic_or("webvtt.invalid").code()
                    ),
                    true,
                ),
            };
            let frame_id = FrameId(0);
            let sub_id = SubUnitId(0);
            draft.sub_units.push(SubUnit {
                id: sub_id,
                frame_id,
                kind: crate::units::WEBVTT_DOCUMENT,
                label: summary.clone(),
                byte_range: doc_range.clone(),
                inspect_target: crate::targets::WEBVTT_DOCUMENT,
            });
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: 0,
                kind: FrameKind::Script,
                codec: CodecKind::Unknown("WebVTT".to_owned()),
                dts_ms: 0,
                pts_ms: 0,
                cts_ms: 0,
                duration_ms: None,
                byte_range: doc_range.clone(),
                payload_range: doc_range.clone(),
                gop_index: 0,
                sub_units: vec![sub_id],
                packet_ids: Vec::new(),
                is_corrupted: corrupted,
                is_error_propagated: false,
                summary: summary.clone(),
            });
            draft.signaling.push(SignalingEvent {
                id: sig_id,
                index: 0,
                timestamp_us: 0,
                direction: "SUB".to_owned(),
                protocol: "WebVTT".to_owned(),
                summary,
                byte_range: doc_range,
                frame_id: Some(frame_id),
                inspect_target: crate::targets::WEBVTT_DOCUMENT,
                evidence: analyzer_core::SignalingEvidence::Metadata,
            });
        }
    }

    Ok(draft)
}

/// Ingest a standalone SDP session description for TextInspect syntax inspection.
pub fn ingest_sdp(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let text = std::str::from_utf8(bytes).ctx(AnalyzerError::TextEncoding, |error| {
        frame!("analyzer.sdp", bytes = bytes.len()).with_reason(reason!(
            "sdp.invalid_utf8",
            byte_offset = error.valid_up_to()
        ))
    })?;

    let (summary, corrupted) = match Sdp::parse(text) {
        Ok(sdp) => (
            format!("SDP ({} media)", sdp.media_description.len()),
            false,
        ),
        Err(err) => (
            format!("Invalid SDP ({})", err.diagnostic_or("sdp.invalid").code()),
            true,
        ),
    };

    let track_id = TrackId(0);
    let frame_id = FrameId(0);
    let sig_id = SignalingId(0);
    let sub_id = SubUnitId(0);
    let range = 0..bytes.len();

    Ok(IngestDraft {
        container_header_range: None,
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Signaling,
            codec: CodecKind::Unknown("SDP".to_owned()),
            label: "Session Description (SDP)".to_owned(),
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        }],
        frames: vec![MediaFrame {
            id: frame_id,
            track_id,
            index: 0,
            kind: FrameKind::Signaling,
            codec: CodecKind::Unknown("SDP".to_owned()),
            dts_ms: 0,
            pts_ms: 0,
            cts_ms: 0,
            duration_ms: None,
            byte_range: range.clone(),
            payload_range: range.clone(),
            gop_index: 0,
            sub_units: vec![sub_id],
            packet_ids: Vec::new(),
            is_corrupted: corrupted,
            is_error_propagated: false,
            summary: summary.clone(),
        }]
        .into(),
        sub_units: vec![SubUnit {
            id: sub_id,
            frame_id,
            kind: crate::units::SDP_SESSION,
            label: summary.clone(),
            byte_range: range.clone(),
            inspect_target: crate::targets::SDP_SESSION,
        }]
        .into(),
        signaling: vec![SignalingEvent {
            id: sig_id,
            index: 0,
            timestamp_us: 0,
            direction: "SESSION".to_owned(),
            protocol: "SDP".to_owned(),
            summary,
            byte_range: range,
            frame_id: Some(frame_id),
            inspect_target: crate::targets::SDP_SESSION,
            evidence: analyzer_core::SignalingEvidence::Metadata,
        }]
        .into(),
        ..Default::default()
    })
}

/// Ingest a concatenated RTSP transcript (`Request`, `Response` with optional SDP body, and `$` Interleaved packets).
pub fn ingest_rtsp(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_rtsp_observed(source, &mut ())
}

pub(super) fn ingest_rtsp_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.is_empty() {
        return Err(AnalyzerError::EmptyInput("RTSP"));
    }

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Signaling,
            codec: CodecKind::Unknown("RTSP".to_owned()),
            label: "RTSP Signaling & Interleaved".to_owned(),
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        }],
        ..Default::default()
    };

    let full = source.slice_bytes(0..bytes.len())?;
    let mut reader = ByteReader::from_bytes(full);
    let mut offset = 0usize;
    let mut ts_ms = 0i64;

    while !reader.is_empty() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let start = offset;
        let rem_before = reader.remaining();
        let msg = match RtspMessage::decode(&mut reader) {
            Ok(m) => m,
            Err(err) => {
                let frame_id = FrameId(draft.frames.len() as u32);
                let sig_id = SignalingId(draft.signaling.len() as u32);
                let range = start..bytes.len();
                let summary = format!(
                    "RTSP parse error at byte {start} ({})",
                    err.diagnostic_or("rtsp.invalid").code()
                );
                draft.signaling.push(SignalingEvent {
                    id: sig_id,
                    index: draft.signaling.len(),
                    timestamp_us: ts_ms * 1000,
                    direction: "ERR".to_owned(),
                    protocol: "RTSP".to_owned(),
                    summary: summary.clone(),
                    byte_range: range.clone(),
                    frame_id: Some(frame_id),
                    inspect_target: InspectTarget::RawBytes,
                    evidence: analyzer_core::SignalingEvidence::Metadata,
                });
                draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id,
                    index: draft.frames.len(),
                    kind: FrameKind::Signaling,
                    codec: CodecKind::Unknown("RTSP".to_owned()),
                    dts_ms: ts_ms,
                    pts_ms: ts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: range.clone(),
                    payload_range: range,
                    gop_index: 0,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    is_corrupted: true,
                    is_error_propagated: false,
                    summary,
                });
                break;
            }
        };

        let consumed = rem_before - reader.remaining();
        let end = start + consumed;
        offset = end;

        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let range = start..end;

        match msg {
            RtspMessage::Request(req) => {
                let summary = format!("RTSP {}", req.method());
                let body_opt = req.body_text().ok().flatten();
                push_rtsp_text_event(
                    &mut draft,
                    track_id,
                    frame_id,
                    pkt_id,
                    ts_ms,
                    "C -> S",
                    summary,
                    range,
                    crate::targets::RTSP_REQUEST,
                    bytes,
                    body_opt,
                );
            }
            RtspMessage::Response(res) => {
                let summary = format!("RTSP {}", res.status());
                let body_opt = res.body_text().ok().flatten();
                push_rtsp_text_event(
                    &mut draft,
                    track_id,
                    frame_id,
                    pkt_id,
                    ts_ms,
                    "S -> C",
                    summary,
                    range,
                    crate::targets::RTSP_RESPONSE,
                    bytes,
                    body_opt,
                );
            }
            RtspMessage::Interleaved(interleaved) => {
                let ch = interleaved.channel_id;
                let summary = format!("RTSP Interleaved ch={ch} ({consumed}B)");
                let sub_id = SubUnitId(draft.sub_units.len() as u32);
                draft.sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: crate::units::RTSP_MESSAGE,
                    label: summary.clone(),
                    byte_range: range.clone(),
                    inspect_target: crate::targets::RTSP_INTERLEAVED,
                });
                draft.packets.push(PacketRecord {
                    id: pkt_id,
                    index: draft.packets.len(),
                    arrival_us: ts_ms * 1000,
                    protocol: "RTSP-$".to_owned(),
                    seq: None,
                    byte_range: range.clone(),
                    frame_id: Some(frame_id),
                    extra_frame_ids: Vec::new(),
                    inspect_target: crate::targets::RTSP_INTERLEAVED,
                    summary: summary.clone(),
                });
                draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id,
                    index: draft.frames.len(),
                    kind: FrameKind::Signaling,
                    codec: CodecKind::Unknown("RTP/TCP".to_owned()),
                    dts_ms: ts_ms,
                    pts_ms: ts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: range.clone(),
                    payload_range: range,
                    gop_index: 0,
                    sub_units: vec![sub_id],
                    packet_ids: vec![pkt_id],
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary,
                });
            }
        }

        ts_ms += 10;
    }

    Ok(draft)
}

#[allow(clippy::too_many_arguments)]
fn push_rtsp_text_event(
    draft: &mut IngestDraft,
    track_id: TrackId,
    frame_id: FrameId,
    pkt_id: PacketId,
    ts_ms: i64,
    direction: &str,
    summary: String,
    range: std::ops::Range<usize>,
    target: InspectTarget,
    all_bytes: &[u8],
    body: Option<&str>,
) {
    let mut sub_units = Vec::new();
    let msg_sub = SubUnitId(draft.sub_units.len() as u32);
    draft.sub_units.push(SubUnit {
        id: msg_sub,
        frame_id,
        kind: crate::units::RTSP_MESSAGE,
        label: summary.clone(),
        byte_range: range.clone(),
        inspect_target: target,
    });
    sub_units.push(msg_sub);

    if let Some(body_str) = body
        && body_str.contains("v=0")
        && let Some(sep_pos) = find_body_start_in_slice(&all_bytes[range.clone()])
    {
        let sdp_start = range.start + sep_pos;
        if sdp_start < range.end {
            let sdp_sub = SubUnitId(draft.sub_units.len() as u32);
            draft.sub_units.push(SubUnit {
                id: sdp_sub,
                frame_id,
                kind: crate::units::SDP_SESSION,
                label: format!("Embedded SDP ({}B)", range.end - sdp_start),
                byte_range: sdp_start..range.end,
                inspect_target: crate::targets::SDP_SESSION,
            });
            sub_units.push(sdp_sub);
        }
    }

    let sig_id = SignalingId(draft.signaling.len() as u32);
    draft.signaling.push(SignalingEvent {
        id: sig_id,
        index: draft.signaling.len(),
        timestamp_us: ts_ms * 1000,
        direction: direction.to_owned(),
        protocol: "RTSP".to_owned(),
        summary: summary.clone(),
        byte_range: range.clone(),
        frame_id: Some(frame_id),
        inspect_target: target,
        evidence: analyzer_core::SignalingEvidence::Metadata,
    });
    draft.packets.push(PacketRecord {
        id: pkt_id,
        index: draft.packets.len(),
        arrival_us: ts_ms * 1000,
        protocol: "RTSP".to_owned(),
        seq: None,
        byte_range: range.clone(),
        frame_id: Some(frame_id),
        extra_frame_ids: Vec::new(),
        inspect_target: target,
        summary: summary.clone(),
    });
    draft.frames.push(MediaFrame {
        id: frame_id,
        track_id,
        index: draft.frames.len(),
        kind: FrameKind::Signaling,
        codec: CodecKind::Unknown("RTSP".to_owned()),
        dts_ms: ts_ms,
        pts_ms: ts_ms,
        cts_ms: 0,
        duration_ms: None,
        byte_range: range.clone(),
        payload_range: range,
        gop_index: 0,
        sub_units,
        packet_ids: vec![pkt_id],
        is_corrupted: false,
        is_error_propagated: false,
        summary,
    });
}

pub(crate) fn find_body_start_in_slice(slice: &[u8]) -> Option<usize> {
    if let Some(pos) = slice.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(pos + 4);
    }
    if let Some(pos) = slice.windows(2).position(|w| w == b"\n\n") {
        return Some(pos + 2);
    }
    None
}
