//! Simple Profile unicast feedback routing (VSF TR-06-1:2020 §5.1.1).
//! The receiver's P/P+1 pair says nothing about the sender's source ports.

use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    time::{Duration, Instant},
};

use bytes::Bytes;
use rist_formats::{
    RIST_APP_NAME, RIST_APP_SUBTYPE_ECHO_REQUEST, RIST_APP_SUBTYPE_ECHO_RESPONSE,
    RIST_ECHO_PAYLOAD_LEN, is_retransmitted_ssrc,
};
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket},
};
use wire_codec::WireDecode;

use crate::MP2T_PAYLOAD_TYPE;

// Allow a report to precede its first media packet, including during admission.
// No packet bytes, tasks or session resources are retained for these candidates.
const MAX_EARLY_REPORTS: usize = 64;
const EARLY_REPORT_AGE: Duration = Duration::from_secs(1);

/// A listening sender learns its receiver's media address from a control
/// announcement. Reject underflow and port zero, and keep the IPv6 scope.
pub fn simple_receiver_media(mut control: SocketAddr) -> Option<SocketAddr> {
    let port = control.port().checked_sub(1).filter(|port| *port != 0)?;
    control.set_port(port);
    Some(control)
}

/// A repair or a padding-only datagram cannot establish a new media source.
pub fn valid_initial_simple_media(bytes: &Bytes) -> bool {
    RtpTrivialPacket::decode_exact(bytes.clone()).is_ok_and(|packet| can_start_media(&packet))
}

pub(crate) fn can_start_media(packet: &RtpTrivialPacket) -> bool {
    packet.header.payload_type() == MP2T_PAYLOAD_TYPE
        && !is_retransmitted_ssrc(packet.header.ssrc)
        && !packet.payload.is_empty()
}

/// A validated sender identity. Keep the opaque CNAME out of diagnostics.
pub struct SimpleSenderReport {
    ssrc: u32,
    cname: Box<str>,
}

impl SimpleSenderReport {
    /// VSF TR-06-1:2020 §§5.2.1–5.2.6. Compound validation checks that the CNAME
    /// is nonempty and belongs to the SSRC in the leading sender or empty receiver report.
    pub fn parse(bytes: &Bytes) -> Option<Self> {
        let compound = RtcpCompoundPacket::decode_exact(bytes.clone()).ok()?;
        let [report, RtcpPacket::SourceDescription(sdes), rest @ ..] = compound.packets() else {
            return None;
        };
        let ssrc = match report {
            RtcpPacket::SenderReport(sr)
                if sr.report_blocks().is_empty() && sr.profile_specific_extension().is_none() =>
            {
                sr.sender_ssrc
            }
            RtcpPacket::ReceiverReport(rr)
                if rr.report_blocks().is_empty() && rr.profile_specific_extension().is_none() =>
            {
                rr.sender_ssrc
            }
            _ => return None,
        };
        // An Echo APP SSRC identifies the media being measured (§5.2.6),
        // not the reporter. Only the leading report and SDES identify the
        // sender, including when the echo replies to a different source.
        if is_retransmitted_ssrc(ssrc)
            || sdes.chunks().len() != 1
            || sdes.chunks()[0].items.len() != 1
            || !rest.iter().all(|packet| {
                matches!(packet, RtcpPacket::App(app)
                    if app.name == RIST_APP_NAME
                        && matches!(app.header.count,
                            RIST_APP_SUBTYPE_ECHO_REQUEST | RIST_APP_SUBTYPE_ECHO_RESPONSE)
                        && app.payload.len() >= RIST_ECHO_PAYLOAD_LEN
                        && app.payload.len().is_multiple_of(4))
            })
        {
            return None;
        }
        Some(Self {
            ssrc,
            cname: sdes.get_cname()?.into(),
        })
    }
}

struct MediaSource {
    ssrc: u32,
    feedback: Option<(SocketAddr, Box<str>)>,
}

enum Match {
    Unique(SocketAddr),
    Unknown,
    Conflict,
}

/// Per Simple Profile receiver. Only a successfully accepted media stream may
/// own a feedback address. The owner removes the entry when the stream ends.
#[derive(Default)]
pub struct SimpleRtcpRoutes {
    sources: HashMap<SocketAddr, MediaSource>,
    early: VecDeque<(Instant, SocketAddr, SimpleSenderReport)>,
}

