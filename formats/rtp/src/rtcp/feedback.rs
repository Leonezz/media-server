//! RFC 4585 (AVPF) & RFC 5104 (CCM) RTCP Feedback packets:
//! - Transport Layer Feedback (PT=205): Generic NACK (FMT=1)
//! - Payload-Specific Feedback (PT=206): PLI (FMT=1), FIR (FMT=4)

use std::io::{self, Read};

use byteorder::{BigEndian, ReadBytesExt, WriteBytesExt};
use tokio_util::bytes::Bytes;
use utils::traits::{
    dynamic_sized_packet::DynamicSizedPacket, fixed_packet::FixedPacket, reader::ReadRemainingFrom,
    writer::WriteTo,
};

use crate::{
    errors::RtpError,
    util::padding::{rtp_get_padding_size, rtp_make_padding_bytes, rtp_need_padding},
};

use super::{RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType};

pub const RTPFB_FMT_NACK: u8 = 1;
pub const PSFB_FMT_PLI: u8 = 1;
pub const PSFB_FMT_FIR: u8 = 4;
pub const PSFB_FMT_REMB: u8 = 15;
pub const REMB_UNIQUE_ID: &[u8; 4] = b"REMB";

/// A single RFC 4585 §6.2.1 Generic NACK FCI entry (PID + BLP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NackEntry {
    pub pid: u16,
    pub blp: u16,
}

impl NackEntry {
    pub fn new(pid: u16, blp: u16) -> Self {
        Self { pid, blp }
    }

    /// Expand PID + 16-bit BLP bitmap into all lost sequence numbers represented by this entry.
    pub fn lost_sequence_numbers(&self) -> Vec<u16> {
        let mut seqs = Vec::with_capacity(17);
        seqs.push(self.pid);
        for bit in 0..16u16 {
            if (self.blp & (1 << bit)) != 0 {
                seqs.push(self.pid.wrapping_add(bit + 1));
            }
        }
        seqs
    }

    /// Pack an arbitrary list of lost sequence numbers into compact RFC 4585 NACK entries.
    pub fn from_sequence_numbers(seqs: &[u16]) -> Vec<Self> {
        if seqs.is_empty() {
            return Vec::new();
        }
        let mut entries: Vec<Self> = Vec::new();
        let mut iter = seqs.iter().copied();
        let mut cur_pid = iter.next().unwrap();
        let mut cur_blp: u16 = 0;

        for seq in iter {
            let diff = seq.wrapping_sub(cur_pid);
            if diff == 0 {
                continue;
            }
            if diff <= 16 {
                cur_blp |= 1 << (diff - 1);
            } else {
                entries.push(Self {
                    pid: cur_pid,
                    blp: cur_blp,
                });
                cur_pid = seq;
                cur_blp = 0;
            }
        }
        entries.push(Self {
            pid: cur_pid,
            blp: cur_blp,
        });
        entries
    }
}

/// RFC 4585 §6.2.1 Generic NACK (PT=205, FMT=1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpNackPacket {
    pub header: RtcpCommonHeader,
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    pub entries: Vec<NackEntry>,
}

impl RtcpNackPacket {
    pub fn new(sender_ssrc: u32, media_ssrc: u32, entries: Vec<NackEntry>) -> Self {
        // 8 bytes for sender_ssrc + media_ssrc (2 words) + 1 word per NackEntry
        let length = (2 + entries.len()) as u16;
        let header = RtcpCommonHeader {
            version: 2,
            padding: false,
            count: RTPFB_FMT_NACK,
            payload_type: RtcpPayloadType::TransportLayerFeedback,
            length,
        };
        Self {
            header,
            sender_ssrc,
            media_ssrc,
            entries,
        }
    }

    pub fn lost_sequence_numbers(&self) -> Vec<u16> {
        self.entries
            .iter()
            .flat_map(|e| e.lost_sequence_numbers())
            .collect()
    }
}

