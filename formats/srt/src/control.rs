//! SRT control packet CIFs (`ACK`, `NAK`, `DROPREQ`, `PEERERROR`, `HANDSHAKE`, etc.).

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{SrtFormatError, SrtFormatResult},
    handshake::{EXT_KMREQ, EXT_KMRSP, HandshakeCif},
    header::ControlType,
    km::KmPayload,
    seq::SeqNumber,
};

pub const MAX_NAK_ENTRIES: usize = 350;
pub const MAX_ACK_EXTRA_WORDS: usize = 16;

/// Control Information Field for SRT ACK packets (light, small, full, or extended).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_ack_cif", spec = media_standards::SRT_DRAFT_01)]
#[wire_scope(
    last_ack_bits,
    doc = "Leading reserved bit and 31-bit last acknowledged sequence number."
)]
#[wire_transient(
    reserved_msb, domain = Reserved,
    doc = "Reserved most significant bit of the ACK sequence word (must be 0)."
)]
#[wire_transient(extra_word, domain = Opaque, hex, doc = "Optional trailing 32-bit ACK extension word.")]
pub struct AckCif {
    /// Sequence number of the next expected packet following all acknowledged packets.
    #[wire(domain = Numeric)]
    pub last_ack_seq: SeqNumber,
    /// Estimated round-trip time in microseconds.
    #[wire(unit = "us", domain = Numeric)]
    pub rtt_us: Option<u32>,
    /// Round-trip time variance in microseconds.
    #[wire(unit = "us", domain = Numeric)]
    pub rtt_var_us: Option<u32>,
    /// Available receiver buffer capacity in packets.
    #[wire(unit = "packets", domain = Numeric)]
    pub avail_buf_pkts: Option<u32>,
    /// Estimated packet reception rate in packets per second.
    #[wire(unit = "pps", domain = Numeric)]
    pub pkt_recv_rate_pps: Option<u32>,
    /// Estimated link capacity in packets per second.
    #[wire(unit = "pps", domain = Numeric)]
    pub est_link_cap_pps: Option<u32>,
    /// Estimated payload reception rate in bytes per second.
    #[wire(unit = "Bps", domain = Numeric)]
    pub recv_rate_bps: Option<u32>,
    /// Additional 32-bit extension words following the standard full ACK fields.
    #[wire(domain = Structure)]
    pub extra_words: Vec<u32>,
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
            extra_words: Vec::new(),
        }
    }

    pub fn small(
        last_ack_seq: SeqNumber,
        rtt_us: u32,
        rtt_var_us: u32,
        avail_buf_pkts: u32,
    ) -> Self {
        Self {
            last_ack_seq,
            rtt_us: Some(rtt_us),
            rtt_var_us: Some(rtt_var_us),
            avail_buf_pkts: Some(avail_buf_pkts),
            pkt_recv_rate_pps: None,
            est_link_cap_pps: None,
            recv_rate_bps: None,
            extra_words: Vec::new(),
        }
    }

    pub fn is_light(&self) -> bool {
        self.rtt_us.is_none()
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let last_ack_seq = cursor.msb_fields::<4, _, _, _, _>(Self::F.last_ack_bits, |bc| {
            bc.try_map_bits(Self::F.reserved_msb, 1, |raw| {
                if raw != 0 {
                    Err(SrtFormatError::InvalidControl("ACK sequence MSB must be 0"))
                } else {
                    Ok(false)
                }
            })?;
            let seq_raw = bc.u32_bits(Self::F.last_ack_seq, 31)?;
            Ok::<_, SrtFormatError>(SeqNumber::from_masked(seq_raw))
        })?;
        // 4B Light ACK
        if cursor.remaining() == 0 {
            return Ok(Self::light(last_ack_seq));
        }
        if cursor.remaining() < 12 {
            return Err(SrtFormatError::InvalidControl("invalid ACK CIF length"));
        }
        let rtt_us = Some(cursor.u32_be(Self::F.rtt_us)?);
        let rtt_var_us = Some(cursor.u32_be(Self::F.rtt_var_us)?);
        let avail_buf_pkts = Some(cursor.u32_be(Self::F.avail_buf_pkts)?);
        // 16B Small ACK
        if cursor.remaining() == 0 {
            return Ok(Self {
                last_ack_seq,
                rtt_us,
                rtt_var_us,
                avail_buf_pkts,
                pkt_recv_rate_pps: None,
                est_link_cap_pps: None,
                recv_rate_bps: None,
                extra_words: Vec::new(),
            });
        }
        if cursor.remaining() < 8 {
            return Err(SrtFormatError::InvalidControl("invalid ACK CIF length"));
        }
        let pkt_recv_rate_pps = Some(cursor.u32_be(Self::F.pkt_recv_rate_pps)?);
        let est_link_cap_pps = Some(cursor.u32_be(Self::F.est_link_cap_pps)?);
        // 24B Full ACK
        if cursor.remaining() == 0 {
            return Ok(Self {
                last_ack_seq,
                rtt_us,
                rtt_var_us,
                avail_buf_pkts,
                pkt_recv_rate_pps,
                est_link_cap_pps,
                recv_rate_bps: None,
                extra_words: Vec::new(),
            });
        }
        if cursor.remaining() < 4 || !cursor.remaining().is_multiple_of(4) {
            return Err(SrtFormatError::InvalidControl("invalid ACK CIF length"));
        }
        // 28B Full ACK (+ optional extended words)
        let recv_rate_bps = Some(cursor.u32_be(Self::F.recv_rate_bps)?);
        let mut extra_words = Vec::new();
        let mut idx = 0u32;
        while cursor.remaining() > 0 {
            if extra_words.len() >= MAX_ACK_EXTRA_WORDS {
                return Err(SrtFormatError::InvalidControl(
                    "ACK CIF has too many extension words",
                ));
            }
            extra_words.push(cursor.u32_be_indexed(Self::F.extra_word, idx)?);
            idx += 1;
        }
        Ok(Self {
            last_ack_seq,
            rtt_us,
            rtt_var_us,
            avail_buf_pkts,
            pkt_recv_rate_pps,
            est_link_cap_pps,
            recv_rate_bps,
            extra_words,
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
        if self.extra_words.len() > MAX_ACK_EXTRA_WORDS {
            return Err(SrtFormatError::InvalidControl(
                "ACK CIF has too many extension words",
            ));
        }
        writer.write_u32_be(self.last_ack_seq.get());
        if let (Some(rtt), Some(var), Some(avail)) =
            (self.rtt_us, self.rtt_var_us, self.avail_buf_pkts)
        {
            writer.write_u32_be(rtt);
            writer.write_u32_be(var);
            writer.write_u32_be(avail);
            if let (Some(rate), Some(cap)) = (self.pkt_recv_rate_pps, self.est_link_cap_pps) {
                writer.write_u32_be(rate);
                writer.write_u32_be(cap);
                if let Some(bps) = self.recv_rate_bps {
                    writer.write_u32_be(bps);
                    for &w in &self.extra_words {
                        writer.write_u32_be(w);
                    }
                }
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

/// Control Information Field for SRT NAK loss-report packets.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_nak_cif", spec = media_standards::SRT_DRAFT_01)]
#[wire_scope(
    entry,
    doc = "Single lost sequence number or two-word lost sequence range."
)]
#[wire_scope(
    first_bits,
    doc = "First word containing the range flag and starting sequence number."
)]
#[wire_scope(
    second_bits,
    doc = "Second word of a range entry containing the inclusive ending sequence number."
)]
#[wire_transient(
    is_range, domain = Flag,
    doc = "Indicates a two-word sequence range (1) or a single sequence number (0)."
)]
#[wire_transient(seq_number, domain = Numeric, doc = "31-bit lost packet sequence number or range start.")]
#[wire_transient(
    reserved_msb, domain = Reserved,
    doc = "Reserved most significant bit of a NAK range end word (must be 0)."
)]
#[wire_transient(
    end_seq, domain = Numeric,
    doc = "31-bit inclusive ending sequence number of a lost range."
)]
pub struct NakCif {
    /// List of missing single sequence numbers and inclusive sequence ranges.
    #[wire(domain = Structure)]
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
            let entry = cursor.scope_indexed(Self::F.entry, idx, |ec| {
                let (is_range, first_seq) =
                    ec.msb_fields::<4, _, _, _, _>(Self::F.first_bits, |bc| {
                        let range_flag = bc.bit(Self::F.is_range)?;
                        let seq_raw = bc.u32_bits(Self::F.seq_number, 31)?;
                        Ok::<_, SrtFormatError>((range_flag, SeqNumber::from_masked(seq_raw)))
                    })?;
                if is_range {
                    if ec.remaining() < 4 {
                        return Err(SrtFormatError::IncompleteNakRange);
                    }
                    let end_seq = ec.msb_fields::<4, _, _, _, _>(Self::F.second_bits, |bc| {
                        bc.try_map_bits(Self::F.reserved_msb, 1, |raw| {
                            if raw != 0 {
                                Err(SrtFormatError::InvalidControl(
                                    "NAK range end MSB must be 0",
                                ))
                            } else {
                                Ok(false)
                            }
                        })?;
                        let seq_raw = bc.u32_bits(Self::F.end_seq, 31)?;
                        Ok::<_, SrtFormatError>(SeqNumber::from_masked(seq_raw))
                    })?;
                    if end_seq.diff(first_seq) < 0 {
                        return Err(SrtFormatError::InvalidControl(
                            "NAK range end precedes start",
                        ));
                    }
                    Ok(NakEntry::Range {
                        start: first_seq,
                        end: end_seq,
                    })
                } else {
                    Ok(NakEntry::Single(first_seq))
                }
            })?;
            entries.push(entry);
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
                    if end.diff(start) < 0 {
                        return Err(SrtFormatError::InvalidControl(
                            "NAK range end precedes start",
                        ));
                    }
                    writer.write_u32_be(0x8000_0000 | start.get());
                    writer.write_u32_be(end.get());
                }
            }
        }
        Ok(())
    }
}

