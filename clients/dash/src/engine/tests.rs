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
use httpfmp4_client::errors::HttpFmp4ClientError;
use media_core::MediaFrame;
use mp4_adapter::errors::Mp4AdapterError;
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
fn av2_dash_selects_only_effective_representation_and_rechecks_reused_init_url() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0" start="PT0S">
        <AdaptationSet contentType="audio">
          <SegmentTemplate timescale="1" initialization="audio.mp4" media="a-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="a" bandwidth="64" codecs="mp4a.40.2"/>
        </AdaptationSet>
        <AdaptationSet codecs="av02.0000M">
          <SegmentTemplate timescale="1" initialization="video.mp4" media="v-$Number$.m4s">
            <SegmentTimeline><S t="0" d="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="chosen" bandwidth="500"/>
          <Representation id="other" bandwidth="900" codecs="au02.004AZ"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut engine = DashPullEngine::new(
        DashPullMode::StandardSegments,
        Some("chosen".into()),
        Default::default(),
    );
    engine.schedule_manifest_at(&url, mpd, 0).unwrap();
    let init = url.join("video.mp4").unwrap();
    let fetch = DashAction::FetchInit {
        role: DashTrackRole::Primary,
        url: init.clone(),
    };
    assert_eq!(engine.next_action().unwrap(), fetch);
    assert_eq!(
        engine.primary.schedule.codecs,
        ManifestCodecs::parse(Some("av02.0000M")).unwrap()
    );
    engine.note_init_fetched(DashTrackRole::Primary, &init);
    let updated = mpd
        .replace("av02.0000M", "av02.bad")
        .replace("id=\"chosen\"", "id=\"chosen\" codecs=\"au02.004AH\"");
    engine.schedule_manifest_at(&url, &updated, 1000).unwrap();
    assert_eq!(engine.next_action().unwrap(), fetch);
    let selected = ManifestCodecs::parse(Some("au02.004AH")).unwrap();
    assert_eq!(engine.primary.schedule.codecs, selected);
    engine.note_init_fetched(DashTrackRole::Primary, &init);
    assert!(matches!(
        engine.schedule_manifest_at(&url, &updated.replace("au02.004AH", "au02.004AX"), 2000),
        Err(DashClientError::Mp4Adapter(
            mp4_adapter::errors::Mp4AdapterError::InvalidAv2Codec { index: 0, .. }
        ))
    ));
    assert_eq!(engine.primary.schedule.codecs, selected);
    assert_eq!(
        engine.primary.schedule.committed_init_url.as_ref(),
        Some(&init)
    );
}

#[test]
fn av2_dash_segment_base_checks_the_selected_declaration_before_index_requests() {
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    let vod = r#"<MPD type="static" profiles="on-demand" minBufferTime="PT1S">
      <Period id="p0" start="PT0S">
        <AdaptationSet mimeType="video/mp4" codecs="au02.004AH">
          <Representation id="r0" bandwidth="500">
            <BaseURL>archive.cmfv</BaseURL>
            <SegmentBase indexRange="100-199"><Initialization range="0-99"/></SegmentBase>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default());
    assert!(matches!(
        engine.schedule_manifest_at(&url, &vod.replace("004AH", "004A"), 0),
        Err(DashClientError::Mp4Adapter(
            mp4_adapter::errors::Mp4AdapterError::InvalidAv2Codec { .. }
        ))
    ));
    assert!(engine.queue.is_empty() && engine.manifest_url.is_none());
    engine.schedule_manifest_at(&url, vod, 0).unwrap();
    assert_eq!(
        engine.primary.schedule.codecs,
        ManifestCodecs::parse(Some("au02.004AH")).unwrap()
    );
    assert!(matches!(
        engine.next_action(),
        Ok(DashAction::FetchRangedInit { .. })
    ));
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