impl RtcpPacketSizeTrait for RtcpNackPacket {
    fn get_packet_bytes_count_without_padding(&self) -> usize {
        RtcpCommonHeader::bytes_count() + 8 + self.entries.len() * 4
    }

    fn get_header(&self) -> RtcpCommonHeader {
        let mut header = self.header;
        header.payload_type = RtcpPayloadType::TransportLayerFeedback;
        header.count = RTPFB_FMT_NACK;
        header.length = (self.get_packet_bytes_count() / 4).saturating_sub(1) as u16;
        header
    }
}

impl DynamicSizedPacket for RtcpNackPacket {
    fn get_packet_bytes_count(&self) -> usize {
        let raw = self.get_packet_bytes_count_without_padding();
        raw + rtp_get_padding_size(raw)
    }
}

impl<W: io::Write> WriteTo<W> for RtcpNackPacket {
    type Error = RtpError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.get_header().write_to(writer)?;
        writer.write_u32::<BigEndian>(self.sender_ssrc)?;
        writer.write_u32::<BigEndian>(self.media_ssrc)?;
        for entry in &self.entries {
            writer.write_u16::<BigEndian>(entry.pid)?;
            writer.write_u16::<BigEndian>(entry.blp)?;
        }
        let raw = self.get_packet_bytes_count_without_padding();
        if rtp_need_padding(raw)
            && let Some(pad) = rtp_make_padding_bytes(rtp_get_padding_size(raw))
        {
            writer.write_all(&pad)?;
        }
        Ok(())
    }
}

/// RFC 4585 §6.3.1 Picture Loss Indication (PT=206, FMT=1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpPliPacket {
    pub header: RtcpCommonHeader,
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
}

impl RtcpPliPacket {
    pub fn new(sender_ssrc: u32, media_ssrc: u32) -> Self {
        let header = RtcpCommonHeader {
            version: 2,
            padding: false,
            count: PSFB_FMT_PLI,
            payload_type: RtcpPayloadType::PayloadSpecificFeedback,
            length: 2,
        };
        Self {
            header,
            sender_ssrc,
            media_ssrc,
        }
    }
}

impl RtcpPacketSizeTrait for RtcpPliPacket {
    fn get_packet_bytes_count_without_padding(&self) -> usize {
        RtcpCommonHeader::bytes_count() + 8
    }

    fn get_header(&self) -> RtcpCommonHeader {
        let mut header = self.header;
        header.payload_type = RtcpPayloadType::PayloadSpecificFeedback;
        header.count = PSFB_FMT_PLI;
        header.length = 2;
        header
    }
}

impl DynamicSizedPacket for RtcpPliPacket {
    fn get_packet_bytes_count(&self) -> usize {
        self.get_packet_bytes_count_without_padding()
    }
}

impl<W: io::Write> WriteTo<W> for RtcpPliPacket {
    type Error = RtpError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.get_header().write_to(writer)?;
        writer.write_u32::<BigEndian>(self.sender_ssrc)?;
        writer.write_u32::<BigEndian>(self.media_ssrc)?;
        Ok(())
    }
}

/// RFC 5104 §4.3.1 Full Intra Request FCI entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirEntry {
    pub ssrc: u32,
    pub seq_nr: u8,
}

/// RFC 5104 §4.3.1 Full Intra Request (PT=206, FMT=4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpFirPacket {
    pub header: RtcpCommonHeader,
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    pub entries: Vec<FirEntry>,
}

impl RtcpFirPacket {
    pub fn new(sender_ssrc: u32, media_ssrc: u32, entries: Vec<FirEntry>) -> Self {
        let length = (2 + entries.len() * 2) as u16;
        let header = RtcpCommonHeader {
            version: 2,
            padding: false,
            count: PSFB_FMT_FIR,
            payload_type: RtcpPayloadType::PayloadSpecificFeedback,
            length,
        };
        Self {
            header,
            sender_ssrc,
            media_ssrc,
            entries,
        }
    }
}

