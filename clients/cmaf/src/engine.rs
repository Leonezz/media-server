//! Sans-I/O CMAF HTTP ingest mux engine wrapping [`Fmp4StreamMuxEngine`] with [`WireTap`].

use std::{collections::VecDeque, time::Instant};

use client_utils::tap::{
    TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId, WireTap,
};
use media_core::MediaFrame;
use mp4_adapter::{
    live::{Fmp4EmittedChunk, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, combine_emitted_chunks},
    mux::Mp4MuxStats,
};
use mp4_formats::{fourcc::FourCC, header::BoxHeader};
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};

use crate::errors::CmafClientResult;

struct PendingVideo {
    sequence: u64,
    keyframe: bool,
    in_band_config: Option<u64>,
}

/// Sans-I/O CMAF HTTP ingest mux engine wrapping [`Fmp4StreamMuxEngine`] with [`WireTap`].
pub struct CmafIngestMuxEngine {
    mux: Fmp4StreamMuxEngine,
    sequencer: TapSequencer,
    frames_published: u64,
    first_buffered_at: Option<Instant>,
    // Only the last accepted config of each track is described by moov.
    pending_init_frames: SmallVec<[(u64, bool); 2]>,
    init_units: SmallVec<[TapUnitId; 4]>,
    pending_video_config: Option<u64>,
    pending_video: VecDeque<PendingVideo>,
    pending_audio: VecDeque<u64>,
}

impl CmafIngestMuxEngine {
    pub fn new(config: Fmp4StreamMuxConfig) -> CmafClientResult<Self> {
        Self::for_tap(config, &client_utils::tap::NoopTap)
    }

    pub fn for_tap(config: Fmp4StreamMuxConfig, tap: &impl WireTap) -> CmafClientResult<Self> {
        Ok(Self {
            mux: Fmp4StreamMuxEngine::new_cmaf(config)?,
            sequencer: TapSequencer::for_tap(tap),
            frames_published: 0,
            first_buffered_at: None,
            pending_init_frames: SmallVec::new(),
            init_units: SmallVec::new(),
            pending_video_config: None,
            pending_video: VecDeque::new(),
            pending_audio: VecDeque::new(),
        })
    }

    #[inline]
    pub fn stats(&self) -> Mp4MuxStats {
        self.mux.stats()
    }

    #[inline]
    pub fn frames_published(&self) -> u64 {
        self.frames_published
    }

    pub fn push_frame<T: WireTap>(
        &mut self,
        frame: &MediaFrame,
        now: Instant,
        tap: &mut T,
    ) -> CmafClientResult<Option<Bytes>> {
        let trace = self.mux.push_frame_traced(frame)?;
        if self.mux.pending_samples() == 0 {
            self.first_buffered_at = None;
        } else if !trace.chunks_before_frame.is_empty() || self.first_buffered_at.is_none() {
            self.first_buffered_at = Some(now);
        }

        for chunk in &trace.chunks_before_frame {
            self.emit_tx_chunk(chunk, now, tap);
        }

        if trace.accepted {
            if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                self.frames_published += 1;
            }
            if T::ENABLED {
                let seq = self.sequencer.next_frame_seq();
                if trace.video_config_requires_sample {
                    // au2C carries only bounds. In-band sequence or multi-frame
                    // headers need both the initialization and the activating sample.
                    if self.pending_video.is_empty() {
                        self.pending_init_frames.retain(|(_, video)| !*video);
                    }
                    self.pending_video_config = Some(seq);
                } else if frame.is_sequence_header() {
                    let video = frame.is_video();
                    if video {
                        self.pending_video_config = None;
                    }
                    self.pending_init_frames.retain(|(_, v)| *v != video);
                    self.pending_init_frames.push((seq, video));
                } else if frame.is_video() {
                    self.pending_video.push_back(PendingVideo {
                        sequence: seq,
                        keyframe: frame.is_video_key_frame(),
                        in_band_config: self.pending_video_config.take(),
                    });
                } else {
                    self.pending_audio.push_back(seq);
                }
            }
        }

        for chunk in &trace.chunks_after_frame {
            self.emit_tx_chunk(chunk, now, tap);
        }

