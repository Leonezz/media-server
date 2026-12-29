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

// Both MP4 and FLV carry raw access units. Strip the ADTS transport header
// once per sample, cycling for longer GOPs.
fn demo_aac_payloads() -> impl FnMut() -> Bytes {
    let bytes = Bytes::from_static(DEMO_AAC_ADTS);
    let source = crate::ByteSource::from_bytes("demo_stereo.aac", bytes.clone());
    let frames = crate::ingest::adts::ingest_aac_adts(&source)
        .expect("embedded AAC-LC frames")
        .frames;
    let mut index = 0usize;
    move || {
        let range = frames[index].payload_range.clone();
        index = (index + 1) % frames.len();
        bytes.slice(range)
    }
}

fn demo_aac_tags() -> impl FnMut(u32) -> FLVTag {
    let mut next = demo_aac_payloads();
    move |timestamp| audio_tag(timestamp, AACPacketType::AACRaw, next())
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
    let split = bytes
        .windows(8)
        .position(|prefix| prefix == [0, 0, 0, 64, 65, 154, 238, 255])
        .map(|offset| offset + 2)
        .unwrap_or(bytes.len() / 2);
    let chunks = [0..split, split..bytes.len()];
    http_flv_chunks(bytes, chunks)
}

/// The same exchange with every packet contained in a single HTTP chunk.
#[cfg(any(test, feature = "test-support"))]
pub fn http_flv_demo_unsplit(bytes: Bytes) -> crate::AnalyzerResult<crate::AnalysisSession> {
    let end = bytes.len();
    http_flv_chunks(bytes, std::iter::once(0..end))
}

fn http_flv_chunks(
    bytes: Bytes,
    chunks: impl IntoIterator<Item = std::ops::Range<usize>>,
) -> crate::AnalyzerResult<crate::AnalysisSession> {
    use crate::{
        ByteSource, HttpPartKind, SessionBuilder, SessionOrigin, TransportEvent, TransportId,
        WireRecord, ingest,
    };

    let source = ByteSource::from_bytes("demo.flv", bytes.clone());
    let mut draft = ingest::ingest_source(&source, crate::formats::FLV)?;
    let mut next_chunk = 1;
    let mut push = |kind: HttpPartKind,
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
            inspect_target: kind.wire().target,
            wire: Some(WireRecord {
                kind: kind.wire(),
                chunk_number,
                bytes,
                media: media_range.map(|source| crate::WireMediaMapping {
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
    for (index, range) in chunks.into_iter().enumerate() {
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
        SessionBuilder::new(crate::formats::FLV, SessionOrigin::Recording)
            .finish(source, draft)?
            .with_origin(SessionOrigin::Reconstructed),
    )
}

// x265 B picture at POC 2 with its L1 candidate (POC 4) removed.
// The AUD shares the picture but has no list.
#[cfg(test)]
pub(crate) const HEVC_MISSING_REFERENCE: &[&[u8]] = &[
    &[
        0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 0x1e, 0xa0, 0x30, 0x81, 5,
        0x96, 0x56, 0x59, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0, 0, 3, 0, 0x80, 0, 0, 0xc, 0x84,
    ],
    &[0x44, 1, 0xc1, 0x72, 0xb4, 0x22, 0x40],
    &[
        0x28, 1, 0xaf, 0x1d, 0x80, 0x62, 0x78, 0x4b, 0x99, 0x55, 0xcb, 0xb6, 0xce, 0xdb,
    ],
    &[0x46, 1, 0x50],
    &[
        2, 1, 0xe0, 0x44, 0x95, 0x78, 0x61, 0x24, 0xfe, 0x89, 1, 0x5f, 0x4c, 0xb,
    ],
];

#[cfg(any(test, feature = "test-support"))]
pub use mp4_formats::boxes::Av2SampleEntryKind;

/// A VVenC GOP whose final EOB releases six outputs together. The transport
/// clock deliberately differs from the timestamps of the triggered outputs.
#[cfg(any(test, feature = "test-support"))]
pub fn build_reordered_vvc_ts(shift_ticks: u64, audio: bool) -> Bytes {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_vvc::{VvcAccessUnitAssembler, VvcAnnexB, VvcNalUnit, VvcNaluHeader, VvcNaluType};
    use media_core::MediaFrame;
    use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer, ticks_to_ns_u64};

    let ns = |ticks: u64| ticks_to_ns_u64(i128::from(ticks)).unwrap();
    let stream =
        VvcAnnexB::decode_exact(&include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc")[..])
            .unwrap();
    let end = VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::EobNut), Bytes::new()).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for nal in stream
        .units()
        .iter()
        .map(|entry| entry.nal.clone())
        .chain([end])
    {
        units.extend(assembler.push(nal, ()).unwrap());
    }
    units.extend(assembler.finish().unwrap());
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks: 126_000,
        ..Default::default()
    })
    .unwrap();
    let mut out = BytesMut::new();
    let mut push = |frame| mux.push_frame(&frame, &mut out).unwrap();
    if audio {
        let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        push(MediaFrame::audio_config(0, AudioConfig::AAC(Box::new(asc))).unwrap());
    }
    push(MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(units[0].config().clone())),
        layer_id: None,
    });
    // POC from the independent VVenC trace, in decoding order.
    let order = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];
    assert_eq!(units.len(), order.len());
    let mut frames = Vec::new();
    if audio {
        for ticks in (351..60_000).step_by(1_920) {
            frames.push(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ns(ticks),
                ),
                // FFmpeg AAC-LC stereo silence.
                payload: Bytes::from_static(&[0x21, 0x10, 0, 0, 0, 0x1c]),
            });
        }
    }
    for (i, (unit, poc)) in units.into_iter().zip(order).enumerate() {
        let dts = 3_000 * i as u64;
        let pts = 24_123 + shift_ticks + 3_003 * poc;
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VVC,
                if unit.can_start_stream() {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::new(ns(pts), ns(dts)),
            ),
            payload: VideoFrameUnit::Vvc {
                unit: Box::new(unit),
            },
        });
    }
    frames.sort_by_key(MediaFrame::get_decode_timestamp_ns);
    for frame in frames {
        push(frame);
    }
    out.freeze()
}

