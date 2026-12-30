//! H.274 §§8.19 and 8.21. A view can be shared by several layers.
//! The SDI and its ordering constraints apply to the CVS, not just a NAL.
use std::sync::Arc;
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

/// Layer role resolved from H.274 §8.19.2. An unobserved declaration
/// and a contradictory mapping cannot establish a primary layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VvcLayerRole {
    #[default]
    Unknown,
    Known(VvcAuxiliaryId),
    Conflicting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.sdi_aux_id", spec = media_standards::H274_V4, clause = "Table 15")]
pub enum VvcAuxiliaryId {
    #[inspect(value = 0)]
    Primary,
    #[inspect(value = 1)]
    Alpha,
    #[inspect(value = 2)]
    Depth,
    #[inspect(value = 3)]
    ObjectMask,
    #[inspect(range = 128..=159, status = unspecified)]
    Unspecified(u8),
    // §8.19.2 requires decoders to allow these values in the syntax.
    #[inspect(range = 4..=127, range = 160..=255, status = reserved)]
    Reserved(u8),
}

impl VvcAuxiliaryId {
    pub const fn code(self) -> u8 {
        match self {
            Self::Primary => 0,
            Self::Alpha => 1,
            Self::Depth => 2,
            Self::ObjectMask => 3,
            Self::Reserved(code) | Self::Unspecified(code) => code,
        }
    }
}

impl From<u8> for VvcAuxiliaryId {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Primary,
            1 => Self::Alpha,
            2 => Self::Depth,
            3 => Self::ObjectMask,
            128..=159 => Self::Unspecified(value),
            other => Self::Reserved(other),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sdi_layer", spec = media_standards::H274_V4, syntax = "8.19.1", semantics = "8.19.2")]
#[wire_transient(
    sdi_num_associated_primary_layers_minus1,
    domain = Numeric,
    doc = "Associated primary layer count minus one."
)]
#[wire_scope(
    association,
    doc = "One primary layer associated with this auxiliary layer."
)]
pub struct VvcSdiLayer {
    /// Layer identifier, distinct from its position in the SDI.
    #[wire(domain = Identifier)]
    pub sdi_layer_id: u8,
    /// A view identifier of the signalled width, if present.
    #[wire(domain = Identifier)]
    pub sdi_view_id_val: Option<u16>,
    /// Absent when auxiliary information is not signalled.
    #[wire(values = VvcAuxiliaryId)]
    pub sdi_aux_id: Option<VvcAuxiliaryId>,
    /// Indices into the SDI layer list, in signalled order.
    #[wire(domain = Identifier)]
    pub sdi_associated_primary_layer_idx: Box<[u8]>,
}

impl VvcSdiLayer {
    /// §8.19.2 infers a primary layer in the absence of auxiliary information.
    pub fn auxiliary_id(&self) -> VvcAuxiliaryId {
        self.sdi_aux_id.unwrap_or(VvcAuxiliaryId::Primary)
    }
}

// Forward indices are legal. Track the claimed primary indices and how
// many primary layers must remain possible. Report the first contradictory
// field, whether it is a count, an index, or a later auxiliary ID.
#[derive(Default)]
struct Associations {
    primary: u64,
    auxiliary: u64,
    required: u8,
}

