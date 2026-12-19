//! An export is planned against one immutable session. Previewing a long
//! recording visits bounded partial blocks and the source headers. Cumulative
//! counts also pinpoint a first picture or damaged record without a full scan.
use std::ops::Range;
use wire_codec::WireEncode;

use super::{ExportCapability, ExportRange, ExportRequest, Mp4TrackSelection, mp4};
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, FrameId, FrameKind, InputFormat,
    MediaFrame, SnapshotVec, SubUnitKind,
};

const BLOCK: usize = 128;

#[derive(Debug, Default, Clone, Copy)]
struct Totals {
    bytes: usize,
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
    fn add(&mut self, frame: &MediaFrame) {
        self.bytes += frame.byte_range.len();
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
    tag.len() >= 4 && len == 11 + u32::from_be_bytes([0, tag[1], tag[2], tag[3]]) as usize
}

impl ExportIndex {
    pub(crate) fn push(
        &mut self,
        format: InputFormat,
        source: &ByteSource,
        frame: &MediaFrame,
        mp4: Option<&crate::ingest::mp4::Mp4Record>,
    ) {
        if format == InputFormat::Mp4 {
            if frame.kind != FrameKind::Config {
                self.mp4
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame, mp4, source.len());
            }
            return;
        }
        if !matches!(
            format,
            InputFormat::Flv
                | InputFormat::Ivf
                | InputFormat::AacAdts
                | InputFormat::AnnexBH264
                | InputFormat::AnnexBHevc
                | InputFormat::Av1Obu
        ) {
            return;
        }
        let r = &frame.byte_range;
        if r.start > r.end
            || r.end > source.len()
            || (format == InputFormat::Flv
                && (r.len() < 11
                    || !source
                        .slice_bytes(r.start..r.start + 4)
                        .is_ok_and(|b| valid_tag(&b, r.len()))))
        {
            self.invalid.push(frame.id);
        }
        self.totals.add(frame);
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
            sums.add(frame);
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
    Mp4(Mp4TrackSelection),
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPlan {
    pub requested_start: usize,
    /// Inclusive media records. Headers and addressable prefix units are separate.
    pub output: ExportRange,
    /// Exact file length for copy plans, source sample bytes for a remux.
    /// The muxer computes the sizes of the new tables on completion.
    pub total_bytes: usize,
    pub config_count: usize,
    pub prefix_units: usize,
    pub damaged_records: usize,
    /// First affected record within output, excluding injected headers.
    pub first_damaged: Option<FrameId>,
    /// The first displayable video record can follow audio and configuration.
    pub first_picture: Option<FrameId>,
    pub(super) layout: Layout,
}

impl ExportPlan {
    pub fn is_remux(&self) -> bool {
        self.mp4_tracks().is_some()
    }

    pub fn mp4_tracks(&self) -> Option<Mp4TrackSelection> {
        match self.layout {
            Layout::Mp4(tracks) => Some(tracks),
            _ => None,
        }
    }

    pub fn request(&self) -> ExportRequest {
        ExportRequest {
            range: self.output,
            mp4_tracks: self.mp4_tracks(),
        }
    }

