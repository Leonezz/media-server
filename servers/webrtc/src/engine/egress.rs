//! WHEP packetization, layer switching and per-packet header extensions.
use std::time::{Instant, SystemTime};

use codec_common::video::VideoCodecCommon;
use rtp_formats::{
    codec::{
        av1::RtpAv1Packetizer,
        h264::{
            packet::packetizer::RtpH264PacketPacketizer,
            paramters::packetization_mode::PacketizationMode,
        },
        hevc::RtpHevcPacketizer,
        opus::RtpOpusPacketizer,
        vp8::RtpVp8Packetizer,
        vp9::RtpVp9Packetizer,
    },
    header::{
        RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry, encode_abs_send_time,
        encode_transport_wide_cc,
    },
    packet::{
        RtpTrivialPacket,
        packetizer::{RtpPacketizerItem, RtpTrivialPacketPacketizer},
    },
    payload_types::RtpVideoCodec,
};
use server_utils::contracts::webrtc::WebRtcSelectLayerResponse;
use stream_center::{events::LayerSelectionResult, gop::MediaFrame};
use tokio_util::bytes::Bytes;

use super::WebRtcPeerEngine;
use crate::{
    errors::WebRtcServerResult,
    negotiate::{NegotiatedSession, SessionRole},
    obs::WebRtcSessionObs,
};

const WEBRTC_MTU: usize = 1200;
fn create_webrtc_video_packetizer(
    codec: RtpVideoCodec,
    ssrc: u32,
    payload_type: rtp_formats::header::PayloadType,
) -> Box<dyn RtpTrivialPacketPacketizer + Send + Sync> {
    match codec {
        RtpVideoCodec::H264 => {
            let mut pkt =
                RtpH264PacketPacketizer::new(WEBRTC_MTU, PacketizationMode::NonInterleaved, ssrc);
            let mut hdr = pkt.rtp_header().clone();
            hdr.set_payload_type(payload_type);
            pkt.set_rtp_header(hdr);
            Box::new(pkt)
        }
        RtpVideoCodec::H265 => Box::new(RtpHevcPacketizer::new(WEBRTC_MTU, ssrc, payload_type)),
        RtpVideoCodec::Av1 => Box::new(RtpAv1Packetizer::new(WEBRTC_MTU, ssrc, payload_type)),
        RtpVideoCodec::Vp8 => Box::new(RtpVp8Packetizer::new(WEBRTC_MTU, ssrc, payload_type)),
        RtpVideoCodec::Vp9 => Box::new(RtpVp9Packetizer::new(WEBRTC_MTU, ssrc, payload_type)),
    }
}

#[derive(Default)]
pub(super) struct WhepEgress {
    outbound_twcc_seq: u16,
    video_packetizer: Option<Box<dyn RtpTrivialPacketPacketizer + Send + Sync>>,
    audio_packetizer: Option<RtpOpusPacketizer>,
    available_layers: Vec<String>,
    active_layer: Option<String>,
    target_layer: Option<String>,
    layer_switches: u64,
    last_video_ts_ms: Option<u64>,
}

impl WhepEgress {
    pub(super) fn new(
        negotiated: &NegotiatedSession,
        initial_layers: (Vec<String>, Option<String>),
        obs: &WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        if negotiated.role != SessionRole::WhepPlay {
            return Ok(Self::default());
        }
        let mut egress = Self::default();
        if let Some(v) = &negotiated.video {
            egress.video_packetizer = Some(create_webrtc_video_packetizer(
                v.codec,
                v.ssrc,
                v.payload_type.try_into()?,
            ));
            (egress.available_layers, egress.target_layer) = initial_layers;
            if !egress.available_layers.is_empty() {
                egress.observe_layers(obs, false);
            }
        }
        if let Some(a) = &negotiated.audio {
            let header = RtpHeaderBuilder::new(a.payload_type.try_into()?)
                .ssrc(a.ssrc)
                .build();
            egress.audio_packetizer = Some(RtpOpusPacketizer::new(header));
        }
        Ok(egress)
    }

    /// Keep any codec configuration delivered by StreamCenter while the offer
    /// was pending, but discard packetizers and layer state for rejected tracks.
    pub(super) fn retain_accepted(
        &mut self,
        negotiated: &NegotiatedSession,
        obs: &WebRtcSessionObs,
    ) {
        if negotiated.video.is_none() {
            self.video_packetizer = None;
            self.available_layers.clear();
            self.active_layer = None;
            self.target_layer = None;
            self.layer_switches = 0;
            self.last_video_ts_ms = None;
            self.observe_layers(obs, false);
        }
        if negotiated.audio.is_none() {
            self.audio_packetizer = None;
        }
    }

    fn observe_layers(&self, obs: &WebRtcSessionObs, switched: bool) {
        obs.on_whep_layer_state(
            self.available_layers.clone(),
            self.active_layer.clone(),
            self.target_layer.clone(),
            self.layer_switches,
            switched,
        );
    }

    fn activate(&mut self, rid: &str, obs: &WebRtcSessionObs) {
        if self.active_layer.as_deref() == Some(rid) {
            return;
        }
        let switched = self.active_layer.is_some();
        if switched {
            self.layer_switches += 1;
        }
        self.active_layer = Some(rid.to_owned());
        if !self.available_layers.iter().any(|l| l == rid) {
            self.available_layers.push(rid.to_owned());
        }

        self.observe_layers(obs, switched);
    }
}

impl WebRtcPeerEngine {
    /// The subscription can still carry video after a WHEP answer rejected it.
    pub(crate) fn has_whep_video(&self) -> bool {
        self.egress.video_packetizer.is_some()
    }

