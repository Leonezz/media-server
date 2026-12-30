//! Screen-content and block-copy controls (§§5.18.3.3–4).

use wire_codec::{BitCursor, WireSchema};

use crate::{
    errors::Av2CodecResult,
    seq::{Av2SequenceHeader, MAX_REF_BV_STACK_SIZE},
};

/// Shared screen-content parameters. An inter frame can only use local copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "intra_header", spec = media_standards::AV2, syntax = "5.18.3.3", semantics = "6.17.3.2")]
#[wire_transient(
    change_bvp_drl,
    domain = Flag,
    syntax = "5.18.3.4",
    doc = "Presence of a frame-local BVP DRL override."
)]
pub struct Av2IntraHeader {
    /// Allow screen-content tools, inferred from the sequence when forced.
    #[wire(domain = Flag)]
    pub allow_screen_content_tools: bool,
    /// Restrict motion vectors to integer precision.
    #[wire(domain = Flag)]
    pub force_integer_mv: bool,
    /// Allow intra block copy.
    #[wire(syntax = "5.18.3.4", semantics = "6.17.3.3", domain = Flag)]
    pub allow_intrabc: bool,
    /// Allow global block copy.
    #[wire(syntax = "5.18.3.4", semantics = "6.17.3.3", domain = Flag)]
    pub allow_global_intrabc: bool,
    /// Allow local block copy.
    #[wire(syntax = "5.18.3.4", semantics = "6.17.3.3", domain = Flag)]
    pub allow_local_intrabc: bool,
    /// Raw BVP DRL index. Skip the sequence default by incrementing indices at or above it.
    #[wire(syntax = "5.18.3.4", semantics = "6.17.3.3", domain = Contextual)]
    pub max_bvp_drl_bits_minus_1: Option<u8>,
}

impl Av2IntraHeader {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        intra: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let scc = &seq.sequence_scc_config;
        let allow_screen_content_tools = match scc.seq_force_screen_content_tools {
            Some(enabled) => enabled,
            None => b.bit(f.allow_screen_content_tools)?,
        };
        let force_integer_mv = allow_screen_content_tools
            && match scc.seq_force_integer_mv {
                Some(enabled) => enabled,
                None => b.bit(f.force_integer_mv)?,
            };
        let allow_intrabc = b.bit(f.allow_intrabc)?;
        let allow_global_intrabc = intra && allow_intrabc && b.bit(f.allow_global_intrabc)?;
        let allow_local_intrabc =
            allow_intrabc && (!allow_global_intrabc || b.bit(f.allow_local_intrabc)?);
        let max_bvp_drl_bits_minus_1 = if allow_intrabc
            && seq.sequence_inter_config.allow_frame_max_bvp_drl_bits
            && b.bit(f.change_bvp_drl)?
        {
            Some(b.ns(f.max_bvp_drl_bits_minus_1, MAX_REF_BV_STACK_SIZE - 2)? as u8)
        } else {
            None
        };
        Ok(Self {
            allow_screen_content_tools,
            force_integer_mv,
            allow_intrabc,
            allow_global_intrabc,
            allow_local_intrabc,
            max_bvp_drl_bits_minus_1,
        })
    }
}
