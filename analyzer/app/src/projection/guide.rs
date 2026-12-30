//! Optional, read-only explanations. Resolve them from the same selection
//! as the five views, including fields mounted inside a transport packet.
use std::borrow::Cow;

use analyzer_core::{
    DiagnosticEvidence, FieldExplanation, FieldMeasurement, FrameKind, LengthRead, StateOrigin,
};
use rust_i18n::t;
use wire_codec::{PayloadProgress, SyntaxValue};

use crate::{
    AnalysisView, AudioPlot, AudioScope, SessionState, TimelineAxisMode as Clock, TransportView,
    VideoComparison, format_micros, timing_window,
};

#[derive(Debug, PartialEq, Eq)]
pub struct ContextGuide {
    pub title: Cow<'static, str>,
    pub body: String,
}

fn guide(title: Cow<'static, str>, body: impl Into<String>) -> ContextGuide {
    ContextGuide {
        title,
        body: body.into(),
    }
}

impl SessionState {
    pub fn context_guide(&self) -> ContextGuide {
        match self.analysis_view {
            AnalysisView::Overview => self.source_guide(),
            AnalysisView::Timing => self.clock_guide(),
            AnalysisView::Bitstream => self.field_guide(),
            AnalysisView::Video => self.picture_guide(),
            AnalysisView::Audio => self.audio_guide(),
        }
    }

    fn source_guide(&self) -> ContextGuide {
        if let Some(coverage) = self.coverage {
            return guide(
                t!("guide_indexed"),
                if coverage.task.is_some() {
                    t!("guide_index_progress")
                } else {
                    t!("guide_index_stopped")
                },
            );
        }
        if let Some(boundary) = self.session.capture
            && boundary.first_rejected.is_some()
        {
            return guide(
                t!("guide_capture_limit"),
                t!("guide_capture_limit_help", count = boundary.accepted_inputs),
            );
        }
        if self.live.is_live {
            return guide(
                t!("guide_capture"),
                if self.live.paused {
                    t!("guide_frozen")
                } else {
                    t!("guide_follow")
                },
            );
        }
        if self.session.summary.actionable_count() == 0 {
            if self.session.summary.info_count > 0 {
                return guide(t!("guide_start_track"), t!("guide_track_notes"));
            }
            return guide(t!("guide_start_track"), t!("guide_track"));
        }
        guide(t!("guide_start_issue"), t!("guide_issue"))
    }

    fn clock_guide(&self) -> ContextGuide {
        let Some(window) = timing_window(self, 1, None) else {
            return guide(t!("guide_select_media"), t!("guide_media"));
        };
        let p = window.selected();
        if self.timing_mode == crate::TimingMode::ByteMap && self.can_map_record() {
            return guide(t!("guide_byte_map"), t!("guide_byte_map_help"));
        }
        if self.timing_mode == crate::TimingMode::Interleave {
            return guide(t!("guide_interleave"), t!("guide_interleave_help"));
        }
        match window.clock {
            Clock::Decode
                if let Some(DiagnosticEvidence::DecodeOrder {
                    previous,
                    previous_us,
                    current_us,
                }) = self
                    .session
                    .frame_diagnostics(p.id)
                    .filter_map(|issue| issue.evidence)
                    .find(|e| matches!(e, DiagnosticEvidence::DecodeOrder { .. })) =>
            {
                guide(
                    t!("guide_dts_regression"),
                    t!(
                        "guide_dts_example",
                        first = previous.0,
                        dts = format_micros(previous_us),
                        second = p.id.0,
                        next_dts = format_micros(current_us)
                    )
                    .into_owned(),
                )
            }
            Clock::Source => guide(t!("guide_order"), t!("guide_order_help")),
            Clock::Decode | Clock::Presentation if let (Some(dts), Some(pts)) = (p.dts, p.pts) => {
                guide(
                    t!("guide_decode_present"),
                    t!(
                        "guide_decode_example",
                        record = p.id.0,
                        dts = format_micros(dts),
                        offset = format_micros(pts.saturating_sub(dts)),
                        pts = format_micros(pts)
                    )
                    .into_owned(),
                )
            }
            Clock::Decode | Clock::Presentation => guide(t!("guide_presentation"), t!("guide_pts")),
            Clock::Arrival => guide(t!("guide_receive"), t!("guide_receive_help")),
            Clock::PictureOrder => guide(t!("guide_poc"), t!("guide_poc_help")),
        }
    }

