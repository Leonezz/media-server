use analyzer_core::model::{BlockDetails, Prediction, VideoBlock};
use analyzer_core::{
    AnalysisSession, EntityAnchor, FrameId, FrameKind, HttpPartKind, HttpRecord, InspectTarget,
    LineageStack, PictureReferences, SliceReferences, SnapshotVec, SubUnitId, TrackId, TransportId,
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

/// A one-hop view of the selected picture. Forward slots belong to the
/// selected slice, while reverse links include every slice of later pictures.
/// Borrow both from the same snapshot so idle repaints never walk the stream.
pub struct ReferenceGraph<'a> {
    pub frame: FrameId,
    pub picture: &'a PictureReferences,
    pub slice_index: Option<usize>,
    pub dependents: &'a SnapshotVec<FrameId>,
    session: &'a AnalysisSession,
}

impl<'a> ReferenceGraph<'a> {
    pub fn slice(&self) -> Option<&'a SliceReferences> {
        self.picture.slices.get(self.slice_index?)
    }

    /// A later picture may mention this frame only in its second or later
    /// slice. Open the first matching slice so the reverse link is visible.
    pub fn dependent_target(&self, index: usize) -> Option<(FrameId, SubUnitId)> {
        let id = *self.dependents.get(index)?;
        let picture = self.session.picture_references(id)?;
        let slice = picture.slices.iter().find(|slice| {
            slice
                .lists
                .iter()
                .any(|list| list.contains(&Some(self.frame)))
        })?;
        Some((id, slice.sub_unit_id))
    }

    pub fn summary(&self) -> String {
        let (Some(index), Some(slice)) = (self.slice_index, self.slice()) else {
            return self.picture.to_string();
        };
        format!(
            "{} · Slice {}/{} · {slice}",
            self.picture,
            index + 1,
            self.picture.slices.len()
        )
    }
}

/// Resolve the current slice each time the user steps between sibling NALs.
/// The paired codec slot follows Annex B packet selection as well.
pub fn project_reference_graph<'a>(
    session: &'a AnalysisSession,
    frame_id: FrameId,
    stack: &LineageStack,
) -> Option<ReferenceGraph<'a>> {
    let picture = session.picture_references(frame_id)?;
    let selected = stack
        .slots
        .iter()
        .filter_map(|s| s.active_node())
        .find_map(|n| n.sub_unit_id);
    // A selected SEI or delimiter has no slice list of its own. For a
    // container tag, start with the first slice even if it follows an AUD.
    let slice_index = picture
        .slices
        .iter()
        .position(|s| Some(s.sub_unit_id) == selected)
        .or_else(|| (stack.active_slot == 0 && !session.format.is_annex_b()).then_some(0));
    Some(ReferenceGraph {
        frame: frame_id,
        picture,
        slice_index,
        dependents: session.reference_dependents(frame_id),
        session,
    })
}

pub fn project_video_references(
    session: &AnalysisSession,
    frame_id: FrameId,
    stack: &LineageStack,
) -> Option<String> {
    if let Some(reason) = session.reference_error(frame_id) {
        return Some(format!("References unavailable · {reason}"));
    }
    Some(project_reference_graph(session, frame_id, stack)?.summary())
}

/// One coding-unit readout. List slots stay in slice order even when an
/// unavailable candidate precedes the reference selected by the block.
pub struct VideoBlockProbe {
    pub summary: String,
    pub tooltip: String,
    pub slice: SubUnitId,
    pub motion: [Option<MotionTarget>; 2],
}

pub struct MotionTarget {
    pub frame: FrameId,
    pub label: String,
    pub tooltip: String,
}

