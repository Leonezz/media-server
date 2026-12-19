use tokio_util::bytes::{Bytes, BytesMut};
use utils::random::{random_u16, random_u32};
use wire_codec::WireEncode;

use super::{Ac3FrameType, Ac3Payload, FramedAudio, MpaPayload};
use crate::{
    errors::{RtpError, RtpResult},
    header::{PayloadType, RtpHeader, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        packetizer::{
            FramePackets, RtpPacketizerAudioItem, RtpPacketizerItem, RtpTrivialPacketPacketizer,
        },
    },
};

pub struct FramedAudioPacketizer {
    format: FramedAudio,
    mtu: usize,
    clock_rate: u64,
    header: RtpHeader,
    packets: FramePackets,
    first: bool,
}

impl FramedAudioPacketizer {
    pub fn try_new(
        format: FramedAudio,
        mtu: usize,
        ssrc: u32,
        pt: PayloadType,
        clock_rate: u64,
    ) -> RtpResult<Self> {
        if !format.accepts_clock_rate(clock_rate) {
            return Err(RtpError::InvalidAudioClock {
                codec: format.name(),
                clock_rate,
            });
        }
        let value = Self {
            format,
            mtu,
            clock_rate,
            header: RtpHeaderBuilder::new(pt)
                .ssrc(ssrc)
                .timestamp(random_u32())
                .sequence_number(random_u16())
                .build(),
            packets: FramePackets::default(),
            first: true,
        };
        value.capacity()?;
        Ok(value)
    }

    fn capacity(&self) -> RtpResult<usize> {
        let overhead = match self.format {
            FramedAudio::Mpa => 4,
            FramedAudio::Ac3 => 2,
        };
        let room = (self.mtu.min(u16::MAX as usize) & !3)
            .saturating_sub(self.header.encoded_len() + overhead);
        if room == 0 {
            return Err(RtpError::MTUTooSmall(self.mtu));
        }
        Ok(room)
    }

    /// Frames in one aggregate share the first timestamp. If they cannot be
    /// sent together, the caller must submit individual timestamped frames.
    fn prepare(&self, mut frames: Vec<Bytes>) -> RtpResult<Vec<RtpTrivialPacket>> {
        let capacity = self.capacity()?;
        let count = u8::try_from(frames.len())
            .map_err(|_| RtpError::payload_field("audio.frames", frames.len(), 1, 255))?;
        if count == 0 || frames.iter().any(Bytes::is_empty) {
            return Err(RtpError::EmptyPayload);
        }
        let limit = self.format.max_frame_bytes();
        if let Some(oversize) = frames.iter().find(|f| f.len() > limit) {
            return Err(RtpError::payload_field(
                "audio.frame_bytes",
                oversize.len(),
                1,
                limit,
            ));
        }
        let data = if count == 1 {
            frames.remove(0)
        } else {
            let bytes = frames.iter().map(Bytes::len).sum::<usize>();
            if bytes > capacity {
                return Err(RtpError::MTUTooSmall(self.mtu));
            }
            let mut data = BytesMut::with_capacity(bytes);
            for frame in frames {
                data.extend_from_slice(&frame);
            }
            data.freeze()
        };
        let total = data.len().div_ceil(capacity);
        if self.format == FramedAudio::Ac3 && total > 255 {
            return Err(RtpError::payload_field("ac3.nf", total, 2, 255));
        }
        let timestamp = self.packets.timestamp(&self.header, self.clock_rate);
        let mut output = Vec::with_capacity(total);
        for index in 0..total {
            let start = index * capacity;
            let part = data.slice(start..(start + capacity).min(data.len()));
            let mut header = self.header.clone();
            header.timestamp = timestamp;
            header.sequence_number = header.sequence_number.wrapping_add(index as u16);
            let payload = match self.format {
                FramedAudio::Mpa => {
                    // RFC 2250 §3.3 marks the start of a talkspurt, never the end of a fragment.
                    header.marker = self.first && index == 0;
                    MpaPayload {
                        frag_offset: start as u16,
                        data: part,
                    }
                    .encode_to_bytes()?
                }
                FramedAudio::Ac3 => {
                    header.marker = index + 1 == total;
                    let ft = if total == 1 {
                        Ac3FrameType::Complete
                    } else if index == 0 {
                        Ac3FrameType::initial(data.len(), part.len())
                    } else {
                        Ac3FrameType::Continuation
                    };
                    Ac3Payload {
                        ft,
                        nf: if total == 1 { count } else { total as u8 },
                        data: part,
                    }
                    .encode_to_bytes()?
                }
            };
            output.push(RtpTrivialPacket::new(header, payload));
        }
        Ok(output)
    }
}

impl RtpTrivialPacketPacketizer for FramedAudioPacketizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        self.header = header;
    }
    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        self.packets.timestamp_ns = timestamp;
    }
    fn get_rtp_clockrate(&self) -> u64 {
        self.clock_rate
    }
    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> RtpResult<()> {
        let frames = match (self.format, item) {
            (FramedAudio::Mpa, RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Mpa(frames)))
            | (FramedAudio::Ac3, RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Ac3(frames))) => {
                frames
            }
            _ => {
                return Err(RtpError::WrongPacketizer {
                    expected: self.format.name(),
                });
            }
        };
        let packets = self.prepare(frames)?;
        self.packets.commit(&mut self.header, packets);
        self.first = false;
        Ok(())
    }

    fn build(&mut self) -> RtpResult<Vec<RtpTrivialPacket>> {
        Ok(self.packets.build())
    }
}
