use std::net::Ipv4Addr;

use sdp_formats::{
    attributes::extension::SdpAttributeExtension,
    session::{RtpMapSource, RtpPayloadSource, Sdp},
};
use webrtc_formats::sdp_extension::rfc8285::EXTMAP_URI_TRANSPORT_WIDE_CC;

use super::*;

const SAMPLE_OFFER: &str = "\
v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=ice-options:trickle\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 102 103\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:obsUfrag\r\n\
a=ice-pwd:obsPassword12345678901234\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:103 rtx/90000\r\n\
a=fmtp:103 apt=102;rtx-time=3000\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=ssrc-group:FID 111111 222222\r\n\
a=ssrc:111111 cname:obs-client\r\n\
a=ssrc:222222 cname:obs-client\r\n\
a=candidate:1 1 udp 2122260223 192.168.1.10 50000 typ host\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:obsUfrag\r\n\
a=ice-pwd:obsPassword12345678901234\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n";

#[test]
fn rtsp_h266_never_becomes_a_webrtc_candidate_or_preference() {
    use crate::errors::WebRtcProtoError;

    for codec in [VideoCodecCommon::VVC, VideoCodecCommon::AV2] {
        assert!(matches!(
            webrtc_video_codec(codec),
            Err(WebRtcProtoError::UnsupportedVideo(id)) if id == codec
        ));
    }
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let explicit = build_whip_client_offer(WhipClientOfferParams {
        local_ufrag: "cliUfrag",
        local_pwd: "cliPassword1234567890123",
        cert_fingerprint: fp,
        local_candidates: &[],
        stream_id: "camera",
        video_codec: Some(RtpVideoCodec::H266),
        video_fmtp: None,
        enable_video_rtx: false,
        simulcast_layers: &[],
        audio_codec: None,
        enable_trickle: false,
    });
    assert!(matches!(
        explicit,
        Err(WebRtcProtoError::UnsupportedVideo(VideoCodecCommon::VVC))
    ));
    let offer = SAMPLE_OFFER.replace("96 VP8/90000", "96 H266/90000");
    let negotiated = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &offer,
        local_ufrag: "srvUfrag",
        local_pwd: "srvPassword1234567890123",
        cert_fingerprint: fp,
        candidate_ips: &[],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    let track = negotiated.video.unwrap();
    assert_eq!(
        (track.payload_type, track.codec),
        (102, RtpVideoCodec::H264)
    );
}

#[test]
fn whip_rejects_unsupported_audio_with_video_and_accepts_an_opus_alternative() {
    use crate::errors::WebRtcProtoError;
    use codec_common::audio::AudioCodecCommon;
    use yams_diagnostics::Diagnostic;

    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let negotiate = |offer_sdp: &str| {
        negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp,
            local_ufrag: "srvUfrag",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
    };
    for (codec, map) in [
        (RtpAudioCodec::Mpa, "MPA/90000"),
        (RtpAudioCodec::Ac3, "ac3/48000/6"),
        (RtpAudioCodec::Mpeg4Generic, "mpeg4-generic/48000/2"),
    ] {
        let offer = build_whip_client_offer(WhipClientOfferParams {
            local_ufrag: "cliUfrag",
            local_pwd: "cliPassword1234567890123",
            cert_fingerprint: fp,
            local_candidates: &[],
            stream_id: "camera",
            video_codec: Some(RtpVideoCodec::Vp8),
            video_fmtp: None,
            enable_video_rtx: false,
            simulcast_layers: &[],
            audio_codec: Some(codec),
            enable_trickle: false,
        });
        let unsupported = SAMPLE_OFFER.replace("opus/48000/2", map);
        for err in [offer.unwrap_err(), negotiate(&unsupported).unwrap_err()] {
            assert!(matches!(
                err,
                WebRtcProtoError::UnsupportedWhipAudio(c) if c == AudioCodecCommon::from(codec)
            ));
            assert_eq!(
                err.diagnostic().unwrap().code(),
                "webrtc.unsupported_whip_audio"
            );
        }
        let alternatives = SAMPLE_OFFER.replace("SAVPF 111", "SAVPF 119 111").replace(
            "a=rtpmap:111",
            &format!("a=rtpmap:119 {map}\r\na=rtpmap:111"),
        );
        let answer = negotiate(&alternatives).unwrap();
        assert!(answer.video.is_some());
        assert_eq!(answer.audio.unwrap().codec, RtpAudioCodec::Opus);
    }
    let static_mpa = SAMPLE_OFFER
        .replace("SAVPF 111", "SAVPF 14")
        .replace("a=rtpmap:111 opus/48000/2\r\n", "");
    assert!(matches!(
        negotiate(&static_mpa),
        Err(WebRtcProtoError::UnsupportedWhipAudio(
            AudioCodecCommon::MP3
        ))
    ));
}

#[test]
fn test_negotiate_whip_and_whep_answer_bundle_and_tcp_candidates() {
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

    let whip = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: SAMPLE_OFFER,
        local_ufrag: "srvUfrag",
        local_pwd: "srvPassword1234567890123",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: Some(crate::transport::TcpPorts {
            v4: Some(8000),
            v6: Some(8000),
        }),
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();

    assert_eq!(whip.remote_ufrag, "obsUfrag");
    assert_eq!(whip.remote_candidates.len(), 1);
    assert!(whip.answer_sdp.contains("a=ice-lite"));
    assert!(whip.answer_sdp.contains("a=ice-options:trickle"));
    assert!(whip.answer_sdp.contains("tcptype passive"));
    assert!(
        whip.answer_sdp
            .contains("m=video 9 UDP/TLS/RTP/SAVPF 102 103")
    );
    assert!(whip.answer_sdp.contains("a=rtpmap:103 rtx/90000"));
    assert!(whip.answer_sdp.contains("a=fmtp:103 apt=102;rtx-time=3000"));
    let whip_v = whip.video.as_ref().unwrap();
    assert_eq!(whip_v.remote_ssrc, Some(111111));
    assert_eq!(whip_v.rtx.unwrap().payload_type, 103);
    assert_eq!(whip_v.rtx.unwrap().remote_ssrc, Some(222222));

    let parsed = Sdp::reader().read_from(&whip.answer_sdp).unwrap();
    let m0_cands = parsed.media_description[0]
        .attributes
        .iter()
        .filter(|a| Candidate::try_from_attr(a).is_ok())
        .count();
    let m1_cands = parsed.media_description[1]
        .attributes
        .iter()
        .filter(|a| Candidate::try_from_attr(a).is_ok())
        .count();
    assert_eq!(m0_cands, 2);
    assert_eq!(m1_cands, 0);

    let full_ans = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhepPlay,
        offer_sdp: &SAMPLE_OFFER.replace("a=sendonly", "a=recvonly"),
        local_ufrag: "srvUfrag",
        local_pwd: "srvPassword1234567890123",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Full,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    assert!(!full_ans.answer_sdp.contains("a=ice-lite"));
    assert!(
        full_ans
            .answer_sdp
            .contains("a=msid-semantic: WMS yams-srvUfrag")
    );
    assert!(full_ans.answer_sdp.contains("a=msid:yams-srvUfrag video-0"));
    assert!(full_ans.answer_sdp.contains("a=msid:yams-srvUfrag audio-1"));
    let full_v = full_ans.video.as_ref().unwrap();
    let full_rtx = full_v.rtx.unwrap();
    assert_ne!(full_ans.local_cname, "yams-srvUfrag");
    for ssrc in [
        full_v.ssrc,
        full_rtx.ssrc,
        full_ans.audio.as_ref().unwrap().ssrc,
    ] {
        assert!(
            full_ans
                .answer_sdp
                .contains(&format!("a=ssrc:{ssrc} cname:{}\r\n", full_ans.local_cname))
        );
    }
    assert!(full_ans.answer_sdp.contains(&format!(
        "a=ssrc-group:FID {} {}",
        full_v.ssrc, full_rtx.ssrc
    )));
    assert!(full_ans.answer_sdp.contains(&format!(
        "a=ssrc:{} msid:yams-srvUfrag video-0",
        full_v.ssrc
    )));
    assert!(
        !full_ans
            .answer_sdp
            .contains(&format!("a=ssrc:{} msid:", full_rtx.ssrc))
    );
}

#[test]
fn test_whep_server_offer_and_apply_client_answer() {
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

    let mut offer_sess = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "whepSrvU",
        local_pwd: "whepSrvPwd12345678901234",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: Some(crate::transport::TcpPorts {
            v4: Some(8000),
            v6: Some(8000),
        }),
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig {
            default_stream_id: Some("live/camera:01".to_owned()),
            video_msids: Vec::new(),
            audio_msids: Vec::new(),
            ..Default::default()
        },
    })
    .unwrap();
    assert!(offer_sess.answer_sdp.contains("a=setup:actpass"));
    assert!(offer_sess.answer_sdp.contains("a=sendonly"));
    assert!(
        offer_sess
            .answer_sdp
            .contains("a=msid-semantic: WMS live-camera-01")
    );
    assert!(
        offer_sess
            .answer_sdp
            .contains("a=msid:live-camera-01 video-0")
    );
    assert!(
        offer_sess
            .answer_sdp
            .contains("m=video 9 UDP/TLS/RTP/SAVPF 96 97")
    );
    assert!(offer_sess.answer_sdp.contains("a=rtpmap:97 rtx/90000"));
    assert!(offer_sess.answer_sdp.contains("a=fmtp:97 apt=96"));
    assert!(offer_sess.answer_sdp.contains("a=ssrc-group:FID "));

    let client_answer = "\
v=0\r\n\
o=- 12345 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=ice-ufrag:cliAnsUf\r\n\
a=ice-pwd:cliAnsPwd123456789012345\r\n\
a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n\
a=setup:active\r\n\
a=rtpmap:96 H264/90000\r\n\
m=audio 0 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:1\r\n\
a=inactive\r\n";

    apply_whep_answer(&mut offer_sess, client_answer).unwrap();
    assert_eq!(offer_sess.remote_ufrag, "cliAnsUf");
    assert_eq!(offer_sess.dtls_setup, SetupRole::Passive);
    assert!(offer_sess.video.is_some());
    assert!(offer_sess.video.as_ref().unwrap().rtx.is_none());
    assert!(offer_sess.audio.is_none());
}

#[test]
fn test_rfc8830_multi_msid_no_stream_and_ssrc_fallback() {
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

    let whip_offer = "\
v=0\r\n\
o=- 1 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=msid-semantic: WMS streamA streamB\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:ufrag1\r\n\
a=ice-pwd:password1234567890123456\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=msid:streamA cam0\r\n\
a=msid:streamB cam0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:ufrag1\r\n\
a=ice-pwd:password1234567890123456\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=ssrc:777888 cname:legacy-pub\r\n\
a=ssrc:777888 msid:- mic0\r\n";

    let whip = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: whip_offer,
        local_ufrag: "srvU",
        local_pwd: "srvPassword1234567890123",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();

    assert!(whip.answer_sdp.contains("a=msid-semantic: WMS\r\n"));
    assert!(!whip.answer_sdp.contains("a=msid:"));

    let whip_v = whip.video.as_ref().unwrap();
    assert_eq!(
        whip_v.msids,
        vec![
            Msid::with_track("streamA", "cam0"),
            Msid::with_track("streamB", "cam0"),
        ]
    );
    let whip_a = whip.audio.as_ref().unwrap();
    assert_eq!(whip_a.msids, vec![Msid::no_stream("mic0")]);
    assert_eq!(
        whip.msid_semantic.to_summary_string(),
        "WMS streamA streamB"
    );

    let whep_offer = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "whepU",
        local_pwd: "whepPassword123456789012",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig {
            default_stream_id: Some("live-fallback".to_owned()),
            video_msids: whip_v.msids.clone(),
            audio_msids: whip_a.msids.clone(),
            ..Default::default()
        },
    })
    .unwrap();

    assert!(
        whep_offer
            .answer_sdp
            .contains("a=msid-semantic: WMS streamA streamB\r\n")
    );
    assert!(whep_offer.answer_sdp.contains("a=msid:streamA cam0\r\n"));
    assert!(whep_offer.answer_sdp.contains("a=msid:streamB cam0\r\n"));
    assert!(whep_offer.answer_sdp.contains("a=msid:- mic0\r\n"));
    let whep_a = whep_offer.audio.as_ref().unwrap();
    assert!(
        !whep_offer
            .answer_sdp
            .contains(&format!("a=ssrc:{} msid:", whep_a.ssrc))
    );
}

#[test]
fn test_negotiate_whip_simulcast_rfc8851_rfc8853_and_sim_fallback() {
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

    let sim_offer = "\
v=0\r\n\
o=- 77 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:simUf\r\n\
a=ice-pwd:simPassword1234567890123\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id\r\n\
a=extmap:11 urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:97 rtx/90000\r\n\
a=fmtp:97 apt=96\r\n\
a=rid:h send max-width=1280;max-height=720;max-br=2500000\r\n\
a=rid:m send max-width=640;max-height=360;max-br=800000\r\n\
a=rid:l send max-width=320;max-height=180;max-br=250000\r\n\
a=simulcast:send h;m;~l\r\n";

    let negotiate = |offer_sdp: &str| {
        negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp,
            local_ufrag: "srvU",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap()
    };

    let whip = negotiate(sim_offer);
    assert_eq!(whip.extmap.rtp_stream_id, Some(10));
    assert_eq!(whip.extmap.repaired_rtp_stream_id, Some(11));
    assert!(
        whip.answer_sdp
            .contains("a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id\r\n")
    );
    assert!(
        whip.answer_sdp
            .contains("a=extmap:11 urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id\r\n")
    );
    assert!(whip.answer_sdp.contains("a=rid:h recv\r\n"));
    assert!(whip.answer_sdp.contains("a=rid:m recv\r\n"));
    assert!(whip.answer_sdp.contains("a=rid:l recv\r\n"));
    assert!(whip.answer_sdp.contains("a=simulcast:recv h;m;~l\r\n"));

    let layers = &whip.video.as_ref().unwrap().simulcast_layers;
    assert_eq!(layers.len(), 3);
    assert_eq!(layers[0].rid, "h");
    assert_eq!(layers[0].max_width, Some(1280));
    assert!(!layers[0].paused);
    assert_eq!(layers[2].rid, "l");
    assert!(layers[2].paused);

    // An invalid RID cannot claim its slot or shift the remaining SIM bindings.
    let partial = negotiate(&format!(
        "{}a=ssrc-group:SIM 1001 2001 3001\r\n",
        sim_offer.replace("a=rid:m send ", "a=rid:m SeNd ")
    ));
    let video = partial.video.unwrap();
    assert!(video.rids.iter().map(|r| r.id.as_str()).eq(["h", "l"]));
    assert!(
        video
            .simulcast_layers
            .iter()
            .map(|l| (l.rid.as_str(), l.ssrc))
            .eq([("h", Some(1001)), ("l", Some(3001))])
    );
    assert!(!partial.answer_sdp.contains("a=rid:m "));
    assert!(partial.answer_sdp.contains("a=simulcast:recv h;~l\r\n"));

    let (prefix, _) = sim_offer.split_once("a=rid:").unwrap();
    let ids: Vec<_> = (0..=MAX_SIMULCAST_LAYERS)
        .map(|i| format!("r{i}"))
        .collect();
    let declarations: String = ids
        .iter()
        .map(|id| format!("a=rid:{id} send\r\n"))
        .collect();
    let offer = format!(
        "{prefix}{declarations}a=simulcast:send {}\r\n",
        ids.join(";")
    );
    let bounded = negotiate(&offer);
    let video = bounded.video.unwrap();
    assert_eq!(video.simulcast_layers.len(), MAX_SIMULCAST_LAYERS);
    assert_eq!(video.rids.len(), MAX_SIMULCAST_LAYERS);
    assert_eq!(video.simulcast.unwrap().send.len(), MAX_SIMULCAST_LAYERS);
    assert!(
        !bounded
            .answer_sdp
            .contains(&format!("a=rid:r{MAX_SIMULCAST_LAYERS} "))
    );

    let sources = (1..=MAX_SIMULCAST_LAYERS + 1)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let fallback = negotiate(&format!("{prefix}a=ssrc-group:SIM {sources}\r\n"));
    let video = fallback.video.unwrap();
    assert_eq!(video.simulcast_layers.len(), MAX_SIMULCAST_LAYERS);
    assert!(video.rids.is_empty());

    // A rejected simulcast attribute still permits independent SIM sources.
    let rejected = negotiate(&format!(
        "{}a=ssrc-group:SIM {sources}\r\n",
        sim_offer.replace("a=simulcast:send ", "a=simulcast:SEND ")
    ));
    let track = rejected.video.unwrap();
    assert_eq!(track.simulcast_layers, video.simulcast_layers);
    assert!(track.simulcast.is_none() && track.rids.is_empty());
    assert!(!rejected.answer_sdp.contains("a=rid:"));
    assert!(!rejected.answer_sdp.contains("a=simulcast:"));
}

