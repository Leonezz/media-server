use std::{ops::Range, time::Instant};

use analyzer_core::{
    AnalysisSession, ByteSource, CodecKind, FrameId, FrameKind, InputFormat, InspectTarget,
    MediaFrame, MediaTrack, PacketId, PacketRecord, SignalingEvent, SignalingId, SubUnit,
    SubUnitId, SubUnitKind, TrackId, TrackKind,
};
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapEvent, TapHandshakeEvent, TapSignalingEvent, TapTransportKind},
};
use codec_common::{
    FrameType,
    audio::AudioCodecCommon,
    video::{VideoCodecCommon, VideoConfig, VideoFrameUnit},
};
use stream_center::gop::MediaFrame as StreamMediaFrame;
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::WireEncode;

/// Incremental capture buffer accumulating live [`SequencedMediaFrame`]s and [`TapEvent`]s into
/// snapshotable [`AnalysisSession`]s with real wire byte offsets for Zone 4 `WireInspect`/`TextInspect`.
#[derive(Debug)]
pub struct LiveSessionAccumulator {
    name: String,
    format: InputFormat,
    wire_buf: BytesMut,
    start_instant: Instant,
    tracks: Vec<MediaTrack>,
    video_track_idx: Option<usize>,
    audio_track_idx: Option<usize>,
    sig_track_idx: Option<usize>,
    frames: Vec<MediaFrame>,
    sub_units: Vec<SubUnit>,
    packets: Vec<PacketRecord>,
    signaling: Vec<SignalingEvent>,
    gop_index: u32,
}

impl LiveSessionAccumulator {
    pub fn new(name: impl Into<String>, format: InputFormat) -> Self {
        Self {
            name: name.into(),
            format,
            wire_buf: BytesMut::with_capacity(64 * 1024),
            start_instant: Instant::now(),
            tracks: Vec::new(),
            video_track_idx: None,
            audio_track_idx: None,
            sig_track_idx: None,
            frames: Vec::new(),
            sub_units: Vec::new(),
            packets: Vec::new(),
            signaling: Vec::new(),
            gop_index: 0,
        }
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        (self.frames.len(), self.packets.len(), self.wire_buf.len())
    }

    fn append_wire_bytes(&mut self, data: &[u8]) -> Range<usize> {
        let start = self.wire_buf.len();
        self.wire_buf.extend_from_slice(data);
        start..self.wire_buf.len()
    }

    fn ensure_track(&mut self, slot_kind: TrackKind, codec: CodecKind, label: &str) -> TrackId {
        let slot = match slot_kind {
            TrackKind::Video => &mut self.video_track_idx,
            TrackKind::Audio => &mut self.audio_track_idx,
            TrackKind::Script | TrackKind::Signaling => &mut self.sig_track_idx,
        };
        if let Some(idx) = *slot {
            return self.tracks[idx].id;
        }
        let idx = self.tracks.len();
        let id = TrackId(idx as u32);
        self.tracks.push(MediaTrack {
            id,
            kind: slot_kind,
            codec,
            label: label.to_owned(),
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
        });
        *slot = Some(idx);
        id
    }

