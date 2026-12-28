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

#[tokio::test]
async fn explicit_cmaf_tracks_do_not_wait_for_the_excluded_config_or_eof() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioConfig, AudioFrameInfo},
        video::{VideoFrameInfo, VideoFrameUnit, reader::parse_to_nal_units},
    };
    use stream_types::{PlaybackOptions, TrackSelection};

    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    let key = parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap();
    let VideoFrameUnit::Av2 { unit } = &key else {
        unreachable!()
    };
    let video = unit.config().unwrap().clone();
    let audio: AudioConfig = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into();
    let fmt = audio.audio_format().unwrap();

    for tracks in [TrackSelection::VideoOnly, TrackSelection::AudioOnly] {
        let origin = Node::new();
        let mut edge = Node::new();
        let source = origin
            .center
            .publish(PublishRequest::new(
                PublishProtocol::CmafIngest,
                stream("in"),
            ))
            .await
            .unwrap();
        let url = edge.serve("cmaf", "out").await;
        let push = Push::try_with_options(
            stream("in"),
            &url,
            EndpointOptions {
                protocol: Some(Protocol::Cmaf),
                ..Default::default()
            },
        )
        .unwrap()
        .with_playback(
            PlaybackOptions::new(tracks, Default::default(), Default::default()).unwrap(),
        );
        for frame in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(video.clone().into()),
                layer_id: None,
            },
            MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: fmt,
                config: Box::new(audio.clone()),
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV2,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: key.clone(),
            },
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::CodedFrames,
                    fmt.sample_rate,
                    fmt.sample_format,
                    fmt.channels,
                    0,
                ),
                payload: bytes::Bytes::from_static(live::AUDIO_PACKET),
            },
        ] {
            source.send(frame).await.unwrap();
        }
        // One sample on each input track cannot reach the fallback frame/byte
        // limits. Require real media at the HTTP ingest before closing the source.
        let receive = async {
            let mut viewer = edge
                .center
                .subscribe_when_published(
                    SubscribeRequest::current(
                        PlayProtocol::HTTPFMP4,
                        stream("out"),
                        Default::default(),
                    ),
                    &CancellationToken::new(),
                )
                .await
                .unwrap()
                .unwrap();
            loop {
                let frame = viewer
                    .recv()
                    .await
                    .unwrap()
                    .expect("CMAF closed before media");
                if frame.is_metadata() || frame.is_sequence_header() {
                    continue;
                }
                assert_eq!(
                    frame.video_codec_id(),
                    tracks.video().then_some(VideoCodecCommon::AV2)
                );
                assert_eq!(
                    frame.audio_codec_id(),
                    tracks.audio().then_some(AudioCodecCommon::AAC)
                );
                break;
            }
            viewer.close().await.unwrap();
            source.close().await.unwrap();
        };
        let (report, ()) = timeout(Duration::from_secs(4), async {
            tokio::join!(
                Box::pin(push.run(&origin.center, CancellationToken::new())),
                receive
            )
        })
        .await
        .unwrap_or_else(|_| panic!("{tracks:?} blocked on an excluded track"));
        let report = report.unwrap();
        assert_eq!(report.samples, 1);
        assert_eq!(report.end, SessionEnd::SourceEnded);
        tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
    }
}

// Observe the actual WHEP HTTP exchanges. Forward all bytes unchanged, including
// any part of the body already read. Never retain or print credentials or SDP.
#[derive(Debug, PartialEq, Eq)]
enum OfferStep {
    ClientOffer,
    EmptyPost,
    Answer,
}

pub(super) struct WhepTrace {
    expected: WhepSignalingMode,
    steps: tokio::sync::mpsc::Receiver<OfferStep>,
}

impl WhepTrace {
    pub(super) async fn observe(
        node: &mut Node,
        url: &mut String,
        expected: WhepSignalingMode,
    ) -> Self {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpStream,
        };
        let (origin, path) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let origin = origin.parse::<std::net::SocketAddr>().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        *url = format!("http://{}/{path}", listener.local_addr().unwrap());
        let (observed, steps) = tokio::sync::mpsc::channel(4);
        node.tasks.start(|stop| async move {
            let mut active = futures::stream::FuturesUnordered::new();
            loop {
                let (mut client, _) = tokio::select! {
                    _ = stop.cancelled() => return Ok::<_, std::io::Error>(()),
                    Some(result) = active.next() => { result?; continue; }
                    peer = listener.accept(), if active.len() < 8 => peer?,
                };
                let observed = observed.clone();
                active.push(async move {
                    let mut bytes = vec![0; 16 * 1024];
                    let mut used = 0;
                    let end = loop {
                        let n = client.read(&mut bytes[used..]).await?;
                        assert!(n > 0, "missing or oversized WHEP header");
                        used += n;
                        if let Some(end) = bytes[..used].windows(4).position(|w| w == b"\r\n\r\n") {
                            break end;
                        }
                    };
                    let head = std::str::from_utf8(&bytes[..end]).unwrap();
                    let header = |name: &str| {
                        head.lines()
                            .filter_map(|line| line.split_once(':'))
                            .find_map(|(key, value)| {
                                key.eq_ignore_ascii_case(name).then(|| value.trim())
                            })
                    };
                    let sdp = header("content-type") == Some("application/sdp");
                    let body = header("content-length").is_some_and(|n| n != "0");
                    if head.starts_with("POST ") {
                        assert_eq!(header("yams-follow-tracks"), Some("1"));
                        assert_eq!(body, sdp);
                        observed
                            .try_send(if sdp {
                                OfferStep::ClientOffer
                            } else {
                                OfferStep::EmptyPost
                            })
                            .unwrap();
                    } else if head.starts_with("PATCH ") && sdp {
                        assert!(body);
                        observed.try_send(OfferStep::Answer).unwrap();
                    }
                    let mut upstream = TcpStream::connect(origin).await?;
                    upstream.write_all(&bytes[..used]).await?;
                    tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
                    Ok::<_, std::io::Error>(())
                });
            }
        });
        Self { expected, steps }
    }

    pub(super) fn verify(mut self) {
        let mut actual = Vec::new();
        while let Ok(step) = self.steps.try_recv() {
            actual.push(step);
        }
        match self.expected {
            WhepSignalingMode::ClientOffer => assert_eq!(actual, [OfferStep::ClientOffer]),
            WhepSignalingMode::ServerOffer => {
                assert_eq!(actual, [OfferStep::EmptyPost, OfferStep::Answer])
            }
        }
    }
}
