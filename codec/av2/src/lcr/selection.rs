//! Immutable AV2 §§6.6, 6.8 and 7.3.8 layer bindings at frame activation.

use super::{
    Av2GlobalLcr, Av2LayerConfigurationRecord as Record, Av2LcrAuxiliaryType, Av2LcrEmbeddedLayer,
    Av2LcrInterop, Av2LcrLayerType, Av2LcrXLayerInfo,
};
use crate::{
    assembly::{
        Av2LocatedObu,
        config::{Origin, Parameter, charge, same_parameter, snapshot},
    },
    atlas::Av2AtlasSegment,
    errors::{Av2CodecError, Av2CodecResult},
    msdo::Av2Msdo,
    obu::{Av2Obu, Av2ObuHeader, GLOBAL_XLAYER_ID},
    seq::Av2SequenceHeader,
};

/// An immutable declaration in the caller's original input domain.
#[derive(Debug, Clone)]
pub struct Av2LayerSource {
    definition: Parameter,
    // Needed only while resolving declarations at a per-layer random access point.
    unit: u64,
}

impl Av2LayerSource {
    pub(super) fn new(record: &Av2LocatedObu, unit: Option<u64>) -> Self {
        let origin = if unit.is_some() {
            Origin::InBand
        } else {
            Origin::External
        };
        Self {
            definition: snapshot(record, origin),
            unit: unit.unwrap_or_default(),
        }
    }

    /// Original declaration, detached from the input buffer.
    pub fn obu(&self) -> &Av2Obu {
        &self.definition.obu
    }

    /// Physical start of its Annex B length prefix.
    pub fn offset(&self) -> usize {
        self.definition.offset
    }

    /// Whether this definition was supplied externally.
    pub fn is_external(&self) -> bool {
        self.definition.origin == Origin::External
    }

    // The assembler moves the complete local namespace on an MSDO
    // reassignment (§§7.3.2, 7.6). It never rewrites the source OBU.
    // A global record, in contrast, is indexed by the active X.
    fn declared_xlayer(&self, active_x: u8) -> u8 {
        match self.obu().header().xlayer_id() {
            GLOBAL_XLAYER_ID => active_x,
            original => original,
        }
    }

    /// Description from this frame's selected LCR. Pass the frame's
    /// current X, even when its local declaration predates a reassignment.
    /// For a standalone record, use Av2LayerConfigurationRecord::xlayer.
    pub fn xlayer_info(&self, active_x: u8) -> Option<&Av2LcrXLayerInfo> {
        if active_x >= GLOBAL_XLAYER_ID {
            return None;
        }
        self.obu()
            .layer_configuration_record()?
            .xlayer(self.declared_xlayer(active_x))
    }

    fn embedded_layer(&self, header: Av2ObuHeader) -> Option<&Av2LcrEmbeddedLayer> {
        let layer = self
            .xlayer_info(header.xlayer_id())?
            .lcr_embedded_layer_info
            .as_ref()?
            .layer(header.mlayer_id())?;
        // Table 6.8 requires ignoring reserved layer types. A reserved
        // auxiliary code still identifies an auxiliary layer (Table 6.9).
        (layer.lcr_tlayer_map & (1 << header.tlayer_id()) != 0
            && !matches!(layer.lcr_layer_type, Av2LcrLayerType::Reserved(_)))
        .then_some(layer)
    }

    pub(super) fn available(&self, access: u64) -> bool {
        self.is_external() || self.unit >= access
    }

    pub(super) fn same(&self, other: &Self) -> bool {
        same_parameter(&self.definition, &other.definition)
    }

    // Only after lookup in the same current namespace. A local LCR's
    // T and M are zero (§6.2.2), and §7.6 may have reassigned its X.
    // Keep the exact original OBU for provenance and same_parameters.
    pub(super) fn same_in_namespace(&self, other: &Self) -> bool {
        let (a, b) = (self.obu(), other.obu());
        if a.header() == b.header() {
            return self.same(other);
        }
        matches!(
            (
                a.layer_configuration_record(),
                b.layer_configuration_record()
            ),
            (Some(Record::Local(_)), Some(Record::Local(_)))
        ) && a.payload() == b.payload()
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        charge(&self.definition)
    }

    pub(super) fn record(&self) -> &Record {
        self.obu().layer_configuration_record().expect("LCR slot")
    }

    pub(super) fn operation(&self) -> &Av2Msdo {
        self.obu().msdo().expect("MSDO slot")
    }

    pub(super) fn atlas(&self) -> &Av2AtlasSegment {
        self.obu().atlas_segment().expect("atlas slot")
    }
}

/// Both selected LCRs describe the frame's layer but disagree on its role.
/// A `None` field denotes a described layer without an auxiliary type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("conflicting AV2 layer roles (local {local:?}, global {global:?})")]
pub struct Av2LayerRoleConflict {
    /// Role in the selected local record.
    pub local: Option<Av2LcrAuxiliaryType>,
    /// Role in the referenced global record.
    pub global: Option<Av2LcrAuxiliaryType>,
}

