use std::time::Instant;

use analyzer_core::{EntityAnchor, FrameId, FrameKind, inspect_lineage_node};
use analyzer_decode::{AudioDecoder, playback};
use analyzer_inputs::{Inputs, codecs, effective_audio_config, formats};
use client_utils::sink::SequencedMediaFrame;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType,
    audio::{AudioConfig, AudioFrameInfo},
};
use media_core::MediaFrame;
use tokio_util::bytes::Bytes;

use crate::accumulator::LiveSessionAccumulator;

fn push(acc: &mut LiveSessionAccumulator, seq: u64, frame: MediaFrame) {
    acc.push_media_frame(SequencedMediaFrame {
        frame_seq: seq,
        received_at: Instant::now(),
        frame,
    });
}

fn sample(config: &AudioConfig, ns: u64, payload: Bytes) -> MediaFrame {
    let format = config.audio_format().unwrap();
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            config.into(),
            FrameType::CodedFrames,
            format.sample_rate,
            format.sample_format,
            format.channels,
            ns,
        ),
        payload,
    }
}

#[test]
fn switched_live_audio_keeps_sample_sources_and_snapshot_boundaries() {
    let movie = Inputs::from_bytes(
        "sample.mp4",
        Bytes::from_static(include_bytes!("../../../decode/tests/audio.mp4")),
        None,
    )
    .unwrap();
    let mut acc = LiveSessionAccumulator::new("demuxed", formats::RTSP);
    let mut seq = 0;
    let mut decoder = playback().audio();
    let mut original = playback().audio();
    for (codec, channels, duration) in [(codecs::MP3, 2, 24_000), (codecs::AC3, 6, 32_000)] {
        let frames = movie
            .frames
            .iter()
            .filter(|f| f.codec == codec && f.kind == FrameKind::Audio)
            .take(6)
            .collect::<Vec<_>>();
        assert_eq!(frames.len(), 6);
        let config = effective_audio_config(&movie, frames[0].id).unwrap();
        let header = FrameId(seq as u32);
        push(
            &mut acc,
            seq,
            MediaFrame::audio_config(0, config.clone()).unwrap(),
        );
        seq += 1;
        let before = acc.snapshot().unwrap();
        assert!(before.frame(header).unwrap().payload_range.is_empty());
        let bytes_before = before.source.len();
        for (i, f) in frames.into_iter().enumerate() {
            let pts_ns = i as u64 * duration * 1000;
            let payload = movie.sample_bytes(f, 4096).unwrap();
            push(&mut acc, seq, sample(config, pts_ns, payload.clone()));
            let id = FrameId(seq as u32);
            let snapshot = acc.snapshot().unwrap();
            seq += 1;
            let live = snapshot.frame(id).unwrap();
            assert_eq!(snapshot.sample_binding(live).configuration, Some(header));
            assert_eq!(snapshot.audio_configuration(id), Some(id));
            assert_eq!(
                snapshot.frame_time(id).unwrap().micros(),
                (pts_ns / 1000) as i64
            );
            assert_eq!(snapshot.audio_duration_us(id), Some(duration));
            assert_eq!(
                snapshot.track(live.track_id).unwrap().channels,
                Some(channels)
            );
            assert_eq!(
                snapshot.track(live.track_id).unwrap().sample_rate,
                Some(48_000)
            );
            assert_eq!(snapshot.sample_bytes(live, 4096).unwrap(), payload);
            let stack = snapshot.resolve_lineage(EntityAnchor::SubUnit(live.sub_units[0]));
            let syntax = inspect_lineage_node(&snapshot, stack.active_node().unwrap()).unwrap();
            assert_eq!(syntax.raw_bytes, payload);
            let now = decoder.decode_audio(&snapshot, id).unwrap();
            assert!(now.probe.is_some());
            assert!(now.samples == original.decode_audio(&movie, f.id).unwrap().samples);
            assert_eq!(before.source.len(), bytes_before);
            assert!(before.frame(id).is_none());
        }
    }
    let final_state = acc.snapshot_final().unwrap();
    assert_eq!(final_state.tracks.len(), 2);
    assert_eq!(final_state.tracks[0].codec, codecs::MP3);
    assert_eq!(final_state.tracks[1].codec, codecs::AC3);
}

#[test]
fn negotiated_aac_has_a_clock_and_pcm_without_a_fictitious_header() {
    let config = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    let mut acc = LiveSessionAccumulator::new("aac", formats::RTSP);
    push(
        &mut acc,
        0,
        MediaFrame::audio_config(0, config.clone()).unwrap(),
    );
    let adts = Inputs::from_bytes(
        "demo.aac",
        Bytes::from_static(analyzer_inputs::demo::DEMO_AAC_ADTS),
        None,
    )
    .unwrap();
    let first = &adts.frames[0];
    assert_eq!(adts.audio_configuration(first.id), Some(first.id));
    push(
        &mut acc,
        1,
        sample(&config, 0, adts.sample_bytes(first, 4096).unwrap()),
    );
    let snapshot = acc.snapshot().unwrap();
    assert!(snapshot.frames[0].byte_range.is_empty());
    assert_eq!(snapshot.audio_configuration(FrameId(1)), None);
    assert_eq!(snapshot.audio_duration_us(FrameId(1)), Some(21_334));
    let mut decoder = playback().audio();
    let chunk = decoder.decode_audio(&snapshot, FrameId(1)).unwrap();
    assert!(chunk.samples == decoder.decode_audio(&adts, first.id).unwrap().samples);
    let probe = chunk.probe.unwrap();
    assert_eq!(probe.title, "AAC");
    assert_eq!(probe.sources[0].bits, 0..3);
    assert_eq!(
        snapshot.sub_units_of(FrameId(1))[0].inspect_target,
        analyzer_inputs::targets::AAC_RAW_DATA_BLOCK
    );
}
