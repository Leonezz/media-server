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
    cmaf::{CmafEvent, CmafMediaTrack, CmafSegmenter, CmafSegmenterConfig},
    demux::Mp4DemuxConfig,
    errors::Mp4AdapterError,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
    subtitle::CmafSubtitleSegmenter,
    vod::{CmafVodArchive, VodSegmentInput},
};
use mp4_formats::{
    boxes::{EventMessageBox, MovieFragmentBox, MovieFragmentRandomAccessBox, SegmentIndexBox},
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader},
};
use wire_codec::WireDecode;

fn sample_avcc() -> Bytes {
    // Real libx264 High profile 128x96 H.264 avcC (matching codec/h264/src/picture.rs fixture).
    let sps: &[u8] = &[
        0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD3, 0x08, 0x36, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04,
        0x00, 0x00, 0x03, 0x00, 0xC8, 0x3C, 0x48, 0x94, 0xE0,
    ];
    let pps: &[u8] = &[0x68, 0xEA, 0xA3, 0xCB, 0x22, 0xC0];
    let mut out = Vec::new();
    out.extend_from_slice(&[0x01, sps[1], sps[2], sps[3], 0xFF, 0xE1]);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(0x01);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    Bytes::from(out)
}

fn idr_frame(ts_ms: u64, fill: u8) -> MediaFrame {
    // Valid H.264 High IDR slice header prefix followed by coded slice data bytes.
    let mut nalu = Vec::with_capacity(205);
    nalu.extend_from_slice(&[0x65, 0x88, 0x84, 0x00, 0xCF, 0xCC]);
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
        let audio_has_aux = protection.per_sample_iv_size != 0;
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

        for kind in [CmafMediaTrack::Video, CmafMediaTrack::Audio] {
            let (view, header) = init.single_track(kind).unwrap();
            let mut single = Fmp4StreamDemuxEngine::new_cmaf(Fmp4StreamDemuxConfig {
                demux: Mp4DemuxConfig {
                    cenc_keys: CencKeyRing::new().with_key(key.clone()),
                    ..Default::default()
                },
                ..Default::default()
            });
            let mut output = Vec::new();
            single.push_bytes(&header, &mut output).unwrap();
            for segment in &segments {
                let chunks = view
                    .media(segment.bytes.clone())
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                if kind == CmafMediaTrack::Video || audio_has_aux {
                    verify_saio_points_to_senc_payload(&chunks.concat());
                }
                for chunk in chunks {
                    single.push_bytes(&chunk, &mut output).unwrap();
                }
            }
            single.finish_eof().unwrap();
            let payloads: Vec<_> = output
                .iter()
                .filter_map(|frame| match frame {
                    MediaFrame::Audio { payload, .. } => {
                        assert_eq!(kind, CmafMediaTrack::Audio);
                        Some(payload[0])
                    }
                    MediaFrame::Video {
                        payload: VideoFrameUnit::H264 { nal_units },
                        ..
                    } => {
                        assert_eq!(kind, CmafMediaTrack::Video);
                        Some(*nal_units[0].body.last().unwrap())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                payloads,
                match kind {
                    CmafMediaTrack::Video => [0x11, 0x33],
                    CmafMediaTrack::Audio => [0x22, 0x44],
                }
            );
        }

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
                } => Some(*nal_units[0].body.last().unwrap()),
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
        if fmt == SubtitleFormat::WebVtt {
            // [0, 500) vtte, [500, 1500) cue, [1500, 2000) vtte, [2000, 4000) vtte
            assert_eq!(subs.len(), 4);
            assert!(String::from_utf8_lossy(&subs[1].payload).contains("Hello caption"));
        } else {
            assert_eq!(subs.len(), 2);
            assert!(String::from_utf8_lossy(&subs[0].payload).contains("Hello caption"));
        }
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
    let mut vod_inputs: Vec<_> = events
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
    // Prepend a leading emsg box to segment 0 to prove tfra moof_offset skips emsg.
    let leading_emsg = mp4_formats::header::encode_box(
        FourCC::EMSG,
        &EventMessageBox {
            full_header: FullBoxHeader::new(1, 0),
            scheme_id_uri: "urn:test:vod".to_owned(),
            value: "1".to_owned(),
            timescale: 1_000,
            presentation_time: 0,
            event_duration: 1_000,
            id: 5,
            message_data: Bytes::from_static(b"hi"),
        },
    )
    .unwrap();
    let mut seg0_with_emsg =
        bytes::BytesMut::with_capacity(leading_emsg.len() + vod_inputs[0].raw_moof_mdat.len());
    seg0_with_emsg.extend_from_slice(&leading_emsg);
    seg0_with_emsg.extend_from_slice(&vod_inputs[0].raw_moof_mdat);
    vod_inputs[0].raw_moof_mdat = seg0_with_emsg.freeze();

    let archive = CmafVodArchive::finalize(init, &vod_inputs).unwrap();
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
    assert_eq!(mfra.tfras.len(), 2);
    let moof0_off = mfra.tfras[0].entries[0].moof_offset;
    assert_eq!(
        moof0_off,
        archive.segments[0].byte_offset + leading_emsg.len() as u64
    );
    assert_eq!(
        &archive.bytes[moof0_off as usize + 4..moof0_off as usize + 8],
        b"moof"
    );
    assert_eq!(mfra.tfras[0].entries[0].traf_number, 1);
    assert_eq!(mfra.tfras[1].entries[0].traf_number, 2);
    assert_eq!(mfra.tfras[1].entries[0].moof_offset, moof0_off);
}

fn extract_senc_ivs(seg_bytes: &[u8], iv_size: u8) -> Vec<Bytes> {
    let mut slice = Bytes::copy_from_slice(seg_bytes);
    let mut ivs = Vec::new();
    while !slice.is_empty() {
        let (hdr, rest) = BoxHeader::decode_prefix(slice.clone()).unwrap();
        let len = hdr.payload_size.unwrap() as usize;
        if hdr.box_type == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(rest.slice(..len)).unwrap();
            for traf in &moof.trafs {
                if let Some(senc) = &traf.senc {
                    for e in senc.parse_entries(iv_size).unwrap() {
                        ivs.push(e.iv);
                    }
                }
            }
        }
        slice = rest.slice(len..);
    }
    ivs
}

