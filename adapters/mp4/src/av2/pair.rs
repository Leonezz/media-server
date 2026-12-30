//! AV2-ISOBMFF §§2.1, 3.3.1 and 3.5.1.1. A TU owns a composition
//! timestamp. A later instruction can release its implicit picture, while
//! a show-existing instruction uses the timestamp of the SEF itself.

use std::{collections::VecDeque, sync::Arc};

use codec_av2::assembly::Av2OutputOrder;
use media_core::sample::SampleClock;
use mp4_formats::{
    boxes::{TrackHeaderBox, TrackHeaderFlags},
    fourcc::FourCC,
};

use super::{matching_composition_time, matching_decode_clocks};
use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    inventory::SampleVisualGroups,
};

/// ISO/IEC 14496-12 §8.3.2. The complete display transform shared by a
/// paired colour and alpha track, independent of track IDs and edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2PairLayout {
    matrix: [i32; 9],
    width_fixed: u32,
    height_fixed: u32,
    size_is_aspect_ratio: bool,
}

impl From<&TrackHeaderBox> for Av2PairLayout {
    fn from(header: &TrackHeaderBox) -> Self {
        Self {
            matrix: header.matrix,
            width_fixed: header.width_fixed,
            height_fixed: header.height_fixed,
            size_is_aspect_ratio: header.full_header.flags & TrackHeaderFlags::SIZE_IS_ASPECT_RATIO
                != 0,
        }
    }
}

impl Av2PairLayout {
    pub(crate) fn apply(self, header: &mut TrackHeaderBox) {
        header.matrix = self.matrix;
        header.width_fixed = self.width_fixed;
        header.height_fixed = self.height_fixed;
        header.full_header.flags &= !TrackHeaderFlags::SIZE_IS_ASPECT_RATIO;
        if self.size_is_aspect_ratio {
            header.full_header.flags |= TrackHeaderFlags::SIZE_IS_ASPECT_RATIO;
        }
    }
}

/// The single display instruction in a checked colour or auxiliary TU.
/// `id` uniquely identifies its sample in the track, including for SEF.
#[derive(Clone)]
pub struct Av2PlaneTime<T> {
    pub id: T,
    pub clock: SampleClock,
    pub dts_ns: u64,
    pub pts_ns: u64,
    pub dimensions: (u32, u32),
    /// Sample-entry ratio, or square pixels if the entry omits pasp.
    pub aspect: (u32, u32),
    /// Resolved on the source sample, including a fragment-local default.
    pub visual_groups: Option<Arc<SampleVisualGroups>>,
}

/// A pair released at the same composition time. A group-specific conflict
/// retains the two source IDs for inspection, but precludes composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2PlaneMatch<T> {
    pub colour: T,
    pub alpha: T,
    pub visual_issue: Option<(T, FourCC)>,
}

impl<T: Copy> Av2PlaneTime<T> {
    fn aspect_ratio(&self) -> (u32, u32) {
        self.visual_groups
            .as_ref()
            .and_then(|g| g.pixel_aspect_ratio)
            .map_or(self.aspect, |p| (p.entry.h_spacing, p.entry.v_spacing))
    }

    // ISO/IEC 14496-12 §12.1.4. Signed offsets are relative to picture
    // centre. Keep all four fractions exact, including half-pixel positions.
    fn aperture(&self) -> [(i64, i64); 4] {
        let Some(crop) = self.visual_groups.as_ref().and_then(|g| g.clean_aperture) else {
            return [
                (self.dimensions.0.into(), 1),
                (self.dimensions.1.into(), 1),
                (0, 1),
                (0, 1),
            ];
        };
        let c = crop.entry;
        [
            (c.clean_aperture_width_n, c.clean_aperture_width_d),
            (c.clean_aperture_height_n, c.clean_aperture_height_d),
            (c.horiz_off_n, c.horiz_off_d),
            (c.vert_off_n, c.vert_off_d),
        ]
        .map(|(n, d)| (n.into(), d.into()))
    }

