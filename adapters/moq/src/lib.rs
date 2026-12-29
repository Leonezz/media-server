//! Pure synchronous Sans-I/O media frame remuxing engines bridging `StreamCenter` [`MediaFrame`]
//! and IETF Media over QUIC (`MSF` Catalog + `LOC` Low Overhead Media Container).

pub mod codec_bridge;
pub mod egress;
pub mod errors;
pub mod ingest;

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use codec_av1::seq::Av1ColorConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
            SampleFormat, SampleRate,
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
    use moq_formats::{
        codec_id::WebCodecsCodec,
        loc::{LOC_MICROSECOND_TIMESCALE, LocProperty, VideoFrameMarking},
        msf::{
            MsfCatalog, MsfCatalogDocument, MsfInitSource, MsfPackaging, MsfTrack, MsfTrackRole,
        },
        primitives::{FullTrackName, GroupId, Location, ObjectId, TrackNamespace},
    };
    use wire_codec::WireDecode;

    use crate::{
        egress::{MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind},
        ingest::MoqIngestEngine,
    };

    fn full(name: impl AsRef<[u8]>) -> FullTrackName {
        FullTrackName::new(TrackNamespace(vec![]), name)
    }

    impl MoqIngestEngine {
        // Independent test snapshots always occupy Object 0 of a new group.
        fn snapshot(
            &mut self,
            raw: &[u8],
        ) -> crate::errors::MoqAdapterResult<Vec<crate::ingest::MoqIngestItem>> {
            self.snapshot_at(std::time::Instant::now(), raw)
        }

        fn delta_at(
            &mut self,
            now: std::time::Instant,
            raw: &[u8],
        ) -> crate::errors::MoqAdapterResult<Vec<crate::ingest::MoqIngestItem>> {
            let last = self.last_catalog_location().unwrap();
            self.on_media_object_at(
                now,
                &full("catalog"),
                last.group,
                ObjectId(last.object.0 + 1),
                &[],
                Bytes::copy_from_slice(raw),
            )
        }

        fn snapshot_at(
            &mut self,
            now: std::time::Instant,
            raw: &[u8],
        ) -> crate::errors::MoqAdapterResult<Vec<crate::ingest::MoqIngestItem>> {
            let group = self
                .last_catalog_location()
                .map_or(GroupId(0), |last| last.group.next());
            self.on_media_object_at(
                now,
                &full("catalog"),
                group,
                ObjectId(0),
                &[],
                Bytes::copy_from_slice(raw),
            )
        }
    }

    // Baseline 64x64 H.264 SPS & PPS test vectors
    const TEST_SPS_NALU: &[u8] = &[
        0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x01, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x42, 0x99, 0x60,
    ];
    const TEST_PPS_NALU: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];
    const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const TEST_NON_IDR_NALU: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];

    /// Run with `cargo test -p moq-adapter --release moq_payload_throughput -- --ignored --nocapture`.
    /// Count only full payload allocations, excluding the common vectors of NAL descriptors.
    #[test]
    #[ignore = "manual copy/throughput comparison"]
    fn moq_payload_throughput() {
        use std::{hint::black_box, time::Instant};

        const NAL_LEN: usize = 64 * 1024;
        const OBJECTS: usize = 4096;
        for (codec, header) in [("AVC", &[0x41u8][..]), ("HEVC", &[0x02, 0x01][..])] {
            let mut raw = vec![0x55; NAL_LEN + 4];
            raw[..4].copy_from_slice(&(NAL_LEN as u32).to_be_bytes());
            raw[4..4 + header.len()].copy_from_slice(header);
            let input = Bytes::from(raw);
            let expected = &input[4 + header.len()..];
            // Keep parsing identical to isolate the former &[u8] -> Bytes copy at the adapter boundary.
            let parse = |copy: bool| {
                let payload = if copy {
                    Bytes::copy_from_slice(black_box(&input))
                } else {
                    black_box(&input).clone()
                };
                match codec {
                    "AVC" => {
                        crate::codec_bridge::parse_h264_payload(
                            payload,
                            Some(4),
                            &mut Default::default(),
                        )
                        .unwrap()
                        .0
                        .remove(0)
                        .body
                    }
                    _ => {
                        crate::codec_bridge::parse_hevc_payload(payload, Some(4))
                            .unwrap()
                            .0
                            .remove(0)
                            .payload
                    }
                }
            };
            for copy in [true, false] {
                assert_eq!(parse(copy), expected);
                let mut samples = [0u128; 5];
                for sample in &mut samples {
                    let mut allocated = 0;
                    let begin = Instant::now();
                    for _ in 0..OBJECTS {
                        let body = black_box(parse(copy));
                        allocated += usize::from(body.as_ptr() != expected.as_ptr());
                    }
                    *sample = begin.elapsed().as_nanos();
                    assert_eq!(allocated, if copy { OBJECTS } else { 0 });
                }
                samples.sort_unstable();
                let allocations = if copy { OBJECTS } else { 0 };
                let copied = allocations * input.len();
                let objects_per_second = OBJECTS as u128 * 1_000_000_000 / samples[2].max(1);
                eprintln!(
                    "{codec} copy={copy} objects={OBJECTS} allocations={allocations} copied_bytes={copied} objects_per_second={objects_per_second}"
                );
            }
        }
    }

    fn make_test_video_config() -> VideoConfig {
        let sps_nalu = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
        let pps_nalu = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
        VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap())
    }

    fn test_avc_keyframe() -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(TEST_IDR_NALU).unwrap()],
            },
        }
    }

    #[test]
    fn independent_catalog_cadence_and_object_initialization_survive_late_join() {
        let now = std::time::Instant::now();
        let mut sender = MoqEgressEngine::with_initial_group(1, GroupId(42));
        sender
            .push_frame(
                now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    layer_id: None,
                    config: Box::new(make_test_video_config()),
                },
            )
            .unwrap();
        let video = MoqStandardTrackKind::Video;
        let catalog = MoqStandardTrackKind::Catalog;
        let extract = |o: &crate::egress::PackagedMoqObject| {
            let MsfCatalogDocument::Snapshot(s) =
                MsfCatalogDocument::from_json_slice(&o.payload).unwrap()
            else {
                panic!()
            };
            assert!(s.is_complete.is_none());
            assert_eq!(
                o.catalog_for_inspection().unwrap().unwrap(),
                s.encode_for_inspection().unwrap()
            );
            assert_eq!(s.tracks[0].media_role(), Some(MsfTrackRole::Video));
            assert_eq!(
                s.tracks[0].bitrate,
                Some(crate::codec_bridge::VIDEO_BYTES_PER_SECOND as u64 * 8)
            );
            s
        };
        let mut mismatched = test_avc_keyframe();
        if let MediaFrame::Video { payload, .. } = &mut mismatched {
            *payload = VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(b"mismatched"),
            };
        }
        assert!(sender.push_frame(now, &mismatched).is_err());
        assert_eq!(sender.largest_location(video), None);
        let before = extract(sender.latest_catalog_object().unwrap());
        assert_eq!(before.tracks[0].role, None);
        assert_eq!(before.tracks[0].framerate, None);
        let mut delta = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(40_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(TEST_NON_IDR_NALU).unwrap()],
            },
        };
        assert!(sender.push_frame(now, &delta).is_err());
        assert_eq!(sender.largest_location(video), None);
        sender.push_frame(now, &test_avc_keyframe()).unwrap();
        sender.push_frame(now, &delta).unwrap();
        delta.set_decode_timestamp_ms(80);
        delta.set_presentation_timestamp_ms(80);
        sender.push_frame(now, &delta).unwrap();
        assert_eq!(
            sender.latest_catalog_object().unwrap().group_id,
            GroupId(42)
        );
        let initial = sender.latest_cached_group(video);
        assert_eq!(initial.len(), 3);
        assert!(initial.iter().all(|obj| {
            obj.properties.iter().any(
                |p| matches!(p,LocProperty::Timescale(n) if n.get()==LOC_MICROSECOND_TIMESCALE),
            )
        }));
        assert_eq!(initial[0].group_id, GroupId(42));
        assert_eq!(initial[1].object_id, ObjectId(1));
        assert!(
            initial[0]
                .properties
                .iter()
                .any(|p| matches!(p, LocProperty::VideoConfig(_)))
        );
        assert!(
            !initial[1]
                .properties
                .iter()
                .any(|p| matches!(p, LocProperty::VideoConfig(_)))
        );
        let mut next = test_avc_keyframe();
        let MediaFrame::Video { frame_info, .. } = &mut next else {
            unreachable!()
        };
        frame_info.timestamp = MediaFrameTimestamp::with_timestamp_ms(120);
        sender.push_frame(now, &next).unwrap();
        let current = sender.latest_catalog_object().unwrap();
        assert_eq!(current.group_id, GroupId(43));
        assert_eq!(
            sender.evicted_through(catalog),
            Some(Location {
                group: GroupId(42),
                object: ObjectId(0)
            })
        );
        let updated = extract(current);
        assert_eq!(updated.tracks[0].role, Some(MsfTrackRole::Video));
        assert_eq!(updated.tracks[0].framerate, Some(25.));
        let late = sender.latest_cached_group(video);
        assert_eq!(late.len(), 1);
        assert_eq!(
            sender.evicted_through(video),
            Some(initial.last().unwrap().location())
        );
        assert_eq!(
            sender.cached_range(video),
            Some((late[0].location(), late[0].location()))
        );
        assert_eq!(late[0].group_id, GroupId(43));
        assert_eq!(late[0].object_id, ObjectId(0));
        let mut receiver = MoqIngestEngine::new();
        receiver
            .on_media_object(
                &full("catalog"),
                current.group_id,
                current.object_id,
                &current.properties,
                current.payload.clone(),
            )
            .unwrap();
        let result = receiver
            .on_media_object(
                &full("video"),
                late[0].group_id,
                late[0].object_id,
                &late[0].properties,
                late[0].payload.clone(),
            )
            .unwrap();
        assert!(matches!(
            result.as_slice(),
            [
                crate::ingest::MoqIngestItem {
                    frame: MediaFrame::VideoConfig { .. },
                    ..
                },
                crate::ingest::MoqIngestItem {
                    frame: MediaFrame::Video { .. },
                    ..
                }
            ]
        ));
    }

    #[test]
    fn catalog_prefers_metadata_and_ignores_a_stretched_first_video_interval() {
        // FFmpeg low-delay MP4 with Opus and -use_editlist 0. The first
        // interval is 42.5 ms, followed by 148 intervals of 40 ms.
        for declared in [None, Some(f64::NAN), Some(60_000. / 2401.)] {
            let now = std::time::Instant::now();
            let mut engine = MoqEgressEngine::default();
            if let Some(rate) = declared {
                engine
                    .push_frame(
                        now,
                        &MediaFrame::Metadata {
                            timestamp_nano: 0,
                            metadata: Box::new(media_core::StreamMetadata {
                                frame_rate: Some(rate),
                                ..Default::default()
                            }),
                        },
                    )
                    .unwrap();
            }
            engine
                .push_frame(
                    now,
                    &MediaFrame::VideoConfig {
                        timestamp_nano: 0,
                        layer_id: None,
                        config: Box::new(make_test_video_config()),
                    },
                )
                .unwrap();
            let mut frame = test_avc_keyframe();
            let explicit = declared.filter(|fps| fps.is_finite());
            for i in 0..150 {
                let dts = if i == 0 {
                    0
                } else {
                    2_500_000 + i * 40_000_000
                };
                // Also exercise reordered PTS: LOC must retain presentation time.
                let pts = (i ^ 1) * 40_000_000;
                frame.set_decode_timestamp_ns(dts);
                frame.set_presentation_timestamp_ns(pts);
                let events = engine.push_frame(now, &frame).unwrap();
                assert!(events.iter().any(|event| matches!(event,
                    MoqEgressEvent::Object(obj) if obj.track == MoqStandardTrackKind::Video
                        && obj.properties.contains(&LocProperty::Timestamp(pts / 1000))
                )));
                let current = engine.latest_catalog_object().unwrap();
                // No transient 23.5294 snapshot and no per-frame catalog churn.
                assert_eq!(
                    current.group_id,
                    GroupId(u64::from(explicit.is_none() && i >= 3))
                );
            }
            let MsfCatalogDocument::Snapshot(catalog) = MsfCatalogDocument::from_json_slice(
                &engine.latest_catalog_object().unwrap().payload,
            )
            .unwrap() else {
                panic!()
            };
            let fps = catalog.tracks[0].framerate.unwrap();
            assert!((fps - explicit.unwrap_or(25.)).abs() < 1e-10);
        }
    }

    #[test]
    fn exhausted_group_is_not_reused_or_closed_twice() {
        let now = std::time::Instant::now();
        let mut engine = MoqEgressEngine::with_initial_group(1, GroupId(u64::MAX));
        engine
            .push_frame(
                now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    layer_id: None,
                    config: Box::new(make_test_video_config()),
                },
            )
            .unwrap();
        engine.push_frame(now, &test_avc_keyframe()).unwrap();
        let before = engine.latest_cached_group(MoqStandardTrackKind::Video);
        assert!(matches!(
            engine.push_frame(now, &test_avc_keyframe()),
            Err(crate::errors::MoqAdapterError::LocationExhausted)
        ));
        assert_eq!(
            engine.latest_cached_group(MoqStandardTrackKind::Video),
            before
        );
    }

    #[test]
    fn catalog_references_four_byte_object_initialization_without_mutating_source() {
        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::default();
        for width in [1u8, 2, 4] {
            let mut config = make_test_video_config();
            let VideoConfig::H264(cfg) = &mut config else {
                unreachable!()
            };
            cfg.avc_decoder_configuration_record
                .as_mut()
                .unwrap()
                .length_size_minus_one = width - 1;
            let frame = MediaFrame::VideoConfig {
                timestamp_nano: 0,
                layer_id: None,
                config: Box::new(config),
            };
            egress.push_frame(now, &frame).unwrap();
            let cat = egress.latest_catalog_object().unwrap();
            let MsfCatalogDocument::Snapshot(cat) =
                MsfCatalogDocument::from_json_slice(&cat.payload).unwrap()
            else {
                unreachable!()
            };
            assert!(matches!(
                cat.init_source(&cat.tracks[0]).unwrap(),
                Some(MsfInitSource::ObjectProperty(LocProperty::ID_VIDEO_CONFIG))
            ));
            assert_eq!(cat.is_complete, None);
            let events = egress.push_frame(now, &test_avc_keyframe()).unwrap();
            let Some(MoqEgressEvent::Object(obj)) = events.last() else {
                unreachable!()
            };
            assert!(
                obj.properties
                    .iter()
                    .any(|prop| matches!(prop,LocProperty::VideoConfig(bytes) if bytes[4]&3==3))
            );
            assert_eq!(obj.payload.len(), 9);
            assert_eq!(&obj.payload[..4], &[0, 0, 0, 5]);
            assert_eq!(&obj.payload[4..], TEST_IDR_NALU);
            assert!(
                crate::codec_bridge::parse_h264_payload(
                    obj.payload.clone(),
                    Some(2),
                    &mut Default::default()
                )
                .is_err()
            );
            let MediaFrame::VideoConfig { config, .. } = frame else {
                unreachable!()
            };
            assert_eq!(config.nalu_length_size(), Some(width));
        }
    }

    #[test]
    fn audio_groups_are_never_reused_when_video_arrives_late() {
        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::new(4);
        let audio = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0x84, 0xff, 0xfe]),
        };
        for _ in 0..51 {
            egress.push_frame(now, &audio).unwrap();
        }
        egress
            .push_frame(
                now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    layer_id: None,
                    config: Box::new(make_test_video_config()),
                },
            )
            .unwrap();
        let mut endings = vec![];
        for index in 0..3 {
            for event in egress.push_frame(now, &test_avc_keyframe()).unwrap() {
                if let MoqEgressEvent::GroupEnded {
                    track: MoqStandardTrackKind::Audio,
                    group_id,
                } = event
                {
                    assert_eq!(index, 0);
                    endings.push(group_id.0);
                }
            }
        }
        assert_eq!(endings, [1]);
        egress.push_frame(now, &audio).unwrap();
        let objects = egress.fetch_window(
            MoqStandardTrackKind::Audio,
            Location {
                group: GroupId(0),
                object: ObjectId(49),
            },
            Location {
                group: GroupId(2),
                object: ObjectId(0),
            },
        );
        assert_eq!(
            objects
                .objects()
                .iter()
                .map(|o| (o.group_id.0, o.object_id.0))
                .collect::<Vec<_>>(),
            [(0, 49), (1, 0), (2, 0)]
        );
    }

    #[test]
    fn conflicting_parameter_sets_do_not_install_an_unannounced_codec() {
        let now = std::time::Instant::now();
        let mut engine = MoqEgressEngine::default();
        let mut bad = make_test_video_config();
        let VideoConfig::H264(cfg) = &mut bad else {
            unreachable!()
        };
        cfg.sps.as_mut().unwrap().seq_parameter_set_id += 1;
        assert!(
            engine
                .push_frame(
                    now,
                    &MediaFrame::VideoConfig {
                        timestamp_nano: 0,
                        layer_id: None,
                        config: Box::new(bad),
                    }
                )
                .is_err()
        );
        assert!(engine.latest_catalog_object().is_none());
        assert!(engine.push_frame(now, &test_avc_keyframe()).is_err());
    }

    #[test]
    fn early_avc1_waits_for_length_width_and_rate_updates_keep_audio() {
        let mut ingest = MoqIngestEngine::new();
        let (audio, _) = crate::codec_bridge::build_audio_msf_track(
            &AudioConfig::Opus(OpusConfig::default()),
            Some(64000),
        )
        .unwrap();
        let (video, init) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let mut payload = (TEST_IDR_NALU.len() as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(TEST_IDR_NALU);
        let early = ingest
            .on_media_object(
                &full("video"),
                GroupId(0),
                ObjectId(0),
                &[
                    LocProperty::Timestamp(200),
                    LocProperty::CodecString(video.codec.clone().unwrap()),
                ],
                Bytes::from(payload),
            )
            .unwrap();
        assert!(early.is_empty());
        assert!(ingest.declared_media_track_names().is_empty());
        let mut snap = MsfCatalog {
            tracks: vec![audio, video],
            ..Default::default()
        };
        snap.set_inline_init_data(1, &init.unwrap()).unwrap();
        let changes = ingest
            .snapshot(
                &MsfCatalogDocument::Snapshot(snap.clone())
                    .to_json_vec()
                    .unwrap(),
            )
            .unwrap();
        assert!(
            changes
                .iter()
                .any(|item| matches!(item.frame, MediaFrame::Video { .. }))
        );
        snap.tracks[1].bitrate = Some(2500000);
        snap.tracks[1].framerate = Some(25.0);
        let changed = ingest
            .snapshot(&MsfCatalogDocument::Snapshot(snap).to_json_vec().unwrap())
            .unwrap();
        assert_eq!(changed.len(), 1);
        let MediaFrame::Metadata { metadata, .. } = &changed[0].frame else {
            panic!()
        };
        assert_eq!(metadata.audio_codec, Some(AudioCodecCommon::OPUS));
        assert_eq!(metadata.audio_data_rate, Some(64.0));
        assert_eq!(metadata.video_data_rate, Some(2500.0));
        assert_eq!(metadata.frame_rate, Some(25.0));
    }

    #[test]
    fn catalog_changes_are_atomic_and_opus_inference_is_per_track() {
        let mut ingest = MoqIngestEngine::new();
        let (a, _) = crate::codec_bridge::build_audio_msf_track(
            &AudioConfig::Opus(OpusConfig::default()),
            None,
        )
        .unwrap();
        let (v, init) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let mut second = v.clone();
        second.name = "alternate".into();
        let mut snap = MsfCatalog {
            tracks: vec![a, v, second],
            ..MsfCatalog::default()
        };
        let init = init.unwrap();
        snap.set_inline_init_data(1, &init).unwrap();
        snap.set_inline_init_data(2, &init).unwrap();
        let bytes = MsfCatalogDocument::Snapshot(snap.clone())
            .to_json_vec()
            .unwrap();
        let changes = ingest.snapshot(&bytes).unwrap();
        assert_eq!(
            changes
                .iter()
                .filter(|x| matches!(x.frame, MediaFrame::VideoConfig { .. }))
                .count(),
            2
        );
        let layers: Vec<_> = changes
            .into_iter()
            .map(|item| item.into_stream_frame())
            .filter_map(|frame| frame.video_layer().map(str::to_owned))
            .collect();
        assert_eq!(layers, ["video", "alternate"]);
        assert!(ingest.snapshot(&bytes).unwrap().is_empty());
        assert!(
            ingest
                .on_media_object(&full("catalog"),GroupId(1),ObjectId(1),&[],
                    Bytes::from_static(br#"{"generatedAt":20,"deltaUpdate":[{"op":"remove","tracks":[{"name":"audio"},{"name":"missing"}]}]}"#)
                )
                .is_err()
        );
        assert_eq!(ingest.catalog(), Some(&snap));
        let audio = Bytes::from_static(&[0x84, 0xff, 0xfe]);
        ingest
            .on_media_object(
                &full("audio"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(100_000)],
                audio.clone(),
            )
            .unwrap();
        ingest
            .on_media_object(
                &full("video"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(99_000)],
                Bytes::from_static(&[0, 0, 0, 5, 0x65, 0x88, 0x84, 0, 0x10]),
            )
            .unwrap();
        assert!(
            ingest
                .on_media_object(&full("audio"), GroupId(0), ObjectId(3), &[], audio.clone())
                .is_err()
        );
        let next = ingest
            .on_media_object(&full("audio"), GroupId(0), ObjectId(1), &[], audio.clone())
            .unwrap();
        assert!(next[0].inferred_timestamp);
        assert_eq!(next[0].frame.get_presentation_timestamp_ns(), 102_500_000);
        assert!(
            ingest
                .on_media_object(&full("audio"), GroupId(0), ObjectId(3), &[], audio)
                .is_err()
        );
    }

    #[test]
    fn test_egress_to_ingest_roundtrip_gop_boundaries_and_fetch_cache() {
        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();

        let vcfg = make_test_video_config();
        let acfg = AudioConfig::Opus(OpusConfig::default());
        let afmt = AudioFormat {
            sample_rate: SampleRate::Hz48000,
            sample_format: SampleFormat::S16,
            channels: ChannelLayout::Stereo,
        };

        let idr_nal = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
        let p_nal = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

        let input_frames = vec![
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            },
            MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(acfg),
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr_nal.clone()],
                },
            },
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    20_000_000,
                ),
                payload: Bytes::from_static(b"\x84\xff\xfe"),
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::CodedFrames,
                    MediaFrameTimestamp::with_timestamp_nano(33_333_000),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![p_nal],
                },
            },
            // Second GOP starts here -> GroupId(1)
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(66_666_000),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr_nal],
                },
            },
        ];

        let mut egress_events = Vec::new();
        for f in &input_frames {
            egress_events.extend(egress.push_frame(now, f).unwrap());
        }

        // Verify FETCH range query on Group 0..=1
        let fetched = egress.fetch_window(
            MoqStandardTrackKind::Video,
            Location {
                group: GroupId(0),
                object: ObjectId(0),
            },
            Location {
                group: GroupId(1),
                object: ObjectId(0),
            },
        );
        let fetched = fetched.objects();
        assert_eq!(fetched.len(), 3);
        assert_eq!(fetched[0].group_id, GroupId(0));
        assert_eq!(fetched[1].group_id, GroupId(0));
        assert_eq!(fetched[2].group_id, GroupId(1));

        // Feed all egress objects into ingest engine
        let mut recovered = Vec::new();
        for ev in egress_events {
            if let MoqEgressEvent::Object(obj) = ev {
                recovered.extend(
                    ingest
                        .on_media_object(
                            &full(obj.track.track_name()),
                            obj.group_id,
                            obj.object_id,
                            &obj.properties,
                            obj.payload,
                        )
                        .unwrap()
                        .into_iter()
                        .map(|item| item.frame),
                );
            }
        }

        let video_frames: Vec<_> = recovered
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .collect();
        let audio_frames: Vec<_> = recovered
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .collect();
        assert_eq!(video_frames.len(), 3);
        assert_eq!(audio_frames.len(), 1);
        assert!(video_frames[0].is_video_key_frame());
        assert!(!video_frames[1].is_video_key_frame());
        assert!(video_frames[2].is_video_key_frame());
        assert_eq!(video_frames[1].get_presentation_timestamp_ns(), 33_333_000);
        assert_eq!(audio_frames[0].get_presentation_timestamp_ns(), 20_000_000);
    }

    #[test]
    fn test_annexb_avc3_inband_sps_pps_ingest() {
        let mut annexb = Vec::new();
        annexb.extend_from_slice(&[0, 0, 0, 1]);
        annexb.extend_from_slice(TEST_SPS_NALU);
        annexb.extend_from_slice(&[0, 0, 0, 1]);
        annexb.extend_from_slice(TEST_PPS_NALU);
        annexb.extend_from_slice(&[0, 0, 1]);
        annexb.extend_from_slice(TEST_IDR_NALU);

        let parts = wire_codec::nalu::split_annexb_nalus(bytes::Bytes::copy_from_slice(&annexb));
        assert_eq!(parts.len(), 3);

        let mut ingest = MoqIngestEngine::new();
        let catalog = MsfCatalog {
            tracks: vec![MsfTrack {
                role: Some(MsfTrackRole::Video),
                codec: Some(WebCodecsCodec::Avc3 {
                    profile_idc: 0x42,
                    constraint_flags: 0xc0,
                    level_idc: 0x1e,
                }),
                width: Some(64),
                height: Some(64),
                framerate: Some(30.0),
                bitrate: Some(1_000_000),
                timescale: Some(LOC_MICROSECOND_TIMESCALE),
                render_group: Some(1.into()),
                ..MsfTrack::new("video", MsfPackaging::Loc, true)
            }],
            ..Default::default()
        };
        let cat_bytes = MsfCatalogDocument::Snapshot(catalog).to_json_vec().unwrap();
        let cat_out = ingest.snapshot(&cat_bytes).unwrap();
        assert!(cat_out.is_empty()); // No out-of-band initialization yet

        let frames = ingest
            .on_media_object(
                &full("video"),
                GroupId(0),
                ObjectId(0),
                &[
                    LocProperty::VideoFrameMarking(VideoFrameMarking::keyframe()),
                    LocProperty::Timestamp(10_000),
                ],
                Bytes::from(annexb),
            )
            .unwrap()
            .into_iter()
            .map(|item| item.frame)
            .collect::<Vec<_>>();

        // Should synthesize VideoConfig from in-band SPS/PPS + emit KeyFrame Video
        assert_eq!(frames.len(), 2);
        assert!(matches!(frames[0], MediaFrame::VideoConfig { .. }));
        assert!(frames[1].is_video_key_frame());
        assert_eq!(frames[1].get_presentation_timestamp_ns(), 10_000_000);
    }

    #[test]
    fn aac_catalog_distinguishes_hierarchical_and_sync_extension_signalling() {
        use crate::{
            codec_bridge::{build_audio_msf_track, decode_audio_config_from_track},
            errors::MoqAdapterError,
        };
        use codec_aac::mpeg4_configuration::audio_specific_config::{
            AudioSpecificConfig, audio_object_type::AudioObjectType,
        };

        for (raw, sbr, ps) in [
            (&[0x11, 0x90][..], false, false),
            (&[0x2b, 0x11, 0x88, 0], true, false),
            (&[0xeb, 0x09, 0x88, 0], true, true),
            // Backward-compatible SBR uses the same output rate but preserves the LC wrapper.
            (&[0x13, 0x10, 0x56, 0xe5, 0x98], false, false),
        ] {
            let asc = AudioSpecificConfig::parse(raw).unwrap();
            let (mut track, init) = build_audio_msf_track(&AudioConfig::from(asc), None).unwrap();
            assert_eq!(init.as_deref(), Some(raw));
            assert_eq!(track.samplerate, Some(48_000));
            assert!(matches!(
                decode_audio_config_from_track(&track, None),
                Err(MoqAdapterError::UnsupportedCodec("missing_asc"))
            ));
            for (aot, matches) in [
                (AudioObjectType::AACLC, true),
                (AudioObjectType::SBR, sbr),
                (AudioObjectType::PS, ps),
            ] {
                track.codec = Some(WebCodecsCodec::Mp4a {
                    object_type_indication: 0x40,
                    audio_object_type: Some(aot.into()),
                });
                let result = decode_audio_config_from_track(&track, init.as_deref());
                if matches {
                    assert!(
                        matches!(result, Ok(Some((_, AudioConfig::AAC(_))))),
                        "{raw:x?} {aot:?}"
                    );
                } else {
                    assert!(
                        matches!(
                            result,
                            Err(MoqAdapterError::UnsupportedCodec("audio_object_type"))
                        ),
                        "{raw:x?} {aot:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn aac_needs_a_current_catalog_before_allocating_or_caching_an_object() {
        use crate::errors::MoqAdapterError;
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

        let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        let config = MediaFrame::audio_config(0, AudioConfig::from(asc)).unwrap();
        let sample = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(b"audio"),
        };
        let now = std::time::Instant::now();
        let mut engine = MoqEgressEngine::default();
        let kind = MoqStandardTrackKind::Audio;
        for group in [GroupId(0), GroupId(1)] {
            let catalog = engine.latest_catalog_object().cloned();
            assert!(matches!(
                engine.push_frame(now, &sample),
                Err(MoqAdapterError::UnsupportedCodec("missing_audio_config"))
            ));
            assert_eq!(engine.latest_catalog_object(), catalog.as_ref());
            assert!(engine.largest_location(kind).is_none());
            assert!(engine.final_cached_group(kind).is_empty());
            engine.push_frame(now, &config).unwrap();
            engine.push_frame(now, &sample).unwrap();
            let expected = Location {
                group,
                object: ObjectId(0),
            };
            assert_eq!(engine.largest_location(kind), Some(expected));
            assert_eq!(
                engine
                    .fetch_window(kind, expected, expected)
                    .objects()
                    .len(),
                1
            );
            engine.withdraw_audio(now).unwrap();
        }
    }

    #[test]
    fn mpeg_audio_is_never_bound_to_an_aac_catalog_or_emitted_as_an_object() {
        use crate::{
            codec_bridge::{build_audio_msf_track, decode_audio_config_from_track},
            errors::MoqAdapterError,
        };
        use codec_common::audio::{Ac3Config, Mp3Config, MpegVersion};
        let (track, _) =
            build_audio_msf_track(&AudioConfig::Opus(OpusConfig::default()), None).unwrap();
        let mut track = track;
        let init = Some([0x12, 0x10].as_slice());
        track.codec = Some(WebCodecsCodec::aac_lc());
        assert!(matches!(
            decode_audio_config_from_track(&track, init),
            Ok(Some((_, AudioConfig::AAC(_))))
        ));
        for (oti, aot) in [(0x6b, None), (0x69, None), (0x40, Some(34))] {
            track.codec = Some(WebCodecsCodec::Mp4a {
                object_type_indication: oti,
                audio_object_type: aot,
            });
            assert!(matches!(
                decode_audio_config_from_track(&track, init),
                Err(MoqAdapterError::UnsupportedAudioCodec)
            ));
        }
        track.role = None;
        track.name = "t1".into();
        for id in ["mp3", ".mp3", "ac-3", "ec-3"] {
            track.codec = Some(WebCodecsCodec::Custom(id.into()));
            let mut ingest = MoqIngestEngine::new();
            let catalog = MsfCatalogDocument::Snapshot(MsfCatalog {
                tracks: vec![track.clone()],
                ..Default::default()
            });
            let err = ingest
                .snapshot(&catalog.to_json_vec().unwrap())
                .unwrap_err();
            assert!(matches!(err, MoqAdapterError::ConfigureTrack(_)));
            assert!(
                yams_diagnostics::typed_causes::<MoqAdapterError>(&err)
                    .any(|cause| matches!(cause, MoqAdapterError::UnsupportedAudioCodec))
            );
            assert!(ingest.catalog().is_none());
        }
        for cfg in [
            AudioConfig::Mp3(Mp3Config::try_new(MpegVersion::Mpeg1, 48000, 2).unwrap()),
            AudioConfig::Ac3(Ac3Config::try_new(0, 8, 0, 7, true, 10).unwrap()),
        ] {
            let now = std::time::Instant::now();
            let mut engine = MoqEgressEngine::default();
            assert!(matches!(
                engine.push_frame(now, &MediaFrame::audio_config(0, cfg).unwrap()),
                Err(MoqAdapterError::UnsupportedAudioCodec)
            ));
            assert!(engine.latest_catalog_object().is_none());
        }
    }

    #[test]
    fn catalog_errors_retain_safe_track_coordinates_and_leave_the_old_binding_live() {
        use crate::codec_bridge::{build_audio_msf_track, build_video_msf_track};
        use std::num::ParseIntError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let mut ingest = MoqIngestEngine::new();
        let (mut audio, _) =
            build_audio_msf_track(&AudioConfig::Opus(OpusConfig::default()), None).unwrap();
        let (video, _) =
            build_video_msf_track(&make_test_video_config(), None, None, None, None).unwrap();
        audio.name = "track?token=PRIVATE".to_owned();
        let catalog = MsfCatalog {
            tracks: vec![video, audio],
            ..Default::default()
        };
        let encode = |c| MsfCatalogDocument::Snapshot(c).to_json_vec().unwrap();
        ingest.snapshot(&encode(catalog.clone())).unwrap();
        let track = &catalog.tracks[1].name;
        assert!(
            matches!(ingest.track_config(&full(track)).unwrap().as_ref(), MediaFrame::AudioConfig { audio_format, .. }
            if audio_format.channels == ChannelLayout::Stereo)
        );

        for value in ["0", "256", "PRIVATE"] {
            let mut next = catalog.clone();
            next.tracks[1].channel_config = Some(value.to_owned());
            let err = ingest.snapshot(&encode(next)).unwrap_err();
            assert!(find_source::<ParseIntError>(&err).is_some());
            let report = DiagnosticReport::capture(&err);
            assert_eq!(report.code(), "moq.channel_count");
            for part in [
                "moq.configure_track",
                "index=1",
                "role=audio",
                "moq.channel_config",
            ] {
                assert!(report.to_string().contains(part), "{report}");
            }
            assert!(!format!("{err} {err:?} {report}").contains("PRIVATE"));
            assert_eq!(ingest.catalog(), Some(&catalog));
        }
        let err=ingest.snapshot(br#"{"version":"draft-02","tracks":[],"initDataList":[{"id":"one","type":"inline","data":"PRIVATE!"}]}"#).unwrap_err();
        assert_eq!(err.reason().code(), "moq.init_base64");
        assert!(find_source::<moq_formats::errors::MoqFormatError>(&err).is_some());
        assert!(!format!("{err} {err:?}").contains("PRIVATE"));

        let err = ingest
            .snapshot(
                br#"{"version":"draft-02","tracks":[
            {"name":"PRIVATE","isLive":true,"packaging":"loc"},
            {"name":"PRIVATE","isLive":true,"packaging":"loc"}
        ]}"#,
            )
            .unwrap_err();
        assert_eq!(err.reason().code(), "moq.invalid_catalog");
        assert!(!format!("{err} {err:?}").contains("PRIVATE"));
        let err = ingest
            .on_media_object(
                &full("PRIVATE"),
                GroupId(12),
                ObjectId(2),
                &[],
                Bytes::from_static(b"PRIVATE"),
            )
            .unwrap_err();
        assert_eq!(err.reason().code(), "moq.unknown_track");
        assert!(!format!("{err} {err:?}").contains("PRIVATE"));
        let frames = ingest
            .on_media_object(
                &full(track),
                GroupId(12),
                ObjectId(2),
                &[LocProperty::Timestamp(4)],
                Bytes::from_static(&[0x84, 0xff, 0xfe]),
            )
            .unwrap();
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn catalog_binding_rename_retires_the_old_decoder_even_if_the_final_track_is_identical() {
        use crate::{errors::MoqAdapterError, ingest::MoqIngestObject};
        use moq_formats::{
            primitives::{RequestId, SubgroupId},
            transport::params::GroupOrder,
        };
        use std::time::Instant;

        let now = Instant::now();
        for published in [false, true] {
            let mut ingest = MoqIngestEngine::new();
            let id = RequestId(2);
            if published {
                assert!(ingest.begin_publish_at(
                    id,
                    &full("audio"),
                    moq_formats::transport::params::GroupOrder::Ascending,
                    now
                ));
            }
            let receive = |engine: &mut MoqIngestEngine, group, object, props: &[LocProperty]| {
                let item = MoqIngestObject {
                    location: Location {
                        group: GroupId(group),
                        object: ObjectId(object),
                    },
                    subgroup: Some(SubgroupId(0)),
                    properties: props,
                    payload: Bytes::from_static(&[0x84, 0xff, 0xfe]),
                };
                if published {
                    engine.on_publish_object_at(now, id, item)
                } else {
                    engine.on_transport_object_at(now, &full("audio"), GroupOrder::Ascending, item)
                }
            };
            ingest
                .snapshot_at(
                    now,
                    br#"{"version":"draft-02","tracks":[
                        {"name":"audio","packaging":"loc","role":"audio","isLive":true,
                         "codec":"opus","samplerate":48000,"channelConfig":"2","bitrate":64000}
                    ]}"#,
                )
                .unwrap();
            receive(&mut ingest, 7, 0, &[LocProperty::Timestamp(100_000)]).unwrap();
            let same = ingest
                .delta_at(
                    now,
                    br#"{"generatedAt":1,"deltaUpdate":[
                        {"op":"update","tracks":[{"parentName":"audio","name":"audio"}]}
                    ]}"#,
                )
                .unwrap();
            assert!(same.is_empty());
            let next = receive(&mut ingest, 7, 1, &[]).unwrap();
            assert_eq!(next[0].frame.get_presentation_timestamp_ns(), 102_500_000);

            let changes = ingest
                .delta_at(
                    now,
                    br#"{"generatedAt":2,"deltaUpdate":[
                        {"op":"clone","tracks":[{"parentName":"audio","name":"replacement"}]},
                        {"op":"update","tracks":[{"parentName":"audio","name":"previous"},
                                                 {"parentName":"replacement","name":"audio"}]},
                        {"op":"remove","tracks":[{"name":"previous"}]}
                    ]}"#,
                )
                .unwrap();
            // The same transport still owns the group boundary. The new decoder
            // must not inherit the retired track's next timestamp.
            assert!(matches!(
                receive(&mut ingest, 6, 0, &[LocProperty::Timestamp(50_000)]),
                Err(MoqAdapterError::LateGroup { newer: 7, .. })
            ));
            assert!(matches!(
                receive(&mut ingest, 7, 2, &[]),
                Err(MoqAdapterError::Timestamp { .. })
            ));
            assert_eq!(changes.len(), 2);
            assert!(matches!(changes[0].frame, MediaFrame::Metadata { .. }));
            assert!(matches!(changes[1].frame, MediaFrame::AudioConfig { .. }));
            receive(&mut ingest, 7, 2, &[LocProperty::Timestamp(200_000)]).unwrap();
            let next = receive(&mut ingest, 7, 3, &[]).unwrap();
            assert_eq!(next[0].frame.get_presentation_timestamp_ns(), 202_500_000);
        }
    }

    #[test]
    fn catalog_binding_init_ref_alias_preserves_opus_but_changed_bytes_reset_it() {
        use crate::errors::MoqAdapterError;

        let mut ingest = MoqIngestEngine::new();
        // A and B carry identical OpusHead bytes. C changes pre-skip only.
        ingest
            .snapshot(
                br#"{"version":"draft-02","tracks":[
                    {"name":"audio","packaging":"loc","role":"audio","isLive":true,
                     "codec":"opus","samplerate":48000,"channelConfig":"2","bitrate":64000,"initRef":"A"}
                ],"initDataList":[
                    {"id":"A","type":"inline","data":"T3B1c0hlYWQBAgAAgLsAAAAAAA=="},
                    {"id":"B","type":"inline","data":"T3B1c0hlYWQBAgAAgLsAAAAAAA=="},
                    {"id":"C","type":"inline","data":"T3B1c0hlYWQBAgEAgLsAAAAAAA=="}
                ]}"#,
            )
            .unwrap();
        let packet = Bytes::from_static(&[0x84, 0xff, 0xfe]);
        ingest
            .on_media_object(
                &full("audio"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(100_000)],
                packet.clone(),
            )
            .unwrap();
        let alias = ingest
            .delta_at(
                std::time::Instant::now(),
                br#"{"generatedAt":1,"deltaUpdate":[
                    {"op":"update","tracks":[{"parentName":"audio","initRef":"B"}]}
                ]}"#,
            )
            .unwrap();
        let track = &ingest.catalog().unwrap().tracks[0];
        assert_eq!(track.init_ref.as_deref().unwrap(), "B");
        let next = ingest
            .on_media_object(&full("audio"), GroupId(0), ObjectId(1), &[], packet.clone())
            .unwrap();
        assert_eq!(next[0].frame.get_presentation_timestamp_ns(), 102_500_000);
        assert!(next[0].inferred_timestamp);
        assert!(
            !alias
                .iter()
                .any(|item| matches!(item.frame, MediaFrame::AudioConfig { .. }))
        );

        let changed = ingest
            .delta_at(
                std::time::Instant::now(),
                br#"{"generatedAt":2,"deltaUpdate":[
                    {"op":"update","tracks":[{"parentName":"audio","initRef":"C"}]}
                ]}"#,
            )
            .unwrap();
        assert!(
            changed
                .iter()
                .any(|item| matches!(item.frame, MediaFrame::AudioConfig { .. }))
        );
        assert!(matches!(
            ingest.on_media_object(&full("audio"), GroupId(0), ObjectId(2), &[], packet),
            Err(MoqAdapterError::Timestamp { .. })
        ));
    }

    #[test]
    fn msf_624_publish_sequences_isolate_pending_objects_group_order_and_inferred_time() {
        use crate::{errors::MoqAdapterError, ingest::MoqIngestObject};
        use moq_formats::primitives::{RequestId, SubgroupId};
        use std::time::Instant;

        let now = Instant::now();
        let mut ingest = MoqIngestEngine::new().with_max_expected_tracks(2);
        let receive =
            |ingest: &mut MoqIngestEngine, request, group, object, properties: &[LocProperty]| {
                ingest.on_publish_object_at(
                    now,
                    RequestId(request),
                    MoqIngestObject {
                        location: Location {
                            group: GroupId(group),
                            object: ObjectId(object),
                        },
                        subgroup: Some(SubgroupId(0)),
                        properties,
                        payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                    },
                )
            };
        assert!(ingest.begin_publish_at(
            RequestId(2),
            &full("audio"),
            moq_formats::transport::params::GroupOrder::Ascending,
            now
        ));
        assert!(ingest.begin_publish_at(
            RequestId(4),
            &full("audio"),
            moq_formats::transport::params::GroupOrder::Ascending,
            now
        ));
        assert!(!ingest.begin_publish_at(
            RequestId(6),
            &full("audio"),
            moq_formats::transport::params::GroupOrder::Ascending,
            now
        ));
        for (id, group, timestamp) in [(2, 12, 0), (4, 9, 90_000)] {
            assert!(
                receive(
                    &mut ingest,
                    id,
                    group,
                    0,
                    &[LocProperty::Timestamp(timestamp)]
                )
                .unwrap()
                .is_empty()
            );
        }
        assert_eq!(ingest.pending_objects(), 2);
        assert_eq!(ingest.end_publish(RequestId(2)).unwrap(), 1);
        assert_eq!(ingest.pending_objects(), 1);
        assert!(ingest.begin_publish_at(
            RequestId(6),
            &full("audio"),
            moq_formats::transport::params::GroupOrder::Ascending,
            now
        ));

        let snapshot = br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","codec":"opus","isLive":true,"samplerate":48000,"channelConfig":"2","bitrate":64000}]}"#;
        let frames = ingest.snapshot_at(now, snapshot).unwrap();
        assert_eq!(
            frames
                .iter()
                .filter(|item| matches!(item.frame, MediaFrame::Audio { .. }))
                .count(),
            1
        );
        assert_eq!((ingest.pending_objects(), ingest.pending_bytes()), (0, 0));
        assert!(matches!(
            receive(&mut ingest, 2, 13, 0, &[LocProperty::Timestamp(120_000)]),
            Err(MoqAdapterError::UnknownTrack { .. })
        ));
        // A concurrent PUBLISH can start earlier without rewinding request 4.
        receive(&mut ingest, 6, 1, 0, &[LocProperty::Timestamp(200_000)]).unwrap();
        assert!(matches!(
            receive(&mut ingest, 4, 8, 0, &[LocProperty::Timestamp(250_000)]),
            Err(MoqAdapterError::LateGroup { newer: 9, .. })
        ));
        ingest.snapshot_at(now, snapshot).unwrap();
        for (id, group, expected) in [(4, 9, 110_000_000), (6, 1, 220_000_000)] {
            let next = receive(&mut ingest, id, group, 1, &[]).unwrap();
            assert_eq!(next[0].frame.get_presentation_timestamp_ns(), expected);
        }
        // A decoder gap invalidates timing inference but not committed group history.
        ingest
            .snapshot_at(now, br#"{"version":"draft-02","tracks":[]}"#)
            .unwrap();
        ingest.snapshot_at(now, snapshot).unwrap();
        assert!(matches!(
            receive(&mut ingest, 4, 9, 2, &[]),
            Err(MoqAdapterError::Timestamp { .. })
        ));
        assert!(matches!(
            receive(&mut ingest, 4, 8, 0, &[LocProperty::Timestamp(300_000)]),
            Err(MoqAdapterError::LateGroup { newer: 9, .. })
        ));
        assert!(receive(&mut ingest, 6, 2, 0, &[LocProperty::Timestamp(300_000)]).is_ok());
    }

    #[test]
    fn ascending_media_orders_pending_objects_and_commits_only_decoded_groups() {
        use crate::errors::MoqAdapterError;
        use moq_formats::transport::params::GroupOrder;
        use std::time::Instant;

        let now = Instant::now();
        let mut ingest = MoqIngestEngine::new();
        let packet = Bytes::from_static(&[0xf8, 0xff, 0xfe]);
        let receive = |engine: &mut MoqIngestEngine, group, object, props: &[LocProperty]| {
            engine.on_transport_object_at(
                now,
                &full("audio"),
                GroupOrder::Ascending,
                crate::ingest::MoqIngestObject {
                    location: Location {
                        group: GroupId(group),
                        object: ObjectId(object),
                    },
                    subgroup: Some(moq_formats::primitives::SubgroupId(0)),
                    properties: props,
                    payload: packet.clone(),
                },
            )
        };
        // Independent streams can arrive out of order. Both groups are
        // still available when the catalog permits the first delivery.
        for (group, ts) in [(7, 140_000), (4, 120_000)] {
            assert!(
                receive(&mut ingest, group, 0, &[LocProperty::Timestamp(ts)])
                    .unwrap()
                    .is_empty()
            );
        }
        let (audio, _) = crate::codec_bridge::build_audio_msf_track(
            &AudioConfig::Opus(OpusConfig::default()),
            None,
        )
        .unwrap();
        let catalog = MsfCatalogDocument::Snapshot(MsfCatalog {
            tracks: vec![audio],
            ..Default::default()
        })
        .to_json_vec()
        .unwrap();
        let items = ingest.snapshot_at(now, &catalog).unwrap();
        let pts: Vec<_> = items
            .iter()
            .filter(|i| matches!(i.frame, MediaFrame::Audio { .. }))
            .map(|i| i.frame.get_presentation_timestamp_ns())
            .collect();
        assert_eq!(pts, [120_000_000, 140_000_000]);
        assert_eq!((ingest.pending_objects(), ingest.pending_bytes()), (0, 0));

        assert!(matches!(
            receive(&mut ingest, 11, 0, &[]),
            Err(MoqAdapterError::Timestamp { .. })
        ));
        assert!(matches!(
            receive(&mut ingest, 6, 0, &[LocProperty::Timestamp(100_000)]),
            Err(MoqAdapterError::LateGroup {
                group: 6,
                object: 0,
                newer: 7
            })
        ));
        let next = receive(&mut ingest, 7, 1, &[]).unwrap();
        assert_eq!(next[0].frame.get_presentation_timestamp_ns(), 160_000_000);
        // Replacing a track's configuration in one catalog transaction
        // does not replace the outstanding subscription or its alias.
        let delta = br#"{
            "generatedAt":1000,"deltaUpdate":[
                {"op":"remove","tracks":[{"name":"audio"}]},
                {"op":"add","tracks":[{"name":"audio","packaging":"loc","role":"audio",
                    "codec":"opus","bitrate":64000,"isLive":true,"samplerate":48000,"channelConfig":"2"}]}
            ]}"#;
        ingest.delta_at(now, delta).unwrap();
        assert!(matches!(
            receive(&mut ingest, 6, 1, &[LocProperty::Timestamp(120_000)]),
            Err(MoqAdapterError::LateGroup { newer: 7, .. })
        ));
        // Raw ingestion does not opt into ascending group semantics.
        assert!(
            ingest
                .on_media_object(
                    &full("audio"),
                    GroupId(32),
                    ObjectId(0),
                    &[LocProperty::Timestamp(820_000)],
                    packet.clone()
                )
                .is_ok()
        );
        assert!(receive(&mut ingest, 8, 0, &[LocProperty::Timestamp(180_000)]).is_ok());
        ingest.reset_media_sequence(&full("audio"));
        assert!(matches!(
            receive(&mut ingest, 8, 1, &[]),
            Err(MoqAdapterError::Timestamp { .. })
        ));
        assert!(receive(&mut ingest, 1, 0, &[LocProperty::Timestamp(0)]).is_ok());
    }

    #[test]
    fn early_audio_survives_video_only_first_catalog_and_replays_on_audio_catalog() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut ingest = MoqIngestEngine::with_pending_limits(4, 1024, Duration::from_secs(5));
        let (audio, _) = crate::codec_bridge::build_audio_msf_track(
            &AudioConfig::Opus(OpusConfig::default()),
            Some(64000),
        )
        .unwrap();
        let (video, _) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let encode = |tracks: Vec<MsfTrack>| {
            MsfCatalogDocument::Snapshot(MsfCatalog {
                tracks,
                ..Default::default()
            })
            .to_json_vec()
            .unwrap()
        };
        let opus_pkt = Bytes::from_static(&[0x84, 0xff, 0xfe]);

        // Two audio objects arrive BEFORE catalog #0 (video-only).
        for (obj_id, ts) in [(0, 10_000), (1, 30_000)] {
            let out = ingest
                .on_media_object_at(
                    start,
                    &full("audio"),
                    GroupId(0),
                    ObjectId(obj_id),
                    &[LocProperty::Timestamp(ts)],
                    opus_pkt.clone(),
                )
                .unwrap();
            assert!(out.is_empty());
        }
        assert_eq!(ingest.pending_objects(), 2);

        // Catalog #0 declares video only — early audio MUST remain buffered, not dropped!
        let _ = ingest
            .snapshot_at(
                start + Duration::from_millis(10),
                &encode(vec![video.clone()]),
            )
            .unwrap();
        assert_eq!(ingest.pending_objects(), 2);

        // Two more audio objects arrive BETWEEN catalog #0 and catalog #1.
        for (obj_id, ts) in [(2, 50_000), (3, 70_000)] {
            let out = ingest
                .on_media_object_at(
                    start + Duration::from_millis(20),
                    &full("audio"),
                    GroupId(0),
                    ObjectId(obj_id),
                    &[LocProperty::Timestamp(ts)],
                    opus_pkt.clone(),
                )
                .unwrap();
            assert!(out.is_empty());
        }
        assert_eq!(ingest.pending_objects(), 4);

        // Fifth audio object hits the budget without evicting the first four.
        let overflow = ingest
            .on_media_object_at(
                start + Duration::from_millis(25),
                &full("audio"),
                GroupId(0),
                ObjectId(4),
                &[LocProperty::Timestamp(90_000)],
                opus_pkt,
            )
            .unwrap_err();
        assert!(matches!(
            overflow,
            crate::errors::MoqAdapterError::PreCatalogLimit
        ));
        assert_eq!(ingest.pending_objects(), 4);

        // Catalog #1 adds audio — all four buffered audio objects replay in order!
        let out = ingest
            .snapshot_at(
                start + Duration::from_millis(30),
                &encode(vec![video, audio]),
            )
            .unwrap();
        let timestamps: Vec<u64> = out
            .iter()
            .filter_map(|item| match &item.frame {
                MediaFrame::Audio { frame_info, .. } => Some(frame_info.timestamp_nano),
                _ => None,
            })
            .collect();
        assert_eq!(
            timestamps,
            vec![10_000_000, 30_000_000, 50_000_000, 70_000_000]
        );
        assert_eq!(ingest.pending_objects(), 0);
        assert_eq!(ingest.pending_bytes(), 0);
    }

    #[test]
    fn video_only_stream_expires_and_discards_undeclared_pending_objects() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut ingest = MoqIngestEngine::with_pending_limits(8, 1024, Duration::from_secs(2));
        let (video, _) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let video_only = MsfCatalogDocument::Snapshot(MsfCatalog {
            tracks: vec![video],
            ..Default::default()
        })
        .to_json_vec()
        .unwrap();
        let pkt = Bytes::from_static(&[0x84, 0xff, 0xfe]);

        ingest
            .on_media_object_at(
                start,
                &full("audio"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                pkt.clone(),
            )
            .unwrap();
        ingest.snapshot_at(start, &video_only).unwrap();
        assert_eq!(ingest.pending_objects(), 1);

        // Before expiry, object remains retained; after expiry it drops and frees budget.
        assert_eq!(ingest.expire_pending(start + Duration::from_secs(1)), 0);
        assert_eq!(ingest.expire_pending(start + Duration::from_secs(3)), 1);
        assert_eq!(ingest.pending_objects(), 0);
        assert_eq!(ingest.pending_bytes(), 0);

        // Subsequent objects on expired track are rejected immediately as UnknownTrack.
        let err = ingest
            .on_media_object_at(
                start + Duration::from_secs(3),
                &full("audio"),
                GroupId(0),
                ObjectId(1),
                &[LocProperty::Timestamp(20_000)],
                pkt.clone(),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            crate::errors::MoqAdapterError::UnknownTrack { .. }
        ));

        // Explicit discard_pending_track and finish clean up buffered expected tracks.
        assert!(ingest.expect_track_at(&full("aux_a"), start + Duration::from_secs(4)));
        assert!(ingest.expect_track_at(&full("aux_b"), start + Duration::from_secs(4)));
        ingest
            .on_media_object_at(
                start + Duration::from_secs(4),
                &full("aux_a"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                pkt.clone(),
            )
            .unwrap();
        ingest
            .on_media_object_at(
                start + Duration::from_secs(4),
                &full("aux_b"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                pkt,
            )
            .unwrap();
        assert_eq!(ingest.discard_pending_track(&full("aux_a")), 1);
        assert_eq!(ingest.pending_objects(), 1);
        assert_eq!(ingest.finish(), 1);
        assert_eq!(ingest.pending_objects(), 0);
        assert_eq!(ingest.pending_bytes(), 0);
    }

    #[test]
    fn non_loc_catalog_entries_cannot_be_selected_as_audio_or_video() {
        let mut ingest = MoqIngestEngine::new();
        let metadata = br#"{"version":"draft-02","tracks":[
            {"name":"audio-timeline","isLive":true,"packaging":"mediatimeline","depends":["video-log"]},
            {"name":"video-log","isLive":true,"packaging":"moqlog","role":"log"},
            {"name":"video-metrics","isLive":true,"packaging":"moqmetrics","role":"metrics"},
            {"name":"other","isLive":true,"packaging":"catalog","role":"video","bitrate":64000}
        ]}"#;
        ingest.snapshot(metadata).unwrap();
        assert_eq!(ingest.catalog().unwrap().tracks.len(), 4);
        assert!(ingest.declared_media_track_names().is_empty());
    }

    #[test]
    fn located_catalog_updates_require_a_complete_base_and_contiguous_subgroup_zero() {
        use crate::{errors::MoqAdapterError, ingest::MoqIngestObject};
        use moq_formats::{
            primitives::{SubgroupId, TrackNamespace},
            transport::params::GroupOrder,
        };
        use std::time::Instant;
        let now = Instant::now();
        let mut engine = MoqIngestEngine::new()
            .with_catalog_namespace(TrackNamespace::from_yams_stream("live", "main"));
        let snapshot = br#"{"version":"draft-02","tracks":[
            {"namespace":"yams/live/main","packaging":"loc","name":"audio","role":"audio",
             "codec":"opus","isLive":true,"samplerate":48000,"channelConfig":"2","bitrate":64000}
        ]}"#;
        let update = br#"{"generatedAt":1,"deltaUpdate":[
            {"op":"update","tracks":[{"parentName":"audio","bitrate":96000}]}
        ]}"#;
        let apply = |engine: &mut MoqIngestEngine,
                     group,
                     object,
                     subgroup,
                     payload: &'static [u8]| {
            engine.on_transport_object_at(
                now,
                &FullTrackName::new(TrackNamespace::from_yams_stream("live", "main"), "catalog"),
                GroupOrder::Ascending,
                MoqIngestObject {
                    location: Location {
                        group: GroupId(group),
                        object: ObjectId(object),
                    },
                    subgroup,
                    properties: &[],
                    payload: Bytes::from_static(payload),
                },
            )
        };
        let zero = Some(SubgroupId(0));
        for subgroup in [None, Some(SubgroupId(1))] {
            assert!(matches!(
                apply(&mut engine, 0, 0, subgroup, snapshot),
                Err(MoqAdapterError::CatalogPosition { .. })
            ));
        }
        assert!(apply(&mut engine, 0, 0, zero, update).is_err());
        apply(&mut engine, 4, 0, zero, snapshot).unwrap();
        assert!(apply(&mut engine, 4, 1, zero, snapshot).is_err());
        assert!(apply(&mut engine, 4, 2, zero, update).is_err());
        assert!(apply(&mut engine, 5, 1, zero, update).is_err());
        assert!(apply(&mut engine, 4, 1, zero, br#"{"generatedAt":1,"deltaUpdate":[{"op":"remove","tracks":[{"namespace":"yams/live/other","name":"audio"}]}]}"#).is_err());
        assert_eq!(engine.catalog().unwrap().tracks[0].bitrate, Some(64_000));
        apply(&mut engine, 4, 1, zero, update).unwrap();
        assert_eq!(engine.catalog().unwrap().tracks[0].bitrate, Some(96_000));
        assert!(apply(&mut engine, 4, 0, zero, snapshot).unwrap().is_empty());
        assert_eq!(engine.catalog().unwrap().tracks[0].bitrate, Some(96_000));
        apply(&mut engine, 6, 0, zero, snapshot).unwrap();
        assert_eq!(engine.catalog().unwrap().tracks[0].bitrate, Some(64_000));
        let ended = br#"{"version":"draft-02","tracks":[
            {"name":"audio","role":"audio","packaging":"loc","isLive":false,"codec":"opus",
             "samplerate":48000,"channelConfig":"2","bitrate":64000}
        ]}"#;
        apply(&mut engine, 7, 0, zero, ended).unwrap();
        assert!(apply(&mut engine, 8, 0, zero, snapshot).is_err());
        assert!(!engine.catalog().unwrap().tracks[0].is_live);
        let complete = br#"{"version":"draft-02","isComplete":true,"tracks":[]}"#;
        apply(&mut engine, 8, 0, zero, complete).unwrap();
        assert!(apply(&mut engine, 9, 0, zero, ended).is_err());
        assert!(
            apply(
                &mut engine,
                9,
                0,
                zero,
                br#"{"version":"draft-02","isComplete":true,
            "tracks":[{"name":"new","packaging":"loc","isLive":false}]}"#
            )
            .is_err()
        );
        apply(&mut engine, 9, 0, zero, complete).unwrap();
        assert!(engine.catalog().unwrap().tracks.is_empty());
    }

    #[test]
    fn stale_out_of_order_catalog_cannot_overwrite_newer_catalog_or_retire_audio() {
        use std::time::Instant;

        let t0 = Instant::now();
        let mut ingest = MoqIngestEngine::new();
        let (audio, _) = crate::codec_bridge::build_audio_msf_track(
            &AudioConfig::Opus(OpusConfig::default()),
            Some(64000),
        )
        .unwrap();
        let (video, _) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let encode = |tracks: Vec<MsfTrack>| {
            Bytes::from(
                MsfCatalogDocument::Snapshot(MsfCatalog {
                    tracks,
                    ..Default::default()
                })
                .to_json_vec()
                .unwrap(),
            )
        };
        let video_only = encode(vec![video.clone()]);
        let video_and_audio = encode(vec![video.clone(), audio.clone()]);
        let opus_pkt = Bytes::from_static(&[0x84, 0xff, 0xfe]);

        // Newer Catalog #1 (video + audio) arrives before older Catalog #0 (video-only).
        let applied = ingest
            .on_media_object_at(
                t0,
                &full("catalog"),
                GroupId(1),
                ObjectId(0),
                &[],
                video_and_audio.clone(),
            )
            .unwrap();
        assert!(
            applied
                .iter()
                .any(|item| matches!(item.frame, MediaFrame::AudioConfig { .. }))
        );
        assert_eq!(ingest.declared_media_track_names().len(), 2);

        // Stale Catalog #0 and duplicate Catalog #1 are ignored without retiring audio.
        assert!(
            ingest
                .on_media_object_at(
                    t0,
                    &full("catalog"),
                    GroupId(0),
                    ObjectId(0),
                    &[],
                    video_only
                )
                .unwrap()
                .is_empty()
        );
        assert!(
            ingest
                .on_media_object_at(
                    t0,
                    &full("catalog"),
                    GroupId(1),
                    ObjectId(0),
                    &[],
                    video_and_audio.clone()
                )
                .unwrap()
                .is_empty()
        );
        let decoded_audio = ingest
            .on_media_object_at(
                t0,
                &full("audio"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(20_000)],
                opus_pkt,
            )
            .unwrap();
        assert_eq!(decoded_audio.len(), 1);
        assert!(matches!(decoded_audio[0].frame, MediaFrame::Audio { .. }));

        // Corrupt JSON at a higher location fails without advancing last_catalog_location.
        let bad = ingest
            .on_media_object_at(
                t0,
                &full("catalog"),
                GroupId(5),
                ObjectId(0),
                &[],
                Bytes::from_static(b"{not-json"),
            )
            .unwrap_err();
        assert!(matches!(
            bad,
            crate::errors::MoqAdapterError::ReadCatalog(_)
        ));

        // A valid Catalog at GroupId(2) (below 5, above 1) still applies cleanly.
        let mut updated_audio = audio;
        updated_audio.bitrate = Some(96_000);
        let updated = ingest
            .on_media_object_at(
                t0,
                &full("catalog"),
                GroupId(2),
                ObjectId(0),
                &[],
                encode(vec![video, updated_audio]),
            )
            .unwrap();
        assert!(
            updated
                .iter()
                .any(|item| matches!(item.frame, MediaFrame::Metadata { .. }))
        );
    }

    #[test]
    fn catalog_arriving_at_exact_expiry_deadline_still_replays_buffered_audio() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let expiry = Duration::from_secs(2);
        let mut ingest = MoqIngestEngine::with_pending_limits(8, 1024, expiry);
        let (audio, _) = crate::codec_bridge::build_audio_msf_track(
            &AudioConfig::Opus(OpusConfig::default()),
            Some(64000),
        )
        .unwrap();
        let (video, _) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let encode = |tracks: Vec<MsfTrack>| {
            Bytes::from(
                MsfCatalogDocument::Snapshot(MsfCatalog {
                    tracks,
                    ..Default::default()
                })
                .to_json_vec()
                .unwrap(),
            )
        };
        let opus_pkt = Bytes::from_static(&[0x84, 0xff, 0xfe]);

        ingest
            .on_media_object_at(
                t0,
                &full("audio"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                opus_pkt,
            )
            .unwrap();
        ingest
            .on_media_object_at(
                t0 + Duration::from_millis(10),
                &full("catalog"),
                GroupId(0),
                ObjectId(0),
                &[],
                encode(vec![video.clone()]),
            )
            .unwrap();
        assert_eq!(ingest.next_expiry_deadline(), Some(t0 + expiry));

        let out = ingest
            .on_media_object_at(
                t0 + expiry,
                &full("catalog"),
                GroupId(1),
                ObjectId(0),
                &[],
                encode(vec![video, audio]),
            )
            .unwrap();
        assert!(out.iter().any(|item| matches!(
            &item.frame,
            MediaFrame::Audio { frame_info, .. } if frame_info.timestamp_nano == 0
        )));
        assert_eq!(ingest.pending_objects(), 0);
        assert_eq!(ingest.next_expiry_deadline(), None);
    }

    #[test]
    fn provisional_video_promotion_clears_expected_and_stale_pending_objects() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut ingest = MoqIngestEngine::with_pending_limits(8, 1024, Duration::from_secs(5));
        let (video, extradata) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let avcc = extradata.unwrap();
        let mut idr_payload = (TEST_IDR_NALU.len() as u32).to_be_bytes().to_vec();
        idr_payload.extend_from_slice(TEST_IDR_NALU);
        let idr_bytes = Bytes::from(idr_payload);

        assert!(ingest.expect_track_at(&full("video"), t0));
        // Earlier object without inline codec/config enters pre_catalog_queue.
        assert!(
            ingest
                .on_media_object_at(
                    t0,
                    &full("video"),
                    GroupId(0),
                    ObjectId(0),
                    &[LocProperty::Timestamp(0)],
                    idr_bytes.clone(),
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(ingest.pending_objects(), 1);

        // Inline CodecString + VideoConfig promotes "video" into live tracks.
        let promoted = ingest
            .on_media_object_at(
                t0 + Duration::from_millis(50),
                &full("video"),
                GroupId(0),
                ObjectId(1),
                &[
                    LocProperty::Timestamp(100_000),
                    LocProperty::CodecString(video.codec.clone().unwrap()),
                    LocProperty::VideoConfig(avcc),
                ],
                idr_bytes,
            )
            .unwrap();
        assert!(
            promoted
                .iter()
                .any(|item| matches!(item.frame, MediaFrame::Video { .. }))
        );
        assert_eq!(ingest.pending_objects(), 0);
        assert_eq!(ingest.pending_bytes(), 0);
        assert_eq!(ingest.next_expiry_deadline(), None);
        assert_eq!(ingest.expire_pending(t0 + Duration::from_secs(10)), 0);

        // A failed catalog replacement cannot consume an undrained sample.
        assert!(ingest.snapshot_at(t0, b"bad-catalog").is_err());
        // Subsequent catalog declaring "video" must not replay the stale ts=0 frame.
        let cat = MsfCatalogDocument::Snapshot(MsfCatalog {
            tracks: vec![video],
            ..Default::default()
        })
        .to_json_vec()
        .unwrap();
        let out = ingest
            .snapshot_at(t0 + Duration::from_millis(100), &cat)
            .unwrap();
        let diagnostics = ingest.take_diagnostics();
        let [sample] = diagnostics.samples() else {
            panic!("expected one promotion diagnostic")
        };
        assert_eq!(sample.report.code(), "moq.before_configuration");
        assert_eq!(sample.count, 1);
        assert!(ingest.take_diagnostics().samples().is_empty());
        assert!(
            !out.iter()
                .any(|item| matches!(item.frame, MediaFrame::Video { .. }))
        );
    }

    #[test]
    fn discard_pending_track_before_catalog_prevents_immediate_reenqueue_and_bounds_track_sets() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut ingest = MoqIngestEngine::with_pending_limits(8, 1024, Duration::from_secs(5))
            .with_max_expected_tracks(2);
        let pkt = Bytes::from_static(&[0x84, 0xff, 0xfe]);

        assert!(ingest.expect_track_at(&full("audio"), t0));
        assert!(
            ingest
                .on_media_object_at(
                    t0,
                    &full("audio"),
                    GroupId(0),
                    ObjectId(0),
                    &[LocProperty::Timestamp(0)],
                    pkt.clone(),
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(ingest.discard_pending_track(&full("audio")), 1);

        // While catalog is still absent, the cancelled track is retired and not re-buffered.
        let err = ingest
            .on_media_object_at(
                t0 + Duration::from_millis(10),
                &full("audio"),
                GroupId(0),
                ObjectId(1),
                &[LocProperty::Timestamp(20_000)],
                pkt.clone(),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            crate::errors::MoqAdapterError::UnknownTrack { .. }
        ));

        // Explicitly expecting the track again re-enables buffering.
        assert!(ingest.expect_track_at(&full("audio"), t0 + Duration::from_millis(20)));
        assert!(
            ingest
                .on_media_object_at(
                    t0 + Duration::from_millis(20),
                    &full("audio"),
                    GroupId(0),
                    ObjectId(2),
                    &[LocProperty::Timestamp(40_000)],
                    pkt.clone(),
                )
                .unwrap()
                .is_empty()
        );

        // Expected track table is capped at max_expected_tracks = 2.
        assert!(ingest.expect_track_at(&full("aux_1"), t0 + Duration::from_millis(20)));
        assert!(!ingest.expect_track_at(&full("aux_2"), t0 + Duration::from_millis(20)));
        let limit_err = ingest
            .on_media_object_at(
                t0 + Duration::from_millis(20),
                &full("aux_2"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                pkt.clone(),
            )
            .unwrap_err();
        assert!(matches!(
            limit_err,
            crate::errors::MoqAdapterError::PreCatalogLimit
        ));

        // Post-catalog, a 3rd track beyond the cap is rejected as UnknownTrack.
        let (video, _) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let cat = MsfCatalogDocument::Snapshot(MsfCatalog {
            tracks: vec![video],
            ..Default::default()
        })
        .to_json_vec()
        .unwrap();
        ingest
            .snapshot_at(t0 + Duration::from_millis(30), &cat)
            .unwrap();
        assert!(!ingest.expect_track_at(&full("aux_a"), t0 + Duration::from_millis(30)));
        assert!(!ingest.expect_track_at(&full("aux_b"), t0 + Duration::from_millis(30)));
        assert!(!ingest.expect_track_at(&full("aux_c"), t0 + Duration::from_millis(30)));
        let unknown = ingest
            .on_media_object_at(
                t0 + Duration::from_millis(30),
                &full("aux_c"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                pkt,
            )
            .unwrap_err();
        assert!(matches!(
            unknown,
            crate::errors::MoqAdapterError::UnknownTrack { .. }
        ));

        assert_eq!(ingest.finish(), 1);
        assert_eq!(ingest.next_expiry_deadline(), None);
    }

    #[test]
    fn catalog_time_expiry_is_reported_by_expire_pending_and_declared_non_media_is_settled() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let expiry = Duration::from_secs(2);
        let mut ingest = MoqIngestEngine::with_pending_limits(8, 4096, expiry);
        let (video, _) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let meta = MsfTrack {
            name: "meta".to_owned(),
            role: Some(MsfTrackRole::Data),
            ..video.clone()
        };
        let pkt = Bytes::from_static(&[0x84, 0xff, 0xfe]);
        for name in ["aux", "meta"] {
            ingest
                .on_media_object_at(
                    t0,
                    &full(name),
                    GroupId(0),
                    ObjectId(0),
                    &[LocProperty::Timestamp(0)],
                    pkt.clone(),
                )
                .unwrap();
        }
        // Both deadlines are due when the catalog arrives, but the catalog settles
        // "meta" first: only the undeclared "aux" counts as an expiry.
        let catalog = MsfCatalogDocument::Snapshot(MsfCatalog {
            tracks: vec![video, meta],
            ..Default::default()
        })
        .to_json_vec()
        .unwrap();
        ingest
            .on_media_object_at(
                t0 + expiry,
                &full("catalog"),
                GroupId(0),
                ObjectId(0),
                &[],
                Bytes::from(catalog),
            )
            .unwrap();
        // The overdue "aux" object is handed to the owner as an expiry, and the
        // declared non-media "meta" track no longer holds an expiry window.
        assert_eq!(ingest.pending_objects(), 0);
        assert_eq!(ingest.pending_bytes(), 0);
        assert_eq!(ingest.next_expiry_deadline(), None);
        assert_eq!(ingest.expire_pending(t0 + expiry), 1);
        assert_eq!(ingest.expire_pending(t0 + expiry), 0);
        let diagnostics = ingest.take_diagnostics();
        let [sample] = diagnostics.samples() else {
            panic!("expected only the non-media object to produce a diagnostic")
        };
        assert_eq!(sample.report.code(), "moq.non_media");
        assert_eq!(sample.count, 1);
        assert!(ingest.take_diagnostics().samples().is_empty());
    }

    #[test]
    fn re_expecting_an_overdue_track_expires_old_objects_before_a_new_window() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let expiry = Duration::from_secs(2);
        let mut ingest = MoqIngestEngine::with_pending_limits(8, 4096, expiry);
        assert!(ingest.expect_track_at(&full("audio"), t0));
        ingest
            .on_media_object_at(
                t0,
                &full("audio"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                Bytes::from_static(&[0x84, 0xff, 0xfe]),
            )
            .unwrap();
        assert!(ingest.expect_track_at(&full("audio"), t0 + expiry));
        assert_eq!(ingest.pending_objects(), 0);
        assert_eq!(ingest.next_expiry_deadline(), Some(t0 + expiry * 2));
        assert_eq!(ingest.expire_pending(t0 + expiry), 1);
    }

    #[test]
    fn inline_video_cannot_bypass_an_authoritative_catalog_and_deadline_overflow_is_rejected() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut ingest = MoqIngestEngine::new();
        let (video, _) = crate::codec_bridge::build_video_msf_track(
            &make_test_video_config(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        ingest
            .snapshot_at(
                t0,
                &MsfCatalogDocument::Snapshot(MsfCatalog {
                    tracks: vec![video],
                    ..Default::default()
                })
                .to_json_vec()
                .unwrap(),
            )
            .unwrap();
        assert!(ingest.expect_track_at(&full("rogue_video"), t0));
        let vp8_kf = Bytes::from_static(&[
            0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x00, 0x05, 0xD0, 0x02, 0x11, 0x22,
        ]);
        let out = ingest
            .on_media_object_at(
                t0,
                &full("rogue_video"),
                GroupId(0),
                ObjectId(0),
                &[
                    LocProperty::Timestamp(0),
                    LocProperty::CodecString(WebCodecsCodec::Vp8),
                ],
                vp8_kf,
            )
            .unwrap();
        assert!(out.is_empty());
        assert!(!ingest.is_declared(&full("rogue_video")));
        assert_eq!(ingest.pending_objects(), 1);

        // A retention window that cannot be represented never admits an object.
        let mut unbounded = MoqIngestEngine::with_pending_limits(8, 4096, Duration::MAX);
        assert!(!unbounded.expect_track_at(&full("audio"), t0));
        let err = unbounded
            .on_media_object_at(
                t0,
                &full("audio"),
                GroupId(0),
                ObjectId(0),
                &[LocProperty::Timestamp(0)],
                Bytes::from_static(&[0x84, 0xff, 0xfe]),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            crate::errors::MoqAdapterError::PreCatalogLimit
        ));
        assert_eq!(unbounded.pending_objects(), 0);
    }

    #[test]
    fn opus_clock_follows_declared_streams_and_survives_a_rejected_object() {
        use crate::errors::MoqAdapterError;
        use codec_opus::errors::OpusCodecError;

        let config = AudioConfig::Opus(OpusConfig {
            channels: ChannelLayout::Channels(3),
            ..Default::default()
        });
        let (track, init) = crate::codec_bridge::build_audio_msf_track(&config, None).unwrap();
        assert!(matches!(
            crate::codec_bridge::decode_audio_config_from_track(&track, None),
            Err(MoqAdapterError::UnsupportedCodec("missing_opus_head"))
        ));
        let mut ingest = MoqIngestEngine::new();
        let mut catalog = MsfCatalog {
            tracks: vec![track],
            ..Default::default()
        };
        catalog.set_inline_init_data(0, &init.unwrap()).unwrap();
        let catalog = MsfCatalogDocument::Snapshot(catalog).to_json_vec().unwrap();
        ingest.snapshot(&catalog).unwrap();
        // 2 × 2.5 ms stereo CBR plus 1 × 5 ms mono. In single-stream
        // framing the first TOC would imply an odd Code 1 payload.
        let data = Bytes::from_static(&[0xe5, 2, 0xff, 0xfe, 0xff, 0xfe, 0xeb, 1, 0xff, 0xfe]);
        let mut send = |id, props: &[LocProperty], packet| {
            ingest.on_media_object(&full("audio"), GroupId(4), ObjectId(id), props, packet)
        };
        send(0, &[LocProperty::Timestamp(10_000)], data.clone()).unwrap();
        let mut bad = data.to_vec();
        bad[6] = 0xe3; // the second stream covers only 2.5 ms
        let err = send(1, &[], Bytes::from(bad)).unwrap_err();
        assert!(matches!(err, MoqAdapterError::DecodeAudioObject(_)));
        assert!(matches!(
            yams_diagnostics::find_source::<OpusCodecError>(&err),
            Some(OpusCodecError::StreamDuration {
                stream: 1,
                expected: 240,
                actual: 120
            })
        ));
        let short = Bytes::from_static(&[0xe4, 2, 0xff, 0xfe, 0xe0, 0xff, 0xfe]);
        for (id, packet, pts) in [(1, short, 15_000_000), (2, data, 17_500_000)] {
            let out = send(id, &[], packet.clone()).unwrap();
            assert_eq!(out.len(), 1);
            assert!(out[0].inferred_timestamp);
            assert_eq!(out[0].frame.get_presentation_timestamp_ns(), pts);
            assert!(
                matches!(&out[0].frame, MediaFrame::Audio {frame_info, payload}
                if frame_info.format.channels.count() == 3 && payload == &packet)
            );
        }
    }

    #[test]
    fn test_moq_multichannel_opus_head_init_data_roundtrip() {
        let surround_opus = AudioConfig::Opus(OpusConfig {
            sample_rate: SampleRate::Hz48000,
            channels: ChannelLayout::Channels(6),
            pre_skip: 384,
            output_gain: codec_opus::head::Q7_8Db::from_raw(256),
            channel_mapping: None,
            inband_fec: true,
            dtx: false,
        });
        let (track, raw_opt) =
            crate::codec_bridge::build_audio_msf_track(&surround_opus, Some(256_000)).unwrap();
        assert!(raw_opt.is_some());

        let (fmt, decoded_cfg) =
            crate::codec_bridge::decode_audio_config_from_track(&track, raw_opt.as_deref())
                .unwrap()
                .unwrap();
        assert_eq!(fmt.channels, ChannelLayout::Channels(6));
        let mut conflict = track.clone();
        conflict.channel_config = Some("2".to_owned());
        assert!(matches!(
            crate::codec_bridge::decode_audio_config_from_track(&conflict, raw_opt.as_deref()),
            Err(crate::errors::MoqAdapterError::ChannelMismatch {
                declared: 2,
                actual: 6
            })
        ));
        let invalid = AudioConfig::Opus(OpusConfig {
            channels: ChannelLayout::Channels(0),
            ..Default::default()
        });
        let err = crate::codec_bridge::build_audio_msf_track(&invalid, None).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<codec_opus::errors::OpusCodecError>(&err),
            Some(codec_opus::errors::OpusCodecError::InvalidChannelCount(0))
        ));
        match decoded_cfg {
            AudioConfig::Opus(c) => {
                assert_eq!(c.pre_skip, 384);
                assert_eq!(c.output_gain, codec_opus::head::Q7_8Db::from_raw(256));
                assert_eq!(c.channels, ChannelLayout::Channels(6));
                assert!(c.channel_mapping.is_some());
            }
            _ => panic!("expected OpusConfig"),
        }
    }

    #[test]
    fn corrupt_video_does_not_install_inferred_catalog_or_start_a_group() {
        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::default();
        for (codec, payload, code) in [
            (
                VideoCodecCommon::VP8,
                VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[0x51, 0, 0, 0x55]),
                },
                "vp8.truncated_partition",
            ),
            (
                VideoCodecCommon::VP9,
                VideoFrameUnit::Vp9 {
                    frame: Bytes::from_static(&[0x8b, 0, 0xc1, 1, 1, 0xc1]),
                },
                "vp9.frame_marker",
            ),
            (
                VideoCodecCommon::AV1,
                VideoFrameUnit::Av1 {
                    frame: Bytes::from_static(&[0x0a, 1, 0xe0]),
                },
                "av1.profile",
            ),
        ] {
            let error = egress
                .push_frame(
                    now,
                    &MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            codec,
                            FrameType::KeyFrame,
                            MediaFrameTimestamp::with_timestamp_ms(7),
                        ),
                        payload,
                    },
                )
                .unwrap_err();
            assert_eq!(error.reason().code(), code);
            assert!(egress.latest_catalog_object().is_none());
            assert_eq!(egress.largest_location(MoqStandardTrackKind::Video), None);
        }
    }

    #[test]
    fn vp8_track_dimensions_supply_a_level_only_without_init_data() {
        use crate::codec_bridge::{build_video_msf_track, decode_video_config_from_track};
        use codec_common::video::Vp8VideoConfig;
        use codec_vp8::vpcc::VpLevel;

        for (declared, expected) in [
            (None, VpLevel::L3_1),
            (Some(VpLevel::L1_0), VpLevel::L1_0),
            (Some(VpLevel::Undefined), VpLevel::Undefined),
            (Some(VpLevel::L4_0), VpLevel::L4_0),
        ] {
            let mut config = Vp8VideoConfig::default();
            if let Some(level) = declared {
                config.vpcc.level = level;
            }
            let (track, init) =
                build_video_msf_track(&VideoConfig::Vp8(config), Some(1280), Some(720), None, None)
                    .unwrap();
            assert!(init.is_some());
            // External catalogs can omit initData. Generated ones preserve every level.
            let Some(VideoConfig::Vp8(video)) =
                decode_video_config_from_track(&track, declared.and(init.as_deref())).unwrap()
            else {
                panic!("missing VP8 config");
            };
            assert_eq!(video.vpcc.level, expected);
        }
    }

    #[test]
    fn vp8_catalog_only_delivers_a_complete_and_lossless_configuration() {
        use codec_common::video::Vp8VideoConfig;
        use codec_vp8::vpcc::VpLevel;

        for (dimensions, level, full_range, independent) in [
            (None, VpLevel::L1_0, false, false),
            (Some((64, 64)), VpLevel::L1_0, false, true),
            (Some((64, 64)), VpLevel::L1_0, true, false),
            (Some((1280, 720)), VpLevel::L1_0, false, false),
            (Some((1280, 720)), VpLevel::Undefined, false, false),
            (Some((1280, 720)), VpLevel::L3_1, false, true),
        ] {
            let mut cfg = Vp8VideoConfig::default();
            if let Some((w, h)) = dimensions {
                cfg.width = Some(w);
                cfg.height = Some(h);
            }
            cfg.vpcc.level = level;
            cfg.vpcc.video_full_range_flag = full_range;
            let expected = VideoConfig::Vp8(cfg);
            let mut egress = MoqEgressEngine::default();
            egress
                .push_frame(
                    std::time::Instant::now(),
                    &MediaFrame::VideoConfig {
                        timestamp_nano: 0,
                        layer_id: None,
                        config: Box::new(expected.clone()),
                    },
                )
                .unwrap();
            let catalog = egress.latest_catalog_object().unwrap();
            let MsfCatalogDocument::Snapshot(snapshot) =
                MsfCatalogDocument::from_json_slice(&catalog.payload).unwrap()
            else {
                unreachable!()
            };
            let mut ingest = MoqIngestEngine::new();
            ingest.snapshot(&catalog.payload).unwrap();
            let source = snapshot.init_source(&snapshot.tracks[0]).unwrap();
            let config = ingest.track_config(&full("video"));
            if independent {
                assert!(source.is_none());
                assert!(
                    matches!(config.map(|f| f.as_ref()), Some(MediaFrame::VideoConfig { config, .. })
                    if config.same_decoder_config(&expected))
                );
            } else {
                assert!(matches!(
                    source,
                    Some(MsfInitSource::ObjectProperty(LocProperty::ID_VIDEO_CONFIG))
                ));
                assert!(config.is_none());
            }
        }
    }

    #[test]
    fn vp_catalog_and_inline_declarations_wait_for_their_own_picture() {
        use crate::codec_bridge::build_video_msf_track;
        use codec_common::video::{Vp8VideoConfig, Vp9VideoConfig};
        use codec_vp8::vpcc::{VpCodecConfigurationRecord, VpLevel};
        let record = VpCodecConfigurationRecord {
            level: VpLevel::Undefined,
            video_full_range_flag: true,
            ..VpCodecConfigurationRecord::vp8_default()
        };
        for (config, key, inter) in [
            (
                VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(record)),
                Bytes::from_static(b"\x50\0\0\x9d\x01\x2a\x40\x01\xc0\0\x11\x22"),
                Bytes::from_static(b"\x31\0\0\xaa\xbb"),
            ),
            (
                VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(record)),
                Bytes::from_static(b"\x82\x49\x83\x42\0\x13\xf0\x0b\xf6\x06\x38\x24\x1c\x18\x42\0"),
                Bytes::from_static(b"\x88"),
            ),
        ] {
            let mut ingest = MoqIngestEngine::new();
            let (mut track, init) = build_video_msf_track(&config, None, None, None, None).unwrap();
            track.init_ref = Some("vp".into());
            let catalog = MsfCatalogDocument::Snapshot(MsfCatalog {
                init_data_list: vec![moq_formats::msf::MsfInitData {
                    id: "vp".into(),
                    source: MsfInitSource::ObjectProperty(LocProperty::ID_VIDEO_CONFIG),
                }],
                tracks: vec![track],
                ..Default::default()
            })
            .to_json_vec()
            .unwrap();
            assert!(ingest.snapshot(&catalog).unwrap().is_empty());
            assert!(ingest.track_config(&full("video")).is_none());
            let first = ingest
                .on_media_object(
                    &full("video"),
                    GroupId(0),
                    ObjectId(0),
                    &[
                        LocProperty::Timestamp(5),
                        LocProperty::VideoConfig(init.unwrap()),
                    ],
                    key.clone(),
                )
                .unwrap();
            assert_eq!(first.len(), 2);
            let MediaFrame::VideoConfig { config, .. } = &first[0].frame else {
                panic!("expected configuration before keyframe");
            };
            assert_eq!(config.dimensions(), Some((320, 192)));
            assert!(
                matches!(config.as_ref(),
                VideoConfig::Vp8(c) if c.vpcc == record)
                    || matches!(config.as_ref(), VideoConfig::Vp9(c) if c.vpcc == record)
            );
            assert!(first[1].frame.is_video_key_frame());
            let repeat = ingest
                .on_media_object(
                    &full("video"),
                    GroupId(1),
                    ObjectId(0),
                    &[LocProperty::Timestamp(6)],
                    key.clone(),
                )
                .unwrap();
            assert_eq!(repeat.len(), 1);
            let changed = Bytes::from_static(&[1, 0, 0, 0, 0, 21, 0x82, 2, 2, 2, 0, 0]);
            let waiting = ingest
                .on_media_object(
                    &full("video"),
                    GroupId(1),
                    ObjectId(1),
                    &[LocProperty::Timestamp(7), LocProperty::VideoConfig(changed)],
                    inter,
                )
                .unwrap();
            assert!(waiting.is_empty());
            assert!(ingest.track_config(&full("video")).is_none());
            let next = ingest
                .on_media_object(
                    &full("video"),
                    GroupId(2),
                    ObjectId(0),
                    &[LocProperty::Timestamp(8)],
                    key,
                )
                .unwrap();
            assert_eq!(next.len(), 2);
            let MediaFrame::VideoConfig { config, .. } = &next[0].frame else {
                panic!("expected new declaration");
            };
            let updated = match config.as_ref() {
                VideoConfig::Vp8(c) => c.vpcc,
                VideoConfig::Vp9(c) => c.vpcc,
                _ => panic!(),
            };
            assert_eq!(updated.level, VpLevel::L2_1);
            assert_eq!(config.dimensions(), Some((320, 192)));
        }
    }

    #[test]
    fn test_moq_vp8_egress_and_ingest_roundtrip() {
        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();

        // 1280x720 VP8 keyframe + interframe
        let vp8_kf = Bytes::from_static(&[
            0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x00, 0x05, 0xD0, 0x02, 0x11, 0x22,
        ]);
        let vp8_inter = Bytes::from_static(&[0x31, 0x00, 0x00, 0xAA, 0xBB]);

        let mut events = Vec::new();
        events.extend(
            egress
                .push_frame(
                    now,
                    &MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::VP8,
                            FrameType::KeyFrame,
                            MediaFrameTimestamp::with_timestamp_nano(0),
                        ),
                        payload: VideoFrameUnit::Vp8 {
                            frame: vp8_kf.clone(),
                        },
                    },
                )
                .unwrap(),
        );
        events.extend(
            egress
                .push_frame(
                    now,
                    &MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::VP8,
                            FrameType::CodedFrames,
                            MediaFrameTimestamp::with_timestamp_nano(33_333_000),
                        ),
                        payload: VideoFrameUnit::Vp8 {
                            frame: vp8_inter.clone(),
                        },
                    },
                )
                .unwrap(),
        );

        let mut out_frames = Vec::new();
        for ev in events {
            if let MoqEgressEvent::Object(obj) = ev {
                out_frames.extend(
                    ingest
                        .on_media_object(
                            &full(obj.track.track_name()),
                            obj.group_id,
                            obj.object_id,
                            &obj.properties,
                            obj.payload,
                        )
                        .unwrap()
                        .into_iter()
                        .map(|item| item.frame),
                );
            }
        }

        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. }
                if matches!(config.as_ref(), VideoConfig::Vp8(c) if c.width == Some(1280) && c.height == Some(720))
        )));
        let vids: Vec<_> = out_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .collect();
        assert_eq!(vids.len(), 2);
        assert!(vids[0].is_video_key_frame());
        assert!(!vids[1].is_video_key_frame());
        assert_eq!(vids[0].video_codec_id(), Some(VideoCodecCommon::VP8));
    }

    #[test]
    fn test_moq_vp9_egress_and_ingest_roundtrip() {
        use std::num::NonZeroU32;

        use codec_vp9::header::{
            Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
            Vp9IntraFrameInfo, Vp9Profile,
        };

        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();

        let kf_hdr = Vp9FrameHeader {
            profile: Vp9Profile::Profile0,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: codec_vp8::vpcc::VpBitDepth::Bit8,
                        color_space: Vp9ColorSpace::Bt709,
                        color_range: Vp9ColorRange::StudioSwing,
                        subsampling_x: true,
                        subsampling_y: true,
                    },
                    width: NonZeroU32::new(1920).unwrap(),
                    height: NonZeroU32::new(1080).unwrap(),
                    render_width: NonZeroU32::new(1920).unwrap(),
                    render_height: NonZeroU32::new(1080).unwrap(),
                },
            },
        };
        let vp9_kf = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x11, 0x22]).unwrap());

        let events = egress
            .push_frame(
                now,
                &MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP9,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: VideoFrameUnit::Vp9 { frame: vp9_kf },
                },
            )
            .unwrap();

        let mut out_frames = Vec::new();
        for ev in events {
            if let MoqEgressEvent::Object(obj) = ev {
                out_frames.extend(
                    ingest
                        .on_media_object(
                            &full(obj.track.track_name()),
                            obj.group_id,
                            obj.object_id,
                            &obj.properties,
                            obj.payload,
                        )
                        .unwrap()
                        .into_iter()
                        .map(|item| item.frame),
                );
            }
        }

        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. }
                if matches!(config.as_ref(), VideoConfig::Vp9(_))
        )));
        let vids: Vec<_> = out_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .collect();
        assert_eq!(vids.len(), 1);
        assert!(vids[0].is_video_key_frame());
        assert_eq!(vids[0].video_codec_id(), Some(VideoCodecCommon::VP9));
    }

    fn annex_b(units: &[&[u8]]) -> Bytes {
        let mut raw = Vec::new();
        for unit in units {
            raw.extend_from_slice(&[0, 0, 0, 1]);
            raw.extend_from_slice(unit);
        }
        raw.into()
    }

    #[test]
    fn damaged_avc_parameters_do_not_disappear_behind_a_later_valid_entry() {
        use codec_h264::errors::H264CodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let name = "video?signature=PRIVATE";
        let props = [
            LocProperty::Timestamp(4000),
            LocProperty::CodecString(WebCodecsCodec::Avc3 {
                profile_idc: 0x42,
                constraint_flags: 0xc0,
                level_idc: 0x1e,
            }),
        ];
        let mut ingest = MoqIngestEngine::default();
        for (bad, kind, index) in [
            (
                annex_b(&[&[0x67, 0x42], TEST_SPS_NALU, TEST_PPS_NALU]),
                "sps",
                0,
            ),
            (annex_b(&[TEST_SPS_NALU, &[0x68], TEST_PPS_NALU]), "pps", 1),
            (annex_b(&[&[0x67, 0x42]]), "sps", 0),
        ] {
            let error = ingest
                .on_media_object(&full(name), GroupId(8), ObjectId(3), &props, bad)
                .unwrap_err();
            assert!(find_source::<H264CodecError>(&error).is_some());
            let report = DiagnosticReport::capture(&error).to_string();
            for part in [
                "moq.decode_video",
                "codec=h264",
                "group=8",
                "object=3",
                "codec.avc_parameter",
                &format!("kind={kind}"),
                &format!("index={index}"),
            ] {
                assert!(report.contains(part), "{report}");
            }
            assert!(!report.contains("PRIVATE"));
            assert!(ingest.declared_media_track_names().is_empty());
        }
        let mut receive = |object, units: &[&[u8]]| {
            ingest.on_media_object(
                &full(name),
                GroupId(8),
                ObjectId(object),
                &props,
                annex_b(units),
            )
        };
        let early = receive(3, &[TEST_SPS_NALU]).unwrap();
        assert!(!early.iter().any(|item| item.frame.is_sequence_header()));
        let ready = receive(4, &[TEST_PPS_NALU, TEST_IDR_NALU]).unwrap();
        assert_eq!(ready.len(), 2);
        assert!(ready[0].frame.is_sequence_header());
        assert!(ready[1].frame.is_video_key_frame());
        let damaged = receive(5, &[TEST_SPS_NALU, &[0x68, 0x80]]).unwrap_err();
        assert!(find_source::<H264CodecError>(&damaged).is_some());
        let retry = receive(5, &[TEST_SPS_NALU, TEST_PPS_NALU, TEST_IDR_NALU]).unwrap();
        assert_eq!(retry.len(), 1);
        assert!(retry[0].frame.is_video_key_frame());
    }

    #[test]
    fn inband_hevc_rejects_damaged_entries_before_installing_a_track() {
        use codec_hevc::{
            errors::HevcCodecError,
            params::{HevcPps, HevcSps, HevcSpsId},
        };
        use std::num::NonZeroU32;
        use wire_codec::WireEncode;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let size = NonZeroU32::new(128).unwrap();
        let first = HevcSps::minimal_main(size, size, Default::default());
        let sps = first.to_nalu().encode_to_bytes().unwrap();
        let mut second = first;
        second.sps_id = HevcSpsId::try_new(1).unwrap();
        second.pic_width_in_luma_samples = NonZeroU32::new(256).unwrap();
        let other = second.to_nalu().encode_to_bytes().unwrap();
        let pps = HevcPps::default().to_nalu().encode_to_bytes().unwrap();
        let name = "private-video?signature=secret";
        let props = [
            LocProperty::Timestamp(7000),
            LocProperty::CodecString(WebCodecsCodec::Hev1(Default::default())),
        ];
        let mut ingest = MoqIngestEngine::default();
        for (bad, field) in [
            (annex_b(&[&[0x42, 1], &sps, &pps]), "kind=sps"),
            (annex_b(&[&sps, &[0x44, 1], &pps]), "kind=pps"),
            (annex_b(&[&[0x40, 1]]), "kind=vps"),
            (annex_b(&[&sps, &[0x44]]), "index=1"),
        ] {
            let err = ingest
                .on_media_object(&full(name), GroupId(17), ObjectId(4), &props, bad)
                .unwrap_err();
            assert!(find_source::<HevcCodecError>(&err).is_some());
            let report = DiagnosticReport::capture(&err).to_string();
            for part in [
                "moq.decode_video",
                "codec=hevc",
                "group=17",
                "object=4",
                field,
            ] {
                assert!(report.contains(part), "{report}");
            }
            assert!(!report.contains("secret"));
            assert!(ingest.declared_media_track_names().is_empty());
        }
        let mut receive = |units: &[&[u8]]| {
            ingest
                .on_media_object(
                    &full(name),
                    GroupId(17),
                    ObjectId(4),
                    &props,
                    annex_b(units),
                )
                .unwrap()
        };
        assert_eq!(receive(&[&sps]).len(), 1);
        let first = receive(&[&sps, &other, &pps]);
        assert_eq!(first.len(), 2);
        assert!(
            matches!(&first[0].frame, MediaFrame::VideoConfig {config, ..}
            if config.dimensions() == Some((128, 128)))
        );
        assert_eq!(receive(&[&sps, &other, &pps]).len(), 1);
        // A change before the final SPS still changes the decoder record.
        assert_eq!(receive(&[&other, &sps, &pps]).len(), 2);
        assert_eq!(receive(&[&sps, &pps]).len(), 2);
    }

    #[test]
    fn test_hevc_hvc1_egress_to_ingest_roundtrip() {
        use std::num::NonZeroU32;

        use codec_common::video::HevcVideoConfig;
        use codec_hevc::{
            nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
            params::{HevcPps, HevcSps, HevcVps},
            ptl::HevcProfileTierLevel,
        };

        let vps = HevcVps::default();
        let sps = HevcSps::minimal_main(
            NonZeroU32::new(1920).unwrap(),
            NonZeroU32::new(1080).unwrap(),
            HevcProfileTierLevel::default(),
        );
        let pps = HevcPps::default();
        let vcfg = VideoConfig::from(HevcVideoConfig {
            vps: Some(vps),
            sps: Some(sps),
            pps: Some(pps),
            hvcc: None,
        });
        let idr = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
            Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF]),
        );

        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();
        let mut out_frames = Vec::new();
        for in_frame in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::HEVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Hevc {
                    nal_units: vec![idr],
                },
            },
        ] {
            for ev in egress.push_frame(now, &in_frame).unwrap() {
                if let MoqEgressEvent::Object(obj) = ev {
                    out_frames.extend(
                        ingest
                            .on_media_object(
                                &full(obj.track.track_name()),
                                obj.group_id,
                                obj.object_id,
                                &obj.properties,
                                obj.payload,
                            )
                            .unwrap()
                            .into_iter()
                            .map(|item| item.frame),
                    );
                }
            }
        }
        let cat_json =
            std::str::from_utf8(&egress.latest_catalog_object().unwrap().payload).unwrap();
        assert!(cat_json.contains("hvc1.1.6.L120.B0"));
        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. } if config.dimensions() == Some((1920, 1080))
        )));
        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::Video { frame_info, .. }
                if frame_info.codec_id == VideoCodecCommon::HEVC && frame_info.frame_type == FrameType::KeyFrame
        )));
    }

    #[test]
    fn test_av1_av01_egress_to_ingest_roundtrip() {
        // AV1-ISOBMFF §5 defaults the codec string to BT.709 even when
        // the sequence header omits the color description.
        check_av1_roundtrip(Av1ColorConfig::default(), "av01.0.08M.08", 1);
    }

    #[test]
    fn av1_catalog_preserves_explicit_unspecified_color() {
        check_av1_roundtrip(
            Av1ColorConfig {
                color_description_present: true,
                ..Default::default()
            },
            "av01.0.08M.08.0.110.02.02.02.0",
            2,
        );
    }

    #[test]
    fn av1_catalog_preserves_full_range_without_a_color_description() {
        check_av1_roundtrip(
            Av1ColorConfig {
                color_range: true,
                ..Default::default()
            },
            "av01.0.08M.08.0.110.01.01.01.1",
            1,
        );
    }

    fn check_av1_roundtrip(color_config: Av1ColorConfig, expected: &str, cicp: u8) {
        use std::num::NonZeroU32;

        use codec_av1::{
            obu::{Av1Obu, Av1ObuType, encode_av1_obus},
            seq::{Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
        };
        use codec_common::video::Av1VideoConfig;
        use wire_codec::TextInspect;

        let seq = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: false,
            seq_level_idx_0: Av1Level::LEVEL_4_0,
            seq_tier_0: Av1Tier::Main,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(1920).unwrap(),
            max_frame_height: NonZeroU32::new(1080).unwrap(),
            color_config,
            film_grain_params_present: false,
            tools: Default::default(),
        };
        let vcfg = VideoConfig::from(Av1VideoConfig::from_sequence_header(&seq, None).unwrap());
        let kf_sample = encode_av1_obus(&[
            seq.to_obu().unwrap(),
            Av1Obu::new(
                Av1ObuType::Frame,
                // show_existing_frame=0, KEY_FRAME, show_frame=1.
                Bytes::from_static(&[0x10, 0xCA, 0xFE, 0xBA, 0xBE]),
            ),
        ]);
        let hidden = encode_av1_obus(&[Av1Obu::new(
            Av1ObuType::Frame,
            Bytes::from_static(&[0x00, 0xCA, 0xFE, 0xBA, 0xBE]),
        )]);

        let now = std::time::Instant::now();
        let mut egress = MoqEgressEngine::new(2);
        let mut ingest = MoqIngestEngine::new();
        let mut out_frames = Vec::new();
        for in_frame in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Av1 { frame: kf_sample },
            },
            // The publisher marks the next object independent too. A hidden
            // KEY_FRAME does not reset all reference slots (AV1 §5.9.2).
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Av1 { frame: hidden },
            },
        ] {
            for ev in egress.push_frame(now, &in_frame).unwrap() {
                if let MoqEgressEvent::Object(obj) = ev {
                    out_frames.extend(
                        ingest
                            .on_media_object(
                                &full(obj.track.track_name()),
                                obj.group_id,
                                obj.object_id,
                                &obj.properties,
                                obj.payload,
                            )
                            .unwrap()
                            .into_iter()
                            .map(|item| item.frame),
                    );
                }
            }
        }
        let cat_json =
            std::str::from_utf8(&egress.latest_catalog_object().unwrap().payload).unwrap();
        let report = MsfCatalog::inspect_text(cat_json);
        let codec = report.tree.find_by_path("tracks.item[0].codec").unwrap();
        assert_eq!(
            &cat_json[codec.span.byte_range()],
            format!(r#""{expected}""#)
        );
        let catalog = ingest.catalog().unwrap();
        assert_eq!(report.parsed.unwrap(), *catalog);
        let Some(WebCodecsCodec::Av01(params)) = &catalog.tracks[0].codec else {
            panic!("missing AV1 codec parameters");
        };
        assert_eq!(
            [
                params.color_primaries.as_u8(),
                params.transfer_characteristics.as_u8(),
                params.matrix_coefficients.as_u8()
            ],
            [cicp; 3],
        );
        assert_eq!(params.full_range, color_config.color_range);
        assert!(out_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. } if config.dimensions() == Some((1920, 1080))
                && matches!(config.as_ref(), VideoConfig::Av1(av1)
                    if av1.sequence_header.as_ref().is_some_and(|s| s.color_config == color_config))
        )));
        let kinds: Vec<_> = out_frames
            .iter()
            .filter_map(|f| match f {
                MediaFrame::Video { frame_info, .. }
                    if frame_info.codec_id == VideoCodecCommon::AV1 =>
                {
                    Some(frame_info.frame_type)
                }
                _ => None,
            })
            .collect();
        assert_eq!(kinds, [FrameType::KeyFrame, FrameType::CodedFrames]);
    }
}