#[test]
fn cenc_16b_iv_cross_instance_and_video_vs_audio_never_reuse_ivs() {
    let key = CencKey::new([0x44; 16], [0x77; 16]);

    // 1. Adjacent >16B samples with 16B IV keep low 64 bits zero and increment upper 64 bits.
    let cfg16 = CencProtectionConfig::cenc(key.clone())
        .with_per_sample_iv_size(16)
        .with_iv_seed([0x01; 8]);
    let mut seg16 = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        min_segment_duration_ns: 0,
        part_target_duration_ns: 1_000_000_000,
        ..Default::default()
    })
    .unwrap()
    .with_cenc(cfg16)
    .unwrap();
    let avcc = AvcDecoderConfigurationRecord::decode_exact(sample_avcc()).unwrap();
    seg16
        .push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc.clone())),
            layer_id: None,
        })
        .unwrap();
    let mut evs = Vec::new();
    evs.extend(seg16.push_frame(&idr_frame(0, 0x11)).unwrap());
    evs.extend(seg16.push_frame(&idr_frame(1_000, 0x22)).unwrap());
    evs.extend(seg16.finish().unwrap());
    let ivs: Vec<Bytes> = evs
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(extract_senc_ivs(&s.bytes, 16)),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(ivs.len(), 2);
    assert_eq!(&ivs[0][8..16], &[0u8; 8]);
    assert_eq!(&ivs[1][8..16], &[0u8; 8]);
    assert_eq!(
        u64::from_be_bytes(ivs[0][0..8].try_into().unwrap()) + 1,
        u64::from_be_bytes(ivs[1][0..8].try_into().unwrap())
    );

    // 2. Two separate instances sharing the same CencKey (CSPRNG) produce distinct IVs.
    let run_video = |cfg: CencProtectionConfig| {
        let mut s = CmafSegmenter::new(CmafSegmenterConfig {
            expect_audio: false,
            min_segment_duration_ns: 0,
            part_target_duration_ns: 1_000_000_000,
            ..Default::default()
        })
        .unwrap()
        .with_cenc(cfg)
        .unwrap();
        s.push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc.clone())),
            layer_id: None,
        })
        .unwrap();
        let mut out = Vec::new();
        out.extend(s.push_frame(&idr_frame(0, 0xAA)).unwrap());
        out.extend(s.finish().unwrap());
        out.into_iter()
            .filter_map(|e| match e {
                CmafEvent::Segment(seg) => Some(extract_senc_ivs(&seg.bytes, 8)),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>()
    };
    let ivs_a = run_video(CencProtectionConfig::cenc(key.clone()));
    let ivs_b = run_video(CencProtectionConfig::cenc(key.clone()));
    assert_ne!(ivs_a, ivs_b);

    // 3. Video-only (track_id=1) vs audio-only (track_id=1) with identical seed still differ.
    let shared_seed = CencProtectionConfig::cenc(key).with_iv_seed([0x22; 8]);
    let vid_ivs = run_video(shared_seed.clone());
    let mut audio_seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: false,
        expect_audio: true,
        min_segment_duration_ns: 0,
        part_target_duration_ns: 1_000_000_000,
        ..Default::default()
    })
    .unwrap()
    .with_cenc(shared_seed)
    .unwrap();
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    audio_seg
        .push_frame(&MediaFrame::audio_config(0, AudioConfig::from(asc)).unwrap())
        .unwrap();
    let mut a_evs = Vec::new();
    a_evs.extend(audio_seg.push_frame(&aac_frame(0, 0xAA)).unwrap());
    a_evs.extend(audio_seg.finish().unwrap());
    let aud_ivs: Vec<Bytes> = a_evs
        .into_iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(seg) => Some(extract_senc_ivs(&seg.bytes, 8)),
            _ => None,
        })
        .flatten()
        .collect();
    assert_ne!(vid_ivs[0], aud_ivs[0]);
}