fn mpeg_audio_track() -> (Bytes, Vec<u8>, Vec<u8>) {
    // MPEG-1 Layer III, 128 kb/s, 48 kHz, joint stereo.
    let mut packet = vec![0; 384];
    packet[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0x64]);
    let payload = Bytes::from(packet);
    let codec = AudioCodecCommon::MP3;
    let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
    let format = config.audio_format().unwrap();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: false,
        expect_audio: true,
        ..Default::default()
    })
    .unwrap();
    mux.push_frame(&MediaFrame::audio_config(0, config).unwrap())
        .unwrap();
    mux.push_frame(&MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            codec,
            FrameType::KeyFrame,
            format.sample_rate,
            format.sample_format,
            format.channels,
            0,
        ),
        payload: payload.clone(),
    })
    .unwrap();
    let (init, media) = split_track(mux.flush_traced().unwrap(), 0, 0);
    (payload, init, media)
}

fn mpeg_audio_manifest(codec: &str) -> String {
    format!(
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" mediaPresentationDuration="PT0.024S">
          <Period id="0">
            <AdaptationSet contentType="audio" mimeType="audio/mp4">
              <SegmentTemplate timescale="48000" initialization="init.mp4" media="seg-$Number$.m4s">
                <SegmentTimeline><S t="0" d="1152"/></SegmentTimeline>
              </SegmentTemplate>
              <Representation id="a" bandwidth="128000" codecs="{codec}" audioSamplingRate="48000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#
    )
}

fn open_mpeg_audio(url: &Url, mpd: &str, init: &[u8]) -> (DashPullEngine, CollectTap) {
    let mut engine = DashPullEngine::new(DashPullMode::AutoLowLatency, None, Default::default());
    engine.schedule_manifest_at(url, mpd, 0).unwrap();
    let DashAction::FetchInit { role, url } = engine.next_action().unwrap() else {
        panic!("missing initialization for {mpd}")
    };
    let mut tap = CollectTap::default();
    let mut out = Vec::new();
    engine
        .track_input(role, false)
        .push(init, Instant::now(), &mut tap, &mut out)
        .unwrap();
    engine.note_init_fetched(role, &url);

    // The moov declares a sample rate. Only the first packet confirms the
    // MPEG layer and channel count and can supply a decoder configuration.
    let [item] = out.as_slice() else {
        panic!("expected only track metadata for {mpd}")
    };
    let MediaFrame::Metadata { metadata, .. } = &item.frame else {
        panic!("premature MPEG audio delivery for {mpd}")
    };
    assert_eq!(metadata.audio_sample_rate, Some(48_000));
    assert_eq!(metadata.audio_codec, None);
    assert_eq!(metadata.audio_channels, None);
    let info = engine.file_info().unwrap();
    assert!(info.audio_track_id.is_some());
    assert_eq!((info.audio_codec, info.channels), (None, None));
    (engine, tap)
}

#[test]
fn isoff_live_mpeg_audio_accepts_the_oti_and_ffmpeg_layer_iii_signalling() {
    let (payload, init, media) = mpeg_audio_track();
    let url = Url::parse("https://example.org/manifest.mpd").unwrap();
    for codec in ["mp4a.6b", "mp4a.6B", "mp4a.40.34"] {
        let (mut engine, mut tap) = open_mpeg_audio(&url, &mpeg_audio_manifest(codec), &init);
        let mut out = Vec::new();
        let DashAction::FetchSegment { role, number, .. } = engine.next_action().unwrap() else {
            panic!("missing media for {codec}")
        };
        let mut input = engine.track_input(role, false);
        let (prefix, last) = media.split_at(media.len() - 1);
        input
            .push(prefix, Instant::now(), &mut tap, &mut out)
            .unwrap();
        assert!(out.is_empty());
        input
            .push(last, Instant::now(), &mut tap, &mut out)
            .unwrap();
        engine.note_segment_fetched(role, number).unwrap();
        assert_eq!(engine.next_action().unwrap(), DashAction::Finished);
        engine.finish_eof().unwrap();
        let info = engine.combined_file_info().unwrap();
        assert_eq!(info.audio_codec, Some(AudioCodecCommon::MP3));
        assert_eq!((info.sample_rate, info.channels), (Some(48_000), Some(2)));
        let [cfg, packet] = out.as_slice() else {
            panic!("expected one configuration followed by one packet for {codec}")
        };
        assert!(
            matches!(&cfg.frame, MediaFrame::AudioConfig { config, .. } if matches!(config.as_ref(), AudioConfig::Mp3(_)))
        );
        assert!(matches!(&packet.frame, MediaFrame::Audio { payload: p, .. } if p == &payload));
        assert_eq!(
            cfg.frame.get_decode_timestamp_ns(),
            packet.frame.get_decode_timestamp_ns()
        );
    }
}

