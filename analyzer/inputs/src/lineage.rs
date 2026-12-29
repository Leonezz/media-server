use crate::{MatroskaSession, Movie, OggSession, index::BuiltinSession};
use std::ops::Range;

use tokio_util::bytes::Bytes;

use crate::model::{AnalysisSession, FrameId, FrameKind, InspectTarget, SubUnitKind, TrackId};

use analyzer_core::lineage::*;
struct Resolver<'a>(&'a AnalysisSession);
impl std::ops::Deref for Resolver<'_> {
    type Target = AnalysisSession;
    fn deref(&self) -> &AnalysisSession {
        self.0
    }
}
impl LineageProvider for crate::index::SessionIndex {
    fn resolve(
        &self,
        session: &AnalysisSession,
        anchor: EntityAnchor,
        frame: Option<FrameId>,
    ) -> LineageStack {
        Resolver(session).resolve_lineage_for(anchor, frame)
    }
}
impl Resolver<'_> {
    pub fn resolve_lineage_for(
        &self,
        anchor: EntityAnchor,
        frame: Option<FrameId>,
    ) -> LineageStack {
        match anchor {
            EntityAnchor::ContainerHeader => self.resolve_container_header_lineage(),
            EntityAnchor::TrackTime { .. } => LineageStack::default(),
            EntityAnchor::SourceBytes(start) => {
                let Some((range, expected)) = self.source_gap(start) else {
                    return LineageStack::default();
                };
                if expected.is_some() {
                    self.container_bytes(
                        range,
                        crate::targets::FLV_PREVIOUS_TAG_SIZE,
                        "FLV".into(),
                        "FLV PreviousTagSize".into(),
                    )
                } else {
                    self.container_bytes(
                        range,
                        InspectTarget::RawBytes,
                        "RAW".into(),
                        "Unparsed source bytes".into(),
                    )
                }
            }
            EntityAnchor::TrackConfig(tid) => self.resolve_track_config_lineage(tid),
            EntityAnchor::Frame(fid) => self.resolve_frame_lineage(fid),
            EntityAnchor::SubUnit(su_id) => {
                let Some(sub) = self.sub_unit(su_id) else {
                    return LineageStack::default();
                };
                let mut stack = self.resolve_frame_lineage(sub.frame_id);
                if matches!(sub.kind, SubUnitKind::Packet { .. })
                    && let Some(slot) = stack
                        .slots
                        .iter_mut()
                        .find(|s| s.role == LayerRole::Transport)
                    && let Some(n) = slot
                        .siblings
                        .iter_mut()
                        .find(|n| n.byte_range == sub.byte_range)
                {
                    n.sub_unit_id = Some(sub.id);
                }
                for (slot_idx, slot) in stack.slots.iter_mut().enumerate() {
                    if let Some(sib_idx) = slot
                        .siblings
                        .iter()
                        .position(|n| n.sub_unit_id == Some(su_id))
                    {
                        slot.active_idx = sib_idx;
                        stack.active_slot = slot_idx;
                        break;
                    }
                }
                stack.align_packet_units();
                select_transport(&mut stack);
                stack
            }
            EntityAnchor::Packet(pkt_id) => {
                let Some(pkt) = self.packet(pkt_id) else {
                    return LineageStack::default();
                };
                if let Some(fid) = frame
                    .filter(|&f| pkt.all_frame_ids().any(|id| id == f))
                    .or(pkt.frame_id)
                {
                    let mut stack = self.resolve_frame_lineage(fid);
                    for (slot_idx, slot) in stack.slots.iter_mut().enumerate() {
                        if let Some(sib_idx) = slot
                            .siblings
                            .iter()
                            .position(|n| n.packet_id == Some(pkt_id))
                        {
                            slot.active_idx = sib_idx;
                            stack.active_slot = slot_idx;
                            stack.align_packet_units();
                            select_transport(&mut stack);
                            return stack;
                        }
                    }
                    // Prepend standalone packet slot if frame didn't include packets
                    let pkt_node = make_packet_node(self, pkt, pkt.byte_range.clone(), Some(fid));
                    stack.slots.insert(
                        0,
                        LineageSlot {
                            role: pkt_node.role,
                            active_idx: 0,
                            siblings: vec![pkt_node],
                        },
                    );
                    stack.active_slot = 0;
                    stack
                } else {
                    let pkt_node = make_packet_node(self, pkt, pkt.byte_range.clone(), None);
                    LineageStack {
                        slots: vec![LineageSlot {
                            role: pkt_node.role,
                            active_idx: 0,
                            siblings: vec![pkt_node],
                        }],
                        active_slot: 0,
                    }
                }
            }
            EntityAnchor::Transport(id) => {
                let Some(event) = self.transport_event(id) else {
                    return LineageStack::default();
                };
                let packet = self
                    .queries()
                    .related_packet(id)
                    .and_then(|id| self.packet(id));
                let (byte_range, backing, target, payload_kind) = if let Some(wire) = &event.wire {
                    (
                        0..wire.bytes.len(),
                        ByteBacking::Transport {
                            transport_id: id,
                            kind: wire.kind,
                            bytes: wire.bytes.clone(),
                        },
                        wire.kind.target,
                        wire.kind.payload_kind(&wire.bytes),
                    )
                } else if !event.byte_range.is_empty() {
                    (
                        event.byte_range.clone(),
                        ByteBacking::StreamSlice {
                            outer_range: event.byte_range.clone(),
                            layer_range: event.byte_range.clone(),
                        },
                        event.inspect_target,
                        self.syntax_profile(event.inspect_target).payload,
                    )
                } else {
                    return LineageStack::default();
                };
                LineageStack {
                    slots: vec![LineageSlot {
                        role: LayerRole::Transport,
                        active_idx: 0,
                        siblings: vec![LineageNode {
                            label: event.summary.clone(),
                            badge: event.protocol.clone(),
                            role: LayerRole::Transport,
                            byte_range,
                            backing,
                            target,
                            payload_kind,
                            frame_id: packet.and_then(|p| p.frame_id),
                            packet_id: packet.map(|p| p.id),
                            sub_unit_id: None,
                        }],
                    }],
                    active_slot: 0,
                }
            }
            EntityAnchor::Signaling(sig_id) => {
                let Some(sig) = self.signaling_event(sig_id) else {
                    return LineageStack::default();
                };
                let outer = sig.byte_range.clone();
                let (byte_range, backing, payload_kind) = if let Some((bytes, ranges)) = self
                    .builtin()
                    .and_then(|b| b.container_configs.mpegts.signaling_psi.get(&sig_id))
                {
                    (
                        0..bytes.len(),
                        ByteBacking::Reassembled {
                            bytes: bytes.clone(),
                            source_ranges: ranges.clone(),
                        },
                        self.syntax_profile(sig.inspect_target).payload,
                    )
                } else if !outer.is_empty() {
                    (
                        outer.clone(),
                        ByteBacking::StreamSlice {
                            outer_range: outer.clone(),
                            layer_range: outer.clone(),
                        },
                        self.syntax_profile(sig.inspect_target).payload,
                    )
                } else if let Some(bytes) = sig.redacted_frame() {
                    (
                        0..bytes.len(),
                        ByteBacking::Redacted {
                            bytes: bytes.clone(),
                        },
                        PayloadKind::Binary,
                    )
                } else if let Some(text) = sig.redacted_transcript() {
                    (
                        0..text.len(),
                        ByteBacking::Redacted {
                            bytes: Bytes::copy_from_slice(text.as_bytes()),
                        },
                        PayloadKind::TextUtf8,
                    )
                } else {
                    return LineageStack::default();
                };
                let mut slots = vec![LineageSlot {
                    role: LayerRole::Signaling,
                    active_idx: 0,
                    siblings: vec![LineageNode {
                        label: sig.summary.clone(),
                        badge: sig.protocol.clone(),
                        role: LayerRole::Signaling,
                        byte_range,
                        backing,
                        target: sig.inspect_target,
                        payload_kind,
                        frame_id: sig.frame_id,
                        packet_id: None,
                        sub_unit_id: None,
                    }],
                }];
                if let Some(fid) = sig.frame_id {
                    let sub_nodes: Vec<LineageNode> = self
                        .sub_units_of(fid)
                        .into_iter()
                        .filter(|s| s.byte_range != sig.byte_range)
                        .map(|sub| LineageNode {
                            label: sub.label.clone(),
                            badge: self.unit_profile(sub.kind).badge.to_owned(),
                            role: LayerRole::CodecUnit,
                            byte_range: sub.byte_range.clone(),
                            backing: ByteBacking::StreamSlice {
                                outer_range: outer.clone(),
                                layer_range: sub.byte_range.clone(),
                            },
                            target: sub.inspect_target,
                            payload_kind: self.syntax_profile(sub.inspect_target).payload,
                            frame_id: Some(fid),
                            packet_id: None,
                            sub_unit_id: Some(sub.id),
                        })
                        .collect();
                    if !sub_nodes.is_empty() {
                        slots.push(LineageSlot {
                            role: LayerRole::CodecUnit,
                            active_idx: 0,
                            siblings: sub_nodes,
                        });
                    }
                }
                LineageStack {
                    slots,
                    active_slot: 0,
                }
            }
            EntityAnchor::Issue(diag_id) => {
                let Some(issue) = self.diagnostics.get(diag_id.0 as usize) else {
                    return LineageStack::default();
                };
                if let Some(crate::DiagnosticEvidence::Container {
                    target, start, end, ..
                }) = issue.evidence
                {
                    return self.container_bytes(
                        start..end,
                        target,
                        self.format.short_label().to_owned(),
                        issue.title.clone(),
                    );
                }
                if let Some(pkt_id) = issue.packet_id {
                    self.resolve_lineage(EntityAnchor::Packet(pkt_id))
                } else if let Some(fid) = issue.frame_id {
                    self.resolve_lineage(EntityAnchor::Frame(fid))
                } else {
                    self.resolve_container_header_lineage()
                }
            }
        }
    }

    fn track_config_source(&self, tid: TrackId) -> Option<FrameId> {
        let frames = self.track_frames(tid);
        let Some(&config) = self.track_configs(tid).first() else {
            let id = *frames.first()?;
            return (self.format != crate::formats::MP4 || self.frame(id)?.kind != FrameKind::Unit)
                .then_some(id);
        };
        if !self.frame(config)?.byte_range.is_empty() {
            return Some(config);
        }

        // An in-band configuration is committed immediately before its sample.
        // Follow the binding only if the analyzer confirms a physical source.
        // A negotiated value or a different epoch cannot supply those bytes.
        let next = frames.partition_point(|&id| id <= config);
        let sample = self.frame(*frames.get(next)?)?;
        if self.sample_binding(sample).configuration != Some(config) {
            return None;
        }
        if let Some(parameters) = self.inband_vvc_parameters(sample.id) {
            return self
                .sub_unit(*parameters.first()?)
                .map(|unit| unit.frame_id);
        }
        self.audio_configuration(sample.id)
    }

    fn inband_vvc_parameters(&self, frame: FrameId) -> Option<&[crate::SubUnitId]> {
        use crate::ingest::elementary::{FrameSyntax, assemblies};
        // RTSP stores the de-packetized NALs in the media byte domain.
        // A negotiated configuration alone cannot populate these origins.
        if self.frame(frame)?.is_corrupted {
            return None;
        }
        if self.format != crate::formats::RTSP {
            crate::ingest::mpegts::vvc_source(self, frame)?;
        }
        let picture = assemblies(self)?.for_record(frame).next()?;
        match &picture.syntax {
            FrameSyntax::Vvc { parameters, .. } => parameters.as_deref(),
            _ => None,
        }
    }

    fn resolve_track_config_lineage(&self, tid: TrackId) -> LineageStack {
        // A synthesized configuration can name a prior parameter-only PES
        // or the following sample. Follow its producer's exact unit.
        if let Some(&config) = self.track_configs(tid).first()
            && self
                .frame(config)
                .is_some_and(|frame| frame.byte_range.is_empty())
            && let Some(unit) = self
                .presentation()
                .actions_for_record(config)
                .filter(|action| {
                    matches!(action.kind, crate::presentation::ActionKind::Configure(_))
                })
                .find_map(|action| action.units.first())
        {
            return self.resolve_lineage_for(EntityAnchor::SubUnit(*unit), None);
        }
        let mut stack = self
            .track_config_source(tid)
            .map(|id| self.resolve_frame_lineage(id))
            .unwrap_or_default();
        stack.select_preferred_role(LayerRole::CodecConfig);
        if let Some(frame) = stack.active_node().and_then(|n| n.frame_id)
            && let Some(parameters) = self.inband_vvc_parameters(frame)
            && let Some(slot) = stack.slots.get_mut(stack.active_slot)
            && let Some(index) = slot
                .siblings
                .iter()
                .position(|node| node.sub_unit_id == parameters.first().copied())
        {
            slot.active_idx = index;
            select_transport(&mut stack);
        }

        if let Some(packet) = self
            .matroska_track_packet(tid)
            .or_else(|| self.ogg_stream(tid).map(|t| t.beginning))
            .and_then(|id| self.packet(id))
        {
            if !stack
                .slots
                .iter()
                .any(|s| s.siblings.iter().any(|n| n.packet_id == Some(packet.id)))
            {
                stack.slots.insert(
                    0,
                    LineageSlot::single(make_packet_node(
                        self,
                        packet,
                        packet.byte_range.clone(),
                        None,
                    )),
                );
                stack.active_slot = 0;
            }
            return stack;
        }
        let Some((track, pkt)) = self
            .track(tid)
            .and_then(|track| Some((track, self.packet(track.init_packet?)?)))
        else {
            return if stack.slots.is_empty() {
                self.resolve_container_header_lineage()
            } else {
                stack
            };
        };
        // A config frame may already reference the moov packet. Keep that
        // association and never follow moov.frame_id into a different track.
        let has_moov = stack
            .slots
            .first()
            .and_then(LineageSlot::active_node)
            .is_some_and(|node| node.packet_id == Some(pkt.id));
        let outer = pkt.byte_range.clone();
        let mut boxes = Vec::new();
        if !has_moov {
            boxes.push(LineageSlot::single(make_packet_node(
                self,
                pkt,
                outer.clone(),
                None,
            )));
        }
        if let Some(info) = &track.container_info {
            // Each nested box needs a separate layer, so --layer can address it
            // even when the moov inspection tree hit its node budget.
            for (name, role, range) in [
                ("trak", LayerRole::Container, &info.trak_byte_range),
                ("stsd", LayerRole::CodecConfig, &info.stsd_byte_range),
            ] {
                let Some(range) = range
                    .as_ref()
                    .filter(|r| outer.start <= r.start && r.start < r.end && r.end <= outer.end)
                else {
                    continue;
                };
                boxes.push(LineageSlot::single(LineageNode {
                    label: format!("{} · {name} ({}B)", track.label, range.len()),
                    badge: name.to_ascii_uppercase(),
                    role,
                    byte_range: range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: outer.clone(),
                        layer_range: range.clone(),
                    },
                    target: crate::targets::ISOBMFF_BOX,
                    payload_kind: PayloadKind::Binary,
                    frame_id: None,
                    packet_id: Some(pkt.id),
                    sub_unit_id: None,
                }));
            }
        }
        // Keep the selected codec or frame layer when present. An unindexed
        // track starts on the most specific available box.
        if stack.slots.is_empty() {
            stack.active_slot = boxes.len().saturating_sub(1);
        } else {
            stack.active_slot += boxes.len();
        }
        let at = usize::from(has_moov);
        stack.slots.splice(at..at, boxes);
        stack
    }

    fn resolve_container_header_lineage(&self) -> LineageStack {
        let Some(range) = self.container_header_range.clone() else {
            return LineageStack::default();
        };
        let (target, badge, label) = match self.format {
            crate::formats::MATROSKA => (
                crate::targets::MATROSKA_RECORD,
                "EBML".to_owned(),
                "EBML Header".to_owned(),
            ),
            crate::formats::IVF => (
                crate::targets::IVF_HEADER,
                "IVF".to_owned(),
                "IVF Header".to_owned(),
            ),
            crate::formats::FLV => (
                crate::targets::FLV_HEADER,
                "HDR".to_owned(),
                "FLV Header".to_owned(),
            ),
            other => (
                InspectTarget::RawBytes,
                other.short_label().to_owned(),
                format!("{} Header", other.short_label()),
            ),
        };
        self.container_bytes(range, target, badge, label)
    }

    fn container_bytes(
        &self,
        range: Range<usize>,
        target: InspectTarget,
        badge: String,
        label: String,
    ) -> LineageStack {
        LineageStack {
            slots: vec![LineageSlot {
                role: LayerRole::Container,
                active_idx: 0,
                siblings: vec![LineageNode {
                    label,
                    badge,
                    role: LayerRole::Container,
                    byte_range: range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: range.clone(),
                        layer_range: range,
                    },
                    target,
                    payload_kind: self.syntax_profile(target).payload,
                    frame_id: None,
                    packet_id: None,
                    sub_unit_id: None,
                }],
            }],
            active_slot: 0,
        }
    }

    fn vvc_layers(
        &self,
        frame: &crate::MediaFrame,
        au: &crate::ingest::mpegts::VvcRecord,
        slots: &mut Vec<LineageSlot>,
    ) {
        let headers = au
            .pes
            .iter()
            .filter_map(|part| {
                let spec = &part.header;
                let packet = self.packet(spec.packet?)?;
                let sub = self.sub_unit(spec.unit)?;
                let backing = spec.backing(&self.source, packet.byte_range.clone()).ok()?;
                let byte_range = match &backing {
                    ByteBacking::Reassembled { bytes, .. } => 0..bytes.len(),
                    _ => spec.span.clone(),
                };
                Some(LineageNode {
                    label: sub.label.clone(),
                    badge: "PES".into(),
                    role: LayerRole::Container,
                    byte_range,
                    backing,
                    target: spec.target,
                    payload_kind: PayloadKind::Binary,
                    frame_id: Some(frame.id),
                    packet_id: spec.packet,
                    sub_unit_id: Some(spec.unit),
                })
            })
            .collect::<Vec<_>>();
        if !headers.is_empty() {
            slots.push(LineageSlot {
                role: LayerRole::Container,
                active_idx: 0,
                siblings: headers,
            });
        }
        if let Ok(bytes) = self.sample_bytes(frame, self.sample_byte_len(frame)) {
            slots.push(LineageSlot::single(LineageNode {
                label: format!("VVC AU #{} ({}B)", frame.index, bytes.len()),
                badge: "Annex B".into(),
                role: LayerRole::Frame,
                byte_range: 0..bytes.len(),
                backing: ByteBacking::Reassembled {
                    bytes,
                    source_ranges: au.payload.clone(),
                },
                target: crate::targets::ANNEX_B,
                payload_kind: PayloadKind::Binary,
                frame_id: Some(frame.id),
                packet_id: None,
                sub_unit_id: None,
            }));
        }
    }

    fn resolve_frame_lineage(&self, frame_id: FrameId) -> LineageStack {
        let Some(frame) = self.frame(frame_id) else {
            return LineageStack::default();
        };

        let outer = frame.byte_range.clone();
        let mut slots = Vec::new();
        let grouped_annex_b = self.format != crate::formats::MPEG_PS
            && self.format.uses_start_codes()
            && frame.packet_ids.len() > 1;

        // Slot 0: outer Container Frame or 1:N Transport Packets
        match self.format {
            _ if grouped_annex_b => {
                // The Annex B reader consumes one start code and one NAL.
                // Passing the whole AU would make all later NALs slice data.
                let siblings = self
                    .packets_of(frame_id)
                    .into_iter()
                    .map(|p| {
                        let mut node = make_packet_node(self, p, outer.clone(), Some(frame_id));
                        node.role = LayerRole::Frame;
                        node
                    })
                    .collect();
                // Start on the slice or parameter set, not a leading AUD/SEI.
                let active_idx = frame
                    .sub_units
                    .iter()
                    .position(|id| {
                        self.sub_unit(*id).is_some_and(|unit| {
                            !matches!(
                                unit.kind,
                                SubUnitKind::Tagged {
                                    schema: crate::units::H264_NALU,
                                    code: 6 | 9
                                } | SubUnitKind::Tagged {
                                    schema: crate::units::HEVC_NALU,
                                    code: 35..=63
                                }
                            )
                        })
                    })
                    .unwrap_or(0);
                slots.push(LineageSlot {
                    role: LayerRole::Frame,
                    active_idx,
                    siblings,
                });
            }
            crate::formats::FLV if self.origin != crate::SessionOrigin::LiveTransport => {
                slots.push(LineageSlot {
                    role: LayerRole::Frame,
                    active_idx: 0,
                    siblings: vec![LineageNode {
                        label: format!("FLV Tag #{}", frame.index),
                        badge: "FLV".to_owned(),
                        role: LayerRole::Frame,
                        byte_range: outer.clone(),
                        backing: ByteBacking::StreamSlice {
                            outer_range: outer.clone(),
                            layer_range: outer.clone(),
                        },
                        target: crate::targets::FLV_TAG,
                        payload_kind: PayloadKind::Binary,
                        frame_id: Some(frame_id),
                        packet_id: None,
                        sub_unit_id: None,
                    }],
                });
            }
            _ if self
                .builtin()
                .is_some_and(|s| s.container_configs.packet_units.is_some()) =>
            {
                let pkts = self.packets_of(frame_id);
                if !pkts.is_empty() {
                    let siblings: Vec<LineageNode> = pkts
                        .into_iter()
                        .map(|pkt| {
                            make_packet_node(self, pkt, pkt.byte_range.clone(), Some(frame_id))
                        })
                        .collect();
                    slots.push(LineageSlot {
                        role: siblings[0].role,
                        active_idx: 0,
                        siblings,
                    });
                } else {
                    slots.push(default_frame_slot(self, frame));
                }
            }
            _ => {
                slots.push(default_frame_slot(self, frame));
            }
        }

        // A grouped Annex B frame already has one packet node per NAL.
        // A duplicate transport slot would break the packet/codec pairing.
        if !grouped_annex_b
            && (self.origin == crate::SessionOrigin::LiveTransport
                || matches!(self.format, crate::formats::MP4 | crate::formats::MATROSKA))
            && !frame.packet_ids.is_empty()
        {
            let siblings = self
                .packets_of(frame_id)
                .into_iter()
                .map(|pkt| make_packet_node(self, pkt, pkt.byte_range.clone(), Some(frame_id)))
                .collect::<Vec<_>>();
            if let Some(first) = siblings.first()
                && !slots.iter().any(|slot| slot.role == first.role)
            {
                slots.insert(
                    0,
                    LineageSlot {
                        role: first.role,
                        active_idx: if self.format == crate::formats::MP4 {
                            siblings.len() - 1
                        } else {
                            0
                        },
                        siblings,
                    },
                );
            }
        }
        if let Some(au) = crate::ingest::mpegts::vvc_source(self, frame_id) {
            self.vvc_layers(frame, au, &mut slots);
        }
        let projection = crate::ingest::projected_units(self, frame);
        let physical_only = projection.is_none();
        if let Some(Ok(units)) = projection
            && !units.is_empty()
        {
            let role = if frame.kind == FrameKind::Config {
                LayerRole::CodecConfig
            } else {
                LayerRole::CodecUnit
            };
            let active_idx = self
                .picture_references(frame_id)
                .and_then(|picture| picture.slices.first())
                .and_then(|slice| {
                    units
                        .iter()
                        .position(|unit| unit.unit == Some(slice.sub_unit_id))
                })
                .or_else(|| {
                    crate::ingest::mpegts::vvc_source(self, frame_id)?;
                    let picture = crate::ingest::elementary::assemblies(self)?
                        .for_record(frame_id)
                        .next()?;
                    Some(picture.coded.start - picture.group.start)
                })
                .unwrap_or(0);
            let siblings = units
                .into_iter()
                .enumerate()
                .map(|(i, unit)| {
                    let indexed = unit.unit.and_then(|id| self.sub_unit(id));
                    let syntax = self.syntax_profile(unit.target);
                    let byte_range = match &unit.backing {
                        ByteBacking::StreamSlice { layer_range, .. } => layer_range.clone(),
                        ByteBacking::Reassembled { bytes, .. }
                        | ByteBacking::Decoded { bytes }
                        | ByteBacking::Redacted { bytes }
                        | ByteBacking::Transport { bytes, .. } => 0..bytes.len(),
                    };
                    let badge =
                        indexed.map_or(syntax.badge, |sub| self.unit_profile(sub.kind).badge);
                    LineageNode {
                        label: indexed.map_or_else(
                            || format!("{badge} #{i} ({}B)", byte_range.len()),
                            |s| s.label.clone(),
                        ),
                        badge: badge.to_owned(),
                        role,
                        byte_range,
                        backing: unit.backing,
                        target: unit.target,
                        payload_kind: syntax.payload,
                        frame_id: Some(frame_id),
                        packet_id: unit.packet,
                        sub_unit_id: unit.unit,
                    }
                })
                .collect();
            slots.push(LineageSlot {
                role,
                active_idx,
                siblings,
            });
        }
        // Packet records already appear in the transport slot.

        let inner_subs: Vec<_> = physical_only
            .then(|| self.sub_units_of(frame_id))
            .into_iter()
            .flatten()
            .filter(|s| {
                s.inspect_target != crate::targets::FLV_TAG
                    && !matches!(s.kind, SubUnitKind::Packet { .. })
            })
            .collect();
        // A raw frame and its sole indexed unit describe the same bytes.
        // Keep both navigation IDs on one layer.
        if let [sub] = inner_subs.as_slice()
            && let Some(slot) = slots.last_mut()
            && slot.role == LayerRole::Frame
            && let [node] = slot.siblings.as_mut_slice()
            && node.target == sub.inspect_target
            && node.byte_range == sub.byte_range
            && node.target != InspectTarget::RawBytes
        {
            node.sub_unit_id = Some(sub.id);
            node.badge = self.unit_profile(sub.kind).badge.to_owned();
            node.label.clone_from(&sub.label);
        } else if !inner_subs.is_empty() {
            let role = match frame.kind {
                FrameKind::Config => LayerRole::CodecConfig,
                FrameKind::Script if self.format.uses_start_codes() => LayerRole::CodecUnit,
                FrameKind::Signaling | FrameKind::Script => LayerRole::Signaling,
                _ => LayerRole::CodecUnit,
            };
            // Keep explicit sub-unit navigation intact. For a frame selection,
            // start on the indexed slice even when AUD/SEI or SPS/PPS precede it.
            let active_idx = if grouped_annex_b {
                slots[0].active_idx
            } else {
                self.picture_references(frame_id)
                    .and_then(|picture| picture.slices.first())
                    .and_then(|slice| inner_subs.iter().position(|s| s.id == slice.sub_unit_id))
                    .or_else(|| {
                        if self.format != crate::formats::RTSP || frame.codec != crate::codecs::VVC
                        {
                            return None;
                        }
                        let picture = crate::ingest::elementary::assemblies(self)?
                            .for_record(frame_id)
                            .next()?;
                        let first = self.sub_units.get(picture.coded.start)?.id;
                        inner_subs.iter().position(|s| s.id == first)
                    })
                    .unwrap_or(0)
            };
            let siblings = inner_subs
                .into_iter()
                .enumerate()
                .map(|(i, sub)| LineageNode {
                    label: sub.label.clone(),
                    badge: self.unit_profile(sub.kind).badge.to_owned(),
                    role,
                    byte_range: sub.byte_range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: outer.clone(),
                        layer_range: sub.byte_range.clone(),
                    },
                    target: sub.inspect_target,
                    payload_kind: self.syntax_profile(sub.inspect_target).payload,
                    frame_id: Some(frame_id),
                    packet_id: if grouped_annex_b {
                        frame.packet_ids.get(i).copied()
                    } else {
                        None
                    },
                    sub_unit_id: Some(sub.id),
                })
                .collect();
            slots.push(LineageSlot {
                role,
                active_idx,
                siblings,
            });
        }

        // Framed elementary streams already contain the nested codec tree.
        // Start at the complete frame unless the caller selected a sub-unit.
        let active_slot = if matches!(self.format, crate::formats::MP4 | crate::formats::MATROSKA) {
            slots
                .iter()
                .position(|slot| slot.role == LayerRole::Frame)
                .unwrap_or(0)
        } else if self.format.uses_start_codes() || self.format == crate::formats::IVF {
            0
        } else {
            slots.len().saturating_sub(1)
        };
        let mut stack = LineageStack { slots, active_slot };
        select_transport(&mut stack);
        stack
    }
}

