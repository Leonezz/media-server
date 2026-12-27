//! Sans-I/O GB/T 28181 SIP device/client engine.

use std::{
    collections::VecDeque,
    net::IpAddr,
    time::{Duration, Instant},
};

use sip_formats::{
    CatalogItem, Gb28181Sdp, GbDeviceId, GbMediaTransport, GbPtzCommand, ManscdpMessage,
    SipMessage, SipMethod, SipStartLine, SipUri,
};

use crate::{
    digest::build_digest_authorization,
    errors::{SipProtoError, SipProtoResult},
};

#[derive(Clone)]
pub struct Gb28181DeviceConfig {
    pub device_id: GbDeviceId,
    pub channel_id: GbDeviceId,
    pub password: String,
    pub server_id: GbDeviceId,
    pub server_domain: String,
    /// The configured platform address, or an explicitly trusted separate media gateway.
    pub expected_media_ip: IpAddr,
    pub local_host: String,
    pub local_port: u16,
    pub transport: String,
    pub expires_secs: u32,
    pub keepalive_interval: Duration,
    pub manufacturer: String,
    pub model: String,
}

impl std::fmt::Debug for Gb28181DeviceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gb28181DeviceConfig")
            .field("device_id", &self.device_id)
            .field("channel_id", &self.channel_id)
            .field("password", &"<redacted>")
            .field("server_id", &self.server_id)
            .field("server_domain", &self.server_domain)
            .field("local_host", &self.local_host)
            .field("local_port", &self.local_port)
            .field("transport", &self.transport)
            .field("expires_secs", &self.expires_secs)
            .field("keepalive_interval", &self.keepalive_interval)
            .field("manufacturer", &self.manufacturer)
            .field("model", &self.model)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ActiveDeviceMedia {
    pub call_id: String,
    pub remote_ip: IpAddr,
    pub remote_port: u16,
    pub transport: GbMediaTransport,
    pub ssrc_u32: u32,
    pub ssrc_str: String,
}

#[derive(Debug, Clone)]
pub enum Gb28181DeviceEvent {
    Send(SipMessage),
    Registered,
    PtzReceived(GbPtzCommand),
    /// Server offered `TCP/RTP/AVP` `a=setup:active`; driver must bind a passive TCP listener
    /// and call [`Gb28181DeviceEngine::complete_passive_invite`] with the bound port.
    BindPassiveListener {
        call_id: String,
    },
    StartMedia(ActiveDeviceMedia),
    StopMedia {
        call_id: String,
    },
}

/// RFC 3261 §13.3.1.4 and RFC 6026 §8.7 use 64 times the default T1.
pub const INVITE_ACK_TIMEOUT: Duration = crate::SIP_64_T1;
pub(super) const MAX_RETIRED_INVITES: usize = 64;

// Keep only the transaction identity, never the SDP, listener or media owner.
struct RetiredInvite {
    expires_at: Instant,
    key: [String; 4],
}

fn invite_key(msg: &SipMessage) -> [&str; 4] {
    ["Call-ID", "CSeq", "Via", "From"].map(|name| msg.header(name).unwrap_or_default())
}

struct PendingRegister {
    cseq: u32,
    expires: Option<u32>,
}

/// Only one media dialog can own the device input. Cache its final answer so
/// a retransmitted INVITE cannot bind a second port or restart the sender.
enum DeviceDialog {
    Binding {
        request: SipMessage,
        media: ActiveDeviceMedia,
    },
    Answered {
        reply: SipMessage,
        awaiting_ack: Option<ActiveDeviceMedia>,
    },
}

impl DeviceDialog {
    fn transaction(&self) -> &SipMessage {
        match self {
            Self::Binding { request, .. } => request,
            Self::Answered { reply, .. } => reply,
        }
    }
}

pub struct Gb28181DeviceEngine {
    cfg: Gb28181DeviceConfig,
    cseq: u32,
    sn: u32,
    digest_nc: u32,
    register_auth_attempts: u8,
    register_call_id: String,
    pending_register: Option<PendingRegister>,
    registered: bool,
    dialog: Option<DeviceDialog>,
    retired: VecDeque<RetiredInvite>,
    active_to_tag: String,
}