/// The declarations actually selected for a frame, including transitive
/// references. Cloning a binding does not copy any OBU bytes or syntax.
#[derive(Debug, Default, Clone)]
pub struct Av2LayerSelection {
    pub(super) local: Option<Av2LayerSource>,
    pub(super) global: Option<Av2LayerSource>,
    pub(super) local_atlas: Option<Av2LayerSource>,
    pub(super) global_atlas: Option<Av2LayerSource>,
    pub(super) msdo: Option<Av2LayerSource>,
}

impl Av2LayerSelection {
    /// Local record in the selected extended layer.
    pub fn local(&self) -> Option<&Av2LayerSource> {
        self.local.as_ref()
    }
    /// Global record, referenced directly or through a local one.
    pub fn global(&self) -> Option<&Av2LayerSource> {
        self.global.as_ref()
    }
    /// Atlas associated with the selected local record.
    pub fn local_atlas(&self) -> Option<&Av2LayerSource> {
        self.local_atlas.as_ref()
    }
    /// Atlas supplied for the selected global record.
    pub fn global_atlas(&self) -> Option<&Av2LayerSource> {
        self.global_atlas.as_ref()
    }
    /// Most recent available multistream decoder operation.
    pub fn msdo(&self) -> Option<&Av2LayerSource> {
        self.msdo.as_ref()
    }

    /// Resolve the auxiliary type for the frame that selected these records
    /// (AV2 §§6.8.7 and 6.8.9). Pass its current header after any X reassignment.
    /// Either record may omit embedded layer information. `Ok(None)` means
    /// neither declares an auxiliary role. Conflicts leave both declarations
    /// inspectable. Unknown auxiliary codes are preserved for inspection.
    pub fn auxiliary_type(
        &self,
        header: Av2ObuHeader,
    ) -> Result<Option<Av2LcrAuxiliaryType>, Av2LayerRoleConflict> {
        if !header.obu_type.is_frame() {
            return Ok(None);
        }
        let local = self.local().and_then(|s| s.embedded_layer(header));
        let global = self.global().and_then(|s| s.embedded_layer(header));
        if let (Some(a), Some(b)) = (local, global)
            && a.lcr_auxiliary_type != b.lcr_auxiliary_type
        {
            return Err(Av2LayerRoleConflict {
                local: a.lcr_auxiliary_type,
                global: b.lcr_auxiliary_type,
            });
        }
        Ok(local.or(global).and_then(|layer| layer.lcr_auxiliary_type))
    }

    /// Multiple extended layers are declared even if this temporal unit
    /// carries only one of them. An MSDO always names at least two (§5.6).
    pub fn declares_multiple_streams(&self) -> bool {
        self.msdo().is_some()
            || self
                .global_record()
                .is_some_and(|g| g.lcr_xlayer_map.count_ones() > 1)
    }

    /// Logical sub-stream for a physical extended-layer ID (AV2 §7.6).
    /// Unlike a coded frame, an atlas input or a sparse layer may not
    /// belong to the selected MSDO.
    pub fn stream_index(&self, x: u8) -> Option<u8> {
        if x >= GLOBAL_XLAYER_ID {
            return None;
        }
        self.msdo()
            .map_or(Some(x), |source| source.operation().stream_index(x))
    }

    pub(crate) fn stream_id(&self, x: u8) -> u8 {
        self.stream_index(x).expect("validated MSDO membership")
    }

    pub(super) fn sources(&self) -> impl Iterator<Item = &Av2LayerSource> {
        [
            self.global(),
            self.local(),
            self.global_atlas(),
            self.local_atlas(),
            self.msdo(),
        ]
        .into_iter()
        .flatten()
    }

    pub(super) fn global_record(&self) -> Option<&Av2GlobalLcr> {
        match self.global()?.record() {
            Record::Global(g) => Some(g),
            Record::Local(_) => unreachable!("global LCR slot"),
        }
    }

    pub(super) fn primary(&self) -> Option<&Av2LayerSource> {
        self.local().or_else(|| self.global())
    }

    pub(super) fn same_active_records(&self, other: &Self) -> bool {
        let local = match (self.local(), other.local()) {
            (Some(a), Some(b)) => a.same_in_namespace(b),
            (None, None) => true,
            _ => false,
        };
        local && same_optional(self.global(), other.global())
    }

    /// Compare definitions while ignoring their original byte positions.
    pub fn same_parameters(&self, other: &Self) -> bool {
        same_optional(self.global(), other.global())
            && same_optional(self.local(), other.local())
            && same_optional(self.global_atlas(), other.global_atlas())
            && same_optional(self.local_atlas(), other.local_atlas())
            && same_optional(self.msdo(), other.msdo())
    }

    /// Storage charged to a frame retaining these declarations.
    pub fn retained_heap_bytes(&self) -> usize {
        self.sources()
            .map(Av2LayerSource::retained_heap_bytes)
            .sum()
    }

