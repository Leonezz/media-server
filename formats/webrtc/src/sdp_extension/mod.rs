pub mod rfc4585;
pub mod rfc5576;
pub mod rfc5761;
pub mod rfc8122;
pub mod rfc8285;
pub mod rfc8445;
pub mod rfc8830;
pub mod rfc8840;
pub mod rfc8843;
pub mod rfc8851;
pub mod rfc8853;

#[cfg(test)]
mod tests {
    use super::{
        rfc4585::RtcpFb,
        rfc5576::Ssrc,
        rfc5761::RtcpMux,
        rfc8122::{Fingerprint, Setup, SetupRole},
        rfc8285::ExtMap,
        rfc8445::{
            Candidate, CandidateAddress, CandidateType, IceOption, IceOptions, IcePwd, IceUfrag,
        },
        rfc8830::Msid,
        rfc8843::{Group, Mid},
    };
    use sdp_formats::session::{SDPAttrManager, Sdp};
    use std::io::Cursor;
    use utils::traits::reader::ReadFrom;

    #[test]
    fn test_parse_realistic_webrtc_offer_sdp() {
        let raw_sdp = "\
v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=msid-semantic: WMS stream1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=ice-ufrag:ufrag1234\r\n\
a=ice-pwd:supersecretpassword123456\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD\r\n\
a=setup:actpass\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=rtpmap:96 H264/90000\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtcp-fb:96 nack pli\r\n\
a=ssrc:12345678 cname:obs-client\r\n\
a=msid:stream1 video0\r\n\
a=candidate:1 1 udp 2122260223 192.168.1.10 50000 typ host\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
";
        let sdp = Sdp::read_from(&mut Cursor::new(raw_sdp.as_bytes())).unwrap();

        let group = sdp.get_extension_attr::<Group>().unwrap();
        assert!(group.is_bundle());
        assert_eq!(group.mids, vec!["0", "1"]);

        let video = &sdp.media_description[0];
        assert_eq!(
            video.get_extension_attr::<Mid>().unwrap(),
            Mid("0".to_owned())
        );
        assert!(video.get_extension_attr::<RtcpMux>().is_some());
        assert_eq!(
            video.get_extension_attr::<IceUfrag>().unwrap(),
            IceUfrag("ufrag1234".to_owned())
        );
        assert_eq!(
            video.get_extension_attr::<IcePwd>().unwrap(),
            IcePwd("supersecretpassword123456".to_owned())
        );
        assert_eq!(
            video.get_extension_attr::<IceOptions>().unwrap(),
            IceOptions(vec![IceOption::Trickle])
        );
        assert_eq!(
            video.get_extension_attr::<Fingerprint>().unwrap(),
            Fingerprint::sha256("AA:BB:CC:DD")
        );
        assert_eq!(
            video.get_extension_attr::<Setup>().unwrap(),
            Setup(SetupRole::Actpass)
        );
        assert_eq!(
            video.get_extension_attr::<ExtMap>().unwrap(),
            ExtMap::new(1, "urn:ietf:params:rtp-hdrext:sdes:mid")
        );

        let fbs = video.get_all_extension_attr::<RtcpFb>();
        assert_eq!(fbs, vec![RtcpFb::nack(96), RtcpFb::nack_pli(96)]);

        let ssrc = video.get_extension_attr::<Ssrc>().unwrap();
        assert_eq!(ssrc, Ssrc::cname(12345678, "obs-client"));

        let msid = video.get_extension_attr::<Msid>().unwrap();
        assert_eq!(msid.id, "stream1");
        assert_eq!(msid.appdata.as_deref(), Some("video0"));

        let cand = video.get_extension_attr::<Candidate>().unwrap();
        assert_eq!(
            cand.connection_address,
            CandidateAddress::Ip("192.168.1.10".parse().unwrap())
        );
        assert_eq!(cand.port, 50000);
        assert_eq!(cand.candidate_type, CandidateType::Host);
    }
}
