use super::*;
use client_utils::{
    http::{HttpClient, HttpClientConnection, HttpMethod},
    sink::frame_channel,
    tap::NoopTap,
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use media_core::MediaFrame;
use media_events::{EventKind, MediaEvent};
use rtmp_client::client::RtmpClient;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, Lines};
use tokio_util::io::StreamReader;

async fn snapshot(port: u16) -> Value {
    let text = request(port, "GET /rest/v1/node").await;
    assert!(text.starts_with("HTTP/1.1 200"));
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(
        head.to_ascii_lowercase()
            .contains("cache-control: no-store")
    );
    serde_json::from_str(body).unwrap()
}

pub(super) async fn assert_moq_listeners(port: u16, media: u16, relay: u16) {
    let node = snapshot(port).await;
    let listeners = node["listeners"].as_array().unwrap();
    assert!(listeners.contains(&json!({"protocol": "moq_udp", "port": media})));
    assert!(listeners.contains(&json!({"protocol": "moq_object_relay_udp", "port": relay})));
    let mut live = watch(port, vec![]).await;
    let initial = timeout(Duration::from_secs(3), live.expect("snapshot"))
        .await
        .unwrap();
    assert_eq!(initial["listeners"], node["listeners"]);
}

// HTTP chunks, TCP reads and SSE records need not share boundaries.
pub(super) struct Watch<R>(Lines<R>);

pub(super) async fn watch(
    port: u16,
    headers: Vec<(String, String)>,
) -> Watch<impl AsyncBufRead + Unpin> {
    let url = url::Url::parse(&format!("http://{LOCAL}:{port}/rest/v1/node/watch")).unwrap();
    let client: HttpClient = HttpClient::new(Default::default(), &url).unwrap();
    let (_, head, connection) = client
        .execute_with_tap(
            &url,
            HttpMethod::Get,
            headers,
            Default::default(),
            Arc::new(std::sync::Mutex::new(NoopTap)),
        )
        .await
        .unwrap();
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-type"), Some("text/event-stream"));
    assert_eq!(head.header("cache-control"), Some("no-store"));
    let chunks = futures::stream::unfold(connection, |mut connection| async move {
        let chunk = connection.next_body_chunk().await.unwrap()?;
        Some((Ok::<_, io::Error>(chunk), connection))
    });
    Watch(StreamReader::new(Box::pin(chunks)).lines())
}

impl<R: AsyncBufRead + Unpin> Watch<R> {
    pub(super) async fn expect_relay(&mut self, revision: &str, phase: &str) -> Value {
        loop {
            let change = self.expect("relay_changed").await;
            assert_eq!(change["job"]["revision"], revision);
            assert!(!change.to_string().contains("sensitive"));
            if change["state"]["phase"] == phase {
                return change;
            }
        }
    }

    pub(super) async fn expect(&mut self, name: &str) -> Value {
        let mut event = None;
        let mut data = None;
        while let Some(line) = self.0.next_line().await.unwrap() {
            if line.is_empty() {
                if event.is_none() && data.is_none() {
                    continue;
                }
                if event.as_deref() == Some("capacity") && name != "capacity" {
                    event = None;
                    data = None;
                    continue;
                }
                assert_eq!(event.as_deref(), Some(name));
                return data.expect("missing SSE JSON");
            }
            let (field, value) = line.split_once(':').unwrap();
            match field {
                "" => {}
                "event" => event = Some(value.trim_start().to_owned()),
                "data" => data = Some(serde_json::from_str(value).unwrap()),
                _ => panic!("unexpected SSE field {field} (node watches have no replay cursor)"),
            }
        }
        panic!("node watch ended before {name}");
    }
}

// Drive the real RTMP connection only for the lifetime of the assertions.
// Dropping its future disconnects the peer without leaving a task behind.
async fn connected<T, U: std::fmt::Debug>(
    session: impl Future<Output = U>,
    check: impl Future<Output = T>,
) -> T {
    tokio::select! {
        result = session => panic!("RTMP session ended early: {result:?}"),
        result = check => result,
    }
}