#[test]
fn cenc_subsample_merging_invalid_prefix_and_vp8_fail_closed() {
    use mp4_adapter::cenc::{CencVideoParams, build_video_subsamples};

    let avcc = AvcDecoderConfigurationRecord::decode_exact(sample_avcc()).unwrap();
    let sets = codec_h264::slice::AvcParameterSets::from_avcc(&avcc);
    let params = CencVideoParams::Avc(sets.clone());
    let sei: &[u8] = &[0x06, 0x05, 0x02, 0xAA, 0xBB, 0x80];
    let raw_avcc = sample_avcc();
    let sps_len = u16::from_be_bytes([raw_avcc[6], raw_avcc[7]]) as usize;
    let sps = &raw_avcc[8..8 + sps_len];
    let pps_len_off = 8 + sps_len + 1;
    let pps_len = u16::from_be_bytes([raw_avcc[pps_len_off], raw_avcc[pps_len_off + 1]]) as usize;
    let pps = &raw_avcc[pps_len_off + 2..pps_len_off + 2 + pps_len];
    let mut slice1 = vec![0x65, 0x88, 0x84, 0x00, 0xCF, 0xCC];
    slice1.extend(std::iter::repeat_n(0x11u8, 64));
    let mut slice2 = vec![0x65, 0x88, 0x84, 0x00, 0xCF, 0xCC];
    slice2.extend(std::iter::repeat_n(0x22u8, 64));
    let (_, _, hdr1) = sets.slice_and_data(&slice1).unwrap();
    let (_, _, hdr2) = sets.slice_and_data(&slice2).unwrap();

    let mut sample = Vec::new();
    for nal in [sei, sps, pps, slice1.as_slice(), slice2.as_slice()] {
        sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        sample.extend_from_slice(nal);
    }
    let subs = build_video_subsamples(&sample, VideoCodecCommon::AVC, 4, &params).unwrap();
    assert_eq!(subs.len(), 2);
    assert_eq!(
        usize::from(subs[0].bytes_of_clear_data),
        (4 + sei.len()) + (4 + sps.len()) + (4 + pps.len()) + 4 + hdr1
    );
    assert_eq!(
        subs[0].bytes_of_protected_data as usize,
        slice1.len() - hdr1
    );
    assert_eq!(usize::from(subs[1].bytes_of_clear_data), 4 + hdr2);
    assert_eq!(
        subs[1].bytes_of_protected_data as usize,
        slice2.len() - hdr2
    );

    // Invalid NALU length prefix fails closed instead of falling back to full-sample encrypt.
    let bad = [0x00, 0x00, 0x01, 0x00, 0x65, 0x88];
    assert!(matches!(
        build_video_subsamples(&bad, VideoCodecCommon::AVC, 4, &params),
        Err(Mp4AdapterError::CencError(_))
    ));

    // VP8 video with CENC fails closed at configuration time.
    let key = CencKey::new([0x55; 16], [0x66; 16]);
    let mut vp8_seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap()
    .with_cenc(CencProtectionConfig::cenc(key))
    .unwrap();
    let vp8_cfg = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(codec_common::video::Vp8VideoConfig {
            width: Some(64),
            height: Some(64),
            vpcc: Default::default(),
        })),
        layer_id: None,
    };
    assert!(matches!(
        vp8_seg.push_frame(&vp8_cfg),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
}

#[test]
fn demux_stsd_clear_to_encv_switch_and_missing_or_mismatched_senc() {
    use mp4_adapter::cenc::{CencVideoParams, build_video_subsamples, encrypt_sample};
    use mp4_formats::{
        boxes::{
            ChunkOffsetBox, FileTypeBox, HandlerBox, MediaBox, MediaHeaderBox, MediaInformationBox,
            MovieBox, MovieExtendsBox, MovieHeaderBox, SampleDescriptionBox, SampleFlags,
            SampleSizeBox, SampleSizeMode, SampleTableBox, SampleToChunkBox, TfhdFlags,
            TimeToSampleBox, TrackBox, TrackExtendsBox, TrackFragmentBox,
            TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox, TrackHeaderBox, TrackRunBox,
            TrunSample,
            cenc::{SampleEncryptionBox, SampleEncryptionEntry},
        },
        header::encode_box,
    };
    use std::num::NonZeroU32;
    use wire_codec::WireEncode;

    let key = CencKey::new([0x77; 16], [0x88; 16]);
    let prot = CencProtectionConfig::cenc(key.clone());
    let avcc_bytes = sample_avcc();
    let avcc = AvcDecoderConfigurationRecord::decode_exact(avcc_bytes.clone()).unwrap();
    let sets = codec_h264::slice::AvcParameterSets::from_avcc(&avcc);
    let clear_entry = mp4_formats::boxes::SampleEntry::Avc {
        kind: mp4_formats::boxes::AvcSampleEntryKind::Avc1,
        visual: mp4_formats::boxes::VisualSampleEntryHeader::new(64, 64),
        avcc: avcc_bytes,
        pasp: None,
        btrt: None,
        visual_ext: Default::default(),
    };
    let enc_entry = clear_entry
        .into_encrypted(FourCC::CENC, 0x0001_0000, prot.to_tenc(true))
        .unwrap();
    let moov = MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(1_000).unwrap(),
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![TrackBox {
            tkhd: TrackHeaderBox::default_video(1, 64, 64, 0),
            tref: None,
            trgr: None,
            edts: None,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    timescale: NonZeroU32::new(90_000).unwrap(),
                    ..Default::default()
                },
                hdlr: HandlerBox::video("VideoHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: SampleTableBox {
                        stsd: SampleDescriptionBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![clear_entry, enc_entry],
                        },
                        stts: TimeToSampleBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: Vec::new(),
                        },
                        ctts: None,
                        stsc: SampleToChunkBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: Vec::new(),
                        },
                        stsz: SampleSizeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            mode: SampleSizeMode::Variable(Vec::new()),
                        },
                        stco: ChunkOffsetBox {
                            full_header: FullBoxHeader::new(0, 0),
                            offsets: Vec::new(),
                        },
                        stss: None,
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                },
            },
            udta: None,
            meta: None,
        }],
        mvex: Some(MovieExtendsBox {
            mehd: None,
            trexs: vec![TrackExtendsBox {
                full_header: FullBoxHeader::new(0, 0),
                track_id: 1,
                default_sample_description_index: 1,
                default_sample_duration: 3_000,
                default_sample_size: 0,
                default_sample_flags: SampleFlags::keyframe(),
            }],
            leva: None,
            treps: Vec::new(),
        }),
        udta: None,
        meta: None,
        pssh: prot.pssh.clone(),
    };
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISO5,
            minor_version: 0x200,
            compatible_brands: vec![FourCC::ISO5, FourCC::ISO6],
        },
    )
    .unwrap();
    let init = [ftyp, encode_box(FourCC::MOOV, &moov).unwrap()].concat();

    let mk_sample = |fill: u8| {
        let mut nal = vec![0x65, 0x88, 0x84, 0x00, 0xCF, 0xCC];
        nal.extend(std::iter::repeat_n(fill, 64));
        let mut out = Vec::new();
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(&nal);
        out
    };
    let mk_frag =
        |seq: u32, desc_idx: u32, tfdt: u64, payload: &[u8], senc: Option<SampleEncryptionBox>| {
            let mut traf = TrackFragmentBox {
                tfhd: TrackFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                    track_id: 1,
                    base_data_offset: None,
                    sample_description_index: Some(desc_idx),
                    default_sample_duration: Some(3_000),
                    default_sample_size: Some(payload.len() as u32),
                    default_sample_flags: Some(SampleFlags::keyframe()),
                },
                tfdt: Some(TrackFragmentDecodeTimeBox {
                    full_header: FullBoxHeader::new(1, 0),
                    base_media_decode_time: tfdt,
                }),
                truns: vec![TrackRunBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sample_count: 1,
                    data_offset: Some(0),
                    first_sample_flags: None,
                    samples: vec![TrunSample::default()],
                }],
                sdtp: None,
                sbgp: Vec::new(),
                sgpd: Vec::new(),
                saiz: Vec::new(),
                saio: Vec::new(),
                senc,
            };
            let dummy = encode_box(
                FourCC::MOOF,
                &MovieFragmentBox {
                    mfhd: mp4_formats::boxes::MovieFragmentHeaderBox {
                        full_header: FullBoxHeader::new(0, 0),
                        sequence_number: seq,
                    },
                    pssh: Vec::new(),
                    trafs: vec![traf.clone()],
                },
            )
            .unwrap();
            traf.truns[0].data_offset = Some((dummy.len() + 8) as i32);
            let moof = encode_box(
                FourCC::MOOF,
                &MovieFragmentBox {
                    mfhd: mp4_formats::boxes::MovieFragmentHeaderBox {
                        full_header: FullBoxHeader::new(0, 0),
                        sequence_number: seq,
                    },
                    pssh: Vec::new(),
                    trafs: vec![traf],
                },
            )
            .unwrap();
            let mut mdat = bytes::BytesMut::new();
            BoxHeader {
                box_type: FourCC::MDAT,
                user_type: None,
                header_size: 8,
                payload_size: Some(payload.len() as u64),
            }
            .encode(&mut wire_codec::ByteWriter::new(&mut mdat))
            .unwrap();
            mdat.extend_from_slice(payload);
            [moof.to_vec(), mdat.to_vec()].concat()
        };

    let clear_s = mk_sample(0x11);
    let mut enc_s = mk_sample(0x22);
    let subs = build_video_subsamples(
        &enc_s,
        VideoCodecCommon::AVC,
        4,
        &CencVideoParams::Avc(sets),
    )
    .unwrap();
    let iv = [0x09u8; 8];
    encrypt_sample(
        mp4_adapter::cenc::CencScheme::Cenc,
        &key,
        &iv,
        0,
        0,
        &mut enc_s,
        &subs,
    )
    .unwrap();
    let senc_ok = SampleEncryptionBox::from_entries(
        true,
        &[SampleEncryptionEntry {
            iv: Bytes::copy_from_slice(&iv),
            subsamples: subs.clone(),
        }],
    )
    .unwrap();
    let senc_mismatch = SampleEncryptionBox::from_entries(
        true,
        &[
            SampleEncryptionEntry {
                iv: Bytes::copy_from_slice(&iv),
                subsamples: subs.clone(),
            },
            SampleEncryptionEntry {
                iv: Bytes::copy_from_slice(&[0x0Au8; 8]),
                subsamples: subs,
            },
        ],
    )
    .unwrap();

    let cfg = Fmp4StreamDemuxConfig {
        demux: Mp4DemuxConfig {
            cenc_keys: CencKeyRing::new().with_key(key.clone()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut d = Fmp4StreamDemuxEngine::new(cfg.clone());
    let mut frames = Vec::new();
    d.push_bytes(&init, &mut frames).unwrap();
    // Clear lead (slot 1, no senc) -> Encrypted (slot 2, valid senc).
    d.push_bytes(&mk_frag(1, 1, 0, &clear_s, None), &mut frames)
        .unwrap();
    d.push_bytes(&mk_frag(2, 2, 3_000, &enc_s, Some(senc_ok)), &mut frames)
        .unwrap();
    let last_bytes: Vec<u8> = frames
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units },
                ..
            } => Some(*nal_units[0].body.last().unwrap()),
            _ => None,
        })
        .collect();
    assert_eq!(last_bytes, vec![0x11, 0x22]);

    // Missing senc on encrypted traf fails closed.
    assert!(matches!(
        d.push_bytes(&mk_frag(3, 2, 6_000, &enc_s, None), &mut Vec::new()),
        Err(Mp4AdapterError::CencError(_))
    ));
    // Mismatched senc count fails closed.
    let mut d2 = Fmp4StreamDemuxEngine::new(cfg.clone());
    d2.push_bytes(&init, &mut Vec::new()).unwrap();
    assert!(matches!(
        d2.push_bytes(
            &mk_frag(1, 2, 0, &enc_s, Some(senc_mismatch)),
            &mut Vec::new()
        ),
        Err(Mp4AdapterError::CencError(_))
    ));

    // Multi-traf moof with out-of-order tfdt (3000 before 0) keeps senc bound 1:1 after DTS sort.
    let mut enc_late = mk_sample(0x33);
    let mut enc_early = mk_sample(0x44);
    let iv_late = [0x03u8; 8];
    let iv_early = [0x04u8; 8];
    let sets2 = codec_h264::slice::AvcParameterSets::from_avcc(&avcc);
    let subs_late = build_video_subsamples(
        &enc_late,
        VideoCodecCommon::AVC,
        4,
        &CencVideoParams::Avc(sets2.clone()),
    )
    .unwrap();
    let subs_early = build_video_subsamples(
        &enc_early,
        VideoCodecCommon::AVC,
        4,
        &CencVideoParams::Avc(sets2),
    )
    .unwrap();
    encrypt_sample(
        mp4_adapter::cenc::CencScheme::Cenc,
        &key,
        &iv_late,
        0,
        0,
        &mut enc_late,
        &subs_late,
    )
    .unwrap();
    encrypt_sample(
        mp4_adapter::cenc::CencScheme::Cenc,
        &key,
        &iv_early,
        0,
        0,
        &mut enc_early,
        &subs_early,
    )
    .unwrap();
    let mk_traf = |tfdt: u64, size: usize, iv: [u8; 8], subs: Vec<_>| TrackFragmentBox {
        tfhd: TrackFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
            track_id: 1,
            base_data_offset: None,
            sample_description_index: Some(2),
            default_sample_duration: Some(3_000),
            default_sample_size: Some(size as u32),
            default_sample_flags: Some(SampleFlags::keyframe()),
        },
        tfdt: Some(TrackFragmentDecodeTimeBox {
            full_header: FullBoxHeader::new(1, 0),
            base_media_decode_time: tfdt,
        }),
        truns: vec![TrackRunBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_count: 1,
            data_offset: Some(0),
            first_sample_flags: None,
            samples: vec![TrunSample::default()],
        }],
        sdtp: None,
        sbgp: Vec::new(),
        sgpd: Vec::new(),
        saiz: Vec::new(),
        saio: Vec::new(),
        senc: Some(
            SampleEncryptionBox::from_entries(
                true,
                &[SampleEncryptionEntry {
                    iv: Bytes::copy_from_slice(&iv),
                    subsamples: subs,
                }],
            )
            .unwrap(),
        ),
    };
    let mut t0 = mk_traf(3_000, enc_late.len(), iv_late, subs_late);
    let mut t1 = mk_traf(0, enc_early.len(), iv_early, subs_early);
    let dummy_multi = encode_box(
        FourCC::MOOF,
        &MovieFragmentBox {
            mfhd: mp4_formats::boxes::MovieFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, 0),
                sequence_number: 1,
            },
            pssh: Vec::new(),
            trafs: vec![t0.clone(), t1.clone()],
        },
    )
    .unwrap();
    t0.truns[0].data_offset = Some((dummy_multi.len() + 8) as i32);
    t1.truns[0].data_offset = Some((dummy_multi.len() + 8 + enc_late.len()) as i32);
    let multi_moof = encode_box(
        FourCC::MOOF,
        &MovieFragmentBox {
            mfhd: mp4_formats::boxes::MovieFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, 0),
                sequence_number: 1,
            },
            pssh: Vec::new(),
            trafs: vec![t0, t1],
        },
    )
    .unwrap();
    let multi_payload = [enc_late, enc_early].concat();
    let mut multi_mdat = bytes::BytesMut::new();
    BoxHeader {
        box_type: FourCC::MDAT,
        user_type: None,
        header_size: 8,
        payload_size: Some(multi_payload.len() as u64),
    }
    .encode(&mut wire_codec::ByteWriter::new(&mut multi_mdat))
    .unwrap();
    multi_mdat.extend_from_slice(&multi_payload);
    let mut d3 = Fmp4StreamDemuxEngine::new(cfg);
    let mut out3 = Vec::new();
    d3.push_bytes(&init, &mut out3).unwrap();
    d3.push_bytes(
        &[multi_moof.to_vec(), multi_mdat.to_vec()].concat(),
        &mut out3,
    )
    .unwrap();
    let sorted_fills: Vec<u8> = out3
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units },
                ..
            } => Some(*nal_units[0].body.last().unwrap()),
            _ => None,
        })
        .collect();
    assert_eq!(sorted_fills, vec![0x44, 0x33]);
}