#[test]
fn whip_single_rid_needs_one_declared_sender_and_a_compatible_stream_id_extension() {
    use webrtc_formats::sdp_extension::rfc8285::EXTMAP_URI_RTP_STREAM_ID;

    for (ext, declarations, accepted) in [
        ("4", "a=rid:f send\r\n", true),
        ("4/sendonly", "a=rid:f send\r\n", true),
        ("4/sendrecv", "a=rid:f send\r\n", true),
        ("", "a=rid:f send\r\n", false),
        ("4/recvonly", "a=rid:f send\r\n", false),
        ("4/inactive", "a=rid:f send\r\n", false),
        ("4", "a=rid:f recv\r\n", false),
        ("4", "a=rid:f SEND\r\n", false),
        ("4", "a=rid:f send\r\na=simulcast:SeNd f\r\n", false),
        ("4", "a=rid:f send\r\na=rid:h send\r\n", false),
        ("4", "a=rid:f send\r\na=rid:f send\r\n", false),
        ("4", "a=rid:f send pt=97\r\n", false),
        ("4", "a=rid:f send\r\na=simulcast:send h\r\n", false),
        (
            "4",
            "a=rid:f send\r\na=ssrc-group:SIM 111111 222222\r\n",
            false,
        ),
    ] {
        let extmap = if ext.is_empty() {
            String::new()
        } else {
            format!("a=extmap:{ext} {EXTMAP_URI_RTP_STREAM_ID}\r\n")
        };
        let offer =
            SAMPLE_OFFER.replace("a=mid:0\r\n", &format!("a=mid:0\r\n{extmap}{declarations}"));
        let peer = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        }).unwrap();
        let video = peer.video.unwrap();
        assert!(video.simulcast.is_none());
        assert_eq!(
            video.simulcast_layers.len(),
            if declarations.contains("ssrc-group:SIM") {
                2
            } else {
                0
            }
        );
        assert_eq!(
            video.rids.len(),
            usize::from(accepted),
            "{ext} {declarations}"
        );
        assert_eq!(
            peer.answer_sdp.matches("a=rid:").count(),
            usize::from(accepted)
        );
        if accepted {
            assert_eq!(video.rids[0].id, "f");
            assert_eq!(peer.extmap.rtp_stream_id, Some(4));
            assert!(peer.answer_sdp.contains("a=rid:f recv\r\n"));
            assert!(
                peer.answer_sdp
                    .contains(&format!("a=extmap:4 {EXTMAP_URI_RTP_STREAM_ID}\r\n"))
            );
        }
        assert!(!peer.answer_sdp.contains("a=simulcast:"));
    }
}

#[test]
fn test_vp8_whip_and_whep_offer_negotiation() {
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

    let vp8_offer = "\
v=0\r\n\
o=- 99 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 98 99\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:vp8Uf\r\n\
a=ice-pwd:vp8Password1234567890123\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:98 VP8/90000\r\n\
a=rtpmap:99 rtx/90000\r\n\
a=fmtp:99 apt=98\r\n";

    let whip = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: vp8_offer,
        local_ufrag: "srvU",
        local_pwd: "srvPassword1234567890123",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();

    let v = whip.video.as_ref().unwrap();
    assert_eq!(v.codec, RtpVideoCodec::Vp8);
    assert_eq!(v.payload_type, 98);
    assert_eq!(v.rtx.map(|r| r.payload_type), Some(99));
    assert!(whip.answer_sdp.contains("a=rtpmap:98 VP8/90000\r\n"));
    assert!(!whip.answer_sdp.contains("H264"));

    let whep_offer = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "whepU",
        local_pwd: "whepPassword123456789012",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(VideoCodecCommon::VP8),
            ..Default::default()
        },
    })
    .unwrap();
    assert_eq!(whep_offer.video.as_ref().unwrap().codec, RtpVideoCodec::Vp8);
    assert!(whep_offer.answer_sdp.contains("a=rtpmap:98 VP8/90000\r\n"));

    let whep_vp9 = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "whepU9",
        local_pwd: "whepPassword123456789012",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(VideoCodecCommon::VP9),
            ..Default::default()
        },
    })
    .unwrap();
    assert_eq!(whep_vp9.video.as_ref().unwrap().codec, RtpVideoCodec::Vp9);
    assert!(whep_vp9.answer_sdp.contains("a=rtpmap:100 VP9/90000\r\n"));
    assert!(whep_vp9.answer_sdp.contains("a=fmtp:100 profile-id=0\r\n"));

    let whep_hevc = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "whepU265",
        local_pwd: "whepPassword123456789012",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(VideoCodecCommon::HEVC),
            ..Default::default()
        },
    })
    .unwrap();
    assert_eq!(whep_hevc.video.as_ref().unwrap().codec, RtpVideoCodec::H265);
    assert!(whep_hevc.answer_sdp.contains("a=rtpmap:104 H265/90000\r\n"));

    let whep_av1 = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "whepUAv1",
        local_pwd: "whepPassword123456789012",
        cert_fingerprint: fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(VideoCodecCommon::AV1),
            ..Default::default()
        },
    })
    .unwrap();
    assert_eq!(whep_av1.video.as_ref().unwrap().codec, RtpVideoCodec::Av1);
    assert!(whep_av1.answer_sdp.contains("a=rtpmap:106 AV1/90000\r\n"));
    assert!(
        whep_av1
            .answer_sdp
            .contains("a=fmtp:106 level-idx=8;profile=0;tier=0\r\n")
    );
}

#[test]
fn whip_simulcast_answer_rejects_inconsistent_layers_before_commit() {
    use crate::errors::WebRtcProtoError;
    use sdp_formats::errors::SDPError;

    let fp = "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99";
    let layers = [
        WhipSimulcastLayerSpec::new("l", 1001, Some(1002)),
        WhipSimulcastLayerSpec::new("h", 2001, Some(2002)).with_resolution(1280, 720, None),
    ];
    let mut offer = build_whip_client_offer_with_extensions(
        WhipClientOfferParams {
            local_ufrag: "cliU",
            local_pwd: "cliPassword12345678901234",
            cert_fingerprint: fp,
            local_candidates: &[],
            stream_id: "sim",
            video_codec: Some(RtpVideoCodec::H264),
            video_fmtp: None,
            enable_video_rtx: true,
            simulcast_layers: &layers,
            audio_codec: None,
            enable_trickle: true,
        },
        OfferExtensions {
            video_fec: true,
            ..Default::default()
        },
    )
    .unwrap();
    let server = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &offer.local_sdp,
        local_ufrag: "srvU",
        local_pwd: "srvPassword12345678901234",
        cert_fingerprint: fp,
        candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    let answer = &server.answer_sdp;
    let pending = offer.video.as_ref().unwrap().clone();
    let offered = pending.simulcast_layers.as_slice();
    let pending_fec = offer.video_fec;
    let rid = "a=rid:l recv\r\n";
    let sim = "a=simulcast:recv l;h\r\n";
    assert!(answer.contains(rid) && answer.contains(sim));
    for (malformed, field) in [
        (answer.replace(rid, "a=rid:l ReCv\r\n"), "rid.direction"),
        (
            answer.replace(sim, "a=simulcast:RECV l;h\r\n"),
            "simulcast.direction",
        ),
    ] {
        assert!(matches!(
            apply_client_offer_answer(&mut offer, &malformed),
            Err(WebRtcProtoError::Sdp(SDPError::InvalidAttributeExtension(name))) if name == field
        ));
        assert!(offer.remote_ufrag.is_empty() && offer.remote_pwd.is_empty());
        assert_eq!(offer.video_fec, pending_fec);
        let video = offer.video.as_ref().unwrap();
        assert_eq!(video.rids, pending.rids);
        assert_eq!(video.simulcast, pending.simulcast);
        assert_eq!(video.simulcast_layers, offered);
    }
    for malformed in [
        answer.replace(rid, ""),
        answer.replace(rid, "a=rid:l send\r\n"),
        answer.replace(rid, "a=rid:l recv max-width=320\r\n"),
        answer.replace(
            "a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id\r\n",
            "",
        ),
        answer.replace(rid, &rid.repeat(2)),
        answer.replace(rid, "a=rid:x recv\r\n"),
        answer
            .replace(rid, "a=rid:x recv\r\n")
            .replace(sim, "a=simulcast:recv x;h\r\n"),
        answer.replace(sim, ""),
        answer
            .replace(sim, "")
            .replace(rid, "")
            .replace("a=rid:h recv\r\n", ""),
        answer.replace(sim, &sim.repeat(2)),
        answer.replace(sim, "a=simulcast:send l;h\r\n"),
        answer.replace(sim, "a=simulcast:recv l;l\r\n"),
        answer.replace(sim, "a=simulcast:recv l,h;h\r\n"),
        answer.replace(sim, "a=simulcast:recv ~l;~h\r\n"),
        answer.replace(sim, "a=simulcast:recv h\r\n"),
    ] {
        assert!(matches!(
            apply_client_offer_answer(&mut offer, &malformed),
            Err(WebRtcProtoError::Negotiation(_))
        ));
        assert!(offer.remote_ufrag.is_empty());
        assert_eq!(offer.video.as_ref().unwrap().simulcast_layers, offered);
    }

    let mut reordered = offer.clone();
    apply_client_offer_answer(
        &mut reordered,
        &answer.replace(sim, "a=simulcast:recv h;l\r\n"),
    )
    .unwrap();
    let video = reordered.video.unwrap();
    assert_eq!(video.ssrc, 2001);
    assert_eq!(
        video.simulcast_layers,
        [offered[1].clone(), offered[0].clone()]
    );
    assert_eq!(video.rids[0].id, "h");

    let only_high = answer
        .replace(rid, "")
        .replace(sim, "a=simulcast:recv h\r\n");
    apply_client_offer_answer(&mut offer, &only_high).unwrap();
    let video = offer.video.unwrap();
    assert_eq!(video.simulcast_layers, offered[1..]);
    assert_eq!(video.ssrc, 2001);
    assert_eq!(video.rtx.unwrap().ssrc, 2002);
    assert_eq!(video.rids.len(), 1);
    assert_eq!(video.rids[0].id, "h");
    assert_eq!(video.rids[0].max_width(), Some(1280));
    assert_eq!(video.simulcast.unwrap().send[0].alternatives[0].rid, "h");
    let Some(NegotiatedVideoFec::FlexFec { ssrc, .. }) = offer.video_fec else {
        panic!("FlexFEC missing")
    };
    assert_eq!(Some(ssrc), offered[1].fec_ssrc);
}

#[test]
fn test_client_whip_simulcast_and_whep_offer_answer_roundtrip_with_server() {
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let cli_fp = "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99";
    let srv_fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

    let cli_cands = build_client_local_candidates(&ips, Some(51000), true);
    let sim_specs = [
        WhipSimulcastLayerSpec::new("h", 1001, Some(1002)).with_resolution(
            1280,
            720,
            Some(2_500_000),
        ),
        WhipSimulcastLayerSpec::new("m", 2001, Some(2002)).with_resolution(640, 360, Some(800_000)),
        WhipSimulcastLayerSpec::new("l", 3001, Some(3002))
            .with_resolution(320, 180, Some(250_000))
            .with_paused(true),
    ];

    let mut whip_cli = build_whip_client_offer(WhipClientOfferParams {
        local_ufrag: "cliWhipU",
        local_pwd: "cliWhipPassword1234567890",
        cert_fingerprint: cli_fp,
        local_candidates: &cli_cands,
        stream_id: "live-cam",
        video_codec: Some(RtpVideoCodec::Av1),
        video_fmtp: None,
        enable_video_rtx: true,
        simulcast_layers: &sim_specs,
        audio_codec: Some(RtpAudioCodec::Opus),
        enable_trickle: true,
    })
    .unwrap();

    let whip_srv = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &whip_cli.local_sdp,
        local_ufrag: "srvWhipU",
        local_pwd: "srvWhipPassword1234567890",
        cert_fingerprint: srv_fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: Some(crate::transport::TcpPorts {
            v4: Some(8000),
            v6: Some(8000),
        }),
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    assert_eq!(whip_srv.video.as_ref().unwrap().codec, RtpVideoCodec::Av1);
    assert_eq!(whip_srv.video.as_ref().unwrap().simulcast_layers.len(), 3);
    assert_eq!(
        whip_srv.video.as_ref().unwrap().simulcast_layers[0].ssrc,
        Some(1001)
    );
    assert_eq!(
        whip_srv.video.as_ref().unwrap().simulcast_layers[0].rtx_ssrc,
        Some(1002)
    );

    apply_client_offer_answer(&mut whip_cli, &whip_srv.answer_sdp).unwrap();
    assert_eq!(whip_cli.remote_ufrag, "srvWhipU");
    assert!(whip_cli.remote_ice_lite);
    assert_eq!(whip_cli.dtls_setup, SetupRole::Active);
    assert_eq!(whip_cli.extmap.rtp_stream_id, Some(10));
    assert_eq!(whip_cli.extmap.repaired_rtp_stream_id, Some(11));

    // Now test WHEP Client-Offer negotiating AV1 from the server's active stream
    let mut whep_cli = build_whep_client_offer(WhepClientOfferParams {
        local_ufrag: "cliWhepU",
        local_pwd: "cliWhepPassword1234567890",
        cert_fingerprint: cli_fp,
        local_candidates: &cli_cands,
        want_video: true,
        want_audio: true,
        preferred_video_codec: None,
        enable_trickle: true,
    })
    .unwrap();

    let whep_srv = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhepPlay,
        offer_sdp: &whep_cli.local_sdp,
        local_ufrag: "srvWhepU",
        local_pwd: "srvWhepPassword1234567890",
        cert_fingerprint: srv_fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: Some(crate::transport::TcpPorts {
            v4: Some(8000),
            v6: Some(8000),
        }),
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(VideoCodecCommon::AV1),
            ..Default::default()
        },
    })
    .unwrap();
    apply_client_offer_answer(&mut whep_cli, &whep_srv.answer_sdp).unwrap();
    let whep_v = whep_cli.video.as_ref().unwrap();
    assert_eq!(whep_v.codec, RtpVideoCodec::Av1);
    assert_eq!(whep_v.payload_type, 106);
    assert_eq!(whep_v.rtx.unwrap().payload_type, 107);
    assert_eq!(
        whep_v.remote_ssrc,
        Some(whep_srv.video.as_ref().unwrap().ssrc)
    );

    // And test WHEP Server-Offer -> Client-Answer -> apply_whep_answer
    let mut srv_offer_sess = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "srvOffU",
        local_pwd: "srvOffPassword12345678901",
        cert_fingerprint: srv_fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Full,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(VideoCodecCommon::HEVC),
            ..Default::default()
        },
    })
    .unwrap();
    let cli_ans_sess = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: &srv_offer_sess.answer_sdp,
        local_ufrag: "cliAnsU",
        local_pwd: "cliAnsPassword12345678901",
        cert_fingerprint: cli_fp,
        local_candidates: &cli_cands,
        want_video: true,
        want_audio: true,
    })
    .unwrap();
    assert!(!cli_ans_sess.remote_ice_lite);
    assert_eq!(cli_ans_sess.dtls_setup, SetupRole::Active);
    assert_eq!(
        cli_ans_sess.video.as_ref().unwrap().codec,
        RtpVideoCodec::H265
    );
    apply_whep_answer(&mut srv_offer_sess, &cli_ans_sess.local_sdp).unwrap();
    assert_eq!(srv_offer_sess.remote_ufrag, "cliAnsU");
    assert_eq!(srv_offer_sess.dtls_setup, SetupRole::Passive);
}

