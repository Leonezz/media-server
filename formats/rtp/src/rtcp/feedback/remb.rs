use wire_codec::{ByteWriter, WireEncode};

use crate::errors::RtpError;

use super::{
    FeedbackFormat, PREFIX_LEN, RtcpCommonHeader, RtcpPacketSizeTrait, RtcpPayloadType,
    write_prefix,
};

pub const PSFB_FMT_REMB: u8 = 15;
pub const REMB_UNIQUE_ID: &[u8; 4] = b"REMB";

pub(super) const REMB: FeedbackFormat =
    FeedbackFormat(RtcpPayloadType::PayloadSpecificFeedback, PSFB_FMT_REMB);
const REMB_PREFIX_LEN: usize = PREFIX_LEN + 8;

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
        let header = REMB.header(REMB_PREFIX_LEN + ssrcs.len() * 4);
        Self {
            header,
            sender_ssrc,
            media_ssrc: 0,
            bitrate_bps,
            ssrcs,
        }
    }

    pub(super) fn decode_fci(
        header: RtcpCommonHeader,
        sender_ssrc: u32,
        media_ssrc: u32,
        fci: &[u8],
    ) -> Option<Self> {
        let body = fci.strip_prefix(REMB_UNIQUE_ID)?;
        let (&[count, high, mid, low], list) = body.split_first_chunk::<4>()?;
        let exp = high >> 2;
        let mantissa = u32::from_be_bytes([0, high & 0x03, mid, low]);
        // Keep complete SSRCs when the announced list is truncated.
        let (words, _) = list.as_chunks::<4>();
        let ssrcs = words
            .iter()
            .take(usize::from(count))
            .copied()
            .map(u32::from_be_bytes)
            .collect();
        Some(Self {
            header,
            sender_ssrc,
            media_ssrc,
            bitrate_bps: Self::decode_bitrate(exp, mantissa),
            ssrcs,
        })
    }

    pub(super) fn ssrc_count(&self) -> Result<u8, RtpError> {
        u8::try_from(self.ssrcs.len())
            .map_err(|_| RtpError::InvalidRtcpFeedback("REMB exceeds 255 SSRCs".into()))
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
    fn raw_encoded_len(&self) -> usize {
        REMB_PREFIX_LEN + self.ssrcs.len() * 4
    }

    fn get_header(&self) -> RtcpCommonHeader {
        REMB.update(self.header, self.raw_encoded_len())
    }
}

impl WireEncode for RtcpRembPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = self.ssrc_count()?;
        write_prefix(writer, self.get_header(), self.sender_ssrc, self.media_ssrc)?;
        writer.write_slice(REMB_UNIQUE_ID);
        let (exp, mantissa) = Self::encode_bitrate(self.bitrate_bps);
        writer.write_u8(count);
        writer.write_u8((exp << 2) | ((mantissa >> 16) as u8 & 0x03));
        writer.write_u8(((mantissa >> 8) & 0xFF) as u8);
        writer.write_u8((mantissa & 0xFF) as u8);
        for &ssrc in &self.ssrcs {
            writer.write_u32_be(ssrc);
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
