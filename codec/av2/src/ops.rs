//! AV2 v1.0.0 §§5.10–5.12. Parsing an OBU only depends on its own
//! header. The active set, inherited maps and timing bindings live in
//! [Av2OperatingPointContext] and are resolved in stream order.

mod context;
mod parameters;
mod timing;

use parameters::AggregateLayers;
use wire_codec::{BitCursor, BitRead, ByteCursor, InspectLabel, WireSchema};

pub use context::{
    Av2OperatingPointColor, Av2OperatingPointContext, Av2OperatingPointLayerMap,
    Av2OperatingPointScope, Av2OperatingPointSetSource, Av2OperatingPointSource,
    Av2ResolvedLayerMap,
};
pub use parameters::{
    Av2OpsAggregateInfo, Av2OpsColorInfo, Av2OpsDecoderModelInfo, Av2OpsExplicitColor,
    Av2OpsMlayerInfo, Av2OpsProfileTierLevel,
};
pub use timing::{Av2BufferRemovalTiming, Av2LayerRemovalTime, Av2OperatingPointTiming};

use crate::{
    codes::{MAX_RG_PREFIX_BITS, byte_codes},
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, GLOBAL_XLAYER_ID, MAX_LEB128_BYTES},
    seq::{MAX_NUM_MLAYERS, MAX_NUM_TLAYERS},
};

const OPS_ID_BITS: u32 = 4;
const OPS_COUNT_BITS: u32 = 3;
const MAX_POINTS: u8 = (1 << OPS_COUNT_BITS) - 1;
const INTENT_BITS: u32 = 7;

/// A fixed local operating point (§6.10.1), independent of the location or
/// lifetime of any declaration that occupies the selected slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Av2LocalOperatingPoint {
    xlayer_id: u8,
    ops_id: u8,
    op_index: u8,
}

impl Av2LocalOperatingPoint {
    pub fn try_new(xlayer_id: u8, ops_id: u8, op_index: u8) -> Av2CodecResult<Self> {
        if xlayer_id >= GLOBAL_XLAYER_ID {
            return Err(Av2CodecError::invalid("obu_xlayer_id", xlayer_id));
        }
        check_point(ops_id, op_index)?;
        Ok(Self {
            xlayer_id,
            ops_id,
            op_index,
        })
    }

    pub const fn xlayer_id(self) -> u8 {
        self.xlayer_id
    }

    pub const fn ops_id(self) -> u8 {
        self.ops_id
    }

    pub const fn op_index(self) -> u8 {
        self.op_index
    }
}

/// An explicit choice in the global OPS namespace (§6.10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Av2GlobalOperatingPoint {
    ops_id: u8,
    op_index: u8,
}

impl Av2GlobalOperatingPoint {
    pub fn try_new(ops_id: u8, op_index: u8) -> Av2CodecResult<Self> {
        check_point(ops_id, op_index)?;
        Ok(Self { ops_id, op_index })
    }

    pub const fn ops_id(self) -> u8 {
        self.ops_id
    }

    pub const fn op_index(self) -> u8 {
        self.op_index
    }
}

fn check_point(ops_id: u8, op_index: u8) -> Av2CodecResult<()> {
    if ops_id >= 1 << OPS_ID_BITS {
        return Err(Av2CodecError::invalid("ops_id", ops_id));
    }
    if op_index >= MAX_POINTS {
        return Err(Av2CodecError::invalid("op_index", op_index));
    }
    Ok(())
}

// §5.11 has no extension within an individual point. Both aggregate and
// per-layer PTL take 16 bits. The longest colour selector plus range is
// longer than the explicit triplet. Each UVLC has at most 31 leading zeros.
const PTL_BITS: u32 = 16;
const MAX_COLOR_BITS: u32 = MAX_RG_PREFIX_BITS + 2 + 1;
const MAX_MODEL_BITS: u32 = 1 + 2 * (2 * u32::BITS - 1) + 1;
const MAX_MAP_BITS: u32 = MAX_NUM_MLAYERS as u32 * (1 + MAX_NUM_TLAYERS);
const MAX_COMMON_BITS: u32 = INTENT_BITS + PTL_BITS + MAX_COLOR_BITS + MAX_MODEL_BITS + 1 + 4;
const MAX_LOCAL_BYTES: u32 = (MAX_COMMON_BITS + MAX_MAP_BITS).div_ceil(8);
const MAX_GLOBAL_BYTES: u32 =
    (MAX_COMMON_BITS + GLOBAL_XLAYER_ID as u32 * (1 + PTL_BITS + 1 + MAX_MAP_BITS)).div_ceil(8);