#[test]
fn aac_hbr_requires_an_exact_dynamic_profile_and_does_not_shadow_video_rtx() {
    use codec_common::audio::AudioCodecCommon;
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let aac = AacHbrParameters::from_asc(&[0x11, 0x90]).unwrap();
    let answer = |offer_sdp: &str, role: SessionRole| {
        negotiate_sdp(NegotiateParams {
            role,
            offer_sdp,
            local_ufrag: "srvU",
            local_pwd: "srvPassword12345678901234",
            cert_fingerprint: fp,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig {
                preferred_audio_codec: Some(AudioCodecCommon::AAC),
                aac: Some(Box::new(aac.clone())),
                ..Default::default()
            },
        })
    };
    let mut whip = build_whip_client_offer_with_extensions(
        WhipClientOfferParams {
            local_ufrag: "pubU",
            local_pwd: "pubPassword12345678901234",
            cert_fingerprint: fp,
            local_candidates: &[],
            stream_id: "camera",
            video_codec: Some(RtpVideoCodec::H264),
            video_fmtp: None,
            enable_video_rtx: true,
            simulcast_layers: &[],
            audio_codec: Some(RtpAudioCodec::Mpeg4Generic),
            enable_trickle: false,
        },
        OfferExtensions {
            aac: Some(&aac),
            audio_red: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(whip.local_sdp.contains("a=rtpmap:97 rtx/90000"));
    assert!(
        whip.local_sdp
            .contains("a=rtpmap:110 mpeg4-generic/48000/2")
    );
    assert!(
        whip.local_sdp
            .contains("streamType=5;profile-level-id=41;config=1190;mode=AAC-hbr")
    );
    assert!(whip.audio_fec.is_none());
    assert!(
        whip.local_sdp
            .contains("a=rtpmap:125 telephone-event/48000")
    );
    let good = answer(&whip.local_sdp, SessionRole::WhipPublish).unwrap();
    for (before, after) in [
        ("config=1190", "config=1210"),
        ("mpeg4-generic/48000/2", "mpeg4-generic/48000/1"),
        ("mpeg4-generic/48000/2", "mpeg4-generic/44100/2"),
        ("mode=AAC-hbr", "mode=AAC-lbr"),
        ("sizeLength=13", "sizeLength=12"),
        ("indexDeltaLength=3", "indexDeltaLength=0"),
        ("config=1190", "config=1190;constantDuration=960"),
    ] {
        let bad = whip.local_sdp.replace(before, after);
        assert!(answer(&bad, SessionRole::WhipPublish).is_err(), "{before}");
    }
    let changed = good
        .answer_sdp
        .replace("config=1190", "config=1194;constantDuration=960");
    assert!(apply_client_offer_answer(&mut whip, &changed).is_err());
    assert!(whip.remote_ufrag.is_empty());
    apply_client_offer_answer(&mut whip, &good.answer_sdp).unwrap();
    assert_eq!(
        whip.audio.as_ref().unwrap().fmtp.as_ref().unwrap(),
        &aac.fmtp()
    );

    // A matching WHEP client offer selects both tracks, a browser offer or
    // a different, independently valid ASC can only negotiate the video.
    let receive = |profile| {
        build_whep_client_offer_with_extensions(
            WhepClientOfferParams {
                local_ufrag: "cliU",
                local_pwd: "cliPassword12345678901234",
                cert_fingerprint: fp,
                local_candidates: &[],
                want_video: true,
                want_audio: true,
                preferred_video_codec: None,
                enable_trickle: false,
            },
            OfferExtensions {
                aac: profile,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let alternate = AacHbrParameters::from_asc(&[0x12, 0x10]).unwrap();
    for profile in [None, Some(&aac), Some(&alternate)] {
        let mut client = receive(profile);
        assert_eq!(
            client.local_sdp.contains("mpeg4-generic"),
            profile.is_some()
        );
        assert!(client.local_sdp.contains("opus/48000/2"));
        let result = answer(&client.local_sdp, SessionRole::WhepPlay).unwrap();
        apply_client_offer_answer(&mut client, &result.answer_sdp).unwrap();
        assert!(client.video.is_some());
        assert_eq!(client.audio.is_some(), profile == Some(&aac));
        assert!(client.offered.audio);
    }
    let mut client = receive(Some(&alternate));
    assert_eq!(client.local_sdp.matches("telephone-event/").count(), 3);
    for (pt, rate) in [(124, 44_100), (125, 48_000), (126, 8_000)] {
        assert!(
            client
                .local_sdp
                .contains(&format!("a=rtpmap:{pt} telephone-event/{rate}"))
        );
    }
    let result = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhepPlay,
        offer_sdp: &client.local_sdp,
        local_ufrag: "srvU",
        local_pwd: "srvPassword12345678901234",
        cert_fingerprint: fp,
        candidate_ips: &[],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: false,
        has_audio: true,
        whep_msid: WhepMsidConfig {
            preferred_audio_codec: Some(AudioCodecCommon::AAC),
            aac: Some(Box::new(alternate)),
            ..Default::default()
        },
    })
    .unwrap();
    assert_eq!(result.answer_sdp.matches("telephone-event/").count(), 1);
    apply_client_offer_answer(&mut client, &result.answer_sdp).unwrap();
    let event = client.audio.unwrap().telephone_event.unwrap();
    assert_eq!((event.payload_type, event.clock_rate), (124, 44_100));
}

fn pending_offers() -> (ClientNegotiatedSession, NegotiatedSession) {
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let client = build_whip_client_offer(WhipClientOfferParams {
        local_ufrag: "pubU",
        local_pwd: "pubPassword12345678901234",
        cert_fingerprint: fp,
        local_candidates: &[],
        stream_id: "camera",
        video_codec: Some(RtpVideoCodec::H264),
        video_fmtp: None,
        enable_video_rtx: true,
        simulcast_layers: &[],
        audio_codec: Some(RtpAudioCodec::Opus),
        enable_trickle: false,
    })
    .unwrap();
    let server = generate_whep_offer(ServerDescriptionParams {
        local_ufrag: "srvU",
        local_pwd: "srvPassword12345678901234",
        cert_fingerprint: fp,
        candidate_ips: &[],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Full,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    (client, server)
}

// A WHIP client and a WHEP server both offer sendonly H264/Opus on
// transport 0. Intentionally list the audio section before video here.
fn recvonly_answer(audio: u16, video: u16, feedback: &str) -> String {
    format!(
        "\
v=0\r\n\
o=- 12345 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=ice-ufrag:answerU\r\n\
a=ice-pwd:answerPassword12345678901234\r\n\
a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n\
a=setup:active\r\n\
m=audio {audio} UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:1\r\n\
a=recvonly\r\n\
a=rtpmap:111 opus/48000/2\r\n\
m=video {video} UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtpmap:96 H264/90000\r\n\
a=extmap:5 {EXTMAP_URI_TRANSPORT_WIDE_CC}\r\n\
{feedback}"
    )
}

fn restart_params(ice_mode: IceMode) -> ServerDescriptionParams<'static> {
    ServerDescriptionParams {
        local_ufrag: "srvU",
        local_pwd: "srvPassword12345678901234",
        cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
        candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        udp_port: 8000,
        tcp_port: None,
        ice_mode,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    }
}

fn restart_after_rotation(local: &LocalIce, mid: &str) -> TrickleIceSdpFrag {
    let now = std::time::Instant::now();
    let mut ice = IceAgent::new(now, Default::default());
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    ice.add_local_host_candidates(&ips, 8000, None);
    ice.replace_local_udp_host_candidates(&ips, 8001);
    let creds = ice.begin_ice_restart(now);
    let restart =
        TrickleIceSdpFrag::parse(&local.restart_fragment(&ice).to_sdpfrag_string()).unwrap();
    assert_eq!(restart.mid.as_deref(), Some(mid));
    assert!(restart.credentials.media.ice_ufrag.as_ref() == Some(&creds.ufrag));
    assert!(restart.credentials.media.ice_pwd.as_ref() == Some(&creds.pwd));
    assert_eq!(restart.candidates, build_local_candidates(&ips, 8001, None));
    let candidates = build_local_candidates(&ips, 8002, None);
    let trickle = local.trickle_fragment(&ice, candidates.clone());
    assert_eq!(trickle.mid, restart.mid);
    assert!(trickle.credentials == restart.credentials);
    assert_eq!(trickle.candidates, candidates);
    assert_eq!(trickle.ice, IceRestartAttributes::default());
    assert!(!trickle.end_of_candidates);
    restart
}

#[test]
fn ice_restart_keeps_local_offer_attributes_when_the_answer_lists_another_section_first() {
    use webrtc_formats::sdp_extension::rfc8445::IceOptions;

    for (audio, video, tag) in [(9, 9, "0"), (0, 9, "0")] {
        let (mut client, mut server) = pending_offers();
        let answer = recvonly_answer(audio, video, "").replace(
            "a=ice-ufrag:answerU",
            "a=ice-lite\r\na=ice-options:trickle ice2\r\na=ice-pacing:137\r\na=ice-ufrag:answerU",
        );
        apply_client_offer_answer(&mut client, &answer).unwrap();
        apply_whep_answer(&mut server, &answer).unwrap();
        assert!(client.remote_ice_lite);
        let request = restart_after_rotation(&client.local_ice, tag);
        assert_eq!(request.ice, IceRestartAttributes::default());
        let response = restart_after_rotation(&server.local_ice, tag);
        assert_eq!(
            response.ice,
            IceRestartAttributes {
                ice_options: Some(IceOptions::trickle()),
                ..Default::default()
            }
        );
        assert!(!request.end_of_candidates && !response.end_of_candidates);
    }
}

#[test]
fn ice_restart_uses_the_answer_tag_even_when_m_lines_are_in_another_order() {
    use webrtc_formats::sdp_extension::rfc8445::IceOptions;

    for mode in [IceMode::Lite, IceMode::Full] {
        for trickle in [false, true] {
            let offer = SAMPLE_OFFER.replace("BUNDLE 0 1", "BUNDLE 1 0").replace(
                "a=ice-options:trickle",
                if trickle {
                    "a=ice-options:trickle ice2\r\na=ice-pacing:137"
                } else {
                    "a=ice-pacing:137"
                },
            );
            let offer = Sdp::parse(&offer).unwrap();
            let session = PreparedClientOffer::prepare(&offer, SessionRole::WhipPublish)
                .unwrap()
                .answer(restart_params(mode))
                .unwrap();
            assert!(session.answer_sdp.contains("a=group:BUNDLE 1 0\r\n"));
            assert!(!session.answer_sdp.contains("a=ice-pacing:"));
            assert_eq!(
                session.answer_sdp.contains("a=ice-options:trickle\r\n"),
                trickle
            );
            let answer = Sdp::parse(&session.answer_sdp).unwrap();
            for (index, section) in answer.media_description.iter().enumerate() {
                assert_eq!(
                    section
                        .attributes
                        .iter()
                        .any(|a| Candidate::try_from_attr(a).is_ok()),
                    index == 1
                );
            }
            let response = restart_after_rotation(&session.local_ice, "1");
            assert_eq!(
                response.ice,
                IceRestartAttributes {
                    ice_options: trickle.then(IceOptions::trickle),
                    ice_lite: mode == IceMode::Lite,
                    ice_pacing: None,
                }
            );
            assert_eq!(response.end_of_candidates, mode == IceMode::Lite);
        }
    }
}

#[test]
fn ice_restart_skips_zero_port_bundle_only_when_selecting_the_answer_tag() {
    let offer = SAMPLE_OFFER
        .replace("m=video 9", "m=video 0")
        .replace("a=mid:0\r\n", "a=mid:0\r\na=bundle-only\r\n");
    let answer = |sdp: &str| {
        let sdp = Sdp::parse(sdp).unwrap();
        PreparedClientOffer::prepare(&sdp, SessionRole::WhipPublish)
            .unwrap()
            .answer(restart_params(IceMode::Full))
    };
    let session = answer(&offer).unwrap();
    assert!(session.video.is_some() && session.audio.is_some());
    assert!(session.answer_sdp.contains("a=group:BUNDLE 1 0\r\n"));
    restart_after_rotation(&session.local_ice, "1");
    // A nonzero port on an unlisted section does not make it the BUNDLE tag.
    assert!(answer(&offer.replace("BUNDLE 0 1", "BUNDLE 0")).is_err());
    let no_transport = offer
        .replace("m=audio 9", "m=audio 0")
        .replace("a=mid:1\r\n", "a=mid:1\r\na=bundle-only\r\n");
    assert!(
        matches!(answer(&no_transport), Err(crate::errors::WebRtcProtoError::Negotiation(reason))
        if reason == "no accepted nonzero-port BUNDLE tag")
    );
}

#[test]
fn ice_restart_rejects_distinct_bundle_groups_and_keeps_unbundled_fallback() {
    let (mut client, mut server) = pending_offers();
    let answer = recvonly_answer(9, 9, "");
    let split = "a=group:BUNDLE 0\r\na=group:BUNDLE 1\r\n";
    let split_answer = answer.replace("a=group:BUNDLE 0 1\r\n", split);
    let split_offer = SAMPLE_OFFER.replace("a=group:BUNDLE 0 1\r\n", split);
    let offer = Sdp::parse(&split_offer).unwrap();
    assert!(PreparedClientOffer::prepare(&offer, SessionRole::WhipPublish).is_err());
    assert!(apply_client_offer_answer(&mut client, &split_answer).is_err());
    assert!(apply_whep_answer(&mut server, &split_answer).is_err());
    assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());

    // A grouping of another kind does not advertise a BUNDLE transport.
    let unbundled = answer.replace("a=group:BUNDLE 0 1\r\n", "a=group:LS 1 0\r\n");
    apply_client_offer_answer(&mut client, &unbundled).unwrap();
    apply_whep_answer(&mut server, &unbundled).unwrap();
    assert_eq!(client.local_ice.bundle_tag, "0");
    assert_eq!(server.local_ice.bundle_tag, "0");
}

#[test]
fn ice_restart_whep_server_offer_and_client_answer_keep_their_own_ice_mode() {
    let params = restart_params(IceMode::Lite);
    let fp = params.cert_fingerprint;
    let mut server = generate_whep_offer(params).unwrap();
    let client = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: &server.answer_sdp,
        local_ufrag: "cliAnsU",
        local_pwd: "cliAnsPassword12345678901",
        cert_fingerprint: fp,
        local_candidates: &[],
        want_video: false,
        want_audio: true,
    })
    .unwrap();
    assert_eq!(server.local_ice.bundle_tag, "0");
    assert!(client.remote_ice_lite && !client.local_sdp.contains("a=ice-lite"));
    apply_whep_answer(&mut server, &client.local_sdp).unwrap();
    // The audio member of the local offer is bundle-only. Video can be
    // inactive while continuing to identify the one shared ICE transport.
    assert!(client.video.is_none() && client.audio.is_some());
    assert!(server.video.is_none() && server.audio.is_some());
    let request = restart_after_rotation(&client.local_ice, "0");
    let response = restart_after_rotation(&server.local_ice, "0");
    assert!(!request.ice.ice_lite && response.ice.ice_lite);
    assert!(!request.end_of_candidates && response.end_of_candidates);
    assert!(request.ice.ice_options.as_ref().unwrap().has_trickle());
    assert_eq!(request.ice.ice_options, response.ice.ice_options);
}

#[test]
fn ice_restart_repeats_explicit_local_pacing_from_the_initial_description() {
    use webrtc_formats::sdp_extension::rfc8445::IcePacing;

    let (client, _) = pending_offers();
    let params = restart_params(IceMode::Full);
    let local = media::LocalDescription {
        ufrag: params.local_ufrag,
        pwd: params.local_pwd,
        fingerprint: params.cert_fingerprint,
        candidates: &[],
        cname: client.local_cname,
        setup: SetupRole::Actpass,
        ice: IceRestartAttributes {
            ice_pacing: Some(IcePacing::try_from(137).unwrap()),
            ..Default::default()
        },
        rtcp_rsize: false,
    };
    let audio = client.audio.as_ref().unwrap();
    let section = local.audio_offer(audio, &client.extmap, None, media::BundleSection::Tagged);
    let (sdp, ice) = local
        .session(
            vec![audio.mid.clone()],
            vec![section],
            &MsidSemantic::wms_empty(),
        )
        .unwrap();
    assert!(sdp.contains("a=ice-pacing:137\r\n"));
    assert_eq!(restart_after_rotation(&ice, &audio.mid).ice, local.ice);
}

mod local_bundle {
    use super::*;

    fn receive_offer(candidates: &[Candidate]) -> ClientNegotiatedSession {
        let params = restart_params(IceMode::Full);
        build_whep_client_offer_with_extensions(
            WhepClientOfferParams {
                local_ufrag: params.local_ufrag,
                local_pwd: params.local_pwd,
                cert_fingerprint: params.cert_fingerprint,
                local_candidates: candidates,
                want_video: true,
                want_audio: true,
                preferred_video_codec: None,
                enable_trickle: true,
            },
            OfferExtensions {
                datachannel: true,
                ..Default::default()
            },
        )
        .unwrap()
    }

    // Inspect the m-section enclosing each line, not just whether the
    // description contains the attribute. Avoid exposing the SDP on failure.
    fn check_transport(raw: &str, tag: &str, offer: bool, count: usize) {
        let mut parts = raw.split("\nm=");
        let session = parts.next().unwrap();
        assert!(session.lines().any(|s| {
            s.strip_prefix("a=group:BUNDLE ")
                .and_then(|mids| mids.split_ascii_whitespace().next())
                == Some(tag)
        }));
        let mut seen = 0;
        for m in parts {
            seen += 1;
            let mid = m
                .lines()
                .find_map(|line| line.strip_prefix("a=mid:"))
                .unwrap();
            let tagged = mid == tag;
            let port = m.split_ascii_whitespace().nth(1).unwrap();
            let only = offer && !tagged;
            assert_eq!(port == "0", only, "MID {mid}");
            assert_eq!(m.lines().any(|l| l == "a=bundle-only"), only, "MID {mid}");
            for name in ["a=ice-ufrag:", "a=ice-pwd:", "a=fingerprint:", "a=setup:"] {
                let times = m.lines().filter(|l| l.starts_with(name)).count();
                assert_eq!(times, usize::from(tagged), "{mid} {name}");
            }
            assert!(!m.lines().any(|l| l.starts_with("a=ice-options:")));
            if !tagged {
                assert!(
                    !m.lines()
                        .any(|l| l.starts_with("a=candidate:") || l == "a=end-of-candidates")
                );
            }
            if offer {
                let rtp = !m.starts_with("application ");
                assert_eq!(m.lines().any(|l| l == "a=rtcp-mux-only"), rtp);
                assert_eq!(m.lines().any(|l| l == "a=rtcp-mux"), rtp);
            }
        }
        assert_eq!(seen, count);
    }

    #[test]
    fn bundle_scope_zero_port_members_require_a_group_with_their_actual_mid() {
        let client = receive_offer(&[]);
        let sdp = &client.local_sdp;
        for group in ["a=group:BUNDLE 0\r\n", ""] {
            let raw = sdp.replace("a=group:BUNDLE 0 1 2\r\n", group);
            let offer = Sdp::parse(&raw).unwrap();
            let prepared = PreparedClientOffer::prepare(&offer, SessionRole::WhepPlay).unwrap();
            assert_eq!(
                prepared.playback_capabilities().unwrap(),
                MediaKinds {
                    video: true,
                    audio: false
                }
            );
            let result = prepared.answer(restart_params(IceMode::Lite)).unwrap();
            assert!(
                result.video.is_some() && result.audio.is_none() && result.datachannel.is_none()
            );
            assert!(result.answer_sdp.contains("a=group:BUNDLE 0\r\n"));
            assert!(result.answer_sdp.contains("m=audio 0 "));
            assert!(result.answer_sdp.contains("m=application 0 "));
        }
    }

    #[test]
    fn bundle_scope_answer_cannot_promote_an_unavailable_local_transport() {
        let (mut client, mut server) = pending_offers();
        let answer = recvonly_answer(9, 0, "");
        let bad = answer
            .lines()
            .map(|s| {
                if s.starts_with("a=group:BUNDLE ") {
                    "a=group:BUNDLE 1"
                } else {
                    s
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";
        assert!(apply_client_offer_answer(&mut client, &bad).is_err());
        assert!(apply_whep_answer(&mut server, &bad).is_err());
        assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
        assert!(client.video.is_some() && server.video.is_some());
        let good = recvonly_answer(0, 9, "");
        apply_client_offer_answer(&mut client, &good).unwrap();
        apply_whep_answer(&mut server, &good).unwrap();
        assert!(client.audio.is_none() && server.audio.is_none());
    }

    #[test]
    fn initial_offers_have_one_ice_transport_for_media_and_sctp() {
        let candidates = build_local_candidates(&[Ipv4Addr::LOCALHOST.into()], 8012, None);
        let client = receive_offer(&candidates);
        let (whip, _) = pending_offers();
        check_transport(&whip.local_sdp, "0", true, 2);
        check_transport(&client.local_sdp, "0", true, 3);
        assert_eq!(
            client.local_sdp.matches("a=candidate:").count(),
            candidates.len()
        );
        for mode in [IceMode::Lite, IceMode::Full] {
            let server = generate_whep_offer_with_extensions(
                restart_params(mode),
                OfferExtensions {
                    datachannel: true,
                    ..Default::default()
                },
            )
            .unwrap();
            check_transport(&server.answer_sdp, "0", true, 3);
            assert_eq!(
                server.answer_sdp.matches("a=end-of-candidates").count(),
                usize::from(mode == IceMode::Lite)
            );
        }
    }

    #[test]
    fn reordered_whip_answer_keeps_ice_only_on_the_negotiated_tag() {
        let offer = Sdp::parse(&SAMPLE_OFFER.replace("BUNDLE 0 1", "BUNDLE 1 0")).unwrap();
        for mode in [IceMode::Full, IceMode::Lite] {
            let answer = PreparedClientOffer::prepare(&offer, SessionRole::WhipPublish)
                .unwrap()
                .answer(restart_params(mode))
                .unwrap();
            check_transport(&answer.answer_sdp, "1", false, 2);
        }
    }

    #[test]
    fn whep_answers_do_not_repeat_the_selected_ice_transport_on_data_or_audio() {
        let candidates = build_local_candidates(&[Ipv4Addr::LOCALHOST.into()], 8012, None);
        let mut client = receive_offer(&candidates);
        let mut server = PreparedClientOffer::prepare(
            &Sdp::parse(&client.local_sdp).unwrap(),
            SessionRole::WhepPlay,
        )
        .unwrap()
        .answer(restart_params(IceMode::Lite))
        .unwrap();
        check_transport(&server.answer_sdp, "0", false, 3);
        assert_eq!(server.remote_candidates, candidates);
        apply_client_offer_answer(&mut client, &server.answer_sdp).unwrap();
        assert!(client.video.is_some() && client.audio.is_some() && client.datachannel.is_some());
        assert!(!client.remote_candidates.is_empty());
        server = generate_whep_offer_with_extensions(
            restart_params(IceMode::Lite),
            OfferExtensions {
                datachannel: true,
                ..Default::default()
            },
        )
        .unwrap();
        let params = restart_params(IceMode::Full);
        let peer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
            server_offer_sdp: &server.answer_sdp,
            local_ufrag: params.local_ufrag,
            local_pwd: params.local_pwd,
            cert_fingerprint: params.cert_fingerprint,
            local_candidates: &candidates,
            want_video: true,
            want_audio: true,
        })
        .unwrap();
        check_transport(&peer.local_sdp, "0", false, 3);
        apply_whep_answer(&mut server, &peer.local_sdp).unwrap();
        assert!(server.datachannel.is_some());
        assert_eq!(server.remote_candidates, candidates);
    }

    #[test]
    fn single_audio_selection_retains_the_transport_but_never_selects_video() {
        let candidates = build_local_candidates(&[Ipv4Addr::LOCALHOST.into()], 8012, None);
        for mode in [IceMode::Lite, IceMode::Full] {
            let mut client = receive_offer(&candidates);
            let mut params = restart_params(mode);
            params.has_video = false;
            let session = PreparedClientOffer::prepare(
                &Sdp::parse(&client.local_sdp).unwrap(),
                SessionRole::WhepPlay,
            )
            .unwrap()
            .answer(params)
            .unwrap();
            check_transport(&session.answer_sdp, "0", false, 3);
            assert_eq!(session.remote_candidates, candidates);
            let first = session.answer_sdp.split("\nm=").nth(1).unwrap();
            assert!(first.starts_with("video ") && first.lines().any(|l| l == "a=inactive"));
            assert!(
                !first
                    .lines()
                    .any(|l| l.starts_with("a=ssrc:") || l.starts_with("a=msid:"))
            );
            assert!(session.video.is_none() && session.audio.is_some());
            apply_client_offer_answer(&mut client, &session.answer_sdp).unwrap();
            assert!(client.video.is_none() && client.audio.is_some());
            assert!(!client.remote_candidates.is_empty());
            restart_after_rotation(&client.local_ice, "0");
            let mut server = generate_whep_offer(restart_params(mode)).unwrap();
            let params = restart_params(IceMode::Full);
            let peer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
                server_offer_sdp: &server.answer_sdp,
                local_ufrag: params.local_ufrag,
                local_pwd: params.local_pwd,
                cert_fingerprint: params.cert_fingerprint,
                local_candidates: &candidates,
                want_video: false,
                want_audio: true,
            })
            .unwrap();
            assert!(peer.video.is_none() && peer.audio.is_some());
            assert!(!peer.remote_candidates.is_empty());
            check_transport(&peer.local_sdp, "0", false, 2);
            apply_whep_answer(&mut server, &peer.local_sdp).unwrap();
            assert!(server.video.is_none() && server.audio.is_some());
            assert_eq!(server.remote_candidates, candidates);
            restart_after_rotation(&server.local_ice, "0");
        }
    }
}

