use std::{
    io::{self, Read as _},
    net::SocketAddr,
    path::Path,
    sync::Arc,
};

use client_utils::tls::ClientTlsConfig;
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, pem::PemObject};
use stun_client_core::client::StunClient;
use stun_formats::{
    attributes::rfc8489::{ErrorCode, MappedAddress, XorMappedAddress},
    builder::Signing,
    header::{MessageClass, TransactionId},
    message::Message,
    methods::StunMethod,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{
    config::AppConfig,
    errors::{AppError, AppResult},
};

pub mod config;
pub mod errors;

/// A user stop has no mapped address. A completed binding must have one.
pub async fn app_run(
    config: AppConfig,
    stop: impl Future<Output = io::Result<()>>,
) -> AppResult<Option<SocketAddr>> {
    let target = config.validated_target()?;
    tokio::select! {
        biased;
        signal = stop => signal.ctx(AppError::Signal, |error| frame!("stun.signal").with_reason(error.diagnostic())).map(|()| None),
        result = query(&config, target) => result.map(Some),
    }
}

const MAX_CA_PEM_BYTES: u64 = 1024 * 1024;

const DEFAULT_STUN_PORT: u16 = 3478;
const DEFAULT_STUNS_PORT: u16 = 5349;

struct Target {
    host: String,
    port: u16,
    tls: bool,
}

fn parse_target(raw: &str, force_tls: bool) -> AppResult<Target> {
    let trimmed = raw.trim();
    let (scheme_tls, body) = match trimmed.split_once(':') {
        Some((s, b)) if s.eq_ignore_ascii_case("stuns") => (true, b),
        Some((s, b)) if s.eq_ignore_ascii_case("stun") => (false, b),
        _ => (false, trimmed),
    };
    let tls = force_tls || scheme_tls;
    let authority = body.split_once('?').map_or(body, |(host, _)| host);
    let authority = authority.strip_prefix("//").unwrap_or(authority);
    let (host, explicit_port) = if let Some(rest) = authority.strip_prefix('[') {
        let (ip, suffix) = rest.split_once(']').ok_or(AppError::InvalidServer)?;
        ip.parse::<std::net::Ipv6Addr>()
            .map_err(|_| AppError::InvalidServer)?;
        let port = match suffix {
            "" => None,
            suffix => Some(suffix.strip_prefix(':').ok_or(AppError::InvalidServer)?),
        };
        (ip, port)
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)));
        if host.is_empty()
            || host.contains(['[', ']', '/', '#', '@'])
            || host.contains(char::is_whitespace)
        {
            return Err(AppError::InvalidServer);
        }
        (host, port)
    };
    let port = match explicit_port {
        None if tls => DEFAULT_STUNS_PORT,
        None => DEFAULT_STUN_PORT,
        Some(value) if value.bytes().all(|b| b.is_ascii_digit()) => value
            .parse::<std::num::NonZeroU16>()
            .map_err(|_| AppError::InvalidServer)?
            .get(),
        Some(_) => return Err(AppError::InvalidServer),
    };
    Ok(Target {
        host: host.to_owned(),
        port,
        tls,
    })
}

fn load_ca_roots(path: &Path) -> AppResult<Arc<RootCertStore>> {
    let file = std::fs::File::open(path).ctx(AppError::Certificate, |e| {
        frame!("stun.ca_open").with_reason(e.diagnostic())
    })?;
    let mut buf = Vec::new();
    file.take(MAX_CA_PEM_BYTES + 1)
        .read_to_end(&mut buf)
        .ctx(AppError::Certificate, |e| {
            frame!("stun.ca_read").with_reason(e.diagnostic())
        })?;
    if buf.len() as u64 > MAX_CA_PEM_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "CA file too large",
        ))
        .at(AppError::Certificate);
    }
    let mut roots = (*client_utils::tls::system_root_store_or_empty()).clone();
    let mut added = 0usize;
    for (index, item) in CertificateDer::pem_slice_iter(&buf).enumerate() {
        let cert = item.ctx(AppError::Certificate, |_| {
            frame!("stun.ca_parse", entry = index + 1)
        })?;
        roots.add(cert).ctx(AppError::Certificate, |_| {
            frame!("stun.ca_add", entry = index + 1)
        })?;
        added += 1;
    }
    if added == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "CA certificate file contained no PEM certificates",
        ))
        .at(AppError::Certificate);
    }
    Ok(Arc::new(roots))
}

