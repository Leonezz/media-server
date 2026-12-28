//! Sans-I/O GB/T 28181 SIP server engine managing registrations, Digest/GB 35114 auth,
//! Keepalive deadlines, Catalog/DeviceInfo/PTZ/Broadcast, and live `INVITE` dialogs.

use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use sip_formats::{
    CatalogItem, Gb28181Sdp, GbDeviceId, GbMediaTransport, GbPtzCommand, ManscdpMessage,
    SipMessage, SipMethod, SipStartLine, SipUri,
};

use crate::{
    digest::{DigestAlgorithm, DigestChallengeManager, Gb35114Verifier},
    errors::{SipProtoError, SipProtoResult},
};

pub const MAX_REGISTERED_DEVICES: usize = 1024;
pub const MAX_CATALOG_ITEMS: usize = 512;
pub const DEFAULT_INVITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct Gb28181ServerEngineConfig {
    pub server_id: GbDeviceId,
    pub domain: String,
    pub realm: String,
    pub sip_host: String,
    pub sip_port: u16,
    pub shared_password: Option<String>,
    pub digest_algorithm: DigestAlgorithm,
    pub nonce_ttl: Duration,
    pub keepalive_timeout: Duration,
    pub invite_timeout: Duration,
    pub gb35114_verifier: Option<Arc<dyn Gb35114Verifier>>,
}

impl std::fmt::Debug for Gb28181ServerEngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gb28181ServerEngineConfig")
            .field("server_id", &self.server_id)
            .field("domain", &self.domain)
            .field("realm", &self.realm)
            .field("sip_host", &self.sip_host)
            .field("sip_port", &self.sip_port)
            .field("has_password", &self.shared_password.is_some())
            .field("digest_algorithm", &self.digest_algorithm)
            .field("keepalive_timeout", &self.keepalive_timeout)
            .field("has_gb35114_verifier", &self.gb35114_verifier.is_some())
            .finish()
    }
}