#[tokio::test]
async fn watch_reconnects_from_current_rtmp_membership_without_telemetry() {
    let mut config = local_config();
    config.rtsp_server.enable = false;
    config.webrtc_server.enable = false;
    config.moq_server.enable = false;
    let (tx, mut inbox) = tokio::sync::mpsc::channel(4);
    let mut dispatch = media_event_dispatch::Dispatch::new();
    let loss = dispatch.register([EventKind::Publication], tx);
    let (sender, reader) = tokio::sync::oneshot::channel();
    let app = Application::start(
        config
            .with_media_events(dispatch.into_reporter())
            .with_state_reader(sender),
        ObservabilityHub::noop(),
    )
    .await
    .unwrap();
    let reader = reader.await.unwrap();
    let port = app.discovery.borrow().http.port;
    let url = format!(
        "rtmp://{LOCAL}:{}/live/camera",
        app.discovery.borrow().rtmp.port
    );
    timeout(Duration::from_secs(8), async {
        let mut first = watch(port, vec![]).await;
        let initial = first.expect("snapshot").await;
        assert_eq!(initial, snapshot(port).await);
        assert_eq!(
            initial["instance_id"],
            reader.server().unwrap().instance_id.to_string()
        );
        assert_eq!(initial["state"], "ready");
        assert_eq!(initial["publications"]["items"], json!([]));
        assert_eq!(initial["relays"], Value::Null);
        first.expect("synced").await;

        let (input, mut frames) = tokio::sync::mpsc::channel(1);
        let (key, mut live) =
            connected(RtmpClient::default().push(&url, &mut frames, None), async {
                let published = first.expect("published").await;
                let key = &published["key"];
                let external = inbox.recv().await.unwrap();
                let MediaEvent::Published { key: local, .. } = external.as_ref() else {
                    panic!("external consumer missed publication");
                };
                assert_eq!(
                    key,
                    &json!({"app":"live","stream":"camera","publication_id":local.id.to_string()})
                );
                assert_eq!(published["publisher"]["kind"], "rtmp");

                let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
                input
                    .try_send(MediaFrame::audio_config(0, asc.into()).unwrap())
                    .unwrap();
                let tracks = first.expect("tracks_changed").await;
                assert_eq!(&tracks["key"], key);
                assert_eq!(tracks["tracks"]["audio"]["codec"], "AAC");

                let (mut sink, _rx) = frame_channel(1);
                let (mut live, revision) = connected(
                    RtmpClient::default().pull_into_sink(&url, &mut sink),
                    async {
                        let joined = first.expect("subscription_count_changed").await;
                        assert_eq!(&joined["key"], key);
                        assert_eq!(joined["count"], 1);
                        drop(first);

                        let mut live =
                            watch(port, vec![("Last-Event-ID".into(), "1".into())]).await;
                        let current = live.expect("snapshot").await;
                        assert_eq!(
                            current["publications"],
                            snapshot(port).await["publications"]
                        );
                        assert_eq!(current["instance_id"], initial["instance_id"]);
                        let items = current["publications"]["items"].as_array().unwrap();
                        assert_eq!(items.len(), 1);
                        assert_eq!(&items[0]["key"], key);
                        assert_eq!(items[0]["tracks"], tracks["tracks"]);
                        assert_eq!(items[0]["subscriptions"], 1);
                        assert_eq!(items[0]["source_revision"], joined["source_revision"]);
                        assert_eq!(
                            current["publications"]["revision"],
                            published["catalog_revision"]
                        );
                        live.expect("synced").await;
                        (live, joined["source_revision"].as_u64().unwrap())
                    },
                )
                .await;

                let left = live.expect("subscription_count_changed").await;
                assert_eq!(&left["key"], key);
                assert_eq!(left["count"], 0);
                assert!(left["source_revision"].as_u64().unwrap() > revision);
                (key.clone(), live)
            })
            .await;
        assert_eq!(live.expect("closing").await["key"], key);
        let ended = live.expect("unpublished").await;
        assert_eq!(ended["key"], key);
        let after = snapshot(port).await;
        assert_eq!(after["publications"]["items"], json!([]));
        assert_eq!(after["publications"]["revision"], ended["catalog_revision"]);
        assert_eq!(loss.pending(), 0);

        app.run_until(async { Ok(()) }).await.unwrap();
        let draining = live.expect("server_changed").await;
        assert_eq!(draining["state"], "draining");
        assert_eq!(
            draining["server_revision"].as_u64().unwrap(),
            initial["server_revision"].as_u64().unwrap() + 1
        );
        assert!(live.0.next_line().await.unwrap().is_none());
        assert_eq!(reader.server().unwrap().state.value, ServerState::Stopped);
    })
    .await
    .expect("node watch did not follow RTMP ownership changes and shutdown");
}

