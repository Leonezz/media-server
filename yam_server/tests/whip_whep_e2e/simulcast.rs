//! RID-driven simulcast, targeted PLI and single-SSRC continuity.
use super::{
    http::{extract_header, send_http_request, wait_for_session},
    peer::{
        WHEP_OFFER, establish_ice_dtls_srtp_client, offer_with_fingerprint,
        parse_answer_ice_and_port,
    },
    services,
};
use tokio::time::Duration;

pub(super) async fn switch_layers(valid_audio: bool) {
    use codec_h264::{nalu::NalUnit, sps::Sps};
    use rtp_formats::{
        codec::h264::{
            packet::packetizer::RtpH264PacketPacketizer,
            paramters::packetization_mode::PacketizationMode,
        },
        header::{
            RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry, encode_transport_wide_cc,
        },
        packet::{
            RtpTrivialPacket,
            packetizer::{
                RtpPacketizerItem, RtpPacketizerVideoItem, RtpTrivialPacketPacketizer,
                RtpTrivialPacketizerH264Item,
            },
        },
        rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket},
    };
    use tokio_util::bytes::Bytes;
    use wire_codec::{WireDecode, WireEncode};

    let services = services::start().await;
    let http_port = services.port;

    // 1. Negotiate 3-layer Simulcast WHIP Offer (`h`, `m`, `~l`) WITHOUT static video `a=ssrc` lines
    //    so SSRC & RTX SSRC binding are dynamically driven by RFC 8852 `rtp-stream-id` / `repaired-rtp-stream-id`!
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let simulcast_whip_offer = format!(
        "v=0\r\n\
         o=- 8851 2 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         t=0 0\r\n\
         a=group:BUNDLE 0 1\r\n\
         m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=ice-ufrag:e2eUfrag\r\n\
         a=ice-pwd:e2ePassword123456789012345\r\n\
         a=fingerprint:sha-256 {}\r\n\
         a=setup:actpass\r\n\
         a=mid:0\r\n\
         a=sendonly\r\n\
         a=rtcp-mux\r\n\
         a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
         a=extmap:5 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
         a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id\r\n\
         a=extmap:11 urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id\r\n\
         a=rtpmap:102 H264/90000\r\n\
         a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
         a=rtpmap:103 rtx/90000\r\n\
         a=fmtp:103 apt=102;rtx-time=3000\r\n\
         a=rtcp-fb:102 nack\r\n\
         a=rtcp-fb:102 nack pli\r\n\
         a=rtcp-fb:102 transport-cc\r\n\
         a=rid:h send\r\n\
         a=rid:m send max-width=640;max-height=368\r\n\
         a=rid:l send\r\n\
         a=simulcast:send h;m;~l\r\n\
         m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=ice-ufrag:e2eUfrag\r\n\
         a=ice-pwd:e2ePassword123456789012345\r\n\
         a=fingerprint:sha-256 {}\r\n\
         a=setup:actpass\r\n\
         a=mid:1\r\n\
         a=sendonly\r\n\
         a=rtcp-mux\r\n\
         a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
         a=rtpmap:111 opus/48000/2\r\n\
         a=ssrc:1431655765 cname:sim-pub\r\n",
        whip_cert.sha256_fingerprint, whip_cert.sha256_fingerprint
    );

    let (code, whip_head, whip_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/sim_e2e",
        Some("application/sdp"),
        &simulcast_whip_offer,
    )
    .await;
    assert_eq!(code, 201);
    assert!(whip_ans.contains("a=rid:h recv"));
    assert!(whip_ans.contains("a=rid:m recv"));
    assert!(whip_ans.contains("a=rid:l recv"));
    assert!(whip_ans.contains("a=simulcast:recv h;m;~l"));
    assert!(whip_ans.contains("urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id"));
    assert!(whip_ans.contains("urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id"));
    let whip_id = extract_header(&whip_head, "location")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let (whip_ufrag, whip_pwd, udp_port) = parse_answer_ice_and_port(&whip_ans);

    let (whip_sock, mut whip_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whip_ufrag, &whip_pwd, "e2eUfrag", whip_cert)
            .await;

    // Synthesize two distinct H.264 SPS NALUs: `1280x720` (`h`) and `320x192` (`l`)
    let template_sps_nal =
        NalUnit::decode_exact(&[0x67u8, 0x42, 0x80, 0x1f, 0xf4, 0xf2][..]).unwrap();
    let make_sps_nal = |w_mb: u64, h_mb: u64| {
        let mut sps = Sps::try_from(&template_sps_nal).unwrap();
        sps.pic_width_in_mbs_minus1 = w_mb - 1;
        sps.pic_height_in_map_units_minus1 = h_mb - 1;
        sps.frame_cropping = None;
        NalUnit::from(&sps)
    };
    let sps_h = make_sps_nal(80, 45); // 1280x720
    let sps_l = make_sps_nal(20, 12); // 320x192
    let pps = NalUnit::decode_exact(&[0x68u8, 0xce, 0x38, 0x80][..]).unwrap();

    let ssrc_h: u32 = 0x1111_0001;
    let ssrc_l: u32 = 0x1111_0003;
    let rtx_ssrc_l: u32 = 0x2222_0003;
    let ssrc_audio: u32 = 1431655765;

    let mut pkt_h = RtpH264PacketPacketizer::new(1100, PacketizationMode::NonInterleaved, ssrc_h);
    {
        let mut h = pkt_h.rtp_header().clone();
        h.set_payload_type(102u8.try_into().unwrap());
        h.sequence_number = 100;
        pkt_h.set_rtp_header(h);
    }
    let mut pkt_l = RtpH264PacketPacketizer::new(1100, PacketizationMode::NonInterleaved, ssrc_l);
    {
        let mut h = pkt_l.rtp_header().clone();
        h.set_payload_type(102u8.try_into().unwrap());
        h.sequence_number = 500;
        pkt_l.set_rtp_header(h);
    }
    let mut audio_seq: u16 = 1;
    let mut twcc_seq: u16 = 1;

    // Helper closures to send tagged Simulcast video frames + Opus audio frames
    let send_video_frame =
        async |packetizer: &mut RtpH264PacketPacketizer,
               rid: &'static [u8],
               ts_ms: u64,
               nalus: Vec<NalUnit>,
               twcc: &mut u16,
               srtp: &mut webrtc_server::srtp::SrtpContextPair| {
            packetizer.set_frame_timestamp_ns(ts_ms * 1_000_000);
            packetizer
                .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::H264(
                    RtpTrivialPacketizerH264Item { nalus },
                )))
                .unwrap();
            for mut p in packetizer.build().unwrap() {
                p.header.set_extension(
                    RtpHeaderExtension::from_entries(&[
                        RtpHeaderExtensionEntry {
                            id: 1,
                            payload: Bytes::from_static(b"0"),
                        },
                        RtpHeaderExtensionEntry {
                            id: 5,
                            payload: Bytes::copy_from_slice(&encode_transport_wide_cc(*twcc)),
                        },
                        RtpHeaderExtensionEntry {
                            id: 10,
                            payload: Bytes::from_static(rid),
                        },
                    ])
                    .unwrap(),
                );
                *twcc = twcc.wrapping_add(1);
                let raw = p.encode_to_bytes().unwrap();
                let protected = srtp.outbound.protect_rtp(&raw).unwrap();
                whip_sock.send(&protected).await.unwrap();
            }
        };

    let send_audio_frame =
        async |ts_ms: u64, seq: &mut u16, srtp: &mut webrtc_server::srtp::SrtpContextPair| {
            let mut hdr = RtpHeaderBuilder::new(111u8.try_into().unwrap())
                .sequence_number(*seq)
                .timestamp((ts_ms * 48) as u32)
                .ssrc(ssrc_audio)
                .build();
            *seq = seq.wrapping_add(1);
            hdr.set_extension(
                RtpHeaderExtension::from_entries(&[RtpHeaderExtensionEntry {
                    id: 1,
                    payload: Bytes::from_static(b"1"),
                }])
                .unwrap(),
            );
            let mut raw = hdr.encode_to_vec().unwrap();
            if valid_audio {
                raw.extend_from_slice(b"\xfcSIM_OPUS"); // One 20 ms stereo Opus packet.
            } else {
                raw.push(0x03); // Missing frame count. Video must continue on its own.
            }
            let protected = srtp.outbound.protect_rtp(&raw).unwrap();
            whip_sock.send(&protected).await.unwrap();
        };

    let make_nal = |hdr_byte: u8, tag: &[u8]| {
        let mut v = vec![hdr_byte];
        v.extend_from_slice(tag);
        NalUnit::decode_exact(&v[..]).unwrap()
    };

    // 2. Seed initial IDR + P-frame for both `h` and `l` (plus an RTX padding probe with `repaired-rtp-stream-id="l"`)
    send_video_frame(
        &mut pkt_h,
        b"h",
        0,
        vec![sps_h.clone(), pps.clone(), make_nal(0x65, b"H_IDR_0")],
        &mut twcc_seq,
        &mut whip_srtp,
    )
    .await;
    send_video_frame(
        &mut pkt_l,
        b"l",
        0,
        vec![sps_l.clone(), pps.clone(), make_nal(0x65, b"L_IDR_0")],
        &mut twcc_seq,
        &mut whip_srtp,
    )
    .await;
    send_audio_frame(0, &mut audio_seq, &mut whip_srtp).await;

    // Advance TimestampGrouper (`t = 20ms` flushes `t = 0ms`, `t = 40ms` flushes `t = 20ms`)
    for t in [20u64, 40u64] {
        send_video_frame(
            &mut pkt_h,
            b"h",
            t,
            vec![make_nal(0x41, b"H_SEED_P")],
            &mut twcc_seq,
            &mut whip_srtp,
        )
        .await;
        send_video_frame(
            &mut pkt_l,
            b"l",
            t,
            vec![make_nal(0x41, b"L_SEED_P")],
            &mut twcc_seq,
            &mut whip_srtp,
        )
        .await;
        send_audio_frame(t, &mut audio_seq, &mut whip_srtp).await;
    }

    // Dynamic RTX SSRC binding via RFC 8852 `repaired-rtp-stream-id` (`ext=11`)
    {
        let mut probe_hdr = RtpHeaderBuilder::new(103u8.try_into().unwrap())
            .sequence_number(900)
            .timestamp(3600)
            .ssrc(rtx_ssrc_l)
            .build();
        probe_hdr.set_extension(
            RtpHeaderExtension::from_entries(&[
                RtpHeaderExtensionEntry {
                    id: 1,
                    payload: Bytes::from_static(b"0"),
                },
                RtpHeaderExtensionEntry {
                    id: 5,
                    payload: Bytes::copy_from_slice(&encode_transport_wide_cc(twcc_seq)),
                },
                RtpHeaderExtensionEntry {
                    id: 11,
                    payload: Bytes::from_static(b"l"),
                },
            ])
            .unwrap(),
        );
        twcc_seq = twcc_seq.wrapping_add(1);
        let raw_probe = RtpTrivialPacket::new(probe_hdr, Bytes::new())
            .with_padding(16)
            .encode_to_vec()
            .unwrap();
        whip_sock
            .send(&whip_srtp.outbound.protect_rtp(&raw_probe).unwrap())
            .await
            .unwrap();
    }

    // SDP limits are not evidence that a layer has sent a packet. Wait for
    // both primary streams, the repaired RID and the actual SPS dimensions
    // in the same sampled snapshot before starting the subscriber.
    wait_for_session(http_port, &whip_id, |report| {
        report["snapshot"]["media"]["simulcast_layers"]
            .as_array()
            .is_some_and(|layers| {
                layers.iter().any(|layer| {
                    layer["rid"] == "h"
                        && layer["ssrc"] == ssrc_h
                        && layer["width"] == 1280
                        && layer["height"] == 720
                }) && layers.iter().any(|layer| {
                    layer["rid"] == "l"
                        && layer["ssrc"] == ssrc_l
                        && layer["rtx_ssrc"] == rtx_ssrc_l
                        && layer["width"] == 320
                        && layer["height"] == 192
                })
            })
    })
    .await;

    // 3. Connect WHEP subscriber -> verify `urn:ietf:params:whep:ext:core:layer` Link header & default `h` delivery!
    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whep_offer = offer_with_fingerprint(&WHEP_OFFER, &whep_cert.sha256_fingerprint);
    let (code, whep_head, whep_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/sim_e2e",
        Some("application/sdp"),
        &whep_offer,
    )
    .await;
    assert_eq!(code, 201);
    let whep_loc = extract_header(&whep_head, "location").unwrap();
    let whep_id = whep_loc.rsplit('/').next().unwrap().to_owned();
    let expected_layer_link = format!(
        "</webrtc/v1/resource/{whep_id}/layer>; rel=\"urn:ietf:params:whep:ext:core:layer\""
    );
    assert!(
        whep_head.contains(&expected_layer_link),
        "WHEP 201 response must advertise Simulcast layer Link header, got:\n{whep_head}"
    );

    let (whep_ufrag, whep_pwd, _) = parse_answer_ice_and_port(&whep_ans);
    let (whep_sock, mut whep_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whep_ufrag, &whep_pwd, "e2eUfrag", whep_cert)
            .await;

    // Send live frames (`60ms`, `80ms`) and drain WHEP video RTP packets -> must contain `h` (`H_IDR_0` / `H_LIVE_1`) and NO `L_` payloads!
    for t in [60u64, 80u64] {
        send_video_frame(
            &mut pkt_h,
            b"h",
            t,
            vec![make_nal(0x41, b"H_LIVE_1")],
            &mut twcc_seq,
            &mut whip_srtp,
        )
        .await;
        send_video_frame(
            &mut pkt_l,
            b"l",
            t,
            vec![make_nal(0x41, b"L_LIVE_IGNORED")],
            &mut twcc_seq,
            &mut whip_srtp,
        )
        .await;
        send_audio_frame(t, &mut audio_seq, &mut whip_srtp).await;
    }

    let mut recv_buf = vec![0u8; 4096];
    let mut whep_video_ssrc: Option<u32> = None;
    let mut last_video_seq: Option<u16> = None;
    let mut last_video_ts: Option<u32> = None;
    // Without usable audio, the mix queue may still hold the initial low-layer
    // IDR when the first high-layer IDR arrives. Wait for live video before PATCH.
    let mut saw_h_live = false;

    for _ in 0..30 {
        let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(120), whep_sock.recv(&mut recv_buf)).await
        else {
            if saw_h_live {
                break;
            }
            continue;
        };
        let raw = &recv_buf[..n];
        if raw.len() >= 2 && (192..=223).contains(&raw[1]) {
            continue;
        }
        let plain = whep_srtp.inbound.unprotect_rtp(raw).unwrap();
        let pkt = RtpTrivialPacket::decode_exact(&plain[..]).unwrap();
        if pkt.header.payload_type() == 111 {
            assert!(valid_audio, "malformed Opus reached the WHEP subscriber");
            continue;
        }
        if let Some(prev_ssrc) = whep_video_ssrc {
            assert_eq!(pkt.header.ssrc, prev_ssrc);
        } else {
            whep_video_ssrc = Some(pkt.header.ssrc);
        }
        if let Some(prev_seq) = last_video_seq {
            assert_eq!(pkt.header.sequence_number, prev_seq.wrapping_add(1));
        }
        last_video_seq = Some(pkt.header.sequence_number);
        last_video_ts = Some(pkt.header.timestamp);

        assert!(
            !pkt.payload
                .windows(6)
                .any(|w| w == b"L_IDR_" || w == b"L_LIVE" || w == b"L_SEED"),
            "default `h` WHEP subscriber must never receive `l` layer payloads before switch"
        );
        saw_h_live |= pkt.payload.windows(8).any(|w| w == b"H_LIVE_1");
    }
    assert!(
        saw_h_live,
        "WHEP subscriber must receive live `h` layer video before switching"
    );

    // 4. Invalid layer selection -> 400 Bad Request
    let layer_path = format!("/webrtc/v1/resource/{whep_id}/layer");
    let (bad_code, _, _) = send_http_request(
        http_port,
        "PATCH",
        &layer_path,
        Some("application/json"),
        r#"{"layer":"nonexistent"}"#,
    )
    .await;
    assert_eq!(bad_code, 400);

    // 5. Switch WHEP subscriber to `"l"` via PATCH `/webrtc/v1/resource/{whep_id}/layer`
    //    Drain any stale RTCP packets on `whip_sock` first so we observe the fresh targeted PLI!
    while tokio::time::timeout(Duration::from_millis(10), whip_sock.recv(&mut recv_buf))
        .await
        .is_ok()
    {}

    let (sel_code, _, sel_body) = send_http_request(
        http_port,
        "PATCH",
        &layer_path,
        Some("application/json"),
        r#"{"layer":"l"}"#,
    )
    .await;
    assert_eq!(sel_code, 200);
    let sel_json: serde_json::Value = serde_json::from_str(&sel_body).unwrap();
    assert_eq!(sel_json["target_layer"], "l");
    // Ordered by active decoded pixel area descending: `h` (1280x720) > `l` (320x192) > unseen `m` (0)
    assert_eq!(
        sel_json["available_layers"],
        serde_json::json!(["h", "l", "m"])
    );

    // Verify WHIP publisher receives a targeted RTCP PLI specifically for `ssrc_l`!
    let mut pli_ssrcs = Vec::new();
    for _ in 0..12 {
        let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(400), whip_sock.recv(&mut recv_buf)).await
        else {
            break;
        };
        let raw_rtcp = &recv_buf[..n];
        if !(raw_rtcp.len() >= 2 && (192..=223).contains(&raw_rtcp[1])) {
            continue;
        }
        let plain_rtcp = whip_srtp.inbound.unprotect_rtcp(raw_rtcp).unwrap();
        let compound = RtcpCompoundPacket::decode_exact(&plain_rtcp[..]).unwrap();
        for rp in compound.packets() {
            if let RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)) = rp {
                pli_ssrcs.push(pli.media_ssrc);
            }
        }
        if pli_ssrcs.contains(&ssrc_l) {
            break;
        }
    }
    assert!(
        pli_ssrcs.contains(&ssrc_l),
        "WHIP publisher must receive targeted RTCP PLI for `ssrc_l` ({:#x}), got {:?}",
        ssrc_l,
        pli_ssrcs
    );

    // Send a non-keyframe P-frame on `l` (`L_P_BEFORE_IDR`) first (`t=100ms`), followed by `l` IDR (`L_IDR_SWITCH`) at `t=120ms`
    // and `l` P-frames (`t=140ms, 160ms`) to flush TimestampGrouper + MixQueue!
    send_video_frame(
        &mut pkt_h,
        b"h",
        100,
        vec![make_nal(0x41, b"H_HOLD_UNTIL_IDR")],
        &mut twcc_seq,
        &mut whip_srtp,
    )
    .await;
    send_video_frame(
        &mut pkt_l,
        b"l",
        100,
        vec![make_nal(0x41, b"L_P_BEFORE_IDR")],
        &mut twcc_seq,
        &mut whip_srtp,
    )
    .await;
    send_audio_frame(100, &mut audio_seq, &mut whip_srtp).await;

    send_video_frame(
        &mut pkt_h,
        b"h",
        120,
        vec![make_nal(0x41, b"H_AFTER_SWITCH")],
        &mut twcc_seq,
        &mut whip_srtp,
    )
    .await;
    send_video_frame(
        &mut pkt_l,
        b"l",
        120,
        vec![sps_l.clone(), pps.clone(), make_nal(0x65, b"L_IDR_SWITCH")],
        &mut twcc_seq,
        &mut whip_srtp,
    )
    .await;
    send_audio_frame(120, &mut audio_seq, &mut whip_srtp).await;

    for t in [140u64, 160u64] {
        send_video_frame(
            &mut pkt_h,
            b"h",
            t,
            vec![make_nal(0x41, b"H_AFTER_SWITCH")],
            &mut twcc_seq,
            &mut whip_srtp,
        )
        .await;
        send_video_frame(
            &mut pkt_l,
            b"l",
            t,
            vec![make_nal(0x41, b"L_POST_SWITCH")],
            &mut twcc_seq,
            &mut whip_srtp,
        )
        .await;
        send_audio_frame(t, &mut audio_seq, &mut whip_srtp).await;
    }

    let mut saw_l_idr = false;
    let mut saw_l_post = false;
    for _ in 0..40 {
        let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(120), whep_sock.recv(&mut recv_buf)).await
        else {
            if saw_l_idr && saw_l_post {
                break;
            }
            continue;
        };
        let raw = &recv_buf[..n];
        if raw.len() >= 2 && (192..=223).contains(&raw[1]) {
            continue;
        }
        let plain = whep_srtp.inbound.unprotect_rtp(raw).unwrap();
        let pkt = RtpTrivialPacket::decode_exact(&plain[..]).unwrap();
        if pkt.header.payload_type() == 111 {
            assert!(valid_audio, "malformed Opus reached the WHEP subscriber");
            continue;
        }
        // Seamless single-SSRC continuity across layer switch!
        assert_eq!(Some(pkt.header.ssrc), whep_video_ssrc);
        if let Some(prev_seq) = last_video_seq {
            assert_eq!(
                pkt.header.sequence_number,
                prev_seq.wrapping_add(1),
                "outbound WHEP RTP sequence number must remain strictly contiguous across layer switch"
            );
        }
        if let Some(prev_ts) = last_video_ts {
            let diff = pkt.header.timestamp.wrapping_sub(prev_ts);
            assert!(
                diff < 0x8000_0000,
                "outbound WHEP RTP timestamp must never jump backwards across layer switch (prev={}, cur={})",
                prev_ts,
                pkt.header.timestamp
            );
        }
        last_video_seq = Some(pkt.header.sequence_number);
        last_video_ts = Some(pkt.header.timestamp);

        assert!(
            !pkt.payload.windows(14).any(|w| w == b"L_P_BEFORE_IDR"),
            "non-keyframe P-frame of target layer MUST NOT leak prior to target IDR"
        );
        if pkt.payload.windows(12).any(|w| w == b"L_IDR_SWITCH") {
            saw_l_idr = true;
        }
        if pkt.payload.windows(13).any(|w| w == b"L_POST_SWITCH") {
            saw_l_post = true;
        }
        if saw_l_idr {
            assert!(
                !pkt.payload.windows(14).any(|w| w == b"H_AFTER_SWITCH"),
                "once switched to `l`, `h` frames must no longer be forwarded"
            );
        }
    }
    assert!(saw_l_idr, "WHEP subscriber must receive `l` IDR keyframe");
    assert!(
        saw_l_post,
        "WHEP subscriber must continue receiving `l` P-frames"
    );

    // 6. Verify observability snapshots on WHIP & WHEP sessions + DELETE `/layer` reset to Auto
    let (code, _, whip_snap_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let whip_snap: serde_json::Value = serde_json::from_str(&whip_snap_body).unwrap();
    assert_eq!(
        whip_snap["snapshot"]["signaling"]["simulcast_rids"],
        serde_json::json!(["h", "m", "l"])
    );
    let sim_layers = whip_snap["snapshot"]["media"]["simulcast_layers"]
        .as_array()
        .expect("simulcast_layers array");
    assert_eq!(sim_layers.len(), 3);
    let layer_h = sim_layers.iter().find(|x| x["rid"] == "h").unwrap();
    assert_eq!(layer_h["ssrc"], ssrc_h);
    assert_eq!(layer_h["width"], 1280);
    assert_eq!(layer_h["height"], 720);
    let layer_l = sim_layers.iter().find(|x| x["rid"] == "l").unwrap();
    assert_eq!(layer_l["ssrc"], ssrc_l);
    assert_eq!(layer_l["rtx_ssrc"], rtx_ssrc_l);
    assert_eq!(layer_l["width"], 320);
    assert_eq!(layer_l["height"], 192);

    let whep_snap = wait_for_session(http_port, &whep_id, |report| {
        report["snapshot"]["media"]["active_layer"] == "l"
    })
    .await;
    assert_eq!(whep_snap["snapshot"]["media"]["active_layer"], "l");
    assert_eq!(whep_snap["snapshot"]["media"]["target_layer"], "l");
    assert!(
        whep_snap["snapshot"]["media"]["layer_switches"]
            .as_u64()
            .unwrap()
            >= 1
    );

    let (del_code, _, del_body) =
        send_http_request(http_port, "DELETE", &layer_path, None, "").await;
    assert_eq!(del_code, 200);
    let del_json: serde_json::Value = serde_json::from_str(&del_body).unwrap();
    assert!(del_json["target_layer"].is_null());
    services.tasks.shutdown().await;
}
