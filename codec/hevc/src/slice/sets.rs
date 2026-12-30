//! Per-stream parameter snapshots, active layer selection and hvcC updates.
//! The RBSP grammar lives in parameters. Slice parsing only borrows the
//! selected sets and never advances a stream's parameter state.

use std::sync::Arc;

use bytes::Bytes;
use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind};
use wire_codec::{RbspBitReader, WireDecode, WireEncode};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    hvcc::{HevcDecoderConfigurationRecord, HevcParameterSetArray, HevcTemporalLayerCount},
    nalu::{HevcLayerId, HevcNalUnit, HevcNaluType},
    params::{HevcChromaFormatIdc, HevcPps, HevcPpsId, HevcSps, HevcSpsId, HevcVps},
};

use super::{SlicePps, SliceSps};

/// Copy-on-write snapshot of the base-layer parameter sets at a NAL boundary.
/// ID ranges are validated by the parameter set readers. No allocation is needed
/// for an empty context, and replacing one table shares all other tables.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct HevcParameterSets {
    vps: SetTable<HevcVps, 16>,
    sps: SetTable<SliceSps, 16>,
    pps: SetTable<SlicePps, 64>,
    // A decoder that submits the original hvcC also sees unselected layers.
    mixed_record: bool,
}

// Sharing individual sets keeps an in-band update from duplicating the RPS
// tables of every other SPS in the same snapshot.
type SetTable<T, const N: usize> = Option<Arc<[Slot<T>; N]>>;

// An absent decoder entry can be an extension we never installed or a
// previously active ID that must stay out of every merge with the old hvcC.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot<T> {
    Unmanaged,
    Active(StoredSet<T>),
    Invalidated,
}

impl<T> Slot<T> {
    fn as_ref(&self) -> Option<&StoredSet<T>> {
        match self {
            Self::Active(set) => Some(set),
            Self::Unmanaged | Self::Invalidated => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredSet<T> {
    parsed: Arc<T>,
    // Keep the EBSP, including decoding tools not retained by the header parser.
    nalu: HevcNalUnit,
}

fn update<T: Clone, const N: usize>(
    table: &mut SetTable<T, N>,
    key: ParameterKey,
    value: T,
    nalu: &HevcNalUnit,
) -> ParameterEffect {
    let table = table.get_or_insert_with(|| Arc::new([const { Slot::Unmanaged }; N]));
    let i = usize::from(key.id);
    if table[i].as_ref().is_some_and(|old| old.nalu == *nalu) {
        return ParameterEffect::Unchanged(key);
    }
    Arc::make_mut(table)[i] = Slot::Active(StoredSet {
        parsed: Arc::new(value),
        nalu: HevcNalUnit::new(nalu.header, Bytes::copy_from_slice(&nalu.payload)),
    });
    ParameterEffect::Installed(key)
}

// The prefix still identifies the set when a later extension is unsupported.
// Invalidate only that ID so subsequent pictures cannot use stale parameters.
fn invalidate<T: Clone, const N: usize>(
    table: &mut SetTable<T, N>,
    key: ParameterKey,
) -> ParameterEffect {
    let slot = usize::from(key.id);
    if let Some(entries) = table
        && matches!(entries.get(slot), Some(Slot::Active(_)))
    {
        Arc::make_mut(entries)[slot] = Slot::Invalidated;
        ParameterEffect::Invalidated(key)
    } else {
        ParameterEffect::Rejected {
            kind: key.kind,
            id: Some(key.id),
        }
    }
}

// Resolve each base NAL once and report the prefix actually retained at its
// output position. An installed replacement may reference a different parent
// than the original. New IDs append to the first array of their kind, which
// can precede a previously visited entry in another array.
fn merge<T, P, const N: usize>(
    record: &mut HevcDecoderConfigurationRecord,
    kind: HevcNaluType,
    table: &SetTable<T, N>,
    decode: impl Fn(&HevcNalUnit) -> HevcCodecResult<P>,
    id: impl Fn(&P) -> u8,
    prefix: impl Fn(&T) -> &P,
    mut retain: impl FnMut((usize, usize), &P),
) -> HevcCodecResult<[bool; N]> {
    let mut seen = [false; N];
    let mut first_array = None;
    for (index, array) in record.arrays.iter_mut().enumerate() {
        if array.nal_unit_type != kind {
            continue;
        }
        first_array.get_or_insert(index);
        let mut kept = 0;
        for src in 0..array.nalus.len() {
            let raw = &mut array.nalus[src];
            let unit = HevcNalUnit::decode_exact(raw.clone())?;
            if unit.header.nal_unit_type != kind {
                return Err(HevcCodecError::UnexpectedNaluType {
                    expected: kind,
                    actual: unit.header.nal_unit_type,
                });
            }
            if unit.header.layer_id == HevcLayerId::BASE {
                let original = decode(&unit)?;
                let i = usize::from(id(&original));
                let retained = match table.as_ref().map(|t| &t[i]) {
                    Some(Slot::Invalidated) => continue,
                    Some(Slot::Active(entry)) => {
                        if entry.nalu != unit {
                            *raw = entry.nalu.encode_to_bytes()?;
                        }
                        prefix(&entry.parsed)
                    }
                    Some(Slot::Unmanaged) | None => &original,
                };
                seen[i] = true;
                retain((index, kept), retained);
            }
            array.nalus.swap(kept, src);
            kept += 1;
        }
        array.nalus.truncate(kept);
    }
    if let Some(table) = table {
        for (i, slot) in table.iter().enumerate() {
            if let Slot::Active(entry) = slot
                && !seen[i]
            {
                let index = *first_array.get_or_insert_with(|| {
                    record.arrays.push(HevcParameterSetArray {
                        array_completeness: false,
                        nal_unit_type: kind,
                        nalus: Vec::new(),
                    });
                    record.arrays.len() - 1
                });
                let nalus = &mut record.arrays[index].nalus;
                retain((index, nalus.len()), prefix(&entry.parsed));
                nalus.push(entry.nalu.encode_to_bytes()?);
                seen[i] = true;
            }
        }
    }
    Ok(seen)
}

// Move one PPS to the front of the base layer without changing any array's
// length (the first can already contain u16::MAX entries). The intervening
// PPSs keep their relative order, and no NAL needs to be decoded again.
fn promote_pps(
    arrays: &mut [HevcParameterSetArray],
    first: (usize, usize),
    selected: (usize, usize),
) {
    let mut next = std::mem::take(&mut arrays[selected.0].nalus[selected.1]);
    for (index, array) in arrays.iter_mut().enumerate().skip(first.0) {
        if array.nal_unit_type != HevcNaluType::PpsNut {
            continue;
        }
        let start = if index == first.0 { first.1 } else { 0 };
        for (slot, raw) in array.nalus.iter_mut().enumerate().skip(start) {
            std::mem::swap(raw, &mut next);
            if (index, slot) == selected {
                return;
            }
        }
    }
}

/// Availability of layer zero in the active parameter-set snapshot.
/// Standalone SPS/PPS captures do not need an invented VPS. A multilayer
/// declaration needs an explicit VPS that supplies the base layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseLayer {
    SingleLayer,
    Embedded,
    External,
    Unavailable,
    MissingVps,
}

impl BaseLayer {
    /// Resolve availability when only VPS metadata is known.
    pub fn from_vps(vps: &HevcVps) -> Self {
        Self::resolve(Some(vps), false)
    }

    fn resolve(vps: Option<&HevcVps>, multilayer: bool) -> Self {
        match vps {
            Some(v) if !v.base_layer_available_flag => Self::Unavailable,
            Some(v) if !v.base_layer_internal_flag => Self::External,
            Some(v) if v.max_layers_minus1.get() != 0 || multilayer => Self::Embedded,
            None if multilayer => Self::MissingVps,
            _ => Self::SingleLayer,
        }
    }

    pub fn present(self) -> bool {
        matches!(self, Self::SingleLayer | Self::Embedded)
    }
}

/// Original base-layer NALs selected by one slice's PPS. Some captures
/// contain only an SPS and PPS. Do not manufacture a missing VPS.
pub struct DecoderParameterSets<'a> {
    pub base_layer: BaseLayer,
    /// Both the active parameter chain and its initialization record are single-layer.
    pub single_layer_configuration: bool,
    pub vps: Option<&'a HevcNalUnit>,
    pub sps: &'a HevcNalUnit,
    pub pps: &'a HevcNalUnit,
    pub sequence: &'a crate::params::HevcSps,
    pub poc_lsb_bits: u32,
    /// Whether the selected SPS and PPS use supported sample formats and
    /// coding tools. Completeness of the reference pictures is independent.
    pub supports_reconstruction: bool,
}

pub(crate) fn reconstruction_limit(
    base_layer: BaseLayer,
    sps: &SliceSps,
    pps: &SlicePps,
) -> Option<&'static str> {
    if !base_layer.present() {
        Some("HEVC base layer not confirmed in stream")
    } else if !sps.sps.supports_reconstruction_format() {
        Some("sample format or bit depth")
    } else if pps.screen.check(&sps.sps, &sps.screen).is_err() {
        Some("inconsistent screen content parameters")
    } else if pps.cross_component_prediction_enabled_flag
        && sps.sps.chroma_format_idc != HevcChromaFormatIdc::Chroma444
    {
        Some("cross-component prediction outside 4:4:4")
    } else {
        None
    }
}