impl Gb28181DeviceEngine {
    pub fn new(cfg: Gb28181DeviceConfig) -> Self {
        Self {
            // RFC 3261 §10.2.4: one Call-ID across renewals, a new one after restart.
            register_call_id: format!("reg-{:016x}@{}", rand::random::<u64>(), cfg.local_host),
            cfg,
            cseq: 1,
            sn: 1,
            digest_nc: 0,
            register_auth_attempts: 0,
            pending_register: None,
            registered: false,
            dialog: None,
            retired: VecDeque::new(),
            active_to_tag: "dev-tag-1".to_owned(),
        }
    }

    pub fn awaiting_invite_ack(&self) -> bool {
        matches!(
            self.dialog,
            Some(DeviceDialog::Answered {
                awaiting_ack: Some(_),
                ..
            })
        )
    }

    /// The transport owner expires the unconfirmed answer and its listener together.
    pub fn expire_unconfirmed_invite(&mut self, now: Instant) {
        if self.awaiting_invite_ack() {
            self.retire_dialog(now);
        }
    }

    fn retire_dialog(&mut self, now: Instant) -> Option<DeviceDialog> {
        let dialog = self.dialog.take()?;
        // Capacity is reserved when accepting the INVITE. An unrelated new
        // transaction cannot evict an old one that can still be retransmitted.
        debug_assert!(self.retired.len() < MAX_RETIRED_INVITES);
        self.retired.push_back(RetiredInvite {
            expires_at: now + INVITE_ACK_TIMEOUT,
            key: invite_key(dialog.transaction()).map(str::to_owned),
        });
        Some(dialog)
    }

    pub fn is_registered(&self) -> bool {
        self.registered
    }

    fn next_cseq(&mut self) -> u32 {
        let c = self.cseq;
        self.cseq = self.cseq.wrapping_add(1).max(1);
        c
    }

    fn next_sn(&mut self) -> u32 {
        let s = self.sn;
        self.sn = self.sn.wrapping_add(1).max(1);
        s
    }

    pub fn build_register(
        &mut self,
        authorization: Option<String>,
        expires: Option<u32>,
    ) -> SipProtoResult<SipMessage> {
        if authorization.is_none() {
            self.register_auth_attempts = 0;
        }
        let cseq = self.next_cseq();
        let uri = SipUri::parse(&format!(
            "sip:{}@{}",
            self.cfg.server_id, self.cfg.server_domain
        ))?;
        let mut msg = SipMessage::request(SipMethod::Register, uri)
            .with_header(
                "Via",
                format!(
                    "SIP/2.0/{} {}:{};rport;branch=z9hG4bK-reg-{cseq}",
                    self.cfg.transport,
                    crate::sip_host(&self.cfg.local_host),
                    self.cfg.local_port
                ),
            )
            .with_header(
                "From",
                format!(
                    "<sip:{}@{}>;tag=dev-reg-{cseq}",
                    self.cfg.device_id, self.cfg.server_domain
                ),
            )
            .with_header(
                "To",
                format!("<sip:{}@{}>", self.cfg.device_id, self.cfg.server_domain),
            )
            .with_header("Call-ID", self.register_call_id.clone())
            .with_header("CSeq", format!("{cseq} REGISTER"))
            .with_header(
                "Contact",
                format!(
                    "<sip:{}@{}:{}>",
                    self.cfg.device_id,
                    crate::sip_host(&self.cfg.local_host),
                    self.cfg.local_port
                ),
            )
            .with_header(
                "Expires",
                expires.unwrap_or(self.cfg.expires_secs).to_string(),
            )
            .with_header("Max-Forwards", "70");
        if let Some(auth) = authorization {
            msg = msg.with_header("Authorization", auth);
        }
        self.pending_register = Some(PendingRegister { cseq, expires });
        Ok(msg)
    }