fn select_transport(stack: &mut LineageStack) {
    if let Some(selected) = stack.active_node()
        && selected.role == LayerRole::Transport
        && let Some(packet) = selected.packet_id
    {
        let range = selected.byte_range.clone();
        let belongs = |node: &LineageNode| {
            node.packet_id == Some(packet)
                || matches!(&node.backing,
                ByteBacking::Reassembled { source_ranges, .. } if source_ranges.iter().any(|part|
                    range.start <= part.start && part.end <= range.end))
        };
        if let Some(units) = stack
            .slots
            .iter_mut()
            .find(|slot| matches!(slot.role, LayerRole::CodecUnit | LayerRole::CodecConfig))
            && !units.active_node().is_some_and(belongs)
            && let Some(index) = units.siblings.iter().position(belongs)
        {
            units.active_idx = index;
        }
    } else if let Some(packet) = stack.active_node().and_then(|node| node.packet_id)
        && let Some(transport) = stack
            .slots
            .iter_mut()
            .find(|slot| slot.role == LayerRole::Transport)
        && let Some(index) = transport
            .siblings
            .iter()
            .position(|node| node.packet_id == Some(packet))
    {
        transport.active_idx = index;
    }
    // Each PES starts in its own PUSI packet. Header-only packets and
    // continuation fragments still select that PES when changing layers.
    if let Some(packet) = stack.active_node().and_then(|node| node.packet_id)
        && let Some(headers) = stack.slots.iter_mut().find(|slot| {
            slot.role == LayerRole::Container
                && slot
                    .siblings
                    .first()
                    .is_some_and(|n| n.target == crate::targets::MPEGTS_PES_HEADER)
        })
    {
        headers.active_idx = headers
            .siblings
            .partition_point(|node| node.packet_id <= Some(packet))
            .saturating_sub(1);
    }
}

