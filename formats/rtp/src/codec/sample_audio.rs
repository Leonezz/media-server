//! Sample-based narrowband/wideband RTP audio framing (`PCMU`, `PCMA`, `G722`).
//!
//! Per RFC 3551 §4.5, each packet payload holds an integer number of coded sample frames.
//! For `G722`, RFC 3551 §4.5.2 keeps the RTP timestamp clock at `8_000` Hz even though decoded
//! PCM runs at `16_000` Hz, so `1` octet of 64 kbps G.722 advances the RTP timestamp by `1` tick.

#[cfg(feature = "codecs")]
mod codec {
    use bytes::Bytes;
    use utils::random::{random_u16, random_u32};

    use crate::{
        errors::RtpError,
        header::{PayloadType, RtpHeader, RtpHeaderBuilder},
        packet::{
            RtpTrivialPacket,
            packetizer::{FramePackets, RtpPacketizerItem, RtpTrivialPacketPacketizer},
            sequencer::{RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer},
        },
    };

    /// Supported sample-based RTP audio payloads.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SampleAudioKind {
        Pcmu,
        Pcma,
        G722,
    }

    impl SampleAudioKind {
        pub const fn sdp_name(self) -> &'static str {
            match self {
                Self::Pcmu => crate::payload_types::RTP_ENCODING_PCMU,
                Self::Pcma => crate::payload_types::RTP_ENCODING_PCMA,
                Self::G722 => crate::payload_types::RTP_ENCODING_G722,
            }
        }

        pub const fn default_clock_rate(self) -> u32 {
            8_000
        }

        /// Bytes per sample frame across all channels (`1 * channels` for G.711, `1` for mono G.722).
        pub const fn frame_bytes(self, channels: u8) -> usize {
            match self {
                Self::Pcmu | Self::Pcma => channels as usize,
                Self::G722 => 1,
            }
        }
    }

    /// MTU-aware RTP packetizer for `PCMU`, `PCMA`, and `G722`.
    #[derive(Debug, Clone)]
    pub struct RtpSampleAudioPacketizer {
        kind: SampleAudioKind,
        channels: u8,
        header: RtpHeader,
        mtu: usize,
        clock_rate: u64,
        packets: FramePackets,
        pending_offset_ticks: u32,
        first_packet: bool,
    }

    impl RtpSampleAudioPacketizer {
        pub fn try_new(
            kind: SampleAudioKind,
            channels: u8,
            mtu: usize,
            ssrc: u32,
            payload_type: PayloadType,
            clock_rate: u64,
        ) -> Result<Self, RtpError> {
            let max_payload = mtu.saturating_sub(12);
            let frame_bytes = kind.frame_bytes(channels);
            if frame_bytes == 0 || max_payload < frame_bytes {
                return Err(RtpError::MTUTooSmall(mtu));
            }
            if clock_rate == 0 || (kind == SampleAudioKind::G722 && clock_rate != 8_000) {
                return Err(RtpError::InvalidAudioClock {
                    codec: kind.sdp_name(),
                    clock_rate,
                });
            }
            Ok(Self {
                kind,
                channels,
                header: RtpHeaderBuilder::new(payload_type)
                    .sequence_number(random_u16())
                    .timestamp(random_u32())
                    .ssrc(ssrc)
                    .marker(false)
                    .build(),
                mtu,
                clock_rate,
                packets: FramePackets::default(),
                pending_offset_ticks: 0,
                first_packet: true,
            })
        }

        fn split_frames(&mut self, frames: Vec<Bytes>) -> Result<(), RtpError> {
            let frame_bytes = self.kind.frame_bytes(self.channels);
            for data in &frames {
                if data.is_empty() || !data.len().is_multiple_of(frame_bytes) {
                    return Err(RtpError::payload_field(
                        "sample_audio.bytes",
                        data.len(),
                        frame_bytes,
                        usize::MAX,
                    ));
                }
            }
            let max_payload = (self.mtu.saturating_sub(12) / frame_bytes) * frame_bytes;
            let base_ts = self.packets.timestamp(&self.header, self.clock_rate);
            let mut seq = self.header.sequence_number;
            let mut sample_offset_ticks = self.pending_offset_ticks;
            let mut out = Vec::new();
            for data in frames {
                let mut offset = 0usize;
                while offset < data.len() {
                    let end = (offset + max_payload).min(data.len());
                    let chunk = data.slice(offset..end);
                    let chunk_ticks = (offset / frame_bytes) as u32;
                    let mut hdr = self.header.clone();
                    hdr.sequence_number = seq;
                    hdr.timestamp =
                        base_ts.wrapping_add(sample_offset_ticks.wrapping_add(chunk_ticks));
                    // RFC 3551 §4.1: marker bit signals start of a talkspurt.
                    hdr.marker = self.first_packet;
                    self.first_packet = false;
                    out.push(RtpTrivialPacket::new(hdr, chunk));
                    seq = seq.wrapping_add(1);
                    offset = end;
                }
                sample_offset_ticks =
                    sample_offset_ticks.wrapping_add((data.len() / frame_bytes) as u32);
            }
            self.pending_offset_ticks = sample_offset_ticks;
            self.packets.commit(&mut self.header, out);
            Ok(())
        }
    }

    impl RtpTrivialPacketPacketizer for RtpSampleAudioPacketizer {
        fn rtp_header(&self) -> &RtpHeader {
            &self.header
        }

        fn set_rtp_header(&mut self, header: RtpHeader) {
            self.header = header;
        }

        fn set_frame_timestamp_ns(&mut self, timestamp_ns: u64) {
            self.packets.timestamp_ns = timestamp_ns;
        }

        fn get_rtp_clockrate(&self) -> u64 {
            self.clock_rate
        }

        fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError> {
            use crate::packet::packetizer::RtpPacketizerAudioItem;
            let frames = match (self.kind, item) {
                (
                    SampleAudioKind::Pcmu,
                    RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Pcmu(frames)),
                )
                | (
                    SampleAudioKind::Pcma,
                    RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Pcma(frames)),
                )
                | (
                    SampleAudioKind::G722,
                    RtpPacketizerItem::Audio(RtpPacketizerAudioItem::G722(frames)),
                ) => frames,
                _ => {
                    return Err(RtpError::WrongPacketizer {
                        expected: self.kind.sdp_name(),
                    });
                }
            };
            self.split_frames(frames)
        }

        fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
            self.pending_offset_ticks = 0;
            Ok(self.packets.build())
        }

        fn discard_unbuilt(&mut self) {
            self.pending_offset_ticks = 0;
            let _ = self.packets.build();
        }
    }

    /// Pass-through sequencer for ordered `PCMU`, `PCMA`, and `G722` RTP packets.
    #[derive(Debug)]
    pub struct RtpSampleAudioSequencer {
        kind: SampleAudioKind,
        channels: u8,
        ready: Vec<RtpBufferItem>,
    }

    impl RtpSampleAudioSequencer {
        pub fn new(kind: SampleAudioKind, channels: u8) -> Self {
            Self {
                kind,
                channels,
                ready: Vec::new(),
            }
        }
    }

    impl RtpBufferedSequencer for RtpSampleAudioSequencer {
        fn enqueue(&mut self, pkt: RtpTrivialPacket) -> Result<(), RtpError> {
            if pkt.payload.is_empty() {
                return Err(RtpError::EmptyPayload);
            }
            let frame_bytes = self.kind.frame_bytes(self.channels);
            if !pkt.payload.len().is_multiple_of(frame_bytes) {
                return Err(RtpError::payload_field(
                    "sample_audio.bytes",
                    pkt.payload.len(),
                    frame_bytes,
                    usize::MAX,
                ));
            }
            self.ready
                .push(RtpBufferItem::Audio(RtpBufferAudioItem::SampleAudio {
                    kind: self.kind,
                    timestamp: pkt.header.timestamp,
                    sequence_number: pkt.header.sequence_number,
                    origins: pkt.header.origins,
                    payload: pkt.payload,
                }));
            Ok(())
        }

        fn try_dump(&mut self) -> Vec<RtpBufferItem> {
            std::mem::take(&mut self.ready)
        }
    }
}

