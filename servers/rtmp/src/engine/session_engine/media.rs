//! Stream-local FLV decoding and viewer-specific output filtering.
use std::time::Instant;

use flv_adapter::{RtmpTag, errors::FlvAdapterError};
use flv_formats::tag::{FLVTag, flv_tag_header::FLVTagType};
use rtmp_formats::{chunk::ChunkMessageCommonHeader, message::RtmpUserMessageBody};
use stream_center::gop::MediaFrame;
use tokio_util::bytes::Bytes;
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{RtmpServerError, RtmpServerResult};

use super::{RtmpEngineEvent, RtmpEnginePhase, RtmpSessionEngine};

impl RtmpSessionEngine {
    /// Encode an egress `MediaFrame` into RTMP chunks in `out_buf` if permitted by the viewer's
    /// active `Playing` state (`receive_audio`, `receive_video`, `paused`).
    ///
    /// Headers for the selected tracks still pass through while muted or paused.
    /// The caller owns this frame, so projecting metadata never mutates the replay cache.
    pub fn push_egress_frame(
        &mut self,
        now: Instant,
        frame: &mut MediaFrame,
    ) -> RtmpServerResult<bool> {
        let RtmpEnginePhase::Playing(play) = &mut self.phase else {
            return Ok(false);
        };

        let tracks = play.playback.tracks();
        if !play
            .fallback
            .accepts(
                &play.playback,
                frame,
                self.flv_options.unsupported_video(frame),
                now,
            )
            .map_err(RtmpServerError::UnsupportedPlaybackVideo)?
        {
            return Ok(false);
        }
        let message_stream_id = play.message_stream_id;
        match frame {
            MediaFrame::Metadata { metadata, .. } => {
                self.flv_options
                    .prune_metadata(metadata, tracks.audio(), tracks.video());
            }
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
        let chunks = bytes.div_ceil(self.flow_control.out_chunk_size.effective());
        let required = bytes.saturating_add(chunks.saturating_mul(18));
        if required > MAX_OUTPUT.saturating_sub(self.pending_outbound_len()) {
            return Err(RtmpServerError::OutputLimit {
                required_bytes: required,
                pending_bytes: self.pending_outbound_len(),
                limit_bytes: MAX_OUTPUT,
            });
        }
        let muxed = self.flv_mux.mux_rtmp(frame, self.flv_options);
        let variant = match muxed {
            Err(FlvAdapterError::UnsupportedAudioCodec(_)) => {
                RtmpServerError::UnsupportedPlaybackAudio
            }
            _ => RtmpServerError::FlvMux,
        };
        let tag = muxed.ctx(variant, |error| {
            frame!(
                "rtmp.mux",
                stream_id = message_stream_id,
                dts_ns = frame.get_decode_timestamp_ns(),
                payload_bytes = frame.payload_bytes_len()
            )
            .with_reason(error.diagnostic())
        })?;
        let Some(tag) = tag else { return Ok(false) };
        self.write_flv_tag(tag)?;
        self.flush_writer_to_out_buf(now);
        Ok(true)
    }

    fn write_flv_tag(&mut self, tag: FLVTag) -> RtmpServerResult<()> {
        let payload_bytes =
            tag.body_with_filter
                .encode_to_bytes()
                .ctx(RtmpServerError::EncodeFlvTag, |error| {
                    frame!(
                        "rtmp.encode_tag",
                        tag_type = u8::from(tag.tag_header.tag_type),
                        timestamp_ms = tag.tag_header.timestamp
                    )
                    .with_reason(error.diagnostic())
                })?;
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
            if let Some(count) = self.premature_media.record() {
                tracing::warn!(operation = "rtmp.ingress", code = "rtmp.not_publishing",
                    type_id = header.message_type_id, phase = ?self.phase, count,
                    "Dropping media outside the publishing phase");
            }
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
        let mut frames = Vec::new();
        self.demux_tag_into(
            header,
            RtmpTag::new(kind, header.timestamp, payload),
            None,
            &mut frames,
        )?;
        Ok(frames)
    }

    fn demux_tag_into(
        &mut self,
        header: &ChunkMessageCommonHeader,
        tag: RtmpTag,
        index: Option<usize>,
        frames: &mut Vec<MediaFrame>,
    ) -> RtmpServerResult<()> {
        let (kind, timestamp_ms, payload_bytes) = (tag.kind, tag.timestamp_ms, tag.payload.len());
        let decoded =
            self.ingress_demux
                .demux_tag(tag)
                .ctx(RtmpServerError::FlvDemux, |error| {
                    let mut context = frame!(
                        "rtmp.demux",
                        stream_id = header.message_stream_id,
                        tag_type = u8::from(kind),
                        timestamp_ms,
                        payload_bytes
                    );
                    if let Some(index) = index {
                        context = context
                            .field("index", index)
                            .field("aggregate_timestamp_ms", header.timestamp)
                            .field("prefix_frames", frames.len());
                    }
                    context.with_reason(error.diagnostic())
                })?;
        frames.extend(decoded);
        Ok(())
    }

    fn parse_aggregate_frame(
        &mut self,
        header: &ChunkMessageCommonHeader,
        payload: Bytes,
    ) -> RtmpServerResult<Vec<MediaFrame>> {
        let mut frames = Vec::new();
        let result = self
            .ingress_demux
            .aggregate_tags(header.timestamp, payload)
            .enumerate()
            .try_for_each(|(index, tag)| {
                let tag = tag.ctx(RtmpServerError::Aggregate, |error| {
                    frame!(
                        "rtmp.aggregate",
                        stream_id = header.message_stream_id,
                        index,
                        timestamp_ms = header.timestamp,
                        prefix_frames = frames.len()
                    )
                    .with_reason(error.diagnostic())
                })?;
                self.demux_tag_into(header, tag, Some(index), &mut frames)
            });
        if let Err(error) = result {
            if frames.is_empty() {
                return Err(error);
            }
            self.pending_aggregate_error = Some(Box::new(error));
        }
        Ok(frames)
    }
}
