use crate::tr;
use analyzer_core::model::{
    AvcLuma, AvcSample, BlockDetails, HevcFilters, HevcSao, Prediction, VideoBlock,
};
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
    pub gop_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioMetaSummary {
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub duration_us: Option<u64>,
    pub byte_len: usize,
    pub approx_kbps: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalingDirection {
    ClientToServer,
    ServerToClient,
    LocalMeta,
    LocalFile,
    NetworkPacket,
}

impl SignalingDirection {
    pub fn badge(self) -> &'static str {
        match self {
            Self::ClientToServer => tr!(stage_outbound),
            Self::ServerToClient => tr!(stage_inbound),
            Self::LocalMeta => tr!(stage_container_metadata),
            Self::LocalFile => tr!(stage_local_file),
            Self::NetworkPacket => tr!(stage_network_control),
        }
    }
}

/// A packet without an assembled frame, container script and non-VCL
/// metadata have different evidence, even when the labels change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataKind {
    Packet,
    Container,
    Codec,
}

/// Pure-data projection driving stage presentation dispatch.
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
        nearest_video: Option<FrameId>,
    },
    Config {
        title: String,
        subtitle: String,
        sections: Vec<SummarySection>,
        sub_units: Vec<(SubUnitId, String)>,
    },
    Metadata {
        kind: MetadataKind,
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
    Empty {
        hint: &'static str,
    },
}

fn http_preview(record: &HttpRecord) -> Option<(&'static str, String)> {
    match record.kind {
        HttpPartKind::Request | HttpPartKind::Response => Some((
            tr!(stage_http_raw),
            std::str::from_utf8(&record.bytes).ok()?.to_owned(),
        )),
        HttpPartKind::Chunk => {
            // The rest can be binary media. Keep the size line and any extensions verbatim.
            let (line, _) = record.bytes.split_at_checked(record.data_range.start)?;
            let line = std::str::from_utf8(line).ok()?.strip_suffix("\r\n")?;
            Some((tr!(stage_chunk_header), line.to_owned()))
        }
        HttpPartKind::Body => None,
    }
}

fn project_transport(session: &AnalysisSession, id: TransportId) -> StageDataKind {
    let Some(event) = session.transport_event(id) else {
        return StageDataKind::Empty {
            hint: tr!(stage_missing_transport),
        };
    };
    let direction = match event.direction.as_str() {
        "Tx" | "TX" => tr!(stage_outbound),
        "Rx" | "RX" => tr!(stage_inbound),
        _ => tr!(stage_connection),
    };
    let http = event.http.as_ref();
    let size = event.wire_len();
    let mut rows = vec![
        SummaryRow {
            key: tr!(stage_arrival).into(),
            value: super::event_time(session, event.timestamp_us)
                .unwrap_or_else(|| tr!(stage_not_captured).into()),
        },
        SummaryRow {
            key: tr!(stage_record_size).into(),
            value: size.map_or_else(|| tr!(metadata_only).into(), |len| format!("{len} B")),
        },
    ];
    if let Some(record) = http
        && record.kind == HttpPartKind::Chunk
    {
        let payload = record.data_range.len();
        rows.push(SummaryRow {
            key: tr!(stage_chunk_data).into(),
            value: format!("{payload} B"),
        });
        rows.push(SummaryRow {
            key: tr!(stage_chunk_overhead).into(),
            value: format!("{} B", record.bytes.len().saturating_sub(payload)),
        });
    }
    StageDataKind::Transport {
        id,
        direction,
        protocol: event.protocol.clone(),
        headline: event.summary.clone(),
        sections: vec![SummarySection {
            title: tr!(stage_transport).into(),
            rows,
        }],
        preview: http.and_then(http_preview),
    }
}

