//! AV2 §§5.12, 6.11 and Annex E.4.2. The presence map and Rice codes
//! are self-contained. Binding a point to an active OPS is a separate step.

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{OPS_COUNT_BITS, OPS_ID_BITS};
use crate::errors::Av2CodecResult;

/// Buffer removal timing for exactly one of the two decoder model scopes.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "buffer_removal_timing_obu", spec = media_standards::AV2, syntax = "5.12", semantics = "6.11")]
#[wire_transient(
    br_ops_dependent_flag,
    domain = Flag,
    doc = "Use a separate removal time for each indicated operating point."
)]
pub enum Av2BufferRemovalTiming {
    /// Applies to the extended layer as a whole.
    Layer(Av2LayerRemovalTime),
    /// Each index identifies the corresponding point in the named OPS.
    OperatingPoints(Av2OperatingPointTiming),
}

/// One removal time relative to the applicable random access point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_layer_removal_time", spec = media_standards::AV2, syntax = "5.12", semantics = "6.11")]
#[wire_scope(
    prefix,
    syntax = "4.11.10",
    doc = "One unary Rice-Golomb prefix decision."
)]
#[wire_transient(
    rg_bit,
    domain = Flag,
    syntax = "4.11.10",
    doc = "One to increase the quotient, zero to terminate it."
)]
#[wire_transient(
    remainder,
    domain = Numeric,
    syntax = "4.11.10",
    doc = "Four low bits of the removal time."
)]
#[wire_computed(
    value,
    domain = Numeric,
    unit = "DecCT",
    doc = "Removal time derived from the quotient and remainder."
)]
pub struct Av2LayerRemovalTime {
    /// Elapsed decoding clock ticks, not presentation time.
    #[wire(unit = "DecCT", domain = Structure)]
    pub br_time: u16,
}

/// Per-point removal times. An absent time is distinct from zero ticks.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_operating_point_timing", spec = media_standards::AV2, syntax = "5.12", semantics = "6.11")]
#[wire_transient(br_ops_cnt, domain = Numeric, doc = "Number of operating points in the referenced set.")]
#[wire_scope(
    operating_point,
    doc = "Removal timing for one operating point in signalling order."
)]
#[wire_transient(
    br_decoder_model_present_op_flag,
    domain = Flag,
    doc = "A removal time is present for this point."
)]
pub struct Av2OperatingPointTiming {
    /// Set identifier in the extended layer of this timing OBU.
    #[wire(domain = Identifier)]
    pub br_ops_id: u8,
    /// Elapsed decoding clock ticks indexed by operating point.
    #[wire(unit = "DecCT", domain = Structure)]
    pub br_time_op: Vec<Option<u16>>,
}

impl Av2BufferRemovalTiming {
    pub(crate) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        if !b.bit(Self::F.br_ops_dependent_flag)? {
            let br_time = b.scope(Av2LayerRemovalTime::F.br_time, removal_time)?;
            return Ok(Self::Layer(Av2LayerRemovalTime { br_time }));
        }
        let f = Av2OperatingPointTiming::F;
        let br_ops_id = b.u8_bits(f.br_ops_id, OPS_ID_BITS)?;
        let count = b.u8_bits(f.br_ops_cnt, OPS_COUNT_BITS)?;
        let mut br_time_op = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            br_time_op.push(b.scope_indexed(f.operating_point, u32::from(i), |b| {
                b.bit(f.br_decoder_model_present_op_flag)?
                    .then(|| b.scope(f.br_time_op, removal_time))
                    .transpose()
            })?);
        }
        Ok(Self::OperatingPoints(Av2OperatingPointTiming {
            br_ops_id,
            br_time_op,
        }))
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        match self {
            Self::Layer(_) => 0,
            Self::OperatingPoints(timing) => {
                timing.br_time_op.capacity() * size_of::<Option<u16>>()
            }
        }
    }
}

// §4.11.10 rg(4) covers 0 through 511 decoding clock ticks.
fn removal_time<B: BitCursor>(b: &mut B) -> Av2CodecResult<u16> {
    let f = Av2LayerRemovalTime::F;
    let ticks = crate::codes::rice_golomb::<4>(b, f.prefix, f.rg_bit, f.remainder)?;
    b.computed(f.value, || (SyntaxValue::UInt(ticks.into()), None));
    Ok(ticks)
}
