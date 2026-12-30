//! H.266 D.12.3 binds the component count to the referenced SPS. This
//! check needs no reconstructed samples and does not decide hash equality.
use super::{VvcAccessUnit, VvcConfig, VvcLayeredAccessUnit, VvcPhysicalAccessUnit, layers::bit};
use crate::{VvcChromaFormat, VvcLayerId, VvcNalUnit, VvcNaluType, VvcSyntax};
use codec_h26x::{VvcHashMethod, VvcHashSignal};

/// H.274 §8.8.2. An inconsistent declaration does not invalidate the
/// reconstructed picture or declarations made using other methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcHashComponentCheck {
    Matches,
    Mismatch,
    IgnoredReservedMethod,
}

/// H.266 D.6.2. A nested hash stays distinct from a direct picture hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcHashScope<I> {
    Picture,
    /// The target has only one subpicture, regardless of the signalled IDs.
    OnlySubpicture(I),
    /// Signalled IDs on a multi-subpicture layer. This does not assert
    /// the existence of those IDs or coverage of the entire picture.
    Subpictures(I),
}

/// One complete decoded picture hash declaration, before merging repeated
/// methods. The NAL number addresses the entire AU in its own coordinate
/// space (physical or selected), even for a different carrier layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcHashComponents<I> {
    pub nal: usize,
    /// Logical byte offset of the payload in the source NAL's RBSP.
    pub rbsp_offset: u32,
    pub scope: VvcHashScope<I>,
    pub signal: VvcHashSignal,
    pub check: VvcHashComponentCheck,
}

impl<I> VvcHashComponents<I> {
    /// Retain the declaration with another representation of its signalled
    /// IDs, for instance when indexing the AU beyond the input lifetime.
    pub fn map_subpicture_ids<O>(self, map: impl FnOnce(I) -> O) -> VvcHashComponents<O> {
        let scope = match self.scope {
            VvcHashScope::Picture => VvcHashScope::Picture,
            VvcHashScope::OnlySubpicture(ids) => VvcHashScope::OnlySubpicture(map(ids)),
            VvcHashScope::Subpictures(ids) => VvcHashScope::Subpictures(map(ids)),
        };
        VvcHashComponents {
            nal: self.nal,
            rbsp_offset: self.rbsp_offset,
            scope,
            signal: self.signal,
            check: self.check,
        }
    }
}

pub(crate) fn components_match(single: bool, chroma_format_idc: u8) -> bool {
    single == (chroma_format_idc == VvcChromaFormat::Monochrome as u8)
}

#[derive(Clone, Copy)]
struct Target {
    chroma: VvcChromaFormat,
    single_subpicture: bool,
}

impl Target {
    fn from_config(config: &VvcConfig) -> Self {
        let sps = config.sequence();
        Self {
            chroma: sps.prefix.sps_chroma_format_idc,
            single_subpicture: sps
                .subpictures
                .as_ref()
                .is_none_or(|s| s.regions.len() == 1),
        }
    }
}

fn declarations<T>(
    units: &[(VvcNalUnit, T)],
    layer: VvcLayerId,
    target: Target,
) -> impl Iterator<Item = VvcHashComponents<&[u16]>> {
    units
        .iter()
        .enumerate()
        .filter_map(|(i, (unit, _))| {
            if unit.must_discard() || unit.header().nal_unit_type != VvcNaluType::SuffixSeiNut {
                return None;
            }
            let VvcSyntax::Sei(messages) = unit.syntax() else {
                return None;
            };
            Some((
                i,
                messages.picture_hash_signals(unit.header().nuh_layer_id.get()),
            ))
        })
        .flat_map(move |(nal, signals)| {
            signals.filter_map(move |(rbsp_offset, layers, ids, signal)| {
                if layers & bit(layer) == 0 {
                    return None;
                }
                let scope = if ids.is_empty() {
                    VvcHashScope::Picture
                } else if target.single_subpicture {
                    VvcHashScope::OnlySubpicture(ids)
                } else {
                    VvcHashScope::Subpictures(ids)
                };
                let check = if matches!(signal.method, VvcHashMethod::Reserved(_)) {
                    VvcHashComponentCheck::IgnoredReservedMethod
                } else if components_match(signal.single_component, target.chroma as u8) {
                    VvcHashComponentCheck::Matches
                } else {
                    VvcHashComponentCheck::Mismatch
                };
                Some(VvcHashComponents {
                    nal,
                    rbsp_offset,
                    scope,
                    signal,
                    check,
                })
            })
        })
}

impl<T> VvcAccessUnit<T> {
    /// Compare complete DPH component declarations to this picture's SPS.
    pub fn picture_hash_components(&self) -> impl Iterator<Item = VvcHashComponents<&[u16]>> {
        declarations(
            self.units(),
            self.layer_id(),
            Target::from_config(self.config()),
        )
    }
}

impl<T> VvcPhysicalAccessUnit<T> {
    /// Before OLS extraction, including nested declarations in earlier PUs.
    /// An absent layer has no active picture to check.
    pub fn picture_hash_components(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = VvcHashComponents<&[u16]>> {
        self.pictures
            .iter()
            .find(|p| p.layer == layer)
            .into_iter()
            .flat_map(move |p| {
                declarations(
                    self.units(),
                    layer,
                    Target {
                        chroma: p.mask.sample_format().0,
                        single_subpicture: p.timing.sli.count == 1,
                    },
                )
            })
    }
}

impl<T> VvcLayeredAccessUnit<T> {
    /// Compare complete declarations to the selected layer's active picture.
    /// An absent layer has no active picture to check.
    pub fn picture_hash_components(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = VvcHashComponents<&[u16]>> {
        self.pictures()
            .find(|p| p.layer_id() == layer)
            .into_iter()
            .flat_map(move |p| declarations(self.units(), layer, Target::from_config(p.config())))
    }
}