/// The first SVT-AV2 temporal unit followed by its full-picture MD5 suffix.
#[cfg(any(test, feature = "test-support"))]
pub fn build_hashed_av2() -> Bytes {
    let mut bytes = include_bytes!("../tests/svt-av2.ivf")[44..286].to_vec();
    bytes.extend_from_slice(&[
        0x15, 0x20, 0xa2, 0x05, 0x00, 0xba, 0x9c, 0x50, 0x36, 0xd2, 0xe9, 0x60, 0xe6, 0xab, 0xc1,
        0xc5, 0x8a, 0xc2, 0x66, 0xcd, 0x83, 0x80,
    ]);
    bytes.into()
}

/// A deferred picture in slot 1 and a show-existing instruction that also
/// releases its normal output. The two IVF ticks deliberately differ.
#[cfg(any(test, feature = "test-support"))]
pub fn build_av2_repeat_ivf(hint: u8) -> Bytes {
    let suffix = match hint {
        1 => 0x0c,
        3 => 0x1c,
        _ => panic!("expected an explicit hint before or after order hint 2"),
    };
    let mut bytes = include_bytes!("../tests/svt-av2.ivf")[..530].to_vec();
    bytes[24..28].copy_from_slice(&3u32.to_le_bytes());
    bytes[286..290].copy_from_slice(&232u32.to_le_bytes());
    bytes[290..298].copy_from_slice(&2u64.to_le_bytes());
    bytes.extend_from_slice(&6u32.to_le_bytes());
    bytes.extend_from_slice(&1u64.to_le_bytes());
    bytes.extend_from_slice(&[1, 8, 3, 0x30, 0xc8, suffix]);
    bytes.into()
}

/// Three pairs of texture and monochrome images. Only the LCR auxiliary role changes.
#[cfg(any(test, feature = "test-support"))]
pub fn build_av2_auxiliary_mp4(plane: analyzer_core::presentation::AuxiliaryPlane) -> Bytes {
    use analyzer_core::presentation::AuxiliaryPlane;
    use codec_av2::lcr::Av2LcrAuxiliaryType;
    let role = match plane {
        AuxiliaryPlane::Alpha => Av2LcrAuxiliaryType::Alpha,
        AuxiliaryPlane::Depth => Av2LcrAuxiliaryType::Depth,
        AuxiliaryPlane::Segmentation => Av2LcrAuxiliaryType::Segmentation,
        AuxiliaryPlane::GainMap => Av2LcrAuxiliaryType::GainMap,
        AuxiliaryPlane::Unspecified(code) | AuxiliaryPlane::Reserved(code) => code.into(),
        AuxiliaryPlane::ObjectMask => panic!("VVC object masks are not AV2 LCR segmentation maps"),
        AuxiliaryPlane::Conflicting => panic!("one LCR cannot declare two roles"),
    };
    let mut file = include_bytes!("../tests/av2-alpha-embedded.mp4").to_vec();
    // lcr_auxiliary_type for X1 starts in the high nibble of this av2C byte.
    const ROLE: usize = 620;
    assert_eq!(&file[ROLE - 3..=ROLE], &[0x18, 0x10, 0x10, 0]);
    file[ROLE - 1] |= role.as_u8() >> 4;
    file[ROLE] = role.as_u8() << 4;
    file.into()
}

