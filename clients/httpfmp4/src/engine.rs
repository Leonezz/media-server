//! Sans-I/O HTTP-fMP4 demux engine wrapping `mp4_adapter::live` with zero-cost `WireTap`.

use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId, WireTap},
};
use media_core::MediaFrame;
use mp4_adapter::{
    demux::Mp4FileInfo,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
};
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;

use crate::errors::HttpFmp4ClientResult;

/// Incremental Sans-I/O HTTP-fMP4 demux engine with ISO BMFF box [`WireTap`] instrumentation.
pub struct HttpFmp4DemuxEngine {
    demux: Fmp4StreamDemuxEngine,
    sequencer: TapSequencer,
    boxes_received: u64,
    frames_emitted: u64,
    bytes_received: u64,
    raw_frames: Vec<MediaFrame>,
}

impl HttpFmp4DemuxEngine {
    pub fn new(config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            demux: Fmp4StreamDemuxEngine::new(config),
            sequencer: TapSequencer::new(),
            boxes_received: 0,
            frames_emitted: 0,
            bytes_received: 0,
            raw_frames: Vec::with_capacity(16),
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.demux.file_info()
    }

    #[inline]
    pub fn boxes_received(&self) -> u64 {
        self.boxes_received
    }

    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    pub fn push_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.bytes_received += chunk.len() as u64;
        self.raw_frames.clear();

        let sequencer = &mut self.sequencer;
        let boxes_received = &mut self.boxes_received;
        let mut last_unit: Option<TapUnitId> = None;
        self.demux
            .push_bytes_with_boxes(chunk, &mut self.raw_frames, |fourcc, raw_box| {
                *boxes_received += 1;
                if T::ENABLED {
                    let id = sequencer.next_unit_id();
                    last_unit = Some(id);
                    tap.on_event(
                        now,
                        TapEvent::TransportUnit {
                            id,
                            direction: TapDir::Rx,
                            kind: TapTransportKind::IsobmffBox {
                                box_type: *fourcc.as_bytes(),
                            },
                            payload: Bytes::copy_from_slice(raw_box),
                        },
                    );
                }
            })?;

        for mut frame in self.raw_frames.drain(..) {
            frame.set_ingested_at(now);
            let frame_seq = self.sequencer.next_frame_seq();
            self.frames_emitted += 1;
            if T::ENABLED {
                let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                let mut units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
                if let Some(id) = last_unit {
                    units.push(id);
                }
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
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
        Ok(())
    }

    pub fn finish_eof(&self) -> HttpFmp4ClientResult<()> {
        self.demux.finish_eof()?;
        Ok(())
    }
}