        Ok(trace.combined_bytes())
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.first_buffered_at
            .and_then(|at| self.mux.next_deadline(at))
    }

    pub fn flush<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> CmafClientResult<Option<Bytes>> {
        let chunks = self.mux.flush_traced()?;
        self.first_buffered_at = None;
        for chunk in &chunks {
            self.emit_tx_chunk(chunk, now, tap);
        }
        Ok(combine_emitted_chunks(&chunks))
    }

    fn emit_tx_chunk<T: WireTap>(&mut self, chunk: &Fmp4EmittedChunk, now: Instant, tap: &mut T) {
        if !T::ENABLED {
            return;
        }
        let mut units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
        let bytes = &chunk.bytes;
        let mut pos = 0usize;
        while pos + 8 <= bytes.len() {
            let mut reader = ByteReader::from_slice(&bytes[pos..]);
            let Ok(hdr) = BoxHeader::decode(&mut reader) else {
                break;
            };
            let Some(payload_sz) = hdr.payload_size else {
                break;
            };
            let Ok(total_sz) = usize::try_from(hdr.header_size + payload_sz) else {
                break;
            };
            if pos + total_sz > bytes.len() {
                break;
            }
            let id = self.sequencer.next_unit_id();
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::IsobmffBox {
                        box_type: *hdr.box_type.as_bytes(),
                        position: None,
                    },
                    payload: bytes.slice(pos..pos + total_sz),
                },
            );
            if chunk.is_init {
                if hdr.box_type == FourCC::FTYP || hdr.box_type == FourCC::MOOV {
                    units.push(id);
                }
            } else if hdr.box_type == FourCC::STYP
                || hdr.box_type == FourCC::MOOF
                || hdr.box_type == FourCC::MDAT
            {
                units.push(id);
            }
            pos += total_sz;
        }

        let mut emit = |frame_seq, is_keyframe, units: &SmallVec<[TapUnitId; 4]>| {
            if !units.is_empty() {
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        source: None,
                        frame_seq,
                        units: units.clone(),
                        missing_fragments: 0,
                        is_keyframe,
                    }),
                );
            }
        };
        if chunk.is_init {
            for (seq, _) in self.pending_init_frames.drain(..) {
                emit(seq, true, &units);
            }
            self.init_units = units;
            return;
        }

        // Audio may arrive ahead of the video boundary. Only consume the
        // actual quota of each track, merging in input order for the tap.
        let mut audio = self
            .pending_audio
            .drain(..chunk.audio_samples.min(self.pending_audio.len()))
            .peekable();
        for video in self
            .pending_video
            .drain(..chunk.video_samples.min(self.pending_video.len()))
        {
            if let Some(config) = video.in_band_config {
                while let Some(earlier) = audio.next_if(|&a| a < config) {
                    emit(earlier, false, &units);
                }
                let mut sources = self.init_units.clone();
                sources.extend_from_slice(&units);
                emit(config, true, &sources);
            }
            while let Some(earlier) = audio.next_if(|&a| a < video.sequence) {
                emit(earlier, false, &units);
            }
            emit(video.sequence, video.keyframe, &units);
        }
        for seq in audio {
            emit(seq, false, &units);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    use media_core::StreamMetadata;
    use mp4_adapter::live::FragmentMode;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    #[derive(Default)]
    struct CollectTap(Vec<TapEvent>);

    impl WireTap for CollectTap {
        const ENABLED: bool = true;
        fn on_event(&mut self, _now: Instant, event: TapEvent) {
            self.0.push(event);
        }
    }

    fn build_avcc() -> AvcDecoderConfigurationRecord {
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap()
    }

    fn video_frame(is_key: bool, ts_ns: u64, layer_id: Option<&str>) -> MediaFrame {
        let nal =
            NalUnit::decode_exact(Bytes::from_static(if is_key { IDR } else { NON_IDR })).unwrap();
        let mut info = VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        );
        info.layer_id = layer_id.map(str::to_owned);
        MediaFrame::Video {
            frame_info: info,
            payload: VideoFrameUnit::H264 {
                nal_units: vec![nal],
            },
        }
    }

    #[test]
    fn av2_config_with_multi_frame_header_traces_both_the_init_and_its_sample() {
        use codec_av2::{
            assembly::Av2TemporalAssembler,
            obu::{Av2Obu, Av2ObuHeader, Av2ObuType},
        };
        use mp4_adapter::errors::Mp4AdapterError;

        let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
        let seq = Av2Obu::decode_exact(&ivf[46..68]).unwrap();
        let mfh = Av2Obu::try_new(
            Av2ObuHeader::new(Av2ObuType::MultiFrameHeader),
            Bytes::from_static(&[0xee, 0xe7, 0xe5, 0xe2]),
        )
        .unwrap();
        let key = Av2Obu::try_new(
            Av2ObuHeader::new(Av2ObuType::ClosedLoopKey),
            Bytes::from_static(&[0xa3, 0x04, 0x1f, 0, 0, 0, 0xb0]),
        )
        .unwrap();
        let mut source = Av2TemporalAssembler::default();
        source.install_external_parameters(46, &[seq, mfh]).unwrap();
        let unit = source.assemble_external_unit(100, vec![key]).unwrap();
        let config = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
            layer_id: None,
        };
        let mut mux = CmafIngestMuxEngine::new(Fmp4StreamMuxConfig {
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let now = Instant::now();
        let mut tap = CollectTap::default();
        mux.push_frame(&config, now, &mut tap).unwrap();
        assert!(mux.pending_init_frames.is_empty());
        assert_eq!(mux.pending_video_config, Some(0));
        mux.push_frame(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV2,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Av2 {
                    unit: Box::new(unit),
                },
            },
            now,
            &mut tap,
        )
        .unwrap();
        mux.flush(now, &mut tap).unwrap();
        let sources: Vec<_> = tap
            .0
            .iter()
            .filter_map(|event| match event {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq, units, ..
                }) => Some((*frame_seq, units.as_slice())),
                _ => None,
            })
            .collect();
        assert!(matches!(sources.as_slice(), [(0, config), (1, sample)]
            if config.len() == 4 && &config[2..] == *sample));
        assert!(mux.pending_video_config.is_none());

        let count = tap.0.len();
        let gray = include_bytes!("../../../codec/av2/tests/data/gray.obu");
        let VideoFrameUnit::Av2 { unit } =
            codec_common::video::reader::parse_to_nal_units(gray, VideoCodecCommon::AV2, None)
                .unwrap()
        else {
            panic!()
        };
        let changed = MediaFrame::VideoConfig {
            timestamp_nano: 40_000_000,
            config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
            layer_id: None,
        };
        assert!(matches!(
            mux.push_frame(&changed, now, &mut tap),
            Err(crate::errors::CmafClientError::Mp4Adapter(
                Mp4AdapterError::VideoConfigurationChanged
            ))
        ));
        assert_eq!(tap.0.len(), count);
        assert_eq!(mux.frames_published(), 1);
    }

    #[test]
    fn only_the_last_configuration_of_each_track_is_attached_to_init() {
        use codec_common::video::Vp8VideoConfig;
        let mut mux = CmafIngestMuxEngine::new(Fmp4StreamMuxConfig {
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let now = Instant::now();
        let mut tap = CollectTap::default();
        for i in 0..4096 {
            let config = MediaFrame::VideoConfig {
                timestamp_nano: 0,
                layer_id: None,
                config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                    width: Some(320 + 2 * (i % 2)),
                    height: Some(180),
                    ..Default::default()
                })),
            };
            mux.push_frame(&config, now, &mut tap).unwrap();
        }
        assert_eq!(mux.pending_init_frames.len(), 1);
        mux.push_frame(
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                layer_id: None,
                config: Box::new(VideoConfig::from(build_avcc())),
            },
            now,
            &mut tap,
        )
        .unwrap();
        mux.push_frame(&video_frame(true, 0, None), now, &mut tap)
            .unwrap();
        mux.flush(now, &mut tap).unwrap();
        let seqs: Vec<_> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) => Some(*frame_seq),
                _ => None,
            })
            .collect();
        assert_eq!(seqs, vec![4096, 4097]);
    }

    #[test]
    fn mp3_is_rejected_before_cmaf_upload_or_tap_output() {
        use codec_common::audio::{AudioConfig, Mp3Config, MpegVersion};
        use mp4_adapter::errors::Mp4AdapterError;

        let config = AudioConfig::Mp3(Mp3Config::try_new(MpegVersion::Mpeg1, 48000, 2).unwrap());
        let mut mux = CmafIngestMuxEngine::new(Fmp4StreamMuxConfig {
            expect_audio: true,
            expect_video: false,
            ..Default::default()
        })
        .unwrap();
        let mut tap = CollectTap::default();
        let result = mux.push_frame(
            &MediaFrame::audio_config(0, config).unwrap(),
            Instant::now(),
            &mut tap,
        );
        assert!(matches!(
            result,
            Err(crate::errors::CmafClientError::Mp4Adapter(
                Mp4AdapterError::UnsupportedCodec(_)
            ))
        ));
        assert!(tap.0.is_empty());
        assert_eq!(mux.frames_published(), 0);
    }

    #[test]
    fn an_early_audio_sample_is_attributed_to_the_chunk_that_contains_it() {
        use codec_common::audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        };
        let mut mux = CmafIngestMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();
        let now = Instant::now();
        let mut tap = CollectTap::default();
        let audio = AudioConfig::Opus(OpusConfig::default());
        for frame in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                layer_id: None,
                config: Box::new(VideoConfig::from(build_avcc())),
            },
            MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: audio.audio_format().unwrap(),
                config: Box::new(audio),
            },
            MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    50_000_000,
                ),
                payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
            },
            video_frame(true, 0, None),
            video_frame(false, 40_000_000, None),
        ] {
            mux.push_frame(&frame, now, &mut tap).unwrap();
        }
        let lineages = |tap: &CollectTap| {
            tap.0
                .iter()
                .filter_map(|e| match e {
                    TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) => Some(*frame_seq),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(lineages(&tap), vec![0, 1, 3]);
        mux.flush(now, &mut tap).unwrap();
        assert_eq!(lineages(&tap), vec![0, 1, 3, 2, 4]);
    }

    #[test]
    fn mux_engine_emits_tx_boxes_and_frame_lineage() {
        let avcc = build_avcc();
        let mut mux = CmafIngestMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut tap = CollectTap::default();
        let now = Instant::now();
        mux.push_frame(
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            },
            now,
            &mut tap,
        )
        .unwrap();
        assert!(
            mux.push_frame(&video_frame(true, 0, None), now, &mut tap)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            mux.next_deadline(),
            Some(now + std::time::Duration::from_millis(200))
        );
        let out = mux.flush(now, &mut tap).unwrap().unwrap();
        assert_eq!(mux.next_deadline(), None);

        let tx_boxes: Vec<(TapUnitId, [u8; 4], Bytes)> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::IsobmffBox { box_type, .. },
                    payload,
                } => Some((*id, *box_type, payload.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(tx_boxes.len(), 4);
        // Zero-copy slice check when single chunk emitted:
        // (out combined 2 chunks `[ftyp,moov]` + `[moof,mdat]`, while single-chunk flush shares backing)
        assert_eq!(
            tx_boxes.iter().map(|(_, _, b)| b.len()).sum::<usize>(),
            out.len()
        );
        let lineages: usize = tap
            .0
            .iter()
            .filter(|e| matches!(e, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
            .count();
        assert_eq!(lineages, 2);
    }

    #[test]
    fn every_keyframe_lineage_has_no_off_by_one_and_zero_copy_slices_single_chunk() {
        let avcc = build_avcc();
        let mut mux = CmafIngestMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            fragment_mode: FragmentMode::EveryKeyframe,
            ..Default::default()
        })
        .unwrap();
        let mut tap = CollectTap::default();
        let now = Instant::now();

        // seq 0: VideoConfig
        mux.push_frame(
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            },
            now,
            &mut tap,
        )
        .unwrap();
        // seq 1: GOP 1 KeyFrame (ts=0) -> buffered
        assert!(
            mux.push_frame(&video_frame(true, 0, None), now, &mut tap)
                .unwrap()
                .is_none()
        );
        // seq 2: GOP 1 Delta (ts=33ms) -> buffered
        assert!(
            mux.push_frame(&video_frame(false, 33_333_333, None), now, &mut tap)
                .unwrap()
                .is_none()
        );
        // seq 3: GOP 2 KeyFrame (ts=66ms) -> flushes init + GOP 1 BEFORE buffering seq 3!
        assert!(
            mux.push_frame(&video_frame(true, 66_666_667, None), now, &mut tap)
                .unwrap()
                .is_some()
        );
        // Flush GOP 2 (single chunk -> zero-copy Bytes slice!)
        let gop2_bytes = mux.flush(now, &mut tap).unwrap().unwrap();

        let boxes: std::collections::HashMap<TapUnitId, ([u8; 4], Bytes)> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::TransportUnit {
                    id,
                    kind: TapTransportKind::IsobmffBox { box_type, .. },
                    payload,
                    ..
                } => Some((*id, (*box_type, payload.clone()))),
                _ => None,
            })
            .collect();
        // Verify GOP 2's moof box shares the exact zero-copy Bytes buffer as `gop2_bytes`:
        let last_moof = tap
            .0
            .iter()
            .rev()
            .find_map(|e| match e {
                TapEvent::TransportUnit {
                    kind:
                        TapTransportKind::IsobmffBox {
                            box_type: [b'm', b'o', b'o', b'f'],
                            ..
                        },
                    payload,
                    ..
                } => Some(payload),
                _ => None,
            })
            .unwrap();
        assert_eq!(last_moof.as_ptr(), gop2_bytes.as_ptr());

        let lineages: Vec<(u64, bool, Vec<TapUnitId>)> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    is_keyframe,
                    units,
                    ..
                }) => Some((*frame_seq, *is_keyframe, units.to_vec())),
                _ => None,
            })
            .collect();
        assert_eq!(lineages.len(), 4);
        // seq 0 -> [ftyp, moov]
        assert_eq!(lineages[0].0, 0);
        assert!(lineages[0].1);
        assert_eq!(
            lineages[0]
                .2
                .iter()
                .map(|id| boxes[id].0)
                .collect::<Vec<_>>(),
            vec![*b"ftyp", *b"moov"]
        );
        // seq 1 (GOP 1 IDR) & seq 2 (GOP 1 P-frame) -> SAME GOP 1 [moof, mdat]
        assert_eq!((lineages[1].0, lineages[1].1), (1, true));
        assert_eq!((lineages[2].0, lineages[2].1), (2, false));
        assert_eq!(lineages[1].2, lineages[2].2);
        // seq 3 (GOP 2 IDR) -> DISTINCT GOP 2 [moof, mdat], NOT merged with GOP 1!
        assert_eq!((lineages[3].0, lineages[3].1), (3, true));
        assert_ne!(lineages[3].2, lineages[1].2);
        assert_eq!(
            lineages[3]
                .2
                .iter()
                .map(|id| boxes[id].0)
                .collect::<Vec<_>>(),
            vec![*b"moof", *b"mdat"]
        );
    }

    #[test]
    fn ignored_pre_config_metadata_duplicate_configs_and_layers_do_not_leak_or_skew_lineage() {
        let avcc = build_avcc();
        let mut mux = CmafIngestMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut tap = CollectTap::default();
        let now = Instant::now();

        // Pre-config video frames & Metadata must be ignored completely.
        for ts in [0, 10_000_000] {
            assert!(
                mux.push_frame(&video_frame(true, ts, None), now, &mut tap)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(mux.frames_published(), 0);
        assert!(mux.pending_init_frames.is_empty());
        assert!(mux.pending_video.is_empty() && mux.pending_audio.is_empty());

        // Accepted VideoConfig (layer "h")
        let vcfg = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: Some("h".to_owned()),
        };
        mux.push_frame(&vcfg, now, &mut tap).unwrap();
        assert_eq!(mux.pending_init_frames.len(), 1);

        // The initial keyframe awaits lookahead or the explicit flush.
        assert!(
            mux.push_frame(&video_frame(true, 20_000_000, Some("h")), now, &mut tap)
                .unwrap()
                .is_none()
        );
        assert!(mux.flush(now, &mut tap).unwrap().is_some());
        assert_eq!(mux.frames_published(), 1);
        assert!(mux.pending_init_frames.is_empty());
        assert!(mux.pending_video.is_empty() && mux.pending_audio.is_empty());

        // Periodic Metadata, duplicate VideoConfig, and unselected simulcast layer "l" frames:
        for _ in 0..50 {
            mux.push_frame(
                &MediaFrame::Metadata {
                    timestamp_nano: 30_000_000,
                    metadata: Box::new(StreamMetadata::default()),
                },
                now,
                &mut tap,
            )
            .unwrap();
            mux.push_frame(&vcfg, now, &mut tap).unwrap();
            mux.push_frame(&video_frame(false, 40_000_000, Some("l")), now, &mut tap)
                .unwrap();
        }
        assert_eq!(mux.frames_published(), 1);
        assert!(mux.pending_init_frames.is_empty());
        assert!(mux.pending_video.is_empty() && mux.pending_audio.is_empty());

        // Next valid frame on layer "h" gets frame_seq == 2 (after seq 0 VideoConfig & seq 1 IDR).
        assert!(
            mux.push_frame(&video_frame(false, 50_000_000, Some("h")), now, &mut tap)
                .unwrap()
                .is_none()
        );
        assert!(mux.flush(now, &mut tap).unwrap().is_some());
        assert_eq!(mux.frames_published(), 2);
        let seqs: Vec<u64> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) => Some(*frame_seq),
                _ => None,
            })
            .collect();
        assert_eq!(seqs, vec![0, 1, 2]);
    }
}
