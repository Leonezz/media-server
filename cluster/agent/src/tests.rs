use super::*;
use cluster_types::{Protocol, node::ServerInfo};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

fn info() -> Value {
    json!({
        "rtmp":{"enabled":true, "port":1935},
        "http":{"enabled":true, "port":8000},
        "http_media":{"playback":["httpflv","hls"], "publish":["whip"]}
    })
}

fn snapshot(id: Uuid) -> Value {
    json!({
        "instance_id": id, "state":"ready", "server_revision":1,
        "listeners":[{"protocol":"http","port":8000},{"protocol":"rtmp","port":1935}],
        "publications":{"revision":0,"items":[]}
    })
}

fn key(generation: u128) -> Value {
    json!({"app":"live","stream":"camera","publication_id":Uuid::from_u128(generation)})
}

fn tracks(sample: Option<u64>) -> Value {
    json!({"audio":{"state":"present", "codec":"AAC", "revision":7},
        "video":{"state":"unknown"},"audio_sample":sample})
}

fn event(name: &str, value: Value) -> Event {
    Event::decode(name, &serde_json::to_vec(&value).unwrap())
        .unwrap()
        .unwrap()
}

#[test]
fn endpoints_and_diagnostics_do_not_forward_config_secrets() {
    for raw in [
        "http://user:PRIVATE@localhost",
        "http://localhost/?PRIVATE",
        "https://localhost/PRIVATE",
        "https://localhost#PRIVATE",
        "file:///PRIVATE",
        "http://localhost:0",
    ] {
        let Err(error) = Agent::try_new("http://localhost", raw) else {
            panic!("invalid endpoint accepted")
        };
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
    }
    let mut changed = info();
    changed["rtmp"]["port"] = json!(1936);
    let changed = serde_json::from_value::<ServerInfo>(changed).unwrap();
    let data = serde_json::from_value(snapshot(Uuid::from_u128(3))).unwrap();
    assert!(matches!(
        View::try_new(&changed, data),
        Err(AgentError::State)
    ));
}

#[test]
fn replacement_resets_readiness_and_rejects_late_changes_across_generations() {
    let info = serde_json::from_value(info()).unwrap();
    let data = serde_json::from_value(snapshot(Uuid::from_u128(3))).unwrap();
    let mut view = View::try_new(&info, data).unwrap();
    let apply_tracks = |generation, revision, sample| {
        event(
            Event::TRACKS_CHANGED,
            json!({"source_revision":revision,"key":key(generation),"tracks":tracks(sample)}),
        )
    };
    for generation in 1..=2 {
        let revision = (generation - 1) * 3;
        assert!(
            view.apply(event(
                Event::PUBLISHED,
                json!({
                    "catalog_revision":revision + 1,"key":key(generation),"tracks":tracks(None)
                })
            ))
            .unwrap()
        );
        assert!(view.apply(apply_tracks(generation, 1, Some(7))).unwrap());
        assert!(!view.apply(apply_tracks(generation, 1, None)).unwrap());
        assert!(!view.apply(apply_tracks(generation - 1, 99, None)).unwrap());
        let NodeReport::Ready { streams, .. } = view.report() else {
            panic!()
        };
        assert_eq!(
            streams[0].publication_id,
            Uuid::from_u128(generation).into()
        );
        assert!(streams[0].ready);
        assert!(view.apply(apply_tracks(generation, 2, Some(6))).unwrap());
        assert!(view.apply(apply_tracks(generation, 3, Some(7))).unwrap());
        assert!(
            view.apply(event(
                Event::CLOSING,
                json!({"catalog_revision":revision + 2,"key":key(generation)})
            ))
            .unwrap()
        );
        assert!(!view.apply(apply_tracks(generation, 4, Some(7))).unwrap());
        let NodeReport::Ready { streams, .. } = view.report() else {
            panic!()
        };
        assert!(!streams[0].ready);
        assert!(
            view.apply(event(
                Event::UNPUBLISHED,
                json!({"catalog_revision":revision + 3,"key":key(generation)})
            ))
            .unwrap()
        );
        let NodeReport::Ready { streams, .. } = view.report() else {
            panic!()
        };
        assert!(streams.is_empty());
    }
}

async fn request(listener: &TcpListener, target: &str) -> (TcpStream, Vec<u8>) {
    let mut reader = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line, format!("{target} HTTP/1.1\r\n"));
    let mut len = 0;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await.unwrap();
    (reader.into_inner(), body)
}

async fn open_watch(listener: &TcpListener, instance: Uuid) -> TcpStream {
    let (mut discovery, _) = request(listener, "GET /rest/v1/server-info").await;
    let body = info().to_string();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    discovery.write_all(reply.as_bytes()).await.unwrap();
    let (mut feed, _) = request(listener, "GET /rest/v1/node/watch").await;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
         event: snapshot\ndata: {}\n\n",
        snapshot(instance)
    );
    feed.write_all(response.as_bytes()).await.unwrap();
    feed
}