fn build_tls_config(config: &AppConfig) -> AppResult<ClientTlsConfig> {
    if config.insecure {
        Ok(ClientTlsConfig::insecure())
    } else if let Some(path) = config.ca_cert.as_deref() {
        Ok(ClientTlsConfig::with_roots(load_ca_roots(path)?))
    } else {
        Ok(ClientTlsConfig::default())
    }
}

async fn query(config: &AppConfig, target: Target) -> AppResult<SocketAddr> {
    let addrs = tokio::net::lookup_host((target.host.as_str(), target.port))
        .await
        .ctx(AppError::Resolve, |error| {
            frame!("stun.resolve").with_reason(error.diagnostic())
        })?;
    let tls = if target.tls {
        let name = config
            .server_name
            .clone()
            .unwrap_or_else(|| target.host.clone());
        Some((name, build_tls_config(config)?))
    } else {
        None
    };
    bind_any_with_tls(config, addrs, tls).await
}

#[cfg(test)]
async fn bind_any(
    config: &AppConfig,
    addrs: impl Iterator<Item = SocketAddr>,
) -> AppResult<SocketAddr> {
    bind_any_with_tls(config, addrs, None).await
}

async fn bind_any_with_tls(
    config: &AppConfig,
    addrs: impl Iterator<Item = SocketAddr>,
    tls: Option<(String, ClientTlsConfig)>,
) -> AppResult<SocketAddr> {
    let local_addr = SocketAddr::new(config.local_addr, config.local_port);
    let mut client = StunClient::new(config.protocol, local_addr);
    let tls_enabled = tls.is_some();
    if let Some((server_name, tls_cfg)) = tls {
        client = client.with_tls(server_name, tls_cfg);
    }
    let request = Message::request(StunMethod::BINDING, TransactionId::new_random())
        .finish(Signing::fingerprint())
        .at(AppError::BuildRequest)?;

    let mut addresses = addrs.enumerate().peekable();
    while let Some((index, remote)) = addresses.next() {
        let attempt = index + 1;
        match client.request(remote, request.clone()).await {
            Ok(done) => {
                let mapped = mapped_address(&done.response)?;
                tracing::info!(
                    attempt,
                    rtt_ms = done.rtt.map(|d| d.as_secs_f64() * 1000.0),
                    "STUN binding completed"
                );
                return Ok(mapped);
            }
            Err(error) if addresses.peek().is_some() => {
                log_failure!(
                    DEBUG,
                    "stun.retry",
                    &error,
                    error.diagnostic_or("stun.request"),
                    "STUN binding failed, trying the next address",
                    attempt = attempt,
                    ipv6 = remote.is_ipv6()
                );
            }
            Err(error) => {
                return Err(error).ctx(AppError::Request, |cause| {
                    frame!(
                        "stun.bind",
                        attempts = attempt,
                        ipv6 = remote.is_ipv6(),
                        transport = <&'static str>::from(config.protocol),
                        tls = tls_enabled
                    )
                    .with_reason(cause.diagnostic())
                });
            }
        }
    }
    Err(AppError::NoAddresses)
}

