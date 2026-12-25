//! SRT control packet CIFs (`ACK`, `NAK`, `DROPREQ`, `PEERERROR`, `HANDSHAKE`, etc.).

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{SrtFormatError, SrtFormatResult},
    handshake::HandshakeCif,
    header::ControlType,
    seq::SeqNumber,
};

pub const MAX_NAK_ENTRIES: usize = 350;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_ack_cif")]
pub struct AckCif {
    pub last_ack_seq: SeqNumber,
    #[wire(unit = "us")]
    pub rtt_us: Option<u32>,
    #[wire(unit = "us")]
    pub rtt_var_us: Option<u32>,
    #[wire(unit = "packets")]
    pub avail_buf_pkts: Option<u32>,
    #[wire(unit = "pps")]
    pub pkt_recv_rate_pps: Option<u32>,
    #[wire(unit = "pps")]
    pub est_link_cap_pps: Option<u32>,
    #[wire(unit = "Bps")]
    pub recv_rate_bps: Option<u32>,
}

impl AckCif {
    pub fn light(last_ack_seq: SeqNumber) -> Self {
        Self {
            last_ack_seq,
            rtt_us: None,
            rtt_var_us: None,
            avail_buf_pkts: None,
            pkt_recv_rate_pps: None,
            est_link_cap_pps: None,
            recv_rate_bps: None,
        }
    }

    pub fn is_light(&self) -> bool {
        self.rtt_us.is_none()
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let last_ack_seq = SeqNumber::from_masked(cursor.u32_be(Self::F.last_ack_seq)?);
        if cursor.remaining() == 0 {
            return Ok(Self::light(last_ack_seq));
        }
        let rtt_us = Some(cursor.u32_be(Self::F.rtt_us)?);
        let rtt_var_us = Some(cursor.u32_be(Self::F.rtt_var_us)?);
        let avail_buf_pkts = Some(cursor.u32_be(Self::F.avail_buf_pkts)?);
        let pkt_recv_rate_pps = Some(cursor.u32_be(Self::F.pkt_recv_rate_pps)?);
        let est_link_cap_pps = Some(cursor.u32_be(Self::F.est_link_cap_pps)?);
        let recv_rate_bps = if cursor.remaining() >= 4 {
            Some(cursor.u32_be(Self::F.recv_rate_bps)?)
        } else {
            None
        };
        Ok(Self {
            last_ack_seq,
            rtt_us,
            rtt_var_us,
            avail_buf_pkts,
            pkt_recv_rate_pps,
            est_link_cap_pps,
            recv_rate_bps,
        })
    }
}

