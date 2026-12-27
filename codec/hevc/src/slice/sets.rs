//! Per-stream parameter snapshots, active layer selection and hvcC updates.
//! The RBSP grammar lives in parameters. Slice parsing only borrows the
//! selected sets and never advances a stream's parameter state.

use std::sync::Arc;

use bytes::Bytes;
use wire_codec::{RbspBitReader, WireDecode, WireEncode};

use crate::{
    errors::HevcCodecResult,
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
type SetTable<T, const N: usize> = Option<Arc<[Option<StoredSet<T>>; N]>>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredSet<T> {
    parsed: Arc<T>,
    // Keep the EBSP, including decoding tools not retained by the header parser.
    nalu: HevcNalUnit,
}

fn update<T: Clone, const N: usize>(
    table: &mut SetTable<T, N>,
    id: u8,
    value: T,
    nalu: &HevcNalUnit,
    committed: impl FnOnce(HevcNaluType, u8),
) -> bool {
    let table = table.get_or_insert_with(|| Arc::new(std::array::from_fn(|_| None)));
    let i = usize::from(id);
    if table[i].as_ref().is_some_and(|old| old.nalu == *nalu) {
        return false;
    }
    Arc::make_mut(table)[i] = Some(StoredSet {
        parsed: Arc::new(value),
        nalu: HevcNalUnit::new(nalu.header, Bytes::copy_from_slice(&nalu.payload)),
    });
    committed(nalu.header.nal_unit_type, id);
    true
}

// The prefix still identifies the set when a later extension is unsupported.
// Invalidate only that ID so subsequent pictures cannot use stale parameters.
fn invalidate<T: Clone, const N: usize>(table: &mut SetTable<T, N>, id: u8) -> bool {
    let Some(entries) = table else { return false };
    let slot = usize::from(id);
    if entries[slot].is_none() {
        return false;
    }
    Arc::make_mut(entries)[slot] = None;
    true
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
        self.update_from_hvcc_with(record, |_, _, _| {});
    }

    /// Report only stored base-layer sets. The ordinal counts NALs across
    /// all original hvcC arrays, including ignored layers and invalid NALs.
    pub fn update_from_hvcc_with(
        &mut self,
        record: &HevcDecoderConfigurationRecord,
        mut committed: impl FnMut(HevcNaluType, u8, usize),
    ) {
        let mut start = 0;
        for array in &record.arrays {
            for (index, raw) in array.nalus.iter().enumerate() {
                let Ok(nalu) = HevcNalUnit::decode_exact(raw.clone()) else {
                    continue;
                };
                if nalu.header.layer_id != HevcLayerId::BASE {
                    self.mixed_record = true;
                } else if array.nal_unit_type.is_parameter_set()
                    && nalu.header.nal_unit_type == array.nal_unit_type
                {
                    self.observe_with(&nalu, |kind, id| committed(kind, id, start + index));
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
            .flat_map(|table| table.iter().flatten().map(|set| set.parsed.as_ref()))
    }

    /// Observe a complete NAL (including its two-byte header, without framing).
    /// Returns true only when the encoded parameter set changes this snapshot.
    pub fn observe_bytes(&mut self, raw: Bytes) -> bool {
        HevcNalUnit::decode_exact(raw).is_ok_and(|nalu| self.observe(&nalu))
    }

    /// Update only the base-layer entries we parsed. Keep SEI, extension
    /// arrays, original array ordering, framing and non-base-layer NALs.
    pub fn decoder_record(
        &self,
        base: &HevcDecoderConfigurationRecord,
    ) -> HevcCodecResult<Option<HevcDecoderConfigurationRecord>> {
        fn merge<T, const N: usize>(
            record: &mut HevcDecoderConfigurationRecord,
            kind: HevcNaluType,
            table: &SetTable<T, N>,
            id: impl Fn(&HevcNalUnit) -> HevcCodecResult<u8>,
        ) -> HevcCodecResult<()> {
            let Some(table) = table else { return Ok(()) };
            let mut seen = [false; N];
            for array in record.arrays.iter_mut().filter(|a| a.nal_unit_type == kind) {
                for bytes in &mut array.nalus {
                    let unit = HevcNalUnit::decode_exact(bytes.clone())?;
                    if unit.header.layer_id != HevcLayerId::BASE {
                        continue;
                    }
                    let i = usize::from(id(&unit)?);
                    if let Some(replacement) = &table[i] {
                        *bytes = replacement.nalu.encode_to_bytes()?;
                        seen[i] = true;
                    }
                }
            }
            for (i, entry) in table.iter().enumerate() {
                if let Some(entry) = entry
                    && !seen[i]
                {
                    let bytes = entry.nalu.encode_to_bytes()?;
                    if let Some(array) = record.arrays.iter_mut().find(|a| a.nal_unit_type == kind)
                    {
                        array.nalus.push(bytes);
                    } else {
                        record.arrays.push(HevcParameterSetArray {
                            array_completeness: false,
                            nal_unit_type: kind,
                            nalus: vec![bytes],
                        });
                    }
                }
            }
            Ok(())
        }
        // A new PPS (or SPS) may precede its dependency in an earlier AU.
        // Keep that update pending without publishing an invalid hvcC.
        if self
            .pps
            .iter()
            .flat_map(|t| t.iter().flatten())
            .any(|p| self.decoder_parameters(p.parsed.pps.pps_id.get()).is_none())
            || self.vps.as_ref().is_some_and(|v| {
                self.sequences()
                    .any(|s| v[usize::from(s.sps.vps_id.get())].is_none())
            })
        {
            return Ok(None);
        }
        let mut record = base.clone();
        merge(&mut record, HevcNaluType::VpsNut, &self.vps, |n| {
            HevcVps::from_nalu(n).map(|p| p.vps_id.get())
        })?;
        merge(&mut record, HevcNaluType::SpsNut, &self.sps, |n| {
            HevcSps::from_nalu(n).map(|p| p.sps_id.get())
        })?;
        merge(&mut record, HevcNaluType::PpsNut, &self.pps, |n| {
            HevcPps::from_nalu(n).map(|p| p.pps_id.get())
        })?;
        let Some(pps) = record.first_base_nalu_of_type(HevcNaluType::PpsNut)? else {
            return Ok(None);
        };
        let pps = HevcPps::from_nalu(&pps)?;
        let Some(active) = self.decoder_parameters(pps.pps_id.get()) else {
            return Ok(None);
        };
        let s = active.sequence;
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
        self.observe_with(nalu, |_, _| {})
    }

    /// Invalidation can change the snapshot without installing a new set.
    /// Only a successful installation reports an owning NAL.
    pub fn observe_with(
        &mut self,
        nalu: &HevcNalUnit,
        committed: impl FnOnce(HevcNaluType, u8),
    ) -> bool {
        if nalu.header.layer_id != HevcLayerId::BASE
            || nalu.payload.len() > usize::from(u16::MAX) - 2
        {
            return false;
        }
        match nalu.header.nal_unit_type {
            HevcNaluType::VpsNut => HevcVps::from_nalu(nalu)
                .is_ok_and(|v| update(&mut self.vps, v.vps_id.get(), v, nalu, committed)),
            HevcNaluType::SpsNut => {
                match SliceSps::decode_rbsp(&mut RbspBitReader::new(&nalu.payload)) {
                    Ok(s) => update(&mut self.sps, s.sps.sps_id.get(), s, nalu, committed),
                    Err(_) => HevcSps::from_nalu(nalu)
                        .is_ok_and(|s| invalidate(&mut self.sps, s.sps_id.get())),
                }
            }
            HevcNaluType::PpsNut => {
                match SlicePps::decode_rbsp(&mut RbspBitReader::new(&nalu.payload)) {
                    Ok(p) => update(&mut self.pps, p.pps.pps_id.get(), p, nalu, committed),
                    Err(_) => HevcPps::from_nalu(nalu)
                        .is_ok_and(|p| invalidate(&mut self.pps, p.pps_id.get())),
                }
            }
            _ => false,
        }
    }
}

#[cfg(test)]
impl HevcParameterSets {
    // Override parsed syntax for slice-header tests without manufacturing a new NAL.
    pub(super) fn override_sequence(&mut self, sps: SliceSps) {
        Arc::make_mut(self.sps.as_mut().unwrap())[0]
            .as_mut()
            .unwrap()
            .parsed = Arc::new(sps);
    }

    pub(super) fn override_picture(&mut self, pps: SlicePps) {
        Arc::make_mut(self.pps.as_mut().unwrap())[0]
            .as_mut()
            .unwrap()
            .parsed = Arc::new(pps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{errors::HevcCodecError, nalu::HevcNaluHeader, slice::tests::config};
    use wire_codec::{BitPos, NodeStatus, WireInspectWith};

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
        assert_eq!(sets.decoder_record(&original).unwrap().unwrap(), original);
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
        let mut commits = Vec::new();
        sets.update_from_hvcc_with(&cfg, |kind, id, ordinal| commits.push((kind, id, ordinal)));
        assert_eq!(
            commits,
            [
                (HevcNaluType::VpsNut, 0, 0),
                (HevcNaluType::SpsNut, 0, 1),
                (HevcNaluType::PpsNut, 0, 3),
            ]
        );
        sets.update_from_hvcc_with(&cfg, |_, _, _| panic!("repeats must not claim ownership"));
        let params = sets.decoder_parameters(0).unwrap();
        assert_eq!(params.base_layer, BaseLayer::SingleLayer);
        assert!(!params.single_layer_configuration);
        assert_eq!(cfg.first_raw_of_type(HevcNaluType::PpsNut), Some(&other));
        assert_eq!(sets.decoder_record(&cfg).unwrap().as_ref(), Some(&cfg));
    }

    #[test]
    fn a_known_id_with_unsupported_tools_cannot_reuse_the_prior_picture_parameters() {
        let base = config();
        let sets = HevcParameterSets::from_hvcc(&base);
        let mut newer = sets.clone();
        // Same PPS 0, this time carrying a POC reset extension.
        let unsupported = Bytes::from_static(&[0x44, 1, 0xc5, 0xf5, 0x81, 0x15, 2, 0xa0]);
        let invalid = HevcNalUnit::decode_exact(unsupported.clone()).unwrap();
        assert!(newer.observe_with(&invalid, |_, _| panic!("invalidation installs no set")));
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

    #[test]
    fn only_an_embedded_base_layer_can_supply_multilayer_pictures() {
        let stream =
            Bytes::from_static(include_bytes!("../../tests/fixtures/layered-spatial.h265"));
        let mut sets = HevcParameterSets::default();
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
        let first = first.unwrap();
        let vps = vps.unwrap();
        let check = |sets: &HevcParameterSets, expected| {
            let params = sets.decoder_parameters(0).unwrap();
            let segment = sets.parse_slice(&first).unwrap();
            assert_eq!(params.base_layer, expected);
            assert_eq!(segment.base_layer, expected);
            assert_eq!(
                params.supports_reconstruction,
                expected == BaseLayer::Embedded
            );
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
