use server_utils::auth::{
    StunAuthError, StunAuthFuture, StunAuthRequest, StunCredentialProvider, StunDecision,
    StunSecret,
};
use std::{
    fmt, io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use turn_server_core::{errors::TurnSessionResult, server::TurnServer};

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

pub async fn app_run<F>(stop: F) -> TurnSessionResult<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let required = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("missing {name}")))
    };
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
    let server = TurnServer::new(ipv4, ipv6, account)
        .bind_udp(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5799).into())
        .await?;
    tracing::info!(address=%server.local_addr()?,"TURN listener ready");
    let stop_token = CancellationToken::new();
    let run = server.serve(stop_token.clone());
    tokio::pin!(run);
    tokio::select! {
        result=&mut run=>result,
        _=stop=>{stop_token.cancel();run.await}
    }
}