mod initial_ice {
    use super::*;
    use crate::ice::IceCredentials;
    use webrtc_formats::sdp_extension::rfc8445::{IcePwd, IceUfrag};

    fn host(port: u16) -> Candidate {
        Candidate::udp_host_indexed(0, Ipv4Addr::LOCALHOST.into(), port)
    }

    // Separate initial transports make the first m= section distinguishable
    // from the section eventually selected for BUNDLE.
    pub(super) fn independent_sections(source: &str) -> (Sdp, [IceCredentials; 2]) {
        let mut sdp = Sdp::parse(source).unwrap();
        let credentials = [IceCredentials::generate(), IceCredentials::generate()];
        sdp.attributes
            .retain(|a| !matches!(a.name(), "ice-ufrag" | "ice-pwd"));
        for ((section, creds), port) in sdp
            .media_description
            .iter_mut()
            .zip(&credentials)
            .zip([49170, 49172])
        {
            section
                .attributes
                .retain(|a| !matches!(a.name(), "ice-ufrag" | "ice-pwd" | "candidate"));
            section.attributes.extend([
                IceUfrag(creds.ufrag.clone()).into_attr(),
                IcePwd(creds.pwd.clone()).into_attr(),
                host(port).into_attr(),
            ]);
        }
        (sdp, credentials)
    }

    fn publish(offer: &Sdp) -> crate::errors::WebRtcProtoResult<NegotiatedSession> {
        PreparedClientOffer::prepare(offer, SessionRole::WhipPublish)?
            .answer(restart_params(IceMode::Full))
    }

    #[test]
    fn offer_uses_the_selected_bundle_transport_instead_of_the_first_section() {
        let (offer, [_, audio]) =
            independent_sections(&SAMPLE_OFFER.replace("BUNDLE 0 1", "BUNDLE 1 0"));
        let session = publish(&offer).unwrap();
        assert_eq!(session.local_ice.bundle_tag, "1");
        assert!(session.remote_ufrag == audio.ufrag && session.remote_pwd == audio.pwd);
        assert_eq!(session.remote_candidates, [host(49172)]);
    }

    #[test]
    fn server_offer_does_not_borrow_candidates_from_a_rejected_video() {
        let (mut offer, [_, audio]) = independent_sections(SAMPLE_OFFER);
        let params = restart_params(IceMode::Full);
        for has_candidate in [true, false] {
            if !has_candidate {
                offer.media_description[1]
                    .attributes
                    .retain(|a| a.name() != "candidate");
            }
            let client = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
                server_offer_sdp: &offer.to_string(),
                local_ufrag: params.local_ufrag,
                local_pwd: params.local_pwd,
                cert_fingerprint: params.cert_fingerprint,
                local_candidates: &[],
                want_video: false,
                want_audio: true,
            })
            .unwrap();
            assert_eq!(client.local_ice.bundle_tag, "1");
            assert!(client.remote_ufrag == audio.ufrag && client.remote_pwd == audio.pwd);
            assert_eq!(
                client.remote_candidates,
                has_candidate.then(|| host(49172)).as_slice()
            );
        }
    }

    #[test]
    fn answers_inherit_each_credential_only_from_the_session_or_selected_media() {
        for inherit in ["ice-ufrag", "ice-pwd"] {
            let (mut answer, [_, mut video]) = independent_sections(&recvonly_answer(0, 9, ""));
            let defaults = IceCredentials::generate();
            answer.attributes.extend([
                IceUfrag(defaults.ufrag.clone()).into_attr(),
                IcePwd(defaults.pwd.clone()).into_attr(),
            ]);
            answer.media_description[1]
                .attributes
                .retain(|a| a.name() != inherit);
            if inherit == "ice-ufrag" {
                video.ufrag = defaults.ufrag;
            } else {
                video.pwd = defaults.pwd;
            }
            let (mut client, mut server) = pending_offers();
            let answer = answer.to_string();
            apply_client_offer_answer(&mut client, &answer).unwrap();
            apply_whep_answer(&mut server, &answer).unwrap();
            assert_eq!(client.local_ice.bundle_tag, "0");
            assert_eq!(server.local_ice.bundle_tag, "0");
            assert!(client.remote_ufrag == video.ufrag && client.remote_pwd == video.pwd);
            assert!(server.remote_ufrag == video.ufrag && server.remote_pwd == video.pwd);
            assert_eq!(client.remote_candidates, [host(49172)]);
            assert_eq!(server.remote_candidates, [host(49172)]);
        }
    }

    #[test]
    fn missing_credential_cannot_be_taken_from_another_section_before_commit() {
        for missing in ["ice-ufrag", "ice-pwd"] {
            let (mut answer, _) = independent_sections(&recvonly_answer(0, 9, ""));
            answer.media_description[1]
                .attributes
                .retain(|a| a.name() != missing);
            let answer = answer.to_string();
            let (mut client, mut server) = pending_offers();
            assert!(apply_client_offer_answer(&mut client, &answer).is_err());
            assert!(apply_whep_answer(&mut server, &answer).is_err());
            assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
            assert!(client.remote_candidates.is_empty() && server.remote_candidates.is_empty());
            assert!(client.audio.is_some() && server.audio.is_some());
        }
    }

    #[test]
    fn only_an_accepted_same_generation_bundle_member_can_supply_a_candidate() {
        for audio_port in [9, 0] {
            let mut answer = Sdp::parse(&recvonly_answer(audio_port, 9, "")).unwrap();
            // Shared session credentials. The candidate is on the non-tagged
            // section, first accepted and then explicitly rejected.
            answer.media_description[0]
                .attributes
                .push(host(49170).into_attr());
            let (mut client, mut server) = pending_offers();
            let answer = answer.to_string();
            apply_client_offer_answer(&mut client, &answer).unwrap();
            apply_whep_answer(&mut server, &answer).unwrap();
            let expected = (audio_port != 0).then(|| host(49170));
            assert_eq!(client.remote_candidates, expected.as_slice());
            assert_eq!(server.remote_candidates, expected.as_slice());
        }
    }

    #[test]
    fn inactive_answer_tag_supplies_only_transport_for_an_active_group_member() {
        use sdp_formats::attributes::{SDPAttribute, media_direction::MediaDirection};

        for tag_index in [0, 1] {
            let (mut answer, credentials) = independent_sections(&recvonly_answer(9, 9, ""));
            let tag = if tag_index == 0 { "1" } else { "0" };
            let tagged = &mut answer.media_description[tag_index].attributes;
            tagged.retain(|a| a.name() != "recvonly");
            tagged.push(SDPAttribute::MediaDirection(MediaDirection::Inactive));
            // RFC 9143 §10: the active member need not repeat ICE properties.
            answer.media_description[1 - tag_index]
                .attributes
                .retain(|a| !matches!(a.name(), "ice-ufrag" | "ice-pwd" | "candidate"));
            let answer = answer.to_string();
            let (mut client, mut server) = pending_offers();
            if tag_index == 0 {
                // The proposed audio transport was bundle-only in our
                // locally generated offer. An inactive answer cannot create it.
                let invalid = answer.replace("BUNDLE 0 1", "BUNDLE 1 0");
                assert!(apply_client_offer_answer(&mut client, &invalid).is_err());
                assert!(apply_whep_answer(&mut server, &invalid).is_err());
                assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
                continue;
            }
            apply_client_offer_answer(&mut client, &answer).unwrap();
            apply_whep_answer(&mut server, &answer).unwrap();
            assert_eq!(client.local_ice.bundle_tag, tag);
            assert_eq!(server.local_ice.bundle_tag, tag);
            assert_eq!(
                (client.video.is_some(), client.audio.is_some()),
                (tag_index == 0, tag_index == 1)
            );
            assert_eq!(
                (server.video.is_some(), server.audio.is_some()),
                (tag_index == 0, tag_index == 1)
            );
            let expected = &credentials[tag_index];
            assert!(client.remote_ufrag == expected.ufrag && client.remote_pwd == expected.pwd);
            assert!(server.remote_ufrag == expected.ufrag && server.remote_pwd == expected.pwd);
            let candidate = host([49170, 49172][tag_index]);
            assert_eq!(client.remote_candidates, std::slice::from_ref(&candidate));
            assert_eq!(server.remote_candidates, [candidate]);
        }
    }

    #[test]
    fn inactive_non_tag_or_unoffered_mid_cannot_supply_candidates_or_credentials() {
        let source = recvonly_answer(9, 9, "")
            .replace("BUNDLE 0 1", "BUNDLE 1 0")
            .replacen("a=recvonly", "a=inactive", 1);
        let mut answer = Sdp::parse(&source).unwrap();
        answer.media_description[0]
            .attributes
            .push(host(49170).into_attr());
        let answer = answer.to_string();
        for unrelated in [
            answer.replace("BUNDLE 1 0", "BUNDLE 0 1"),
            answer
                .replace("BUNDLE 1 0", "BUNDLE other 0")
                .replace("a=mid:1", "a=mid:other"),
            answer.replace("BUNDLE 1 0", "LS 1 0"),
            answer.replace("opus/48000/2", "PCMU/8000"),
        ] {
            let (mut client, mut server) = pending_offers();
            apply_client_offer_answer(&mut client, &unrelated).unwrap();
            apply_whep_answer(&mut server, &unrelated).unwrap();
            assert_eq!(client.local_ice.bundle_tag, "0");
            assert_eq!(server.local_ice.bundle_tag, "0");
            assert!(client.remote_candidates.is_empty() && server.remote_candidates.is_empty());
        }
        for invalid in [
            answer.replace("a=mid:1", "a=mid:1\r\na=mid:1"),
            answer.replace("BUNDLE 1 0", "BUNDLE 1"),
            answer.replace("a=recvonly", "a=inactive"),
        ] {
            let (mut client, mut server) = pending_offers();
            assert!(apply_client_offer_answer(&mut client, &invalid).is_err());
            assert!(apply_whep_answer(&mut server, &invalid).is_err());
            assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
        }
    }

    #[test]
    fn unbundled_single_media_works_but_independent_transports_cannot_be_combined() {
        let (mut offer, [_, audio]) = independent_sections(SAMPLE_OFFER);
        offer.attributes.retain(|a| a.name() != "group");
        assert!(publish(&offer).is_err());
        offer.media_description.remove(0);
        offer.media_description[0]
            .attributes
            .retain(|a| a.name() != "mid");
        let session = publish(&offer).unwrap();
        assert!(session.remote_ufrag == audio.ufrag && session.remote_pwd == audio.pwd);
        assert_eq!(session.remote_candidates, [host(49172)]);
    }
}

mod initial_transport {
    use super::*;
    use crate::ice::IceCredentials;
    use webrtc_formats::sdp_extension::{
        rfc8122::{Fingerprint, Setup},
        rfc8445::{IceLite, IceOption, IceOptions},
    };