async fn http_only(mode: &str, jobs: Option<&str>) -> Application {
    let config = AppConfig::load_with_env(Default::default(), |key| match key {
        "YAM_ACCESS_MODE" => Some(mode.into()),
        "YAM_ACCESS_STREAMS" if mode == "public-playback" => Some("live/camera".into()),
        "YAM_RELAY_JOBS" => jobs.map(Into::into),
        "YAM_HTTP_PORT" => Some("0".into()),
        "YAM_HTTP_ADDRESS" => Some(LOCAL.into()),
        "YAM_RTMP_ENABLE" | "YAM_RTSP_ENABLE" => Some("false".into()),
        _ => None,
    })
    .unwrap();
    Application::start(config, ObservabilityHub::noop())
        .await
        .unwrap()
}

#[tokio::test]
async fn idle_watch_keeps_alive_and_samples_capacity_with_a_redacted_relay() {
    let job = r#"[{"id":"origin","activation":"on-demand","direction":"pull","app":"live","stream":"cam","url":"rtmp://127.0.0.1:1/live/private-input?token=private-key"}]"#;
    let app = http_only("local-development", Some(job)).await;
    let port = app.discovery.borrow().http.port;
    timeout(Duration::from_secs(12), async {
        // Discovery releases relay workers. Wait for the initial transition
        // so the heartbeat is the first record after synchronization.
        let ready = loop {
            let current = snapshot(port).await;
            let phase = &current["relays"]["items"][0]["state"]["phase"];
            if phase != "pending" {
                assert_eq!(phase, "dormant");
                break current;
            }
        };
        let mut live = watch(port, vec![]).await;
        let initial = live.expect("snapshot").await;
        assert_eq!(initial["relays"], ready["relays"]);
        assert_eq!(initial["relays"]["items"][0]["job"]["id"], "origin");
        assert!(!initial.to_string().contains("private-"));
        live.expect("synced").await;

        // Keep real socket I/O on a running clock. Fast-forward only the idle periods.
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(2100)).await;
        tokio::time::resume();
        assert!(live.0.next_line().await.unwrap().unwrap().starts_with(':'));
        assert_eq!(live.0.next_line().await.unwrap().as_deref(), Some(""));
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::resume();
        assert_eq!(live.expect("capacity").await, initial["capacity"]);
        app.run_until(async { Ok(()) }).await.unwrap();
        assert_eq!(live.expect("server_changed").await["state"], "draining");
        assert!(live.0.next_line().await.unwrap().is_none());
    })
    .await
    .expect("idle node watch stopped making progress");
}

#[tokio::test]
async fn public_viewers_cannot_read_or_watch_the_node_even_on_loopback() {
    let app = http_only("public-playback", None).await;
    let port = app.discovery.borrow().http.port;
    for path in ["GET /rest/v1/node", "GET /rest/v1/node/watch"] {
        let response = request(port, path).await;
        assert!(response.starts_with("HTTP/1.1 403"));
        assert!(!response.contains("instance_id"));
    }
    app.run_until(async { Ok(()) }).await.unwrap();
}
