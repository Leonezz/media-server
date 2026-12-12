use wire_codec::{ByteWriter, WireEncode};

use crate::errors::RtpError;

use super::{
    FeedbackFormat, PREFIX_LEN, RtcpCommonHeader, RtcpPacketSizeTrait, RtcpPayloadType,
    fci_entries, write_prefix,
};

pub const RTPFB_FMT_NACK: u8 = 1;

pub(super) const NACK: FeedbackFormat =
    FeedbackFormat(RtcpPayloadType::TransportLayerFeedback, RTPFB_FMT_NACK);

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

    pub(super) fn decode_fci(fci: &[u8]) -> Result<Vec<Self>, RtpError> {
        let entries = fci_entries::<4>("nack", fci)?;
        Ok(entries
            .iter()
            .map(|&[a, b, c, d]| Self {
                pid: u16::from_be_bytes([a, b]),
                blp: u16::from_be_bytes([c, d]),
            })
            .collect())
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
        let header = NACK.header(PREFIX_LEN + entries.len() * 4);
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
    fn raw_encoded_len(&self) -> usize {
        PREFIX_LEN + self.entries.len() * 4
    }

    fn get_header(&self) -> RtcpCommonHeader {
        NACK.update(self.header, self.raw_encoded_len())
    }
}

impl WireEncode for RtcpNackPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        RtcpCommonHeader::checked_length(self.raw_encoded_len())?;
        write_prefix(writer, self.get_header(), self.sender_ssrc, self.media_ssrc)?;
        for entry in &self.entries {
            writer.write_u16_be(entry.pid);
            writer.write_u16_be(entry.blp);
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