/// Control Information Field for SRT DROPREQ (message drop request) packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_dropreq_cif", spec = media_standards::SRT_DRAFT_01)]
#[wire_scope(
    first_bits,
    doc = "First word containing the reserved MSB and starting sequence number."
)]
#[wire_scope(
    last_bits,
    doc = "Second word containing the reserved MSB and ending sequence number."
)]
#[wire_transient(
    reserved_msb, domain = Reserved,
    doc = "Reserved most significant bit of a DROPREQ sequence word (must be 0)."
)]
pub struct DropReqCif {
    /// 31-bit first packet sequence number in the dropped message range.
    #[wire(domain = Numeric)]
    pub first_seq: SeqNumber,
    /// 31-bit inclusive last packet sequence number in the dropped message range.
    #[wire(domain = Numeric)]
    pub last_seq: SeqNumber,
}

impl DropReqCif {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let first_seq = cursor.msb_fields::<4, _, _, _, _>(Self::F.first_bits, |bc| {
            bc.try_map_bits(Self::F.reserved_msb, 1, |raw| {
                if raw != 0 {
                    Err(SrtFormatError::InvalidControl(
                        "DROPREQ first_seq MSB must be 0",
                    ))
                } else {
                    Ok(false)
                }
            })?;
            let seq_raw = bc.u32_bits(Self::F.first_seq, 31)?;
            Ok::<_, SrtFormatError>(SeqNumber::from_masked(seq_raw))
        })?;
        let last_seq = cursor.msb_fields::<4, _, _, _, _>(Self::F.last_bits, |bc| {
            bc.try_map_bits(Self::F.reserved_msb, 1, |raw| {
                if raw != 0 {
                    Err(SrtFormatError::InvalidControl(
                        "DROPREQ last_seq MSB must be 0",
                    ))
                } else {
                    Ok(false)
                }
            })?;
            let seq_raw = bc.u32_bits(Self::F.last_seq, 31)?;
            Ok::<_, SrtFormatError>(SeqNumber::from_masked(seq_raw))
        })?;
        if last_seq.diff(first_seq) < 0 {
            return Err(SrtFormatError::InvalidControl(
                "DROPREQ last_seq precedes first_seq",
            ));
        }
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
        if self.last_seq.diff(self.first_seq) < 0 {
            return Err(SrtFormatError::InvalidControl(
                "DROPREQ last_seq precedes first_seq",
            ));
        }
        writer.write_u32_be(self.first_seq.get());
        writer.write_u32_be(self.last_seq.get());
        Ok(())
    }
}

