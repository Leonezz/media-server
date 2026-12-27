//! The metrics recorder is process-global and cannot be reset. Keep the
//! conflicting installation in its own integration-test executable.
use std::{sync::Arc, time::Duration};

use http_server::server::HttpServer;
use observability::{ObservabilityError, ObservabilityHub, TelemetryRuntime};
use server_utils::auth::AdmissionService;
use stream_center::stream_center::StreamCenter;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn disabled_metrics_and_a_conflicting_recorder_have_distinct_http_outcomes() {
    let center = StreamCenter::new();
    let serve = async |hub: ObservabilityHub, code: u16| {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = HttpServer::try_new(
            listener,
            center.handle(),
            None,
            AdmissionService::local_development(),
        )
        .unwrap()
        .with_observability(hub);
        let stop = CancellationToken::new();
        let worker = tokio::spawn(server.run_until(stop.clone()));
        for _ in 0..2 {
            let mut socket = TcpStream::connect(addr).await.unwrap();
            socket
                .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut reply = String::new();
            socket.read_to_string(&mut reply).await.unwrap();
            assert!(reply.starts_with(&format!("HTTP/1.1 {code} ")), "{reply}");
            assert!(!reply.contains("recorder_conflict"));
        }
        stop.cancel();
        worker.await.unwrap().unwrap();
    };
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    tokio::time::timeout(Duration::from_secs(5), async {
        serve(ObservabilityHub::noop(), 404).await;
        // Neither the inactive hub nor the GET handler installed a recorder.
        metrics::set_global_recorder(metrics::NoopRecorder).unwrap();
        let hub = ObservabilityHub::with_defaults();
        let other = ObservabilityHub::with_defaults();
        let _one = TelemetryRuntime::start(&hub);
        let _two = TelemetryRuntime::start(&other);
        let failure = hub.render_prometheus().unwrap_err();
        assert!(matches!(
            failure.as_ref(),
            ObservabilityError::RecorderInstall(_)
        ));
        assert!(Arc::ptr_eq(
            &failure,
            &other.render_prometheus().unwrap_err()
        ));
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(failure.as_ref()).code(),
            "metrics.recorder_conflict"
        );
        serve(hub, 503).await;
    })
    .await
    .unwrap();
    assert_eq!(
        logs.contents()
            .matches("Process metrics unavailable")
            .count(),
        1
    );
}