impl HevcParameterSets {
    pub(super) fn picture(&self, id: HevcPpsId) -> Option<&Arc<SlicePps>> {
        Some(&self.pps.as_ref()?[usize::from(id.get())].as_ref()?.parsed)
    }

    pub(super) fn sequence(&self, id: HevcSpsId) -> Option<&Arc<SliceSps>> {
        Some(&self.sps.as_ref()?[usize::from(id.get())].as_ref()?.parsed)
    }

    fn selected_vps(&self, sps: &SliceSps) -> Option<&StoredSet<HevcVps>> {
        self.vps.as_ref()?[usize::from(sps.sps.vps_id.get())].as_ref()
    }

    pub(super) fn base_layer(&self, sps: &SliceSps, pps: &SlicePps) -> BaseLayer {
        BaseLayer::resolve(
            self.selected_vps(sps).map(|v| v.parsed.as_ref()),
            sps.sps_multilayer_extension_flag || pps.pps_multilayer_extension_flag,
        )
    }

    pub fn decoder_parameters(&self, pps_id: u8) -> Option<DecoderParameterSets<'_>> {
        let pps = self.pps.as_ref()?.get(usize::from(pps_id))?.as_ref()?;
        let sps = self.sps.as_ref()?[usize::from(pps.parsed.pps.sps_id.get())].as_ref()?;
        let sequence = &sps.parsed.sps;
        let base_layer = self.base_layer(&sps.parsed, &pps.parsed);
        Some(DecoderParameterSets {
            base_layer,
            single_layer_configuration: base_layer == BaseLayer::SingleLayer && !self.mixed_record,
            vps: self.selected_vps(&sps.parsed).map(|v| &v.nalu),
            sps: &sps.nalu,
            pps: &pps.nalu,
            sequence,
            poc_lsb_bits: sps.parsed.poc_lsb_bits,
            supports_reconstruction: reconstruction_limit(base_layer, &sps.parsed, &pps.parsed)
                .is_none(),
        })
    }

    pub fn from_hvcc(record: &HevcDecoderConfigurationRecord) -> Self {
        let mut sets = Self::default();
        sets.update_from_hvcc(record);
        sets
    }

    /// Apply the supplied parameter sets by ID, retaining absent IDs for
    /// incremental updates. Use `from_hvcc` for a complete replacement.
    pub fn update_from_hvcc(&mut self, record: &HevcDecoderConfigurationRecord) {
        self.update_from_hvcc_with(record, |_, _| {});
    }

    /// The ordinal counts NALs across all original hvcC arrays, including
    /// non-parameter arrays, ignored layers and invalid NALs.
    pub fn update_from_hvcc_with(
        &mut self,
        record: &HevcDecoderConfigurationRecord,
        mut emit: impl FnMut(usize, ParameterEffect),
    ) {
        let mut start = 0;
        for array in &record.arrays {
            let kind = array.nal_unit_type.parameter_kind();
            for (index, raw) in array.nalus.iter().enumerate() {
                let ordinal = start + index;
                let Ok(nalu) = HevcNalUnit::decode_exact(raw.clone()) else {
                    if let Some(kind) = kind {
                        emit(ordinal, ParameterEffect::Rejected { kind, id: None });
                    }
                    continue;
                };
                if nalu.header.layer_id != HevcLayerId::BASE {
                    self.mixed_record = true;
                }
                if let Some(kind) = kind {
                    if nalu.header.nal_unit_type != array.nal_unit_type {
                        emit(ordinal, ParameterEffect::Rejected { kind, id: None });
                    } else {
                        self.observe_with(&nalu, |effect| emit(ordinal, effect));
                    }
                }
            }
            start += array.nalus.len();
        }
    }

    /// VUI for the specified sequence in this parameter set snapshot, if signaled.
    pub fn vui(&self, id: HevcSpsId) -> Option<&crate::vui::Vui> {
        self.sequence(id)?.vui.as_ref()
    }

    pub(crate) fn sequences(&self) -> impl Iterator<Item = &SliceSps> {
        self.sps
            .iter()
            .flat_map(|table| table.iter().filter_map(Slot::as_ref))
            .map(|set| set.parsed.as_ref())
    }

    /// Observe a complete NAL (including its two-byte header, without framing).
    /// Returns true only when the encoded parameter set changes this snapshot.
    pub fn observe_bytes(&mut self, raw: Bytes) -> bool {
        HevcNalUnit::decode_exact(raw).is_ok_and(|nalu| self.observe(&nalu))
    }

    /// Replace active base-layer entries and remove explicitly invalidated
    /// IDs. Keep unmanaged extensions, SEI, array order, framing and other layers.
    /// Defer until every retained reference resolves and every installed PPS
    /// has an installed sequence. Local reconstruction support is independent.
    pub fn decoder_record(
        &self,
        base: &HevcDecoderConfigurationRecord,
    ) -> HevcCodecResult<Option<HevcDecoderConfigurationRecord>> {
        let mut record = base.clone();
        let vps = merge(
            &mut record,
            HevcNaluType::VpsNut,
            &self.vps,
            HevcVps::from_nalu,
            |v| v.vps_id.get(),
            |v| v,
            |_, _| {},
        )?;
        // A standalone SPS/PPS capture may have no VPS. Removing the last
        // declared VPS must not turn a previously required dependency optional.
        let declared_vps = self.vps.is_some() || vps.contains(&true);
        let mut complete = true;
        let sps = merge(
            &mut record,
            HevcNaluType::SpsNut,
            &self.sps,
            HevcSps::from_nalu,
            |s| s.sps_id.get(),
            |s| &s.sps,
            |_, s| {
                // An SPS can require a VPS before any PPS references it.
                let required = declared_vps
                    || self
                        .sequence(s.sps_id)
                        .is_some_and(|seq| seq.sps_multilayer_extension_flag);
                complete &= !required || vps[usize::from(s.vps_id.get())];
            },
        )?;
        let mut first = None;
        let mut primary = None;
        merge(
            &mut record,
            HevcNaluType::PpsNut,
            &self.pps,
            HevcPps::from_nalu,
            |p| p.pps_id.get(),
            |p| &p.pps,
            |position, p| {
                complete &= sps[usize::from(p.sps_id.get())];
                if first.is_none_or(|old| position < old) {
                    first = Some(position);
                }
                // An unmanaged prefix may be carried through, but it cannot
                // supply the dependency of an installed picture parameter set.
                let Some(picture) = self.picture(p.pps_id) else {
                    return;
                };
                let Some(sequence) = self.sequence(p.sps_id) else {
                    complete = false;
                    return;
                };
                complete &= self.base_layer(sequence, picture) != BaseLayer::MissingVps;
                if primary.is_none_or(|(old, _)| position < old) {
                    primary = Some((position, &sequence.sps));
                }
            },
        )?;
        // Every retained prefix needs its dependency, including extensions
        // the slice parser cannot install. Keep incomplete updates pending.
        let Some((first, (selected, s))) = first.zip(primary).filter(|_| complete) else {
            return Ok(None);
        };
        // Record readers follow the first base PPS. Give them the same chain
        // used to derive the header, even when an extension came first.
        if selected != first {
            promote_pps(&mut record.arrays, first, selected);
        }
        record.profile_tier_level = s.profile_tier_level.general;
        record.chroma_format = s.chroma_format_idc;
        record.bit_depth_luma = s.bit_depth_luma;
        record.bit_depth_chroma = s.bit_depth_chroma;
        record.num_temporal_layers =
            HevcTemporalLayerCount::from_3bits(s.max_sub_layers_minus1().get() + 1);
        record.temporal_id_nested = s.temporal_id_nesting_flag;
        record.validate_layout()?;
        Ok(Some(record))
    }

    pub fn observe(&mut self, nalu: &HevcNalUnit) -> bool {
        self.observe_with(nalu, |_| {})
    }

    /// An external parameter table replaced this slot with a declaration
    /// unavailable to the base-layer decoder. Leave every other ID intact.
    pub fn invalidate_slot(&mut self, key: ParameterKey) -> ParameterEffect {
        match key.kind {
            ParameterKind::Vps => invalidate(&mut self.vps, key),
            ParameterKind::Sps => invalidate(&mut self.sps, key),
            ParameterKind::Pps => invalidate(&mut self.pps, key),
        }
    }

    /// Report the selected layer's actual decision. Unsupported tools can
    /// invalidate a known slot without installing the incoming parameter set.
    pub fn observe_with(
        &mut self,
        nalu: &HevcNalUnit,
        mut emit: impl FnMut(ParameterEffect),
    ) -> bool {
        let Some(kind) = nalu.header.nal_unit_type.parameter_kind() else {
            return false;
        };
        let effect = if nalu.header.layer_id != HevcLayerId::BASE {
            ParameterEffect::Ignored(kind)
        } else if nalu.payload.len() > usize::from(u16::MAX) - 2 {
            ParameterEffect::Rejected { kind, id: None }
        } else {
            self.apply(kind, nalu)
        };
        emit(effect);
        effect.changed()
    }

    fn apply(&mut self, kind: ParameterKind, nalu: &HevcNalUnit) -> ParameterEffect {
        let key = |id| ParameterKey::new(kind, id);
        let rejected = ParameterEffect::Rejected { kind, id: None };
        let mut prefix = None;
        let mut reader = RbspBitReader::new(&nalu.payload);
        match kind {
            ParameterKind::Vps => HevcVps::decode_rbsp(&mut reader).map_or(rejected, |v| {
                update(&mut self.vps, key(v.vps_id.get()), v, nalu)
            }),
            ParameterKind::Sps => {
                let result = SliceSps::decode_with_prefix(&mut reader, |s| {
                    prefix = Some(key(s.sps_id.get()))
                });
                match result {
                    Ok(s) => update(&mut self.sps, key(s.sps.sps_id.get()), s, nalu),
                    Err(_) => prefix.map_or(rejected, |key| self.invalidate_slot(key)),
                }
            }
            ParameterKind::Pps => {
                let result = SlicePps::decode_with_prefix(&mut reader, |p| {
                    prefix = Some(key(p.pps_id.get()))
                });
                match result {
                    Ok(p) => update(&mut self.pps, key(p.pps.pps_id.get()), p, nalu),
                    Err(_) => prefix.map_or(rejected, |key| self.invalidate_slot(key)),
                }
            }
        }
    }
}