impl SimpleRtcpRoutes {
    /// Register the original SSRC on first media or SSRC change. An old
    /// binding cannot be inherited by a different stream on the same socket.
    pub fn on_media(&mut self, rtp: SocketAddr, ssrc: u32, now: Instant) -> Option<SocketAddr> {
        if let Some(source) = self.sources.get(&rtp)
            && source.ssrc == ssrc
        {
            return source.feedback.as_ref().map(|(from, _)| *from);
        }
        self.sources.insert(
            rtp,
            MediaSource {
                ssrc,
                feedback: None,
            },
        );
        self.expire(now);
        let mut candidate = None;
        let mut ambiguous = false;
        let mut i = 0;
        while i < self.early.len() {
            let (_, from, report) = &self.early[i];
            if from.ip() == rtp.ip() && report.ssrc == ssrc {
                let (_, from, report) = self.early.remove(i)?;
                ambiguous |= candidate.replace((from, report)).is_some();
            } else {
                i += 1;
            }
        }
        let (from, report) = candidate?;
        (!ambiguous && self.accept(rtp, from, report)).then_some(from)
    }

    pub fn remove(&mut self, rtp: SocketAddr) {
        self.sources.remove(&rtp);
    }

    /// Resolve the intended media stream before enqueueing. No current route
    /// is changed by a report that is dropped before reaching its session.
    pub fn route(
        &mut self,
        from: SocketAddr,
        report: SimpleSenderReport,
        now: Instant,
    ) -> Option<(SocketAddr, SimpleSenderReport)> {
        match self.select(from, &report) {
            Match::Unique(rtp) => Some((rtp, report)),
            Match::Conflict => None,
            Match::Unknown => {
                self.expire(now);
                self.early.retain(|(_, addr, old)| {
                    addr.ip() != from.ip() || old.ssrc != report.ssrc || old.cname != report.cname
                });
                if self.early.len() >= MAX_EARLY_REPORTS {
                    self.early.pop_front();
                }
                self.early.push_back((now, from, report));
                None
            }
        }
    }

    /// Recheck the live media identity after queueing, immediately before
    /// processing the validated report and sending any resulting feedback.
    pub fn accept(
        &mut self,
        rtp: SocketAddr,
        from: SocketAddr,
        report: SimpleSenderReport,
    ) -> bool {
        if !matches!(self.select(from, &report), Match::Unique(peer) if peer == rtp) {
            return false;
        }
        let Some(source) = self.sources.get_mut(&rtp) else {
            return false;
        };
        source.feedback = Some((from, report.cname));
        true
    }

    fn select(&self, from: SocketAddr, report: &SimpleSenderReport) -> Match {
        if from.port() == 0 {
            return Match::Conflict;
        }
        let mut matched = None;
        for (&rtp, source) in &self.sources {
            if rtp.ip() != from.ip() {
                continue;
            }
            if source.ssrc == report.ssrc {
                if matched.is_some()
                    || source
                        .feedback
                        .as_ref()
                        .is_some_and(|(_, cname)| *cname != report.cname)
                {
                    return Match::Conflict;
                }
                matched = Some(rtp);
            } else if source
                .feedback
                .as_ref()
                .is_some_and(|(addr, _)| *addr == from)
            {
                return Match::Conflict;
            }
        }
        matched.map_or(Match::Unknown, Match::Unique)
    }

    fn expire(&mut self, now: Instant) {
        self.early
            .retain(|(at, _, _)| now.saturating_duration_since(*at) < EARLY_REPORT_AGE);
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use rtp_formats::rtcp::{
        receiver_report::RtcpReceiverReport, sdes::RtcpSourceDescriptionPacket,
        sender_report::RtcpSenderReport,
    };
    use wire_codec::WireEncode;

    use super::*;
    use crate::{RistAction, RistProfile, RistSessionConfig, RistSessionEngine};

    fn address(port: u16) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }

    #[test]
    fn control_announcement_needs_a_nonzero_media_port_and_keeps_the_scope() {
        assert_eq!(simple_receiver_media(address(0)), None);
        assert_eq!(simple_receiver_media(address(1)), None);
        assert_eq!(simple_receiver_media(address(3)), Some(address(2)));
        let control = SocketAddr::V6(std::net::SocketAddrV6::new(
            Ipv6Addr::LOCALHOST,
            u16::MAX,
            0,
            12,
        ));
        let mut media = control;
        media.set_port(u16::MAX - 1);
        assert_eq!(simple_receiver_media(control), Some(media));
    }

