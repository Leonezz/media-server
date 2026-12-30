//! Shared network capture contracts and client-side TS demux associations.

pub use yams_net::tap::*;

/// Per-demuxer association between transport packet numbers and capture IDs.
/// Keep the rolling history plus older packets still held by the demuxer.
#[cfg(feature = "mpegts-tap")]
#[derive(Default)]
pub struct TapMpegTsPackets {
    units: std::collections::HashMap<u64, TapUnitId>,
    next_trim: usize,
    video: Option<Box<VideoHistory>>,
    pub discontinuity_sequence: Option<u64>,
}

/// The selected program has one video PID. Capture no payload and retain
/// standalone decisions only until the next picture on the same table.
#[cfg(feature = "mpegts-tap")]
struct VideoHistory {
    pid: u16,
    first_packet: u64,
    table_unit: Option<TapUnitId>,
    previous_picture: Option<u64>,
    pending: Vec<TapVideoPes>,
    pending_records: usize,
    omitted: usize,
    sample: Option<TapVideoPes>,
}

#[cfg(feature = "mpegts-tap")]
impl VideoHistory {
    fn lineage(
        &mut self,
        frame_seq: u64,
        packet_seq: u64,
        missing_packets: usize,
        config: bool,
        discontinuity_sequence: Option<u64>,
    ) -> TapFrameSource {
        let mut source = TapVideoSource {
            pid: self.pid,
            discontinuity_sequence,
            first_packet: self.first_packet,
            table_unit: self.table_unit,
            packet_seq,
            previous_picture: None,
            missing_packets,
            pending: Vec::new(),
            sample: None,
            omitted: 0,
        };
        if !config {
            source.previous_picture = self.previous_picture.replace(frame_seq);
            source.pending = std::mem::take(&mut self.pending);
            source.sample = self.sample.take();
            source.omitted = std::mem::take(&mut self.omitted);
            self.pending_records = 0;
        }
        TapFrameSource::MpegTsVideo(Box::new(source))
    }
}

#[cfg(feature = "mpegts-tap")]
const MAX_PENDING_RECORDS: usize = 32_768;

/// At the sink, join the parameter history of demuxed pictures suppressed
/// before this delivery (e.g. overlapping segments or live recovery).
/// `take` returns only still-unclaimed pictures from this capture. Follow the
/// producer's links, never timestamps or adjacent sequence numbers. Return the
/// number of prepended PES records whose packet dependencies need resolving.
#[cfg(feature = "mpegts-tap")]
pub fn inherit_skipped_video_pes(
    source: &mut TapVideoSource,
    mut take: impl FnMut(u64) -> Option<Box<TapVideoSource>>,
) -> usize {
    let Some((table, mut previous)) = source.table_unit.zip(source.previous_picture.take()) else {
        return 0;
    };
    let mut upper = source.packet_seq;
    let original = source.pending.len();
    let mut budget = MAX_PENDING_RECORDS.saturating_sub(
        source
            .pending
            .iter()
            .map(TapVideoPes::retained_records)
            .sum(),
    );
    // Visit newest to oldest so a budget gap never splices two disjoint
    // histories. Reverse only once in each direction, even for a long drop.
    source.pending.reverse();
    while let Some(older) = take(previous) {
        if older.table_unit != Some(table) || older.pid != source.pid || older.packet_seq >= upper {
            break;
        }
        upper = older.packet_seq;
        for pes in older
            .sample
            .into_iter()
            .chain(older.pending.into_iter().rev())
        {
            let count = pes.decision_count();
            if count == 0 && !pes.configuration {
                if pes.after_discontinuity
                    && let Some(next) = source.pending.last_mut().or(source.sample.as_mut())
                {
                    next.after_discontinuity = true;
                }
                continue;
            }
            let cost = pes.retained_records();
            if source.omitted == 0 && !pes.packets.is_empty() && cost <= budget {
                budget -= cost;
                source.pending.push(pes);
            } else {
                source.omitted = source.omitted.saturating_add(count);
            }
        }
        source.omitted = source.omitted.saturating_add(older.omitted);
        let Some(next) = older.previous_picture.filter(|&seq| seq < previous) else {
            break;
        };
        previous = next;
    }
    source.pending.reverse();
    source.pending.len() - original
}

