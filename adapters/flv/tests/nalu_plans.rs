//! Cross-format assertions use the announced record to split each sample.
//! Checking only a matching mux/demux pair would miss a shared width bug.
use std::num::NonZeroU32;

use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::{HevcDecoderConfigurationRecord, HevcNaluLengthSize},
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    params::{HevcPps, HevcSps, HevcSpsId, HevcVps},
};
use flv_adapter::{FlvDemuxState, FlvMuxOptions, FlvMuxState, flv_tag_to_media_frames};
use flv_formats::tag::{
    FLVTag,
    enhanced::{AvMultiTrackType, ex_video::ex_video_header::VideoTrackInfo},
    flv_tag_body::FLVTagBody,
    flv_tag_header::FLVTagType,
    video_tag_header::VideoTagHeader,
};
use media_core::MediaFrame;
use moq_adapter::{
    egress::{MoqEgressEngine, MoqEgressEvent},
    ingest::MoqIngestEngine,
};
use moq_formats::{
    loc::LocProperty,
    msf::{MsfCatalogDocument, MsfInitSource},
    primitives::{FullTrackName, GroupId, ObjectId, TrackNamespace},
};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode, WireEncode, nalu::split_length_prefixed_nalus};

const CODECS: [VideoCodecCommon; 2] = [VideoCodecCommon::AVC, VideoCodecCommon::HEVC];

fn avcc(width: u8) -> AvcDecoderConfigurationRecord {
    let sps = NalUnit::decode_exact(
        &[
            0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x01, 0xfb, 0x01, 0x10, 0, 0, 3, 0, 0x10, 0, 0, 3,
            3, 0xc0, 0xf1, 0x42, 0x99, 0x60,
        ][..],
    )
    .unwrap();
    let pps = NalUnit::decode_exact(&[0x68, 0xcb, 0x83, 0xcb, 0x20][..]).unwrap();
    let sps = Sps::try_from(&sps).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let mut record = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    record.length_size_minus_one = width - 1;
    // The PPS references the second SPS, not the first one in wire order.
    let mut other = record.sequence_parameter_sets[0].clone();
    other.parameter_set.seq_parameter_set_id = 1;
    other.parameter_set.pic_width_in_mbs_minus1 += 1;
    record.sequence_parameter_sets.insert(0, other);
    record.num_of_sequence_parameter_sets = 2;
    record
}
fn hvcc(width: u8) -> HevcDecoderConfigurationRecord {
    let sps = HevcSps::minimal_main(
        NonZeroU32::new(1920).unwrap(),
        NonZeroU32::new(1080).unwrap(),
        Default::default(),
    );
    let mut other = sps;
    other.sps_id = HevcSpsId::try_new(1).unwrap();
    other.pic_width_in_luma_samples = NonZeroU32::new(640).unwrap();
    let mut record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
        vec![
            HevcNalUnit::from(&HevcVps::default())
                .encode_to_bytes()
                .unwrap(),
        ],
        vec![
            HevcNalUnit::from(&other).encode_to_bytes().unwrap(),
            HevcNalUnit::from(&sps).encode_to_bytes().unwrap(),
        ],
        vec![
            HevcNalUnit::from(&HevcPps::default())
                .encode_to_bytes()
                .unwrap(),
        ],
        &sps,
    )
    .unwrap();
    record.length_size = HevcNaluLengthSize::try_from_minus_one(width - 1).unwrap();
    record
}
fn config(codec: VideoCodecCommon, width: u8) -> MediaFrame {
    let config = match codec {
        VideoCodecCommon::AVC => VideoConfig::from(avcc(width)),
        VideoCodecCommon::HEVC => VideoConfig::try_from(hvcc(width)).unwrap(),
        _ => unreachable!(),
    };
    MediaFrame::VideoConfig {
        timestamp_nano: 0,
        layer_id: None,
        config: Box::new(config),
    }
}