impl Gb28181ServerEngineConfig {
    pub fn new(
        server_id: GbDeviceId,
        domain: impl Into<String>,
        sip_host: impl Into<String>,
        sip_port: u16,
    ) -> Self {
        let domain = domain.into();
        Self {
            server_id,
            realm: domain.clone(),
            domain,
            sip_host: sip_host.into(),
            sip_port,
            shared_password: None,
            digest_algorithm: DigestAlgorithm::Md5,
            nonce_ttl: Duration::from_secs(60),
            keepalive_timeout: Duration::from_secs(60),
            invite_timeout: DEFAULT_INVITE_TIMEOUT,
            gb35114_verifier: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RegisteredDevice {
    pub device_id: GbDeviceId,
    pub contact_addr: SocketAddr,
    pub transport: String,
    pub authenticated: bool,
    pub registered_at: Instant,
    pub last_keepalive: Instant,
    pub expires_at: Instant,
    pub catalog: Vec<CatalogItem>,
}

// The registrar owns transaction order. Do not expose request headers on
// the public device snapshot or copy them into unrelated media operations.
struct Registration {
    device: RegisteredDevice,
    call_id: String,
    cseq: u32,
    via: Option<String>,
}

struct RetiredRegistration {
    expires_at: Instant,
    device_id: GbDeviceId,
    call_id: String,
    cseq: u32,
}

#[derive(Debug, Clone)]
pub struct ActiveInviteDialog {
    pub call_id: String,
    pub device_id: GbDeviceId,
    pub channel_id: GbDeviceId,
    pub peer_addr: SocketAddr,
    pub transport: String,
    pub from_tag: String,
    pub to_tag: Option<String>,
    pub invite_cseq: u32,
    /// Offered source until the first valid answer commits its negotiated SSRC.
    pub ssrc: u32,
    pub media_transport: GbMediaTransport,
    pub created_at: Instant,
    pub remote_sdp: Option<Gb28181Sdp>,
}

#[derive(Debug, Clone)]
pub struct OutboundSipMessage {
    pub peer: SocketAddr,
    pub transport: String,
    pub message: SipMessage,
}

#[derive(Debug, Clone)]
pub enum Gb28181ServerEvent {
    Send(OutboundSipMessage),
    DeviceRegistered {
        device_id: GbDeviceId,
        peer: SocketAddr,
        transport: String,
    },
    DeviceUnregistered {
        device_id: GbDeviceId,
    },
    Keepalive {
        device_id: GbDeviceId,
    },
    CatalogUpdated {
        device_id: GbDeviceId,
        sn: u32,
        items: Vec<CatalogItem>,
    },
    DeviceInfoUpdated {
        device_id: GbDeviceId,
        sn: u32,
        manufacturer: String,
        model: String,
        firmware: String,
    },
    BroadcastAck {
        device_id: GbDeviceId,
        sn: u32,
        result: String,
    },
    MediaDialogEstablished {
        call_id: String,
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
        ssrc: u32,
        remote_addr: SocketAddr,
    },
    MediaDialogClosed {
        call_id: String,
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
    },
    DeviceExpired {
        device_id: GbDeviceId,
    },
}

/// Sans-I/O GB/T 28181 SIP server protocol state machine.
pub struct Gb28181ServerEngine {
    cfg: Gb28181ServerEngineConfig,
    digest: DigestChallengeManager,
    devices: HashMap<GbDeviceId, Registration>,
    retired: VecDeque<RetiredRegistration>,
    dialogs: HashMap<String, ActiveInviteDialog>,
    next_sn: u32,
    next_cseq: u32,
    next_ssrc_seq: u32,
}

impl Gb28181ServerEngine {
    pub fn new(cfg: Gb28181ServerEngineConfig) -> Self {
        let mut digest =
            DigestChallengeManager::new(cfg.realm.clone(), cfg.digest_algorithm, cfg.nonce_ttl);
        if let Some(ref verifier) = cfg.gb35114_verifier {
            digest = digest.with_gb35114_verifier(Arc::clone(verifier));
        }
        Self {
            cfg,
            digest,
            devices: HashMap::new(),
            retired: VecDeque::new(),
            dialogs: HashMap::new(),
            next_sn: 1,
            next_cseq: 1,
            next_ssrc_seq: 1,
        }
    }

    pub fn devices(&self) -> Vec<RegisteredDevice> {
        self.devices.values().map(|r| r.device.clone()).collect()
    }

    pub fn device(&self, id: &GbDeviceId) -> Option<&RegisteredDevice> {
        self.devices.get(id).map(|r| &r.device)
    }

    pub fn dialog(&self, call_id: &str) -> Option<&ActiveInviteDialog> {
        self.dialogs.get(call_id)
    }

    pub fn handle_message(
        &mut self,
        now: Instant,
        wall_now: SystemTime,
        peer: SocketAddr,
        transport: &str,
        msg: SipMessage,
    ) -> SipProtoResult<Vec<Gb28181ServerEvent>> {
        match &msg.start_line {
            SipStartLine::Request { method, .. } => match method {
                SipMethod::Register => self.handle_register(now, wall_now, peer, transport, &msg),
                SipMethod::Message => self.handle_manscdp_message(now, peer, transport, &msg),
                SipMethod::Bye => self.handle_bye(peer, transport, &msg),
                _ => Ok(vec![Gb28181ServerEvent::Send(OutboundSipMessage {
                    peer,
                    transport: transport.to_owned(),
                    message: reply_to(&msg, 405, "Method Not Allowed"),
                })]),
            },
            SipStartLine::Response { status_code, .. } => {
                self.handle_response(peer, transport, *status_code, &msg)
            }
        }
    }

    fn handle_register(
        &mut self,
        now: Instant,
        wall_now: SystemTime,
        peer: SocketAddr,
        transport: &str,
        msg: &SipMessage,
    ) -> SipProtoResult<Vec<Gb28181ServerEvent>> {
        let from = msg.from_addr()?;
        let user = from.uri.user.as_deref().ok_or(SipProtoError::AuthFailed {
            reason: "REGISTER missing From user",
        })?;
        let device_id = GbDeviceId::try_new(user)?;

        let requires_auth =
            self.cfg.shared_password.is_some() || self.cfg.gb35114_verifier.is_some();
        if requires_auth {
            let gb35114_only =
                self.cfg.shared_password.is_none() && self.cfg.gb35114_verifier.is_some();
            match msg.authorization()? {
                None => {
                    let challenge = if gb35114_only {
                        self.digest.issue_gb35114_challenge(now)
                    } else {
                        self.digest.issue_challenge(now, false)
                    };
                    let resp = reply_to(msg, 401, "Unauthorized")
                        .with_header("WWW-Authenticate", challenge);
                    return Ok(vec![Gb28181ServerEvent::Send(OutboundSipMessage {
                        peer,
                        transport: transport.to_owned(),
                        message: resp,
                    })]);
                }
                Some(auth) => {
                    let request_uri = match &msg.start_line {
                        SipStartLine::Request { uri, .. } => uri.try_to_wire_string()?,
                        SipStartLine::Response { .. } => {
                            return Err(SipProtoError::InvalidState {
                                action: "REGISTER expected request line",
                            });
                        }
                    };
                    if let Err(err) = self.digest.verify(
                        now,
                        "REGISTER",
                        &request_uri,
                        &msg.body,
                        device_id.as_str(),
                        self.cfg.shared_password.as_deref(),
                        &auth,
                    ) {
                        let stale = matches!(err, SipProtoError::NonceExpired);
                        let status = if matches!(err, SipProtoError::Gb35114Rejected) {
                            403
                        } else {
                            401
                        };
                        let reason = if status == 403 {
                            "Forbidden"
                        } else {
                            "Unauthorized"
                        };
                        let mut resp = reply_to(msg, status, reason);
                        if status == 401 {
                            let challenge = if gb35114_only {
                                self.digest.issue_gb35114_challenge(now)
                            } else {
                                self.digest.issue_challenge(now, stale)
                            };
                            resp = resp.with_header("WWW-Authenticate", challenge);
                        }
                        return Ok(vec![Gb28181ServerEvent::Send(OutboundSipMessage {
                            peer,
                            transport: transport.to_owned(),
                            message: resp,
                        })]);
                    }
                }
            }
        }

        self.commit_registration(now, wall_now, device_id, peer, transport, msg)
    }

    fn commit_registration(
        &mut self,
        now: Instant,
        wall_now: SystemTime,
        device_id: GbDeviceId,
        peer: SocketAddr,
        transport: &str,
        msg: &SipMessage,
    ) -> SipProtoResult<Vec<Gb28181ServerEvent>> {
        let send = |message| {
            Gb28181ServerEvent::Send(OutboundSipMessage {
                peer,
                transport: transport.to_owned(),
                message,
            })
        };
        let call_id = msg
            .call_id()
            .filter(|id| !id.is_empty())
            .ok_or(sip_formats::SipFormatError::MissingHeader { header: "Call-ID" })?;
        let cseq = msg.cseq()?;
        if cseq.method != SipMethod::Register {
            return Ok(vec![send(reply_to(msg, 400, "Bad Request"))]);
        }
        let expires_secs = msg.expires().unwrap_or(3600);
        let lifetime = Duration::from_secs(u64::from(expires_secs));
        let via = msg.header("Via").or_else(|| msg.header("v"));
        let ok = || {
            send(
                reply_to(msg, 200, "OK")
                    .with_header("Date", format_gb_date_at(wall_now))
                    .with_header("Expires", expires_secs.to_string()),
            )
        };
        let stale = || send(reply_to(msg, 500, "CSeq Out of Order"));

        // RFC 3261 §10.3. Check ordering *before* removing a registration
        // or changing any media owner. A retransmission is not a renewal.
        while self.retired.front().is_some_and(|r| now >= r.expires_at) {
            self.retired.pop_front();
        }
        let current = self.devices.get(&device_id);
        let renewal = current.filter(|r| r.call_id == call_id);
        if self.retired.iter().any(|r| {
            r.device_id == device_id
                && r.call_id == call_id
                && (cseq.number <= r.cseq || (current.is_some() && renewal.is_none()))
        }) {
            // Even a higher CSeq from a superseded boot (e.g. a last
            // unregister in flight) must not displace its successor.
            return Ok(vec![stale()]);
        }
        if let Some(old) = renewal
            && cseq.number <= old.cseq
        {
            let dev = &old.device;
            let duplicate = cseq.number == old.cseq
                && dev.contact_addr == peer
                && dev.transport.eq_ignore_ascii_case(transport)
                && old.via.as_deref() == via
                && dev.expires_at.duration_since(dev.registered_at) == lifetime;
            return Ok(vec![if duplicate { ok() } else { stale() }]);
        }

        let mut events = vec![ok()];
        if expires_secs == 0 {
            if let Some(mut old) = self.devices.remove(&device_id) {
                if old.call_id == call_id {
                    old.cseq = cseq.number;
                }
                self.retire_registration(now, old);
                self.close_device_dialogs(&device_id, &mut events);
                events.push(Gb28181ServerEvent::DeviceUnregistered { device_id });
            }
            return Ok(events);
        }
        if current.is_none() && self.devices.len() >= MAX_REGISTERED_DEVICES {
            return Err(SipProtoError::DeviceLimitReached {
                limit: MAX_REGISTERED_DEVICES,
            });
        }

        // A port-only UDP remapping of this binding changes the SIP route,
        // not the negotiated media endpoint, catalog or publication lifetime.
        if let Some(old) = renewal
            && now < old.device.expires_at
            && now.duration_since(old.device.last_keepalive) < self.cfg.keepalive_timeout
            && old.device.transport.eq_ignore_ascii_case(transport)
            && (old.device.contact_addr == peer
                || (transport.eq_ignore_ascii_case("UDP")
                    && old.device.contact_addr.ip() == peer.ip()))
        {
            let old = self.devices.get_mut(&device_id).expect("current binding");
            if old.device.contact_addr != peer {
                for dialog in self
                    .dialogs
                    .values_mut()
                    .filter(|d| d.device_id == device_id)
                {
                    dialog.peer_addr = peer;
                }
            }
            old.device.contact_addr = peer;
            old.device.registered_at = now;
            old.device.last_keepalive = now;
            old.device.expires_at = now + lifetime;
            old.cseq = cseq.number;
            old.via = via.map(str::to_owned);
            return Ok(events);
        }

        if current.is_some() {
            // A changed IP or connection cannot inherit the original media
            // permission. Only route a BYE to the new address for the *same*
            // registering UA, never transfer a previous UA's dialog to it.
            let mut next = self.next_cseq;
            for dialog in self
                .dialogs
                .values()
                .filter(|d| d.device_id == device_id && d.remote_sdp.is_some())
            {
                let (target, protocol) = if renewal.is_some() {
                    (peer, transport)
                } else {
                    (dialog.peer_addr, dialog.transport.as_str())
                };
                events.push(Gb28181ServerEvent::Send(
                    self.prepare_bye(dialog, target, protocol, next)?,
                ));
                next = next.wrapping_add(1).max(1);
            }
            self.next_cseq = next;
            self.close_device_dialogs(&device_id, &mut events);
        }
        let binding = Registration {
            call_id: call_id.to_owned(),
            cseq: cseq.number,
            via: via.map(str::to_owned),
            device: RegisteredDevice {
                device_id: device_id.clone(),
                contact_addr: peer,
                transport: transport.to_ascii_uppercase(),
                authenticated: self.cfg.shared_password.is_some()
                    || self.cfg.gb35114_verifier.is_some(),
                registered_at: now,
                last_keepalive: now,
                expires_at: now + lifetime,
                catalog: Vec::new(),
            },
        };
        if let Some(old) = self.devices.insert(device_id.clone(), binding)
            && old.call_id != call_id
        {
            self.retire_registration(now, old);
        }
        events.push(Gb28181ServerEvent::DeviceRegistered {
            device_id,
            peer,
            transport: transport.to_ascii_uppercase(),
        });
        Ok(events)
    }

    fn retire_registration(&mut self, now: Instant, old: Registration) {
        // Remember the last accepted sequence through the UDP retransmission
        // interval without retaining an entire catalog or a routable peer.
        if self.retired.len() == MAX_REGISTERED_DEVICES {
            self.retired.pop_front();
        }
        self.retired.push_back(RetiredRegistration {
            expires_at: now + crate::SIP_64_T1,
            device_id: old.device.device_id,
            call_id: old.call_id,
            cseq: old.cseq,
        });
    }

    fn close_device_dialogs(
        &mut self,
        device_id: &GbDeviceId,
        events: &mut Vec<Gb28181ServerEvent>,
    ) {
        let stale_calls: Vec<String> = self
            .dialogs
            .iter()
            .filter(|(_, d)| &d.device_id == device_id)
            .map(|(cid, _)| cid.clone())
            .collect();
        for cid in stale_calls {
            if let Some(dlg) = self.dialogs.remove(&cid) {
                events.push(Gb28181ServerEvent::MediaDialogClosed {
                    call_id: dlg.call_id,
                    device_id: dlg.device_id,
                    channel_id: dlg.channel_id,
                });
            }
        }
    }

    /// Called only for the TCP generation which owns the current route.
    pub fn disconnect_tcp(&mut self, peer: SocketAddr) -> Vec<Gb28181ServerEvent> {
        let devices: Vec<_> = self
            .devices
            .values()
            .map(|r| &r.device)
            .filter(|d| d.contact_addr == peer && d.transport.eq_ignore_ascii_case("TCP"))
            .map(|d| d.device_id.clone())
            .collect();
        let mut events = Vec::new();
        for device_id in devices {
            self.devices.remove(&device_id);
            self.close_device_dialogs(&device_id, &mut events);
            events.push(Gb28181ServerEvent::DeviceUnregistered { device_id });
        }
        events
    }

    fn is_registered_peer(
        &self,
        device_id: &GbDeviceId,
        peer: SocketAddr,
        transport: &str,
    ) -> bool {
        self.device(device_id).is_some_and(|dev| {
            dev.contact_addr == peer && dev.transport.eq_ignore_ascii_case(transport)
        })
    }

    fn handle_manscdp_message(
        &mut self,
        now: Instant,
        peer: SocketAddr,
        transport: &str,
        msg: &SipMessage,
    ) -> SipProtoResult<Vec<Gb28181ServerEvent>> {
        let parsed = ManscdpMessage::parse(&msg.body)?;
        let reject = |status: u16, reason: &str| {
            Ok(vec![Gb28181ServerEvent::Send(OutboundSipMessage {
                peer,
                transport: transport.to_owned(),
                message: reply_to(msg, status, reason),
            })])
        };
        let mut events = Vec::with_capacity(2);
        match parsed {
            ManscdpMessage::KeepaliveNotify { device_id, .. } => {
                let Ok(id) = GbDeviceId::try_new(&device_id) else {
                    return reject(403, "Forbidden");
                };
                if !self.is_registered_peer(&id, peer, transport) {
                    return reject(403, "Forbidden");
                }
                // Never overwrite contact_addr/transport from Keepalive; migration requires re-REGISTER.
                if let Some(registration) = self.devices.get_mut(&id) {
                    let dev = &mut registration.device;
                    dev.last_keepalive = now;
                }
                events.push(Gb28181ServerEvent::Keepalive { device_id: id });
            }
            ManscdpMessage::CatalogResponse {
                sn,
                device_id,
                mut items,
                ..
            } => {
                let Ok(id) = GbDeviceId::try_new(&device_id) else {
                    return reject(403, "Forbidden");
                };
                if !self.is_registered_peer(&id, peer, transport) {
                    return reject(403, "Forbidden");
                }
                items.truncate(MAX_CATALOG_ITEMS);
                if let Some(registration) = self.devices.get_mut(&id) {
                    let dev = &mut registration.device;
                    dev.catalog = items.clone();
                    dev.last_keepalive = now;
                }
                events.push(Gb28181ServerEvent::CatalogUpdated {
                    device_id: id,
                    sn,
                    items,
                });
            }
            ManscdpMessage::DeviceInfoResponse {
                sn,
                device_id,
                manufacturer,
                model,
                firmware,
                ..
            } => {
                let Ok(id) = GbDeviceId::try_new(&device_id) else {
                    return reject(403, "Forbidden");
                };
                if !self.is_registered_peer(&id, peer, transport) {
                    return reject(403, "Forbidden");
                }
                events.push(Gb28181ServerEvent::DeviceInfoUpdated {
                    device_id: id,
                    sn,
                    manufacturer,
                    model,
                    firmware,
                });
            }
            ManscdpMessage::BroadcastResponse {
                sn,
                device_id,
                result,
            } => {
                let Ok(id) = GbDeviceId::try_new(&device_id) else {
                    return reject(403, "Forbidden");
                };
                if !self.is_registered_peer(&id, peer, transport) {
                    return reject(403, "Forbidden");
                }
                events.push(Gb28181ServerEvent::BroadcastAck {
                    device_id: id,
                    sn,
                    result,
                });
            }
            _ => return reject(403, "Forbidden"),
        }
        events.insert(
            0,
            Gb28181ServerEvent::Send(OutboundSipMessage {
                peer,
                transport: transport.to_owned(),
                message: reply_to(msg, 200, "OK"),
            }),
        );
        Ok(events)
    }

    fn handle_bye(
        &mut self,
        peer: SocketAddr,
        transport: &str,
        msg: &SipMessage,
    ) -> SipProtoResult<Vec<Gb28181ServerEvent>> {
        let Some(call_id) = msg.call_id() else {
            return Ok(vec![Gb28181ServerEvent::Send(OutboundSipMessage {
                peer,
                transport: transport.to_owned(),
                message: reply_to(msg, 481, "Call/Transaction Does Not Exist"),
            })]);
        };
        let Some(existing) = self.dialogs.get(call_id) else {
            return Ok(vec![Gb28181ServerEvent::Send(OutboundSipMessage {
                peer,
                transport: transport.to_owned(),
                message: reply_to(msg, 481, "Call/Transaction Does Not Exist"),
            })]);
        };
        let peer_ok =
            existing.peer_addr == peer && existing.transport.eq_ignore_ascii_case(transport);
        let to_tag_ok = msg
            .to_addr()
            .ok()
            .and_then(|a| a.tag)
            .is_some_and(|t| t == existing.from_tag);
        let from_tag_ok = match &existing.to_tag {
            Some(expected) => msg
                .from_addr()
                .ok()
                .and_then(|a| a.tag)
                .is_some_and(|t| t == *expected),
            None => true,
        };
        if !peer_ok || !to_tag_ok || !from_tag_ok {
            return Ok(vec![Gb28181ServerEvent::Send(OutboundSipMessage {
                peer,
                transport: transport.to_owned(),
                message: reply_to(msg, 403, "Forbidden"),
            })]);
        }
        let dialog = self.dialogs.remove(call_id).expect("checked dialog exists");
        Ok(vec![
            Gb28181ServerEvent::Send(OutboundSipMessage {
                peer,
                transport: transport.to_owned(),
                message: reply_to(msg, 200, "OK"),
            }),
            Gb28181ServerEvent::MediaDialogClosed {
                call_id: dialog.call_id,
                device_id: dialog.device_id,
                channel_id: dialog.channel_id,
            },
        ])
    }

    fn handle_response(
        &mut self,
        peer: SocketAddr,
        transport: &str,
        status_code: u16,
        msg: &SipMessage,
    ) -> SipProtoResult<Vec<Gb28181ServerEvent>> {
        let Some(call_id) = msg.call_id() else {
            return Ok(Vec::new());
        };
        let cseq = msg.cseq()?;
        if cseq.method != SipMethod::Invite {
            return Ok(Vec::new());
        }
        if (100..200).contains(&status_code) {
            return Ok(Vec::new());
        }
        let Some(dialog) = self.dialogs.get_mut(call_id) else {
            return Ok(Vec::new());
        };
        let from_tag_matches = msg
            .from_addr()
            .ok()
            .and_then(|a| a.tag)
            .is_some_and(|t| t == dialog.from_tag);
        if dialog.peer_addr != peer
            || !dialog.transport.eq_ignore_ascii_case(transport)
            || !from_tag_matches
        {
            return Err(SipProtoError::AuthFailed {
                reason: "INVITE response peer or tag mismatch",
            });
        }
        if cseq.number != dialog.invite_cseq {
            return Ok(Vec::new());
        }
        if !(200..300).contains(&status_code) {
            if dialog.remote_sdp.is_some() {
                return Ok(Vec::new());
            }
            let closed = self.dialogs.remove(call_id).unwrap();
            return Ok(vec![Gb28181ServerEvent::MediaDialogClosed {
                call_id: closed.call_id,
                device_id: closed.device_id,
                channel_id: closed.channel_id,
            }]);
        }
        let to_addr = msg.to_addr()?;
        let remote_sdp = Gb28181Sdp::parse(&msg.body)?;
        // Validate remote SDP IP matches dialog peer IP and SSRC format is valid 10-digit decimal.
        let remote_ip: std::net::IpAddr =
            remote_sdp
                .connection_ip
                .parse()
                .map_err(|_| SipProtoError::InvalidState {
                    action: "invalid remote SDP c= IP",
                })?;
        if remote_ip != dialog.peer_addr.ip() {
            return Err(SipProtoError::InvalidState {
                action: "remote SDP c= IP does not match registered peer",
            });
        }
        let ssrc = remote_sdp.ssrc_u32()?.unwrap_or(dialog.ssrc);
        let compatible = match dialog.media_transport {
            GbMediaTransport::Udp => remote_sdp.transport == GbMediaTransport::Udp,
            GbMediaTransport::TcpPassive => remote_sdp.transport == GbMediaTransport::TcpActive,
            GbMediaTransport::TcpActive => {
                remote_sdp.transport == GbMediaTransport::TcpPassive && remote_sdp.media_port != 0
            }
        };
        if !compatible {
            return Err(SipProtoError::InvalidState {
                action: "incompatible media transport in INVITE response",
            });
        }
        if let Some(committed) = &dialog.remote_sdp
            && (committed != &remote_sdp || dialog.to_tag != to_addr.tag)
        {
            return Err(SipProtoError::InvalidState {
                action: "INVITE response changed the confirmed session",
            });
        }

        let ack_uri = SipUri::parse(&format!("sip:{}@{}", dialog.channel_id, dialog.peer_addr))?;
        let to_hdr = match &to_addr.tag {
            Some(tag) => format!("<sip:{}@{}>;tag={tag}", dialog.channel_id, self.cfg.domain),
            None => format!("<sip:{}@{}>", dialog.channel_id, self.cfg.domain),
        };
        let ack = SipMessage::request(SipMethod::Ack, ack_uri)
            .with_header(
                "Via",
                format!(
                    "SIP/2.0/{} {}:{};branch=z9hG4bK-ack-{}",
                    dialog.transport,
                    crate::sip_host(&self.cfg.sip_host),
                    self.cfg.sip_port,
                    dialog.invite_cseq
                ),
            )
            .with_header(
                "From",
                format!(
                    "<sip:{}@{}>;tag={}",
                    self.cfg.server_id, self.cfg.domain, dialog.from_tag
                ),
            )
            .with_header("To", to_hdr)
            .with_header("Call-ID", dialog.call_id.clone())
            .with_header("CSeq", format!("{} ACK", dialog.invite_cseq))
            .with_header("Max-Forwards", "70");

        let send_ack = Gb28181ServerEvent::Send(OutboundSipMessage {
            peer: dialog.peer_addr,
            transport: dialog.transport.clone(),
            message: ack,
        });
        if dialog.remote_sdp.is_some() {
            return Ok(vec![send_ack]);
        }
        // All fallible parsing and ACK construction succeeded. Commit once.
        let remote_addr = SocketAddr::new(remote_ip, remote_sdp.media_port);
        dialog.ssrc = ssrc;
        dialog.to_tag = to_addr.tag;
        dialog.remote_sdp = Some(remote_sdp);
        Ok(vec![
            send_ack,
            Gb28181ServerEvent::MediaDialogEstablished {
                call_id: dialog.call_id.clone(),
                device_id: dialog.device_id.clone(),
                channel_id: dialog.channel_id.clone(),
                ssrc,
                remote_addr,
            },
        ])
    }

    fn alloc_sn(&mut self) -> u32 {
        let sn = self.next_sn;
        self.next_sn = self.next_sn.wrapping_add(1).max(1);
        sn
    }

    fn alloc_cseq(&mut self) -> u32 {
        let c = self.next_cseq;
        self.next_cseq = self.next_cseq.wrapping_add(1).max(1);
        c
    }

    fn alloc_live_ssrc(&mut self) -> String {
        let seq = self.next_ssrc_seq;
        self.next_ssrc_seq = (self.next_ssrc_seq + 1) % 10_000;
        let center_tail = &self.cfg.server_id.as_str()[3..8];
        format!("0{center_tail}{seq:04}")
    }

    fn build_manscdp_request(
        &mut self,
        device_id: &GbDeviceId,
        body: &ManscdpMessage,
    ) -> SipProtoResult<OutboundSipMessage> {
        let dev = self
            .device(device_id)
            .ok_or(SipProtoError::UnknownDevice)?
            .clone();
        let cseq = self.alloc_cseq();
        let xml = body.to_xml()?;
        let uri = SipUri::parse(&format!("sip:{}@{}", device_id, dev.contact_addr))?;
        let msg = SipMessage::request(SipMethod::Message, uri)
            .with_header(
                "Via",
                format!(
                    "SIP/2.0/{} {}:{};branch=z9hG4bK-msg-{cseq}",
                    dev.transport,
                    crate::sip_host(&self.cfg.sip_host),
                    self.cfg.sip_port
                ),
            )
            .with_header(
                "From",
                format!(
                    "<sip:{}@{}>;tag=srv-{cseq}",
                    self.cfg.server_id, self.cfg.domain
                ),
            )
            .with_header("To", format!("<sip:{}@{}>", device_id, self.cfg.domain))
            .with_header("Call-ID", format!("msg-{cseq}@{}", self.cfg.sip_host))
            .with_header("CSeq", format!("{cseq} MESSAGE"))
            .with_header("Max-Forwards", "70")
            .with_body("Application/MANSCDP+xml", xml);
        Ok(OutboundSipMessage {
            peer: dev.contact_addr,
            transport: dev.transport.clone(),
            message: msg,
        })
    }

    pub fn build_catalog_query(
        &mut self,
        device_id: &GbDeviceId,
    ) -> SipProtoResult<(u32, OutboundSipMessage)> {
        let sn = self.alloc_sn();
        let body = ManscdpMessage::CatalogQuery {
            sn,
            device_id: device_id.to_string(),
        };
        Ok((sn, self.build_manscdp_request(device_id, &body)?))
    }

    pub fn build_device_info_query(
        &mut self,
        device_id: &GbDeviceId,
    ) -> SipProtoResult<(u32, OutboundSipMessage)> {
        let sn = self.alloc_sn();
        let body = ManscdpMessage::DeviceInfoQuery {
            sn,
            device_id: device_id.to_string(),
        };
        Ok((sn, self.build_manscdp_request(device_id, &body)?))
    }

    pub fn build_ptz_control(
        &mut self,
        device_id: &GbDeviceId,
        channel_id: &GbDeviceId,
        ptz_cmd: GbPtzCommand,
    ) -> SipProtoResult<OutboundSipMessage> {
        let sn = self.alloc_sn();
        let body = ManscdpMessage::DeviceControlPtz {
            sn,
            device_id: channel_id.to_string(),
            ptz_cmd,
        };
        self.build_manscdp_request(device_id, &body)
    }

    pub fn build_broadcast_notify(
        &mut self,
        device_id: &GbDeviceId,
        source_id: &GbDeviceId,
        target_id: &GbDeviceId,
    ) -> SipProtoResult<(u32, OutboundSipMessage)> {
        let sn = self.alloc_sn();
        let body = ManscdpMessage::BroadcastNotify {
            sn,
            source_id: source_id.to_string(),
            target_id: target_id.to_string(),
        };
        Ok((sn, self.build_manscdp_request(device_id, &body)?))
    }

    pub fn start_live_invite(
        &mut self,
        now: Instant,
        device_id: &GbDeviceId,
        channel_id: &GbDeviceId,
        media_ip: &str,
        media_port: u16,
        media_transport: GbMediaTransport,
    ) -> SipProtoResult<(ActiveInviteDialog, OutboundSipMessage)> {
        let dev = self
            .device(device_id)
            .ok_or(SipProtoError::UnknownDevice)?
            .clone();
        let cseq = self.alloc_cseq();
        let ssrc = self.alloc_live_ssrc();
        let call_id = format!("inv-{cseq}-{}@{}", ssrc, self.cfg.sip_host);
        let from_tag = format!("inv-tag-{cseq}");
        let sdp = Gb28181Sdp::new_live(
            self.cfg.server_id.as_str(),
            media_ip,
            media_port,
            media_transport,
            ssrc.clone(),
            false,
        );
        let uri = SipUri::parse(&format!("sip:{}@{}", channel_id, dev.contact_addr))?;
        let msg = SipMessage::request(SipMethod::Invite, uri)
            .with_header(
                "Via",
                format!(
                    "SIP/2.0/{} {}:{};branch=z9hG4bK-inv-{cseq}",
                    dev.transport,
                    crate::sip_host(&self.cfg.sip_host),
                    self.cfg.sip_port
                ),
            )
            .with_header(
                "From",
                format!(
                    "<sip:{}@{}>;tag={from_tag}",
                    self.cfg.server_id, self.cfg.domain
                ),
            )
            .with_header("To", format!("<sip:{}@{}>", channel_id, self.cfg.domain))
            .with_header("Call-ID", call_id.clone())
            .with_header("CSeq", format!("{cseq} INVITE"))
            .with_header(
                "Subject",
                format!("{}:{ssrc},{}:0", channel_id, self.cfg.server_id),
            )
            .with_header(
                "Contact",
                format!(
                    "<sip:{}@{}:{}>",
                    self.cfg.server_id,
                    crate::sip_host(&self.cfg.sip_host),
                    self.cfg.sip_port
                ),
            )
            .with_header("Max-Forwards", "70")
            .with_body("Application/SDP", sdp.try_to_wire_string()?);

        let dialog = ActiveInviteDialog {
            call_id: call_id.clone(),
            device_id: device_id.clone(),
            channel_id: channel_id.clone(),
            peer_addr: dev.contact_addr,
            transport: dev.transport.clone(),
            from_tag,
            to_tag: None,
            invite_cseq: cseq,
            ssrc: sdp.ssrc_u32()?.ok_or(SipProtoError::InvalidState {
                action: "missing local SDP y= SSRC",
            })?,
            media_transport,
            created_at: now,
            remote_sdp: None,
        };
        self.dialogs.insert(call_id, dialog.clone());
        Ok((
            dialog,
            OutboundSipMessage {
                peer: dev.contact_addr,
                transport: dev.transport,
                message: msg,
            },
        ))
    }

    pub fn stop_live_bye(&mut self, call_id: &str) -> SipProtoResult<OutboundSipMessage> {
        let dialog = self
            .dialogs
            .get(call_id)
            .ok_or(SipProtoError::UnknownDialog)?;
        let bye = self.prepare_bye(dialog, dialog.peer_addr, &dialog.transport, self.next_cseq)?;
        self.alloc_cseq();
        self.dialogs.remove(call_id);
        Ok(bye)
    }

    fn prepare_bye(
        &self,
        dialog: &ActiveInviteDialog,
        peer: SocketAddr,
        transport: &str,
        cseq: u32,
    ) -> SipProtoResult<OutboundSipMessage> {
        let uri = SipUri::parse(&format!("sip:{}@{peer}", dialog.channel_id))?;
        let to_hdr = match &dialog.to_tag {
            Some(tag) => format!("<sip:{}@{}>;tag={tag}", dialog.channel_id, self.cfg.domain),
            None => format!("<sip:{}@{}>", dialog.channel_id, self.cfg.domain),
        };
        let msg = SipMessage::request(SipMethod::Bye, uri)
            .with_header(
                "Via",
                format!(
                    "SIP/2.0/{} {}:{};branch=z9hG4bK-bye-{cseq}",
                    transport,
                    crate::sip_host(&self.cfg.sip_host),
                    self.cfg.sip_port
                ),
            )
            .with_header(
                "From",
                format!(
                    "<sip:{}@{}>;tag={}",
                    self.cfg.server_id, self.cfg.domain, dialog.from_tag
                ),
            )
            .with_header("To", to_hdr)
            .with_header("Call-ID", dialog.call_id.clone())
            .with_header("CSeq", format!("{cseq} BYE"))
            .with_header("Max-Forwards", "70");
        Ok(OutboundSipMessage {
            peer,
            transport: transport.to_owned(),
            message: msg,
        })
    }

    pub fn poll_timeouts(&mut self, now: Instant) -> Vec<Gb28181ServerEvent> {
        let timeout = self.cfg.keepalive_timeout;
        let invite_timeout = self.cfg.invite_timeout;
        let expired: Vec<GbDeviceId> = self
            .devices
            .values()
            .map(|r| &r.device)
            .filter(|d| now >= d.expires_at || now.duration_since(d.last_keepalive) >= timeout)
            .map(|d| d.device_id.clone())
            .collect();
        let mut events = Vec::new();
        for id in expired {
            if let Some(old) = self.devices.remove(&id) {
                self.retire_registration(now, old);
            }
            self.close_device_dialogs(&id, &mut events);
            events.push(Gb28181ServerEvent::DeviceExpired { device_id: id });
        }
        let timed_out_invites: Vec<String> = self
            .dialogs
            .iter()
            .filter(|(_, dlg)| {
                dlg.remote_sdp.is_none() && now.duration_since(dlg.created_at) >= invite_timeout
            })
            .map(|(cid, _)| cid.clone())
            .collect();
        for cid in timed_out_invites {
            if let Some(dlg) = self.dialogs.remove(&cid) {
                events.push(Gb28181ServerEvent::MediaDialogClosed {
                    call_id: dlg.call_id,
                    device_id: dlg.device_id,
                    channel_id: dlg.channel_id,
                });
            }
        }
        events
    }
}

fn reply_to(req: &SipMessage, status: u16, reason: &str) -> SipMessage {
    let mut resp = SipMessage::response(status, reason);
    for name in ["Via", "From", "To", "Call-ID", "CSeq"] {
        if let Some(val) = req.header(name) {
            let value = if status >= 200 && name.eq_ignore_ascii_case("to") {
                crate::response_to_header(val, "srv-resp")
            } else {
                val.to_owned()
            };
            resp = resp.with_header(name, value);
        }
    }
    resp
}

pub(crate) fn format_gb_date_at(wall_now: std::time::SystemTime) -> String {
    let dur = wall_now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let sod = total_secs % 86_400;
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    // Howard Hinnant civil_from_days (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}")
}
