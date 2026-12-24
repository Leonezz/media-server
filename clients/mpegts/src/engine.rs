//! Zero-cost `WireTap`-instrumented MPEG-TS streaming demux engine.

use std::{collections::HashMap, time::Instant};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId, WireTap},
};
use mpegts_adapter::{
    DemuxTraceEvent, MpegTsDemuxConfig, MpegTsStreamDemuxEngine, MpegTsStreamInfo,
};
use mpegts_formats::TS_PACKET_LEN;
use smallvec::SmallVec;
use tokio_util::bytes::BytesMut;
use wire_codec::{ByteWriter, WireEncode};

use crate::errors::MpegTsClientResult;

/// Streaming MPEG-TS demux engine emitting `TapTransportKind::MpegTsPacket` and `FrameLineage`.
pub struct MpegTsTapDemuxEngine {
    demux: MpegTsStreamDemuxEngine,
    sequencer: TapSequencer,
    pkt_units: HashMap<u64, TapUnitId>,
    packets_received: u64,
    frames_emitted: u64,
    bytes_received: u64,
    raw_inband: Vec<bool>,
}

impl MpegTsTapDemuxEngine {
    pub fn new(config: MpegTsDemuxConfig) -> Self {
        Self {
            demux: MpegTsStreamDemuxEngine::new(config),
            sequencer: TapSequencer::new(),
            pkt_units: HashMap::new(),
            packets_received: 0,
            frames_emitted: 0,
            bytes_received: 0,
            raw_inband: Vec::with_capacity(16),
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

    pub fn has_pending_discontinuity(&mut self) -> bool {
        self.demux.has_pending_discontinuity()
    }

    pub fn notify_discontinuity(&mut self) {
        self.demux.notify_discontinuity();
    }

    pub fn last_batch_inband(&self) -> &[bool] {
        &self.raw_inband
    }

    pub fn pair_timelines(&mut self, other: &mut Self) {
        self.demux.pair_timelines(&mut other.demux);
    }

    pub fn align_timeline_with(&mut self, other: &Self) {
        self.demux.align_timeline_with(&other.demux);
    }

    pub fn reset_timeline(&mut self) {
        self.demux.reset_timeline();
        self.pkt_units.clear();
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
        self.bytes_received += chunk.len() as u64;
        self.raw_inband.clear();
        let pkt_units = &mut self.pkt_units;
        let packets_received = &mut self.packets_received;
        let frames_emitted = &mut self.frames_emitted;
        let raw_inband = &mut self.raw_inband;

        self.demux.push_bytes_traced(chunk, |ev| match ev {
            DemuxTraceEvent::Packet(dp) => {
                *packets_received += 1;
                if T::ENABLED {
                    let unit_id = sequencer.next_unit_id();
                    pkt_units.insert(dp.packet_seq, unit_id);
                    let mut encoded = BytesMut::with_capacity(TS_PACKET_LEN);
                    if dp.packet.encode(&mut ByteWriter::new(&mut encoded)).is_ok() {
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
                                },
                                payload: tokio_util::bytes::Bytes::copy_from_slice(&encoded),
                            },
                        );
                    }
                }
            }
            DemuxTraceEvent::Psi(_) => {}
            DemuxTraceEvent::Frame(df) => {
                let df = *df;
                let frame_seq = sequencer.next_frame_seq();
                *frames_emitted += 1;
                raw_inband.push(df.is_inband_config);
                if T::ENABLED {
                    let units: SmallVec<[TapUnitId; 4]> = df
                        .packet_seqs
                        .iter()
                        .filter_map(|seq| pkt_units.get(seq).copied())
                        .collect();
                    tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::FrameLineage {
                            frame_seq,
                            units,
                            missing_fragments: u16::from(df.after_discontinuity),
                            source: None,
                            is_keyframe: df.frame.is_video_key_frame()
                                || df.frame.is_sequence_header(),
                        }),
                    );
                }
                out.push(SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame: df.frame,
                });
            }
        })?;
        // Bound `pkt_units` in long live streams while keeping recent packet IDs for in-flight PES.
        if pkt_units.len() > 16_384 {
            let cutoff = self.packets_received.saturating_sub(8_192);
            pkt_units.retain(|&seq, _| seq >= cutoff);
        }
        Ok(())
    }

    pub fn finish_segment_with_sequencer<T: WireTap>(
        &mut self,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        let pkt_units = &self.pkt_units;
        let frames_emitted = &mut self.frames_emitted;
        let raw_inband = &mut self.raw_inband;
        raw_inband.clear();
        self.demux.finish_segment_traced(|ev| {
            let DemuxTraceEvent::Frame(df) = ev else {
                return;
            };
            let frame_seq = sequencer.next_frame_seq();
            *frames_emitted += 1;
            raw_inband.push(df.is_inband_config);
            if T::ENABLED {
                let units: SmallVec<[TapUnitId; 4]> = df
                    .packet_seqs
                    .iter()
                    .filter_map(|seq| pkt_units.get(seq).copied())
                    .collect();
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
                        missing_fragments: u16::from(df.after_discontinuity),
                        source: None,
                        is_keyframe: df.frame.is_video_key_frame() || df.frame.is_sequence_header(),
                    }),
                );
            }
            out.push(SequencedMediaFrame {
                frame_seq,
                received_at: now,
                frame: df.frame,
            });
        })?;
        Ok(())
    }

    pub fn finish_eof_with_sequencer<T: WireTap>(
        &mut self,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> MpegTsClientResult<()> {
        let pkt_units = &self.pkt_units;
        let frames_emitted = &mut self.frames_emitted;
        let raw_inband = &mut self.raw_inband;
        raw_inband.clear();
        self.demux.finish_eof_traced(|ev| {
            let DemuxTraceEvent::Frame(df) = ev else {
                return;
            };
            let frame_seq = sequencer.next_frame_seq();
            *frames_emitted += 1;
            raw_inband.push(df.is_inband_config);
            if T::ENABLED {
                let units: SmallVec<[TapUnitId; 4]> = df
                    .packet_seqs
                    .iter()
                    .filter_map(|seq| pkt_units.get(seq).copied())
                    .collect();
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
                        missing_fragments: u16::from(df.after_discontinuity),
                        source: None,
                        is_keyframe: df.frame.is_video_key_frame() || df.frame.is_sequence_header(),
                    }),
                );
            }
            out.push(SequencedMediaFrame {
                frame_seq,
                received_at: now,
                frame: df.frame,
            });
        })?;
        Ok(())
    }

    pub fn finish_eof(&mut self) -> MpegTsClientResult<()> {
        let mut sink = Vec::new();
        self.demux.finish_eof(&mut sink)?;
        Ok(())
    }
}
