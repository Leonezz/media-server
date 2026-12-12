use std::{collections::HashMap, ops::Range, time::Instant};

use analyzer_core::{
    AnalysisSession, ByteSource, ClockDomain, CodecKind, FrameId, FrameKind, FrameTime,
    InputFormat, InspectTarget, MediaFrame, MediaTrack, PacketId, PacketRecord, SessionBuilder,
    SessionOrigin, SignalingEvent, SignalingId, SubUnit, SubUnitId, SubUnitKind, TrackId,
    TrackKind,
    ingest::{IngestDraft, flv::FlvTagIndexer},
    source::ByteSourceBuilder,
};
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        TapDir, TapEvent, TapHandshakeEvent, TapQosEvent, TapSignalingEvent, TapTransportKind,
        TapUnitId,
    },
};
use codec_common::{
    FrameType,
    audio::AudioCodecCommon,
    video::{VideoCodecCommon, VideoConfig, VideoFrameUnit},
};
use stream_center::gop::MediaFrame as StreamMediaFrame;
use tokio_util::bytes::{BufMut, Bytes, BytesMut};
use wire_codec::WireEncode;

/// The sink and the wire tap can publish in either order. Session-local IDs refer to
/// different address spaces, and one packet can be shared by several media frames.
#[derive(Default)]
struct PendingFrame {
    frame: Option<FrameId>,
    units: Option<Vec<TapUnitId>>,
    missing_fragments: u16,
}

#[derive(Default)]
struct Lineage {
    packets: HashMap<TapUnitId, PacketId>,
    frames: HashMap<u64, PendingFrame>,
    waiting: HashMap<TapUnitId, Vec<u64>>,
}

/// Appending a batch never mutates the bytes seen by previously published sessions.
/// Only the small reconstructed FLV preamble changes as new tracks appear.
#[derive(Default)]
struct CaptureBytes {
    flv_header: Option<[u8; 13]>,
    frozen: ByteSourceBuilder,
    pending: BytesMut,
}

impl CaptureBytes {
    fn len(&self) -> usize {
        self.flv_header.as_ref().map_or(0, |h| h.len()) + self.frozen.len() + self.pending.len()
    }

    fn append(&mut self, data: &[u8]) -> Range<usize> {
        let start = self.len();
        self.pending.extend_from_slice(data);
        start..self.len()
    }

    fn snapshot(&mut self, name: &str) -> ByteSource {
        if !self.pending.is_empty() {
            self.frozen.push(self.pending.split().freeze());
        }
        let header = self
            .flv_header
            .as_ref()
            .map_or_else(Bytes::new, |h| Bytes::copy_from_slice(h));
        self.frozen.snapshot(name, header)
    }
}

/// Incrementally index a single capture. The client supplies actual FLV tags for
/// HTTP-FLV. Other transports retain packets and reconstructed media separately.
pub struct LiveSessionAccumulator {
    name: String,
    format: InputFormat,
    wire_buf: CaptureBytes,
    start_instant: Instant,
    draft: IngestDraft,
    builder: SessionBuilder,
    flv: FlvTagIndexer,
    lineage: Lineage,
    video_track_idx: Option<usize>,
    audio_track_idx: Option<usize>,
    sig_track_idx: Option<usize>,
    gop_index: u32,
    published_frames: usize,
    published_packets: usize,
}

impl LiveSessionAccumulator {
    pub fn new(name: impl Into<String>, format: InputFormat) -> Self {
        let name = name.into();
        let name = if name.contains("://") {
            crate::capture::redact_url(&name)
        } else {
            name
        };
        let mut draft = IngestDraft::default();
        let mut wire_buf = CaptureBytes::default();
        let origin = if format == InputFormat::Flv {
            // The HTTP client consumes the preamble. Reconstruct the standard nine-byte
            // header and PreviousTagSize0, updating the audio/video bits as tags arrive.
            wire_buf.flv_header = Some(*b"FLV\x01\x00\x00\x00\x00\x09\x00\x00\x00\x00");
            draft.container_header_range = Some(0..9);
            SessionOrigin::ReconstructedFlv
        } else {
            SessionOrigin::LiveTransport
        };
        Self {
            name,
            format,
            wire_buf,
            start_instant: Instant::now(),
            draft,
            builder: SessionBuilder::new(format, origin),
            flv: FlvTagIndexer::default(),
            lineage: Lineage::default(),
            video_track_idx: None,
            audio_track_idx: None,
            sig_track_idx: None,
            gop_index: 0,
            published_frames: 0,
            published_packets: 0,
        }
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        (
            self.draft.frames.len(),
            self.draft.packets.len(),
            self.wire_buf.len(),
        )
    }

