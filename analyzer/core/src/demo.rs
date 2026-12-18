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

/// Eight stereo AAC-LC frames in ADTS (48 kHz, 1024 samples per channel).
/// The first six alternate the dominant channel, sweep in opposite directions,
/// dip to near silence, pulse at different times, then crossfade. One cycle per
/// frame is 46.875 Hz. Drop the encoder delay and two warm-up frames. Disable
/// noise substitution so short seeks reproduce the same PCM as sequential play.
/// Regenerate from the repository root with Python 3 and FFmpeg 7.1.1.
///
/// ```sh
/// python3 - <<'PY' | ffmpeg -v error -f f32le -ar 48000 -ac 2 -i pipe:0 \
///   -c:a aac -profile:a aac_low -b:a 192k -aac_coder fast \
///   -aac_pns 0 -aac_ms 0 -aac_is 0 -aac_tns 0 \
///   -bsf:a 'noise=drop=lt(n\,3)' -f adts -y analyzer/core/src/demo_stereo.aac
/// import math, struct, sys
/// for n in range(10 * 1024):
///     i, j = divmod(n, 1024)
///     x = j / 1024
///     def s(cycles): return math.sin(math.tau * cycles * x)
///     def burst(at): return math.exp(-((x - at) / 0.05) ** 2)
///     stereo = [
///         (.65 * s(8), .28 * s(24)),
///         (.18 * s(32), .65 * s(6)),
///         (.78 * x * s(4 + 16*x), .58 * (1-x) * s(36 - 16*x)),
///         (.001 * s(12), .002 * s(18)),
///         (.85 * burst(.25) * s(26), .68 * burst(.75) * s(40)),
///         (.72 * (1-x) * s(5), .48 * x * s(14)),
///         (.24 * s(22), .6 * s(12)),
///         (.36 * s(15), .12 * s(3)),
///     ][max(0, i - 2)]
///     sys.stdout.buffer.write(struct.pack('<ff', *stereo))
/// PY
/// ```
pub const DEMO_AAC_ADTS: &[u8] = include_bytes!("demo_stereo.aac");

