use iana_formats::rtp_parameters::{
    RTCP_PT_APP, RTCP_PT_BYE, RTCP_PT_PSFB, RTCP_PT_RR, RTCP_PT_RTPFB, RTCP_PT_SDES, RTCP_PT_SR,
    RtcpPacketType,
};
use wire_codec::InspectLabel;

use crate::errors::RtpError;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, InspectLabel)]
pub enum RtcpPayloadType {
    #[default]
    SenderReport = RTCP_PT_SR,
    ReceiverReport = RTCP_PT_RR,
    SourceDescription = RTCP_PT_SDES,
    Bye = RTCP_PT_BYE,
    App = RTCP_PT_APP,
    /// RFC 4585 Transport Layer Feedback (RTPFB)
    TransportLayerFeedback = RTCP_PT_RTPFB,
    /// RFC 4585 Payload-Specific Feedback (PSFB)
    PayloadSpecificFeedback = RTCP_PT_PSFB,
}

impl TryFrom<u8> for RtcpPayloadType {
    type Error = RtpError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            RTCP_PT_SR => Ok(Self::SenderReport),
            RTCP_PT_RR => Ok(Self::ReceiverReport),
            RTCP_PT_SDES => Ok(Self::SourceDescription),
            RTCP_PT_BYE => Ok(Self::Bye),
            RTCP_PT_APP => Ok(Self::App),
            RTCP_PT_RTPFB => Ok(Self::TransportLayerFeedback),
            RTCP_PT_PSFB => Ok(Self::PayloadSpecificFeedback),
            _ => Err(RtpError::UnknownRtcpPayloadType(value)),
        }
    }
}

impl From<RtcpPayloadType> for u8 {
    fn from(value: RtcpPayloadType) -> Self {
        value as u8
    }
}

impl From<RtcpPayloadType> for RtcpPacketType {
    fn from(value: RtcpPayloadType) -> Self {
        match value {
            RtcpPayloadType::SenderReport => Self::SR,
            RtcpPayloadType::ReceiverReport => Self::RR,
            RtcpPayloadType::SourceDescription => Self::SDES,
            RtcpPayloadType::Bye => Self::BYE,
            RtcpPayloadType::App => Self::APP,
            RtcpPayloadType::TransportLayerFeedback => Self::RTPFB,
            RtcpPayloadType::PayloadSpecificFeedback => Self::PSFB,
        }
    }
}
