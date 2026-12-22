//! RFC 7587 RTP Payload Format for the Opus Speech and Audio Codec.

pub mod parameters;

use codec_opus::{errors::OpusCodecResult, packet::OpusPacketSummary};
use tokio_util::bytes::Bytes;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::RtpError,
    header::{PayloadType, RtpHeader, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        packetizer::{
            FramePackets, RtpPacketizerAudioItem, RtpPacketizerItem, RtpTrivialPacketPacketizer,
        },
        sequencer::{
            RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer, RtpTrivialSequencer,
            drain_ordered,
        },
    },
    payload_types::rtp_payload_type::OPUS_AUDIO,
};

pub use parameters::{OpusBitrateBps, OpusPtimeMs, OpusSampleRateHint, RtpOpusFmtp};

pub const OPUS_RTP_CLOCK_RATE: u64 = 48_000;
#[derive(Debug, Clone)]
pub struct RtpOpusBufferItem {
    pub rtp_header: RtpHeader,
    pub payload: Bytes,
}

impl RtpOpusBufferItem {
    /// Inspect the RFC 6716 TOC & packet framing header of this Opus RTP payload in O(1).
    pub fn inspect_packet(&self) -> OpusCodecResult<OpusPacketSummary> {
        OpusPacketSummary::inspect(&self.payload)
    }
}

#[derive(Debug, Clone)]
pub struct RtpOpusPacketizer {
    header: RtpHeader,
    packets: FramePackets,
}

impl RtpOpusPacketizer {
    pub fn new(header: RtpHeader) -> Self {
        Self {
            header,
            packets: FramePackets::default(),
        }
    }

    pub fn with_ssrc_and_payload_type(ssrc: u32, payload_type: PayloadType) -> Self {
        let header = RtpHeaderBuilder::new(payload_type)
            .sequence_number(utils::random::random_u16())
            .timestamp(utils::random::random_u32())
            .ssrc(ssrc)
            .build();
        Self::new(header)
    }

    pub fn with_ssrc(ssrc: u32) -> Self {
        Self::with_ssrc_and_payload_type(
            ssrc,
            OPUS_AUDIO.try_into().expect("static RTP payload type"),
        )
    }
}

impl RtpTrivialPacketPacketizer for RtpOpusPacketizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        self.header = header;
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        self.packets.timestamp_ns = timestamp;
    }

    fn get_rtp_clockrate(&self) -> u64 {
        OPUS_RTP_CLOCK_RATE
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError> {
        let frames = match item {
            RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Opus(opus)) => opus.frames,
            _ => return Err(RtpError::WrongPacketizer { expected: "opus" }),
        };

        let mut rtp_ts = self.packets.timestamp(&self.header, OPUS_RTP_CLOCK_RATE);

        let mut packets = Vec::with_capacity(frames.len());
        let mut sequence = self.header.sequence_number;
        for (frame_index, frame) in frames.into_iter().enumerate() {
            // RFC 7587 §4.2 uses the decoded 48 kHz sample count for each packet.
            let samples_48k = OpusPacketSummary::inspect(&frame)
                .ctx(RtpError::OpusPacketizationFailed, |error| {
                    frame!("rtp.opus_packetize", frame_index, bytes = frame.len())
                        .with_reason(error.diagnostic())
                })?
                .total_samples_48k();
            let mut header = self.header.clone();
            header.timestamp = rtp_ts;
            header.marker = false;
            header.sequence_number = sequence;
            packets.push(RtpTrivialPacket::new(header, frame));
            sequence = sequence.wrapping_add(1);
            rtp_ts = rtp_ts.wrapping_add(samples_48k);
        }
        self.packets.commit(&mut self.header, packets);
        Ok(())
    }

    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        Ok(self.packets.build())
    }
}

pub struct RtpOpusSequencer {
    inner: RtpTrivialSequencer,
    ready: Vec<RtpBufferItem>,
}

impl RtpOpusSequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        Self {
            inner: RtpTrivialSequencer::new(capacity, initial_buffer_packets),
            ready: Vec::new(),
        }
    }

    pub fn new_passthru() -> Self {
        Self {
            inner: RtpTrivialSequencer::new_passthru(),
            ready: Vec::new(),
        }
    }
}

impl RtpBufferedSequencer for RtpOpusSequencer {
    fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        let queued = self.inner.enqueue(packet);
        let drained = drain_ordered(self.inner.try_dump(), |packet| {
            if packet.payload.is_empty() {
                // Padding-only probes do not carry a TOC.
                return Ok(());
            }
            let item = RtpOpusBufferItem {
                rtp_header: packet.header,
                payload: packet.payload,
            };
            item.inspect_packet()
                .ctx(RtpError::OpusSequenceFailed, |error| {
                    frame!(
                        "rtp.opus_frame",
                        sequence = item.rtp_header.sequence_number,
                        bytes = item.payload.len()
                    )
                    .with_reason(error.diagnostic())
                })?;
            self.ready
                .push(RtpBufferItem::Audio(RtpBufferAudioItem::Opus(item)));
            Ok(())
        });
        queued.and(drained)
    }

    fn try_dump(&mut self) -> Vec<RtpBufferItem> {
        std::mem::take(&mut self.ready)
    }
}

#[cfg(test)]
mod tests {
    use codec_common::audio::{ChannelLayout, OpusConfig};

