use crate::errors::RtpError;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtcpPayloadType {
    #[default]
    SenderReport = 200,
    ReceiverReport = 201,
    SourceDescription = 202,
    Bye = 203,
    App = 204,
    /// RFC 4585 Transport Layer Feedback (RTPFB)
    TransportLayerFeedback = 205,
    /// RFC 4585 Payload-Specific Feedback (PSFB)
    PayloadSpecificFeedback = 206,
}

impl TryFrom<u8> for RtcpPayloadType {
    type Error = RtpError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            200 => Ok(Self::SenderReport),
            201 => Ok(Self::ReceiverReport),
            202 => Ok(Self::SourceDescription),
            203 => Ok(Self::Bye),
            204 => Ok(Self::App),
            205 => Ok(Self::TransportLayerFeedback),
            206 => Ok(Self::PayloadSpecificFeedback),
            _ => Err(RtpError::UnknownRtcpPayloadType(value)),
        }
    }
}

impl From<RtcpPayloadType> for u8 {
    fn from(value: RtcpPayloadType) -> Self {
        value as u8
    }
}