#[test]
fn isoff_live_mpeg_audio_rejects_a_bad_first_packet_without_publishing_config() {
    let (payload, init, mut media) = mpeg_audio_track();
    let url = Url::parse("https://example.org/manifest-isoff.mpd").unwrap();
    let (mut engine, mut tap) = open_mpeg_audio(&url, &mpeg_audio_manifest("mp4a.40.34"), &init);
    let DashAction::FetchSegment { role, .. } = engine.next_action().unwrap() else {
        panic!("missing media")
    };
    assert!(media.ends_with(&payload));
    let start = media.len() - payload.len();
    media[start] = 0; // Break the first MPEG audio sync word.
    let mut out = Vec::new();
    let err = engine
        .track_input(role, false)
        .push(&media, Instant::now(), &mut tap, &mut out)
        .unwrap_err();
    assert!(matches!(
        err,
        HttpFmp4ClientError::Mp4Adapter(Mp4AdapterError::DecodeAudioSample(_))
    ));
    assert!(out.is_empty());
    let info = engine.file_info().unwrap();
    assert_eq!((info.audio_codec, info.channels), (None, None));
}

#[test]
fn isoff_live_mpeg_audio_readmission_checks_a_changed_manifest_at_the_same_url() {
    let (_, init, _) = mpeg_audio_track();
    let url = Url::parse("https://example.org/manifest-isoff.mpd").unwrap();
    let original = mpeg_audio_manifest("mp4a.6b");
    for changed in [
        mpeg_audio_manifest("mp4a.69"),
        mpeg_audio_manifest("mp4a.6b.extra"),
        mpeg_audio_manifest("mp4a.40.2"),
        original.replace("audio/mp4", "audio/webm"),
        original.replace(
            "isoff-live:2011",
            "isoff-live:2011,urn:mpeg:dash:profile:cmaf:2019",
        ),
        original.replace("isoff-live:2011", "isoff-on-demand:2011"),
        original.replace(
            "<SegmentTemplate ",
            r#"<SegmentTemplate availabilityTimeComplete="false" "#,
        ),
    ] {
        let (mut engine, mut tap) = open_mpeg_audio(&url, &original, &init);
        engine.schedule_manifest_at(&url, &changed, 0).unwrap();
        let DashAction::FetchInit { role, .. } = engine.next_action().unwrap() else {
            panic!("initialization was not revalidated for {changed}")
        };
        let mut out = Vec::new();
        let err = engine
            .track_input(role, false)
            .push(&init, Instant::now(), &mut tap, &mut out)
            .unwrap_err();
        assert!(
            matches!(
                err,
                HttpFmp4ClientError::Mp4Adapter(
                    Mp4AdapterError::DashAudioDescription { .. }
                        | Mp4AdapterError::UnsupportedCodec(_)
                )
            ),
            "{changed}: {err:?}"
        );
        assert!(out.is_empty());
        assert!(engine.primary.schedule.committed_init_url.is_none());
    }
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
                assert!(
                    engine
                        .track_input(role, false)
                        .track
                        .demux
                        .is_at_box_boundary()
                );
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
                assert!(
                    engine
                        .track_input(role, false)
                        .track
                        .demux
                        .is_at_box_boundary()
                );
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

#[test]
fn encrypted_mpd_fails_fast_event_stream_dedups_and_segment_base_schedules_sidx() {
    use base64::Engine as _;
    use mp4_formats::{
        boxes::{SegmentIndexBox, SegmentIndexReference},
        fourcc::FourCC,
        header::{FullBoxHeader, encode_box},
    };

    let url = Url::parse("http://example.test/manifest.mpd").unwrap();
    let encrypted_mpd = r#"<MPD type="static" profiles="on-demand" minBufferTime="PT1S">
      <Period id="p0">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>
          <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
          <Representation id="v" bandwidth="500"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut enc = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    assert!(matches!(
        enc.schedule_manifest_at(&url, encrypted_mpd, 0),
        Err(DashClientError::EncryptedStream)
    ));

    let payload_b64 = base64::engine::general_purpose::STANDARD.encode(b"\xFC\x30\x11");
    let event_mpd = format!(
        r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S">
      <Period id="p0" start="PT0S">
        <EventStream schemeIdUri="urn:scte:scte35:2013:bin" value="1" timescale="1000">
          <Event id="77" presentationTime="2500" duration="10000">{payload_b64}</Event>
        </EventStream>
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="v" bandwidth="500"/>
        </AdaptationSet>
      </Period>
    </MPD>"#
    );
    let mut ev_eng = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    ev_eng.schedule_manifest_at(&url, &event_mpd, 1000).unwrap();
    let frame = ev_eng
        .take_pending_metadata()
        .expect("expected EventStream metadata");
    let MediaFrame::Metadata {
        timestamp_nano,
        metadata,
    } = frame
    else {
        panic!("expected Metadata frame");
    };
    assert_eq!(timestamp_nano, 2_500_000_000);
    let ev = metadata.timed_event.expect("expected timed_event");
    assert_eq!(ev.id, 77);
    assert_eq!(ev.duration_ns, Some(10_000_000_000));
    assert_eq!(&ev.message_data[..], b"\xFC\x30\x11");
    assert!(ev_eng.take_pending_metadata().is_none());

    ev_eng.schedule_manifest_at(&url, &event_mpd, 2000).unwrap();
    assert!(ev_eng.take_pending_metadata().is_none());

    let sidx = encode_box(
        FourCC::SIDX,
        &SegmentIndexBox {
            full_header: FullBoxHeader::new(1, 0),
            reference_id: 1,
            timescale: 1000,
            earliest_presentation_time: 0,
            first_offset: 0,
            references: vec![
                SegmentIndexReference {
                    reference_type: false,
                    referenced_size: 120,
                    subsegment_duration: 1000,
                    starts_with_sap: true,
                    sap_type: 1,
                    sap_delta_time: 0,
                },
                SegmentIndexReference {
                    reference_type: false,
                    referenced_size: 80,
                    subsegment_duration: 1000,
                    starts_with_sap: true,
                    sap_type: 1,
                    sap_delta_time: 0,
                },
            ],
        },
    )
    .unwrap();
    let sidx_end = 100 + sidx.len() as u64 - 1;
    let vod_mpd = format!(
        r#"<MPD type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S">
      <Period id="p0" start="PT0S">
        <AdaptationSet id="1" mimeType="video/mp4">
          <Representation id="r0" bandwidth="500000">
            <BaseURL>archive.cmfv</BaseURL>
            <SegmentBase indexRange="100-{sidx_end}" indexRangeExact="true">
              <Initialization range="0-99"/>
            </SegmentBase>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#
    );
    let mut vod = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    vod.schedule_manifest_at(&url, &vod_mpd, 0).unwrap();
    assert_eq!(
        vod.next_action().unwrap(),
        DashAction::FetchRangedInit {
            role: DashTrackRole::Primary,
            url: Url::parse("http://example.test/archive.cmfv").unwrap(),
            byte_range: ByteSliceRange {
                offset: 0,
                length: 100,
            },
        }
    );
    let DashAction::FetchSegmentIndex {
        role,
        url: archive_url,
        byte_range: idx_br,
    } = vod.next_action().unwrap()
    else {
        panic!("expected FetchSegmentIndex");
    };
    vod.schedule_segment_base_index(role, &archive_url, idx_br, &sidx)
        .unwrap();
    assert_eq!(
        vod.next_action().unwrap(),
        DashAction::FetchRangedSegment {
            role: DashTrackRole::Primary,
            url: archive_url.clone(),
            number: 1,
            byte_range: ByteSliceRange {
                offset: sidx_end + 1,
                length: 120,
            },
        }
    );
    assert_eq!(
        vod.next_action().unwrap(),
        DashAction::FetchRangedSegment {
            role: DashTrackRole::Primary,
            url: archive_url,
            number: 2,
            byte_range: ByteSliceRange {
                offset: sidx_end + 1 + 120,
                length: 80,
            },
        }
    );
    assert_eq!(vod.next_action().unwrap(), DashAction::Finished);
}

#[tokio::test]
async fn segment_base_rejects_http_200_full_file_response() {
    use crate::client::{DashClient, DashClientConfig};
    use client_utils::{http::native::NativeHttp1Backend, sink::frame_channel};

    let vod_mpd = br#"<MPD type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S">
      <Period id="p0" start="PT0S">
        <AdaptationSet id="1" mimeType="video/mp4">
          <Representation id="r0" bandwidth="500000">
            <BaseURL>archive.cmfv</BaseURL>
            <SegmentBase indexRange="10-20" indexRangeExact="true">
              <Initialization range="0-9"/>
            </SegmentBase>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/manifest.mpd",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let responses = [
        ("/manifest.mpd", vod_mpd.as_slice()),
        ("/archive.cmfv", b"FULL_FILE_INSTEAD_OF_206".as_slice()),
    ];
    let server = client_utils::http::serve_get_responses(listener, &responses);
    let (mut sink, _rx) = frame_channel(8);
    let client = DashClient::<NativeHttp1Backend>::new(DashClientConfig::default());
    let ((), res) = tokio::join!(server, client.pull_into_sink(&url, &mut sink));
    assert!(
        matches!(
            res,
            Err(DashClientError::UnexpectedHttpStatus { status: 200 })
        ),
        "expected HTTP 200 rejection on SegmentBase range request, got {res:?}"
    );
}

