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
use client_utils::tap::{
    TapFrameSource, TapUnitId, TapVideoPes, TapVideoSource, inherit_skipped_video_pes,
};

use super::{Lineage, TsDeliveries};

impl Lineage {
    /// The delivery queue only calls this for the head of its PID. A previous
    /// picture still held solely by the tap was filtered before reaching the
    /// sink. Its parameter updates still belong to the demux table.
    pub(super) fn inherit_ts_parameters(&mut self, seq: u64, delivered: &TsDeliveries) {
        let Some(TapFrameSource::MpegTsVideo(current)) = self
            .frames
            .get(&seq)
            .and_then(|pending| pending.source.as_ref())
        else {
            return;
        };
        if !current
            .previous_picture
            .is_some_and(|prev| self.frames.contains_key(&prev))
        {
            return;
        }
        let mut pending = self.frames.remove(&seq).expect("current TS lineage");
        let Some(TapFrameSource::MpegTsVideo(video)) = &mut pending.source else {
            unreachable!()
        };
        let (table, pid) = (video.table_unit, video.pid);
        let added = inherit_skipped_video_pes(video, |prev| {
            if prev >= seq || delivered.frames.contains_key(&prev) {
                return None;
            }
            let TapFrameSource::MpegTsVideo(old) = self.frames.get(&prev)?.source.as_ref()? else {
                return None;
            };
            if old.table_unit != table || old.pid != pid || old.sample.is_none() {
                return None;
            }
            match self.frames.remove(&prev)?.source? {
                TapFrameSource::MpegTsVideo(old) => Some(old),
                _ => unreachable!(),
            }
        });
        for (_, id) in video.pending[..added].iter().flat_map(|pes| &pes.packets) {
            if !self.packets.contains_key(id) {
                self.waiting.entry(*id).or_default().push(seq);
            }
        }
        self.frames.insert(seq, pending);
    }
}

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
            discontinuity_sequence: pes.discontinuity_sequence,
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
            for change in result.changes.drain(..) {
                result.omitted.record(change.ordinal);
            }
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
