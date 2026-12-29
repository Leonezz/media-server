//! Audio element assignment. ISO/IEC 14496-3:2019 Table 1.23 (indexed
//! configurations) and ISO/IEC 13818-7 §8.5.2.2 (program configuration).
//! Indexed elements are positional. A PCE instead names each element by
//! kind and tag, independently of its order in the access unit.

use crate::mpeg4_configuration::program_config_element::{ChannelElement, ProgramConfigElement};

use super::{AacCoreConfigError, CoreProfile, ElementKind, KnownFrequencyIndex};

/// Ordered as they appear in interleaved PCM. Only speakers present in
/// the current program are included. A sole FrontCenter denotes mono.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Speaker {
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    BackLeft,
    BackRight,
    FrontLeftOfCenter,
    FrontRightOfCenter,
    BackCenter,
    SideLeft,
    SideRight,
    TopCenter,
    TopFrontLeft,
    TopFrontRight,
    TopFrontCenter,
    TopBackLeft,
    TopBackRight,
    TopBackCenter,
    Lfe2,
    TopSideLeft,
    TopSideRight,
    BottomFrontCenter,
    BottomFrontLeft,
    BottomFrontRight,
}

use Speaker::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    Single(Speaker),
    Pair(Speaker, Speaker),
    Bass(Speaker),
}

use Group::*;

impl Group {
    const fn id(self) -> ElementKind {
        match self {
            Single(_) => ElementKind::Single,
            Pair(_, _) => ElementKind::Pair,
            Bass(_) => ElementKind::LowFrequency,
        }
    }

    const fn first(self) -> Speaker {
        match self {
            Single(s) | Pair(s, _) | Bass(s) => s,
        }
    }
}

const CENTER: Group = Single(FrontCenter);
const FRONT: Group = Pair(FrontLeft, FrontRight);
const INNER: Group = Pair(FrontLeftOfCenter, FrontRightOfCenter);
const BACK: Group = Pair(BackLeft, BackRight);
const SIDE: Group = Pair(SideLeft, SideRight);
const REAR: Group = Single(BackCenter);
const SUB: Group = Bass(Lfe);
const HEIGHT: Group = Pair(TopFrontLeft, TopFrontRight);

/// The largest indexed configuration is 22.2 (16 elements, 24 channels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Routing {
    groups: [(Group, Option<u8>); 16],
    len: u8,
    speakers: [Speaker; 24],
    channels: u8,
    coupling: [Option<bool>; 16],
}

impl Routing {
    fn empty() -> Self {
        Self {
            groups: [(CENTER, None); 16],
            len: 0,
            speakers: [FrontCenter; 24],
            channels: 0,
            coupling: [None; 16],
        }
    }

