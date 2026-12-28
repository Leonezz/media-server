//! Display instructions of one coded picture. Keep the sequence's coding
//! unit independent of the requested display cadence and source scan type.

use std::{fmt, sync::Arc};

use serde::Serialize;
use wire_codec::BitSpan;

use super::ReferenceError;
use crate::{SubUnitId, model::SampleRows};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldParity {
    Top,
    Bottom,
}

impl FieldParity {
    pub fn rows(self) -> SampleRows {
        match self {
            Self::Top => SampleRows::TopField,
            Self::Bottom => SampleRows::BottomField,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldAssociation {
    Unspecified,
    Previous,
    Next,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceScan {
    Interlaced,
    Progressive,
    Unspecified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DisplayStructure {
    Frame,
    FrameDoubling,
    FrameTripling,
    /// One coded frame displayed as two or three alternating fields.
    Interlaced {
        first: FieldParity,
        repeat_first: bool,
    },
    /// One independently reconstructed field. The hint refers to output order.
    Field {
        parity: FieldParity,
        association: FieldAssociation,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PictureSignal {
    pub structure: DisplayStructure,
    pub scan: SourceScan,
    pub duplicate: bool,
    /// Bit span local to the complete unit, including its header. A projected
    /// unit retains its own mapping back to the individual source fragments.
    pub unit: SubUnitId,
    pub span: BitSpan,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TimingIndication {
    NotSignalled,
    Missing,
    Signalled(Box<PictureSignal>),
    Failed(Arc<ReferenceError>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PictureTiming {
    pub field_sequence: bool,
    pub indication: TimingIndication,
}

impl PictureTiming {
    /// Never turn contradictory declarations into a field pairing decision.
    /// Preserve their original values for inspection in `indication`.
    pub fn structure(&self) -> Option<DisplayStructure> {
        let TimingIndication::Signalled(signal) = &self.indication else {
            return None;
        };
        (self.field_sequence == matches!(signal.structure, DisplayStructure::Field { .. }))
            .then_some(signal.structure)
    }
}

impl fmt::Display for PictureTiming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.field_sequence {
            f.write_str(" · field sequence")?;
        }
        match &self.indication {
            TimingIndication::NotSignalled if !self.field_sequence => Ok(()),
            TimingIndication::NotSignalled | TimingIndication::Missing => {
                f.write_str(" · missing picture timing")
            }
            TimingIndication::Failed(error) => write!(f, " · {error}"),
            TimingIndication::Signalled(signal) => {
                use DisplayStructure::*;
                match signal.structure {
                    Frame => f.write_str(" · progressive frame")?,
                    FrameDoubling => f.write_str(" · frame doubling")?,
                    FrameTripling => f.write_str(" · frame tripling")?,
                    Interlaced {
                        first,
                        repeat_first,
                    } => {
                        write!(f, " · {first:?} field first")?;
                        if repeat_first {
                            f.write_str(" · repeat first field")?;
                        }
                    }
                    Field {
                        parity,
                        association,
                    } => {
                        write!(f, " · {parity:?} field")?;
                        match association {
                            FieldAssociation::Unspecified => {}
                            FieldAssociation::Previous => f.write_str(" · paired with previous")?,
                            FieldAssociation::Next => f.write_str(" · paired with next")?,
                        }
                    }
                }
                if signal.duplicate {
                    f.write_str(" · duplicate")?;
                }
                if self.structure().is_none() {
                    f.write_str(" · inconsistent picture timing")?;
                }
                Ok(())
            }
        }
    }
}