    fn field_guide(&self) -> ContextGuide {
        let selected = self
            .inspect_view
            .as_ref()
            .and_then(|view| view.tree.get(self.selection.selected_node_id?));
        let Some(node) = selected else {
            return if self.transport_view == TransportView::NotCaptured {
                guide(t!("guide_media_only"), t!("guide_transport_stripped"))
            } else {
                guide(t!("guide_trace_bytes"), t!("guide_trace_help"))
            };
        };
        let reading = FieldExplanation::new(node);
        if matches!(node.value, SyntaxValue::OmittedRange { .. }) {
            return self.syntax_guide(node, &reading);
        }
        let mut result = match reading.measurement {
            Some(FieldMeasurement::PayloadBytes(declared)) => self.payload_guide(node, declared),
            Some(FieldMeasurement::CompositionOffsetMs(offset)) => {
                let clocks = self.inspected_frame().and_then(|id| {
                    self.inspect_view
                        .as_ref()?
                        .composition_clock(&self.session, id, node.id)
                });
                let body = clocks.map_or_else(
                    || t!("guide_cts_signed", offset = offset : {:+}).into_owned(),
                    |clock| t!("guide_cts_example", offset = offset : {:+}, dts = clock.dts_ms, pts = clock.pts_ms).into_owned(),
                );
                guide(t!("guide_cts"), body)
            }
            None => self.syntax_guide(node, &reading),
        };
        if let Some(context) = self.prefix_context(node.id) {
            result.body.push(' ');
            result.body.push_str(&context);
        }
        if !matches!(reading.measurement, Some(FieldMeasurement::PayloadBytes(_)))
            && let Some(context) = self.length_context(node.id)
        {
            result.body.push(' ');
            result.body.push_str(&context);
        }
        if matches!(node.value, SyntaxValue::Incomplete) {
            return result;
        }
        let description = reading.description();
        if !description.is_empty() {
            if !result.body.is_empty() {
                result.body.push(' ');
            }
            result.body.push_str(&description);
        }
        if let Some(citation) = reading.citation() {
            result.body.push_str(" · ");
            result.body.push_str(&citation);
        }
        result
    }

    /// Both endpoints report the same recorded attempt, even if the child failed.
    pub fn length_context(&self, field: wire_codec::NodeId) -> Option<String> {
        let read = LengthRead::at(&self.inspect_view.as_ref()?.tree, field)?;
        Some(
            match read.progress {
                PayloadProgress::ShortBy(missing) => t!(
                    "guide_length_short",
                    declared = read.declared_bytes,
                    available = read.available_bytes,
                    missing = missing
                ),
                PayloadProgress::Consumed(consumed) => t!(
                    "guide_length_consumed",
                    available = read.available_bytes,
                    consumed = consumed
                ),
            }
            .into_owned(),
        )
    }

    /// Localize only the state owner’s recorded decision. The workbench
    /// and terminal share the same field identity and origin checks.
    pub fn prefix_context(&self, field: wire_codec::NodeId) -> Option<String> {
        let context = self.inspect_view.as_ref()?.prefix_context(
            &self.session,
            self.inspected_frame()?,
            field,
        )?;
        let state = context.binding.state;
        let mut text = match state.origin {
            StateOrigin::Declared { record } => {
                t!(
                    "guide_prefix_declared",
                    frame = record.0,
                    width = state.value
                )
            }
            StateOrigin::Fallback => t!("guide_prefix_fallback", width = state.value),
            StateOrigin::Description { id } => t!(
                "guide_prefix_description",
                packet = id.packet.0,
                track = id.track.0,
                entry = id.entry,
                width = state.value
            ),
        }
        .into_owned();
        if let Some(rejected) = context.last_rejection {
            text.push(' ');
            text.push_str(&t!("guide_prefix_rejected", frame = rejected.record.0));
        }
        Some(text)
    }

