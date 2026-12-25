//! Prepare a bounded, self-contained batch in decode order. Resolve every
//! output against its original PTS, including pictures discarded as preroll.
use std::collections::BTreeMap;

use analyzer_core::{AnalysisSession, FrameId, presentation::Restart};
use analyzer_display_source::{H26x420, Request, Sample};
use analyzer_playback::{ColorConversion, display::PlaneFormat};

use super::Failure;

// At the display limit eight BGRA images occupy less than 64 MiB.
const MAX_PICTURES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Codec {
    Avc,
    Avc3,
    Hvc1,
    Hev1,
}

impl Codec {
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
    pub pts: u64,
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
pub(super) struct Timeline(BTreeMap<u64, Picture>);

impl Timeline {
    pub(super) fn insert(&mut self, stamp: u64, id: FrameId) -> Option<&mut Picture> {
        use std::collections::btree_map::Entry;
        let Entry::Vacant(vacant) = self.0.entry(stamp) else {
            return None;
        };
        Some(vacant.insert(Picture { id, color: None }))
    }

    pub fn take(&mut self, stamp: u64) -> Result<Picture, Failure> {
        self.0.remove(&stamp).ok_or(Failure::Identity)
    }

    pub fn complete(self) -> Result<(), Failure> {
        self.0.is_empty().then_some(()).ok_or(Failure::Identity)
    }
}

pub(super) struct Batch {
    pub source: H26x420,
    pub codec: Codec,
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
        let codec = Codec::parse(request.format())?;
        let source = request.h26x_420()?;
        let output = match source.depth {
            8 => PlaneFormat::Nv12,
            10 => PlaneFormat::P010Le,
            _ => return None,
        };
        let samples = request.batch(MAX_PICTURES - 1, cancelled)?;
        // ClockTime is unsigned, with u64::MAX reserved for NONE. Preserve
        // composition offsets, arbitrary signed time origins and absent DTS.
        let origin = samples
            .iter()
            .map(|s| s.pts.min(s.dts.unwrap_or(s.pts)))
            .min()?;
        let stamp = |value: i64| {
            let nanoseconds = origin.abs_diff(value);
            (nanoseconds != u64::MAX).then_some(nanoseconds)
        };
        let mut timeline = Timeline::default();
        let mut units = Vec::with_capacity(samples.len());
        let mut retained = 0;
        for sample in samples {
            let Sample {
                id,
                pts,
                dts,
                prefix,
                ..
            } = sample;
            if cancelled() || prefix.is_some() {
                return None;
            }
            let pts = stamp(pts)?;
            let picture = timeline.insert(pts, id)?;
            // The preview cursor consumes dependencies in source order. A
            // B picture following the requested reference can display earlier.
            // Use timestamps for identity only, never as a prefetch boundary.
            if id == target {
                picture.color = Some(request.color());
                retained = 1;
            } else if retained > 0 {
                let next = Request::new(session, id)?;
                let shape = next.h26x_420()?;
                if next.key() != request.key()
                    || shape.size != source.size
                    || shape.depth != source.depth
                    || shape.profile != source.profile
                {
                    return None;
                }
                picture.color = Some(next.color());
                retained += 1;
            }
            units.push(Unit {
                sample,
                pts,
                dts: match dts {
                    Some(v) => Some(stamp(v)?),
                    None => None,
                },
                key: session.presentation().restart(id) == Restart::Candidate,
            });
        }
        if !(1..=MAX_PICTURES).contains(&retained) {
            return None;
        }
        Some(Self {
            source,
            codec,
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
            let picture = batch.timeline.take(unit.pts).unwrap();
            if picture.color.is_some() {
                retained.push(picture.id);
            }
        }
        assert_eq!(retained, ids[i..i + MAX_PICTURES]);
        batch.timeline.complete().unwrap();
    }
}
