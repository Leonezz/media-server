//! Pure Sans-I/O HTTP-FLV / Enhanced FLV incremental stream demuxing engine (`FlvStreamDemuxEngine`).
//!
//! Symmetric mirror of `http_server::sessions::httpflv::engine::FlvStreamMuxEngine`:
//! - Incremental state machine (`WaitingFlvHeader` -> `StreamingTags`) safe across arbitrary 1-byte
//!   TCP / HTTP chunk splits without blocking I/O or internal clock syscalls.
//! - Zero-copy [`FLVTag`] slicing and `PreviousTagSize` integrity verification.
//! - Full legacy + Enhanced FLV v2 codec coverage (`AVC`, `HEVC`, `AV1`, `VP9`, `VP8`, `AAC`, `Opus`),
//!   `ModEx` sub-millisecond nanosecond timestamps, and `Multitrack` (`OneTrack`, `ManyTracks`,
//!   `ManyTracksManyCodecs`) track demuxing via [`flv_adapter::FlvDemuxState`].
//! - Zero-cost [`WireTap`] emission of raw [`TapTransportKind::FlvTag`] units and 1:N
//!   [`TapQosEvent::FrameLineage`] correlations.

use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, WireTap},
};
use flv_adapter::FlvDemuxState;
use flv_formats::{
    errors::FLVError,
    file::{self, PreviousTagSize, RecordEnd},
    header::FLVHeader,
    tag::FLVTag,
};
use smallvec::smallvec;
use tokio_util::bytes::{Buf, BytesMut};
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{HttpFlvClientError, HttpFlvClientResult};

#[derive(Debug, Clone, Copy)]
pub struct FlvStreamDemuxConfig {
    /// Enforce exact `PreviousTagSize0 == 0` and trailing `PreviousTagSize == tag_wire_len`.
    pub strict_prev_tag_size: bool,
    /// Maximum permitted 24-bit `FLVTagHeader::data_size` (defaults to 16 MiB - 1).
    pub max_tag_data_size: u32,
    /// Maximum permitted `FLVHeader::data_offset` when extended header bytes are present.
    pub max_header_data_offset: u32,
    /// Fallback NALU length prefix size before a `VideoConfig` sequence header arrives.
    pub default_nalu_length_size: u8,
}

