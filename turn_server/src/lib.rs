use server_utils::{
    auth::{
        StunAuthError, StunAuthFuture, StunAuthRequest, StunCredentialProvider, StunDecision,
        StunSecret,
    },
    tls::{CertificateSource, ServerTlsConfig, ServerTlsError},
};
use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    path::PathBuf,
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use turn_server_core::server::TurnServer;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, find_source, frame, reason, with_context};

struct LocalAccount {
    username: String,
    nonce: String,
    material: StunSecret,
}
impl fmt::Debug for LocalAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LocalAccount")
    }
}
const REALM: &str = "yams.local";
impl StunCredentialProvider for LocalAccount {
    fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
        Box::pin(async move {
            if request.credential.username.as_ref() == Some(&self.username) {
                Ok(StunDecision::Verify(self.material.clone()))
            } else {
                Err(StunAuthError::challenge(REALM, self.nonce.clone()))
            }
        })
    }
}

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[context]
    #[error("required TURN setting is unavailable")]
    Setting,
    #[error("required TURN setting {0} is empty")]
    EmptySetting(&'static str),
    #[error("invalid TURN setting {0}")]
    InvalidSetting(&'static str),
    #[context(from = ServerTlsError, diagnostic)]
    #[error("invalid TURN TLS configuration")]
    Tls,
    #[context]
    #[error("could not bind TURN listener")]
    Bind,
    #[context]
    #[error("could not read TURN listener address")]
    LocalAddress,
    #[context]
    #[error("TURN listener failed")]
    Serve,
}

impl Diagnostic for AppError {
    fn diagnostic(&self) -> Option<Reason> {
        if let Some(io) = find_source::<std::io::Error>(self) {
            return io.diagnostic();
        }
        Some(match self {
            Self::Setting(_) => reason!("turn.setting"),
            Self::EmptySetting(key) => reason!("turn.empty_setting", key = *key),
            Self::InvalidSetting(key) => reason!("turn.invalid_setting", key = *key),
            Self::Tls(err) => err.diagnostic_or("turn.tls"),
            Self::Bind(_) => reason!("turn.bind"),
            Self::LocalAddress(_) => reason!("turn.local_address"),
            Self::Serve(_) => reason!("turn.serve"),
        })
    }
}

fn required(key: &'static str) -> Result<String, AppError> {
    let value = std::env::var(key).ctx(AppError::Setting, |error| {
        frame!("turn.setting", key).with_reason(match error {
            std::env::VarError::NotPresent => reason!("turn.missing_setting"),
            std::env::VarError::NotUnicode(_) => reason!("turn.invalid_setting"),
        })
    })?;
    if value.is_empty() {
        return Err(AppError::EmptySetting(key));
    }
    Ok(value)
}

fn optional_path(key: &'static str) -> Result<Option<PathBuf>, AppError> {
    match std::env::var_os(key) {
        None => Ok(None),
        Some(v) if v.is_empty() => Err(AppError::EmptySetting(key)),
        Some(v) => Ok(Some(PathBuf::from(v))),
    }
}

fn optional_port() -> Result<u16, AppError> {
    match std::env::var("YAM_TURN_PORT") {
        Err(std::env::VarError::NotPresent) => Ok(5799),
        Err(std::env::VarError::NotUnicode(_)) => Err(AppError::InvalidSetting("YAM_TURN_PORT")),
        Ok(raw) => raw
            .parse::<u16>()
            .map_err(|_| AppError::InvalidSetting("YAM_TURN_PORT")),
    }
}

fn optional_tcp() -> Result<bool, AppError> {
    match std::env::var("YAM_TURN_TRANSPORT") {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(AppError::InvalidSetting("YAM_TURN_TRANSPORT"))
        }
        Ok(raw) if raw.eq_ignore_ascii_case("udp") => Ok(false),
        Ok(raw) if raw.eq_ignore_ascii_case("tcp") => Ok(true),
        Ok(_) => Err(AppError::InvalidSetting("YAM_TURN_TRANSPORT")),
    }
}

pub async fn app_run(shutdown: CancellationToken) -> Result<(), AppError> {
    let username = required("YAM_TURN_USERNAME")?;
    let nonce = uuid::Uuid::new_v4().to_string();
    let material = StunSecret::long_term_from_password(
        &username,
        REALM,
        nonce.clone(),
        &required("YAM_TURN_PASSWORD")?,
    );
    let port = optional_port()?;
    let use_tcp = optional_tcp()?;
    let cert_source = CertificateSource::try_from((
        optional_path("YAM_TURN_TLS_CERT")?,
        optional_path("YAM_TURN_TLS_KEY")?,
    ))
    .map_err(ServerTlsError::CertificatePair)
    .diagnose(AppError::Tls)?;
    let tls_enabled = matches!(cert_source, CertificateSource::Pem(_));

    let account = Arc::new(LocalAccount {
        username,
        nonce,
        material,
    });
    let ipv4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    let ipv6 = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0);
    let listener = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let mut server = TurnServer::new(ipv4, ipv6, account);
    if tls_enabled {
        let acceptor = ServerTlsConfig::new(cert_source)
            .with_alpn(vec![b"stun.turn".to_vec(), b"stun.nat-discovery".to_vec()])
            .with_san_names(vec!["localhost".to_owned()])
            .prepare()
            .await?;
        if use_tcp {
            server = server.with_tls(acceptor);
        } else {
            server = server.with_dtls_resolver(acceptor.resolver().clone());
        }
    }
    let transport = if use_tcp { "tcp" } else { "udp" };
    let bound = if use_tcp {
        server.bind_tcp(listener.into()).await
    } else {
        server.bind_udp(listener.into()).await
    }
    .ctx(AppError::Bind, |_| {
        frame!("turn.bind", port, transport, tls = tls_enabled)
    })?;
    let address = bound.local_addr().at(AppError::LocalAddress)?;
    tracing::info!(%address, transport, tls = tls_enabled, "TURN listener ready");
    bound.serve(shutdown).await.at(AppError::Serve)
}