/// PEERERROR has no CIF in draft-sharabayko-srt-01 §3.2.10. Preserve the
/// optional zero word sent by libsrt without treating it as an error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerErrorPadding {
    Absent,
    ZeroWord,
}

/// Control Information Field variants carried by SRT control packets.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_control_cif", variant_scopes, spec = media_standards::SRT_DRAFT_01)]
#[wire_transient(
    reserved_cif, domain = Reserved,
    hex,
    doc = "Reserved 32-bit zero padding word in control packets without data fields."
)]
#[wire_transient(
    data, domain = Opaque,
    doc = "Uninterpreted bytes for user-defined or unknown control packet types."
)]
pub enum SrtControlCif {
    /// Handshake CIF negotiating connection parameters and extensions.
    Handshake(Box<HandshakeCif>),
    /// Keep-alive control packet payload.
    KeepAlive,
    /// Acknowledgement CIF reporting delivery progress and link estimates.
    Ack(AckCif),
    /// Negative acknowledgement CIF listing lost sequence numbers and ranges.
    Nak(NakCif),
    /// Congestion warning signal payload.
    CongestionWarning,
    /// Graceful connection shutdown signal payload.
    Shutdown,
    /// Acknowledgement-of-acknowledgement payload for RTT estimation.
    AckAck,
    /// Message drop request specifying a sequence number range to skip.
    DropReq(DropReqCif),
    /// PEERERROR has no control information field. Its error code is in the header.
    PeerError(PeerErrorPadding),
    /// Keying material request payload (`KMREQ`).
    KmReq(KmPayload),
    /// Keying material response payload (`KMRSP`).
    KmRsp(KmPayload),
    /// Raw bytes for unrecognized or user-defined control packet types.
    Raw(Bytes),
}