#[test]
fn subtitle_eviction_multi_cue_wvtt_stpp_escape_emsg_v0_and_live_mux_emsg() {
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};

    // 1. Eviction & budget enforcement + multi-cue simultaneous WebVTT and escaped STPP.
    let mut wvtt = CmafSubtitleSegmenter::new(SubtitleFormat::WebVtt, Some("eng".to_owned()))
        .unwrap()
        .with_budgets(4, 1024);
    for (start_ms, dur_ms, text) in [(200u64, 1000u64, "Cue A"), (500u64, 1000u64, "Cue B")] {
        wvtt.push_sample(
            start_ms * 1_000_000,
            &TimedSubtitleSample {
                format: SubtitleFormat::WebVtt,
                duration_ns: dur_ms * 1_000_000,
                cue_id: None,
                settings: None,
                language: Some("eng".to_owned()),
                payload: Bytes::from(text),
            },
        );
    }
    let init = wvtt.init_segment().unwrap();
    let seg = wvtt.render_cmaf_segment(1, 0, 2_000_000_000).unwrap();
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
    demux.push_bytes(&seg, &mut out).unwrap();
    let texts: Vec<String> = out
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Metadata { metadata, .. } => metadata
                .subtitle
                .as_ref()
                .map(|s| String::from_utf8_lossy(&s.payload).into_owned()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|t| t == "Cue A"));
    assert!(texts.iter().any(|t| t == "Cue B"));

    wvtt.evict_before(1_300_000_000);
    assert_eq!(wvtt.cue_count(), 1);

    let mut stpp = CmafSubtitleSegmenter::new(SubtitleFormat::TtmlImsc1, None).unwrap();
    for text in ["a < b & c", "d \"e\" 'f'"] {
        stpp.push_sample(
            100_000_000,
            &TimedSubtitleSample {
                format: SubtitleFormat::TtmlImsc1,
                duration_ns: 900_000_000,
                cue_id: None,
                settings: None,
                language: None,
                payload: Bytes::from(text),
            },
        );
    }
    let stpp_seg = stpp.render_cmaf_segment(1, 0, 2_000_000_000).unwrap();
    let stpp_str = String::from_utf8_lossy(&stpp_seg);
    assert!(stpp_str.contains("a &lt; b &amp; c"));
    assert!(stpp_str.contains("d &quot;e&quot; &apos;f&apos;"));

    // 2. CmafSegmenter propagates emsg encoding error (timescale == 0).
    let mut bad_seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let avcc = AvcDecoderConfigurationRecord::decode_exact(sample_avcc()).unwrap();
    bad_seg
        .push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc.clone())),
            layer_id: None,
        })
        .unwrap();
    bad_seg.push_frame(&idr_frame(0, 0x11)).unwrap();
    bad_seg.queue_emsg(EventMessageBox {
        full_header: FullBoxHeader::new(1, 0),
        scheme_id_uri: "urn:test".to_owned(),
        value: "1".to_owned(),
        timescale: 0,
        presentation_time: 0,
        event_duration: 100,
        id: 1,
        message_data: Bytes::from_static(b"x"),
    });
    assert!(bad_seg.finish().is_err());

    // 3. Fmp4StreamMuxEngine emits emsg on TimedStreamEvent and emsg v0 anchors to tfdt.
    let mut live_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    live_mux
        .push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap();
    live_mux
        .push_frame(&MediaFrame::Metadata {
            timestamp_nano: 2_000_000_000,
            metadata: Box::new(media_core::StreamMetadata {
                timed_event: Some(media_core::TimedStreamEvent {
                    scheme_id_uri: "urn:scte:scte35:2013:bin".to_owned(),
                    value: "1".to_owned(),
                    id: 9,
                    duration_ns: Some(1_000_000_000),
                    message_data: Bytes::from_static(&[0xFC, 0x01]),
                }),
                ..Default::default()
            }),
        })
        .unwrap();
    live_mux.push_frame(&idr_frame(5_000, 0x11)).unwrap();
    let bytes = live_mux.flush().unwrap().unwrap();
    let mut live_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded = Vec::new();
    live_demux.push_bytes(&bytes, &mut decoded).unwrap();
    assert!(decoded.iter().any(|f| matches!(
        f,
        MediaFrame::Metadata { metadata, .. }
            if metadata.timed_event.as_ref().is_some_and(|e| e.id == 9)
    )));

    // emsg v0 placed before moof anchors its delta onto the fragment tfdt (5000ms + 500ms = 5500ms).
    let emsg_v0 = mp4_formats::header::encode_box(
        FourCC::EMSG,
        &EventMessageBox {
            full_header: FullBoxHeader::new(0, 0),
            scheme_id_uri: "urn:test:v0".to_owned(),
            value: "1".to_owned(),
            timescale: 1_000,
            presentation_time: 500,
            event_duration: 1_000,
            id: 42,
            message_data: Bytes::from_static(b"ok"),
        },
    )
    .unwrap();
    let (init_hdr, rest) = BoxHeader::decode_prefix(bytes.clone()).unwrap();
    let ftyp_len = init_hdr.header_size as usize + init_hdr.payload_size.unwrap() as usize;
    let (moov_hdr, _) =
        BoxHeader::decode_prefix(rest.slice(init_hdr.payload_size.unwrap() as usize..)).unwrap();
    let init_end =
        ftyp_len + moov_hdr.header_size as usize + moov_hdr.payload_size.unwrap() as usize;
    let mut v0_stream = Vec::new();
    v0_stream.extend_from_slice(&bytes[..init_end]);
    v0_stream.extend_from_slice(&emsg_v0);
    // Skip the emitted v1 emsg box right after init.
    let (e1_hdr, _) = BoxHeader::decode_prefix(bytes.slice(init_end..)).unwrap();
    let moof_start = init_end + e1_hdr.header_size as usize + e1_hdr.payload_size.unwrap() as usize;
    v0_stream.extend_from_slice(&bytes[moof_start..]);

    let mut d_v0 = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_v0 = Vec::new();
    d_v0.push_bytes(&v0_stream, &mut out_v0).unwrap();
    let ev_ts = out_v0
        .iter()
        .find_map(|f| match f {
            MediaFrame::Metadata {
                timestamp_nano,
                metadata,
            } if metadata.timed_event.as_ref().is_some_and(|e| e.id == 42) => Some(*timestamp_nano),
            _ => None,
        })
        .expect("anchored emsg v0 event");
    // Fragment was rebased to 0ms (single frame starting at 5000ms -> tfdt=0 -> 0+500ms=500ms).
    assert_eq!(ev_ts, 500_000_000);
}