    fn audio_offer(source: &str, trickle_index: usize) -> (Sdp, IceCredentials) {
        let (mut offer, [_, audio]) = initial_ice::independent_sections(source);
        offer.attributes.retain(|a| a.name() != "ice-options");
        for (index, media) in offer.media_description.iter_mut().enumerate() {
            media.media_line.port.port = [49170, 49172][index];
            media.attributes.retain(|a| a.name() != "fingerprint");
            let fingerprint = Fingerprint::sha256([["A1", "B2"][index]; 32].join(":"));
            let options = if index == trickle_index {
                IceOptions::trickle()
            } else {
                IceOptions(vec![IceOption::Ice2])
            };
            media
                .attributes
                .extend([fingerprint.into_attr(), options.into_attr()]);
        }
        (offer, audio)
    }

    fn receive_audio(offer: &Sdp) -> crate::errors::WebRtcProtoResult<ClientNegotiatedSession> {
        let params = restart_params(IceMode::Full);
        negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
            server_offer_sdp: &offer.to_string(),
            local_ufrag: params.local_ufrag,
            local_pwd: params.local_pwd,
            cert_fingerprint: params.cert_fingerprint,
            local_candidates: &[],
            want_video: false,
            want_audio: true,
        })
    }

    #[test]
    fn reordered_whip_offer_binds_dtls_and_ice_to_one_transport() {
        let (offer, audio) = audio_offer(&SAMPLE_OFFER.replace("BUNDLE 0 1", "BUNDLE 1 0"), 1);
        let prepared = PreparedClientOffer::prepare(&offer, SessionRole::WhipPublish).unwrap();
        assert!(!prepared.ice_lite());
        let session = prepared.answer(restart_params(IceMode::Full)).unwrap();
        assert_eq!(session.local_ice.bundle_tag, "1");
        assert!(session.remote_ufrag == audio.ufrag && session.remote_pwd == audio.pwd);
        assert!(session.remote_fingerprint == Some(["B2"; 32].join(":")));
        assert_eq!(session.dtls_setup, SetupRole::Passive);
        assert!(session.answer_sdp.contains("a=setup:passive"));
        assert!(session.answer_sdp.contains("a=ice-options:trickle"));
        assert_eq!(
            session.local_ice.attributes.ice_options,
            Some(IceOptions::trickle())
        );
    }

    #[test]
    fn whep_server_offer_signals_trickle_only_for_the_surviving_transport() {
        for index in [0, 1] {
            let (mut offer, audio) = audio_offer(SAMPLE_OFFER, index);
            offer.attributes.push(IceLite.into_attr());
            let client = receive_audio(&offer).unwrap();
            assert!(client.remote_ice_lite);
            assert_eq!(client.local_ice.bundle_tag, "1");
            assert!(client.remote_ufrag == audio.ufrag && client.remote_pwd == audio.pwd);
            assert_eq!(
                client.local_sdp.contains("a=ice-options:trickle"),
                index == 1
            );
            assert_eq!(
                client.local_ice.attributes.ice_options,
                (index == 1).then(IceOptions::trickle)
            );
            assert!(client.remote_fingerprint == Some(["B2"; 32].join(":")));
            assert_eq!(client.dtls_setup, SetupRole::Active);
            assert!(client.local_sdp.contains("a=setup:active"));
        }
    }

    #[test]
    fn rejected_offer_section_cannot_supply_a_required_fingerprint() {
        let (mut offer, _) = audio_offer(SAMPLE_OFFER, 1);
        offer.media_description[1]
            .attributes
            .retain(|a| a.name() != "fingerprint");
        assert!(receive_audio(&offer).is_err());
    }

    fn answer() -> Sdp {
        // The only transport in both local offers is video (MID 0).
        // The remote answer lists the audio section before that tag.
        Sdp::parse(&recvonly_answer(9, 9, "")).unwrap()
    }

    #[test]
    fn both_answers_prefer_the_selected_setup_to_the_session_default() {
        let mut answer = answer();
        answer.media_description[1]
            .attributes
            .push(Setup(SetupRole::Passive).into_attr());
        let (mut client, mut server) = pending_offers();
        let raw = answer.to_string();
        apply_client_offer_answer(&mut client, &raw).unwrap();
        apply_whep_answer(&mut server, &raw).unwrap();
        assert_eq!(client.dtls_setup, SetupRole::Active);
        assert_eq!(server.dtls_setup, SetupRole::Active);
        assert!(client.remote_fingerprint.is_some() && server.remote_fingerprint.is_some());
    }

    #[test]
    fn selected_fingerprint_set_replaces_the_session_set_before_hash_preference() {
        let mut answer = answer();
        let selected = Fingerprint {
            hash_func: "sha-384".into(),
            value: ["C3"; 48].join(":"),
        };
        let mut attributes = vec![selected.clone().into_attr()];
        for expected in [selected, Fingerprint::sha256(["D4"; 32].join(":"))] {
            if expected.hash_func == "sha-256" {
                attributes.push(expected.clone().into_attr());
            }
            let tag = &mut answer.media_description[1].attributes;
            tag.retain(|a| a.name() != "fingerprint");
            tag.extend(attributes.clone());
            let (mut client, mut server) = pending_offers();
            let raw = answer.to_string();
            apply_client_offer_answer(&mut client, &raw).unwrap();
            apply_whep_answer(&mut server, &raw).unwrap();
            assert!(client.remote_fingerprint.as_ref() == Some(&expected.value));
            assert!(server.remote_fingerprint.as_ref() == Some(&expected.value));
        }
    }

    fn assert_answers_rejected(answer: &Sdp) {
        let (mut client, mut server) = pending_offers();
        let raw = answer.to_string();
        assert!(apply_client_offer_answer(&mut client, &raw).is_err());
        assert!(apply_whep_answer(&mut server, &raw).is_err());
        assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
        assert!(client.remote_fingerprint.is_none() && server.remote_fingerprint.is_none());
        assert_eq!(client.dtls_setup, SetupRole::Active);
        assert_eq!(server.dtls_setup, SetupRole::Passive);
        assert!(client.audio.is_some() && server.audio.is_some());
    }

    #[test]
    fn selected_invalid_answer_role_is_rejected_before_commit() {
        let mut answer = answer();
        answer.media_description[1]
            .attributes
            .push(Setup(SetupRole::Actpass).into_attr());
        assert_answers_rejected(&answer);
    }

    #[test]
    fn rejected_answer_section_cannot_supply_a_required_fingerprint() {
        let mut answer = answer();
        answer.media_description[0].media_line.port.port = 0;
        answer.attributes.retain(|a| a.name() != "fingerprint");
        answer.media_description[0]
            .attributes
            .push(Fingerprint::sha256(["E5"; 32].join(":")).into_attr());
        assert_answers_rejected(&answer);
    }
}

#[test]
fn telephone_event_tracks_the_selected_clock_payload_and_peer_digit_set() {
    let (mut publisher, mut server) = pending_offers();
    for offer in [&publisher.local_sdp, &server.answer_sdp] {
        assert!(offer.contains("a=rtpmap:125 telephone-event/48000"));
        assert!(!offer.contains("telephone-event/8000"));
    }
    let answer = |pt: u8, rate: u32, fmtp: Option<&str>| {
        let events = fmtp.map_or(String::new(), |list| format!("a=fmtp:{pt} {list}\r\n"));
        recvonly_answer(9, 9, "")
            .replace("SAVPF 111\r\n", &format!("SAVPF 111 {pt}\r\n"))
            .replace(
                "a=rtpmap:111 opus/48000/2\r\n",
                &format!(
                    "a=rtpmap:111 opus/48000/2\r\na=rtpmap:{pt} telephone-event/{rate}\r\n{events}"
                ),
            )
    };
    let changed = answer(122, 48_000, Some("0-16"));
    assert!(apply_client_offer_answer(&mut publisher, &changed).is_err());
    assert!(apply_whep_answer(&mut server, &changed).is_err());
    assert!(publisher.remote_ufrag.is_empty());
    assert!(server.remote_ufrag.is_empty());
    let limited = answer(125, 48_000, Some("0-9,12,15-40,66"));
    apply_client_offer_answer(&mut publisher, &limited).unwrap();
    apply_whep_answer(&mut server, &limited).unwrap();
    for audio in [publisher.audio.unwrap(), server.audio.unwrap()] {
        let event = audio.telephone_event.unwrap();
        assert_eq!(event.clock_rate, audio.clock_rate);
        assert_eq!(event.events.to_string(), "0-9,12,15-16");
    }

    for (rate, fmtp, expected) in [
        (48_000, None, Some("0-15")),
        (48_000, Some("32-36"), None),
        (8_000, Some("0-16"), None),
    ] {
        let (mut publisher, _) = pending_offers();
        apply_client_offer_answer(&mut publisher, &answer(125, rate, fmtp)).unwrap();
        let audio = publisher.audio.unwrap();
        assert_eq!(audio.codec, RtpAudioCodec::Opus);
        assert_eq!(
            audio
                .telephone_event
                .map(|te| te.events.to_string())
                .as_deref(),
            expected
        );
    }
}

#[test]
fn negotiation_debug_omits_both_descriptions_credentials_and_peer_attributes() {
    let (mut client, mut server) = pending_offers();
    let answer = recvonly_answer(
        9,
        9,
        "a=fmtp:96 x-extension=PRIVATE_FMTP\r\na=candidate:1 1 udp 2122260223 192.0.2.7 50000 typ host\r\n",
    );
    apply_client_offer_answer(&mut client, &answer).unwrap();
    apply_whep_answer(&mut server, &answer).unwrap();
    assert_eq!(client.remote_ufrag, "answerU");
    assert_eq!(server.remote_candidates.len(), 1);
    assert_eq!(
        server.video.as_ref().unwrap().fmtp.as_deref(),
        Some("x-extension=PRIVATE_FMTP")
    );
    let config = WhepMsidConfig {
        default_stream_id: Some("PRIVATE_STREAM".into()),
        video_msids: vec![Msid::with_track("PRIVATE_MSID", "video0")],
        ..Default::default()
    };
    let layer = WhipSimulcastLayerSpec::new("PRIVATE_RID", 1, None);
    let text = format!(
        "{client:?} {server:#?} {:?} {config:?} {layer:?}",
        client.video
    );
    assert!(text.contains("payload_type") && text.contains("clock_rate"));
    for private in [
        "PRIVATE_",
        "pubPassword",
        "srvPassword",
        "answerPassword",
        "answerU",
        "camera",
        "192.0.2.7",
        "BB:CC:DD",
        "a=ice-",
        "m=video",
    ] {
        assert!(
            !text.contains(private),
            "negotiation debug included {private}"
        );
    }
}

#[test]
fn rejected_answer_leaves_both_pending_offers_intact_for_retry() {
    let (mut client, mut server) = pending_offers();
    let client_ice = client.local_ice.clone();
    let server_ice = server.local_ice.clone();
    let answer = recvonly_answer(0, 0, "");
    let client_ssrc = client.video.as_ref().unwrap().ssrc;
    let server_ssrc = server.video.as_ref().unwrap().ssrc;
    let no_tag = recvonly_answer(9, 0, "").replace("BUNDLE 0 1", "BUNDLE 0");
    assert!(apply_client_offer_answer(&mut client, &no_tag).is_err());
    assert!(apply_whep_answer(&mut server, &no_tag).is_err());
    assert!(apply_client_offer_answer(&mut client, &answer).is_err());
    assert!(apply_whep_answer(&mut server, &answer).is_err());
    assert!(client.local_ice == client_ice && server.local_ice == server_ice);
    assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
    assert!(client.audio.is_some() && server.audio.is_some());
    assert_eq!(client.video.as_ref().unwrap().ssrc, client_ssrc);
    assert_eq!(server.video.as_ref().unwrap().ssrc, server_ssrc);

    let retry = recvonly_answer(9, 9, "a=rtcp-fb:96 transport-cc\r\n");
    apply_client_offer_answer(&mut client, &retry).unwrap();
    apply_whep_answer(&mut server, &retry).unwrap();
    assert_eq!(client.local_ice.bundle_tag, "0");
    assert_eq!(server.local_ice.bundle_tag, "0");
    assert!(client.audio.is_some() && server.audio.is_some());
    assert_eq!(client.video.unwrap().mid, "0");
    assert_eq!(server.video.unwrap().mid, "0");
    assert!(client.transport_cc && server.transport_cc);
}

#[test]
fn sendonly_offers_reject_incompatible_answer_directions_without_committing() {
    use crate::errors::WebRtcProtoError;
    use sdp_formats::attributes::media_direction::MediaDirection;
    use yams_diagnostics::{Diagnostic, DiagnosticReport};

    let (mut client, mut server) = pending_offers();
    let good = recvonly_answer(9, 9, "");
    let missing = good.replace("a=recvonly\r\n", "");
    let setup = (client.dtls_setup, server.dtls_setup);
    for (answer, index, label) in [
        (good.replace("a=recvonly", "a=sendonly"), 1, "sendonly"),
        (good.replacen("a=recvonly", "a=sendrecv", 1), 0, "sendrecv"),
        (missing, 1, "sendrecv"),
        // Only audio inherits the incompatible session-level direction.
        (
            good.replacen("a=recvonly\r\n", "", 1)
                .replace("a=setup:active", "a=setup:active\r\na=sendonly"),
            0,
            "sendonly",
        ),
    ] {
        for error in [
            apply_client_offer_answer(&mut client, &answer).unwrap_err(),
            apply_whep_answer(&mut server, &answer).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                WebRtcProtoError::AnswerDirection {
                    media_index,
                    expected: MediaDirection::RecvOnly,
                    actual,
                    origin,
                } if media_index == index && actual.to_str() == label
                    && origin.file().ends_with("answer.rs")
            ));
            let report =
                DiagnosticReport::capture(&error).with_fallback(error.diagnostic().unwrap());
            assert_eq!(report.code(), "webrtc.answer_direction");
            let text = format!("{error:?} {error} {report}");
            assert!(text.contains(&format!("media_index={index}")));
            assert!(text.contains("expected=recvonly"));
            assert!(text.contains(&format!("actual={label}")));
            assert!(!text.contains("answerPassword"));
        }
        assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
        assert!(client.remote_pwd.is_empty() && server.remote_pwd.is_empty());
        assert!(client.remote_fingerprint.is_none() && server.remote_fingerprint.is_none());
        assert_eq!((client.dtls_setup, server.dtls_setup), setup);
        assert!(client.video.as_ref().unwrap().rtx.is_some());
        assert!(server.video.as_ref().unwrap().rtx.is_some());
    }
    // Media attributes override the incompatible session default on retry.
    let retry = good.replace("a=setup:active", "a=setup:active\r\na=sendonly");
    apply_client_offer_answer(&mut client, &retry).unwrap();
    apply_whep_answer(&mut server, &retry).unwrap();
    assert_eq!(client.remote_ufrag, "answerU");
    assert_eq!(server.remote_ufrag, "answerU");
    assert!(client.audio.is_some() && server.audio.is_some());
}

#[test]
fn whep_answer_binds_the_committed_media_and_rtx_declarations_across_retries() {
    let mut client = build_whep_client_offer(WhepClientOfferParams {
        local_ufrag: "playU",
        local_pwd: "playPassword123456789012",
        cert_fingerprint: restart_params(IceMode::Full).cert_fingerprint,
        local_candidates: &[],
        want_video: true,
        want_audio: true,
        preferred_video_codec: None,
        enable_trickle: false,
    })
    .unwrap();
    let proposed = client.video.as_ref().unwrap();
    assert!(proposed.remote_source.is_none());
    assert!(proposed.rtx.unwrap().remote_source.is_none());
    let answer = recvonly_answer(
        9,
        9,
        concat!(
            "a=fmtp:96 packetization-mode=1\r\n",
            "a=rtpmap:101 rtx/90000\r\na=fmtp:101 apt=97\r\n",
            "a=rtpmap:99 rtx/90000\r\na=fmtp:99 apt=invalid\r\n",
            "a=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=96;rtx-time=0\r\n",
            "a=rtpmap:96 h264/90000\r\na=fmtp:96 packetization-mode=1\r\n",
            "a=fmtp:97 apt=96;rtx-time=0\r\n",
        ),
    )
    .replace("a=recvonly", "a=sendonly")
    .replace("SAVPF 111\r\n", "SAVPF 127 0 0\r\n")
    .replace("SAVPF 96\r\n", "SAVPF 95 96 101 99 97 97\r\n");
    let conflict = format!("{answer}a=fmtp:97 apt=101\r\n");
    assert!(apply_client_offer_answer(&mut client, &conflict).is_err());
    assert!(client.video.as_ref().unwrap().remote_source.is_none());
    assert!(client.audio.as_ref().unwrap().remote_source.is_none());
    apply_client_offer_answer(&mut client, &answer).unwrap();
    let video = client.video.as_ref().unwrap();
    let audio = client.audio.as_ref().unwrap();
    assert_ne!(video.ssrc, audio.ssrc);
    assert_eq!(audio.payload_type, 0);
    assert_eq!(
        audio.remote_source,
        Some(RemoteRtpSource {
            media_index: 0,
            payload: RtpPayloadSource {
                format_index: 1,
                rtpmap: RtpMapSource::Static,
                fmtp_index: None,
            },
        })
    );
    let primary = RemoteRtpSource {
        media_index: 1,
        payload: RtpPayloadSource {
            format_index: 1,
            rtpmap: RtpMapSource::Attribute(11),
            fmtp_index: Some(12),
        },
    };
    assert_eq!(video.remote_source, Some(primary));
    let rtx = video.rtx.unwrap();
    assert_eq!((rtx.payload_type, rtx.rtx_time_ms), (97, Some(0)));
    assert_eq!(
        rtx.remote_source,
        Some(RemoteRtxSource {
            payload: RtpPayloadSource {
                format_index: 4,
                rtpmap: RtpMapSource::Attribute(9),
                fmtp_index: Some(13),
            },
            apt: 96,
        })
    );
    // An error after selecting video must also leave the committed association intact.
    let rejected = answer.replacen("a=sendonly", "a=recvonly", 1);
    assert!(apply_client_offer_answer(&mut client, &rejected).is_err());
    let current = client.video.as_ref().unwrap();
    assert_eq!(current.remote_source, Some(primary));
    assert_eq!(current.rtx, Some(rtx));
    let replaced = recvonly_answer(9, 9, "").replace("a=recvonly", "a=sendonly");
    apply_client_offer_answer(&mut client, &replaced).unwrap();
    let current = client.video.as_ref().unwrap();
    assert!(current.rtx.is_none());
    let replacement = current.remote_source.unwrap();
    assert_eq!(replacement.media_index, 1);
    assert_eq!(replacement.payload.rtpmap, RtpMapSource::Attribute(2));
    assert_eq!(replacement.payload.fmtp_index, None);
    assert_eq!(current.payload_type, 96);
}