    fn resolve_frame(&mut self, seq: u64) {
        let Some(PendingFrame {
            frame: Some(id),
            units: Some(units),
            missing_fragments,
        }) = self.lineage.frames.get(&seq)
        else {
            return;
        };
        let frame = &mut self.draft.frames[id.0 as usize];
        if *missing_fragments > 0 && !frame.is_corrupted {
            frame.is_corrupted = true;
            // A late loss report can change diagnostics for the rest of this GOP.
            if frame.index < self.published_frames {
                self.builder.reset_diagnostics();
            }
        }
        // A new frame can refer to a previously published packet and vice versa.
        // Invalidate the incremental indexes only when an old record actually changed.
        let old_links =
            (frame.index < self.published_frames).then(|| std::mem::take(&mut frame.packet_ids));
        frame.packet_ids.clear();
        let mut complete = true;
        for unit in units {
            let Some(&packet_id) = self.lineage.packets.get(unit) else {
                complete = false;
                continue;
            };
            frame.packet_ids.push(packet_id);
            let pkt = &mut self.draft.packets[packet_id.0 as usize];
            match pkt.frame_id {
                None => pkt.frame_id = Some(*id),
                Some(first) if first != *id && !pkt.extra_frame_ids.contains(id) => {
                    pkt.extra_frame_ids.push(*id);
                }
                _ => continue,
            }
            if pkt.index < self.published_packets {
                self.builder.mark_prefix_changed();
            }
        }
        if old_links.is_some_and(|links| links != frame.packet_ids) {
            self.builder.mark_prefix_changed();
        }
        if complete {
            self.lineage.frames.remove(&seq);
        }
    }

    fn push_flv_tag(&mut self, ts_us: i64, tag: &Bytes) {
        let offset = self.wire_buf.len();
        if let Err(err) = self.flv.push_tag(&mut self.draft, tag, offset) {
            // Only successfully parsed whole tags belong to the reconstructed file.
            tracing::warn!(%err, "skipping unindexable FLV tag");
            return;
        }
        let header = self
            .wire_buf
            .flv_header
            .as_mut()
            .expect("initialized FLV header");
        header[4] |= match tag[0] & 0x1f {
            8 => 4,
            9 => 1,
            _ => 0,
        };
        self.wire_buf.append(tag);
        self.wire_buf.pending.put_u32(tag.len() as u32);
        if let Some(packet) = self.draft.packets.last_mut() {
            packet.arrival_us = ts_us;
        }
    }