/// Reordered SVT-AV2 pictures with 0, 80 and 40 ms composition timestamps.
/// Both MP4 layouts use one complete temporal unit per sample.
#[cfg(any(test, feature = "test-support"))]
pub fn build_av2_mp4(entry: Av2SampleEntryKind, fragmented: bool) -> Bytes {
    use codec_av2::{assembly::Av2TemporalAssembler, obu::Av2ObuStream};
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use media_core::MediaFrame;
    use mp4_adapter::mux::{Fmp4MuxConfig, Fmp4Muxer, Mp4Muxer};
    use std::io::Cursor;

    const IVF: &[u8] = include_bytes!("../tests/svt-av2.ivf");
    const STEP: u64 = 40_000_000;
    let mut source = Av2TemporalAssembler::default();
    let mut frames = vec![];
    // Preserve the encoder's order (0, 2, 1), one temporal unit per sample.
    for (start, end, dts, pts) in [(44, 286, 0, 0), (298, 530, 1, 2), (530, 551, 2, 1)] {
        let mut off = start;
        for obu in Av2ObuStream::decode_exact(&IVF[start..end]).unwrap().obus {
            let len = obu.encoded_len();
            assert!(source.push(off, obu).unwrap().is_none());
            off += len;
        }
        let unit = source.finish().unwrap().unwrap();
        let kind = if unit.is_closed_random_access() {
            frames.push(MediaFrame::VideoConfig {
                timestamp_nano: dts * STEP,
                config: Box::new(unit.config().unwrap().clone().into()),
                layer_id: None,
            });
            FrameType::KeyFrame
        } else {
            FrameType::CodedFrames
        };
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                kind,
                MediaFrameTimestamp::new(pts * STEP, dts * STEP),
            ),
            payload: VideoFrameUnit::Av2 {
                unit: Box::new(unit),
            },
        });
    }
    let mut data = Cursor::new(Vec::new());
    if fragmented {
        let config = Fmp4MuxConfig {
            max_fragment_duration_ns: STEP,
            ..Default::default()
        };
        let mut mux = Fmp4Muxer::new_with_av2_entry(&mut data, config, entry);
        for frame in frames {
            mux.write_frame(&frame).unwrap();
        }
        mux.finish().unwrap();
    } else {
        let mut mux = Mp4Muxer::new_with_av2_entry(&mut data, entry);
        for frame in frames {
            mux.write_frame(&frame).unwrap();
        }
        mux.finish().unwrap();
    }
    data.into_inner().into()
}

/// Three 40 ms SVT samples in au02, either independent keys or a reordered GOP.
/// Every edit is a (duration, media time) pair in milliseconds.
#[cfg(any(test, feature = "test-support"))]
pub fn build_edited_av2_mp4(edits: &[(u64, i64)], reordered: bool) -> Bytes {
    edited_av2_mp4(edits, reordered, None, None)
}

/// Add three 48 kHz AAC-LC samples, with an independent 10 ms edit at the
/// audio head. The audible interval in movie time is [0, 54 ms).
#[cfg(any(test, feature = "test-support"))]
pub fn build_edited_av2_mp4_with_aac(edits: &[(u64, i64)], reordered: bool) -> Bytes {
    edited_av2_mp4(edits, reordered, None, Some((0, 10)))
}

/// Keep a 40 ms decoding cadence and specify the three composition times
/// in decoding order. The final presentation instant comes from mdhd.
/// An empty edit slice omits the edit list entirely.
#[cfg(any(test, feature = "test-support"))]
pub fn build_vfr_av2_mp4(
    edits: &[(u64, i64)],
    reordered: bool,
    cts_ms: [i32; 3],
    media_end_ms: u64,
) -> Bytes {
    edited_av2_mp4(edits, reordered, Some((cts_ms, media_end_ms)), None)
}