fn sample(codec: VideoCodecCommon, offset: i64) -> MediaFrame {
    let payload = match codec {
        VideoCodecCommon::AVC => VideoFrameUnit::H264 {
            nal_units: vec![
                NalUnit::decode_exact(&[0x65, 0x88, 0x84, 0, 0x10][..]).unwrap(),
                NalUnit::decode_exact(&[0x41, 0x9a, 0x24, 0x6c][..]).unwrap(),
            ],
        },
        VideoCodecCommon::HEVC => VideoFrameUnit::Hevc {
            nal_units: vec![
                HevcNalUnit::new(
                    HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                    Bytes::from_static(b"one"),
                ),
                HevcNalUnit::new(
                    HevcNaluHeader::new(HevcNaluType::TrailR),
                    Bytes::from_static(b"second"),
                ),
            ],
        },
        _ => unreachable!(),
    };
    let ts = MediaFrameTimestamp::new((9_000_000 + offset) as u64 * 1_000_000, 9_000_000_000_000);
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(codec, FrameType::KeyFrame, ts),
        payload,
    }
}
fn bytes(frame: &MediaFrame) -> Vec<Bytes> {
    let MediaFrame::Video { payload, .. } = frame else {
        panic!("expected sample")
    };
    match payload {
        VideoFrameUnit::H264 { nal_units } => nal_units
            .iter()
            .map(|n| n.encode_to_bytes().unwrap())
            .collect(),
        VideoFrameUnit::Hevc { nal_units } => nal_units
            .iter()
            .map(|n| n.encode_to_bytes().unwrap())
            .collect(),
        _ => unreachable!(),
    }
}
fn wire(tag: FLVTag, state: &mut FlvDemuxState) -> MediaFrame {
    let data = tag.encode_to_bytes().unwrap();
    assert_eq!(data.len(), tag.tag_header.data_size as usize + 11);
    flv_tag_to_media_frames(FLVTag::decode_exact(data).unwrap(), state)
        .unwrap()
        .pop()
        .unwrap()
}
fn split(payload: Bytes, width: u8) -> Vec<Bytes> {
    let mut reader = ByteReader::from_bytes(payload);
    let units = split_length_prefixed_nalus(&mut reader, width).unwrap();
    assert!(reader.is_empty());
    units
}

#[test]
fn flv_to_moq_catalog_and_inline_cover_both_codecs_and_every_source_width() {
    for codec in CODECS {
        let mut mux = FlvMuxState::default();
        let mut demux = FlvDemuxState::default();
        for width in [1, 2, 4, 1] {
            let config = wire(
                mux.mux(&config(codec, width), FlvMuxOptions::enhanced(true))
                    .unwrap()
                    .unwrap(),
                &mut demux,
            );
            let MediaFrame::VideoConfig { config: source, .. } = &config else {
                panic!()
            };
            assert_eq!(source.nalu_length_size(), Some(width));
            assert_eq!(demux.video_nalu_length_for(0), width);
            let original = match source.as_ref() {
                VideoConfig::H264(c) => {
                    assert_eq!(c.sps.as_ref().unwrap().seq_parameter_set_id, 0);
                    c.avc_decoder_configuration_record
                        .as_ref()
                        .unwrap()
                        .encode_to_bytes()
                        .unwrap()
                }
                VideoConfig::Hevc(c) => {
                    assert_eq!(source.dimensions(), Some((1920, 1080)));
                    c.hvcc.as_ref().unwrap().encode_to_bytes().unwrap()
                }
                _ => unreachable!(),
            };
            let frame = sample(codec, 0);
            let expected = bytes(&frame);
            let tag = mux
                .mux(&frame, FlvMuxOptions::enhanced(true))
                .unwrap()
                .unwrap();
            let FLVTagBody::Video { body, .. } = &tag.body_with_filter.body else {
                panic!()
            };
            assert_eq!(split(body.clone(), width), expected);
            let decoded = wire(tag, &mut demux);
            assert_eq!(bytes(&decoded), expected);
            let now = std::time::Instant::now();
            let mut sender = MoqEgressEngine::default();
            sender.push_frame(now, &config).unwrap();
            let catalog = sender.latest_catalog_object().unwrap().payload.clone();
            let MsfCatalogDocument::Snapshot(snapshot) =
                MsfCatalogDocument::from_json_slice(&catalog).unwrap()
            else {
                panic!()
            };
            assert!(matches!(
                snapshot.init_source(&snapshot.tracks[0]).unwrap(),
                Some(MsfInitSource::ObjectProperty(LocProperty::ID_VIDEO_CONFIG))
            ));
            let events = sender.push_frame(now, &decoded).unwrap();
            let Some(MoqEgressEvent::Object(obj)) = events.last() else {
                panic!()
            };
            let inline = obj
                .properties
                .iter()
                .find_map(|p| {
                    if let LocProperty::VideoConfig(data) = p {
                        Some(data)
                    } else {
                        None
                    }
                })
                .unwrap();
            let index = if codec == VideoCodecCommon::AVC {
                4
            } else {
                21
            };
            let mut target = original.to_vec();
            target[index] |= 3;
            assert_eq!(inline.as_ref(), target);
            {
                let record = inline;
                let declared = match codec {
                    VideoCodecCommon::AVC => {
                        AvcDecoderConfigurationRecord::decode_exact(record.clone())
                            .unwrap()
                            .length_size_minus_one
                            + 1
                    }
                    VideoCodecCommon::HEVC => {
                        HevcDecoderConfigurationRecord::decode_exact(record.clone())
                            .unwrap()
                            .length_size
                            .byte_len()
                    }
                    _ => unreachable!(),
                };
                assert_eq!(declared, 4);
                assert_eq!(split(obj.payload.clone(), declared), expected);
            }
            assert_eq!(source.nalu_length_size(), Some(width));
            let mut receiver = MoqIngestEngine::default();
            let name = |name: &str| FullTrackName::new(TrackNamespace(vec![]), name);
            receiver
                .on_media_object(&name("catalog"), GroupId(0), ObjectId(0), &[], catalog)
                .unwrap();
            // A damaged declaration must fail atomically. Retry with the
            // original configuration carried by this group's first object.
            target[index] = (target[index] & !3) | 1;
            let mut properties = obj.properties.clone();
            properties.retain(|p| !matches!(p, LocProperty::VideoConfig(_)));
            properties.push(LocProperty::VideoConfig(Bytes::from(target)));
            let err = receiver
                .on_media_object(
                    &name(obj.track.track_name()),
                    obj.group_id,
                    obj.object_id,
                    &properties,
                    obj.payload.clone(),
                )
                .unwrap_err();
            assert!(matches!(
                err,
                moq_adapter::errors::MoqAdapterError::DecodeVideoObject(_)
            ));
            assert!(matches!(
                yams_diagnostics::find_source::<wire_codec::WireCodecError>(&err),
                Some(wire_codec::WireCodecError::InvalidData(
                    "zero-length NAL unit"
                ))
            ));
            properties.pop();
            properties.push(LocProperty::VideoConfig(inline.clone()));
            let items = receiver
                .on_media_object(
                    &name(obj.track.track_name()),
                    obj.group_id,
                    obj.object_id,
                    &properties,
                    obj.payload.clone(),
                )
                .unwrap();
            assert_eq!(bytes(&items.last().unwrap().frame), expected);
        }
    }
}

