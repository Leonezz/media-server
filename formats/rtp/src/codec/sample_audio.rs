//! Sample-based narrowband/wideband RTP audio framing (`PCMU`, `PCMA`, `G722`).
//!
//! Per RFC 3551 §4.5, each packet payload holds an integer number of coded sample frames.
//! For `G722`, RFC 3551 §4.5.2 keeps the RTP timestamp clock at `8_000` Hz even though decoded
//! PCM runs at `16_000` Hz, so `1` octet of 64 kbps G.722 advances the RTP timestamp by `1` tick.

#[cfg(feature = "codecs")]
mod codec {
    use tokio_util::bytes::Bytes;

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
                    .ssrc(ssrc)
                    .marker(false)
                    .build(),
                mtu,
                clock_rate,
                packets: FramePackets::default(),
                first_packet: true,
            })
        }

        fn split_frame(&mut self, data: Bytes) -> Result<(), RtpError> {
            let frame_bytes = self.kind.frame_bytes(self.channels);
            if data.is_empty() || !data.len().is_multiple_of(frame_bytes) {
                return Err(RtpError::payload_field(
                    "sample_audio.bytes",
                    data.len(),
                    frame_bytes,
                    usize::MAX,
                ));
            }
            let max_payload = (self.mtu.saturating_sub(12) / frame_bytes) * frame_bytes;
            let base_ts = self.packets.timestamp(&self.header, self.clock_rate);
            let mut offset = 0usize;
            let mut seq = self.header.sequence_number;
            let mut out = Vec::with_capacity(data.len().div_ceil(max_payload));
            while offset < data.len() {
                let end = (offset + max_payload).min(data.len());
                let chunk = data.slice(offset..end);
                let ticks = (offset / frame_bytes) as u32;
                let mut hdr = self.header.clone();
                hdr.sequence_number = seq;
                hdr.timestamp = base_ts.wrapping_add(ticks);
                // RFC 3551 §4.1: marker bit signals start of a talkspurt.
                hdr.marker = self.first_packet;
                self.first_packet = false;
                out.push(RtpTrivialPacket::new(hdr, chunk));
                seq = seq.wrapping_add(1);
                offset = end;
            }
            self.header.timestamp = base_ts;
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
            for f in frames {
                self.split_frame(f)?;
            }
            Ok(())
        }

        fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
            Ok(self.packets.build())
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
