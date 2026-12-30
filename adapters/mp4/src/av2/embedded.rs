//! AV2-ISOBMFF §3.5.1.2. Alpha carried in the same sample entry as
//! its texture. A separate auxiliary track uses §3.5.1.1 instead.

use std::sync::Arc;

use codec_av2::{
    assembly::{Av2AssemblyPosition, Av2CodedFrame, Av2LocatedObu, Av2TemporalUnit},
    atlas::Av2AtlasLayout,
    lcr::{
        Av2LayerConfigurationRecord, Av2LayerContext, Av2LayerSelection, Av2LcrAuxiliaryType,
        Av2LcrEmbeddedLayer, Av2LcrLayerType, Av2LcrViewType, Av2LcrXLayerInfo,
    },
};
use mp4_formats::boxes::{
    Av2AlphaRole, Av2CodecConfiguration, Av2PixelInformationBox, Av2SampleEntryKind, PixelChannelId,
};

use crate::{
    demux::Av2DirectLayer,
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

/// An embedded layer in an AV2 sample entry. This identity survives
/// changes to physical extended-layer labels within a CMVS (AV2 §7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2EmbeddedLayer {
    /// MSDO sub-stream index, or the extended-layer ID without an MSDO.
    pub stream_id: u8,
    /// Embedded-layer ID within that sub-stream.
    pub mlayer_id: u8,
}

impl Av2EmbeddedLayer {
    /// Match a coded frame, including hidden and show-existing instructions.
    /// Display decisions still belong to the codec output timeline.
    pub fn matches(self, frame: &Av2CodedFrame) -> bool {
        self.stream_id == frame.stream_id() && self.mlayer_id == frame.header().mlayer_id()
    }

    /// Physical (X, M) only when this TU actually carries the layer.
    pub fn physical(self, unit: &Av2TemporalUnit) -> Option<(u8, u8)> {
        unit.frames()
            .iter()
            .find(|f| self.matches(f))
            .map(|f| (f.header().xlayer_id(), self.mlayer_id))
    }
}

/// A matching pair of layer declarations, independent of whether either
/// layer has a coded picture or a display event at a particular time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2EmbeddedAlphaPair {
    /// The texture identified by the direct colour pixi (§3.2.3).
    pub texture: Av2EmbeddedLayer,
    /// An ALPHA_AUX layer intended for output alongside that texture.
    pub alpha: Av2EmbeddedLayer,
}

/// Evidence for one sample entry. Start a new instance at every description
/// change or discontinuity. Keep linked auxiliary tracks separate.
#[derive(Debug, Clone)]
pub struct Av2EmbeddedAlpha {
    pairs: Arc<[Av2EmbeddedAlphaPair]>,
    in_band: Option<InBand>,
}

#[derive(Debug, Clone, Default)]
struct InBand {
    position: Option<Av2AssemblyPosition>,
    local: Vec<Declaration>,
}

impl Av2EmbeddedAlpha {
    fn colour(pixi: Option<&Av2PixelInformationBox>) -> bool {
        pixi.is_some_and(|p| {
            p.channels().iter().any(|c| {
                matches!(
                    c.channel_idc,
                    PixelChannelId::FirstColour
                        | PixelChannelId::SecondColour
                        | PixelChannelId::ThirdColour
                        | PixelChannelId::FourthColour
                )
            })
        })
    }

    /// A reader needs a stable positive match to choose an alpha plane.
    /// A writer must also rule out a possible alpha hidden by a second SH.
    pub(crate) fn requires_association(
        config: &Av2CodecConfiguration,
        pixi: Option<&Av2PixelInformationBox>,
    ) -> Mp4AdapterResult<bool> {
        Ok(
            Self::colour(pixi)
                && configuration_pairs(config)?.is_none_or(|pairs| !pairs.is_empty()),
        )
    }

    /// Use the entry's direct pixi after normal sample-entry validation.
    /// For av02 all evidence comes from av2C. au02 starts with no evidence.
    pub fn new(
        config: &Av2CodecConfiguration,
        pixi: Option<&Av2PixelInformationBox>,
    ) -> Mp4AdapterResult<Self> {
        let mut evidence = Self {
            pairs: Arc::default(),
            in_band: None,
        };
        if !Self::colour(pixi) {
            return Ok(evidence);
        }
        match config.kind() {
            Av2SampleEntryKind::Av02 => {
                evidence.pairs = configuration_pairs(config)?.unwrap_or_default().into()
            }
            Av2SampleEntryKind::Au02 => evidence.in_band = Some(InBand::default()),
        }
        Ok(evidence)
    }

