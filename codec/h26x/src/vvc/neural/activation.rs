//! H.274 §8.28.2. The number of flags can be checked against the target
//! only after resolving its characteristics. It never exceeds 64 (§8.28.1.2).
use super::{
    MAX_INPUTS, NeuralCursor, TextCursor, TextKind, VvcNeuralText, align, bounded, number, string,
};
use std::sync::Arc;
use wire_codec::{WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="nn_post_filter_activation",spec=media_standards::H274_V4,syntax="8.28.2.1",semantics="8.28.2.2",
reference(spec=media_standards::H266_V4,clause="Annex D.12.11",role=semantics))]
#[wire_transient(nnpfa_cancel_flag, domain = Flag, doc = "Cancel persistence for this target ID.")]
pub struct VvcNeuralFilterActivation {
    /// CLVS-local NNPFC identifier, including the identifier being cancelled.
    #[wire(domain = Identifier)]
    pub nnpfa_target_id: u32,
    /// None indicates cancellation.
    #[wire(domain = Structure)]
    pub activation: Option<VvcNeuralActivation>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="activation",spec=media_standards::H274_V4,syntax="8.28.2.1",semantics="8.28.2.2")]
#[wire_transient(nnpfa_num_output_entries, domain = Numeric, doc = "Number of explicit output flags.")]
#[wire_scope(
    outputs,
    doc = "Flags for input pictures present in the output tensor."
)]
pub struct VvcNeuralActivation {
    /// Remain enabled in output order until the next activation, cancellation or CLVS.
    #[wire(domain = Flag)]
    pub nnpfa_persistence_flag: bool,
    /// Target the base rather than the last preceding update.
    #[wire(domain = Flag)]
    pub nnpfa_target_base_flag: bool,
    /// Input pictures from an earlier CLVS are excluded.
    #[wire(domain = Flag)]
    pub nnpfa_no_prev_clvs_flag: bool,
    /// Restrict interpolation at the end of this CLVS.
    #[wire(domain = Flag)]
    pub nnpfa_no_foll_clvs_flag: Option<bool>,
    /// Explicit entries only. Unsignalled flags default to true for valid indices.
    #[wire(domain = Flag)]
    pub nnpfa_output_flag: Box<[bool]>,
    /// Present only if there are extension bits before the last marker.
    #[wire(domain = Structure)]
    pub extension: Option<VvcNeuralActivationExtension>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="activation_extension",spec=media_standards::H274_V4,syntax="8.28.2.1",semantics="8.28.2.2")]
#[wire_transient(nnpfa_prompt_update_flag, domain = Flag, doc = "Replace the text prompt.")]
#[wire_transient(
    nnpfa_alignment_zero_bit,
    domain = Reserved,
    doc = "Zero alignment before the update string."
)]
#[wire_scope(alignment, doc = "Alignment to an octet boundary.")]
#[wire_transient(nnpfa_seed_update_flag, domain = Flag, doc = "Replace the random seed.")]
#[wire_transient(nnpfa_input_pic_shift_flag, domain = Flag, doc = "An input-picture shift follows.")]
pub struct VvcNeuralActivationExtension {
    /// Replacement prompt, validated through its terminating zero.
    #[wire(domain = Text)]
    pub nnpfa_prompt: Option<VvcNeuralText>,
    /// Replacement seed.
    #[wire(domain = Numeric)]
    pub nnpfa_seed: Option<u16>,
    /// In a PON container only. Actual shift is this value plus one.
    #[wire(domain = Numeric)]
    pub nnpfa_num_input_pic_shift_minus1: Option<u8>,
}

impl VvcNeuralFilterActivation {
    pub const PAYLOAD_TYPE: u32 = 211;

    pub(in crate::vvc) fn detail_bytes(&self) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + self.activation.as_ref().map_or(0, |a| {
                a.nnpfa_output_flag.len()
                    + a.extension
                        .as_ref()
                        .and_then(|e| e.nnpfa_prompt.as_ref())
                        .map_or(0, VvcNeuralText::heap_bytes)
            })
    }

    pub(in crate::vvc) fn decode<B: NeuralCursor>(
        b: &mut B,
        pon: bool,
        budget: usize,
        has_extension: impl FnOnce(&B) -> bool,
    ) -> WireCodecResult<Arc<Self>> {
        let f = Self::F;
        let nnpfa_target_id = b.try_map_ue(f.nnpfa_target_id, number)?;
        b.neural_id(nnpfa_target_id);
        let activation = if b.bit(f.nnpfa_cancel_flag)? {
            None
        } else {
            let mut left = budget.saturating_sub(size_of::<Self>() + 2 * size_of::<usize>());
            Some(b.scope(f.activation, |b| {
                let f = VvcNeuralActivation::F;
                let nnpfa_persistence_flag = b.bit(f.nnpfa_persistence_flag)?;
                let nnpfa_target_base_flag = b.bit(f.nnpfa_target_base_flag)?;
                let nnpfa_no_prev_clvs_flag = b.bit(f.nnpfa_no_prev_clvs_flag)?;
                let nnpfa_no_foll_clvs_flag = nnpfa_persistence_flag
                    .then(|| b.bit(f.nnpfa_no_foll_clvs_flag))
                    .transpose()?;
                let count = bounded(b, f.nnpfa_num_output_entries, u32::from(MAX_INPUTS))?;
                let mut flags = Vec::with_capacity(count as usize);
                for i in 0..count {
                    flags.push(b.scope_indexed(f.outputs, i, |b| b.bit(f.nnpfa_output_flag))?);
                }
                left = left.saturating_sub(flags.len());
                let extension = has_extension(b)
                    .then(|| {
                        b.scope(f.extension, |b| {
                            VvcNeuralActivationExtension::decode(b, pon, &mut left)
                        })
                    })
                    .transpose()?;
                Ok::<_, WireCodecError>(VvcNeuralActivation {
                    nnpfa_persistence_flag,
                    nnpfa_target_base_flag,
                    nnpfa_no_prev_clvs_flag,
                    nnpfa_no_foll_clvs_flag,
                    nnpfa_output_flag: flags.into_boxed_slice(),
                    extension,
                })
            })?)
        };
        Ok(Arc::new(Self {
            nnpfa_target_id,
            activation,
        }))
    }
}

impl VvcNeuralActivationExtension {
    fn decode(b: &mut impl TextCursor, pon: bool, left: &mut usize) -> WireCodecResult<Self> {
        let f = Self::F;
        let nnpfa_prompt = if b.bit(f.nnpfa_prompt_update_flag)? {
            align(b, f.alignment, f.nnpfa_alignment_zero_bit)?;
            Some(string(
                b,
                f.nnpfa_prompt,
                TextKind::Replacement,
                left,
                None,
            )?)
        } else {
            None
        };
        let nnpfa_seed = b
            .bit(f.nnpfa_seed_update_flag)?
            .then(|| b.u16_bits(f.nnpfa_seed, 16))
            .transpose()?;
        let shift = b.try_map_bit(f.nnpfa_input_pic_shift_flag, |v| {
            (pon || !v).then_some(v).ok_or(WireCodecError::InvalidData(
                "NNPFA input shift outside processing order nesting",
            ))
        })?;
        let nnpfa_num_input_pic_shift_minus1 = shift
            .then(|| bounded(b, f.nnpfa_num_input_pic_shift_minus1, 62).map(|v| v as u8))
            .transpose()?;
        Ok(Self {
            nnpfa_prompt,
            nnpfa_seed,
            nnpfa_num_input_pic_shift_minus1,
        })
    }
}
