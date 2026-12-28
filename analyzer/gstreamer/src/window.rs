//! Prepare a bounded, self-contained batch in decode order. Resolve every
//! output against its original PTS, including pictures discarded as preroll.
use std::collections::BTreeMap;

use analyzer_core::{AnalysisSession, FrameId, presentation::Restart};
use analyzer_display_source::{Framed420, H26x420, Request, Sample};
use analyzer_playback::{ColorConversion, display::PlaneFormat};

use super::Failure;

// At the display limit eight BGRA images occupy less than 64 MiB.
const MAX_PICTURES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NalFormat {
    Avc,
    Avc3,
    Hvc1,
    Hev1,
}

impl NalFormat {
    fn parse(fourcc: [u8; 4]) -> Option<Self> {
        Some(match &fourcc {
            b"avc1" => Self::Avc,
            b"avc3" => Self::Avc3,
            b"hvc1" => Self::Hvc1,
            b"hev1" => Self::Hev1,
            _ => return None,
        })
    }

    pub fn stream(self) -> (&'static str, &'static str) {
        match self {
            Self::Avc => ("video/x-h264", "avc"),
            Self::Avc3 => ("video/x-h264", "avc3"),
            Self::Hvc1 => ("video/x-h265", "hvc1"),
            Self::Hev1 => ("video/x-h265", "hev1"),
        }
    }
}

pub(super) struct Unit {
    pub sample: Sample,
    /// Hidden frames advance reference state without an output token.
    pub pts: Option<u64>,
    pub dts: Option<u64>,
    pub key: bool,
}

#[derive(Debug)]
pub(super) struct Picture {
    pub id: FrameId,
    pub color: Option<ColorConversion>,
}

/// Removing an entry at most once prevents duplicate or unknown timestamps
/// from ever becoming a second display. An EOS with holes invalidates it all.
#[derive(Default)]
pub(super) struct Timeline {
    // Keep original signed timestamps. ClockTime reserves u64::MAX for NONE.
    origin: i64,
    pictures: BTreeMap<i64, Picture>,
}

impl Timeline {
    pub(super) fn insert(&mut self, stamp: i64, id: FrameId) -> Option<&mut Picture> {
        use std::collections::btree_map::Entry;
        let Entry::Vacant(vacant) = self.pictures.entry(stamp) else {
            return None;
        };
        Some(vacant.insert(Picture { id, color: None }))
    }

    /// Only retained images carry a color, and prefetch ends at any
    /// change in the signal used to negotiate the batch.
    pub(super) fn signal(&self) -> Option<analyzer_core::VideoColor> {
        self.pictures
            .values()
            .find_map(|p| p.color)
            .map(ColorConversion::effective)
    }

    pub fn take(&mut self, stamp: u64) -> Result<Picture, Failure> {
        let time = self
            .origin
            .checked_add_unsigned(stamp)
            .ok_or(Failure::Identity)?;
        self.pictures.remove(&time).ok_or(Failure::Identity)
    }

    pub fn complete(self) -> Result<(), Failure> {
        self.pictures
            .is_empty()
            .then_some(())
            .ok_or(Failure::Identity)
    }
}

pub(super) enum Input {
    Nalu(NalFormat, H26x420),
    Frame(Framed420),
}

impl Input {
    pub fn size(&self) -> [u32; 2] {
        match self {
            Self::Nalu(_, shape) => shape.size,
            Self::Frame(shape) => shape.size,
        }
    }

    fn following_color(
        &self,
        session: &AnalysisSession,
        request: &Request<'_>,
        id: FrameId,
    ) -> Option<ColorConversion> {
        let next = Request::new(session, id)?;
        if next.key() != request.key() || next.color().effective() != request.color().effective() {
            return None;
        }
        // Framed replay has already validated each action against one layout.
        if let Self::Nalu(_, shape) = self {
            let candidate = next.h26x_420()?;
            if candidate.size != shape.size
                || candidate.depth != shape.depth
                || candidate.scan != shape.scan
                || candidate.profile != shape.profile
            {
                return None;
            }
        }
        Some(next.color())
    }

    fn depth(&self) -> u8 {
        match self {
            Self::Nalu(_, shape) => shape.depth,
            Self::Frame(shape) => shape.profile.depth(),
        }
    }
}

pub(super) struct Batch {
    pub input: Input,
    pub output: PlaneFormat,
    pub units: Vec<Unit>,
    pub timeline: Timeline,
}

