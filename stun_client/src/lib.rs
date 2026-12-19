use std::{io, net::SocketAddr};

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
    config.validate()?;
    tokio::select! {
        biased;
        signal = stop => signal.ctx(AppError::Signal, |error| frame!("stun.signal").with_reason(error.diagnostic())).map(|()| None),
        result = query(&config) => result.map(Some),
    }
}

async fn query(config: &AppConfig) -> AppResult<SocketAddr> {
    let addrs = tokio::net::lookup_host(&config.server)
        .await
        .ctx(AppError::Resolve, |error| {
            frame!("stun.resolve").with_reason(error.diagnostic())
        })?;
    bind_any(config, addrs).await
}

async fn bind_any(
    config: &AppConfig,
    addrs: impl Iterator<Item = SocketAddr>,
) -> AppResult<SocketAddr> {
    let local_addr = SocketAddr::new(config.local_addr, config.local_port);
    let client = StunClient::new(config.protocol, local_addr);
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
                        transport = <&'static str>::from(config.protocol)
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

    fn config() -> AppConfig {
        AppConfig {
            server: "127.0.0.1:3478".into(),
            protocol: Protocol::Udp,
            local_addr: "127.0.0.1".parse().unwrap(),
            local_port: 0,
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
