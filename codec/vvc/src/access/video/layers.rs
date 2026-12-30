//! VPS layer dependencies and output sets, H.266 V4 §7.4.3.3, Eqs. (28)–(33).
use super::VvcOlsDpb;
use crate::{VvcCodecError, VvcCodecResult, VvcLayerId, VvcVpsPrefix};
use wire_codec::{BitCursor, InspectLabel, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "vvc.vps_ols_mode_idc", spec = media_standards::H266_V4, clause = "7.4.3.3")]
#[repr(u8)]
pub enum VvcOlsMode {
    #[inspect(label = "Highest layer only")]
    Highest = 0,
    #[inspect(label = "All included layers")]
    All = 1,
    #[inspect(label = "Explicit output layers")]
    Explicit = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "reference_layer", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
pub struct VvcLayerReference {
    /// Whether the earlier layer can supply inter-layer references.
    #[wire(domain = Flag)]
    pub vps_direct_ref_layer_flag: bool,
    /// Exclusive temporal limit. Zero permits only IRAP or immediately recovering GDR.
    #[wire(domain = Numeric)]
    pub vps_max_tid_il_ref_pics_plus1: Option<u8>,
}

/// Layers after the base layer, whose ID is in the VPS prefix.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "layer", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
pub struct VvcVpsLayer {
    /// NAL layer identifier in increasing order.
    #[wire(domain = Identifier)]
    pub vps_layer_id: VvcLayerId,
    /// Whether this layer decodes independently of all preceding layers.
    #[wire(domain = Flag)]
    pub vps_independent_layer_flag: Option<bool>,
    /// Direct dependencies each signal an individual temporal limit.
    #[wire(domain = Flag)]
    pub vps_max_tid_ref_present_flag: Option<bool>,
    /// One entry per previous layer when dependent, empty when independent.
    #[wire(skip)]
    pub references: Vec<VvcLayerReference>,
}

impl VvcVpsLayer {
    pub(super) fn decode(b: &mut impl BitCursor, p: &VvcVpsPrefix) -> VvcCodecResult<Vec<Self>> {
        let f = &Self::F;
        let r = &VvcLayerReference::F;
        let mut previous = u8::from(p.vps_layer_id);
        let mut layers = Vec::with_capacity(usize::from(p.vps_max_layers_minus1));
        for i in 1..=p.vps_max_layers_minus1 {
            let layer = b.scope_indexed(Self::SCHEMA.root, u32::from(i), |b| {
                let id = b.try_map_bits(f.vps_layer_id, 6, |v| {
                    let max = VvcLayerId::MAX_ASSIGNED - (p.vps_max_layers_minus1 - i);
                    if v <= u64::from(previous) || v > u64::from(max) {
                        return Err(VvcCodecError::invalid(f.vps_layer_id, v));
                    }
                    VvcLayerId::try_from(v as u8)
                })?;
                let independent = (p.vps_all_independent_layers_flag == Some(false))
                    .then(|| b.bit(f.vps_independent_layer_flag))
                    .transpose()?;
                let limits = (independent == Some(false))
                    .then(|| b.bit(f.vps_max_tid_ref_present_flag))
                    .transpose()?;
                let mut references = Vec::new();
                if let Some(explicit) = limits {
                    let mut has_ref = false;
                    for j in 0..i {
                        references.push(b.scope_indexed(
                            VvcLayerReference::SCHEMA.root,
                            u32::from(j),
                            |b| {
                                let direct = b.try_map_bit(r.vps_direct_ref_layer_flag, |v| {
                                    if !v && !has_ref && j + 1 == i {
                                        return Err(VvcCodecError::picture(
                                            "dependent layer has no direct reference",
                                        ));
                                    }
                                    Ok(v)
                                })?;
                                has_ref |= direct;
                                let max_tid = (direct && explicit)
                                    .then(|| b.u8_bits(r.vps_max_tid_il_ref_pics_plus1, 3))
                                    .transpose()?;
                                Ok::<_, VvcCodecError>(VvcLayerReference {
                                    vps_direct_ref_layer_flag: direct,
                                    vps_max_tid_il_ref_pics_plus1: max_tid,
                                })
                            },
                        )?);
                    }
                }
                Ok::<_, VvcCodecError>(Self {
                    vps_layer_id: id,
                    vps_independent_layer_flag: independent,
                    vps_max_tid_ref_present_flag: limits,
                    references,
                })
            })?;
            previous = u8::from(layer.vps_layer_id);
            layers.push(layer);
        }
        Ok(layers)
    }
}

/// One OLS, with all arrays indexed by VPS layer index (not nuh_layer_id).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "output_layer_set", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
#[wire_scope(output_layer, doc = "Whether a layer is output by this OLS.")]
pub struct VvcOutputLayerSet {
    /// Effective output flags including the inferred flags in OLS 0 and modes 0/1.
    #[wire(domain = Flag)]
    pub vps_ols_output_layer_flag: Vec<bool>,
    /// Effective profile-tier-level index.
    #[wire(domain = Numeric)]
    pub vps_ols_ptl_idx: u8,
    /// Effective timing index for a multi-layer OLS with HRD.
    #[wire(domain = Numeric)]
    pub vps_ols_timing_hrd_idx: Option<u8>,
    /// Required sublayer counts. None excludes the layer, Some(0) keeps an
    /// included reference layer whose ordinary temporal sublayers are unused.
    #[wire(skip)]
    pub sublayers: Vec<Option<u8>>,
    #[wire(skip)]
    pub dpb: Option<VvcOlsDpb>,
}

impl VvcOutputLayerSet {
    pub fn is_multilayer(&self) -> bool {
        self.sublayers.iter().flatten().nth(1).is_some()
    }

