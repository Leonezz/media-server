//! An export is planned against one immutable session. Previewing a long
//! recording visits bounded partial blocks and the source headers. Cumulative
//! counts also pinpoint a first picture or damaged record without a full scan.
use crate::IvfSession;
use flv_formats::{
    file::{self, PreviousTagSize},
    header::FLVHeader,
    tag::{FLVTag, flv_tag_header::FLVTagHeader},
};
use std::ops::Range;
use wire_codec::{WireEncode, WireFrame};
use yams_diagnostics::ResultExt;

use super::{ExportRange, ExportRequest, mp4};
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, FrameId, FrameKind, InputFormat,
    MediaFrame, SnapshotVec, SubUnitKind,
};

const BLOCK: usize = 128;

#[derive(Debug, Default, Clone, Copy)]
struct Totals {
    bytes: usize,
    last_tag: Option<(usize, usize)>,
    tags: usize,
    config_bytes: usize,
    configs: usize,
    damaged: usize,
    pictures: usize,
}

fn damaged(frame: &MediaFrame) -> bool {
    frame.is_corrupted || frame.is_error_propagated
}
fn picture(frame: &MediaFrame) -> bool {
    matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
}

impl Totals {
    fn add(&mut self, format: InputFormat, frame: &MediaFrame) {
        let tag = (frame.byte_range.start, frame.byte_range.end);
        if format != crate::formats::FLV || self.last_tag != Some(tag) {
            self.bytes += frame.byte_range.len();
            self.tags += 1;
            self.last_tag = Some(tag);
        }
        self.damaged += usize::from(damaged(frame));
        self.pictures += usize::from(picture(frame));
        if frame.kind == FrameKind::Config {
            self.configs += 1;
            self.config_bytes += frame.byte_range.len();
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ExportIndex {
    blocks: SnapshotVec<Totals>,
    totals: Totals,
    invalid: SnapshotVec<FrameId>,
    pub(super) mp4: imbl::HashMap<crate::TrackId, mp4::TrackIndex>,
}

pub(super) fn valid_tag(tag: &[u8], len: usize) -> bool {
    matches!(FLVTag::peek_frame_len(tag), Ok(Some(expected)) if expected == len)
}

impl ExportIndex {
    pub(crate) fn push(
        &mut self,
        format: InputFormat,
        source: &ByteSource,
        frame: &MediaFrame,
        draft: &crate::ingest::IngestDraft,
        graph: &crate::presentation::PresentationIndex,
    ) {
        if format == crate::formats::MP4 {
            let assembly = &draft.container_configs.video_assembly;
            let selected = assembly.requested_av2_operating_point().is_some();
            // A complete selected view can also export a whole video track.
            // Keep the physical source summaries for the ordinary copy path.
            if frame.kind != FrameKind::Config
                && (!selected
                    || assembly.av2_complete_stream() && frame.codec == crate::codecs::AV2)
            {
                self.mp4
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame, draft, graph, source.len());
            }
            if !selected {
                return;
            }
        }
        if !matches!(
            format,
            crate::formats::MP4
                | crate::formats::FLV
                | crate::formats::IVF
                | crate::formats::ADTS
                | crate::formats::MP3
                | crate::formats::AC3
                | crate::formats::EAC3
                | crate::formats::AVC_ANNEX_B
                | crate::formats::HEVC_ANNEX_B
                | crate::formats::VVC_ANNEX_B
                | crate::formats::AV1_OBU
                | crate::formats::AV2_OBU
        ) {
            return;
        }
        let r = &frame.byte_range;
        if r.start > r.end
            || r.end > source.len()
            || (format == crate::formats::FLV
                && (r.len() < FLVTagHeader::LEN
                    || !source
                        .slice_bytes(r.start..r.start + FLVTagHeader::LEN)
                        .is_ok_and(|b| valid_tag(&b, r.len()))))
        {
            self.invalid.push(frame.id);
        }
        self.totals.add(format, frame);
        if (frame.index + 1).is_multiple_of(BLOCK) {
            self.blocks.push(self.totals);
        }
    }

    /// A previously pending record was already included in the byte and
    /// picture counts. Only its damage flag can change at the next boundary.
    pub(crate) fn reconcile_damage(&mut self, old: &MediaFrame, new: &MediaFrame) {
        if damaged(old) == damaged(new) {
            return;
        }
        let adjust = |totals: &mut Totals| {
            if damaged(new) {
                totals.damaged += 1;
            } else {
                totals.damaged -= 1;
            }
        };
        adjust(&mut self.totals);
        for block in self.blocks.tail_mut(new.index / BLOCK) {
            adjust(block);
        }
    }

    fn before(&self, session: &AnalysisSession, end: usize) -> Totals {
        let count = end / BLOCK;
        let mut sums = count
            .checked_sub(1)
            .map(|i| self.blocks[i])
            .unwrap_or_default();
        for frame in session.frames.range(count * BLOCK..end) {
            sums.add(session.format, frame);
        }
        sums
    }
    /// The first block whose cumulative count increases contains the answer.
    /// The final, incomplete block is intentionally absent from the index.
    fn first_in(
        &self,
        session: &AnalysisSession,
        range: Range<usize>,
        before: usize,
        count: fn(&Totals) -> usize,
        matches: fn(&MediaFrame) -> bool,
    ) -> Option<FrameId> {
        let block = self.blocks.partition_point(|t| count(t) <= before);
        let start = range.start.max(block * BLOCK);
        let end = range.end.min((block + 1) * BLOCK);
        if start >= end {
            return None;
        }
        session
            .frames
            .range(start..end)
            .find(|frame| matches(frame))
            .map(|f| f.id)
    }

    fn validate(&self, first: usize, last: usize) -> AnalyzerResult<()> {
        let i = self.invalid.partition_point(|id| (id.0 as usize) < first);
        if let Some(id) = self.invalid.get(i).filter(|id| id.0 as usize <= last) {
            return Err(AnalyzerError::InvalidRange(format!(
                "truncated or invalid container record #{}",
                id.0
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Layout {
    Mp4(mp4::MoviePlan),
    Av2AnnexB(mp4::Av2StreamPlan),
    Av2Point(crate::Av2OperatingPoint),
    Flv {
        header: usize,
        configs: Vec<FrameId>,
    },
    AnnexB {
        prefix: usize,
        span: Range<usize>,
    },
    Ivf {
        header: tokio_util::bytes::Bytes,
    },
    Raw,
    Original,
}

use super::{ExportPlan, ExportTarget, PreparedExport};
pub(super) fn prepare(
    owner: &super::SessionIndex,
    session: &AnalysisSession,
    request: ExportRequest,
    checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
) -> AnalyzerResult<PreparedExport> {
    let ExportRequest { range, target } = request;
    let index = &owner.export;
    let projected = owner.selected_av2_point();
    if matches!(target, ExportTarget::Av2AnnexB(_))
        && matches!(
            session.format,
            crate::formats::AV2_OBU | crate::formats::IVF
        )
    {
        return super::av2::prepare(
            &owner.container_configs.video_assembly,
            session,
            request,
            checkpoint,
        );
    }
    if session.format == crate::formats::MP4
        && (!projected || matches!(target, ExportTarget::Av2AnnexB(_)))
    {
        let assembly = &owner.container_configs.video_assembly;
        if projected && !assembly.av2_complete_stream() {
            return Err(AnalyzerError::InvalidRange(
                "AV2 layer extraction requires a complete bitstream".into(),
            ));
        }
        return mp4::plan(
            index,
            session,
            range,
            target,
            assembly.requested_av2_operating_point(),
            checkpoint,
        );
    }
    // An operating point filters the presentation, not the physical source.
    // Neither a cut nor a remux may silently remove layers or their dependencies.
    if projected
        && (target != ExportTarget::Source
            || range.start_frame != 0
            || range.end_frame + 1 != session.frames.len())
    {
        return Err(AnalyzerError::InvalidRange(
            "AV2 source copy with an operating point requires all records, layers and tracks"
                .into(),
        ));
    }
    if target != ExportTarget::Source {
        return Err(AnalyzerError::InvalidRange(
            "Track selection requires an MP4 source".into(),
        ));
    }
    let snapped_start = if range.snap_to_gop_idr {
        session.export_start_frame(range.start_frame)
    } else {
        range.start_frame
    };

    let end = range.end_frame;
    index.validate(snapped_start, end)?;

    let a = index.before(session, snapped_start);
    let b = index.before(session, end + 1);
    let mut total_bytes = b.bytes - a.bytes;
    let mut config_count = 0;
    let mut prefix_units = 0;
    let layout = match session.format {
        _ if projected => {
            total_bytes = session.source.len();
            Layout::Original
        }
        crate::formats::FLV => {
            // A tap can expose several access units in one physical FLV tag.
            // Byte-preserving export cannot cut at an interior sample boundary.
            for at in [snapped_start, end + 1] {
                if at > 0
                    && at < session.frames.len()
                    && session.frames[at - 1].byte_range == session.frames[at].byte_range
                {
                    return Err(AnalyzerError::InvalidRange(
                        "Select all audio frames in the same FLV tag".into(),
                    ));
                }
            }
            if snapped_start != 0 {
                let start_id = session.frames[snapped_start].id;
                let end_id = session.frames[end].id;
                for track in &session.tracks {
                    if track.kind != crate::TrackKind::Audio {
                        continue;
                    }
                    let ids = session.track_frames(track.id);
                    let at = ids.partition_point(|id| *id < start_id);
                    if let Some(&first) = ids.get(at)
                        && first <= end_id
                        && let Some(frame) = session.frame(first)
                        && frame.kind == FrameKind::Audio
                        && !damaged(frame)
                    {
                        check_audio_start(session, frame)?;
                    }
                }
            }
            let raw = session.source.slice_bytes(0..FLVHeader::LEN)?;
            let header = file::preamble(&raw)
                .ok()
                .flatten()
                .filter(|record| {
                    record.wire_len() <= session.source.len()
                        && session.container_header_range == Some(0..record.content_len)
                })
                .ok_or_else(|| {
                    AnalyzerError::InvalidRange("invalid FLV header or data offset".to_owned())
                })?;

            let mut configs: Vec<_> = session
                .tracks
                .iter()
                .filter_map(|track| {
                    session.config_before(track.id, session.frames[snapped_start].id)
                })
                .collect();
            configs.sort_by_key(|f| f.index);
            config_count = configs.len();
            total_bytes += header.wire_len() + PreviousTagSize::LEN * (b.tags - a.tags);
            for config in &configs {
                index.validate(config.index, config.index)?;
                total_bytes += config.byte_range.len() + PreviousTagSize::LEN;
            }
            Layout::Flv {
                header: header.content_len,
                configs: configs.into_iter().map(|f| f.id).collect(),
            }
        }
        crate::formats::IVF => {
            let mut header = session
                .ivf_header()
                .cloned()
                .ok_or_else(|| AnalyzerError::InvalidRange("Incomplete IVF header".into()))?;
            header.frame_count = u32::try_from(end - snapped_start + 1)
                .map_err(|_| AnalyzerError::InvalidRange("Too many IVF records".into()))?;
            let header =
                header
                    .encode_to_bytes()
                    .ctx(crate::AnalyzerError::RecordingHeader, |e| {
                        yams_diagnostics::frame!("analyzer.export_ivf_header", format = "IVF")
                            .with_reason(yams_diagnostics::Diagnostic::diagnostic(e))
                    })?;
            total_bytes += header.len();
            Layout::Ivf { header }
        }
        crate::formats::AVC_ANNEX_B | crate::formats::HEVC_ANNEX_B => {
            let prefix = annex_b_prefix_start(session, snapped_start);
            let before = index.before(session, prefix);
            let start = if prefix == 0 {
                0
            } else {
                session.frames[prefix].byte_range.start
            };
            let stop = if end + 1 == session.frames.len() {
                session.source.len()
            } else {
                session.frames[end].byte_range.end
            };
            if start > stop {
                return Err(AnalyzerError::InvalidRange(
                    "Invalid access unit offsets".into(),
                ));
            }
            // Preserve empty start codes and leading AUD/SEI in source order.
            total_bytes = stop - start + before.config_bytes;
            config_count = a.configs;
            prefix_units = snapped_start - prefix - (a.configs - before.configs);
            Layout::AnnexB {
                prefix,
                span: start..stop,
            }
        }
        // Configuration provenance is inspectable. Do not inject or reorder
        // any of those units in a physical selection.
        crate::formats::VVC_ANNEX_B | crate::formats::AV2_OBU => Layout::Raw,
        crate::formats::AV1_OBU => {
            config_count = a.configs;
            total_bytes += a.config_bytes;
            Layout::Raw
        }
        crate::formats::ADTS | crate::formats::MP3 | crate::formats::AC3 | crate::formats::EAC3 => {
            if snapped_start != 0 {
                check_audio_start(session, &session.frames[snapped_start])?;
            }
            Layout::Raw
        }
        other => return Err(AnalyzerError::UnsupportedFormat(other.short_label().into())),
    };
    Ok(PreparedExport {
        plan: ExportPlan {
            requested_start: range.start_frame,
            output: ExportRange {
                start_frame: snapped_start,
                end_frame: end,
                snap_to_gop_idr: false,
            },
            total_bytes,
            config_count,
            prefix_units,
            damaged_records: b.damaged - a.damaged,
            first_damaged: index.first_in(
                session,
                snapped_start..end + 1,
                a.damaged,
                |s| s.damaged,
                damaged,
            ),
            first_picture: index.first_in(
                session,
                snapped_start..end + 1,
                a.pictures,
                |s| s.pictures,
                picture,
            ),
            target: ExportTarget::Source,
            configurations: match &layout {
                Layout::Flv { configs, .. } => configs.clone(),
                _ => Vec::new(),
            },
        },
        writer: Box::new(layout),
    })
}

/// A range that discards needed reservoir bytes would produce an invalid
/// independent stream. Keep complete original damaged recordings exportable.
pub(super) fn check_audio_start(
    session: &AnalysisSession,
    frame: &MediaFrame,
) -> AnalyzerResult<()> {
    let Some(independent) =
        crate::audio::binding(&frame.codec).and_then(|binding| binding.independent)
    else {
        return Ok(());
    };
    let bytes = session.sample_bytes(frame, 4096)?;
    if !independent(bytes).diagnose(AnalyzerError::InvalidRecord)? {
        return Err(AnalyzerError::InvalidRange(format!(
            "{} frame #{} borrows bytes from earlier frames. Start at an independent frame",
            frame.codec.short_name(),
            frame.index
        )));
    }
    Ok(())
}

// An AUD or prefix SEI separated from its picture by parameter sets has its
// own index entry. Preserve that prefix in wire order without collecting
// delimiters from older pictures along with the configuration history.
fn annex_b_prefix_start(session: &AnalysisSession, mut start: usize) -> usize {
    if !matches!(
        session.frames[start].kind,
        FrameKind::VideoKey | FrameKind::VideoDelta
    ) {
        return start;
    }
    while start > 0 && session.frames[start - 1].kind == FrameKind::Config {
        start -= 1;
        if start == 0 {
            break;
        }
        let prev = &session.frames[start - 1];
        if prev.kind != FrameKind::Script {
            continue;
        }
        let Some(unit) = prev.sub_units.first().and_then(|id| session.sub_unit(*id)) else {
            break;
        };
        match unit.kind {
            SubUnitKind::Tagged {
                schema: crate::units::H264_NALU,
                code: 9,
            }
            | SubUnitKind::Tagged {
                schema: crate::units::HEVC_NALU,
                code: 35,
            } => {
                start -= 1;
                break;
            }
            SubUnitKind::Tagged {
                schema: crate::units::H264_NALU,
                code: 6,
            }
            | SubUnitKind::Tagged {
                schema: crate::units::HEVC_NALU,
                code: 39,
            } => {
                start -= 1;
            }
            _ => break,
        }
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{demo, export::write_sample, export_sample_bytes};

    #[test]
    fn opus_clip_rebases_pre_skip_across_whole_and_partial_packets() {
        use crate::Movie;
        use codec_common::audio::{AudioConfig, OpusConfig};
        use codec_opus::dops::OpusSpecificBox;
        use media_core::{MediaFrame as Encoded, sample::SampleClock};
        use mp4_adapter::mux::{Mp4Muxer, RemuxSample};
        use tokio_util::bytes::Bytes;
        use wire_codec::WireDecode;

        let header = Encoded::audio_config(
            0,
            AudioConfig::Opus(OpusConfig {
                pre_skip: 1001,
                ..Default::default()
            }),
        )
        .unwrap();
        let mut file = std::io::Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut file);
        mux.write_frame(&header).unwrap();
        for n in 0..3 {
            mux.write_sample(
                &header,
                RemuxSample {
                    sap_groups: None,
                    visual_groups: None,
                    payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                    clock: SampleClock {
                        timescale: std::num::NonZeroU32::new(48_000).unwrap(),
                        dts: n * 960,
                        duration: 960,
                        composition_offset: 0,
                    },
                    dts_ns: n * 20_000_000,
                    pts_ns: n * 20_000_000,
                    is_sync: true,
                    presentation: None,
                },
            )
            .unwrap();
        }
        mux.finish().unwrap();
        let open = |bytes| crate::Inputs::from_bytes("audio.mp4", bytes, None).unwrap();
        let input = open(file.into_inner().into());
        assert_eq!(input.frames.len(), 4);
        for (start_frame, skip, audible) in [(1, 1001, 0..0), (2, 41, 41..960), (3, 0, 0..960)] {
            let clip = open(
                export_sample_bytes(
                    &input,
                    ExportRange {
                        start_frame,
                        end_frame: 3,
                        snap_to_gop_idr: false,
                    },
                )
                .unwrap(),
            );
            assert_eq!(clip.frames.len(), 5 - start_frame);
            let dops = clip.tracks[0].decoder_config.clone().unwrap();
            assert_eq!(OpusSpecificBox::decode_exact(dops).unwrap().pre_skip, skip);
            for (index, frame) in clip.frames.iter().skip(1).enumerate() {
                let old = input
                    .mp4_record(input.frames[start_frame + index].id)
                    .unwrap();
                let new = clip.mp4_record(frame.id).unwrap();
                assert_eq!(new.audible_samples, old.audible_samples);
                if index == 0 {
                    assert_eq!(new.audible_samples.as_ref(), Some(&audible));
                }
            }
        }
    }

    #[test]
    fn flv_aggregate_export_counts_a_tag_once_across_an_index_block() {
        let sample = include_bytes!("../../../../codec/ac3/tests/surround.ac3");
        let mut data = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
        let mut tags = Vec::new();
        for (time, count) in [(0u32, 2usize), (64, BLOCK + 1), (4192, 1)] {
            let start = data.len();
            let len = (5 + count * sample.len()) as u32;
            data.push(8);
            data.extend_from_slice(&len.to_be_bytes()[1..]);
            data.extend_from_slice(&time.to_be_bytes()[1..]);
            data.extend_from_slice(&[0; 4]);
            data.extend_from_slice(b"\x91ac-3");
            for _ in 0..count {
                data.extend_from_slice(sample);
            }
            data.extend_from_slice(&(len + 11).to_be_bytes());
            tags.push(start..data.len());
        }
        let session = crate::Inputs::from_bytes("audio.flv", data.clone().into(), None).unwrap();
        assert_eq!(session.frames.len(), BLOCK + 4);
        let range = |start_frame, end_frame| ExportRange {
            start_frame,
            end_frame,
            snap_to_gop_idr: false,
        };
        for cut in [range(1, BLOCK + 2), range(0, BLOCK + 1)] {
            assert!(matches!(
                session.export_plan(cut),
                Err(AnalyzerError::InvalidRange(_))
            ));
        }
        let all = range(0, BLOCK + 3);
        assert_eq!(session.export_plan(all).unwrap().total_bytes, data.len());
        assert_eq!(
            export_sample_bytes(&session, all).unwrap().as_ref(),
            data.as_slice()
        );
        let middle = range(2, BLOCK + 2);
        let out = export_sample_bytes(&session, middle).unwrap();
        assert_eq!(session.export_plan(middle).unwrap().total_bytes, out.len());
        assert_eq!(&out[13..], &data[tags[1].clone()]);
        let reopened = crate::Inputs::from_bytes("cut.flv", out, None).unwrap();
        assert_eq!(reopened.frames.len(), BLOCK + 1);
    }

    #[test]
    fn flv_planning_matches_disk_for_all_ranges_including_damaged_tags() {
        let s = crate::Inputs::from_bytes("test.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slice.flv");
        for start in 0..s.frames.len() {
            for end in start..s.frames.len() {
                for align in [true, false] {
                    let range = ExportRange {
                        start_frame: start,
                        end_frame: end,
                        snap_to_gop_idr: align,
                    };
                    let plan = s.export_plan(range).unwrap();
                    let bytes = export_sample_bytes(&s, range).unwrap();
                    assert_eq!(plan.total_bytes, bytes.len());
                    assert_eq!(bytes, export_sample_bytes(&s, plan.output).unwrap());
                    assert_eq!(
                        plan.damaged_records,
                        s.frames
                            .range(plan.output.start_frame..=end)
                            .filter(|f| f.is_corrupted || f.is_error_propagated)
                            .count()
                    );
                    let first = |predicate: fn(&MediaFrame) -> bool| {
                        s.frames
                            .range(plan.output.start_frame..=end)
                            .find(|f| predicate(f))
                            .map(|f| f.id)
                    };
                    assert_eq!(plan.first_damaged, first(damaged));
                    assert_eq!(plan.first_picture, first(picture));
                    if start == 4 && end == 7 {
                        assert_eq!(plan.configurations(), &[FrameId(1), FrameId(2)]);
                        assert_eq!(
                            write_sample(
                                &s,
                                range,
                                &path,
                                &[],
                                analyzer_core::export::ExistingFile::Replace
                            )
                            .unwrap(),
                            bytes.len()
                        );
                        assert_eq!(std::fs::read(&path).unwrap(), bytes);
                    }
                }
            }
        }
    }

    #[test]
    fn damaged_counts_include_propagation_across_full_and_partial_index_blocks() {
        let sample = demo::build_demo_flv_bytes();
        let mut bytes = sample[..13].to_vec();
        for _ in 0..22 {
            bytes.extend_from_slice(&sample[13..]);
        }
        let s = crate::Inputs::from_bytes("multi.flv", bytes.into(), None).unwrap();
        assert!(s.frames.len() > 2 * BLOCK);
        assert!(s.frames.iter().any(|f| f.is_error_propagated));
        for (start_frame, end_frame) in [
            (0, 127),
            (0, 255),
            (100, 127),
            (126, 256),
            (128, 250),
            (121, 310),
            (255, 321),
        ] {
            let plan = s
                .export_plan(ExportRange {
                    start_frame,
                    end_frame,
                    snap_to_gop_idr: false,
                })
                .unwrap();
            let records = || s.frames.range(start_frame..=end_frame);
            let actual = records()
                .filter(|f| damaged(f))
                .map(|f| f.id)
                .collect::<Vec<_>>();
            assert_eq!(
                plan.damaged_records,
                actual.len(),
                "{start_frame}..={end_frame}"
            );
            assert_eq!(plan.first_damaged, actual.first().copied());
            assert_eq!(
                plan.first_picture,
                records().find(|f| picture(f)).map(|f| f.id)
            );
        }
    }

    #[test]
    fn large_audio_preview_handles_partial_blocks_and_protects_open_files() {
        let raw = demo::DEMO_AAC_ADTS.repeat(80);
        let s = crate::Inputs::from_bytes("file.aac", raw.clone().into(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.aac");
        std::fs::write(&path, &raw).unwrap();
        for (start, end) in [
            (0, 127),
            (1, 128),
            (127, 256),
            (128, 257),
            (257, s.frames.len() - 1),
        ] {
            let range = ExportRange {
                start_frame: start,
                end_frame: end,
                snap_to_gop_idr: true,
            };
            let plan = s.export_plan(range).unwrap();
            assert_eq!(plan.first_picture, None);
            assert_eq!(plan.first_damaged, None);
            let original = &raw[s.frames[start].byte_range.start..s.frames[end].byte_range.end];
            assert_eq!(plan.total_bytes, original.len());
            assert_eq!(export_sample_bytes(&s, range).unwrap(), original);
            let error = write_sample(
                &s,
                range,
                &path,
                std::slice::from_ref(&path),
                analyzer_core::export::ExistingFile::Replace,
            )
            .unwrap_err();
            assert!(matches!(error, crate::AnalyzerError::ProtectedRecording));
            assert!(
                error
                    .public_message()
                    .contains("export.protected_recording")
            );
            assert_eq!(std::fs::read(&path).unwrap(), raw);
        }
    }
}