/// Reordered SVT video and three AAC packets with independent clock origins.
/// The AAC edit delays the audible interval and trims the 64 ms source at its head.
#[cfg(any(test, feature = "test-support"))]
pub fn build_vfr_av2_mp4_with_aac(
    edits: &[(u64, i64)],
    first_cts_ms: i32,
    delay_ms: u32,
    trim_ms: u32,
) -> Bytes {
    edited_av2_mp4(
        edits,
        true,
        Some(([first_cts_ms, 80, 40], 120)),
        Some((delay_ms, trim_ms)),
    )
}

#[cfg(any(test, feature = "test-support"))]
fn edited_av2_mp4(
    edits: &[(u64, i64)],
    reordered: bool,
    timing: Option<([i32; 3], u64)>,
    audio_edit_ms: Option<(u32, u32)>,
) -> Bytes {
    let audio = audio_edit_ms.map(|(delay_ms, trim_ms)| {
        assert!(trim_ms < 64);
        let mut entries = Vec::new();
        if delay_ms != 0 {
            entries.push((u64::from(delay_ms), -1));
        }
        if trim_ms != 0 || delay_ms != 0 {
            entries.push((u64::from(64 - trim_ms), i64::from(trim_ms) * 48));
        }
        entries
    });
    av2_movie(
        edits,
        reordered,
        timing,
        1000,
        audio.as_deref().map(|entries| AacTrack {
            count: 3,
            delta: 1024,
            entries,
        }),
        |_| {},
    )
}

#[cfg(any(test, feature = "test-support"))]
struct AacTrack<'a> {
    count: usize,
    delta: u32,
    entries: &'a [(u64, i64)],
}

/// Ten 1024-sample AAC packets and independent AV2 keys. Edit durations
/// use the movie clock. The declared decode delta and media times use 48 kHz.
#[cfg(any(test, feature = "test-support"))]
pub fn build_av2_mp4_with_aac_edits(movie_scale: u32, delta: u32, entries: &[(u64, i64)]) -> Bytes {
    av2_movie(
        &[],
        false,
        None,
        movie_scale,
        Some(AacTrack {
            count: 10,
            delta,
            entries,
        }),
        |_| {},
    )
}

#[cfg(any(test, feature = "test-support"))]
pub mod edited_pair;

/// A single reordered picture changes both visual properties, then the
/// next sample releases that picture without inheriting its group mapping.
#[cfg(any(test, feature = "test-support"))]
pub fn build_grouped_av2_mp4() -> Bytes {
    use mp4_formats::{
        boxes::{
            CleanApertureBox, PixelAspectRatioBox, SampleGroupDescriptionBox,
            SampleGroupDescriptionEntry, SampleGroupMapping, SampleToGroupBox, SampleToGroupEntry,
        },
        fourcc::FourCC,
        header::FullBoxHeader,
    };
    av2_movie(&[], true, None, 1000, None, |table| {
        let ratio = PixelAspectRatioBox {
            h_spacing: 4,
            v_spacing: 3,
        };
        let aperture = CleanApertureBox {
            clean_aperture_width_n: 120,
            clean_aperture_width_d: 1,
            clean_aperture_height_n: 92,
            clean_aperture_height_d: 1,
            horiz_off_n: -1,
            horiz_off_d: 2,
            vert_off_n: 2,
            vert_off_d: 4,
        };
        for (grouping_type, entry) in [
            (
                FourCC::PASR,
                SampleGroupDescriptionEntry::try_from(ratio).unwrap(),
            ),
            (
                FourCC::CASG,
                SampleGroupDescriptionEntry::try_from(aperture).unwrap(),
            ),
        ] {
            table.sgpd.push(SampleGroupDescriptionBox {
                full_header: FullBoxHeader::new(2, 0),
                grouping_type,
                default_length: Some(entry.payload.len() as u32),
                default_sample_description_index: Some(0),
                entries: vec![entry],
            });
            table.sbgp.push(SampleGroupMapping::Runs(SampleToGroupBox {
                full_header: FullBoxHeader::new(0, 0),
                grouping_type,
                grouping_type_parameter: None,
                entries: [0, 1, 0]
                    .map(|group_description_index| SampleToGroupEntry {
                        sample_count: 1,
                        group_description_index,
                    })
                    .into(),
            }));
        }
    })
}

