//! H.266 V4 §§3, 7.4.2.2, 7.4.3.8 and 8.1. Picture and subpicture
//! associations can diverge after an IRAP subpicture in a mixed picture.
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
            } else if input
                .slices
                .iter()
                .all(|s| matches!(s.nal_unit_type, RadlNut | RaslNut))
            {
                // The assembler has proved there are at least two distinct types.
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

// The assembler validates the mapping from IDs to contiguous, increasing
// picture addresses. Multiple slices in one region advance its history once.
pub(super) fn groups(slices: &[VvcSliceHeader]) -> impl Iterator<Item = &[VvcSliceHeader]> {
    slices.chunk_by(|a, b| a.sh_subpic_id == b.sh_subpic_id)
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

#[derive(Debug, Clone, Copy)]
struct RecoveryPoint {
    target: i64,
    first_recovered: Option<i32>,
}

impl RecoveryPoint {
    // Eq. (76). If the exact recovery POC is absent, the smallest greater
    // POC is the recovery point. It must follow every previously decoded
    // picture in output order, so a later candidate cannot undercut it.
    fn recovering(&mut self, pos: &Position) -> VvcCodecResult<bool> {
        if i64::from(pos.poc) < self.target {
            return Ok(true);
        }
        if self.first_recovered.is_some_and(|first| pos.poc < first)
            || (self.first_recovered.is_none() && pos.previous_max.is_some_and(|p| p >= pos.poc))
        {
            return Err(VvcCodecError::picture("invalid GDR recovery picture order"));
        }
        self.first_recovered.get_or_insert(pos.poc);
        Ok(false)
    }
}

#[derive(Debug, Clone)]
pub(super) struct Refresh {
    kind: VvcNaluType,
    poc: i32,
    clvss: bool,
    cold_gdr: Option<RecoveryPoint>,
    later_gdr: Option<RecoveryPoint>,
    preceding_max: Option<i32>,
    preceding_refresh: Option<i32>,
    leading: LeadingWindow,
    max_rasl: Option<i32>,
    min_radl: Option<i32>,
}

impl Refresh {
    pub fn start(kind: VvcNaluType, pos: &Position, prior: Option<&Self>) -> VvcCodecResult<Self> {
        if kind.is_irap() && pos.previous_max.is_some_and(|p| p >= pos.poc) {
            return Err(VvcCodecError::picture("IRAP precedes a previous picture"));
        }
        let mut refresh = Self::new(kind, pos);
        refresh.preceding_refresh = prior.map(Self::last_refresh);
        Ok(refresh)
    }

    fn last_refresh(&self) -> i32 {
        self.preceding_refresh.map_or(self.poc, |p| p.max(self.poc))
    }

    fn new(kind: VvcNaluType, pos: &Position) -> Self {
        let recovery = pos.recovery_count.map(|n| RecoveryPoint {
            target: i64::from(pos.poc) + i64::from(n),
            first_recovered: None,
        });
        Self {
            kind,
            poc: pos.poc,
            clvss: pos.clvss,
            cold_gdr: recovery.filter(|_| pos.clvss),
            later_gdr: recovery.filter(|_| !pos.clvss),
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
        if let Some(later) = &mut self.later_gdr {
            later.recovering(pos)?;
        }
        let recovering = match &mut self.cold_gdr {
            Some(cold) => cold.recovering(pos)?,
            None => false,
        };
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