#[test]
fn recvonly_whep_offer_requires_a_sender_and_accepts_inherited_sendonly_on_retry() {
    use crate::errors::WebRtcProtoError;
    use sdp_formats::attributes::media_direction::MediaDirection;

    let mut client = build_whep_client_offer(WhepClientOfferParams {
        local_ufrag: "playU",
        local_pwd: "playPassword123456789012",
        cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
        local_candidates: &[],
        want_video: true,
        want_audio: true,
        preferred_video_codec: None,
        enable_trickle: false,
    })
    .unwrap();
    let answer = recvonly_answer(9, 9, "");
    assert!(matches!(
        apply_client_offer_answer(&mut client, &answer),
        Err(WebRtcProtoError::AnswerDirection {
            media_index: 1,
            expected: MediaDirection::SendOnly,
            actual: MediaDirection::RecvOnly,
            ..
        })
    ));
    assert!(client.remote_ufrag.is_empty());
    let retry = answer
        .replace("a=recvonly\r\n", "")
        .replace("a=setup:active", "a=setup:active\r\na=sendonly");
    apply_client_offer_answer(&mut client, &retry).unwrap();
    assert_eq!(client.remote_ufrag, "answerU");
    assert!(client.audio.is_some() && client.video.is_some());
}

#[test]
fn unselected_answer_sections_do_not_constrain_the_accepted_direction() {
    let wrong_audio = recvonly_answer(9, 9, "").replacen("a=recvonly", "a=sendonly", 1);
    for answer in [
        wrong_audio.replace("m=audio 9", "m=audio 0"),
        wrong_audio.replace("a=mid:1", "a=mid:unknown"),
        wrong_audio.replace("a=sendonly", "a=inactive"),
        wrong_audio.replace("opus/48000/2", "PCMU/8000"),
    ] {
        let (mut client, mut server) = pending_offers();
        apply_client_offer_answer(&mut client, &answer).unwrap();
        apply_whep_answer(&mut server, &answer).unwrap();
        assert!(client.video.is_some() && server.video.is_some());
        assert!(client.audio.is_none() && server.audio.is_none());
    }
}

#[test]
fn conflicting_payloads_do_not_silently_drop_a_track_or_commit_an_answer() {
    use crate::errors::WebRtcProtoError;
    use sdp_formats::errors::SDPError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let (mut client, mut server) = pending_offers();
    let good = recvonly_answer(9, 9, "");
    for (answer, field, pt, index) in [
        (
            recvonly_answer(9, 9, "a=rtpmap:96 VP8/90000\r\n"),
            "rtpmap",
            96,
            1,
        ),
        (
            recvonly_answer(9, 9, "a=fmtp:96 x=PRIVATE_A\r\na=fmtp:96 x=PRIVATE_B\r\n"),
            "fmtp",
            96,
            1,
        ),
        (
            good.replace("a=rtpmap:111", "a=rtpmap:111 opus/8000/2\r\na=rtpmap:111"),
            "rtpmap",
            111,
            0,
        ),
        // A wrong video direction must not mask a conflicting audio declaration.
        (
            good.replace("a=recvonly", "a=sendonly")
                .replace("a=rtpmap:111", "a=rtpmap:111 opus/8000/2\r\na=rtpmap:111"),
            "rtpmap",
            111,
            0,
        ),
    ] {
        for error in [
            apply_client_offer_answer(&mut client, &answer).unwrap_err(),
            apply_whep_answer(&mut server, &answer).unwrap_err(),
        ] {
            assert!(matches!(error, WebRtcProtoError::Payloads(_)));
            assert!(matches!(
                find_source::<SDPError>(&error),
                Some(SDPError::ConflictingPayload { attribute, payload_type })
                    if *attribute == field && *payload_type == pt
            ));
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "sdp.payload_conflict");
            assert_eq!(report.frames()[0].operation(), "webrtc.rtp_payloads");
            assert!(report.frames()[0].location().file().ends_with("answer.rs"));
            let text = report.to_string();
            assert!(text.contains(&format!("media_index={index}")));
            assert!(text.contains(&format!("payload_type={pt}")));
            assert!(text.contains(&format!("attribute={field}")));
            assert!(!format!("{error:?} {error} {text}").contains("PRIVATE_"));
        }
        assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
        assert!(client.video.is_some() && server.video.is_some());
        assert!(client.audio.is_some() && server.audio.is_some());
    }
    apply_client_offer_answer(&mut client, &good).unwrap();
    apply_whep_answer(&mut server, &good).unwrap();
    assert_eq!(client.remote_ufrag, "answerU");
    assert_eq!(server.remote_ufrag, "answerU");
}

#[test]
fn optional_payloads_do_not_block_a_supported_offer_alternative() {
    // PT 95 has no mapping. PT 96 is unknown. PT 102 repeats the same
    // mapping, its optional RTX has an unusable apt, and 104 is unadvertised.
    let offer = SAMPLE_OFFER
        .replace("SAVPF 96 102", "SAVPF 95 96 102")
        .replace("VP8/90000", "UNKNOWN/90000")
        .replace(
            "a=rtpmap:102 H264/90000",
            concat!(
                "a=rtpmap:102 h264/90000\r\na=rtpmap:102 H264/90000\r\n",
                "a=rtpmap:104 VP8/90000\r\na=rtpmap:104 VP9/90000",
            ),
        )
        .replace("apt=102;rtx-time=3000", "apt=invalid");
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: &offer,
        local_ufrag: "playerU",
        local_pwd: "playerPassword1234567890123",
        cert_fingerprint: fp,
        local_candidates: &[],
        want_video: true,
        want_audio: true,
    })
    .unwrap();
    let video = answer.video.unwrap();
    assert_eq!(video.payload_type, 102);
    assert_eq!(video.codec, RtpVideoCodec::H264);
    assert_eq!(
        video.remote_source,
        Some(RemoteRtpSource {
            media_index: 0,
            payload: RtpPayloadSource {
                format_index: 2,
                rtpmap: RtpMapSource::Attribute(9),
                fmtp_index: Some(12),
            },
        })
    );
    assert!(video.rtx.is_none());
    assert!(answer.audio.is_some());
}

#[test]
fn rtcp_mux_skips_conflicting_primary_and_optional_payloads_before_selection() {
    let mut offer = SAMPLE_OFFER
        .replace("SAVPF 96 102 103", "SAVPF 64 102 95 103")
        .replace("rtpmap:96 VP8", "rtpmap:64 VP8")
        .replace(
            "a=rtpmap:103 rtx/90000",
            "a=rtpmap:95 rtx/90000\r\na=fmtp:95 apt=102\r\na=rtpmap:103 rtx/90000",
        )
        .replace("SAVPF 111\r\n", "SAVPF 94 111 93 125 92 63\r\n");
    offer.push_str(concat!(
        "a=rtpmap:94 opus/48000/2\r\n",
        "a=rtpmap:93 telephone-event/48000\r\na=rtpmap:125 telephone-event/48000\r\n",
        "a=rtpmap:92 red/48000/2\r\na=fmtp:92 111/111\r\n",
        "a=rtpmap:63 red/48000/2\r\na=fmtp:63 111/111\r\n",
    ));
    let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: &offer,
        local_ufrag: "playerU",
        local_pwd: "playerPassword1234567890123",
        cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
        local_candidates: &[],
        want_video: true,
        want_audio: true,
    })
    .unwrap();
    let video = answer.video.unwrap();
    assert_eq!(
        (video.payload_type, video.rtx.unwrap().payload_type),
        (102, 103)
    );
    assert_eq!(
        video.remote_source,
        Some(RemoteRtpSource {
            media_index: 0,
            payload: RtpPayloadSource {
                format_index: 1,
                rtpmap: RtpMapSource::Attribute(8),
                fmtp_index: Some(9),
            },
        })
    );
    assert_eq!(
        video.rtx.unwrap().remote_source,
        Some(RemoteRtxSource {
            payload: RtpPayloadSource {
                format_index: 3,
                rtpmap: RtpMapSource::Attribute(12),
                fmtp_index: Some(13),
            },
            apt: 102,
        })
    );
    let audio = answer.audio.unwrap();
    assert_ne!(video.ssrc, audio.ssrc);
    assert_eq!(audio.remote_source.unwrap().media_index, 1);
    assert_eq!(audio.remote_source.unwrap().payload.format_index, 1);
    assert_eq!(
        (
            audio.payload_type,
            audio.telephone_event.unwrap().payload_type
        ),
        (111, 125)
    );
    assert_eq!(answer.audio_fec.unwrap().red_pt, 63);
    let local = Sdp::parse(&answer.local_sdp).unwrap();
    assert!(
        local
            .media_description
            .iter()
            .all(sdp_formats::attributes::rtcp::RtcpMux::offered_by)
    );
}

#[test]
fn rtcp_mux_answer_without_a_safe_payload_preserves_pending_offers_for_retry() {
    let (mut client, mut server) = pending_offers();
    let answer = recvonly_answer(0, 9, "").replace("a=mid:0\r\n", "a=mid:0\r\na=rtcp-mux\r\n");
    let unsafe_only = answer
        .replace("SAVPF 96\r\n", "SAVPF 64\r\n")
        .replace("rtpmap:96 H264", "rtpmap:64 H264");
    assert!(apply_client_offer_answer(&mut client, &unsafe_only).is_err());
    assert!(apply_whep_answer(&mut server, &unsafe_only).is_err());
    assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());

    let mut retry = answer.replace("SAVPF 96\r\n", "SAVPF 64 96 95 97\r\n");
    retry.push_str(concat!(
        "a=rtpmap:64 H264/90000\r\n",
        "a=rtpmap:95 rtx/90000\r\na=fmtp:95 apt=96\r\n",
        "a=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=96\r\n",
    ));
    apply_client_offer_answer(&mut client, &retry).unwrap();
    apply_whep_answer(&mut server, &retry).unwrap();
    for video in [client.video.unwrap(), server.video.unwrap()] {
        assert_eq!(
            (video.payload_type, video.rtx.unwrap().payload_type),
            (96, 97)
        );
    }
}

#[test]
fn rtcp_mux_checks_selected_payloads_even_for_a_single_media_section() {
    let (client, _) = pending_offers();
    let mut audio = client.audio.unwrap();
    for (pt, safe) in [(63, true), (64, false), (95, false), (96, true)] {
        audio.telephone_event.as_mut().unwrap().payload_type = pt;
        assert_eq!(
            super::validate_bundle(None, Some(&audio), None, None).is_ok(),
            safe
        );
    }
}

#[test]
fn answer_twcc_requires_feedback_on_the_accepted_payload() {
    for (feedback, expected) in [
        ("", false),
        ("a=rtcp-fb:97 transport-cc\r\n", false),
        ("a=rtcp-fb:* transport-cc\r\n", true),
        ("a=rtcp-fb:96 transport-cc\r\n", true),
    ] {
        let (mut client, mut server) = pending_offers();
        let answer = recvonly_answer(0, 9, feedback);
        apply_client_offer_answer(&mut client, &answer).unwrap();
        apply_whep_answer(&mut server, &answer).unwrap();
        assert!(client.audio.is_none() && server.audio.is_none());
        assert!(client.video.unwrap().rtx.is_none() && server.video.unwrap().rtx.is_none());
        assert_eq!(client.transport_cc, expected, "{feedback:?}");
        assert_eq!(server.transport_cc, expected, "{feedback:?}");
        assert_eq!(client.extmap.transport_wide_cc, expected.then_some(5));
        assert_eq!(server.extmap.transport_wide_cc, expected.then_some(5));
    }
}

#[test]
fn rejected_media_cannot_contribute_extensions_to_the_answer() {
    let (mut client, mut server) = pending_offers();
    let answer = recvonly_answer(9, 9, "a=rtcp-fb:96 transport-cc\r\n")
        .replace("a=recvonly\r\na=rtpmap:96", "a=inactive\r\na=rtpmap:96");
    apply_client_offer_answer(&mut client, &answer).unwrap();
    apply_whep_answer(&mut server, &answer).unwrap();
    assert!(client.video.is_none() && server.video.is_none());
    assert_eq!(client.audio.unwrap().mid, "1");
    assert_eq!(server.audio.unwrap().mid, "1");
    assert!(client.extmap.is_empty() && server.extmap.is_empty());
    assert!(!client.transport_cc && !server.transport_cc);

    // A rejected non-tag section must not contribute either extensions or
    // conflicting payload declarations, even when the tag is active.
    let (mut client, mut server) = pending_offers();
    let answer = recvonly_answer(0, 9, "")
        .replace(&format!("a=extmap:5 {EXTMAP_URI_TRANSPORT_WIDE_CC}\r\n"), "")
        .replace(
            "a=rtpmap:111 opus/48000/2\r\n",
            &format!(
                "a=rtpmap:111 opus/48000/2\r\na=rtpmap:111 PCMU/8000\r\na=extmap:5 {EXTMAP_URI_TRANSPORT_WIDE_CC}\r\na=rtcp-fb:111 transport-cc\r\n"
            ),
        );
    apply_client_offer_answer(&mut client, &answer).unwrap();
    apply_whep_answer(&mut server, &answer).unwrap();
    assert!(client.audio.is_none() && server.audio.is_none());
    assert!(client.video.is_some() && server.video.is_some());
    assert!(client.extmap.is_empty() && server.extmap.is_empty());
    assert!(!client.transport_cc && !server.transport_cc);
}

#[test]
fn inactive_or_unmatched_tracks_do_not_apply_remote_state() {
    for answer in [
        recvonly_answer(9, 9, "").replace("a=recvonly", "a=inactive"),
        recvonly_answer(0, 9, "").replace("a=mid:0", "a=mid:unknown"),
        recvonly_answer(0, 9, "").replace("H264/90000", "VP8/90000"),
        recvonly_answer(0, 9, "").replace("a=setup:active", "a=setup:actpass"),
    ] {
        let (mut client, mut server) = pending_offers();
        assert!(apply_client_offer_answer(&mut client, &answer).is_err());
        assert!(apply_whep_answer(&mut server, &answer).is_err());
        assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
        assert!(client.audio.is_some() && server.audio.is_some());
        assert!(client.video.unwrap().rtx.is_some() && server.video.unwrap().rtx.is_some());
    }
}

#[test]
fn bundled_only_offer_keeps_its_zero_port_track_without_enabling_unconfirmed_twcc() {
    let (client, _) = pending_offers();
    assert!(client.local_sdp.contains("m=audio 0 "));
    assert!(client.local_sdp.contains("a=bundle-only\r\n"));
    let offer = client
        .local_sdp
        .replace("a=rtcp-fb:96 transport-cc\r\n", "")
        .replace("a=rtcp-fb:111 transport-cc\r\n", "");
    let answer = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &offer,
        local_ufrag: "srvUfrag",
        local_pwd: "srvPassword1234567890123",
        cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
        candidate_ips: &[],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    }).unwrap();
    assert_eq!(answer.audio.unwrap().mid, "1");
    assert!(answer.video.is_some());
    assert!(!answer.transport_cc);
    assert!(!answer.answer_sdp.contains(EXTMAP_URI_TRANSPORT_WIDE_CC));
}

