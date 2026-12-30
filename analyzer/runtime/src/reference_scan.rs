//! Opt-in reference measurements for a bounded range on one video track.
//! The replay cursor, pixels and maps live only for the duration of the job.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use analyzer_app::{ReferenceCoverage, ReferenceSlot, ReferenceUsage, project_reference_point};
use analyzer_core::presentation::{ActionKind, PictureId};
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, PictureReferences, SubUnitId,
    model::{BlockRect, PictureGeometry, PredictionCell},
};
use analyzer_playback::{DecodeState, MAX_ANALYSIS_RECORDS, VideoCursor};

pub const MAX_PICTURES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanStatus {
    Unscanned,
    Verified,
    NoReferences,
    MissingReferences,
    Damaged,
    Unavailable,
    ReplayLimit,
}

impl ScanStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unscanned => "Unscanned",
            Self::Verified => "Verified",
            Self::NoReferences => "No references",
            Self::MissingReferences => "Missing references",
            Self::Damaged => "Damaged",
            Self::Unavailable => "Unavailable",
            Self::ReplayLimit => "Replay limit",
        }
    }

    pub fn is_verified(self) -> bool {
        matches!(self, Self::Verified | Self::NoReferences)
    }
}

#[derive(Debug)]
pub struct ScanEdge {
    pub target: FrameId,
    /// None means the candidate is unverified. Zero is a complete measurement.
    pub coverage: Option<ReferenceCoverage>,
    /// First slice with confirmed use of this target.
    pub slice: Option<SubUnitId>,
    /// Estimated number of distinct predicting samples whose projected centers
    /// land in the requested anchor rectangle. Does not measure filter taps.
    pub overlap: Option<u64>,
}

#[derive(Debug)]
pub struct ScanFrame {
    pub id: FrameId,
    pub status: ScanStatus,
    /// One entry per resolved candidate, including targets outside this range.
    pub edges: Vec<ScanEdge>,
}

#[derive(Debug)]
pub struct ReferenceScan {
    pub anchor: FrameId,
    pub region: Option<BlockRect>,
    /// In decoding order, including the untouched suffix after cancellation.
    pub frames: Vec<ScanFrame>,
    pub cancelled: bool,
    pub truncated: bool,
    users: BTreeMap<FrameId, Vec<FrameId>>,
    picture_users: BTreeMap<PictureId, Vec<PictureId>>,
}

impl ReferenceScan {
    /// Picture-level links keep distinct subframes and invisible frames
    /// identifiable even when several of them share a single record.
    pub fn picture_users(&self, id: PictureId) -> &[PictureId] {
        self.picture_users.get(&id).map_or(&[], Vec::as_slice)
    }

    /// The inverse of verified picture uses. Multiple reconstructions can
    /// belong to one record, including a hidden picture.
    pub fn picture_inputs(&self, id: PictureId) -> impl Iterator<Item = PictureId> + '_ {
        self.picture_users
            .iter()
            .filter_map(move |(&input, users)| users.contains(&id).then_some(input))
    }

    pub fn frame(&self, id: FrameId) -> Option<&ScanFrame> {
        let i = self.frames.binary_search_by_key(&id, |f| f.id).ok()?;
        self.frames.get(i)
    }

    pub fn edge(&self, user: FrameId, target: FrameId) -> Option<&ScanEdge> {
        self.frame(user)?.edges.iter().find(|e| e.target == target)
    }

    /// Direct, verified users in decode order. Absence says nothing about
    /// unscanned or unavailable pictures, or users beyond the requested GOPs.
    pub fn users(&self, target: FrameId) -> &[FrameId] {
        self.users.get(&target).map_or(&[], Vec::as_slice)
    }
}

