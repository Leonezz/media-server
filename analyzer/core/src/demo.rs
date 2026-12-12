use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use flv_formats::{
    header::FLVHeader,
    tag::{
        FLVTag,
        audio_tag_header::{
            AACPacketType, AudioTagHeader, LegacyAudioTagHeader, SoundFormat, SoundRate, SoundSize,
            SoundType,
        },
        flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
        flv_tag_header::{FLVTagHeader, FLVTagType},
        video_tag_header::{
            AVCPacketType, CodecID, FrameTypeFLV, LegacyVideoTagHeader, VideoTagHeader,
        },
    },
};
use tokio_util::bytes::{BufMut, Bytes, BytesMut};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

/// Build a self-contained FLV byte stream for demos and unit tests.
///
/// Includes:
/// - FLV header + `onMetaData` script tag
/// - Real High-Profile 1280x720 `AVCDecoderConfigurationRecord` (with `0x00 0x00 0x03` EBSP escape bytes)
/// - Real AAC-LC 48kHz stereo `AudioSpecificConfig`
/// - GOP 1 (IDR + P-frames) & interleaved AAC audio frames
/// - An intentional DTS rollback + corrupted P-frame (causing 2 error-propagated P-frames)
/// - GOP 2 recovery IDR + P-frames so Stream Doctor, Error Propagation, Lineage Breadcrumb,
///   Bit-accurate `WireInspect` SyntaxTree, and Bit Magnifier all trigger richly.
pub fn build_demo_flv_bytes() -> Bytes {
    let mut out = BytesMut::new();

    let flv_hdr = FLVHeader::new(true, true)
        .encode_to_bytes()
        .expect("demo FLVHeader encodes");
    out.extend_from_slice(&flv_hdr);
    out.put_u32(0); // PreviousTagSize0

    // Real 1280x720 High-Profile SPS (contains 0x00 0x00 0x03 EBSP escapes) + PPS
    let sps_ebsp = Bytes::from_static(&[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00, 0x03,
        0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60,
    ]);
    let pps_ebsp = Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);
    let sps_nalu = NalUnit::decode_from_bytes(sps_ebsp).expect("demo SPS");
    let pps_nalu = NalUnit::decode_from_bytes(pps_ebsp).expect("demo PPS");
    let sps = Sps::try_from(&sps_nalu).expect("demo SPS parse");
    let chroma = sps
        .get_chroma_format_idc()
        .unwrap_or(ChromaFormatIdc::Chroma420);
    let pps = Pps::try_from((chroma, &pps_nalu)).expect("demo PPS parse");
    let avcc = AvcDecoderConfigurationRecord::from((&sps, &pps))
        .encode_to_bytes()
        .expect("demo avcC");

    // 1. onMetaData script tag
    push_flv_tag(
        &mut out,
        FLVTag {
            tag_header: FLVTagHeader {
                tag_type: FLVTagType::Script,
                data_size: 0,
                timestamp: 0,
                filter_enabled: false,
            },
            body_with_filter: FLVTagBodyWithFilter {
                filter: None,
                body: FLVTagBody::Script {
                    value: vec![amf_formats::amf0::string("onMetaData")],
                },
            },
        },
    );

    // 2. Video Sequence Header (avcC)
    push_flv_tag(
        &mut out,
        video_tag(
            0,
            0,
            FrameTypeFLV::KeyFrame,
            AVCPacketType::SequenceHeader,
            avcc,
        ),
    );

    // 3. Audio Sequence Header (AAC-LC 48kHz stereo: 0x11 0x90)
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90])
        .expect("demo ASC")
        .to_bytes()
        .expect("demo ASC bytes");
    push_flv_tag(
        &mut out,
        audio_tag(0, AACPacketType::AACSequenceHeader, asc),
    );

    // 4. GOP 1: IDR + 4 P-frames + interleaved Audio frames
    let idr_payload = length_prefixed_nalus(&[
        // AUD + IDR slice stub
        &[0x09, 0xf0],
        &[
            0x65, 0x88, 0x84, 0x21, 0xa0, 0x00, 0x00, 0x03, 0x00, 0x10, 0x22, 0x33,
        ],
    ]);
    push_flv_tag(
        &mut out,
        video_tag(
            0,
            33,
            FrameTypeFLV::KeyFrame,
            AVCPacketType::NALU,
            idr_payload.clone(),
        ),
    );
    push_flv_tag(
        &mut out,
        audio_tag(
            0,
            AACPacketType::AACRaw,
            Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        ),
    );

    for i in 1..=3u32 {
        let dts = i * 33;
        let p_payload = length_prefixed_nalus(&[&[0x41, 0x9a, i as u8, 0x20, 0x30, 0x40]]);
        push_flv_tag(
            &mut out,
            video_tag(
                dts,
                33,
                FrameTypeFLV::InterFrame,
                AVCPacketType::NALU,
                p_payload,
            ),
        );
        push_flv_tag(
            &mut out,
            audio_tag(
                dts + 5,
                AACPacketType::AACRaw,
                Bytes::from_static(&[0x21, 0x10, 0x05, 0x61]),
            ),
        );
    }

    // 5. Intentional anomaly #1: DTS rollback (110ms instead of 132ms -> triggers DTS_ROLLBACK)
    //    AND intentional anomaly #2: Truncated AVCC NALU length prefix (declared 64B, payload 4B -> triggers CORRUPTED_FRAME + error propagation!)
    let bad_payload = Bytes::from_static(&[0x00, 0x00, 0x00, 0x40, 0x41, 0x9a, 0xee, 0xff]);
    push_flv_tag(
        &mut out,
        video_tag(
            90,
            0,
            FrameTypeFLV::InterFrame,
            AVCPacketType::NALU,
            bad_payload,
        ),
    );

    // 6. Two valid P-frames inside the corrupted GOP (marked `is_error_propagated = true` until GOP 2 IDR)
    for (idx, dts) in [165u32, 198u32].into_iter().enumerate() {
        let p_payload = length_prefixed_nalus(&[&[0x41, 0x9b, idx as u8, 0x55, 0x66]]);
        push_flv_tag(
            &mut out,
            video_tag(
                dts,
                33,
                FrameTypeFLV::InterFrame,
                AVCPacketType::NALU,
                p_payload,
            ),
        );
    }

    // 7. GOP 2 recovery IDR + trailing P-frame + Audio
    push_flv_tag(
        &mut out,
        video_tag(
            231,
            33,
            FrameTypeFLV::KeyFrame,
            AVCPacketType::NALU,
            idr_payload,
        ),
    );
    push_flv_tag(
        &mut out,
        audio_tag(
            235,
            AACPacketType::AACRaw,
            Bytes::from_static(&[0x21, 0x10, 0x06, 0x70]),
        ),
    );
    push_flv_tag(
        &mut out,
        video_tag(
            264,
            33,
            FrameTypeFLV::InterFrame,
            AVCPacketType::NALU,
            length_prefixed_nalus(&[&[0x41, 0x9c, 0x01, 0x77]]),
        ),
    );

    out.freeze()
}