byte_codes! {
    Av2OpsIntent, "ops_intent", "av2.ops.intent", "Table 6.12", {
        0 => Unspecified, "OPSI_UNSPECIFIED";
        1 => Scalability, "OPSI_SCALABILITY";
        2 => Stereo, "OPSI_STEREO";
        3 => TextureAlpha, "OPSI_TEXTURE_ALPHA";
        4 => TextureDepth, "OPSI_TEXTURE_DEPTH";
        5 => GainMap, "OPSI_GAIN_MAP";
        6 => Multiview, "OPSI_MULTIVIEW";
    }
    reserved ReservedOpsIntent, 7..=127;
}

byte_codes! {
    Av2OpsMlayerInfoIdc, "ops_mlayer_info_idc", "av2.ops.mlayer_info_idc", "6.10.2", {
        0 => Absent, "No embedded or temporal layer maps";
        1 => Explicit, "Explicit maps for every selected extended layer";
        2 => Selectable, "Explicit or inherited maps per extended layer";
    }
}

/// An OPS update or cancellation in the extended layer of the OBU header.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "operating_point_set_obu", spec = media_standards::AV2, syntax = "5.10", semantics = "6.10.2")]
#[wire_scope(descriptor, doc = "Reset, set identifier and operating point count.")]
#[wire_transient(ops_cnt, domain = Numeric, doc = "Number of operating points, zero to clear the set.")]
#[wire_scope(
    suffix,
    syntax = "5.2.1",
    doc = "Extension flag, stop bit and padding."
)]
pub struct Av2OperatingPointSet {
    /// Reset all sets in scope before applying this update.
    #[wire(domain = Flag)]
    pub ops_reset_flag: bool,
    /// Identifier scoped by the extended layer.
    #[wire(domain = Identifier)]
    pub ops_id: u8,
    /// Set-wide parameters are omitted on cancellation.
    #[wire(domain = Structure)]
    pub parameters: Option<Av2OpsParameters>,
    /// Independently byte-bounded operating points in signalling order.
    #[wire(rename = "operating_point_payload", domain = Structure)]
    operating_points: Vec<Av2OperatingPoint>,
    // Header-derived identity prevents accidental installation in another layer.
    #[wire(skip)]
    xlayer_id: u8,
}

/// Attributes shared by all the points in a nonempty set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ops_parameters", spec = media_standards::AV2, syntax = "5.10", semantics = "6.10.2")]
#[wire_transient(
    ops_intent_present_flag,
    domain = Flag,
    doc = "Every point contains an individual intent."
)]
#[wire_transient(
    ops_ptl_present_flag,
    domain = Flag,
    doc = "Every point contains profile, tier and level information."
)]
#[wire_transient(
    ops_color_info_present_flag,
    domain = Flag,
    doc = "Every point contains a colour description."
)]
#[wire_transient(
    ops_reserved_2bits,
    domain = Reserved,
    doc = "Reserved local set bits, required to be zero."
)]
pub struct Av2OpsParameters {
    /// Lower values indicate higher priority.
    #[wire(domain = Numeric)]
    pub ops_priority: u8,
    /// Common purpose of the set.
    #[wire(values = Av2OpsIntent)]
    pub ops_intent: Av2OpsIntent,
    /// Global sets select how to signal embedded layers. Local sets always signal them.
    #[wire(values = Av2OpsMlayerInfoIdc)]
    pub ops_mlayer_info_idc: Option<Av2OpsMlayerInfoIdc>,
}

// These presence flags are recoverable from any point in the nonempty set.
#[derive(Clone, Copy)]
struct PointFormat {
    intent: bool,
    ptl: bool,
    color: bool,
    global: Option<Av2OpsMlayerInfoIdc>,
}

