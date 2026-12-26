//! Multiplexed TURN protocol message (`STUN` | `ChannelData`) implementing a single
//! [`WireDecode`] + [`WireEncode`] shared across UDP datagrams and TCP/TLS streams (RFC 8656 §12.5).

use std::fmt;

use bytes::{Buf, Bytes, BytesMut};
use stun_formats::attributes::padded_len;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
#[cfg(any(test, feature = "framed"))]
use wire_codec::FramedWireCodec;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireFrame,
    WireInspect, WireSchema,
};

use crate::{
    channel_data::{
        ChannelData, TURN_CHANNEL_DATA_FIRST_BYTE_MAX, TURN_CHANNEL_DATA_FIRST_BYTE_MIN,
        TURN_CHANNEL_DATA_HEADER_LEN,
    },
    errors::{TurnMessageError, TurnMessageResult},
};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "turn_message", spec = media_standards::RFC8656)]
#[wire_scope(stun, spec = media_standards::RFC8489, syntax = "5", doc = "STUN-formatted TURN control or data message selected when the first byte is in 0x00-0x03 (leading bits 00).")]
#[wire_scope(
    channel_data,
    syntax = "12.4",
    doc = "TURN ChannelData frame selected when the first byte is in 0x40-0x4F (channel numbers 0x4000-0x4FFF)."
)]
pub enum Message {
    Stun(stun_formats::message::Message),
    ChannelData(ChannelData),
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelData(data) => write!(f, "{}", data),
            Self::Stun(stun) => write!(f, "{}", stun),
        }
    }
}

impl From<stun_formats::message::Message> for Message {
    fn from(value: stun_formats::message::Message) -> Self {
        Self::Stun(value)
    }
}

impl From<ChannelData> for Message {
    fn from(value: ChannelData) -> Self {
        Self::ChannelData(value)
    }
}

impl Message {
    /// Decode a single UDP datagram (or pre-framed packet) without copying the input slice.
    pub fn decode(raw: &[u8]) -> TurnMessageResult<Self> {
        Self::decode_exact(raw)
    }

    /// Encode a single UDP datagram (unpadded `ChannelData` per RFC 8656 §12.5).
    pub fn encode(&self) -> TurnMessageResult<Bytes> {
        self.encode_to_bytes()
    }
}

impl WireInspect for Message {
    type Error = TurnMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let mut first = [0u8; 1];
        if c.peek_up_to(&mut first) == 0 {
            return Err(TurnMessageError::Wire(
                wire_codec::WireCodecError::eof_bytes(1, 0),
            ));
        }
        let f = &Self::F;
        match first[0] {
            0..=3 => Ok(Self::Stun(c.scope(f.stun, |sc| {
                stun_formats::message::Message::decode_wire(sc).map_err(TurnMessageError::from)
            })?)),
            TURN_CHANNEL_DATA_FIRST_BYTE_MIN..=TURN_CHANNEL_DATA_FIRST_BYTE_MAX => Ok(
                Self::ChannelData(c.scope(f.channel_data, ChannelData::decode_wire)?),
            ),
            other => Err(TurnMessageError::UnknownFirstByte(other)),
        }
    }
}

impl WireDecode for Message {
    type Error = TurnMessageError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Message {
    type Error = TurnMessageError;

    fn encoded_size_hint(&self) -> usize {
        match self {
            Self::Stun(stun) => stun.encoded_size_hint(),
            Self::ChannelData(channel_data) => channel_data.encoded_size_hint(),
        }
    }

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Stun(stun) => {
                WireEncode::encode(stun, writer)?;
                Ok(())
            }
            Self::ChannelData(channel_data) => WireEncode::encode(channel_data, writer),
        }
    }
}

impl WireFrame for Message {
    /// Inspect stream bytes without mutating `src`.
    ///
    /// Per RFC 8656 §12.5, over stream transports (TCP/TLS) `ChannelData` frames are padded to a
    /// multiple of 4 bytes so the next multiplexed STUN or `ChannelData` header stays 4-byte aligned.
    fn peek_frame_len(src: &[u8]) -> Result<Option<usize>, Self::Error> {
        let Some(&first_byte) = src.first() else {
            return Ok(None);
        };
        match first_byte {
            0..=3 => Ok(stun_formats::header::MessageHeader::peek_total_len(src)?),
            TURN_CHANNEL_DATA_FIRST_BYTE_MIN..=TURN_CHANNEL_DATA_FIRST_BYTE_MAX => {
                if src.len() < TURN_CHANNEL_DATA_HEADER_LEN {
                    return Ok(None);
                }
                let len = u16::from_be_bytes([src[2], src[3]]) as usize;
                Ok(Some(TURN_CHANNEL_DATA_HEADER_LEN + padded_len(len)))
            }
            _ => Err(TurnMessageError::UnknownFirstByte(first_byte)),
        }
    }
}