    pub fn build_keepalive(&mut self) -> SipProtoResult<SipMessage> {
        let sn = self.next_sn();
        let body = ManscdpMessage::KeepaliveNotify {
            sn,
            device_id: self.cfg.device_id.to_string(),
            status: "OK".to_owned(),
        };
        self.build_manscdp_message(&body)
    }

    pub fn build_bye(
        &mut self,
        now: Instant,
        server: std::net::SocketAddr,
    ) -> SipProtoResult<Option<SipMessage>> {
        if self.dialog.is_none() {
            return Ok(None);
        }
        let uri = SipUri::parse(&format!("sip:{}@{server}", self.cfg.server_id))?;
        let Some(DeviceDialog::Answered { reply, .. }) = self.retire_dialog(now) else {
            return Ok(None);
        };
        let cseq = self.next_cseq();
        let msg = SipMessage::request(SipMethod::Bye, uri)
            .with_header(
                "Via",
                format!(
                    "SIP/2.0/{} {}:{};branch=z9hG4bK-dbye-{cseq}",
                    self.cfg.transport,
                    crate::sip_host(&self.cfg.local_host),
                    self.cfg.local_port
                ),
            )
            .with_header("From", reply.header("To").unwrap_or_default())
            .with_header("To", reply.header("From").unwrap_or_default())
            .with_header("Call-ID", reply.call_id().unwrap_or_default())
            .with_header("CSeq", format!("{cseq} BYE"))
            .with_header("Max-Forwards", "70");
        Ok(Some(msg))
    }

    fn build_manscdp_message(&mut self, body: &ManscdpMessage) -> SipProtoResult<SipMessage> {
        let cseq = self.next_cseq();
        let xml = body.to_xml()?;
        let uri = SipUri::parse(&format!(
            "sip:{}@{}",
            self.cfg.server_id, self.cfg.server_domain
        ))?;
        Ok(SipMessage::request(SipMethod::Message, uri)
            .with_header(
                "Via",
                format!(
                    "SIP/2.0/{} {}:{};rport;branch=z9hG4bK-dm-{cseq}",
                    self.cfg.transport,
                    crate::sip_host(&self.cfg.local_host),
                    self.cfg.local_port
                ),
            )
            .with_header(
                "From",
                format!(
                    "<sip:{}@{}>;tag=dm-{cseq}",
                    self.cfg.device_id, self.cfg.server_domain
                ),
            )
            .with_header(
                "To",
                format!("<sip:{}@{}>", self.cfg.server_id, self.cfg.server_domain),
            )
            .with_header("Call-ID", format!("dm-{cseq}@{}", self.cfg.local_host))
            .with_header("CSeq", format!("{cseq} MESSAGE"))
            .with_header("Max-Forwards", "70")
            .with_body("Application/MANSCDP+xml", xml))
    }