    /// av02 declarations are fixed. For au02 these are only the declarations
    /// selected at the last successfully observed TU, never a track-wide claim.
    /// An empty slice means no positive evidence.
    pub fn pairs(&self) -> &[Av2EmbeddedAlphaPair] {
        &self.pairs
    }

    /// Observe the already assembled TU in decode order. Pass the resolved
    /// direct identity even in a sparse TU without its physical picture.
    /// None leaves av02 declarations intact. au02 with a colour pixi needs
    /// an unambiguous identity and rejects None without changing any state.
    /// Samples sharing the same declarations share the immutable result.
    pub fn observe(
        &mut self,
        unit: &Av2TemporalUnit,
        direct: Option<Av2DirectLayer>,
    ) -> Mp4AdapterResult<Arc<[Av2EmbeddedAlphaPair]>> {
        let Some(previous) = &self.in_band else {
            return Ok(self.pairs.clone());
        };
        let texture = direct
            .ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "AV2 embedded alpha needs a resolved direct colour layer".into(),
                )
            })?
            .identity();
        let (next, pairs) = previous.observe(unit, texture)?;
        self.in_band = Some(next);
        if self.pairs.as_ref() != pairs.as_slice() {
            self.pairs = pairs.into();
        }
        Ok(self.pairs.clone())
    }
}

// Keep only the comparison fields, never a TU, an OBU or a decoded picture.
// Each LCR map has at most eight entries per extended layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Declaration {
    layer: Av2EmbeddedLayer,
    role: Option<Av2AlphaRole>,
    view: Av2LcrViewType,
    view_id: Option<u8>,
    segment: Option<u8>,
}

impl Declaration {
    fn new(layer: Av2EmbeddedLayer, info: &Av2LcrEmbeddedLayer) -> Self {
        let role = match (info.lcr_layer_type, info.lcr_auxiliary_type) {
            (Av2LcrLayerType::Texture, None) => Some(Av2AlphaRole::Colour),
            (Av2LcrLayerType::Auxiliary, Some(Av2LcrAuxiliaryType::Alpha)) => {
                Some(Av2AlphaRole::Auxiliary)
            }
            _ => None,
        };
        Self {
            layer,
            role,
            view: info.lcr_view_type,
            view_id: info.lcr_view_id,
            segment: info.atlas.map(|a| a.lcr_layer_atlas_segment_id),
        }
    }

    fn same_view(self, other: Self) -> bool {
        !matches!(self.view, Av2LcrViewType::Reserved(_))
            && self.view == other.view
            && self.view_id == other.view_id
    }
}

fn declarations(
    info: Option<&Av2LcrXLayerInfo>,
    stream_id: u8,
) -> impl Iterator<Item = Declaration> + '_ {
    info.and_then(|info| info.lcr_embedded_layer_info.as_ref())
        .into_iter()
        .flat_map(move |map| {
            (0..u8::BITS as u8).filter_map(move |mlayer_id| {
                let info = map.layer(mlayer_id)?;
                Some(Declaration::new(
                    Av2EmbeddedLayer {
                        stream_id,
                        mlayer_id,
                    },
                    info,
                ))
            })
        })
}

fn local(
    selection: Option<&Av2LayerSelection>,
    x: u8,
    stream_id: u8,
) -> impl Iterator<Item = Declaration> + '_ {
    let info = selection
        .and_then(Av2LayerSelection::local)
        .and_then(|s| s.xlayer_info(x));
    declarations(info, stream_id)
}

// A global record can describe a layer in an extended stream absent from
// this TU. If both records describe a layer, require consistent evidence.
// Keep conflicting/unknown roles in the map: a higher M cannot become direct.
fn add_global(layers: &mut Vec<Declaration>, selection: &Av2LayerSelection) {
    let Some(record @ Av2LayerConfigurationRecord::Global(global)) = selection
        .global()
        .and_then(|s| s.obu().layer_configuration_record())
    else {
        return;
    };
    for x in global.xlayer_ids() {
        let Some(stream) = selection.stream_index(x) else {
            continue;
        };
        for layer in declarations(record.xlayer(x), stream) {
            if let Some(old) = layers.iter_mut().find(|d| d.layer == layer.layer) {
                if !old.same_view(layer)
                    || old.role != layer.role
                    || matches!((old.segment, layer.segment), (Some(a), Some(b)) if a != b)
                {
                    old.role = None;
                }
                old.segment = old.segment.or(layer.segment);
            } else {
                layers.push(layer);
            }
        }
    }
}