#[test]
fn signed_composition_limits_and_oversized_second_nal_preserve_the_active_plan() {
    use tokio_util::bytes::BytesMut;
    use wire_codec::{ByteWriter, NaluPackaging, WireEncodeWith};

    for codec in CODECS {
        let mut mux = FlvMuxState::default();
        let mut demux = FlvDemuxState::default();
        let frame = sample(codec, 0);
        assert!(mux.mux(&frame, FlvMuxOptions::enhanced(true)).is_err());
        wire(
            mux.mux(&config(codec, 1), FlvMuxOptions::enhanced(true))
                .unwrap()
                .unwrap(),
            &mut demux,
        );
        for offset in [-8_388_609, -8_388_608, -20, 0, 20, 8_388_607, 8_388_608] {
            let frame = sample(codec, offset);
            let result = mux.mux(&frame, FlvMuxOptions::enhanced(true));
            if !(-8_388_608..=8_388_607).contains(&offset) {
                assert!(result.is_err());
                continue;
            }
            let decoded = wire(result.unwrap().unwrap(), &mut demux);
            // The first representable CTS is -8_388_608 ms. The file
            // origin leaves room for that first presentation timestamp.
            assert_eq!(decoded.get_decode_timestamp_ms(), 8_388_608);
            assert_eq!(
                decoded.get_presentation_timestamp_ms(),
                (8_388_608 + offset) as u64
            );
        }
        let mut large = frame.clone();
        let MediaFrame::Video { payload, .. } = &mut large else {
            panic!()
        };
        match payload {
            VideoFrameUnit::H264 { nal_units } => nal_units[1].body = Bytes::from(vec![1; 255]),
            VideoFrameUnit::Hevc { nal_units } => nal_units[1].payload = Bytes::from(vec![1; 254]),
            _ => unreachable!(),
        }
        let mut out = BytesMut::from(&b"already committed"[..]);
        assert!(
            payload
                .encode_with(
                    &mut ByteWriter::new(&mut out),
                    NaluPackaging::LengthPrefixed { len_bytes: 1 }
                )
                .is_err()
        );
        assert_eq!(&out[..], b"already committed");
        let error = mux.mux(&large, FlvMuxOptions::enhanced(true)).unwrap_err();
        assert!(matches!(
            error,
            flv_adapter::errors::FlvAdapterError::NaluTooLarge(_)
        ));
        assert!(matches!(
            yams_diagnostics::find_source::<wire_codec::WireCodecError>(&error),
            Some(wire_codec::WireCodecError::LengthOverflow {
                value: 256,
                max: 255
            })
        ));
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.length_overflow");
        assert!(report.to_string().contains("len_bytes=1"));
        assert_eq!(
            bytes(&wire(
                mux.mux(&frame, FlvMuxOptions::enhanced(true))
                    .unwrap()
                    .unwrap(),
                &mut demux
            )),
            bytes(&frame)
        );
        wire(
            mux.mux(&config(codec, 2), FlvMuxOptions::enhanced(true))
                .unwrap()
                .unwrap(),
            &mut demux,
        );
        assert_eq!(
            bytes(&wire(
                mux.mux(&large, FlvMuxOptions::enhanced(true))
                    .unwrap()
                    .unwrap(),
                &mut demux
            )),
            bytes(&large)
        );
    }
}

