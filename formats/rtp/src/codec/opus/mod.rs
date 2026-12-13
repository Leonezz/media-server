//! RFC 7587 RTP Payload Format for the Opus Speech and Audio Codec.

pub mod parameters;

use codec_opus::packet::OpusPacketSummary;
use tokio_util::bytes::Bytes;

use crate::{
    errors::RtpError,
    header::{PayloadType, RtpHeader, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        packetizer::{
            RtpPacketizerAudioItem, RtpPacketizerItem, RtpTrivialPacketPacketizer,
            rtp_timestamp_from_pts_ns,
        },
        sequencer::{RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer, RtpTrivialSequencer},
    },
    payload_types::rtp_payload_type::OPUS_AUDIO,
};

pub use parameters::{OpusBitrateBps, OpusPtimeMs, OpusSampleRateHint, RtpOpusFmtp};

pub const OPUS_RTP_CLOCK_RATE: u64 = 48_000;
/// Default 20 ms frame duration (`960` samples @ 48 kHz) used when packetizing non-RFC6716 test payloads.
const DEFAULT_OPUS_PACKET_SAMPLES_48K: u32 = 960;

#[derive(Debug, Clone)]
pub struct RtpOpusBufferItem {
    pub rtp_header: RtpHeader,
    pub payload: Bytes,
}

impl RtpOpusBufferItem {
    /// Inspect the RFC 6716 TOC & packet framing header of this Opus RTP payload in O(1).
    pub fn inspect_packet(&self) -> Option<OpusPacketSummary> {
        OpusPacketSummary::inspect(&self.payload).ok()
    }
}

#[derive(Debug, Clone)]
pub struct RtpOpusPacketizer {
    header: RtpHeader,
    origin_ns: Option<u64>,
    base_rtp_ts: u32,
    frame_timestamp_ns: u64,
    pending_packets: Vec<RtpTrivialPacket>,
}

impl RtpOpusPacketizer {
    pub fn new(header: RtpHeader) -> Self {
        let base_rtp_ts = header.timestamp;
        Self {
            header,
            origin_ns: None,
            base_rtp_ts,
            frame_timestamp_ns: 0,
            pending_packets: Vec::new(),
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
        self.base_rtp_ts = header.timestamp;
        self.header = header;
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        if self.origin_ns.is_none() {
            self.origin_ns = Some(timestamp);
        }
        self.frame_timestamp_ns = timestamp;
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
            other => {
                return Err(RtpError::OpusPacketizationFailed(format!(
                    "expected opus audio item, got {:?}",
                    other
                )));
            }
        };

        let base_wc = self.origin_ns.unwrap_or(self.frame_timestamp_ns);
        let mut rtp_ts = rtp_timestamp_from_pts_ns(
            self.frame_timestamp_ns,
            base_wc,
            self.base_rtp_ts as u64,
            OPUS_RTP_CLOCK_RATE,
        );

        for frame in frames {
            if frame.is_empty() {
                continue;
            }
            // RFC 7587 §4.2: advance RTP timestamp by each packet's 48 kHz decoded sample count
            // when multiple Opus packets are queued in a single batch.
            let samples_48k = OpusPacketSummary::inspect(&frame)
                .map_or(DEFAULT_OPUS_PACKET_SAMPLES_48K, |s| s.total_samples_48k());
            let mut hdr = self.header.clone();
            hdr.timestamp = rtp_ts;
            hdr.marker = false;
            self.header.sequence_number = self.header.sequence_number.wrapping_add(1);
            self.pending_packets.push(RtpTrivialPacket::new(hdr, frame));
            rtp_ts = rtp_ts.wrapping_add(samples_48k);
        }
        Ok(())
    }

    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        Ok(std::mem::take(&mut self.pending_packets))
    }
}

pub struct RtpOpusSequencer {
    inner: RtpTrivialSequencer,
}

impl RtpOpusSequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        Self {
            inner: RtpTrivialSequencer::new(capacity, initial_buffer_packets),
        }
    }

    pub fn new_passthru() -> Self {
        Self {
            inner: RtpTrivialSequencer::new_passthru(),
        }
    }
}

impl RtpBufferedSequencer for RtpOpusSequencer {
    fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        self.inner.enqueue(packet)
    }

    fn try_dump(&mut self) -> Vec<RtpBufferItem> {
        self.inner
            .try_dump()
            .into_iter()
            .map(|pkt| {
                RtpBufferItem::Audio(RtpBufferAudioItem::Opus(RtpOpusBufferItem {
                    rtp_header: pkt.header,
                    payload: pkt.payload,
                }))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use codec_common::audio::{ChannelLayout, OpusConfig};

    use super::*;
    use crate::{header::RtpHeaderBuilder, packet::packetizer::RtpTrivialPacketizerOpusItem};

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