impl WireInspect for AckCif {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for AckCif {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for AckCif {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        writer.write_u32_be(self.last_ack_seq.get());
        if let (Some(rtt), Some(var), Some(avail), Some(rate), Some(cap)) = (
            self.rtt_us,
            self.rtt_var_us,
            self.avail_buf_pkts,
            self.pkt_recv_rate_pps,
            self.est_link_cap_pps,
        ) {
            writer.write_u32_be(rtt);
            writer.write_u32_be(var);
            writer.write_u32_be(avail);
            writer.write_u32_be(rate);
            writer.write_u32_be(cap);
            if let Some(bps) = self.recv_rate_bps {
                writer.write_u32_be(bps);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NakEntry {
    Single(SeqNumber),
    Range { start: SeqNumber, end: SeqNumber },
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_nak_cif")]
#[wire_transient(first_word, hex)]
#[wire_transient(second_word, hex)]
pub struct NakCif {
    pub entries: Vec<NakEntry>,
}

impl NakCif {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let mut entries = Vec::new();
        while cursor.remaining() > 0 {
            if entries.len() >= MAX_NAK_ENTRIES {
                return Err(SrtFormatError::TooManyNakEntries {
                    count: entries.len() + 1,
                    limit: MAX_NAK_ENTRIES,
                });
            }
            let idx = entries.len() as u32;
            let first = cursor.u32_be_indexed(Self::F.first_word, idx)?;
            if (first & 0x8000_0000) != 0 {
                if cursor.remaining() < 4 {
                    return Err(SrtFormatError::IncompleteNakRange);
                }
                let second = cursor.u32_be_indexed(Self::F.second_word, idx)?;
                entries.push(NakEntry::Range {
                    start: SeqNumber::from_masked(first),
                    end: SeqNumber::from_masked(second),
                });
            } else {
                entries.push(NakEntry::Single(SeqNumber::from_masked(first)));
            }
        }
        Ok(Self { entries })
    }
}

impl WireInspect for NakCif {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for NakCif {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for NakCif {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        if self.entries.len() > MAX_NAK_ENTRIES {
            return Err(SrtFormatError::TooManyNakEntries {
                count: self.entries.len(),
                limit: MAX_NAK_ENTRIES,
            });
        }
        for entry in &self.entries {
            match *entry {
                NakEntry::Single(seq) => writer.write_u32_be(seq.get()),
                NakEntry::Range { start, end } => {
                    writer.write_u32_be(0x8000_0000 | start.get());
                    writer.write_u32_be(end.get());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_dropreq_cif")]
pub struct DropReqCif {
    pub first_seq: SeqNumber,
    pub last_seq: SeqNumber,
}

impl DropReqCif {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let first_seq = SeqNumber::from_masked(cursor.u32_be(Self::F.first_seq)?);
        let last_seq = SeqNumber::from_masked(cursor.u32_be(Self::F.last_seq)?);
        Ok(Self {
            first_seq,
            last_seq,
        })
    }
}

impl WireInspect for DropReqCif {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for DropReqCif {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DropReqCif {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        writer.write_u32_be(self.first_seq.get());
        writer.write_u32_be(self.last_seq.get());
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_control_cif", variant_scopes)]
#[wire_transient(error_code, hex)]
#[wire_transient(data)]
pub enum SrtControlCif {
    Handshake(Box<HandshakeCif>),
    KeepAlive,
    Ack(AckCif),
    Nak(NakCif),
    CongestionWarning,
    Shutdown,
    AckAck,
    DropReq(DropReqCif),
    PeerError(u32),
    Raw(Bytes),
}

impl SrtControlCif {
    pub fn decode_for<C: ByteCursor>(
        control_type: ControlType,
        cursor: &mut C,
    ) -> SrtFormatResult<Self> {
        match control_type {
            ControlType::Handshake => Ok(Self::Handshake(Box::new(
                cursor.scope(Self::F.handshake, HandshakeCif::decode_wire)?,
            ))),
            ControlType::KeepAlive => Ok(Self::KeepAlive),
            ControlType::Ack => Ok(Self::Ack(cursor.scope(Self::F.ack, AckCif::decode_wire)?)),
            ControlType::Nak => Ok(Self::Nak(cursor.scope(Self::F.nak, NakCif::decode_wire)?)),
            ControlType::CongestionWarning => Ok(Self::CongestionWarning),
            ControlType::Shutdown => Ok(Self::Shutdown),
            ControlType::AckAck => Ok(Self::AckAck),
            ControlType::DropReq => Ok(Self::DropReq(
                cursor.scope(Self::F.drop_req, DropReqCif::decode_wire)?,
            )),
            ControlType::PeerError => {
                let code = cursor.scope(Self::F.peer_error, |c| c.u32_be(Self::F.error_code))?;
                Ok(Self::PeerError(code))
            }
            ControlType::UserDefined | ControlType::Unknown(_) => {
                let len = cursor.remaining();
                let raw = cursor.scope(Self::F.raw, |c| c.bytes(Self::F.data, len))?;
                Ok(Self::Raw(raw))
            }
        }
    }

    pub fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        match self {
            Self::Handshake(hs) => hs.encode(writer),
            Self::KeepAlive | Self::CongestionWarning | Self::Shutdown | Self::AckAck => Ok(()),
            Self::Ack(ack) => ack.encode(writer),
            Self::Nak(nak) => nak.encode(writer),
            Self::DropReq(drop_req) => drop_req.encode(writer),
            Self::PeerError(code) => {
                writer.write_u32_be(*code);
                Ok(())
            }
            Self::Raw(bytes) => {
                writer.write_slice(bytes);
                Ok(())
            }
        }
    }
}