impl RtcpPacketSizeTrait for RtcpFirPacket {
    fn get_packet_bytes_count_without_padding(&self) -> usize {
        RtcpCommonHeader::bytes_count() + 8 + self.entries.len() * 8
    }

    fn get_header(&self) -> RtcpCommonHeader {
        let mut header = self.header;
        header.payload_type = RtcpPayloadType::PayloadSpecificFeedback;
        header.count = PSFB_FMT_FIR;
        header.length = (self.get_packet_bytes_count() / 4).saturating_sub(1) as u16;
        header
    }
}

impl DynamicSizedPacket for RtcpFirPacket {
    fn get_packet_bytes_count(&self) -> usize {
        let raw = self.get_packet_bytes_count_without_padding();
        raw + rtp_get_padding_size(raw)
    }
}

impl<W: io::Write> WriteTo<W> for RtcpFirPacket {
    type Error = RtpError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.get_header().write_to(writer)?;
        writer.write_u32::<BigEndian>(self.sender_ssrc)?;
        writer.write_u32::<BigEndian>(self.media_ssrc)?;
        for entry in &self.entries {
            writer.write_u32::<BigEndian>(entry.ssrc)?;
            writer.write_u8(entry.seq_nr)?;
            writer.write_all(&[0, 0, 0])?;
        }
        Ok(())
    }
}

/// Receiver Estimated Maximum Bitrate (`draft-alvestrand-rmcat-remb`, PT=206, FMT=15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpRembPacket {
    pub header: RtcpCommonHeader,
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    pub bitrate_bps: u64,
    pub ssrcs: Vec<u32>,
}

impl RtcpRembPacket {
    pub fn new(sender_ssrc: u32, bitrate_bps: u64, ssrcs: Vec<u32>) -> Self {
        // 8 bytes (sender_ssrc + media_ssrc) + 4 bytes ("REMB") + 4 bytes (num_ssrc + exp/mantissa) + 4 * ssrcs.len()
        let length = (4 + ssrcs.len()) as u16;
        let header = RtcpCommonHeader {
            version: 2,
            padding: false,
            count: PSFB_FMT_REMB,
            payload_type: RtcpPayloadType::PayloadSpecificFeedback,
            length,
        };
        Self {
            header,
            sender_ssrc,
            media_ssrc: 0,
            bitrate_bps,
            ssrcs,
        }
    }

    fn encode_bitrate(bitrate_bps: u64) -> (u8, u32) {
        let mut exp: u8 = 0;
        let mut mantissa = bitrate_bps;
        while mantissa > 0x3_FFFF && exp < 63 {
            mantissa >>= 1;
            exp += 1;
        }
        (exp, (mantissa & 0x3_FFFF) as u32)
    }

    fn decode_bitrate(exp: u8, mantissa: u32) -> u64 {
        (mantissa as u64)
            .checked_shl(exp as u32)
            .unwrap_or(u64::MAX)
    }
}

impl RtcpPacketSizeTrait for RtcpRembPacket {
    fn get_packet_bytes_count_without_padding(&self) -> usize {
        RtcpCommonHeader::bytes_count() + 8 + 8 + self.ssrcs.len() * 4
    }

    fn get_header(&self) -> RtcpCommonHeader {
        let mut header = self.header;
        header.payload_type = RtcpPayloadType::PayloadSpecificFeedback;
        header.count = PSFB_FMT_REMB;
        header.length = (self.get_packet_bytes_count() / 4).saturating_sub(1) as u16;
        header
    }
}

impl DynamicSizedPacket for RtcpRembPacket {
    fn get_packet_bytes_count(&self) -> usize {
        let raw = self.get_packet_bytes_count_without_padding();
        raw + rtp_get_padding_size(raw)
    }
}