#[cfg(test)]
impl HevcParameterSets {
    // Override parsed syntax for slice-header tests without manufacturing a new NAL.
    pub(super) fn override_sequence(&mut self, sps: SliceSps) {
        let Slot::Active(set) = &mut Arc::make_mut(self.sps.as_mut().unwrap())[0] else {
            panic!("missing test SPS")
        };
        set.parsed = Arc::new(sps);
    }

    pub(super) fn override_picture(&mut self, pps: SlicePps) {
        let Slot::Active(set) = &mut Arc::make_mut(self.pps.as_mut().unwrap())[0] else {
            panic!("missing test PPS")
        };
        set.parsed = Arc::new(pps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{nalu::HevcNaluHeader, slice::tests::config};
    use wire_codec::{BitPos, NodeStatus, WireInspectWith};

    // PPS 1 references SPS 0 and declares an unsupported POC reset.
    const EXTENSION_PPS: Bytes = Bytes::from_static(&[0x44, 1, 0x51, 0x7d, 0x60, 0x45, 0x40, 0xa8]);

    #[test]
    fn broken_first_entry_is_distinct_from_absence_and_does_not_replace_a_snapshot() {
        let mut base = config();
        let original = base.clone();
        let sets = HevcParameterSets::from_hvcc(&base);
        assert!(
            base.first_nalu_of_type(HevcNaluType::PrefixSeiNut)
                .unwrap()
                .is_none()
        );
        let pps = base
            .arrays
            .iter_mut()
            .find(|a| a.nal_unit_type == HevcNaluType::PpsNut)
            .unwrap();
        pps.nalus
            .insert(0, Bytes::from_static(b"\x44\0PRIVATE_NAL"));
        assert!(!format!("{base:?}").contains("PRIVATE_NAL"));
        assert!(matches!(
            base.first_nalu_of_type(HevcNaluType::PpsNut),
            Err(HevcCodecError::InvalidTemporalIdPlus1(0))
        ));
        assert!(matches!(
            sets.decoder_record(&base),
            Err(HevcCodecError::InvalidTemporalIdPlus1(0))
        ));
        // Filtering layers must not hide a different NAL type in this array.
        base.arrays[2].nalus[0] = Bytes::from_static(&[0x42, 9, 0x80]);
        assert!(matches!(
            sets.decoder_record(&base),
            Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::PpsNut,
                actual: HevcNaluType::SpsNut,
            })
        ));
        assert_eq!(sets.decoder_record(&original).unwrap().unwrap(), original);
    }

