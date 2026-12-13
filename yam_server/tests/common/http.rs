//! Loopback HTTP exchanges. Use the real framing decoder for chunked monitoring responses.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use client_utils::{
    http::{
        HttpClientBackend, HttpClientConnection, HttpEndpoint, HttpRequest, HttpResponseHead,
        native::NativeHttp1Backend,
    },
    tap::NoopTap,
};

pub async fn exchange(port: u16, request: HttpRequest) -> (HttpResponseHead, String) {
    let endpoint = HttpEndpoint {
        is_tls: false,
        host: "127.0.0.1".to_owned(),
        port,
        host_header: format!("127.0.0.1:{port}"),
        path_and_query: request.target.clone(),
    };
    let limit = Duration::from_secs(5);
    tokio::time::timeout(limit, async {
        let mut connection = NativeHttp1Backend::connect(
            &endpoint,
            &Default::default(),
            limit,
            Arc::new(Mutex::new(NoopTap)),
        )
        .await
        .unwrap();
        let head = connection
            .send_request(
                request
                    .with_header("Host", endpoint.host_header)
                    .with_header("Connection", "close"),
            )
            .await
            .unwrap();
        let body = connection.collect_body(4 * 1024 * 1024).await.unwrap();
        (head, String::from_utf8(body.to_vec()).unwrap())
    })
    .await
    .expect("loopback HTTP exchange timed out")
}
