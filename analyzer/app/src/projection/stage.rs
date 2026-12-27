use std::borrow::Cow;

use analyzer_core::{
    AnalysisSession, EntityAnchor, FrameId, FrameKind, LineageStack, PictureReferences,
    SliceReferences, SnapshotVec, SubUnitId, TrackId, TransportId, WireLayout, WireRecord,
};
use analyzer_playback::PictureHashCheck;
use analyzer_playback::model::{
    CoefficientSample, ComponentResidual, IntraDirection, LoopFilters, Prediction,
    SampleAdaptiveOffset, VideoBlock,
};
use rust_i18n::t;
use serde::{Deserialize, Serialize};

pub fn picture_hash_label(check: &PictureHashCheck) -> String {
    match check {
        PictureHashCheck::Compared { method, .. } if check.is_verified() => {
            t!("picture_hash_verified", method = method.label()).into_owned()
        }
        PictureHashCheck::Compared { method, .. } => {
            let components = check
                .components()
                .filter_map(|(c, matches)| (!matches).then_some(c.label()))
                .collect::<Vec<_>>()
                .join(", ");
            t!(
                "picture_hash_mismatch",
                method = method.label(),
                components = components
            )
            .into_owned()
        }
        PictureHashCheck::Invalid(_) => t!("picture_hash_invalid").into_owned(),
        PictureHashCheck::Incomplete(_) => t!("picture_hash_incomplete").into_owned(),
        PictureHashCheck::Limit(_) => t!("picture_hash_limit").into_owned(),
        PictureHashCheck::Unsupported { hash_type } => {
            t!("picture_hash_unsupported", method = hash_type).into_owned()
        }
    }
}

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub programs: Vec<analyzer_core::AudioProgramInfo>,
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub duration_us: Option<u64>,
    pub byte_len: usize,
    pub approx_kbps: Option<u32>,
}

impl AudioMetaSummary {
    /// Preserve coded order and offer complete playback only when this
    /// programme has additional streams. A replacement need not add channels.
    pub fn program_entries(
        &self,
    ) -> impl Iterator<
        Item = (
            analyzer_playback::AudioProgram,
            &analyzer_core::AudioProgramInfo,
        ),
    > {
        use analyzer_playback::AudioProgram;
        self.programs.iter().flat_map(|info| {
            std::iter::once((AudioProgram::Independent(info.id), info)).chain(
                (info.dependent_substreams > 0).then_some((AudioProgram::Complete(info.id), info)),
            )
        })
    }