#[test]
fn failed_hevc_synthesis_cannot_replace_a_working_flv_or_moq_configuration() {
    use codec_hevc::{errors::HevcCodecError, params::HevcBitDepth};
    use yams_diagnostics::{DiagnosticReport, find_source};

    let mut mux = FlvMuxState::default();
    let now = std::time::Instant::now();
    let mut moq = MoqEgressEngine::new(2);
    let good = config(VideoCodecCommon::HEVC, 1);
    mux.mux(&good, FlvMuxOptions::enhanced(true))
        .unwrap()
        .unwrap();
    moq.push_frame(now, &good).unwrap();
    let catalog = moq.latest_catalog_object().unwrap().payload.clone();
    let mut bad = good.clone();
    let MediaFrame::VideoConfig { config, .. } = &mut bad else {
        unreachable!()
    };
    let VideoConfig::Hevc(parsed) = config.as_mut() else {
        unreachable!()
    };
    parsed.hvcc = None;
    parsed.sps.as_mut().unwrap().bit_depth_luma = HevcBitDepth::try_new(16).unwrap();
    let flv_error = mux.mux(&bad, FlvMuxOptions::enhanced(true)).unwrap_err();
    let moq_error = moq.push_frame(now, &bad).unwrap_err();
    for error in [&flv_error as &(dyn std::error::Error + 'static), &moq_error] {
        assert!(matches!(
            find_source::<HevcCodecError>(error),
            Some(HevcCodecError::HvccBitDepth {
                field: "bit_depth_luma",
                ..
            })
        ));
        assert_eq!(
            DiagnosticReport::capture(error).code(),
            "hevc.hvcc_bit_depth"
        );
    }
    assert_eq!(moq.latest_catalog_object().unwrap().payload, catalog);
    let frame = sample(VideoCodecCommon::HEVC, 0);
    assert!(mux.mux(&frame, FlvMuxOptions::enhanced(true)).is_err());
    mux.mux(&good, FlvMuxOptions::enhanced(true))
        .unwrap()
        .unwrap();
    mux.mux(&frame, FlvMuxOptions::enhanced(true))
        .unwrap()
        .unwrap();
}

#[test]
fn conflicting_parameters_fail_before_commit_and_require_a_valid_replacement() {
    for codec in CODECS {
        let mut mux = FlvMuxState::default();
        let mut demux = FlvDemuxState::default();
        let active = config(codec, 1);
        wire(
            mux.mux(&active, FlvMuxOptions::enhanced(true))
                .unwrap()
                .unwrap(),
            &mut demux,
        );
        let mut candidate = config(codec, 2);
        let MediaFrame::VideoConfig {
            config: invalid, ..
        } = &mut candidate
        else {
            panic!()
        };
        match invalid.as_mut() {
            VideoConfig::H264(c) => c.sps.as_mut().unwrap().pic_width_in_mbs_minus1 += 2,
            VideoConfig::Hevc(c) => {
                c.sps.as_mut().unwrap().pic_width_in_luma_samples = NonZeroU32::new(720).unwrap()
            }
            _ => unreachable!(),
        }
        let err = mux
            .mux(&candidate, FlvMuxOptions::enhanced(true))
            .unwrap_err();
        assert!(matches!(
            err,
            flv_adapter::errors::FlvAdapterError::EncodeVideoConfig(_)
        ));
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&err).frames()[0].operation(),
            "flv.encode_video_config"
        );
        assert!(
            matches!(mux.mux(&sample(codec, 0), FlvMuxOptions::enhanced(true)),
            Err(flv_adapter::errors::FlvAdapterError::VideoConfigRequired {
                codec: actual, track_id: None, configured: Some(active),
            }) if actual == codec && active == codec)
        );
        // Introduce a second, conflicting SPS with the same ID on the wire.
        let mut malformed = mux
            .mux(&config(codec, 2), FlvMuxOptions::enhanced(true))
            .unwrap()
            .unwrap();
        let FLVTagBody::Video { body, .. } = &mut malformed.body_with_filter.body else {
            panic!()
        };
        *body = match codec {
            VideoCodecCommon::AVC => {
                let mut c = avcc(2);
                c.sequence_parameter_sets[0]
                    .parameter_set
                    .seq_parameter_set_id = 0;
                c.encode_to_bytes().unwrap()
            }
            VideoCodecCommon::HEVC => {
                let mut c = hvcc(2);
                let sets = &mut c.arrays[1].nalus;
                let mut second =
                    HevcSps::try_from(HevcNalUnit::decode_exact(sets[0].clone()).unwrap()).unwrap();
                second.sps_id = HevcSpsId::ZERO;
                sets[0] = HevcNalUnit::from(&second).encode_to_bytes().unwrap();
                c.encode_to_bytes().unwrap()
            }
            _ => unreachable!(),
        };
        let tag = FLVTag::decode_exact(malformed.encode_to_bytes().unwrap()).unwrap();
        assert!(flv_tag_to_media_frames(tag, &mut demux).is_err());
        assert_eq!(demux.video_nalu_length_for(0), 1);
        let blocked = flv_tag_to_media_frames(
            mux.mux(&sample(codec, 0), FlvMuxOptions::enhanced(true))
                .unwrap()
                .unwrap(),
            &mut demux,
        );
        assert!(matches!(blocked,
            Err(flv_adapter::errors::FlvAdapterError::VideoConfigRequired {
                codec: actual, track_id: Some(0), configured: Some(active),
            }) if actual == codec && active == codec));
        wire(
            mux.mux(&active, FlvMuxOptions::enhanced(true))
                .unwrap()
                .unwrap(),
            &mut demux,
        );
        assert_eq!(
            bytes(&wire(
                mux.mux(&sample(codec, 0), FlvMuxOptions::enhanced(true))
                    .unwrap()
                    .unwrap(),
                &mut demux
            )),
            bytes(&sample(codec, 0))
        );
    }
}