    #[test]
    fn hvcc_keeps_original_positions_through_unrelated_arrays_and_bad_entries() {
        let mut cfg = config();
        let a = &mut cfg.arrays;
        a.insert(
            1,
            HevcParameterSetArray {
                array_completeness: false,
                nal_unit_type: HevcNaluType::PrefixSeiNut,
                nalus: vec![Bytes::from_static(&[0x4e, 1, 0x80])],
            },
        );
        let misplaced = a[0].nalus[0].clone();
        let sps = &mut a[2].nalus;
        sps.insert(0, misplaced);
        sps.insert(0, Bytes::new());
        let mut observed = HevcParameterSets::default();
        let mut changes = Vec::new();
        observed.update_from_hvcc_with(&cfg, |ordinal, effect| changes.push((ordinal, effect)));
        let rejected = ParameterEffect::Rejected {
            kind: ParameterKind::Sps,
            id: None,
        };
        assert_eq!(
            changes,
            [
                (
                    0,
                    ParameterEffect::Installed(ParameterKey::new(ParameterKind::Vps, 0))
                ),
                (2, rejected),
                (3, rejected),
                (
                    4,
                    ParameterEffect::Installed(ParameterKey::new(ParameterKind::Sps, 0))
                ),
                (
                    5,
                    ParameterEffect::Installed(ParameterKey::new(ParameterKind::Pps, 0))
                ),
            ]
        );
        assert_eq!(observed, HevcParameterSets::from_hvcc(&config()));
    }

