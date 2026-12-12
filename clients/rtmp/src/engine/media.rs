//! FLV framing, codec state and media-frame lineage.
use std::time::Instant;

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapEvent, TapQosEvent, WireTap},
};
use flv_formats::tag::flv_tag_header::FLVTagType;
use media_core::MediaFrame;
use rtmp_formats::{
    chunk::{
        ChunkBasicHeader, ChunkMessage, ChunkMessageCommonHeader, RtmpChunkMessageBody,
        consts::{MAX_TIMESTAMP, csid},
    },
    message::{RtmpMessageType, RtmpUserMessageBody},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireEncode;

use super::{ChunkUnits, RtmpClientEngine, RtmpClientEvent, RtmpClientPhase};
use crate::errors::{RtmpClientError, RtmpClientResult};

impl RtmpClientEngine {
    /// Encode and queue an outbound [`MediaFrame`] while in `Publishing` phase.
    pub fn push_media_frame<T: WireTap>(
        &mut self,
        now: Instant,
        frame: &MediaFrame,
        tap: &mut T,
    ) -> RtmpClientResult<u64> {
        let RtmpClientPhase::Publishing { stream_id } = self.phase else {
            return Err(RtmpClientError::Protocol(format!(
                "cannot publish media frame in phase {:?}",
                self.phase
            )));
        };

        if let MediaFrame::VideoConfig { config, .. } = frame {
            self.publish_nalu_length_size = config.nalu_length_size();
        }
        let emit_mod_ex = self.config.enable_enhanced_rtmp && self.config.emit_mod_ex;
        let tag = flv_adapter::media_frame_to_flv_tag_with_options(
            frame,
            self.publish_nalu_length_size.unwrap_or(4),
            emit_mod_ex,
        )?;
        let payload = tag.body_with_filter.encode_to_bytes()?;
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
                    frame_seq,
                    units: tx_units,
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
        }
        self.frames_published += 1;
        self.flush_writer_to_out_buf(now);
        Ok(frame_seq)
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
                for tag in flv_adapter::aggregate_tags(timestamp, payload) {
                    let (kind, timestamp, body) = tag?;
                    self.handle_inbound_media_tag(now, kind, timestamp, body, units, tap)?;
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        self.handle_inbound_media_tag(now, kind, timestamp, payload, units, tap)
    }

    fn handle_inbound_media_tag<T: WireTap>(
        &mut self,
        now: Instant,
        tag_type: FLVTagType,
        timestamp_ms: u32,
        payload: Bytes,
        assembled_units: &ChunkUnits,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        if !matches!(
            self.phase,
            RtmpClientPhase::WaitingPlayStart { .. } | RtmpClientPhase::Playing { .. }
        ) {
            return Ok(());
        }

        let frames = self
            .flv_demux_state
            .demux_body(tag_type, timestamp_ms, payload)?;
        for mut frame in frames {
            frame.set_ingested_at(now);
            let frame_seq = self.sequencer.next_frame_seq();
            self.frames_received += 1;
            if T::ENABLED {
                let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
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
