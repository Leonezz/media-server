use analyzer_core::{
    AnalysisSession, CodecKind, EntityAnchor, FrameId, FrameKind, HttpPartKind, HttpRecord,
    InspectTarget, SubUnitId, TrackId, TransportId,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryRow {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummarySection {
    pub title: String,
    pub rows: Vec<SummaryRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEnvelopeBar {
    pub frame_id: FrameId,
    pub dts_ms: i64,
    pub energy: f32,
    pub is_dtx: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEnvelopeWindow {
    pub bars: Vec<AudioEnvelopeBar>,
    pub current_pos: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoMetaSummary {
    pub codec: String,
    pub kind_badge: &'static str,
    pub dimensions: Option<(u32, u32)>,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub cts_ms: i64,
    pub byte_len: usize,
    pub gop_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioMetaSummary {
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub duration_ms: Option<i64>,
    pub byte_len: usize,
    pub approx_kbps: Option<u32>,
    pub is_dtx: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalingDirection {
    ClientToServer,
    ServerToClient,
    LocalMeta,
    NetworkPacket,
}

impl SignalingDirection {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::ClientToServer => "Client → Server",
            Self::ServerToClient => "Server → Client",
            Self::LocalMeta => "Container Meta",
            Self::NetworkPacket => "Network / Control",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryPoint {
    pub label: String,
    pub value: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySeries {
    pub name: String,
    pub unit: String,
    pub points: Vec<TelemetryPoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowStep {
    pub index: usize,
    pub timestamp_us: i64,
    pub protocol: String,
    pub from_state: Option<String>,
    pub to_state: String,
    pub detail: String,
}

/// Pure-data projection driving Zone 3 Stage presentation dispatch.
#[derive(Debug, Clone, PartialEq)]
pub enum StageDataKind {
    Video {
        frame_id: FrameId,
        meta: VideoMetaSummary,
    },
    Audio {
        frame_id: FrameId,
        params: AudioMetaSummary,
        av_offset_ms: Option<i64>,
        envelope_window: AudioEnvelopeWindow,
    },
    Config {
        title: String,
        subtitle: String,
        sections: Vec<SummarySection>,
        sub_units: Vec<(SubUnitId, String)>,
    },
    Metadata {
        label: &'static str,
        protocol: String,
        headline: String,
        sections: Vec<SummarySection>,
    },
    Transport {
        id: TransportId,
        direction: &'static str,
        protocol: String,
        headline: String,
        sections: Vec<SummarySection>,
        preview: Option<(&'static str, String)>,
    },
    Signaling {
        direction: SignalingDirection,
        protocol: String,
        headline: String,
        sections: Vec<SummarySection>,
        preview: Option<(&'static str, String)>,
    },
    Telemetry {
        title: String,
        subtitle: String,
        sections: Vec<SummarySection>,
        series: Vec<TelemetrySeries>,
    },
    Flow {
        title: String,
        subtitle: String,
        steps: Vec<FlowStep>,
    },
    Empty {
        hint: &'static str,
    },
}

fn http_preview(record: &HttpRecord) -> Option<(&'static str, String)> {
    match record.kind {
        HttpPartKind::Request | HttpPartKind::Response => Some((
            "HTTP · raw text",
            std::str::from_utf8(&record.bytes).ok()?.to_owned(),
        )),
        HttpPartKind::Chunk => {
            // The rest can be binary media. Keep the size line and any extensions verbatim.
            let (line, _) = record.bytes.split_at_checked(record.data_range.start)?;
            let line = std::str::from_utf8(line).ok()?.strip_suffix("\r\n")?;
            Some(("Chunk size in hex · extensions", line.to_owned()))
        }
        HttpPartKind::Body => None,
    }
}

fn project_transport(session: &AnalysisSession, id: TransportId) -> StageDataKind {
    let Some(event) = session.transport_event(id) else {
        return StageDataKind::Empty {
            hint: "Transport event not found",
        };
    };
    let direction = match event.direction.as_str() {
        "Tx" | "TX" => "Client → Server",
        "Rx" | "RX" => "Server → Client",
        _ => "Connection",
    };
    let http = event.http.as_ref();
    let size = http.map_or_else(|| event.byte_range.len(), |record| record.bytes.len());
    let mut rows = vec![
        SummaryRow {
            key: "Arrival".into(),
            value: format!("{:.2} ms", event.timestamp_us as f64 / 1000.),
        },
        SummaryRow {
            key: "Record".into(),
            value: if size == 0 {
                "Metadata only".into()
            } else {
                format!("{size} B")
            },
        },
    ];
    if let Some(record) = http
        && record.kind == HttpPartKind::Chunk
    {
        let payload = record.data_range.len();
        rows.push(SummaryRow {
            key: "Chunk data".into(),
            value: format!("{payload} B"),
        });
        rows.push(SummaryRow {
            key: "Framing".into(),
            value: format!("{} B", size.saturating_sub(payload)),
        });
    }
    StageDataKind::Transport {
        id,
        direction,
        protocol: event.protocol.clone(),
        headline: event.summary.clone(),
        sections: vec![SummarySection {
            title: "Transport".into(),
            rows,
        }],
        preview: http.and_then(http_preview),
    }
}

/// Project an [`EntityAnchor`] into Zone 3's primary pure-data Stage presentation model.
pub fn project_stage_data(session: &AnalysisSession, anchor: EntityAnchor) -> StageDataKind {
    match anchor {
        EntityAnchor::ContainerHeader => project_container_header_stage(session),
        EntityAnchor::TrackConfig(tid) => project_track_config_stage(session, tid),
        EntityAnchor::Frame(fid) => project_frame_stage(session, fid),
        EntityAnchor::SubUnit(su_id) => project_sub_unit_stage(session, su_id),
        EntityAnchor::Packet(pkt_id) => {
            if let Some(pkt) = session.packet(pkt_id) {
                if let Some(fid) = pkt.frame_id {
                    return project_frame_stage(session, fid);
                }
                return StageDataKind::Metadata {
                    label: "Packet",
                    protocol: pkt.protocol.clone(),
                    headline: format!("Packet #{} · {}", pkt.index, pkt.summary),
                    sections: vec![SummarySection {
                        title: "Packet Metadata".to_owned(),
                        rows: vec![
                            SummaryRow {
                                key: "Arrival".to_owned(),
                                value: format!("{:.2} ms", pkt.arrival_us as f64 / 1000.0),
                            },
                            SummaryRow {
                                key: "Sequence".to_owned(),
                                value: pkt
                                    .seq
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "—".to_owned()),
                            },
                            SummaryRow {
                                key: "Byte Range".to_owned(),
                                value: format!(
                                    "0x{:06x}..0x{:06x} ({} B)",
                                    pkt.byte_range.start,
                                    pkt.byte_range.end,
                                    pkt.byte_range.len()
                                ),
                            },
                        ],
                    }],
                };
            }
            StageDataKind::Empty {
                hint: "Packet not found in session",
            }
        }
        EntityAnchor::Transport(id) => project_transport(session, id),
        EntityAnchor::Signaling(sig_id) => {
            let Some(sig) = session.signaling_event(sig_id) else {
                return StageDataKind::Empty {
                    hint: "Signaling event not found",
                };
            };
            let dir = match sig.direction.as_str() {
                "C->S" | "C -> S" | "Outbound" | "Request" | "Tx" | "TX" => {
                    SignalingDirection::ClientToServer
                }
                "S->C" | "S -> C" | "Inbound" | "Response" | "Rx" | "RX" => {
                    SignalingDirection::ServerToClient
                }
                "STREAM" => SignalingDirection::LocalMeta,
                _ => SignalingDirection::NetworkPacket,
            };
            let (source, preview) = if let Some(text) = sig.redacted_transcript() {
                (
                    format!("{} B · redacted transcript", text.len()),
                    Some(("Redacted transcript · local offsets only", text.to_owned())),
                )
            } else if sig.byte_range.is_empty() {
                (
                    "Metadata only".to_owned(),
                    sig.raw_text.clone().map(|t| ("Event summary", t)),
                )
            } else {
                let label = if dir == SignalingDirection::LocalMeta {
                    "Decoded metadata"
                } else {
                    "Message text"
                };
                (
                    format!("{} B · source", sig.byte_range.len()),
                    sig.raw_text.clone().map(|t| (label, t)),
                )
            };
            StageDataKind::Signaling {
                direction: dir,
                protocol: sig.protocol.clone(),
                headline: sig.summary.clone(),
                sections: vec![SummarySection {
                    title: "Signaling Event".to_owned(),
                    rows: vec![
                        SummaryRow {
                            key: "Protocol".to_owned(),
                            value: sig.protocol.clone(),
                        },
                        SummaryRow {
                            key: "Direction".to_owned(),
                            value: sig.direction.clone(),
                        },
                        SummaryRow {
                            key: "Timestamp".to_owned(),
                            value: format!("{:.2} ms", sig.timestamp_us as f64 / 1000.0),
                        },
                        SummaryRow {
                            key: "Bytes".to_owned(),
                            value: source,
                        },
                    ],
                }],
                preview,
            }
        }
        EntityAnchor::Issue(diag_id) => {
            let Some(issue) = session.diagnostics.get(diag_id.0 as usize) else {
                return StageDataKind::Empty {
                    hint: "Diagnostic issue not found",
                };
            };
            if let Some(fid) = issue.frame_id {
                project_frame_stage(session, fid)
            } else if let Some(pkt_id) = issue.packet_id {
                project_stage_data(session, EntityAnchor::Packet(pkt_id))
            } else {
                StageDataKind::Empty {
                    hint: "Select a diagnostic bound to a frame or packet",
                }
            }
        }
    }
}

fn project_container_header_stage(session: &AnalysisSession) -> StageDataKind {
    let range_str = session
        .container_header_range
        .as_ref()
        .map(|r| format!("0x{:06x}..0x{:06x} ({} B)", r.start, r.end, r.len()))
        .unwrap_or_else(|| "None".to_owned());

    let track_rows: Vec<SummaryRow> = session
        .tracks
        .iter()
        .map(|t| SummaryRow {
            key: format!("Track #{}", t.id.0),
            value: format!(
                "{} · {}{}",
                t.label,
                t.codec.short_name(),
                match (t.width, t.height, t.sample_rate) {
                    (Some(w), Some(h), _) => format!(" ({w}×{h})"),
                    (_, _, Some(sr)) => format!(" ({sr} Hz)"),
                    _ => String::new(),
                }
            ),
        })
        .collect();

    StageDataKind::Config {
        title: format!("{} Container Header", session.format.short_label()),
        subtitle: format!(
            "{} · {} B · {} frames · {} ms",
            session.name,
            session.summary.total_bytes,
            session.summary.frame_count,
            session.summary.duration_ms
        ),
        sections: vec![
            SummarySection {
                title: "Container & Stream".to_owned(),
                rows: vec![
                    SummaryRow {
                        key: "Format".to_owned(),
                        value: session.format.short_label().to_owned(),
                    },
                    SummaryRow {
                        key: "Header Bytes".to_owned(),
                        value: range_str,
                    },
                    SummaryRow {
                        key: "Packets".to_owned(),
                        value: session.summary.packet_count.to_string(),
                    },
                    SummaryRow {
                        key: "Diagnostics".to_owned(),
                        value: format!(
                            "{} errors, {} warnings",
                            session.summary.error_count, session.summary.warning_count
                        ),
                    },
                ],
            },
            SummarySection {
                title: "Media Tracks".to_owned(),
                rows: track_rows,
            },
        ],
        sub_units: Vec::new(),
    }
}

fn project_track_config_stage(session: &AnalysisSession, track_id: TrackId) -> StageDataKind {
    if let Some(&cfg) = session.track_configs(track_id).first() {
        return project_frame_stage(session, cfg);
    }
    let Some(track) = session.track(track_id) else {
        return StageDataKind::Empty {
            hint: "Track not found",
        };
    };
    let mut rows = vec![
        SummaryRow {
            key: "Track".to_owned(),
            value: track.label.clone(),
        },
        SummaryRow {
            key: "Codec".to_owned(),
            value: track.codec.short_name().to_owned(),
        },
        SummaryRow {
            key: "Timescale".to_owned(),
            value: format!("{} Hz", track.timescale),
        },
    ];
    if let (Some(w), Some(h)) = (track.width, track.height) {
        rows.push(SummaryRow {
            key: "Dimensions".to_owned(),
            value: format!("{w} × {h}"),
        });
    }
    if let Some(sr) = track.sample_rate {
        rows.push(SummaryRow {
            key: "Audio Params".to_owned(),
            value: format!("{sr} Hz · {} ch", track.channels.unwrap_or(0)),
        });
    }
    StageDataKind::Config {
        title: format!("Track Config · {}", track.label),
        subtitle: track.codec.short_name().to_owned(),
        sections: vec![SummarySection {
            title: "Track Parameters".to_owned(),
            rows,
        }],
        sub_units: Vec::new(),
    }
}

fn project_frame_stage(session: &AnalysisSession, frame_id: FrameId) -> StageDataKind {
    let Some(frame) = session.frame(frame_id) else {
        return StageDataKind::Empty {
            hint: "Select a frame from Timeline or List",
        };
    };
    let track = session.track(frame.track_id);

    match frame.kind {
        FrameKind::VideoKey | FrameKind::VideoDelta => StageDataKind::Video {
            frame_id,
            meta: VideoMetaSummary {
                codec: frame.codec.short_name().to_owned(),
                kind_badge: frame.kind.short_badge(),
                dimensions: track.and_then(|t| t.width.zip(t.height)),
                dts_ms: frame.dts_ms,
                pts_ms: frame.pts_ms,
                cts_ms: frame.cts_ms,
                byte_len: session.frame_byte_len(frame.id),
                gop_index: frame.gop_index,
            },
        },
        FrameKind::Audio => {
            let is_dtx = session.frame_byte_len(frame.id) <= 4
                || (frame.codec == CodecKind::Opus && session.frame_byte_len(frame.id) <= 8);
            let approx_kbps = frame
                .duration_ms
                .filter(|&d| d > 0)
                .map(|d| ((session.frame_byte_len(frame.id) as u64 * 8) / d as u64) as u32);
            let av_offset_ms = nearest_video_pts(session, frame.pts_ms)
                .map(|v_pts| frame.pts_ms.saturating_sub(v_pts));
            let envelope_window = build_audio_envelope_window(session, frame_id, 18);

            StageDataKind::Audio {
                frame_id,
                params: AudioMetaSummary {
                    codec: frame.codec.short_name().to_owned(),
                    sample_rate: track.and_then(|t| t.sample_rate),
                    channels: track.and_then(|t| t.channels),
                    dts_ms: frame.dts_ms,
                    pts_ms: frame.pts_ms,
                    duration_ms: frame.duration_ms,
                    byte_len: session.frame_byte_len(frame.id),
                    approx_kbps,
                    is_dtx,
                },
                av_offset_ms,
                envelope_window,
            }
        }
        FrameKind::Config => {
            let mut rows = vec![
                SummaryRow {
                    key: "Codec".to_owned(),
                    value: frame.codec.short_name().to_owned(),
                },
                SummaryRow {
                    key: "Track".to_owned(),
                    value: track
                        .map(|t| t.label.clone())
                        .unwrap_or_else(|| format!("#{}", frame.track_id.0)),
                },
                SummaryRow {
                    key: "DTS / PTS".to_owned(),
                    value: format!("{} ms / {} ms", frame.dts_ms, frame.pts_ms),
                },
                SummaryRow {
                    key: "Size".to_owned(),
                    value: format!(
                        "{} B (payload {} B)",
                        session.frame_byte_len(frame.id),
                        frame.payload_range.len()
                    ),
                },
            ];
            if let Some(t) = track {
                if let (Some(w), Some(h)) = (t.width, t.height) {
                    rows.push(SummaryRow {
                        key: "Picture".to_owned(),
                        value: format!("{w} × {h}"),
                    });
                }
                if let Some(sr) = t.sample_rate {
                    rows.push(SummaryRow {
                        key: "Audio Format".to_owned(),
                        value: format!("{sr} Hz · {} ch", t.channels.unwrap_or(0)),
                    });
                }
            }
            let sub_units = session
                .sub_units_of(frame_id)
                .into_iter()
                .filter(|s| s.inspect_target != InspectTarget::FlvTag)
                .map(|s| (s.id, s.label.clone()))
                .collect();

            StageDataKind::Config {
                title: format!(
                    "Decoder Config #{} · {}",
                    frame.index,
                    frame.codec.short_name()
                ),
                subtitle: frame.summary.clone(),
                sections: vec![SummarySection {
                    title: "Configuration Record".to_owned(),
                    rows,
                }],
                sub_units,
            }
        }
        FrameKind::Script | FrameKind::Signaling => {
            let script = frame.kind == FrameKind::Script;
            let protocol = frame.codec.short_name().to_owned();
            let headline = frame.summary.clone();
            let sections = vec![SummarySection {
                title: if script {
                    "Script Metadata"
                } else {
                    "Control Frame"
                }
                .into(),
                rows: vec![
                    SummaryRow {
                        key: "Frame Index".to_owned(),
                        value: format!("#{}", frame.index),
                    },
                    SummaryRow {
                        key: "Timestamp".to_owned(),
                        value: format!("DTS {} ms · PTS {} ms", frame.dts_ms, frame.pts_ms),
                    },
                    SummaryRow {
                        key: "Byte Range".to_owned(),
                        value: format!(
                            "0x{:06x}..0x{:06x} ({} B)",
                            frame.byte_range.start,
                            frame.byte_range.end,
                            session.frame_byte_len(frame.id)
                        ),
                    },
                ],
            }];
            if script {
                StageDataKind::Metadata {
                    label: "Container Meta",
                    protocol,
                    headline,
                    sections,
                }
            } else {
                StageDataKind::Signaling {
                    direction: SignalingDirection::NetworkPacket,
                    protocol,
                    headline,
                    sections,
                    preview: None,
                }
            }
        }
    }
}

fn project_sub_unit_stage(session: &AnalysisSession, su_id: SubUnitId) -> StageDataKind {
    let Some(sub) = session.sub_unit(su_id) else {
        return StageDataKind::Empty {
            hint: "Sub-unit not found",
        };
    };
    match sub.inspect_target {
        InspectTarget::H264Sps
        | InspectTarget::H264Pps
        | InspectTarget::H264AvccConfig
        | InspectTarget::HevcHvccConfig
        | InspectTarget::Av1SequenceHeader
        | InspectTarget::AacAudioSpecificConfig => StageDataKind::Config {
            title: sub.label.clone(),
            subtitle: format!(
                "Codec Config Sub-Unit · {} B (0x{:06x}..0x{:06x})",
                sub.byte_range.len(),
                sub.byte_range.start,
                sub.byte_range.end
            ),
            sections: vec![SummarySection {
                title: "Unit Location".to_owned(),
                rows: vec![
                    SummaryRow {
                        key: "Parent Frame".to_owned(),
                        value: format!("#{}", sub.frame_id.0),
                    },
                    SummaryRow {
                        key: "Size".to_owned(),
                        value: format!("{} B", sub.byte_range.len()),
                    },
                ],
            }],
            sub_units: vec![(sub.id, sub.label.clone())],
        },
        InspectTarget::SdpSession | InspectTarget::RtspRequest | InspectTarget::RtspResponse => {
            let preview = session
                .source
                .slice_bytes(sub.byte_range.clone())
                .ok()
                .and_then(|b| std::str::from_utf8(&b).ok().map(|s| s.to_owned()));
            StageDataKind::Signaling {
                direction: SignalingDirection::ServerToClient,
                protocol: analyzer_core::model::sub_unit_badge(&sub.kind).to_owned(),
                headline: sub.label.clone(),
                sections: vec![SummarySection {
                    title: "Signaling Payload".to_owned(),
                    rows: vec![SummaryRow {
                        key: "Size".to_owned(),
                        value: format!("{} B", sub.byte_range.len()),
                    }],
                }],
                preview: preview.map(|text| ("Message text", text)),
            }
        }
        _ => project_frame_stage(session, sub.frame_id),
    }
}

fn nearest_video_pts(session: &AnalysisSession, audio_pts: i64) -> Option<i64> {
    session
        .tracks
        .iter()
        .filter(|track| track.kind == analyzer_core::TrackKind::Video)
        .filter_map(|track| session.frame(session.nearest_presentation(track.id, audio_pts)?))
        .min_by_key(|frame| frame.pts_ms.abs_diff(audio_pts))
        .map(|frame| frame.pts_ms)
}

fn build_audio_envelope_window(
    session: &AnalysisSession,
    current_id: FrameId,
    half_span: usize,
) -> AudioEnvelopeWindow {
    let Some(current) = session.frame(current_id) else {
        return AudioEnvelopeWindow {
            bars: Vec::new(),
            current_pos: 0,
        };
    };
    let ids = session.track_frames(current.track_id);
    let center = ids.partition_point(|id| *id < current_id);
    let start = center.saturating_sub(half_span);
    let end = (center + half_span + 1).min(ids.len());
    let slice: Vec<_> = ids
        .range(start..end)
        .filter_map(|id| session.frame(*id))
        .filter(|f| f.kind == FrameKind::Audio)
        .collect();
    let pos = slice.partition_point(|f| f.id < current_id);
    let max_bytes = slice
        .iter()
        .map(|f| session.frame_byte_len(f.id))
        .max()
        .unwrap_or(1)
        .max(1);

    let bars = slice
        .iter()
        .map(|f| {
            let len = session.frame_byte_len(f.id);
            let is_dtx = len <= 4 || (f.codec == CodecKind::Opus && len <= 8);
            AudioEnvelopeBar {
                frame_id: f.id,
                dts_ms: f.dts_ms,
                energy: (len as f32 / max_bytes as f32).clamp(0.08, 1.0),
                is_dtx,
            }
        })
        .collect();

    AudioEnvelopeWindow {
        bars,
        current_pos: pos,
    }
}
