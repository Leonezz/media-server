use wire_codec::{ByteWriter, WireEncode};

use crate::errors::RtpError;

use super::{
    FeedbackFormat, PREFIX_LEN, RtcpCommonHeader, RtcpPacketSizeTrait, RtcpPayloadType,
    fci_entries, write_prefix,
};

pub const PSFB_FMT_PLI: u8 = 1;
pub const PSFB_FMT_FIR: u8 = 4;

pub(super) const PLI: FeedbackFormat =
    FeedbackFormat(RtcpPayloadType::PayloadSpecificFeedback, PSFB_FMT_PLI);
pub(super) const FIR: FeedbackFormat =
    FeedbackFormat(RtcpPayloadType::PayloadSpecificFeedback, PSFB_FMT_FIR);

/// RFC 4585 §6.3.1 Picture Loss Indication (PT=206, FMT=1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpPliPacket {
    pub header: RtcpCommonHeader,
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
}

impl RtcpPliPacket {
    pub fn new(sender_ssrc: u32, media_ssrc: u32) -> Self {
        let header = PLI.header(PREFIX_LEN);
        Self {
            header,
            sender_ssrc,
            media_ssrc,
        }
    }
}

impl RtcpPacketSizeTrait for RtcpPliPacket {
    fn raw_encoded_len(&self) -> usize {
        PREFIX_LEN
    }

    fn get_header(&self) -> RtcpCommonHeader {
        PLI.update(self.header, self.raw_encoded_len())
    }
}

impl WireEncode for RtcpPliPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        RtcpCommonHeader::checked_length(self.raw_encoded_len())?;
        write_prefix(writer, self.get_header(), self.sender_ssrc, self.media_ssrc)
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

/// RFC 5104 §4.3.1 Full Intra Request FCI entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirEntry {
    pub ssrc: u32,
    pub seq_nr: u8,
}

impl FirEntry {
    pub(super) fn decode_fci(fci: &[u8]) -> Result<Vec<Self>, RtpError> {
        let entries = fci_entries::<8>("fir", fci)?;
        Ok(entries
            .iter()
            .map(|&[a, b, c, d, seq_nr, ..]| Self {
                ssrc: u32::from_be_bytes([a, b, c, d]),
                seq_nr,
            })
            .collect())
    }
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
        let header = FIR.header(PREFIX_LEN + entries.len() * 8);
        Self {
            header,
            sender_ssrc,
            media_ssrc,
            entries,
        }
    }
}

impl RtcpPacketSizeTrait for RtcpFirPacket {
    fn raw_encoded_len(&self) -> usize {
        PREFIX_LEN + self.entries.len() * 8
    }

    fn get_header(&self) -> RtcpCommonHeader {
        FIR.update(self.header, self.raw_encoded_len())
    }
}

impl WireEncode for RtcpFirPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        RtcpCommonHeader::checked_length(self.raw_encoded_len())?;
        write_prefix(writer, self.get_header(), self.sender_ssrc, self.media_ssrc)?;
        for entry in &self.entries {
            writer.write_u32_be(entry.ssrc);
            writer.write_u8(entry.seq_nr);
            writer.write_zeros(3);
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
