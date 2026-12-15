//! Optional, read-only explanations. Resolve them from the same selection
//! as the five views, including fields mounted inside a transport packet.
use analyzer_core::{FrameKind, InputFormat};
use wire_codec::SyntaxValue;

use crate::{
    AnalysisView, AudioPlot, AudioScope, SessionState, TimelineAxisMode as Clock, TransportView,
    VideoComparison, format_micros, timing_window,
};

#[derive(Debug, PartialEq, Eq)]
pub struct ContextGuide {
    pub title: &'static str,
    pub body: String,
}

fn guide(title: &'static str, body: impl Into<String>) -> ContextGuide {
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
                "Partial source",
                if coverage.task.is_some() {
                    "Only indexed records contribute to the totals. Go to a later time to request another preview. When ready, you choose when to move."
                } else {
                    "The index ended early. Only complete records in this prefix can be inspected or exported."
                },
            );
        }
        if self.live.is_live {
            return guide(
                "Capture and inspection",
                if self.live.paused {
                    "Freeze holds the displayed snapshot while data keeps arriving. Resume to see new records, or stop capture to inspect the final snapshot."
                } else {
                    "Turn off Follow to keep your place as records arrive. Freeze also holds the displayed record list. Stop ends the capture."
                },
            );
        }
        if self.session.diagnostics.is_empty() {
            return guide(
                "Explore this source",
                "Choose a track to inspect it at the current time. Use Timing for order and Bitstream for the bytes behind each record.",
            );
        }
        guide(
            "Start with a problem",
            "Select an issue to reveal its evidence. Compare timestamps in Timing or follow the affected field in Bitstream. Back restores your previous position.",
        )
    }

    fn clock_guide(&self) -> ContextGuide {
        let Some(window) = timing_window(self, 1) else {
            return guide(
                "Choose a media record",
                "Select a frame or a linked packet to compare its clocks. Transport framing can also be inspected directly in Bitstream.",
            );
        };
        let p = window.selected();
        if self.timing_mode == crate::TimingMode::ByteMap && self.can_map_record() {
            return guide(
                "Byte map",
                "Each row uses the same media byte scale. Select a part to locate its bytes. Only the data carried by HTTP appears here. Inspect opens the full wire record for a selected chunk.",
            );
        }
        if self.timing_mode == crate::TimingMode::Interleave {
            return guide(
                "Interleave",
                "Each column is one record in source order. Select a cell, then Inspect to see its bytes. Δ DTS still compares media on the same track.",
            );
        }
        match window.clock {
            Clock::Decode
                if let Some(prev) = &window.previous
                    && window.delta(Clock::Decode).is_some_and(|us| us < 0) =>
            {
                guide(
                    "DTS rollback",
                    format!(
                        "On this track, #{} decodes at {} and #{} at {}. The decode clock moved backwards in source order. Check the timestamp bytes separately from payload damage.",
                        prev.id.0,
                        prev.readout(Clock::Decode),
                        p.id.0,
                        p.readout(Clock::Decode)
                    ),
                )
            }
            Clock::Source => guide(
                "Record order",
                "The record number follows the source. A B picture can be decoded after its future reference and displayed before it. Switch clocks to compare the same records.",
            ),
            Clock::Decode | Clock::Presentation if let (Some(dts), Some(pts)) = (p.dts, p.pts) => {
                guide(
                    "Decode and display",
                    format!(
                        "#{} decodes at {}. Adding its composition offset of {} gives a presentation time of {}. Each line follows one record between the two rows.",
                        p.id.0,
                        format_micros(dts),
                        format_micros(pts.saturating_sub(dts)),
                        format_micros(pts)
                    ),
                )
            }
            Clock::Decode | Clock::Presentation => guide(
                "Presentation order",
                "PTS places the media on its track clock. Tracks with independent clock origins cannot be aligned by assuming that both start at zero.",
            ),
            Clock::Arrival => guide(
                "Receiver clock",
                "Arrival uses the first linked packet’s receive time. A frame can span several packets. Check individual packets to investigate network timing.",
            ),
            Clock::PictureOrder => guide(
                "Picture order count",
                "POC orders pictures within a group. It can reset and has no time unit. Follow a line to see where the picture occurs in source order.",
            ),
        }
    }

    fn tag_guide(&self, node: &wire_codec::SyntaxNode) -> Option<ContextGuide> {
        if self.session.format != InputFormat::Flv {
            return None;
        }
        Some(match (node.name(), &node.value) {
            ("composition_time", SyntaxValue::Int(offset)) => {
                let body = self.inspected_frame()
                    .and_then(|id| self.session.frame(id))
                    .filter(|f| f.cts_ms == *offset && matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
                    .map_or_else(
                        || format!("The signed 24-bit offset is {offset:+} ms. Add it to the decode timestamp to obtain the presentation timestamp."),
                        |f| format!("DTS {} ms {offset:+} ms = PTS {} ms. This signed 24-bit offset lets a picture be presented in a different order from decoding.", f.dts_ms, f.pts_ms),
                    );
                guide("Composition time", body)
            }
            (
                "timestamp_low24" | "timestamp_extended" | "effective_timestamp_ms",
                SyntaxValue::UInt(_),
            ) => {
                let value = self
                    .inspected_frame()
                    .and_then(|id| self.session.frame(id))
                    .map_or_else(
                        || "measured in milliseconds".to_owned(),
                        |f| format!("{} ms", f.dts_ms),
                    );
                guide(
                    "FLV timestamp",
                    format!(
                        "FLV combines the low 24 bits with the following extension byte. The resulting timestamp is {value}."
                    ),
                )
            }
            ("previous_tag_size", SyntaxValue::UInt(0)) => guide(
                "Previous tag size",
                "Zero is expected immediately after the FLV file header. Later entries should point back by the size of the preceding tag, including its header.",
            ),
            ("previous_tag_size", SyntaxValue::UInt(size)) => guide(
                "Previous tag size",
                format!(
                    "This 4 B field reports {size} B for the previous tag, including its 11 B header. The first field after the file header should read zero."
                ),
            ),
            ("data_size", SyntaxValue::UInt(size))
                if self.inspect_view.as_ref()?.tree.get(node.parent?)?.name() == "tag_header" =>
            {
                guide(
                    "FLV tag body",
                    format!(
                        "The body occupies {size} B. With the 11 B header, the tag should account for {} B in the next PreviousTagSize field.",
                        size + 11
                    ),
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
                guide(
                    "Media bytes only",
                    "This capture omitted transport framing. Expand a media record to inspect its container and codec fields.",
                )
            } else {
                guide(
                    "Follow a byte",
                    "Expand the tree to inspect nested fields. Select a byte in Hex to locate the smallest known field that covers it.",
                )
            };
        };
        if let Some(guide) = self.tag_guide(node) {
            return guide;
        }
        let bits = node.span.effective_bits;
        match (node.name(), &node.value) {
            ("chunk_size", SyntaxValue::UInt(0)) => guide(
                "End of a chunked body",
                "A zero size ends the data chunks. Trailer fields and the final empty line can follow.",
            ),
            ("chunk_size", SyntaxValue::UInt(size)) => guide(
                "Hexadecimal chunk size",
                format!(
                    "0x{size:X} means {size} bytes of chunk data. The size line, extensions and CRLF delimiters are outside this count."
                ),
            ),
            ("chunk_data", _) => guide(
                "Inside the HTTP body",
                "A chunk can contain several packets or just part of one. Expand mapped packets here to follow their container and codec fields.",
            ),
            ("chunk_delimiter" | "crlf", _) => guide(
                "HTTP boundary",
                "CR and LF occupy two bytes, 0D and 0A. These delimiters belong to HTTP and are excluded from the media stream.",
            ),
            ("nal_unit_type", SyntaxValue::UInt(value)) => {
                let meaning = node
                    .meaning
                    .as_deref()
                    .map_or(String::new(), |m| format!(" ({m})"));
                guide(
                    "NAL unit type",
                    format!(
                        "The {bits}-bit code {value}{meaning} selects the syntax of this unit. Check the surrounding header and expand the payload to see the fields it carries."
                    ),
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
                        format!(" across {spans} spans")
                    } else {
                        String::new()
                    };
                    return guide(
                        "Truncated NAL unit",
                        format!(
                            "Read the {} B length field{split} as 0x{declared:0width$X} ({declared} B). Only {available} B follow in this record, leaving a {} B shortfall.",
                            node.span.byte_range().len(),
                            declared - available as u64,
                            width = node.span.byte_range().len() * 2
                        ),
                    );
                }
                guide(
                    "Length-prefixed NAL unit",
                    format!(
                        "The next {declared} bytes belong to the coded unit. This {} B length field itself is excluded from that count.",
                        node.span.byte_range().len()
                    ),
                )
            }
            (_, SyntaxValue::Incomplete) => guide(
                "Incomplete field",
                "The parser could not finish this field. Check the available bytes and the preceding length or presence flag.",
            ),
            (_, SyntaxValue::Group) => guide(
                "Nested syntax",
                "Expand a row for its child fields. Select a field to highlight its span in Hex. The offset uses bytes and bits relative to its inspection buffer.",
            ),
            _ if bits == 0 => guide(
                "Derived value",
                "This value has no independent bit span. Check the containing structure for the bytes that determine it.",
            ),
            _ => guide(
                "Field coordinates",
                format!(
                    "{} occupies {bits} {} starting at byte {}, bit {} of this structure. Hex highlights the covered bytes. The bit view isolates the field inside them.",
                    node.name(),
                    if bits == 1 { "bit" } else { "bits" },
                    node.span.start.byte,
                    node.span.start.bit
                ),
            ),
        }
    }

    fn picture_guide(&self) -> ContextGuide {
        let Some(frame) = self
            .inspected_frame()
            .filter(|_| !self.media_gap())
            .and_then(|id| self.session.frame(id))
        else {
            return guide(
                "No picture here",
                "The selected time has no linked picture on this track. Choose a nearby video record to inspect its pixels.",
            );
        };
        if frame.is_corrupted
            || self
                .decode_summary
                .as_ref()
                .is_some_and(|s| s.frame_id == frame.id && (s.corrupted || s.error.is_some()))
        {
            return guide(
                "Check the source",
                "A damaged or failed decode can leave an incomplete picture. Inspect its bytes and timestamps, then look for a clean keyframe on the same track.",
            );
        }
        if let Some(VideoComparison::Pinned(id)) = self.video_focus.comparison {
            return guide(
                "Fixed comparison",
                format!(
                    "#{} is pinned while you move through this track. Differences compare the same picture coordinates. Pinning alone says nothing about prediction.",
                    id.0
                ),
            );
        }
        if self.video_focus.graph.is_some() || self.video_focus.comparison.is_some() {
            return guide(
                "Reading references",
                "Arrows run from a source to the picture using it. A list entry is a candidate. Block measurements establish use, even with zero motion. Bidirectional prediction can count for both sources.",
            );
        }
        if let Some((x, y)) = self.video_focus.probe {
            return guide(
                "Sample and block",
                format!(
                    "The probe at ({x}, {y}) selects a luma position. When block data is available, inspect prediction and residuals to see how the decoder reconstructed it."
                ),
            );
        }
        if frame.kind == FrameKind::VideoKey {
            return guide(
                "Random access",
                "A keyframe is a candidate starting point for decoding. It still needs valid configuration and complete data. Pick a pixel to inspect its block.",
            );
        }
        guide(
            "Trace a picture",
            "Pick a pixel to inspect it. Open References to see candidate sources and check which blocks actually use them. Back returns to your original picture.",
        )
    }

    fn audio_guide(&self) -> ContextGuide {
        if self.media_gap() {
            return guide(
                "Gap in coverage",
                "No indexed audio frame covers this instant. An absence of samples has no measured level. Choose a neighboring record to inspect or play available audio.",
            );
        }
        match (self.audio_focus.scope, self.audio_focus.plot) {
            (AudioScope::Context, _) => guide(
                "Read both plots",
                "The waveform shows amplitude over time. The spectrogram shows energy by frequency. Their time axis is shared. Select a covered instant and open Frame for per-channel measurements.",
            ),
            (AudioScope::Frame, AudioPlot::Spectrum) => guide(
                "Frequency bins",
                "A Hann window limits leakage from the frame edges. Pick a bin to compare the same frequency across channels. Its width depends on the sample rate and transform length.",
            ),
            (AudioScope::Frame, AudioPlot::Waveform) => guide(
                "Decoded samples",
                "Select a sample to compare signed PCM across channels. Peak and RMS are frame levels in dBFS. Full scale is 0 dBFS and digital silence is −∞.",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppCommand, WorkspaceEngine};
    use analyzer_core::{EntityAnchor, FrameId, demo};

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
        assert_eq!(guide.title, "Truncated NAL unit");
        assert!(guide.body.contains("4 B length field across 2 spans"));
        assert!(guide.body.contains("60 B shortfall"));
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
        assert!(
            guide
                .body
                .contains(&format!("0x{bytes:X} means {bytes} bytes"))
        );
    }

    #[test]
    fn signed_flv_offsets_agree_in_the_tree_timing_and_time_lookup() {
        use crate::{TimeMatch, TimingPoint};
        use analyzer_core::AnalysisSession;

        for header in [b"\x27\x01".as_slice(), b"\xa1avc1", b"\xa1hvc1"] {
            let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
            let body = [header, b"\xff\xff\xf4", b"\0\0\0\x02\x09\xf0"].concat();
            let size = body.len() as u8;
            file.extend_from_slice(&[9, 0, 0, size, 0, 0, 33, 0, 0, 0, 0]);
            file.extend_from_slice(&body);
            file.extend_from_slice(&(11 + u32::from(size)).to_be_bytes());
            let session = AnalysisSession::from_bytes("signed.flv", file.into(), None).unwrap();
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
        let before = engine.active_tab().context_guide();
        assert_eq!(before.title, "DTS rollback");
        assert!(before.body.contains("99 ms") && before.body.contains("90 ms"));
        engine.reduce(AppCommand::SetTimelineAxis(Clock::Presentation));
        assert_eq!(
            engine.active_tab().context_guide().title,
            "Decode and display"
        );
        let tab = engine.active_tab_mut();
        tab.analysis_view = AnalysisView::Audio;
        tab.selection.anchor = EntityAnchor::TrackTime {
            track: analyzer_core::TrackId(2),
            pts_us: 132_000,
        };
        assert_eq!(tab.context_guide().title, "Gap in coverage");
    }
}
