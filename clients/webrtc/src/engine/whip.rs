//! WHIP packetization, per-layer timestamp continuity and negotiated RTP extensions.
use std::time::{Instant, SystemTime};

use client_utils::tap::{TapEvent, TapQosEvent, TapUnitId, WireTap};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_core::MediaFrame;
use rtp_formats::{
    header::{
        RtpHeaderExtension, RtpHeaderExtensionEntry, encode_abs_send_time, encode_transport_wide_cc,
    },
    packet::RtpTrivialPacket,
};
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;

use super::{
    WebRtcClientEngine,
    tracks::{ClientMedia, Publisher, VideoLayer},
};
use crate::errors::WebRtcClientResult;

impl VideoLayer {
    fn packetize(&mut self, mut frame: MediaFrame) -> WebRtcClientResult<Vec<RtpTrivialPacket>> {
        let mut ts_ms = frame.get_presentation_timestamp_ms();
        if let Some(prev) = self.last_ts_ms
            && ts_ms <= prev
        {
            ts_ms = prev + 1;
            frame.set_presentation_timestamp_ns(ts_ms * 1_000_000);
        }
        self.last_ts_ms = Some(ts_ms);
        Ok(self.egress.packetize_frame(frame)?)
    }
}

impl Publisher {
    pub(super) fn rid(&self, ssrc: u32) -> Option<&str> {
        self.layers
            .iter()
            .find(|layer| layer.egress.ssrc() == ssrc)
            .and_then(|layer| layer.rid.as_deref())
    }

    fn cache_config(&mut self, frame: MediaFrame) {
        let target = frame.video_layer();
        for layer in &mut self.layers {
            if target.is_none() || layer.rid.as_deref() == target {
                let _ = layer.egress.cache_config(frame.clone());
            }
        }
    }

    fn select_layer(&mut self, rid: Option<&str>) -> Option<&mut VideoLayer> {
        let idx = rid
            .and_then(|rid| {
                self.layers
                    .iter()
                    .position(|layer| layer.rid.as_deref() == Some(rid))
            })
            .unwrap_or(0);
        self.layers.get_mut(idx)
    }
}

impl<T: WireTap> WebRtcClientEngine<T> {
    /// Packetize, apply negotiated headers and queue an outbound WHIP frame.
    pub fn push_media_frame(&mut self, now: Instant, frame: MediaFrame) -> WebRtcClientResult<()> {
        let ClientMedia::Publish(tx) = &mut self.media else {
            return Ok(());
        };
        // Prime packetizers even before DTLS completes without advancing sequence numbers.
        if matches!(frame, MediaFrame::VideoConfig { .. }) {
            tx.cache_config(frame);
            return Ok(());
        }
        if !self.transport.can_send_media() {
            return Ok(());
        }

        let is_keyframe = frame.is_video_key_frame();
        let (packets, rid) = match &frame {
            MediaFrame::Video { frame_info, .. } => {
                if let Some(ref v) = self.negotiated.video
                    && frame_info.codec_id != VideoCodecCommon::from(v.codec)
                {
                    return Ok(());
                }
                let Some(layer) = tx.select_layer(frame.video_layer()) else {
                    return Ok(());
                };
                (layer.packetize(frame)?, layer.rid.clone())
            }
            MediaFrame::Audio { frame_info, .. }
                if frame_info.codec_id == AudioCodecCommon::OPUS =>
            {
                let Some(audio) = &mut tx.audio else {
                    return Ok(());
                };
                (audio.packetize_frame(frame)?, None)
            }
            _ => return Ok(()),
        };
        let wall_now = self.clock_anchor.wall_at(now);
        let mut units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
        for mut packet in packets {
            self.attach_rtp_header_extensions(&mut packet, wall_now, rid.as_deref(), false);
            if let Some(id) = self.send_rtp_packet(now, &packet, true, false)? {
                units.push(id);
            }
        }
        if T::ENABLED && !units.is_empty() {
            let frame_seq = self.tap_seq.next_frame_seq();
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units,
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
        }
        Ok(())
    }

    pub(super) fn attach_rtp_header_extensions(
        &mut self,
        pkt: &mut RtpTrivialPacket,
        wall_now: SystemTime,
        rid: Option<&str>,
        is_rtx: bool,
    ) {
        if self.negotiated.extmap.is_empty() {
            return;
        }
        let ClientMedia::Publish(tx) = &mut self.media else {
            return;
        };
        let mut entries = Vec::with_capacity(4);
        if let Some(mid_id) = self.negotiated.extmap.mid {
            let is_video_ssrc = tx
                .layers
                .iter()
                .any(|l| l.egress.ssrc() == pkt.header.ssrc || l.rtx_ssrc == Some(pkt.header.ssrc));
            let mid = if is_video_ssrc {
                self.negotiated.video.as_ref().map(|v| v.mid.as_str())
            } else {
                self.negotiated
                    .audio
                    .as_ref()
                    .filter(|a| a.ssrc == pkt.header.ssrc)
                    .map(|a| a.mid.as_str())
            };
            if let Some(mid_str) = mid
                && !mid_str.is_empty()
            {
                entries.push(RtpHeaderExtensionEntry {
                    id: mid_id,
                    payload: Bytes::copy_from_slice(mid_str.as_bytes()),
                });
            }
        }
        if let Some(ast_id) = self.negotiated.extmap.abs_send_time {
            entries.push(RtpHeaderExtensionEntry {
                id: ast_id,
                payload: Bytes::copy_from_slice(&encode_abs_send_time(wall_now)),
            });
        }
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc {
            let seq = tx.twcc_seq;
            tx.twcc_seq = seq.wrapping_add(1);
            entries.push(RtpHeaderExtensionEntry {
                id: twcc_id,
                payload: Bytes::copy_from_slice(&encode_transport_wide_cc(seq)),
            });
        }
        if let Some(rid_str) = rid
            && !rid_str.is_empty()
        {
            let ext_id = if is_rtx {
                self.negotiated.extmap.repaired_rtp_stream_id
            } else {
                self.negotiated.extmap.rtp_stream_id
            };
            if let Some(id) = ext_id {
                entries.push(RtpHeaderExtensionEntry {
                    id,
                    payload: Bytes::copy_from_slice(rid_str.as_bytes()),
                });
            }
        }
        if !entries.is_empty()
            && let Ok(ext) = RtpHeaderExtension::from_entries(&entries)
        {
            pkt.header.set_extension(ext);
        }
    }
}
