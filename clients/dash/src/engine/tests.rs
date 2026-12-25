use super::timeline::parse_rfc3339_ms;
use client_utils::tap::WireTap;
use std::time::Instant;

use super::*;
use client_utils::tap::{TapEvent, TapQosEvent, TapTransportKind, TapUnitId};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
        SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use media_core::MediaFrame;
use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

const SPS: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];

#[derive(Default)]
struct CollectTap(Vec<TapEvent>);

impl WireTap for CollectTap {
    const ENABLED: bool = true;
    fn on_event(&mut self, _now: Instant, event: TapEvent) {
        self.0.push(event);
    }
}

#[test]
fn dash_engine_selects_representation_and_prunes_consumed_window() {
    let mut engine = DashPullEngine::new(
        DashPullMode::AutoLowLatency,
        Some("l".to_owned()),
        Fmp4StreamDemuxConfig::default(),
    );
    engine
        .note_segment_fetched(DashTrackRole::Primary, 1)
        .unwrap();
    engine
        .note_segment_fetched(DashTrackRole::Primary, 10)
        .unwrap();

    let url = Url::parse("http://127.0.0.1:8000/dash/v1/live/s/manifest.mpd?token=abc").unwrap();
    let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT0.5S" availabilityStartTime="2026-01-01T00:00:00Z" minimumUpdatePeriod="PT5S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" initialization="init.mp4" media="seg_$Number$.m4s" startNumber="10" availabilityTimeComplete="false">
        <SegmentTimeline>
          <S t="10000" d="1000"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="h" bandwidth="2000000" codecs="vp08">
        <BaseURL>layers/h/</BaseURL>
      </Representation>
      <Representation id="l" bandwidth="800000" codecs="vp08">
        <BaseURL>layers/l/</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let first = {
        engine.schedule_manifest_at(&url, mpd, 0).unwrap();
        engine.next_action().unwrap()
    };
    let expected_init =
        Url::parse("http://127.0.0.1:8000/dash/v1/live/s/layers/l/init.mp4?token=abc").unwrap();
    assert_eq!(
        first,
        DashAction::FetchInit {
            role: DashTrackRole::Primary,
            url: expected_init.clone(),
        }
    );
    assert!(!engine.primary.schedule.consumed_segments.contains(&1));
    assert!(engine.primary.schedule.consumed_segments.contains(&10));
    // `minimumUpdatePeriod="PT5S"` is respected without clamping down to 2.0s!
    assert_eq!(engine.reload_delay, Duration::from_secs(5));
    // `committed_init_url` is NOT committed until `note_init_fetched` succeeds!
    assert!(engine.primary.schedule.committed_init_url.is_none());
    engine.note_init_fetched(DashTrackRole::Primary, &expected_init);
    assert_eq!(
        engine.primary.schedule.committed_init_url.as_ref(),
        Some(&expected_init)
    );
}

#[test]
fn dash_engine_demuxes_separate_video_and_audio_adaptation_sets_without_moov_clobber() {
    check_paired_tracks(Default::default());
}

#[test]
fn separate_adaptation_sets_preserve_their_relative_decode_preroll() {
    for video_ticks in [0, 6_000] {
        check_paired_tracks(TrackClocks {
            video_ticks,
            audio_ticks: 1_024,
            ..Default::default()
        });
    }
}

#[test]
fn separate_ptos_use_one_period_clock_without_erasing_a_late_audio_start() {
    check_paired_tracks(TrackClocks {
        audio_pto_ms: 1_000,
        ..Default::default()
    });
    check_paired_tracks(TrackClocks {
        video_pto_ms: 500,
        audio_delay_ms: 30,
        ..Default::default()
    });
    check_paired_tracks(TrackClocks {
        video_ticks: 6_000,
        audio_ticks: 1_024,
        video_pto_ms: 500,
        audio_pto_ms: 1_000,
        audio_delay_ms: 30,
    });
}

