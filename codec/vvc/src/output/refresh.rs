//! H.266 V4 §§3, 7.4.2.2, 7.4.3.8 and 8.1. Picture and subpicture
//! associations can diverge after an IRAP subpicture in a mixed picture.
use std::collections::{BTreeMap, BTreeSet};

use super::sequence::Input;
use crate::{VvcCodecError, VvcCodecResult, VvcNaluType, access::VvcSliceHeader};
use VvcNaluType::*;

/// §3.118 is the only leading-picture definition that permits mixed types.
/// In particular, an IDR subpicture never makes its entire picture an IDR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Uniform(VvcNaluType),
    MixedRasl,
    Mixed,
}

impl Kind {
    pub fn of(input: &Input<'_>) -> VvcCodecResult<Self> {
        let first = input
            .slices
            .first()
            .ok_or_else(|| VvcCodecError::picture("missing coded slice"))?;
        Ok(
            if !input
                .config
                .picture()
                .prefix
                .pps_mixed_nalu_types_in_pic_flag
            {
                Self::Uniform(first.nal_unit_type)
            } else if VvcSliceHeader::rasl_picture(input.slices) {
                Self::MixedRasl
            } else {
                Self::Mixed
            },
        )
    }

    pub fn refresh(self) -> Option<VvcNaluType> {
        match self {
            Self::Uniform(kind) if kind.is_irap() || kind == GdrNut => Some(kind),
            _ => None,
        }
    }

    pub fn leading(self) -> bool {
        matches!(self, Self::Uniform(RadlNut | RaslNut) | Self::MixedRasl)
    }