/// Stream framing codec for TURN over TCP/TLS (RFC 8656 §12.5), reusing the single [`WireDecode`]
/// and [`WireEncode`] implementation on [`Message`] while handling 4-byte stream padding.
#[derive(Debug, Default, Clone, Copy)]
pub struct MessageFramed;

impl MessageFramed {
    pub fn encode_frame(&self, item: &Message, dst: &mut BytesMut) -> TurnMessageResult<()> {
        let is_channel_data = matches!(item, Message::ChannelData(_));
        let hint = item.encoded_size_hint();
        if hint > 0 {
            dst.reserve(if is_channel_data {
                padded_len(hint)
            } else {
                hint
            });
        }
        let mut writer = ByteWriter::new(dst);
        let start = writer.len();
        WireEncode::encode(item, &mut writer)?;
        if is_channel_data {
            writer.pad_since(start, 4);
        }
        Ok(())
    }
}

#[cfg(feature = "framed")]
impl Encoder<Message> for MessageFramed {
    type Error = TurnMessageError;
    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.encode_frame(&item, dst)
    }
}

#[cfg(feature = "framed")]
impl Decoder for MessageFramed {
    type Error = TurnMessageError;
    type Item = Message;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        FramedWireCodec::<Message>::new().decode(src)
    }
}

#[cfg(test)]
mod tests {
    use stun_formats::{attributes::rfc8489::Software, header::TransactionId};

    use super::*;

    #[test]
    fn test_single_impl_udp_and_tcp_byte_by_byte_framing() {
        use stun_formats::{
            builder::Signing, message::Message as StunMessage, methods::StunMethod,
        };
        let stun_msg = Message::Stun(
            StunMessage::request(StunMethod::BINDING, TransactionId::new([0x11; 12]))
                .attr(&Software("yams-wire".to_string()))
                .unwrap()
                .finish(Signing::fingerprint())
                .unwrap(),
        );
        // Odd 5-byte payload: unpadded 9 bytes on UDP, 12 bytes (3 zero pad bytes) on TCP!
        let cd_odd = Message::ChannelData(ChannelData::new(0x4001, vec![1, 2, 3, 4, 5]));

        // 1. UDP datagram roundtrip (unpadded ChannelData)
        let udp_cd = cd_odd.encode().unwrap();
        assert_eq!(udp_cd.len(), 4 + 5);
        assert_eq!(Message::decode(&udp_cd).unwrap(), cd_odd);

        let udp_stun = stun_msg.encode().unwrap();
        assert_eq!(Message::decode(&udp_stun).unwrap(), stun_msg);

        // 2. TCP stream framing with multiplexed STUN + odd ChannelData + STUN fed 1 byte at a time
        let encoder = MessageFramed;
        let mut tcp_wire = BytesMut::new();
        encoder.encode_frame(&stun_msg, &mut tcp_wire).unwrap();
        let after_first = tcp_wire.len();
        encoder.encode_frame(&cd_odd, &mut tcp_wire).unwrap();
        assert_eq!(
            tcp_wire.len() - after_first,
            12,
            "TCP ChannelData must be 4-byte padded"
        );
        encoder.encode_frame(&stun_msg, &mut tcp_wire).unwrap();

        let decoder = FramedWireCodec::<Message>::new();
        let mut recv_buf = BytesMut::new();
        let mut decoded = Vec::new();
        for &byte in tcp_wire.iter() {
            recv_buf.extend_from_slice(&[byte]);
            while let Some(frame) = decoder.decode_frame(&mut recv_buf).unwrap() {
                decoded.push(frame);
            }
        }
        assert!(recv_buf.is_empty());
        assert_eq!(decoded, vec![stun_msg.clone(), cd_odd, stun_msg]);
    }
}
