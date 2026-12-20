//! Sans-I/O HTTP-fMP4 demux engine wrapping `mp4_adapter::live` with zero-cost `WireTap`.

use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        TapBoxPosition, TapDir, TapEvent, TapQosEvent, TapSampleSource, TapSequencer,
        TapTransportKind, TapUnitId, WireTap,
    },
};
use media_core::MediaFrame;
use mp4_adapter::{
    demux::Mp4FileInfo,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
};
use mp4_formats::fourcc::FourCC;
use smallvec::SmallVec;

use crate::errors::HttpFmp4ClientResult;

struct FrameBatch {
    units: SmallVec<[TapUnitId; 4]>,
    init: Option<TapUnitId>,
    count: usize,
}

/// Incremental Sans-I/O HTTP-fMP4 demux engine with ISO BMFF box [`WireTap`] instrumentation.
pub struct HttpFmp4DemuxEngine {
    demux: Fmp4StreamDemuxEngine,
    sequencer: TapSequencer,
    stream_unit: Option<TapUnitId>,
    init_unit: Option<TapUnitId>,
    pending_moof_unit: Option<TapUnitId>,
    sources: Vec<Option<media_core::sample::SampleSource>>,
    saw_pending_moof: bool,
    boxes_received: u64,
    init_boxes_received: u64,
    fragments_received: u64,
    media_samples_received: u64,
    frames_emitted: u64,
    bytes_received: u64,
    raw_frames: Vec<MediaFrame>,
    raw_in_mdat: Vec<bool>,
}

impl HttpFmp4DemuxEngine {
    pub fn new(config: Fmp4StreamDemuxConfig) -> Self {
        Self::from_demux(Fmp4StreamDemuxEngine::new(config))
    }

    /// Validate every initialization segment against the CMAF profile used by HLS and DASH.
    pub fn new_cmaf(config: Fmp4StreamDemuxConfig) -> Self {
        Self::from_demux(Fmp4StreamDemuxEngine::new_cmaf(config))
    }

    fn from_demux(demux: Fmp4StreamDemuxEngine) -> Self {
        Self {
            demux,
            sequencer: TapSequencer::new(),
            stream_unit: None,
            init_unit: None,
            pending_moof_unit: None,
            sources: Vec::new(),
            saw_pending_moof: false,
            boxes_received: 0,
            init_boxes_received: 0,
            fragments_received: 0,
            media_samples_received: 0,
            frames_emitted: 0,
            bytes_received: 0,
            raw_frames: Vec::with_capacity(16),
            raw_in_mdat: Vec::with_capacity(16),
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.demux.file_info()
    }

    #[inline]
    pub(crate) fn last_batch_in_mdat(&self) -> &[bool] {
        &self.raw_in_mdat
    }

    #[inline]
    pub fn has_committed_timeline(&self) -> bool {
        self.demux.has_committed_timeline()
    }

    /// Reset the presentation clock across an explicit Period or discontinuity boundary.
    pub fn reset_timeline(&mut self) {
        self.demux.reset_timeline();
    }

    /// Both initialization segments belong to one presentation. Before either
    /// demuxer starts a media fragment, recompute the maximum declared preroll.
    pub fn pair_timelines(&mut self, audio: &mut Self) {
        self.demux.pair_timelines(&mut audio.demux);
    }

    /// A pending rendition may read the active clock without modifying it.
    pub fn align_timeline_with(&mut self, active: &Self) {
        self.demux.align_timeline_with(&active.demux);
    }

    #[inline]
    pub fn boxes_received(&self) -> u64 {
        self.boxes_received
    }

    #[inline]
    pub fn init_boxes_received(&self) -> u64 {
        self.init_boxes_received
    }

    #[inline]
    pub fn fragments_received(&self) -> u64 {
        self.fragments_received
    }

    #[inline]
    pub fn media_samples_received(&self) -> u64 {
        self.media_samples_received
    }

    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    /// Commit a probed track in a session that uses a shared, external tap
    /// sequencer. Decoder state belongs to the candidate, totals to the session.
    pub fn adopt(&mut self, candidate: Self) {
        self.demux = candidate.demux;
        self.stream_unit = candidate.stream_unit;
        self.init_unit = candidate.init_unit;
        self.pending_moof_unit = candidate.pending_moof_unit;
        self.saw_pending_moof = candidate.saw_pending_moof;
        self.boxes_received += candidate.boxes_received;
        self.init_boxes_received += candidate.init_boxes_received;
        self.fragments_received += candidate.fragments_received;
        self.media_samples_received += candidate.media_samples_received;
        self.frames_emitted += candidate.frames_emitted;
        self.bytes_received += candidate.bytes_received;
    }

    /// Returns `true` when no partial ISO BMFF box bytes remain buffered and no `moof` is awaiting its `mdat`.
    #[inline]
    pub fn is_at_box_boundary(&self) -> bool {
        self.demux.is_at_box_boundary()
    }

    pub fn push_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        let mut seq = std::mem::take(&mut self.sequencer);
        let res = self.push_bytes_with_sequencer(chunk, now, &mut seq, None, tap, out);
        self.sequencer = seq;
        res
    }