    fn payload_guide(&self, node: &wire_codec::SyntaxNode, declared: u64) -> ContextGuide {
        if let Some((id, lengths)) = self.damaged_length()
            && id == node.id
        {
            let spans = self.inspect_view.as_ref().map_or(0, |view| {
                self.byte_projection(view)
                    .display_ranges(node.span.byte_range())
                    .len()
            });
            let split = if spans > 1 {
                t!("guide_split", count = spans).into_owned()
            } else {
                String::new()
            };
            let prefix = node.span.byte_range().len();
            return guide(
                t!("guide_payload_short"),
                t!(
                    "guide_payload_short_help",
                    split = split,
                    hex = format_args!("{declared:0width$X}", width = prefix * 2),
                    declared = declared,
                    available = lengths.available_bytes.value,
                    prefix = prefix,
                    missing = lengths.missing_bytes.value
                )
                .into_owned(),
            );
        }
        let mut body =
            t!("guide_payload_length_help", hex = declared : {:X}, bytes = declared).into_owned();
        if let Some(context) = self.length_context(node.id) {
            body.push(' ');
            body.push_str(&context);
        }
        guide(t!("guide_payload_length"), body)
    }

    fn syntax_guide(
        &self,
        node: &wire_codec::SyntaxNode,
        reading: &FieldExplanation,
    ) -> ContextGuide {
        let bits = node.span.effective_bits;
        match &node.value {
            SyntaxValue::Incomplete => guide(t!("guide_incomplete"), t!("guide_incomplete_help")),
            SyntaxValue::Group => guide(t!("guide_nested"), t!("guide_nested_help")),
            SyntaxValue::OmittedRange { .. }
                if self
                    .inspect_view
                    .as_ref()
                    .is_some_and(|v| self.deferred_node(v, node.id).is_some()) =>
            {
                guide(t!("guide_omitted_symbols"), t!("bitstream_folded_fields"))
            }
            SyntaxValue::OmittedRange { .. }
                if self
                    .inspect_view
                    .as_ref()
                    .is_some_and(|view| view.range_blocked(node.id)) =>
            {
                guide(t!("guide_omitted_range"), t!("bitstream_expand_budget"))
            }
            SyntaxValue::OmittedRange {
                start_index,
                end_index,
                total,
            } if self
                .inspect_view
                .as_ref()
                .is_some_and(|v| v.tree.nodes.iter().any(|n| n.parent == Some(node.id))) =>
            {
                guide(
                    t!("guide_omitted_range_expanded"),
                    t!(
                        "guide_omitted_range_expanded_help",
                        start = start_index,
                        end = end_index,
                        total = total
                    )
                    .into_owned(),
                )
            }
            SyntaxValue::OmittedRange {
                start_index,
                end_index,
                total,
            } => guide(
                t!("guide_omitted_range"),
                t!(
                    "guide_omitted_range_help",
                    start = start_index,
                    end = end_index,
                    total = total
                )
                .into_owned(),
            ),
            _ if node.doc().is_some() || reading.definition.value.is_some() => {
                let reading = match node.value {
                    SyntaxValue::Int(_)
                    | SyntaxValue::UInt(_)
                    | SyntaxValue::Bool(_)
                    | SyntaxValue::Float(_) => {
                        let unit = node.unit().map_or(String::new(), |unit| format!(" {unit}"));
                        format!("{}{unit}", node.formatted_value())
                    }
                    _ => String::new(),
                };
                guide(node.display_name(), reading)
            }
            _ if bits == 0 && node.coding == wire_codec::BitCoding::Arithmetic => {
                guide(t!("bitstream_arithmetic"), t!("guide_arithmetic_help"))
            }
            _ if bits == 0 => guide(t!("guide_derived"), t!("guide_derived_help")),
            _ => guide(
                t!("guide_location"),
                t!(
                    "guide_location_help",
                    bits = bits,
                    field = node.name(),
                    byte = node.span.start.byte,
                    bit = node.span.start.bit
                )
                .into_owned(),
            ),
        }
    }

