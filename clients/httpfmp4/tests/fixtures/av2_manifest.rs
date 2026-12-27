//! Real HTTP playback fixture shared by the HLS and DASH server suites.
use std::{
    future::Future,
    time::{Duration, Instant},
};

use client_utils::{
    sink::{SequencedMediaFrame, frame_channel},
    tap::{ManifestKind, WireTap},
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{
        VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, reader::parse_to_nal_units,
    },
};
use futures::{StreamExt, channel::mpsc::Sender};
use media_core::MediaFrame;
use stream_center::{
    control::StreamControl, events::PublishRequest, stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio::sync::oneshot;
use tokio_util::bytes::Bytes;
use url::Url;

pub(super) struct FirstManifest(Option<oneshot::Sender<(ManifestKind, Bytes)>>);

impl WireTap for FirstManifest {
    const ENABLED: bool = true;

    fn on_manifest(&mut self, _: Instant, kind: ManifestKind, body: Bytes) {
        if let Some(tx) = self.0.take() {
            tx.send((kind, body)).unwrap();
        }
    }
}

pub(super) async fn round_trip<R: Send + 'static, F: Future<Output = R> + Send + 'static>(
    kind: ManifestKind,
    pull: impl FnOnce(Url, FirstManifest, Sender<SequencedMediaFrame>) -> F,
) -> R {
    let env = super::TestHttpEnv::start().await;
    let id = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
    let mut publication = env
        .center
        .publish(PublishRequest::new(PublishProtocol::CmafIngest, id))
        .await
        .unwrap();
    let raw = include_bytes!("../../../../codec/av2/tests/data/gray.obu");
    let payload = parse_to_nal_units(raw, VideoCodecCommon::AV2, None).unwrap();
    let VideoFrameUnit::Av2 { unit } = &payload else {
        panic!()
    };
    let original = unit.config().unwrap();
    assert!(unit.is_closed_random_access());
    // One complete segment at live join. Subsequent 600 ms batches each
    // close two HLS segments or one DASH segment, with one sample in lookahead.
    let timestamp_ms = |index: u64| match index {
        0 => 0,
        _ => 600 + (index - 1) * 150,
    };
    let frame = |index: u64| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AV2,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(timestamp_ms(index)),
        ),
        payload: payload.clone(),
    };
    publication
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(original.clone())),
            layer_id: None,
        })
        .await
        .unwrap();

    let (path, attr) = match kind {
        ManifestKind::HlsPlaylist => ("hls/v1/live/av2/master.m3u8", "CODECS=\"av02.0000M\""),
        ManifestKind::DashMpd => ("dash/v1/live/av2/manifest.mpd", "codecs=\"av02.0000M\""),
    };
    let url = Url::parse(&format!("http://{}/{path}", env.addr)).unwrap();
    let (tx, first) = oneshot::channel();
    let (sink, mut frames) = frame_channel(64);
    let client = tokio::spawn(pull(url, FirstManifest(Some(tx)), sink));
    tokio::time::timeout(Duration::from_secs(10), async {
        // Start after the packager subscribes. Replaying a variable number
        // of all-key GOPs would leave the live join position indeterminate.
        assert_eq!(
            publication.recv_control().await,
            Some(StreamControl::RequestKeyFrame)
        );
        publication.send(frame(0)).await.unwrap();
        publication.send(frame(1)).await.unwrap();
        let (got, body) = first.await.unwrap();
        assert_eq!(got, kind);
        assert!(std::str::from_utf8(&body).unwrap().contains(attr));
        let mut configured = false;
        let mut delivered = 0;
        let mut verify = |item: SequencedMediaFrame| {
            match item.frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let VideoConfig::Av2(active) = config.as_ref() else {
                        panic!()
                    };
                    assert!(active.sequence_is_external() && active.same_decoder_config(original));
                    configured = true;
                }
                MediaFrame::Video {
                    frame_info,
                    payload: VideoFrameUnit::Av2 { unit: received },
                } => {
                    assert!(configured && received.is_closed_random_access());
                    assert_eq!(frame_info.codec_id, VideoCodecCommon::AV2);
                    assert_eq!(
                        frame_info.timestamp.dts(),
                        timestamp_ms(delivered) * 1_000_000
                    );
                    assert_eq!(frame_info.timestamp.pts(), frame_info.timestamp.dts());
                    assert_eq!(received.display_size(), unit.display_size());
                    assert!(received.config().unwrap().same_decoder_config(original));
                    delivered += 1;
                }
                frame => assert!(!frame.is_video()),
            }
            delivered
        };

        // Exercise more than the six-segment HLS window. Advance only when
        // the client has delivered the expected prefix. An unchecked clock
        // can evict unseen MSNs during a standard TARGETDURATION reload.
        // Standard DASH leaves the last dynamic segment for the next MPD
        // when availabilityTimeComplete is false.
        let prefixes = match kind {
            ManifestKind::HlsPlaylist => [1, 5, 9],
            ManifestKind::DashMpd => [0, 1, 5],
        };
        for (start, prefix) in [2, 6, 10].into_iter().zip(prefixes) {
            if prefix > 0 {
                while verify(frames.next().await.expect("live AV2 sample")) < prefix {}
            }
            for n in start..start + 4 {
                publication.send(frame(n)).await.unwrap();
            }
        }
        publication.close().await.unwrap();
        let report = client.await.unwrap();
        while let Some(item) = frames.next().await {
            verify(item);
        }
        assert_eq!(delivered, 14);
        report
    })
    .await
    .expect("AV2 manifest playback")
}
