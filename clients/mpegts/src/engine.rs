//! Zero-cost `WireTap`-instrumented MPEG-TS streaming demux engine.

use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapDir, TapEvent, TapMpegTsPackets, TapSequencer, TapTransportKind, WireTap},
};
use mpegts_adapter::{
    DemuxTraceEvent, MpegTsDemuxConfig, MpegTsStreamDemuxEngine, MpegTsStreamInfo,
};

use crate::errors::MpegTsClientResult;

/// Each boundary runs through the same frame and packet lineage projection.
pub(crate) enum DemuxInput<B> {
    Data(B),
    Discontinuity,
    SegmentEnd,
    Eof,
}

/// Streaming MPEG-TS demux engine emitting `TapTransportKind::MpegTsPacket` and `FrameLineage`.
pub struct MpegTsTapDemuxEngine {
    demux: MpegTsStreamDemuxEngine,
    sequencer: TapSequencer,
    pkt_units: TapMpegTsPackets,
    packets_received: u64,
    frames_emitted: u64,
    bytes_received: u64,
    raw_inband: Vec<bool>,
    raw_after_discontinuity: Vec<bool>,
}

impl MpegTsTapDemuxEngine {
    pub fn new(config: MpegTsDemuxConfig) -> Self {
        Self {
            demux: MpegTsStreamDemuxEngine::new(config),
            sequencer: TapSequencer::new(),
            pkt_units: TapMpegTsPackets::default(),
            packets_received: 0,
            frames_emitted: 0,
            bytes_received: 0,
            raw_inband: Vec::with_capacity(16),
            raw_after_discontinuity: Vec::with_capacity(16),
        }
    }

    pub fn stream_info(&self) -> Option<&MpegTsStreamInfo> {
        self.demux.stream_info()
    }

    pub fn packets_received(&self) -> u64 {
        self.packets_received
    }

    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    pub fn cc_discontinuities(&self) -> u64 {
        self.demux.cc_discontinuities()
    }

    pub fn take_video_discontinuity(&mut self) -> bool {
        self.demux.take_video_discontinuity()
    }

    pub fn last_batch_inband(&self) -> &[bool] {
        &self.raw_inband
    }

    /// Per-frame video recovery markers. Audio PID gaps remain visible in the tap.
    pub fn last_batch_after_discontinuity(&self) -> &[bool] {
        &self.raw_after_discontinuity
    }

    pub fn pair_timelines(&mut self, other: &mut Self) {
        self.demux.pair_timelines(&mut other.demux);
    }

    pub fn align_timeline_with(&mut self, other: &Self) {
        self.demux.align_timeline_with(&other.demux);
    }

    pub fn reset_timeline(&mut self) {
        self.demux.reset_timeline();
        self.pkt_units.discard_in_flight();
    }

    pub fn push_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        let mut seq = std::mem::take(&mut self.sequencer);
        let res = self.push_bytes_with_sequencer(chunk, now, &mut seq, tap, out);
        self.sequencer = seq;
        res
    }

    pub fn push_bytes_with_sequencer<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        self.advance(DemuxInput::Data(chunk), now, sequencer, tap, out)
    }

    pub fn finish_segment_with_sequencer<T: WireTap>(
        &mut self,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        self.advance(DemuxInput::<&[u8]>::SegmentEnd, now, sequencer, tap, out)
    }

    pub fn finish_eof_with_sequencer<T: WireTap>(
        &mut self,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        self.advance(DemuxInput::<&[u8]>::Eof, now, sequencer, tap, out)
    }

    pub(crate) fn advance<T: WireTap>(
        &mut self,
        input: DemuxInput<impl AsRef<[u8]>>,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        if self.bytes_received == 0 {
            sequencer.bind(tap);
        }
        self.raw_inband.clear();
        self.raw_after_discontinuity.clear();
        self.demux.set_parameter_tracing(T::ENABLED);
        let record = |ev: DemuxTraceEvent<'_>| {
            record_trace_event(
                ev,
                now,
                sequencer,
                tap,
                &mut self.pkt_units,
                &mut self.packets_received,
                &mut self.frames_emitted,
                &mut self.raw_inband,
                &mut self.raw_after_discontinuity,
                out,
            );
        };
        match input {
            DemuxInput::Data(chunk) => {
                let bytes = chunk.as_ref();
                self.bytes_received += bytes.len() as u64;
                self.demux.push_bytes_traced(bytes, record)?;
            }
            DemuxInput::Discontinuity => {
                self.demux.notify_discontinuity_traced(record)?;
                self.pkt_units.discard_in_flight();
            }
            DemuxInput::SegmentEnd => self.demux.finish_segment_traced(record)?,
            DemuxInput::Eof => {
                self.demux.finish_eof_traced(record)?;
                self.pkt_units.clear();
            }
        }
        if T::ENABLED {
            self.pkt_units.trim(&self.demux);
        }
        Ok(())
    }

    /// Finish a stream fed by `push_bytes`, preserving the same sequence
    /// for the final pictures and their transport evidence.
    pub fn finish_eof<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        let mut seq = std::mem::take(&mut self.sequencer);
        let result = self.finish_eof_with_sequencer(now, &mut seq, tap, out);
        self.sequencer = seq;
        result
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_trace_event<T: WireTap>(
    ev: DemuxTraceEvent<'_>,
    now: Instant,
    sequencer: &mut TapSequencer,
    tap: &mut T,
    pkt_units: &mut TapMpegTsPackets,
    packets_received: &mut u64,
    frames_emitted: &mut u64,
    raw_inband: &mut Vec<bool>,
    raw_after_discontinuity: &mut Vec<bool>,
    out: &mut Vec<SequencedMediaFrame>,
) {
    match ev {
        DemuxTraceEvent::Packet(dp) => {
            *packets_received += 1;
            if T::ENABLED {
                let unit_id = sequencer.next_unit_id();
                pkt_units.insert(dp.packet_seq, unit_id);
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: unit_id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::MpegTsPacket {
                            pid: dp.packet.pid.get(),
                            continuity_counter: dp.packet.continuity_counter,
                            payload_unit_start: dp.packet.payload_unit_start_indicator,
                            has_adaptation: dp.packet.adaptation_field.is_some(),
                            has_payload: dp.packet.adaptation_field_control.has_payload(),
                            discontinuity: dp.discontinuity,
                            stream_offset: dp.stream_offset,
                        },
                        payload: dp.raw.clone(),
                    },
                );
            }
        }
        DemuxTraceEvent::VideoPes(pes) => {
            if T::ENABLED {
                pkt_units.video_pes(pes);
            }
        }
        DemuxTraceEvent::Psi(_) => {}
        DemuxTraceEvent::Frame(df) => {
            let mut df = *df;
            let frame_seq = sequencer.next_frame_seq();
            *frames_emitted += 1;
            raw_inband.push(df.is_inband_config);
            raw_after_discontinuity.push(df.after_discontinuity && df.frame.is_video());
            if T::ENABLED {
                tap.on_event(now, TapEvent::Qos(pkt_units.lineage(frame_seq, &mut df)));
            }
            out.push(SequencedMediaFrame {
                frame_seq,
                received_at: now,
                frame: df.frame,
            });
        }
    }
}