    pub fn handle_message(
        &mut self,
        now: Instant,
        msg: SipMessage,
    ) -> SipProtoResult<Vec<Gb28181DeviceEvent>> {
        match &msg.start_line {
            SipStartLine::Response { status_code, .. } => {
                let cseq = msg.cseq()?;
                if cseq.method == SipMethod::Register {
                    let Some(pending) = self.pending_register.as_ref() else {
                        return Ok(Vec::new());
                    };
                    if msg.call_id() != Some(self.register_call_id.as_str())
                        || cseq.number != pending.cseq
                    {
                        return Ok(Vec::new());
                    }
                    let pending_expires = pending.expires;
                    if *status_code == 401 {
                        let Some(challenge) = msg.www_authenticate()? else {
                            return Err(SipProtoError::AuthFailed {
                                reason: "SIP 401 missing WWW-Authenticate",
                            });
                        };
                        let stale_retry =
                            challenge.stale == Some(true) && self.register_auth_attempts == 1;
                        if self.register_auth_attempts > 0 && !stale_retry {
                            return Err(SipProtoError::AuthFailed {
                                reason: "SIP REGISTER digest credentials rejected",
                            });
                        }
                        self.register_auth_attempts += 1;
                        if challenge.stale == Some(true) {
                            self.digest_nc = 1;
                        } else {
                            self.digest_nc = self.digest_nc.wrapping_add(1).max(1);
                        }
                        let nc = format!("{:08x}", self.digest_nc);
                        let mut cnonce_bytes = [0u8; 8];
                        rand::RngCore::fill_bytes(&mut rand::rng(), &mut cnonce_bytes);
                        let mut cnonce = String::with_capacity(16);
                        for b in cnonce_bytes {
                            use std::fmt::Write;
                            let _ = write!(&mut cnonce, "{b:02x}");
                        }
                        let uri = format!("sip:{}@{}", self.cfg.server_id, self.cfg.server_domain);
                        let auth = build_digest_authorization(
                            &challenge,
                            self.cfg.device_id.as_str(),
                            &self.cfg.password,
                            "REGISTER",
                            &uri,
                            &nc,
                            &cnonce,
                        )?;
                        let reg = self.build_register(Some(auth), pending_expires)?;
                        return Ok(vec![Gb28181DeviceEvent::Send(reg)]);
                    }
                    if (400..700).contains(status_code) {
                        self.pending_register = None;
                        return Err(SipProtoError::AuthFailed {
                            reason: "SIP REGISTER rejected by server",
                        });
                    }
                    if (200..300).contains(status_code) {
                        self.register_auth_attempts = 0;
                        self.pending_register = None;
                        self.registered = pending_expires != Some(0);
                        if self.registered {
                            return Ok(vec![Gb28181DeviceEvent::Registered]);
                        }
                        let mut events = Vec::new();
                        if let Some(dialog) = self.retire_dialog(now)
                            && let Some(call_id) = dialog.transaction().call_id()
                        {
                            events.push(Gb28181DeviceEvent::StopMedia {
                                call_id: call_id.to_owned(),
                            });
                        }
                        return Ok(events);
                    }
                }
                Ok(Vec::new())
            }
            SipStartLine::Request { method, .. } => match method {
                SipMethod::Message => self.handle_inbound_manscdp(&msg),
                SipMethod::Invite => self.handle_inbound_invite(now, &msg),
                SipMethod::Ack => {
                    if let Some(DeviceDialog::Answered {
                        reply,
                        awaiting_ack,
                    }) = &mut self.dialog
                        && msg.call_id() == reply.call_id()
                        && let Ok(ack) = msg.cseq()
                        && ack.method == SipMethod::Ack
                        && ack.number == reply.cseq()?.number
                        && let Some(media) = awaiting_ack.take()
                    {
                        Ok(vec![Gb28181DeviceEvent::StartMedia(media)])
                    } else {
                        Ok(Vec::new())
                    }
                }
                SipMethod::Bye => {
                    let call_id = msg.call_id().unwrap_or_default().to_owned();
                    if self
                        .dialog
                        .as_ref()
                        .and_then(|dialog| dialog.transaction().call_id())
                        != Some(call_id.as_str())
                    {
                        return Ok(vec![Gb28181DeviceEvent::Send(device_reply(
                            &msg,
                            481,
                            "Call/Transaction Does Not Exist",
                            &self.active_to_tag,
                        ))]);
                    }
                    self.retire_dialog(now);
                    Ok(vec![
                        Gb28181DeviceEvent::Send(device_reply(
                            &msg,
                            200,
                            "OK",
                            &self.active_to_tag,
                        )),
                        Gb28181DeviceEvent::StopMedia { call_id },
                    ])
                }
                _ => Ok(vec![Gb28181DeviceEvent::Send(device_reply(
                    &msg,
                    200,
                    "OK",
                    &self.active_to_tag,
                ))]),
            },
        }
    }