    fn ensure_track(&mut self, slot_kind: TrackKind, codec: CodecKind, label: &str) -> TrackId {
        let slot = match slot_kind {
            TrackKind::Video => &mut self.video_track_idx,
            TrackKind::Audio => &mut self.audio_track_idx,
            TrackKind::Script | TrackKind::Signaling => &mut self.sig_track_idx,
        };
        if let Some(idx) = *slot {
            return self.draft.tracks[idx].id;
        }
        let idx = self.draft.tracks.len();
        let id = TrackId(idx as u32);
        self.draft.tracks.push(MediaTrack {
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
                id,
                kind,
                payload,
                direction,
            } => {
                if self.format == InputFormat::Flv {
                    if matches!(kind, TapTransportKind::FlvTag { .. }) {
                        self.push_flv_tag(ts_us, &payload);
                    }
                    return;
                }
                let range = if let TapTransportKind::RtmpChunk {
                    raw_header,
                    msg_type_id,
                    ..
                } = &kind
                {
                    let start = self.wire_buf.len();
                    self.wire_buf.append(raw_header);
                    // AMF connect/play can contain credentials and a signed stream key.
                    // The same payload also appears in the AMF signaling callback.
                    if direction != TapDir::Tx || !matches!(msg_type_id, 17 | 20) {
                        self.wire_buf.append(&payload);
                    }
                    start..self.wire_buf.len()
                } else {
                    self.wire_buf.append(&payload)
                };
                let (protocol, seq, inspect_target, summary) = match kind {
                    TapTransportKind::FlvTag {
                        tag_type,
                        timestamp_ms,
                        ..
                    } => (
                        "FLV-Tag".to_owned(),
                        Some(self.draft.packets.len() as u32),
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
                        Some(self.draft.packets.len() as u32),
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

                let pkt_id = PacketId(self.draft.packets.len() as u32);
                self.draft.packets.push(PacketRecord {
                    id: pkt_id,
                    index: self.draft.packets.len(),
                    arrival_us: ts_us,
                    protocol,
                    seq,
                    byte_range: range,
                    frame_id: None,
                    extra_frame_ids: Vec::new(),
                    inspect_target,
                    summary,
                });
                self.lineage.packets.insert(id, pkt_id);
                for seq in self.lineage.waiting.remove(&id).unwrap_or_default() {
                    self.resolve_frame(seq);
                }
            }
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq,
                units,
                missing_fragments,
                ..
            }) if self.format != InputFormat::Flv => {
                for &unit in &units {
                    if !self.lineage.packets.contains_key(&unit) {
                        self.lineage
                            .waiting
                            .entry(unit)
                            .or_default()
                            .push(frame_seq);
                    }
                }
                let pending = self.lineage.frames.entry(frame_seq).or_default();
                pending.units = Some(units.into_vec());
                pending.missing_fragments = missing_fragments;
                self.resolve_frame(frame_seq);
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
                let r = self.wire_buf.append(&raw);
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
                let r = self.wire_buf.append(&raw);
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
        let sig_id = SignalingId(self.draft.signaling.len() as u32);
        self.draft.signaling.push(SignalingEvent {
            id: sig_id,
            index: self.draft.signaling.len(),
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
                // Never store request paths, query tokens, cookies or credentials in
                // the public session. The HTTP transcript is not FLV container data.
                let first = match status_code {
                    Some(status) => format!("HTTP {status}"),
                    None => "HTTP request".to_owned(),
                };
                let mut txt = first.clone();
                for line in String::from_utf8_lossy(&raw_head).lines().skip(1) {
                    if let Some((name, _)) = line.split_once(':')
                        && ["content-type", "content-length", "transfer-encoding"]
                            .iter()
                            .any(|key| key.eq_ignore_ascii_case(name))
                    {
                        txt.push('\n');
                        txt.push_str(line);
                    }
                }
                (
                    "HTTP".to_owned(),
                    format!("{direction:?}"),
                    first,
                    None,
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
                raw_bytes,
                ..
            } => {
                // Both the request line and response headers (e.g. Content-Base)
                // can carry the full stream URL. Keep only transaction metadata.
                let text = String::from_utf8_lossy(&raw_bytes);
                let mut lines = text.lines();
                let mut parts = lines.next().unwrap_or_default().split_ascii_whitespace();
                let method = parts.next().unwrap_or_default();
                let mut summary = if method.starts_with("RTSP/") {
                    let status = parts.next().and_then(|s| s.parse::<u16>().ok());
                    status.map_or_else(|| "RTSP response".into(), |code| format!("RTSP {code}"))
                } else if !method.is_empty()
                    && method.bytes().all(|c| c.is_ascii_uppercase() || c == b'_')
                {
                    method.to_owned()
                } else {
                    "RTSP request".to_owned()
                };
                if let Some(cseq) = lines.take_while(|line| !line.is_empty()).find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    if key.eq_ignore_ascii_case("CSeq") {
                        value.trim().parse::<u32>().ok()
                    } else {
                        None
                    }
                }) {
                    summary.push_str(&format!(" (CSeq={cseq})"));
                }
                (
                    "RTSP".to_owned(),
                    format!("{direction:?}"),
                    summary,
                    None,
                    InspectTarget::RawBytes,
                    None,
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
                (direction == TapDir::Rx).then_some(raw_payload),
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
            .filter(|_| self.format != InputFormat::Flv)
            .map(|b| self.wire_buf.append(b))
            .unwrap_or(0..0);
        let sig_id = SignalingId(self.draft.signaling.len() as u32);
        self.draft.signaling.push(SignalingEvent {
            id: sig_id,
            index: self.draft.signaling.len(),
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
        // For HTTP-FLV each container tag is indexed once by the common file
        // indexer. Never concatenate demuxed bytes with the original tag data.
        if self.format == InputFormat::Flv {
            return;
        }
        let dts_ms = item.frame.get_decode_timestamp_ms() as i64;
        let pts_ms = item.frame.get_presentation_timestamp_ms() as i64;
        let cts_ms = pts_ms - dts_ms;
        let frame_id = FrameId(self.draft.frames.len() as u32);
        let pts_ns = item.frame.get_presentation_timestamp_ns();
        self.draft.frame_times.insert(
            frame_id,
            FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000_000,
                },
                ticks: pts_ns,
                elapsed_ticks: pts_ns.into(),
                numerator: 1,
                denominator: 1_000_000_000,
            },
        );

        match item.frame {
            StreamMediaFrame::VideoConfig { config, .. } => {
                let codec = map_video_codec((&*config).into());
                let tid = self.ensure_track(
                    TrackKind::Video,
                    codec.clone(),
                    &format!("Live Video ({})", codec.short_name()),
                );
                if let Some((w, h)) = config.dimensions() {
                    let trk = &mut self.draft.tracks[tid.0 as usize];
                    trk.width = Some(w);
                    trk.height = Some(h);
                }
                let mut sub_units = Vec::new();
                let mut range = 0..0;
                if let VideoConfig::H264(h264) = &*config
                    && let Some(avcc) = &h264.avc_decoder_configuration_record
                    && let Ok(bytes) = avcc.encode_to_bytes()
                {
                    self.draft.tracks[tid.0 as usize].decoder_config = Some(bytes.clone());
                    range = self.wire_buf.append(&bytes);
                    let su_id = SubUnitId(self.draft.sub_units.len() as u32);
                    self.draft.sub_units.push(SubUnit {
                        id: su_id,
                        frame_id,
                        kind: SubUnitKind::AvcDecoderConfig,
                        label: "Live avcC".to_owned(),
                        byte_range: range.clone(),
                        inspect_target: InspectTarget::H264AvccConfig,
                    });
                    sub_units.push(su_id);
                }

                self.draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.draft.frames.len(),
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
                                let r = self.wire_buf.append(&encoded);
                                let su_id = SubUnitId(self.draft.sub_units.len() as u32);
                                let nt = u8::from(nalu.header.nal_unit_type);
                                self.draft.sub_units.push(SubUnit {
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
                                let r = self.wire_buf.append(&encoded);
                                let su_id = SubUnitId(self.draft.sub_units.len() as u32);
                                let nt = u8::from(nalu.header.nal_unit_type);
                                self.draft.sub_units.push(SubUnit {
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
                        let r = self.wire_buf.append(frame);
                        let su_id = SubUnitId(self.draft.sub_units.len() as u32);
                        self.draft.sub_units.push(SubUnit {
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
                        let r = self.wire_buf.append(frame);
                        let su_id = SubUnitId(self.draft.sub_units.len() as u32);
                        self.draft.sub_units.push(SubUnit {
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
                        let r = self.wire_buf.append(frame);
                        let su_id = SubUnitId(self.draft.sub_units.len() as u32);
                        self.draft.sub_units.push(SubUnit {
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
                self.draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.draft.frames.len(),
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
            StreamMediaFrame::AudioConfig {
                audio_format,
                config,
                ..
            } => {
                let codec = map_audio_codec((&*config).into());
                let tid = self.ensure_track(TrackKind::Audio, codec.clone(), "Live Audio");
                {
                    let trk = &mut self.draft.tracks[tid.0 as usize];
                    trk.sample_rate = Some(audio_format.sample_rate.as_hz());
                    trk.channels = Some(audio_format.channels.count() as u16);
                }
                self.draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.draft.frames.len(),
                    kind: FrameKind::Config,
                    codec,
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
                let range = self.wire_buf.append(&payload);
                self.draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.draft.frames.len(),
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
                self.draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id: tid,
                    index: self.draft.frames.len(),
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
        self.lineage.frames.entry(item.frame_seq).or_default().frame = Some(frame_id);
        self.resolve_frame(item.frame_seq);
    }

    pub fn snapshot(&mut self) -> AnalysisSession {
        let source = self.wire_buf.snapshot(&self.name);
        self.published_frames = self.draft.frames.len();
        self.published_packets = self.draft.packets.len();
        self.builder.snapshot_appended(source, &mut self.draft)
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