    fn report(ssrc: u32, cname: &str) -> SimpleSenderReport {
        let rr = RtcpReceiverReport::builder().ssrc(ssrc).build();
        let sdes = RtcpSourceDescriptionPacket::builder()
            .cname(ssrc, cname.to_owned())
            .unwrap()
            .build()
            .unwrap();
        let bytes = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::ReceiverReport(rr))
            .packet(RtcpPacket::SourceDescription(sdes))
            .build()
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        SimpleSenderReport::parse(&bytes).unwrap()
    }

    #[test]
    fn only_unambiguous_sender_reports_and_primary_media_establish_routes() {
        // Empty RR and one SDES chunk with CNAME "a" for source 2.
        let wire = &b"\x80\xc9\0\x01\0\0\0\x02\x81\xca\0\x02\0\0\0\x02\x01\x01a\0"[..];
        let rr = SimpleSenderReport::parse(&Bytes::copy_from_slice(wire)).unwrap();
        assert_eq!(rr.ssrc, 2);
        assert_eq!(&*rr.cname, "a");
        for end in 0..wire.len() {
            assert!(SimpleSenderReport::parse(&Bytes::copy_from_slice(&wire[..end])).is_none());
        }
        let sr = RtcpSenderReport::builder().ssrc(2).build();
        let mut sr_bytes = sr.encode_to_bytes().unwrap().to_vec();
        sr_bytes.extend_from_slice(&wire[8..]);
        assert_eq!(SimpleSenderReport::parse(&sr_bytes.into()).unwrap().ssrc, 2);
        let mut wrong = wire.to_vec();
        wrong[15] = 4;
        assert!(SimpleSenderReport::parse(&wrong.into()).is_none());
        let mut odd = wire.to_vec();
        odd[7] = 3;
        odd[15] = 3;
        assert!(SimpleSenderReport::parse(&odd.into()).is_none());
        let repeated: Bytes = [wire, wire].concat().into();
        assert!(SimpleSenderReport::parse(&repeated).is_none());

        let now = Instant::now();
        let mut tx = RistSessionEngine::new(RistSessionConfig::new(RistProfile::Simple, 3), 1, now);
        let RistAction::SendRtcp(echo) = tx.build_echo_challenge([7; 8]).unwrap() else {
            panic!("expected a Simple echo");
        };
        assert_eq!(SimpleSenderReport::parse(&echo).unwrap().ssrc, 2);
        let actions = tx
            .send_ts_payload(Bytes::from_static(&[0x47; 188]), 0, now)
            .unwrap();
        let [RistAction::SendRtcp(control), RistAction::SendRtp(media)] = &actions[..] else {
            panic!("expected a sender heartbeat before media");
        };
        assert_eq!(SimpleSenderReport::parse(control).unwrap().ssrc, 2);
        assert!(valid_initial_simple_media(media));
        assert!(!valid_initial_simple_media(&media.slice(..12)));
        assert!(!valid_initial_simple_media(control));
        let mut repair = media.to_vec();
        repair[11] |= 1;
        assert!(!valid_initial_simple_media(&repair.into()));
    }

    #[test]
    fn echo_target_is_not_the_sender_identity_for_mapping() {
        let now = Instant::now();
        let make_engine = |ssrc| {
            RistSessionEngine::new(RistSessionConfig::new(RistProfile::Simple, ssrc), 1, now)
        };
        let mut sender = make_engine(2);
        let receiver = make_engine(4);
        let RistAction::SendRtcp(request) = receiver.build_echo_challenge([9; 8]).unwrap() else {
            panic!("expected echo request");
        };
        let responses = sender.on_rtcp_datagram(request, now).unwrap();
        let [RistAction::SendRtcp(response)] = &responses[..] else {
            panic!("expected echo response");
        };
        let parsed = RtcpCompoundPacket::decode_exact(response.clone()).unwrap();
        assert!(matches!(parsed.packets().last(), Some(RtcpPacket::App(app)) if app.ssrc == 4));
        let mut routes = SimpleRtcpRoutes::default();
        let (media, other, control) = (address(16000), address(16002), address(60007));
        assert_eq!(routes.on_media(media, 2, now), None);
        assert_eq!(routes.on_media(other, 4, now), None);
        let report = SimpleSenderReport::parse(response).unwrap();
        let (peer, report) = routes.route(control, report, now).unwrap();
        assert_eq!(peer, media);
        assert!(routes.accept(peer, control, report));
        assert_eq!(routes.on_media(other, 4, now), None);
    }

    #[test]
    fn repairs_cannot_start_or_switch_sources_or_reset_the_current_gap() {
        use rtp_formats::header::{PayloadType, RtpHeaderBuilder};

        let now = Instant::now();
        let mut config = RistSessionConfig::new(RistProfile::Simple, 8);
        config.idle_timeout = Duration::from_millis(20);
        let mut rx = RistSessionEngine::new(config, 1, now);
        let media = |ssrc, seq| {
            let header = RtpHeaderBuilder::new(PayloadType::try_from(MP2T_PAYLOAD_TYPE).unwrap())
                .ssrc(ssrc)
                .sequence_number(seq)
                .build();
            RtpTrivialPacket::new(header, Bytes::from_static(&[0x47; 188]))
                .encode_to_bytes()
                .unwrap()
        };
        assert!(rx.on_rtp_datagram(media(3, 11), now).is_err());
        assert_eq!(rx.media_ssrc(), None);
        rx.on_rtp_datagram(media(2, 10), now).unwrap();
        rx.on_rtp_datagram(media(4, 10), now).unwrap();
        let nack = rx.on_rtp_datagram(media(4, 12), now).unwrap();
        assert!(matches!(&nack[..], [RistAction::SendRtcp(_)]));
        let due = rx.next_deadline(now);
        let late = now + Duration::from_millis(5);
        assert!(rx.on_rtp_datagram(media(3, 11), late).is_err());
        assert_eq!(rx.media_ssrc(), Some(4));
        assert_eq!(rx.received_packets, 3);
        assert_eq!(rx.repaired_packets, 0);
        assert_eq!(rx.next_deadline(late), due);
        let repaired = rx.on_rtp_datagram(media(5, 11), late).unwrap();
        assert!(matches!(
            &repaired[..],
            [RistAction::DeliverTs(_), RistAction::DeliverTs(_)]
        ));
        assert_eq!(rx.repaired_packets, 1);
        assert_eq!(rx.media_ssrc(), Some(4));
    }

    #[test]
    fn rtcp_first_is_bounded_uncommitted_and_expires_without_media() {
        let mut routes = SimpleRtcpRoutes::default();
        let now = Instant::now();
        let media = address(16001);
        for (from, name) in [(address(40000), "a"), (address(40100), "a")] {
            assert!(routes.route(from, report(2, name), now).is_none());
        }
        assert!(routes.sources.is_empty());
        assert_eq!(routes.early.len(), 1);
        assert_eq!(routes.on_media(media, 2, now), Some(address(40100)));
        routes.remove(media);
        assert_eq!(routes.on_media(media, 2, now), None);
        routes.remove(media);

        for i in 0..=MAX_EARLY_REPORTS {
            let ssrc = u32::try_from(2 * i).unwrap();
            assert!(
                routes
                    .route(address(43000), report(ssrc, "a"), now)
                    .is_none()
            );
        }
        assert_eq!(routes.early.len(), MAX_EARLY_REPORTS);
        assert_eq!(routes.on_media(media, 0, now), None);
        assert_eq!(routes.on_media(media, 2, now + EARLY_REPORT_AGE), None);
        assert!(routes.early.is_empty());
    }

    #[test]
    fn independent_control_ports_are_routed_by_identity_and_rechecked_at_delivery() {
        let now = Instant::now();
        let mut routes = SimpleRtcpRoutes::default();
        let (a, b) = (address(16001), address(16003));
        let ctrl = address(59002);
        let other = SocketAddr::from((Ipv6Addr::LOCALHOST, ctrl.port()));
        assert_eq!(routes.on_media(a, 2, now), None);
        assert_eq!(routes.on_media(b, 4, now), None);
        assert!(routes.route(other, report(2, "a"), now).is_none());
        assert!(routes.route(address(0), report(2, "a"), now).is_none());
        let (peer, first) = routes.route(ctrl, report(2, "a"), now).unwrap();
        assert_eq!(peer, a);
        assert_eq!(
            routes.on_media(a, 2, now),
            None,
            "queueing cannot commit a route"
        );
        assert!(routes.accept(peer, ctrl, first));
        assert!(routes.route(ctrl, report(4, "b"), now).is_none());
        let remapped = address(61000);
        assert!(
            routes
                .route(remapped, report(2, "unrelated"), now)
                .is_none()
        );
        assert_eq!(routes.on_media(a, 2, now), Some(ctrl));
        let (peer, update) = routes.route(remapped, report(2, "a"), now).unwrap();
        assert!(routes.accept(peer, remapped, update));
        assert_eq!(routes.on_media(a, 2, now), Some(remapped));
        let (peer, stale) = routes.route(ctrl, report(4, "b"), now).unwrap();
        assert_eq!(peer, b);
        assert_eq!(routes.on_media(b, 6, now), None);
        assert!(!routes.accept(b, ctrl, stale));
        assert_eq!(routes.on_media(b, 6, now), None);
        assert_eq!(routes.on_media(a, 8, now), None);
    }

    #[test]
    fn duplicate_media_identity_or_multiple_early_names_never_select_a_peer_by_order() {
        let now = Instant::now();
        let mut routes = SimpleRtcpRoutes::default();
        let (a, b) = (address(16001), address(16003));
        let (c, d) = (address(19199), address(22199));
        assert!(routes.route(c, report(2, "a"), now).is_none());
        assert!(routes.route(d, report(2, "b"), now).is_none());
        assert_eq!(routes.on_media(a, 2, now), None);
        let (_, pending) = routes.route(c, report(2, "a"), now).unwrap();
        assert_eq!(routes.on_media(b, 2, now), None);
        assert!(routes.route(c, report(2, "a"), now).is_none());
        assert!(!routes.accept(a, c, pending));
        routes.remove(b);
        let (peer, report) = routes.route(c, report(2, "a"), now).unwrap();
        assert_eq!(peer, a);
        assert!(routes.accept(peer, c, report));
    }
}