    fn handle_inbound_manscdp(
        &mut self,
        msg: &SipMessage,
    ) -> SipProtoResult<Vec<Gb28181DeviceEvent>> {
        let mut events = vec![Gb28181DeviceEvent::Send(device_reply(
            msg,
            200,
            "OK",
            &self.active_to_tag,
        ))];
        let parsed = ManscdpMessage::parse(&msg.body)?;
        match parsed {
            ManscdpMessage::CatalogQuery { sn, .. } => {
                let resp = ManscdpMessage::CatalogResponse {
                    sn,
                    device_id: self.cfg.device_id.to_string(),
                    sum_num: 1,
                    items: vec![CatalogItem {
                        device_id: self.cfg.channel_id.to_string(),
                        name: "YAMS Camera".to_owned(),
                        manufacturer: self.cfg.manufacturer.clone(),
                        model: self.cfg.model.clone(),
                        status: "ON".to_owned(),
                        parental: Some("0".to_owned()),
                        parent_id: Some(self.cfg.device_id.to_string()),
                    }],
                };
                events.push(Gb28181DeviceEvent::Send(self.build_manscdp_message(&resp)?));
            }
            ManscdpMessage::DeviceInfoQuery { sn, .. } => {
                let resp = ManscdpMessage::DeviceInfoResponse {
                    sn,
                    device_id: self.cfg.device_id.to_string(),
                    manufacturer: self.cfg.manufacturer.clone(),
                    model: self.cfg.model.clone(),
                    firmware: "0.1.0".to_owned(),
                    result: "OK".to_owned(),
                };
                events.push(Gb28181DeviceEvent::Send(self.build_manscdp_message(&resp)?));
            }
            ManscdpMessage::DeviceControlPtz { ptz_cmd, .. } => {
                events.push(Gb28181DeviceEvent::PtzReceived(ptz_cmd));
            }
            ManscdpMessage::BroadcastNotify { sn, .. } => {
                let resp = ManscdpMessage::BroadcastResponse {
                    sn,
                    device_id: self.cfg.device_id.to_string(),
                    result: "OK".to_owned(),
                };
                events.push(Gb28181DeviceEvent::Send(self.build_manscdp_message(&resp)?));
            }
            _ => {}
        }
        Ok(events)
    }

    fn handle_inbound_invite(
        &mut self,
        now: Instant,
        msg: &SipMessage,
    ) -> SipProtoResult<Vec<Gb28181DeviceEvent>> {
        while self
            .retired
            .front()
            .is_some_and(|entry| now >= entry.expires_at)
        {
            self.retired.pop_front();
        }
        let key = invite_key(msg);
        if self.retired.iter().any(|entry| entry.key == key) {
            // Absorb delayed INVITEs even after BYE has released the input.
            return Ok(Vec::new());
        }
        if let Some(dialog) = &self.dialog {
            if key == invite_key(dialog.transaction()) {
                return Ok(match dialog {
                    DeviceDialog::Binding { .. } => Vec::new(),
                    DeviceDialog::Answered { reply, .. } => {
                        vec![Gb28181DeviceEvent::Send(reply.clone())]
                    }
                });
            }
            return Ok(vec![Gb28181DeviceEvent::Send(device_reply(
                msg,
                486,
                "Busy Here",
                &self.active_to_tag,
            ))]);
        }
        if self.retired.len() == MAX_RETIRED_INVITES {
            return Ok(vec![Gb28181DeviceEvent::Send(device_reply(
                msg,
                503,
                "Service Unavailable",
                &self.active_to_tag,
            ))]);
        }
        if msg.cseq()?.method != SipMethod::Invite {
            return Ok(vec![Gb28181DeviceEvent::Send(device_reply(
                msg,
                400,
                "Bad Request",
                &self.active_to_tag,
            ))]);
        }
        let offer = Gb28181Sdp::parse(&msg.body)?;
        // Decide before committing a dialog, binding a passive listener or acknowledging the offer.
        let expected = self.cfg.expected_media_ip.to_canonical();
        let remote_ip = offer
            .connection_ip
            .parse::<IpAddr>()
            .map(|ip| ip.to_canonical());
        if remote_ip != Ok(expected)
            || !crate::is_unicast_media_ip(expected)
            || (offer.media_port == 0 && offer.transport != GbMediaTransport::TcpActive)
        {
            return Ok(vec![Gb28181DeviceEvent::Send(device_reply(
                msg,
                488,
                "Not Acceptable Here",
                &self.active_to_tag,
            ))]);
        }
        let ssrc_str = offer
            .ssrc
            .clone()
            .unwrap_or_else(|| "0000000001".to_owned());
        let ssrc_u32 = offer.ssrc_u32()?.unwrap_or(1);
        let call_id = msg.call_id().ok_or(SipProtoError::InvalidState {
            action: "INVITE missing Call-ID",
        })?;
        let answer_transport = match offer.transport {
            GbMediaTransport::TcpPassive => GbMediaTransport::TcpActive,
            GbMediaTransport::TcpActive => GbMediaTransport::TcpPassive,
            GbMediaTransport::Udp => GbMediaTransport::Udp,
        };
        let media = ActiveDeviceMedia {
            call_id: call_id.to_owned(),
            remote_ip: expected,
            remote_port: offer.media_port,
            transport: answer_transport,
            ssrc_u32,
            ssrc_str: ssrc_str.clone(),
        };
        if offer.transport == GbMediaTransport::TcpActive {
            self.dialog = Some(DeviceDialog::Binding {
                request: msg.clone(),
                media,
            });
            return Ok(vec![Gb28181DeviceEvent::BindPassiveListener {
                call_id: call_id.to_owned(),
            }]);
        }
        let answer = Gb28181Sdp::new_live(
            self.cfg.channel_id.as_str(),
            &self.cfg.local_host,
            0,
            answer_transport,
            ssrc_str,
            true,
        );
        let ok = device_reply(msg, 200, "OK", &self.active_to_tag)
            .with_header(
                "Contact",
                format!(
                    "<sip:{}@{}:{}>",
                    self.cfg.channel_id,
                    crate::sip_host(&self.cfg.local_host),
                    self.cfg.local_port
                ),
            )
            .with_body("Application/SDP", answer.try_to_wire_string()?);
        self.dialog = Some(DeviceDialog::Answered {
            reply: ok.clone(),
            awaiting_ack: Some(media),
        });
        Ok(vec![Gb28181DeviceEvent::Send(ok)])
    }

