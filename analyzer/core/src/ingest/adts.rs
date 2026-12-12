use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, SubUnit, SubUnitId, SubUnitKind, TrackId, TrackKind,
    },
    source::ByteSource,
};

const ADTS_SAMPLE_RATES: [u32; 16] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350, 0, 0,
    0,
];

/// Ingest raw ISO/IEC 13818-7 AAC ADTS frames (`0xFFF` syncword).
pub fn ingest_aac_adts(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.len() < 7 || bytes[0] != 0xff || (bytes[1] & 0xf6) != 0xf0 {
        return Err(AnalyzerError::ParseFailed {
            context: "AAC ADTS".to_owned(),
            detail: "missing 0xFFF ADTS syncword".to_owned(),
        });
    }

    let sf_idx = ((bytes[2] >> 2) & 0x0f) as usize;
    let sample_rate = ADTS_SAMPLE_RATES[sf_idx];
    if sample_rate == 0 {
        return Err(AnalyzerError::ParseFailed {
            context: "AAC ADTS".into(),
            detail: format!("invalid sample frequency index {sf_idx}"),
        });
    }
    let channels = (((bytes[2] & 0x01) << 2) | ((bytes[3] >> 6) & 0x03)) as u16;

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Audio,
            codec: CodecKind::Aac,
            label: format!("AAC ADTS ({sample_rate}Hz, {channels}ch)"),
            timescale: sample_rate,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: Some(sample_rate),
            channels: Some(channels),
        }],
        ..Default::default()
    };

    let mut offset = 0usize;
    let mut samples = 0u64;

    while offset + 7 <= bytes.len() {
        let time = crate::FrameTime {
            domain: crate::ClockDomain::MediaPts {
                timescale: sample_rate,
            },
            ticks: samples,
            elapsed_ticks: samples.into(),
            numerator: 1,
            denominator: sample_rate,
        };
        let pts_us = time.micros();
        let frame_samples = 1024 * (1 + u64::from(bytes[offset + 6] & 3));
        let frame_dur_us = (frame_samples as i64 * 1_000_000) / sample_rate as i64;
        if bytes[offset] != 0xff || (bytes[offset + 1] & 0xf6) != 0xf0 {
            let frame_id = FrameId(draft.frames.len() as u32);
            let pkt_id = PacketId(draft.packets.len() as u32);
            let range = offset..bytes.len();
            draft.packets.push(PacketRecord {
                id: pkt_id,
                index: draft.packets.len(),
                arrival_us: pts_us,
                protocol: "ADTS".to_owned(),
                seq: Some(draft.packets.len() as u32),
                byte_range: range.clone(),
                frame_id: Some(frame_id),
                extra_frame_ids: Vec::new(),
                inspect_target: InspectTarget::RawBytes,
                summary: "ADTS sync lost".to_owned(),
            });
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: FrameKind::Audio,
                codec: CodecKind::Aac,
                dts_ms: pts_us / 1000,
                pts_ms: pts_us / 1000,
                cts_ms: 0,
                duration_ms: Some(frame_dur_us / 1000),
                byte_range: range.clone(),
                payload_range: range,
                gop_index: 0,
                sub_units: Vec::new(),
                packet_ids: vec![pkt_id],
                is_corrupted: true,
                is_error_propagated: false,
                summary: "ADTS sync lost".to_owned(),
            });
            break;
        }

        let protection_absent = (bytes[offset + 1] & 0x01) != 0;
        let hdr_len = if protection_absent { 7 } else { 9 };
        let frame_len = (((bytes[offset + 3] & 0x03) as usize) << 11)
            | ((bytes[offset + 4] as usize) << 3)
            | (((bytes[offset + 5] >> 5) & 0x07) as usize);

        let truncated = frame_len < hdr_len || offset + frame_len > bytes.len();
        let end = if frame_len < hdr_len {
            bytes.len()
        } else {
            (offset + frame_len).min(bytes.len())
        };

        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let sub_id = SubUnitId(draft.sub_units.len() as u32);
        let payload_start = (offset + hdr_len).min(end);
        let dts_ms = pts_us / 1000;
        let summary = format!("AAC ADTS #{} ({}B)", draft.frames.len(), end - offset);

        draft.sub_units.push(SubUnit {
            id: sub_id,
            frame_id,
            kind: SubUnitKind::AacAdtsFrame,
            label: summary.clone(),
            byte_range: offset..end,
            inspect_target: InspectTarget::RawBytes,
        });
        draft.packets.push(PacketRecord {
            id: pkt_id,
            index: draft.packets.len(),
            arrival_us: pts_us,
            protocol: "ADTS".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: offset..end,
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: InspectTarget::RawBytes,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: FrameKind::Audio,
            codec: CodecKind::Aac,
            dts_ms,
            pts_ms: dts_ms,
            cts_ms: 0,
            duration_ms: Some(frame_dur_us / 1000),
            byte_range: offset..end,
            payload_range: payload_start..end,
            gop_index: 0,
            sub_units: vec![sub_id],
            packet_ids: vec![pkt_id],
            is_corrupted: truncated,
            is_error_propagated: false,
            summary,
        });

        draft.frame_times.insert(frame_id, time);
        samples += frame_samples;
        if truncated {
            break;
        }
        offset = end;
    }

    Ok(draft)
}
