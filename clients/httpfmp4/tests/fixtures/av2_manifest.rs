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
use mp4_formats::boxes::Av2SampleEntryKind::{self, Au02, Av02};
use stream_center::{
    control::StreamControl, events::PublishRequest, stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio::sync::oneshot;
use tokio_util::bytes::Bytes;
use url::Url;

pub(super) struct FirstManifest(Option<oneshot::Sender<(ManifestKind, Bytes)>>);

/// One closed SVT access point. The §5.15 content interpretation OBU
/// selects BT.2100 PQ and full range, projected into the init's nclx.
pub(super) fn descriptor_segment(entry: Av2SampleEntryKind) -> (Bytes, Bytes) {
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};

    let ivf = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
    let bytes = [
        &ivf[44..68],
        &[5, 0x60, 0x38, 0x56, 0xc3, 0x90],
        &ivf[68..286],
    ]
    .concat();
    let VideoFrameUnit::Av2 { unit } =
        parse_to_nal_units(&bytes, VideoCodecCommon::AV2, None).unwrap()
    else {
        panic!()
    };
    let mut mux = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
        expect_audio: false,
        av2_entry: entry,
        ..Default::default()
    })
    .unwrap();
    let config = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
        layer_id: None,
    };
    let sample = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AV2,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(0),
        ),
        payload: VideoFrameUnit::Av2 { unit },
    };
    assert!(mux.push_frame(&config).unwrap().is_none());
    assert!(mux.push_frame(&sample).unwrap().is_none());
    let chunks = mux.finish_eof_traced().unwrap();
    let [init, segment] = chunks.as_slice() else {
        panic!()
    };
    assert!(init.is_init && segment.video_samples == 1);
    (init.bytes.clone(), segment.bytes.clone())
}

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
    entry: Av2SampleEntryKind,
    pull: impl FnOnce(Url, FirstManifest, Sender<SequencedMediaFrame>) -> F,
) -> R {
    let env = super::TestHttpEnv::start_with_av2_entry(entry).await;
    let id = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
    let mut publication = env
        .center
        .publish(PublishRequest::new(PublishProtocol::CmafIngest, id))
        .await
        .unwrap();
    let raw = include_bytes!("../../../../codec/av2/tests/data/gray.obu");
    let parse = |bytes: &[u8], monotonic: bool| {
        let VideoFrameUnit::Av2 { unit } =
            parse_to_nal_units(bytes, VideoCodecCommon::AV2, None).unwrap()
        else {
            panic!()
        };
        assert!(unit.is_closed_random_access());
        let prefix = &unit.config().unwrap().syntax().prefix;
        assert_eq!(prefix.monotonic_output_order_flag, monotonic);
        unit
    };
    let original = parse(raw, false);
    let mut changed = *raw;
    // Toggle monotonic_output_order_flag on a closed access point. None
    // of the seven fixed CMAF sequence properties or dimensions change.
    changed[7] ^= 0x40;
    let switched = parse(&changed, true);
    const SWITCH: u64 = 6;
    let unit_at = |index| {
        if entry == Au02 && index >= SWITCH {
            &switched
        } else {
            &original
        }
    };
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
        payload: VideoFrameUnit::Av2 {
            unit: unit_at(index).clone(),
        },
    };
    let config = |index| MediaFrame::VideoConfig {
        timestamp_nano: timestamp_ms(index) * 1_000_000,
        config: Box::new(VideoConfig::from(unit_at(index).config().unwrap().clone())),
        layer_id: None,
    };
    publication.send(config(0)).await.unwrap();

    let codec = match entry {
        Av02 => "av02.0000M",
        Au02 => "au02.0000M",
    };
    let (path, attr) = match kind {
        ManifestKind::HlsPlaylist => ("hls/v1/live/av2/master.m3u8", format!("CODECS=\"{codec}\"")),
        ManifestKind::DashMpd => (
            "dash/v1/live/av2/manifest.mpd",
            format!("codecs=\"{codec}\""),
        ),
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
        assert!(std::str::from_utf8(&body).unwrap().contains(&attr));
        let mut configured = None;
        let mut delivered = 0;
        let mut verify = |item: SequencedMediaFrame| {
            match item.frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let VideoConfig::Av2(active) = config.as_ref() else {
                        panic!()
                    };
                    assert_eq!(active.sequence_is_external(), entry == Av02);
                    assert!(active.same_decoder_config(unit_at(delivered).config().unwrap()));
                    configured = Some(active.syntax().prefix.monotonic_output_order_flag);
                }
                MediaFrame::Video {
                    frame_info,
                    payload: VideoFrameUnit::Av2 { unit: received },
                } => {
                    let unit = unit_at(delivered);
                    let expected = unit.config().unwrap();
                    assert_eq!(
                        configured,
                        Some(expected.syntax().prefix.monotonic_output_order_flag)
                    );
                    assert!(received.is_closed_random_access());
                    assert_eq!(
                        received
                            .obus()
                            .iter()
                            .any(|r| r.obu.sequence_header().is_some()),
                        entry == Au02
                    );
                    assert_eq!(frame_info.codec_id, VideoCodecCommon::AV2);
                    assert_eq!(
                        frame_info.timestamp.dts(),
                        timestamp_ms(delivered) * 1_000_000
                    );
                    assert_eq!(frame_info.timestamp.pts(), frame_info.timestamp.dts());
                    assert_eq!(received.display_size(), unit.display_size());
                    assert!(received.config().unwrap().same_decoder_config(expected));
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
                if entry == Au02 && n == SWITCH {
                    publication.send(config(n)).await.unwrap();
                }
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
