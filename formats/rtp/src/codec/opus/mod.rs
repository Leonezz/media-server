//! RFC 7587 RTP Payload Format for the Opus Speech and Audio Codec.

use tokio_util::bytes::Bytes;
use utils::traits::buffer::GenericSequencer;

use crate::{
    errors::RtpError,
    header::RtpHeader,
    packet::{
        RtpTrivialPacket,
        packetizer::{
            RtpPacketizerAudioItem, RtpPacketizerItem, RtpTrivialPacketPacketizer,
            wallclock_to_rtp_timestamp,
        },
        sequencer::{RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer, RtpTrivialSequencer},
    },
};

pub const OPUS_RTP_CLOCK_RATE: u64 = 48_000;

#[derive(Debug, Clone)]
pub struct RtpOpusBufferItem {
    pub rtp_header: RtpHeader,
    pub payload: Bytes,
}

#[derive(Debug, Clone)]
pub struct RtpOpusPacketizer {
    header: RtpHeader,
    base_wallclock_ms: Option<u64>,
    base_rtp_ts: u32,
    frame_timestamp_ms: u64,
    pending_packets: Vec<RtpTrivialPacket>,
}

impl RtpOpusPacketizer {
    pub fn new(header: RtpHeader) -> Self {
        let base_rtp_ts = header.timestamp;
        Self {
            header,
            base_wallclock_ms: None,
            base_rtp_ts,
            frame_timestamp_ms: 0,
            pending_packets: Vec::new(),
        }
    }
}

impl RtpTrivialPacketPacketizer for RtpOpusPacketizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        self.base_rtp_ts = header.timestamp;
        self.header = header;
    }

    fn set_frame_timestamp(&mut self, timestamp: u64) {
        if self.base_wallclock_ms.is_none() {
            self.base_wallclock_ms = Some(timestamp);
        }
        self.frame_timestamp_ms = timestamp;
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

        let base_wc = self.base_wallclock_ms.unwrap_or(self.frame_timestamp_ms);
        let rtp_ts = wallclock_to_rtp_timestamp(
            self.frame_timestamp_ms,
            base_wc,
            self.base_rtp_ts as u64,
            OPUS_RTP_CLOCK_RATE,
        ) as u32;

        for frame in frames {
            if frame.is_empty() {
                continue;
            }
            let mut hdr = self.header.clone();
            hdr.timestamp = rtp_ts;
            hdr.marker = false;
            self.header.sequence_number = self.header.sequence_number.wrapping_add(1);
            self.pending_packets.push(RtpTrivialPacket::new(hdr, frame));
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
    use super::*;
    use crate::{header::RtpHeaderBuilder, packet::packetizer::RtpTrivialPacketizerOpusItem};

    #[test]
    fn test_opus_packetize_and_sequence_roundtrip() {
        let header = RtpHeaderBuilder::new()
            .payload_type(111)
            .sequence_number(10)
            .timestamp(1000)
            .ssrc(0x5566_7788)
            .build();

        let mut packetizer = RtpOpusPacketizer::new(header);
        let mut sequencer = RtpOpusSequencer::new(32, 1);

        packetizer.set_frame_timestamp(100);
        packetizer
            .packetize(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Opus(
                RtpTrivialPacketizerOpusItem {
                    frames: vec![Bytes::from_static(&[0xFC, 0x01, 0x02])],
                },
            )))
            .unwrap();

        packetizer.set_frame_timestamp(120);
        packetizer
            .packetize(RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Opus(
                RtpTrivialPacketizerOpusItem {
                    frames: vec![Bytes::from_static(&[0xFC, 0x03, 0x04])],
                },
            )))
            .unwrap();

        let packets = packetizer.build().unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].header.sequence_number, 10);
        assert_eq!(packets[1].header.sequence_number, 11);
        // 20ms at 48kHz = 960 ticks
        assert_eq!(
            packets[1]
                .header
                .timestamp
                .wrapping_sub(packets[0].header.timestamp),
            960
        );

        for pkt in packets {
            sequencer.enqueue(pkt).unwrap();
        }
        let items = sequencer.try_dump();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].get_sequence_number(), 10);
        assert_eq!(items[1].get_sequence_number(), 11);
    }
}
