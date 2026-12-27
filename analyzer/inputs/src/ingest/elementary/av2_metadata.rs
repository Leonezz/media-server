//! Preserve the codec's choices, including superseded declarations, without
//! retaining the metadata payloads or reconstructing layer/persistence rules.

use std::{collections::BTreeSet, ops::Range};

use codec_av2::{
    assembly::{Av2CodedFrame, Av2MetadataSource},
    metadata::{Av2DecodedFrameHash, Av2MetadataPayload, Av2MetadataType, Av2ResolvedTimecode},
    obu::Av2Obu,
};

use crate::SubUnitId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2MetadataOrigin {
    pub obu: SubUnitId,
    /// Index in the grouped OBU, or zero for the short form.
    pub unit_index: u16,
    pub kind: Av2MetadataType,
    /// Absolute source bytes, absent for cancellations.
    pub payload: Option<Range<usize>>,
    pub external: bool,
    pub inherited: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Av2FrameMetadata {
    pub active: Box<[Av2MetadataOrigin]>,
    pub updates: Box<[Av2MetadataOrigin]>,
    /// The clock value and the declarations of hours, minutes and seconds.
    pub timecode: Option<(Av2ResolvedTimecode, [Av2MetadataOrigin; 3])>,
    /// A frame can carry both a whole-frame and a per-plane declaration.
    pub hashes: Box<[Av2DecodedFrameHash]>,
}

impl Av2FrameMetadata {
    pub(super) fn bind(
        frame: &Av2CodedFrame,
        mut parameter: impl FnMut(usize, &Av2Obu) -> Option<SubUnitId>,
    ) -> Option<Self> {
        let mut hashes = Vec::new();
        let mut seen = BTreeSet::new();
        let mut bind = |source: &Av2MetadataSource| {
            let obu = parameter(source.offset(), source.obu())?;
            let unit_index = u16::try_from(source.unit_index()).ok()?;
            if let Some(Av2MetadataPayload::DecodedFrameHash(hash)) = source.unit().syntax()
                && seen.insert((obu.0, unit_index))
            {
                hashes.push(*hash);
            }
            Some(Av2MetadataOrigin {
                obu,
                unit_index,
                kind: source.unit().metadata_type,
                payload: source.payload_range(),
                external: source.is_external(),
                inherited: source.is_inherited(),
            })
        };
        let updates = frame
            .metadata_updates()
            .iter()
            .map(&mut bind)
            .collect::<Option<_>>()?;
        let active = frame
            .metadata()
            .iter()
            .map(&mut bind)
            .collect::<Option<_>>()?;
        let timecode = match frame.timecode_sources() {
            Some([h, m, s]) => Some((frame.timecode()?, [bind(h)?, bind(m)?, bind(s)?])),
            None => None,
        };
        Some(Self {
            active,
            updates,
            timecode,
            hashes: hashes.into_boxed_slice(),
        })
    }
}