/// AV2 §§6.9.4–6 and Annex D.1. A flagged input is consumed together
/// with the *next* region. Neither unrelated pairs nor the mere presence
/// of an atlas consumes an output alpha layer.
fn composited(selection: &Av2LayerSelection, texture: u8) -> u32 {
    let Some(Av2AtlasLayout::Multistream(atlas)) = selection
        .global_atlas()
        .and_then(|s| s.obu().atlas_segment())
        .map(|a| &a.layout)
    else {
        return 0;
    };
    let mut inputs = atlas.segments.iter();
    let mut result = 0;
    while let Some(alpha) = inputs.next() {
        if alpha.is_alpha()
            && let Some(colour) = inputs.next()
            && selection.stream_index(colour.ats_msi_input_stream_id) == Some(texture)
            && let Some(stream) = selection.stream_index(alpha.ats_msi_input_stream_id)
        {
            result |= 1 << stream;
        }
    }
    result
}

fn matches_for(
    layers: &[Declaration],
    texture: Av2EmbeddedLayer,
    selection: &Av2LayerSelection,
) -> Vec<Av2EmbeddedAlphaPair> {
    let Some(colour) = layers
        .iter()
        .find(|d| d.layer == texture && d.role == Some(Av2AlphaRole::Colour))
    else {
        return Vec::new();
    };
    let exclude = composited(selection, texture.stream_id);
    let mut pairs = layers
        .iter()
        .filter(|d| {
            d.role == Some(Av2AlphaRole::Auxiliary)
                && d.same_view(*colour)
                && d.segment == colour.segment
                && exclude & (1 << d.layer.stream_id) == 0
        })
        .map(|d| Av2EmbeddedAlphaPair {
            texture,
            alpha: d.layer,
        })
        .collect::<Vec<_>>();
    pairs.sort_unstable_by_key(|p| (p.alpha.stream_id, p.alpha.mlayer_id));
    pairs
}

impl InBand {
    fn observe(
        &self,
        unit: &Av2TemporalUnit,
        texture: Av2EmbeddedLayer,
    ) -> Mp4AdapterResult<(Self, Vec<Av2EmbeddedAlphaPair>)> {
        let mut layers = Vec::new();
        let mut present = 0u32;
        for frame in unit.frames() {
            let stream = frame.stream_id();
            let bit = 1 << stream;
            if present & bit == 0 {
                present |= bit;
                layers.extend(local(
                    frame.layer_selection(),
                    frame.header().xlayer_id(),
                    stream,
                ));
            }
        }
        let empty = Av2LayerSelection::default();
        let selection = unit.frames()[0].layer_selection().unwrap_or(&empty);
        if !unit.ends_previous_multistream()
            && self.position.as_ref().is_some_and(|p| unit.follows(p))
        {
            layers.extend(self.local.iter().copied().filter_map(|mut d| {
                d.layer.stream_id = unit.successor_stream_id(d.layer.stream_id)?;
                (present & (1 << d.layer.stream_id) == 0).then_some(d)
            }));
        }
        let local = selection.global().map(|_| layers.clone());
        add_global(&mut layers, selection);
        if layers.iter().any(|d| {
            d.layer.stream_id == texture.stream_id && d.layer.mlayer_id < texture.mlayer_id
        }) {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 direct colour does not describe the lowest embedded layer".into(),
            ));
        }
        let pairs = matches_for(&layers, texture, selection);
        let next = Self {
            position: Some(unit.position()),
            local: local.unwrap_or(layers),
        };
        Ok((next, pairs))
    }
}