/// Project an [`EntityAnchor`] into the primary stage presentation model.
pub fn project_stage_data(session: &AnalysisSession, anchor: EntityAnchor) -> StageDataKind {
    match anchor {
        EntityAnchor::ContainerHeader => project_container_header_stage(session),
        EntityAnchor::TrackTime { .. } => StageDataKind::Empty {
            hint: tr!(stage_track_gap),
        },
        EntityAnchor::SourceBytes(_) => StageDataKind::Empty {
            hint: tr!(stage_inspect_source),
        },
        EntityAnchor::TrackConfig(tid) => project_track_config_stage(session, tid),
        EntityAnchor::Frame(fid) => project_frame_stage(session, fid),
        EntityAnchor::SubUnit(su_id) => project_sub_unit_stage(session, su_id),
        EntityAnchor::Packet(pkt_id) => {
            if let Some(pkt) = session.packet(pkt_id) {
                if let Some(fid) = pkt.frame_id {
                    return project_frame_stage(session, fid);
                }
                return StageDataKind::Metadata {
                    kind: MetadataKind::Packet,
                    protocol: pkt.protocol.clone(),
                    headline: tr!(stage_packet, pkt.index, pkt.summary),
                    sections: vec![SummarySection {
                        title: tr!(stage_packet_info).to_owned(),
                        rows: vec![
                            SummaryRow {
                                key: tr!(stage_arrival).to_owned(),
                                value: if session.has_packet_arrivals {
                                    super::format_micros(pkt.arrival_us)
                                } else {
                                    tr!(stage_not_captured).into()
                                },
                            },
                            SummaryRow {
                                key: tr!(stage_sequence).to_owned(),
                                value: pkt
                                    .seq
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "—".to_owned()),
                            },
                            SummaryRow {
                                key: tr!(stage_byte_range).to_owned(),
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
                hint: tr!(stage_missing_packet),
            }
        }
        EntityAnchor::Transport(id) => project_transport(session, id),
        EntityAnchor::Signaling(sig_id) => {
            let Some(sig) = session.signaling_event(sig_id) else {
                return StageDataKind::Empty {
                    hint: tr!(stage_missing_signal),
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
                "FILE" => SignalingDirection::LocalFile,
                _ => SignalingDirection::NetworkPacket,
            };
            let (source, preview) = if let Some(text) = sig.redacted_transcript() {
                (
                    tr!(stage_redacted, text.len()),
                    Some((tr!(stage_redacted_offset), text.to_owned())),
                )
            } else if sig.byte_range.is_empty() {
                (tr!(metadata_only).to_owned(), None)
            } else {
                let label = match dir {
                    SignalingDirection::LocalMeta => tr!(stage_parsed_metadata),
                    SignalingDirection::LocalFile => tr!(stage_manifest),
                    _ => tr!(stage_message),
                };
                (
                    tr!(stage_source_bytes, sig.byte_range.len()),
                    session
                        .signaling_text(sig_id)
                        .map(|t| (label, t.to_owned())),
                )
            };
            StageDataKind::Signaling {
                direction: dir,
                protocol: sig.protocol.clone(),
                headline: sig.summary.clone(),
                sections: vec![SummarySection {
                    title: tr!(stage_signaling).to_owned(),
                    rows: vec![
                        SummaryRow {
                            key: tr!(stage_protocol).to_owned(),
                            value: sig.protocol.clone(),
                        },
                        if dir == SignalingDirection::LocalFile {
                            SummaryRow {
                                key: tr!(stage_source).to_owned(),
                                value: dir.badge().to_owned(),
                            }
                        } else {
                            SummaryRow {
                                key: tr!(stage_direction).to_owned(),
                                value: sig.direction.clone(),
                            }
                        },
                        SummaryRow {
                            key: tr!(stage_timestamp).to_owned(),
                            value: super::event_time(session, sig.timestamp_us)
                                .unwrap_or_else(|| tr!(stage_not_captured).into()),
                        },
                        SummaryRow {
                            key: tr!(stage_byte_source).to_owned(),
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
                    hint: tr!(stage_missing_issue),
                };
            };
            if let Some(fid) = issue.frame_id {
                project_frame_stage(session, fid)
            } else if let Some(pkt_id) = issue.packet_id {
                project_stage_data(session, EntityAnchor::Packet(pkt_id))
            } else {
                StageDataKind::Empty {
                    hint: tr!(stage_select_issue),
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
        .unwrap_or_else(|| tr!(stage_none).to_owned());

    let track_rows: Vec<SummaryRow> = session
        .tracks
        .iter()
        .map(|t| SummaryRow {
            key: tr!(stage_track_number, t.id.0),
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
        title: tr!(stage_container_header, session.format.short_label()),
        subtitle: tr!(
            stage_summary,
            session.name,
            session.summary.total_bytes,
            session.summary.frame_count,
            session.summary.duration_ms
        ),
        sections: vec![
            SummarySection {
                title: tr!(stage_container).to_owned(),
                rows: vec![
                    SummaryRow {
                        key: tr!(stage_format).to_owned(),
                        value: session.format.short_label().to_owned(),
                    },
                    SummaryRow {
                        key: tr!(stage_header_bytes).to_owned(),
                        value: range_str,
                    },
                    SummaryRow {
                        key: tr!(stage_packet_count).to_owned(),
                        value: session.summary.packet_count.to_string(),
                    },
                    SummaryRow {
                        key: tr!(stage_issues).to_owned(),
                        value: tr!(
                            stage_counts,
                            session.summary.error_count,
                            session.summary.warning_count
                        ),
                    },
                ],
            },
            SummarySection {
                title: tr!(stage_media_tracks).to_owned(),
                rows: track_rows,
            },
        ],
        sub_units: Vec::new(),
    }
}

fn audio_format(rate: u32, channels: Option<u16>) -> String {
    channels.map_or_else(
        || format!("{rate} Hz"),
        |count| tr!(stage_audio_config, rate, count),
    )
}

fn project_track_config_stage(session: &AnalysisSession, track_id: TrackId) -> StageDataKind {
    if let Some(&cfg) = session.track_configs(track_id).first() {
        return project_frame_stage(session, cfg);
    }
    let Some(track) = session.track(track_id) else {
        return StageDataKind::Empty {
            hint: tr!(stage_missing_track),
        };
    };
    let mut rows = vec![
        SummaryRow {
            key: tr!(stage_track).to_owned(),
            value: track.label.clone(),
        },
        SummaryRow {
            key: tr!(stage_codec).to_owned(),
            value: track.codec.short_name().to_owned(),
        },
        SummaryRow {
            key: tr!(stage_time_base).to_owned(),
            value: format!("{} Hz", track.timescale),
        },
    ];
    if let (Some(w), Some(h)) = (track.width, track.height) {
        rows.push(SummaryRow {
            key: tr!(stage_resolution).to_owned(),
            value: format!("{w} × {h}"),
        });
    }
    if let Some(sr) = track.sample_rate {
        rows.push(SummaryRow {
            key: tr!(stage_audio_parameters).to_owned(),
            value: audio_format(sr, track.channels),
        });
    }
    StageDataKind::Config {
        title: tr!(stage_track_config, track.label),
        subtitle: track.codec.short_name().to_owned(),
        sections: vec![SummarySection {
            title: tr!(stage_track_parameters).to_owned(),
            rows,
        }],
        sub_units: Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationBasis {
    Pts,
    Poc,
}

/// Indices into the caller's bounded, single-track sequence in decoding order.
/// A raw elementary stream has synthetic spacing, so only use its codec POC.
/// Keep the lane empty rather than guessing when the source gives no unique order.
pub fn project_reference_order(
    session: &AnalysisSession,
    decoded: &[FrameId],
) -> Option<(PresentationBasis, Vec<usize>)> {
    use analyzer_core::ClockDomain;

    let first = *decoded.first()?;
    if !decoded.windows(2).all(|pair| pair[0] < pair[1]) {
        return None;
    }
    let track = session.frame(first)?.track_id;
    if !decoded.iter().all(|&id| {
        session.frame(id).is_some_and(|f| {
            f.track_id == track && matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
        })
    }) {
        return None;
    }
    let mut keys = Vec::with_capacity(decoded.len());
    let basis = if let Some(clock) = session.frame_time(first)
        && matches!(
            clock.domain,
            ClockDomain::MediaPts { .. } | ClockDomain::RtpClock { .. }
        ) {
        for &id in decoded {
            let time = session.frame_time(id)?;
            if (time.domain, time.numerator, time.denominator)
                != (clock.domain, clock.numerator, clock.denominator)
            {
                return None;
            }
            keys.push((0, time.elapsed_ticks));
        }
        PresentationBasis::Pts
    } else {
        let mut epoch = 0usize;
        for &id in decoded {
            let picture = session.picture_references(id)?;
            if picture.skipped_rasl() {
                return None;
            }
            // A CRA can share a POC epoch with the preceding pictures.
            if picture.dpb.marking.resets_poc() {
                epoch += 1;
            }
            keys.push((epoch, i128::from(picture.poc)));
        }
        PresentationBasis::Poc
    };
    let mut order: Vec<_> = (0..decoded.len()).collect();
    order.sort_unstable_by_key(|&i| keys[i]);
    if order.windows(2).any(|pair| keys[pair[0]] == keys[pair[1]]) {
        return None;
    }
    Some((basis, order))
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
        tr!(
            block_slice,
            slice,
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
        return Some(tr!(block_no_refs, reason));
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
            tooltip: tr!(block_open, list, mv.dx, mv.dy),
        })
    });
    Some(VideoBlockProbe {
        summary,
        tooltip,
        slice: slice.sub_unit_id,
        motion,
    })
}

pub(super) fn avc_direction(mode: u8) -> Option<&'static str> {
    [
        tr!(dep_v),
        tr!(dep_h),
        "DC",
        tr!(block_down_left),
        tr!(block_down_right),
        tr!(block_vertical_right),
        tr!(block_horizontal_down),
        tr!(block_vertical_left),
        tr!(block_horizontal_up),
    ]
    .get(usize::from(mode))
    .copied()
}

fn describe_avc_sample(sample: AvcSample, label: &mut String, tooltip: &mut String) {
    let coded = |flag| {
        if flag {
            tr!(block_coded)
        } else {
            tr!(block_uncoded)
        }
    };
    match sample.luma {
        Some(AvcLuma::Uncoded) => label.push_str(tr!(block_no_y)),
        Some(AvcLuma::FourByFour { nonzero }) => {
            label.push_str(&tr!(block_nonzero, nonzero));
            tooltip.push_str(&tr!(block_luma_count, nonzero));
        }
        Some(AvcLuma::EightByEight { coded: present }) => {
            label.push_str(if present {
                tr!(block_y_coeffs)
            } else {
                tr!(block_no_y)
            });
            tooltip.push_str(&tr!(block_missing_count, coded(present)));
        }
        Some(AvcLuma::Intra16x16 {
            ac_nonzero,
            dc_coded,
        }) => {
            label.push_str(&format!(" · Y AC {ac_nonzero} · MB DC {}", coded(dc_coded)));
            tooltip.push_str(&tr!(block_ac, ac_nonzero, coded(dc_coded)));
        }
        None => tooltip.push_str(tr!(block_unknown_y)),
    }
    if let Some(mode) = sample.chroma_intra_mode
        && let Some(name) = ["DC", tr!(dep_h), tr!(dep_v), tr!(mv_plane)].get(usize::from(mode))
    {
        tooltip.push_str(&tr!(block_chroma_prediction, name, mode));
    }
    for (i, plane) in ["Cb", "Cr"].iter().enumerate() {
        tooltip.push_str(&tr!(
            block_chroma_ac,
            plane,
            sample.chroma_qp[i],
            sample.chroma_ac[i],
        ));
        if let Some(dc) = sample.chroma_dc {
            tooltip.push_str(&format!(" · MB DC {}", coded(dc[i])));
        }
    }
}

fn describe_hevc_filters(filters: HevcFilters, label: &mut String, tooltip: &mut String) {
    if filters.bypass {
        label.push_str(tr!(block_bypass));
        tooltip.push_str(tr!(block_bypass_hint));
    }
    if let Some(d) = filters.deblock {
        if !filters.bypass {
            label.push_str(&tr!(block_strength, d.left_bs, d.top_bs));
        }
        tooltip.push_str(&tr!(
            block_offsets,
            d.left_bs,
            d.top_bs,
            d.beta_offset_div2,
            d.tc_offset_div2
        ));
    } else {
        tooltip.push_str(tr!(block_deblock_off));
    }
    if filters.sao == [HevcSao::Off; 3] {
        tooltip.push_str(tr!(block_sao_off));
        return;
    }
    if !filters.bypass {
        label.push_str(" · SAO");
    }
    tooltip.push_str(tr!(block_sao));
    for (plane, sao) in ["Y", "Cb", "Cr"].into_iter().zip(filters.sao) {
        tooltip.push_str(&format!("\n{plane} · "));
        tooltip.push_str(&describe_sao(sao));
    }
}

pub(super) fn describe_sao(sao: HevcSao) -> String {
    match sao {
        HevcSao::Off => tr!(control_off).into(),
        HevcSao::Band { start, offsets } => tr!(block_start_band, start, offsets),
        HevcSao::Edge { class, offsets } => {
            let direction = match class {
                0 => tr!(block_horizontal),
                1 => tr!(block_vertical),
                2 => tr!(block_tl_br),
                3 => tr!(block_tr_bl),
                _ => tr!(block_unknown),
            };
            tr!(block_edge, class, direction, offsets)
        }
    }
}

fn describe(block: VideoBlock) -> (String, String) {
    let origin = tr!(
        block_origin,
        block.unit.x,
        block.unit.y,
        block.slice_qp_y,
        block.cell.x,
        block.cell.y
    );
    let size = block.unit_size;
    let mode = match block.mode {
        Prediction::Intra => tr!(mv_intra),
        Prediction::Inter => tr!(mv_inter),
        Prediction::Skip => tr!(block_skip),
        Prediction::Direct => tr!(block_direct),
        Prediction::Pcm => "PCM",
    };
    match block.details {
        BlockDetails::Avc {
            transform_8x8,
            cbp,
            cabac,
            sample,
        } => {
            let entropy = if cabac { "CABAC" } else { "CAVLC" };
            let mut label = format!("MB #{} · {size}×{size} · {mode}", block.address);
            let mut tooltip = format!("{entropy} · {origin}");
            if block.mode != Prediction::Pcm {
                if let Some(mode) = sample.and_then(|s| s.intra_mode)
                    && let Some(name) = avc_direction(mode)
                {
                    label.push_str(&format!(" {name}"));
                    tooltip.push_str(&tr!(block_prediction, name, mode));
                }
                label.push_str(&format!(" · QP {}", block.qp_y));
                if let Some(pattern) = cbp {
                    label.push_str(&format!(" · CBP {pattern:#04x}"));
                    let luma = pattern & 15;
                    tooltip.push_str(&tr!(block_pattern, luma, pattern >> 4));
                    if let Some(large) = transform_8x8 {
                        label.push_str(if large { " · Y 8×8" } else { " · Y 4×4" });
                        tooltip.push_str(tr!(block_y_hint));
                    }
                }
                if let Some(sample) = sample {
                    describe_avc_sample(sample, &mut label, &mut tooltip);
                }
            }
            (label, tooltip)
        }
        BlockDetails::Hevc {
            tile_id,
            intra_mode,
            luma_cbf,
            filters,
        } => {
            let mut label = format!("CTU #{} · CU {size}×{size} · {mode}", block.address);
            match intra_mode {
                Some(0) => label.push_str(tr!(block_planar)),
                Some(1) => label.push_str(" DC"),
                Some(n @ 2..=34) => label.push_str(&tr!(block_angular, n)),
                _ => {}
            }
            let grid_size = block.grid_size;
            let mut tooltip = tr!(block_tile, tile_id, grid_size, origin);
            if block.mode != Prediction::Pcm {
                label.push_str(&format!(" · QP {}", block.qp_y));
            }
            if let Some(coded) = luma_cbf {
                label.push_str(if coded {
                    tr!(block_y_coeffs)
                } else {
                    tr!(block_no_y)
                });
                tooltip.push_str(if coded {
                    tr!(block_present)
                } else {
                    tr!(block_absent)
                });
            }
            describe_hevc_filters(filters, &mut label, &mut tooltip);
            (label, tooltip)
        }
    }
}

fn frame_clocks(session: &AnalysisSession, frame: FrameId) -> String {
    let Some(time) = session.frame_time(frame) else {
        return tr!(stage_no_timestamp).into();
    };
    let pts = super::format_micros(time.micros());
    if let Some(dts) = session.decode_time_us(frame) {
        format!("DTS {} · PTS {pts}", super::format_micros(dts))
    } else {
        format!("PTS {pts}")
    }
}

fn project_frame_stage(session: &AnalysisSession, frame_id: FrameId) -> StageDataKind {
    let Some(frame) = session.frame(frame_id) else {
        return StageDataKind::Empty {
            hint: tr!(stage_select_frame),
        };
    };
    let track = session.track(frame.track_id);

    match frame.kind {
        FrameKind::VideoKey | FrameKind::VideoDelta => StageDataKind::Video {
            frame_id,
            meta: VideoMetaSummary {
                codec: frame.codec.short_name().to_owned(),
                kind_badge: super::frame_badge(session, frame),
                dimensions: track.and_then(|t| t.width.zip(t.height)),
                gop_index: frame.gop_index,
            },
        },
        FrameKind::Audio => {
            let duration_us = session.audio_duration_us(frame_id);
            let approx_kbps = duration_us.filter(|&d| d > 0).and_then(|d| {
                u32::try_from((session.frame_byte_len(frame.id) as u64).saturating_mul(8000) / d)
                    .ok()
            });
            let nearest = session
                .has_decode_clock()
                .then(|| nearest_video_pts(session, frame.pts_ms))
                .flatten();
            let av_offset_ms = nearest.map(|(_, v_pts)| frame.pts_ms.saturating_sub(v_pts));

            StageDataKind::Audio {
                frame_id,
                params: AudioMetaSummary {
                    codec: frame.codec.short_name().to_owned(),
                    sample_rate: track.and_then(|t| t.sample_rate),
                    channels: track.and_then(|t| t.channels),
                    duration_us,
                    byte_len: session.frame_byte_len(frame.id),
                    approx_kbps,
                },
                av_offset_ms,
                nearest_video: nearest.map(|(id, _)| id),
            }
        }
        FrameKind::Config => {
            let mut rows = vec![
                SummaryRow {
                    key: tr!(stage_codec).to_owned(),
                    value: frame.codec.short_name().to_owned(),
                },
                SummaryRow {
                    key: tr!(stage_track).to_owned(),
                    value: track
                        .map(|t| t.label.clone())
                        .unwrap_or_else(|| format!("#{}", frame.track_id.0)),
                },
                SummaryRow {
                    key: tr!(stage_media_time).to_owned(),
                    value: frame_clocks(session, frame_id),
                },
                SummaryRow {
                    key: tr!(stage_size).to_owned(),
                    value: tr!(
                        stage_payload,
                        session.frame_byte_len(frame.id),
                        frame.payload_range.len()
                    ),
                },
            ];
            if let Some(t) = track {
                if let (Some(w), Some(h)) = (t.width, t.height) {
                    rows.push(SummaryRow {
                        key: tr!(stage_resolution).to_owned(),
                        value: format!("{w} × {h}"),
                    });
                }
                if let Some(sr) = t.sample_rate {
                    rows.push(SummaryRow {
                        key: tr!(stage_audio_format).to_owned(),
                        value: audio_format(sr, t.channels),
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
                title: tr!(stage_decoder_config, frame.index, frame.codec.short_name()),
                subtitle: frame.summary.clone(),
                sections: vec![SummarySection {
                    title: tr!(stage_config_record).to_owned(),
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
                    tr!(stage_non_vcl)
                } else if script {
                    tr!(stage_script)
                } else {
                    tr!(stage_control)
                }
                .into(),
                rows: vec![
                    SummaryRow {
                        key: tr!(stage_record_number).to_owned(),
                        value: format!("#{}", frame.index),
                    },
                    SummaryRow {
                        key: tr!(stage_timestamp).to_owned(),
                        value: frame_clocks(session, frame_id),
                    },
                    SummaryRow {
                        key: tr!(stage_byte_range).to_owned(),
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
                    kind: if codec_meta {
                        MetadataKind::Codec
                    } else {
                        MetadataKind::Container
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
            hint: tr!(stage_missing_unit),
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
        | InspectTarget::OpusSpecificBox
        | InspectTarget::VpCodecConfig
        | InspectTarget::IvfHeader
        | InspectTarget::AacAudioSpecificConfig => StageDataKind::Config {
            title: sub.label.clone(),
            subtitle: tr!(
                stage_config_unit,
                sub.byte_range.len(),
                sub.byte_range.start,
                sub.byte_range.end
            ),
            sections: vec![SummarySection {
                title: tr!(stage_unit_location).to_owned(),
                rows: vec![
                    SummaryRow {
                        key: tr!(stage_owner_record).to_owned(),
                        value: format!("#{}", sub.frame_id.0),
                    },
                    SummaryRow {
                        key: tr!(stage_size).to_owned(),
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
                    title: tr!(stage_signal_payload).to_owned(),
                    rows: vec![SummaryRow {
                        key: tr!(stage_size).to_owned(),
                        value: format!("{} B", sub.byte_range.len()),
                    }],
                }],
                preview: preview.map(|text| (tr!(stage_message), text)),
            }
        }
        _ => project_frame_stage(session, sub.frame_id),
    }
}

fn nearest_video_pts(session: &AnalysisSession, audio_pts: i64) -> Option<(FrameId, i64)> {
    session
        .tracks
        .iter()
        .filter(|track| track.kind == analyzer_core::TrackKind::Video)
        .filter_map(|track| session.frame(session.nearest_presentation(track.id, audio_pts)?))
        .min_by_key(|frame| frame.pts_ms.abs_diff(audio_pts))
        .map(|frame| (frame.id, frame.pts_ms))
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use analyzer_core::{ByteSource, InputFormat, demo};

    fn video(session: &AnalysisSession) -> Vec<FrameId> {
        session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect()
    }

    #[test]
    fn http_wire_size_includes_framing_without_inventing_an_arrival_time() {
        let mut session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let event = session
            .transport
            .iter()
            .find(|event| {
                event
                    .http
                    .as_ref()
                    .is_some_and(|r| r.kind == HttpPartKind::Chunk && !r.data_range.is_empty())
            })
            .unwrap();
        let id = event.id;
        let record = event.http.as_ref().unwrap();
        let wire = record.bytes.len();
        let data = record.data_range.len();
        assert_eq!(event.wire_len(), Some(wire));
        assert!(wire > data);
        let summary = |session: &AnalysisSession| {
            let StageDataKind::Transport { sections, .. } = project_transport(session, id) else {
                panic!("expected HTTP transport");
            };
            sections[0]
                .rows
                .iter()
                .map(|row| row.value.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            summary(&session),
            [
                "未采集".to_owned(),
                format!("{wire} B"),
                format!("{data} B"),
                format!("{} B", wire - data)
            ]
        );
        session.has_packet_arrivals = true;
        assert_eq!(summary(&session)[0], "0 ms");
    }

    #[test]
    fn open_gop_leading_pictures_precede_cra_and_idr_starts_a_new_order() {
        let bytes = include_bytes!("../../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("raw.h265", bytes.repeat(2).into());
        let session = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
        let ids = video(&session);
        assert_eq!(ids.len(), 20);
        let (basis, order) = project_reference_order(&session, &ids).unwrap();
        assert_eq!(basis, PresentationBasis::Poc);
        assert_eq!(&order[..10], &[0, 3, 2, 4, 1, 7, 6, 8, 5, 9]);
        assert!(order[10..].iter().all(|&i| i >= 10));
        let pocs = order
            .iter()
            .map(|&i| session.picture_references(ids[i]).unwrap().poc)
            .collect::<Vec<_>>();
        assert_eq!(pocs, (0..10).cycle().take(20).collect::<Vec<_>>());
        assert!(project_reference_order(&session, &[ids[1], ids[1]]).is_none());
        assert!(project_reference_order(&session, &[ids[0], ids[0]]).is_none());
        assert!(project_reference_order(&session, &[ids[1], ids[0]]).is_none());
        assert!(
            !session
                .picture_references(ids[5])
                .unwrap()
                .dpb
                .marking
                .resets_poc()
        );
        assert!(
            session
                .picture_references(ids[10])
                .unwrap()
                .dpb
                .marking
                .resets_poc()
        );
    }

    #[test]
    fn container_presentation_time_precedes_codec_order_and_ties_are_ambiguous() {
        let mut session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let ids = video(&session);
        session.frames[ids[0].0 as usize].pts_ms = 120;
        session.frames[ids[1].0 as usize].pts_ms = 90;
        assert_eq!(
            project_reference_order(&session, &ids[..2]),
            Some((PresentationBasis::Pts, vec![1, 0]))
        );
        session.frames[ids[1].0 as usize].pts_ms = 120;
        assert!(project_reference_order(&session, &ids[..2]).is_none());
    }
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
            cell: BlockRect {
                x: 8,
                y: 16,
                width: 4,
                height: 4,
            },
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
                sample: None,
            })
        };
        let (label, tooltip) = describe(mb(Some(0x23), Some(true)));
        assert_eq!(label, "MB #1 · 16×16 · 帧内 · QP 21 · CBP 0x23 · Y 8×8");
        assert!(tooltip.contains("亮度 0011 · 色度 2"));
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
    fn avc_probe_keeps_direction_counts_and_dc_scope_distinct() {
        let probe = |intra_mode, luma: Option<AvcLuma>| {
            let cabac = luma.is_some();
            sample(BlockDetails::Avc {
                cabac,
                cbp: cabac.then_some(0x2f),
                transform_8x8: luma.map(|v| matches!(v, AvcLuma::EightByEight { .. })),
                sample: Some(AvcSample {
                    intra_mode,
                    luma,
                    chroma_intra_mode: cabac.then_some(2),
                    chroma_qp: [19, 20],
                    chroma_ac: [2, 0],
                    chroma_dc: cabac.then_some([false, true]),
                }),
            })
        };
        let (label, tooltip) = describe(probe(Some(2), Some(AvcLuma::FourByFour { nonzero: 3 })));
        assert!(label.contains("帧内 DC"));
        assert!(label.contains("Y 非零 3"));
        assert!(tooltip.contains("4×4 采样位置 (8, 16)"));
        assert!(tooltip.contains("色度预测 · 垂直 (2)"));
        assert!(tooltip.contains("Cb · QP 19 · 4×4 非零 AC 2 · MB DC 未编码"));
        assert!(tooltip.contains("Cr · QP 20 · 4×4 非零 AC 0 · MB DC 已编码"));
        let (label, tooltip) =
            describe(probe(Some(8), Some(AvcLuma::EightByEight { coded: true })));
        assert!(label.contains("帧内 水平偏上"));
        assert!(label.ends_with("Y 8×8 · 有 Y 系数"));
        assert!(tooltip.contains("Y 8×8 · 已编码 · 数量未知"));
        let (label, _) = describe(probe(
            None,
            Some(AvcLuma::Intra16x16 {
                ac_nonzero: 0,
                dc_coded: true,
            }),
        ));
        assert!(label.contains("Y AC 0 · MB DC 已编码"));
        assert!(!label.contains("帧内 DC"));
        let (label, tooltip) = describe(probe(None, None));
        assert!(!label.contains("系数"));
        assert!(!tooltip.contains("MB DC"));
        assert!(!tooltip.contains("预测"));
    }

    #[test]
    fn hevc_probe_separates_local_bypass_from_ctu_filter_parameters() {
        let probe = |bypass| {
            sample(BlockDetails::Hevc {
                tile_id: 2,
                intra_mode: None,
                luma_cbf: None,
                filters: HevcFilters {
                    bypass,
                    deblock: Some(analyzer_core::model::HevcDeblock {
                        left_bs: 1,
                        top_bs: 2,
                        beta_offset_div2: -2,
                        tc_offset_div2: 1,
                    }),
                    sao: [
                        HevcSao::Band {
                            start: 12,
                            offsets: [2, 0, -1, 1],
                        },
                        HevcSao::Edge {
                            class: 3,
                            offsets: [3, 0, -2, -4],
                        },
                        HevcSao::Off,
                    ],
                },
            })
        };
        let (label, tooltip) = describe(probe(false));
        assert!(label.ends_with("bS 左 1 上 2 · SAO"));
        assert!(tooltip.contains("左 1 · 上 2"));
        assert!(tooltip.contains("β 偏移 ÷ 2 -2 · tC 偏移 ÷ 2 +1"));
        assert!(tooltip.contains("Y · 起始带 12 · [2, 0, -1, 1]"));
        assert!(tooltip.contains("Cb · 边缘分类 3（右上至左下） · [3, 0, -2, -4]"));
        assert!(tooltip.ends_with("Cr · 关闭"));
        let (label, tooltip) = describe(probe(true));
        assert!(label.ends_with("跳过滤波"));
        assert!(!label.contains("SAO"));
        assert!(tooltip.contains("跳过 CTU 滤波"));
        assert!(tooltip.contains("Y · 起始带 12"));
    }

    #[test]
    fn hevc_probe_distinguishes_unknown_state_from_planar_and_zero_coefficients() {
        let cu = |intra_mode, luma_cbf| {
            sample(BlockDetails::Hevc {
                tile_id: 2,
                intra_mode,
                luma_cbf,
                filters: HevcFilters::default(),
            })
        };
        let (label, tooltip) = describe(cu(Some(0), Some(false)));
        assert!(label.contains("帧内 平面 · QP 21 · 无 Y 系数"));
        assert!(tooltip.contains("4×4 采样位置 (8, 16)"));
        assert!(tooltip.contains("已关闭去块滤波\nCTU 已关闭 SAO"));
        assert!(
            describe(cu(Some(1), Some(true)))
                .0
                .contains("帧内 DC · QP 21 · 有 Y 系数")
        );
        assert!(describe(cu(Some(34), None)).0.contains("角度 34"));
        assert!(describe(cu(None, None)).0.ends_with("帧内 · QP 21"));
    }

    #[test]
    fn motion_uses_the_indexed_slice_and_preserves_missing_slots() {
        let mut block = sample(BlockDetails::Avc {
            cabac: true,
            transform_8x8: None,
            cbp: None,
            sample: None,
        });
        let mv = MotionVector {
            dx: 3,
            dy: -4,
            ref_idx: 1,
        };
        block.motion = [Some(mv), Some(mv)];
        let picture = PictureReferences {
            dpb: Default::default(),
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