#[test]
fn bad_track_neither_claims_single_track_nor_commits_a_multitrack_prefix() {
    let mut single = FlvDemuxState::single_video_track();
    assert!(
        single
            .demux_body(
                FLVTagType::Video,
                0,
                Bytes::from_static(b"\x96\x00avc1\x07\x01")
            )
            .is_err()
    );
    single
        .demux_body(
            FLVTagType::Video,
            0,
            Bytes::from_static(b"\x96\x00avc1\x09\x01\x42\x00\x1e\xfd\xe0\x00"),
        )
        .unwrap();
    let mut mux = FlvMuxState::default();
    let mut demux = FlvDemuxState::default();
    let mut candidate = mux
        .mux(
            &config(VideoCodecCommon::HEVC, 1),
            FlvMuxOptions::enhanced(true),
        )
        .unwrap()
        .unwrap();
    let FLVTagBody::Video {
        header: VideoTagHeader::Enhanced(h),
        body,
    } = &mut candidate.body_with_filter.body
    else {
        panic!()
    };
    let codec = h.tracks[&0].codec;
    h.track_type = Some(AvMultiTrackType::ManyTracks);
    h.tracks.get_mut(&0).unwrap().payload = Some(std::mem::take(body));
    h.tracks.insert(
        1,
        VideoTrackInfo {
            codec,
            composition_time: None,
            payload: Some(Bytes::from_static(b"invalid")),
        },
    );
    assert!(flv_tag_to_media_frames(candidate, &mut demux).is_err());
    assert_eq!(demux.video_nalu_length_for(0), 4);
    assert_eq!(demux.video_nalu_length_for(1), 4);
}