/// Prioritize later users of the anchor. Fill any remaining budget from the
/// start of the current GOP, stopping at a key picture in this track only.
fn window(session: &AnalysisSession, anchor: FrameId) -> (Vec<FrameId>, bool) {
    let mut frames = Vec::new();
    let Some(selected) = session.frame(anchor) else {
        return (frames, false);
    };
    if !matches!(selected.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
        return (frames, false);
    }
    let track = session.track_frames(selected.track_id);
    let pivot = track.partition_point(|&id| id < anchor);
    let mut truncated = false;
    let mut next_gop = false;
    for (offset, &id) in track.range(pivot..).enumerate() {
        if offset == MAX_ANALYSIS_RECORDS {
            truncated = true;
            break;
        }
        let frame = &session.frames[id.0 as usize];
        if session.presentation().continuation_of(frame).is_some() {
            continue;
        }
        match frame.kind {
            FrameKind::VideoKey
                if id != anchor
                    && (next_gop
                        || session
                            .picture_references(id)
                            .is_some_and(|p| p.dpb.marking.is_random_access_reset())) =>
            {
                break;
            }
            FrameKind::VideoKey => next_gop = id != anchor,
            FrameKind::VideoDelta => {}
            _ => continue,
        }
        if frames.len() == MAX_PICTURES {
            truncated = true;
            break;
        }
        frames.push(id);
    }
    if selected.kind != FrameKind::VideoKey {
        for (offset, &id) in track.range(..pivot).rev().enumerate() {
            if offset == MAX_ANALYSIS_RECORDS {
                truncated = true;
                break;
            }
            let frame = &session.frames[id.0 as usize];
            let kind = frame.kind;
            if !matches!(kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                || session.presentation().continuation_of(frame).is_some()
            {
                continue;
            }
            if frames.len() == MAX_PICTURES {
                truncated = true;
                break;
            }
            frames.push(id);
            if kind == FrameKind::VideoKey {
                break;
            }
        }
        frames.sort_unstable();
    }
    (frames, truncated)
}

struct Region {
    anchor: FrameId,
    geometry: PictureGeometry,
    x: Range<i64>,
    y: Range<i64>,
}

impl Region {
    fn new(anchor: FrameId, rect: BlockRect, geometry: PictureGeometry) -> Option<Self> {
        // A half-open rectangle in quarter-samples, clipped to visible sample
        // centers just like the point marker in the paired viewer.
        let axis = |origin: u32, size: u32, extent: u32| {
            let end = origin.checked_add(size)?;
            if size == 0 || end > extent {
                return None;
            }
            Some(i64::from(origin) * 4..(i64::from(end) * 4).min(i64::from(extent - 1) * 4 + 1))
        };
        Some(Self {
            anchor,
            geometry,
            x: axis(rect.x, rect.width, geometry.crop.width)?,
            y: axis(rect.y, rect.height, geometry.crop.height)?,
        })
    }

    fn hits(
        &self,
        picture: &PictureReferences,
        source: PictureGeometry,
        cell: PredictionCell,
    ) -> u64 {
        let rect = cell.cell;
        let step = cell.rows.step();
        let Some(height) = cell.sample_height() else {
            return 0;
        };
        let mut mask = 0_u16;
        for (list, motion) in cell.motion.into_iter().enumerate() {
            let Some(mv) = motion else { continue };
            let slot = ReferenceSlot {
                slice: cell.slice_index,
                list,
                index: mv.slot(),
            };
            if slot.target(picture) != Some(self.anchor) {
                continue;
            }
            let Some(p) = project_reference_point((rect.x, rect.y), mv, source, self.geometry)
            else {
                continue;
            };
            // Reject distant cells before enumerating any samples. A cropped
            // first point can still have visible neighbors in the same cell.
            let intersects = |q, len: u32, axis: &Range<i64>| {
                q < axis.end && q + (i64::from(len) - 1) * 4 >= axis.start
            };
            if !intersects(p.x_quarters, rect.width, &self.x)
                || !intersects(p.y_quarters, rect.height, &self.y)
            {
                continue;
            }
            // The same 4×4 source cell may select this picture in both lists,
            // possibly at different displacements. Union by source position.
            for y in 0..height {
                if self.y.contains(&(p.y_quarters + 4 * i64::from(y * step))) {
                    for x in 0..rect.width {
                        if self.x.contains(&(p.x_quarters + 4 * i64::from(x))) {
                            mask |= 1 << (y * 4 + x);
                        }
                    }
                }
            }
        }
        u64::from(mask.count_ones())
    }
}

fn candidates(session: &AnalysisSession, id: FrameId) -> ScanFrame {
    let targets: BTreeSet<_> = session
        .picture_references(id)
        .into_iter()
        .flat_map(|p| &p.slices)
        .flat_map(|s| s.lists.iter().flatten().flatten().copied())
        .collect();
    ScanFrame {
        id,
        status: ScanStatus::Unscanned,
        edges: targets
            .into_iter()
            .map(|target| ScanEdge {
                target,
                coverage: None,
                slice: None,
                overlap: None,
            })
            .collect(),
    }
}

/// Validate the worst-case cold seek even when the preceding request is
/// expected to leave a reusable decoder cursor.
pub(crate) fn replay_picture(
    session: &AnalysisSession,
    id: FrameId,
) -> Result<(&PictureReferences, FrameId), ScanStatus> {
    let frame = session.frame(id).ok_or(ScanStatus::Unavailable)?;
    if frame.is_corrupted || frame.is_error_propagated {
        return Err(ScanStatus::Damaged);
    }
    let picture = session
        .picture_references(id)
        .ok_or(ScanStatus::Unavailable)?;
    let start = session
        .reference_lists(id)
        .and_then(|r| r.replay_start(session, id))
        .ok_or(ScanStatus::MissingReferences)?;
    let track = session.track_frames(frame.track_id);
    let from = track.partition_point(|&f| f < start);
    let to = track.partition_point(|&f| f < id);
    if start > id || track.get(from) != Some(&start) {
        return Err(ScanStatus::MissingReferences);
    }
    if to.saturating_sub(from) >= MAX_ANALYSIS_RECORDS {
        return Err(ScanStatus::ReplayLimit);
    }
    Ok((picture, start))
}

/// A target can first appear as an unused candidate in an earlier segment.
/// Reverse navigation should open the first slice that actually selected it.
fn first_used_slice(
    picture: &PictureReferences,
    usage: &ReferenceUsage,
    target: FrameId,
) -> Option<SubUnitId> {
    picture.slices.iter().enumerate().find_map(|(i, slice)| {
        let used = slice.lists.iter().enumerate().any(|(list, slots)| {
            slots.iter().enumerate().any(|(index, &id)| {
                id == Some(target) && usage.slot(i, list, index).is_some_and(|c| c.used > 0)
            })
        });
        used.then_some(slice.sub_unit_id)
    })
}

/// Blocking work for a background executor. Cancellation retains only complete
/// measurements and never assigns zero coverage to the unexamined suffix.
pub fn scan_references(
    playback: analyzer_playback::Playback,
    session: &AnalysisSession,
    anchor: FrameId,
    region: Option<BlockRect>,
    cancelled: impl Fn() -> bool,
) -> ReferenceScan {
    let mut decoder = playback.video();
    if session.picture_references(anchor).is_none()
        && let Some(scan) = scan_pictures(&mut decoder, session, anchor, &cancelled)
    {
        return scan;
    }
    scan_with(session, anchor, region, &cancelled, |id| {
        decoder.decode_for_scan(session, id, &cancelled)
    })
}

/// Only accept measurements for all reconstructions in this record, with
/// backwards dependencies within the same track. A stale response cannot
/// stand in for a different picture or omit a hidden one.
pub fn verified_picture_uses(
    session: &AnalysisSession,
    id: FrameId,
    uses: &[analyzer_playback::regions::PictureUse],
) -> bool {
    let Some(frame) = session.frame(id) else {
        return false;
    };
    let graph = session.presentation();
    let producer = |id| graph.action(graph.picture(id)?.producer);
    let expected = graph
        .actions_for_record(id)
        .filter_map(|action| match action.kind {
            ActionKind::Reconstruct(picture) => Some(picture),
            _ => None,
        });
    expected.eq(uses.iter().map(|u| u.picture))
        && uses.iter().all(|u| {
            u.references
                .iter()
                .all(|&p| p < u.picture && producer(p).is_some_and(|a| a.track == frame.track_id))
        })
}

/// Direct observations from a picture-oriented decoder. Never synthesize
/// reference lists or interpret a redisplay as inter prediction.
fn scan_pictures(
    decoder: &mut VideoCursor,
    session: &AnalysisSession,
    anchor: FrameId,
    cancelled: &impl Fn() -> bool,
) -> Option<ReferenceScan> {
    let (ids, truncated) = window(session, anchor);
    let graph = session.presentation();
    let producer = |id| graph.action(graph.picture(id)?.producer);
    let mut scan = ReferenceScan {
        anchor,
        region: None,
        truncated,
        cancelled: false,
        frames: ids.into_iter().map(|id| candidates(session, id)).collect(),
        users: BTreeMap::new(),
        picture_users: BTreeMap::new(),
    };
    let mut blocked = None;
    for row in &mut scan.frames {
        if cancelled() {
            scan.cancelled = true;
            break;
        }
        let id = row.id;
        let frame = session.frame(id)?;
        let key = session.nearest_restart_before(id);
        if frame.is_corrupted || frame.is_error_propagated {
            row.status = ScanStatus::Damaged;
            continue;
        }
        if let Some(key) = key {
            let track = session.track_frames(frame.track_id);
            let start = track.partition_point(|&f| f < key);
            if track.partition_point(|&f| f < id).saturating_sub(start) >= MAX_ANALYSIS_RECORDS {
                row.status = ScanStatus::ReplayLimit;
                scan.truncated = true;
                continue;
            }
            if blocked == Some(key) {
                row.status = ScanStatus::Unavailable;
                continue;
            }
        }
        let result = decoder.scan_pictures(session, id, cancelled)?;
        if cancelled() {
            scan.cancelled = true;
            break;
        }
        let uses = match result {
            Ok(uses) => uses,
            Err(error) if error.is_replay_limit() => {
                scan.truncated = true;
                row.status = ScanStatus::ReplayLimit;
                continue;
            }
            Err(error) => {
                row.status = if key.is_none() {
                    ScanStatus::MissingReferences
                } else {
                    ScanStatus::Unavailable
                };
                // An optional observation can fail after the decoder has
                // committed this picture. Only a failed prerequisite in the
                // same replay interval can prevent later scans.
                // Independent extended layers can cross another layer's
                // key. Only share a failed prefix when the record belongs
                // to the ordinary, track-wide replay interval.
                blocked = key.filter(|&start| {
                    (start..id).contains(&error.frame_id())
                        && graph.actions_for_record(id).all(|a| match a.kind {
                            ActionKind::Configure(_) => true,
                            ActionKind::Reconstruct(p) => graph
                                .picture(p)
                                .is_some_and(|p| p.layer.is_none_or(|l| l.extended.is_none())),
                            _ => false,
                        })
                });
                continue;
            }
        };
        // Publish a row atomically and only if it covers all reconstructions
        // in indexed order. A stale response cannot alias a different sample.
        if !verified_picture_uses(session, id, &uses) {
            row.status = ScanStatus::Unavailable;
            continue;
        }
        let mut targets = BTreeSet::new();
        for usage in uses {
            for target in usage.references {
                let users = scan.picture_users.entry(target).or_default();
                if users.last() != Some(&usage.picture) {
                    users.push(usage.picture);
                }
                targets.insert(producer(target)?.record);
            }
        }
        row.status = if targets.is_empty() {
            ScanStatus::NoReferences
        } else {
            ScanStatus::Verified
        };
        for target in targets {
            // Two pictures in one sample still have distinct picture IDs.
            // Their dependency must not make the sample a user of itself.
            if target != id {
                scan.users.entry(target).or_default().push(id);
            }
        }
    }
    Some(scan)
}

fn scan_with(
    session: &AnalysisSession,
    anchor: FrameId,
    region: Option<BlockRect>,
    cancelled: impl Fn() -> bool,
    mut decode: impl FnMut(FrameId) -> (DecodeState, Option<FrameId>),
) -> ReferenceScan {
    let (ids, truncated) = window(session, anchor);
    let mut scan = ReferenceScan {
        anchor,
        region,
        truncated,
        cancelled: false,
        frames: ids.into_iter().map(|id| candidates(session, id)).collect(),
        users: BTreeMap::new(),
        picture_users: BTreeMap::new(),
    };
    let mut area = None;
    // Cold seeks from a CRA skip leading RASLs. Their own replay may
    // still start at the previous IRAP, so keep the two paths separate.
    let mut blocked = BTreeMap::new();
    for row in &mut scan.frames {
        if cancelled() {
            scan.cancelled = true;
            break;
        }
        let (picture, start) = match replay_picture(session, row.id) {
            Ok(p) => p,
            Err(status) => {
                row.status = status;
                scan.truncated |= status == ScanStatus::ReplayLimit;
                continue;
            }
        };
        let unavailable = if picture.missing_slot_count() != 0 {
            ScanStatus::MissingReferences
        } else {
            ScanStatus::Unavailable
        };
        if blocked.get(&start).is_some_and(|&id| id < row.id) {
            row.status = unavailable;
            continue;
        }
        let (state, prerequisite) = decode(row.id);
        if cancelled() {
            scan.cancelled = true;
            break;
        }
        if let Some(id) = prerequisite {
            blocked.insert(start, id);
        }
        let DecodeState::Ready(preview) = state else {
            row.status = unavailable;
            continue;
        };
        if row.id == anchor {
            area = preview
                .blocks
                .as_ref()
                .and_then(|map| Region::new(anchor, region?, map.picture_geometry()));
        }
        let Some(map) = preview.blocks.as_ref() else {
            row.status = unavailable;
            continue;
        };
        let geometry = map.picture_geometry();
        let region = area.as_ref().filter(|_| {
            map.motion_grid().is_some() && row.edges.iter().any(|e| e.target == anchor)
        });
        let mut hits = 0;
        let usage = if map.coding_units().is_some() {
            // Generated recovery slots have no physical candidate edge.
            // Inspect the whole visible picture before certifying zero use.
            ReferenceUsage::from_coding_units(picture, &preview, &cancelled)
        } else if map.motion_grid().is_some() {
            if row.edges.is_empty() {
                row.status = if unavailable == ScanStatus::MissingReferences {
                    ScanStatus::MissingReferences
                } else {
                    ScanStatus::NoReferences
                };
                continue;
            }
            ReferenceUsage::analyze(
                picture,
                preview.width(),
                preview.height(),
                |component, x, y| {
                    let cell = map.for_component(component).prediction_at(x, y)?;
                    if let Some(area) = region {
                        hits += area.hits(picture, geometry, cell);
                    }
                    Some(cell)
                },
                &cancelled,
            )
        } else {
            None
        };
        if cancelled() {
            scan.cancelled = true;
            break;
        }
        let Some(usage) = usage else {
            row.status = unavailable;
            continue;
        };
        row.status = if row.edges.is_empty() {
            ScanStatus::NoReferences
        } else {
            ScanStatus::Verified
        };
        for edge in &mut row.edges {
            edge.coverage = usage.target(edge.target);
            if edge.target == anchor && region.is_some() {
                edge.overlap = Some(hits);
            }
            if edge.coverage.is_some_and(|c| c.used > 0) {
                edge.slice = first_used_slice(picture, &usage, edge.target);
                // The second field can predict from the first. Keep its
                // measured edge without making the picture its own user.
                if edge.target != row.id {
                    scan.users.entry(edge.target).or_default().push(row.id);
                }
            }
        }
    }
    scan
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use analyzer_core::{
        ByteSource, InputFormat,
        model::{MotionVector, Prediction},
    };

    use super::*;

    const OPEN_GOP: &[u8] = include_bytes!("../../decode/tests/open_gop.h265");
    const TRANSLATION: &[u8] = include_bytes!("../../decode/tests/translation.h265");

    fn stream(bytes: &'static [u8], format: InputFormat) -> AnalysisSession {
        analyzer_inputs::Inputs::from_source(ByteSource::from_bytes("sample", bytes.into()), format)
            .unwrap()
    }

    #[test]
    fn split_fields_count_one_picture_and_keep_the_second_field_reference() {
        let data = include_bytes!("../../decode/tests/paff-samples.mp4");
        let s = analyzer_inputs::Inputs::from_bytes("fields.mp4", data.as_slice().into(), None)
            .unwrap();
        for anchor in [FrameId(1), FrameId(5)] {
            let scan = scan_references(analyzer_decode::playback(), &s, anchor, None, || false);
            assert!(!scan.cancelled && !scan.truncated);
            assert_eq!(
                scan.frames.iter().map(|row| row.id.0).collect::<Vec<_>>(),
                [1, 3, 5, 7, 9, 11, 13]
            );
            assert!(scan.frames.iter().all(|row| row.status.is_verified()));
            let first = FrameId(1);
            let intra_pair = scan.edge(first, first).unwrap();
            assert_eq!(intra_pair.coverage.unwrap().used, 2048);
            assert_eq!(
                s.sub_unit(intra_pair.slice.unwrap()).unwrap().frame_id,
                FrameId(2)
            );
            assert!(!scan.users(first).contains(&first));
            assert!(scan.users(first).contains(&FrameId(5)));
        }
    }

    #[test]
    fn a_late_tile_group_marks_the_picture_as_replay_limited() {
        let data = include_bytes!("../../decode/tests/av1-tiles.ivf");
        // The first tile is inside the window. The last belongs to the same
        // action but is one record past the end, including intervening padding.
        let raw = [
            &data[44..1006],
            &[0x7a, 1, 0].repeat(MAX_ANALYSIS_RECORDS - 2),
            &data[1006..1531],
        ]
        .concat();
        let session = analyzer_inputs::Inputs::from_bytes("split.obu", raw.into(), None).unwrap();
        let graph = session.presentation();
        let id = graph.action(graph.displays()[0].trigger).unwrap().record;
        let scan = scan_references(analyzer_decode::playback(), &session, id, None, || false);
        assert_eq!(scan.frame(id).unwrap().status, ScanStatus::ReplayLimit);
        assert!(scan.truncated);
        assert!(!scan.cancelled);
    }

    #[test]
    fn av1_hidden_references_are_counted_once_even_on_later_redisplay() {
        let bytes = include_bytes!("../../decode/tests/av1-ref.ivf");
        let s =
            analyzer_inputs::Inputs::from_bytes("refs.ivf", bytes.as_slice().into(), None).unwrap();
        let scan = scan_references(analyzer_decode::playback(), &s, FrameId(2), None, || false);
        assert_eq!(scan.frames.len(), 18);
        assert!(scan.frames.iter().all(|r| r.status.is_verified()));
        // P4 is hidden in record 1 and used by P5 in the same record.
        assert!(scan.picture_users(PictureId(4)).contains(&PictureId(5)));
        assert!(scan.picture_users(PictureId(4)).contains(&PictureId(6)));
        assert_eq!(scan.frames[2].status, ScanStatus::NoReferences);
        assert!(!scan.users(FrameId(1)).contains(&FrameId(2)));
    }

    #[test]
    fn av2_keeps_both_reconstructions_of_one_sample_and_their_actual_sources() {
        // AVM 1.0.0: picture 1 uses slot 0. The left and right leaves of
        // picture 2 use slots 0 and 1, both before the refresh of picture 2.
        let s = stream(
            include_bytes!("../../inputs/tests/svt-av2.ivf"),
            analyzer_inputs::formats::IVF,
        );
        let scan = scan_references(analyzer_decode::playback(), &s, FrameId(1), None, || false);
        assert_eq!(
            scan.frame(FrameId(0)).unwrap().status,
            ScanStatus::NoReferences
        );
        assert_eq!(scan.frame(FrameId(1)).unwrap().status, ScanStatus::Verified);
        assert_eq!(
            scan.picture_users(PictureId(0)),
            [PictureId(1), PictureId(2)]
        );
        assert_eq!(scan.picture_users(PictureId(1)), [PictureId(2)]);
        assert_eq!(scan.users(FrameId(0)), [FrameId(1)]);
        assert!(scan.users(FrameId(1)).is_empty());
        assert!(scan.frame(FrameId(1)).unwrap().edges.is_empty());
    }

    #[test]
    fn av2_independent_x_failed_branch_does_not_block_a_sibling_after_the_same_key() {
        let raw = include_bytes!("../../../codec/av2/tests/data/avm-x-closed.obu");
        let [a, mut b, p, q] =
            [11..49, 49..89, 91..101, 101..112].map(|r| [&raw[..2], &raw[r]].concat());
        // The X1 header survives a short tile. Both X1's key and its P
        // picture fail before the dependent X0 picture is scanned.
        b[27] -= 1;
        b.pop();
        let data = [a, b, q, p].concat();
        let s = analyzer_inputs::Inputs::from_bytes("isolated.obu", data.into(), None).unwrap();
        let g = s.presentation();
        let record = |i: usize| g.action(g.pictures()[i].producer).unwrap().record;
        assert_eq!(s.nearest_restart_before(record(3)), Some(record(1)));
        let scan = scan_references(analyzer_decode::playback(), &s, record(0), None, || false);
        assert_eq!(
            scan.frame(record(2)).unwrap().status,
            ScanStatus::Unavailable
        );
        assert_eq!(scan.frame(record(3)).unwrap().status, ScanStatus::Verified);
        assert_eq!(scan.picture_users(PictureId(0)), [PictureId(3)]);
    }

    #[test]
    fn av2_a_failed_sibling_discards_the_entire_records_provisional_edges() {
        // All six reconstructions share one timestamp. Corrupt only the
        // last enhancement picture's declared raw hash, after its siblings
        // have already contributed provisional reference edges.
        let data = include_bytes!("../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
        let mut file = include_bytes!("../../inputs/tests/svt-av2.ivf")[..32].to_vec();
        file[24..28].copy_from_slice(&1u32.to_le_bytes());
        file.extend_from_slice(&(data.len() as u32).to_le_bytes());
        file.extend_from_slice(&0u64.to_le_bytes());
        file.extend_from_slice(data);
        for corrupt in [false, true] {
            if corrupt {
                let offset = file.len() - 2;
                file[offset] ^= 1;
            }
            let s =
                analyzer_inputs::Inputs::from_bytes("one.ivf", file.clone().into(), None).unwrap();
            assert_eq!(s.presentation().pictures().len(), 6);
            let scan = scan_references(analyzer_decode::playback(), &s, FrameId(0), None, || false);
            let status = scan.frame(FrameId(0)).unwrap().status;
            if corrupt {
                assert_eq!(status, ScanStatus::Unavailable);
                assert!(scan.picture_users.is_empty() && scan.users.is_empty());
            } else {
                assert_eq!(status, ScanStatus::Verified);
                assert!(!scan.picture_users(PictureId(0)).is_empty());
                assert!(scan.users(FrameId(0)).is_empty());
            }
        }
    }

    #[test]
    fn av2_tip_uses_both_inputs_and_keeps_the_next_layers_reference_history() {
        let s = stream(
            include_bytes!("../../../codec/av2/tests/data/avm-mlayer-edge.obu"),
            analyzer_inputs::formats::AV2_OBU,
        );
        let graph = s.presentation();
        let producer = |i: usize| graph.action(graph.pictures()[i].producer).unwrap().record;
        let scan = scan_references(analyzer_decode::playback(), &s, producer(0), None, || false);
        for i in 1..8 {
            assert_eq!(
                scan.frame(producer(i)).unwrap().status,
                ScanStatus::Verified
            );
        }
        // Full-picture interpolation consumes two earlier reconstructions
        // even though it doesn't carry its own coding-block traversal.
        for (picture, users) in [
            (0, &[1, 2, 4][..]),
            (2, &[3, 4, 6]),
            (4, &[5, 6]),
            (6, &[7]),
        ] {
            assert_eq!(
                scan.picture_users(PictureId(picture)),
                users.iter().copied().map(PictureId).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn vvc_inter_layer_use_keeps_the_hidden_base_with_the_same_poc() {
        let s = stream(
            include_bytes!("../../../codec/vvc/tests/vtm-ilrp.vvc"),
            analyzer_inputs::formats::VVC_ANNEX_B,
        );
        let graph = s.presentation();
        let producer = |i: usize| graph.action(graph.pictures()[i].producer).unwrap().record;
        let (base, upper) = (producer(0), producer(1));
        assert_ne!(base, upper);
        assert_eq!(
            graph.pictures()[0].output,
            analyzer_core::presentation::PictureOutput::Hidden
        );
        assert_eq!(
            s.picture_references(base).unwrap().poc,
            s.picture_references(upper).unwrap().poc
        );
        let region = BlockRect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let scan = scan_references(analyzer_decode::playback(), &s, base, Some(region), || {
            false
        });
        // The layered decoder budgets maps only for output layers. The
        // base's own usage is unknown, but the upper PU can still select it.
        assert_eq!(scan.frame(base).unwrap().status, ScanStatus::Unavailable);
        assert_eq!(scan.frame(upper).unwrap().status, ScanStatus::Verified);
        let edge = scan.edge(upper, base).unwrap();
        assert!(edge.coverage.unwrap().used > 0);
        assert!(edge.overlap.is_none());
        assert!(scan.users(base).contains(&upper));
    }

    #[test]
    fn vvc_subblock_use_matches_the_original_slice_and_each_luma_list() {
        let s = stream(
            include_bytes!("../../../codec/vvc/tests/vtm-tmvp-sb-split.vvc"),
            analyzer_inputs::formats::VVC_ANNEX_B,
        );
        let graph = s.presentation();
        let producer = |i: usize| graph.action(graph.pictures()[i].producer).unwrap().record;
        let upper = producer(5);
        let scan = scan_references(analyzer_decode::playback(), &s, upper, None, || false);
        assert_eq!(scan.frame(upper).unwrap().status, ScanStatus::Verified);
        // VTM 24.0 MotionBufLX, upper POC 2. The 64×64 PU has 128
        // L1-only and 128 bi-predicted cells. The remaining 32×64 and
        // 96×32 regions are L1-only and L0-only respectively.
        for (i, cells) in [(1, 320), (4, 384)] {
            let target = producer(i);
            let edge = scan.edge(upper, target).unwrap();
            let coverage = edge.coverage.unwrap();
            assert_eq!((coverage.used_cells, coverage.total_cells), (cells, 576));
            assert_eq!((coverage.used, coverage.total), (cells * 16, 96 * 96));
            assert!(scan.users(target).contains(&upper));
        }
        assert!(!scan.users(producer(3)).contains(&upper));
    }

    #[test]
    fn vvc_native_tiles_count_only_the_inter_picture_cells() {
        let s = stream(
            include_bytes!("../../../codec/vvc/tests/vvenc-tiles.vvc"),
            analyzer_inputs::formats::VVC_ANNEX_B,
        );
        let graph = s.presentation();
        let producer = |i: usize| graph.action(graph.pictures()[i].producer).unwrap().record;
        let (idr, leading) = (producer(0), producer(1));
        let scan = scan_references(analyzer_decode::playback(), &s, idr, None, || false);
        assert_eq!(scan.frame(idr).unwrap().status, ScanStatus::NoReferences);
        assert_eq!(scan.frame(leading).unwrap().status, ScanStatus::Verified);
        let edge = scan.edge(leading, idr).unwrap();
        let coverage = edge.coverage.unwrap();
        assert_eq!((coverage.used_cells, coverage.total_cells), (7776, 8192));
        assert_eq!(coverage.used, coverage.used_cells * 16);
        assert!(scan.users(idr).contains(&leading));
    }

    #[test]
    fn vvc_unavailable_maps_do_not_prove_zero_usage() {
        for data in [
            include_bytes!("../../../codec/vvc/tests/vtm-gdr-p.vvc").as_slice(),
            include_bytes!("../../../codec/vvc/tests/vtm-lt-gdr-cold.vvc").as_slice(),
        ] {
            let s = stream(data, analyzer_inputs::formats::VVC_ANNEX_B);
            let graph = s.presentation();
            let id = graph.action(graph.pictures()[0].producer).unwrap().record;
            let scan = scan_references(analyzer_decode::playback(), &s, id, None, || false);
            let row = scan.frame(id).unwrap();
            assert_eq!(row.status, ScanStatus::Unavailable);
            for edge in &row.edges {
                assert!(edge.coverage.is_none());
                assert!(!scan.users(edge.target).contains(&id));
            }
        }
    }

    #[test]
    fn vp9_picture_edges_distinguish_superframes_from_redisplay() {
        let bytes = include_bytes!("../../decode/tests/vp9-refs.ivf");
        let s = analyzer_inputs::Inputs::from_bytes("motion.ivf", bytes.as_slice().into(), None)
            .unwrap();
        let scan = scan_references(analyzer_decode::playback(), &s, FrameId(4), None, || false);
        assert_eq!(scan.frames.len(), 6);
        assert!(scan.frames.iter().all(|r| r.status.is_verified()));
        assert!(scan.picture_users(PictureId(0)).contains(&PictureId(1)));
        assert!(scan.picture_users(PictureId(1)).contains(&PictureId(2)));
        assert_eq!(scan.frames[4].status, ScanStatus::NoReferences);
        assert!(!scan.users(FrameId(1)).contains(&FrameId(4)));
    }

    #[test]
    fn verified_picture_users_include_real_invisible_references() {
        let bytes = include_bytes!("../../decode/tests/vp8-altref.ivf");
        let s = analyzer_inputs::Inputs::from_bytes("motion.ivf", bytes.as_slice().into(), None)
            .unwrap();
        let scan = scan_references(analyzer_decode::playback(), &s, FrameId(2), None, || false);
        assert!(scan.frames.iter().all(|r| r.status.is_verified()));
        assert!(scan.users(FrameId(1)).contains(&FrameId(2)));
        assert!(scan.picture_users(PictureId(1)).contains(&PictureId(2)));
        assert!(scan.picture_users(PictureId(4)).is_empty());
        let n = Cell::new(0);
        let scan = scan_references(analyzer_decode::playback(), &s, FrameId(2), None, || {
            n.set(n.get() + 1);
            n.get() > 3
        });
        assert!(scan.cancelled);
        assert!(
            scan.frames
                .iter()
                .all(|r| r.status == ScanStatus::Unscanned)
        );
        assert!(scan.picture_users(PictureId(1)).is_empty());
    }

    #[test]
    fn unused_candidate_is_absent_from_reverse_index() {
        let session = stream(TRANSLATION, analyzer_inputs::formats::HEVC_ANNEX_B);
        let region = BlockRect {
            x: 32,
            y: 32,
            width: 4,
            height: 4,
        };
        let scan = scan_references(
            analyzer_decode::playback(),
            &session,
            FrameId(3),
            Some(region),
            || false,
        );
        assert!(!scan.truncated && !scan.cancelled);
        assert_eq!(scan.frames.len(), 3);
        assert_eq!(scan.frames[0].status, ScanStatus::NoReferences);
        assert_eq!(scan.users(FrameId(3)), &[FrameId(4), FrameId(5)]);
        assert!(scan.users(FrameId(4)).is_empty());
        let actual = scan.edge(FrameId(5), FrameId(3)).unwrap();
        assert_eq!(actual.overlap, Some(16));
        assert_eq!(actual.coverage.unwrap().used, 4096);
        assert_eq!(
            actual.slice,
            Some(session.picture_references(FrameId(5)).unwrap().slices[0].sub_unit_id)
        );
        let unused = scan.edge(FrameId(5), FrameId(4)).unwrap();
        assert_eq!(unused.coverage.unwrap().used, 0);
        assert_eq!(unused.slice, None);
        assert_eq!(unused.overlap, None);
        let scan = scan_references(
            analyzer_decode::playback(),
            &session,
            FrameId(4),
            Some(region),
            || false,
        );
        assert_eq!(scan.edge(FrameId(5), FrameId(4)).unwrap().overlap, Some(0));
    }

    #[test]
    fn open_gop_keeps_reordered_users_and_targets_outside_the_window() {
        let session = stream(OPEN_GOP, analyzer_inputs::formats::HEVC_ANNEX_B);
        let scan = scan_references(
            analyzer_decode::playback(),
            &session,
            FrameId(4),
            None,
            || false,
        );
        let pocs: Vec<_> = scan
            .frames
            .iter()
            .map(|f| session.picture_references(f.id).unwrap().poc)
            .collect();
        assert_eq!(pocs, [0, 4, 2, 1, 3, 8, 6, 5, 7, 9]);
        assert!(scan.frames.iter().all(|f| f.status.is_verified()));
        let cra = scan.frames[5].id;
        let rasl = scan.frames[6].id;
        let prior = scan.frames[1].id;
        let tail = scan_references(analyzer_decode::playback(), &session, cra, None, || false);
        assert_eq!(tail.frames.len(), 5);
        assert!(tail.frame(prior).is_none());
        for result in [&scan, &tail] {
            let users = result.users(prior);
            assert_eq!(users.iter().filter(|&&id| id == rasl).count(), 1);
            assert_eq!(
                result.edge(rasl, prior).unwrap().coverage.unwrap().used,
                94 * 62
            );
        }
    }

    #[test]
    fn reverse_link_uses_the_first_predicting_slice() {
        let session = stream(OPEN_GOP, analyzer_inputs::formats::HEVC_ANNEX_B);
        let picture = session.picture_references(FrameId(4)).unwrap();
        // Both P slices list #3. Simulate an intra cell in the first one.
        let usage = ReferenceUsage::analyze(
            picture,
            4,
            8,
            |_, x, y| {
                let mv = MotionVector {
                    field: None,
                    dx: 0,
                    dy: 0,
                    ref_idx: 0,
                };
                Some(PredictionCell {
                    rows: Default::default(),
                    cell: BlockRect {
                        x,
                        y,
                        width: 4,
                        height: 4,
                    },
                    slice_index: usize::from(y != 0),
                    mode: if y == 0 {
                        Prediction::Intra
                    } else {
                        Prediction::Inter
                    },
                    motion: [(y != 0).then_some(mv), None],
                })
            },
            || false,
        )
        .unwrap();
        assert_eq!(
            first_used_slice(picture, &usage, FrameId(3)),
            Some(picture.slices[1].sub_unit_id)
        );
    }

    #[test]
    fn avc_b_skip_counts_visible_samples_of_both_references() {
        let session = stream(
            include_bytes!("../../decode/tests/avc_cabac.h264"),
            analyzer_inputs::formats::AVC_ANNEX_B,
        );
        let corner = BlockRect {
            x: 60,
            y: 44,
            width: 2,
            height: 2,
        };
        let scan = scan_references(
            analyzer_decode::playback(),
            &session,
            FrameId(2),
            Some(corner),
            || false,
        );
        for target in [FrameId(2), FrameId(3)] {
            assert_eq!(scan.users(target), &[FrameId(4)]);
            let edge = scan.edge(FrameId(4), target).unwrap();
            assert_eq!(edge.coverage.unwrap().used, 62 * 46);
            assert_eq!(edge.overlap, (target == FrameId(2)).then_some(4));
        }
    }

    #[test]
    fn projected_overlap_unions_both_lists_after_crop_and_fractional_motion() {
        let session = stream(TRANSLATION, analyzer_inputs::formats::HEVC_ANNEX_B);
        let mut picture = session.picture_references(FrameId(4)).unwrap().clone();
        picture.slices[0].lists[1] = vec![Some(FrameId(3))];
        let rect = BlockRect {
            x: 2,
            y: 2,
            width: 4,
            height: 4,
        };
        let source = PictureGeometry {
            crop: rect,
            coded_width: 8,
            coded_height: 8,
        };
        let target = PictureGeometry {
            crop: BlockRect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
            ..source
        };
        let region = Region::new(FrameId(3), rect, target).unwrap();
        let mv = |dx| {
            Some(MotionVector {
                field: None,
                dx,
                dy: 0,
                ref_idx: 0,
            })
        };
        let mut cell = PredictionCell {
            rows: Default::default(),
            cell: BlockRect { x: 0, y: 0, ..rect },
            slice_index: 0,
            mode: Prediction::Inter,
            motion: [mv(-1), None],
        };
        assert_eq!(region.hits(&picture, source, cell), 12);
        cell.motion[1] = mv(5);
        assert_eq!(region.hits(&picture, source, cell), 16);
        cell.cell.height = 5;
        assert_eq!(region.hits(&picture, source, cell), 0);
    }

    #[test]
    fn a_failed_prerequisite_blocks_only_the_same_replay_start() {
        let mut session = stream(OPEN_GOP, analyzer_inputs::formats::HEVC_ANNEX_B);
        let ids = window(&session, FrameId(4)).0;
        let slice = session.picture_references(ids[1]).unwrap().slices[0].sub_unit_id;
        let range = &mut session.sub_units[slice.0 as usize].byte_range;
        range.end = range.start + 1;
        let mut calls = Vec::new();
        let mut decoder = analyzer_decode::playback().video();
        let scan = scan_with(
            &session,
            ids[0],
            None,
            || false,
            |id| {
                let result = decoder.decode_for_scan(&session, id, || false);
                calls.push((id, result.1));
                result
            },
        );
        // The first target failure needs confirmation as a prerequisite.
        // CRA and trailing pictures can restart independently, RASLs cannot.
        assert_eq!(
            calls,
            [
                (ids[0], None),
                (ids[1], None),
                (ids[2], Some(ids[1])),
                (ids[5], None),
                (ids[9], None)
            ]
        );
        for (i, row) in scan.frames.iter().enumerate() {
            assert_eq!(row.status.is_verified(), matches!(i, 0 | 5 | 9));
            if !row.status.is_verified() {
                assert!(row.edges.iter().all(|e| e.coverage.is_none()));
            }
        }
        let mut cancelled = analyzer_decode::playback().video();
        let mut polls = 0;
        let (_, blocked) = cancelled.decode_for_scan(&session, ids[2], || {
            polls += 1;
            polls == 2
        });
        assert_eq!(blocked, None);
    }

    #[test]
    fn avc_closed_gop_preserves_its_budget_and_multi_slice_idr_has_no_references() {
        let bytes = include_bytes!("../../decode/tests/avc_cavlc.h264");
        let session = stream(bytes, analyzer_inputs::formats::AVC_ANNEX_B);
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(window(&session, ids[1]), (ids[..2].to_vec(), false));
        let id = ids[2];
        assert_eq!(session.picture_references(id).unwrap().slices.len(), 2);
        let scan = scan_references(analyzer_decode::playback(), &session, id, None, || false);
        assert_eq!(scan.frame(id).unwrap().status, ScanStatus::NoReferences);
    }

    #[test]
    fn avc_target_only_failures_do_not_poison_the_rest_of_the_gop() {
        let mut session = stream(
            include_bytes!("../../decode/tests/avc_cabac.h264"),
            analyzer_inputs::formats::AVC_ANNEX_B,
        );
        let ids = window(&session, FrameId(2)).0;
        let mut decoder = analyzer_decode::playback().video();
        let sub = session.frames[ids[1].0 as usize].sub_units[0];
        session.frames[ids[1].0 as usize].sub_units.clear();
        let (result, failure) = decoder.decode_for_scan(&session, ids[1], || false);
        assert!(matches!(result, DecodeState::Undecodable { .. }));
        assert_eq!(failure, None);
        session.frames[ids[1].0 as usize].sub_units.push(sub);
        let end = session.source.len();
        session.sub_units[sub.0 as usize].byte_range = end..end + 1;
        let (result, failure) = decoder.decode_for_scan(&session, ids[2], || false);
        assert!(matches!(result, DecodeState::Undecodable { .. }));
        assert_eq!(failure, Some(ids[1]));
    }

    #[test]
    fn cancellation_retains_a_verified_prefix_and_unknown_candidates() {
        let session = stream(TRANSLATION, analyzer_inputs::formats::HEVC_ANNEX_B);
        let count = Cell::new(0);
        let run = |limit| {
            count.set(0);
            scan_references(
                analyzer_decode::playback(),
                &session,
                FrameId(3),
                None,
                || {
                    count.set(count.get() + 1);
                    count.get() >= limit
                },
            )
        };
        let complete = run(usize::MAX);
        assert!(!complete.cancelled);
        let partial = run(count.get() - 1);
        assert!(partial.cancelled);
        assert_eq!(partial.users(FrameId(3)), &[FrameId(4)]);
        assert_eq!(partial.frames[2].status, ScanStatus::Unscanned);
        assert!(
            partial
                .edge(FrameId(5), FrameId(4))
                .unwrap()
                .coverage
                .is_none()
        );
        let empty = run(0);
        assert!(empty.cancelled);
        assert!(
            empty
                .frames
                .iter()
                .all(|f| f.status == ScanStatus::Unscanned)
        );
    }

    #[test]
    fn gaps_and_damage_do_not_produce_measured_zeroes() {
        let session = stream(&OPEN_GOP[260..], analyzer_inputs::formats::HEVC_ANNEX_B);
        let scan = scan_references(
            analyzer_decode::playback(),
            &session,
            FrameId(3),
            None,
            || false,
        );
        assert!(
            scan.frames[1..4]
                .iter()
                .all(|f| f.status == ScanStatus::MissingReferences)
        );
        let mut session = stream(TRANSLATION, analyzer_inputs::formats::HEVC_ANNEX_B);
        session.frames[5].is_corrupted = true;
        let scan = scan_references(
            analyzer_decode::playback(),
            &session,
            FrameId(3),
            None,
            || false,
        );
        assert_eq!(scan.frames[2].status, ScanStatus::Damaged);
        assert!(
            scan.edge(FrameId(5), FrameId(4))
                .unwrap()
                .coverage
                .is_none()
        );
        assert_eq!(scan.users(FrameId(3)), &[FrameId(4)]);
    }

    #[test]
    fn oversized_gop_keeps_the_requested_anchor_and_reports_truncation() {
        let mut bytes = TRANSLATION.to_vec();
        let session = stream(TRANSLATION, analyzer_inputs::formats::HEVC_ANNEX_B);
        let last = &TRANSLATION[session.frames[5].byte_range.clone()];
        for _ in 0..MAX_PICTURES {
            bytes.extend_from_slice(last);
        }
        let source = ByteSource::from_bytes("long.h265", bytes.into());
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let last = session.frames.last().unwrap().id;
        let (ids, truncated) = window(&session, last);
        assert!(truncated);
        assert_eq!(ids.len(), MAX_PICTURES);
        assert_eq!(ids.last(), Some(&last));
    }
}