impl SrtControlCif {
    pub fn decode_for<C: ByteCursor>(
        control_type: ControlType,
        subtype: u16,
        cursor: &mut C,
    ) -> SrtFormatResult<Self> {
        match control_type {
            ControlType::Handshake => Ok(Self::Handshake(Box::new(
                cursor.scope(Self::F.handshake, HandshakeCif::decode_wire)?,
            ))),
            ControlType::KeepAlive => {
                if cursor.remaining() >= 4 {
                    let _ = cursor.scope(Self::F.keep_alive, |c| c.u32_be(Self::F.reserved_cif))?;
                }
                Ok(Self::KeepAlive)
            }
            ControlType::Ack => Ok(Self::Ack(cursor.scope(Self::F.ack, AckCif::decode_wire)?)),
            ControlType::Nak => Ok(Self::Nak(cursor.scope(Self::F.nak, NakCif::decode_wire)?)),
            ControlType::CongestionWarning => {
                if cursor.remaining() >= 4 {
                    let _ = cursor.scope(Self::F.congestion_warning, |c| {
                        c.u32_be(Self::F.reserved_cif)
                    })?;
                }
                Ok(Self::CongestionWarning)
            }
            ControlType::Shutdown => {
                if cursor.remaining() >= 4 {
                    let _ = cursor.scope(Self::F.shutdown, |c| c.u32_be(Self::F.reserved_cif))?;
                }
                Ok(Self::Shutdown)
            }
            ControlType::AckAck => {
                if cursor.remaining() >= 4 {
                    let _ = cursor.scope(Self::F.ack_ack, |c| c.u32_be(Self::F.reserved_cif))?;
                }
                Ok(Self::AckAck)
            }
            ControlType::DropReq => Ok(Self::DropReq(
                cursor.scope(Self::F.drop_req, DropReqCif::decode_wire)?,
            )),
            ControlType::PeerError if !cursor.has_remaining() => {
                Ok(Self::PeerError(PeerErrorPadding::Absent))
            }
            ControlType::PeerError => {
                cursor.scope(Self::F.peer_error, |c| {
                    c.try_map_u32_be(Self::F.reserved_cif, |word| {
                        if word != 0 {
                            return Err(SrtFormatError::InvalidControl(
                                "nonzero PEERERROR padding",
                            ));
                        }
                        Ok(())
                    })
                })?;
                if cursor.has_remaining() {
                    return Err(SrtFormatError::InvalidControl(
                        "unexpected data after PEERERROR padding",
                    ));
                }
                Ok(Self::PeerError(PeerErrorPadding::ZeroWord))
            }
            ControlType::UserDefined if subtype == EXT_KMREQ => Ok(Self::KmReq(
                cursor.scope(Self::F.km_req, KmPayload::decode_wire)?,
            )),
            ControlType::UserDefined if subtype == EXT_KMRSP => Ok(Self::KmRsp(
                cursor.scope(Self::F.km_rsp, KmPayload::decode_wire)?,
            )),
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
            Self::KeepAlive
            | Self::CongestionWarning
            | Self::Shutdown
            | Self::AckAck
            | Self::PeerError(PeerErrorPadding::ZeroWord) => {
                // libsrt sends a zero padding word for empty control packets.
                writer.write_u32_be(0);
                Ok(())
            }
            Self::Ack(ack) => ack.encode(writer),
            Self::Nak(nak) => nak.encode(writer),
            Self::DropReq(drop_req) => drop_req.encode(writer),
            Self::PeerError(PeerErrorPadding::Absent) => Ok(()),
            Self::KmReq(km) | Self::KmRsp(km) => km.encode(writer),
            Self::Raw(bytes) => {
                writer.write_slice(bytes);
                Ok(())
            }
        }
    }
}