    /// Apply a Simulcast layer-selection outcome reported by `StreamCenter`.
    pub fn apply_selected_layer_result(
        &mut self,
        res: &LayerSelectionResult,
    ) -> WebRtcSelectLayerResponse {
        if self.has_whep_video() {
            self.egress.available_layers = res.available_layers.clone();
            if let Some(ref active) = res.active_layer {
                self.egress.active_layer = Some(active.clone());
            }
            self.egress.target_layer = res.target_layer.clone();
            self.egress.observe_layers(&self.obs, false);
        }
        WebRtcSelectLayerResponse {
            active_layer: self.egress.active_layer.clone(),
            target_layer: self.egress.target_layer.clone(),
            available_layers: self.egress.available_layers.clone(),
            switch_count: self.egress.layer_switches,
        }
    }

    /// Packetize, header-extend, SRTP-encrypt, and queue an outbound `MediaFrame` on WHEP egress.
    pub fn push_egress_frame(&mut self, now: Instant, frame: MediaFrame) -> WebRtcServerResult<()> {
        // A new layer or sequence header cannot change the codec negotiated in SDP.
        if frame.is_video() {
            let Some(track) = &self.negotiated.video else {
                return Ok(());
            };
            let expected = VideoCodecCommon::from(track.codec);
            if let MediaFrame::VideoConfig { config, .. } = &frame {
                if VideoCodecCommon::from(config.as_ref()) == expected
                    && let Some(item) = rtp_adapter::media_frame_to_rtp_packetizer_item(frame)
                    && let Some(ref mut pkt) = self.egress.video_packetizer
                {
                    let _ = pkt.packetize(item);
                }
                return Ok(());
            }
            if frame.video_codec_id() != Some(expected) {
                return Ok(());
            }
            if frame.is_video_key_frame()
                && let Some(rid) = frame.video_layer()
            {
                self.egress.activate(rid, &self.obs);
            }
        } else if self.negotiated.audio.is_none()
            || frame.audio_codec_id() != Some(codec_common::audio::AudioCodecCommon::OPUS)
        {
            return Ok(());
        }
        if !self.transport.can_send_media() {
            return Ok(());
        }

        let ingested_at = frame.ingested_at();
        let is_video = frame.is_video() && !frame.is_sequence_header();
        let is_keyframe = frame.is_video_key_frame();

        let mut ts_ms = match &frame {
            MediaFrame::Video { frame_info, .. } => frame_info.timestamp.pts_ms(),
            MediaFrame::Audio { frame_info, .. } => frame_info.timestamp_nano / 1_000_000,
            _ => return Ok(()),
        };
        if is_video {
            if let Some(prev) = self.egress.last_video_ts_ms
                && ts_ms <= prev
            {
                ts_ms = prev + 1;
            }
            self.egress.last_video_ts_ms = Some(ts_ms);
        }

        let Some(item) = rtp_adapter::media_frame_to_rtp_packetizer_item(frame) else {
            return Ok(());
        };

        let mut packets = Vec::new();
        match item {
            RtpPacketizerItem::Video(_) => {
                if let Some(ref mut pkt) = self.egress.video_packetizer {
                    pkt.set_frame_timestamp(ts_ms);
                    if pkt.packetize(item).is_ok()
                        && let Ok(built) = pkt.build()
                    {
                        packets.extend(built);
                    }
                }
            }
            RtpPacketizerItem::Audio(_) => {
                if let Some(ref mut pkt) = self.egress.audio_packetizer {
                    pkt.set_frame_timestamp(ts_ms);
                    if pkt.packetize(item).is_ok()
                        && let Ok(built) = pkt.build()
                    {
                        packets.extend(built);
                    }
                }
            }
        }

        if packets.is_empty() {
            return Ok(());
        }

        let wall_now = self.clock_anchor.wall_at(now);
        for mut rtp in packets {
            self.attach_rtp_header_extensions(&mut rtp, wall_now);
            self.send_rtp_packet(now, &rtp, true)?;
        }

        self.obs.on_egress_frame_sent(
            now,
            ingested_at,
            is_video,
            is_keyframe,
            &self.mux_engine,
            &self.negotiated,
        );
        Ok(())
    }

    pub(super) fn attach_rtp_header_extensions(
        &mut self,
        pkt: &mut RtpTrivialPacket,
        wall_now: SystemTime,
    ) {
        if self.negotiated.extmap.is_empty() {
            return;
        }
        let mut entries = Vec::with_capacity(3);
        if let Some(mid_id) = self.negotiated.extmap.mid {
            let mid = self
                .negotiated
                .video
                .as_ref()
                .filter(|v| {
                    v.ssrc == pkt.header.ssrc || v.rtx.is_some_and(|r| r.ssrc == pkt.header.ssrc)
                })
                .map(|v| v.mid.as_str())
                .or_else(|| {
                    self.negotiated
                        .audio
                        .as_ref()
                        .filter(|a| a.ssrc == pkt.header.ssrc)
                        .map(|a| a.mid.as_str())
                });
            if let Some(mid) = mid
                && !mid.is_empty()
            {
                entries.push(RtpHeaderExtensionEntry {
                    id: mid_id,
                    payload: Bytes::copy_from_slice(mid.as_bytes()),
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
            let seq = self.egress.outbound_twcc_seq;
            self.egress.outbound_twcc_seq = seq.wrapping_add(1);
            entries.push(RtpHeaderExtensionEntry {
                id: twcc_id,
                payload: Bytes::copy_from_slice(&encode_transport_wide_cc(seq)),
            });
        }
        if !entries.is_empty()
            && let Ok(ext) = RtpHeaderExtension::from_entries(&entries)
        {
            pkt.header.set_extension(ext);
        }
    }
}