#[test]
fn dash_subtitle_scope_period_reset_and_segment_base_static_interleave() {
    use mp4_formats::{
        boxes::{SegmentIndexBox, SegmentIndexReference},
        fourcc::FourCC,
        header::{FullBoxHeader, encode_box},
    };

    // 1. Dynamic SegmentBase MPD rejected.
    let dyn_mpd = r#"<MPD type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" availabilityStartTime="2026-01-01T00:00:00Z">
      <Period id="p0" start="PT0S">
        <AdaptationSet id="1" mimeType="video/mp4">
          <Representation id="r0" bandwidth="500000">
            <BaseURL>live.cmfv</BaseURL>
            <SegmentBase indexRange="10-20" indexRangeExact="true"/>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let url = Url::parse("http://example.com/manifest.mpd").unwrap();
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    assert!(matches!(
        e.schedule_manifest_at(&url, dyn_mpd, 0),
        Err(DashClientError::InvalidManifest(
            crate::errors::ManifestError::DynamicSegmentBase
        ))
    ));

    // 2. Dual-track static SegmentBase interleaves A/V subsegments by timestamp.
    let dual_mpd = r#"<MPD type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S" mediaPresentationDuration="PT4S">
      <Period id="p0" start="PT0S">
        <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
          <Representation id="v" bandwidth="500000">
            <BaseURL>v.mp4</BaseURL>
            <SegmentBase indexRange="0-51" indexRangeExact="true"/>
          </Representation>
        </AdaptationSet>
        <AdaptationSet id="2" contentType="audio" mimeType="audio/mp4">
          <Representation id="a" bandwidth="64000">
            <BaseURL>a.mp4</BaseURL>
            <SegmentBase indexRange="0-51" indexRangeExact="true"/>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    e.schedule_manifest_at(&url, dual_mpd, 0).unwrap();
    let mk_sidx = |id: u32, refs: &[(u32, u32)]| {
        encode_box(
            FourCC::SIDX,
            &SegmentIndexBox {
                full_header: FullBoxHeader::new(0, 0),
                reference_id: id,
                timescale: 1_000,
                earliest_presentation_time: 0,
                first_offset: 0,
                references: refs
                    .iter()
                    .map(|&(sz, dur)| SegmentIndexReference {
                        reference_type: false,
                        referenced_size: sz,
                        subsegment_duration: dur,
                        starts_with_sap: true,
                        sap_type: 1,
                        sap_delta_time: 0,
                    })
                    .collect(),
            },
        )
        .unwrap()
    };
    let v_url = Url::parse("http://example.com/v.mp4").unwrap();
    let a_url = Url::parse("http://example.com/a.mp4").unwrap();
    let range = ByteSliceRange {
        offset: 0,
        length: 52,
    };
    // Video starts at 0ms, 2000ms; Audio starts at 0ms, 1000ms, 2000ms.
    e.schedule_segment_base_index(
        DashTrackRole::Primary,
        &v_url,
        range,
        &mk_sidx(1, &[(100, 2000), (100, 2000)]),
    )
    .unwrap();
    e.schedule_segment_base_index(
        DashTrackRole::Audio,
        &a_url,
        range,
        &mk_sidx(2, &[(50, 1000), (50, 1000), (50, 1000)]),
    )
    .unwrap();
    let mut seq = Vec::new();
    while let Ok(act) = e.next_action() {
        match act {
            DashAction::FetchRangedSegment { role, number, .. } => seq.push((role, number)),
            DashAction::Finished => break,
            _ => {}
        }
    }
    assert_eq!(
        seq,
        vec![
            (DashTrackRole::Primary, 1), // t=0
            (DashTrackRole::Audio, 1),   // t=0
            (DashTrackRole::Audio, 2),   // t=1000
            (DashTrackRole::Primary, 2), // t=2000
            (DashTrackRole::Audio, 3),   // t=2000
        ]
    );

    // 2b. <SegmentBase> sidx expansion charges against mpd_remaining_budget.
    let mut over_single = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let too_many_refs: Vec<(u32, u32)> = vec![(100, 1000); MAX_MANIFEST_EXPANDED_SEGMENTS + 1];
    let err = over_single
        .schedule_segment_base_index(
            DashTrackRole::Primary,
            &v_url,
            range,
            &mk_sidx(1, &too_many_refs),
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            DashClientError::ManifestBudgetExceeded {
                limit: MAX_MANIFEST_EXPANDED_SEGMENTS
            }
        ),
        "unexpected error: {err:?}"
    );
    assert!(over_single.pending_segment_base_entries.is_empty());

    let mut over_multi = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    over_multi.pending_sidx_count = 2;
    over_multi
        .schedule_segment_base_index(
            DashTrackRole::Primary,
            &v_url,
            range,
            &mk_sidx(1, &vec![(100, 1000); 2_500]),
        )
        .unwrap();
    let err = over_multi
        .schedule_segment_base_index(
            DashTrackRole::Audio,
            &a_url,
            range,
            &mk_sidx(2, &vec![(50, 1000); 2_500]),
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            DashClientError::ManifestBudgetExceeded {
                limit: MAX_MANIFEST_EXPANDED_SEGMENTS
            }
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(over_multi.pending_segment_base_entries.len(), 2_500);
    assert_eq!(
        over_multi.mpd_remaining_budget,
        MAX_MANIFEST_EXPANDED_SEGMENTS - 2_500
    );

    // 3. Cross-origin subtitle URL rejected by http_scope.
    let sub_mpd = r#"<MPD type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period id="p0" start="PT0S">
        <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
          <Representation id="v" bandwidth="500000">
            <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
          </Representation>
        </AdaptationSet>
        <AdaptationSet id="2" contentType="text" mimeType="application/mp4" codecs="wvtt">
          <Representation id="s" bandwidth="4000">
            <BaseURL>https://evil.example/sub/</BaseURL>
            <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="sub_init.mp4" media="sub_$Number$.m4s"/>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let client = client_utils::http::HttpClient::<client_utils::http::DefaultHttpBackend>::new(
        Default::default(),
        &url,
    )
    .unwrap();
    let scope = client.scope().clone();
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    )
    .with_pull_subtitles(true)
    .with_http_scope(scope);
    assert!(e.schedule_manifest_at(&url, sub_mpd, 0).is_err());

    // 4. Period transition clears cached DashSubtitleState.
    let same_origin_p0 = r#"<MPD type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p0" start="PT0S">
        <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
          <Representation id="v" bandwidth="500000">
            <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
          </Representation>
        </AdaptationSet>
        <AdaptationSet id="2" contentType="text" mimeType="application/mp4" codecs="wvtt">
          <Representation id="s" bandwidth="4000">
            <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="sub_init.mp4" media="sub_$Number$.m4s"/>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let p1_no_sub = r#"<MPD type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" availabilityStartTime="1970-01-01T00:00:00Z">
      <Period id="p1" start="PT10S">
        <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
          <Representation id="v" bandwidth="500000">
            <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init1.mp4" media="seg1_$Number$.m4s"/>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let mut e = DashPullEngine::new(
        DashPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    )
    .with_pull_subtitles(true);
    e.schedule_manifest_at(&url, same_origin_p0, 0).unwrap();
    assert!(e.subtitle.is_some());
    e.schedule_manifest_at(&url, p1_no_sub, 10_000_000_000)
        .unwrap();
    assert!(e.subtitle.is_none());
}