    fn picture_guide(&self) -> ContextGuide {
        let Some(frame) = self
            .inspected_frame()
            .filter(|_| !self.media_gap())
            .and_then(|id| self.session.frame(id))
        else {
            return guide(t!("guide_no_picture"), t!("guide_no_picture_help"));
        };
        if frame.is_corrupted
            || self
                .decode_summary
                .as_ref()
                .is_some_and(|s| s.frame_id == frame.id && (s.corrupted || s.error.is_some()))
        {
            return guide(t!("guide_decode_source"), t!("guide_decode_help"));
        }
        if let Some(VideoComparison::Pinned(id)) = self.video_focus.comparison {
            return guide(
                t!("guide_pin"),
                t!("guide_pin_help", frame = id.frame.0).into_owned(),
            );
        }
        if self.video_focus.graph.is_some() || self.video_focus.comparison.is_some() {
            return guide(t!("guide_references"), t!("guide_references_help"));
        }
        if let Some((x, y)) = self.video_focus.probe {
            return guide(
                t!("guide_pixels"),
                t!("guide_pixels_help", x = x, y = y).into_owned(),
            );
        }
        if frame.kind == FrameKind::VideoKey {
            return guide(t!("guide_random_access"), t!("guide_random_access_help"));
        }
        guide(t!("guide_picture"), t!("guide_picture_help"))
    }

