use wire_codec::{ByteReader, ByteWriter, WireEncode};

use crate::{errors::RtpError, util::padding::rtp_write_padding};

use super::{
    FeedbackFormat, PREFIX_LEN, RtcpCommonHeader, RtcpPacketSizeTrait, RtcpPayloadType,
    write_prefix,
};

pub const RTPFB_FMT_TWCC: u8 = 15;

pub(super) const TWCC: FeedbackFormat =
    FeedbackFormat(RtcpPayloadType::TransportLayerFeedback, RTPFB_FMT_TWCC);

/// Per-packet reception status in a Transport-Wide Congestion Control feedback packet
/// (`draft-holmer-rmcat-transport-wide-cc-extensions-01` §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwccPacketStatus {
    /// Symbol `00`: packet not received (no delta).
    NotReceived,
    /// Symbol `01`: packet received, 1-byte unsigned delta in 250us ticks (`0..=255`).
    ReceivedSmallDelta(u8),
    /// Symbol `10`: packet received, 2-byte signed delta in 250us ticks (`i16`).
    ReceivedLargeOrNegativeDelta(i16),
}

impl TwccPacketStatus {
    #[inline]
    fn symbol(self) -> u8 {
        match self {
            Self::NotReceived => 0,
            Self::ReceivedSmallDelta(_) => 1,
            Self::ReceivedLargeOrNegativeDelta(_) => 2,
        }
    }

    #[inline]
    fn delta_bytes(self) -> usize {
        match self {
            Self::NotReceived => 0,
            Self::ReceivedSmallDelta(_) => 1,
            Self::ReceivedLargeOrNegativeDelta(_) => 2,
        }
    }
}

/// Transport-Wide Congestion Control feedback packet
/// (`draft-holmer-rmcat-transport-wide-cc-extensions-01` §3.1, PT=205, FMT=15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpTwccPacket {
    pub header: RtcpCommonHeader,
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    pub base_sequence_number: u16,
    /// 24-bit signed reference time in 64ms units (`-8_388_608..=8_388_607`).
    pub reference_time: i32,
    pub feedback_packet_count: u8,
    pub statuses: Vec<TwccPacketStatus>,
}

impl RtcpTwccPacket {
    pub(super) fn checked_status_count(&self) -> Result<u16, RtpError> {
        if !(-8_388_608..=8_388_607).contains(&self.reference_time) {
            return Err(RtpError::InvalidRtcpFeedback(
                "TWCC reference time exceeds 24 bits".into(),
            ));
        }
        u16::try_from(self.statuses.len())
            .map_err(|_| RtpError::InvalidRtcpFeedback("TWCC exceeds 65535 packet statuses".into()))
    }

    pub fn new(
        sender_ssrc: u32,
        media_ssrc: u32,
        base_sequence_number: u16,
        reference_time: i32,
        feedback_packet_count: u8,
        statuses: Vec<TwccPacketStatus>,
    ) -> Self {
        let raw = Self::packet_len(&statuses, Self::encode_chunks(&statuses).len());
        Self {
            header: TWCC.header(raw),
            sender_ssrc,
            media_ssrc,
            base_sequence_number,
            reference_time,
            feedback_packet_count,
            statuses,
        }
    }

    fn packet_len(statuses: &[TwccPacketStatus], chunk_count: usize) -> usize {
        let deltas_len: usize = statuses.iter().map(|s| s.delta_bytes()).sum();
        PREFIX_LEN + 8 + chunk_count * 2 + deltas_len
    }

    /// Encode packet status list into RFC packet status chunks (Run Length & Status Vector).
    pub fn encode_chunks(statuses: &[TwccPacketStatus]) -> Vec<u16> {
        let mut chunks = Vec::new();
        let n = statuses.len();
        let mut i = 0;

        while i < n {
            let sym = statuses[i].symbol();
            let mut run = 1usize;
            while i + run < n && run < 8191 && statuses[i + run].symbol() == sym {
                run += 1;
            }

            if run >= 14 || (run >= 7 && sym == 2) || (i + run == n && run >= 2) {
                // Run Length Chunk: T=0 (bit 15), S=sym (bits 14..13), run (bits 12..0)
                let chunk = ((sym as u16) << 13) | (run as u16 & 0x1FFF);
                chunks.push(chunk);
                i += run;
            } else {
                let lookahead = (n - i).min(14);
                let has_two_bit = statuses[i..i + lookahead].iter().any(|s| s.symbol() == 2);
                if !has_two_bit {
                    // 1-bit Status Vector Chunk: T=1, S=0, 14 x 1-bit symbols
                    let mut chunk: u16 = 0x8000;
                    for (k, st) in statuses[i..i + lookahead].iter().enumerate() {
                        if st.symbol() == 1 {
                            chunk |= 1u16 << (13 - k);
                        }
                    }
                    chunks.push(chunk);
                    i += lookahead;
                } else {
                    // 2-bit Status Vector Chunk: T=1, S=1, 7 x 2-bit symbols
                    let count = (n - i).min(7);
                    let mut chunk: u16 = 0xC000;
                    for (k, st) in statuses[i..i + count].iter().enumerate() {
                        chunk |= (st.symbol() as u16) << ((6 - k) * 2);
                    }
                    chunks.push(chunk);
                    i += count;
                }
            }
        }

        chunks
    }