#[cfg(any(test, feature = "test-support"))]
fn av2_movie(
    edits: &[(u64, i64)],
    reordered: bool,
    timing: Option<([i32; 3], u64)>,
    movie_scale: u32,
    audio: Option<AacTrack<'_>>,
    configure_video: impl FnOnce(&mut mp4_formats::boxes::SampleTableBox),
) -> Bytes {
    use mp4_formats::{
        boxes::{
            CompositionOffsetBox, CttsEntries, CttsEntryV1, EditBox, EditListBox, EditListEntry,
            SampleSizeMode, SttsEntry, SyncSampleBox,
        },
        fourcc::FourCC,
        header::{FullBoxHeader, encode_box, encode_raw_box},
        mp4_box::Mp4Box,
    };
    use std::num::NonZeroU32;
    use wire_codec::{ByteReader, WireDecode};

    // Preserve the muxer's file brands, dimensions and sample description.
    let mut input = ByteReader::from_bytes(build_av2_mp4(Av2SampleEntryKind::Au02, false));
    let ftyp = Mp4Box::decode(&mut input)
        .unwrap()
        .encode_to_box_bytes()
        .unwrap();
    let mut movie = loop {
        if let Mp4Box::Moov(m) = Mp4Box::decode(&mut input).unwrap() {
            break m;
        }
    };
    // Strip each temporal delimiter, as required for an MP4 temporal unit.
    let ivf = include_bytes!("../tests/svt-av2.ivf");
    let key = &ivf[46..286];
    let samples = if reordered {
        [key, &ivf[300..530], &ivf[532..551]]
    } else {
        [key; 3]
    };
    let mut payload = samples.concat();
    let audio_start = payload.len();
    let audio = audio.map(|track| {
        let packets = std::iter::repeat_with(demo_aac_payloads())
            .take(track.count)
            .collect::<Vec<_>>();
        (track, packets)
    });
    if let Some((_, packets)) = &audio {
        for packet in packets {
            payload.extend_from_slice(packet);
        }
    }
    let mdat = encode_raw_box(FourCC::MDAT, &payload).unwrap();
    movie.mvhd.timescale = NonZeroU32::new(movie_scale).unwrap();
    let (cts, media_end) =
        timing.unwrap_or((if reordered { [0, 80, 40] } else { [0, 40, 80] }, 120));
    movie.mvhd.duration = if edits.is_empty() {
        media_end * u64::from(movie_scale) / 1000
    } else {
        edits.iter().map(|e| e.0).sum()
    };
    let track = &mut movie.tracks[0];
    track.tkhd.duration = movie.mvhd.duration;
    track.mdia.mdhd.timescale = NonZeroU32::new(1000).unwrap();
    track.mdia.mdhd.duration = media_end;
    let edit_box = |edits: &[(u64, i64)]| EditBox {
        elst: Some(EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: edits
                .iter()
                .map(|&(segment_duration, media_time)| EditListEntry {
                    segment_duration,
                    media_time,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                })
                .collect(),
        }),
    };
    track.edts = (!edits.is_empty()).then(|| edit_box(edits));
    let table = &mut track.mdia.minf.stbl;
    table.stts.entries = vec![SttsEntry {
        sample_count: 3,
        sample_delta: 40,
    }];
    table.ctts = (cts != [0, 40, 80]).then(|| CompositionOffsetBox {
        full_header: FullBoxHeader::new(1, 0),
        entries: CttsEntries::V1(
            cts.into_iter()
                .zip([0, 40, 80])
                .map(|(pts, dts)| CttsEntryV1 {
                    sample_count: 1,
                    sample_offset: pts - dts,
                })
                .collect(),
        ),
    });
    table.stss = reordered.then(|| SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers: vec![NonZeroU32::MIN],
    });
    table.stsc.entries.truncate(1);
    table.stsc.entries[0].samples_per_chunk = 3;
    table.stsz.mode = SampleSizeMode::Variable(samples.iter().map(|s| s.len() as u32).collect());
    let offset = ftyp.len() + mdat.len() - payload.len();
    table.stco.offsets = vec![offset as u64];
    configure_video(table);
    if let Some((AacTrack { delta, entries, .. }, packets)) = audio {
        let sizes = SampleSizeMode::Variable(packets.iter().map(|p| p.len() as u32).collect());
        let duration = if entries.is_empty() {
            packets.len() as u64 * u64::from(delta) * u64::from(movie_scale) / 48_000
        } else {
            entries.iter().map(|e| e.0).sum()
        };
        let mut audio = demo_aac_track(2, duration, sizes);
        audio.mdia.mdhd.duration = packets.len() as u64 * u64::from(delta);
        audio.mdia.minf.stbl.stts.entries[0].sample_delta = delta;
        audio.mdia.minf.stbl.stco.offsets = vec![(offset + audio_start) as u64];
        audio.edts = (!entries.is_empty()).then(|| edit_box(entries));
        movie.mvhd.duration = movie.mvhd.duration.max(audio.tkhd.duration);
        movie.mvhd.next_track_id = 3;
        movie.tracks.push(audio);
    }
    let moov = encode_box(FourCC::MOOV, movie.as_ref()).unwrap();
    Bytes::from([ftyp, mdat, moov].concat())
}