// Produce independently packaged tracks with an edit list in track ticks
// and a raw decode epoch that need not be the same as the other track's.
fn split_track(
    chunks: Vec<mp4_adapter::live::Fmp4EmittedChunk>,
    preroll: u64,
    base: u64,
) -> (Vec<u8>, Vec<u8>) {
    use mp4_formats::{
        boxes::{EditBox, EditListBox, EditListEntry, MovieBox, MovieFragmentBox},
        fourcc::FourCC,
        header::{BoxHeader, FullBoxHeader, encode_box, encode_raw_box},
    };
    use wire_codec::ByteReader;

    let mut init = Vec::new();
    let mut media = Vec::new();
    for chunk in chunks {
        let mut reader = ByteReader::from_slice(&chunk.bytes);
        let output = if chunk.is_init { &mut init } else { &mut media };
        while reader.has_remaining() {
            let header = BoxHeader::decode(&mut reader).unwrap();
            let raw = reader
                .read_bytes(header.payload_size.unwrap() as usize)
                .unwrap();
            let bytes = match header.box_type {
                FourCC::MOOV if preroll != 0 => {
                    let mut movie = MovieBox::decode_exact(raw).unwrap();
                    movie.tracks[0].edts = Some(EditBox {
                        elst: Some(EditListBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![EditListEntry {
                                segment_duration: 0,
                                media_time: preroll as i64,
                                media_rate_integer: 1,
                                media_rate_fraction: 0,
                            }],
                        }),
                    });
                    encode_box(FourCC::MOOV, &movie).unwrap()
                }
                FourCC::MOOF if base != 0 => {
                    let mut fragment = MovieFragmentBox::decode_exact(raw).unwrap();
                    fragment.trafs[0]
                        .tfdt
                        .as_mut()
                        .unwrap()
                        .base_media_decode_time += base;
                    encode_box(FourCC::MOOF, &fragment).unwrap()
                }
                kind => encode_raw_box(kind, &raw).unwrap(),
            };
            output.extend(bytes);
        }
    }
    (init, media)
}

#[derive(Default)]
struct TrackClocks {
    video_ticks: u64,
    audio_ticks: u64,
    video_pto_ms: u64,
    audio_pto_ms: u64,
    audio_delay_ms: u64,
}

fn check_paired_tracks(clocks: TrackClocks) {
    let TrackClocks {
        video_ticks,
        audio_ticks,
        video_pto_ms,
        audio_pto_ms,
        audio_delay_ms,
    } = clocks;
    let video_preroll_ns = video_ticks * 1_000_000_000 / 90_000;
    let audio_preroll_ns = audio_ticks * 1_000_000_000 / 48_000;
    // Build separate video-only fMP4 (init + 1 segment) and audio-only fMP4 (init + 1 segment).
    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

    let mut vmux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    assert!(
        vmux.push_frame_traced(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap()
        .into_chunks()
        .is_empty()
    );
    let mut v_chunks = vmux
        .push_frame_traced(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(video_preroll_ns, 0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        })
        .unwrap()
        .into_chunks();
    v_chunks.extend(vmux.flush_traced().unwrap());
    let (v_init, v_seg) = split_track(v_chunks, video_ticks, video_pto_ms * 90);

    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = acfg.audio_format().unwrap();
    let mut amux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: false,
        expect_audio: true,
        ..Default::default()
    })
    .unwrap();
    assert!(
        amux.push_frame_traced(&MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .unwrap()
        .into_chunks()
        .is_empty()
    );
    let mut a_chunks = amux
        .push_frame_traced(&MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
        })
        .unwrap()
        .into_chunks();
    a_chunks.extend(amux.flush_traced().unwrap());
    let (a_init, a_seg) = split_track(a_chunks, audio_ticks, (audio_pto_ms + audio_delay_ms) * 48);

    let mut engine = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let url = Url::parse("http://127.0.0.1:8000/cmaf/manifest.mpd").unwrap();
    let mpd = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" mediaPresentationDuration="PT2S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" presentationTimeOffset="{video_pto_ms}" initialization="v_init.mp4" media="v_seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1500000" codecs="avc1.42c01e"/>
    </AdaptationSet>
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" presentationTimeOffset="{audio_pto_ms}" initialization="a_init.mp4" media="a_seg_$Number$.m4s"/>
      <Representation id="a0" bandwidth="128000" codecs="opus"/>
    </AdaptationSet>
  </Period>