impl Associations {
    fn layer(
        &mut self,
        b: &mut impl BitCursor,
        index: u8,
        layers: u8,
        width: Option<u8>,
        aux: bool,
    ) -> WireCodecResult<VvcSdiLayer> {
        let f = VvcSdiLayer::F;
        let id = b.u8_bits(f.sdi_layer_id, 6)?;
        let view = width
            .map(|w| b.u16_bits(f.sdi_view_id_val, w.into()))
            .transpose()?;
        let bit = 1u64 << index;
        let primary_limit = layers - self.auxiliary.count_ones() as u8;
        let mut targets = Vec::new();
        let mut auxiliary = None;
        if aux {
            let kind = b.try_map_bits(f.sdi_aux_id, 8, |v| {
                let kind = VvcAuxiliaryId::from(v as u8);
                if kind != VvcAuxiliaryId::Primary
                    && (self.primary & bit != 0 || self.required >= primary_limit)
                {
                    return Err(WireCodecError::InvalidData("SDI layer must be primary"));
                }
                Ok(kind)
            })?;
            auxiliary = Some(kind);
            if kind != VvcAuxiliaryId::Primary {
                self.auxiliary |= bit;
                let last = b.try_map_bits(f.sdi_num_associated_primary_layers_minus1, 6, |v| {
                    (v < u64::from(primary_limit - 1)).then_some(v as u8).ok_or(
                        WireCodecError::InvalidData("too many SDI primary layer associations"),
                    )
                })?;
                self.required = self.required.max(last + 1);
                targets.reserve_exact(usize::from(last) + 1);
                for j in 0..=last {
                    targets.push(b.scope_indexed(f.association, j.into(), |b| {
                        b.try_map_bits(f.sdi_associated_primary_layer_idx, 6, |v| {
                            let target = 1u64 << v;
                            if v >= u64::from(layers) || self.auxiliary & target != 0 {
                                return Err(WireCodecError::InvalidData(
                                    "invalid SDI primary layer index",
                                ));
                            }
                            self.primary |= target;
                            Ok(v as u8)
                        })
                    })?);
                }
            }
        }
        Ok(VvcSdiLayer {
            sdi_layer_id: id,
            sdi_view_id_val: view,
            sdi_aux_id: auxiliary,
            sdi_associated_primary_layer_idx: targets.into_boxed_slice(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "scalability_dimension_info", spec = media_standards::H274_V4, syntax = "8.19.1", semantics = "8.19.2")]
#[wire_transient(sdi_multiview_info_flag, domain = Flag, doc = "View identifiers follow.")]
#[wire_transient(sdi_auxiliary_info_flag, domain = Flag, doc = "Auxiliary layer identifiers follow.")]
pub struct VvcScalabilityDimensionInfo {
    /// The maximum layer count is present even when no dimensions follow.
    #[wire(domain = Numeric)]
    pub sdi_max_layers_minus1: u8,
    /// Width of the view identifier minus one, present for multiview SDI.
    #[wire(domain = Numeric)]
    pub sdi_view_id_len_minus1: Option<u8>,
    /// Empty when neither multiview nor auxiliary information is present.
    #[wire(domain = Structure, rename = "layer")]
    pub layers: Arc<[VvcSdiLayer]>,
}

impl VvcScalabilityDimensionInfo {
    /// Resolve by the actual layer identifier, not the SDI array index.
    /// Even a dimensionless SDI rules out auxiliary layers (§8.19.2).
    pub fn layer_role(&self, layer_id: u8) -> VvcLayerRole {
        if layer_id >= 64 {
            return VvcLayerRole::Unknown;
        }
        if self.layers.first().is_none_or(|l| l.sdi_aux_id.is_none()) {
            return VvcLayerRole::Known(VvcAuxiliaryId::Primary);
        }
        let mut found = VvcLayerRole::Unknown;
        for layer in self.layers.iter().filter(|l| l.sdi_layer_id == layer_id) {
            let role = VvcLayerRole::Known(layer.auxiliary_id());
            if found != VvcLayerRole::Unknown && found != role {
                return VvcLayerRole::Conflicting;
            }
            found = role;
        }
        found
    }

    /// Layer mask for explicit auxiliary declarations.
    pub fn auxiliary_layers(&self, id: VvcAuxiliaryId) -> u64 {
        self.layers
            .iter()
            .filter(|l| l.auxiliary_id() == id)
            .fold(0, |bits, layer| {
                bits | 1u64
                    .checked_shl(layer.sdi_layer_id.into())
                    .unwrap_or_default()
            })
    }

    /// Eq. (51) lists explicit identifiers in order of first occurrence.
    pub fn view_ids(&self) -> impl Iterator<Item = u16> + '_ {
        self.layers.iter().enumerate().filter_map(|(i, layer)| {
            let id = layer.sdi_view_id_val?;
            (!self.layers[..i]
                .iter()
                .any(|l| l.sdi_view_id_val == Some(id)))
            .then_some(id)
        })
    }

    /// NumViews is one even when no view identifier was signalled.
    pub fn num_views(&self) -> usize {
        self.view_ids().count().max(1)
    }

    /// H.274 Eq. (110). Preserve SDI order and every matching association.
    pub fn object_mask_layers(&self, primary: u8) -> impl Iterator<Item = u8> + '_ {
        self.layers
            .iter()
            .filter(|a| a.auxiliary_id() == VvcAuxiliaryId::ObjectMask)
            .flat_map(move |a| {
                a.sdi_associated_primary_layer_idx
                    .iter()
                    .filter_map(move |&i| {
                        let layer = self.layers.get(usize::from(i))?;
                        (layer.sdi_layer_id == primary).then_some(a.sdi_layer_id)
                    })
            })
    }

    /// Layer table and association storage, shared by CVS snapshots.
    pub fn retained_heap_bytes(&self) -> usize {
        2 * size_of::<usize>()
            + size_of_val(&*self.layers)
            + self
                .layers
                .iter()
                .map(|l| l.sdi_associated_primary_layer_idx.len())
                .sum::<usize>()
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let max = b.u8_bits(f.sdi_max_layers_minus1, 6)?;
        let views = b.bit(f.sdi_multiview_info_flag)?;
        let aux = b.bit(f.sdi_auxiliary_info_flag)?;
        let width = views
            .then(|| b.u8_bits(f.sdi_view_id_len_minus1, 4))
            .transpose()?;
        let mut layers = Vec::new();
        if views || aux {
            layers.reserve_exact(usize::from(max) + 1);
            let mut associations = Associations::default();
            for i in 0..=max {
                layers.push(b.scope_indexed(f.layers, i.into(), |b| {
                    associations.layer(b, i, max + 1, width.map(|v| v + 1), aux)
                })?);
            }
        }
        Ok(Self {
            sdi_max_layers_minus1: max,
            sdi_view_id_len_minus1: width,
            layers: layers.into(),
        })
    }
}

// An SDI layer has one view at most, and sdi_max_layers_minus1 is u(6).
pub(super) fn view_count_minus1(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u8> {
    b.try_map_ue(field, |v| {
        (v < 64)
            .then_some(v as u8)
            .ok_or(WireCodecError::InvalidData("too many SDI views"))
    })
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "multiview_view_position", spec = media_standards::H274_V4, syntax = "8.21.1", semantics = "8.21.2")]
#[wire_transient(num_views_minus1, domain = Numeric, doc = "Number of views minus one.")]
#[wire_scope(view, doc = "One view in SDI ViewId order.")]
pub struct VvcMultiviewViewPosition {
    /// Horizontal display order, with the left-most view at zero.
    #[wire(domain = Numeric)]
    pub view_position: Box<[u8]>,
}

impl VvcMultiviewViewPosition {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let last = view_count_minus1(b, f.num_views_minus1)?;
        let mut positions = Vec::with_capacity(usize::from(last) + 1);
        for i in 0..=last {
            positions.push(b.scope_indexed(f.view, i.into(), |b| {
                b.try_map_ue(f.view_position, |v| {
                    (v <= 62)
                        .then_some(v as u8)
                        .ok_or(WireCodecError::InvalidData("invalid multiview position"))
                })
            })?);
        }
        Ok(Self {
            view_position: positions.into_boxed_slice(),
        })
    }
}