impl Av2OpsParameters {
    fn parse<B: BitCursor>(b: &mut B, global: bool) -> Av2CodecResult<(Self, PointFormat)> {
        let f = Self::F;
        let ops_priority = b.u8_bits(f.ops_priority, 4)?;
        let ops_intent = b.try_map_bits(f.ops_intent, INTENT_BITS, |v| {
            Av2OpsIntent::try_from(v as u8)
        })?;
        let intent = b.bit(f.ops_intent_present_flag)?;
        let ptl = b.bit(f.ops_ptl_present_flag)?;
        let color = b.bit(f.ops_color_info_present_flag)?;
        let ops_mlayer_info_idc = if global {
            Some(b.try_map_bits(f.ops_mlayer_info_idc, 2, |v| {
                Av2OpsMlayerInfoIdc::try_from(v as u8)
            })?)
        } else {
            parameters::reserved_zero(b, f.ops_reserved_2bits)?;
            None
        };
        Ok((
            Self {
                ops_priority,
                ops_intent,
                ops_mlayer_info_idc,
            },
            PointFormat {
                intent,
                ptl,
                color,
                global: ops_mlayer_info_idc,
            },
        ))
    }
}

impl Av2OperatingPointSet {
    pub(crate) fn parse<C: ByteCursor>(c: &mut C, header: Av2ObuHeader) -> Av2CodecResult<Self> {
        let f = Self::F;
        let xlayer_id = header.xlayer_id();
        let (ops_reset_flag, ops_id, count) =
            c.msb_fields::<1, _, _, Av2CodecError, _>(f.descriptor, |b| {
                Ok((
                    b.bit(f.ops_reset_flag)?,
                    b.u8_bits(f.ops_id, OPS_ID_BITS)?,
                    b.u8_bits(f.ops_cnt, OPS_COUNT_BITS)?,
                ))
            })?;
        let mut operating_points = Vec::with_capacity(usize::from(count));
        let parameters = if count == 0 {
            None
        } else {
            let (parameters, format) = c.msb_fields::<2, _, _, _, _>(f.parameters, |b| {
                Av2OpsParameters::parse(b, xlayer_id == GLOBAL_XLAYER_ID)
            })?;
            for index in 0..count {
                let point = c.scope_indexed(f.operating_points, u32::from(index), |c| {
                    Av2OperatingPoint::parse(c, format, ops_id, index, ops_reset_flag)
                })?;
                operating_points.push(point);
            }
            Some(parameters)
        };
        c.msb_bits(f.suffix, c.remaining(), |b| {
            Av2Obu::finish_payload(b, header.obu_type)
        })?;
        Ok(Self {
            ops_reset_flag,
            ops_id,
            parameters,
            operating_points,
            xlayer_id,
        })
    }

    pub fn operating_points(&self) -> &[Av2OperatingPoint] {
        &self.operating_points
    }

    /// Inferred zero on a reset-only OBU (§6.10.2).
    pub fn priority(&self) -> u8 {
        self.parameters.map_or(0, |p| p.ops_priority)
    }

    /// Inferred unspecified on a reset-only OBU (§6.10.2).
    pub fn intent(&self) -> Av2OpsIntent {
        self.parameters
            .map_or(Av2OpsIntent::Unspecified, |p| p.ops_intent)
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        self.operating_points.capacity() * size_of::<Av2OperatingPoint>()
            + self
                .operating_points
                .iter()
                .map(|point| match &point.layers {
                    Av2OperatingPointLayers::Local(_) => 0,
                    Av2OperatingPointLayers::Global(g) => {
                        g.layers.capacity() * size_of::<Av2OpsExtendedLayer>()
                    }
                })
                .sum::<usize>()
    }
}

