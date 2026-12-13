//! Stream-local FLV decoding and viewer-specific output filtering.
use std::time::Instant;

use flv_formats::tag::{FLVTag, flv_tag_header::FLVTagType};
use rtmp_formats::{chunk::ChunkMessageCommonHeader, message::RtmpUserMessageBody};
use stream_center::gop::MediaFrame;
use tokio_util::bytes::Bytes;
use wire_codec::WireEncode;

use crate::errors::RtmpServerResult;

use super::{RtmpEngineEvent, RtmpEnginePhase, RtmpSessionEngine};

impl RtmpSessionEngine {
    /// Encode an egress `MediaFrame` into RTMP chunks in `out_buf` if permitted by the viewer's
    /// active `Playing` state (`receive_audio`, `receive_video`, `paused`).
    ///
    /// Sequence headers (`VideoConfig`, `AudioConfig`) and `Metadata` always pass through even
    /// while muted/paused so decoder configuration stays synchronized on unpause/unmute.
    pub fn push_egress_frame(
        &mut self,
        now: Instant,
        frame: &MediaFrame,
    ) -> RtmpServerResult<bool> {
        let RtmpEnginePhase::Playing(play) = &self.phase else {
            return Ok(false);
        };

        match frame {
            MediaFrame::Video { .. } if play.paused || !play.receive_video => {
                return Ok(false);
            }
            MediaFrame::Audio { .. } if play.paused || !play.receive_audio => {
                return Ok(false);
            }
            _ => {}
        }

        const MAX_OUTPUT: usize = 16 * 1024 * 1024;
        // Bound a single item including FLV header and worst-case RTMP continuation headers.
        let bytes = frame.payload_bytes_len().saturating_add(1024);
        let chunks = bytes.div_ceil((self.flow_control.out_chunk_size as usize).max(1));
        let required = bytes.saturating_add(chunks.saturating_mul(18));
        if required > MAX_OUTPUT.saturating_sub(self.pending_outbound_len()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "RTMP output budget exceeded",
            )
            .into());
        }
        let tag = self.flv_mux.mux(frame, true)?;
        self.write_flv_tag(tag)?;
        self.flush_writer_to_out_buf(now);
        Ok(true)
    }

    fn write_flv_tag(&mut self, tag: FLVTag) -> RtmpServerResult<()> {
        let payload_bytes = tag.body_with_filter.encode_to_bytes()?;
        match tag.tag_header.tag_type {
            FLVTagType::Audio => {
                self.chunk_writer
                    .write_audio(payload_bytes, tag.tag_header.timestamp)?;
            }
            FLVTagType::Video => {
                self.chunk_writer
                    .write_video(payload_bytes, tag.tag_header.timestamp)?;
            }
            FLVTagType::Script => {
                self.chunk_writer
                    .write_meta(payload_bytes, tag.tag_header.timestamp)?;
            }
        }
        Ok(())
    }

    pub(super) fn handle_ingress_media(
        &mut self,
        header: &ChunkMessageCommonHeader,
        body: RtmpUserMessageBody,
    ) -> RtmpServerResult<()> {
        if !matches!(self.phase, RtmpEnginePhase::Publishing) {
            tracing::warn!(
                "ignoring inbound rtmp media message (type_id={}) outside Publishing phase ({:?})",
                header.message_type_id,
                self.phase
            );
            return Ok(());
        }

        let frames = self.demux_rtmp_media(header, body)?;
        if !frames.is_empty() {
            self.events
                .push_back(RtmpEngineEvent::IngressMediaFrames(frames));
        }
        Ok(())
    }

    pub(super) fn demux_rtmp_media(
        &mut self,
        header: &ChunkMessageCommonHeader,
        frame: RtmpUserMessageBody,
    ) -> RtmpServerResult<Vec<MediaFrame>> {
        let (kind, payload) = match frame {
            RtmpUserMessageBody::Audio { payload } => (FLVTagType::Audio, payload),
            RtmpUserMessageBody::Video { payload } => (FLVTagType::Video, payload),
            RtmpUserMessageBody::MetaData { payload } => (FLVTagType::Script, payload),
            RtmpUserMessageBody::Aggregate { payload } => {
                return self.parse_aggregate_frame(header, payload);
            }
            _ => return Ok(Vec::new()),
        };
        Ok(self
            .ingress_demux
            .demux_body(kind, header.timestamp, payload)?
            .into_vec())
    }

    pub fn parse_aggregate_frame(
        &mut self,
        header: &ChunkMessageCommonHeader,
        payload: Bytes,
    ) -> RtmpServerResult<Vec<MediaFrame>> {
        let mut result = Vec::new();
        for tag in flv_adapter::aggregate_tags(header.timestamp, payload) {
            let (kind, timestamp, body) = tag?;
            result.extend(self.ingress_demux.demux_body(kind, timestamp, body)?);
        }
        Ok(result)
    }
}