    pub(super) fn decode_fci(
        header: RtcpCommonHeader,
        sender_ssrc: u32,
        media_ssrc: u32,
        fci_bytes: &[u8],
    ) -> Result<Self, RtpError> {
        if fci_bytes.len() < 8 {
            return Err(RtpError::InvalidRtcpFeedback(format!(
                "twcc fci too short: expected >= 8 bytes, got {}",
                fci_bytes.len()
            )));
        }
        let mut reader = ByteReader::from_slice(fci_bytes);
        let base_sequence_number = reader.read_u16_be()?;
        let packet_status_count = reader.read_u16_be()? as usize;
        let reference_time = reader.read_i24_be()?;
        let feedback_packet_count = reader.read_u8()?;
        let truncated = |field, remaining, source| RtpError::TruncatedTwcc {
            field,
            fci_offset: fci_bytes.len() - remaining,
            source,
        };

        let mut symbols = Vec::with_capacity(packet_status_count);
        while symbols.len() < packet_status_count {
            let chunk = reader
                .read_u16_be()
                .map_err(|e| truncated("twcc.status_chunk", reader.remaining(), e))?;
            let remaining = packet_status_count - symbols.len();
            if (chunk & 0x8000) == 0 {
                // Run Length Chunk
                let sym = ((chunk >> 13) & 0x03) as u8;
                let run = (chunk & 0x1FFF) as usize;
                let take = run.min(remaining);
                symbols.resize(symbols.len() + take, sym);
            } else if (chunk & 0x4000) == 0 {
                // 1-bit Status Vector Chunk
                let take = remaining.min(14);
                for k in 0..take {
                    let sym = ((chunk >> (13 - k)) & 0x01) as u8;
                    symbols.push(sym);
                }
            } else {
                // 2-bit Status Vector Chunk
                let take = remaining.min(7);
                for k in 0..take {
                    let sym = ((chunk >> ((6 - k) * 2)) & 0x03) as u8;
                    symbols.push(sym);
                }
            }
        }

        let mut statuses = Vec::with_capacity(packet_status_count);
        for sym in symbols {
            match sym {
                0 => statuses.push(TwccPacketStatus::NotReceived),
                1 => {
                    let d = reader
                        .read_u8()
                        .map_err(|e| truncated("twcc.small_delta", reader.remaining(), e))?;
                    statuses.push(TwccPacketStatus::ReceivedSmallDelta(d));
                }
                2 => {
                    let d = reader
                        .read_i16_be()
                        .map_err(|e| truncated("twcc.large_delta", reader.remaining(), e))?;
                    statuses.push(TwccPacketStatus::ReceivedLargeOrNegativeDelta(d));
                }
                other => {
                    return Err(RtpError::InvalidRtcpFeedback(format!(
                        "invalid twcc packet status symbol: {}",
                        other
                    )));
                }
            }
        }

        Ok(Self {
            header,
            sender_ssrc,
            media_ssrc,
            base_sequence_number,
            reference_time,
            feedback_packet_count,
            statuses,
        })
    }
}

impl RtcpPacketSizeTrait for RtcpTwccPacket {
    fn raw_encoded_len(&self) -> usize {
        Self::packet_len(&self.statuses, Self::encode_chunks(&self.statuses).len())
    }

    fn get_header(&self) -> RtcpCommonHeader {
        TWCC.header(self.raw_encoded_len())
    }
}

impl WireEncode for RtcpTwccPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = self.checked_status_count()?;
        let chunks = Self::encode_chunks(&self.statuses);
        let raw = Self::packet_len(&self.statuses, chunks.len());
        write_prefix(writer, TWCC.header(raw), self.sender_ssrc, self.media_ssrc)?;
        writer.write_u16_be(self.base_sequence_number);
        writer.write_u16_be(count);
        writer.write_i24_be(self.reference_time)?;
        writer.write_u8(self.feedback_packet_count);

        for chunk in chunks {
            writer.write_u16_be(chunk);
        }
        for st in &self.statuses {
            match *st {
                TwccPacketStatus::NotReceived => {}
                TwccPacketStatus::ReceivedSmallDelta(d) => writer.write_u8(d),
                TwccPacketStatus::ReceivedLargeOrNegativeDelta(d) => writer.write_i16_be(d),
            }
        }
        rtp_write_padding(writer, raw);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
