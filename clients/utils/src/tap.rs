//! Shared network capture contracts and client-side TS demux associations.

pub use yams_net::tap::*;

/// Per-demuxer association between transport packet numbers and capture IDs.
/// Keep the normal rolling history plus only the older packets that still
/// belong to an uncommitted VVC picture or audio sample. The demuxer
/// bounds these packets by its PES and elementary buffer limits.
#[cfg(feature = "mpegts-tap")]
#[derive(Default)]
pub struct TapMpegTsPackets {
    units: std::collections::HashMap<u64, TapUnitId>,
    next_trim: usize,
    pub discontinuity_sequence: Option<u64>,
}

#[cfg(feature = "mpegts-tap")]
impl TapMpegTsPackets {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn insert(&mut self, packet_seq: u64, unit: TapUnitId) {
        self.units.insert(packet_seq, unit);
    }

    pub fn trim(&mut self, demux: &mpegts_adapter::MpegTsStreamDemuxEngine) {
        self.trim_at(
            demux.packet_seq(),
            demux
                .pending_vvc_packet_seqs()
                .chain(demux.pending_audio_packet_seqs()),
        );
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

    pub fn lineage(&self, frame_seq: u64, df: &mut mpegts_adapter::DemuxedFrame) -> TapQosEvent {
        let units = df
            .packet_seqs
            .iter()
            .filter_map(|seq| self.units.get(seq).copied())
            .collect();
        let is_vvc = df.is_vvc();
        let source = if let Some(mut source) = df.vvc_source.take() {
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
                discontinuity_sequence: self.discontinuity_sequence,
                after_discontinuity: df.after_discontinuity,
                pts_ticks_rel: df.pts_ticks_rel,
                dts_ticks_rel: df.dts_ticks_rel,
                packet_seqs: std::mem::take(&mut df.packet_seqs).into_vec(),
                framed_slices: std::mem::take(&mut df.framed_slices),
                source: *source,
            })))
        } else if is_vvc && df.is_synthesized_config {
            Some(TapFrameSource::MpegTsVvcConfig {
                pid: df.pid.get(),
                discontinuity_sequence: self.discontinuity_sequence,
                after_discontinuity: df.after_discontinuity,
            })
        } else if df.frame.is_audio() {
            // Preserve the original list even when a tap unit is missing.
            // The consumer must reject a mismatch before mapping any bytes.

            Some(TapFrameSource::MpegTsAudio(Box::new(TapTsAudioSource {
                pid: df.pid.get(),
                discontinuity_sequence: self.discontinuity_sequence,
                after_discontinuity: df.after_discontinuity,
                pts_ticks_rel: df.pts_ticks_rel,
                packet_seqs: std::mem::take(&mut df.packet_seqs).into_vec(),
                pes_header: df.pes_header_ref.take(),
                framed_slices: std::mem::take(&mut df.framed_slices),
                payload_slices: std::mem::take(&mut df.payload_slices),
            })))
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
