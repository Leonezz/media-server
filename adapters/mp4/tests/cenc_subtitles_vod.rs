use bytes::Bytes;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use media_core::{MediaFrame, SubtitleFormat, TimedSubtitleSample};
use mp4_adapter::{
    cenc::{CencKey, CencKeyRing, CencProtectionConfig, format_kid_uuid},
    cmaf::{CmafEvent, CmafSegmenter, CmafSegmenterConfig},
    demux::Mp4DemuxConfig,
    errors::Mp4AdapterError,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
    subtitle::CmafSubtitleSegmenter,
    vod::{
        CmafVodArchive, VodSegmentInput, build_dash_segment_base_mpd,
        build_hls_byterange_vod_playlist,
    },
};
use mp4_formats::{
    boxes::{EventMessageBox, MovieFragmentBox, MovieFragmentRandomAccessBox, SegmentIndexBox},
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader},
};
use wire_codec::WireDecode;

fn sample_avcc() -> Bytes {
    // Minimal Baseline 64x64 H.264 avcC (SPS + PPS).
    Bytes::from_static(&[
        0x01, 0x42, 0xC0, 0x1E, 0xFF, 0xE1, 0x00, 0x19, 0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x00,
        0x48, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00, 0x00, 0x0F, 0x03, 0xC5, 0x8B, 0x92, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x04, 0x68, 0xCE, 0x3C, 0x80,
    ])
}

fn idr_frame(ts_ms: u64, fill: u8) -> MediaFrame {
    let mut nalu = Vec::with_capacity(200);
    nalu.push(0x65); // IDR slice
    nalu.extend(std::iter::repeat_n(fill, 199));
    let unit = codec_h264::nalu::NalUnit::decode_exact(Bytes::from(nalu)).unwrap();
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::new(ts_ms * 1_000_000, ts_ms * 1_000_000),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![unit],
        },
    }
}

fn aac_frame(ts_ms: u64, fill: u8) -> MediaFrame {
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::CodedFrames,
            SampleRate::from_hz(48_000),
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from(vec![fill; 64]),
    }
}

fn push_configs(seg: &mut CmafSegmenter) {
    let avcc = AvcDecoderConfigurationRecord::decode_exact(sample_avcc()).unwrap();
    let vcfg = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(avcc)),
        layer_id: None,
    };
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    let acfg = MediaFrame::audio_config(0, AudioConfig::from(asc)).unwrap();
    assert!(seg.push_frame(&vcfg).unwrap().is_empty());
    assert!(seg.push_frame(&acfg).unwrap().is_empty());
}

fn verify_saio_points_to_senc_payload(seg_bytes: &[u8]) {
    let mut slice = Bytes::copy_from_slice(seg_bytes);
    while !slice.is_empty() {
        let (hdr, rest) = BoxHeader::decode_prefix(slice.clone()).unwrap();
        let len = hdr.payload_size.unwrap() as usize;
        if hdr.box_type == FourCC::MOOF {
            let moof_full = slice.slice(..hdr.header_size as usize + len);
            let moof = MovieFragmentBox::decode_exact(rest.slice(..len)).unwrap();
            let traf = &moof.trafs[0];
            assert!(traf.senc.is_some());
            assert!(!traf.saiz.is_empty());
            let saio_off = traf.saio[0].offsets[0] as usize;
            assert!(saio_off >= 16 && saio_off < moof_full.len());
            assert_eq!(&moof_full[saio_off - 12..saio_off - 8], b"senc");
            return;
        }
        slice = rest.slice(len..);
    }
    panic!("no moof box found");
}