pub fn project_video_block(
    picture: &PictureReferences,
    block: VideoBlock,
) -> Option<VideoBlockProbe> {
    let slice = picture.slices.get(block.slice_index)?;
    let (summary, tooltip) = describe(block);
    let motion = std::array::from_fn(|list| {
        let mv = block.motion[list]?;
        let frame = (*slice.lists[list].get(usize::from(mv.ref_idx))?)?;
        Some(MotionTarget {
            frame,
            label: format!(
                "L{list}[{}] ({:+}, {:+}) px",
                mv.ref_idx,
                f32::from(mv.dx) / 4.,
                f32::from(mv.dy) / 4.
            ),
            tooltip: format!(
                "Open actual L{list} reference · MV ({}, {}) in quarter pixels",
                mv.dx, mv.dy
            ),
        })
    });
    Some(VideoBlockProbe {
        summary,
        tooltip,
        slice: slice.sub_unit_id,
        motion,
    })
}

fn describe(block: VideoBlock) -> (String, String) {
    let origin = format!(
        "Origin ({}, {}) · Slice QP {}",
        block.unit.x, block.unit.y, block.slice_qp_y
    );
    let size = block.unit_size;
    let mode = match block.mode {
        Prediction::Intra => "Intra",
        Prediction::Inter => "Inter",
        Prediction::Skip => "Skip",
        Prediction::Direct => "Direct",
        Prediction::Pcm => "PCM",
    };
    match block.details {
        BlockDetails::Avc {
            transform_8x8,
            cbp,
            cabac,
        } => {
            let entropy = if cabac { "CABAC" } else { "CAVLC" };
            let mut label = format!("MB #{} · {size}×{size} · {mode}", block.address);
            let mut tooltip = format!("{entropy} · {origin}");
            if block.mode != Prediction::Pcm {
                label.push_str(&format!(" · QP {}", block.qp_y));
                if let Some(pattern) = cbp {
                    label.push_str(&format!(" · CBP {pattern:#04x}"));
                    let luma = pattern & 15;
                    tooltip.push_str(&format!(
                        "\nCoded block pattern · Luma {luma:04b} · Chroma {}",
                        pattern >> 4
                    ));
                    if let Some(large) = transform_8x8 {
                        label.push_str(if large { " · Y 8×8" } else { " · Y 4×4" });
                        tooltip.push_str("\nY indicates the luma transform size.");
                    }
                }
            }
            (label, tooltip)
        }
        BlockDetails::Hevc {
            tile_id,
            cell,
            intra_mode,
            luma_cbf,
        } => {
            let mut label = format!("CTU #{} · CU {size}×{size} · {mode}", block.address);
            match intra_mode {
                Some(0) => label.push_str(" Planar"),
                Some(1) => label.push_str(" DC"),
                Some(n @ 2..=34) => label.push_str(&format!(" Angular {n}")),
                _ => {}
            }
            let grid_size = block.grid_size;
            let mut tooltip = format!(
                "Tile {tile_id} · CTU {grid_size}×{grid_size} · {origin}\n4×4 sample at ({}, {})",
                cell.x, cell.y
            );
            if block.mode != Prediction::Pcm {
                label.push_str(&format!(" · QP {}", block.qp_y));
            }
            if let Some(coded) = luma_cbf {
                label.push_str(if coded {
                    " · Y coeffs"
                } else {
                    " · No Y coeffs"
                });
                tooltip.push_str(if coded {
                    "\nThe luma transform block at this sample has coded coefficients."
                } else {
                    "\nThe luma transform block at this sample has no coded coefficients."
                });
            }
            (label, tooltip)
        }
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
            let approx_kbps = frame
                .duration_ms
                .filter(|&d| d > 0)
                .map(|d| ((session.frame_byte_len(frame.id) as u64 * 8) / d as u64) as u32);
            let av_offset_ms = nearest_video_pts(session, frame.pts_ms)
                .map(|v_pts| frame.pts_ms.saturating_sub(v_pts));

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
                },
                av_offset_ms,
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
            let codec_meta = script && session.format.is_annex_b();
            let protocol = frame.codec.short_name().to_owned();
            let headline = frame.summary.clone();
            let sections = vec![SummarySection {
                title: if codec_meta {
                    "Non-VCL NAL units"
                } else if script {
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
                    label: if codec_meta {
                        "Codec Meta"
                    } else {
                        "Container Meta"
                    },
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
        | InspectTarget::Av1Config
        | InspectTarget::Av1SequenceHeader
        | InspectTarget::OpusHead
        | InspectTarget::IvfHeader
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

#[cfg(test)]
mod block_tests {
    use super::*;
    use analyzer_core::{
        PictureDetails, SliceKind,
        model::{BlockRect, MotionVector},
    };

    fn sample(details: BlockDetails) -> VideoBlock {
        let unit = BlockRect {
            x: 0,
            y: 16,
            width: 16,
            height: 16,
        };
        VideoBlock {
            address: 1,
            grid: unit,
            grid_size: 16,
            unit,
            unit_size: 16,
            mode: Prediction::Intra,
            slice_index: 0,
            qp_y: 21,
            slice_qp_y: 26,
            motion: [None; 2],
            details,
        }
    }

    #[test]
    fn avc_transform_size_follows_the_decoded_flag() {
        let mb = |cbp: Option<u8>, transform_8x8| {
            sample(BlockDetails::Avc {
                cabac: cbp.is_some(),
                transform_8x8,
                cbp,
            })
        };
        let (label, tooltip) = describe(mb(Some(0x23), Some(true)));
        assert_eq!(label, "MB #1 · 16×16 · Intra · QP 21 · CBP 0x23 · Y 8×8");
        assert!(tooltip.contains("Luma 0011 · Chroma 2"));
        assert!(describe(mb(Some(1), Some(false))).0.ends_with("Y 4×4"));
        assert!(describe(mb(Some(0x20), Some(true))).0.ends_with("Y 8×8"));
        assert!(!describe(mb(Some(1), None)).0.contains(" · Y "));
        let (label, tooltip) = describe(mb(None, None));
        assert!(tooltip.contains("CAVLC"));
        assert!(!label.contains("CBP"));
        let mut raw = mb(Some(0x2f), Some(false));
        raw.mode = Prediction::Pcm;
        assert_eq!(describe(raw).0, "MB #1 · 16×16 · PCM");
    }

    #[test]
    fn hevc_probe_distinguishes_unknown_state_from_planar_and_zero_coefficients() {
        let cu = |intra_mode, luma_cbf| {
            sample(BlockDetails::Hevc {
                tile_id: 2,
                cell: BlockRect {
                    x: 8,
                    y: 16,
                    width: 4,
                    height: 4,
                },
                intra_mode,
                luma_cbf,
            })
        };
        let (label, tooltip) = describe(cu(Some(0), Some(false)));
        assert!(label.contains("Intra Planar · QP 21 · No Y coeffs"));
        assert!(tooltip.contains("4×4 sample at (8, 16)"));
        assert!(
            describe(cu(Some(1), Some(true)))
                .0
                .contains("Intra DC · QP 21 · Y coeffs")
        );
        assert!(describe(cu(Some(34), None)).0.contains("Angular 34"));
        assert!(describe(cu(None, None)).0.ends_with("Intra · QP 21"));
    }

    #[test]
    fn motion_uses_the_indexed_slice_and_preserves_missing_slots() {
        let mut block = sample(BlockDetails::Avc {
            cabac: true,
            transform_8x8: None,
            cbp: None,
        });
        let mv = MotionVector {
            dx: 3,
            dy: -4,
            ref_idx: 1,
        };
        block.motion = [Some(mv), Some(mv)];
        let picture = PictureReferences {
            poc: 2,
            details: PictureDetails::Avc {
                frame_num: 3,
                prediction_poc: 2,
            },
            is_reference: false,
            slices: vec![SliceReferences {
                sub_unit_id: SubUnitId(20),
                slice_type: SliceKind::B,
                dependent: false,
                lists: [vec![None, Some(FrameId(7))], vec![Some(FrameId(5))]],
            }],
        };
        let probe = project_video_block(&picture, block).unwrap();
        assert_eq!(probe.slice, SubUnitId(20));
        let target = probe.motion[0].as_ref().unwrap();
        assert_eq!(target.frame, FrameId(7));
        assert_eq!(target.label, "L0[1] (+0.75, -1) px");
        assert!(probe.motion[1].is_none());
        block.slice_index = 1;
        assert!(project_video_block(&picture, block).is_none());
    }
}
