//! Sans-I/O CMAF HTTP ingest mux engine wrapping [`Fmp4StreamMuxEngine`] with [`WireTap`].

use std::time::Instant;

use client_utils::tap::{
    TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId, WireTap,
};
use media_core::MediaFrame;
use mp4_adapter::{
    live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine},
    mux::Mp4MuxStats,
};
use mp4_formats::{fourcc::FourCC, header::BoxHeader};
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};

use crate::errors::CmafClientResult;

/// Sans-I/O CMAF HTTP ingest mux engine wrapping [`Fmp4StreamMuxEngine`] with [`WireTap`].
pub struct CmafIngestMuxEngine {
    mux: Fmp4StreamMuxEngine,
    sequencer: TapSequencer,
    frames_published: u64,
    pending_init_frames: Vec<(u64, bool)>,
    pending_media_frames: Vec<(u64, bool)>,
}

impl CmafIngestMuxEngine {
    pub fn new(config: Fmp4StreamMuxConfig) -> CmafClientResult<Self> {
        Ok(Self {
            mux: Fmp4StreamMuxEngine::new(config)?,
            sequencer: TapSequencer::new(),
            frames_published: 0,
            pending_init_frames: Vec::new(),
            pending_media_frames: Vec::new(),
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
        if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
            self.frames_published += 1;
        }
        if T::ENABLED {
            let seq = self.sequencer.next_frame_seq();
            let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
            if frame.is_sequence_header() || matches!(frame, MediaFrame::Metadata { .. }) {
                self.pending_init_frames.push((seq, is_keyframe));
            } else {
                self.pending_media_frames.push((seq, is_keyframe));
            }
        }
        let chunk = self.mux.push_frame(frame)?;
        if let Some(ref bytes) = chunk {
            emit_tx_boxes(
                bytes,
                now,
                &mut self.sequencer,
                &mut self.pending_init_frames,
                &mut self.pending_media_frames,
                tap,
            );
        }
        Ok(chunk)
    }

    pub fn flush<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> CmafClientResult<Option<Bytes>> {
        let chunk = self.mux.flush()?;
        if let Some(ref bytes) = chunk {
            emit_tx_boxes(
                bytes,
                now,
                &mut self.sequencer,
                &mut self.pending_init_frames,
                &mut self.pending_media_frames,
                tap,
            );
        }
        Ok(chunk)
    }
}

fn emit_tx_boxes<T: WireTap>(
    chunk: &[u8],
    now: Instant,
    sequencer: &mut TapSequencer,
    pending_init_frames: &mut Vec<(u64, bool)>,
    pending_media_frames: &mut Vec<(u64, bool)>,
    tap: &mut T,
) {
    if !T::ENABLED {
        return;
    }
    let mut init_units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
    let mut frag_units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
    let mut pos = 0usize;
    while pos + 8 <= chunk.len() {
        let mut reader = ByteReader::from_slice(&chunk[pos..]);
        let Ok(hdr) = BoxHeader::decode(&mut reader) else {
            break;
        };
        let Some(payload_sz) = hdr.payload_size else {
            break;
        };
        let Ok(total_sz) = usize::try_from(hdr.header_size + payload_sz) else {
            break;
        };
        if pos + total_sz > chunk.len() {
            break;
        }
        let id = sequencer.next_unit_id();
        tap.on_event(
            now,
            TapEvent::TransportUnit {
                id,
                direction: TapDir::Tx,
                kind: TapTransportKind::IsobmffBox {
                    box_type: *hdr.box_type.as_bytes(),
                },
                payload: Bytes::copy_from_slice(&chunk[pos..pos + total_sz]),
            },
        );
        if hdr.box_type == FourCC::FTYP || hdr.box_type == FourCC::MOOV {
            init_units.push(id);
        } else if hdr.box_type == FourCC::STYP
            || hdr.box_type == FourCC::MOOF
            || hdr.box_type == FourCC::MDAT
        {
            frag_units.push(id);
        }
        pos += total_sz;
    }

    if !init_units.is_empty() {
        for (frame_seq, is_keyframe) in pending_init_frames.drain(..) {
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units: init_units.clone(),
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
        }
    }
    if !frag_units.is_empty() {
        for (frame_seq, is_keyframe) in pending_media_frames.drain(..) {
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units: frag_units.clone(),
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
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
    fn mux_engine_emits_tx_boxes_and_frame_lineage() {
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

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
        mux.push_frame(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr],
                },
            },
            now,
            &mut tap,
        )
        .unwrap();
        mux.flush(now, &mut tap).unwrap();

        let tx_boxes: usize = tap
            .0
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    TapEvent::TransportUnit {
                        direction: TapDir::Tx,
                        ..
                    }
                )
            })
            .count();
        let lineages: usize = tap
            .0
            .iter()
            .filter(|e| matches!(e, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
            .count();
        assert!(tx_boxes >= 4);
        assert_eq!(lineages, 2);
    }
}