    pub fn push_tap_event(&mut self, now: Instant, event: TapEvent) {
        let ts_us = now
            .saturating_duration_since(self.start_instant)
            .as_micros() as i64;
        match event {
            TapEvent::Handshake(hs) => self.handle_handshake(ts_us, hs),
            TapEvent::Signaling(sig) => self.handle_signaling(ts_us, sig),
            TapEvent::TransportUnit {
                direction: _,
                kind,
                payload,
                ..
            } => {
                let range = self.append_wire_bytes(&payload);
                let (protocol, seq, inspect_target, summary) = match kind {
                    TapTransportKind::FlvTag {
                        tag_type,
                        timestamp_ms,
                        ..
                    } => (
                        "FLV-Tag".to_owned(),
                        Some(self.packets.len() as u32),
                        InspectTarget::FlvTag,
                        format!("Live FLV tag type={tag_type} ts={timestamp_ms}ms"),
                    ),
                    TapTransportKind::Rtp {
                        payload_type,
                        seq,
                        marker,
                        ssrc,
                        ..
                    } => (
                        format!("RTP({ssrc:08x})"),
                        Some(seq as u32),
                        InspectTarget::RtpPacket,
                        format!(
                            "RTP PT={payload_type} seq={seq}{}",
                            if marker { " [M]" } else { "" }
                        ),
                    ),
                    TapTransportKind::Rtcp { .. } => (
                        "RTCP".to_owned(),
                        None,
                        InspectTarget::RtcpCompound,
                        format!("RTCP Compound ({}B)", payload.len()),
                    ),
                    TapTransportKind::RtmpChunk {
                        msg_type_id,
                        timestamp,
                        ..
                    } => (
                        "RTMP".to_owned(),
                        Some(self.packets.len() as u32),
                        InspectTarget::RawBytes,
                        format!("RTMP chunk type={msg_type_id} ts={timestamp}ms"),
                    ),
                    TapTransportKind::MoqObject {
                        group_id,
                        object_id,
                        ..
                    } => (
                        "MOQT".to_owned(),
                        Some(object_id as u32),
                        InspectTarget::RawBytes,
                        format!("MoQ Obj grp={group_id} id={object_id}"),
                    ),
                    TapTransportKind::TurnData { channel_number, .. } => (
                        "TURN".to_owned(),
                        None,
                        if channel_number.is_some() {
                            InspectTarget::TurnChannelData
                        } else {
                            InspectTarget::RawBytes
                        },
                        format!("TURN Data ({}B)", payload.len()),
                    ),
                };

                let pkt_id = PacketId(self.packets.len() as u32);
                self.packets.push(PacketRecord {
                    id: pkt_id,
                    index: self.packets.len(),
                    arrival_us: ts_us,
                    protocol,
                    seq,
                    byte_range: range,
                    frame_id: None,
                    extra_frame_ids: Vec::new(),
                    inspect_target,
                    summary,
                });
            }
            TapEvent::Qos(_) => {}
        }
    }

    fn handle_handshake(&mut self, ts_us: i64, hs: TapHandshakeEvent) {
        let (protocol, direction, summary, range, target) = match hs {
            TapHandshakeEvent::TcpConnected {
                local_addr,
                peer_addr,
                duration,
            } => (
                "TCP".to_owned(),
                "HANDSHAKE".to_owned(),
                format!(
                    "TCP connected {local_addr} -> {peer_addr} ({:.1}ms)",
                    duration.as_secs_f64() * 1000.0
                ),
                0..0,
                InspectTarget::RawBytes,
            ),
            TapHandshakeEvent::TlsEstablished {
                protocol_version,
                cipher_suite,
                ..
            } => (
                "TLS".to_owned(),
                "HANDSHAKE".to_owned(),
                format!("TLS {protocol_version} ({cipher_suite})"),
                0..0,
                InspectTarget::RawBytes,
            ),
            TapHandshakeEvent::StunTransaction {
                direction,
                peer_addr,
                raw,
                ..
            } => {
                let r = self.append_wire_bytes(&raw);
                (
                    "STUN".to_owned(),
                    format!("{direction:?}"),
                    format!("STUN peer={peer_addr} ({}B)", raw.len()),
                    r,
                    InspectTarget::StunMessage,
                )
            }
            TapHandshakeEvent::RtmpHandshake {
                step,
                direction,
                raw,
            } => {
                let r = self.append_wire_bytes(&raw);
                (
                    "RTMP".to_owned(),
                    format!("{direction:?}"),
                    format!("RTMP Handshake {step} ({}B)", raw.len()),
                    r,
                    InspectTarget::RawBytes,
                )
            }
            TapHandshakeEvent::IcePairCheck {
                local_cand,
                remote_cand,
                direction,
                ..
            } => (
                "ICE".to_owned(),
                format!("{direction:?}"),
                format!("ICE check {local_cand} <-> {remote_cand}"),
                0..0,
                InspectTarget::RawBytes,
            ),
            TapHandshakeEvent::DtlsEstablished { srtp_profile, .. } => (
                "DTLS".to_owned(),
                "HANDSHAKE".to_owned(),
                format!("DTLS-SRTP ({srtp_profile})"),
                0..0,
                InspectTarget::RawBytes,
            ),
            TapHandshakeEvent::QuicEstablished {
                underlay,
                alpn,
                remote_addr,
                ..
            } => (
                "QUIC".to_owned(),
                "HANDSHAKE".to_owned(),
                format!("QUIC/{underlay} ALPN={alpn} -> {remote_addr}"),
                0..0,
                InspectTarget::RawBytes,
            ),
            TapHandshakeEvent::TurnLifecycle {
                stage,
                server_addr,
                detail,
                ..
            } => (
                "TURN".to_owned(),
                "HANDSHAKE".to_owned(),
                format!("TURN {stage} {server_addr}: {detail}"),
                0..0,
                InspectTarget::RawBytes,
            ),
        };
        let sig_id = SignalingId(self.signaling.len() as u32);
        self.signaling.push(SignalingEvent {
            id: sig_id,
            index: self.signaling.len(),
            timestamp_us: ts_us,
            direction,
            protocol,
            summary,
            byte_range: range,
            frame_id: None,
            inspect_target: target,
            raw_text: None,
        });
    }

