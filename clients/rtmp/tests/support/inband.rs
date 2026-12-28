//! Shared real-endpoint assertions for a self-describing audio track.
//! The first transport unit supplies both a config and a coded frame.
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{MemoryTap, TapDir, TapEvent, TapQosEvent, TapTransportKind},
};
use codec_common::{
    FrameType,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
};
use futures::{StreamExt, channel::mpsc::Receiver};
use stream_center::gop::MediaFrame;
use tokio_util::bytes::Bytes;

#[derive(Debug, Clone, Copy)]
pub enum Track {
    Mp3,
    Ac3,
    Eac3,
}

impl Track {
    fn sample(self) -> (AudioCodecCommon, ChannelLayout, Bytes, u64) {
        match self {
            Self::Mp3 => {
                // MPEG-1 Layer III at 48 kHz, 160 kb/s. Empty granules and no reservoir.
                let mut frame = vec![0; 480];
                frame[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x00]);
                (
                    AudioCodecCommon::MP3,
                    ChannelLayout::Stereo,
                    frame.into(),
                    24_000_000,
                )
            }
            Self::Ac3 => (
                AudioCodecCommon::AC3,
                ChannelLayout::ThreeFrontSidePair { lfe: true },
                Bytes::from_static(include_bytes!("../../../../codec/ac3/tests/surround.ac3")),
                32_000_000,
            ),
            Self::Eac3 => (
                AudioCodecCommon::EAC3,
                ChannelLayout::Mono,
                Bytes::from_static(include_bytes!("../../../../codec/ac3/tests/mono.eac3")),
                32_000_000,
            ),
        }
    }

    pub fn frames(self) -> Vec<MediaFrame> {
        let (codec, channels, payload, step) = self.sample();
        let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
        let coded = |ts| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                codec,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                channels,
                ts,
            ),
            payload: payload.clone(),
        };
        vec![
            MediaFrame::audio_config(0, config).unwrap(),
            coded(0),
            coded(step),
        ]
    }

    pub async fn expect_first(self, rx: &mut Receiver<SequencedMediaFrame>) {
        let (codec, channels, _, _) = self.sample();
        let first = rx
            .next()
            .await
            .expect("expected a configuration before coded audio");
        let MediaFrame::AudioConfig {
            audio_format,
            config,
            timestamp_nano,
        } = first.frame
        else {
            panic!("first item must be AudioConfig");
        };
        assert_eq!(timestamp_nano, 0);
        assert_eq!(audio_format.sample_rate, SampleRate::Hz48000);
        assert_eq!(audio_format.channels, channels);
        assert_eq!(audio_format, config.audio_format().unwrap());
        assert_eq!(AudioCodecCommon::from(config.as_ref()), codec);
        if let AudioConfig::Ac3(cfg) = config.as_ref() {
            assert_eq!(
                (cfg.acmod(), cfg.lfeon(), cfg.bit_rate()),
                (7, true, 96_000)
            );
        }
        self.expect_sample(rx, 0).await;
    }

    pub async fn expect_sample(self, rx: &mut Receiver<SequencedMediaFrame>, index: u64) {
        let (codec, channels, bytes, step) = self.sample();
        let item = rx.next().await.expect("expected a coded audio frame");
        let MediaFrame::Audio {
            frame_info,
            payload,
        } = item.frame
        else {
            panic!("unexpected extra configuration or non-audio item");
        };
        assert_eq!(frame_info.codec_id, codec);
        assert_eq!(frame_info.frame_type, FrameType::CodedFrames);
        assert_eq!(frame_info.format.channels, channels);
        assert_eq!(frame_info.format.sample_rate, SampleRate::Hz48000);
        assert_eq!(frame_info.timestamp_nano, index * step);
        assert_eq!(frame_info.duration_nano.unwrap().get(), step);
        assert_eq!(payload, bytes);
    }
}

pub fn assert_delivery(tap: &MemoryTap, track: Track, enhanced: bool, dir: TapDir) {
    let events = tap.snapshot();
    let lineage = events
        .iter()
        .filter_map(|(_, e)| match e {
            TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) => Some(units),
            _ => None,
        })
        .collect::<Vec<_>>();
    match dir {
        TapDir::Tx => assert_eq!(lineage.len(), 2),
        TapDir::Rx => {
            assert_eq!(lineage.len(), 3);
            assert_eq!(lineage[0], lineage[1]);
        }
    }
    assert!(lineage.iter().all(|units| !units.is_empty()));
    assert_ne!(lineage.first(), lineage.last());
    let body = events
        .iter()
        .find_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                id,
                direction,
                kind,
                payload,
            } if *direction == dir && *id == lineage[0][0] => match kind {
                TapTransportKind::RtmpChunk { msg_type_id: 8, .. } => Some(payload.as_ref()),
                TapTransportKind::FlvTag { tag_type: 8, .. } => Some(&payload[11..]),
                _ => None,
            },
            _ => None,
        })
        .expect("missing raw audio unit for the first sample");
    match (track, enhanced) {
        (Track::Mp3, false) => assert_eq!(body[0], 0x2f),
        (Track::Mp3, true) => assert_eq!(&body[..5], b"\x91.mp3"),
        (Track::Ac3, _) => assert_eq!(&body[..5], b"\x91ac-3"),
        (Track::Eac3, _) => assert_eq!(&body[..5], b"\x91ec-3"),
    }
}
