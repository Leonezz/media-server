use std::net::Ipv4Addr;

use sdp_formats::{
    builder::SdpBuilder,
    session::{SDPAddrType, SDPConnectionInformation, SDPNetType, SDPOrigin, SDPTimeInformation},
};

pub mod control;
pub mod mtag;
pub mod range;

/// Common SDP fields for RTSP DESCRIBE and ANNOUNCE. SETUP will negotiate
/// the actual transport addresses for the individual media streams.
pub fn presentation_sdp(session_name: String) -> SdpBuilder {
    let address = Ipv4Addr::UNSPECIFIED;
    SdpBuilder::new(
        SDPOrigin {
            user_name: "-".to_owned(),
            session_id: 0,
            session_version: 0,
            net_type: SDPNetType::IN,
            addr_type: SDPAddrType::IP4,
            unicast_address: address.to_string(),
        },
        session_name,
        SDPTimeInformation::permanent(),
    )
    .connection_info(SDPConnectionInformation::unicast(address.into()))
    .attribute_extension(control::RtspSDPControl::Asterisk)
}