/// Parameters of an individual operating point, delimited by ops_data_size.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "operating_point_payload", spec = media_standards::AV2, syntax = "5.11", semantics = "6.10.2")]
#[wire_scope(data, doc = "Exactly ops_data_size bytes, including alignment bits.")]
#[wire_scope(byte_alignment, syntax = "5.2.4", doc = "One byte-alignment bit.")]
#[wire_transient(zero_bit, domain = Reserved, syntax = "5.2.4", doc = "Required zero alignment bit.")]
#[wire_transient(
    ops_decoder_model_info_for_this_op_present_flag,
    domain = Flag,
    doc = "Presence of decoder model parameters for this point."
)]
#[wire_transient(
    ops_initial_display_delay_present_flag,
    domain = Flag,
    doc = "Presence of the initial display delay for this point."
)]
pub struct Av2OperatingPoint {
    /// Declared number of payload bytes excluding the LEB128 length itself.
    #[wire(unit = "bytes", syntax = "4.11.6", domain = Numeric)]
    pub ops_data_size: u32,
    /// Optional purpose of this particular point.
    #[wire(values = Av2OpsIntent)]
    pub ops_op_intent: Option<Av2OpsIntent>,
    /// Optional colour description.
    #[wire(domain = Structure)]
    pub ops_color_info: Option<Av2OpsColorInfo>,
    /// Optional decoder scheduling parameters.
    #[wire(domain = Structure)]
    pub ops_decoder_model_info: Option<Av2OpsDecoderModelInfo>,
    /// Decoded frames to buffer before first presentation, minus one.
    #[wire(domain = Numeric)]
    pub ops_initial_display_delay_minus_1: Option<u8>,
    /// Physical fields belong to the local or global syntax selected by the OBU header.
    #[wire(skip)]
    pub layers: Av2OperatingPointLayers,
}

/// A local point has one implicit extended layer. A global point signals a mask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Av2OperatingPointLayers {
    Local(Av2OpsLocalLayer),
    Global(Av2OpsGlobalLayers),
}

/// A local point signals profile information before colour and timing, and its maps after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ops_local_layer", spec = media_standards::AV2, syntax = "5.11", semantics = "6.10.2")]
pub struct Av2OpsLocalLayer {
    /// Sequence requirements of the implicit extended layer.
    #[wire(domain = Structure)]
    pub ops_seq_profile_tier_level_info: Option<Av2OpsProfileTierLevel>,
    /// Local layer maps are always explicit.
    #[wire(domain = Structure)]
    pub ops_mlayer_info: Av2OpsMlayerInfo,
}

/// Layer information applying to a multistream operating point.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ops_global_layers", spec = media_standards::AV2, syntax = "5.11", semantics = "6.10.2")]
pub struct Av2OpsGlobalLayers {
    /// Aggregate profile, tier and level of the point.
    #[wire(domain = Structure)]
    pub ops_aggregate_info: Option<Av2OpsAggregateInfo>,
    /// Bit j selects extended layer j.
    #[wire(binary, domain = Bitmask)]
    pub ops_xlayer_map: u32,
    /// Per-layer declarations in ID order, empty when the map is the only signalling.
    #[wire(rename = "extended_layer", domain = Structure)]
    pub layers: Vec<Av2OpsExtendedLayer>,
}

/// Signalling for one set bit in a global point's extended-layer map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ops_extended_layer", spec = media_standards::AV2, syntax = "5.11", semantics = "6.10.2")]
#[wire_transient(
    ops_mlayer_explicit_info_flag,
    domain = Flag,
    doc = "An explicit map replaces the reference to another operating point."
)]
pub struct Av2OpsExtendedLayer {
    /// The selected bit index in ops_xlayer_map.
    #[wire(skip)]
    pub xlayer_id: u8,
    /// Sequence requirements of this extended layer.
    #[wire(domain = Structure)]
    pub ops_seq_profile_tier_level_info: Option<Av2OpsProfileTierLevel>,
    /// Explicit map, inheritance reference, or no map in this OPS.
    #[wire(domain = Structure)]
    pub ops_mlayer_info: Av2OpsLayerSource,
}

/// Preserve the signalled reference independently of any later resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2OpsLayerSource {
    Absent,
    Explicit(Av2OpsMlayerInfo),
    Inherited(Av2OpsLayerReference),
}

/// Reference within the global OPS namespace, resolved in decoding order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ops_layer_reference", spec = media_standards::AV2, syntax = "5.11", semantics = "6.10.2")]
pub struct Av2OpsLayerReference {
    /// Identifier of the referenced operating point set.
    #[wire(domain = Identifier)]
    pub ops_embedded_ops_id: u8,
    /// Zero-based index of the source operating point.
    #[wire(domain = Numeric)]
    pub ops_embedded_op_index: u8,
}