</MPD>"#
    );

    let mut tap = CollectTap::default();
    let mut out = Vec::new();
    let now = Instant::now();

    let mut action = {
        engine.schedule_manifest_at(&url, &mpd, 0).unwrap();
        engine.next_action().unwrap()
    };
    while action != DashAction::Finished {
        match action {
            DashAction::FetchInit { role, url: u } => {
                let payload = match role {
                    DashTrackRole::Primary => &v_init,
                    DashTrackRole::Audio => &a_init,
                };
                engine
                    .track_input(role, false)
                    .push(payload, now, &mut tap, &mut out)
                    .unwrap();
                assert!(engine.track_input(role, false).demux.is_at_box_boundary());
                engine.note_init_fetched(role, &u);
            }
            DashAction::FetchSegment { role, number, .. } => {
                let payload = match role {
                    DashTrackRole::Primary => &v_seg,
                    DashTrackRole::Audio => &a_seg,
                };
                engine
                    .track_input(role, false)
                    .push(payload, now, &mut tap, &mut out)
                    .unwrap();
                assert!(engine.track_input(role, false).demux.is_at_box_boundary());
                engine.note_segment_fetched(role, number).unwrap();
            }
            other => panic!("unexpected action: {other:?}"),
        }
        action = engine.next_action().unwrap();
    }
    engine.finish_eof().unwrap();

    let info = engine.combined_file_info().unwrap();
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));
    let video = &out
        .iter()
        .find(|f| matches!(f.frame, MediaFrame::Video { .. }))
        .unwrap()
        .frame;
    let audio = &out
        .iter()
        .find(|f| matches!(f.frame, MediaFrame::Audio { .. }))
        .unwrap()
        .frame;
    let origin = video_pto_ms * 1_000_000 + video_preroll_ns.max(audio_preroll_ns);
    assert_eq!(video.get_decode_timestamp_ns(), origin - video_preroll_ns);
    assert_eq!(video.get_presentation_timestamp_ns(), origin);
    assert_eq!(
        audio.get_decode_timestamp_ns(),
        origin - audio_preroll_ns + audio_delay_ms * 1_000_000
    );

    // Verify session-monotonic frame_seq and TapUnitId across both tracks!
    let seqs: Vec<u64> = out.iter().map(|f| f.frame_seq).collect();
    assert_eq!(seqs, (0..out.len() as u64).collect::<Vec<_>>());
    let unit_ids: Vec<TapUnitId> = tap
        .0
        .iter()
        .filter_map(|ev| match ev {
            TapEvent::TransportUnit {
                id,
                kind: TapTransportKind::IsobmffBox { .. },
                ..
            } => Some(*id),
            _ => None,
        })
        .collect();
    for pair in unit_ids.windows(2) {
        assert!(pair[0].0 < pair[1].0);
    }
    let lineage_seqs: Vec<u64> = tap
        .0
        .iter()
        .filter_map(|ev| match ev {
            TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) => Some(*frame_seq),
            _ => None,
        })
        .collect();
    assert_eq!(lineage_seqs, seqs);
}

fn take_segment(engine: &mut DashPullEngine, expected: &str) {
    let action = engine.next_action().unwrap();
    let DashAction::FetchSegment {
        number, url, role, ..
    } = action
    else {
        panic!("expected {expected}, got {action:?}")
    };
    assert_eq!(url.path(), expected);
    engine.note_segment_fetched(role, number).unwrap();
}

mod access_point;
mod layer_switch;
mod period_refresh;
mod recovery;
mod timeline;
