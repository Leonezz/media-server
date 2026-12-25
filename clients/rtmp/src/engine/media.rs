//! FLV framing, codec state and media-frame lineage.
use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapEvent, TapQosEvent, WireTap},
};
use flv_adapter::RtmpTag;
use flv_formats::tag::flv_tag_header::FLVTagType;
use media_core::MediaFrame;
use rtmp_formats::{
    chunk::{
        ChunkBasicHeader, ChunkMessage, ChunkMessageCommonHeader, RtmpChunkMessageBody,
        consts::{MAX_TIMESTAMP, csid},
    },
    message::{RtmpMessageType, RtmpUserMessageBody},
};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{ChunkUnits, RtmpClientEngine, RtmpClientEvent, RtmpClientPhase};
use crate::errors::{RtmpClientError, RtmpClientResult};

impl RtmpClientEngine {
    /// Encode and queue an outbound [`MediaFrame`] while in `Publishing` phase.
    pub fn push_media_frame<T: WireTap>(
        &mut self,
        now: Instant,
        frame: &MediaFrame,
        tap: &mut T,
    ) -> RtmpClientResult<Option<u64>> {
        let RtmpClientPhase::Publishing { stream_id } = self.phase else {
            return Err(RtmpClientError::Protocol(format!(
                "cannot publish media frame in phase {:?}",
                self.phase
            )));
        };

        let tag = self.flv_mux.mux_rtmp(frame, self.flv_options).ctx(
            RtmpClientError::FlvAdapter,
            |error| {
                frame!(
                    "rtmp.mux",
                    dts_ns = frame.get_decode_timestamp_ns(),
                    payload_bytes = frame.payload_bytes_len()
                )
                .with_reason(error.diagnostic())
            },
        )?;
        let Some(tag) = tag else { return Ok(None) };
        let payload =
            tag.body_with_filter
                .encode_to_bytes()
                .ctx(RtmpClientError::FlvFormat, |error| {
                    frame!(
                        "rtmp.encode_tag",
                        tag_type = u8::from(tag.tag_header.tag_type),
                        timestamp_ms = tag.tag_header.timestamp
                    )
                    .with_reason(error.diagnostic())
                })?;
        let ts = tag.tag_header.timestamp;

        let (chunk_csid, msg_type, body) = match tag.tag_header.tag_type {
            FLVTagType::Audio => (
                u32::from(csid::AUDIO),
                RtmpMessageType::Audio,
                RtmpUserMessageBody::Audio { payload },
            ),
            FLVTagType::Video => (
                u32::from(csid::VIDEO),
                RtmpMessageType::Video,
                RtmpUserMessageBody::Video { payload },
            ),
            FLVTagType::Script => (
                u32::from(csid::NET_CONNECTION_COMMAND2),
                RtmpMessageType::AMF0Data,
                RtmpUserMessageBody::MetaData { payload },
            ),
        };

        let chunk_msg = ChunkMessage {
            header: ChunkMessageCommonHeader {
                basic_header: ChunkBasicHeader::new(0, chunk_csid)?,
                timestamp: ts,
                message_length: 0,
                message_type_id: msg_type.into(),
                message_stream_id: stream_id,
                extended_timestamp_enabled: ts >= MAX_TIMESTAMP,
            },
            chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(body)),
        };

        let frame_seq = self.sequencer.next_frame_seq();

        let mut tx_units = ChunkUnits::new();
        self.write_message(now, chunk_msg, Some(&mut tx_units), tap)?;
        if T::ENABLED {
            let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: None,
                    frame_seq,
                    units: tx_units,
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
        }
        self.frames_published += 1;
        self.flush_writer_to_out_buf(now);
        Ok(Some(frame_seq))
    }

    pub(super) fn handle_inbound_media<T: WireTap>(
        &mut self,
        now: Instant,
        timestamp: u32,
        message: RtmpUserMessageBody,
        units: &ChunkUnits,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        let (kind, payload) = match message {
            RtmpUserMessageBody::Audio { payload } => (FLVTagType::Audio, payload),
            RtmpUserMessageBody::Video { payload } => (FLVTagType::Video, payload),
            RtmpUserMessageBody::MetaData { payload } => (FLVTagType::Script, payload),
            RtmpUserMessageBody::Aggregate { payload } => {
                for (index, tag) in self
                    .flv_demux_state
                    .aggregate_tags(timestamp, payload)
                    .enumerate()
                {
                    let tag = tag.ctx(RtmpClientError::FlvFormat, |error| {
                        frame!("rtmp.aggregate", index, timestamp_ms = timestamp)
                            .with_reason(error.diagnostic_or("rtmp.invalid_aggregate"))
                    })?;
                    self.handle_inbound_media_tag(now, tag, units, tap)?;
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        self.handle_inbound_media_tag(now, RtmpTag::new(kind, timestamp, payload), units, tap)
    }

    fn handle_inbound_media_tag<T: WireTap>(
        &mut self,
        now: Instant,
        tag: RtmpTag,
        assembled_units: &ChunkUnits,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        if !matches!(
            self.phase,
            RtmpClientPhase::WaitingPlayStart { .. } | RtmpClientPhase::Playing { .. }
        ) {
            return Ok(());
        }

        let (tag_type, timestamp_ms, payload_bytes) =
            (tag.kind, tag.timestamp_ms, tag.payload.len());
        let frames =
            self.flv_demux_state
                .demux_tag(tag)
                .ctx(RtmpClientError::FlvAdapter, |error| {
                    frame!(
                        "rtmp.demux",
                        tag_type = u8::from(tag_type),
                        timestamp_ms,
                        payload_bytes
                    )
                    .with_reason(error.diagnostic())
                })?;
        for mut frame in frames {
            frame.set_ingested_at(now);
            let frame_seq = self.sequencer.next_frame_seq();
            self.frames_received += 1;
            if T::ENABLED {
                let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        source: None,
                        frame_seq,
                        units: assembled_units.clone(),
                        missing_fragments: 0,
                        is_keyframe,
                    }),
                );
            }
            self.events
                .push_back(RtmpClientEvent::MediaFrame(SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame,
                }));
        }
        Ok(())
    }
}
