//! Bidirectional RTX across a deliberately missing H.264 FU-A fragment.
use super::{
    http::{extract_header, send_http_request, wait_for_session},
    peer::{establish_ice_dtls_srtp_client, parse_answer_ice_and_port},
    services,
};
use tokio::time::Duration;

pub(super) async fn recover_loss() {
    use codec_h264::nalu::NalUnit;
    use rtp_formats::{
        codec::{
            h264::{
                packet::packetizer::RtpH264PacketPacketizer,
                paramters::packetization_mode::PacketizationMode,
            },
            rtx::{RtxUnwrapOutcome, unwrap_rtx_packet, wrap_rtx_packet},
        },
        header::{
            RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry,
            decode_transport_wide_cc, encode_transport_wide_cc,
        },
        packet::{
            RtpTrivialPacket,
            packetizer::{
                RtpPacketizerItem, RtpPacketizerVideoItem, RtpTrivialPacketPacketizer,
                RtpTrivialPacketizerH264Item,
            },
        },
        rtcp::{
            RtcpPacket,
            compound_packet::RtcpCompoundPacket,
            feedback::{NackEntry, RtcpFeedbackPacket, RtcpNackPacket},
            receiver_report::RtcpReceiverReport,
            sdes::RtcpSourceDescriptionPacket,
        },
    };
    use tokio_util::bytes::Bytes;
    use wire_codec::{WireDecode, WireEncode};

    let services = services::start().await;
    let http_port = services.port;

    let pub_video_ssrc: u32 = 0x1111_2222;
    let pub_rtx_ssrc: u32 = 0x3333_4444;

    let rtx_offer_for_cert = |fp: &str, dir: &str| {
        format!(
            "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:e2eUfrag\r\n\
a=ice-pwd:e2ePassword1234567890123\r\n\
a=fingerprint:sha-256 {fp}\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a={dir}\r\n\
a=rtcp-mux\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=extmap:5 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:103 rtx/90000\r\n\
a=fmtp:103 apt=102;rtx-time=3000\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=rtcp-fb:102 transport-cc\r\n\
a=ssrc-group:FID {pub_video_ssrc} {pub_rtx_ssrc}\r\n\
a=ssrc:{pub_video_ssrc} cname:rtx-pub\r\n\
a=ssrc:{pub_rtx_ssrc} cname:rtx-pub\r\n"
        )
    };

    // 1. Negotiate WHIP Publisher & WHEP Subscriber with RFC 4588 RTX + FID
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let (code, whip_head, whip_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/rtx_e2e",
        Some("application/sdp"),
        &rtx_offer_for_cert(&whip_cert.sha256_fingerprint, "sendonly"),
    )
    .await;
    assert_eq!(code, 201);
    assert!(whip_ans.contains("a=rtpmap:103 rtx/90000"));
    assert!(whip_ans.contains("a=fmtp:103 apt=102;rtx-time=3000"));
    let whip_id = extract_header(&whip_head, "location")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let (whip_ufrag, whip_pwd, udp_port) = parse_answer_ice_and_port(&whip_ans);

    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let (code, whep_head, whep_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/rtx_e2e",
        Some("application/sdp"),
        &rtx_offer_for_cert(&whep_cert.sha256_fingerprint, "recvonly"),
    )
    .await;
    assert_eq!(code, 201);
    let whep_id = extract_header(&whep_head, "location")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let (whep_ufrag, whep_pwd, _) = parse_answer_ice_and_port(&whep_ans);

    // Parse server's FID `<srv_video_ssrc> <srv_rtx_ssrc>` from WHEP Answer SDP!
    let (srv_video_ssrc, srv_rtx_ssrc) = whep_ans
        .lines()
        .find_map(|l| l.strip_prefix("a=ssrc-group:FID "))
        .and_then(|rest| {
            let mut it = rest.split_whitespace();
            let p: u32 = it.next()?.parse().ok()?;
            let r: u32 = it.next()?.parse().ok()?;
            Some((p, r))
        })
        .expect("WHEP Answer must advertise a=ssrc-group:FID <video_ssrc> <rtx_ssrc>");
    assert_ne!(srv_video_ssrc, srv_rtx_ssrc);

    let (whip_sock, mut whip_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whip_ufrag, &whip_pwd, "e2eUfrag", whip_cert)
            .await;
    let (whep_sock, mut whep_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whep_ufrag, &whep_pwd, "e2eUfrag", whep_cert)
            .await;

    // 2. Send a pure-padding BWE probe packet on `pub_rtx_ssrc` (PT=103, P=1, mid="0", twcc=1)
    {
        let mut probe_hdr = RtpHeaderBuilder::new(103u8.try_into().unwrap())
            .sequence_number(100)
            .timestamp(90_000)
            .ssrc(pub_rtx_ssrc)
            .build();
        probe_hdr.set_extension(
            RtpHeaderExtension::from_entries(&[
                RtpHeaderExtensionEntry {
                    id: 1,
                    payload: Bytes::from_static(b"0"),
                },
                RtpHeaderExtensionEntry {
                    id: 5,
                    payload: Bytes::copy_from_slice(&encode_transport_wide_cc(1)),
                },
            ])
            .unwrap(),
        );
        let raw_probe = RtpTrivialPacket::new(probe_hdr, Bytes::new())
            .with_padding(16)
            .encode_to_vec()
            .unwrap();
        let protected = whip_srtp.outbound.protect_rtp(&raw_probe).unwrap();
        whip_sock.send(&protected).await.unwrap();
    }

    // 3. Packetize a multi-fragment H.264 IDR keyframe + trailing P-frame, deliberately DROP
    //    the middle FU-A fragment of the IDR frame, wait for YAMS's RTCP NACK, and repair via RTX!
    let (sps, pps, ..) = super::h264::make_test_video_config();
    let mut idr_bytes = vec![0x65u8];
    idr_bytes.extend((0..2800).map(|i| ((i * 31 + 7) & 0xFF) as u8));
    let idr = NalUnit::decode_exact(&idr_bytes[..]).unwrap();

    let mut packetizer =
        RtpH264PacketPacketizer::new(1100, PacketizationMode::NonInterleaved, pub_video_ssrc);
    let mut base_hdr = packetizer.rtp_header().clone();
    base_hdr.set_payload_type(102u8.try_into().unwrap());
    base_hdr.sequence_number = 10;
    packetizer.set_rtp_header(base_hdr);
    packetizer.set_frame_timestamp_ns(0);
    packetizer
        .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::H264(
            RtpTrivialPacketizerH264Item {
                nalus: vec![sps, pps, idr],
            },
        )))
        .unwrap();
    let idr_pkts = packetizer.build().unwrap();
    assert!(
        idr_pkts.len() >= 4,
        "expected STAP-A/SPS/PPS + >=3 FU-A fragments, got {}",
        idr_pkts.len()
    );

    // Drop the middle FU-A fragment (`idr_pkts[2]`)!
    let dropped_idx = 2;
    let dropped_pkt = idr_pkts[dropped_idx].clone();
    let dropped_seq = dropped_pkt.header.sequence_number;

    let mut twcc_counter: u16 = 2;
    for (idx, mut p) in idr_pkts.into_iter().enumerate() {
        if idx == dropped_idx {
            continue;
        }
        p.header.set_extension(
            RtpHeaderExtension::from_entries(&[
                RtpHeaderExtensionEntry {
                    id: 1,
                    payload: Bytes::from_static(b"0"),
                },
                RtpHeaderExtensionEntry {
                    id: 5,
                    payload: Bytes::copy_from_slice(&encode_transport_wide_cc(twcc_counter)),
                },
            ])
            .unwrap(),
        );
        twcc_counter += 1;
        let raw = p.encode_to_bytes().unwrap();
        let protected = whip_srtp.outbound.protect_rtp(&raw).unwrap();
        whip_sock.send(&protected).await.unwrap();
    }

    // Receive YAMS's immediate SRTCP NACK requesting `dropped_seq`!
    let mut recv_buf = vec![0u8; 4096];
    let mut nacked_seqs = Vec::new();
    for _ in 0..16 {
        let n = tokio::time::timeout(Duration::from_secs(2), whip_sock.recv(&mut recv_buf))
            .await
            .expect("timed out waiting for WHIP RTCP NACK from server")
            .unwrap();
        let raw_rtcp = &recv_buf[..n];
        if !(raw_rtcp.len() >= 2 && (192..=223).contains(&raw_rtcp[1])) {
            continue;
        }
        let plain_rtcp = whip_srtp.inbound.unprotect_rtcp(raw_rtcp).unwrap();
        let compound = RtcpCompoundPacket::decode_exact(&plain_rtcp[..]).unwrap();
        for rp in compound.packets() {
            if let RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)) = rp {
                assert_eq!(nack.media_ssrc, pub_video_ssrc);
                nacked_seqs.extend(nack.lost_sequence_numbers());
            }
        }
        if nacked_seqs.contains(&dropped_seq) {
            break;
        }
    }
    assert!(
        nacked_seqs.contains(&dropped_seq),
        "server must NACK dropped sequence {}, got {:?}",
        dropped_seq,
        nacked_seqs
    );

    // Retransmit `dropped_pkt` wrapped as RFC 4588 RTX (`PT=103`, `SSRC=pub_rtx_ssrc`, `rtx_seq=101`)!
    let mut rtx_repair =
        wrap_rtx_packet(&dropped_pkt, 103u8.try_into().unwrap(), pub_rtx_ssrc, 101);
    rtx_repair.header.set_extension(
        RtpHeaderExtension::from_entries(&[
            RtpHeaderExtensionEntry {
                id: 1,
                payload: Bytes::from_static(b"0"),
            },
            RtpHeaderExtensionEntry {
                id: 5,
                payload: Bytes::copy_from_slice(&encode_transport_wide_cc(twcc_counter)),
            },
        ])
        .unwrap(),
    );
    twcc_counter += 1;
    let raw_rtx = rtx_repair.encode_to_bytes().unwrap();
    whip_sock
        .send(&whip_srtp.outbound.protect_rtp(&raw_rtx).unwrap())
        .await
        .unwrap();

    // Send subsequent P-frames (`1..=52`) so both `TimestampGrouper` and StreamCenter's
    // pure-video `MixQueue` (`pure_av_max_frame_count`) flush the RTX-recovered IDR keyframe immediately!
    for i in 1u64..=52 {
        let p_nal = NalUnit::decode_exact(&[0x41u8, 0x9a, 0x24, 0x6c, 0x88][..]).unwrap();
        packetizer.set_frame_timestamp_ns(i * 20_000_000);
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::H264(
                RtpTrivialPacketizerH264Item { nalus: vec![p_nal] },
            )))
            .unwrap();
        for mut p in packetizer.build().unwrap() {
            p.header.set_extension(
                RtpHeaderExtension::from_entries(&[RtpHeaderExtensionEntry {
                    id: 5,
                    payload: Bytes::copy_from_slice(&encode_transport_wide_cc(twcc_counter)),
                }])
                .unwrap(),
            );
            twcc_counter += 1;
            let raw = p.encode_to_bytes().unwrap();
            whip_sock
                .send(&whip_srtp.outbound.protect_rtp(&raw).unwrap())
                .await
                .unwrap();
        }
    }

    // 4. Verify WHEP subscriber receives the recovered IDR RTP packets on `srv_video_ssrc`,
    //    then send RTCP NACK from WHEP subscriber and verify server responds with RFC 4588 RTX!
    let mut whep_primary_pkts: Vec<RtpTrivialPacket> = Vec::new();
    for _ in 0..24 {
        let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(400), whep_sock.recv(&mut recv_buf)).await
        else {
            if whep_primary_pkts.len() >= 3 {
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
        assert_eq!(pkt.header.ssrc, srv_video_ssrc);
        assert_eq!(pkt.header.payload_type(), 102);
        whep_primary_pkts.push(pkt);
        if whep_primary_pkts.len() >= 3 {
            break;
        }
    }
    assert!(
        whep_primary_pkts.len() >= 3,
        "WHEP subscriber must receive the RTX-recovered multi-packet H.264 IDR keyframe"
    );

    let target_orig = &whep_primary_pkts[1];
    let target_seq = target_orig.header.sequence_number;
    let orig_twcc = target_orig
        .header
        .get_extension_payload(5)
        .and_then(|b| decode_transport_wide_cc(&b))
        .expect("primary WHEP packet carries TWCC extension");

    // Send SRTCP compound NACK (RFC 3550: RR + SDES CNAME + NACK) since offer omits a=rtcp-rsize.
    let whep_nack = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::ReceiverReport(
            RtcpReceiverReport::builder().ssrc(0x7777_8888).build(),
        ))
        .packet(RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(0x7777_8888, "rtx-whep".into())
                .unwrap()
                .build()
                .unwrap(),
        ))
        .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(
            RtcpNackPacket::new(
                0x7777_8888,
                srv_video_ssrc,
                NackEntry::from_sequence_numbers(&[target_seq]),
            ),
        )))
        .build()
        .unwrap();
    let raw_whep_nack = whep_nack.encode_to_bytes().unwrap();
    whep_sock
        .send(&whep_srtp.outbound.protect_rtcp(&raw_whep_nack).unwrap())
        .await
        .unwrap();

    // Receive outbound RFC 4588 RTX packet on `srv_rtx_ssrc` (`PT=103`)!
    // Note: `target_seq` is ALREADY in `whep_srtp.inbound`'s replay bitmap for `srv_video_ssrc`,
    // so `unprotect_rtp` succeeding proves it was encrypted under the independent `srv_rtx_ssrc`!
    let mut received_rtx = None;
    for _ in 0..16 {
        let n = tokio::time::timeout(Duration::from_secs(2), whep_sock.recv(&mut recv_buf))
            .await
            .expect("timed out waiting for WHEP outbound RTX packet")
            .unwrap();
        let raw = &recv_buf[..n];
        if raw.len() >= 2 && (192..=223).contains(&raw[1]) {
            continue;
        }
        let plain = whep_srtp.inbound.unprotect_rtp(raw).unwrap();
        let pkt = RtpTrivialPacket::decode_exact(&plain[..]).unwrap();
        if pkt.header.payload_type() == 103 {
            received_rtx = Some(pkt);
            break;
        }
    }
    let rtx_pkt = received_rtx.expect("expected PT=103 RTX packet from WHEP session");
    assert_eq!(rtx_pkt.header.ssrc, srv_rtx_ssrc);
    assert_eq!(
        rtx_pkt.header.get_extension_payload(1).as_deref(),
        Some(&b"0"[..]),
        "outbound RTX packet must carry BUNDLE mid=0 extension"
    );
    let rtx_twcc = rtx_pkt
        .header
        .get_extension_payload(5)
        .and_then(|b| decode_transport_wide_cc(&b))
        .expect("outbound RTX packet must carry fresh TWCC sequence number");
    assert!(
        rtx_twcc > orig_twcc,
        "RTX packet must carry a strictly newer TWCC seq ({} > {})",
        rtx_twcc,
        orig_twcc
    );

    match unwrap_rtx_packet(&rtx_pkt, 102, srv_video_ssrc) {
        RtxUnwrapOutcome::Recovered {
            original_seq,
            packet,
        } => {
            assert_eq!(original_seq, target_seq);
            assert_eq!(packet.payload, target_orig.payload);
        }
        other => panic!("expected Recovered RTX payload, got {:?}", other),
    }

    // The media sampler publishes counters asynchronously.
    let whip_snap = wait_for_session(http_port, &whip_id, |report| {
        report["snapshot"]["media"]["tracks"][0]["rtx_repaired_pkts"] == 1
    })
    .await;
    assert_eq!(whip_snap["snapshot"]["signaling"]["video_rtx_pt"], 103);
    assert_eq!(whip_snap["snapshot"]["signaling"]["rtcp_rsize"], false);
    assert_eq!(whip_snap["snapshot"]["srtp"]["rtcp_parse_fail"], 0);
    let whip_track = &whip_snap["snapshot"]["media"]["tracks"][0];
    assert!(whip_track["nack_tx_count"].as_u64().unwrap() >= 1);
    assert_eq!(whip_track["rtx_payload_type"], 103);
    assert_eq!(whip_track["rtx_packets_rx"], 2); // 1 BWE padding probe + 1 OSN repair
    assert_eq!(whip_track["rtx_padding_pkts"], 1);
    assert_eq!(whip_track["rtx_repaired_pkts"], 1);

    let whep_snap = wait_for_session(http_port, &whep_id, |report| {
        report["snapshot"]["media"]["tracks"][0]["retransmitted_pkts"] == 1
    })
    .await;
    assert_eq!(whep_snap["snapshot"]["signaling"]["video_rtx_pt"], 103);
    assert_eq!(whep_snap["snapshot"]["signaling"]["rtcp_rsize"], false);
    assert_eq!(whep_snap["snapshot"]["srtp"]["rtcp_parse_fail"], 0);
    assert_eq!(
        whep_snap["snapshot"]["signaling"]["video_rtx_ssrc"],
        srv_rtx_ssrc
    );
    let whep_track = &whep_snap["snapshot"]["media"]["tracks"][0];
    assert_eq!(whep_track["nack_rx_count"], 1);
    assert_eq!(whep_track["rtx_payload_type"], 103);
    assert_eq!(whep_track["rtx_ssrc"], srv_rtx_ssrc);
    assert_eq!(whep_track["rtx_packets_tx"], 1);
    assert_eq!(whep_track["retransmitted_pkts"], 1);
    services.tasks.shutdown().await;
}