    fn indexed_groups(layout: u8) -> Result<&'static [Group], AacCoreConfigError> {
        Ok(match layout {
            1 => &[CENTER],
            2 => &[FRONT],
            3 => &[CENTER, FRONT],
            4 => &[CENTER, FRONT, REAR],
            5 => &[CENTER, FRONT, BACK],
            6 => &[CENTER, FRONT, BACK, SUB],
            7 => &[CENTER, INNER, FRONT, BACK, SUB],
            11 => &[CENTER, FRONT, SIDE, REAR, SUB],
            12 => &[CENTER, FRONT, SIDE, BACK, SUB],
            13 => &[
                CENTER,
                INNER,
                FRONT,
                SIDE,
                BACK,
                REAR,
                SUB,
                Bass(Lfe2),
                Single(TopFrontCenter),
                HEIGHT,
                Pair(TopSideLeft, TopSideRight),
                Single(TopCenter),
                Pair(TopBackLeft, TopBackRight),
                Single(TopBackCenter),
                Single(BottomFrontCenter),
                Pair(BottomFrontLeft, BottomFrontRight),
            ],
            14 => &[CENTER, FRONT, BACK, SUB, HEIGHT],
            _ => return Err(AacCoreConfigError::Channels(layout)),
        })
    }

    pub(super) fn first_kind(layout: u8) -> Option<ElementKind> {
        Self::indexed_groups(layout).ok()?.first().map(|g| g.id())
    }

    pub(super) fn indexed(layout: u8) -> Result<Self, AacCoreConfigError> {
        let mut output = Self::empty();
        for &group in Self::indexed_groups(layout)? {
            output.push(group, None)?;
        }
        output.finish()
    }

    pub(super) fn from_pce(
        pce: &ProgramConfigElement,
        sample_rate: u32,
        profile: CoreProfile,
    ) -> Result<Self, AacCoreConfigError> {
        if profile.program_type() != Some(pce.object_type) {
            return Err(AacCoreConfigError::Profile);
        }
        if KnownFrequencyIndex::from_hz(sample_rate).map(KnownFrequencyIndex::index)
            != Some(pce.sampling_frequency_index)
        {
            return Err(AacCoreConfigError::SampleRate);
        }
        let mut output = Self::empty();
        let count = |items: &[ChannelElement]| {
            items
                .iter()
                .map(|e| 1 + usize::from(e.is_cpe))
                .sum::<usize>()
        };
        // Front elements are ordered from center outwards. The optional
        // center SCE is first. Two SCEs can represent one stereo pair.
        let front: &[Speaker] = match count(&pce.front_channel_elements) {
            0 => &[],
            1 => &[FrontCenter],
            2 => &[FrontLeft, FrontRight],
            3 => &[FrontCenter, FrontLeft, FrontRight],
            4 => &[FrontLeftOfCenter, FrontRightOfCenter, FrontLeft, FrontRight],
            5 => &[
                FrontCenter,
                FrontLeftOfCenter,
                FrontRightOfCenter,
                FrontLeft,
                FrontRight,
            ],
            _ => return Err(AacCoreConfigError::Channels(0)),
        };
        output.place(&pce.front_channel_elements, front)?;
        let side: &[Speaker] = match count(&pce.side_channel_elements) {
            0 => &[],
            2 => &[SideLeft, SideRight],
            _ => return Err(AacCoreConfigError::Channels(0)),
        };
        output.place(&pce.side_channel_elements, side)?;
        // Back elements run outside in, with an optional final center.
        // A number of encoders put both surround pairs in the back list.
        let back: &[Speaker] = match count(&pce.back_channel_elements) {
            0 => &[],
            1 => &[BackCenter],
            2 => &[BackLeft, BackRight],
            3 if side.is_empty() => &[SideLeft, SideRight, BackCenter],
            3 => &[BackLeft, BackRight, BackCenter],
            4 if side.is_empty() => &[SideLeft, SideRight, BackLeft, BackRight],
            _ => return Err(AacCoreConfigError::Channels(0)),
        };
        output.place(&pce.back_channel_elements, back)?;
        for (i, &tag) in pce.lfe_element_tag_select.iter().enumerate() {
            let speaker = match i {
                0 => Lfe,
                1 => Lfe2,
                _ => return Err(AacCoreConfigError::Channels(0)),
            };
            output.push(Bass(speaker), Some(tag))?;
        }
        for cc in &pce.valid_cc_elements {
            if pce.object_type.check_coupling(cc.is_ind_sw).is_err() {
                return Err(AacCoreConfigError::Profile);
            }
            let slot = output
                .coupling
                .get_mut(usize::from(cc.tag_select))
                .ok_or(AacCoreConfigError::Channels(0))?;
            if slot.replace(cc.is_ind_sw).is_some() {
                return Err(AacCoreConfigError::Channels(0));
            }
        }
        output.finish()
    }

    #[cfg(feature = "decode")]
    pub(super) fn declares_coupling(&self, tag: u8, independent: bool) -> bool {
        self.coupling[usize::from(tag)] == Some(independent)
    }

    fn place(
        &mut self,
        elements: &[ChannelElement],
        mut positions: &[Speaker],
    ) -> Result<(), AacCoreConfigError> {
        for e in elements {
            let group = if e.is_cpe {
                let pair = Pair(positions[0], positions[1]);
                positions = &positions[2..];
                if !matches!(pair, INNER | FRONT | SIDE | BACK) {
                    return Err(AacCoreConfigError::Channels(0));
                }
                pair
            } else {
                let mono = Single(positions[0]);
                positions = &positions[1..];
                mono
            };
            self.push(group, Some(e.tag_select))?;
        }
        Ok(())
    }

    fn push(&mut self, group: Group, tag: Option<u8>) -> Result<(), AacCoreConfigError> {
        let i = self.len as usize;
        let j = self.channels as usize;
        let size = 1 + usize::from(matches!(group, Pair(_, _)));
        if i == self.groups.len()
            || j + size > self.speakers.len()
            || tag.is_some()
                && self.groups[..i]
                    .iter()
                    .any(|&(prev, old)| prev.id() == group.id() && old == tag)
        {
            return Err(AacCoreConfigError::Channels(0));
        }
        self.groups[i] = (group, tag);
        self.len += 1;
        self.speakers[j] = group.first();
        if let Pair(_, right) = group {
            self.speakers[j + 1] = right;
        }
        self.channels += size as u8;
        Ok(())
    }

    fn finish(mut self) -> Result<Self, AacCoreConfigError> {
        if self.channels == 0 {
            return Err(AacCoreConfigError::Channels(0));
        }
        self.speakers[..self.channels as usize].sort_unstable();
        if self.speakers().windows(2).any(|p| p[0] == p[1]) {
            return Err(AacCoreConfigError::Channels(0));
        }
        Ok(self)
    }

    pub(super) const fn channels(&self) -> usize {
        self.channels as usize
    }
    pub(super) fn speakers(&self) -> &[Speaker] {
        &self.speakers[..self.channels()]
    }

    #[cfg(feature = "decode")]
    pub(super) fn element(&self, index: usize) -> Option<ElementKind> {
        self.groups[..self.len as usize]
            .get(index)
            .map(|(g, _)| g.id())
    }

    /// Ordered SCEs and CPEs in transmission order. Each one owns a
    /// separate LD-SBR header and may map to a different PCM index.
    pub(super) fn full_range_elements(&self) -> impl Iterator<Item = (u8, bool)> + '_ {
        self.groups[..self.len as usize]
            .iter()
            .enumerate()
            .filter_map(|(index, (group, _))| {
                let kind = group.id();
                if kind == ElementKind::LowFrequency {
                    return None;
                }
                let first = self
                    .channel(index, kind, None)
                    .expect("validated indexed group");
                Some((first, kind == ElementKind::Pair))
            })
    }

    pub(super) fn channel(&self, index: usize, id: ElementKind, tag: Option<u8>) -> Option<u8> {
        let groups = &self.groups[..self.len as usize];
        let (group, _) = groups.iter().enumerate().find_map(|(i, (g, t))| {
            (g.id() == id && t.map_or(index == i, |t| Some(t) == tag)).then_some((g, t))
        })?;
        self.speakers()
            .iter()
            .position(|&s| s == group.first())
            .map(|i| i as u8)
    }
}