    fn match_mask(&self, alpha: &Self) -> Mp4AdapterResult<Av2PlaneMatch<T>> {
        if !matching_composition_time(self.clock, alpha.clock)
            || self.pts_ns != alpha.pts_ns
            || self.dimensions != alpha.dimensions
        {
            return Err(unavailable());
        }
        let planes = [self, alpha];
        let (x, y) = self.aspect_ratio();
        let (u, v) = alpha.aspect_ratio();
        let visual_issue = if let Some(issue) = planes.iter().find_map(|p| {
            p.visual_groups
                .as_ref()?
                .unsupported
                .map(|kind| (p.id, kind))
        }) {
            Some(issue)
        } else if u64::from(x) * u64::from(v) != u64::from(y) * u64::from(u) {
            // Fixed incompatible descriptions still invalidate the track
            // binding. A timed property only affects its own display.
            let plane = planes
                .into_iter()
                .find(|p| {
                    p.visual_groups
                        .as_ref()
                        .is_some_and(|g| g.pixel_aspect_ratio.is_some())
                })
                .ok_or_else(unavailable)?;
            Some((plane.id, FourCC::PASR))
        } else if self
            .aperture()
            .into_iter()
            .zip(alpha.aperture())
            .any(|((n, d), (a, b))| n * b != a * d)
        {
            let plane = planes
                .into_iter()
                .find(|p| {
                    p.visual_groups
                        .as_ref()
                        .is_some_and(|g| g.clean_aperture.is_some())
                })
                .ok_or_else(unavailable)?;
            Some((plane.id, FourCC::CASG))
        } else {
            None
        };
        Ok(Av2PlaneMatch {
            colour: self.id,
            alpha: alpha.id,
            visual_issue,
        })
    }
}

/// A pair of tracks with a common decode cadence, but potentially distinct
/// composition offsets, reference updates and implicit output schedules.
/// Only the currently pending and unpaired releases are retained.
#[derive(Clone)]
pub struct Av2PairTimeline<T> {
    colour: Plane<T>,
    alpha: Plane<T>,
}

#[derive(Clone)]
struct Plane<T> {
    previous: Option<SampleClock>,
    pending: Vec<Av2PlaneTime<T>>,
    released: VecDeque<Av2PlaneTime<T>>,
    last_cts: Option<i128>,
}

impl<T> Default for Plane<T> {
    fn default() -> Self {
        Self {
            previous: None,
            pending: Vec::new(),
            released: VecDeque::new(),
            last_cts: None,
        }
    }
}

impl<T> Default for Av2PairTimeline<T> {
    fn default() -> Self {
        Self {
            colour: Plane::default(),
            alpha: Plane::default(),
        }
    }
}

fn unavailable() -> Mp4AdapterError {
    Mp4AdapterError::UnsupportedCodec(
        "AV2 colour and alpha require complete outputs on a common presentation timeline".into(),
    )
}

impl<T: Copy + Eq> Plane<T> {
    fn follows(&self, clock: SampleClock) -> bool {
        self.previous.is_none_or(|p| {
            p.timescale == clock.timescale
                && p.dts.checked_add(u64::from(p.duration)) == Some(clock.dts)
        })
    }

    fn observe(
        &mut self,
        sample: Av2PlaneTime<T>,
        displayed: impl IntoIterator<Item = T>,
    ) -> Mp4AdapterResult<()> {
        let clock = sample.clock;
        if !self.follows(clock)
            || self
                .pending
                .iter()
                .chain(&self.released)
                .any(|s| s.id == sample.id)
            || matches!(sample.dimensions, (0, _) | (_, 0))
            || matches!(sample.aspect, (0, _) | (_, 0))
        {
            return Err(unavailable());
        }
        self.previous = Some(clock);
        // Register first. A multi-slot refresh can release the very picture
        // being installed, even before the explicit output of a later frame.
        self.pending.push(sample);
        for id in displayed {
            let index = self
                .pending
                .iter()
                .position(|s| s.id == id)
                .ok_or_else(unavailable)?;
            let frame = self.pending.swap_remove(index);
            let cts = frame.clock.pts();
            if self.last_cts.is_some_and(|prior| cts <= prior) {
                return Err(unavailable());
            }
            self.last_cts = Some(cts);
            self.released.push_back(frame);
        }
        if self.pending.len() > Av2OutputOrder::<T>::MAX_PENDING_PER_LAYER {
            return Err(unavailable());
        }
        Ok(())
    }
}

