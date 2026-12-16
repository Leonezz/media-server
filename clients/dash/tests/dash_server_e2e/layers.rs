use super::*;

#[tokio::test]
async fn e2e_dash_select_layer_during_inflight_segment_does_not_skip_new_layer_init() {
    pull_during_switch("static", "layers/high/", "high").await;
}

#[tokio::test]
async fn e2e_dash_rejected_live_layer_keeps_the_playable_queue() {
    pull_during_switch("dynamic", "http://[/", "low").await;
    pull_during_switch("dynamic", "http://outside.invalid/", "low").await;
}

async fn pull_during_switch(kind: &'static str, candidate: &'static str, expected: &str) {
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let (init_mp4, segs) = build_video_only_dash_segments(&[(5, 30), (5, 30)]);
    let seg_1 = segs[0].clone();
    let seg_2 = segs[1].clone();

    let low_seg_started = Arc::new(Notify::new());
    let release_low_seg = Arc::new(Notify::new());
    let request_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let started_srv = low_seg_started.clone();
    let release_srv = release_low_seg.clone();
    let log_srv = request_log.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let init = init_mp4.clone();
            let s1 = seg_1.clone();
            let s2 = seg_2.clone();
            let started = started_srv.clone();
            let release = release_srv.clone();
            let log = log_srv.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_owned();
                    log.lock().unwrap().push(path.clone());

                    if path == "/manifest.mpd" {
                        let mpd = format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="{kind}" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
  <Period id="0" duration="PT2S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="high" bandwidth="2000000" codecs="avc1.42c01e"><BaseURL>{candidate}</BaseURL></Representation>
      <Representation id="low" bandwidth="500000" codecs="avc1.42c01e"><BaseURL>layers/low/</BaseURL></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#
                        );
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\n\r\n{mpd}",
                            mpd.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if path.ends_with("/init.mp4") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            init.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&init).await;
                    } else if path == "/layers/low/seg_1.m4s" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s1.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s1[..16]).await;
                        started.notify_one();
                        release.notified().await;
                        let _ = sock.write_all(&s1[16..]).await;
                    } else if path.ends_with("/seg_1.m4s") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s1.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s1).await;
                    } else if path.ends_with("/seg_2.m4s") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s2.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s2).await;
                    }
                }
            });
        }
    });

    let url = Url::parse(&format!("http://{addr}/manifest.mpd")).unwrap();
    let cfg = DashClientConfig {
        preferred_layer: Some("low".into()),
        session: SessionOptions::ordered(),
        ..Default::default()
    };
    let (mut sink, mut rx) = frame_channel(64);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);

    let pull_task = tokio::spawn(async move {
        let res = DashClient::<NativeHttp1Backend>::new(cfg)
            .pull(&url, &mut sink, Some(&mut ctrl_rx))
            .await;
        drop(sink);
        res
    });

    low_seg_started.notified().await;
    ctrl_tx
        .send(ClientControl::SelectLayer("high".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    release_low_seg.notify_one();

    let (rep, video_frames) = tokio::time::timeout(Duration::from_secs(4), async {
        let mut video_frames = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video_frames += 1;
                if kind == "dynamic" && video_frames == 10 {
                    ctrl_tx.send(ClientControl::Stop).await.unwrap();
                }
            }
        }
        (pull_task.await.unwrap().unwrap(), video_frames)
    })
    .await
    .unwrap();
    assert_eq!(video_frames, 10);
    assert_eq!(rep.segments_fetched, 2);

    let observed = request_log.lock().unwrap().clone();
    let mut requests = vec![
        "/manifest.mpd",
        "/layers/low/init.mp4",
        "/layers/low/seg_1.m4s",
    ];
    if expected == "high" {
        requests.push("/layers/high/init.mp4");
    }
    let second = format!("/layers/{expected}/seg_2.m4s");
    requests.push(&second);
    assert_eq!(observed, requests);
}