// The configuration can hold several SHs, even for the same X (draft
// Issue 2). Only a declaration common to the possible selections proves
// a stable association. An unreferenced LCR proves nothing. None denotes
// conflicting alternatives that prevent ruling out output alpha on write.
fn configuration_pairs(
    config: &Av2CodecConfiguration,
) -> Mp4AdapterResult<Option<Vec<Av2EmbeddedAlphaPair>>> {
    super::validate_sequence_bank(config)?;
    if !config
        .obus()
        .iter()
        .any(|o| o.layer_configuration_record().is_some())
    {
        return Ok(Some(Vec::new()));
    }
    let mut context = Av2LayerContext::default();
    let mut offset = config.first_obu_offset().expect("av2C");
    let mut common: Option<Av2LayerSelection> = None;
    let mut layers = Vec::<Declaration>::new();
    let mut seen = 0u32;
    let mut ambiguous = false;
    let mut possible_alpha = false;
    let mut lowest = None;
    for obu in config.obus() {
        let start = offset;
        offset += obu.encoded_len();
        if !matches!(
            obu.header().obu_type,
            super::Av2ObuType::SequenceHeader
                | super::Av2ObuType::Msdo
                | super::Av2ObuType::LayerConfigurationRecord
                | super::Av2ObuType::AtlasSegment
        ) {
            continue;
        }
        let record = Av2LocatedObu {
            offset: start,
            obu: obu.clone(),
        };
        context.define(&record, true)?;
        let Some(seq) = obu.sequence_syntax() else {
            continue;
        };
        // Resolve the SH at its declaration, in an independent view: one
        // potential selection must never activate or constrain a later SH.
        let current = context
            .clone()
            .activate(obu.header(), seq, record.offset)?
            .unwrap_or_default();
        let x = obu.header().xlayer_id();
        lowest = Some(lowest.map_or(x, |old: u8| old.min(x)));
        let stream = current.stream_index(x).ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("AV2 sequence outside the configured MSDO".into())
        })?;
        let candidates = local(Some(&current), x, stream);
        let bit = 1 << stream;
        if seen & bit == 0 {
            layers.extend(candidates);
            seen |= bit;
        } else {
            let candidates = candidates.collect::<Vec<_>>();
            if layers
                .iter()
                .filter(|d| d.layer.stream_id == stream)
                .ne(&candidates)
            {
                ambiguous = true;
                possible_alpha |= candidates
                    .iter()
                    .any(|d| d.role == Some(Av2AlphaRole::Auxiliary));
            }
        }
        if let Some(first) = &common {
            if first.global().map(|s| s.offset()) != current.global().map(|s| s.offset()) {
                ambiguous = true;
                possible_alpha |= global_alpha(&current);
            }
        } else {
            common = Some(current);
        }
    }
    let selection = common.expect("sequence bank checked");
    if ambiguous {
        // No single declaration describes the bank. Only SH-reachable
        // records count. An unrelated dormant LCR cannot turn an ordinary
        // multi-sequence entry into an auxiliary one.
        possible_alpha |= layers
            .iter()
            .any(|d| d.role == Some(Av2AlphaRole::Auxiliary));
        return Ok((!possible_alpha && !global_alpha(&selection)).then(Vec::new));
    }
    add_global(&mut layers, &selection);
    let mut first = lowest.expect("sequence bank checked");
    if let Some(msdo) = selection.msdo().and_then(|s| s.obu().msdo()) {
        for sub in &msdo.sub_streams {
            first = first.min(sub.sub_xlayer_id);
        }
    } else if let Some(Av2LayerConfigurationRecord::Global(g)) = selection
        .global()
        .and_then(|s| s.obu().layer_configuration_record())
        && let Some(x) = g.xlayer_ids().next()
    {
        first = first.min(x);
    }
    let stream = selection.stream_index(first);
    let Some(texture) = layers
        .iter()
        .filter(|d| Some(d.layer.stream_id) == stream)
        .map(|d| d.layer)
        .min_by_key(|layer| layer.mlayer_id)
    else {
        return Ok(Some(Vec::new()));
    };
    Ok(Some(matches_for(&layers, texture, &selection)))
}

fn global_alpha(selection: &Av2LayerSelection) -> bool {
    let Some(record @ Av2LayerConfigurationRecord::Global(global)) = selection
        .global()
        .and_then(|s| s.obu().layer_configuration_record())
    else {
        return false;
    };
    global
        .xlayer_ids()
        .any(|x| declarations(record.xlayer(x), x).any(|d| d.role == Some(Av2AlphaRole::Auxiliary)))
}
