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
                "已索引的部分",
                if coverage.task.is_some() {
                    "统计只包含已建立索引的记录。可以先定位到后面的时间，索引就绪后再决定何时前往。"
                } else {
                    "索引提前结束。当前只能检查和导出已读取的完整记录。"
                },
            );
        }
        if self.live.is_live {
            return guide(
                "采集与查看",
                if self.live.paused {
                    "画面和列表已冻结，后台仍在接收。恢复更新可查看新增记录，停止采集后可查看最后一批数据。"
                } else {
                    "暂停跟随可以固定当前记录。冻结还会暂停刷新列表，接收会持续到停止采集。"
                },
            );
        }
        if self.session.diagnostics.is_empty() {
            return guide(
                "从轨道开始",
                "选择轨道，查看当前时间对应的内容。去「时序」比较先后顺序，去「码流」核对原始字节。",
            );
        }
        guide(
            "从问题开始",
            "选择一条问题，可以在「时序」核对时间戳，也可以在「码流」展开相关字段。后退会回到原来的位置。",
        )
    }

    fn clock_guide(&self) -> ContextGuide {
        let Some(window) = timing_window(self, 1) else {
            return guide(
                "选择媒体记录",
                "选择一帧或关联的数据包来比较时钟。传输层的头部和分隔符可在「码流」中直接查看。",
            );
        };
        let p = window.selected();
        if self.timing_mode == crate::TimingMode::ByteMap && self.can_map_record() {
            return guide(
                "字节分布",
                "各行共用媒体字节刻度，HTTP 行只画出承载媒体的部分。点选分段，再到「码流」查看完整的 Chunk。",
            );
        }
        if self.timing_mode == crate::TimingMode::Interleave {
            return guide(
                "交错记录",
                "每列对应一条记录，按来源顺序排列。选中单元格后可在「码流」核对字节。Δ DTS 只比较同轨的记录。",
            );
        }
        match window.clock {
            Clock::Decode
                if let Some(prev) = &window.previous
                    && window.delta(Clock::Decode).is_some_and(|us| us < 0) =>
            {
                guide(
                    "DTS 回退",
                    format!(
                        "同一轨道中，#{} 的 DTS 为 {}，随后 #{} 的 DTS 降到 {}。可以展开时间戳字段，分别核对时间回退和载荷损坏。",
                        prev.id.0,
                        prev.readout(Clock::Decode),
                        p.id.0,
                        p.readout(Clock::Decode)
                    ),
                )
            }
            Clock::Source => guide(
                "记录顺序",
                "编号按来源顺序排列。B 帧可能比它引用的未来帧晚解码、早显示。切换时钟可以观察同一组帧的排列变化。",
            ),
            Clock::Decode | Clock::Presentation if let (Some(dts), Some(pts)) = (p.dts, p.pts) => {
                guide(
                    "解码与呈现",
                    format!(
                        "#{} 的 DTS 为 {}，加上合成时间偏移 {}，得到 PTS {}。每条线连接上下两行中的同一条记录。",
                        p.id.0,
                        format_micros(dts),
                        format_micros(pts.saturating_sub(dts)),
                        format_micros(pts)
                    ),
                )
            }
            Clock::Decode | Clock::Presentation => guide(
                "呈现顺序",
                "PTS 使用各轨道的时钟。跨轨比较前，先确认两个时钟的起点是否一致。",
            ),
            Clock::Arrival => guide(
                "接收时钟",
                "这里使用首个关联数据包的接收时间。一帧可能跨多个包，排查网络时序时可以逐包核对。",
            ),
            Clock::PictureOrder => guide(
                "图像顺序计数 POC",
                "POC 表示一组图像中的顺序，可能重置，没有时间单位。沿连线可以找到对应图像在来源中的位置。",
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
                        || format!("这是有符号的 24 位偏移量 {offset:+} ms。将它加到 DTS 上就得到 PTS。"),
                        |f| format!("DTS {} ms {offset:+} ms = PTS {} ms。这个有符号的 24 位偏移量允许帧按不同于解码的顺序显示。", f.dts_ms, f.pts_ms),
                    );
                guide("合成时间偏移", body)
            }
            (
                "timestamp_low24" | "timestamp_extended" | "effective_timestamp_ms",
                SyntaxValue::UInt(_),
            ) => {
                let value = self
                    .inspected_frame()
                    .and_then(|id| self.session.frame(id))
                    .map_or_else(|| "以毫秒计".to_owned(), |f| format!("{} ms", f.dts_ms));
                guide(
                    "FLV 时间戳",
                    format!(
                        "将低 24 位与紧随其后的高 8 位扩展字段组合，得到 FLV 时间戳（{value}）。"
                    ),
                )
            }
            ("previous_tag_size", SyntaxValue::UInt(0)) => guide(
                "上一个标签的长度",
                "FLV 文件头之后的首个 PreviousTagSize 应为 0。后续字段记录上一个标签的总长度，包含标签头。",
            ),
            ("previous_tag_size", SyntaxValue::UInt(size)) => guide(
                "上一个标签的长度",
                format!(
                    "这个字段占 4 B。上一个标签共 {size} B，其中包含 11 B 标签头。文件头后的第一个值应为 0。"
                ),
            ),
            ("data_size", SyntaxValue::UInt(size))
                if self.inspect_view.as_ref()?.tree.get(node.parent?)?.name() == "tag_header" =>
            {
                guide(
                    "FLV 标签数据",
                    format!(
                        "数据占 {size} B，加上 11 B 标签头，下一个 PreviousTagSize 应为 {} B。",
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
                    "仅有媒体字节",
                    "采集时已剥离传输层。展开媒体记录可以查看容器和编码层的字段。",
                )
            } else {
                guide(
                    "追踪字节",
                    "逐层展开语法树，或点击 Hex 中的字节，定位到包含它的最小已知字段。",
                )
            };
        };
        if let Some(guide) = self.tag_guide(node) {
            return guide;
        }
        let bits = node.span.effective_bits;
        match (node.name(), &node.value) {
            ("chunk_size", SyntaxValue::UInt(0)) => guide(
                "分块传输结束",
                "长度为 0 表示数据块结束。其后还可以有尾部字段和最后一个空行。",
            ),
            ("chunk_size", SyntaxValue::UInt(size)) => guide(
                "十六进制块长度",
                format!(
                    "0x{size:X} 表示随后的数据占 {size} B。长度行、扩展参数和 CRLF 分隔符都不计入。"
                ),
            ),
            ("chunk_data", _) => guide(
                "HTTP 数据块",
                "一个 Chunk 可能包含多个数据包，也可能只包含某个包的一部分。展开这里的数据包，继续查看容器和编码层字段。",
            ),
            ("chunk_delimiter" | "crlf", _) => guide(
                "HTTP 分隔符",
                "CR 和 LF 各占一个字节，十六进制分别为 0D 和 0A。它们属于 HTTP，在媒体字节视图中会被移除。",
            ),
            ("nal_unit_type", SyntaxValue::UInt(value)) => {
                let meaning = node
                    .meaning
                    .as_deref()
                    .map_or(String::new(), |m| format!(" ({m})"));
                guide(
                    "NAL 单元类型",
                    format!(
                        "这个 {bits} 位字段的值是 {value}{meaning}，决定了本单元的语法。展开载荷可以查看具体字段。"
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
                        format!("分成 {spans} 段")
                    } else {
                        String::new()
                    };
                    return guide(
                        "NAL 单元不完整",
                        format!(
                            "{} B 长度字段{split}，值为 0x{declared:0width$X}（{declared} B）。本条记录只剩 {available} B，还缺 {} B。",
                            node.span.byte_range().len(),
                            declared - available as u64,
                            width = node.span.byte_range().len() * 2
                        ),
                    );
                }
                guide(
                    "带长度前缀的 NAL 单元",
                    format!(
                        "接下来的 {declared} B 属于这个 NAL 单元。前面的长度字段占 {} B，单独计算。",
                        node.span.byte_range().len()
                    ),
                )
            }
            (_, SyntaxValue::Incomplete) => guide(
                "字段不完整",
                "解析在这个字段中断。检查可用字节和前面的长度字段或存在标志。",
            ),
            (_, SyntaxValue::Group) => guide(
                "嵌套结构",
                "展开这一行可以查看子字段。选择字段后，Hex 会标出它的范围。树中的偏移相对当前结构的起点，以字节和位表示。",
            ),
            _ if bits == 0 => guide(
                "推导值",
                "该值没有独立的位区间。展开上级结构，查看用来计算它的字段。",
            ),
            _ => guide(
                "字段位置",
                format!(
                    "{} 占 {bits} 位，从当前结构的字节 {}、第 {} 位开始。Hex 标出覆盖的字节，位视图可以区分同一字节中的字段。",
                    node.name(),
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
                "此处没有画面",
                "这条轨道在所选时间没有对应的图像。选择相邻视频帧可以查看像素。",
            );
        };
        if frame.is_corrupted
            || self
                .decode_summary
                .as_ref()
                .is_some_and(|s| s.frame_id == frame.id && (s.corrupted || s.error.is_some()))
        {
            return guide(
                "检查解码来源",
                "码流损坏或解码失败时，画面可能不完整。先核对字节和时间戳，再到同一轨道寻找可独立解码的关键帧。",
            );
        }
        if let Some(VideoComparison::Pinned(id)) = self.video_focus.comparison {
            return guide(
                "固定画面对照",
                format!(
                    "已固定 #{}。切换此轨道上的画面时，可以比较相同位置的像素。要判断是否参与预测，请查看引用和块数据。",
                    id.0
                ),
            );
        }
        if self.video_focus.graph.is_some() || self.video_focus.comparison.is_some() {
            return guide(
                "如何读引用图",
                "箭头从来源指向使用它的图像。参考列表给出候选，块数据能确认实际使用情况。零位移也可能被使用，双向预测可能同时使用两张图。",
            );
        }
        if let Some((x, y)) = self.video_focus.probe {
            return guide(
                "像素与编码块",
                format!(
                    "已锁定亮度坐标 ({x}, {y})。有块数据时，可以核对预测值和残差，追踪解码器如何重建这个像素。"
                ),
            );
        }
        if frame.kind == FrameKind::VideoKey {
            return guide(
                "随机访问",
                "可以尝试从关键帧开始解码，还需有效配置和完整数据。点击像素可查看其所在的编码块。",
            );
        }
        guide(
            "追踪画面",
            "点击像素查看取样值。展开引用图，核对候选来源和实际使用它们的块。后退会返回原画面。",
        )
    }

    fn audio_guide(&self) -> ContextGuide {
        if self.media_gap() {
            return guide(
                "音频缺口",
                "当前没有已索引的音频帧覆盖此刻。缺少采样时无法测量电平。可选择相邻记录，检查或试听已有音频。",
            );
        }
        match (self.audio_focus.scope, self.audio_focus.plot) {
            (AudioScope::Context, _) => guide(
                "对照两张图",
                "波形表示振幅，时频图表示各频率的能量。两图共用时间轴。点选有采样的位置，再到「单帧」查看各声道的测量值。",
            ),
            (AudioScope::Frame, AudioPlot::Spectrum) => guide(
                "频点",
                "Hann 窗可减小帧边界造成的频谱泄漏。选中频点可比较各声道在同一频率的电平。频点间隔由采样率和变换长度决定。",
            ),
            (AudioScope::Frame, AudioPlot::Waveform) => guide(
                "解码采样",
                "选择一个采样点可比较各声道带符号的 PCM 值。峰值和 RMS 使用 dBFS 表示，满刻度为 0 dBFS，全零为 −∞。",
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
        assert_eq!(guide.title, "NAL 单元不完整");
        assert!(guide.body.contains("4 B 长度字段分成 2 段"));
        assert!(guide.body.contains("还缺 60 B"));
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
                .contains(&format!("0x{bytes:X} 表示随后的数据占 {bytes} B"))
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
        assert_eq!(before.title, "DTS 回退");
        assert!(before.body.contains("99 ms") && before.body.contains("90 ms"));
        engine.reduce(AppCommand::SetTimelineAxis(Clock::Presentation));
        assert_eq!(engine.active_tab().context_guide().title, "解码与呈现");
        let tab = engine.active_tab_mut();
        tab.analysis_view = AnalysisView::Audio;
        tab.selection.anchor = EntityAnchor::TrackTime {
            track: analyzer_core::TrackId(2),
            pts_us: 132_000,
        };
        assert_eq!(tab.context_guide().title, "音频缺口");
    }
}