    fn handle_signaling(&mut self, ts_us: i64, sig: TapSignalingEvent) {
        let (protocol, direction, summary, bytes_opt, target, raw_text) = match sig {
            TapSignalingEvent::HttpRawHead {
                direction,
                status_code,
                raw_head,
            } => {
                let txt = String::from_utf8_lossy(&raw_head).into_owned();
                let first = txt.lines().next().unwrap_or("HTTP").to_owned();
                (
                    "HTTP".to_owned(),
                    format!("{direction:?}"),
                    status_code
                        .map(|s| format!("HTTP {s}: {first}"))
                        .unwrap_or(first),
                    Some(raw_head),
                    InspectTarget::RawBytes,
                    Some(txt),
                )
            }
            TapSignalingEvent::Sdp {
                kind,
                direction,
                sdp_text,
            } => {
                let b = Bytes::copy_from_slice(sdp_text.as_bytes());
                (
                    "SDP".to_owned(),
                    format!("{direction:?}"),
                    format!("SDP ({kind})"),
                    Some(b),
                    InspectTarget::SdpSession,
                    Some(sdp_text.to_string()),
                )
            }
            TapSignalingEvent::RtspControl {
                direction,
                summary,
                raw_bytes,
            } => {
                let txt = String::from_utf8(raw_bytes.to_vec()).ok();
                let target = match txt.as_deref() {
                    Some(s) if s.starts_with("RTSP/1.0") => InspectTarget::RtspResponse,
                    Some(_) => InspectTarget::RtspRequest,
                    None => InspectTarget::RawBytes,
                };
                (
                    "RTSP".to_owned(),
                    format!("{direction:?}"),
                    summary,
                    Some(raw_bytes),
                    target,
                    txt,
                )
            }
            TapSignalingEvent::RtmpAmfCommand {
                direction,
                name,
                transaction_id,
                raw_payload,
                ..
            } => (
                "RTMP-AMF".to_owned(),
                format!("{direction:?}"),
                format!("AMF `{name}` (tx={transaction_id})"),
                Some(raw_payload),
                InspectTarget::RawBytes,
                None,
            ),
            TapSignalingEvent::MoqtControl {
                direction,
                stream_id,
                msg_kind,
                raw_bytes,
            } => (
                "MOQT".to_owned(),
                format!("{direction:?}"),
                format!("MOQT {msg_kind} (stream {stream_id})"),
                Some(raw_bytes),
                InspectTarget::RawBytes,
                None,
            ),
            TapSignalingEvent::MsfCatalog {
                namespace,
                raw_json,
            } => {
                let txt = String::from_utf8(raw_json.to_vec()).ok();
                (
                    "MSF".to_owned(),
                    "RX".to_owned(),
                    format!("MSF Catalog `{namespace}`"),
                    Some(raw_json),
                    InspectTarget::RawBytes,
                    txt,
                )
            }
        };

        let range = bytes_opt
            .as_ref()
            .map(|b| self.append_wire_bytes(b))
            .unwrap_or(0..0);
        let sig_id = SignalingId(self.signaling.len() as u32);
        self.signaling.push(SignalingEvent {
            id: sig_id,
            index: self.signaling.len(),
            timestamp_us: ts_us,
            direction,
            protocol,
            summary,
            byte_range: range,
            frame_id: None,
            inspect_target: target,
            raw_text,
        });
    }