    #[test]
    fn updating_a_layered_record_follows_the_first_base_pps_in_wire_order() {
        let mut cfg = config();
        let other = Bytes::from_static(&[0x44, 9, 0x80]);
        let pps = cfg
            .arrays
            .iter_mut()
            .find(|a| a.nal_unit_type == HevcNaluType::PpsNut)
            .unwrap();
        pps.nalus.insert(0, other.clone());
        let mut sets = HevcParameterSets::default();
        use ParameterEffect::{Ignored, Installed, Unchanged};
        use ParameterKind::{Pps, Sps, Vps};
        let mut events = Vec::new();
        sets.update_from_hvcc_with(&cfg, |ordinal, effect| events.push((ordinal, effect)));
        assert_eq!(
            events,
            [
                (0, Installed(ParameterKey::new(Vps, 0))),
                (1, Installed(ParameterKey::new(Sps, 0))),
                (2, Ignored(Pps)),
                (3, Installed(ParameterKey::new(Pps, 0))),
            ]
        );
        events.clear();
        sets.update_from_hvcc_with(&cfg, |ordinal, effect| events.push((ordinal, effect)));
        assert_eq!(
            events,
            [
                (0, Unchanged(ParameterKey::new(Vps, 0))),
                (1, Unchanged(ParameterKey::new(Sps, 0))),
                (2, Ignored(Pps)),
                (3, Unchanged(ParameterKey::new(Pps, 0))),
            ]
        );
        assert_eq!(sets, HevcParameterSets::from_hvcc(&cfg));
        let params = sets.decoder_parameters(0).unwrap();
        assert_eq!(params.base_layer, BaseLayer::SingleLayer);
        assert!(!params.single_layer_configuration);
        assert_eq!(cfg.first_raw_of_type(HevcNaluType::PpsNut), Some(&other));
        assert_eq!(sets.decoder_record(&cfg).unwrap().as_ref(), Some(&cfg));
    }

    #[test]
    fn invalidation_removes_every_copy_but_keeps_unmanaged_entries_in_wire_order() {
        use crate::hvcc::HevcNaluLengthSize;

        let mut base = config();
        base.length_size = HevcNaluLengthSize::TwoBytes;
        base.avg_frame_rate = 123;
        let pps = &mut base.arrays[2];
        let original = pps.nalus[0].clone();
        let mut upper = HevcPps::default().to_nalu();
        upper.header.layer_id = HevcLayerId::try_new(1).unwrap();
        let upper = upper.encode_to_bytes().unwrap();
        let active = HevcPps {
            pps_id: HevcPpsId::try_new(63).unwrap(),
            ..Default::default()
        }
        .to_nalu()
        .encode_to_bytes()
        .unwrap();
        // PPS 1 declares an unsupported POC reset. It was never installed,
        // so it must not be mistaken for the explicitly invalidated PPS 0.
        let extension = EXTENSION_PPS;
        pps.nalus
            .extend([upper.clone(), active.clone(), original.clone()]);
        base.arrays.push(HevcParameterSetArray {
            array_completeness: false,
            nal_unit_type: HevcNaluType::PrefixSeiNut,
            nalus: vec![Bytes::from_static(&[0x4e, 1, 0x80])],
        });
        base.arrays.push(HevcParameterSetArray {
            array_completeness: false,
            nal_unit_type: HevcNaluType::PpsNut,
            nalus: vec![original.clone(), extension.clone()],
        });
        let initial = HevcParameterSets::from_hvcc(&base);
        let mut current = initial.clone();
        let key = ParameterKey::new(ParameterKind::Pps, 0);
        assert_eq!(
            current.invalidate_slot(key),
            ParameterEffect::Invalidated(key)
        );
        let mut expected = base.clone();
        expected.arrays[2].nalus = vec![upper, active];
        expected.arrays[4].nalus = vec![extension];
        // A later bad entry must still fail the entire merge after filtering.
        let mut broken = base.clone();
        broken.arrays[4].nalus.push(Bytes::from_static(&[0x44, 0]));
        assert!(matches!(
            current.decoder_record(&broken),
            Err(HevcCodecError::InvalidTemporalIdPlus1(0))
        ));
        let record = current.decoder_record(&base).unwrap().unwrap();
        assert_eq!(record, expected);
        let bytes = record.encode_to_bytes().unwrap();
        let rebuilt = HevcParameterSets::from_hvcc(
            &HevcDecoderConfigurationRecord::decode_exact(bytes).unwrap(),
        );
        assert!(rebuilt.decoder_parameters(0).is_none());
        assert!(rebuilt.decoder_parameters(1).is_none());
        assert_eq!(
            rebuilt.decoder_parameters(63).unwrap().pps,
            current.decoder_parameters(63).unwrap().pps
        );
        assert_eq!(initial.decoder_record(&base).unwrap().as_ref(), Some(&base));
        assert!(current.observe_bytes(original));
        assert_eq!(current, initial);
        assert_eq!(current.decoder_record(&base).unwrap().as_ref(), Some(&base));
        // Also restore against the already published record, where the
        // recovered ID needs to be appended rather than replaced.
        let restored = current.decoder_record(&record).unwrap().unwrap();
        assert_eq!(HevcParameterSets::from_hvcc(&restored), initial);
    }