#[derive(Clone, Copy)]
struct PointIndex {
    ops_id: u8,
    index: u8,
    reset: bool,
}

impl Av2OpsLayerReference {
    fn parse<B: BitCursor>(b: &mut B, point: PointIndex, xlayer: u8) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ops_embedded_ops_id = b.try_map_bits(f.ops_embedded_ops_id, OPS_ID_BITS, |v| {
            // A global reset invalidates every previously received OPS first.
            if point.reset && v != u64::from(point.ops_id) {
                return Err(Av2CodecError::invalid("ops_embedded_ops_id", v));
            }
            Ok(v as u8)
        })?;
        let ops_embedded_op_index =
            b.try_map_bits(f.ops_embedded_op_index, OPS_COUNT_BITS, |v| {
                // §6.10.2 bounds a same-set index by j (the extended layer).
                // §7.3.8.5 also requires the source point to be available already.
                if v >= u64::from(MAX_POINTS)
                    || (ops_embedded_ops_id == point.ops_id
                        && v >= u64::from(xlayer.min(point.index)))
                {
                    return Err(Av2CodecError::invalid("ops_embedded_op_index", v));
                }
                Ok(v as u8)
            })?;
        Ok(Self {
            ops_embedded_ops_id,
            ops_embedded_op_index,
        })
    }
}

impl Av2OpsGlobalLayers {
    fn parse<B: BitCursor>(
        b: &mut B,
        point: PointIndex,
        idc: Av2OpsMlayerInfoIdc,
        ops_aggregate_info: Option<Av2OpsAggregateInfo>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ops_xlayer_map =
            b.try_map_bits(f.ops_xlayer_map, u32::from(GLOBAL_XLAYER_ID), |v| {
                if let Some(aggregate) = ops_aggregate_info {
                    let ip = aggregate.ops_max_interop;
                    if !matches!(ip, crate::lcr::Av2LcrInterop::Reserved(_))
                        && !ip.allows_layers(v.count_ones(), 1)
                    {
                        return Err(Av2CodecError::invalid("ops_xlayer_map", v));
                    }
                }
                Ok(v as u32)
            })?;
        let mut aggregate = ops_aggregate_info.map(|info| AggregateLayers {
            info,
            extended: ops_xlayer_map.count_ones(),
            total: 0,
        });
        let mut layers = Vec::new();
        // With no PTL or layer details there is no per-layer syntax to
        // consume or allocate. The mask alone retains the complete selection.
        if ops_aggregate_info.is_some() || idc != Av2OpsMlayerInfoIdc::Absent {
            layers.reserve_exact(ops_xlayer_map.count_ones() as usize);
            for j in 0..GLOBAL_XLAYER_ID {
                if ops_xlayer_map & (1 << j) != 0 {
                    layers.push(b.scope_indexed(f.layers, u32::from(j), |b| {
                        Av2OpsExtendedLayer::parse(b, point, j, idc, aggregate.as_mut())
                    })?);
                }
            }
        }
        Ok(Self {
            ops_aggregate_info,
            ops_xlayer_map,
            layers,
        })
    }
}

impl Av2OpsExtendedLayer {
    fn parse<B: BitCursor>(
        b: &mut B,
        point: PointIndex,
        xlayer_id: u8,
        idc: Av2OpsMlayerInfoIdc,
        aggregate: Option<&mut AggregateLayers>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ops_seq_profile_tier_level_info = aggregate
            .map(|point| {
                b.scope(f.ops_seq_profile_tier_level_info, |b| {
                    Av2OpsProfileTierLevel::parse(b, Some(point))
                })
            })
            .transpose()?;
        let ops_mlayer_info = match idc {
            Av2OpsMlayerInfoIdc::Absent => Av2OpsLayerSource::Absent,
            Av2OpsMlayerInfoIdc::Selectable if !b.bit(f.ops_mlayer_explicit_info_flag)? => {
                Av2OpsLayerSource::Inherited(Av2OpsLayerReference::parse(b, point, xlayer_id)?)
            }
            _ => Av2OpsLayerSource::Explicit(b.scope(f.ops_mlayer_info, Av2OpsMlayerInfo::parse)?),
        };
        Ok(Self {
            xlayer_id,
            ops_seq_profile_tier_level_info,
            ops_mlayer_info,
        })
    }
}