#[test]
fn bundle_664_only_negotiated_telephone_events_reserve_a_payload_on_both_receivers() {
    use crate::errors::WebRtcProtoError;

    // Both receivers select H264 (102) and its RTX (103).
    let base = SAMPLE_OFFER
        .replace("SAVPF 96 102", "SAVPF 102")
        .replace("a=rtpmap:96 VP8/90000\r\n", "");
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    for (pt, rate, conflict) in [
        (125, 48_000, false),
        (102, 8_000, false), // wrong clock, so this event is not selected
        (102, 48_000, true),
        (103, 48_000, true),
    ] {
        let mut offer = base.replace("SAVPF 111\r\n", &format!("SAVPF 111 {pt}\r\n"));
        offer.push_str(&format!("a=rtpmap:{pt} telephone-event/{rate}\r\n"));
        let whip = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword12345678901234",
            cert_fingerprint: fp,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        });
        let whep = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
            server_offer_sdp: &offer,
            local_ufrag: "playerU",
            local_pwd: "playerPassword1234567890123",
            cert_fingerprint: fp,
            local_candidates: &[],
            want_video: true,
            want_audio: true,
        });
        for result in [
            whip.map(|s| (s.video, s.audio)),
            whep.map(|s| (s.video, s.audio)),
        ] {
            if conflict {
                assert!(matches!(result, Err(WebRtcProtoError::Negotiation(reason))
                    if reason == "conflicting payload types in BUNDLE"));
            } else {
                let (video, audio) = result.unwrap();
                let video = video.unwrap();
                assert_eq!(video.payload_type, 102);
                assert_eq!(video.rtx.unwrap().payload_type, 103);
                assert_eq!(
                    audio
                        .unwrap()
                        .telephone_event
                        .map(|event| event.payload_type),
                    (rate == 48_000).then_some(pt)
                );
            }
        }
    }
}

#[test]
fn bundle_664_rtx_collision_in_answer_preserves_both_pending_offers_for_retry() {
    use crate::errors::WebRtcProtoError;

    let (mut client, mut server) = pending_offers();
    let answer = |rtx| {
        recvonly_answer(
            9,
            9,
            &format!("a=rtpmap:{rtx} rtx/90000\r\na=fmtp:{rtx} apt=96\r\n"),
        )
        .replace("SAVPF 96\r\n", &format!("SAVPF 96 {rtx}\r\n"))
        .replace("SAVPF 111\r\n", "SAVPF 111 125\r\n")
        .replace(
            "a=rtpmap:111",
            "a=rtpmap:125 telephone-event/48000\r\na=rtpmap:111",
        )
    };
    let conflict = answer(125);
    for result in [
        apply_client_offer_answer(&mut client, &conflict),
        apply_whep_answer(&mut server, &conflict),
    ] {
        assert!(matches!(result, Err(WebRtcProtoError::Negotiation(reason))
            if reason == "conflicting payload types in BUNDLE"));
    }
    assert!(client.remote_ufrag.is_empty() && server.remote_ufrag.is_empty());
    let retry = answer(97);
    apply_client_offer_answer(&mut client, &retry).unwrap();
    apply_whep_answer(&mut server, &retry).unwrap();
    for (audio, video) in [(client.audio, client.video), (server.audio, server.video)] {
        assert_eq!(audio.unwrap().telephone_event.unwrap().payload_type, 125);
        assert_eq!(video.unwrap().rtx.unwrap().payload_type, 97);
    }
}

#[test]
fn bundle_664_telephone_event_cannot_alias_a_selected_fec_payload() {
    let (_, offer) = pending_offers();
    let mut audio = offer.audio.unwrap();
    let video = offer.video.as_ref();
    let red = NegotiatedVideoFec::RedUlpFec {
        red_pt: 116,
        ulpfec_pt: 117,
    };
    let audio_red = NegotiatedAudioFec { red_pt: 63 };
    super::validate_bundle(video, Some(&audio), Some(red), Some(audio_red)).unwrap();
    for pt in [116, 117, audio_red.red_pt] {
        audio.telephone_event.as_mut().unwrap().payload_type = pt;
        assert!(super::validate_bundle(video, Some(&audio), Some(red), Some(audio_red)).is_err());
    }
}

#[test]
fn bundle_rejects_audio_collisions_with_video_and_rtx() {
    let (_, offer) = pending_offers();
    let video = offer.video.unwrap();
    let mut audio = offer.audio.unwrap();
    for pt in [video.payload_type, video.rtx.unwrap().payload_type] {
        audio.payload_type = pt;
        assert!(super::validate_bundle(Some(&video), Some(&audio), None, None).is_err());
    }
    // FEC PT collisions with video, RTX, or audio must also fail.
    audio.payload_type = 111;
    let colliding_flex = NegotiatedVideoFec::FlexFec {
        payload_type: audio.payload_type,
        ssrc: video.ssrc.wrapping_add(9),
        remote_ssrc: None,
        repair_window_us: 200_000,
    };
    assert!(
        super::validate_bundle(Some(&video), Some(&audio), Some(colliding_flex), None).is_err()
    );
    let colliding_red = NegotiatedVideoFec::RedUlpFec {
        red_pt: video.rtx.unwrap().payload_type,
        ulpfec_pt: 117,
    };
    assert!(super::validate_bundle(Some(&video), Some(&audio), Some(colliding_red), None).is_err());
    let colliding_audio_red = NegotiatedAudioFec { red_pt: 118 };
    let ok_flex = NegotiatedVideoFec::FlexFec {
        payload_type: 118,
        ssrc: video.ssrc.wrapping_add(9),
        remote_ssrc: None,
        repair_window_us: 200_000,
    };
    assert!(
        super::validate_bundle(
            Some(&video),
            Some(&audio),
            Some(ok_flex),
            Some(colliding_audio_red),
        )
        .is_err()
    );
}

#[test]
fn sdp_datachannel_zero_limit_fail_closed_attrs_unoffered_fec_and_non_colliding_ssrc() {
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    // Offer with max-message-size:0 is valid per RFC 8841 §6, and Answer advertises local receive limit (not 0).
    let (client, _) = pending_offers();
    let dc_offer = format!(
        "{}m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:2\r\n\
         a=sctp-port:5000\r\n\
         a=max-message-size:0\r\n",
        client
            .local_sdp
            .replace("a=group:BUNDLE 0 1", "a=group:BUNDLE 0 1 2")
    );
    let negotiated = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &dc_offer,
        local_ufrag: "srvU",
        local_pwd: "srvPassword12345678901234",
        cert_fingerprint: fp,
        candidate_ips: &[],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    let dc = negotiated.datachannel.unwrap();
    assert_eq!(dc.max_message_size, crate::sctp::HARD_MAX_MESSAGE_SIZE);
    assert!(
        negotiated.answer_sdp.contains(&format!(
            "a=max-message-size:{}",
            crate::sctp::DEFAULT_MAX_MESSAGE_SIZE
        )),
        "answer must advertise local receive limit, not min(local, remote)"
    );

    // Malformed explicit sctp-port and max-message-size fail closed.
    for bad in [
        dc_offer.replace("a=sctp-port:5000", "a=sctp-port:0"),
        dc_offer.replace("a=sctp-port:5000", "a=sctp-port:bad"),
        dc_offer.replace("a=max-message-size:0", "a=max-message-size:abc"),
    ] {
        assert!(
            negotiate_sdp(NegotiateParams {
                role: SessionRole::WhipPublish,
                offer_sdp: &bad,
                local_ufrag: "srvU",
                local_pwd: "srvPassword12345678901234",
                cert_fingerprint: fp,
                candidate_ips: &[],
                udp_port: 8000,
                tcp_port: None,
                ice_mode: IceMode::Lite,
                has_video: true,
                has_audio: true,
                whep_msid: WhepMsidConfig::default(),
            })
            .is_err()
        );
    }

    // Answer introducing un-offered video FlexFEC must be rejected.
    let (mut client_no_fec, _) = pending_offers();
    let unoffered_fec_answer = recvonly_answer(9, 9, "").replace(
        "m=video 9 UDP/TLS/RTP/SAVPF 96",
        "m=video 9 UDP/TLS/RTP/SAVPF 96 118",
    )
    .replace(
        "a=rtpmap:96 H264/90000\r\n",
        "a=rtpmap:96 H264/90000\r\na=rtpmap:118 flexfec-03/90000\r\na=fmtp:118 repair-window=200000\r\n",
    );
    assert!(apply_client_offer_answer(&mut client_no_fec, &unoffered_fec_answer).is_err());

    // Malformed FlexFEC repair-window fails closed.
    let bad_flex = dc_offer
        .replace(
            "m=video 9 UDP/TLS/RTP/SAVPF 96",
            "m=video 9 UDP/TLS/RTP/SAVPF 96 118",
        )
        .replace(
            "a=rtpmap:96 H264/90000\r\n",
            "a=rtpmap:96 H264/90000\r\na=rtpmap:118 flexfec-03/90000\r\na=fmtp:118 repair-window=0\r\n",
        );
    assert!(
        negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &bad_flex,
            local_ufrag: "srvU",
            local_pwd: "srvPassword12345678901234",
            cert_fingerprint: fp,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .is_err()
    );

    // Simulcast FlexFEC SSRC must not collide with any layer SSRC.
    let layers = vec![
        crate::negotiate::WhipSimulcastLayerSpec {
            rid: "l".into(),
            paused: false,
            max_width: Some(320),
            max_height: Some(180),
            max_br: Some(200_000),
            ssrc: 100_000,
            rtx_ssrc: Some(100_001),
        },
        crate::negotiate::WhipSimulcastLayerSpec {
            rid: "h".into(),
            paused: false,
            max_width: Some(640),
            max_height: Some(360),
            max_br: Some(800_000),
            ssrc: 100_002, // deliberately equals primary.wrapping_add(2)!
            rtx_ssrc: Some(100_003),
        },
    ];
    let whip = build_whip_client_offer_with_extensions(
        WhipClientOfferParams {
            video_codec: Some(RtpVideoCodec::H264),
            video_fmtp: None,
            audio_codec: None,
            enable_video_rtx: true,
            enable_trickle: true,
            stream_id: "s",
            local_ufrag: "u",
            local_pwd: "password1234567890123456",
            cert_fingerprint: fp,
            local_candidates: &[],
            simulcast_layers: &layers,
        },
        OfferExtensions {
            datachannel: false,
            video_fec: true,
            audio_red: false,
            aac: None,
        },
    )
    .unwrap();
    if let Some(NegotiatedVideoFec::FlexFec { ssrc, .. }) = whip.video_fec {
        assert!(
            !matches!(ssrc, 100_000..=100_003),
            "colliding fec ssrc {ssrc}"
        );
    } else {
        panic!("expected FlexFec");
    }
}

#[test]
fn rtcp_rsize_is_negotiated_only_when_every_accepted_section_supports_it() {
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let base_offer = recvonly_answer(9, 9, "").replace("a=recvonly", "a=sendonly");
    let both_offer = base_offer.replace("a=rtpmap:", "a=rtcp-rsize\r\na=rtpmap:");
    let audio_only_offer = base_offer.replace("a=rtpmap:111", "a=rtcp-rsize\r\na=rtpmap:111");
    let negotiate = |offer: &str, has_video: bool, has_audio: bool| {
        negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword12345678901234",
            cert_fingerprint: fp,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video,
            has_audio,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap()
    };

    let none = negotiate(&base_offer, true, true);
    assert!(!none.rtcp_rsize);
    assert!(!none.answer_sdp.contains("a=rtcp-rsize"));

    let mixed = negotiate(&audio_only_offer, true, true);
    assert!(!mixed.rtcp_rsize);
    assert!(!mixed.answer_sdp.contains("a=rtcp-rsize"));

    let audio_only = negotiate(&audio_only_offer, false, true);
    assert!(audio_only.rtcp_rsize);
    assert!(audio_only.answer_sdp.contains("a=rtcp-rsize"));

    let both = negotiate(&both_offer, true, true);
    assert!(both.rtcp_rsize);
    assert_eq!(both.answer_sdp.matches("a=rtcp-rsize").count(), 2);

    // Client-offer advertises a=rtcp-rsize, and only enables it when answered.
    let (mut cli, mut srv) = pending_offers();
    assert!(!cli.rtcp_rsize && !srv.rtcp_rsize);
    assert!(cli.local_sdp.contains("a=rtcp-rsize"));
    assert!(srv.answer_sdp.contains("a=rtcp-rsize"));
    let ans_without = recvonly_answer(9, 9, "");
    apply_client_offer_answer(&mut cli, &ans_without).unwrap();
    apply_whep_answer(&mut srv, &ans_without).unwrap();
    assert!(!cli.rtcp_rsize && !srv.rtcp_rsize);

    let (mut cli2, mut srv2) = pending_offers();
    let ans_with = ans_without.replace("a=rtpmap:", "a=rtcp-rsize\r\na=rtpmap:");
    apply_client_offer_answer(&mut cli2, &ans_with).unwrap();
    apply_whep_answer(&mut srv2, &ans_with).unwrap();
    assert!(cli2.rtcp_rsize && srv2.rtcp_rsize);

    // RFC 8859: bundled answer sections disagreeing on a=rtcp-rsize must be rejected without mutating state.
    let (mut cli_bad, mut srv_bad) = pending_offers();
    let ans_mixed = ans_without.replace("a=rtpmap:111", "a=rtcp-rsize\r\na=rtpmap:111");
    assert!(apply_client_offer_answer(&mut cli_bad, &ans_mixed).is_err());
    assert!(apply_whep_answer(&mut srv_bad, &ans_mixed).is_err());
    assert!(cli_bad.remote_ufrag.is_empty() && srv_bad.remote_ufrag.is_empty());

    // Rejected section (port 0) does not prevent enabling a=rtcp-rsize on the sole accepted section.
    let (mut cli_one, mut srv_one) = pending_offers();
    let ans_one = recvonly_answer(0, 9, "a=rtcp-rsize\r\n");
    apply_client_offer_answer(&mut cli_one, &ans_one).unwrap();
    apply_whep_answer(&mut srv_one, &ans_one).unwrap();
    assert!(cli_one.rtcp_rsize && srv_one.rtcp_rsize);
}

#[test]
fn datachannel_bundle_and_fec_offer_answer_roundtrip() {
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let cli_fp = "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99";
    let srv_fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

    let mut whip_cli = build_whip_client_offer_with_extensions(
        WhipClientOfferParams {
            local_ufrag: "cliU",
            local_pwd: "cliPassword123456789012",
            cert_fingerprint: cli_fp,
            local_candidates: &[],
            stream_id: "cam",
            video_codec: Some(RtpVideoCodec::H264),
            video_fmtp: None,
            enable_video_rtx: true,
            simulcast_layers: &[],
            audio_codec: Some(RtpAudioCodec::Opus),
            enable_trickle: false,
        },
        OfferExtensions {
            datachannel: true,
            video_fec: true,
            audio_red: true,
            aac: None,
        },
    )
    .unwrap();
    assert!(
        whip_cli
            .local_sdp
            .contains("m=application 0 UDP/DTLS/SCTP webrtc-datachannel")
    );
    assert!(whip_cli.local_sdp.contains("a=sctp-port:5000"));
    assert!(whip_cli.local_sdp.contains("a=max-message-size:"));
    assert!(whip_cli.local_sdp.contains("flexfec-03/90000"));
    assert!(whip_cli.local_sdp.contains("red/48000/2"));

    let whip_srv = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &whip_cli.local_sdp,
        local_ufrag: "srvU",
        local_pwd: "srvPassword123456789012",
        cert_fingerprint: srv_fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    assert!(whip_srv.datachannel.is_some());
    assert!(matches!(
        whip_srv.video_fec,
        Some(NegotiatedVideoFec::FlexFec {
            payload_type: 118,
            ..
        })
    ));
    assert_eq!(whip_srv.audio_fec, Some(NegotiatedAudioFec { red_pt: 63 }));
    assert!(whip_srv.rtcp_rsize);
    assert!(whip_srv.answer_sdp.contains("a=group:BUNDLE 0 1 2"));

    apply_client_offer_answer(&mut whip_cli, &whip_srv.answer_sdp).unwrap();
    assert!(whip_cli.datachannel.is_some());
    assert!(matches!(
        whip_cli.video_fec,
        Some(NegotiatedVideoFec::FlexFec {
            payload_type: 118,
            ..
        })
    ));
    assert_eq!(whip_cli.audio_fec, Some(NegotiatedAudioFec { red_pt: 63 }));

    // Also verify RED+ULPFEC fallback when FlexFEC is absent.
    let red_ulpfec_offer = SAMPLE_OFFER
        .replace("SAVPF 96 102 103", "SAVPF 96 102 103 116 117")
        .replace(
            "a=rtpmap:103 rtx/90000\r\n",
            "a=rtpmap:103 rtx/90000\r\na=rtpmap:116 red/90000\r\na=rtpmap:117 ulpfec/90000\r\n",
        );
    let red_ans = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &red_ulpfec_offer,
        local_ufrag: "srvU",
        local_pwd: "srvPassword123456789012",
        cert_fingerprint: srv_fp,
        candidate_ips: &ips,
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    assert_eq!(
        red_ans.video_fec,
        Some(NegotiatedVideoFec::RedUlpFec {
            red_pt: 116,
            ulpfec_pt: 117,
        })
    );
    assert!(red_ans.answer_sdp.contains("a=rtpmap:116 red/90000"));
    assert!(red_ans.answer_sdp.contains("a=rtpmap:117 ulpfec/90000"));
}

