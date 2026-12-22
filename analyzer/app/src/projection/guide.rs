//! Optional, read-only explanations. Resolve them from the same selection
//! as the five views, including fields mounted inside a transport packet.
use std::borrow::Cow;

use analyzer_core::FrameKind;
use rust_i18n::t;
use wire_codec::SyntaxValue;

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
                if let Some(prev) = &window.previous
                    && window.delta(Clock::Decode).is_some_and(|us| us < 0) =>
            {
                guide(
                    t!("guide_dts_regression"),
                    t!(
                        "guide_dts_example",
                        first = prev.id.0,
                        dts = prev.readout(Clock::Decode),
                        second = p.id.0,
                        next_dts = p.readout(Clock::Decode)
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

    fn tag_guide(&self, node: &wire_codec::SyntaxNode) -> Option<ContextGuide> {
        if self.session.format.layout() != analyzer_core::RecordLayout::Tags {
            return None;
        }
        Some(match (node.name(), &node.value) {
            ("composition_time", SyntaxValue::Int(offset)) => {
                let body = self
                    .inspected_frame()
                    .and_then(|id| self.session.frame(id))
                    .filter(|f| {
                        f.cts_ms == *offset
                            && matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                    })
                    .map_or_else(
                        || t!("guide_cts_signed", offset = offset : {:+}).into_owned(),
                        |f| t!("guide_cts_example", offset = offset : {:+}, dts = f.dts_ms, pts = f.pts_ms).into_owned(),
                    );
                guide(t!("guide_cts"), body)
            }
            (
                "timestamp_low24" | "timestamp_extended" | "effective_timestamp_ms",
                SyntaxValue::UInt(_),
            ) => {
                let value = self
                    .inspected_frame()
                    .and_then(|id| self.session.frame(id))
                    .map_or_else(
                        || t!("guide_milliseconds").into_owned(),
                        |f| format!("{} ms", f.dts_ms),
                    );
                guide(
                    t!("guide_flv_timestamp"),
                    t!("guide_flv_clock", timestamp = value).into_owned(),
                )
            }
            ("previous_tag_size", SyntaxValue::UInt(0)) => {
                guide(t!("guide_prev_tag_size"), t!("guide_prev_tag_help"))
            }
            ("previous_tag_size", SyntaxValue::UInt(size)) => guide(
                t!("guide_prev_tag_size"),
                t!("guide_prev_tag_example", bytes = size).into_owned(),
            ),
            ("data_size", SyntaxValue::UInt(size))
                if self.inspect_view.as_ref()?.tree.get(node.parent?)?.name() == "tag_header" =>
            {
                guide(
                    t!("guide_flv_data"),
                    t!("guide_flv_data_help", bytes = size, total = size + 11).into_owned(),
                )
            }
            _ => return None,
        })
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
        if let Some(guide) = self.tag_guide(node) {
            return guide;
        }
        let bits = node.span.effective_bits;
        match (node.name(), &node.value) {
            ("chunk_size", SyntaxValue::UInt(0)) => {
                guide(t!("guide_last_chunk"), t!("guide_last_chunk_help"))
            }
            ("chunk_size", SyntaxValue::UInt(size)) => guide(
                t!("guide_chunk_size"),
                t!("guide_chunk_size_help", hex = size : {:X}, bytes = size).into_owned(),
            ),
            ("chunk_data", _) => guide(t!("guide_chunk"), t!("guide_chunk_help")),
            ("chunk_delimiter" | "crlf", _) => {
                guide(t!("guide_delimiter"), t!("guide_delimiter_help"))
            }
            ("nal_unit_type", SyntaxValue::UInt(value)) => {
                let meaning = node
                    .meaning
                    .as_deref()
                    .map_or(String::new(), |m| format!(" ({m})"));
                guide(
                    t!("guide_nal_type"),
                    t!(
                        "guide_nal_type_help",
                        bits = bits,
                        value = value,
                        meaning = meaning
                    )
                    .into_owned(),
                )
            }
            ("nalu_length", SyntaxValue::UInt(declared)) => {
                if let Some((id, _, available)) = self.damaged_length()
                    && id == node.id
                {
                    let spans = self
                        .inspect_view
                        .as_ref()
                        .map(|view| {
                            self.byte_projection(view)
                                .display_ranges(node.span.byte_range())
                                .len()
                        })
                        .unwrap_or_default();
                    let split = if spans > 1 {
                        t!("guide_split", count = spans).into_owned()
                    } else {
                        String::new()
                    };
                    return guide(
                        t!("guide_nal_short"),
                        t!(
                            "guide_nal_short_help",
                            split = split,
                            hex = format_args!(
                                "{declared:0width$X}",
                                width = node.span.byte_range().len() * 2
                            ),
                            declared = declared,
                            available = available,
                            prefix = node.span.byte_range().len(),
                            missing = declared - available as u64
                        )
                        .into_owned(),
                    );
                }
                guide(
                    t!("guide_nal_prefix"),
                    t!(
                        "guide_nal_prefix_help",
                        bytes = declared,
                        prefix = node.span.byte_range().len()
                    )
                    .into_owned(),
                )
            }
            (_, SyntaxValue::Incomplete) => {
                guide(t!("guide_incomplete"), t!("guide_incomplete_help"))
            }
            (_, SyntaxValue::Group) => guide(t!("guide_nested"), t!("guide_nested_help")),
            (_, SyntaxValue::OmittedRange { .. })
                if self
                    .inspect_view
                    .as_ref()
                    .is_some_and(|v| self.deferred_node(v, node.id).is_some()) =>
            {
                guide(t!("guide_omitted_symbols"), t!("bitstream_folded_fields"))
            }
            (_, SyntaxValue::OmittedRange { .. })
                if self
                    .inspect_view
                    .as_ref()
                    .is_some_and(|view| view.range_blocked(node.id)) =>
            {
                guide(t!("guide_omitted_range"), t!("bitstream_expand_budget"))
            }
            (
                _,
                SyntaxValue::OmittedRange {
                    start_index,
                    end_index,
                    total,
                },
            ) if self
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
            (
                _,
                SyntaxValue::OmittedRange {
                    start_index,
                    end_index,
                    total,
                },
            ) => guide(
                t!("guide_omitted_range"),
                t!(
                    "guide_omitted_range_help",
                    start = start_index,
                    end = end_index,
                    total = total
                )
                .into_owned(),
            ),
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
                t!("guide_pin_help", frame = id.0).into_owned(),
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
    fn guide_reads_the_actual_chunk_size_and_nested_shortfall_without_navigating() {
        let (mut engine, frame) = example();
        engine.reduce(AppCommand::TraceFrame { frame, http: true });
        let tab = engine.active_tab();
        let position = tab.current_position();
        let guide = tab.context_guide();
        assert_eq!(guide.title, "Incomplete NAL unit");
        assert!(guide.body.contains("4 B length field in 2 segments"));
        assert!(guide.body.contains("needs 60 B more"));
        assert!(guide.body.contains("0x00000040"));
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
        assert!(guide.body.contains(&format!(
            "0x{bytes:X} means the following data spans {bytes} B"
        )));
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
