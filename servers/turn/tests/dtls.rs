//! Keep the DTLS bind regression isolated from concurrent TURN allocations.

#[path = "../../utils/tests/support/rsa_fixture.rs"]
mod rsa_fixture;

use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
};

use server_utils::auth::SharedStunProvider;
use turn_server::{errors::TurnSessionError, server::TurnServer};

#[tokio::test]
async fn bind_udp_rejects_rsa_dtls_key_upfront_and_accepts_ecdsa() {
    use server_utils::tls::{CertificateSource, ServerTlsConfig, ServerTlsError};
    let rsa = rsa_fixture::RsaFixture::new();
    let rsa_acceptor = ServerTlsConfig::new(
        CertificateSource::try_from((Some(rsa.cert.clone()), Some(rsa.key.clone()))).unwrap(),
    )
    .prepare()
    .await
    .unwrap();
    drop(rsa);

    let auth: SharedStunProvider = Arc::new(server_utils::auth::OpenBinding);
    let mk = || {
        TurnServer::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0),
            auth.clone(),
        )
    };
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

    let err_resolver = mk()
        .with_dtls_resolver(rsa_acceptor.resolver().clone())
        .bind_udp(addr)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err_resolver,
        TurnSessionError::Dtls(src)
            if yams_diagnostics::find_source::<ServerTlsError>(&src)
                .is_some_and(|e| matches!(e, ServerTlsError::UnsupportedDtlsKey))
    ));
    let rsa_cert = rsa_acceptor.resolver().current_dtls_certificate().unwrap();
    let err_direct = mk().with_dtls(rsa_cert).bind_udp(addr).await.err().unwrap();
    assert!(matches!(
        err_direct,
        TurnSessionError::Dtls(src)
            if yams_diagnostics::find_source::<ServerTlsError>(&src)
                .is_some_and(|e| matches!(e, ServerTlsError::UnsupportedDtlsKey))
    ));

    let ec_acceptor = ServerTlsConfig::new(CertificateSource::Ephemeral)
        .prepare()
        .await
        .unwrap();
    assert!(
        mk().with_dtls_resolver(ec_acceptor.resolver().clone())
            .bind_udp(addr)
            .await
            .is_ok()
    );
}