impl<W: io::Write> WriteTo<W> for RtcpRembPacket {
    type Error = RtpError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.get_header().write_to(writer)?;
        writer.write_u32::<BigEndian>(self.sender_ssrc)?;
        writer.write_u32::<BigEndian>(self.media_ssrc)?;
        writer.write_all(REMB_UNIQUE_ID)?;
        let (exp, mantissa) = Self::encode_bitrate(self.bitrate_bps);
        writer.write_u8(self.ssrcs.len() as u8)?;
        writer.write_u8((exp << 2) | ((mantissa >> 16) as u8 & 0x03))?;
        writer.write_u8(((mantissa >> 8) & 0xFF) as u8)?;
        writer.write_u8((mantissa & 0xFF) as u8)?;
        for &ssrc in &self.ssrcs {
            writer.write_u32::<BigEndian>(ssrc)?;
        }
        Ok(())
    }
}

/// Unified RTCP AVPF feedback packet enum (covers PT=205 RTPFB and PT=206 PSFB).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcpFeedbackPacket {
    Nack(RtcpNackPacket),
    Pli(RtcpPliPacket),
    Fir(RtcpFirPacket),
    Remb(RtcpRembPacket),
    Unknown {
        header: RtcpCommonHeader,
        sender_ssrc: u32,
        media_ssrc: u32,
        fci: Bytes,
    },
}

impl RtcpFeedbackPacket {
    pub fn sender_ssrc(&self) -> u32 {
        match self {
            Self::Nack(p) => p.sender_ssrc,
            Self::Pli(p) => p.sender_ssrc,
            Self::Fir(p) => p.sender_ssrc,
            Self::Remb(p) => p.sender_ssrc,
            Self::Unknown { sender_ssrc, .. } => *sender_ssrc,
        }
    }

    pub fn media_ssrc(&self) -> u32 {
        match self {
            Self::Nack(p) => p.media_ssrc,
            Self::Pli(p) => p.media_ssrc,
            Self::Fir(p) => p.media_ssrc,
            Self::Remb(p) => p.media_ssrc,
            Self::Unknown { media_ssrc, .. } => *media_ssrc,
        }
    }
}

impl RtcpPacketSizeTrait for RtcpFeedbackPacket {
    fn get_packet_bytes_count_without_padding(&self) -> usize {
        match self {
            Self::Nack(p) => p.get_packet_bytes_count_without_padding(),
            Self::Pli(p) => p.get_packet_bytes_count_without_padding(),
            Self::Fir(p) => p.get_packet_bytes_count_without_padding(),
            Self::Remb(p) => p.get_packet_bytes_count_without_padding(),
            Self::Unknown { fci, .. } => RtcpCommonHeader::bytes_count() + 8 + fci.len(),
        }
    }

    fn get_header(&self) -> RtcpCommonHeader {
        match self {
            Self::Nack(p) => p.get_header(),
            Self::Pli(p) => p.get_header(),
            Self::Fir(p) => p.get_header(),
            Self::Remb(p) => p.get_header(),
            Self::Unknown { header, .. } => *header,
        }
    }
}

impl DynamicSizedPacket for RtcpFeedbackPacket {
    fn get_packet_bytes_count(&self) -> usize {
        let raw = self.get_packet_bytes_count_without_padding();
        raw + rtp_get_padding_size(raw)
    }
}