impl Batch {
    pub fn prepare(
        session: &AnalysisSession,
        request: &Request<'_>,
        target: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<Self> {
        let following = MAX_PICTURES - 1;
        let (input, samples): (_, Vec<_>) = if let Some(format) = NalFormat::parse(request.format())
        {
            let shape = request.h26x_420()?;
            let samples = request
                .batch(following, cancelled)?
                .into_iter()
                .map(|s| (s, true))
                .collect();
            (Input::Nalu(format, shape), samples)
        } else {
            let (shape, frames) = request.framed_batch_420(following, cancelled)?;
            let samples = frames
                .into_iter()
                .map(|f| (f.sample, f.display.is_some()))
                .collect();
            (Input::Frame(shape), samples)
        };
        Self::from_samples(session, request, target, input, samples, cancelled)
    }

    fn from_samples(
        session: &AnalysisSession,
        request: &Request<'_>,
        target: FrameId,
        input: Input,
        samples: Vec<(Sample, bool)>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<Self> {
        let output = match input.depth() {
            8 => PlaneFormat::Nv12,
            10 => PlaneFormat::P010Le,
            _ => return None,
        };
        let mut timeline = Timeline::default();
        let mut count = 0;
        let mut retained = 0;
        let mut earliest = i64::MAX;
        let mut latest = i64::MIN;

        // All actions split out of one source record share its clocks.
        // Commit the record as a unit, including any hidden frames. A bad
        // optional record must not change the origin of the accepted ones.
        for group in samples.chunk_by(|a, b| a.0.id == b.0.id) {
            if cancelled() {
                return None;
            }
            let (s, _) = &group[0];
            let id = s.id;
            let lo = earliest.min(s.pts).min(s.dts.unwrap_or(s.pts));
            let hi = latest.max(s.pts).max(s.dts.unwrap_or(s.pts));
            if s.prefix.is_some() || lo.abs_diff(hi) == u64::MAX {
                break;
            }
            if group.iter().any(|(_, visible)| *visible) {
                // Prefetch follows source order. A following B picture
                // can have a presentation time earlier than the target.
                let color = if id == target {
                    Some(request.color())
                } else if id > target {
                    let Some(color) = input.following_color(session, request, id) else {
                        break;
                    };
                    Some(color)
                } else {
                    None
                };
                let Some(picture) = timeline.insert(s.pts, id) else {
                    break;
                };
                picture.color = color;
                retained += usize::from(color.is_some());
            }
            earliest = lo;
            latest = hi;
            count += group.len();
        }
        if !(1..=MAX_PICTURES).contains(&retained) {
            return None;
        }
        timeline.origin = earliest;
        let mut units = Vec::with_capacity(count);
        for (sample, visible) in samples.into_iter().take(count) {
            if cancelled() {
                return None;
            }
            let key = match &input {
                Input::Nalu(..) => session.presentation().restart(sample.id) == Restart::Candidate,
                Input::Frame(_) => units.is_empty(),
            };
            units.push(Unit {
                pts: visible.then(|| earliest.abs_diff(sample.pts)),
                dts: sample.dts.map(|dts| earliest.abs_diff(dts)),
                key,
                sample,
            });
        }
        Some(Self {
            input,
            output,
            units,
            timeline,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameKind;
    use analyzer_inputs::Inputs;
    use std::path::PathBuf;

    #[test]
    fn avc_frame_grid_reaches_the_output_and_bounds_prefetch() {
        use crate::output::Layout;
        use analyzer_display_source::FrameScan;

        let bytes = include_bytes!("../../display-source/tests/support/avc-frame.mp4").as_slice();
        let session = Inputs::from_bytes("frame.mp4", bytes.into(), None).unwrap();
        let target = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let request = Request::new(&session, target).unwrap();
        let mut batch = Batch::prepare(&session, &request, target, &mut || false).unwrap();
        assert_eq!(
            Layout::for_batch(&batch).scan,
            FrameScan::AvcFrameInFieldSequence
        );
        assert!(batch.units.len() > 1);
        let next = batch.units[1].sample.id;
        assert!(
            batch
                .input
                .following_color(&session, &request, next)
                .is_some()
        );

        // Isolate a change of scan mode while leaving the profile, size,
        // sample description and color of the next picture unchanged.
        let Input::Nalu(_, shape) = &mut batch.input else {
            panic!()
        };
        shape.scan = FrameScan::Progressive;
        assert!(
            batch
                .input
                .following_color(&session, &request, next)
                .is_none()
        );
    }

    #[test]
    fn optional_pts_conflict_leaves_the_complete_target_and_its_clock_intact() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../landing/media/analyzer/gallery.mp4");
        let session = Inputs::open_file(&path).unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .take(2)
            .collect();
        let prepare = |target, extreme| {
            let request = Request::new(&session, target).unwrap();
            let input = Input::Nalu(
                NalFormat::parse(request.format()).unwrap(),
                request.h26x_420().unwrap(),
            );
            let mut samples: Vec<_> = request
                .batch(1, &mut || false)
                .unwrap()
                .into_iter()
                .map(|s| (s, true))
                .collect();
            assert_eq!(samples[1].0.id, ids[1]);
            samples[0].0.pts = if extreme { i64::MAX } else { 12 };
            samples[0].0.dts = Some(-5);
            samples[1].0.pts = samples[0].0.pts;
            samples[1].0.dts = Some(i64::MIN);
            Batch::from_samples(&session, &request, target, input, samples, &mut || false)
        };
        for extreme in [false, true] {
            let mut batch = prepare(ids[0], extreme).unwrap();
            assert_eq!(batch.units.len(), 1);
            assert_eq!(batch.units[0].dts, Some(0));
            let pts = batch.units[0].pts.unwrap();
            assert_eq!(pts, if extreme { (i64::MAX as u64) + 5 } else { 17 });
            assert_eq!(batch.timeline.take(pts).unwrap().id, ids[0]);
            batch.timeline.complete().unwrap();
            assert!(prepare(ids[1], extreme).is_none());
        }
    }

    #[test]
    fn prefetch_retains_following_b_pictures_even_when_their_pts_is_earlier() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../landing/media/analyzer/gallery.mp4");
        let session = Inputs::open_file(&path).unwrap();
        let ids = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .take(40)
            .collect::<Vec<_>>();
        let i = ids
            .windows(2)
            .position(|p| session.presentation_time_us(p[0]) > session.presentation_time_us(p[1]))
            .unwrap();
        let target = ids[i];
        let request = Request::new(&session, target).unwrap();
        let mut batch = Batch::prepare(&session, &request, target, &mut || false).unwrap();
        let mut retained = Vec::new();
        for unit in batch.units {
            let picture = batch.timeline.take(unit.pts.unwrap()).unwrap();
            if picture.color.is_some() {
                retained.push(picture.id);
            }
        }
        assert_eq!(retained, ids[i..i + MAX_PICTURES]);
        batch.timeline.complete().unwrap();
    }
}