/// Three-track MP4 fixture and the byte offset of the last video composition
/// offset within moov. Requires more entries than the inline page.
#[cfg(any(test, feature = "test-support"))]
pub fn build_three_track_large_ctts_mp4(ctts_count: usize) -> (Bytes, usize) {
    build_three_track_mp4(ctts_count, 1)
}

#[cfg(any(test, feature = "test-support"))]
fn demo_aac_track(
    track_id: u32,
    duration_ms: u64,
    sizes: mp4_formats::boxes::SampleSizeMode,
) -> mp4_formats::boxes::TrackBox {
    use mp4_formats::{
        boxes::{
            AudioSampleEntryHeader, ChunkOffsetBox, HandlerBox, MediaBox, MediaHeaderBox,
            MediaInformationBox, SampleDescriptionBox, SampleEntry, SampleSizeBox, SampleTableBox,
            SampleToChunkBox, StscEntry, SttsEntry, TimeToSampleBox, TrackBox, TrackHeaderBox,
        },
        descriptors::EsdsBox,
        header::FullBoxHeader,
    };
    use std::num::NonZeroU32;
    let stsz = SampleSizeBox {
        full_header: FullBoxHeader::new(0, 0),
        mode: sizes,
    };
    let samples = stsz.sample_count();
    TrackBox {
        tkhd: TrackHeaderBox::default_audio(track_id, duration_ms),
        tref: None,
        trgr: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(48_000).unwrap(),
                duration: u64::from(samples) * 1024,
                ..Default::default()
            },
            hdlr: HandlerBox::audio("SoundHandler"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: SampleTableBox {
                    stsd: SampleDescriptionBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![SampleEntry::Mp4a {
                            audio: AudioSampleEntryHeader::new(2, 48_000),
                            esds: EsdsBox::from_aac_audio_specific_config(
                                track_id as u16,
                                Bytes::from_static(&[0x11, 0x90]),
                                128_000,
                            ),
                            btrt: None,
                            chnl: None,
                        }],
                    },
                    stts: TimeToSampleBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![SttsEntry {
                            sample_count: samples,
                            sample_delta: 1024,
                        }],
                    },
                    ctts: None,
                    stsc: SampleToChunkBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![StscEntry {
                            first_chunk: NonZeroU32::new(1).unwrap(),
                            samples_per_chunk: samples,
                            sample_description_index: NonZeroU32::new(1).unwrap(),
                        }],
                    },
                    stsz,
                    stco: ChunkOffsetBox {
                        full_header: FullBoxHeader::new(0, 0),
                        offsets: vec![0],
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
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn build_three_track_mp4(ctts_count: usize, audio_count: u32) -> (Bytes, usize) {
    use std::num::NonZeroU32;

    use mp4_formats::mp4_box::Mp4Box;
    use mp4_formats::{
        boxes::{
            AvcSampleEntryKind, ChunkOffsetBox, CompositionOffsetBox, CttsEntries, CttsEntryV1,
            FileTypeBox, HandlerBox, MediaBox, MediaDataBox, MediaHeaderBox, MediaInformationBox,
            MovieBox, MovieHeaderBox, SampleDescriptionBox, SampleEntry, SampleSizeBox,
            SampleSizeMode, SampleTableBox, SampleToChunkBox, StscEntry, SttsEntry,
            TimeToSampleBox, TrackBox, TrackHeaderBox, VisualSampleEntryHeader,
            VisualSampleExtensions,
        },
        fourcc::FourCC,
        header::{FullBoxHeader, encode_box},
    };
    use wire_codec::WireInspect;
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISOM],
        },
    )
    .unwrap();
    let make_audio = |id, sample_count| {
        demo_aac_track(
            id,
            2000,
            SampleSizeMode::Uniform {
                sample_size: NonZeroU32::new(4).unwrap(),
                sample_count,
            },
        )
    };
    let mut moov = MovieBox {
        mvhd: MovieHeaderBox {
            duration: 2000,
            next_track_id: 4,
            ..Default::default()
        },
        tracks: vec![
            TrackBox {
                tkhd: TrackHeaderBox::default_video(1, 1280, 720, 2000),
                tref: None,
                trgr: None,
                edts: None,
                mdia: MediaBox {
                    mdhd: MediaHeaderBox {
                        timescale: NonZeroU32::new(30_000).unwrap(),
                        duration: 60_000,
                        ..Default::default()
                    },
                    hdlr: HandlerBox::video("VideoHandler"),
                    minf: MediaInformationBox {
                        media_header: None,
                        dinf: None,
                        stbl: SampleTableBox {
                            stsd: SampleDescriptionBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![SampleEntry::Avc {
                                    kind: AvcSampleEntryKind::Avc1,
                                    visual: VisualSampleEntryHeader::new(1280, 720),
                                    avcc: Bytes::from_static(&[1, 100, 0, 31, 0xff]),
                                    pasp: None,
                                    btrt: None,
                                    visual_ext: VisualSampleExtensions::default(),
                                }],
                            },
                            stts: TimeToSampleBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![SttsEntry {
                                    sample_count: ctts_count as u32,
                                    sample_delta: 1000,
                                }],
                            },
                            ctts: Some(CompositionOffsetBox {
                                full_header: FullBoxHeader::new(1, 0),
                                entries: CttsEntries::V1(
                                    (0..ctts_count)
                                        .map(|i| CttsEntryV1 {
                                            sample_count: 1,
                                            sample_offset: if i == ctts_count - 1 {
                                                -777
                                            } else {
                                                i as i32
                                            },
                                        })
                                        .collect(),
                                ),
                            }),
                            stsc: SampleToChunkBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![StscEntry {
                                    first_chunk: NonZeroU32::new(1).unwrap(),
                                    samples_per_chunk: ctts_count as u32,
                                    sample_description_index: NonZeroU32::new(1).unwrap(),
                                }],
                            },
                            stsz: SampleSizeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                mode: SampleSizeMode::Uniform {
                                    sample_size: NonZeroU32::new(4).unwrap(),
                                    sample_count: ctts_count as u32,
                                },
                            },
                            stco: ChunkOffsetBox {
                                full_header: FullBoxHeader::new(0, 0),
                                offsets: vec![0],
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
            },
            make_audio(2, audio_count),
            make_audio(3, 1),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let moov_len = encode_box(FourCC::MOOV, &moov).unwrap().len();
    let mdat_payload_offset = (ftyp.len() + moov_len + 8) as u64;
    let audio_start = ctts_count * 4;
    let last_track_start = audio_start + audio_count as usize * 4;
    for (track, offset) in moov
        .tracks
        .iter_mut()
        .zip([0, audio_start, last_track_start])
    {
        track.mdia.minf.stbl.stco.offsets = vec![mdat_payload_offset + offset as u64];
    }
    let moov_bytes = encode_box(FourCC::MOOV, &moov).unwrap();
    assert_eq!(moov_bytes.len(), moov_len);
    let probe = Mp4Box::inspect_bytes(moov_bytes.clone());
    let last_offset_byte = probe
        .tree
        .find_by_path(&format!("ctts.entries[64..{ctts_count}]"))
        .unwrap()
        .span
        .byte_range()
        .end
        - 2;
    let mdat = encode_box(
        FourCC::MDAT,
        &MediaDataBox {
            data: Bytes::from(vec![0u8; last_track_start + 4]),
        },
    )
    .unwrap();
    let mut out = Vec::with_capacity(ftyp.len() + moov_bytes.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov_bytes);
    out.extend_from_slice(&mdat);
    (Bytes::from(out), last_offset_byte)
}