#[cfg(feature = "mpegts-tap")]
impl TapMpegTsPackets {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Transport and timeline resets retain the demuxer's committed parameter
    /// table. Pending decisions already own their packet mappings.
    pub fn discard_in_flight(&mut self) {
        self.units.clear();
        self.next_trim = 0;
    }

    pub fn insert(&mut self, packet_seq: u64, unit: TapUnitId) {
        self.units.insert(packet_seq, unit);
    }

    pub fn trim(&mut self, demux: &mpegts_adapter::MpegTsStreamDemuxEngine) {
        self.trim_at(demux.packet_seq(), demux.pending_video_packet_seqs());
    }

    fn trim_at(&mut self, next: u64, pending: impl Iterator<Item = u64>) {
        const HISTORY: usize = 8_192;
        if self.units.len() <= self.next_trim.max(2 * HISTORY) {
            return;
        }
        let cutoff = next.saturating_sub(HISTORY as u64);
        let keep: std::collections::HashSet<_> = pending.filter(|&n| n < cutoff).collect();
        self.units
            .retain(|&seq, _| seq >= cutoff || keep.contains(&seq));
        // Amortize the scan even if one access unit exceeds the history window.
        self.next_trim = self.units.len() + HISTORY;
    }

    pub fn video_pes(&mut self, pes: mpegts_adapter::VideoPes<'_>) {
        use mpegts_adapter::VideoPesOutput::{Configuration, ConfigurationAndSample, Sample};

        let Some(&packet_seq) = pes.packet_seqs.first() else {
            // Without a PES identity no subsequent frame may inherit this table.
            self.video = None;
            return;
        };
        let pid = pes.pid.get();
        if self
            .video
            .as_ref()
            .is_some_and(|history| history.pid != pid || history.first_packet != pes.first_packet)
        {
            self.video = None;
        }
        let history = self.video.get_or_insert_with(|| {
            Box::new(VideoHistory {
                pid,
                first_packet: pes.first_packet,
                table_unit: self.units.get(&pes.first_packet).copied(),
                previous_picture: None,
                pending: Vec::new(),
                pending_records: 0,
                omitted: 0,
                sample: None,
            })
        });
        let mut entry = TapVideoPes {
            packet_seq,
            previous_update: pes.previous_update,
            discontinuity_sequence: self.discontinuity_sequence,
            after_discontinuity: pes.after_discontinuity,
            configuration: matches!(pes.output, Configuration | ConfigurationAndSample),
            changes: pes.changes,
            omitted: pes.omitted,
            packets: Vec::new(),
            payload_slices: Vec::new(),
        };
        // A dropped picture can still have changed the table. Keep only
        // the prefix through its last decision, never the following slice
        // packets of a large IDR. Delivered pictures use their own units.
        let picture = matches!(pes.output, Sample | ConfigurationAndSample);
        let (seqs, slices) = if picture {
            let Some(last) = entry.changes.last() else {
                history.sample = Some(entry);
                return;
            };
            let mut end = 0;
            let size = pes.payload_slices.iter().position(|s| {
                end += s.byte_range.len();
                end >= last.range.end
            });
            let Some(index) = size else {
                history.sample = Some(entry);
                return;
            };
            let slices = &pes.payload_slices[..=index];
            let upto = pes.payload_slices[index].packet_seq;
            (
                &pes.packet_seqs[..pes.packet_seqs.partition_point(|&n| n <= upto)],
                slices,
            )
        } else {
            (pes.packet_seqs, pes.payload_slices)
        };
        let records = entry.retained_records() + seqs.len() + slices.len();
        let budget = MAX_PENDING_RECORDS - history.pending_records;
        if records <= budget
            && !slices.is_empty()
            && let Some(packets) = seqs
                .iter()
                .map(|&seq| self.units.get(&seq).map(|&id| (seq, id)))
                .collect::<Option<Vec<_>>>()
        {
            entry.packets = packets;
            entry.payload_slices = slices.to_vec();
        }
        if picture {
            history.sample = Some(entry);
        } else if !entry.packets.is_empty() {
            history.pending_records += records;
            history.pending.push(entry);
        } else {
            // Retain only a contiguous suffix. A later PES must not appear to
            // continue a prefix from before a missing table update.
            for lost in std::mem::take(&mut history.pending)
                .into_iter()
                .chain([entry])
            {
                history.omitted = history.omitted.saturating_add(lost.decision_count());
            }
            history.pending_records = 0;
        }
    }

