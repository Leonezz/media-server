pub mod accumulator;
pub mod capture;
pub mod errors;

pub use capture::{LiveCaptureHandle, LiveProtocol, LiveStatus};
pub use errors::{LiveCaptureError, LiveCaptureResult};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use analyzer_core::{AnalysisSession, ExportRange, demo, export_sample_bytes};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn test_live_httpflv_pull_tap_and_doctor_snapshot() {
        let demo_sess =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        // Extract clean frames 0..=9 (prior to intentional corrupted tag #11) for live pull verification.
        let flv_bytes = export_sample_bytes(
            &demo_sess,
            ExportRange {
                start_frame: 0,
                end_frame: 9,
                snap_to_gop_idr: false,
            },
        )
        .unwrap();

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = std_listener.local_addr().unwrap().port();
        std_listener.set_nonblocking(true).unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let flv_clone = flv_bytes.clone();
        std::thread::spawn(move || {
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut req_buf = [0u8; 512];
                    let _ = sock.read(&mut req_buf).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        flv_clone.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&flv_clone).await;
                    let _ = sock.shutdown().await;
                }
            });
        });

        let url = format!("http://127.0.0.1:{port}/live.flv");
        let handle = LiveCaptureHandle::start(url).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if handle.status().is_terminal() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let status = handle.status();
        let session = handle.snapshot();
        assert!(
            session.summary.frame_count >= 5,
            "expected live capture frames >= 5, got {} (status={:?}, packets={}, signaling={})",
            session.summary.frame_count,
            status,
            session.packets.len(),
            session.signaling.len(),
        );
        assert!(
            !session.packets.is_empty(),
            "expected WireTap FLV tag packets captured"
        );
        assert!(
            !session.signaling.is_empty(),
            "expected HTTP/TCP signaling events captured"
        );
        assert!(
            matches!(status, LiveStatus::Stopped { .. }),
            "expected clean EOF termination, got {status:?}"
        );
    }
}