impl<T: Copy + Eq> Av2PairTimeline<T> {
    /// Advance the decode clocks of two leading samples discarded on an
    /// open start (§7.4.4). Neither produces a display or releases the OLK.
    pub fn discard_leading(
        &mut self,
        colour: SampleClock,
        alpha: SampleClock,
    ) -> Mp4AdapterResult<()> {
        if self.colour.previous.is_none()
            || self.alpha.previous.is_none()
            || !matching_decode_clocks(colour, alpha)
            || !self.colour.follows(colour)
            || !self.alpha.follows(alpha)
        {
            return Err(unavailable());
        }
        self.colour.previous = Some(colour);
        self.alpha.previous = Some(alpha);
        Ok(())
    }

    /// Submit the next sample in decoding order on each track. In frame
    /// order, supply implicit releases before the instruction, its own ID
    /// for an immediate display or SEF, then implicit releases after it.
    /// Returns newly matched sample IDs in presentation order. Failure
    /// consumes neither sample. Call [Self::finish] before using the result.
    pub fn push(
        &mut self,
        colour: Av2PlaneTime<T>,
        alpha: Av2PlaneTime<T>,
        colour_display: impl IntoIterator<Item = T>,
        alpha_display: impl IntoIterator<Item = T>,
    ) -> Mp4AdapterResult<Vec<Av2PlaneMatch<T>>> {
        let mut staged = self.clone();
        let mut pairs = Vec::new();
        staged.advance(colour, alpha, colour_display, alpha_display, |_, pair| {
            pairs.push(pair);
            Ok(())
        })?;
        *self = staged;
        Ok(pairs)
    }

    /// Advance an uncommitted copy. The writer additionally checks every
    /// matched instant on its own output clock, without imposing that
    /// precision limit on source inspection.
    pub(crate) fn advance(
        &mut self,
        colour: Av2PlaneTime<T>,
        alpha: Av2PlaneTime<T>,
        colour_display: impl IntoIterator<Item = T>,
        alpha_display: impl IntoIterator<Item = T>,
        mut matched: impl FnMut(&Av2PlaneTime<T>, Av2PlaneMatch<T>) -> Mp4AdapterResult<()>,
    ) -> Mp4AdapterResult<()> {
        if !matching_decode_clocks(colour.clock, alpha.clock) || colour.dts_ns != alpha.dts_ns {
            return Err(unavailable());
        }
        self.colour.observe(colour, colour_display)?;
        self.alpha.observe(alpha, alpha_display)?;
        // Each sample creates exactly one obligation. Once the matching
        // prefix is removed, the unmatched FIFO is bounded by the other
        // layer's pending reference slots.
        while let (Some(c), Some(a)) = (self.colour.released.front(), self.alpha.released.front()) {
            matched(c, c.match_mask(a)?)?;
            self.colour.released.pop_front();
            self.alpha.released.pop_front();
        }
        Ok(())
    }

    /// True when a cut after this sample leaves neither plane waiting for
    /// an output instruction or a matching display on the other track.
    pub fn is_complete(&self) -> bool {
        [&self.colour, &self.alpha]
            .into_iter()
            .all(|s| s.previous.is_some() && s.pending.is_empty() && s.released.is_empty())
    }

    /// A cut or EOF supplies no decoder output instruction. Never infer a
    /// display from a remaining reference or a physical sample count.
    pub fn finish(&self) -> Mp4AdapterResult<()> {
        if self.is_complete() {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}
