//! Exercise sink cancellation with actual WHEP frames and a controlled per-frame gate.
use ice_formats::IceMode;
use std::time::Duration;

use client_utils::{
    errors::ClientUtilsError,
    sink::{ClientControl, FrameSink, SequencedMediaFrame},
};
use codec_common::video::VideoCodecCommon;
use media_core::MediaFrame;
use tokio::{
    sync::{mpsc, oneshot},
    time::{interval, timeout},
};
use webrtc_client::client::WebRtcClient;

use super::environment::{Player, Publisher, TestWebRtcEnv};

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
    timeout(Duration::from_secs(2), player.join())
        .await
        .expect("Stop waited for the blocked sink to become writable");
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
    publisher.stop().await;
    env.tasks.shutdown().await;
}
