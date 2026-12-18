use server_utils::auth::{
    StunAuthError, StunAuthFuture, StunAuthRequest, StunCredentialProvider, StunDecision,
    StunSecret,
};
use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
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

pub async fn app_run(shutdown: CancellationToken) -> Result<(), AppError> {
    let username = required("YAM_TURN_USERNAME")?;
    let nonce = uuid::Uuid::new_v4().to_string();
    let material = StunSecret::long_term_from_password(
        &username,
        REALM,
        nonce.clone(),
        &required("YAM_TURN_PASSWORD")?,
    );
    let account = Arc::new(LocalAccount {
        username,
        nonce,
        material,
    });
    let ipv4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    let ipv6 = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0);
    let listener = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5799);
    let server = TurnServer::new(ipv4, ipv6, account)
        .bind_udp(listener.into())
        .await
        .ctx(AppError::Bind, |_| {
            frame!("turn.bind", port = listener.port(), transport = "udp")
        })?;
    let address = server.local_addr().at(AppError::LocalAddress)?;
    tracing::info!(%address, "TURN listener ready");
    server.serve(shutdown).await.at(AppError::Serve)
}
