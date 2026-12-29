//! The PVC vector is indexed on the sixteen nominal time slots. The
//! variable trailing border belongs to the noise grid, not this vector.
use super::{AACCodecError, AACCodecResult, EnvelopeData, SbrGrid, SbrPrefix};
use crate::sbr::USAC_SLOTS;
use std::num::NonZeroU8;
use wire_codec::{BitCursor, InspectLabel, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.divMode", spec = media_standards::ISO_23003_3_2020, clause = "Table 54")]
#[repr(u8)]
pub enum PvcDivision {
    Single = 0,
    Variable2 = 1,
    Variable3 = 2,
    Variable4 = 3,
    Fixed2 = 4,
    Fixed4 = 5,
    Fixed8 = 6,
    Fixed16 = 7,
}

impl From<PvcDivision> for u8 {
    fn from(mode: PvcDivision) -> Self {
        mode as u8
    }
}

impl TryFrom<u8> for PvcDivision {
    type Error = AACCodecError;
    fn try_from(code: u8) -> AACCodecResult<Self> {
        match code {
            0 => Ok(Self::Single),
            1 => Ok(Self::Variable2),
            2 => Ok(Self::Variable3),
            3 => Ok(Self::Variable4),
            4 => Ok(Self::Fixed2),
            5 => Ok(Self::Fixed4),
            6 => Ok(Self::Fixed8),
            7 => Ok(Self::Fixed16),
            _ => Err(AACCodecError::InvalidSyntax("invalid PVC division mode")),
        }
    }
}

impl PvcDivision {
    fn fixed_width(self) -> Option<u8> {
        match self {
            Self::Single | Self::Variable2 | Self::Variable3 | Self::Variable4 => None,
            Self::Fixed2 => Some(8),
            Self::Fixed4 => Some(4),
            Self::Fixed8 => Some(2),
            Self::Fixed16 => Some(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 54", semantics = "6.2.12.2", reference(spec=media_standards::ISO_23003_7_2022,clause="4.3.8.2",role=constraint))]
#[wire_transient(
    reuse_pvc_id,
    rename = "reuse_pvcID",
    doc = "Carry the last ID from the preceding PVC frame."
)]
#[wire_transient(grid_info, doc = "A new ID follows for this fixed segment.")]
pub struct PvcSegment {
    /// Distance to this boundary from the previous one (coded value + 1).
    /// Absent at the first boundary and for all fixed divisions.
    #[wire(unit = "slots")]
    pub length: Option<NonZeroU8>,
    /// Transmitted ID, absent for a continuation.
    #[wire(rename = "pvcID")]
    pub pvc_id: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 54", semantics = "6.2.12.2")]
pub struct PvcEnvelope {
    /// Partition of the sixteen slots into variable or fixed segments.
    #[wire(rename = "divMode", values = PvcDivision)]
    div_mode: PvcDivision,
    /// Time-smoothing mode (Table 103).
    #[wire(rename = "nsMode")]
    pub ns_mode: bool,
    /// One entry per signalled division.
    #[wire(rename = "segment")]
    segments: Vec<PvcSegment>,
    #[wire(skip)]
    inherited: Option<u8>,
}

impl PvcEnvelope {
    pub fn division(&self) -> PvcDivision {
        self.div_mode
    }

    pub fn segments(&self) -> &[PvcSegment] {
        &self.segments
    }

    /// Effective IDs in slot order. A missing predecessor leaves the
    /// leading continuation unknown until the first transmitted ID.
    pub fn ids(&self) -> [Option<u8>; USAC_SLOTS as usize] {
        let mut ids = [self.inherited; USAC_SLOTS as usize];
        let mut start = 0;
        for (i, segment) in self.segments.iter().enumerate() {
            if let Some(width) = self.div_mode.fixed_width() {
                start = i * usize::from(width);
            } else if let Some(distance) = segment.length {
                start += usize::from(distance.get());
            }
            if let Some(id) = segment.pvc_id {
                ids[start..].fill(Some(id));
            }
        }
        ids
    }

    fn previous_id(previous: Option<&SbrPrefix>) -> AACCodecResult<Option<u8>> {
        let Some(previous) = previous else {
            return Ok(None);
        };
        if matches!(
            previous.timing().and_then(|t| t.grids.first()),
            Some(SbrGrid::Envelope(_))
        ) {
            return Err(AACCodecError::InvalidSyntax(
                "PVC ID reuse after a non-PVC frame",
            ));
        }
        Ok(
            match previous
                .spectrum()
                .and_then(|s| s.payload.envelopes.first())
            {
                Some(EnvelopeData::Pvc(p)) => p
                    .segments
                    .iter()
                    .rev()
                    .find_map(|s| s.pvc_id)
                    .or(p.inherited),
                _ => None,
            },
        )
    }

    pub(super) fn read(
        b: &mut impl BitCursor,
        independent: bool,
        previous: Option<&SbrPrefix>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let div_mode = b.try_map_bits(f.div_mode, 3, |v| PvcDivision::try_from(v as u8))?;
        let ns_mode = b.bit(f.ns_mode)?;
        let fixed = div_mode.fixed_width();
        let count = fixed.map_or_else(|| u8::from(div_mode) + 1, |width| USAC_SLOTS / width);
        let mut segments = Vec::with_capacity(count.into());
        let mut inherited = None;
        let mut start = 0;
        for i in 0..count {
            segments.push(b.scope_indexed(f.segments, i.into(), |b| {
                let f = &PvcSegment::F;
                let length = if i != 0 && fixed.is_none() {
                    let bits = match start {
                        13.. => 1,
                        11.. => 2,
                        7.. => 3,
                        _ => 4,
                    };
                    let distance = b.u8_bits(f.length, bits)? + 1;
                    start += distance;
                    // Every segment, including this one, needs at least one slot.
                    if start > USAC_SLOTS - (count - i) {
                        return Err(b.field_error(
                            f.length,
                            AACCodecError::InvalidSyntax("PVC ID boundary outside frame"),
                        ));
                    }
                    NonZeroU8::new(distance)
                } else {
                    None
                };
                let explicit = if i == 0 && independent {
                    true
                } else if fixed.is_some() {
                    b.bit(f.grid_info)?
                } else {
                    i != 0 || !b.bit(f.reuse_pvc_id)?
                };
                if i == 0 && !explicit {
                    let field = if fixed.is_some() {
                        f.grid_info
                    } else {
                        f.reuse_pvc_id
                    };
                    inherited = Self::previous_id(previous).map_err(|e| b.field_error(field, e))?;
                }
                let pvc_id = explicit.then(|| b.u8_bits(f.pvc_id, 7)).transpose()?;
                Ok(PvcSegment { length, pvc_id })
            })?);
        }
        Ok(Self {
            div_mode,
            ns_mode,
            segments,
            inherited,
        })
    }
}