async fn report(scheduler: &TcpListener, instance: Uuid, status: &str) -> NodeReport {
    let (mut socket, body) = request(scheduler, &format!("PUT /v1/nodes/{instance}")).await;
    socket
        .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn synchronizes_live_updates_withdraws_on_eof_and_rediscovers_after_restart() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scheduler = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = |s: &TcpListener| format!("http://{}", s.local_addr().unwrap());
    let agent = Agent::try_new(&origin(&server), &origin(&scheduler)).unwrap();
    let stop = CancellationToken::new();
    let drive = async {
        let first = Uuid::from_u128(1);
        let mut feed = open_watch(&server, first).await;
        let publication = json!({"catalog_revision":1,"key":key(3),"tracks":tracks(None)});
        feed.write_all(
            format!("event: published\ndata: {publication}\n\nevent: synced\ndata: {{}}\n\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let NodeReport::Ready {
            protocols,
            http_media,
            streams,
        } = report(&scheduler, first, "503 Unavailable").await
        else {
            panic!()
        };
        assert_eq!(protocols.rtmp.port(), Some(1935));
        assert_eq!(protocols.http.port(), Some(8000));
        assert_eq!(http_media.playback, vec![Protocol::HttpFlv]);
        assert!(!streams[0].ready);
        // A temporary scheduler failure must not tear down the local watch.
        let change = json!({"source_revision":1,"key":key(3),"tracks":tracks(Some(7))});
        feed.write_all(format!("event: tracks_changed\ndata: {change}\n\n").as_bytes())
            .await
            .unwrap();
        let NodeReport::Ready { streams, .. } = report(&scheduler, first, "204 No Content").await
        else {
            panic!()
        };
        assert!(streams[0].ready);
        drop(feed);
        assert_eq!(
            report(&scheduler, first, "204 No Content").await,
            NodeReport::Unavailable {}
        );

        let second = Uuid::from_u128(2);
        let mut feed = open_watch(&server, second).await;
        feed.write_all(b"event: synced\ndata: {}\n\n")
            .await
            .unwrap();
        let NodeReport::Ready { streams, .. } = report(&scheduler, second, "204 No Content").await
        else {
            panic!()
        };
        assert!(streams.is_empty());
        stop.cancel();
        assert_eq!(
            report(&scheduler, second, "204 No Content").await,
            NodeReport::Unavailable {}
        );
    };
    timeout(Duration::from_secs(8), async {
        tokio::join!(agent.run(stop.clone()), drive)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn partial_watch_record_cannot_renew_the_view_indefinitely() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", server.local_addr().unwrap());
    let agent = Agent::try_new(&origin, &origin).unwrap();
    let stall = async {
        let mut feed = open_watch(&server, Uuid::from_u128(1)).await;
        feed.write_all(b"event: synced\ndata: {}\n\nevent: published\ndata: {")
            .await
            .unwrap();
        feed
    };
    let (ready, feed) = timeout(Duration::from_secs(5), async {
        tokio::join!(agent.synchronize(), stall)
    })
    .await
    .unwrap();
    let (mut watch, _) = ready.unwrap();
    // Pause only after the actual socket handshake. No EOF or final blank
    // line arrives, so the agent must detect the idle feed before the lease.
    tokio::time::pause();
    let result = timeout(cluster_types::NODE_TTL, watch.next())
        .await
        .unwrap();
    assert!(matches!(result, Err(AgentError::Timeout(_))));
    drop(feed);
}

#[tokio::test]
async fn draining_before_synced_never_installs_the_tentative_view() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", server.local_addr().unwrap());
    let agent = Agent::try_new(&origin, &origin).unwrap();
    let drain = async {
        let mut feed = open_watch(&server, Uuid::from_u128(3)).await;
        feed.write_all(
            b"event: server_changed\ndata: {\"server_revision\":2,\"state\":\"draining\"}\n\nevent: synced\ndata: {}\n\n",
        ).await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(agent.synchronize(), drain)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(AgentError::NotReady)));
}

#[tokio::test]
async fn oversized_report_is_withdrawn_without_sending_a_partial_directory() {
    let scheduler = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", scheduler.local_addr().unwrap());
    let agent = Agent::try_new(&origin, &origin).unwrap();
    let info = serde_json::from_value(info()).unwrap();
    let id = Uuid::from_u128(1);
    let mut view = View::try_new(&info, serde_json::from_value(snapshot(id)).unwrap()).unwrap();
    let long = "a".repeat(stream_types::MAX_STREAM_SEGMENT_BYTES);
    for n in 1..=4_096 {
        let mut key = key(n);
        key["stream"] = json!(long);
        key["app"] = json!(n.to_string());
        view.apply(event(
            Event::PUBLISHED,
            json!({
                "catalog_revision":n, "key":key, "tracks":tracks(None)
            }),
        ))
        .unwrap();
    }
    let (tx, rx) = channel(view);
    let mut failures = FailureCount::default();
    let check = async {
        assert_eq!(
            report(&scheduler, id, "204 No Content").await,
            NodeReport::Unavailable {}
        );
        drop(tx);
        assert_eq!(
            report(&scheduler, id, "204 No Content").await,
            NodeReport::Unavailable {}
        );
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(agent.forward(id, rx, &mut failures), check)
    })
    .await
    .unwrap();
    assert_eq!(failures.total(), 1);
}