impl Av2OperatingPoint {
    fn parse<C: ByteCursor>(
        c: &mut C,
        format: PointFormat,
        ops_id: u8,
        index: u8,
        reset: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let max_size = if format.global.is_some() {
            MAX_GLOBAL_BYTES
        } else {
            MAX_LOCAL_BYTES
        };
        let size = c.try_map_uleb128_bounded(f.ops_data_size, MAX_LEB128_BYTES, |v| {
            if v == 0 || v > u64::from(max_size) {
                return Err(Av2CodecError::invalid("ops_data_size", v));
            }
            Ok(v as u32)
        })?;
        let point = PointIndex {
            ops_id,
            index,
            reset,
        };
        // An undersized item must fail at the missing field without touching
        // the next size prefix. Excess whole bytes invalidate the size itself.
        let (value, extra) = c.msb_bits(f.data, size as usize, |b| -> Av2CodecResult<_> {
            let value = Self::read_data(b, size, point, format)?;
            let mut i = 0;
            while !b.is_byte_aligned() {
                b.scope_indexed(f.byte_alignment, i, |b| {
                    b.try_map_bit(f.zero_bit, |v| {
                        if v {
                            return Err(Av2CodecError::invalid("zero_bit", v));
                        }
                        Ok(())
                    })
                })?;
                i += 1;
            }
            Ok((value, b.has_bits(1)))
        })?;
        if extra {
            return Err(c.field_error(
                f.ops_data_size,
                Av2CodecError::invalid("ops_data_size", size),
            ));
        }
        Ok(value)
    }

    fn read_data<B: BitCursor>(
        b: &mut B,
        ops_data_size: u32,
        point: PointIndex,
        format: PointFormat,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ops_op_intent = format
            .intent
            .then(|| {
                b.try_map_bits(f.ops_op_intent, INTENT_BITS, |v| {
                    Av2OpsIntent::try_from(v as u8)
                })
            })
            .transpose()?;
        let local = Av2OpsLocalLayer::F;
        let ops_aggregate_info = (format.ptl && format.global.is_some())
            .then(|| {
                b.scope(
                    Av2OpsGlobalLayers::F.ops_aggregate_info,
                    Av2OpsAggregateInfo::parse,
                )
            })
            .transpose()?;
        let local_ptl = (format.ptl && format.global.is_none())
            .then(|| {
                b.scope(local.ops_seq_profile_tier_level_info, |b| {
                    Av2OpsProfileTierLevel::parse(b, None)
                })
            })
            .transpose()?;
        let ops_color_info = format
            .color
            .then(|| b.scope(f.ops_color_info, Av2OpsColorInfo::parse))
            .transpose()?;
        let ops_decoder_model_info = b
            .bit(f.ops_decoder_model_info_for_this_op_present_flag)?
            .then(|| b.scope(f.ops_decoder_model_info, Av2OpsDecoderModelInfo::parse))
            .transpose()?;
        let ops_initial_display_delay_minus_1 = b
            .bit(f.ops_initial_display_delay_present_flag)?
            .then(|| b.u8_bits(f.ops_initial_display_delay_minus_1, 4))
            .transpose()?;
        let layers = match format.global {
            Some(idc) => Av2OperatingPointLayers::Global(Av2OpsGlobalLayers::parse(
                b,
                point,
                idc,
                ops_aggregate_info,
            )?),
            None => Av2OperatingPointLayers::Local(Av2OpsLocalLayer {
                ops_seq_profile_tier_level_info: local_ptl,
                ops_mlayer_info: b.scope(local.ops_mlayer_info, Av2OpsMlayerInfo::parse)?,
            }),
        };
        Ok(Self {
            ops_data_size,
            ops_op_intent,
            ops_color_info,
            ops_decoder_model_info,
            ops_initial_display_delay_minus_1,
            layers,
        })
    }
}