impl<R: Read> ReadRemainingFrom<RtcpCommonHeader, R> for RtcpFeedbackPacket {
    type Error = RtpError;
    fn read_remaining_from(header: RtcpCommonHeader, reader: &mut R) -> Result<Self, Self::Error> {
        let sender_ssrc = reader.read_u32::<BigEndian>()?;
        let media_ssrc = reader.read_u32::<BigEndian>()?;
        let mut fci_bytes = Vec::new();
        reader.read_to_end(&mut fci_bytes)?;

        match (header.payload_type, header.count) {
            (RtcpPayloadType::TransportLayerFeedback, RTPFB_FMT_NACK) => {
                if !fci_bytes.len().is_multiple_of(4) {
                    return Err(RtpError::InvalidRtcpFeedback(format!(
                        "nack fci length must be a multiple of 4, got {}",
                        fci_bytes.len()
                    )));
                }
                let mut entries = Vec::with_capacity(fci_bytes.len() / 4);
                let mut cursor = io::Cursor::new(&fci_bytes);
                for _ in 0..(fci_bytes.len() / 4) {
                    let pid = cursor.read_u16::<BigEndian>()?;
                    let blp = cursor.read_u16::<BigEndian>()?;
                    entries.push(NackEntry { pid, blp });
                }
                Ok(Self::Nack(RtcpNackPacket {
                    header,
                    sender_ssrc,
                    media_ssrc,
                    entries,
                }))
            }
            (RtcpPayloadType::PayloadSpecificFeedback, PSFB_FMT_PLI) => {
                Ok(Self::Pli(RtcpPliPacket {
                    header,
                    sender_ssrc,
                    media_ssrc,
                }))
            }
            (RtcpPayloadType::PayloadSpecificFeedback, PSFB_FMT_FIR) => {
                if !fci_bytes.len().is_multiple_of(8) {
                    return Err(RtpError::InvalidRtcpFeedback(format!(
                        "fir fci length must be a multiple of 8, got {}",
                        fci_bytes.len()
                    )));
                }
                let mut entries = Vec::with_capacity(fci_bytes.len() / 8);
                let mut cursor = io::Cursor::new(&fci_bytes);
                for _ in 0..(fci_bytes.len() / 8) {
                    let ssrc = cursor.read_u32::<BigEndian>()?;
                    let seq_nr = cursor.read_u8()?;
                    let mut _reserved = [0u8; 3];
                    cursor.read_exact(&mut _reserved)?;
                    entries.push(FirEntry { ssrc, seq_nr });
                }
                Ok(Self::Fir(RtcpFirPacket {
                    header,
                    sender_ssrc,
                    media_ssrc,
                    entries,
                }))
            }
            (RtcpPayloadType::PayloadSpecificFeedback, PSFB_FMT_REMB)
                if fci_bytes.len() >= 8 && &fci_bytes[0..4] == REMB_UNIQUE_ID =>
            {
                let num_ssrcs = fci_bytes[4] as usize;
                let exp = fci_bytes[5] >> 2;
                let mantissa = (((fci_bytes[5] & 0x03) as u32) << 16)
                    | ((fci_bytes[6] as u32) << 8)
                    | (fci_bytes[7] as u32);
                let bitrate_bps = RtcpRembPacket::decode_bitrate(exp, mantissa);
                let mut ssrcs = Vec::with_capacity(num_ssrcs);
                let mut cursor = io::Cursor::new(&fci_bytes[8..]);
                for _ in 0..num_ssrcs {
                    if (cursor.position() as usize) + 4 > fci_bytes.len() - 8 {
                        break;
                    }
                    ssrcs.push(cursor.read_u32::<BigEndian>()?);
                }
                Ok(Self::Remb(RtcpRembPacket {
                    header,
                    sender_ssrc,
                    media_ssrc,
                    bitrate_bps,
                    ssrcs,
                }))
            }
            _ => Ok(Self::Unknown {
                header,
                sender_ssrc,
                media_ssrc,
                fci: Bytes::from(fci_bytes),
            }),
        }
    }
}