#[test]
fn subtitle_stsd_preserves_slot_alignment_and_checks_local_data_and_essential_groups() {
    use mp4_formats::{
        boxes::{
            DataEntryUrlBox, DataInformationBox, DataReferenceBox, MovieBox, SampleEntry,
            SampleGroupDescriptionBox, SampleGroupDescriptionEntry, TrackFragmentBox,
            TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox, TrackRunBox, TrunSample,
            subtitle::WebVttSample,
        },
        header::encode_box,
    };

    let sub_seg = CmafSubtitleSegmenter::new(SubtitleFormat::WebVtt, Some("eng".into())).unwrap();
    let base_init = sub_seg.init_segment().unwrap();
    let (ftyp_hdr, rest) = BoxHeader::decode_prefix(base_init.clone()).unwrap();
    let ftyp_payload_len = ftyp_hdr.payload_size.unwrap() as usize;
    let ftyp_end = ftyp_hdr.header_size as usize + ftyp_payload_len;
    let ftyp_bytes = base_init.slice(..ftyp_end);
    let (moov_hdr, moov_payload) =
        BoxHeader::decode_prefix(rest.slice(ftyp_payload_len..)).unwrap();
    let moov_len = moov_hdr.payload_size.unwrap() as usize;
    let base_moov = MovieBox::decode_exact(moov_payload.slice(..moov_len)).unwrap();

    let encode_init = |moov: &MovieBox| -> Bytes {
        let m = encode_box(FourCC::MOOV, moov).unwrap();
        let mut out = Vec::with_capacity(ftyp_bytes.len() + m.len());
        out.extend_from_slice(&ftyp_bytes);
        out.extend_from_slice(&m);
        Bytes::from(out)
    };
    let encode_sub_frag = |desc_index: u32, text: &str, sgpd: Vec<SampleGroupDescriptionBox>| {
        let sample = WebVttSample {
            cues: vec![mp4_formats::boxes::subtitle::WebVttCueBox {
                id: None,
                settings: None,
                payload: text.to_owned(),
                cue_time: None,
            }],
            empty: false,
        }
        .encode_to_bytes()
        .unwrap();
        let traf = TrackFragmentBox {
            tfhd: TrackFragmentHeaderBox {
                full_header: FullBoxHeader::new(
                    0,
                    mp4_formats::boxes::TfhdFlags::DEFAULT_BASE_IS_MOOF,
                ),
                track_id: 3,
                base_data_offset: None,
                sample_description_index: Some(desc_index),
                default_sample_duration: None,
                default_sample_size: None,
                default_sample_flags: None,
            },
            tfdt: Some(TrackFragmentDecodeTimeBox {
                full_header: FullBoxHeader::new(1, 0),
                base_media_decode_time: 0,
            }),
            truns: vec![TrackRunBox {
                full_header: FullBoxHeader::new(0, 0),
                sample_count: 1,
                data_offset: Some(0),
                first_sample_flags: None,
                samples: vec![TrunSample {
                    duration: Some(1_000),
                    size: Some(sample.len() as u32),
                    flags: Some(mp4_formats::boxes::SampleFlags::keyframe()),
                    composition_time_offset: None,
                }],
            }],
            sdtp: None,
            sbgp: Vec::new(),
            sgpd,
            saiz: Vec::new(),
            saio: Vec::new(),
            senc: None,
        };
        let mut moof = MovieFragmentBox {
            mfhd: mp4_formats::boxes::MovieFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, 0),
                sequence_number: 1,
            },
            trafs: vec![traf],
            pssh: Vec::new(),
        };
        let provisional = encode_box(FourCC::MOOF, &moof).unwrap();
        moof.trafs[0].truns[0].data_offset = Some((provisional.len() + 8) as i32);
        let moof_bytes = encode_box(FourCC::MOOF, &moof).unwrap();
        let mut out = Vec::with_capacity(moof_bytes.len() + 8 + sample.len());
        out.extend_from_slice(&moof_bytes);
        out.extend_from_slice(&((8 + sample.len()) as u32).to_be_bytes());
        out.extend_from_slice(FourCC::MDAT.as_bytes());
        out.extend_from_slice(&sample);
        Bytes::from(out)
    };
    let sub_cfg = Fmp4StreamDemuxConfig {
        demux: Mp4DemuxConfig {
            include_video: false,
            include_audio: false,
            include_subtitles: true,
            ..Default::default()
        },
        ..Default::default()
    };

    // 1. Unsupported entry at stsd index 1 followed by wvtt at index 2 must preserve 1-based slots.
    let mut shifted_moov = base_moov.clone();
    let wvtt_entry = shifted_moov.tracks[0].mdia.minf.stbl.stsd.entries[0].clone();
    shifted_moov.tracks[0].mdia.minf.stbl.stsd.entries = vec![
        SampleEntry::Unknown {
            format: FourCC::new(*b"tx3g"),
            data_reference_index: 1,
            payload: Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 1]),
        },
        wvtt_entry,
    ];
    shifted_moov.mvex.as_mut().unwrap().trexs[0].default_sample_description_index = 2;
    let shifted_init = encode_init(&shifted_moov);

    let mut ok_demux = Fmp4StreamDemuxEngine::new(sub_cfg.clone());
    let mut out = Vec::new();
    ok_demux.push_bytes(&shifted_init, &mut out).unwrap();
    ok_demux
        .push_bytes(&encode_sub_frag(2, "Slot 2 caption", Vec::new()), &mut out)
        .unwrap();
    assert!(out.iter().any(|f| matches!(
        f,
        MediaFrame::Metadata { metadata, .. }
            if metadata
                .subtitle
                .as_ref()
                .is_some_and(|s| s.payload.as_ref() == b"Slot 2 caption")
    )));

    let mut bad_idx_demux = Fmp4StreamDemuxEngine::new(sub_cfg.clone());
    let mut out = Vec::new();
    bad_idx_demux.push_bytes(&shifted_init, &mut out).unwrap();
    let err = bad_idx_demux
        .push_bytes(&encode_sub_frag(1, "Wrong slot", Vec::new()), &mut out)
        .unwrap_err();
    assert!(
        matches!(err, Mp4AdapterError::InvalidSampleTable(_)),
        "{err:?}"
    );

    // 2. External dref on subtitle track is rejected with NonLocalData.
    let mut ext_moov = base_moov.clone();
    ext_moov.tracks[0].mdia.minf.dinf = Some(DataInformationBox {
        dref: DataReferenceBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![mp4_formats::boxes::DataReferenceEntry::Url(
                DataEntryUrlBox {
                    full_header: FullBoxHeader::new(0, 0),
                    location: "https://example.com/external.vtt".to_owned(),
                },
            )],
        },
    });
    let mut ext_demux = Fmp4StreamDemuxEngine::new(sub_cfg.clone());
    let mut out = Vec::new();
    let err = ext_demux
        .push_bytes(&encode_init(&ext_moov), &mut out)
        .unwrap_err();
    assert!(
        matches!(err, Mp4AdapterError::DecodeTrack(_)),
        "expected wrapped NonLocalData, got {err:?}"
    );
    assert!(matches!(
        yams_diagnostics::find_source::<Mp4AdapterError>(std::error::Error::source(&err).unwrap()),
        Some(Mp4AdapterError::NonLocalData {
            track_id: 3,
            index: 1
        })
    ));

    // 3. Unsupported essential sample group in moov is rejected (version 3 marks essential per ISO 14496-12 §8.9.3.1).
    let essential_sgpd = SampleGroupDescriptionBox {
        full_header: FullBoxHeader::new(3, 0),
        grouping_type: FourCC::new(*b"seig"),
        default_length: Some(0),
        default_sample_description_index: None,
        entries: vec![SampleGroupDescriptionEntry {
            payload: Bytes::new(),
        }],
    };
    let mut grp_moov = base_moov.clone();
    grp_moov.tracks[0].mdia.minf.stbl.sgpd = vec![essential_sgpd.clone()];
    let mut grp_demux = Fmp4StreamDemuxEngine::new(sub_cfg.clone());
    let mut out = Vec::new();
    let err = grp_demux
        .push_bytes(&encode_init(&grp_moov), &mut out)
        .unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<Mp4AdapterError>(std::error::Error::source(&err).unwrap()),
        Some(Mp4AdapterError::UnsupportedEssentialGroup { track_id: 3, .. })
    ));

    // 4. Unsupported essential sample group in moof/traf rejects the subtitle track.
    let mut frag_grp_demux = Fmp4StreamDemuxEngine::new(sub_cfg);
    let mut out = Vec::new();
    frag_grp_demux
        .push_bytes(&encode_init(&base_moov), &mut out)
        .unwrap();
    let err = frag_grp_demux
        .push_bytes(
            &encode_sub_frag(1, "Blocked", vec![essential_sgpd]),
            &mut out,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        Mp4AdapterError::UnsupportedEssentialGroup { track_id: 3, .. }
    ));
}
