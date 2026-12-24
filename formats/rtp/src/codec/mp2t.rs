//! RFC 2250 `MP2T` (static payload type 33, 90 kHz clock) RTP payload syntax and packetizer.

use mpegts_formats::{MpegTsFormatError, TS_PACKET_LEN, TsPacket};
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireCodecError, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    header::RtpHeader,
    packet::RtpTrivialPacket,
};

/// RFC 3551 Table 5 static RTP payload type for MPEG-2 Transport Streams.
pub const MP2T_STATIC_PT: u8 = 33;
/// RFC 2250 §2 normative RTP timestamp clock rate (Hz).
pub const MP2T_CLOCK_RATE: u32 = 90_000;
/// Standard MTU-safe packetization (`7 * 188 = 1316` bytes).
pub const DEFAULT_TS_PACKETS_PER_RTP: usize = 7;

/// Integral sequence of 188-byte MPEG-2 TS packets carried in an RFC 2250 `MP2T` RTP payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rtp_mp2t_payload")]
#[wire_scope(packet)]
pub struct Mp2tPayload {
    pub packets: Vec<TsPacket>,
}

impl Mp2tPayload {
    pub fn try_new(packets: Vec<TsPacket>) -> RtpResult<Self> {
        if packets.is_empty() {
            return Err(RtpError::EmptyPayload);
        }
        Ok(Self { packets })
    }

    pub fn encoded_len(&self) -> usize {
        self.packets.len() * TS_PACKET_LEN
    }

    /// Parse raw RTP payload bytes as an integral number of 188-byte TS packets.
    pub fn parse(bytes: Bytes) -> RtpResult<Self> {
        Self::decode_exact(bytes)
    }
}

fn map_ts_err(err: MpegTsFormatError) -> RtpError {
    match err {
        MpegTsFormatError::Wire(wire) => RtpError::Wire(wire),
        other => RtpError::PayloadField {
            field: "mp2t_packet",
            value: if other.is_sync_loss() { 0 } else { 1 },
            min: 0x47,
            max: 0x47,
            origin: yams_diagnostics::SourceLocation::caller(),
        },
    }
}

impl WireInspect for Mp2tPayload {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let remaining = c.remaining();
        if remaining == 0 {
            return Err(RtpError::EmptyPayload);
        }
        if !remaining.is_multiple_of(TS_PACKET_LEN) {
            return Err(RtpError::PayloadField {
                field: "mp2t_payload_len",
                value: remaining,
                min: TS_PACKET_LEN,
                max: (remaining / TS_PACKET_LEN) * TS_PACKET_LEN,
                origin: yams_diagnostics::SourceLocation::caller(),
            });
        }
        let count = remaining / TS_PACKET_LEN;
        let mut packets = Vec::with_capacity(count);
        for idx in 0..count {
            let pkt = c
                .scope_indexed(Self::F.packet, idx as u32, TsPacket::decode_wire)
                .map_err(map_ts_err)?;
            packets.push(pkt);
        }
        Ok(Self { packets })
    }
}

