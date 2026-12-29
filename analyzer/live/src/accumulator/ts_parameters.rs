//! Associate only delivered configuration records with their producing PES.
//! A segmented client may discard an intermediate configuration. Its NALs
//! still travel with the next picture and belong to the same physical table.

use std::collections::HashMap;

use analyzer_inputs::{
    ByteSource, PacketId, TrackId,
    ingest::{
        IngestDraft,
        mpegts::{ParameterPes, ParameterPublication, index_parameter_pes},
    },
};
use client_utils::tap::{TapFrameSource, TapUnitId, TapVideoPes, TapVideoSource};

pub(super) fn standalone_packets(
    source: &Option<TapFrameSource>,
) -> impl Iterator<Item = &TapUnitId> {
    let pending = match source {
        Some(TapFrameSource::MpegTsVideo(source)) => source.pending.as_slice(),
        _ => &[],
    };
    pending
        .iter()
        .flat_map(|pes| pes.packets.iter().map(|(_, unit)| unit))
}

#[derive(Default)]
pub(super) struct VideoSources {
    configurations: HashMap<(TrackId, TapUnitId, u64), ParameterPublication>,
}

impl VideoSources {
    pub(super) fn has_published_configuration(
        &self,
        track: TrackId,
        published_frames: usize,
    ) -> bool {
        self.configurations
            .iter()
            .any(|(&(tid, _, _), publication)| {
                tid == track && (publication.frame().0 as usize) < published_frames
            })
    }

    pub(super) fn configuration(
        &mut self,
        track: TrackId,
        publication: ParameterPublication,
        origin: TapVideoSource,
    ) {
        if let Some(table) = origin.table_unit {
            self.configurations
                .insert((track, table, origin.packet_seq), publication);
        }
    }

    pub(super) fn sample(
        &mut self,
        draft: &mut IngestDraft,
        track: TrackId,
        origin: Option<TapVideoSource>,
        packets: &HashMap<TapUnitId, PacketId>,
        source: &ByteSource,
    ) -> ParameterPes {
        let Some(origin) = origin else {
            return ParameterPes::unobserved();
        };
        let table = origin.table_unit;
        let mut omitted = origin.omitted;
        let mut record = |pes: &mut TapVideoPes| ParameterPes {
            table: table.map_or(origin.first_packet, |id| id.0),
            packet_seq: pes.packet_seq,
            discontinuity_sequence: origin.discontinuity_sequence,
            after_discontinuity: pes.after_discontinuity,
            previous_update: pes.previous_update,
            changes: std::mem::take(&mut pes.changes),
            omitted: pes.omitted,
            omitted_prefix: std::mem::take(&mut omitted),
            missing_prefix: table.is_none(),
            publication: if pes.configuration {
                table.and_then(|id| self.configurations.remove(&(track, id, pes.packet_seq)))
            } else {
                None
            },
        };
        for mut pes in origin.pending {
            let observation = record(&mut pes);
            index_parameter_pes(
                draft,
                track,
                observation,
                &pes.payload_slices,
                |seq| {
                    let pos = pes.packets.binary_search_by_key(&seq, |(n, _)| *n).ok()?;
                    packets.get(&pes.packets[pos].1).copied()
                },
                &|range| source.slice_bytes(range),
            );
        }
        let mut result = match origin.sample {
            Some(mut sample) if sample.packet_seq == origin.packet_seq => record(&mut sample),
            _ => ParameterPes::unobserved(),
        };
        if origin.missing_packets > 0 {
            result.missing_prefix = true;
            result.omitted = result.omitted.saturating_add(result.changes.len());
            result.changes.clear();
        }
        // A frame can wait for a late packet while another configuration
        // arrives. Expire only the unmatched prefix of this track.
        if let Some(table) = table {
            self.configurations.retain(|&(tid, id, seq), _| {
                tid != track || (id, seq) > (table, origin.packet_seq)
            });
        }
        result
    }
}