    fn audio_guide(&self) -> ContextGuide {
        if self.media_gap() {
            return guide(t!("guide_audio_gap"), t!("guide_audio_gap_help"));
        }
        match (self.audio_focus.scope, self.audio_focus.plot) {
            (AudioScope::Context, _) => {
                guide(t!("guide_audio_plots"), t!("guide_audio_plots_help"))
            }
            (AudioScope::Frame, AudioPlot::Spectrum) => {
                guide(t!("guide_bin"), t!("guide_bin_help"))
            }
            (AudioScope::Frame, AudioPlot::Waveform) => {
                guide(t!("guide_pcm"), t!("guide_pcm_help"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppCommand, WorkspaceEngine};
    use analyzer_inputs::{EntityAnchor, FrameId, demo};

    fn example() -> (WorkspaceEngine, FrameId) {
        let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let frame = source
            .diagnostics
            .iter()
            .find(|d| d.code == "DTS_ROLLBACK")
            .and_then(|d| d.frame_id)
            .unwrap();
        (
            WorkspaceEngine::new(vec![("sample".into(), None, source)]).0,
            frame,
        )
    }

    #[test]
    fn a_rejection_is_visible_before_and_after_the_capture_worker_exits() {
        use analyzer_core::{
            CaptureBoundary, CaptureEnd, CaptureInput, CaptureLimit, CaptureLimits,
            CaptureRejection, CaptureUsage,
        };

        let (mut engine, _) = example();
        let tab = engine.active_tab_mut();
        tab.analysis_view = AnalysisView::Overview;
        for end in [None, Some(CaptureEnd::Limit)] {
            tab.live.is_live = end.is_none();
            std::sync::Arc::make_mut(&mut tab.session).capture = Some(CaptureBoundary {
                usage: CaptureUsage {
                    bytes: 100,
                    records: 5,
                    limits: CaptureLimits {
                        max_bytes: 100,
                        max_records: 10,
                    },
                },
                accepted_inputs: 3,
                first_rejected: Some(CaptureRejection {
                    input: CaptureInput::ChunkData,
                    exceeded: CaptureLimit::Bytes,
                    bytes: 10,
                    records: Some(1),
                }),
                end,
            });
            let guide = tab.context_guide();
            assert_eq!(guide.title, "Capture limit reached");
            assert!(guide.body.contains("accepted 3 inputs"));
        }
    }

    #[test]
    fn guide_reads_the_actual_chunk_size_and_nested_shortfall_without_navigating() {
        let (mut engine, frame) = example();
        engine.reduce(AppCommand::TraceFrame { frame, http: true });
        let tab = engine.active_tab();
        let position = tab.current_position();
        let guide = tab.context_guide();
        assert_eq!(guide.title, "Incomplete payload");
        assert!(guide.body.contains("4 B length field in 2 segments"));
        assert!(guide.body.contains("needs 60 B more"));
        assert!(guide.body.contains("0x00000040"));
        assert!(
            guide
                .body
                .contains("Record #1 sets this length field to 4 B")
        );
        assert_eq!(tab.current_position(), position);

        engine.reduce(AppCommand::LeavePacket);
        let tab = engine.active_tab();
        let node = tab
            .inspect_view
            .as_ref()
            .unwrap()
            .tree
            .find_by_path("chunk_size")
            .unwrap();
        let SyntaxValue::UInt(bytes) = node.value else {
            panic!()
        };
        engine.reduce(AppCommand::SelectSyntaxNode(node.id));
        let guide = engine.active_tab().context_guide();
        assert!(!guide.body.contains("sets this length field"));
        assert!(
            guide
                .body
                .contains(&format!("0x{bytes:X} declares a payload of {bytes} B"))
        );
    }

    #[test]
    fn signed_flv_offsets_agree_in_the_tree_timing_and_time_lookup() {
        use crate::{TimeMatch, TimingPoint};

        for header in [b"\x27\x01".as_slice(), b"\xa1avc1", b"\xa1hvc1"] {
            let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
            let body = [header, b"\xff\xff\xf4", b"\0\0\0\x02\x09\xf0"].concat();
            let size = body.len() as u8;
            file.extend_from_slice(&[9, 0, 0, size, 0, 0, 33, 0, 0, 0, 0]);
            file.extend_from_slice(&body);
            file.extend_from_slice(&(11 + u32::from(size)).to_be_bytes());
            let session =
                analyzer_inputs::Inputs::from_bytes("signed.flv", file.into(), None).unwrap();
            let id = FrameId(0);
            let timing = TimingPoint::new(&session, id).unwrap();
            assert_eq!(timing.dts, Some(33_000));
            assert_eq!(timing.pts, Some(21_000));
            let (mut engine, _) = WorkspaceEngine::new(vec![("signed".into(), None, session)]);
            engine.reduce(AppCommand::TraceFrame {
                frame: id,
                http: false,
            });
            let tab = engine.active_tab();
            assert_eq!(
                tab.resolve_time(tab.time_target(21).unwrap()),
                TimeMatch::Nearest(id)
            );
            let field = |engine: &WorkspaceEngine, name: &str| {
                engine
                    .active_tab()
                    .inspect_view
                    .as_ref()
                    .unwrap()
                    .tree
                    .nodes
                    .iter()
                    .find(|n| n.name() == name)
                    .unwrap()
                    .id
            };
            for (name, expected) in [
                ("composition_time", "DTS 33 ms -12 ms = PTS 21 ms"),
                ("effective_timestamp_ms", "33 ms"),
                ("data_size", "PreviousTagSize"),
            ] {
                engine.reduce(AppCommand::SelectSyntaxNode(field(&engine, name)));
                let reading = engine.active_tab().context_guide();
                assert!(reading.body.contains(expected), "{name} {reading:?}");
            }
        }
    }

    #[test]
    fn guide_distinguishes_rollback_from_composition_and_gaps_from_silence() {
        let (mut engine, frame) = example();
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Timing,
            anchor: EntityAnchor::Frame(frame),
        });
        assert_eq!(
            engine.active_tab().context_guide().title,
            "Interleaved records"
        );
        engine.reduce(AppCommand::SetTimingMode(crate::TimingMode::Track));
        let before = engine.active_tab().context_guide();
        assert_eq!(before.title, "DTS regression");
        assert!(before.body.contains("99 ms") && before.body.contains("90 ms"));
        engine.reduce(AppCommand::SetTimelineAxis(Clock::Presentation));
        assert_eq!(
            engine.active_tab().context_guide().title,
            "Decode and presentation"
        );
        let tab = engine.active_tab_mut();
        tab.analysis_view = AnalysisView::Audio;
        tab.selection.anchor = EntityAnchor::TrackTime {
            track: analyzer_core::TrackId(2),
            pts_us: 132_000,
        };
        assert_eq!(tab.context_guide().title, "Audio gap");
    }
}