    pub fn flv_configs(&self) -> &[FrameId] {
        match &self.layout {
            Layout::Flv { configs, .. } => configs,
            _ => &[],
        }
    }
}

impl AnalysisSession {
    pub fn export_plan(&self, request: impl Into<ExportRequest>) -> AnalyzerResult<ExportPlan> {
        let ExportRequest { range, mp4_tracks } = request.into();
        let session = self;
        if session.export_capability() == ExportCapability::Unavailable {
            return Err(AnalyzerError::UnsupportedFormat(format!(
                "no exportable container for {:?} ({})",
                session.origin,
                session.format.short_label()
            )));
        }
        if session.frames.is_empty() {
            return Err(AnalyzerError::InvalidRange(
                "session contains no frames".to_owned(),
            ));
        }
        if range.start_frame > range.end_frame || range.end_frame >= session.frames.len() {
            return Err(AnalyzerError::InvalidRange(format!(
                "frame range {}..={} out of bounds (total {})",
                range.start_frame,
                range.end_frame,
                session.frames.len()
            )));
        }

        if self.format == InputFormat::Mp4 {
            return mp4::plan(self, range, mp4_tracks);
        }
        if mp4_tracks.is_some() {
            return Err(AnalyzerError::InvalidRange(
                "Track selection requires an MP4 source".into(),
            ));
        }
        let snapped_start = if range.snap_to_gop_idr {
            session.export_start_frame(range.start_frame)
        } else {
            range.start_frame
        };

        let index = &self.index.export;
        let end = range.end_frame;
        index.validate(snapped_start, end)?;
        let a = index.before(self, snapped_start);
        let b = index.before(self, end + 1);
        let mut total_bytes = b.bytes - a.bytes;
        let mut config_count = 0;
        let mut prefix_units = 0;
        let layout = match self.format {
            InputFormat::Flv => {
                let raw = session.source.slice_bytes(0..9)?;
                let header = session
                    .container_header_range
                    .as_ref()
                    .filter(|r| {
                        r.start == 0
                            && r.end >= 9
                            && r.end <= session.source.len().saturating_sub(4)
                    })
                    .filter(|r| {
                        raw.starts_with(b"FLV")
                            && u32::from_be_bytes(raw[5..9].try_into().unwrap()) as usize == r.end
                    })
                    .ok_or_else(|| {
                        AnalyzerError::InvalidRange("invalid FLV header or data offset".to_owned())
                    })?;

                let mut configs: Vec<_> = self
                    .tracks
                    .iter()
                    .filter_map(|track| self.config_before(track.id, self.frames[snapped_start].id))
                    .collect();
                configs.sort_by_key(|f| f.index);
                config_count = configs.len();
                total_bytes += header.end + 4 + 4 * (end - snapped_start + 1);
                for config in &configs {
                    index.validate(config.index, config.index)?;
                    total_bytes += config.byte_range.len() + 4;
                }
                Layout::Flv {
                    header: header.end,
                    configs: configs.into_iter().map(|f| f.id).collect(),
                }
            }
            InputFormat::Ivf => {
                let mut header = self
                    .ivf_header()
                    .cloned()
                    .ok_or_else(|| AnalyzerError::InvalidRange("Incomplete IVF header".into()))?;
                header.frame_count = u32::try_from(end - snapped_start + 1)
                    .map_err(|_| AnalyzerError::InvalidRange("Too many IVF records".into()))?;
                let header = header.encode_to_bytes()?;
                total_bytes += header.len();
                Layout::Ivf { header }
            }
            InputFormat::AnnexBH264 | InputFormat::AnnexBHevc => {
                let prefix = annex_b_prefix_start(self, snapped_start);
                let before = index.before(self, prefix);
                let start = if prefix == 0 {
                    0
                } else {
                    self.frames[prefix].byte_range.start
                };
                let stop = if end + 1 == self.frames.len() {
                    self.source.len()
                } else {
                    self.frames[end].byte_range.end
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
            InputFormat::Av1Obu => {
                config_count = a.configs;
                total_bytes += a.config_bytes;
                Layout::Raw
            }
            InputFormat::AacAdts => Layout::Raw,
            other => return Err(AnalyzerError::UnsupportedFormat(other.short_label().into())),
        };
        Ok(ExportPlan {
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
                self,
                snapped_start..end + 1,
                a.damaged,
                |s| s.damaged,
                damaged,
            ),
            first_picture: index.first_in(
                self,
                snapped_start..end + 1,
                a.pictures,
                |s| s.pictures,
                picture,
            ),
            layout,
        })
    }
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
            SubUnitKind::H264Nalu { nal_type: 9 } | SubUnitKind::HevcNalu { nal_type: 35 } => {
                start -= 1;
                break;
            }
            SubUnitKind::H264Nalu { nal_type: 6 } | SubUnitKind::HevcNalu { nal_type: 39 } => {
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
    fn flv_planning_matches_disk_for_all_ranges_including_damaged_tags() {
        let s =
            AnalysisSession::from_bytes("test.flv", demo::build_demo_flv_bytes(), None).unwrap();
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
                        assert_eq!(plan.flv_configs(), &[FrameId(1), FrameId(2)]);
                        assert_eq!(write_sample(&s, range, &path, &[]).unwrap(), bytes.len());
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
        let s = AnalysisSession::from_bytes("multi.flv", bytes.into(), None).unwrap();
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
        let s = AnalysisSession::from_bytes("file.aac", raw.clone().into(), None).unwrap();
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
            let error = write_sample(&s, range, &path, std::slice::from_ref(&path)).unwrap_err();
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
