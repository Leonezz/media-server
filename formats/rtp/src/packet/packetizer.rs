use super::RtpTrivialPacket;
use crate::header::RtpHeader;
use tokio_util::bytes::{Bytes, BytesMut};

#[derive(Debug, Default)]
pub struct RtpTrivialPacketBuilder {
    header: RtpHeader,
    payload: BytesMut,
}

impl RtpTrivialPacketBuilder {
    pub fn header(mut self, header: RtpHeader) -> Self {
        self.header = header;
        self
    }

    pub fn version(mut self, version: u8) -> Self {
        self.header.version = version;
        self
    }

    pub fn payload(mut self, payload: &[u8]) -> Self {
        self.payload.extend_from_slice(payload);
        self
    }

    pub fn build(self) -> RtpTrivialPacket {
        RtpTrivialPacket::new(self.header, self.payload.freeze())
    }
}

/// Pure codec-level RTP payloadizer contract (for H.264 / HEVC / VP8 / VP9 / AV1 / Opus / AAC).
///
/// Splits a single media frame into `(marker_bit, rtp_payload_bytes)` chunks bounded by
/// `max_payload_len`, decoupled from RTP sequence numbers, SSRC, or RTP header extensions.
pub trait RtpPayloadizer {
    type Frame;
    type Error;

    fn payloadize(
        &mut self,
        frame: Self::Frame,
        max_payload_len: usize,
        out: &mut Vec<(bool, Bytes)>,
    ) -> Result<(), Self::Error>;
}

pub fn wallclock_to_rtp_timestamp(
    ts_ms: u64,
    base_wallclock_ms: u64,
    base_rtp_ts: u64,
    clockrate: u64,
) -> u64 {
    let delta_ms = ts_ms.saturating_sub(base_wallclock_ms);
    let delta_rtp = (u128::from(delta_ms) * u128::from(clockrate) / 1000) as u64;
    base_rtp_ts.wrapping_add(delta_rtp)
}

#[cfg(feature = "codecs")]
pub use media::*;

#[cfg(feature = "codecs")]
mod media {
    use crate::{errors::RtpError, header::RtpHeader, packet::RtpTrivialPacket};
    use codec_h264::nalu::NalUnit;
    use codec_hevc::nalu::HevcNalUnit;
    use tokio_util::bytes::Bytes;

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerH264Item {
        pub nalus: Vec<NalUnit>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerHevcItem {
        pub nalus: Vec<HevcNalUnit>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerVp8Item {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerVp9Item {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerAv1Item {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerAACItem {
        pub access_units: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerOpusItem {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub enum RtpPacketizerVideoItem {
        H264(RtpTrivialPacketizerH264Item),
        Hevc(RtpTrivialPacketizerHevcItem),
        Av1(RtpTrivialPacketizerAv1Item),
        Vp8(RtpTrivialPacketizerVp8Item),
        Vp9(RtpTrivialPacketizerVp9Item),
    }

    #[derive(Debug)]
    pub enum RtpPacketizerAudioItem {
        AAC(RtpTrivialPacketizerAACItem),
        Opus(RtpTrivialPacketizerOpusItem),
    }

    #[derive(Debug)]
    pub enum RtpPacketizerItem {
        Video(RtpPacketizerVideoItem),
        Audio(RtpPacketizerAudioItem),
    }

    /// Object-safe runtime RTP packetizer contract for dynamic per-track dispatch in RTSP/WebRTC.
    pub trait RtpTrivialPacketPacketizer {
        fn set_rtp_header(&mut self, header: RtpHeader);
        fn set_frame_timestamp(&mut self, timestamp: u64);
        fn get_rtp_clockrate(&self) -> u64;
        fn rtp_header(&self) -> &RtpHeader;
        fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError>;
        fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError>;
    }
}