/// Build an FLV stream wrapping real Annex-B encoded H.264 GOPs alongside AAC audio
/// and a controlled mid-GOP anomaly (DTS rollback + corrupted P-frame) so both real
/// software decoding and diagnostic features (Stream Doctor, Error Propagation, Lineage)
/// work together cleanly.
pub fn build_demo_flv_from_h264_annexb(gop1_annexb: &[Bytes], gop2_annexb: &[Bytes]) -> Bytes {
    let mut sps_bytes: Option<Bytes> = None;
    let mut pps_bytes: Option<Bytes> = None;

    for au in gop1_annexb.iter().chain(gop2_annexb.iter()) {
        for nal in split_annexb_nalus(au) {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1f {
                7 if sps_bytes.is_none() => sps_bytes = Some(Bytes::copy_from_slice(nal)),
                8 if pps_bytes.is_none() => pps_bytes = Some(Bytes::copy_from_slice(nal)),
                _ => {}
            }
        }
    }

    let (Some(sps_ebsp), Some(pps_ebsp)) = (sps_bytes, pps_bytes) else {
        return build_demo_flv_bytes();
    };
    let Ok(sps_nalu) = NalUnit::decode_from_bytes(sps_ebsp) else {
        return build_demo_flv_bytes();
    };
    let Ok(pps_nalu) = NalUnit::decode_from_bytes(pps_ebsp) else {
        return build_demo_flv_bytes();
    };
    let Ok(sps) = Sps::try_from(&sps_nalu) else {
        return build_demo_flv_bytes();
    };
    let chroma = sps
        .get_chroma_format_idc()
        .unwrap_or(ChromaFormatIdc::Chroma420);
    let Ok(pps) = Pps::try_from((chroma, &pps_nalu)) else {
        return build_demo_flv_bytes();
    };
    let Ok(avcc) = AvcDecoderConfigurationRecord::from((&sps, &pps)).encode_to_bytes() else {
        return build_demo_flv_bytes();
    };

    let mut out = BytesMut::new();
    let flv_hdr = FLVHeader::new(true, true)
        .encode_to_bytes()
        .expect("demo FLVHeader encodes");
    out.extend_from_slice(&flv_hdr);
    out.put_u32(0);

    // 1. onMetaData script tag
    push_flv_tag(
        &mut out,
        FLVTag {
            tag_header: FLVTagHeader {
                tag_type: FLVTagType::Script,
                data_size: 0,
                timestamp: 0,
                filter_enabled: false,
            },
            body_with_filter: FLVTagBodyWithFilter {
                filter: None,
                body: FLVTagBody::Script {
                    value: vec![amf_formats::amf0::string("onMetaData")],
                },
            },
        },
    );

    // 2. Video Sequence Header (avcC) & Audio Sequence Header (AAC-LC 48kHz stereo)
    push_flv_tag(
        &mut out,
        video_tag(
            0,
            0,
            FrameTypeFLV::KeyFrame,
            AVCPacketType::SequenceHeader,
            avcc,
        ),
    );
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90])
        .expect("demo ASC")
        .to_bytes()
        .expect("demo ASC bytes");
    push_flv_tag(
        &mut out,
        audio_tag(0, AACPacketType::AACSequenceHeader, asc),
    );

    let au_to_avcc = |au: &[u8]| -> Bytes {
        let vcl_nalus: Vec<&[u8]> = split_annexb_nalus(au)
            .into_iter()
            .filter(|nal| !nal.is_empty() && !matches!(nal[0] & 0x1f, 7 | 8))
            .collect();
        length_prefixed_nalus(&vcl_nalus)
    };

    // 3. GOP 1 clean prefix
    let split_at = gop1_annexb.len().saturating_sub(2).max(1);
    for (idx, au) in gop1_annexb.iter().take(split_at).enumerate() {
        let dts = (idx as u32) * 33;
        let frame_type = if idx == 0 {
            FrameTypeFLV::KeyFrame
        } else {
            FrameTypeFLV::InterFrame
        };
        push_flv_tag(
            &mut out,
            video_tag(dts, 0, frame_type, AVCPacketType::NALU, au_to_avcc(au)),
        );
        push_flv_tag(
            &mut out,
            audio_tag(
                dts + 5,
                AACPacketType::AACRaw,
                Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            ),
        );
    }

    // 4. Intentional mid-GOP anomaly: DTS rollback + truncated AVCC length prefix
    let anomaly_dts = (split_at as u32 * 33).saturating_sub(45);
    let bad_payload = Bytes::from_static(&[0x00, 0x00, 0x00, 0x40, 0x41, 0x9a, 0xee, 0xff]);
    push_flv_tag(
        &mut out,
        video_tag(
            anomaly_dts,
            0,
            FrameTypeFLV::InterFrame,
            AVCPacketType::NALU,
            bad_payload,
        ),
    );

    // 5. Remaining valid GOP 1 P-frames (marked error-propagated until GOP 2 IDR)
    for (offset, au) in gop1_annexb.iter().skip(split_at).enumerate() {
        let dts = ((split_at + 1 + offset) as u32) * 33;
        push_flv_tag(
            &mut out,
            video_tag(
                dts,
                0,
                FrameTypeFLV::InterFrame,
                AVCPacketType::NALU,
                au_to_avcc(au),
            ),
        );
    }

    // 6. GOP 2 recovery IDR + trailing P-frames + audio
    let gop2_base_idx = gop1_annexb.len() + 1;
    for (offset, au) in gop2_annexb.iter().enumerate() {
        let dts = ((gop2_base_idx + offset) as u32) * 33;
        let frame_type = if offset == 0 {
            FrameTypeFLV::KeyFrame
        } else {
            FrameTypeFLV::InterFrame
        };
        push_flv_tag(
            &mut out,
            video_tag(dts, 0, frame_type, AVCPacketType::NALU, au_to_avcc(au)),
        );
        push_flv_tag(
            &mut out,
            audio_tag(
                dts + 5,
                AACPacketType::AACRaw,
                Bytes::from_static(&[0x21, 0x10, 0x06, 0x70]),
            ),
        );
    }

    out.freeze()
}

