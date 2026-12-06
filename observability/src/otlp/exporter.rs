use std::time::Duration;

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};
use url::Url;

use super::model::ExportSpan;

pub(super) async fn run_otlp_flusher(
    endpoint: Url,
    service_name: String,
    mut rx: mpsc::Receiver<ExportSpan>,
) {
    let host = endpoint.host_str().unwrap_or("127.0.0.1").to_owned();
    let port = endpoint.port_or_known_default().unwrap_or(4318);
    let path = if endpoint.path().is_empty() {
        "/v1/traces".to_owned()
    } else {
        match endpoint.query() {
            Some(q) => format!("{}?{q}", endpoint.path()),
            None => endpoint.path().to_owned(),
        }
    };

    let mut batch: Vec<ExportSpan> = Vec::with_capacity(64);
    let mut ticker = tokio::time::interval(Duration::from_millis(400));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe_span = rx.recv() => {
                match maybe_span {
                    Some(sp) => {
                        batch.push(sp);
                        if batch.len() >= 64 {
                            let to_send = std::mem::take(&mut batch);
                            let _ = post_otlp_batch(&host, port, &path, &service_name, &to_send).await;
                        }
                    }
                    None => {
                        if !batch.is_empty() {
                            let _ = post_otlp_batch(&host, port, &path, &service_name, &batch).await;
                        }
                        break;
                    }
                }
            }
            _ = ticker.tick() => {
                if !batch.is_empty() {
                    let to_send = std::mem::take(&mut batch);
                    let _ = post_otlp_batch(&host, port, &path, &service_name, &to_send).await;
                }
            }
        }
    }
}

async fn post_otlp_batch(
    host: &str,
    port: u16,
    path: &str,
    service_name: &str,
    spans: &[ExportSpan],
) -> std::io::Result<()> {
    let span_vals: Vec<Value> = spans.iter().map(ExportSpan::to_otlp_json).collect();
    let payload = json!({
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        {
                            "key": "service.name",
                            "value": { "stringValue": service_name }
                        },
                        {
                            "key": "service.version",
                            "value": { "stringValue": env!("CARGO_PKG_VERSION") }
                        },
                        {
                            "key": "telemetry.sdk.language",
                            "value": { "stringValue": "rust" }
                        }
                    ]
                },
                "scopeSpans": [
                    {
                        "scope": {
                            "name": "yams.observability",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "spans": span_vals
                    }
                ]
            }
        ]
    });

    let body = serde_json::to_vec(&payload)?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );

    let connect_fut = TcpStream::connect((host, port));
    let mut stream = tokio::time::timeout(Duration::from_millis(1500), connect_fut)
        .await
        .map_err(std::io::Error::other)??;

    let _ = tokio::time::timeout(Duration::from_millis(1500), async {
        stream.write_all(req.as_bytes()).await?;
        stream.write_all(&body).await?;
        let mut resp_buf = [0u8; 256];
        let _ = stream.read(&mut resp_buf).await;
        Ok::<(), std::io::Error>(())
    })
    .await;

    Ok(())
}