#[test]
fn whep_hevc_keeps_rtx_or_flexfec_without_interleaving_red_repair() {
    let answer = |role, offer_sdp: &str| {
        negotiate_sdp(NegotiateParams {
            role,
            offer_sdp,
            local_ufrag: "srvU",
            local_pwd: "srvPassword123456789012",
            cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap()
    };
    let avc = SAMPLE_OFFER
        .replace("a=sendonly", "a=recvonly")
        .replace("SAVPF 96 102 103", "SAVPF 96 102 103 116 117")
        .replace(
            "a=rtpmap:103 rtx/90000\r\n",
            "a=rtpmap:103 rtx/90000\r\na=rtpmap:116 red/90000\r\na=rtpmap:117 ulpfec/90000\r\n",
        );
    let hevc = avc.replace("H264/90000", "H265/90000").replace(
        "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n",
        "",
    );
    let no_rtx = hevc
        .replace("102 103 116", "102 116")
        .replace("a=rtpmap:103 rtx/90000\r\n", "")
        .replace("a=fmtp:103 apt=102;rtx-time=3000\r\n", "")
        .replace("a=ssrc-group:FID 111111 222222\r\n", "")
        .replace("a=ssrc:222222 cname:obs-client\r\n", "");
    for (offer, rtx) in [(&hevc, Some(103)), (&no_rtx, None)] {
        let session = answer(SessionRole::WhepPlay, offer);
        let video = session.video.unwrap();
        assert_eq!(video.codec, RtpVideoCodec::H265);
        assert_eq!(video.rtx.map(|v| v.payload_type), rtx);
        assert_eq!(session.video_fec, None);
        assert_eq!(session.answer_sdp.contains("rtx/90000"), rtx.is_some());
        assert!(!session.answer_sdp.contains("red/90000"));
        assert!(!session.answer_sdp.contains("ulpfec/90000"));
        assert!(session.answer_sdp.contains("H265/90000"));
    }
    let flex = hevc.replace("103 116 117", "103 116 117 118").replace(
        "a=rtpmap:117 ulpfec/90000\r\n",
        "a=rtpmap:117 ulpfec/90000\r\na=rtpmap:118 flexfec-03/90000\r\na=fmtp:118 repair-window=200000\r\n",
    );
    let session = answer(SessionRole::WhepPlay, &flex);
    assert!(matches!(
        session.video_fec,
        Some(NegotiatedVideoFec::FlexFec {
            payload_type: 118,
            ..
        })
    ));
    assert!(session.answer_sdp.contains("flexfec-03/90000"));
    assert!(!session.answer_sdp.contains("red/90000"));
    for session in [
        answer(
            SessionRole::WhipPublish,
            &hevc.replace("a=recvonly", "a=sendonly"),
        ),
        answer(SessionRole::WhepPlay, &avc),
    ] {
        assert_eq!(
            session.video_fec,
            Some(NegotiatedVideoFec::RedUlpFec {
                red_pt: 116,
                ulpfec_pt: 117,
            })
        );
        assert!(session.answer_sdp.contains("red/90000"));
        assert!(session.answer_sdp.contains("ulpfec/90000"));
    }
}

#[test]
fn sdp_fail_closed_duplicates_bundle_audio_red_mid_dc_only_and_simulcast_fec_fr() {
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let (client, _) = pending_offers();
    let dc_offer = format!(
        "{}m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:2\r\n\
         a=sctp-port:5000\r\n\
         a=max-message-size:65536\r\n",
        client
            .local_sdp
            .replace("a=group:BUNDLE 0 1", "a=group:BUNDLE 0 1 2")
    );
    let call = |sdp: &str, role: SessionRole| {
        negotiate_sdp(NegotiateParams {
            role,
            offer_sdp: sdp,
            local_ufrag: "srvU",
            local_pwd: "srvPassword12345678901234",
            cert_fingerprint: fp,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
    };

    // Duplicate sctp-port / max-message-size must fail closed.
    let dup_port = dc_offer.replace(
        "a=sctp-port:5000\r\n",
        "a=sctp-port:5000\r\na=sctp-port:5001\r\n",
    );
    assert!(call(&dup_port, SessionRole::WhipPublish).is_err());
    let dup_max = dc_offer.replace(
        "a=max-message-size:65536\r\n",
        "a=max-message-size:65536\r\na=max-message-size:1024\r\n",
    );
    assert!(call(&dup_max, SessionRole::WhipPublish).is_err());

    // Malformed a=group:BUNDLE must fail closed instead of treating offer as unbundled.
    let bad_bundle = dc_offer.replace("a=group:BUNDLE 0 1 2", "a=group:");
    assert!(call(&bad_bundle, SessionRole::WhipPublish).is_err());

    // Malformed audio RED fmtp must fail closed both in offers and answers.
    let bad_audio_red_offer = SAMPLE_OFFER.replace("SAVPF 111", "SAVPF 111 63").replace(
        "a=rtpmap:111 opus/48000/2\r\n",
        "a=rtpmap:111 opus/48000/2\r\na=rtpmap:63 red/48000/2\r\na=fmtp:63 not-a-pt\r\n",
    );
    assert!(call(&bad_audio_red_offer, SessionRole::WhipPublish).is_err());

    let mut cli_no_red = build_whep_client_offer_with_extensions(
        WhepClientOfferParams {
            local_ufrag: "cliU",
            local_pwd: "cliPassword12345678901234",
            cert_fingerprint: fp,
            local_candidates: &[],
            want_video: false,
            want_audio: true,
            preferred_video_codec: None,
            enable_trickle: true,
        },
        OfferExtensions {
            datachannel: true,
            video_fec: false,
            audio_red: false,
            aac: None,
        },
    )
    .unwrap();
    let bad_audio_red_answer = format!(
        "v=0\r\n\
         o=- 1 2 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         t=0 0\r\n\
         a=group:BUNDLE 0 1\r\n\
         m=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:0\r\n\
         a=ice-ufrag:srvU\r\n\
         a=ice-pwd:srvPassword12345678901234\r\n\
         a=fingerprint:sha-256 {fp}\r\n\
         a=setup:passive\r\n\
         a=rtcp-mux\r\n\
         a=sendonly\r\n\
         a=rtpmap:111 opus/48000/2\r\n\
         a=rtpmap:63 red/48000/2\r\n\
         a=fmtp:63 111/bad\r\n\
         m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:1\r\n\
         a=sctp-port:5000\r\n"
    );
    assert!(apply_client_offer_answer(&mut cli_no_red, &bad_audio_red_answer).is_err());

    // Missing or duplicate a=mid on accepted DataChannel answer fails closed.
    let valid_dc_answer = bad_audio_red_answer
        .replace("SAVPF 111 63", "SAVPF 111")
        .replace("a=rtpmap:63 red/48000/2\r\na=fmtp:63 111/bad\r\n", "");
    let missing_mid = valid_dc_answer.replace("a=mid:1\r\n", "");
    let dup_mid = valid_dc_answer.replace("a=mid:1\r\n", "a=mid:1\r\na=mid:1\r\n");
    assert!(apply_client_offer_answer(&mut cli_no_red.clone(), &missing_mid).is_err());
    assert!(apply_client_offer_answer(&mut cli_no_red.clone(), &dup_mid).is_err());

    // DataChannel-only WHEP offer is rejected consistently by playback_capabilities() and respond().
    let dc_only_offer = format!(
        "v=0\r\n\
         o=- 1 2 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         t=0 0\r\n\
         a=group:BUNDLE 0\r\n\
         m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:0\r\n\
         a=ice-ufrag:cliU\r\n\
         a=ice-pwd:cliPassword12345678901234\r\n\
         a=fingerprint:sha-256 {fp}\r\n\
         a=setup:actpass\r\n\
         a=sctp-port:5000\r\n"
    );
    let parsed_dc_only = sdp_formats::session::Sdp::parse(&dc_only_offer).unwrap();
    let prepared = PreparedClientOffer::prepare(&parsed_dc_only, SessionRole::WhepPlay).unwrap();
    assert!(prepared.playback_capabilities().is_err());
    assert!(call(&dc_only_offer, SessionRole::WhepPlay).is_err());

    // Simulcast WHIP offer with FlexFEC emits distinct per-layer a=ssrc-group:FEC-FR entries.
    let sim_layers = [
        WhipSimulcastLayerSpec::new("l", 1001, Some(1002)),
        WhipSimulcastLayerSpec::new("h", 2001, Some(2002)),
    ];
    let sim_offer = build_whip_client_offer_with_extensions(
        WhipClientOfferParams {
            local_ufrag: "cliU",
            local_pwd: "cliPassword12345678901234",
            cert_fingerprint: fp,
            local_candidates: &[],
            stream_id: "sim",
            video_codec: Some(RtpVideoCodec::H264),
            video_fmtp: None,
            enable_video_rtx: true,
            simulcast_layers: &sim_layers,
            audio_codec: Some(RtpAudioCodec::Opus),
            enable_trickle: true,
        },
        OfferExtensions {
            datachannel: false,
            video_fec: true,
            audio_red: false,
            aac: None,
        },
    )
    .unwrap();
    let sim_v = sim_offer.video.as_ref().unwrap();
    let fec0 = sim_v.simulcast_layers[0].fec_ssrc.unwrap();
    let fec1 = sim_v.simulcast_layers[1].fec_ssrc.unwrap();
    assert_ne!(fec0, fec1);
    assert!(
        sim_offer
            .local_sdp
            .contains(&format!("a=ssrc-group:FEC-FR 1001 {fec0}"))
    );
    assert!(
        sim_offer
            .local_sdp
            .contains(&format!("a=ssrc-group:FEC-FR 2001 {fec1}"))
    );
    let sim_srv = call(&sim_offer.local_sdp, SessionRole::WhipPublish).unwrap();
    let srv_v = sim_srv.video.as_ref().unwrap();
    assert_eq!(srv_v.simulcast_layers[0].fec_ssrc, Some(fec0));
    assert_eq!(srv_v.simulcast_layers[1].fec_ssrc, Some(fec1));
    // Verify audio SSRC is distinct from video, RTX, and FlexFEC SSRCs.
    let srv_a = sim_srv.audio.as_ref().unwrap();
    let mut used = vec![srv_v.ssrc];
    if let Some(rtx) = srv_v.rtx {
        used.push(rtx.ssrc);
    }
    if let Some(NegotiatedVideoFec::FlexFec { ssrc, .. }) = sim_srv.video_fec {
        used.push(ssrc);
    }
    assert!(!used.contains(&srv_a.ssrc));
}

#[test]
fn accepted_media_and_datachannel_attrs_fail_closed_and_unbundled_offer_works() {
    let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";
    let (client, server) = pending_offers();
    let good = recvonly_answer(9, 9, "");

    // Missing, duplicate, malformed, or wrong-case a=mid on active media answers fail closed.
    for bad in [
        good.replace("a=mid:0\r\n", ""),
        good.replace("a=mid:0\r\n", "a=mid:0\r\na=mid:0\r\n"),
        good.replace("a=mid:0\r\n", "a=mid:\r\n"),
        good.replace("a=mid:0\r\n", "a=MID:0\r\n"),
        good.replace("a=mid:1\r\n", ""),
        good.replace("a=mid:1\r\n", "a=mid:1\r\na=mid:2\r\n"),
        good.replace("a=mid:1\r\n", "a=mid: \r\n"),
        good.replace("a=mid:1\r\n", "a=mid:\t\r\n"),
    ] {
        let mut c = client.clone();
        let mut s = server.clone();
        assert!(apply_client_offer_answer(&mut c, &bad).is_err());
        assert!(apply_whep_answer(&mut s, &bad).is_err());
        assert!(c.remote_ufrag.is_empty() && s.remote_ufrag.is_empty());
    }

    // Rejected (port 0) or inactive audio section omitting a=mid is still accepted.
    let rejected_no_mid = good
        .replace("m=audio 9", "m=audio 0")
        .replace("a=mid:1\r\n", "");
    let inactive_no_mid = good
        .replacen("a=recvonly", "a=inactive", 1)
        .replace("a=mid:1\r\n", "");
    for ok_ans in [rejected_no_mid, inactive_no_mid] {
        let mut c = client.clone();
        apply_client_offer_answer(&mut c, &ok_ans).unwrap();
        assert!(c.video.is_some() && c.audio.is_none());
    }

    // Case-insensitive sctp-port / max-message-size fail closed on wrong-case or mixed-case duplicates.
    let dc_offer = format!(
        "{}m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:2\r\n\
         a=sctp-port:5000\r\n\
         a=max-message-size:65536\r\n",
        client
            .local_sdp
            .replace("a=group:BUNDLE 0 1", "a=group:BUNDLE 0 1 2")
    );
    let call_whip = |offer: &str| {
        negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword12345678901234",
            cert_fingerprint: fp,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
    };
    for bad_dc in [
        dc_offer.replace("a=sctp-port:5000", "a=SCTP-PORT:5000"),
        dc_offer.replace(
            "a=sctp-port:5000\r\n",
            "a=sctp-port:5000\r\na=SCTP-PORT:5001\r\n",
        ),
        dc_offer.replace("a=max-message-size:65536", "a=Max-Message-Size:65536"),
        dc_offer.replace(
            "a=max-message-size:65536\r\n",
            "a=max-message-size:65536\r\na=MAX-MESSAGE-SIZE:1024\r\n",
        ),
        dc_offer.replace("a=mid:2\r\n", "a=mid:2\r\na=mid:3\r\n"),
        dc_offer.replace("a=mid:2\r\n", "a=mid:\r\n"),
    ] {
        assert!(call_whip(&bad_dc).is_err());
    }

    // Valid RFC 8866 unbundled offer omitting BUNDLE and a=mid still negotiates cleanly.
    let unbundled = SAMPLE_OFFER
        .replace("a=group:BUNDLE 0 1\r\n", "")
        .replace("a=mid:0\r\n", "")
        .replace("a=mid:1\r\n", "");
    let ans = call_whip(&unbundled).unwrap();
    assert_eq!(ans.local_ice.bundle_tag, "0");
    assert_eq!(ans.video.unwrap().mid, "0");
    assert_eq!(ans.audio.unwrap().mid, "1");
}

#[test]
fn whep_negotiates_pcmu_pcma_and_g722_without_opus_fmtp_and_accepts_static_pts() {
    use codec_common::audio::AudioCodecCommon;

    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let cands = build_client_local_candidates(&ips, Some(9000), false);
    for (common, rtp_codec, pt, clock) in [
        (
            AudioCodecCommon::G711MULawLogarithmicPCM,
            RtpAudioCodec::Pcmu,
            0u8,
            8_000u32,
        ),
        (
            AudioCodecCommon::G711ALawLogarithmicPCM,
            RtpAudioCodec::Pcma,
            8u8,
            8_000u32,
        ),
        (AudioCodecCommon::G722, RtpAudioCodec::G722, 9u8, 8_000u32),
    ] {
        // 1. WHEP client offer -> server chooses source preferred_audio_codec directly.
        let mut cli = build_whep_client_offer(WhepClientOfferParams {
            local_ufrag: "cliU",
            local_pwd: "cliPassword1234567890123",
            cert_fingerprint: "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99",
            local_candidates: &cands,
            want_video: false,
            want_audio: true,
            preferred_video_codec: None,
            enable_trickle: false,
        })
        .unwrap();
        assert!(cli.local_sdp.contains("telephone-event/8000"));
        assert!(cli.local_sdp.contains("a=fmtp:126 0-16"));

        let srv = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: &cli.local_sdp,
            local_ufrag: "srvU",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: "11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF:11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF",
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: false,
            has_audio: true,
            whep_msid: WhepMsidConfig {
                preferred_audio_codec: Some(common),
                ..Default::default()
            },
        })
        .unwrap();
        let srv_a = srv.audio.as_ref().unwrap();
        assert_eq!(srv_a.codec, rtp_codec);
        assert_eq!(srv_a.payload_type, pt);
        assert_eq!(srv_a.clock_rate, clock);
        let event = srv_a.telephone_event.as_ref().unwrap();
        assert_eq!((event.payload_type, event.clock_rate), (126, 8_000));
        assert!(
            !srv.answer_sdp.contains("useinbandfec"),
            "non-Opus SDP must not emit Opus fmtp: {}",
            srv.answer_sdp
        );
        apply_client_offer_answer(&mut cli, &srv.answer_sdp).unwrap();
        assert_eq!(cli.audio.as_ref().unwrap().codec, rtp_codec);
        assert_eq!(cli.audio.as_ref().unwrap().payload_type, pt);

        // 2. WHEP server offer -> client answer (including static PT without a=rtpmap).
        let srv_offer = generate_whep_offer(ServerDescriptionParams {
            local_ufrag: "srvOff",
            local_pwd: "srvOffPassword1234567890",
            cert_fingerprint: "11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF:11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF",
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: false,
            has_audio: true,
            whep_msid: WhepMsidConfig {
                preferred_audio_codec: Some(common),
                ..Default::default()
            },
        })
        .unwrap();
        assert_eq!(srv_offer.audio.as_ref().unwrap().codec, rtp_codec);
        assert!(!srv_offer.answer_sdp.contains("useinbandfec"));

        let static_offer = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\n\
             m=audio 9 UDP/TLS/RTP/SAVPF {pt}\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=rtcp-mux\r\n\
             a=ice-ufrag:ufrg\r\na=ice-pwd:password12345678901234\r\n\
             a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
             a=setup:actpass\r\na=sendonly\r\n"
        );
        let static_srv = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &static_offer,
            local_ufrag: "srvStatic",
            local_pwd: "srvStaticPwd123456789012",
            cert_fingerprint: "11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF:11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF",
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: false,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();
        assert_eq!(static_srv.audio.as_ref().unwrap().codec, rtp_codec);
        assert_eq!(static_srv.audio.as_ref().unwrap().payload_type, pt);
    }
}
