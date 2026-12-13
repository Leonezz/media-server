//! Sans-I/O HTTP-fMP4 / CMAF engines wrapping `mp4_adapter::live` with zero-cost `WireTap`.

use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId, WireTap},
};
use media_core::MediaFrame;
use mp4_adapter::{
    demux::Mp4FileInfo,
    live::{
        Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine,
    },
    mux::Mp4MuxStats,
};
use mp4_formats::header::BoxHeader;
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};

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

/// Sans-I/O CMAF HTTP ingest mux engine wrapping [`Fmp4StreamMuxEngine`] with [`WireTap`].
pub struct CmafIngestMuxEngine {
    mux: Fmp4StreamMuxEngine,
    sequencer: TapSequencer,
    frames_published: u64,
}

impl CmafIngestMuxEngine {
    pub fn new(config: Fmp4StreamMuxConfig) -> HttpFmp4ClientResult<Self> {
        Ok(Self {
            mux: Fmp4StreamMuxEngine::new(config)?,
            sequencer: TapSequencer::new(),
            frames_published: 0,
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
    ) -> HttpFmp4ClientResult<Option<Bytes>> {
        if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
            self.frames_published += 1;
        }
        let chunk = self.mux.push_frame(frame)?;
        if let Some(ref bytes) = chunk {
            emit_tx_boxes(bytes, now, &mut self.sequencer, tap);
        }
        Ok(chunk)
    }

    pub fn flush<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> HttpFmp4ClientResult<Option<Bytes>> {
        let chunk = self.mux.flush()?;
        if let Some(ref bytes) = chunk {
            emit_tx_boxes(bytes, now, &mut self.sequencer, tap);
        }
        Ok(chunk)
    }
}

fn emit_tx_boxes<T: WireTap>(
    chunk: &[u8],
    now: Instant,
    sequencer: &mut TapSequencer,
    tap: &mut T,
) {
    if !T::ENABLED {
        return;
    }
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
        pos += total_sz;
    }
}