impl Default for FlvStreamDemuxConfig {
    fn default() -> Self {
        Self {
            strict_prev_tag_size: true,
            max_tag_data_size: 0x00FF_FFFF,
            max_header_data_offset: 64 * 1024,
            default_nalu_length_size: 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DemuxPhase {
    WaitingFlvHeader,
    StreamingTags(FLVHeader),
}

#[derive(Debug)]
pub struct FlvStreamDemuxEngine {
    config: FlvStreamDemuxConfig,
    phase: DemuxPhase,
    buf: BytesMut,
    adapter_state: FlvDemuxState,
    sequencer: TapSequencer,
    tags_received: u64,
    frames_emitted: u64,
    bytes_received: u64,
}

impl Default for FlvStreamDemuxEngine {
    fn default() -> Self {
        Self::new(FlvStreamDemuxConfig::default())
    }
}

impl FlvStreamDemuxEngine {
    pub fn new(config: FlvStreamDemuxConfig) -> Self {
        Self {
            adapter_state: FlvDemuxState::new(config.default_nalu_length_size),
            config,
            phase: DemuxPhase::WaitingFlvHeader,
            buf: BytesMut::with_capacity(8 * 1024),
            sequencer: TapSequencer::new(),
            tags_received: 0,
            frames_emitted: 0,
            bytes_received: 0,
        }
    }

    #[inline]
    pub fn config(&self) -> FlvStreamDemuxConfig {
        self.config
    }

    pub(crate) fn sequencer_mut(&mut self) -> &mut TapSequencer {
        &mut self.sequencer
    }

    #[inline]
    pub fn flv_header(&self) -> Option<FLVHeader> {
        match self.phase {
            DemuxPhase::WaitingFlvHeader => None,
            DemuxPhase::StreamingTags(header) => Some(header),
        }
    }

    #[inline]
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn tags_received(&self) -> u64 {
        self.tags_received
    }

    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    /// Leniency applies to the value only. A split pointer never commits a tag.
    fn ready(&self, end: RecordEnd) -> HttpFlvClientResult<bool> {
        match end {
            RecordEnd::IncompleteContent | RecordEnd::IncompletePointer { .. } => Ok(false),
            RecordEnd::Mismatch { expected, actual } if self.config.strict_prev_tag_size => {
                Err(HttpFlvClientError::InvalidPreviousTagSize { expected, actual })
            }
            RecordEnd::Complete | RecordEnd::Mismatch { .. } => Ok(true),
        }
    }

    /// Feed raw FLV byte stream chunks at `now`, emitting raw [`TapTransportKind::FlvTag`] units
    /// and [`TapQosEvent::FrameLineage`] correlations to `tap` when `T::ENABLED` is `true`, and
    /// appending assembled [`SequencedMediaFrame`]s to `out`.
    pub fn push_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFlvClientResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.bytes_received == 0 {
            self.sequencer.bind(tap);
        }
        self.bytes_received += chunk.len() as u64;
        self.buf.extend_from_slice(chunk);

        if self.phase == DemuxPhase::WaitingFlvHeader {
            let max = self.config.max_header_data_offset;
            let record = match file::preamble(&self.buf) {
                Err(FLVError::InvalidDataOffset(actual)) => {
                    return Err(HttpFlvClientError::InvalidHeaderDataOffset { actual, max });
                }
                result => result.ctx(HttpFlvClientError::FlvFormat, |e| {
                    frame!("httpflv.decode_header", offset = 0u64).with_reason(e.diagnostic())
                })?,
            };
            let Some(record) = record else {
                return Ok(());
            };
            let actual = record.prefix.data_offset();
            if actual > max {
                return Err(HttpFlvClientError::InvalidHeaderDataOffset { actual, max });
            }
            if !self.ready(record.end)? {
                return Ok(());
            }
            self.buf.advance(record.wire_len());
            self.phase = DemuxPhase::StreamingTags(record.prefix);
        }

        while !self.buf.is_empty() {
            let offset = self.bytes_received - self.buf.len() as u64;
            let Some(record) = file::tag(&self.buf).ctx(HttpFlvClientError::FlvFormat, |e| {
                frame!(
                    "httpflv.tag_header",
                    tag_number = self.tags_received + 1,
                    offset
                )
                .with_reason(e.diagnostic())
            })?
            else {
                break;
            };
            let data_size = record.prefix.header.data_size;
            if data_size > self.config.max_tag_data_size {
                return Err(HttpFlvClientError::TagTooLarge {
                    data_size,
                    max: self.config.max_tag_data_size,
                });
            }
            if !self.ready(record.end)? {
                break;
            }

            let raw_tag = self.buf.split_to(record.content_len).freeze();
            self.buf.advance(PreviousTagSize::LEN);
            let raw_tag_type = u8::from(record.prefix.header.tag_type);
            let raw_stream_id = record.prefix.stream_id;
            let tap_payload = if T::ENABLED {
                Some(raw_tag.clone())
            } else {
                None
            };

            let tag = FLVTag::decode_exact(raw_tag).ctx(HttpFlvClientError::FlvFormat, |e| {
                frame!(
                    "httpflv.decode_tag",
                    offset,
                    tag_number = self.tags_received + 1,
                    data_size,
                    tag_type = raw_tag_type,
                    stream_id = raw_stream_id
                )
                .with_reason(e.diagnostic())
            })?;
            let timestamp_ms = tag.tag_header.timestamp;
            let unit_id = self.sequencer.next_unit_id();
            self.tags_received += 1;

            if T::ENABLED
                && let Some(payload) = tap_payload
            {
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: unit_id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::FlvTag {
                            tag_type: raw_tag_type,
                            timestamp_ms,
                            stream_id: raw_stream_id,
                        },
                        payload,
                    },
                );
            }

            let frames = flv_adapter::flv_tag_to_media_frames(tag, &mut self.adapter_state).ctx(
                HttpFlvClientError::FlvAdapter,
                |error| {
                    frame!(
                        "httpflv.demux_tag",
                        offset,
                        tag_number = self.tags_received,
                        data_size,
                        tag_type = raw_tag_type,
                        stream_id = raw_stream_id,
                        timestamp_ms
                    )
                    .with_reason(error.diagnostic_or("flv.demux"))
                },
            )?;
            for mut frame in frames {
                frame.set_ingested_at(now);
                let frame_seq = self.sequencer.next_frame_seq();
                self.frames_emitted += 1;
                if T::ENABLED {
                    let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                    tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::FrameLineage {
                            source: None,
                            frame_seq,
                            units: smallvec![unit_id],
                            missing_fragments: 0,
                            is_keyframe,
                        }),
                    );
                }
                out.push(SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame,
                });
            }
        }

        Ok(())
    }

    /// Validate clean stream termination at EOF (ensuring the FLV header was received and no
    /// truncated trailing tag bytes remain buffered).
    pub fn finish_eof(&self) -> HttpFlvClientResult<()> {
        let stage = match self.phase {
            DemuxPhase::WaitingFlvHeader => "header",
            DemuxPhase::StreamingTags(_) if self.buf.is_empty() => return Ok(()),
            DemuxPhase::StreamingTags(_) => "tag",
        };
        Err(HttpFlvClientError::UnexpectedEof {
            stage,
            offset: self.bytes_received - self.buf.len() as u64,
            buffered: self.buf.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, num::NonZeroU32};

    use client_utils::tap::{MemoryTap, NoopTap};
    use codec_av1::seq::{Av1ColorConfig, Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier};
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
            SampleFormat, SampleRate,
        },
        video::{
            Av1VideoConfig, HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo,
            VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig,
        },
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use codec_hevc::{
        nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
        params::{HevcPps, HevcSps, HevcVps},
        ptl::HevcProfileTierLevel,
    };
    use codec_vp8::vpcc::VpCodecConfigurationRecord;
    use flv_formats::tag::{
        enhanced::{
            AvMultiTrackType,
            ex_video::ex_video_header::{
                ExVideoTagHeader, VideoFourCC, VideoModifiers, VideoPacketType, VideoTrackInfo,
            },
        },
        flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
        flv_tag_header::{FLVTagHeader, FLVTagType},
        video_tag_header::{FrameTypeFLV, VideoTagHeader},
    };
    use stream_center::{gop::MediaFrame, metadata::StreamMetadata};
    use tokio_util::bytes::Bytes;
    use wire_codec::{ByteWriter, WireEncode};

    use super::*;

    fn encode_flv_stream(has_audio: bool, has_video: bool, tags: &[FLVTag]) -> Bytes {
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        FLVHeader::new(has_audio, has_video)
            .encode(&mut writer)
            .unwrap();
        writer.write_u32_be(0);
        for tag in tags {
            let start = writer.len();
            tag.encode(&mut writer).unwrap();
            let prev = (writer.len() - start) as u32;
            writer.write_u32_be(prev);
        }
        buf.freeze()
    }

    #[test]
    fn malformed_flv_reports_header_or_tag_offset_without_the_raw_signature() {
        use flv_formats::errors::FLVError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let mut bytes = encode_flv_stream(false, true, &[]).to_vec();
        bytes.extend([0x1f; FLVTagHeader::LEN]);
        for (wire, code, offset) in [
            (b"BADheader".as_slice(), "flv.signature", 0),
            (&bytes[..], "flv.tag_type", 13),
        ] {
            let mut engine = FlvStreamDemuxEngine::default();
            let mut out = Vec::new();
            let error = engine
                .push_bytes(wire, Instant::now(), &mut NoopTap, &mut out)
                .unwrap_err();
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), code);
            assert_eq!(error.diagnostic().as_ref(), report.reason());
            assert!(report.to_string().contains(&format!("offset={offset}")));
            assert!(!report.to_string().contains("BAD"));
            assert!(find_source::<FLVError>(&error).is_some());
            assert!(out.is_empty());
        }
    }

    #[test]
    fn truncated_avc_reports_tag_track_byte_offset_and_concrete_cause() {
        use wire_codec::WireCodecError;
        use yams_diagnostics::{DiagnosticReport, Value, find_source};

        for (track_id, dts_ms, prefix, width) in [(7, 42_000, 0xfc, 1), (9, 90_000, 0xfd, 2)] {
            let config = [
                0x96, 0, b'a', b'v', b'c', b'1', track_id, 1, 0x42, 0, 0x1e, prefix, 0xe0, 0,
            ];
            let mut video = vec![0x96, 3, b'a', b'v', b'c', b'1', track_id];
            if width == 2 {
                video.push(0);
            }
            video.extend([4, 0x65, 1, 2]); // Declared four bytes, only three available.
            let mut wire = BytesMut::new();
            let mut writer = ByteWriter::new(&mut wire);
            FLVHeader::new(false, true).encode(&mut writer).unwrap();
            writer.write_u32_be(0);
            for (timestamp, payload) in [(0, config.as_slice()), (dts_ms, video.as_slice())] {
                FLVTagHeader {
                    tag_type: FLVTagType::Video,
                    timestamp,
                    data_size: payload.len() as u32,
                    filter_enabled: false,
                }
                .encode(&mut writer)
                .unwrap();
                writer.write_slice(payload);
                writer.write_u32_be(11 + payload.len() as u32);
            }
            let mut engine = FlvStreamDemuxEngine::default();
            let mut out = Vec::new();
            let error = engine
                .push_bytes(&wire, Instant::now(), &mut NoopTap, &mut out)
                .unwrap_err();
            assert!(matches!(error, HttpFlvClientError::FlvAdapter(_)));
            assert_eq!(
                (engine.tags_received(), engine.frames_emitted(), out.len()),
                (2, 1, 1)
            );
            assert!(matches!(
                find_source::<WireCodecError>(&error),
                Some(WireCodecError::UnexpectedEof {
                    needed: 4,
                    remaining: 3,
                    ..
                })
            ));
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "wire.unexpected_eof");
            assert!(report.reason().unwrap().origin().is_some());
            let [tag, video, split] = report.frames() else {
                panic!("{report}")
            };
            assert_eq!(tag.operation(), "httpflv.demux_tag");
            assert_eq!(video.operation(), "flv.decode_video");
            assert_eq!(split.operation(), "codec.split_nalus");
            for (frame, key, expected) in [
                (tag, "tag_number", 2),
                (tag, "offset", 13 + 11 + config.len() as u64 + 4),
                (video, "track_id", u64::from(track_id)),
                (video, "dts_ms", u64::from(dts_ms)),
                (split, "len_bytes", width),
                (split, "byte_offset", width),
            ] {
                assert!(
                    frame
                        .fields()
                        .iter()
                        .any(|field| field.key == key && field.value == Value::Unsigned(expected)),
                    "{key} in {report}"
                );
            }
        }
    }

    #[test]
    fn independent_demuxers_share_the_recorders_ids() {
        let input =
            b"FLV\x01\x04\0\0\0\x09\0\0\0\0\x08\0\0\x04\0\0\0\0\0\0\0\xaf\0\x12\x08\0\0\0\x0f";
        let mut tap = MemoryTap::new();
        let mut out = Vec::new();
        for _ in 0..2 {
            let mut engine = FlvStreamDemuxEngine::default();
            engine
                .push_bytes(input, Instant::now(), &mut tap, &mut out)
                .unwrap();
            engine.finish_eof().unwrap();
        }
        assert_eq!(out.iter().map(|f| f.frame_seq).collect::<Vec<_>>(), [0, 1]);
        let units = tap
            .snapshot()
            .into_iter()
            .filter_map(|(_, e)| match e {
                TapEvent::TransportUnit { id, .. } => Some(id.0),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(units, [0, 1]);
    }

    #[test]
    fn negative_flv_start_preserves_wire_time_and_rebases_all_tracks_once() {
        let mut stream = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
        // A sequence header at zero precedes the actual media clock.
        stream.extend_from_slice(b"\x08\0\0\x04\0\0\0\0\0\0\0\xaf\0\x12\x08\0\0\0\x0f");
        stream.extend_from_slice(
            b"\x08\0\0\x0b\xff\xff\xfe\xff\0\0\0\x97\x02\x07\xa1\x20\x01mp4a\x01\0\0\0\x16",
        );
        stream.extend_from_slice(
            b"\x09\0\0\x0b\0\0\x01\0\0\0\0\x27\x01\xff\xff\xfe\0\0\0\x02\x41\x80\0\0\0\x16",
        );
        let mut engine = FlvStreamDemuxEngine::default();
        let mut tap = MemoryTap::new();
        let mut out = Vec::new();
        for chunk in stream.chunks(3) {
            engine
                .push_bytes(chunk, Instant::now(), &mut tap, &mut out)
                .unwrap();
        }
        engine.finish_eof().unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[1].frame.get_decode_timestamp_ns(), 500_000);
        assert_eq!(out[2].frame.get_decode_timestamp_ns(), 3_000_000);
        assert_eq!(out[2].frame.get_presentation_timestamp_ns(), 1_000_000);
        let events = tap.snapshot();
        let TapEvent::TransportUnit {
            kind: TapTransportKind::FlvTag { timestamp_ms, .. },
            payload,
            ..
        } = &events[2].1
        else {
            panic!("missing raw tag")
        };
        assert_eq!(*timestamp_ms, 0xffff_fffe);
        assert_eq!(
            FLVTag::decode_exact(payload.clone())
                .unwrap()
                .tag_header
                .signed_timestamp_ms(),
            -2
        );
    }

    #[test]
    fn pull_keeps_enhanced_aac_format_across_tags() {
        let mut wire = BytesMut::new();
        let mut writer = ByteWriter::new(&mut wire);
        FLVHeader::new(true, false).encode(&mut writer).unwrap();
        writer.write_u32_be(0);
        for (timestamp, payload) in [
            (0, b"\x90mp4a\x12\x08".as_slice()),
            (20, b"\x97\x02\x07\xa1\x20\x01mp4a\x01\x02\x03"),
        ] {
            FLVTagHeader {
                tag_type: FLVTagType::Audio,
                timestamp,
                data_size: payload.len() as u32,
                filter_enabled: false,
            }
            .encode(&mut writer)
            .unwrap();
            writer.write_slice(payload);
            writer.write_u32_be(11 + payload.len() as u32);
        }
        let mut engine = FlvStreamDemuxEngine::default();
        let mut out = Vec::new();
        engine
            .push_bytes(&wire, Instant::now(), &mut NoopTap, &mut out)
            .unwrap();
        engine.finish_eof().unwrap();
        let MediaFrame::Audio {
            frame_info,
            payload,
        } = &out[1].frame
        else {
            panic!("expected AAC")
        };
        assert_eq!(frame_info.format.sample_rate.as_hz(), 44_100);
        assert_eq!(frame_info.format.channels.count(), 1);
        assert_eq!(frame_info.timestamp_nano, 20_500_000);
        assert_eq!(payload.as_ref(), &[1, 2, 3]);
    }

    #[test]
    fn byte_by_byte_enhanced_multicodec_modex_and_wiretap_lineage() {
        let t0 = Instant::now();

        // 1. Script onMetaData
        let meta_frame = MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata {
                video_codec: Some(VideoCodecCommon::HEVC),
                audio_codec: Some(AudioCodecCommon::OPUS),
                width: Some(1920),
                height: Some(1080),
                frame_rate: Some(60.0),
                video_data_rate: Some(4500.0),
                audio_data_rate: Some(128.0),
                audio_sample_rate: Some(48000),
                audio_sample_size: Some(16),
                audio_channels: Some(2),
                duration: None,
                timed_event: None,
                subtitle: None,
                dtmf: None,
            }),
        };

        // 2. HEVC VideoConfig + CodedFrame with CTS + ModEx sub-ms offset
        let hevc_cfg = MediaFrame::VideoConfig {
            timestamp_nano: 250_000,
            config: Box::new(VideoConfig::from(HevcVideoConfig {
                vps: Some(HevcVps::default()),
                sps: Some(HevcSps::minimal_main(
                    NonZeroU32::new(1920).unwrap(),
                    NonZeroU32::new(1080).unwrap(),
                    HevcProfileTierLevel::default(),
                )),
                pps: Some(HevcPps::default()),
                hvcc: None,
            })),
            layer_id: None,
        };
        let hevc_idr = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
            Bytes::from_static(&[0xAF, 0x11, 0x22]),
        );
        let mut hevc_ts = MediaFrameTimestamp::with_timestamp_nano(33_750_000);
        hevc_ts.apply_offset_ms(16);
        let hevc_kf = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(VideoCodecCommon::HEVC, FrameType::KeyFrame, hevc_ts),
            payload: VideoFrameUnit::Hevc {
                nal_units: vec![hevc_idr],
            },
        };

        // 3. AV1, VP9, VP8 configs + Opus config & frame with ModEx
        let av1_seq = Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: false,
            seq_level_idx_0: Av1Level::LEVEL_4_0,
            seq_tier_0: Av1Tier::Main,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(1920).unwrap(),
            max_frame_height: NonZeroU32::new(1080).unwrap(),
            color_config: Av1ColorConfig::default(),
            film_grain_params_present: false,
            tools: Default::default(),
        };
        let av1_cfg = MediaFrame::VideoConfig {
            timestamp_nano: 40_000_000,
            config: Box::new(VideoConfig::from(
                Av1VideoConfig::from_sequence_header(&av1_seq, None).unwrap(),
            )),
            layer_id: None,
        };
        let vp9_cfg = MediaFrame::VideoConfig {
            timestamp_nano: 50_000_000,
            config: Box::new(VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(
                VpCodecConfigurationRecord::vp8_default(),
            ))),
            layer_id: None,
        };
        let vp8_cfg = MediaFrame::VideoConfig {
            timestamp_nano: 60_000_000,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(
                VpCodecConfigurationRecord::vp8_default(),
            ))),
            layer_id: None,
        };
        let opus_cfg = MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        };
        let opus_pkt = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_400_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0xAA, 0xBB]),
        };

        let input_frames = [
            meta_frame, hevc_cfg, hevc_kf, av1_cfg, vp9_cfg, vp8_cfg, opus_cfg, opus_pkt,
        ];
        let tags: Vec<FLVTag> = input_frames
            .iter()
            .map(|f| flv_adapter::media_frame_to_flv_tag(f, 4).unwrap())
            .collect();
        let wire = encode_flv_stream(true, true, &tags);

        let mut engine = FlvStreamDemuxEngine::default();
        let mut tap = MemoryTap::new();
        let mut out = Vec::new();

        // Feed 1 byte at a time to exercise every partial framing boundary
        for &b in wire.iter() {
            engine.push_bytes(&[b], t0, &mut tap, &mut out).unwrap();
        }
        engine.finish_eof().unwrap();

        let hdr = engine.flv_header().expect("FLVHeader parsed");
        assert!(hdr.has_audio());
        assert!(hdr.has_video());
        assert_eq!(engine.tags_received(), 8);
        // Neither VP declaration was followed by a picture with dimensions.
        assert_eq!(engine.frames_emitted(), 6);
        assert_eq!(out.len(), 6);

        // Verify HEVC CTS + ModEx nanosecond timestamp roundtrip (DTS = 33.75ms, PTS = 49.75ms)
        match &out[2].frame {
            MediaFrame::Video { frame_info, .. } => {
                assert_eq!(frame_info.codec_id, VideoCodecCommon::HEVC);
                assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                assert_eq!(frame_info.timestamp.dts(), 33_750_000);
                assert_eq!(frame_info.timestamp.pts(), 49_750_000);
            }
            other => panic!("expected HEVC Video frame, got {other:?}"),
        }

        // Verify Opus ModEx sub-millisecond timestamp roundtrip (20.4ms)
        match &out[5].frame {
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                assert_eq!(frame_info.codec_id, AudioCodecCommon::OPUS);
                assert_eq!(frame_info.timestamp_nano, 20_400_000);
                assert_eq!(&payload[..], &[0xFC, 0xAA, 0xBB]);
            }
            other => panic!("expected Opus Audio frame, got {other:?}"),
        }

        // Both declarations remain inspectable as transport units. Only
        // effective decoder configurations consume a frame sequence number.
        let events = tap.snapshot();
        assert_eq!(events.len(), 14);
        let mut events = events.iter();
        let mut next_seq = 0;
        for i in 0..8usize {
            match &events.next().unwrap().1 {
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::FlvTag { stream_id: 0, .. },
                    payload,
                } => {
                    assert_eq!(id.0, i as u64);
                    // Raw payload is directly decodable by `FLVTag::decode_from_bytes`!
                    FLVTag::decode_exact(payload.clone()).unwrap();
                }
                other => panic!("expected FlvTag TransportUnit, got {other:?}"),
            }
            if matches!(i, 4 | 5) {
                continue;
            }
            match &events.next().unwrap().1 {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units,
                    missing_fragments: 0,
                    ..
                }) => {
                    assert_eq!(*frame_seq, next_seq);
                    next_seq += 1;
                    assert_eq!(units.as_slice(), &[client_utils::tap::TapUnitId(i as u64)]);
                }
                other => panic!("expected FrameLineage, got {other:?}"),
            }
        }
    }

    #[test]
    fn enhanced_flv_multitrack_many_tracks_many_codecs_produces_one_to_many_lineage() {
        let t0 = Instant::now();

        // Build a `ManyTracksManyCodecs` SequenceStart tag carrying track 0 (AVC) and track 1 (VP8),
        // followed by a `ManyTracksManyCodecs` CodedFrames KeyFrame tag carrying both tracks!
        let sps_nalu = NalUnit::decode_exact(Bytes::from_static(&[
            0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
        ]))
        .unwrap();
        let pps_nalu =
            NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
        let mut avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        avcc.length_size_minus_one = 1; // 2-byte NALU length prefix on track 0!
        let avcc_bytes = avcc.encode_to_bytes().unwrap();
        let vpcc_bytes = VpCodecConfigurationRecord::vp8_default()
            .into_full_box()
            .encode_to_bytes()
            .unwrap();

        let mut cfg_tracks = HashMap::new();
        cfg_tracks.insert(
            0,
            VideoTrackInfo {
                codec: VideoFourCC::AVC,
                composition_time: None,
                payload: Some(avcc_bytes),
            },
        );
        cfg_tracks.insert(
            1,
            VideoTrackInfo {
                codec: VideoFourCC::VP8,
                composition_time: None,
                payload: Some(vpcc_bytes),
            },
        );
        let multitrack_cfg_tag = FLVTag {
            tag_header: FLVTagHeader {
                tag_type: FLVTagType::Video,
                data_size: 0,
                timestamp: 0,
                filter_enabled: false,
            },
            body_with_filter: FLVTagBodyWithFilter {
                filter: None,
                body: FLVTagBody::Video {
                    header: VideoTagHeader::Enhanced(ExVideoTagHeader {
                        packet_type: VideoPacketType::SequenceStart,
                        frame_type: FrameTypeFLV::KeyFrame,
                        packet_mod_ex: Default::default(),
                        track_type: Some(AvMultiTrackType::ManyTracksManyCodecs),
                        video_command: None,
                        tracks: cfg_tracks,
                    }),
                    body: Bytes::new(),
                },
            },
        };

        // Track 0 AVC IDR with 2-byte length prefix (`0x00, 0x04` + 4B IDR NALU `0x65, 1, 2, 3`) and CTS = 10ms;
        // Track 1 VP8 raw frame bytes.
        let mut kf_tracks = HashMap::new();
        kf_tracks.insert(
            0,
            VideoTrackInfo {
                codec: VideoFourCC::AVC,
                composition_time: Some(10),
                payload: Some(Bytes::from_static(&[0x00, 0x04, 0x65, 0x01, 0x02, 0x03])),
            },
        );
        kf_tracks.insert(
            1,
            VideoTrackInfo {
                codec: VideoFourCC::VP8,
                composition_time: None,
                payload: Some(Bytes::from_static(&[
                    0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x11, 0x22,
                ])),
            },
        );
        let multitrack_kf_tag = FLVTag {
            tag_header: FLVTagHeader {
                tag_type: FLVTagType::Video,
                data_size: 0,
                timestamp: 100,
                filter_enabled: false,
            },
            body_with_filter: FLVTagBodyWithFilter {
                filter: None,
                body: FLVTagBody::Video {
                    header: VideoTagHeader::Enhanced(ExVideoTagHeader {
                        packet_type: VideoPacketType::CodedFrames,
                        frame_type: FrameTypeFLV::KeyFrame,
                        packet_mod_ex: VideoModifiers::try_new(500_000).unwrap(),
                        track_type: Some(AvMultiTrackType::ManyTracksManyCodecs),
                        video_command: None,
                        tracks: kf_tracks,
                    }),
                    body: Bytes::new(),
                },
            },
        };

        let wire = encode_flv_stream(false, true, &[multitrack_cfg_tag, multitrack_kf_tag]);
        let mut engine = FlvStreamDemuxEngine::default();
        let mut tap = MemoryTap::new();
        let mut out = Vec::new();
        engine.push_bytes(&wire, t0, &mut tap, &mut out).unwrap();
        engine.finish_eof().unwrap();

        assert_eq!(engine.tags_received(), 2);
        assert_eq!(engine.frames_emitted(), 4);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].frame.video_layer(), Some("0"));
        assert_eq!(out[1].frame.video_layer(), Some("0"));
        assert_eq!(out[1].frame.video_codec_id(), Some(VideoCodecCommon::AVC));
        assert_eq!(out[1].frame.get_decode_timestamp_ns(), 100_500_000);
        assert_eq!(out[1].frame.get_presentation_timestamp_ns(), 110_500_000);
        assert_eq!(out[2].frame.video_layer(), Some("1"));
        assert!(
            matches!(&out[2].frame, MediaFrame::VideoConfig { config, .. } if config.dimensions().is_some())
        );
        assert_eq!(out[3].frame.video_layer(), Some("1"));
        assert_eq!(out[3].frame.video_codec_id(), Some(VideoCodecCommon::VP8));

        // The second tag completes VP8 and emits both that config and its keyframe.
        let lineages: Vec<(u64, u64)> = tap
            .snapshot()
            .into_iter()
            .filter_map(|(_, ev)| match ev {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq, units, ..
                }) => Some((frame_seq, units[0].0)),
                _ => None,
            })
            .collect();
        assert_eq!(lineages, vec![(0, 0), (1, 1), (2, 1), (3, 1)]);
    }

    #[tokio::test]
    async fn ordered_pull_delivers_the_valid_prefix_before_corruption_or_truncation() {
        use crate::client::{HttpFlvClient, HttpFlvClientConfig};
        use client_utils::{
            http::{native::NativeHttp1Backend, serve_get_responses},
            sink::{SessionOptions, frame_channel},
        };
        use futures::StreamExt;
        let meta = MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata::default()),
        };
        let tag = flv_adapter::media_frame_to_flv_tag(&meta, 4).unwrap();
        let good = encode_flv_stream(false, false, &[tag]);
        for truncated in [true, false] {
            let mut wire = good.to_vec();
            if truncated {
                wire.extend_from_slice(&[9, 0, 0]);
            } else {
                wire.extend_from_slice(&good[FLVHeader::LEN + 4..]);
                *wire.last_mut().unwrap() ^= 0xff;
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = url::Url::parse(&format!("http://{}/in.flv", listener.local_addr().unwrap()))
                .unwrap();
            let client = HttpFlvClient::<NativeHttp1Backend>::new(HttpFlvClientConfig {
                session: SessionOptions::ordered(),
                ..Default::default()
            });
            let (mut sink, mut rx) = frame_channel(2);
            let responses = [("/in.flv", wire.as_slice())];
            let ((), result) = tokio::join!(
                serve_get_responses(listener, &responses),
                client.pull_into_sink(&url, &mut sink)
            );
            if truncated {
                assert!(matches!(result, Err(HttpFlvClientError::UnexpectedEof {
                    stage: "tag", offset, buffered: 3,
                }) if offset == good.len() as u64));
            } else {
                assert!(matches!(
                    result,
                    Err(HttpFlvClientError::InvalidPreviousTagSize { .. })
                ));
            }
            drop(sink);
            assert_eq!(rx.next().await.unwrap().frame_seq, 0);
            assert!(rx.next().await.is_none());
        }
    }

    #[test]
    fn split_extended_header_and_tag_commit_only_at_their_back_pointers() {
        let tag = flv_adapter::media_frame_to_flv_tag(
            &MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::new(StreamMetadata::default()),
            },
            4,
        )
        .unwrap();
        let mut wire = encode_flv_stream(false, false, &[tag]).to_vec();
        wire[8] = 11;
        wire.splice(9..9, [1, 2]);
        let now = Instant::now();
        for strict in [true, false] {
            let config = FlvStreamDemuxConfig {
                strict_prev_tag_size: strict,
                ..Default::default()
            };
            for cut in 0..=wire.len() {
                let mut engine = FlvStreamDemuxEngine::new(config);
                let mut frames = Vec::new();
                engine
                    .push_bytes(&wire[..cut], now, &mut NoopTap, &mut frames)
                    .unwrap();
                assert_eq!(engine.flv_header().is_some(), cut >= 15);
                assert_eq!(engine.tags_received(), u64::from(cut == wire.len()));
                assert_eq!(
                    engine.finish_eof().is_ok(),
                    cut == 15 || cut == wire.len(),
                    "cut {cut}"
                );
                engine
                    .push_bytes(&wire[cut..], now, &mut NoopTap, &mut frames)
                    .unwrap();
                engine.finish_eof().unwrap();
                assert_eq!(engine.tags_received(), 1);
                assert_eq!(frames.len(), 1);
            }
            let mut bad = wire.clone();
            bad[14] = 1;
            let mut frames = Vec::new();
            let mut engine = FlvStreamDemuxEngine::new(config);
            let result = engine.push_bytes(&bad, now, &mut NoopTap, &mut frames);
            if strict {
                assert!(matches!(
                    result,
                    Err(HttpFlvClientError::InvalidPreviousTagSize {
                        expected: 0,
                        actual: 1
                    })
                ));
                assert!(engine.flv_header().is_none());
                assert!(frames.is_empty());
            } else {
                result.unwrap();
                assert_eq!(frames.len(), 1);
            }
        }
        let config = FlvStreamDemuxConfig {
            max_header_data_offset: 10,
            ..Default::default()
        };
        let result = FlvStreamDemuxEngine::new(config).push_bytes(
            &wire[..9],
            now,
            &mut NoopTap,
            &mut vec![],
        );
        assert!(matches!(
            result,
            Err(HttpFlvClientError::InvalidHeaderDataOffset {
                actual: 11,
                max: 10
            })
        ));
    }

    #[test]
    fn detects_corrupt_previous_tag_size_and_truncated_eof() {
        let t0 = Instant::now();
        let meta = MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata::default()),
        };
        let tag = flv_adapter::media_frame_to_flv_tag(&meta, 4).unwrap();
        let mut wire = BytesMut::from(&encode_flv_stream(false, false, &[tag])[..]);
        let len = wire.len();
        // Corrupt trailing PreviousTagSize byte
        wire[len - 1] ^= 0xFF;

        let mut strict_engine = FlvStreamDemuxEngine::default();
        let mut out = Vec::new();
        let err = strict_engine
            .push_bytes(&wire, t0, &mut NoopTap, &mut out)
            .unwrap_err();
        assert!(matches!(
            err,
            HttpFlvClientError::InvalidPreviousTagSize { .. }
        ));

        // Non-strict mode tolerates bogus PreviousTagSize
        let mut lenient_engine = FlvStreamDemuxEngine::new(FlvStreamDemuxConfig {
            strict_prev_tag_size: false,
            ..Default::default()
        });
        lenient_engine
            .push_bytes(&wire, t0, &mut NoopTap, &mut out)
            .unwrap();
        assert_eq!(out.len(), 1);

        // Truncated trailing bytes fail finish_eof()
        lenient_engine
            .push_bytes(&[0x09, 0x00, 0x00], t0, &mut NoopTap, &mut out)
            .unwrap();
        assert!(matches!(
            lenient_engine.finish_eof(),
            Err(HttpFlvClientError::UnexpectedEof { stage: "tag", offset, buffered: 3 }) if offset == len as u64
        ));
    }
}
