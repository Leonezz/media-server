//! H.274 §8.33.2 and H.266 D.12.16. Only facts available in decoding
//! order belong here. In particular an inherited picture is not an empty
//! update and a cancellation does not start a new CLVS.
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcPpsPrefix,
    VvcSampleFormat, VvcSpsPrefix,
    access::{VvcPictureParameters, splitter::PhysicalPu},
};
use bytes::Bytes;
use codec_h26x::{
    VvcAuxiliaryId, VvcLayerRole, VvcObjectMaskBounds, VvcObjectMaskSummary,
    VvcScalabilityDimensionInfo,
};
use std::sync::Arc;
use wire_codec::{BitRead, inspect::OwnedRbspBitReader};

const LAYERS: usize = VvcLayerId::MAX_ASSIGNED as usize + 1;

/// Local updates refer to the parsed message even when the target PU is
/// not the carrier. The DPB takes only compact identity data at admission.
#[derive(Clone, Copy, Default)]
pub(crate) struct MaskInput<'a> {
    pub layers: u64,
    pub geometry: Option<&'a MaskGeometry>,
    pub sdi: Option<&'a VvcScalabilityDimensionInfo>,
    pub known_absent: bool,
    /// (AU NAL index, logical RBSP offset, whole-picture evidence).
    pub signal: Option<(usize, u32, Option<codec_h26x::VvcObjectMaskRef<'a>>)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::access) struct MaskTargets {
    layers: u64,
    seen: u64,
    whole: u64,
    records: Vec<(u64, super::Source, codec_h26x::SeiPayload)>,
}

impl MaskTargets {
    pub(super) fn new(layers: u64) -> Self {
        Self {
            layers,
            ..Self::default()
        }
    }

    pub(super) fn insert(
        &mut self,
        layers: u64,
        whole: u64,
        source: super::Source,
        header: codec_h26x::SeiPayload,
    ) {
        let layers = layers & self.layers;
        let whole = whole & self.layers;
        let fresh = (whole & !self.whole) | (layers & !self.seen);
        self.whole |= whole;
        self.seen |= layers;
        // D.2.2 also checks agreement. A first whole-picture declaration
        // supersedes partial coverage. At most two records per VCL layer.
        if fresh != 0 {
            self.records.push((fresh, source, header));
        }
    }

    fn record(&self, layer: VvcLayerId) -> Option<(super::Source, codec_h26x::SeiPayload)> {
        let bit = crate::access::layers::bit(layer);
        self.records
            .iter()
            .rev()
            .find(|r| r.0 & bit != 0)
            .map(|r| (r.1, r.2))
    }

    pub(in crate::access) fn update(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> Option<(usize, u32)> {
        if self.whole & crate::access::layers::bit(layer) == 0 {
            return None;
        }
        let (source, _) = self.record(layer)?;
        Some((
            if physical { source.raw } else { source.kept },
            source.offset,
        ))
    }

    pub(in crate::access) fn input<'a, T>(
        &self,
        layer: VvcLayerId,
        units: &'a [(VvcNalUnit, T)],
        sdi: &'a super::SdiBinding,
    ) -> MaskInput<'a> {
        let signal = self.record(layer).map(|(source, header)| {
            let value = match units[source.kept].0.syntax() {
                crate::VvcSyntax::Sei(messages)
                    if self.whole & crate::access::layers::bit(layer) != 0 =>
                {
                    messages.object_mask_at(header, source.offset)
                }
                _ => None,
            };
            (source.kept, source.offset, value)
        });
        MaskInput {
            layers: self.layers,
            geometry: None,
            sdi: sdi.value.as_ref(),
            known_absent: sdi.known_absent,
            signal,
        }
    }

    pub(in crate::access) fn retained_heap_bytes(&self) -> usize {
        self.records.capacity() * size_of::<(u64, super::Source, codec_h26x::SeiPayload)>()
    }
}