fn split_annexb_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut i = 0usize;
    let mut nalu_start: Option<usize> = None;

    while i < data.len() {
        let sc_len = if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            4
        } else if i + 3 <= data.len() && data[i..i + 3] == [0, 0, 1] {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = nalu_start
                && start < i
            {
                nalus.push(&data[start..i]);
            }
            i += sc_len;
            nalu_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = nalu_start
        && start < data.len()
    {
        nalus.push(&data[start..]);
    }
    nalus
}

fn push_flv_tag(out: &mut BytesMut, tag: FLVTag) {
    let encoded = tag.encode_to_bytes().expect("demo FLVTag encodes");
    out.extend_from_slice(&encoded);
    out.put_u32(encoded.len() as u32);
}

fn video_tag(
    timestamp: u32,
    cts: u32,
    frame_type: FrameTypeFLV,
    avc_packet_type: AVCPacketType,
    body: Bytes,
) -> FLVTag {
    FLVTag {
        tag_header: FLVTagHeader {
            tag_type: FLVTagType::Video,
            data_size: 0,
            timestamp,
            filter_enabled: false,
        },
        body_with_filter: FLVTagBodyWithFilter {
            filter: None,
            body: FLVTagBody::Video {
                header: VideoTagHeader::Legacy(LegacyVideoTagHeader {
                    frame_type,
                    codec_id: CodecID::AVC,
                    avc_packet_type: Some(avc_packet_type),
                    video_command: None,
                    composition_time: Some(cts),
                }),
                body,
            },
        },
    }
}

fn audio_tag(timestamp: u32, aac_packet_type: AACPacketType, body: Bytes) -> FLVTag {
    FLVTag {
        tag_header: FLVTagHeader {
            tag_type: FLVTagType::Audio,
            data_size: 0,
            timestamp,
            filter_enabled: false,
        },
        body_with_filter: FLVTagBodyWithFilter {
            filter: None,
            body: FLVTagBody::Audio {
                header: AudioTagHeader::Legacy(LegacyAudioTagHeader {
                    sound_format: SoundFormat::AAC,
                    sound_rate: SoundRate::KHZ44,
                    sound_size: SoundSize::Bit16,
                    sound_type: SoundType::Stereo,
                    aac_packet_type: Some(aac_packet_type),
                }),
                body,
            },
        },
    }
}

fn length_prefixed_nalus(nalus: &[&[u8]]) -> Bytes {
    let mut buf = BytesMut::new();
    let mut w = ByteWriter::new(&mut buf);
    for nalu in nalus {
        w.write_u32_be(nalu.len() as u32);
        w.write_slice(nalu);
    }
    buf.freeze()
}