    #[test]
    fn primary_is_chosen_in_output_order_across_pps_arrays_and_new_slots() {
        let mut base = config();
        let upper = Bytes::from_static(&[0x44, 9, 0x80]);
        base.arrays[2].nalus = vec![upper.clone(), EXTENSION_PPS];
        let mut sets = HevcParameterSets::from_hvcc(&base);
        assert!(sets.decoder_record(&base).unwrap().is_none());

        let active = HevcPps::default().to_nalu();
        let mut later = base.arrays[2].clone();
        later.nalus = vec![active.encode_to_bytes().unwrap()];
        base.arrays.push(later);
        assert!(sets.observe(&active));
        let merged = sets.decoder_record(&base).unwrap().unwrap();
        assert_eq!(merged.first_raw_of_type(HevcNaluType::PpsNut), Some(&upper));
        assert_eq!(
            merged
                .first_base_nalu_of_type(HevcNaluType::PpsNut)
                .unwrap(),
            Some(active.clone())
        );
        assert_eq!(merged.arrays[2].nalus.len(), base.arrays[2].nalus.len());
        assert_eq!(merged.arrays[3].nalus, [EXTENSION_PPS]);

        // A newly installed ID appends to the earlier array. It becomes
        // primary before PPS 0 even though it is processed last.
        let new = HevcPps {
            pps_id: HevcPpsId::try_new(63).unwrap(),
            ..Default::default()
        }
        .to_nalu();
        assert!(sets.observe(&new));
        let merged = sets.decoder_record(&base).unwrap().unwrap();
        assert_eq!(
            merged.arrays[2].nalus,
            [upper, new.encode_to_bytes().unwrap(), EXTENSION_PPS]
        );
        assert_eq!(merged.arrays[3], base.arrays[3]);
        assert_eq!(HevcParameterSets::from_hvcc(&merged), sets);
    }

    #[test]
    fn retained_prefixes_need_their_own_dependencies_even_outside_the_decoder_table() {
        use crate::params::HevcVpsId;

        let mut base = config();
        let vps = HevcVps {
            vps_id: HevcVpsId::try_new(1).unwrap(),
            ..Default::default()
        };
        let mut sps = HevcSps::from_nalu(
            &base
                .first_base_nalu_of_type(HevcNaluType::SpsNut)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        sps.sps_id = HevcSpsId::try_new(1).unwrap();
        sps.vps_id = vps.vps_id;
        let pps = HevcPps {
            sps_id: sps.sps_id,
            ..Default::default()
        };
        base.arrays[0]
            .nalus
            .push(vps.to_nalu().encode_to_bytes().unwrap());
        base.arrays[1]
            .nalus
            .push(sps.to_nalu().encode_to_bytes().unwrap());
        base.arrays[2].nalus = vec![pps.to_nalu().encode_to_bytes().unwrap(), EXTENSION_PPS];

        // PPS 0 -> SPS 1 -> VPS 1 stays active. Only an unmanaged prefix
        // still needs the slot being removed, first PPS 1, then SPS 0.
        for (kind, array) in [(ParameterKind::Sps, 1), (ParameterKind::Vps, 0)] {
            let mut record = base.clone();
            if kind == ParameterKind::Vps {
                record.arrays[2].nalus.pop();
                let raw = &mut record.arrays[1].nalus[0];
                raw.truncate(raw.len() - 1);
                assert!(
                    HevcSps::from_nalu(&HevcNalUnit::decode_exact(raw.clone()).unwrap()).is_ok()
                );
            }
            let mut sets = HevcParameterSets::from_hvcc(&record);
            assert!(sets.decoder_parameters(1).is_none());
            assert_eq!(
                sets.sequence(HevcSpsId::ZERO).is_some(),
                kind == ParameterKind::Sps
            );
            assert_eq!(
                sets.decoder_record(&record).unwrap().as_ref(),
                Some(&record)
            );
            let key = ParameterKey::new(kind, 0);
            assert_eq!(sets.invalidate_slot(key), ParameterEffect::Invalidated(key));
            assert_eq!(sets.decoder_parameters(0).unwrap().sequence, &sps);
            assert!(sets.decoder_record(&record).unwrap().is_none());
            assert!(sets.observe_bytes(record.arrays[array].nalus[0].clone()));
            assert_eq!(
                sets.decoder_record(&record).unwrap().as_ref(),
                Some(&record)
            );
        }
    }

    #[test]
    fn an_installed_pps_needs_an_installed_sps_even_with_another_complete_chain() {
        let mut base = config();
        let mut sps = HevcSps::from_nalu(
            &base
                .first_base_nalu_of_type(HevcNaluType::SpsNut)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        sps.sps_id = HevcSpsId::try_new(1).unwrap();
        let mut prefix = sps.to_nalu().encode_to_bytes().unwrap();
        prefix.truncate(prefix.len() - 1);
        assert_eq!(
            HevcSps::from_nalu(&HevcNalUnit::decode_exact(prefix.clone()).unwrap()).unwrap(),
            sps
        );
        base.arrays[1].nalus.push(prefix);
        let mut sets = HevcParameterSets::from_hvcc(&base);
        assert!(sets.sequence(sps.sps_id).is_none());
        assert_eq!(sets.decoder_record(&base).unwrap().as_ref(), Some(&base));

        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(1).unwrap(),
            sps_id: sps.sps_id,
            ..Default::default()
        };
        assert!(sets.observe(&pps.to_nalu()));
        assert!(sets.decoder_parameters(0).is_some());
        assert!(sets.decoder_parameters(1).is_none());
        assert!(sets.decoder_record(&base).unwrap().is_none());

        assert!(sets.observe(&sps.to_nalu()));
        let published = sets.decoder_record(&base).unwrap().unwrap();
        assert_eq!(HevcParameterSets::from_hvcc(&published), sets);
    }

    #[test]
    fn missing_dependencies_defer_publication_without_reviving_the_old_chain() {
        use crate::params::HevcVpsId;

        let base = config();
        let mut sets = HevcParameterSets::from_hvcc(&base);
        let vps = HevcVps {
            vps_id: HevcVpsId::try_new(15).unwrap(),
            ..Default::default()
        };
        let mut sps = sets.decoder_parameters(0).unwrap().sequence.clone();
        sps.sps_id = HevcSpsId::try_new(15).unwrap();
        sps.vps_id = vps.vps_id;
        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(63).unwrap(),
            sps_id: sps.sps_id,
            ..Default::default()
        };
        assert!(sets.observe(&pps.to_nalu()));
        assert!(sets.decoder_record(&base).unwrap().is_none());
        assert!(sets.observe(&sps.to_nalu()));
        assert!(sets.decoder_record(&base).unwrap().is_none());
        assert!(sets.observe(&vps.to_nalu()));
        assert!(sets.decoder_record(&base).unwrap().is_some());

        for kind in [ParameterKind::Vps, ParameterKind::Sps, ParameterKind::Pps] {
            let key = ParameterKey::new(kind, 0);
            assert_eq!(sets.invalidate_slot(key), ParameterEffect::Invalidated(key));
            if kind != ParameterKind::Pps {
                assert!(sets.decoder_record(&base).unwrap().is_none());
            }
        }
        let record = sets.decoder_record(&base).unwrap().unwrap();
        assert_eq!(record.arrays.len(), 3);
        for (array, active) in
            record
                .arrays
                .iter()
                .zip([vps.to_nalu(), sps.to_nalu(), pps.to_nalu()])
        {
            assert_eq!(array.nalus, [active.encode_to_bytes().unwrap()]);
        }
        let rebuilt = HevcParameterSets::from_hvcc(&record);
        assert!(rebuilt.decoder_parameters(0).is_none());
        assert_eq!(rebuilt.decoder_parameters(63).unwrap().sequence, &sps);
    }