#[cfg(feature = "codecs")]
pub use codec::{RtpSampleAudioPacketizer, RtpSampleAudioSequencer, SampleAudioKind};

#[cfg(all(test, feature = "codecs"))]
mod tests {
    use super::*;
    use crate::packet::packetizer::{
        RtpPacketizerAudioItem, RtpPacketizerItem, RtpTrivialPacketPacketizer,
    };
    use bytes::Bytes;

    #[test]
    fn sample_audio_packetizer_advances_timestamp_linearly_and_randomizes_origin() {
        for (kind, pt) in [
            (SampleAudioKind::Pcmu, 0),
            (SampleAudioKind::Pcma, 8),
            (SampleAudioKind::G722, 9),
        ] {
            let mut p = RtpSampleAudioPacketizer::try_new(
                kind,
                1,
                1400,
                0x1234_5678,
                pt.try_into().unwrap(),
                8_000,
            )
            .unwrap();
            let initial_ts = p.rtp_header().timestamp;
            let initial_seq = p.rtp_header().sequence_number;
            let mut timestamps = Vec::new();
            let mut seqs = Vec::new();

            for i in 0..12u64 {
                p.set_frame_timestamp_ns(i * 20_000_000);
                let payload = Bytes::from(vec![0xD5u8; 160]);
                let item = match kind {
                    SampleAudioKind::Pcmu => {
                        RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Pcmu(vec![payload]))
                    }
                    SampleAudioKind::Pcma => {
                        RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Pcma(vec![payload]))
                    }
                    SampleAudioKind::G722 => {
                        RtpPacketizerItem::Audio(RtpPacketizerAudioItem::G722(vec![payload]))
                    }
                };
                p.packetize(item).unwrap();
                let pkts = p.build().unwrap();
                assert_eq!(pkts.len(), 1);
                timestamps.push(pkts[0].header.timestamp);
                seqs.push(pkts[0].header.sequence_number);
            }