impl WireDecode for Mp2tPayload {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Mp2tPayload {
    type Error = RtpError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.packets.is_empty() {
            return Err(RtpError::EmptyPayload);
        }
        w.transaction(|w| -> RtpResult<()> {
            for pkt in &self.packets {
                pkt.encode(w).map_err(|err| match err {
                    MpegTsFormatError::Wire(wire) => RtpError::Wire(wire),
                    _ => RtpError::Wire(WireCodecError::InvalidData("invalid TS packet")),
                })?;
            }
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

/// Packetizer grouping raw 188-byte MPEG-2 TS packets into RFC 2250 `MP2T` RTP packets.
#[derive(Debug, Clone)]
pub struct RtpMp2tPacketizer {
    payload_type: u8,
    ssrc: u32,
    sequence_number: u16,
    max_ts_packets_per_rtp: usize,
    pending: BytesMut,
}

impl RtpMp2tPacketizer {
    pub fn try_new(
        payload_type: u8,
        ssrc: u32,
        initial_sequence_number: u16,
        max_ts_packets_per_rtp: usize,
    ) -> RtpResult<Self> {
        if payload_type > 127 {
            return Err(RtpError::InvalidPayloadType(payload_type));
        }
        if max_ts_packets_per_rtp == 0 {
            return Err(RtpError::MTUTooSmall(0));
        }
        Ok(Self {
            payload_type,
            ssrc,
            sequence_number: initial_sequence_number,
            max_ts_packets_per_rtp,
            pending: BytesMut::with_capacity(max_ts_packets_per_rtp * TS_PACKET_LEN),
        })
    }

    pub fn push_ts_bytes(
        &mut self,
        ts_bytes: &[u8],
        rtp_timestamp_90khz: u32,
        out: &mut Vec<RtpTrivialPacket>,
    ) -> RtpResult<()> {
        if !ts_bytes.len().is_multiple_of(TS_PACKET_LEN) {
            return Err(RtpError::PayloadField {
                field: "mp2t_bytes",
                value: ts_bytes.len(),
                min: TS_PACKET_LEN,
                max: (ts_bytes.len() / TS_PACKET_LEN) * TS_PACKET_LEN,
                origin: yams_diagnostics::SourceLocation::caller(),
            });
        }
        let max_bytes = self.max_ts_packets_per_rtp * TS_PACKET_LEN;
        let mut offset = 0usize;
        while offset < ts_bytes.len() {
            let room = max_bytes - self.pending.len();
            let take = (ts_bytes.len() - offset).min(room);
            self.pending
                .extend_from_slice(&ts_bytes[offset..offset + take]);
            offset += take;
            if self.pending.len() == max_bytes {
                self.flush_inner(rtp_timestamp_90khz, out)?;
            }
        }
        Ok(())
    }

    pub fn flush(
        &mut self,
        rtp_timestamp_90khz: u32,
        out: &mut Vec<RtpTrivialPacket>,
    ) -> RtpResult<()> {
        if !self.pending.is_empty() {
            self.flush_inner(rtp_timestamp_90khz, out)?;
        }
        Ok(())
    }

    fn flush_inner(
        &mut self,
        rtp_timestamp_90khz: u32,
        out: &mut Vec<RtpTrivialPacket>,
    ) -> RtpResult<()> {
        let payload = self.pending.split().freeze();
        let mut header = RtpHeader::default();
        header.set_payload_type(crate::header::PayloadType::try_from(self.payload_type)?);
        header.sequence_number = self.sequence_number;
        header.timestamp = rtp_timestamp_90khz;
        header.ssrc = self.ssrc;
        self.sequence_number = self.sequence_number.wrapping_add(1);
        out.push(RtpTrivialPacket::new(header, payload).with_padding(0));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpegts_formats::Pid;
    use wire_codec::NodeStatus;

    #[test]
    fn mp2t_payload_inspects_integral_packets_and_rejects_partial() {
        let mut raw = BytesMut::new();
        for cc in 0..3u8 {
            let pkt = TsPacket::null_packet(cc);
            pkt.encode(&mut ByteWriter::new(&mut raw)).unwrap();
        }
        let report = Mp2tPayload::inspect_bytes(raw.freeze());
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.packets.len(), 3);
        assert_eq!(parsed.packets[2].pid, Pid::NULL);
        assert_eq!(report.tree.root().unwrap().status, NodeStatus::Ok);
        assert_eq!(
            report
                .tree
                .find_by_path("packet[1].header.header_bits.continuity_counter")
                .unwrap()
                .span
                .start
                .to_wire_bits(),
            (TS_PACKET_LEN as u64) * 8 + 28
        );

        let bad = Bytes::from(vec![0x47; TS_PACKET_LEN + 10]);
        assert!(Mp2tPayload::parse(bad).is_err());
    }

    #[test]
    fn packetizer_groups_seven_ts_packets_per_rtp() {
        let mut ts = BytesMut::new();
        for cc in 0..10u8 {
            TsPacket::null_packet(cc)
                .encode(&mut ByteWriter::new(&mut ts))
                .unwrap();
        }
        let mut pktz = RtpMp2tPacketizer::try_new(
            MP2T_STATIC_PT,
            0x1122_3344,
            100,
            DEFAULT_TS_PACKETS_PER_RTP,
        )
        .unwrap();
        let mut packets = Vec::new();
        pktz.push_ts_bytes(&ts, 90_000, &mut packets).unwrap();
        pktz.flush(90_000, &mut packets).unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].header.payload_type(), MP2T_STATIC_PT);
        assert_eq!(packets[0].header.sequence_number, 100);
        assert_eq!(packets[0].payload.len(), 7 * TS_PACKET_LEN);
        assert_eq!(packets[1].header.sequence_number, 101);
        assert_eq!(packets[1].payload.len(), 3 * TS_PACKET_LEN);
    }
}
