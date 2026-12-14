//! Sans-I/O CMAF HTTP ingest mux engine wrapping [`Fmp4StreamMuxEngine`] with [`WireTap`].

use std::time::Instant;

use client_utils::tap::{TapDir, TapEvent, TapSequencer, TapTransportKind, WireTap};
use media_core::MediaFrame;
use mp4_adapter::{
    live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine},
    mux::Mp4MuxStats,
};
use mp4_formats::header::BoxHeader;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};

use crate::errors::CmafClientResult;

/// Sans-I/O CMAF HTTP ingest mux engine wrapping [`Fmp4StreamMuxEngine`] with [`WireTap`].
pub struct CmafIngestMuxEngine {
    mux: Fmp4StreamMuxEngine,
    sequencer: TapSequencer,
    frames_published: u64,
}

impl CmafIngestMuxEngine {
    pub fn new(config: Fmp4StreamMuxConfig) -> CmafClientResult<Self> {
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
    ) -> CmafClientResult<Option<Bytes>> {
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
    ) -> CmafClientResult<Option<Bytes>> {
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