    pub fn program_choices(&self) -> impl Iterator<Item = analyzer_playback::AudioProgram> + '_ {
        self.program_entries().map(|(program, _)| program)
    }

    /// The primary channel count is not a fallback for a missing service.
    /// For complete programmes trust the decoder's routed output only.
    pub fn declared_channels(
        &self,
        program: Option<analyzer_playback::AudioProgram>,
    ) -> Option<u16> {
        match program {
            None => self.channels,
            Some(analyzer_playback::AudioProgram::Independent(id)) => self
                .programs
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.independent_channels),
            Some(analyzer_playback::AudioProgram::Complete(_)) => None,
        }
    }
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
    pub fn badge(self) -> Cow<'static, str> {
        match self {
            Self::ClientToServer => t!("stage_outbound"),
            Self::ServerToClient => t!("stage_inbound"),
            Self::LocalMeta => t!("stage_container_metadata"),
            Self::LocalFile => t!("stage_local_file"),
            Self::NetworkPacket => t!("stage_network_control"),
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
        direction: Cow<'static, str>,
        protocol: String,
        headline: String,
        sections: Vec<SummarySection>,
        preview: Option<(Cow<'static, str>, String)>,
    },
    Signaling {
        direction: SignalingDirection,
        protocol: String,
        headline: String,
        sections: Vec<SummarySection>,
        preview: Option<(Cow<'static, str>, String)>,
    },
    Empty {
        hint: Cow<'static, str>,
    },
}

fn wire_preview(record: &WireRecord) -> Option<(Cow<'static, str>, String)> {
    match record.kind.layout {
        WireLayout::Text => Some((
            t!("stage_wire_raw", protocol = record.kind.protocol),
            std::str::from_utf8(&record.bytes).ok()?.to_owned(),
        )),
        WireLayout::Framed { header_suffix } => {
            // The rest can be binary media. Keep the size line and any extensions verbatim.
            let (line, _) = record.bytes.split_at_checked(record.data_range.start)?;
            let line = std::str::from_utf8(line)
                .ok()?
                .strip_suffix(header_suffix)?;
            Some((t!("stage_chunk_header"), line.to_owned()))
        }
        WireLayout::Payload => None,
    }
}

fn project_transport(session: &AnalysisSession, id: TransportId) -> StageDataKind {
    let Some(event) = session.transport_event(id) else {
        return StageDataKind::Empty {
            hint: t!("stage_missing_transport"),
        };
    };
    let direction = match event.direction.as_str() {
        "Tx" | "TX" => t!("stage_outbound"),
        "Rx" | "RX" => t!("stage_inbound"),
        _ => t!("stage_connection"),
    };
    let wire = event.wire.as_ref();
    let size = event.wire_len();
    let mut rows = vec![
        SummaryRow {
            key: t!("stage_arrival").into(),
            value: super::event_time(session, event.timestamp_us)
                .unwrap_or_else(|| t!("stage_not_captured").into()),
        },
        SummaryRow {
            key: t!("stage_record_size").into(),
            value: size.map_or_else(|| t!("metadata_only").into(), |len| format!("{len} B")),
        },
    ];
    if let Some(record) = wire
        && matches!(record.kind.layout, WireLayout::Framed { .. })
    {
        let payload = record.data_range.len();
        rows.push(SummaryRow {
            key: t!("stage_chunk_data").into(),
            value: format!("{payload} B"),
        });
        rows.push(SummaryRow {
            key: t!("stage_chunk_overhead").into(),
            value: format!("{} B", record.bytes.len().saturating_sub(payload)),
        });
    }
    StageDataKind::Transport {
        id,
        direction,
        protocol: event.protocol.clone(),
        headline: event.summary.clone(),
        sections: vec![SummarySection {
            title: t!("stage_transport").into(),
            rows,
        }],
        preview: wire.and_then(wire_preview),
    }
}

/// Project an [`EntityAnchor`] into the primary stage presentation model.
pub fn project_stage_data(
    playback: analyzer_playback::Playback,
    session: &AnalysisSession,
    anchor: EntityAnchor,
) -> StageDataKind {
    match anchor {
        EntityAnchor::ContainerHeader => project_container_header_stage(session),
        EntityAnchor::TrackTime { .. } => StageDataKind::Empty {
            hint: t!("stage_track_gap"),
        },
        EntityAnchor::SourceBytes(_) => StageDataKind::Empty {
            hint: t!("stage_inspect_source"),
        },
        EntityAnchor::TrackConfig(tid) => project_track_config_stage(playback, session, tid),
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
                    headline: t!("stage_packet", packet = pkt.index, protocol = pkt.summary)
                        .into_owned(),
                    sections: vec![SummarySection {
                        title: t!("stage_packet_info").into_owned(),
                        rows: vec![
                            SummaryRow {
                                key: t!("stage_arrival").into_owned(),
                                value: if session.has_packet_arrivals {
                                    super::format_micros(pkt.arrival_us)
                                } else {
                                    t!("stage_not_captured").into()
                                },
                            },
                            SummaryRow {
                                key: t!("stage_sequence").into_owned(),
                                value: pkt
                                    .seq
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "—".to_owned()),
                            },
                            SummaryRow {
                                key: t!("stage_byte_range").into_owned(),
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
                hint: t!("stage_missing_packet"),
            }
        }
        EntityAnchor::Transport(id) => project_transport(session, id),
        EntityAnchor::Signaling(sig_id) => {
            let Some(sig) = session.signaling_event(sig_id) else {
                return StageDataKind::Empty {
                    hint: t!("stage_missing_signal"),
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
                    t!("stage_redacted", bytes = text.len()).into_owned(),
                    Some((t!("stage_redacted_offset"), text.to_owned())),
                )
            } else if let Some(bytes) = sig.redacted_frame() {
                (
                    t!("stage_redacted_frame", bytes = bytes.len()).into_owned(),
                    None,
                )
            } else if sig.byte_range.is_empty() {
                (t!("metadata_only").into_owned(), None)
            } else {
                let label = match dir {
                    SignalingDirection::LocalMeta => t!("stage_parsed_metadata"),
                    SignalingDirection::LocalFile => t!("stage_manifest"),
                    _ => t!("stage_message"),
                };
                (
                    t!("stage_source_bytes", bytes = sig.byte_range.len()).into_owned(),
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
                    title: t!("stage_signaling").into_owned(),
                    rows: vec![
                        SummaryRow {
                            key: t!("stage_protocol").into_owned(),
                            value: sig.protocol.clone(),
                        },
                        if dir == SignalingDirection::LocalFile {
                            SummaryRow {
                                key: t!("stage_source").into_owned(),
                                value: dir.badge().into_owned(),
                            }
                        } else {
                            SummaryRow {
                                key: t!("stage_direction").into_owned(),
                                value: sig.direction.clone(),
                            }
                        },
                        SummaryRow {
                            key: t!("stage_timestamp").into_owned(),
                            value: super::event_time(session, sig.timestamp_us)
                                .unwrap_or_else(|| t!("stage_not_captured").into()),
                        },
                        SummaryRow {
                            key: t!("stage_byte_source").into_owned(),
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
                    hint: t!("stage_missing_issue"),
                };
            };
            if let Some(fid) = issue.frame_id {
                project_frame_stage(session, fid)
            } else if let Some(pkt_id) = issue.packet_id {
                project_stage_data(playback, session, EntityAnchor::Packet(pkt_id))
            } else if let Some(analyzer_core::DiagnosticEvidence::Container { start, .. }) =
                issue.evidence
            {
                project_stage_data(playback, session, EntityAnchor::SourceBytes(start))
            } else {
                StageDataKind::Empty {
                    hint: t!("stage_select_issue"),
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
        .unwrap_or_else(|| t!("stage_none").into_owned());

    let track_rows: Vec<SummaryRow> = session
        .tracks
        .iter()
        .map(|t| SummaryRow {
            key: t!("stage_track_number", track = t.id.0).into_owned(),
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
        title: t!(
            "stage_container_header",
            format = session.format.short_label()
        )
        .into_owned(),
        subtitle: t!(
            "stage_summary",
            format = session.name,
            bytes = session.summary.total_bytes,
            records = session.summary.frame_count,
            duration = session.summary.duration_ms
        )
        .into_owned(),
        sections: vec![
            SummarySection {
                title: t!("stage_container").into_owned(),
                rows: vec![
                    SummaryRow {
                        key: t!("stage_format").into_owned(),
                        value: session.format.short_label().to_owned(),
                    },
                    SummaryRow {
                        key: t!("stage_header_bytes").into_owned(),
                        value: range_str,
                    },
                    SummaryRow {
                        key: t!("stage_packet_count").into_owned(),
                        value: session.summary.packet_count.to_string(),
                    },
                    SummaryRow {
                        key: t!("stage_diagnostics").into_owned(),
                        value: if session.summary.info_count > 0 {
                            t!(
                                "stage_counts_with_notes",
                                errors = session.summary.error_count,
                                warnings = session.summary.warning_count,
                                notes = session.summary.info_count
                            )
                            .into_owned()
                        } else {
                            t!(
                                "stage_counts",
                                errors = session.summary.error_count,
                                warnings = session.summary.warning_count
                            )
                            .into_owned()
                        },
                    },
                ],
            },
            SummarySection {
                title: t!("stage_media_tracks").into_owned(),
                rows: track_rows,
            },
        ],
        sub_units: Vec::new(),
    }
}

fn audio_format(rate: u32, channels: Option<u16>) -> String {
    channels.map_or_else(
        || format!("{rate} Hz"),
        |count| t!("stage_audio_config", rate = rate, channels = count).into_owned(),
    )
}

fn project_track_config_stage(
    playback: analyzer_playback::Playback,
    session: &AnalysisSession,
    track_id: TrackId,
) -> StageDataKind {
    let Some(track) = session.track(track_id) else {
        return StageDataKind::Empty {
            hint: t!("stage_missing_track"),
        };
    };
    if session.track_capabilities(track.id).is_none()
        && let Some(&cfg) = session.track_configs(track_id).first()
    {
        return project_frame_stage(session, cfg);
    }
    let mut rows = vec![
        SummaryRow {
            key: t!("stage_track").into_owned(),
            value: track.label.clone(),
        },
        SummaryRow {
            key: t!("stage_codec").into_owned(),
            value: track.codec.short_name().to_owned(),
        },
        SummaryRow {
            key: t!("stage_time_base").into_owned(),
            value: format!("{} Hz", track.timescale),
        },
    ];
    if let Some(source_id) = track.source_track_id {
        rows.push(SummaryRow {
            key: t!("stage_track_source_id").into_owned(),
            value: source_id.to_string(),
        });
    }
    if let Some(info) = &track.container_info {
        rows.push(SummaryRow {
            key: t!("stage_track_handler").into_owned(),
            value: info.handler_fourcc.clone(),
        });
        if let Some(entry) = &info.sample_entry_fourcc {
            rows.push(SummaryRow {
                key: t!("stage_track_sample_entry").into_owned(),
                value: entry.clone(),
            });
        }
        if let Some(oti) = info.esds_object_type_indication {
            rows.push(SummaryRow {
                key: t!("stage_track_oti").into_owned(),
                value: format!("0x{oti:02X}"),
            });
        }
        if let Some(lang) = &info.language {
            rows.push(SummaryRow {
                key: t!("stage_track_language").into_owned(),
                value: lang.clone(),
            });
        }
        if let Some(count) = info.declared_sample_count {
            rows.push(SummaryRow {
                key: t!("stage_track_samples").into_owned(),
                value: count.to_string(),
            });
        }
    }
    if let Some(caps) = session.track_capabilities(track.id) {
        let mut capability = if caps.indexed {
            t!("overview_track_indexed").into_owned()
        } else if caps.syntax_inspectable {
            t!("overview_track_syntax_only").into_owned()
        } else {
            t!("overview_track_not_indexed").into_owned()
        };
        if let Some(reason) = &caps.reason {
            capability.push_str(" · ");
            capability.push_str(&super::overview::format_track_capability_reason(reason));
        }
        rows.push(SummaryRow {
            key: t!("stage_track_capability").into_owned(),
            value: capability,
        });
        for (label, supported) in [
            (t!("stage_track_demux"), caps.demux_supported),
            (
                t!("stage_track_preview"),
                playback.can_preview(session, track.id),
            ),
        ] {
            rows.push(SummaryRow {
                key: label.into_owned(),
                value: if supported {
                    t!("stage_track_supported")
                } else {
                    t!("overview_unavailable")
                }
                .into_owned(),
            });
        }
    }
    if let (Some(w), Some(h)) = (track.width, track.height) {
        rows.push(SummaryRow {
            key: t!("stage_resolution").into_owned(),
            value: format!("{w} × {h}"),
        });
    }
    if let Some(sr) = track.sample_rate {
        rows.push(SummaryRow {
            key: t!("stage_audio_parameters").into_owned(),
            value: audio_format(sr, track.channels),
        });
    }
    StageDataKind::Config {
        title: t!("stage_track_config", codec = track.label).into_owned(),
        subtitle: track.codec.short_name().to_owned(),
        sections: vec![SummarySection {
            title: t!("stage_track_parameters").into_owned(),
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
        t!(
            "block_slice",
            details = slice,
            codec = self.picture,
            slice = index + 1,
            count = self.picture.slices.len()
        )
        .into_owned()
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
        .or_else(|| (stack.active_slot == 0 && !session.format.uses_start_codes()).then_some(0));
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
        return Some(t!("block_no_refs", reason = reason).into_owned());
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
        let frame = (*slice.lists[list].get(mv.slot())?)?;
        Some(MotionTarget {
            frame,
            label: format!(
                "L{list}[{}] ({:+}, {:+}) px",
                mv.slot(),
                mv.display_pixels()[0],
                mv.display_pixels()[1]
            ),
            tooltip: t!(
                "block_open",
                list = list,
                dx = mv.display_delta()[0],
                dy = mv.display_delta()[1]
            )
            .into_owned(),
        })
    });
    Some(VideoBlockProbe {
        summary,
        tooltip,
        slice: slice.sub_unit_id,
        motion,
    })
}

pub(super) fn direction(value: IntraDirection) -> Cow<'static, str> {
    use IntraDirection::*;
    match value {
        Vertical => t!("dep_v"),
        Horizontal => t!("dep_h"),
        Dc => "DC".into(),
        Plane => t!("mv_plane"),
        Planar => t!("mv_planar"),
        Angular => t!("mv_angular"),
        DownLeft => t!("block_down_left"),
        DownRight => t!("block_down_right"),
        VerticalRight => t!("block_vertical_right"),
        HorizontalDown => t!("block_horizontal_down"),
        VerticalLeft => t!("block_vertical_left"),
        HorizontalUp => t!("block_horizontal_up"),
    }
}

fn describe_coefficients(
    sample: CoefficientSample,
    modes: &[IntraDirection],
    grid: &str,
    label: &mut String,
    tooltip: &mut String,
) {
    let coded = |flag| {
        if flag {
            t!("block_coded")
        } else {
            t!("block_uncoded")
        }
    };
    match sample.luma {
        Some(ComponentResidual::Uncoded) => label.push_str(&t!("block_no_y")),
        Some(ComponentResidual::Nonzero4x4 { nonzero }) => {
            label.push_str(&t!("block_nonzero", count = nonzero));
            tooltip.push_str(&t!("block_luma_count", count = nonzero));
        }
        Some(ComponentResidual::Coded8x8 { coded: present }) => {
            label.push_str(&if present {
                t!("block_y_coeffs")
            } else {
                t!("block_no_y")
            });
            tooltip.push_str(&t!("block_missing_count", transform = coded(present)));
        }
        Some(ComponentResidual::GroupedDc {
            ac_nonzero,
            dc_coded,
        }) => {
            label.push_str(&format!(
                " · Y AC {ac_nonzero} · {grid} DC {}",
                coded(dc_coded)
            ));
            tooltip.push_str(&t!(
                "block_ac",
                coefficients = ac_nonzero,
                dc_group = coded(dc_coded)
            ));
        }
        None => tooltip.push_str(&t!("block_unknown_y")),
    }
    let Some(chroma) = sample.chroma else {
        return;
    };
    if let Some(mode) = chroma.intra_mode
        && let Some(name) = modes.get(usize::from(mode)).copied().map(direction)
    {
        tooltip.push_str(&t!(
            "block_chroma_prediction",
            direction = name,
            mode = mode
        ));
    }
    for (i, plane) in ["Cb", "Cr"].iter().enumerate() {
        let qp = chroma.qp[i];
        match chroma.residual[i] {
            ComponentResidual::GroupedDc {
                ac_nonzero,
                dc_coded,
            } => {
                tooltip.push_str(&t!(
                    "block_chroma_ac",
                    component = plane,
                    qp = qp,
                    coefficients = ac_nonzero
                ));
                tooltip.push_str(&format!(" · {grid} DC {}", coded(dc_coded)));
            }
            ComponentResidual::Coded8x8 { coded: present } => {
                tooltip.push_str(&format!("\n{plane} · QP {qp} · 8×8 · {}", coded(present)));
            }
            ComponentResidual::Nonzero4x4 { nonzero } => {
                tooltip.push_str(&t!(
                    "block_chroma_nonzero",
                    component = plane,
                    qp = qp,
                    count = nonzero
                ));
            }
            ComponentResidual::Uncoded => {
                tooltip.push_str(&format!("\n{plane} · QP {qp} · {}", coded(false)));
            }
        }
    }
}

fn describe_filters(grid: &str, filters: LoopFilters, label: &mut String, tooltip: &mut String) {
    if filters.bypass {
        label.push_str(&t!("block_bypass"));
        tooltip.push_str(&t!("block_bypass_hint", grid = grid));
    }
    if let Some(d) = filters.deblock {
        if !filters.bypass {
            label.push_str(&t!("block_strength", left = d.left_bs, top = d.top_bs));
        }
        tooltip.push_str(&t!("block_offsets", left = d.left_bs, top = d.top_bs, beta = d.beta_offset_div2 : {:+}, tc = d.tc_offset_div2 : {:+}));
    } else {
        tooltip.push_str(&t!("block_deblock_off"));
    }
    if filters.sao == [SampleAdaptiveOffset::Off; 3] {
        tooltip.push_str(&t!("block_sao_off", grid = grid));
        return;
    }
    if !filters.bypass {
        label.push_str(" · SAO");
    }
    tooltip.push_str(&t!("block_sao", grid = grid));
    for (plane, sao) in ["Y", "Cb", "Cr"].into_iter().zip(filters.sao) {
        tooltip.push_str(&format!("\n{plane} · "));
        tooltip.push_str(&describe_sao(sao));
    }
}

pub(super) fn describe_sao(sao: SampleAdaptiveOffset) -> String {
    match sao {
        SampleAdaptiveOffset::Off => t!("control_off").into(),
        SampleAdaptiveOffset::Band { start, offsets } => {
            t!("block_start_band", band = start, offsets = offsets : {:?}).into_owned()
        }
        SampleAdaptiveOffset::Edge { class, offsets } => {
            let direction = match class {
                0 => t!("block_horizontal"),
                1 => t!("block_vertical"),
                2 => t!("block_tl_br"),
                3 => t!("block_tr_bl"),
                _ => t!("block_unknown"),
            };
            t!("block_edge", class = class, direction = direction, offsets = offsets : {:?})
                .into_owned()
        }
    }
}

pub fn block_title(block: &VideoBlock) -> String {
    use analyzer_core::model::SampleRows;
    let name = format!("{} #{}", block.evidence.grid_label, block.address);
    match block.evidence.rows {
        SampleRows::Frame => name,
        SampleRows::TopField => format!("{name} · {}", t!("block_top_field")),
        SampleRows::BottomField => format!("{name} · {}", t!("block_bottom_field")),
    }
}

fn describe(block: VideoBlock) -> (String, String) {
    let origin = t!(
        "block_origin",
        x = block.unit.x,
        y = block.unit.y,
        qp = block.slice_qp_y,
        sample_x = block.cell.x,
        sample_y = block.cell.y
    )
    .into_owned();
    let size = block.unit_size;
    let mode = match block.mode {
        Prediction::Intra => t!("mv_intra"),
        Prediction::Inter => t!("mv_inter"),
        Prediction::Skip => t!("block_skip"),
        Prediction::Direct => t!("block_direct"),
        Prediction::Pcm => "PCM".into(),
        Prediction::Palette => t!("mv_palette"),
    };
    let evidence = block.evidence;
    let mut label = format!("{} · ", block_title(&block));
    if let Some(unit) = evidence.unit_label {
        label.push_str(unit);
        label.push(' ');
    }
    label.push_str(&format!("{size}×{size} · {mode}"));
    let mut tooltip = if let Some(tile) = evidence.tile {
        t!(
            "block_tile",
            tile = tile,
            grid = evidence.grid_label,
            size = block.grid_size,
            details = origin
        )
        .into_owned()
    } else {
        origin
    };
    if let Some(plane) = evidence.colour_plane {
        tooltip = format!("colour_plane_id {} · {tooltip}", plane as usize);
    }
    if let Some(group) = evidence.slice_group {
        tooltip = t!("block_slice_group", group = group, details = tooltip).into_owned();
    }
    if let Some(entropy) = evidence.entropy {
        tooltip = format!("{entropy} · {tooltip}");
    }
    if block.mode != Prediction::Pcm {
        if let Some(mode) = evidence.intra_mode
            && let Some(&value) = evidence.modes.luma.get(usize::from(mode))
        {
            let name = direction(value);
            if value == IntraDirection::Angular {
                label.push_str(&t!("block_angular", mode = mode));
            } else {
                label.push_str(&format!(" {name}"));
            }
            tooltip.push_str(&t!("block_prediction", direction = name, mode = mode));
        }
        label.push_str(&format!(" · QP {}", block.qp_y));
        if let Some(pattern) = evidence.pattern {
            label.push_str(&format!(" · CBP {:#04x}", pattern.raw));
            if let Some(chroma) = pattern.chroma {
                tooltip.push_str(&t!("block_pattern", luma=pattern.luma : {:04b},chroma=chroma));
            } else {
                tooltip.push_str(&t!("block_single_pattern",mask=pattern.luma : {:04b}));
            }
        }
        if let Some(n) = evidence.transform_size {
            label.push_str(&format!(" · Y {n}×{n}"));
            tooltip.push_str(&t!("block_y_hint"));
        }
        if let Some(sample) = evidence.sample {
            describe_coefficients(
                sample,
                evidence.modes.chroma,
                evidence.grid_label,
                &mut label,
                &mut tooltip,
            );
        }
        if let Some(coded) = evidence.luma_coded {
            label.push_str(&if coded {
                t!("block_y_coeffs")
            } else {
                t!("block_no_y")
            });
            tooltip.push_str(&if coded {
                t!("block_present")
            } else {
                t!("block_absent")
            });
        }
    }
    if let Some(filters) = evidence.filters {
        describe_filters(evidence.grid_label, filters, &mut label, &mut tooltip);
    }
    (label, tooltip)
}

fn frame_clocks(session: &AnalysisSession, frame: FrameId) -> String {
    let Some(time) = session.frame_time(frame) else {
        return t!("stage_no_timestamp").into();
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
            hint: t!("stage_select_frame"),
        };
    };
    // Keep the selection and byte inspector on the physical sample. A
    // continuation shares the video stage of the picture it completes.
    let frame = session
        .presentation()
        .continuation_of(frame)
        .and_then(|owner| session.frame(owner))
        .unwrap_or(frame);
    let frame_id = frame.id;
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
            let properties = session.audio_properties(frame_id).unwrap_or_default();
            let approx_kbps = properties.bit_rate.map(|bps| bps / 1000).or_else(|| {
                let duration = duration_us.filter(|&d| d > 0)?;
                u32::try_from(
                    (session.sample_byte_len(frame) as u64).saturating_mul(8000) / duration,
                )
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
                    programs: properties.programs,
                    codec: frame.codec.short_name().to_owned(),
                    sample_rate: properties.sample_rate,
                    channels: properties.channels,
                    duration_us,
                    byte_len: session.sample_byte_len(frame),
                    approx_kbps,
                },
                av_offset_ms,
                nearest_video: nearest.map(|(id, _)| id),
            }
        }
        FrameKind::Config => {
            let mut rows = vec![
                SummaryRow {
                    key: t!("stage_codec").into_owned(),
                    value: frame.codec.short_name().to_owned(),
                },
                SummaryRow {
                    key: t!("stage_track").into_owned(),
                    value: track
                        .map(|t| t.label.clone())
                        .unwrap_or_else(|| format!("#{}", frame.track_id.0)),
                },
                SummaryRow {
                    key: t!("stage_media_time").into_owned(),
                    value: frame_clocks(session, frame_id),
                },
                SummaryRow {
                    key: t!("stage_size").into_owned(),
                    value: t!(
                        "stage_payload",
                        bytes = session.frame_byte_len(frame.id),
                        payload = session.sample_byte_len(frame)
                    )
                    .into_owned(),
                },
            ];
            if let Some(t) = track {
                if let (Some(w), Some(h)) = (t.width, t.height) {
                    rows.push(SummaryRow {
                        key: t!("stage_resolution").into_owned(),
                        value: format!("{w} × {h}"),
                    });
                }
                if let Some(sr) = t.sample_rate {
                    rows.push(SummaryRow {
                        key: t!("stage_audio_format").into_owned(),
                        value: audio_format(sr, t.channels),
                    });
                }
            }
            let sub_units = session
                .sub_units_of(frame_id)
                .into_iter()
                .filter(|s| !session.syntax_profile(s.inspect_target).packet_envelope)
                .map(|s| (s.id, s.label.clone()))
                .collect();

            StageDataKind::Config {
                title: t!(
                    "stage_decoder_config",
                    index = frame.index,
                    codec = frame.codec.short_name()
                )
                .into_owned(),
                subtitle: frame.summary.clone(),
                sections: vec![SummarySection {
                    title: t!("stage_config_record").into_owned(),
                    rows,
                }],
                sub_units,
            }
        }
        FrameKind::Unit | FrameKind::Script | FrameKind::Signaling => {
            let script = frame.kind != FrameKind::Signaling;
            let codec_meta = script && session.format.uses_start_codes();
            let protocol = frame.codec.short_name().to_owned();
            let headline = frame.summary.clone();
            let sections = vec![SummarySection {
                title: if frame.kind == FrameKind::Unit {
                    t!("stage_source_unit")
                } else if codec_meta {
                    t!("stage_non_vcl")
                } else if script {
                    t!("stage_script")
                } else {
                    t!("stage_control")
                }
                .into(),
                rows: vec![
                    SummaryRow {
                        key: t!("stage_record_number").into_owned(),
                        value: format!("#{}", frame.index),
                    },
                    SummaryRow {
                        key: t!("stage_timestamp").into_owned(),
                        value: frame_clocks(session, frame_id),
                    },
                    SummaryRow {
                        key: t!("stage_byte_range").into_owned(),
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
            hint: t!("stage_missing_unit"),
        };
    };
    let profile = session.syntax_profile(sub.inspect_target);
    match profile.role {
        analyzer_core::RecordRole::Configuration => StageDataKind::Config {
            title: sub.label.clone(),
            subtitle: t!("stage_config_unit", size = sub.byte_range.len(), start = sub.byte_range.start : {:06x}, end = sub.byte_range.end : {:06x}).into_owned(),
            sections: vec![SummarySection {
                title: t!("stage_unit_location").into_owned(),
                rows: vec![
                    SummaryRow {
                        key: t!("stage_owner_record").into_owned(),
                        value: format!("#{}", sub.frame_id.0),
                    },
                    SummaryRow {
                        key: t!("stage_size").into_owned(),
                        value: format!("{} B", sub.byte_range.len()),
                    },
                ],
            }],
            sub_units: vec![(sub.id, sub.label.clone())],
        },
        analyzer_core::RecordRole::Signaling if profile.payload==analyzer_core::PayloadKind::TextUtf8 => {
            let preview = session
                .source
                .slice_bytes(sub.byte_range.clone())
                .ok()
                .and_then(|b| std::str::from_utf8(&b).ok().map(|s| s.to_owned()));
            StageDataKind::Signaling {
                direction: SignalingDirection::ServerToClient,
                protocol: session.unit_profile(sub.kind).badge.to_owned(),
                headline: sub.label.clone(),
                sections: vec![SummarySection {
                    title: t!("stage_signal_payload").into_owned(),
                    rows: vec![SummaryRow {
                        key: t!("stage_size").into_owned(),
                        value: format!("{} B", sub.byte_range.len()),
                    }],
                }],
                preview: preview.map(|text| (t!("stage_message"), text)),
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
    use analyzer_inputs::{ByteSource, demo};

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
                event.wire.as_ref().is_some_and(|r| {
                    matches!(r.kind.layout, WireLayout::Framed { .. }) && !r.data_range.is_empty()
                })
            })
            .unwrap();
        let id = event.id;
        let record = event.wire.as_ref().unwrap();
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
                "Not captured".to_owned(),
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
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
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
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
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

    use analyzer_playback::model::{BlockEvidence, CodedGroups, IntraModes};

    fn sample(evidence: BlockEvidence) -> VideoBlock {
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
            evidence,
        }
    }

    fn pattern(raw: u8) -> CodedGroups {
        CodedGroups {
            raw,
            luma: raw & 15,
            chroma: Some(raw >> 4),
        }
    }

    fn tiled() -> BlockEvidence {
        use IntraDirection::*;
        const MODES: [IntraDirection; 35] = {
            let mut modes = [Angular; 35];
            modes[0] = Planar;
            modes[1] = Dc;
            modes
        };
        BlockEvidence {
            grid_label: "CTU",
            unit_label: Some("CU"),
            tile: Some(2),
            modes: IntraModes {
                luma: &MODES,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn a_grid_can_expose_motion_without_any_coefficient_or_filter_data() {
        let grid = sample(BlockEvidence {
            grid_label: "Partition",
            ..Default::default()
        });
        let (label, tooltip) = describe(grid);
        assert_eq!(block_title(&grid), "Partition #1");
        assert_eq!(label, "Partition #1 · 16×16 · Intra · QP 21");
        assert!(!tooltip.contains("CTU"));
        assert!(!tooltip.contains("CAVLC"));
    }

    #[test]
    fn avc_transform_size_follows_the_decoded_flag() {
        let mb = |cbp: Option<u8>, transform_8x8: Option<bool>| {
            sample(BlockEvidence {
                grid_label: "MB",
                entropy: Some(if cbp.is_some() { "CABAC" } else { "CAVLC" }),
                transform_size: transform_8x8.map(|large| if large { 8 } else { 4 }),
                pattern: cbp.map(pattern),
                ..Default::default()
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
    fn avc_probe_keeps_direction_counts_and_dc_scope_distinct() {
        let probe = |intra_mode, luma: Option<ComponentResidual>| {
            let cabac = luma.is_some();
            use IntraDirection::*;
            sample(BlockEvidence {
                grid_label: "MB",
                entropy: Some(if cabac { "CABAC" } else { "CAVLC" }),
                pattern: cabac.then_some(pattern(0x2f)),
                transform_size: luma.map(|v| {
                    if matches!(v, ComponentResidual::Coded8x8 { .. }) {
                        8
                    } else {
                        4
                    }
                }),
                intra_mode,
                modes: IntraModes {
                    luma: &[
                        Vertical,
                        Horizontal,
                        Dc,
                        DownLeft,
                        DownRight,
                        VerticalRight,
                        HorizontalDown,
                        VerticalLeft,
                        HorizontalUp,
                    ],
                    chroma: &[Dc, Horizontal, Vertical, Plane],
                    ..Default::default()
                },
                sample: Some(CoefficientSample {
                    intra_mode,
                    luma,
                    chroma: cabac.then_some(analyzer_playback::model::ChromaSample {
                        intra_mode: Some(2),
                        qp: [19, 20],
                        residual: [
                            ComponentResidual::GroupedDc {
                                ac_nonzero: 2,
                                dc_coded: false,
                            },
                            ComponentResidual::GroupedDc {
                                ac_nonzero: 0,
                                dc_coded: true,
                            },
                        ],
                    }),
                }),
                ..Default::default()
            })
        };
        let (label, tooltip) = describe(probe(
            Some(2),
            Some(ComponentResidual::Nonzero4x4 { nonzero: 3 }),
        ));
        assert!(label.contains("Intra DC"));
        assert!(label.contains("Y nonzero 3"));
        assert!(tooltip.contains("4×4 sample at (8, 16)"));
        assert!(tooltip.contains("Chroma prediction · Vertical (2)"));
        assert!(tooltip.contains("Cb · QP 19 · 4×4 nonzero AC 2 · MB DC uncoded"));
        assert!(tooltip.contains("Cr · QP 20 · 4×4 nonzero AC 0 · MB DC coded"));
        let (label, tooltip) = describe(probe(
            Some(8),
            Some(ComponentResidual::Coded8x8 { coded: true }),
        ));
        assert!(label.contains("Intra Horizontal up"));
        assert!(label.ends_with("Y 8×8 · Y coeffs"));
        assert!(tooltip.contains("Y 8×8 · coded · Count unavailable"));
        let (label, _) = describe(probe(
            None,
            Some(ComponentResidual::GroupedDc {
                ac_nonzero: 0,
                dc_coded: true,
            }),
        ));
        assert!(label.contains("Y AC 0 · MB DC coded"));
        assert!(!label.contains("Intra DC"));
        let (label, tooltip) = describe(probe(None, None));
        assert!(!label.contains("coeffs"));
        assert!(!tooltip.contains("MB DC"));
        assert!(!tooltip.contains("prediction"));
    }

    #[test]
    fn shared_avc_pattern_has_independent_full_resolution_component_counts() {
        let mut block = sample(BlockEvidence {
            grid_label: "MB",
            pattern: Some(CodedGroups {
                raw: 5,
                luma: 5,
                chroma: None,
            }),
            sample: Some(CoefficientSample {
                intra_mode: None,
                luma: Some(ComponentResidual::Coded8x8 { coded: false }),
                chroma: Some(analyzer_playback::model::ChromaSample {
                    intra_mode: None,
                    qp: [16, 17],
                    residual: [
                        ComponentResidual::Coded8x8 { coded: true },
                        ComponentResidual::Coded8x8 { coded: false },
                    ],
                }),
            }),
            ..Default::default()
        });
        let (_, tooltip) = describe(block);
        assert!(tooltip.contains("Coded block pattern · 0101"));
        assert!(tooltip.contains("Cb · QP 16 · 8×8 · coded"));
        assert!(tooltip.contains("Cr · QP 17 · 8×8 · uncoded"));
        assert!(!tooltip.contains("Chroma 0"));
        assert!(!tooltip.contains("AC"));
        block.evidence.sample.as_mut().unwrap().chroma = None;
        let (_, tooltip) = describe(block);
        assert!(!tooltip.contains("Cb"));
        assert!(!tooltip.contains("Cr"));
    }

    #[test]
    fn hevc_probe_separates_local_bypass_from_ctu_filter_parameters() {
        let probe = |bypass| {
            sample(BlockEvidence {
                filters: Some(LoopFilters {
                    bypass,
                    deblock: Some(analyzer_playback::model::BoundaryStrengths {
                        left_bs: 1,
                        top_bs: 2,
                        beta_offset_div2: -2,
                        tc_offset_div2: 1,
                    }),
                    sao: [
                        SampleAdaptiveOffset::Band {
                            start: 12,
                            offsets: [2, 0, -1, 1],
                        },
                        SampleAdaptiveOffset::Edge {
                            class: 3,
                            offsets: [3, 0, -2, -4],
                        },
                        SampleAdaptiveOffset::Off,
                    ],
                }),
                ..tiled()
            })
        };
        let (label, tooltip) = describe(probe(false));
        assert!(label.ends_with("bS left 1 top 2 · SAO"));
        assert!(tooltip.contains("Left 1 · Top 2"));
        assert!(tooltip.contains("β offset ÷ 2 -2 · tC offset ÷ 2 +1"));
        assert!(tooltip.contains("Y · Start band 12 · [2, 0, -1, 1]"));
        assert!(tooltip.contains("Cb · Edge class 3 (top-right to bottom-left) · [3, 0, -2, -4]"));
        assert!(tooltip.ends_with("Cr · Off"));
        let (label, tooltip) = describe(probe(true));
        assert!(label.ends_with("Filters bypassed"));
        assert!(!label.contains("SAO"));
        assert!(tooltip.contains("bypasses the CTU filters"));
        assert!(tooltip.contains("Y · Start band 12"));
    }

    #[test]
    fn hevc_probe_distinguishes_unknown_state_from_planar_and_zero_coefficients() {
        let cu = |intra_mode, luma_cbf| {
            sample(BlockEvidence {
                intra_mode,
                luma_coded: luma_cbf,
                filters: Some(LoopFilters::default()),
                ..tiled()
            })
        };
        let (label, tooltip) = describe(cu(Some(0), Some(false)));
        assert!(label.contains("Intra Planar · QP 21 · No Y coeffs"));
        assert!(tooltip.contains("4×4 sample at (8, 16)"));
        assert!(tooltip.contains("Deblocking off\nCTU SAO off"));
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
        let mut block = sample(BlockEvidence {
            grid_label: "MB",
            entropy: Some("CABAC"),
            ..Default::default()
        });
        let mv = MotionVector {
            field: None,
            dx: 3,
            dy: -4,
            ref_idx: 1,
        };
        block.motion = [Some(mv), Some(mv)];
        let picture = PictureReferences {
            color: None,
            dpb: Default::default(),
            poc: 2,
            details: PictureDetails::FrameNumber {
                frame_num: 3,
                prediction_poc: 2,
            },
            is_reference: false,
            slices: vec![SliceReferences {
                field: None,
                sub_unit_id: SubUnitId(20),
                slice_type: SliceKind::B,
                colour_plane_id: None,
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