fn mapped_address(response: &Message) -> AppResult<SocketAddr> {
    match response.message_class() {
        MessageClass::SuccessResponse => {
            let xor = response.get_attr::<XorMappedAddress>();
            match xor {
                Some(Ok(mapped)) => Ok(mapped.0),
                Some(Err(error)) => {
                    // Preserve the legacy fallback only when it actually decodes.
                    if let Some(Ok(mapped)) = response.get_attr::<MappedAddress>() {
                        tracing::debug!("Using MAPPED-ADDRESS after an invalid XOR-MAPPED-ADDRESS");
                        return Ok(mapped.0);
                    }
                    Err(error).ctx(AppError::Attribute, |e| {
                        frame!("stun.xor_mapped_address").with_reason(e.diagnostic())
                    })
                }
                None => response
                    .get_attr::<MappedAddress>()
                    .ok_or(AppError::MissingMapping)?
                    .ctx(AppError::Attribute, |e| {
                        frame!("stun.mapped_address").with_reason(e.diagnostic())
                    })
                    .map(|mapped| mapped.0),
            }
        }
        MessageClass::ErrorResponse => {
            let error = response
                .get_attr::<ErrorCode>()
                .ok_or(AppError::MissingCode)?
                .ctx(AppError::Attribute, |e| {
                    frame!("stun.error_code").with_reason(e.diagnostic())
                })?;
            Err(AppError::Rejected(error.code))
        }
        _ => Err(AppError::UnexpectedResponse),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use utils::net::protocol::Protocol;

    #[test]
    fn defaults_apply_only_when_stun_port_is_omitted() {
        for bad in [
            "stun:host:",
            "stun:host:0",
            "host:65536",
            "host:+10",
            "stuns:[::1]:x",
            "stun:[::1]:",
            "[::1]extra",
            "[::1",
            "name:abc",
            "::1",
            "stun::3478",
        ] {
            assert!(
                matches!(parse_target(bad, false), Err(AppError::InvalidServer)),
                "{bad}"
            );
        }
        for (raw, host, port, tls) in [
            ("stun:host", "host", 3478, false),
            ("stuns://[::1]?transport=tcp", "::1", 5349, true),
            ("[::1]:3479", "::1", 3479, false),
            ("localhost:3478", "localhost", 3478, false),
        ] {
            let parsed = parse_target(raw, false).unwrap();
            assert_eq!(
                (parsed.host.as_str(), parsed.port, parsed.tls),
                (host, port, tls)
            );
        }
    }

    fn config() -> AppConfig {
        AppConfig {
            server: "127.0.0.1:3478".into(),
            protocol: Protocol::Udp,
            local_addr: "127.0.0.1".parse().unwrap(),
            local_port: 0,
            tls: false,
            ca_cert: None,
            insecure: false,
            server_name: None,
        }
    }

    #[tokio::test]
    async fn user_stop_empty_resolution_and_transport_exhaustion_are_distinct() {
        let cfg = config();
        assert!(
            app_run(cfg.clone(), async { Ok(()) })
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            bind_any(&cfg, std::iter::empty()).await,
            Err(AppError::NoAddresses)
        ));
        let occupied = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg = AppConfig {
            local_port: occupied.local_addr().unwrap().port(),
            ..cfg
        };
        let addresses = [
            "127.0.0.1:1".parse().unwrap(),
            "127.0.0.1:2".parse().unwrap(),
        ];
        let error = bind_any(&cfg, addresses.into_iter()).await.unwrap_err();
        assert!(matches!(error, AppError::Request(_)));
        let source = yams_diagnostics::find_source::<io::Error>(&error).unwrap();
        assert_eq!(source.kind(), io::ErrorKind::AddrInUse);
        let message = error.public_message();
        assert!(message.contains("attempts=2"));
        assert!(message.contains("io.address_in_use"));
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.frames()[0].operation(), "stun.bind");
        assert_eq!(report.frames()[1].operation(), "stun.udp.bind");
        assert!(
            report.frames()[1]
                .location()
                .file()
                .ends_with("clients/stun/src/client.rs")
        );
    }

    #[test]
    fn peer_text_never_becomes_a_public_error_and_success_needs_a_mapping() {
        let request = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
            .unwrap();
        let rejected = Message::error_response(&request)
            .attr(&ErrorCode::with_reason(403, "PRIVATE_RESPONSE"))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap();
        let error = mapped_address(&rejected).unwrap_err();
        assert!(matches!(error, AppError::Rejected(403)));
        assert!(!error.public_message().contains("PRIVATE_"));
        let response = Message::success_response(&request)
            .finish(Signing::fingerprint())
            .unwrap();
        assert!(matches!(
            mapped_address(&response),
            Err(AppError::MissingMapping)
        ));
        let addr = "127.0.0.1:3444".parse().unwrap();
        let response = Message::success_response(&request)
            .attr(&MappedAddress(addr))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap();
        assert_eq!(mapped_address(&response).unwrap(), addr);
    }
}