    #[test]
    fn slot_invalidation_is_checked_and_leaves_the_previous_snapshot_intact() {
        let record = config();
        let initial = HevcParameterSets::from_hvcc(&record);
        for ty in [
            HevcNaluType::VpsNut,
            HevcNaluType::SpsNut,
            HevcNaluType::PpsNut,
        ] {
            let mut current = initial.clone();
            let kind = ty.parameter_kind().unwrap();
            let outside = ParameterKey::new(kind, u8::MAX);
            assert_eq!(
                current.invalidate_slot(outside),
                ParameterEffect::Rejected {
                    kind,
                    id: Some(outside.id)
                }
            );
            assert_eq!(current, initial);
            let slot = ParameterKey::new(kind, 0);
            assert_eq!(
                current.invalidate_slot(slot),
                ParameterEffect::Invalidated(slot)
            );
            assert_ne!(current, initial);
            assert!(current.observe_bytes(record.first_raw_of_type(ty).unwrap().clone()));
            assert_eq!(current, initial);
        }
    }

    #[test]
    fn truncated_sets_invalidate_exactly_when_the_original_prefix_parser_succeeds() {
        let base = config();
        let initial = HevcParameterSets::from_hvcc(&base);
        for ty in [HevcNaluType::SpsNut, HevcNaluType::PpsNut] {
            let full = base.first_nalu_of_type(ty).unwrap().unwrap();
            let kind = ty.parameter_kind().unwrap();
            let key = ParameterKey::new(kind, 0);
            let mut saw_invalidation = false;
            for end in 0..full.payload.len() {
                let nalu = HevcNalUnit::new(full.header, full.payload.slice(..end));
                let complete = match ty {
                    HevcNaluType::SpsNut => HevcSps::from_nalu(&nalu).is_ok(),
                    HevcNaluType::PpsNut => HevcPps::from_nalu(&nalu).is_ok(),
                    _ => unreachable!(),
                };
                let mut sets = initial.clone();
                let mut effects = Vec::new();
                assert_eq!(
                    sets.observe_with(&nalu, |effect| effects.push(effect)),
                    complete
                );
                if complete {
                    saw_invalidation = true;
                    assert_eq!(effects, [ParameterEffect::Invalidated(key)]);
                    assert!(sets.decoder_parameters(0).is_none());
                    effects.clear();
                    assert!(!sets.observe_with(&nalu, |effect| effects.push(effect)));
                    assert_eq!(effects, [ParameterEffect::Rejected { kind, id: Some(0) }]);
                } else {
                    assert_eq!(effects, [ParameterEffect::Rejected { kind, id: None }]);
                    assert_eq!(sets, initial);
                }
            }
            assert!(saw_invalidation);
        }
    }

    #[test]
    fn a_known_id_with_unsupported_tools_cannot_reuse_the_prior_picture_parameters() {
        let base = config();
        let sets = HevcParameterSets::from_hvcc(&base);
        let mut newer = sets.clone();
        // Same PPS 0, this time carrying a POC reset extension.
        let unsupported = Bytes::from_static(&[0x44, 1, 0xc5, 0xf5, 0x81, 0x15, 2, 0xa0]);
        let invalid = HevcNalUnit::decode_exact(unsupported.clone()).unwrap();
        let mut effects = Vec::new();
        assert!(newer.observe_with(&invalid, |effect| effects.push(effect)));
        assert!(!newer.observe_with(&invalid, |effect| effects.push(effect)));
        assert_eq!(
            effects,
            [
                ParameterEffect::Invalidated(ParameterKey::new(ParameterKind::Pps, 0)),
                ParameterEffect::Rejected {
                    kind: ParameterKind::Pps,
                    id: Some(0)
                },
            ]
        );
        assert!(!newer.observe_bytes(unsupported));
        assert!(newer.decoder_parameters(0).is_none());
        assert!(newer.decoder_record(&base).unwrap().is_none());
        let idr = &[0x26, 1, 0xef, 0xca, 0xba];
        assert!(newer.parse_slice(idr).is_err());
        assert!(sets.parse_slice(idr).is_ok());
        assert!(
            newer.observe_bytes(
                base.first_raw_of_type(HevcNaluType::PpsNut)
                    .unwrap()
                    .clone()
            )
        );
        assert_eq!(newer, sets);
    }