    fn rasl(self) -> bool {
        matches!(self, Self::Uniform(RaslNut) | Self::MixedRasl)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    None,
    InactiveOnly,
    SkippedRasl,
    Recovering,
}

impl Recovery {
    pub fn hidden(self) -> bool {
        matches!(self, Self::SkippedRasl | Self::Recovering)
    }
    pub fn allows_generated(self, active: bool) -> bool {
        self.hidden() || (!active && self == Self::InactiveOnly)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Role {
    pub kind: Kind,
    pub recovery: Recovery,
    pub first_field: bool,
}

/// §8.3.2. Across layers even the CTU grid can change. Only the spatial
/// extent, treatment and ID need to be retained for an active reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Region {
    pub id: u16,
    pub treated_as_picture: bool,
    pub ctu_log2: u8,
    pub extent: [u32; 4],
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Subpicture {
    pub region: Region,
    pub role: Role,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeadingWindow {
    Open,
    FirstField,
    Leading,
    Closed,
}

/// Common facts for the whole picture and every subpicture of the AU.
pub(super) struct Position {
    pub poc: i32,
    pub previous_max: Option<i32>,
    pub recovery_count: Option<u32>,
    pub clvss: bool,
    pub fields: bool,
}

impl Position {
    // Eq. (76) can exceed the representable POC of any later picture.
    fn recovery_target(&self) -> Option<i64> {
        self.recovery_count
            .map(|n| i64::from(self.poc) + i64::from(n))
    }
}

/// §7.4.2.2 forbids GDR in mixed pictures. All subpictures share the
/// layer's recovery points even when several GDR periods overlap.
#[derive(Debug, Clone, Default)]
pub(super) struct RecoveryPoints {
    pending: BTreeSet<i32>,
    // Disjoint [target, first greater POC) intervals. A later picture here
    // would place an already decoded picture after the true recovery point.
    gaps: BTreeMap<i32, i32>,
}

impl RecoveryPoints {
    pub fn observe(&mut self, pos: &Position) -> VvcCodecResult<()> {
        const MAX_RANGES: usize = 1 << 16;
        let invalid = || VvcCodecError::picture("invalid GDR recovery picture order");
        let poc = pos.poc;
        if self
            .gaps
            .range(..=poc)
            .next_back()
            .is_some_and(|(_, &end)| poc < end)
        {
            return Err(invalid());
        }
        if let Some(target) = pos.recovery_target().and_then(|n| i32::try_from(n).ok()) {
            self.pending.insert(target);
            if self.pending.len() > MAX_RANGES {
                return Err(VvcCodecError::unsupported("GDR recovery point budget"));
            }
        }
        let Some(&first) = self.pending.first().filter(|&&t| t <= poc) else {
            return Ok(());
        };
        if pos.previous_max.is_some_and(|p| p >= poc) {
            return Err(invalid());
        }
        // Every crossed target has the same candidate. An exact hit needs
        // no entry after this call because coded POCs must be unique.
        while self.pending.first().is_some_and(|&t| t <= poc) {
            self.pending.pop_first();
        }
        if first < poc {
            // The new upper bound exceeds every previously coded POC.
            // Coalesce any touching intervals, never evict a constraint.
            let mut start = first;
            while let Some((&previous, &end)) = self.gaps.last_key_value()
                && end >= start
            {
                start = start.min(previous);
                self.gaps.pop_last();
            }
            if self.gaps.len() == MAX_RANGES {
                return Err(VvcCodecError::unsupported("GDR recovery gap budget"));
            }
            self.gaps.insert(start, poc);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(super) struct Refresh {
    kind: VvcNaluType,
    poc: i32,
    vsei_irap: Option<i32>,
    clvss: bool,
    cold_gdr: Option<i64>,
    preceding_max: Option<i32>,
    preceding_refresh: Option<i32>,
    leading: LeadingWindow,
    max_rasl: Option<i32>,
    min_radl: Option<i32>,
}

impl Refresh {
    // H.274 §3.4 and H.266 D.12.1. A zero-count GDR is an IRAP for
    // these SEI messages. Do not change VVC's NAL or recovery semantics.
    pub fn previous_irap(&self) -> Option<i32> {
        self.vsei_irap
    }

    // A nonzero GDR between this picture and the previous IRAP leaves
    // no association under H.266 §§3.7–3.8. Do not assign RAP IDs then.
    pub fn associated_irap(&self) -> Option<i32> {
        self.vsei_irap.filter(|&poc| poc == self.poc)
    }

    pub fn start(kind: VvcNaluType, pos: &Position, prior: Option<&Self>) -> VvcCodecResult<Self> {
        if kind.is_irap() && pos.previous_max.is_some_and(|p| p >= pos.poc) {
            return Err(VvcCodecError::picture("IRAP precedes a previous picture"));
        }
        let mut refresh = Self::new(kind, pos);
        if refresh.vsei_irap.is_none() && !pos.clvss {
            refresh.vsei_irap = prior.and_then(Self::previous_irap);
        }
        refresh.preceding_refresh = prior.map(Self::last_refresh);
        Ok(refresh)
    }

    fn last_refresh(&self) -> i32 {
        self.preceding_refresh.map_or(self.poc, |p| p.max(self.poc))
    }

    fn new(kind: VvcNaluType, pos: &Position) -> Self {
        Self {
            kind,
            poc: pos.poc,
            vsei_irap: (kind.is_irap() || (kind == GdrNut && pos.recovery_count == Some(0)))
                .then_some(pos.poc),
            clvss: pos.clvss,
            cold_gdr: pos.recovery_target().filter(|_| pos.clvss),
            preceding_max: pos.previous_max,
            preceding_refresh: None,
            leading: LeadingWindow::Open,
            max_rasl: None,
            min_radl: None,
        }
    }

    pub fn classify(&mut self, kind: Kind, pos: &Position) -> VvcCodecResult<Role> {
        if !pos.clvss
            && let Some(refresh) = kind.refresh()
        {
            // GDR periods can overlap (H.266.1 V3 §6.6.3.13.4, GDR_D).
            // A later GDR has NoOutputBeforeRecoveryFlag == 0. It cannot
            // remove or extend the suppression interval of the first GDR.
            let cold = self.cold_gdr;
            *self = Self::start(refresh, pos, Some(self))?;
            if refresh == GdrNut {
                self.cold_gdr = cold;
            }
        }
        let mut first_field = false;
        if kind.leading() {
            self.check_leading(kind, pos.poc)?;
        } else if kind.refresh().is_none() {
            if self.kind.is_irap() && pos.poc <= self.poc {
                return Err(VvcCodecError::picture("trailing picture precedes IRAP"));
            }
            // Field sequences allow one non-leading picture before the first
            // leading picture, and none between two leading pictures.
            first_field = self.kind.is_irap() && pos.fields && self.leading == LeadingWindow::Open;
            self.leading = if first_field {
                LeadingWindow::FirstField
            } else {
                LeadingWindow::Closed
            };
        }
        let recovering = self
            .cold_gdr
            .is_some_and(|target| i64::from(pos.poc) < target);
        let recovery = if self.clvss && kind.rasl() {
            Recovery::SkippedRasl
        } else if recovering || (pos.clvss && kind == Kind::Uniform(GdrNut)) {
            Recovery::Recovering
        } else if pos.clvss
            || (self.clvss && self.kind == CraNut && (kind.leading() || first_field))
        {
            Recovery::InactiveOnly
        } else {
            Recovery::None
        };
        Ok(Role {
            kind,
            first_field,
            recovery,
        })
    }

    fn check_leading(&mut self, kind: Kind, poc: i32) -> VvcCodecResult<()> {
        if !self.kind.is_irap()
            || self.kind == IdrNLp
            || poc >= self.poc
            || self.leading == LeadingWindow::Closed
        {
            return Err(VvcCodecError::picture("invalid leading picture"));
        }
        self.leading = LeadingWindow::Leading;
        if kind.rasl() {
            if self.kind != CraNut
                || self.preceding_refresh.is_some_and(|p| poc <= p)
                || self.min_radl.is_some_and(|p| poc >= p)
            {
                return Err(VvcCodecError::picture("invalid RASL picture order"));
            }
            self.max_rasl = Some(self.max_rasl.map_or(poc, |p| p.max(poc)));
        } else {
            if self.preceding_max.is_some_and(|p| poc <= p)
                || self.max_rasl.is_some_and(|p| poc <= p)
            {
                return Err(VvcCodecError::picture("invalid RADL picture order"));
            }
            self.min_radl = Some(self.min_radl.map_or(poc, |p| p.min(poc)));
        }
        Ok(())
    }
}