    use super::*;
    use crate::{header::RtpHeaderBuilder, packet::packetizer::RtpTrivialPacketizerOpusItem};

    #[test]
    fn invalid_toc_keeps_its_source_and_does_not_discard_later_packets() {
        use codec_opus::errors::OpusCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let mut seq = RtpOpusSequencer::new(16, 2);
        let packet = |sequence, payload| {
            let header = RtpHeaderBuilder::new(Default::default())
                .sequence_number(sequence)
                .timestamp(u32::from(sequence))
                .build();
            RtpTrivialPacket::new(header, Bytes::from_static(payload))
        };
        seq.enqueue(packet(5, &[0x03])).unwrap();
        let error = seq.enqueue(packet(6, &[0xfc, 1])).unwrap_err();
        assert!(matches!(error, RtpError::OpusSequenceFailed(_)));
        assert!(matches!(
            find_source::<OpusCodecError>(&error),
            Some(OpusCodecError::Wire(
                wire_codec::WireCodecError::UnexpectedEof {
                    needed: 1,
                    remaining: 0,
                    ..
                }
            ))
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.unexpected_eof");
        assert!(report.to_string().contains("sequence=5"));
        seq.enqueue(packet(7, &[])).unwrap();
        let ready = seq.try_dump();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].get_sequence_number(), 6);
    }

    #[test]
    fn test_opus_packetize_multi_frame_timestamp_advancement_and_sequence_roundtrip() {
        let header = RtpHeaderBuilder::new(111u8.try_into().unwrap())
            .sequence_number(10)
            .timestamp(1000)
            .ssrc(0x5566_7788)
            .build();

        let mut packetizer = RtpOpusPacketizer::new(header);
        let mut sequencer = RtpOpusSequencer::new(32, 1);

        // Two packets in a single batch:
        // - Packet 0: 0xF4 (`config=30` Fullband CELT 10ms = 480 samples, stereo, Code 0)
        // - Packet 1: 0xFC (`config=31` Fullband CELT 20ms = 960 samples, stereo, Code 0)
        packetizer.set_frame_timestamp_ns(100);
        packetizer
            .packetize(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Opus(
                RtpTrivialPacketizerOpusItem {
                    frames: vec![
                        Bytes::from_static(&[0xF4, 0x01, 0x02]),
                        Bytes::from_static(&[0xFC, 0x03, 0x04]),
                    ],
                },
            )))
            .unwrap();

        let packets = packetizer.build().unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].header.sequence_number, 10);
        assert_eq!(packets[0].header.timestamp, 1000);
        assert_eq!(packets[1].header.sequence_number, 11);
        // Advanced by exact 10ms = 480 ticks from packet 0's RFC 6716 TOC!
        assert_eq!(packets[1].header.timestamp, 1480);

        for pkt in packets {
            sequencer.enqueue(pkt).unwrap();
        }
        let items = sequencer.try_dump();
        assert_eq!(items.len(), 2);
        let RtpBufferItem::Audio(RtpBufferAudioItem::Opus(ref first)) = items[0] else {
            panic!("expected opus item");
        };
        assert_eq!(first.inspect_packet().unwrap().total_samples_48k(), 480);
    }

    #[test]
    fn test_rfc7587_opus_fmtp_parse_display_and_config_conversion() {
        let parsed: RtpOpusFmtp =
            "minptime=10;useinbandfec=1;usedtx=1;stereo=1;sprop-stereo=1;maxplaybackrate=16000;maxaveragebitrate=64000;x-custom=foo"
                .parse()
                .unwrap();
        assert_eq!(parsed.minptime, Some(OpusPtimeMs::MS_10));
        assert_eq!(parsed.useinbandfec, Some(true));
        assert_eq!(parsed.usedtx, Some(true));
        assert_eq!(parsed.stereo, Some(true));
        assert_eq!(parsed.sprop_stereo, Some(true));
        assert_eq!(parsed.maxplaybackrate, Some(OpusSampleRateHint::WB));
        assert_eq!(
            parsed.maxplaybackrate.unwrap().effective_bandwidth(),
            codec_opus::toc::OpusBandwidth::Wideband
        );
        assert_eq!(
            parsed.maxaveragebitrate,
            Some(OpusBitrateBps::try_new(64_000).unwrap())
        );

        let cfg = parsed.to_opus_config();
        assert_eq!(cfg.channels, ChannelLayout::Stereo);
        assert!(cfg.inband_fec);
        assert!(cfg.dtx);

        let roundtrip: RtpOpusFmtp = parsed.to_string().parse().unwrap();
        assert_eq!(roundtrip, parsed);

        let mono_cfg = OpusConfig {
            channels: ChannelLayout::Mono,
            inband_fec: false,
            dtx: false,
            ..Default::default()
        };
        let mono_fmtp = RtpOpusFmtp::from(&mono_cfg);
        assert_eq!(mono_fmtp.to_string(), "minptime=10;useinbandfec=0");

        // Reject out-of-range bitrate, ptime, sample rate & non-binary flag
        assert!("maxaveragebitrate=999999".parse::<RtpOpusFmtp>().is_err());
        assert!("minptime=2".parse::<RtpOpusFmtp>().is_err());
        assert!("maxptime=121".parse::<RtpOpusFmtp>().is_err());
        assert!("maxplaybackrate=4000".parse::<RtpOpusFmtp>().is_err());
        assert!("useinbandfec=2".parse::<RtpOpusFmtp>().is_err());
    }
}
