use std::ops::Range;

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::{IngestDraft, flv::push_nalu_subunit},
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, TrackId, TrackKind,
    },
    source::ByteSource,
};

/// Ingest a raw Annex-B elementary bitstream (`00 00 01` / `00 00 00 01` start-code delimited).
pub fn ingest_annexb(source: &ByteSource, is_hevc: bool) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.is_empty() {
        return Err(AnalyzerError::ParseFailed {
            context: "Annex-B stream".to_owned(),
            detail: "input is empty".to_owned(),
        });
    }

    let nalu_ranges = find_annexb_nalu_ranges(bytes);
    if nalu_ranges.is_empty() {
        return Err(AnalyzerError::ParseFailed {
            context: "Annex-B stream".to_owned(),
            detail: "no NAL units found".to_owned(),
        });
    }

    let codec = if is_hevc {
        CodecKind::Hevc
    } else {
        CodecKind::H264
    };
    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: codec.clone(),
            label: format!("{} Elementary Stream", codec.short_name()),
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
        }],
        ..Default::default()
    };

    let mut frame_dts_ms = 0i64;
    let mut gop_index = 0u32;

    for (sc_range, nalu_range) in nalu_ranges {
        let nalu_bytes = &bytes[nalu_range.clone()];
        let first = nalu_bytes[0];
        let (is_config, is_key) = if is_hevc {
            let t = (first & 0x7e) >> 1;
            (matches!(t, 32..=34), matches!(t, 19..=21))
        } else {
            let t = first & 0x1f;
            (matches!(t, 7 | 8 | 13), t == 5)
        };

        let kind = if is_config {
            FrameKind::Config
        } else if is_key {
            gop_index = gop_index.saturating_add(1);
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };

        let frame_id = FrameId(draft.frames.len() as u32);
        let packet_id = PacketId(draft.packets.len() as u32);
        let mut sub_units = Vec::new();
        push_nalu_subunit(
            nalu_range.start,
            nalu_bytes,
            is_hevc,
            frame_id,
            &mut draft.sub_units,
            &mut sub_units,
        );

        let full_range = sc_range.start..nalu_range.end;
        let summary = draft
            .sub_units
            .last()
            .map(|s| s.label.clone())
            .unwrap_or_else(|| "Annex-B NALU".to_owned());

        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: frame_dts_ms.saturating_mul(1000),
            protocol: "Annex-B".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: full_range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: if is_hevc {
                InspectTarget::HevcNalu
            } else {
                InspectTarget::H264Nalu
            },
            summary: summary.clone(),
        });

        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec: codec.clone(),
            dts_ms: frame_dts_ms,
            pts_ms: frame_dts_ms,
            cts_ms: 0,
            duration_ms: if is_config { None } else { Some(33) },
            byte_range: full_range,
            payload_range: nalu_range,
            gop_index,
            sub_units,
            packet_ids: vec![packet_id],
            is_corrupted: false,
            is_error_propagated: false,
            summary,
        });

        if !is_config {
            frame_dts_ms += 33;
        }
    }

    Ok(draft)
}

/// Returns `(start_code_range, nalu_payload_range)` pairs for every Annex-B NALU in `data`.
pub(crate) fn find_annexb_nalu_ranges(data: &[u8]) -> Vec<(Range<usize>, Range<usize>)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut active_sc: Option<(usize, usize)> = None;

    while i + 3 <= data.len() {
        let sc_len = if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            Some(4)
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(3)
        } else {
            None
        };

        if let Some(len) = sc_len {
            if let Some((sc_start, nalu_start)) = active_sc
                && nalu_start < i
            {
                out.push((sc_start..nalu_start, nalu_start..i));
            }
            active_sc = Some((i, i + len));
            i += len;
        } else {
            i += 1;
        }
    }

    if let Some((sc_start, nalu_start)) = active_sc
        && nalu_start < data.len()
    {
        out.push((sc_start..nalu_start, nalu_start..data.len()));
    } else if out.is_empty() && !data.is_empty() {
        out.push((0..0, 0..data.len()));
    }

    out
}
