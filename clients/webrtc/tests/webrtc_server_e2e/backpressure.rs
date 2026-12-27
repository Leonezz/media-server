//! Exercise sink cancellation with actual WHEP frames and a controlled per-frame gate.
use ice_formats::IceMode;
use std::time::Duration;

use client_utils::{
    errors::ClientUtilsError,
    sink::{ClientControl, FrameSink, SequencedMediaFrame},
    tap::{TapEvent, TapHandshakeEvent, WireTap},
};
use codec_common::video::VideoCodecCommon;
use media_core::MediaFrame;
use tokio::{
    sync::{mpsc, oneshot},
    time::{interval, timeout},
};
use webrtc_client::client::WebRtcClient;

use super::environment::{Player, Publisher, TestWebRtcEnv};

// A registered publication precedes ICE and DTLS. In the idle case there is
// no media frame that could otherwise tell the test both peers are ready.
struct HandshakeReady(Option<oneshot::Sender<()>>);

impl WireTap for HandshakeReady {
    const ENABLED: bool = true;

    fn on_event(&mut self, _: std::time::Instant, event: TapEvent) {
        if matches!(
            event,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished { .. })
        ) && let Some(ready) = self.0.take()
        {
            let _ = ready.send(());
        }
    }
}

struct Delivery {
    seq: u64,
    video: bool,
    resume: oneshot::Sender<()>,
    committed: oneshot::Receiver<()>,
}

fn gated_sink(tx: mpsc::UnboundedSender<Delivery>) -> impl FrameSink {
    Box::pin(futures::sink::unfold(
        tx,
        |tx, item: SequencedMediaFrame| async move {
            let (resume, wait) = oneshot::channel();
            let (commit, committed) = oneshot::channel();
            tx.send(Delivery {
                seq: item.frame_seq,
                video: matches!(item.frame, MediaFrame::Video { .. }),
                resume,
                committed,
            })
            .unwrap();
            wait.await.expect("test dropped the release handle");
            commit.send(()).unwrap();
            Ok::<_, ClientUtilsError>(tx)
        },
    ))
}

pub(super) async fn stop_during_delivery() {
    let env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
    let publisher = Publisher::start(
        WebRtcClient::default(),
        env.whip_url("live", "blocked_sink"),
        VideoCodecCommon::VP8,
        64,
    )
    .await;
    let (started, mut deliveries) = mpsc::unbounded_channel();
    let player = Player::start(
        WebRtcClient::default(),
        env.whep_url("live", "blocked_sink"),
        gated_sink(started),
        1,
        |client, url, sink, rx| Box::pin(client.pull_into_sink(url, sink, Some(rx))),
    );

    // Allow several individual deliveries through, then hold a coded video
    // frame indefinitely. Never infer sink progress from elapsed time.
    let mut blocked = timeout(Duration::from_secs(8), async {
        let mut tick = interval(Duration::from_millis(25));
        let mut ts = 0;
        let mut expected = 0;
        loop {
            tokio::select! {
                item = deliveries.recv() => {
                    let item = item.expect("WHEP closed before delivering a video frame");
                    assert_eq!(item.seq, expected, "delivery was repeated, lost or reordered");
                    if expected == 0 {
                        // With capacity one, the permit becomes available only after
                        // the session dequeues this command. It must keep the same
                        // in-flight sink future alive across non-Stop commands.
                        let control = player.control();
                        control.send(ClientControl::RequestKeyFrame).await.unwrap();
                        let _permit = timeout(Duration::from_secs(2), control.reserve())
                            .await.expect("control blocked behind the media sink").unwrap();
                    }
                    if expected >= 4 && item.video {
                        break item;
                    }
                    item.resume.send(()).expect("pending delivery was cancelled");
                    item.committed.await.expect("resumed frame never committed");
                    expected += 1;
                }
                _ = tick.tick() => {
                    ts += 40;
                    publisher.tick(ts, 3);
                }
            }
        }
    })
    .await
    .expect("did not receive VP8/Opus over WHEP");

    assert!(!blocked.resume.is_closed());
    player.control().send(ClientControl::Stop).await.unwrap();
    let play_report = timeout(Duration::from_secs(2), player.join())
        .await
        .expect("Stop waited for the blocked sink to become writable");
    assert_eq!(
        play_report.frames_delivered, blocked.seq,
        "blocked un-flushed frame must not be counted as delivered"
    );
    assert!(play_report.bytes_received > 0 && play_report.bytes_sent > 0);
    assert!(
        blocked.resume.is_closed(),
        "pending send future outlived the session"
    );
    assert!(
        matches!(
            blocked.committed.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ),
        "blocked delivery was committed or left pending"
    );
    assert!(matches!(
        deliveries.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
    let pub_report = publisher.stop().await;
    assert!(pub_report.frames_published > 0 && pub_report.bytes_sent > 0);

    // Empty media input over WHIP + idle WHEP pull: 0 media frames, >0 handshake wire bytes.
    use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
    use webrtc_client::client::WhipPublishSpec;

    let (empty_tx, empty_rx) = mpsc::channel(1);
    let whip_url = env.whip_url("live", "empty_webrtc");
    let (whip_ready, whip_established) = oneshot::channel();
    let whip_task = tokio::spawn(async move {
        WebRtcClient::default()
            .with_tap(HandshakeReady(Some(whip_ready)))
            .push_with_spec(
                &whip_url,
                WhipPublishSpec {
                    video_codec: Some(RtpVideoCodec::Vp8),
                    audio_codec: Some(RtpAudioCodec::Opus),
                    ..Default::default()
                },
                empty_rx,
                None,
            )
            .await
    });
    env.wait_for_publication("live", "empty_webrtc").await;

    let (whep_tx, _whep_rx) = mpsc::channel(4);
    let (whep_ctrl_tx, whep_ctrl_rx) = mpsc::channel(1);
    let whep_url = env.whep_url("live", "empty_webrtc");
    let (whep_ready, whep_established) = oneshot::channel();
    let whep_task = tokio::spawn(async move {
        WebRtcClient::default()
            .with_tap(HandshakeReady(Some(whep_ready)))
            .pull(&whep_url, whep_tx, Some(whep_ctrl_rx))
            .await
    });
    timeout(Duration::from_secs(15), async {
        tokio::try_join!(whip_established, whep_established)
    })
    .await
    .expect("idle WHIP/WHEP did not establish DTLS")
    .expect("idle session exited before establishing DTLS");
    whep_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    let idle_whep = timeout(Duration::from_secs(4), whep_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(idle_whep.frames_delivered, 0);
    assert!(idle_whep.bytes_received > 0 && idle_whep.bytes_sent > 0);

    drop(empty_tx);
    let empty_whip = timeout(Duration::from_secs(4), whip_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(empty_whip.frames_published, 0);
    assert!(empty_whip.bytes_sent > 0 && empty_whip.bytes_received > 0);

    env.tasks.shutdown().await;
}