    pub fn push_media_frame(&mut self, item: SequencedMediaFrame) {
        let dts_ms = item.frame.get_decode_timestamp_ms() as i64;
        let pts_ms = item.frame.get_presentation_timestamp_ms() as i64;
        let cts_ms = pts_ms - dts_ms;
        let frame_id = FrameId(self.frames.len() as u32);

        match item.frame {
            StreamMediaFrame::VideoConfig { config, .. } => {
                let codec = map_video_codec((&*config).into());
                let tid = self.ensure_track(
                    TrackKind::Video,
                    codec.clone(),
                    &format!("Live Video ({})", codec.short_name()),
                );
                if let Some((w, h)) = config.dimensions() {
                    let trk = &mut self.tracks[tid.0 as usize];
                    trk.width = Some(w);
                    trk.height = Some(h);
                }
                let mut sub_units = Vec::new();
                let mut range = 0..0;
                if let VideoConfig::H264(h264) = &*config
                    && let Some(avcc) = &h264.avc_decoder_configuration_record
                    && let Ok(bytes) = avcc.encode_to_bytes()
                {
                    self.tracks[tid.0 as usize].decoder_config = Some(bytes.clone());
                    range = self.append_wire_bytes(&bytes);
                    let su_id = SubUnitId(self.sub_units.len() as u32);
                    self.sub_units.push(SubUnit {
                        id: su_id,
                        frame_id,
                        kind: SubUnitKind::AvcDecoderConfig,
                        label: "Live avcC".to_owned(),
                        byte_range: range.clone(),
                        inspect_target: InspectTarget::H264AvccConfig,
                    });
                    sub_units.push(su_id);
                }

                self.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.frames.len(),
                    kind: FrameKind::Config,
                    codec,
                    dts_ms,
                    pts_ms,
                    cts_ms,
                    duration_ms: None,
                    byte_range: range.clone(),
                    payload_range: range,
                    gop_index: self.gop_index,
                    sub_units,
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: "Live Video Config".to_owned(),
                });
            }
            StreamMediaFrame::Video {
                frame_info,
                payload,
            } => {
                let codec = map_video_codec(frame_info.codec_id);
                let tid = self.ensure_track(
                    TrackKind::Video,
                    codec.clone(),
                    &format!("Live Video ({})", codec.short_name()),
                );
                let is_key =
                    matches!(frame_info.frame_type, FrameType::KeyFrame) || payload.has_idr();
                if is_key {
                    self.gop_index = self.gop_index.saturating_add(1);
                }
                let mut sub_units = Vec::new();
                let frame_start = self.wire_buf.len();

                match &payload {
                    VideoFrameUnit::H264 { nal_units } => {
                        for nalu in nal_units {
                            if let Ok(encoded) = nalu.encode_to_bytes() {
                                let r = self.append_wire_bytes(&encoded);
                                let su_id = SubUnitId(self.sub_units.len() as u32);
                                let nt = u8::from(nalu.header.nal_unit_type);
                                self.sub_units.push(SubUnit {
                                    id: su_id,
                                    frame_id,
                                    kind: SubUnitKind::H264Nalu { nal_type: nt },
                                    label: format!("H.264 NALU type {nt} ({}B)", encoded.len()),
                                    byte_range: r,
                                    inspect_target: InspectTarget::H264Nalu,
                                });
                                sub_units.push(su_id);
                            }
                        }
                    }
                    VideoFrameUnit::Hevc { nal_units } => {
                        for nalu in nal_units {
                            if let Ok(encoded) = nalu.encode_to_bytes() {
                                let r = self.append_wire_bytes(&encoded);
                                let su_id = SubUnitId(self.sub_units.len() as u32);
                                let nt = u8::from(nalu.header.nal_unit_type);
                                self.sub_units.push(SubUnit {
                                    id: su_id,
                                    frame_id,
                                    kind: SubUnitKind::HevcNalu { nal_type: nt },
                                    label: format!("HEVC NALU type {nt} ({}B)", encoded.len()),
                                    byte_range: r,
                                    inspect_target: InspectTarget::HevcNalu,
                                });
                                sub_units.push(su_id);
                            }
                        }
                    }
                    VideoFrameUnit::Av1 { frame } => {
                        let r = self.append_wire_bytes(frame);
                        let su_id = SubUnitId(self.sub_units.len() as u32);
                        self.sub_units.push(SubUnit {
                            id: su_id,
                            frame_id,
                            kind: SubUnitKind::Av1Obu { obu_type: 6 },
                            label: format!("AV1 Frame ({}B)", frame.len()),
                            byte_range: r,
                            inspect_target: InspectTarget::Av1Obu,
                        });
                        sub_units.push(su_id);
                    }
                    VideoFrameUnit::Vp8 { frame } => {
                        let r = self.append_wire_bytes(frame);
                        let su_id = SubUnitId(self.sub_units.len() as u32);
                        self.sub_units.push(SubUnit {
                            id: su_id,
                            frame_id,
                            kind: SubUnitKind::Vp8Frame,
                            label: format!("VP8 Frame ({}B)", frame.len()),
                            byte_range: r,
                            inspect_target: InspectTarget::Vp8Frame,
                        });
                        sub_units.push(su_id);
                    }
                    VideoFrameUnit::Vp9 { frame } => {
                        let r = self.append_wire_bytes(frame);
                        let su_id = SubUnitId(self.sub_units.len() as u32);
                        self.sub_units.push(SubUnit {
                            id: su_id,
                            frame_id,
                            kind: SubUnitKind::Vp9Frame,
                            label: format!("VP9 Frame ({}B)", frame.len()),
                            byte_range: r,
                            inspect_target: InspectTarget::Vp9FrameHeader,
                        });
                        sub_units.push(su_id);
                    }
                }

                let frame_range = frame_start..self.wire_buf.len();
                self.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.frames.len(),
                    kind: if is_key {
                        FrameKind::VideoKey
                    } else {
                        FrameKind::VideoDelta
                    },
                    codec: codec.clone(),
                    dts_ms,
                    pts_ms,
                    cts_ms,
                    duration_ms: None,
                    byte_range: frame_range.clone(),
                    payload_range: frame_range,
                    gop_index: self.gop_index,
                    sub_units,
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: if is_key {
                        format!("Live {} Keyframe", codec.short_name())
                    } else {
                        format!("Live {} Frame", codec.short_name())
                    },
                });
            }
            StreamMediaFrame::AudioConfig { audio_format, .. } => {
                let tid = self.ensure_track(TrackKind::Audio, CodecKind::Aac, "Live Audio");
                {
                    let trk = &mut self.tracks[tid.0 as usize];
                    trk.sample_rate = Some(audio_format.sample_rate.as_hz());
                    trk.channels = Some(audio_format.channels.count() as u16);
                }
                self.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.frames.len(),
                    kind: FrameKind::Config,
                    codec: CodecKind::Aac,
                    dts_ms,
                    pts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: 0..0,
                    payload_range: 0..0,
                    gop_index: self.gop_index,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: "Live Audio Config".to_owned(),
                });
            }
            StreamMediaFrame::Audio {
                frame_info,
                payload,
            } => {
                let codec = map_audio_codec(frame_info.codec_id);
                let tid = self.ensure_track(
                    TrackKind::Audio,
                    codec.clone(),
                    &format!("Live Audio ({})", codec.short_name()),
                );
                let range = self.append_wire_bytes(&payload);
                self.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.frames.len(),
                    kind: FrameKind::Audio,
                    codec: codec.clone(),
                    dts_ms,
                    pts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: range.clone(),
                    payload_range: range,
                    gop_index: self.gop_index,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: format!("Live {} Audio ({}B)", codec.short_name(), payload.len()),
                });
            }
            StreamMediaFrame::Metadata { .. } => {
                let tid = self.ensure_track(
                    TrackKind::Script,
                    CodecKind::Unknown("AMF".to_owned()),
                    "Live Metadata",
                );
                self.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.frames.len(),
                    kind: FrameKind::Script,
                    codec: CodecKind::Unknown("AMF".to_owned()),
                    dts_ms,
                    pts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: 0..0,
                    payload_range: 0..0,
                    gop_index: self.gop_index,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: "Live Stream Metadata".to_owned(),
                });
            }
        }
    }

    /// Snapshot the current accumulated wire buffer, tracks, frames, packets, signaling, and Stream
    /// Doctor diagnostics into a self-contained [`AnalysisSession`].
    pub fn snapshot(&self) -> AnalysisSession {
        let source =
            ByteSource::from_bytes(self.name.clone(), Bytes::copy_from_slice(&self.wire_buf));
        AnalysisSession::from_assembled(
            source,
            self.format,
            None,
            self.tracks.clone(),
            self.frames.clone(),
            self.sub_units.clone(),
            self.packets.clone(),
            self.signaling.clone(),
        )
    }
}

fn map_video_codec(c: VideoCodecCommon) -> CodecKind {
    match c {
        VideoCodecCommon::AVC => CodecKind::H264,
        VideoCodecCommon::HEVC => CodecKind::Hevc,
        VideoCodecCommon::AV1 => CodecKind::Av1,
        VideoCodecCommon::VP8 => CodecKind::Vp8,
        VideoCodecCommon::VP9 => CodecKind::Vp9,
        other => CodecKind::Unknown(other.get_codec_name().to_owned()),
    }
}

fn map_audio_codec(c: AudioCodecCommon) -> CodecKind {
    match c {
        AudioCodecCommon::AAC => CodecKind::Aac,
        AudioCodecCommon::OPUS => CodecKind::Opus,
        other => CodecKind::Unknown(other.get_codec_name().to_owned()),
    }
}
