//! Raw signaling requests and observable session state.
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{self, Duration},
};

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
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);

    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp_bytes = Vec::new();
    stream.read_to_end(&mut resp_bytes).await.unwrap();
    let resp_str = String::from_utf8(resp_bytes).unwrap();
    let (head, resp_body) = resp_str.split_once("\r\n\r\n").unwrap();
    let status_line = head.lines().next().unwrap();
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status_code, head.to_string(), resp_body.to_string())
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