fn make_packet_node(
    session: &AnalysisSession,
    pkt: &crate::model::PacketRecord,
    outer: Range<usize>,
    frame_id: Option<FrameId>,
) -> LineageNode {
    let outer_range = if outer.is_empty() {
        pkt.byte_range.clone()
    } else {
        outer
    };
    LineageNode {
        label: if matches!(
            pkt.inspect_target,
            crate::targets::ISOBMFF_BOX
                | crate::targets::MATROSKA_RECORD
                | crate::targets::OGG_PAGE
        ) {
            pkt.summary.clone()
        } else {
            format!("{} #{}", pkt.protocol, pkt.index)
        },
        badge: pkt.protocol.clone(),
        role: if matches!(
            pkt.inspect_target,
            crate::targets::ISOBMFF_BOX
                | crate::targets::MATROSKA_RECORD
                | crate::targets::OGG_PAGE
        ) {
            LayerRole::Container
        } else {
            LayerRole::Transport
        },
        byte_range: pkt.byte_range.clone(),
        backing: ByteBacking::StreamSlice {
            outer_range,
            layer_range: pkt.byte_range.clone(),
        },
        target: pkt.inspect_target,
        payload_kind: session.syntax_profile(pkt.inspect_target).payload,
        frame_id,
        packet_id: Some(pkt.id),
        sub_unit_id: None,
    }
}