    fn layered_prefix_without_vps(sets: &mut HevcParameterSets) -> (Bytes, Bytes) {
        let stream =
            Bytes::from_static(include_bytes!("../../tests/fixtures/layered-spatial.h265"));
        let mut vps = None;
        let mut first = None;
        for (_, range) in wire_codec::nalu::find_annexb_nalu_ranges(&stream) {
            let nal = stream.slice(range);
            let header = HevcNaluHeader::from_prefix(&nal).unwrap();
            if header.layer_id != HevcLayerId::BASE {
                assert!(!sets.observe_bytes(nal));
                continue;
            }
            match header.nal_unit_type {
                HevcNaluType::VpsNut => vps = Some(nal),
                ty if ty.is_vcl() => {
                    first = Some(nal);
                    break;
                }
                _ => {
                    sets.observe_bytes(nal);
                }
            }
        }
        (vps.unwrap(), first.unwrap())
    }

    #[test]
    fn each_multilayer_extension_requires_a_vps_even_with_a_complete_sibling() {
        let mut layered = HevcParameterSets::default();
        let (vps, _) = layered_prefix_without_vps(&mut layered);
        let params = layered.decoder_parameters(0).unwrap();

        // PPS 1 -> SPS 1 stays complete. SPS 0 is not yet referenced, and
        // a new PPS 0 would reference a standalone, single-layer SPS 0.
        let mut base = config();
        base.arrays.remove(0);
        let mut sps = HevcParameterSets::from_hvcc(&base)
            .decoder_parameters(0)
            .unwrap()
            .sequence
            .clone();
        sps.sps_id = HevcSpsId::try_new(1).unwrap();
        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(1).unwrap(),
            sps_id: sps.sps_id,
            ..Default::default()
        };
        base.arrays[0]
            .nalus
            .push(sps.to_nalu().encode_to_bytes().unwrap());
        base.arrays[1].nalus = vec![pps.to_nalu().encode_to_bytes().unwrap()];
        for unit in [params.sps, params.pps] {
            let mut sets = HevcParameterSets::from_hvcc(&base);
            assert!(sets.observe(unit));
            assert_eq!(
                sets.decoder_parameters(1).unwrap().base_layer,
                BaseLayer::SingleLayer
            );
            assert!(sets.decoder_record(&base).unwrap().is_none());
            assert!(sets.observe_bytes(vps.clone()));
            assert!(sets.decoder_record(&base).unwrap().is_some());
        }
    }

    #[test]
    fn only_an_embedded_base_layer_can_supply_multilayer_pictures() {
        let size = std::num::NonZeroU32::new(64).unwrap();
        let sps = HevcSps::minimal_main(size, size, Default::default());
        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(1).unwrap(),
            ..Default::default()
        };
        let base = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![],
            vec![sps.to_nalu().encode_to_bytes().unwrap()],
            vec![pps.to_nalu().encode_to_bytes().unwrap()],
            &sps,
        )
        .unwrap();
        let mut sets = HevcParameterSets::from_hvcc(&base);
        assert_eq!(sets.decoder_record(&base).unwrap().as_ref(), Some(&base));
        assert!(sets.observe_bytes(EXTENSION_PPS));
        assert!(sets.decoder_parameters(1).is_none());
        let (vps, first) = layered_prefix_without_vps(&mut sets);
        let check = |sets: &HevcParameterSets, expected| {
            let params = sets.decoder_parameters(0).unwrap();
            let segment = sets.parse_slice(&first).unwrap();
            assert_eq!(params.base_layer, expected);
            assert_eq!(segment.base_layer, expected);
            assert_eq!(
                params.supports_reconstruction,
                expected == BaseLayer::Embedded
            );
            // A signaled external or unavailable base is still a complete
            // declaration. A missing mandatory VPS is a pending dependency.
            let published = sets.decoder_record(&base).unwrap();
            assert_eq!(published.is_some(), expected != BaseLayer::MissingVps);
            if let Some(record) = published {
                let rebuilt = HevcParameterSets::from_hvcc(&record);
                assert_eq!(rebuilt.decoder_parameters(0).unwrap().base_layer, expected);
                assert!(rebuilt.decoder_parameters(1).is_none());
            }
        };
        check(&sets, BaseLayer::MissingVps);
        for (mask, expected) in [
            (8, BaseLayer::External),
            (4, BaseLayer::Unavailable),
            (0, BaseLayer::Embedded),
        ] {
            let mut raw = vps.to_vec();
            raw[2] &= !mask;
            assert!(sets.observe_bytes(raw.into()));
            check(&sets, expected);
        }

        let tree = HevcNalUnit::inspect_bytes_with(first.clone(), &sets).tree;
        for (i, flag) in ["discardable_flag", "cross_layer_bla_flag"]
            .into_iter()
            .enumerate()
        {
            let path = format!("extra_slice_header_bit[{i}].{flag}");
            let node = tree.find_by_path(&path).unwrap();
            assert_eq!(node.span.start, BitPos::new(2, 3 + i as u8));
            assert_eq!(node.value, wire_codec::SyntaxValue::Bool(false));
            assert_eq!(
                tree.node_at_bit(node.span.start),
                wire_codec::BitHit::Node(node.id)
            );
            // TRAIL_R, first segment, PPS 0. Neither flag can be set.
            let broken = Bytes::from(vec![2, 1, 0xc0 | (0x20 >> i)]);
            assert!(sets.parse_slice(&broken).is_err());
            let tree = HevcNalUnit::inspect_bytes_with(broken, &sets).tree;
            assert_eq!(
                tree.find_by_path(&path).unwrap().status,
                NodeStatus::Invalid
            );
        }

        let mut upper = sets
            .decoder_parameters(0)
            .unwrap()
            .pps
            .encode_to_bytes()
            .unwrap()
            .to_vec();
        upper[1] = 9;
        let report = HevcNalUnit::inspect_bytes_with(Bytes::from(upper), &sets);
        let unit = report.parsed.unwrap();
        assert!(!sets.observe(&unit));
        assert_eq!(
            report
                .tree
                .find_by_path("ebsp_payload")
                .unwrap()
                .span
                .byte_range(),
            2..8
        );
        assert!(report.tree.find_by_path("pps_rbsp").is_none());
        check(&sets, BaseLayer::Embedded);
    }
}