/// D.12.16 uses the active PPS of each picture in the AU to which the
/// declaration applies, including a later picture reached by persistence.
/// Share one row per PU across all queued primary pictures in this AU.
#[derive(Clone, Debug, Default)]
pub(crate) struct MaskGeometry(Option<Arc<[(VvcLayerId, Geometry)]>>);

impl MaskGeometry {
    pub(in crate::access) fn new<'a>(
        sdi: &super::SdiBinding,
        configs: impl Iterator<Item = &'a crate::access::VvcConfig>,
    ) -> Self {
        if !sdi
            .value
            .as_ref()
            .is_some_and(|s| s.auxiliary_layers(VvcAuxiliaryId::ObjectMask) != 0)
        {
            return Self::default();
        }
        Self(Some(
            configs
                .map(|c| {
                    let s = &c.sequence().prefix;
                    (
                        c.layer_id(),
                        Geometry {
                            size: (c.width(), c.height()),
                            depth: s.sample_format.expect("bound SPS").sps_bitdepth_minus8 + 8,
                            chroma: s.sps_chroma_format_idc,
                        },
                    )
                })
                .collect(),
        ))
    }

    pub(crate) fn check(
        &self,
        primary: VvcLayerId,
        aux: VvcLayerId,
        bounds: Option<VvcObjectMaskBounds>,
    ) -> Result<(), &'static str> {
        let Some(rows) = &self.0 else { return Ok(()) };
        let get = |id: VvcLayerId| {
            rows.binary_search_by_key(&id.get(), |r| r.0.get())
                .ok()
                .map(|i| rows[i].1)
        };
        if let (Some(p), Some(a)) = (get(primary), get(aux)) {
            p.check(a, bounds)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct Geometry {
    size: (u32, u32),
    chroma: VvcChromaFormat,
    depth: u8,
}

/// A following PU can replace a PPS before the current AU is delimited.
/// Keep the active bytes only for a size change and only until AU close.
pub(in crate::access) struct MaskPicture {
    geometry: Geometry,
    pending: Option<(VvcPpsPrefix, Bytes)>,
}

impl MaskPicture {
    pub(in crate::access) fn new(
        nal: &VvcNalUnit,
        pps: &VvcPpsPrefix,
        sps: &VvcSpsPrefix,
        depth: u8,
    ) -> Self {
        let chroma = sps.sps_chroma_format_idc;
        Self {
            geometry: Geometry {
                size: pps.cropped_size(chroma, pps.inferred_offsets(sps)),
                chroma,
                depth,
            },
            pending: (!pps.full_size(sps)).then(|| (*pps, nal.payload().clone())),
        }
    }

    pub(in crate::access) fn release_pps(&mut self) {
        self.pending = None;
    }

    fn resolve(&mut self) -> VvcCodecResult<Geometry> {
        if let Some((prefix, bytes)) = self.pending.take() {
            let mut b = OwnedRbspBitReader::new(bytes);
            b.skip_bits(prefix.prefix_bits)?;
            let chroma = self.geometry.chroma;
            if let Some(window) = VvcPictureParameters::read_window(&mut b, &prefix, chroma, false)?
            {
                self.geometry.size = prefix.cropped_size(chroma, window.offsets());
            }
        }
        Ok(self.geometry)
    }
}

pub(super) fn cropped_grid(
    pictures: &mut [PhysicalPu],
    layer: u8,
) -> VvcCodecResult<Option<(u32, u32)>> {
    Ok(geometry(pictures, layer)?.map(|geometry| {
        let (w, h) = geometry.size;
        let (x, y) = geometry.chroma.units();
        (w / x, h / y)
    }))
}

fn geometry(pictures: &mut [PhysicalPu], layer: u8) -> VvcCodecResult<Option<Geometry>> {
    // The splitter starts a new AU at every non-increasing layer ID.
    // An isolated AU supplied for extraction has no activation history.
    pictures
        .binary_search_by_key(&layer, |p| p.layer.get())
        .ok()
        .map(|i| pictures[i].mask.resolve())
        .transpose()
}

impl Geometry {
    fn check(self, aux: Self, bounds: Option<VvcObjectMaskBounds>) -> Result<(), &'static str> {
        let (width, height) = aux.size;
        if width > self.size.0 || height > self.size.1 {
            return Err("object mask exceeds the cropped primary picture");
        }
        if let Some(bounds) = bounds {
            if bounds.max_sample >= 1 << aux.depth {
                return Err("OMI sample exceeds the auxiliary SPS bit depth");
            }
            let (x, y) = self.chroma.units();
            if bounds.right > width / x || bounds.bottom > height / y {
                return Err("OMI box exceeds the cropped auxiliary picture");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Format {
    id_bits: u8,
    sample_bits: u8,
    tolerance: bool,
    confidence_bits: Option<u8>,
    depth_bits: Option<u8>,
}

#[derive(Clone)]
struct Binding {
    // In SDI association order (Eq. 110), even when layer IDs are sparse.
    auxiliary: Arc<[u8]>,
    format: Option<Format>,
    // A format can change on a new CLVS, the CVS-wide requirement survives it.
    peak_bits: u8,
}

impl Binding {
    fn validate(
        &self,
        id: u8,
        first: bool,
        update: &VvcObjectMaskSummary,
        pictures: &mut [PhysicalPu],
    ) -> VvcCodecResult<Format> {
        if self.auxiliary.len() != update.pictures.len() {
            return Err(VvcCodecError::picture(
                "OMI auxiliary count differs from SDI",
            ));
        }
        // A later SPS in the CVS could still raise the observed maximum.
        if update.sample_bits > VvcSampleFormat::MAX_BIT_DEPTH {
            return Err(VvcCodecError::picture(
                "OMI sample width exceeds the VVC bit-depth limit",
            ));
        }
        let format = Format {
            id_bits: update.id_bits,
            sample_bits: update.sample_bits,
            tolerance: update.tolerance_present,
            confidence_bits: update.confidence_bits,
            depth_bits: update.depth_bits,
        };
        if self.format.is_some_and(|f| f != format) {
            return Err(VvcCodecError::picture("different OMI formats in one CLVS"));
        }
        if first && update.pictures.iter().any(Option::is_none) {
            return Err(VvcCodecError::picture(
                "first OMI inherits an auxiliary mask",
            ));
        }
        if let Some(primary) = geometry(pictures, id)? {
            for (&layer, &bounds) in self.auxiliary.iter().zip(update.pictures.iter()) {
                if let Some(aux) = geometry(pictures, layer)? {
                    primary.check(aux, bounds).map_err(VvcCodecError::picture)?;
                }
            }
        }
        Ok(format)
    }
}

#[derive(Clone, Default)]
pub(super) struct MaskState {
    starts: u64,
    signalled: u64,
    layers: Option<Arc<[Option<Binding>; LAYERS]>>,
    depths: Option<Arc<[u8; LAYERS]>>,
    raised: Vec<(u8, usize)>,
}

impl MaskState {
    // H.266 D.12.16. Only a referenced SPS is evidence. Remember auxiliary
    // pictures from before the first OMI, including previous CLVSs.
    pub(super) fn observe_depths(&mut self, pictures: &[PhysicalPu]) {
        for pu in pictures {
            self.observe_depth(pu.layer, pu.mask.geometry.depth);
        }
    }

    fn observe_depth(&mut self, layer: VvcLayerId, depth: u8) {
        let i = usize::from(layer.get());
        let depths = self.depths.get_or_insert_with(|| Arc::new([0; LAYERS]));
        if depth > depths[i] {
            Arc::make_mut(depths)[i] = depth;
        }
    }

    pub(super) fn take_sources(&mut self) -> Vec<(u8, usize)> {
        std::mem::take(&mut self.raised)
    }

    pub(super) fn finish_cvs(&self) -> VvcCodecResult<()> {
        if let (Some(layers), Some(depths)) = (&self.layers, &self.depths) {
            for (primary, binding) in layers.iter().enumerate() {
                let Some(binding) = binding else { continue };
                // An extracted CVS may lack an entire associated layer. Its
                // original maximum cannot be inferred from the retained VPS.
                let mut depth = 0;
                for &layer in binding.auxiliary.iter() {
                    let observed = depths[usize::from(layer)];
                    if observed == 0 {
                        depth = 0;
                        break;
                    }
                    depth = depth.max(observed);
                }
                if depth != 0 && binding.peak_bits > depth {
                    return Err(VvcCodecError::MaskSampleWidth {
                        primary: primary as u8,
                        bits: binding.peak_bits,
                        depth,
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn restart(&mut self, layers: u64) {
        self.starts |= layers;
        self.signalled &= !layers;
        if let Some(bindings) = &mut self.layers {
            for (i, binding) in Arc::make_mut(bindings).iter_mut().enumerate() {
                if layers & (1 << i) != 0
                    && let Some(b) = binding
                {
                    b.format = None;
                }
            }
        }
    }

    pub(super) fn check(
        &mut self,
        sdi: Option<&VvcScalabilityDimensionInfo>,
        mut targets: u64,
        present: u64,
        update: Option<&VvcObjectMaskSummary>,
        source: usize,
        pictures: &mut [PhysicalPu],
    ) -> VvcCodecResult<()> {
        let first = targets & self.starts & !self.signalled;
        self.signalled |= targets;
        let Some(sdi) = sdi.filter(|s| s.auxiliary_layers(VvcAuxiliaryId::ObjectMask) != 0) else {
            return Ok(());
        };
        while targets != 0 {
            let id = targets.trailing_zeros() as u8;
            let bit = 1u64 << id;
            targets &= !bit;
            let index = usize::from(id);
            let layers = self
                .layers
                .get_or_insert_with(|| Arc::new(std::array::from_fn(|_| None)));
            if layers[index].is_none() {
                match sdi.layer_role(id) {
                    VvcLayerRole::Unknown | VvcLayerRole::Conflicting => continue,
                    VvcLayerRole::Known(VvcAuxiliaryId::Primary) => (),
                    VvcLayerRole::Known(_) => {
                        return Err(VvcCodecError::picture("OMI outside a primary layer"));
                    }
                }
                Arc::make_mut(layers)[index] = Some(Binding {
                    auxiliary: sdi.object_mask_layers(id).collect(),
                    format: None,
                    peak_bits: 0,
                });
            }
            let b = layers[index].as_ref().expect("known primary");
            let Some(update) = update else { continue };
            // Ignore an absent mask picture group. Never use another layer
            // or an old picture as evidence for a missing auxiliary image.
            if !b.auxiliary.iter().any(|&i| present & (1 << i) != 0) {
                continue;
            }
            let format = b.validate(id, first & bit != 0, update, pictures)?;
            if b.format.is_none() {
                let binding = Arc::make_mut(layers)[index]
                    .as_mut()
                    .expect("known primary");
                binding.format = Some(format);
                if format.sample_bits > binding.peak_bits {
                    binding.peak_bits = format.sample_bits;
                    self.raised.push((id, source));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        VvcAnnexB, VvcNaluHeader, VvcNaluType, VvcSpsWindow, VvcSyntax, tests::assert_coverage,
    };
    use wire_codec::{BitHit, BitPos, BitWrite, MsbBitWriter, WireDecode, WireEncode, WireInspect};

    #[test]
    fn maximum_depth_counts_only_bound_auxiliaries_across_clvs_boundaries() {
        let mut masks = MaskState::default();
        let layer = |id: u8| VvcLayerId::try_from(id).unwrap();
        masks.observe_depth(layer(0), 12);
        masks.observe_depth(layer(1), 10);
        masks.observe_depth(layer(3), 16);
        let mut layers = std::array::from_fn(|_| None);
        layers[0] = Some(Binding {
            auxiliary: Arc::from([1, 2]),
            format: None,
            peak_bits: 11,
        });
        masks.layers = Some(Arc::new(layers));
        // The original stream may contain a layer excluded by extraction.
        masks.finish_cvs().unwrap();
        masks.observe_depth(layer(2), 8);
        masks.restart(1);
        assert!(matches!(
            masks.finish_cvs(),
            Err(VvcCodecError::MaskSampleWidth {
                primary: 0,
                bits: 11,
                depth: 10
            })
        ));
        let before = masks.clone();
        masks.observe_depth(layer(2), 12);
        masks.observe_depth(layer(2), 8);
        masks.finish_cvs().unwrap();
        assert!(before.finish_cvs().is_err());
    }

    #[test]
    fn mask_window_resumes_after_an_escape_and_reuses_the_bound_picture() {
        // Only the PPS prefix and window are needed. Eleven header zeros
        // and ue(8192) force an EPB before the first nonzero octet.
        let mut bits = MsbBitWriter::new();
        bits.write_bits(11, 0).unwrap();
        bits.write_ue(8192).unwrap();
        bits.write_ue(64).unwrap();
        bits.write_bit(true);
        for offset in [2, 3, 1, 2] {
            bits.write_ue(offset).unwrap();
        }
        bits.write_rbsp_trailing_bits();
        let nal = VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::PpsNut),
            bits.into_ebsp_bytes(),
        )
        .unwrap();
        let bytes = nal.encode_to_bytes().unwrap();
        let report = VvcNalUnit::inspect_bytes(bytes.clone());
        assert_eq!(report.parsed.unwrap(), nal);
        assert_coverage(&report.tree, bytes.len());
        assert_eq!(report.tree.ebsp_escapes, [4]);
        let tail = report
            .tree
            .find_by_path("ebsp_payload.rbsp.unparsed_rbsp_bits")
            .unwrap();
        assert_eq!(tail.span.start, BitPos::new(9, 3));
        assert_eq!(
            report.tree.node_at_bit(tail.span.start),
            BitHit::Node(tail.id)
        );
        let VvcSyntax::Pps(pps) = nal.syntax() else {
            panic!()
        };
        assert_eq!(pps.prefix_bits, 51);

        let stream =
            VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-grouped.vvc").as_slice())
                .unwrap();
        let VvcSyntax::Sps(sps) = stream.units()[3].nal.syntax() else {
            panic!()
        };
        let mut sps = sps.clone();
        sps.sps_pic_width_max_in_luma_samples = 8200;
        let mut picture = MaskPicture::new(&nal, pps, &sps, 10);
        let aux = picture.resolve().unwrap();
        assert_eq!(aux.size, (8182, 58));
        assert!(picture.pending.is_none());
        assert_eq!(picture.resolve().unwrap().size, aux.size);
        let edge = VvcObjectMaskBounds {
            right: 4091,
            bottom: 29,
            ..Default::default()
        };
        aux.check(aux, Some(edge)).unwrap();
        assert!(
            aux.check(aux, Some(VvcObjectMaskBounds { bottom: 30, ..edge }))
                .is_err()
        );

        let VvcSyntax::Pps(primary) = stream.units()[4].nal.syntax() else {
            panic!()
        };
        sps.sps_pic_width_max_in_luma_samples = 64;
        sps.conformance_window = Some(VvcSpsWindow {
            sps_conf_win_left_offset: 1,
            sps_conf_win_right_offset: 1,
            sps_conf_win_top_offset: 1,
            sps_conf_win_bottom_offset: 0,
        });
        let mut full = MaskPicture::new(&stream.units()[4].nal, primary, &sps, 10);
        assert!(full.pending.is_none());
        let cropped = full.resolve().unwrap();
        assert_eq!(cropped.size, (60, 62));
        assert!(
            cropped
                .check(
                    Geometry {
                        size: (62, 62),
                        ..cropped
                    },
                    None
                )
                .is_err()
        );
    }
}