// FLV carries raw access units after the AudioSpecificConfig header. Reuse
// the ADTS ingester to strip each transport header, cycling for longer GOPs.
fn demo_aac_tags() -> impl FnMut(u32) -> FLVTag {
    let bytes = Bytes::from_static(DEMO_AAC_ADTS);
    let source = crate::ByteSource::from_bytes("demo_stereo.aac", bytes.clone());
    let frames = crate::ingest::adts::ingest_aac_adts(&source)
        .expect("embedded AAC-LC frames")
        .frames;
    let mut index = 0usize;
    move |timestamp| {
        let range = frames[index].payload_range.clone();
        index = (index + 1) % frames.len();
        audio_tag(timestamp, AACPacketType::AACRaw, bytes.slice(range))
    }
}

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
    let sps_nalu = NalUnit::decode_exact(sps_ebsp).expect("demo SPS");
    let pps_nalu = NalUnit::decode_exact(pps_ebsp).expect("demo PPS");
    let sps = Sps::try_from(&sps_nalu).expect("demo SPS parse");
    let chroma = sps
        .get_chroma_format_idc()
        .unwrap_or(ChromaFormatIdc::Chroma420);
    let pps = Pps::try_from((chroma, &pps_nalu)).expect("demo PPS parse");
    let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps))
        .and_then(|record| record.encode_to_bytes())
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
    let mut next_aac_tag = demo_aac_tags();
    push_flv_tag(&mut out, next_aac_tag(0));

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
        push_flv_tag(&mut out, next_aac_tag(dts + 5));
    }

    // 5. Intentional anomaly #1: DTS rolls back from 99 ms to 90 ms.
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
    push_flv_tag(&mut out, next_aac_tag(235));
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
    let Ok(sps_nalu) = NalUnit::decode_exact(sps_ebsp) else {
        return build_demo_flv_bytes();
    };
    let Ok(pps_nalu) = NalUnit::decode_exact(pps_ebsp) else {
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
    let Ok(avcc) = AvcDecoderConfigurationRecord::try_from((&sps, &pps))
        .and_then(|record| record.encode_to_bytes())
    else {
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
    let mut next_aac_tag = demo_aac_tags();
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
        push_flv_tag(&mut out, next_aac_tag(dts + 5));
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
        push_flv_tag(&mut out, next_aac_tag(dts + 5));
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
    cts: i32,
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

/// Wrap the built-in fixture in a deterministic, inspectable HTTP exchange.
/// Only the demo uses generated framing. The split falls inside the actual
/// damaged AVC length field even if the encoder produces different GOP sizes.
pub fn http_flv_demo(bytes: Bytes) -> crate::AnalyzerResult<crate::AnalysisSession> {
    use crate::{
        ByteSource, HttpPartKind, HttpRecord, InputFormat, InspectTarget, SessionBuilder,
        SessionOrigin, TransportEvent, TransportId, ingest,
    };

    let source = ByteSource::from_bytes("demo.flv", bytes.clone());
    let mut draft = ingest::ingest_source(&source, InputFormat::Flv)?;
    let split = bytes
        .windows(8)
        .position(|prefix| prefix == [0, 0, 0, 64, 65, 154, 238, 255])
        .map(|offset| offset + 2)
        .unwrap_or(bytes.len() / 2);
    let mut next_chunk = 1;
    let mut push = |kind,
                    summary: String,
                    bytes,
                    data_range: std::ops::Range<usize>,
                    media_range: Option<std::ops::Range<usize>>| {
        let chunk_number = (kind == HttpPartKind::Chunk).then(|| {
            let i = next_chunk;
            next_chunk += 1;
            i
        });
        let index = draft.transport.len();
        draft.transport.push(TransportEvent {
            id: TransportId(index as u32),
            index,
            timestamp_us: 0,
            direction: if kind == HttpPartKind::Request {
                "Tx"
            } else {
                "Rx"
            }
            .into(),
            protocol: "HTTP".into(),
            summary,
            byte_range: 0..0,
            inspect_target: InspectTarget::Http(kind),
            http: Some(HttpRecord {
                kind,
                chunk_number,
                bytes,
                media: media_range.map(|source| crate::HttpMediaMapping {
                    wire_start: data_range.end - source.len(),
                    source,
                }),
                data_range,
            }),
        });
    };
    push(
        HttpPartKind::Request,
        "GET /demo.flv".into(),
        Bytes::from_static(
            b"GET /demo.flv HTTP/1.1\r\nHost: example.invalid\r\nAccept: video/x-flv\r\n\r\n",
        ),
        0..0,
        None,
    );
    push(HttpPartKind::Response, "200 OK".into(), Bytes::from_static(
        b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"), 0..0, None);
    for (index, range) in [0..split, split..bytes.len()].into_iter().enumerate() {
        let size = range.len();
        let head = format!("{size:X};sample=demo\r\n");
        let data = head.len()..head.len() + size;
        let mut wire = BytesMut::with_capacity(data.end + 2);
        wire.extend_from_slice(head.as_bytes());
        wire.extend_from_slice(&bytes[range.clone()]);
        wire.extend_from_slice(b"\r\n");
        let media = range.start.max(13)..range.end;
        push(
            HttpPartKind::Chunk,
            format!("Chunk #{} · {size} B", index + 1),
            wire.freeze(),
            data,
            (!media.is_empty()).then_some(media),
        );
    }
    push(
        HttpPartKind::Chunk,
        "Last chunk · 0 B".into(),
        Bytes::from_static(b"0\r\n\r\n"),
        3..3,
        None,
    );
    // HTTP framing is reconstructed around a recording. Its packet
    // timestamps still come from the media, not a receiver clock.
    Ok(
        SessionBuilder::new(InputFormat::Flv, SessionOrigin::Recording)
            .finish(source, draft)
            .with_origin(SessionOrigin::ReconstructedFlv),
    )
}
