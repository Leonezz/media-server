//! Intra-only and key frame fields (§§5.18.3.3–4, 5.18.7.2, 5.18.6.1).

use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    seq::{Av2BitDepth, Av2SequenceHeader, Av2TileGrid},
};
use wire_codec::{BitCursor, WireCodecError, WireSchema};

/// Intra frame decisions after frame_size(). The first quantizer is available
/// only if the tile-info syntax can be located without guessing a later field.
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
    /// Index of the tile whose probability model updates the frame context.
    #[wire(syntax = "5.18.7.2", semantics = "6.17.7.2", domain = Numeric)]
    pub context_update_tile_id: Option<u16>,
    /// Tile byte-count field width minus one.
    #[wire(syntax = "5.18.7.2", semantics = "6.17.7.2", domain = Numeric)]
    pub tile_size_bytes_minus_1: Option<u8>,
    /// Base frame quantizer index for a resolved tile layout.
    #[wire(syntax = "5.18.6.1", semantics = "6.17.6.1", domain = Numeric)]
    pub base_q_idx: Option<u16>,
}

impl Av2IntraHeader {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        inherited_grid: Option<Av2TileGrid>,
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
        let allow_global_intrabc = allow_intrabc && b.bit(f.allow_global_intrabc)?;
        let allow_local_intrabc =
            allow_intrabc && (!allow_global_intrabc || b.bit(f.allow_local_intrabc)?);
        let max_bvp_drl_bits_minus_1 = if allow_intrabc
            && seq.sequence_inter_config.allow_frame_max_bvp_drl_bits
            && b.bit(f.change_bvp_drl)?
        {
            Some(b.ns(f.max_bvp_drl_bits_minus_1, 2)? as u8)
        } else {
            None
        };
        let mut context_update_tile_id = None;
        let mut tile_size_bytes_minus_1 = None;
        let width = match seq.prefix.bit_depth_idc {
            Av2BitDepth::Eight => 8,
            Av2BitDepth::Ten => 9,
        };
        let base_q_idx = if let Some(grid) = inherited_grid {
            if grid.tile_count() > 1 {
                let modes = &seq.sequence_transform_quant_entropy_config;
                if !modes.enable_avg_cdf || !modes.avg_cdf_type {
                    context_update_tile_id = Some(b.try_map_bits(
                        f.context_update_tile_id,
                        grid.index_bits(),
                        |tile| {
                            if tile >= u64::from(grid.tile_count()) {
                                return Err(Av2CodecError::invalid("context_update_tile_id", tile));
                            }
                            Ok(tile as u16)
                        },
                    )?);
                }
                tile_size_bytes_minus_1 = Some(b.u8_bits(f.tile_size_bytes_minus_1, 2)?);
            }
            Some(b.u16_bits(f.base_q_idx, width)?)
        } else {
            // A frame-local tile layout is unresolved. Even its shortest
            // possible encoding must leave the base quantizer and stop bit.
            let needed = width as usize + 1;
            if !b.has_bits(needed) {
                return Err(
                    WireCodecError::eof_bits(needed, b.available_bits_up_to(needed)).into(),
                );
            }
            None
        };
        Ok(Self {
            allow_screen_content_tools,
            force_integer_mv,
            allow_intrabc,
            allow_global_intrabc,
            allow_local_intrabc,
            max_bvp_drl_bits_minus_1,
            context_update_tile_id,
            tile_size_bytes_minus_1,
            base_q_idx,
        })
    }
}