#[test]
fn cenc_and_cbcs_roundtrip_saio_missing_key_error_and_emsg() {
    let kid = [0x12u8; 16];
    let key_bytes = [0xA5u8; 16];
    let key = CencKey::new(kid, key_bytes);
    assert!(!format!("{key:?}").contains("a5a5"));

    for protection in [
        CencProtectionConfig::cenc(key.clone()),
        CencProtectionConfig::cbcs(key.clone(), [0x5Au8; 16]),
    ] {
        let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
            min_segment_duration_ns: 0,
            part_target_duration_ns: 1_000_000_000,
            ..Default::default()
        })
        .unwrap()
        .with_cenc(protection)
        .unwrap();
        push_configs(&mut seg);
        seg.queue_emsg(EventMessageBox {
            full_header: FullBoxHeader::new(1, 0),
            scheme_id_uri: "urn:scte:scte35:2013:bin".to_owned(),
            value: "1".to_owned(),
            timescale: 90_000,
            presentation_time: 90_000,
            event_duration: 180_000,
            id: 7,
            message_data: Bytes::from_static(&[0xFC, 0x30, 0x11]),
        });
        let mut events = Vec::new();
        events.extend(seg.push_frame(&idr_frame(0, 0x11)).unwrap());
        events.extend(seg.push_frame(&aac_frame(0, 0x22)).unwrap());
        events.extend(seg.push_frame(&idr_frame(1_000, 0x33)).unwrap());
        events.extend(seg.push_frame(&aac_frame(1_000, 0x44)).unwrap());
        events.extend(seg.finish().unwrap());

        let init = events
            .iter()
            .find_map(|e| match e {
                CmafEvent::Init(i) => Some(i.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(init.cenc.as_ref().unwrap().kid, kid);
        assert!(!init.cenc.as_ref().unwrap().pssh_boxes.is_empty());

        let segments: Vec<_> = events
            .into_iter()
            .filter_map(|e| match e {
                CmafEvent::Segment(s) => Some(s),
                _ => None,
            })
            .collect();
        assert!(!segments.is_empty());
        verify_saio_points_to_senc_payload(&segments[0].bytes);
        assert_eq!(segments[0].events.len(), 1);

        // Missing key fails with EncryptedTrack and never leaks raw key bytes.
        let mut no_key_demux = Fmp4StreamDemuxEngine::new_cmaf(Fmp4StreamDemuxConfig::default());
        let err = no_key_demux
            .push_bytes(&init.bytes, &mut Vec::new())
            .unwrap_err();
        assert!(matches!(
            err,
            Mp4AdapterError::EncryptedTrack {
                kid: err_kid,
                ..
            } if err_kid == kid
        ));
        assert!(!format!("{err}").contains("a5a5"));
        let _ = format_kid_uuid(&kid);

        // Configured key decrypts bit-exact video/audio payloads and recovers emsg.
        let mut demux = Fmp4StreamDemuxEngine::new_cmaf(Fmp4StreamDemuxConfig {
            demux: Mp4DemuxConfig {
                cenc_keys: CencKeyRing::new().with_key(key.clone()),
                ..Default::default()
            },
            ..Default::default()
        });
        let mut out = Vec::new();
        demux.push_bytes(&init.bytes, &mut out).unwrap();
        for s in &segments {
            demux.push_bytes(&s.bytes, &mut out).unwrap();
        }
        let video_fills: Vec<u8> = out
            .iter()
            .filter_map(|f| match f {
                MediaFrame::Video {
                    payload: VideoFrameUnit::H264 { nal_units },
                    ..
                } => Some(nal_units[0].body[0]),
                _ => None,
            })
            .collect();
        assert_eq!(video_fills, vec![0x11, 0x33]);
        let audio_fills: Vec<u8> = out
            .iter()
            .filter_map(|f| match f {
                MediaFrame::Audio { payload, .. } => Some(payload[0]),
                _ => None,
            })
            .collect();
        assert_eq!(audio_fills, vec![0x22, 0x44]);
        assert!(out.iter().any(|f| matches!(
            f,
            MediaFrame::Metadata { metadata, .. }
                if metadata.timed_event.as_ref().is_some_and(|e| e.id == 7)
        )));
    }
}

#[test]
fn subtitle_segmenter_wvtt_and_stpp_roundtrip_and_vod_archive() {
    for fmt in [SubtitleFormat::WebVtt, SubtitleFormat::TtmlImsc1] {
        let mut sub_seg = CmafSubtitleSegmenter::new(fmt, Some("eng".to_owned())).unwrap();
        sub_seg.push_sample(
            500_000_000,
            &TimedSubtitleSample {
                format: fmt,
                duration_ns: 1_000_000_000,
                cue_id: Some("cue-1".to_owned()),
                settings: None,
                language: Some("eng".to_owned()),
                payload: Bytes::from_static(b"Hello caption"),
            },
        );
        let init = sub_seg.init_segment().unwrap();
        let seg0 = sub_seg.render_cmaf_segment(1, 0, 2_000_000_000).unwrap();
        let seg1 = sub_seg
            .render_cmaf_segment(2, 2_000_000_000, 4_000_000_000)
            .unwrap();
        if fmt == SubtitleFormat::WebVtt {
            let vtt = sub_seg.render_webvtt_segment(0, 2_000_000_000);
            assert!(String::from_utf8_lossy(&vtt).contains("Hello caption"));
        }

        let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig {
            demux: Mp4DemuxConfig {
                include_video: false,
                include_audio: false,
                include_subtitles: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let mut out = Vec::new();
        demux.push_bytes(&init, &mut out).unwrap();
        demux.push_bytes(&seg0, &mut out).unwrap();
        demux.push_bytes(&seg1, &mut out).unwrap();
        let subs: Vec<_> = out
            .iter()
            .filter_map(|f| match f {
                MediaFrame::Metadata { metadata, .. } => metadata.subtitle.as_ref(),
                _ => None,
            })
            .collect();
        assert_eq!(subs.len(), 2);
        assert!(String::from_utf8_lossy(&subs[0].payload).contains("Hello caption"));
    }

    // VOD archive with sidx + mfra + HLS/DASH byte-range manifests
    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        min_segment_duration_ns: 0,
        part_target_duration_ns: 1_000_000_000,
        ..Default::default()
    })
    .unwrap();
    push_configs(&mut seg);
    let mut events = Vec::new();
    events.extend(seg.push_frame(&idr_frame(0, 0x10)).unwrap());
    events.extend(seg.push_frame(&aac_frame(0, 0x20)).unwrap());
    events.extend(seg.push_frame(&idr_frame(1_000, 0x30)).unwrap());
    events.extend(seg.push_frame(&aac_frame(1_000, 0x40)).unwrap());
    events.extend(seg.finish().unwrap());
    let init = events
        .iter()
        .find_map(|e| match e {
            CmafEvent::Init(i) => Some(i.bytes.clone()),
            _ => None,
        })
        .unwrap();
    let vod_inputs: Vec<_> = events
        .into_iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(VodSegmentInput {
                start_ns: s.start_ns,
                duration_ns: s.duration_ns,
                independent: s.independent,
                raw_moof_mdat: s.raw_moof_mdat,
            }),
            _ => None,
        })
        .collect();
    let archive = CmafVodArchive::finalize(init, &vod_inputs, 90_000).unwrap();
    let sidx_slice = archive
        .bytes
        .slice(archive.index_range.0 as usize..=archive.index_range.1 as usize);
    let (sidx_hdr, sidx_body) = BoxHeader::decode_prefix(sidx_slice).unwrap();
    assert_eq!(sidx_hdr.box_type, FourCC::SIDX);
    let sidx = SegmentIndexBox::decode_exact(sidx_body).unwrap();
    assert_eq!(sidx.references.len(), vod_inputs.len());

    // Locate trailing mfra using mfro size field.
    let len = archive.bytes.len();
    let mfro_size = u32::from_be_bytes(archive.bytes[len - 4..len].try_into().unwrap()) as usize;
    let mfra_slice = archive.bytes.slice(len - mfro_size..len);
    let (mfra_hdr, mfra_body) = BoxHeader::decode_prefix(mfra_slice).unwrap();
    assert_eq!(mfra_hdr.box_type, FourCC::MFRA);
    let mfra = MovieFragmentRandomAccessBox::decode_exact(mfra_body).unwrap();
    assert!(!mfra.tfras.is_empty());
    assert_eq!(
        mfra.tfras[0].entries[0].moof_offset,
        archive.segments[0].byte_offset
    );

    let m3u8 = build_hls_byterange_vod_playlist("archive.cmfv", &archive);
    assert!(m3u8.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(m3u8.contains("#EXT-X-BYTERANGE:"));
    assert!(m3u8.contains("#EXT-X-ENDLIST"));
    let mpd =
        build_dash_segment_base_mpd("archive.cmfv", Some("avc1.42c01e"), "video/mp4", &archive);
    assert!(mpd.contains("indexRangeExact=\"true\""));
    assert!(mpd.contains("<Initialization range="));
}
