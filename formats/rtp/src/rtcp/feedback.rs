//! RTCP transport and payload feedback. The common envelope carries two SSRCs
//! followed by format-specific feedback control information (FCI).
mod keyframe;
mod nack;
mod remb;
#[cfg(test)]
mod tests;
mod twcc;

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspectWith,
    WireSchema,
};

use crate::{
    errors::RtpError,
    util::padding::{rtp_get_padding_size, rtp_need_padding, rtp_write_padding},
};

use super::{RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType};

pub use keyframe::{FirEntry, PSFB_FMT_FIR, PSFB_FMT_PLI, RtcpFirPacket, RtcpPliPacket};
pub use nack::{NackEntry, RTPFB_FMT_NACK, RtcpNackPacket};
pub use remb::{PSFB_FMT_REMB, REMB_UNIQUE_ID, RtcpRembPacket};
pub use twcc::{RTPFB_FMT_TWCC, RtcpTwccPacket, TwccPacketStatus};

const PREFIX_LEN: usize = RtcpCommonHeader::LEN + 8;

#[derive(Clone, Copy, PartialEq, Eq)]
struct FeedbackFormat(RtcpPayloadType, u8);

impl FeedbackFormat {
    fn header(self, raw_len: usize) -> RtcpCommonHeader {
        let padded_len = raw_len + rtp_get_padding_size(raw_len);
        RtcpCommonHeader {
            version: 2,
            padding: rtp_need_padding(raw_len),
            payload_type: self.0,
            count: self.1,
            length: (padded_len / 4).saturating_sub(1) as u16,
        }
    }

    // Padding belongs to the encoded body, not to the source packet.
    fn update(self, original: RtcpCommonHeader, raw_len: usize) -> RtcpCommonHeader {
        RtcpCommonHeader {
            version: original.version,
            ..self.header(raw_len)
        }
    }
}

fn write_prefix(
    writer: &mut ByteWriter<'_>,
    header: RtcpCommonHeader,
    sender_ssrc: u32,
    media_ssrc: u32,
) -> Result<(), RtpError> {
    header.encode(writer)?;
    writer.write_u32_be(sender_ssrc);
    writer.write_u32_be(media_ssrc);
    Ok(())
}

fn fci_entries<'a, const N: usize>(kind: &str, fci: &'a [u8]) -> Result<&'a [[u8; N]], RtpError> {
    let (entries, extra) = fci.as_chunks::<N>();
    if !extra.is_empty() {
        return Err(RtpError::InvalidRtcpFeedback(format!(
            "{kind} fci length must be a multiple of {N}, got {}",
            fci.len()
        )));
    }
    Ok(entries)
}

/// Unified RTCP AVPF feedback packet enum (covers PT=205 RTPFB and PT=206 PSFB).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rtcp_feedback_packet", spec = media_standards::RFC4585, syntax = "6.1")]
#[wire_transient(sender_ssrc, domain = Identifier, hex, doc = "Source generating this feedback.")]
#[wire_transient(media_ssrc, domain = Identifier, hex, doc = "Media source to which the feedback applies.")]
#[wire_transient(
    fci,
    domain = Contextual,
    doc = "Feedback control information selected by packet type and format."
)]
pub enum RtcpFeedbackPacket {
    Nack(RtcpNackPacket),
    Twcc(RtcpTwccPacket),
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
    pub(super) fn validate(&self) -> Result<(), RtpError> {
        match self {
            Self::Remb(packet) => packet.ssrc_count().map(|_| ()),
            Self::Twcc(packet) => packet.checked_status_count().map(|_| ()),
            _ => Ok(()),
        }
    }

    pub fn sender_ssrc(&self) -> u32 {
        match self {
            Self::Nack(p) => p.sender_ssrc,
            Self::Twcc(p) => p.sender_ssrc,
            Self::Pli(p) => p.sender_ssrc,
            Self::Fir(p) => p.sender_ssrc,
            Self::Remb(p) => p.sender_ssrc,
            Self::Unknown { sender_ssrc, .. } => *sender_ssrc,
        }
    }

    pub fn media_ssrc(&self) -> u32 {
        match self {
            Self::Nack(p) => p.media_ssrc,
            Self::Twcc(p) => p.media_ssrc,
            Self::Pli(p) => p.media_ssrc,
            Self::Fir(p) => p.media_ssrc,
            Self::Remb(p) => p.media_ssrc,
            Self::Unknown { media_ssrc, .. } => *media_ssrc,
        }
    }
}

impl RtcpPacketSizeTrait for RtcpFeedbackPacket {
    fn raw_encoded_len(&self) -> usize {
        match self {
            Self::Nack(p) => p.raw_encoded_len(),
            Self::Twcc(p) => p.raw_encoded_len(),
            Self::Pli(p) => p.raw_encoded_len(),
            Self::Fir(p) => p.raw_encoded_len(),
            Self::Remb(p) => p.raw_encoded_len(),
            Self::Unknown { fci, .. } => PREFIX_LEN + fci.len(),
        }
    }

    fn get_header(&self) -> RtcpCommonHeader {
        match self {
            Self::Nack(p) => p.get_header(),
            Self::Twcc(p) => p.get_header(),
            Self::Pli(p) => p.get_header(),
            Self::Fir(p) => p.get_header(),
            Self::Remb(p) => p.get_header(),
            Self::Unknown { header, .. } => *header,
        }
    }
}

impl WireInspectWith<RtcpCommonHeader> for RtcpFeedbackPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let sender_ssrc = cursor.u32_be(f.sender_ssrc)?;
        let media_ssrc = cursor.u32_be(f.media_ssrc)?;
        let fci_bytes = cursor.remaining_bytes(f.fci);

        let feedback = match FeedbackFormat(header.payload_type, header.count) {
            nack::NACK => Some(Self::Nack(RtcpNackPacket {
                header,
                sender_ssrc,
                media_ssrc,
                entries: NackEntry::decode_fci(&fci_bytes)?,
            })),
            twcc::TWCC => Some(Self::Twcc(RtcpTwccPacket::decode_fci(
                header,
                sender_ssrc,
                media_ssrc,
                &fci_bytes,
            )?)),
            keyframe::PLI => Some(Self::Pli(RtcpPliPacket {
                header,
                sender_ssrc,
                media_ssrc,
            })),
            keyframe::FIR => Some(Self::Fir(RtcpFirPacket {
                header,
                sender_ssrc,
                media_ssrc,
                entries: FirEntry::decode_fci(&fci_bytes)?,
            })),
            remb::REMB => RtcpRembPacket::decode_fci(header, sender_ssrc, media_ssrc, &fci_bytes)
                .map(Self::Remb),
            _ => None,
        };
        Ok(feedback.unwrap_or(Self::Unknown {
            header,
            sender_ssrc,
            media_ssrc,
            fci: fci_bytes,
        }))
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpFeedbackPacket {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for RtcpFeedbackPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Nack(p) => p.encode(writer),
            Self::Twcc(p) => p.encode(writer),
            Self::Pli(p) => p.encode(writer),
            Self::Fir(p) => p.encode(writer),
            Self::Remb(p) => p.encode(writer),
            Self::Unknown {
                header,
                sender_ssrc,
                media_ssrc,
                fci,
            } => {
                let raw = self.raw_encoded_len();
                let mut header = *header;
                header.length = RtcpCommonHeader::checked_length(raw)?;
                header.padding = rtp_need_padding(raw);
                write_prefix(writer, header, *sender_ssrc, *media_ssrc)?;
                writer.write_slice(fci);
                rtp_write_padding(writer, raw);
                Ok(())
            }
        }
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
