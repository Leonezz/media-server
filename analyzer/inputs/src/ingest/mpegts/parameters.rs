//! Index the accepted parameter NALs of a PES that has no timed sample.
//! The packet table is the sole authority for offsets, including M2TS.

use std::ops::Range;

use mpegts_adapter::{PacketSliceRef, sub_slices_in_payload};
use mpegts_formats::{M2TS_PACKET_LEN, TS_204_PACKET_LEN, TS_PACKET_LEN};
use tokio_util::bytes::Bytes;

use super::{MpegTsRecords, ParameterPes, mpeg, read_ranges};
use crate::{
    AnalyzerResult, FrameId, FrameKind, MediaFrame, PacketId, TrackId, codecs,
    ingest::{IngestDraft, NaluSample, link_packets},
};

pub fn index_parameter_pes(
    draft: &mut IngestDraft,
    track: TrackId,
    mut pes: ParameterPes,
    payload: &[PacketSliceRef],
    packet: impl Fn(u64) -> Option<PacketId>,
    read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
) {
    let id = FrameId(draft.frames.len() as u32);
    let codec = draft.tracks[track.0 as usize].codec.clone();
    let mut sample = NaluSample::default();
    let mut sub_units = Vec::new();
    let mut units = Vec::new();
    let mut packets = Vec::new();
    let mut committed_packets = 0;
    for change in &pes.changes {
        let slices = sub_slices_in_payload(payload, change.range.clone());
        let mut ranges = Vec::with_capacity(slices.len());
        let mut first = None;
        for slice in slices {
            let Some(pid) = packet(slice.packet_seq) else {
                break;
            };
            let Some(p) = draft.packets.get(pid.0 as usize) else {
                break;
            };
            let shift = match p.byte_range.len() {
                TS_PACKET_LEN | TS_204_PACKET_LEN => 0,
                M2TS_PACKET_LEN => M2TS_PACKET_LEN - TS_PACKET_LEN,
                _ => break,
            };
            if slice.byte_range.is_empty() || slice.byte_range.end > TS_PACKET_LEN {
                break;
            }
            let base = p.byte_range.start + shift;
            ranges.push(base + slice.byte_range.start..base + slice.byte_range.end);
            first.get_or_insert(pid);
            if packets.last() != Some(&pid) {
                packets.push(pid);
            }
        }
        if ranges.iter().map(Range::len).sum::<usize>() != change.range.len() {
            break;
        }
        let Ok(nal) = read_ranges(&ranges, read) else {
            break;
        };
        let Ok(unit) = mpeg::index_nal(
            draft,
            id,
            codec == codecs::HEVC,
            &mut sample,
            &nal,
            first,
            ranges,
        ) else {
            break;
        };
        sub_units.push(unit.unit);
        units.push(unit);
        committed_packets = packets.len();
    }
    let missing = units.len() != pes.changes.len();
    if missing {
        packets.truncate(committed_packets);
        pes.omitted = pes.omitted.saturating_add(pes.changes.len() - units.len());
        pes.changes.truncate(units.len());
    }
    let range = match (units.first(), units.last()) {
        (Some(first), Some(last)) => first.span.start..last.span.end,
        _ => 0..0,
    };
    let frame = MediaFrame {
        id,
        track_id: track,
        index: draft.frames.len(),
        kind: FrameKind::Unit,
        summary: format!("{} parameter sets", codec.short_name()),
        codec,
        dts_ms: 0,
        pts_ms: 0,
        cts_ms: 0,
        duration_ms: None,
        byte_range: range.clone(),
        payload_range: range,
        gop_index: 0,
        sub_units,
        packet_ids: Vec::new(),
        is_corrupted: missing,
        is_error_propagated: false,
    };
    let ts = &mut draft.container_configs.mpegts;
    ts.parameter_units.insert(id, units);
    ts.record_parameters(&frame, pes, read);
    draft.frames.push(frame);
    link_packets(draft, id, packets);
}

/// A sample already has all its NALs. Use their original ordinals without
/// adding a second occurrence to the synthesized configuration.
pub fn record_video_parameters(
    draft: &mut IngestDraft,
    id: FrameId,
    pes: ParameterPes,
    read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
) {
    let frame = &draft.frames[id.0 as usize];
    draft
        .container_configs
        .mpegts
        .record_parameters(frame, pes, read);
}

impl MpegTsRecords {
    fn record_parameters(
        &mut self,
        frame: &MediaFrame,
        pes: ParameterPes,
        read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
    ) {
        let publication = pes.publication.as_ref().map(|p| p.frame());
        let record = self.frames.get_mut(&frame.id);
        let units = match &record {
            Some(sample) => &sample.projected_units,
            None => &self.parameter_units[&frame.id],
        };
        self.parameters.record(frame, pes, units, read);
        let epoch = self.parameters.epoch(frame.track_id);
        if let Some(sample) = record {
            sample.config = self.parameters.configuration(frame.track_id);
            sample.epoch = epoch;
        }
        // A live configuration can precede the delivery of its original PES.
        if let Some(id) = publication
            && let Some(config) = self.frames.get_mut(&id)
        {
            config.epoch = epoch;
        }
    }
}
