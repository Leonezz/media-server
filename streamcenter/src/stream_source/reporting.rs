//! Only approved, bounded classifications enter the media event schema.
//! An arbitrary protocol label can contain private transport information.
use media_events::{Consumer, Publisher};

use super::{PlayProtocol, PublishProtocol};

impl From<&PublishProtocol> for Publisher {
    fn from(protocol: &PublishProtocol) -> Self {
        match protocol {
            PublishProtocol::RTMP => Self::Rtmp,
            PublishProtocol::RTSP => Self::Rtsp,
            PublishProtocol::WebRTC => Self::WebRtc,
            PublishProtocol::MoQ => Self::Moq,
            PublishProtocol::CmafIngest => Self::CmafIngest,
            PublishProtocol::SRT => Self::Srt,
            PublishProtocol::RIST => Self::Rist,
            PublishProtocol::Gb28181 => Self::Gb28181,
            PublishProtocol::Relay(session) => Self::RelayPull(*session),
            PublishProtocol::Custom(_) => Self::Other,
        }
    }
}

impl From<&PlayProtocol> for Consumer {
    fn from(protocol: &PlayProtocol) -> Self {
        match protocol {
            PlayProtocol::RTMP => Self::Rtmp,
            PlayProtocol::HTTPFLV => Self::HttpFlv,
            PlayProtocol::HTTPFMP4 => Self::HttpFmp4,
            PlayProtocol::CmafPackager => Self::CmafPackager,
            PlayProtocol::RTSP => Self::Rtsp,
            PlayProtocol::WebRTC => Self::WebRtc,
            PlayProtocol::MoQ => Self::Moq,
            PlayProtocol::SRT => Self::Srt,
            PlayProtocol::RIST => Self::Rist,
            PlayProtocol::Relay(session) => Self::RelayPush(*session),
            PlayProtocol::Custom(_) => Self::Other,
        }
    }
}