            assert_eq!(timestamps[0], initial_ts);
            assert_eq!(seqs[0], initial_seq);
            for w in timestamps.windows(2) {
                assert_eq!(
                    w[1].wrapping_sub(w[0]),
                    160,
                    "{kind:?} expected linear +160 tick step, got {timestamps:?}"
                );
            }
            for w in seqs.windows(2) {
                assert_eq!(w[1].wrapping_sub(w[0]), 1);
            }
        }
    }

    #[test]
    fn sample_audio_packetizer_advances_across_multiple_frames_and_chunks() {
        let mut p = RtpSampleAudioPacketizer::try_new(
            SampleAudioKind::Pcma,
            1,
            172, // 12-byte header + 160-byte payload per packet
            0xCAFE_BABE,
            8.try_into().unwrap(),
            8_000,
        )
        .unwrap();
        let initial_ts = p.rtp_header().timestamp;
        p.set_frame_timestamp_ns(0);
        p.packetize(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Pcma(
            vec![Bytes::from(vec![0xAA; 320]), Bytes::from(vec![0xBB; 160])],
        )))
        .unwrap();
        let pkts = p.build().unwrap();
        assert_eq!(pkts.len(), 3);
        assert_eq!(pkts[0].header.timestamp, initial_ts);
        assert_eq!(pkts[1].header.timestamp, initial_ts.wrapping_add(160));
        assert_eq!(pkts[2].header.timestamp, initial_ts.wrapping_add(320));
        assert!(pkts[0].header.marker);
        assert!(!pkts[1].header.marker);
        assert!(!pkts[2].header.marker);
    }

    #[test]
    fn sample_audio_packetizer_rejects_invalid_second_frame_atomically() {
        let mut p = RtpSampleAudioPacketizer::try_new(
            SampleAudioKind::Pcmu,
            2,
            1400,
            1,
            0.try_into().unwrap(),
            8_000,
        )
        .unwrap();
        let before = p.rtp_header().clone();
        p.set_frame_timestamp_ns(0);
        assert!(
            p.packetize(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Pcmu(
                vec![
                    Bytes::from(vec![0; 160]),
                    Bytes::from(vec![0; 3]), // unaligned for 2 channels
                ]
            )))
            .is_err()
        );
        assert!(p.build().unwrap().is_empty());
        assert_eq!(p.rtp_header().sequence_number, before.sequence_number);
        assert_eq!(p.rtp_header().timestamp, before.timestamp);
    }
}
