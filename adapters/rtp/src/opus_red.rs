//! Shared Opus/RED receive transaction for WHIP publishers and WHEP subscribers.
use std::time::Instant;

use rtp_formats::{errors::RtpError, packet::RtpTrivialPacket};
use rtp_session::fec::{FecReceiver, PreparedRed, ordered_with_primary};
use smallvec::SmallVec;

use crate::{RtpIngestOutput, RtpIngestTrackEngine, engine::RtpAdmission, errors::RtpAdapterError};

/// A publisher has already announced the configuration from SDP and aligns
/// each new source to the session epoch. A player emits it with the first AU.
#[derive(Debug, Clone, Copy)]
pub enum AudioStart {
    Announced { offset_ns: u64 },
    InBand,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioRedError {
    #[error(transparent)]
    Packet(#[from] RtpError),
    #[error(transparent)]
    Ingest(#[from] RtpAdapterError),
}

pub struct AudioPacketOutput {
    pub primary: bool,
    pub sequence: u16,
    pub timestamp: u32,
    pub output: RtpIngestOutput,
}

impl AudioPacketOutput {
    /// Each RED datagram has only one physical receipt, including when a
    /// previous copy has already filled the primary sequence number.
    pub fn is_primary_receipt(&self, wire_ssrc: u32) -> bool {
        self.primary
            && matches!(self.output.admission, Some(RtpAdmission::Reorder { ssrc, .. }) if ssrc == wire_ssrc)
    }
}

pub struct AudioRedBatch {
    pub switched: bool,
    pub fec_packets: u64,
    pub fec_bytes: u64,
    pub packets: SmallVec<[AudioPacketOutput; 1]>,
}

/// Only Opus negotiates audio RED. Stage the whole datagram on a source
/// change. Even a valid redundant AU cannot commit an invalid primary.
/// A bare Opus packet on the same m-line shares the same history and clock.
pub fn receive_opus_red(
    now: Instant,
    wire: &RtpTrivialPacket,
    media_pt: u8,
    start: AudioStart,
    ingest: &mut RtpIngestTrackEngine,
    receiver: &mut Option<FecReceiver>,
) -> Result<Option<AudioRedBatch>, AudioRedError> {
    let remote = wire.header.ssrc;
    if ingest.is_retired_source(remote, now) {
        return Ok(None);
    }
    let switched = ingest.primary_ssrc() != Some(remote);
    let mut new_fec = (switched || receiver.is_none())
        .then(|| FecReceiver::new(Some(remote)).with_media_pt(media_pt));
    let fec = new_fec
        .as_mut()
        .or(receiver.as_mut())
        .expect("current or staged RED receiver");
    let before = fec.stats();
    let (primary, recovered) = if wire.header.payload_type() == media_pt {
        (wire.clone(), fec.stage_media_packet(wire))
    } else {
        let input = PreparedRed::audio(wire, media_pt)?;
        let (Some(primary), recovered) = fec.stage_red(input)? else {
            return Ok(None);
        };
        (primary, recovered)
    };
    let after = fec.stats();
    let mut candidate = if switched {
        let mut next = ingest.prepare_source()?;
        if let AudioStart::Announced { offset_ns } = start {
            next.set_timestamp_offset_ns(offset_ns);
        }
        if matches!(start, AudioStart::Announced { .. }) || !ingest.has_pending_initial_config() {
            next.take_initial_config();
        }
        Some(next)
    } else {
        None
    };
    let reader = candidate.as_mut().unwrap_or(ingest);
    let mut packets = SmallVec::new();
    for (primary, mut packet) in ordered_with_primary(primary, recovered) {
        // This audio receiver accepts only direct RFC 2198 media copies, never
        // parity. Their reconstructed headers share the one datagram's origin.
        packet.header.origins = wire.header.origins.clone();
        let (sequence, timestamp) = (packet.header.sequence_number, packet.header.timestamp);
        let output = if primary {
            reader.push_rtp(now, packet)?
        } else if let Some(rejected) =
            RtpAdmission::rejected_repair(remote, reader.repair_slot(sequence))
        {
            RtpIngestOutput::rejected(rejected)
        } else {
            // A copy may anchor a staged source, but it cannot reset an
            // existing window or enter durable history before admission.
            let output = reader.push_rtp(now, packet.clone())?;
            if output.accepted_ssrc() == Some(remote) {
                fec.commit_recovery(&packet);
            }
            output
        };
        if switched
            && primary
            && (output.accepted_ssrc() != Some(remote)
                || !output.frames.iter().any(|frame| {
                    frame.rtp_timestamp == Some(timestamp)
                        && matches!(frame.frame, media_core::MediaFrame::Audio { .. })
                }))
        {
            return Ok(None);
        }
        packets.push(AudioPacketOutput {
            primary,
            sequence,
            timestamp,
            output,
        });
    }
    if let Some(next) = candidate {
        ingest.commit_source(now, next);
    }
    if let Some(fec) = new_fec {
        *receiver = Some(fec);
    }
    Ok(Some(AudioRedBatch {
        switched,
        fec_packets: after.fec_packets_rx.saturating_sub(before.fec_packets_rx),
        fec_bytes: after.fec_bytes_rx.saturating_sub(before.fec_bytes_rx),
        packets,
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use media_core::MediaFrame;
    use rtp_formats::{
        codec::red::wrap_red_packet,
        header::{PayloadType, RtpHeaderBuilder},
        packet::sequencer::{PacketOrigins, ReorderDecision},
    };
    use sdp_formats::{attributes::rtpmap::RtpMap, session::SDPMediaType};

    use super::*;

    const OPUS_PT: u8 = 111;
    const SAMPLE: &[u8] = &[0xfc, 0xff, 0xfe];

    fn opus(ssrc: u32, seq: u16, timestamp: u32, payload: &'static [u8]) -> RtpTrivialPacket {
        RtpTrivialPacket::new(
            RtpHeaderBuilder::new(PayloadType::try_from(OPUS_PT).unwrap())
                .ssrc(ssrc)
                .sequence_number(seq)
                .timestamp(timestamp)
                .build(),
            Bytes::from_static(payload),
        )
    }

    fn opus_ingest() -> RtpIngestTrackEngine {
        let map = RtpMap {
            payload_type: OPUS_PT,
            encoding_name: iana_formats::media_types::SUBTYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            encoding_params: Some(2),
        };
        RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &map,
            None,
            64,
            Duration::from_millis(100),
        )
        .unwrap()
    }

    #[test]
    fn opus_red_repair_rejected_after_watchdog_stays_out_of_history() {
        let mut ingest = opus_ingest();
        let mut fec = None;
        let now = Instant::now();
        let packet = |seq| opus(7, seq, u32::from(seq) * 960, SAMPLE);
        for seq in [10, 12] {
            receive_opus_red(
                now,
                &packet(seq),
                OPUS_PT,
                AudioStart::InBand,
                &mut ingest,
                &mut fec,
            )
            .unwrap()
            .unwrap();
        }
        let deadline = ingest.poll_timeout().unwrap();
        assert!(
            ingest
                .poll_watchdog(deadline)
                .unwrap()
                .discontinuity
                .is_some()
        );
        let red = wrap_red_packet(
            &packet(13),
            PayloadType::try_from(63).unwrap(),
            &[(OPUS_PT, 1920, SAMPLE), (OPUS_PT, 960, SAMPLE)],
        )
        .unwrap();
        let batch = receive_opus_red(
            deadline,
            &red,
            OPUS_PT,
            AudioStart::InBand,
            &mut ingest,
            &mut fec,
        )
        .unwrap()
        .unwrap();
        let [copy, primary] = batch.packets.as_slice() else {
            panic!("expected one unseen copy and one primary")
        };
        assert_eq!((copy.sequence, primary.sequence), (11, 13));
        assert_eq!(
            copy.output.admission,
            Some(RtpAdmission::Reorder {
                ssrc: 7,
                decision: ReorderDecision::BehindWindow,
            })
        );
        assert!(copy.output.frames.is_empty());
        assert_eq!(primary.output.frames.len(), 1);
        let fec = fec.as_mut().unwrap();
        assert_eq!(fec.stats().fec_repaired_pkts, 0);
        // Re-staging demonstrates that the rejected sequence was not marked seen.
        let (_, candidates) = fec
            .stage_red(PreparedRed::audio(&red, OPUS_PT).unwrap())
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].header.sequence_number, 11);
    }

    #[test]
    fn opus_red_repair_outside_the_window_cannot_resynchronize_the_source() {
        let now = Instant::now();
        let packet = |seq| opus(7, seq, u32::from(seq) * 960, SAMPLE);
        // Expected 301, maximum displacement 256. The copy is always outside
        // the window. Only the physical primary has authority to reset it.
        for (seq, decision) in [
            (45, ReorderDecision::BehindWindow),
            (559, ReorderDecision::Resynchronized),
        ] {
            let mut ingest = opus_ingest();
            let mut fec = None;
            receive_opus_red(
                now,
                &packet(300),
                OPUS_PT,
                AudioStart::InBand,
                &mut ingest,
                &mut fec,
            )
            .unwrap()
            .unwrap();
            let red = wrap_red_packet(
                &packet(seq),
                PayloadType::try_from(63).unwrap(),
                &[(OPUS_PT, 960, SAMPLE)],
            )
            .unwrap();
            let batch = receive_opus_red(
                now,
                &red,
                OPUS_PT,
                AudioStart::InBand,
                &mut ingest,
                &mut fec,
            )
            .unwrap()
            .unwrap();
            let [copy, primary] = batch.packets.as_slice() else {
                panic!("expected a copy and a primary")
            };
            assert_eq!(copy.output.admission, Some(RtpAdmission::AuxiliaryRejected));
            assert!(copy.output.discontinuity.is_none() && copy.output.frames.is_empty());
            assert_eq!(
                primary.output.admission,
                Some(RtpAdmission::Reorder { ssrc: 7, decision })
            );
            assert_eq!(fec.as_ref().unwrap().stats().fec_repaired_pkts, 0);
            let next = if decision.accepted() { seq + 1 } else { 301 };
            let out = ingest.push_rtp(now, packet(next)).unwrap();
            assert_eq!(out.frames.len(), 1);
            assert!(out.discontinuity.is_none());
        }
    }

    #[test]
    fn opus_red_commits_only_after_the_primary_and_preserves_start_policy() {
        let now = Instant::now();
        let red = |ssrc, payload| {
            wrap_red_packet(
                &opus(ssrc, 0, 960, payload),
                PayloadType::try_from(63).unwrap(),
                &[(OPUS_PT, 960, SAMPLE)],
            )
            .unwrap()
        };
        for (start, offset, configs) in [
            (AudioStart::InBand, 0, 1),
            (
                AudioStart::Announced {
                    offset_ns: 5_000_007,
                },
                5_000_007,
                0,
            ),
        ] {
            let mut ingest = opus_ingest();
            let mut fec = None;
            // A good predecessor must not commit the source or spend its initial
            // configuration when the primary lacks the Opus frame count.
            let mut bad = red(7, &[0x03]);
            bad.header.origins = PacketOrigins::single(41);
            assert!(
                receive_opus_red(now, &bad, OPUS_PT, start, &mut ingest, &mut fec)
                    .unwrap()
                    .is_none()
            );
            assert!(fec.is_none() && ingest.primary_ssrc().is_none());
            let mut good = red(7, SAMPLE);
            good.header.origins = PacketOrigins::single(42);
            let batch = receive_opus_red(now, &good, OPUS_PT, start, &mut ingest, &mut fec)
                .unwrap()
                .unwrap();
            assert!(batch.switched);
            assert_eq!(ingest.primary_ssrc(), Some(7));
            assert_eq!(batch.fec_packets, 1);
            assert_eq!(
                batch
                    .packets
                    .iter()
                    .map(|p| (p.primary, p.sequence))
                    .collect::<Vec<_>>(),
                [(false, u16::MAX), (true, 0)]
            );
            let frames = || batch.packets.iter().flat_map(|p| &p.output.frames);
            for item in frames() {
                if matches!(item.frame, MediaFrame::AudioConfig { .. }) {
                    assert!(item.origins.units().is_empty());
                } else {
                    assert_eq!(item.origins.units(), &[42]);
                }
            }
            assert_eq!(
                frames()
                    .filter(|f| matches!(f.frame, MediaFrame::AudioConfig { .. }))
                    .count(),
                configs
            );
            assert_eq!(
                frames()
                    .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }))
                    .map(|f| f.frame.get_presentation_timestamp_ns())
                    .collect::<Vec<_>>(),
                [offset, offset + 20_000_000]
            );

            let before = fec.as_ref().unwrap().stats();
            assert!(
                receive_opus_red(now, &red(9, &[0x03]), OPUS_PT, start, &mut ingest, &mut fec)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(fec.as_ref().unwrap().stats(), before);
            let mut bare = opus(7, 1, 1920, SAMPLE);
            bare.header.origins = PacketOrigins::single(43);
            let next = receive_opus_red(now, &bare, OPUS_PT, start, &mut ingest, &mut fec)
                .unwrap()
                .unwrap();
            assert!(!next.switched);
            assert_eq!(next.fec_packets, 0);
            assert_eq!(next.packets[0].output.frames.len(), 1);
            assert_eq!(next.packets[0].output.frames[0].origins.units(), &[43]);
            assert_eq!(
                next.packets[0].output.frames[0]
                    .frame
                    .get_presentation_timestamp_ns(),
                offset + 40_000_000
            );
        }
    }
}
