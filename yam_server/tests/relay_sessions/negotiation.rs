//! Observe the protocol choices on the wire in addition to successful playback.
use super::*;
use futures::{SinkExt, StreamExt};
use rtsp_client::errors::RtspClientError;
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::{methods::RtspMethod, status::RtspStatus, version::RtspVersion},
    header::{ContentType, RtspHeader},
    response::RtspResponse,
};
use tokio_util::codec::Framed;

const SDP: &str = concat!(
    "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=relay\r\nt=0 0\r\na=control:*\r\n",
    "m=audio 0 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\na=control:streamid=0\r\n"
);

// Reject every SETUP. A client configured to fall back must try a second
// transport on this dialog. TCP-only and UDP-only must stop after the first.
async fn reject_setup(listener: TcpListener, publish: bool) -> Vec<RtspTransportPreference> {
    let (socket, _) = listener.accept().await.unwrap();
    let mut dialog = Framed::new(socket, RtspMessageFramed::default());
    let mut setups = Vec::new();
    while let Some(message) = dialog.next().await {
        let RtspMessage::Request(request) = message.unwrap() else {
            panic!("expected RTSP request")
        };
        let headers = request.headers();
        let response = |status| {
            RtspResponse::builder(status)
                .version(RtspVersion::V1)
                .header(RtspHeader::CSeq, headers.cseq().unwrap().to_string())
                .unwrap()
        };
        let ok = response(RtspStatus::OK);
        let reply = match request.method() {
            RtspMethod::Options => ok
                .header(
                    RtspHeader::Public,
                    "DESCRIBE, ANNOUNCE, SETUP, PLAY, RECORD, TEARDOWN",
                )
                .unwrap(),
            RtspMethod::Describe if !publish => ok.body(ContentType::Sdp, SDP),
            RtspMethod::Announce if publish => ok,
            RtspMethod::Setup => {
                assert!(setups.len() < 2);
                let transport = headers.transport().unwrap();
                setups.push(match (transport.interleaved, transport.client_port) {
                    (Some(_), None) => RtspTransportPreference::TcpInterleaved,
                    (None, Some(_)) => RtspTransportPreference::UdpUnicast,
                    _ => panic!("ambiguous transport"),
                });
                response(RtspStatus::UnsupportedTransport)
            }
            other => panic!("unexpected RTSP method {other}"),
        };
        dialog
            .send(RtspMessage::Response(reply.build().unwrap()))
            .await
            .unwrap();
    }
    setups
}

#[tokio::test]
async fn rtsp_setup_obeys_each_transport_choice_in_both_directions() {
    use RtspTransportPreference::{TcpInterleaved, UdpUnicast, UdpWithTcpFallback};
    let node = Node::new();
    let source = node.publish("in").await;
    let feed = live::feed(
        &source,
        AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into(),
    );
    let exercise = async {
        node.ready("in").await;
        for (transport, expected) in [
            (TcpInterleaved, vec![TcpInterleaved]),
            (UdpUnicast, vec![UdpUnicast]),
            (UdpWithTcpFallback, vec![UdpUnicast, TcpInterleaved]),
        ] {
            for publish in [false, true] {
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
                let url = format!("rtsp://{}/live/cam", listener.local_addr().unwrap());
                let options = EndpointOptions {
                    rtsp_transport: Some(transport),
                    ..Default::default()
                };
                let transfer = async {
                    let stop = CancellationToken::new();
                    if publish {
                        Push::try_with_options(stream("in"), &url, options)
                            .unwrap()
                            .run(&node.center, stop)
                            .await
                    } else {
                        Pull::try_with_options(&url, stream("out"), options)
                            .unwrap()
                            .run(&node.center, stop)
                            .await
                    }
                };
                let (result, observed) =
                    tokio::join!(Box::pin(transfer), reject_setup(listener, publish));
                assert_eq!(observed, expected);
                assert!(
                    matches!(
                        result,
                        Err(RelayError::Rtsp(
                            RtspClientError::UnsupportedTransport { .. }
                        ))
                    ),
                    "{result:?}"
                );
            }
        }
    };
    tokio::select! {
        _ = feed => unreachable!(),
        done = timeout(LIMIT, Box::pin(exercise)) => done.unwrap(),
    }
    source.close().await.unwrap();
    node.tasks.shutdown().await;
}

#[tokio::test]
async fn cmaf_method_is_visible_in_the_ingest_request() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let node = Node::new();
    let source = node.publish("in").await;
    let feed = live::feed(
        &source,
        AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into(),
    );
    let exercise = async {
        node.ready("in").await;
        for (method, prefix) in [
            (CmafMethod::Post, b"POST ".as_slice()),
            (CmafMethod::Put, b"PUT "),
        ] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let url = format!("http://{}/live/cam", listener.local_addr().unwrap());
            let push = Push::try_with_options(
                stream("in"),
                &url,
                EndpointOptions {
                    protocol: Some(Protocol::Cmaf),
                    cmaf_method: Some(method),
                    ..Default::default()
                },
            )
            .unwrap();
            let endpoint = async {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    assert!(head.len() < 8192 && connection.read_buf(&mut head).await.unwrap() > 0);
                }
                assert!(head.starts_with(prefix), "unexpected upload method");
                connection
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                connection.shutdown().await.unwrap();
                connection
            };
            let (result, _peer) = tokio::join!(
                Box::pin(push.run(&node.center, CancellationToken::new())),
                endpoint
            );
            assert!(
                matches!(
                    result,
                    Err(RelayError::Cmaf(
                        cmaf_client::errors::CmafClientError::UnexpectedHttpStatus { status: 403 }
                    ))
                ),
                "{result:?}"
            );
        }
    };
    tokio::select! {
        _ = feed => unreachable!(),
        done = timeout(LIMIT, Box::pin(exercise)) => done.unwrap(),
    }
    source.close().await.unwrap();
    node.tasks.shutdown().await;
}