fn default_frame_slot(session: &AnalysisSession, frame: &crate::model::MediaFrame) -> LineageSlot {
    let packet = match frame.packet_ids.as_slice() {
        [id] => session.packet(*id).filter(|p| {
            p.byte_range == frame.byte_range
                && (crate::audio::by_target(p.inspect_target).is_some()
                    || matches!(
                        p.inspect_target,
                        crate::targets::ANNEX_B | crate::targets::IVF_FRAME
                    ))
        }),
        _ => None,
    };
    LineageSlot {
        role: LayerRole::Frame,
        active_idx: 0,
        siblings: vec![LineageNode {
            label: format!("Frame #{}", frame.index),
            badge: frame.codec.short_name().to_owned(),
            role: LayerRole::Frame,
            byte_range: frame.byte_range.clone(),
            backing: ByteBacking::StreamSlice {
                outer_range: frame.byte_range.clone(),
                layer_range: frame.byte_range.clone(),
            },
            target: if session.format == crate::formats::MP4 {
                session.mp4_inspect_target(frame)
            } else if session.format == crate::formats::MATROSKA {
                if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                    crate::targets::MATROSKA_SAMPLE
                } else {
                    frame
                        .sub_units
                        .first()
                        .and_then(|id| session.sub_unit(*id))
                        .filter(|u| u.byte_range == frame.byte_range)
                        .map_or(InspectTarget::RawBytes, |u| u.inspect_target)
                }
            } else {
                packet.map_or(InspectTarget::RawBytes, |p| p.inspect_target)
            },
            payload_kind: PayloadKind::Binary,
            frame_id: Some(frame.id),
            packet_id: packet.map(|p| p.id),
            sub_unit_id: None,
        }],
    }
}