#[test]
fn subtitle_reload_keeps_long_dvr_prefix_and_resets_on_rendition_change() {
    let mut engine = DashPullEngine::new(DashPullMode::StandardSegments, None, Default::default())
        .with_pull_subtitles(true);
    let url = Url::parse("https://example.org/subtitles.mpd").unwrap();
    let mpd = r#"<MPD type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" mediaPresentationDuration="PT1025S">
        <Period id="p0" start="PT0S">
            <AdaptationSet id="1" contentType="video" mimeType="video/mp4">
                <Representation id="v" bandwidth="500000">
                    <SegmentTemplate timescale="1" duration="1025" initialization="init.mp4" media="v_$Number$.m4s"/>
                </Representation>
            </AdaptationSet>
            <AdaptationSet id="2" contentType="text" mimeType="application/mp4" codecs="wvtt">
                <Representation id="sub" bandwidth="4000">
                    <SegmentTemplate timescale="1" duration="1" startNumber="1" initialization="sub.mp4" media="s_$Number$.m4s"/>
                </Representation>
            </AdaptationSet>
        </Period>
    </MPD>"#;
    engine.schedule_manifest_at(&url, mpd, 0).unwrap();
    engine.schedule_manifest_at(&url, mpd, 0).unwrap();
    let (init, _, init_url) = engine.take_pending_subtitle_fetch().unwrap();
    assert!(init);
    engine.note_subtitle_init_fetched(&init_url);
    for expected in 1..=1025 {
        let (init, number, _) = engine.take_pending_subtitle_fetch().unwrap();
        assert!(!init);
        assert_eq!(number, expected);
        engine.note_subtitle_segment_fetched(number);
    }
    for _ in 0..2 {
        engine.schedule_manifest_at(&url, mpd, 0).unwrap();
        assert!(engine.take_pending_subtitle_fetch().is_none());
    }
    engine
        .schedule_manifest_at(&url, &mpd.replace("id=\"sub\"", "id=\"other\""), 0)
        .unwrap();
    assert!(engine.take_pending_subtitle_fetch().unwrap().0);
    assert_eq!(engine.take_pending_subtitle_fetch().unwrap().1, 1);
}