    pub(super) fn outputs(
        b: &mut impl BitCursor,
        index: usize,
        layers: usize,
        mode: Option<VvcOlsMode>,
    ) -> VvcCodecResult<Vec<bool>> {
        let f = &Self::F;
        let mut outputs = vec![false; layers];
        match mode {
            Some(VvcOlsMode::Explicit) if index != 0 => {
                b.scope_indexed(Self::SCHEMA.root, index as u32, |b| {
                    let mut any = false;
                    for (i, output) in outputs.iter_mut().enumerate() {
                        *output = b.scope_indexed(f.output_layer, i as u32, |b| {
                            b.try_map_bit(f.vps_ols_output_layer_flag, |v| {
                                if i + 1 == layers && !any && !v {
                                    return Err(VvcCodecError::picture("OLS has no output layer"));
                                }
                                Ok(v)
                            })
                        })?;
                        any |= *output;
                    }
                    Ok::<_, VvcCodecError>(())
                })?;
            }
            Some(VvcOlsMode::All) => outputs[..=index].fill(true),
            _ => outputs[index] = true,
        }
        Ok(outputs)
    }

    /// Layer IDs increase strictly, so a descending pass closes transitive
    /// dependencies and propagates the maximum of all incoming TID demands.
    pub(super) fn resolve(
        outputs: Vec<bool>,
        mode: Option<VvcOlsMode>,
        layers: &[VvcVpsLayer],
        index: usize,
        profile: u8,
        max_tid: u8,
    ) -> Self {
        let mut sublayers: Vec<_> = outputs.iter().map(|&v| v.then_some(max_tid + 1)).collect();
        if mode == Some(VvcOlsMode::Highest) {
            sublayers[..index].fill(Some(0));
        }
        for i in (1..sublayers.len()).rev() {
            let Some(needed) = sublayers[i] else { continue };
            for (j, edge) in layers[i - 1].references.iter().enumerate() {
                if edge.vps_direct_ref_layer_flag {
                    let n = edge
                        .vps_max_tid_il_ref_pics_plus1
                        .map_or(needed, |n| n.min(needed));
                    sublayers[j] = Some(n.max(sublayers[j].unwrap_or(0)));
                }
            }
        }
        Self {
            vps_ols_output_layer_flag: outputs,
            vps_ols_ptl_idx: profile,
            vps_ols_timing_hrd_idx: None,
            sublayers,
            dpb: None,
        }
    }
}