    pub fn lineage(
        &mut self,
        frame_seq: u64,
        df: &mut mpegts_adapter::DemuxedFrame,
    ) -> TapQosEvent {
        let mut missing_packets = 0;
        let units = df
            .packet_seqs
            .iter()
            .filter_map(|seq| {
                let id = self.units.get(seq).copied();
                missing_packets += usize::from(id.is_none());
                id
            })
            .collect();
        let is_vvc = df.is_vvc();
        let source = if let (Some(mut source), Some(config_generation)) =
            (df.vvc_source.take(), df.vvc_config_generation)
        {
            for pes in &mut source.pes {
                // A short optional field may share a buffer with the start of
                // the payload. Retain and charge exactly the header bytes.
                let extra = &mut pes.header.extra_optional_fields;
                if !extra.is_empty() {
                    *extra = extra.to_vec().into();
                }
            }
            Some(TapFrameSource::MpegTsVvc(Box::new(TapVvcSource {
                pid: df.pid.get(),
                physical_pid: df.physical_pid.get(),
                config_generation,
                discontinuity_sequence: self.discontinuity_sequence,
                after_discontinuity: df.after_discontinuity,
                pts_ticks_rel: df.pts_ticks_rel,
                dts_ticks_rel: df.dts_ticks_rel,
                packet_seqs: std::mem::take(&mut df.packet_seqs).into_vec(),
                framed_slices: std::mem::take(&mut df.framed_slices),
                source: *source,
            })))
        } else if is_vvc
            && df.is_synthesized_config
            && let Some(config_generation) = df.vvc_config_generation
        {
            Some(TapFrameSource::MpegTsVvcConfig {
                pid: df.pid.get(),
                physical_pid: df.physical_pid.get(),
                config_generation,
                discontinuity_sequence: self.discontinuity_sequence,
                after_discontinuity: df.after_discontinuity,
            })
        } else if !is_vvc
            && df.frame.is_video()
            && let Some(video) = self.video.as_mut()
            && video.pid == df.pid.get()
            && let Some(&packet_seq) = df.packet_seqs.first()
        {
            Some(video.lineage(
                frame_seq,
                packet_seq,
                missing_packets,
                df.is_synthesized_config,
                self.discontinuity_sequence,
            ))
        } else {
            None
        };
        TapQosEvent::FrameLineage {
            frame_seq,
            units,
            source,
            missing_fragments: u16::from(df.after_discontinuity && !is_vvc),
            is_keyframe: df.frame.is_video_key_frame() || df.frame.is_sequence_header(),
        }
    }
}

#[cfg(all(test, feature = "mpegts-tap"))]
#[test]
fn ts_history_uses_demux_sequence_and_preserves_only_pending_old_packets() {
    let mut packets = TapMpegTsPackets::default();
    for seq in 0..16_400 {
        packets.insert(seq, TapUnitId(seq + 1));
    }
    packets.trim_at(16_400, [1, 3, 16_399].into_iter());
    assert!(!packets.units.contains_key(&0));
    assert_eq!(packets.units.get(&1), Some(&TapUnitId(2)));
    assert_eq!(packets.units.get(&3), Some(&TapUnitId(4)));
    assert!(!packets.units.contains_key(&(16_400 - 8_193)));
    assert!(packets.units.contains_key(&(16_400 - 8_192)));
    assert!(packets.units.contains_key(&16_399));
    for seq in 16_400..25_000 {
        packets.insert(seq, TapUnitId(seq + 1));
    }
    packets.trim_at(25_000, std::iter::empty());
    assert_eq!(packets.units.len(), 8_192);
    assert!(!packets.units.contains_key(&1));
}