    /// Complete a pending `TcpActive` offer once the device has bound its passive TCP listener.
    pub fn complete_passive_invite(
        &mut self,
        call_id: &str,
        local_media_port: u16,
    ) -> SipProtoResult<SipMessage> {
        let Some(DeviceDialog::Binding { request, media }) = &self.dialog else {
            return Err(SipProtoError::InvalidState {
                action: "no pending TcpActive INVITE",
            });
        };
        if media.call_id != call_id || local_media_port == 0 {
            return Err(SipProtoError::InvalidState {
                action: "invalid passive INVITE completion",
            });
        }
        let ssrc_str = media.ssrc_str.clone();
        let answer = Gb28181Sdp::new_live(
            self.cfg.channel_id.as_str(),
            &self.cfg.local_host,
            local_media_port,
            GbMediaTransport::TcpPassive,
            ssrc_str,
            true,
        );
        let reply = device_reply(request, 200, "OK", &self.active_to_tag)
            .with_header(
                "Contact",
                format!(
                    "<sip:{}@{}:{}>",
                    self.cfg.channel_id,
                    crate::sip_host(&self.cfg.local_host),
                    self.cfg.local_port
                ),
            )
            .with_body("Application/SDP", answer.try_to_wire_string()?);
        self.dialog = Some(DeviceDialog::Answered {
            reply: reply.clone(),
            awaiting_ack: Some(media.clone()),
        });
        Ok(reply)
    }
}

fn device_reply(req: &SipMessage, status: u16, reason: &str, to_tag: &str) -> SipMessage {
    let mut resp = SipMessage::response(status, reason);
    for name in ["Via", "From", "To", "Call-ID", "CSeq"] {
        if let Some(val) = req.header(name) {
            let value =
                if name.eq_ignore_ascii_case("to") && !val.contains(";tag=") && status >= 200 {
                    format!("{val};tag={to_tag}")
                } else {
                    val.to_owned()
                };
            resp = resp.with_header(name, value);
        }
    }
    resp
}
