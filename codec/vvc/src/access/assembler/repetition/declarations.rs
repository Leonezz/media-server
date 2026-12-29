//! H.266 D.8.2 and D.9.2. A declaration belongs to the whole source CVS,
//! including SEI messages in NAL units that layer extraction can discard.

use super::{payload, rbsp};
use crate::{VvcAccessUnitAssembler, VvcCodecError, VvcCodecResult, VvcNalUnit, VvcSyntax};
use bytes::Bytes;
use codec_h26x::{VvcManifestDescription, VvcSeiDeclaration};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use wire_codec::WireCodecError;

struct Manifest {
    data: Bytes,
    descriptions: BTreeMap<u16, VvcManifestDescription>,
}

#[derive(Clone, Default)]
pub(in crate::access) struct CvsDeclarations {
    manifest: Option<Arc<Manifest>>,
    // Some(empty) remembers that the first AU included a prefix whose
    // description is reserved. Its contents never take part in comparisons.
    prefixes: Option<Arc<HashMap<u16, Bytes>>>,
    retained: usize,
}

impl CvsDeclarations {
    pub(in crate::access) fn check<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        start: bool,
    ) -> Result<(), (usize, VvcCodecError)> {
        if start {
            *self = Self::from_au(units, true)?;
            Ok(())
        } else {
            self.visit(units, false, false)
        }
    }

    /// Resolve the manifest before even the first prefix in a different NAL.
    /// An isolated non-IDR AU may omit a persistent manifest that requires
    /// ignoring the prefix (D.8.2). Leave such comparisons to the CVS reader.
    pub(in crate::access) fn from_au<T>(
        units: &[(VvcNalUnit, T)],
        first: bool,
    ) -> Result<Self, (usize, VvcCodecError)> {
        let mut current = Self::default();
        current.visit(units, true, true)?;
        if first || current.manifest.is_some() {
            current.visit(units, true, false)?;
        }
        Ok(current)
    }

    fn visit<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        start: bool,
        manifests_only: bool,
    ) -> Result<(), (usize, VvcCodecError)> {
        for (index, (nal, _)) in units.iter().enumerate() {
            let VvcSyntax::Sei(messages) = nal.syntax() else {
                continue;
            };
            if nal.must_discard() {
                continue;
            }
            let mut bytes = None;
            for (header, offset, item) in messages.declarations() {
                if start && manifests_only != matches!(item, VvcSeiDeclaration::Manifest(_)) {
                    continue;
                }
                let data = payload(bytes.get_or_insert_with(|| rbsp(nal)), header, offset)
                    .map_err(|e| (index, e))?;
                self.observe(item, &data, start).map_err(|e| (index, e))?;
            }
        }
        Ok(())
    }

    fn observe(&mut self, item: VvcSeiDeclaration, data: &[u8], start: bool) -> VvcCodecResult<()> {
        match item {
            VvcSeiDeclaration::Manifest(m) => {
                if let Some(previous) = &self.manifest {
                    if previous.data != data {
                        return Err(VvcCodecError::picture("different SEI manifests in one CVS"));
                    }
                } else if start {
                    self.manifest = Some(Arc::new(Manifest {
                        data: Self::retain(&mut self.retained, data)?,
                        descriptions: m.descriptions(),
                    }));
                } else {
                    return Err(VvcCodecError::picture("SEI manifest missing in first AU"));
                }
            }
            VvcSeiDeclaration::PrefixIndication(target) => {
                if start {
                    self.prefixes.get_or_insert_with(Arc::default);
                }
                if let Some(m) = &self.manifest {
                    match m.descriptions.get(&target) {
                        None | Some(VvcManifestDescription::NotExpected) => {
                            return Err(VvcCodecError::picture(
                                "SEI prefix not allowed by manifest",
                            ));
                        }
                        Some(VvcManifestDescription::Reserved(_)) => return Ok(()),
                        _ => {}
                    }
                }
                let Some(prefixes) = &mut self.prefixes else {
                    return Err(VvcCodecError::picture(
                        "SEI prefix indication missing in first AU",
                    ));
                };
                if let Some(previous) = prefixes.get(&target) {
                    if previous != data {
                        return Err(VvcCodecError::picture(
                            "different SEI prefixes for one payload type in a CVS",
                        ));
                    }
                } else {
                    let value = Self::retain(&mut self.retained, data)?;
                    Arc::make_mut(prefixes).insert(target, value);
                }
            }
        }
        Ok(())
    }

    // A new target can first occur arbitrarily late. Give all distinct
    // declarations together at most one AU, and never pin a whole source
    // buffer for a small SEI payload. Keys are bounded by the u(16) target.
    fn retain(retained: &mut usize, data: &[u8]) -> VvcCodecResult<Bytes> {
        let max = VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES;
        let value = retained.saturating_add(data.len());
        if value > max {
            return Err(WireCodecError::LengthOverflow { value, max }.into());
        }
        *retained = value;
        Ok(Bytes::copy_from_slice(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_h26x::VvcSeiDeclaration::PrefixIndication;

    #[test]
    fn only_unique_declarations_consume_cvs_storage() {
        let mut history = CvsDeclarations {
            retained: VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES - 1,
            ..CvsDeclarations::default()
        };
        history.observe(PrefixIndication(0), &[9], true).unwrap();
        let mut branch = history.clone();
        branch.observe(PrefixIndication(0), &[9], false).unwrap();
        assert!(
            branch
                .observe(PrefixIndication(u16::MAX), &[9], false)
                .is_err()
        );
        assert_eq!(branch.prefixes.as_ref().unwrap().len(), 1);
        assert!(Arc::ptr_eq(
            branch.prefixes.as_ref().unwrap(),
            history.prefixes.as_ref().unwrap()
        ));
        branch.check::<()>(&[], true).unwrap();
        assert_eq!(branch.retained, 0);
        assert!(branch.prefixes.is_none());
        assert_eq!(
            history.retained,
            VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES
        );
    }
}