    fn check_atlas(&self, x: u8) -> Av2CodecResult<()> {
        for (source, atlas) in [
            (self.global(), self.global_atlas()),
            (self.local(), self.local_atlas()),
        ] {
            let (Some(source), Some(atlas)) = (source, atlas) else {
                continue;
            };
            let Some(info) = source.xlayer_info(x) else {
                continue;
            };
            let check = |field, id| {
                if atlas.atlas().segment_index(id).is_none() {
                    return Err(Av2CodecError::invalid(field, id));
                }
                Ok(())
            };
            if let Some(a) = info.xlayer_atlas {
                check("lcr_xlayer_atlas_segment_id", a.lcr_xlayer_atlas_segment_id)?;
            }
            if let Some(embedded) = &info.lcr_embedded_layer_info {
                for layer in &embedded.layers {
                    if let Some(a) = layer.atlas {
                        check("lcr_layer_atlas_segment_id", a.lcr_layer_atlas_segment_id)?;
                    }
                }
            }
        }
        Ok(())
    }

    // The profile of a single sequence does not select an aggregate
    // interoperability point. Tables A.1 and A.3 define the two signals.
    fn aggregate_limits(&self) -> Option<(u32, Av2LcrInterop)> {
        if let Some(g) = self.global_record()
            && let Some(a) = g.lcr_aggregate_info
        {
            return Some((g.lcr_xlayer_map, a.lcr_max_interop));
        }
        let m = self.msdo()?.operation();
        let ip = Av2LcrInterop::for_profile(m.multistream_profile_idc)?;
        let mask = m
            .sub_streams
            .iter()
            .fold(0, |map, sub| map | (1 << sub.sub_xlayer_id));
        Some((mask, ip))
    }

    // Table A.4. Only the aggregate signals establish the requirements of a
    // multistream. The IP2 total is checked once the whole TU is available.
    fn check_presence(&self, seq: &Av2SequenceHeader) -> Av2CodecResult<()> {
        use Av2LcrInterop::{Ip0, Ip1, Ip2};
        let Some((mask, ip)) = self.aggregate_limits() else {
            return Ok(());
        };
        let extended = mask.count_ones();
        let embedded = seq.prefix.seq_max_mlayer_cnt_minus_1 + 1;
        if !ip.allows_layers(extended, embedded) {
            return Err(Av2CodecError::invalid(
                "seq_max_mlayer_cnt_minus_1",
                embedded - 1,
            ));
        }
        if extended > 1 && matches!(ip, Ip0 | Ip1) && self.msdo().is_none() {
            return Err(Av2CodecError::invalid("lcr_max_interop", ip.as_u8()));
        }
        if embedded > 1
            && self.local().is_none()
            && (ip == Ip1 || (ip == Ip2 && self.global().is_none()))
        {
            return Err(Av2CodecError::invalid("seq_lcr_id", seq.prefix.seq_lcr_id));
        }
        Ok(())
    }

    pub(super) fn ip2_layers(&self) -> Option<u32> {
        self.aggregate_limits()
            .and_then(|(map, ip)| (ip == Av2LcrInterop::Ip2).then_some(map))
    }

    pub(super) fn validate(&self, x: u8, seq: &Av2SequenceHeader) -> Av2CodecResult<()> {
        for source in self.global().into_iter().chain(self.local()) {
            source
                .record()
                .validate_sequence(source.declared_xlayer(x), seq)?;
        }
        self.check_atlas(x)?;
        if let Some(msdo) = self.msdo() {
            let msdo = msdo.operation();
            if let Some(g) = self.global_record() {
                g.validate_msdo(msdo)?;
            }
            let index = msdo
                .stream_index(x)
                .ok_or_else(|| Av2CodecError::invalid("sub_xlayer_id", x))?;
            let sub = &msdo.sub_streams[usize::from(index)];
            let p = &seq.prefix;
            if p.seq_profile_idc.as_u8() > sub.sub_stream_max_profile.as_u8() {
                return Err(Av2CodecError::invalid(
                    "seq_profile_idc",
                    p.seq_profile_idc.as_u8(),
                ));
            }
            if p.seq_level_idx.as_u8() > sub.sub_stream_max_level.as_u8() {
                return Err(Av2CodecError::invalid(
                    "seq_level_idx",
                    p.seq_level_idx.as_u8(),
                ));
            }
            if p.seq_tier && !sub.sub_stream_max_tier {
                return Err(Av2CodecError::invalid("seq_tier", p.seq_tier));
            }
            if !p.monotonic_output_order_flag && !msdo.multistream_doh_constraint_flag {
                return Err(Av2CodecError::invalid(
                    "multistream_doh_constraint_flag",
                    false,
                ));
            }
        }
        self.check_presence(seq)
    }
}

pub(super) fn same_optional(a: Option<&Av2LayerSource>, b: Option<&Av2LayerSource>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same(b),
        (None, None) => true,
        _ => false,
    }
}

impl Av2LayerSelection {
    pub(super) fn constrain_hints(&self) -> bool {
        self.global_record()
            .is_some_and(|g| g.lcr_doh_constraint_flag)
            || self
                .msdo()
                .is_some_and(|s| s.operation().multistream_doh_constraint_flag)
    }
}