    /// Demux `chunk` using a caller-owned [`TapSequencer`] (used by multi-track HLS/DASH sessions
    /// so separate video and audio demuxers share one monotonic `TapUnitId` / `frame_seq` space).
    pub(crate) fn push_bytes_with_sequencer<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        sequencer: &mut TapSequencer,
        discontinuity_sequence: Option<u64>,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        self.raw_frames.clear();
        self.raw_in_mdat.clear();
        if chunk.is_empty() {
            return Ok(());
        }
        self.bytes_received += chunk.len() as u64;

        let boxes_received = &mut self.boxes_received;
        let init_boxes_received = &mut self.init_boxes_received;
        let fragments_received = &mut self.fragments_received;
        let saw_pending_moof = &mut self.saw_pending_moof;
        let pending_moof_unit = &mut self.pending_moof_unit;
        let init_unit = &mut self.init_unit;
        let stream_unit = &mut self.stream_unit;
        let mut offset = self.demux.bytes_consumed();
        let raw_in_mdat = &mut self.raw_in_mdat;
        let mut frame_batches: SmallVec<[FrameBatch; 8]> = SmallVec::new();
        self.sources.clear();
        let demux_res = self.demux.push_bytes_with_sources(
            chunk,
            &mut self.raw_frames,
            T::ENABLED.then_some(&mut self.sources),
            |fourcc, raw_box, box_frames| {
                *boxes_received += 1;
                if !box_frames.is_empty() {
                    raw_in_mdat
                        .resize(raw_in_mdat.len() + box_frames.len(), fourcc == FourCC::MDAT);
                }
                if fourcc == FourCC::MOOV {
                    *init_boxes_received += 1;
                    *saw_pending_moof = false;
                } else if fourcc == FourCC::MOOF {
                    *saw_pending_moof = true;
                } else if fourcc == FourCC::MDAT && *saw_pending_moof {
                    *saw_pending_moof = false;
                    *fragments_received += 1;
                }
                if !T::ENABLED {
                    return;
                }
                let id = sequencer.next_unit_id();
                let position = TapBoxPosition {
                    stream: *stream_unit.get_or_insert(id),
                    init: if fourcc == FourCC::MOOV {
                        Some(id)
                    } else {
                        *init_unit
                    },
                    discontinuity_sequence,
                    offset,
                };
                offset = offset.saturating_add(raw_box.len() as u64);
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::IsobmffBox {
                            box_type: *fourcc.as_bytes(),
                            position: Some(position),
                        },
                        payload: raw_box.clone(),
                    },
                );
                if fourcc == FourCC::MOOV {
                    *init_unit = Some(id);
                    *pending_moof_unit = None;
                } else if fourcc == FourCC::MOOF {
                    *pending_moof_unit = Some(id);
                }
                let mut units = SmallVec::new();
                if fourcc == FourCC::MDAT {
                    units.extend(pending_moof_unit.take());
                }
                if !box_frames.is_empty() {
                    units.push(id);
                    frame_batches.push(FrameBatch {
                        units,
                        init: *init_unit,
                        count: box_frames.len(),
                    });
                }
            },
        );

        for frame in &self.raw_frames {
            if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
                self.media_samples_received += 1;
            }
        }
        let mut drained = self.raw_frames.drain(..);
        if T::ENABLED {
            debug_assert_eq!(self.sources.len(), drained.len());
            let mut sources = self.sources.drain(..);
            for FrameBatch { units, init, count } in frame_batches {
                for _ in 0..count {
                    let Some(mut frame) = drained.next() else {
                        break;
                    };
                    frame.set_ingested_at(now);
                    let frame_seq = sequencer.next_frame_seq();
                    self.frames_emitted += 1;
                    let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                    tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::FrameLineage {
                            frame_seq,
                            source: sources.next().flatten().zip(init).map(|(sample, init)| {
                                TapSampleSource {
                                    init,
                                    sample,
                                    discontinuity_sequence,
                                }
                            }),
                            units: units.clone(),
                            missing_fragments: 0,
                            is_keyframe,
                        }),
                    );
                    out.push(SequencedMediaFrame {
                        frame_seq,
                        received_at: now,
                        frame,
                    });
                }
            }
        }
        for mut frame in drained {
            frame.set_ingested_at(now);
            let frame_seq = sequencer.next_frame_seq();
            self.frames_emitted += 1;
            out.push(SequencedMediaFrame {
                frame_seq,
                received_at: now,
                frame,
            });
        }
        demux_res?;
        Ok(())
    }

    pub fn finish_eof(&self) -> HttpFmp4ClientResult<()> {
        self.demux.finish_eof()?;
        Ok(())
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
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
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
    fn mp3_requires_an_actual_sample_and_its_lineage_includes_the_declaration() {
        use crate::segmented::SegmentPurpose;
        use codec_common::audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo};
        use media_core::sample::SamplePayload;
        use mp4_adapter::errors::Mp4AdapterError;

        let mut silence = vec![0; 480];
        silence[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x00]);
        let payload = Bytes::from(silence);
        let codec = AudioCodecCommon::MP3;
        let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
        let format = config.audio_format().unwrap();
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_audio: true,
            expect_video: false,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame(&MediaFrame::audio_config(0, config.clone()).unwrap())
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
        let chunks = mux.flush_traced().unwrap();
        let [init, fragment] = chunks.as_slice() else {
            panic!("expected init and fragment")
        };
        let mut out = Vec::new();
        let mut tap = CollectTap::default();
        let now = Instant::now();
        let mut strict = SegmentPurpose::CmafPlayback.demux(Default::default());
        let err = strict
            .push_bytes(&init.bytes, now, &mut tap, &mut out)
            .unwrap_err();
        assert!(matches!(
            err,
            crate::errors::HttpFmp4ClientError::Mp4Adapter(Mp4AdapterError::UnsupportedCodec(_))
        ));
        assert!(out.is_empty() && strict.file_info().is_none());

        let mut engine = SegmentPurpose::RecordingInspection.demux(Default::default());
        let mut tap = CollectTap::default();
        engine
            .push_bytes(&init.bytes, now, &mut tap, &mut out)
            .unwrap();
        assert!(!out.iter().any(|frame| frame.frame.is_audio()));
        let moov = tap
            .0
            .iter()
            .find_map(|event| match event {
                TapEvent::TransportUnit {
                    id,
                    kind:
                        TapTransportKind::IsobmffBox {
                            box_type: [b'm', b'o', b'o', b'v'],
                            ..
                        },
                    ..
                } => Some(*id),
                _ => None,
            })
            .unwrap();
        out.clear();
        for part in fragment.bytes.chunks(7) {
            engine.push_bytes(part, now, &mut tap, &mut out).unwrap();
        }
        engine.finish_eof().unwrap();
        let mut audio = out.iter().filter(|frame| frame.frame.is_audio());
        assert!(
            matches!(&audio.next().unwrap().frame, MediaFrame::AudioConfig { config: c, .. } if c.same_decoder_config(&config))
        );
        assert!(
            matches!(&audio.next().unwrap().frame, MediaFrame::Audio { payload: p, .. } if p == &payload)
        );
        assert!(audio.next().is_none());
        let sources: Vec<_> = tap
            .0
            .iter()
            .filter_map(|event| match event {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: Some(origin),
                    ..
                }) => {
                    assert_eq!(origin.init, moov);
                    Some(origin.sample.payload)
                }
                _ => None,
            })
            .collect();
        assert!(
            matches!(sources.as_slice(), [SamplePayload::InBand, SamplePayload::Data { clock, .. }] if clock.duration == 1152)
        );
        let info = engine.file_info().unwrap();
        assert_eq!(info.audio_codec, Some(codec));
        assert_eq!((info.sample_rate, info.channels), (Some(48_000), Some(2)));
    }

    #[test]
    fn traced_demux_records_exact_moov_and_moof_mdat_frame_lineage() {
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut wire = Vec::new();
        for f in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr],
                },
            },
        ] {
            if let Some(chunk) = mux.push_frame(&f).unwrap() {
                wire.extend_from_slice(&chunk);
            }
        }
        if let Some(tail) = mux.flush().unwrap() {
            wire.extend_from_slice(&tail);
        }

        let mut engine = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut tap = CollectTap::default();
        let mut out = Vec::new();
        let now = Instant::now();
        for piece in wire.chunks(7) {
            engine.push_bytes(piece, now, &mut tap, &mut out).unwrap();
        }
        engine.finish_eof().unwrap();

        let mut offset = 0;
        let mut stream = None;
        let mut init = None;
        let unit_kinds: std::collections::HashMap<TapUnitId, [u8; 4]> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::TransportUnit {
                    id,
                    kind: TapTransportKind::IsobmffBox { box_type, position },
                    payload,
                    ..
                } => {
                    let position = position.expect("a demuxed box has a logical position");
                    if box_type == b"moov" {
                        init = Some(*id);
                    }
                    assert_eq!(position.stream, *stream.get_or_insert(*id));
                    assert_eq!(position.init, init);
                    assert_eq!(position.offset, offset);
                    offset += payload.len() as u64;
                    Some((*id, *box_type))
                }
                _ => None,
            })
            .collect();
        assert_eq!(offset, wire.len() as u64);
        let lineages: Vec<Vec<[u8; 4]>> = tap
            .0
            .iter()
            .filter_map(|e| match e {
                TapEvent::Qos(TapQosEvent::FrameLineage { units, .. }) => {
                    Some(units.iter().map(|id| unit_kinds[id]).collect())
                }
                _ => None,
            })
            .collect();
        assert_eq!(lineages.len(), out.len());
        let raw = |unit| {
            tap.0
                .iter()
                .find_map(|e| match e {
                    TapEvent::TransportUnit { id, payload, .. } if *id == unit => Some(payload),
                    _ => None,
                })
                .unwrap()
        };
        let mut records = 0;
        let mut samples = 0;
        for event in &tap.0 {
            if let TapEvent::Qos(TapQosEvent::FrameLineage {
                source: Some(origin),
                units,
                ..
            }) = event
            {
                use media_core::sample::SamplePayload;
                assert_eq!(unit_kinds[&origin.init], *b"moov");
                assert_eq!(origin.sample.description_index, 1);
                assert_eq!(origin.sample.generation, 0);
                match origin.sample.payload {
                    SamplePayload::Description(span) => {
                        let start = span.offset as usize;
                        assert_eq!(&raw(origin.init)[start - 4..start], b"avcC");
                        records += 1;
                    }
                    SamplePayload::Data { span, clock } => {
                        let start = span.offset as usize;
                        let payload = raw(*units.last().unwrap());
                        assert_eq!(&payload[start + 4..start + span.size as usize], IDR);
                        assert_eq!(clock.dts, 0);
                        samples += 1;
                    }
                    _ => panic!("unexpected in-band update"),
                }
            }
        }
        assert_eq!((records, samples), (1, 1));
        assert!(lineages.iter().any(|u| u.as_slice() == [*b"moov"]));
        assert!(
            lineages
                .iter()
                .any(|u| u.as_slice() == [*b"moof", *b"mdat"])
        );
    }
}
