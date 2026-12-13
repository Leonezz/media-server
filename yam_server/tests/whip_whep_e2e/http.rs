//! Signaling requests and observable session state.
use client_utils::http::{HttpMethod, HttpRequest};
use tokio::time::{self, Duration};

#[path = "../common/http.rs"]
mod loopback;

pub(super) async fn send_http_request(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &str,
) -> (u16, String, String) {
    send_http_request_with_headers(port, method, path, content_type, &[], body).await
}

pub(super) async fn send_http_request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> (u16, String, String) {
    let method = match method {
        "GET" => HttpMethod::Get,
        "POST" => HttpMethod::Post,
        "PATCH" => HttpMethod::Patch,
        "OPTIONS" => HttpMethod::Options,
        "DELETE" => HttpMethod::Delete,
        _ => panic!("unsupported test method {method}"),
    };
    let mut request = HttpRequest::new(method, path).with_body(body.to_owned());
    if let Some(ct) = content_type {
        request.set_header("Content-Type", ct);
    }
    for &(name, value) in extra_headers {
        request = request.with_header(name, value);
    }
    let (head, body) = loopback::exchange(port, request).await;
    let headers = head
        .headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    (head.status, headers, body)
}

pub(super) fn extract_header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.eq_ignore_ascii_case(name) {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

pub(super) fn extract_resource_id_from_tap(tap: &client_utils::tap::MemoryTap) -> String {
    use client_utils::tap::{TapDir, TapEvent, TapSignalingEvent};
    tap.snapshot()
        .into_iter()
        .find_map(|(_, ev)| match ev {
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(201),
                raw_head,
            }) => {
                let head_str = String::from_utf8_lossy(&raw_head);
                extract_header(&head_str, "location")
                    .and_then(|loc| loc.rsplit('/').next().map(str::to_owned))
            }
            _ => None,
        })
        .expect("201 Created Location header in WireTap")
}

pub(super) async fn wait_for_session(
    port: u16,
    id: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let path = format!("/rest/v1/sessions/{id}");
    time::timeout(Duration::from_secs(4), async {
        loop {
            let (code, _, body) = send_http_request(port, "GET", &path, None, "").await;
            assert_eq!(code, 200, "session {id}");
            let report = serde_json::from_str(&body).unwrap();
            if ready(&report) {
                return report;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("session {id} did not reach expected state"))
}