impl<W: io::Write> WriteTo<W> for RtcpFeedbackPacket {
    type Error = RtpError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        match self {
            Self::Nack(p) => p.write_to(writer),
            Self::Pli(p) => p.write_to(writer),
            Self::Fir(p) => p.write_to(writer),
            Self::Remb(p) => p.write_to(writer),
            Self::Unknown {
                header,
                sender_ssrc,
                media_ssrc,
                fci,
            } => {
                header.write_to(writer)?;
                writer.write_u32::<BigEndian>(*sender_ssrc)?;
                writer.write_u32::<BigEndian>(*media_ssrc)?;
                writer.write_all(fci)?;
                let raw = self.get_packet_bytes_count_without_padding();
                if rtp_need_padding(raw)
                    && let Some(pad) = rtp_make_padding_bytes(rtp_get_padding_size(raw))
                {
                    writer.write_all(&pad)?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcp::RtcpPacket;
    use std::io::Cursor;
    use utils::traits::reader::{TryReadFrom, TryReadRemainingFrom};

    #[test]
    fn test_nack_entry_pack_and_expand() {
        let lost = vec![100, 101, 103, 116, 120, 121];
        let entries = NackEntry::from_sequence_numbers(&lost);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].pid, 100);
        assert_eq!(entries[1].pid, 120);

        let expanded: Vec<u16> = entries
            .iter()
            .flat_map(|e| e.lost_sequence_numbers())
            .collect();
        assert_eq!(expanded, lost);
    }

    #[test]
    fn test_nack_pli_fir_roundtrip() {
        let nack = RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(RtcpNackPacket::new(
            0x1111_2222,
            0x3333_4444,
            NackEntry::from_sequence_numbers(&[500, 502, 505]),
        )));
        let mut buf = Vec::new();
        nack.write_to(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        let hdr = RtcpCommonHeader::try_read_from(&mut cur).unwrap().unwrap();
        let decoded = RtcpPacket::try_read_remaining_from(hdr, &mut cur)
            .unwrap()
            .unwrap();
        match decoded {
            RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(p)) => {
                assert_eq!(p.sender_ssrc, 0x1111_2222);
                assert_eq!(p.media_ssrc, 0x3333_4444);
                assert_eq!(p.lost_sequence_numbers(), vec![500, 502, 505]);
            }
            other => panic!("expected NACK, got {:?}", other),
        }

        let pli = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(
            0xAAAA_BBBB,
            0xCCCC_DDDD,
        )));
        buf.clear();
        pli.write_to(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        let hdr = RtcpCommonHeader::try_read_from(&mut cur).unwrap().unwrap();
        let decoded = RtcpPacket::try_read_remaining_from(hdr, &mut cur)
            .unwrap()
            .unwrap();
        match decoded {
            RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(p)) => {
                assert_eq!(p.sender_ssrc, 0xAAAA_BBBB);
                assert_eq!(p.media_ssrc, 0xCCCC_DDDD);
            }
            other => panic!("expected PLI, got {:?}", other),
        }

        let fir = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(RtcpFirPacket::new(
            0x0102_0304,
            0x0506_0708,
            vec![FirEntry {
                ssrc: 0x0506_0708,
                seq_nr: 7,
            }],
        )));
        buf.clear();
        fir.write_to(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        let hdr = RtcpCommonHeader::try_read_from(&mut cur).unwrap().unwrap();
        let decoded = RtcpPacket::try_read_remaining_from(hdr, &mut cur)
            .unwrap()
            .unwrap();
        match decoded {
            RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(p)) => {
                assert_eq!(p.entries.len(), 1);
                assert_eq!(p.entries[0].seq_nr, 7);
            }
            other => panic!("expected FIR, got {:?}", other),
        }

        let remb = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(RtcpRembPacket::new(
            0x1234_5678,
            4_000_000,
            vec![0xABCD_EF01],
        )));
        buf.clear();
        remb.write_to(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        let hdr = RtcpCommonHeader::try_read_from(&mut cur).unwrap().unwrap();
        let decoded = RtcpPacket::try_read_remaining_from(hdr, &mut cur)
            .unwrap()
            .unwrap();
        match decoded {
            RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(p)) => {
                assert_eq!(p.sender_ssrc, 0x1234_5678);
                assert_eq!(p.ssrcs, vec![0xABCD_EF01]);
                // Bitrate mantissa/exp rounding is within 1% of 4_000_000
                assert!((3_960_000..=4_040_000).contains(&p.bitrate_bps));
            }
            other => panic!("expected REMB, got {:?}", other),
        }
    }
}
